//! 隧道（Responses over WebSocket 反向代理，feature = "tunnel"）：本地无公网
//! 服务经云端 Hub 反向导出给外部任意 HTTP 客户端调用。
//!
//! - **agent 端**（本地）：`HttpServer::new("ws(s)://cloud/ws?token=...")`——
//!   地址以 ws:// 开头即零监听隧道模式，路由与挂载写法与本地监听完全一致
//!   （`serve_http` 开头按 ws 地址分流进 [`serve_tunnel_entry`]）。
//! - **hub 端**（云端）：`ctx.use_tunnel("/ws", |t| t.route(token, prefix))`
//!   按 token 声明导出前缀，外部请求 `<hub><prefix>/<path>` 经隧道打到 agent
//!   同路径（路径原样保留）；前缀已声明但 agent 离线回 502，未声明前缀不
//!   接管（管线继续）。
//!
//! **帧协议**：控制帧 WS Text JSON（`Hello{token,name}` / `HelloOk{prefixes}` /
//! `HelloErr{reason}` / `Ping` / `Pong`）；数据帧 WS Binary
//! `[u64 stream_id BE][u8 flag][payload]`，FLAG_OPEN/DATA/END/CANCEL——一条
//! WS 连接复用任意条 HTTP/1.1 流（一请求一流），15s 心跳保活。
//!
//! **并发模型（结构性无死锁）**：WS `recv()` 等帧期间持有连接锁，fork 式
//! 独立泵任务与持锁等待互斥死锁（实测案例：hub 发帧成功、agent 处理成功、
//! 回包永不到达）。故每条 agent 连接仅会话循环一处消费 WS 读帧；全部写帧
//! 经会话级写队列（unbounded `try_send`/`send` 零等待）由会话循环 `select`
//! 统一消费——读帧/写帧/心跳三臂同任务，取消 recv 臂时锁随 future 释放。
//!
//! **转发侧**：hub `maybe_forward_tunneled` 最长前缀匹配在线 agent，把原始
//! 请求序列化为 HTTP/1.1 字节经虚拟流（[`TunnelStream`]，AsyncRead+AsyncWrite）
//! 打到 agent；agent 经 tokio duplex 接既有 HTTP/1.1 管线（路由/reverse_proxy
//! 全复用），双向搬运。响应头读出后按 Content-Length 收满为 Data body，
//! chunked/until-close 增量解码为裸字节 Stream body 直泵（potato Stream body
//! 写出处自动补 chunked 封装，转发侧须还原为裸字节）。

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::full::{HttpRequest, HttpResponse, HttpResponseBody, Websocket, WsFrame};
use crate::server::{HttpServer, PipeContext};
use crate::utils::header_store::ResponseHeaders;

// ── 帧协议常量 ──

const FLAG_OPEN: u8 = 0;
const FLAG_DATA: u8 = 1;
const FLAG_END: u8 = 2;
const FLAG_CANCEL: u8 = 3;

/// 单个 DATA 帧载荷上限：请求字节按此分帧，规避对端 WS 最大消息上限
/// （请求体整体可达数 MB，单帧直发会被对端按超限关闭连接）。
const DATA_FRAME_CAP: usize = 32 * 1024;

const HEARTBEAT: Duration = Duration::from_secs(15);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// 隧道响应头首字节超时：LLM 上游首 token 延迟可达分钟级，取宽裕值；
/// agent 侧死亡由 WS 心跳断链 → 虚拟流 EOF 兜底，不依赖本超时。
const RESP_HEAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_HEAD_BYTES: usize = 256 * 1024;
/// agent 侧 duplex 缓冲（管线 ↔ 泵任务的中转水位）
const DUPLEX_BUF: usize = 64 * 1024;
/// 单会话并发流上限：OPEN 超限不进管线，直回 503（文案保持
/// "Too Many Concurrent Tunnel Streams"），hub 按 CL 收满透传给外部客户端
const MAX_CONCURRENT_STREAMS: usize = 64;

// ── 控制帧 ──

/// 控制帧 WS Text JSON（会话建立与保活）
#[derive(Debug, Serialize, Deserialize)]
enum Control {
    Hello { token: String, name: String },
    HelloOk { prefixes: Vec<String> },
    HelloErr { reason: String },
    Ping,
    Pong,
}

fn control_text(c: &Control) -> String {
    serde_json::to_string(c).unwrap_or_else(|_| "{}".to_string())
}

// ── 数据帧编解码 ──

/// 编码数据帧：`[u64 stream_id BE][u8 flag][payload]`
fn encode_frame(id: u64, flag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.push(flag);
    out.extend_from_slice(payload);
    out
}

/// 解码数据帧（不足 9 字节头返回 None）
fn decode_frame(bytes: &[u8]) -> Option<(u64, u8, &[u8])> {
    if bytes.len() < 9 {
        return None;
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&bytes[..8]);
    Some((u64::from_be_bytes(id), bytes[8], &bytes[9..]))
}

// ── 会话状态（hub 在线 agent 与 agent 本地流表共用形态）──

/// 虚拟流入站事件（会话循环路由到具体流）
enum StreamIn {
    Data(Vec<u8>),
    /// 上游该流请求发送完毕（写半关闭；agent 侧转 duplex shutdown）
    End,
    /// hub 侧已放弃该流（转发失败/客户端断开），agent 侧整流中止
    Cancel,
}

/// 会话级写队列条目：会话循环 select 消费（唯一 WS 写出点）
enum SessionWrite {
    Frame(Vec<u8>),
    Text(String),
    /// 主动断开（token 被新连接顶替等）：发 WS Close 后退出会话
    Close,
}

/// 一条 agent 连接的会话状态：写队列 + 流路由表。
/// hub 侧挂注册表，agent 侧持有本地实例。
struct AgentSession {
    name: String,
    wq: mpsc::UnboundedSender<SessionWrite>,
    /// 流 id 分配器（hub 侧使用；agent 侧恒 0）
    next_id: AtomicU64,
    /// 在途流数（agent 侧并发上限判定；hub 侧不增长）
    active: AtomicUsize,
    streams: DashMap<u64, mpsc::UnboundedSender<StreamIn>>,
}

impl AgentSession {
    fn new(name: String) -> (Arc<Self>, mpsc::UnboundedReceiver<SessionWrite>) {
        let (wq, wq_rx) = mpsc::unbounded_channel();
        let session = Arc::new(Self {
            name,
            wq,
            next_id: AtomicU64::new(1),
            active: AtomicUsize::new(0),
            streams: DashMap::new(),
        });
        (session, wq_rx)
    }

    /// 入站数据帧路由：按 stream_id 分发 DATA / 收流 END/CANCEL。
    /// 同任务调用、无锁等待（unbounded send 同步零等待）。
    fn route_inbound(&self, bytes: &[u8]) {
        let Some((id, flag, payload)) = decode_frame(bytes) else {
            return;
        };
        match flag {
            FLAG_DATA => {
                if let Some(tx) = self.streams.get(&id) {
                    let _ = tx.send(StreamIn::Data(payload.to_vec()));
                }
            }
            FLAG_END => {
                if let Some((_, tx)) = self.streams.remove(&id) {
                    let _ = tx.send(StreamIn::End);
                }
            }
            FLAG_CANCEL => {
                if let Some((_, tx)) = self.streams.remove(&id) {
                    let _ = tx.send(StreamIn::Cancel);
                }
            }
            _ => {}
        }
    }
}

// ── hub 端：注册表与挂载 ──

/// `use_tunnel` 的路由声明 builder：`t.route(token, prefix)`
pub struct TunnelRoutes {
    routes: Vec<(String, String)>,
}

impl TunnelRoutes {
    /// 声明一条导出：持有 `{token}` 的 agent 服务暴露在 `{prefix}` 前缀下
    /// （外部请求 `<hub><prefix>/<path>` 原样保留路径转发到 agent 同路径）
    pub fn route(&mut self, token: impl Into<String>, prefix: impl Into<String>) {
        self.routes.push((token.into(), prefix.into()));
    }
}

/// hub 端隧道注册表：token→prefix 路由表 + 在线 agent 表（use_tunnel 挂载，
/// 管线项 `TunnelAgentEndpoint` / `TunnelForward` 共享）
pub struct TunnelRegistry {
    routes: Vec<(String, String)>,
    agents: DashMap<String, Arc<AgentSession>>,
}

/// 构建 [`TunnelRegistry`]（`use_tunnel` 内部入口）
pub fn build_tunnel_registry(build: impl FnOnce(&mut TunnelRoutes)) -> Arc<TunnelRegistry> {
    let mut routes = TunnelRoutes { routes: Vec::new() };
    build(&mut routes);
    Arc::new(TunnelRegistry {
        routes: routes.routes,
        agents: DashMap::new(),
    })
}

impl TunnelRegistry {
    /// 已声明的导出前缀集合（管线项 TunnelForward 携带用）
    pub fn declared_prefixes(&self) -> Vec<String> {
        self.routes.iter().map(|(_, p)| p.clone()).collect()
    }

    /// 最长前缀匹配：返回 (token, 匹配前缀字节长)。声明前缀 `/v1` 匹配
    /// `/v1` 与 `/v1/...`，不匹配 `/v11`；`/` 匹配全部路径。
    fn match_route(&self, path: &str) -> Option<(String, usize)> {
        let mut best: Option<(String, usize)> = None;
        for (token, prefix) in &self.routes {
            let matched = if prefix == "/" {
                1usize
            } else {
                let p = prefix.trim_end_matches('/');
                if p.is_empty() {
                    continue;
                }
                if path == p
                    || (path.len() > p.len()
                        && path.starts_with(p)
                        && path.as_bytes()[p.len()] == b'/')
                {
                    p.len()
                } else {
                    continue;
                }
            };
            if best.as_ref().is_none_or(|(_, l)| matched > *l) {
                best = Some((token.clone(), matched));
            }
        }
        best
    }
}

// ── hub 端：agent 连入端点（WS 升级 + 会话循环）──

/// 隧道 agent 连入端点（管线项 TunnelAgentEndpoint 派发，GET + WS 升级
/// 命中挂载路径后进入）。阻塞至 agent 断开：该连接即 agent 专属连接。
pub(crate) async fn handle_agent_endpoint(
    registry: &Arc<TunnelRegistry>,
    req: &mut HttpRequest,
) {
    let ws = match req.upgrade_websocket().await {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("[potato] tunnel agent endpoint upgrade failed: {e}");
            return;
        }
    };
    hub_agent_session(registry, ws).await;
}

/// hub 侧 agent 会话：hello 校验 → 注册在线表 → 三臂会话循环（读帧 /
/// 写队列 / 15s 心跳）——结构性无死锁（见模块头）。
async fn hub_agent_session(registry: &Arc<TunnelRegistry>, mut ws: Websocket) {
    // hello 握手：首条控制帧必须携带已知 token
    let (token, name) = match timeout(HELLO_TIMEOUT, ws.recv()).await {
        Ok(Ok(WsFrame::Text(s))) => match serde_json::from_str::<Control>(&s) {
            Ok(Control::Hello { token, name }) => (token, name),
            _ => {
                let _ = ws
                    .send_text(&control_text(&Control::HelloErr {
                        reason: "expected Hello".into(),
                    }))
                    .await;
                return;
            }
        },
        _ => return,
    };
    // token 全部声明前缀（一 token 可声明多条路由）
    let prefixes: Vec<String> = registry
        .routes
        .iter()
        .filter(|(t, _)| *t == token)
        .map(|(_, p)| p.clone())
        .collect();
    if prefixes.is_empty() {
        let _ = ws
            .send_text(&control_text(&Control::HelloErr {
                reason: "unknown token".into(),
            }))
            .await;
        let _ = ws.send_close().await;
        return;
    }
    if ws
        .send_text(&control_text(&Control::HelloOk {
            prefixes: prefixes.clone(),
        }))
        .await
        .is_err()
    {
        return;
    }

    let (session, mut wq_rx) = AgentSession::new(name);
    // 同 token 顶替：旧会话收 Close 退出并注销（agent 重连场景：旧连接
    // 死链未感知时新连接直接接管路由）
    if let Some(old) = registry.agents.insert(token.clone(), Arc::clone(&session)) {
        let _ = old.wq.send(SessionWrite::Close);
    }
    println!(
        "[potato] tunnel agent connected: token={} name={} prefixes={prefixes:?}",
        token,
        session.name
    );

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // interval 首跳立即触发，消费掉（首跳零等待）
    loop {
        tokio::select! {
            r = ws.recv() => match r {
                Ok(WsFrame::Text(s)) => {
                    if matches!(serde_json::from_str::<Control>(&s), Ok(Control::Ping)) {
                        let _ = session.wq.send(SessionWrite::Text(control_text(&Control::Pong)));
                    }
                }
                Ok(WsFrame::Binary(b)) => session.route_inbound(&b),
                Ok(_) => {}
                Err(_) => break,
            },
            w = wq_rx.recv() => match w {
                Some(SessionWrite::Frame(b)) => {
                    if ws.send_binary(b).await.is_err() { break; }
                }
                Some(SessionWrite::Text(t)) => {
                    if ws.send_text(&t).await.is_err() { break; }
                }
                Some(SessionWrite::Close) => {
                    let _ = ws.send_close().await;
                    break;
                }
                None => break,
            },
            _ = heartbeat.tick() => {
                if ws.send_text(&control_text(&Control::Ping)).await.is_err() { break; }
            }
        }
    }
    // 仅当前会话仍为本连接时注销（同 token 被新连接顶替后不得误删新会话）
    let still_current = registry
        .agents
        .get(&token)
        .map(|v| Arc::ptr_eq(&v, &session))
        .unwrap_or(false);
    if still_current {
        registry.agents.remove(&token);
    }
    println!("[potato] tunnel agent disconnected: token={token} name={}", session.name);
}

// ── hub 端：外部请求转发 ──

/// 隧道外部请求转发（管线项 TunnelForward 派发）：URL 命中声明前缀即经
/// 隧道虚拟流转发（保持原始路径）。未命中声明前缀返回 None（管线继续）；
/// 命中但 agent 离线 / 转发失败回 502。
pub(crate) async fn maybe_forward_tunneled(
    _prefixes: &[String],
    registry: &Arc<TunnelRegistry>,
    req: &mut HttpRequest,
) -> Option<HttpResponse> {
    let path = req.url_path.as_str();
    let (token, _len) = registry.match_route(path)?;
    let Some(session) = registry.agents.get(&token).map(|v| Arc::clone(&v)) else {
        return Some(
            HttpResponse::error(format!("tunnel agent '{token}' offline")).with_status(502),
        );
    };

    // 一请求一流：分配 stream id，注册入站通道，构建虚拟流
    let id = session.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::unbounded_channel();
    session.streams.insert(id, tx);
    let stream = TunnelStream {
        id,
        session: Arc::clone(&session),
        rx,
        buf: Vec::new(),
        eof: false,
        finished: false,
    };

    let expect_body = req.method != crate::full::HttpMethod::HEAD;
    let req_bytes = serialize_request(req);
    let wq_ok = session.wq.send(SessionWrite::Frame(encode_frame(id, FLAG_OPEN, &[])))
        .is_ok()
        && send_data_frames(&session, id, &req_bytes)
        && session.wq.send(SessionWrite::Frame(encode_frame(id, FLAG_END, &[]))).is_ok();
    if !wq_ok {
        return Some(HttpResponse::error("tunnel session closed").with_status(502));
    }

    match read_tunnel_response(stream, expect_body).await {
        Ok(res) => Some(res),
        Err(e) => {
            eprintln!("[potato] tunnel forward failed (token={token} path={path}): {e}");
            Some(HttpResponse::error("tunnel forward failed").with_status(502))
        }
    }
}

/// 请求字节按帧上限拆 DATA 帧入写队列（全部成功返回 true）
fn send_data_frames(session: &AgentSession, id: u64, bytes: &[u8]) -> bool {
    for chunk in bytes.chunks(DATA_FRAME_CAP) {
        if session
            .wq
            .send(SessionWrite::Frame(encode_frame(id, FLAG_DATA, chunk)))
            .is_err()
        {
            return false;
        }
    }
    true
}

/// 原始请求序列化为 HTTP/1.1 字节：保留方法 / 路径（含原始查询串）/
/// 全部端到端头（剥 hop-by-hop），body 按缓冲字节重声明 Content-Length，
/// 追加 X-Forwarded-For。
fn serialize_request(req: &HttpRequest) -> Vec<u8> {
    const HOP_BY_HOP: [&str; 8] = [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    let mut out = Vec::with_capacity(512 + req.body.len());
    let path = match req.url_query_raw.as_ref() {
        Some(q) if !q.is_empty() => format!("{}?{}", req.url_path.as_str(), q.as_str()),
        _ => req.url_path.as_str().to_string(),
    };
    out.extend_from_slice(format!("{} {} HTTP/1.1\r\n", method_str(req.method), path).as_bytes());
    let host = req.get_header_host().unwrap_or("tunnel.local");
    out.extend_from_slice(format!("Host: {host}\r\n").as_bytes());
    if let Some(addr) = req.client_addr {
        match req.get_header("X-Forwarded-For") {
            Some(prev) => out.extend_from_slice(
                format!("X-Forwarded-For: {prev}, {addr}\r\n").as_bytes(),
            ),
            None => out.extend_from_slice(format!("X-Forwarded-For: {addr}\r\n").as_bytes()),
        }
    }
    for (k, v) in req.headers.iter() {
        let key = k.to_str();
        let lk = key.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lk.as_str())
            || lk == "host"
            || lk == "content-length"
            || lk == "x-forwarded-for"
        {
            continue;
        }
        out.extend_from_slice(format!("{key}: {}\r\n", v.as_str()).as_bytes());
    }
    // body 已按缓冲字节收齐（HttpRequest.body），重声明 CL
    if !req.body.is_empty()
        || matches!(
            req.method,
            crate::full::HttpMethod::POST
                | crate::full::HttpMethod::PUT
                | crate::full::HttpMethod::PATCH
        )
    {
        out.extend_from_slice(format!("Content-Length: {}\r\n", req.body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&req.body[..]);
    out
}

fn method_str(m: crate::full::HttpMethod) -> &'static str {
    use crate::full::HttpMethod::*;
    match m {
        GET => "GET",
        PUT => "PUT",
        COPY => "COPY",
        HEAD => "HEAD",
        LOCK => "LOCK",
        MOVE => "MOVE",
        POST => "POST",
        MKCOL => "MKCOL",
        PATCH => "PATCH",
        TRACE => "TRACE",
        DELETE => "DELETE",
        UNLOCK => "UNLOCK",
        CONNECT => "CONNECT",
        OPTIONS => "OPTIONS",
        PROPFIND => "PROPFIND",
        PROPPATCH => "PROPPATCH",
        REPORT => "REPORT",
        MKCALENDAR => "MKCALENDAR",
        MKADDRESSBOOK => "MKADDRESSBOOK",
    }
}

// ── 虚拟流（hub 侧复用流：AsyncRead 收 agent 回程字节 / AsyncWrite 发请求字节）──

/// 隧道复用流：一条 WS 连接上的逻辑 HTTP/1.1 流。写侧经会话写队列入帧
/// （unbounded 零等待，poll_write 恒 Ready）；读侧消费会话路由的入站帧，
/// 帧载荷先进内部字节缓冲再按读方节奏出账（响应头逐字节读等小缓冲读方
/// 不再丢帧内字节——DATA 帧上限 32KB，读方缓冲可远小于帧）。drop 未完成
/// 流发 CANCEL（对端中止 duplex 泵）。
pub struct TunnelStream {
    id: u64,
    session: Arc<AgentSession>,
    rx: mpsc::UnboundedReceiver<StreamIn>,
    /// 入站字节缓冲（帧载荷出账的水位池）。
    buf: Vec<u8>,
    eof: bool,
    /// END 已发（正常收尾）：drop 不再发 CANCEL
    finished: bool,
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.session.wq.is_closed() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tunnel session closed",
            )));
        }
        // 写侧按帧上限拆帧（buf 可能为整段请求体）
        for chunk in buf.chunks(DATA_FRAME_CAP) {
            let _ = self
                .session
                .wq
                .send(SessionWrite::Frame(encode_frame(self.id, FLAG_DATA, chunk)));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.finished {
            self.finished = true;
            let _ = self
                .session
                .wq
                .send(SessionWrite::Frame(encode_frame(self.id, FLAG_END, &[])));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // 内部缓冲优先出账（帧载荷可能远大于读方缓冲）。
        if !self.buf.is_empty() {
            let n = self.buf.len().min(buf.remaining());
            buf.put_slice(&self.buf[..n]);
            self.buf.drain(..n);
            return Poll::Ready(Ok(()));
        }
        if self.eof {
            return Poll::Ready(Ok(()));
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(StreamIn::Data(bytes))) => {
                self.buf = bytes;
                let n = self.buf.len().min(buf.remaining());
                buf.put_slice(&self.buf[..n]);
                self.buf.drain(..n);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(StreamIn::End)) | Poll::Ready(Some(StreamIn::Cancel)) => {
                self.eof = true;
                if let Some((_, tx)) = self.session.streams.remove(&self.id) {
                    drop(tx);
                }
                Poll::Ready(Ok(())) // EOF（缓冲已在下次 poll 前出账完毕）
            }
            Poll::Ready(None) => {
                // 会话已消亡：EOF
                self.eof = true;
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for TunnelStream {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self
                .session
                .wq
                .send(SessionWrite::Frame(encode_frame(self.id, FLAG_CANCEL, &[])));
        }
        self.session.streams.remove(&self.id);
    }
}

// ── hub 端：响应中继 ──

/// 读隧道响应（持有虚拟流所有权）：响应头（超时 [`RESP_HEAD_TIMEOUT`]）→
/// CL 收满为 Data body / chunked-until-close 增量解码为 Stream body 直泵
/// （裸字节，写出处由 potato 补 chunked 封装）。
async fn read_tunnel_response(
    mut stream: TunnelStream,
    expect_body: bool,
) -> anyhow::Result<HttpResponse> {
    let head = timeout(RESP_HEAD_TIMEOUT, read_response_head(&mut stream)).await??;
    let (code, headers) = parse_response_head(&head)?;

    let mut res = HttpResponse {
        version: "HTTP/1.1".into(),
        http_code: code,
        headers: ResponseHeaders::default(),
        multi_headers: Vec::new(),
        trailers: ResponseHeaders::default(),
        early_hints: Vec::new(),
        body: HttpResponseBody::Data(Vec::new()),
    };
    const HOP_BY_HOP: [&str; 4] = ["connection", "keep-alive", "transfer-encoding", "trailer"];
    for (k, v) in &headers {
        let lk = k.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lk.as_str()) || lk == "content-length" {
            continue;
        }
        res.add_header(k.clone().into(), v.clone().into());
    }

    let disallow_body = !expect_body
        || HttpResponse::status_disallows_response_body(code);
    let content_length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"));

    if disallow_body {
        if let Some(n) = content_length {
            res.add_header("Content-Length".into(), n.to_string().into());
        }
        return Ok(res);
    }
    if let Some(n) = content_length {
        // CL 收满：非流式响应整体回填（potato Data body 按 CL 直发）
        let mut body = vec![0u8; n];
        stream.read_exact(&mut body).await?;
        res.add_header("Content-Length".into(), n.to_string().into());
        res.body = HttpResponseBody::Data(body);
        stream.finished = true; // 一请求一流：响应完整即视为收尾
        let _ = stream
            .session
            .wq
            .send(SessionWrite::Frame(encode_frame(stream.id, FLAG_CANCEL, &[])));
        Ok(res)
    } else {
        // chunked / until-close：增量解码直泵（SSE 延迟敏感）
        let (tx, rx) = mpsc::channel(16);
        res.body = HttpResponseBody::Stream(rx);
        tokio::spawn(async move {
            let r = if chunked {
                pump_chunked(&mut stream, &tx).await
            } else {
                pump_until_close(&mut stream, &tx).await
            };
            if let Err(e) = r {
                eprintln!("[potato] tunnel response pump error: {e}");
            }
            // tx 落 drop：h1 写出补终 chunk；TunnelStream drop 补 CANCEL
        });
        Ok(res)
    }
}

/// 读响应头字节（\r\n\r\n 界），EOF/超限即错
async fn read_response_head<R: AsyncRead + Unpin>(stream: &mut R) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        if buf.len() > MAX_HEAD_BYTES {
            anyhow::bail!("tunnel response head too large");
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("tunnel closed before response head");
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(buf);
        }
    }
}

/// 解析响应头字节：状态行 + 头表（保留原始大小写与重复头）
fn parse_response_head(head: &[u8]) -> anyhow::Result<(u16, Vec<(String, String)>)> {
    let text = std::str::from_utf8(head)?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let _version = parts.next().unwrap_or_default();
    let code = parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("bad tunnel response status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((code, headers))
}

/// chunked 增量解码：解出的裸 chunk 逐条直泵（流式延迟最小化）
async fn pump_chunked<R: AsyncRead + Unpin>(
    stream: &mut R,
    tx: &mpsc::Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    loop {
        let line = read_tunnel_line(stream, &mut buf).await?;
        let line_str = std::str::from_utf8(&line)?;
        let size_str = line_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| anyhow::anyhow!("bad chunk size line: {size_str}"))?;
        if size == 0 {
            // 尾随 trailer 段：读到空行为止
            loop {
                let t = read_tunnel_line(stream, &mut buf).await?;
                if t.is_empty() {
                    return Ok(());
                }
            }
        }
        // size 字节逐段读出直泵（读多少发多少，不聚整块）
        let mut remaining = size;
        while remaining > 0 {
            if !buf.is_empty() {
                let take = remaining.min(buf.len());
                tx.send(buf.drain(..take).collect()).await?;
                remaining -= take;
            } else {
                let mut chunk = vec![0u8; remaining.min(16 * 1024)];
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    anyhow::bail!("tunnel closed mid-chunk");
                }
                chunk.truncate(n);
                tx.send(chunk).await?;
                remaining -= n;
            }
        }
        // 块尾 CRLF
        let mut crlf = [0u8; 2];
        read_tunnel_exact(stream, &mut buf, &mut crlf).await?;
        if &crlf != b"\r\n" {
            anyhow::bail!("bad chunk terminator");
        }
    }
}

/// until-close 直泵：读到流 EOF（上游关闭 → agent END → EOF）
async fn pump_until_close<R: AsyncRead + Unpin>(
    stream: &mut R,
    tx: &mpsc::Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        tx.send(buf[..n].to_vec()).await?;
    }
}

/// 从虚拟流读一行 CRLF 结尾字节（内部缓冲 buf 跨读复用）
async fn read_tunnel_line<R: AsyncRead + Unpin>(
    stream: &mut R,
    buf: &mut Vec<u8>,
) -> anyhow::Result<Vec<u8>> {
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let mut line = buf.drain(..pos + 2).collect::<Vec<u8>>();
            line.pop(); // \n
            line.pop(); // \r
            return Ok(line);
        }
        if buf.len() > 64 * 1024 {
            anyhow::bail!("tunnel chunk header line too large");
        }
        let mut byte = [0u8; 1];
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("tunnel closed mid-chunk-header");
        }
        buf.push(byte[0]);
    }
}

/// 读恰好 out.len() 字节（内部缓冲优先补齐）
async fn read_tunnel_exact<R: AsyncRead + Unpin>(
    stream: &mut R,
    buf: &mut Vec<u8>,
    out: &mut [u8],
) -> anyhow::Result<()> {
    let mut filled = 0;
    while filled < out.len() {
        if !buf.is_empty() {
            let take = (out.len() - filled).min(buf.len());
            out[filled..filled + take].copy_from_slice(&buf.drain(..take).collect::<Vec<u8>>());
            filled += take;
        } else {
            let n = stream.read(&mut out[filled..]).await?;
            if n == 0 {
                anyhow::bail!("tunnel closed mid-read");
            }
            filled += n;
        }
    }
    Ok(())
}

// ── agent 端：ws 地址分流与隧道会话 ──

/// ws/wss 隧道地址分流入口（`serve_http` 对 ws:// 地址 / `serve_tunnel`
/// 显式入口）：解析 token 后无限重连驱动 agent 会话。
pub(crate) async fn serve_tunnel_entry(server: &mut HttpServer) -> anyhow::Result<()> {
    let addr = server.addr_snapshot();
    let pipe_ctx = server.pipe_ctx_snapshot();
    let (url, token, name) = parse_tunnel_addr(&addr)?;
    agent_serve_loop(&url, &token, &name, pipe_ctx).await
}

/// 解析隧道地址 `ws(s)://host[:port]/path?token=...&name=...`：
/// 返回 (连接 URL, token, name)。token 必填，name 缺省 "agent"。
fn parse_tunnel_addr(addr: &str) -> anyhow::Result<(String, String, String)> {
    if !addr.starts_with("ws://") && !addr.starts_with("wss://") {
        anyhow::bail!("tunnel address must start with ws:// or wss://: {addr}");
    }
    let query = addr.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut params: HashMap<String, String> = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            params.insert(k.to_string(), v.to_string());
        }
    }
    let token = params
        .remove("token")
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow::anyhow!("tunnel address missing token: {addr}"))?;
    let name = params.remove("name").unwrap_or_else(|| "agent".to_string());
    Ok((addr.to_string(), token, name))
}

/// agent 端断线类别：Auth 不重试（token 错误重连无意义），Io 退避重连
enum AgentErr {
    Auth(String),
    Io(anyhow::Error),
}

/// agent 无限重连循环（1s 起指数退避至 30s；token 错误不重试）
async fn agent_serve_loop(
    url: &str,
    token: &str,
    name: &str,
    pipe_ctx: Arc<PipeContext>,
) -> anyhow::Result<()> {
    let mut backoff = 1u64;
    loop {
        match agent_session(url, token, name, &pipe_ctx).await {
            Ok(()) => {
                // hub 主动断开（Close/顶替）：照常退避重连
            }
            Err(AgentErr::Auth(reason)) => {
                anyhow::bail!("tunnel auth failed (no retry): {reason}");
            }
            Err(AgentErr::Io(e)) => {
                eprintln!(
                    "[potato] tunnel agent disconnected ({e}); reconnect in {backoff}s"
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

/// agent 单次会话：连接 hub → hello → 三臂会话循环 + OPEN 建流
/// （tokio duplex 接既有 HTTP/1.1 管线，双向搬运）。
async fn agent_session(
    url: &str,
    token: &str,
    name: &str,
    pipe_ctx: &Arc<PipeContext>,
) -> Result<(), AgentErr> {
    let mut ws = crate::full::Websocket::connect(url, Vec::new())
        .await
        .map_err(AgentErr::Io)?;
    let hello = control_text(&Control::Hello {
        token: token.to_string(),
        name: name.to_string(),
    });
    ws.send_text(&hello).await.map_err(AgentErr::Io)?;
    match timeout(HELLO_TIMEOUT, ws.recv()).await {
        Err(_) => return Err(AgentErr::Auth("hello ack timeout".into())),
        Ok(Err(e)) => return Err(AgentErr::Io(e)),
        Ok(Ok(WsFrame::Text(s))) => match serde_json::from_str::<Control>(&s) {
            Ok(Control::HelloOk { prefixes }) => {
                println!("[potato] tunnel agent online via {url} (prefixes={prefixes:?})");
            }
            Ok(Control::HelloErr { reason }) => return Err(AgentErr::Auth(reason)),
            _ => return Err(AgentErr::Auth("bad hello ack".into())),
        },
        Ok(Ok(_)) => return Err(AgentErr::Auth("bad hello ack".into())),
    }

    let (session, mut wq_rx) = AgentSession::new(name.to_string());
    let client_addr: SocketAddr = "127.0.0.1:0"
        .parse()
        .map_err(|e| AgentErr::Io(anyhow::anyhow!("bad dummy client addr: {e}")))?;
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // interval 首跳立即触发，消费掉（首跳零等待）
    loop {
        tokio::select! {
            r = ws.recv() => match r {
                Ok(WsFrame::Text(s)) => {
                    if matches!(serde_json::from_str::<Control>(&s), Ok(Control::Ping)) {
                        let _ = session.wq.send(SessionWrite::Text(control_text(&Control::Pong)));
                    }
                }
                Ok(WsFrame::Binary(b)) => agent_route_inbound(&session, &b, pipe_ctx, client_addr),
                Ok(_) => {}
                Err(_) => break,
            },
            w = wq_rx.recv() => match w {
                Some(SessionWrite::Frame(b)) => {
                    if ws.send_binary(b).await.is_err() { break; }
                }
                Some(SessionWrite::Text(t)) => {
                    if ws.send_text(&t).await.is_err() { break; }
                }
                Some(SessionWrite::Close) => {
                    let _ = ws.send_close().await;
                    break;
                }
                None => break,
            },
            _ = heartbeat.tick() => {
                if ws.send_text(&control_text(&Control::Ping)).await.is_err() { break; }
            }
        }
    }
    Ok(())
}

/// agent 端入站帧路由：OPEN 建流（duplex 接管线 + 双向泵任务），
/// DATA/END/CANCEL 分发到流泵。
fn agent_route_inbound(
    session: &Arc<AgentSession>,
    bytes: &[u8],
    pipe_ctx: &Arc<PipeContext>,
    client_addr: SocketAddr,
) {
    let Some((id, flag, _payload)) = decode_frame(bytes) else {
        return;
    };
    match flag {
        FLAG_OPEN => {
            // 并发流上限：超限不进管线，直接把 503 响应字节走数据帧回给
            // hub（hub 按 CL 收满组装 503 响应，文案原样透传外部客户端）
            if session.active.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_STREAMS {
                session.active.fetch_sub(1, Ordering::AcqRel);
                eprintln!(
                    "[potato] tunnel stream rejected: Too Many Concurrent Tunnel Streams \
                     (limit {MAX_CONCURRENT_STREAMS})"
                );
                reject_stream_over_limit(session, id);
                return;
            }
            // 一请求一流：duplex 一端交既有 h1 管线，另一端由泵任务搬运
            let (pipe_side, pump_side) = tokio::io::duplex(DUPLEX_BUF);
            let (itx, irx) = mpsc::unbounded_channel();
            session.streams.insert(id, itx);
            HttpServer::spawn_http1_connection(
                Arc::clone(pipe_ctx),
                client_addr,
                crate::utils::tcp_stream::HttpStream::from_duplex_stream(pipe_side),
            );
            let wq = session.wq.clone();
            let streams = Arc::clone(session);
            tokio::spawn(stream_pump(id, pump_side, irx, wq, streams));
        }
        FLAG_DATA | FLAG_END | FLAG_CANCEL => session.route_inbound(bytes),
        _ => {}
    }
}

/// 并发超限拒流：直写 503 响应字节（DATA 帧）+ END 帧，hub 侧按 CL 收满
/// 组装响应；本流不经管线（agent 不登记流表，DATA 已在拒流会话发出）。
fn reject_stream_over_limit(session: &Arc<AgentSession>, id: u64) {
    let body = "Too Many Concurrent Tunnel Streams";
    let resp = format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = session
        .wq
        .send(SessionWrite::Frame(encode_frame(id, FLAG_DATA, resp.as_bytes())));
    let _ = session
        .wq
        .send(SessionWrite::Frame(encode_frame(id, FLAG_END, &[])));
}

/// agent 侧单流双向泵：入站帧 → duplex 写半（请求方向），duplex 读半 →
/// DATA 帧回 hub（响应方向）。管线关流（响应完成）发 END；hub CANCEL 整流
/// 中止。
async fn stream_pump(
    id: u64,
    pump_side: tokio::io::DuplexStream,
    mut irx: mpsc::UnboundedReceiver<StreamIn>,
    wq: mpsc::UnboundedSender<SessionWrite>,
    session: Arc<AgentSession>,
) {
    let (mut pipe_read, mut pipe_write) = tokio::io::split(pump_side);
    let mut buf = vec![0u8; 16 * 1024];
    let mut write_closed = false;
    loop {
        tokio::select! {
            f = irx.recv(), if !write_closed => match f {
                Some(StreamIn::Data(chunk)) => {
                    if pipe_write.write_all(&chunk).await.is_err() {
                        write_closed = true;
                    }
                }
                Some(StreamIn::End) => {
                    // hub 请求发送完毕：关写半，管线收 EOF 处理请求
                    write_closed = true;
                    let _ = pipe_write.shutdown().await;
                }
                Some(StreamIn::Cancel) => {
                    // hub 侧放弃该流（转发失败/外部客户端断开）：整流中止停泵
                    eprintln!("[potato] tunnel peer cancelled (stream {id})");
                    break;
                }
                None => break,
            },
            r = pipe_read.read(&mut buf) => match r {
                Ok(0) => {
                    // 管线关流：响应回传完成
                    let _ = wq.send(SessionWrite::Frame(encode_frame(id, FLAG_END, &[])));
                    break;
                }
                Ok(n) => {
                    for chunk in buf[..n].chunks(DATA_FRAME_CAP) {
                        if wq.send(SessionWrite::Frame(encode_frame(id, FLAG_DATA, chunk))).is_err() {
                            break;
                        }
                    }
                }
                Err(_) => {
                    let _ = wq.send(SessionWrite::Frame(encode_frame(id, FLAG_END, &[])));
                    break;
                }
            }
        }
    }
    session.streams.remove(&id);
    session.active.fetch_sub(1, Ordering::AcqRel);
}

// ── 单测 ──

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncRead;

    /// 定长分包读源（模拟 TCP 分包：半帧/粘帧场景）
    struct SplitReader {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
    }
    impl AsyncRead for SplitReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.pos >= self.data.len() {
                return Poll::Ready(Ok(()));
            }
            let n = self
                .chunk
                .min(buf.remaining())
                .min(self.data.len() - self.pos);
            buf.put_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn frame_roundtrip() {
        let f = encode_frame(0x0102030405060708, FLAG_DATA, b"hello");
        assert_eq!(f.len(), 9 + 5);
        let (id, flag, payload) = decode_frame(&f).unwrap();
        assert_eq!(id, 0x0102030405060708);
        assert_eq!(flag, FLAG_DATA);
        assert_eq!(payload, b"hello");
        // 不足帧头
        assert!(decode_frame(&f[..8]).is_none());
        // 空载荷帧
        let empty_frame = encode_frame(7, FLAG_END, &[]);
        let (id, flag, payload) = decode_frame(&empty_frame).unwrap();
        assert_eq!((id, flag), (7, FLAG_END));
        assert!(payload.is_empty());
    }

    #[tokio::test]
    async fn stream_small_reads_consume_whole_frames() {
        // 回归（2026-12-14 冒烟实测）：hub 读响应头按 1 字节轮询，流读侧
        // 曾按「一帧一出账、超读缓冲即丢」导致帧内字节截断（234 字节响应
        // 被读成 1 字节 + 233 丢弃）。内部字节缓冲后，任意小读方必须无损
        // 消费整帧。
        let (session, _wq_rx) = AgentSession::new("t".to_string());
        let (tx, rx) = mpsc::unbounded_channel();
        let payload: Vec<u8> = (0..234u32).map(|i| (i % 251) as u8).collect();
        tx.send(StreamIn::Data(payload.clone())).unwrap();
        tx.send(StreamIn::End).unwrap();
        session.streams.insert(7, tx);
        let mut stream = TunnelStream {
            id: 7,
            session: Arc::clone(&session),
            rx,
            buf: Vec::new(),
            eof: false,
            finished: false,
        };
        // 1 字节一读，直至 EOF。
        let mut got = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = stream.read(&mut byte).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&byte[..n]);
        }
        assert_eq!(got, payload);
        // 大缓冲一次读空多帧 + EOF 亦然。
        let (tx2, rx2) = mpsc::unbounded_channel();
        tx2.send(StreamIn::Data(b"abc".to_vec())).unwrap();
        tx2.send(StreamIn::Data(b"def".to_vec())).unwrap();
        tx2.send(StreamIn::End).unwrap();
        session.streams.insert(8, tx2);
        let mut stream2 = TunnelStream {
            id: 8,
            session: Arc::clone(&session),
            rx: rx2,
            buf: Vec::new(),
            eof: false,
            finished: false,
        };
        let mut out = Vec::new();
        stream2.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"abcdef".to_vec());
    }

    #[tokio::test]
    async fn chunked_decode_half_frames() {
        // 半帧分包（每读 3 字节）：size 行、块体、终块、trailer 全覆盖
        let raw = b"5;ext=1\r\nhello\r\n3\r\nabc\r\n0\r\nX-T: v\r\n\r\n";
        let mut src = SplitReader { data: raw.to_vec(), pos: 0, chunk: 3 };
        let (tx, mut rx) = mpsc::channel(16);
        let handle = tokio::spawn(async move {
            let mut out: Vec<Vec<u8>> = Vec::new();
            while let Some(c) = rx.recv().await {
                out.push(c);
            }
            out
        });
        pump_chunked(&mut src, &tx).await.unwrap();
        drop(tx);
        let out = handle.await.unwrap();
        // 直泵语义：按读分段转发（半帧分包 → 块体拆条），字节流拼接无损
        let joined: Vec<u8> = out.concat();
        assert_eq!(joined, b"helloabc".to_vec());
        assert!(out.len() >= 2, "expected multiple forwarded segments");
    }

    #[tokio::test]
    async fn chunked_decode_bad_size_errors() {
        let raw = b"zz\r\nhello\r\n";
        let mut src = SplitReader { data: raw.to_vec(), pos: 0, chunk: 64 };
        let (tx, _rx) = mpsc::channel(16);
        assert!(pump_chunked(&mut src, &tx).await.is_err());
    }

    #[test]
    fn tunnel_addr_parse() {
        let (url, token, name) =
            parse_tunnel_addr("ws://cloud.example:8443/ws?token=abc&name=n1").unwrap();
        assert_eq!(url, "ws://cloud.example:8443/ws?token=abc&name=n1");
        assert_eq!(token, "abc");
        assert_eq!(name, "n1");
        // 缺 token 报错
        assert!(parse_tunnel_addr("ws://cloud/ws").is_err());
        // 非 ws 地址报错
        assert!(parse_tunnel_addr("127.0.0.1:8080").is_err());
        // name 缺省
        let (_, _, name) = parse_tunnel_addr("wss://c/ws?token=t").unwrap();
        assert_eq!(name, "agent");
    }

    #[test]
    fn registry_routes_and_matching() {
        let registry = build_tunnel_registry(|t| {
            t.route("tok-a", "/v1");
            t.route("tok-b", "/");
            t.route("tok-c", "/v1/deep");
        });
        let prefixes = registry.declared_prefixes();
        assert_eq!(prefixes.len(), 3);
        // 最长前缀优先
        assert_eq!(registry.match_route("/v1/deep/x").unwrap().0, "tok-c");
        assert_eq!(registry.match_route("/v1/chat").unwrap().0, "tok-a");
        assert_eq!(registry.match_route("/other").unwrap().0, "tok-b");
        // 边界：/v11 不命中 /v1（命中根 tok-b）
        assert_eq!(registry.match_route("/v11x").unwrap().0, "tok-b");
        // 未知 token 路由表查不到返回 None 的路径不存在（根兜底）
        assert!(registry.match_route("").is_some());
    }

    #[test]
    fn serialize_request_basic() {
        let mut req = HttpRequest::new();
        req.method = crate::full::HttpMethod::POST;
        req.url_path = "/v1/chat".into();
        req.url_query_raw = Some("a=1&b=2".into());
        req.headers.insert("Host".into(), "hub.example".into());
        req.headers
            .insert("Content-Type".into(), "application/json".into());
        req.headers.insert("Connection".into(), "keep-alive".into());
        req.body = "hello".into();
        let bytes = serialize_request(&req);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("POST /v1/chat?a=1&b=2 HTTP/1.1\r\n"));
        assert!(text.contains("Host: hub.example\r\n"));
        assert!(text.contains("Content-Type: application/json\r\n"));
        assert!(text.contains("Content-Length: 5\r\n"));
        // hop-by-hop 头剥除
        assert!(!text.contains("Connection:"));
        assert!(text.ends_with("\r\n\r\nhello"));
    }
}
