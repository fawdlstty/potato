//! RTMP 独立 TCP 监听（非 HTTP path 体系，端口即挂载点）。
//!
//! 形态：类型化三件套 [`RtmpServer`]（`new` / `configure` /
//! `shutdown_signal` / `set_shutdown_grace` / `serve`）——bind + accept
//! 循环 + 每连接一个 tokio 任务，select shutdown 信号；退出时广播排空
//! 信号（连接读循环随即收尾），等待至多 grace 时长后强制终止残留连接。
//! 旧 [`serve`] / [`serve_with_config`] 自由函数保留为 deprecated 薄别名
//! 转发 [`RtmpServer::serve`]。连接内部分工：
//! - 读循环：带 read timeout 地读字节 → [`RtmpSession::handle_bytes`]
//!   （协议核，含握手）→ 事件驱动 hub publish/subscribe 等 async 裁决 →
//!   `take_output` 写出；
//! - 写任务：独占写半部，从 mpsc 通道排空响应字节（订阅泵与主循环共用
//!   该通道，避免双任务直写 socket）；
//! - 播放泵：play 获准后 spawn，`wait_tracks` → 循环 `recv` →
//!   `play_packet` 编码（每轨首包前自动带序列头）→ 出流通道；发布者下线
//!   时发 StreamEof user control 后结束。
//!
//! 限制：max_connections 用连接任务表守护（超限直接断）；解析错误一律
//! Err 断连；读超时（默认 30s 无数据）断开。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::session::{PublishOutcome, RtmpSession, SessionEvent};
use crate::media::{
    CodecConfig, MediaHub, MediaProtocol, MediaRequest, Publisher, Subscriber, TrackInfo,
    TrackKind,
};

/// 每连接出流通道容量（响应字节块；慢对端灌满即背压主循环）
const OUT_CHANNEL_CAPACITY: usize = 64;
/// 读缓冲大小（单次 read；大消息经多轮读取在协议核内重组）
const READ_BUFFER_SIZE: usize = 16 * 1024;
/// 播放泵起流前轨道表就绪等待（发布早期 add_track 未完成时兜底）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// RTMP 服务器配置（[`RtmpServer::configure`] 的回调入参）
#[derive(Clone, Debug)]
pub struct RtmpConfig {
    /// 读超时（秒；无数据超时断开）
    pub read_timeout_secs: u64,
    /// 最大并发连接数（超限直接断）
    pub max_connections: usize,
    /// 允许对端宣告的 chunk size 上限（同时也是会话协议核默认上限）
    pub max_chunk_size: u32,
    /// 单条消息长度上限（超限断连）
    pub max_message_size: usize,
    /// 推流鉴权便捷开关：true 时推流（publish）必须携带合法鉴权参数——
    /// URL 签名 `auth=...`（[`crate::media::verify_url`] 按 [`auth_secret`]
    /// 校验；签名 message = `"{expire:x}:{path}"`，path 为 "app/stream"，
    /// 不绑 IP），缺参/签名不符按 403、过期按 410 语义拒绝。与 hub 级
    /// `publish_auth` 钩子并存：先本便捷校验后 hub 裁决。拉流（play）不经
    /// 本开关，鉴权走 hub 的 `play_auth` 钩子。
    pub require_publish_auth: bool,
    /// URL 签名密钥（nginx secure_link 语义，[`crate::media::sign_url`]
    /// 签发）；`require_publish_auth = true` 时必须配置，否则
    /// [`RtmpServer::serve`] 启动即报错
    pub auth_secret: Option<String>,
}

impl Default for RtmpConfig {
    fn default() -> Self {
        Self {
            read_timeout_secs: 30,
            max_connections: 1024,
            max_chunk_size: 4096,
            max_message_size: 16 * 1024 * 1024,
            require_publish_auth: false,
            auth_secret: None,
        }
    }
}

/// 旧配置名（deprecated 薄别名，引导迁移至 [`RtmpConfig`]）
#[deprecated(note = "renamed to `RtmpConfig`")]
pub type RtmpServerConfig = RtmpConfig;

/// RTMP 类型化服务器三件套（`new` / `configure` / `shutdown_signal` /
/// `set_shutdown_grace` / `serve`）：独立 TCP 监听 + 优雅关闭——收到
/// shutdown 信号即停止 accept、广播排空信号让已连连接走统一收尾路径
/// （断播放泵、发布句柄 Drop 流下线、关写通道），等待至多 grace 时长后
/// 强制终止残留连接。生命周期方法形态与 [`crate::HttpServer`] 对齐。
pub struct RtmpServer {
    addr: String,
    config: RtmpConfig,
    shutdown_signal: Option<oneshot::Receiver<()>>,
    shutdown_grace: Duration,
    serving: bool,
}

impl RtmpServer {
    /// 新建 RTMP 服务器（默认配置：读超时 30s / 最大连接 1024 / chunk
    /// 上限 4096 / 消息上限 16MB / 推流鉴权关 / 排空上限 30s）
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            config: RtmpConfig::default(),
            shutdown_signal: None,
            shutdown_grace: Duration::from_secs(30),
            serving: false,
        }
    }

    /// 配置（收 Fn 可重复调，与 [`crate::HttpServer::configure`] 同构）；
    /// serving 中不可改
    pub fn configure(&mut self, callback: impl Fn(&mut RtmpConfig)) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server configuration cannot be changed while serving");
        }
        callback(&mut self.config);
        Ok(())
    }

    /// 注册一次性 shutdown 信号（对齐 [`crate::HttpServer::shutdown_signal`]：
    /// 重复注册报错）；`serve` 收到信号后进入 grace 排空并正常返回
    pub fn shutdown_signal(&mut self) -> anyhow::Result<oneshot::Sender<()>> {
        if self.shutdown_signal.is_some() {
            anyhow::bail!("signal already set");
        }
        let (tx, rx) = oneshot::channel();
        self.shutdown_signal = Some(rx);
        Ok(tx)
    }

    /// 设置优雅关闭排空等待上限（超时强制终止残留连接）
    pub fn set_shutdown_grace(&mut self, grace: Duration) {
        self.shutdown_grace = grace;
    }

    /// bind + accept 循环 + select shutdown 信号，bind 失败返回 Err；注册
    /// shutdown 信号时退出即正常返回（排空已连连接），否则永不返回。
    /// 媒体流衔接进程媒体总线单例（同进程 #[http_live]/RTSP/MoQ 自动互通）。
    pub async fn serve(&mut self) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server is already serving");
        }
        let hub = crate::media::hub::bus();
        // 便捷鉴权一致性：开关开启而无 secret，启动即报错（而非运行期静默放行）
        if self.config.require_publish_auth && self.config.auth_secret.is_none() {
            anyhow::bail!("require_publish_auth is enabled but auth_secret is not configured");
        }
        let listener = TcpListener::bind(&self.addr).await?;
        self.serving = true;
        let shutdown = self.shutdown_signal.take();
        let grace = self.shutdown_grace;
        let config = self.config.clone();
        // 连接任务表（id → JoinHandle）：max_connections 计数 + 排空时统一收尸
        let conns = Arc::new(Mutex::new(HashMap::<u64, JoinHandle<()>>::new()));
        let (drain_tx, drain_rx) = watch::channel(false);
        // shutdown 臂：无信号永久挂起（accept 循环永不返回语义）；oneshot
        // 的 Future 只实现于 owned Receiver，故一次性 move 进独立 future
        let mut shutdown_fut = std::pin::pin!(async move {
            match shutdown {
                Some(rx) => {
                    let _ = rx.await;
                }
                None => std::future::pending::<()>().await,
            }
        });
        let mut next_conn_id = 0u64;
        loop {
            let accept = listener.accept();
            tokio::select! {
                biased;
                _ = &mut shutdown_fut => break,
                pair = accept => match pair {
                    Ok((stream, peer)) => {
                        if lock_table(&conns).len() >= config.max_connections {
                            // 超限直接断（不读不写，对端表现为连接立即关闭）
                            drop(stream);
                            continue;
                        }
                        let id = next_conn_id;
                        next_conn_id += 1;
                        let hub = hub.clone();
                        let config = config.clone();
                        let drain_rx = drain_rx.clone();
                        let table = Arc::clone(&conns);
                        let handle = tokio::spawn(async move {
                            let _guard = ConnGuard { id, table };
                            handle_connection(stream, peer, hub, config, drain_rx).await;
                        });
                        // spawn 与 insert 之间任务若已跑完（极端时序），
                        // 排空时对已完成句柄 await 同样立即返回，无死等风险
                        lock_table(&conns).insert(id, handle);
                    }
                    Err(_) => continue,
                },
            }
        }

        // ---- 优雅排空：广播 drain（各连接读循环随即收尾），等待至多
        // grace 后强制终止残留任务 ----
        let _ = drain_tx.send(true);
        drop(listener);
        let mut handles: Vec<JoinHandle<()>> = {
            let mut table = lock_table(&conns);
            table.drain().map(|(_, h)| h).collect()
        };
        if !handles.is_empty() {
            let wait = async {
                for h in handles.iter_mut() {
                    let _ = h.await;
                }
            };
            let _ = tokio::time::timeout(grace, wait).await;
            // 超时未排空的残留连接强制终止（尽力优雅的兜底）
            for h in handles {
                h.abort();
            }
        }
        self.serving = false;
        Ok(())
    }
}

/// 连接任务表锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的
/// 表操作）
type ConnTable = HashMap<u64, JoinHandle<()>>;

fn lock_table(table: &Mutex<ConnTable>) -> MutexGuard<'_, ConnTable> {
    table.lock().unwrap_or_else(|p| p.into_inner())
}

/// 连接计数守护（任务结束自动自摘出表）
struct ConnGuard {
    id: u64,
    table: Arc<Mutex<ConnTable>>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        lock_table(&self.table).remove(&self.id);
    }
}

/// 事件处理控制流：Continue = 继续；Close = 发完待写响应后断连
enum Control {
    Continue,
    Close,
}

/// RTMP 独立 TCP 监听（旧自由函数形态，deprecated 薄别名）：转发
/// [`RtmpServer::serve`]，引导迁移至类型化三件套 `RtmpServer::new(addr)`
/// + `serve()`。
#[deprecated(note = "use `RtmpServer::new(addr).serve()` instead")]
pub async fn serve(addr: &str) -> anyhow::Result<()> {
    RtmpServer::new(addr).serve().await
}

/// 带配置形态的 RTMP 独立 TCP 监听（旧自由函数形态，deprecated 薄别名）：
/// 转发 [`RtmpServer::serve`]，引导迁移至 `RtmpServer::new(addr)` +
/// `configure`（收 Fn 可重复调，细粒度配置不再依赖自由函数传参）。
#[deprecated(note = "use `RtmpServer::new(addr)` + `configure` instead")]
pub async fn serve_with_config(addr: &str, config: RtmpConfig) -> anyhow::Result<()> {
    let mut server = RtmpServer::new(addr);
    server.config = config;
    server.serve().await
}

/// 每连接业务状态（协议核之外的 async 侧持有物）
struct ConnState {
    hub: MediaHub,
    /// 发布句柄（Drop 自动流下线；publish 获准后置位）
    publisher: Option<Publisher>,
    /// 本连接已注册轨道（publish_tag 的快照入参）
    tracks: Vec<TrackInfo>,
    /// 播放泵任务句柄（DeleteStream / 连接结束时 abort）
    pump: Option<JoinHandle<()>>,
    /// 出流通道（与主循环共用同一 socket 写任务）
    out_tx: mpsc::Sender<Vec<u8>>,
    /// 对端地址（hub 鉴权上下文用）
    remote: SocketAddr,
    /// 推流便捷鉴权密钥（require_publish_auth 开启时 Some；None = 跳过
    /// server 级校验，径走 hub 钩子）
    publish_auth_secret: Option<String>,
}

/// 单连接处理：读循环（select 排空信号）+ 事件泵 + 清理
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    hub: MediaHub,
    config: RtmpConfig,
    mut drain: watch::Receiver<bool>,
) {
    stream.set_nodelay(true).ok();
    let session = Arc::new(Mutex::new(RtmpSession::with_limits(
        Some(peer),
        config.max_chunk_size,
        config.max_message_size,
    )));
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_CHANNEL_CAPACITY);
    let (mut rd, mut wr) = tokio::io::split(stream);
    // 写任务：排空出流通道（主循环与播放泵共用）
    let writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut state = ConnState {
        hub,
        publisher: None,
        tracks: Vec::new(),
        pump: None,
        out_tx: out_tx.clone(),
        remote: peer,
        publish_auth_secret: if config.require_publish_auth {
            config.auth_secret
        } else {
            None
        },
    };
    let read_timeout = Duration::from_secs(config.read_timeout_secs.max(1));
    let mut buf = vec![0u8; READ_BUFFER_SIZE];
    loop {
        // server 优雅关闭广播到达即收尾（biased：drain 优先于读，排空
        // 不等对端下一个字节）；send(false) 理论不发生，同样按收尾处理
        let n = tokio::select! {
            biased;
            _ = drain.changed() => break,
            read = tokio::time::timeout(read_timeout, rd.read(&mut buf)) => {
                // 对端关闭 / IO 错误 / 读超时 → 断开
                match read {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => n,
                }
            }
        };
        let events = {
            let mut s = lock_session(&session);
            match s.handle_bytes(&buf[..n]) {
                Ok(events) => events,
                Err(_err) => {
                    // 解析错误一律断连（网络输入路径不做流内恢复）
                    break;
                }
            }
        };
        let mut close = false;
        for ev in events {
            match process_event(&mut state, &session, ev).await {
                Control::Continue => {}
                Control::Close => {
                    close = true;
                    break;
                }
            }
        }
        // 事件处理的响应字节统一在此写出（含拒绝 onStatus 后再断连）
        let out = lock_session(&session).take_output();
        if !out.is_empty() && out_tx.send(out).await.is_err() {
            break;
        }
        if close {
            break;
        }
    }
    // 清理：断播放泵；发布句柄 Drop（流下线）；sender 全关后写任务退出。
    // state 必须显式 drop——其中还持有克隆的 out_tx，不先关掉它，
    // 写任务的 recv() 永远见不到通道关闭，writer.await 即死锁。
    if let Some(pump) = state.pump.take() {
        pump.abort();
    }
    drop(state);
    drop(out_tx);
    let _ = writer.await;
}

/// 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的编解码）
fn lock_session(session: &Mutex<RtmpSession>) -> MutexGuard<'_, RtmpSession> {
    session.lock().unwrap_or_else(|p| p.into_inner())
}

/// 事件处理：协议核事件 → async 业务裁决（hub publish/subscribe 等）
async fn process_event(
    state: &mut ConnState,
    session: &Arc<Mutex<RtmpSession>>,
    ev: SessionEvent,
) -> Control {
    match ev {
        SessionEvent::HandshakeDone => {
            // 握手响应与参数宣告已由协议核自动编码，无需处理
            Control::Continue
        }
        SessionEvent::Connect { transaction_id, .. } => {
            lock_session(session).respond_connect_result(transaction_id, true);
            Control::Continue
        }
        SessionEvent::CreateStream {
            transaction_id,
            stream_id,
        } => {
            lock_session(session).respond_create_stream_result(transaction_id, stream_id);
            Control::Continue
        }
        SessionEvent::Publish {
            path,
            url_params,
            transaction_id,
            stream_id,
            ..
        } => {
            let mut req = MediaRequest::publish(path, MediaProtocol::Rtmp);
            req.url_params = url_params;
            req.remote_addr = Some(state.remote);
            // server 便捷鉴权（URL 签名）先于 hub 钩子裁决；拒绝形态与
            // hub 拒绝分支一致：onStatus Rejected 后断连
            if let Some(secret) = state.publish_auth_secret.as_deref() {
                if let Err(rej) = crate::media::verify_url(&req.url_params, secret, &req.path, None)
                {
                    {
                        let mut s = lock_session(session);
                        s.respond_publish_status(
                            transaction_id,
                            "NetStream.Publish.Rejected",
                            &rej.reason,
                        );
                        s.close(&format!("publish rejected: {rej}"));
                    }
                    return Control::Close;
                }
            }
            match state.hub.push(&req).await {
                Ok(publisher) => {
                    {
                        let mut s = lock_session(session);
                        s.bind_stream(stream_id);
                        s.respond_publish_status(transaction_id, "NetStream.Publish.Start", "");
                    }
                    state.publisher = Some(publisher);
                    Control::Continue
                }
                Err(rej) => {
                    {
                        let mut s = lock_session(session);
                        s.respond_publish_status(
                            transaction_id,
                            "NetStream.Publish.Rejected",
                            &rej.reason,
                        );
                        s.close(&format!("publish rejected: {rej}"));
                    }
                    Control::Close
                }
            }
        }
        SessionEvent::Play {
            path,
            url_params,
            transaction_id,
            stream_id,
            ..
        } => {
            let mut req = MediaRequest::play(path, MediaProtocol::Rtmp);
            req.url_params = url_params;
            req.remote_addr = Some(state.remote);
            match state.hub.subscribe(&req).await {
                Ok(sub) => {
                    {
                        let mut s = lock_session(session);
                        s.bind_stream(stream_id);
                        s.respond_play_status(transaction_id, "NetStream.Play.Reset", "");
                        s.respond_play_status(transaction_id, "NetStream.Play.Start", "");
                        s.send_rtmp_sample_access();
                    }
                    state.pump =
                        Some(spawn_play_pump(sub, Arc::clone(session), state.out_tx.clone()));
                    Control::Continue
                }
                Err(rej) => {
                    {
                        let mut s = lock_session(session);
                        s.respond_play_status(transaction_id, "NetStream.Play.Rejected", &rej.reason);
                        s.close(&format!("play rejected: {rej}"));
                    }
                    Control::Close
                }
            }
        }
        SessionEvent::MediaData { tag } => {
            // 锁 guard 必须先出作用域再处理 Err——match scrutinee 的临时
            // guard 活到 match 结束，Err 分支内二次 lock_session 即 std
            // Mutex 非重入死锁（占死线程，runtime 全停）
            let outcome = {
                let mut s = lock_session(session);
                s.publish_tag(&tag, &state.tracks)
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    // 媒体载荷违例（帧先于序列头 / 未知 codec）→ 断连
                    let mut s = lock_session(session);
                    s.close(&format!("media demux failed: {err}"));
                    return Control::Close;
                }
            };
            match outcome {
                PublishOutcome::VideoSequenceHeader(config, codec) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        let track_id = publisher
                            .add_track(CodecConfig {
                                kind: TrackKind::Video,
                                codec,
                                config: config.clone(),
                            })
                            .await;
                        state.tracks.push(TrackInfo {
                            track_id,
                            kind: TrackKind::Video,
                            codec,
                            config,
                        });
                    }
                }
                PublishOutcome::AudioSequenceHeader(config, codec) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        let track_id = publisher
                            .add_track(CodecConfig {
                                kind: TrackKind::Audio,
                                codec,
                                config: config.clone(),
                            })
                            .await;
                        state.tracks.push(TrackInfo {
                            track_id,
                            kind: TrackKind::Audio,
                            codec,
                            config,
                        });
                    }
                }
                PublishOutcome::Packet(packet) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        publisher.send(packet).await;
                    }
                }
                PublishOutcome::Ignored => {}
            }
            Control::Continue
        }
        SessionEvent::DeleteStream { .. } => {
            // 下线发布者（Drop 记入断连窗口）+ 断播放泵 + 清轨道快照
            if let Some(pump) = state.pump.take() {
                pump.abort();
            }
            state.tracks.clear();
            state.publisher.take();
            Control::Continue
        }
        SessionEvent::PeerBytesRead { .. } => {
            // 对端读计数观测点（发送侧流控 TODO，暂不处理）
            Control::Continue
        }
        SessionEvent::CloseConnection(reason) => {
            let mut s = lock_session(session);
            s.close(&reason);
            Control::Close
        }
    }
}

/// 播放泵：wait_tracks → 循环 recv → play_packet（每轨首包前自动带序列
/// 头）→ 出流通道。发布者下线 / 被踢（recv None）时发 StreamEof user
/// control 后结束；连接结束时由主循环 abort。
fn spawn_play_pump(
    mut sub: Subscriber,
    session: Arc<Mutex<RtmpSession>>,
    out_tx: mpsc::Sender<Vec<u8>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            // 轨道表超时（发布者一直未注册轨道）：直接结束流
            let bytes = {
                let mut s = lock_session(&session);
                s.send_stream_eof();
                s.take_output()
            };
            let _ = out_tx.send(bytes).await;
            return;
        }
        let tracks = sub.tracks();
        loop {
            match sub.recv().await {
                Some(packet) => {
                    let bytes = {
                        let mut s = lock_session(&session);
                        if s.play_packet(&packet, &tracks).is_err() {
                            break;
                        }
                        s.take_output()
                    };
                    if !bytes.is_empty() && out_tx.send(bytes).await.is_err() {
                        break;
                    }
                }
                None => {
                    // 发布者下线 / 被踢 / 通道断开：StreamEof 后结束
                    let bytes = {
                        let mut s = lock_session(&session);
                        s.send_stream_eof();
                        s.take_output()
                    };
                    let _ = out_tx.send(bytes).await;
                    break;
                }
            }
        }
    })
}
