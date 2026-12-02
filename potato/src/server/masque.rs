//! RFC 9298 CONNECT-UDP 与 RFC 9486 CONNECT-IP 的跨传输共享件。
//!
//! 三个 HTTP 传输的承载形态：
//! - **h3**：扩展 CONNECT（`:protocol`）+ HTTP 数据报（QUIC DATAGRAM 帧，
//!   RFC 9297 §2.1）承载载荷，控制 capsule 走 CONNECT 流（RFC 9484 §7）；
//! - **h2**：扩展 CONNECT + CONNECT 流上的 DATAGRAM capsule（RFC 9297 §4.4，
//!   Capsule Value = Context ID + 载荷，无 Quarter Stream ID 字段）；
//! - **h1**：普通 CONNECT + `Capsule-Protocol: 1` 响应头 + 同款 capsule
//!   隧道（RFC 9298 §4）。
//!
//! 会话类型对三传输统一表面：[`ConnectUdpSession`]（UDP 数据报收发 +
//! [`ConnectUdpSession::pump_to_udp`] 泵）、[`ConnectIpSession`]（IP 包 +
//! 控制 capsule 收发）。h3 侧 CONNECT-IP 受 h3 0.0.8 `:protocol` 白名单
//! （仅放行 webtransport/connect-udp，见 ext.rs `Protocol::from_str`）
//! 阻塞，分发臂已就位待上游放行；h1/h2 侧本期可用。

use crate::HttpRequest;
use anyhow::Result;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use super::{PipeContext, PipeContextItem};

#[cfg(feature = "http3")]
use quinn::Connection;

use crate::utils::capsule::{
    decode_datagram_capsule_value, encode_datagram_capsule, CapsuleDecoder, CapsuleError,
    CapsuleFrame,
};
use crate::utils::tcp_stream::HttpStream;

/// capsule 单帧长度上限（防恶意 Length 声明撑爆内存；UDP/IP 数据报上限
/// 65535，控制 capsule 通常远小，256KiB 足够宽裕且有界）。
pub(crate) const CAPSULE_MAX_FRAME: usize = 256 * 1024;

/// 扩展 CONNECT 的 `:protocol` 值分类（小型匹配表）。新增扩展协议在此加行
/// 即可接入分发；RFC 9220（websocket over h3）预留
/// [`ExtendedConnectKind::WebSocket`] 注册点，处理通道尚未实现（当前显式
/// 501）。
pub(crate) enum ExtendedConnectKind {
    WebTransport,
    ConnectUdp,
    WebSocket,
    ConnectIp,
}

/// `:protocol` 值分类。`connect-ip` 形态在 h3 侧当前被上游白名单拒绝
/// （请求在库层即 H3_MESSAGE_ERROR），分类臂保留待上游放行后生效。
pub(crate) fn classify_extended_connect(protocol: &str) -> Option<ExtendedConnectKind> {
    match protocol {
        "webtransport" => Some(ExtendedConnectKind::WebTransport),
        "connect-udp" => Some(ExtendedConnectKind::ConnectUdp),
        "websocket" => Some(ExtendedConnectKind::WebSocket),
        "connect-ip" => Some(ExtendedConnectKind::ConnectIp),
        _ => None,
    }
}

/// 提取扩展 CONNECT 的 `:protocol` 值。双通道：headers 字面量（qpack 按字面
/// 编码的形态）与 h3 扩展对象（h3 0.0.8 服务端组装请求时把
/// [`h3::ext::Protocol`] 放 extensions 而非 headers）。
#[cfg(feature = "http3")]
pub(crate) fn extract_protocol_pseudo(req_head: &http::Request<()>) -> Option<String> {
    if let Some(value) = req_head.headers().get(":protocol") {
        if let Ok(s) = value.to_str() {
            return Some(s.to_string());
        }
    }
    req_head
        .extensions()
        .get::<h3::ext::Protocol>()
        .map(|p| p.as_str().to_string())
}

/// 解析 CONNECT-UDP 目标地址。优先 RFC 9298 §3.4 的 `:path` well-known 模板
/// `/.well-known/masque/udp/{target_host}/{target_port}/`（IPv6 字面量的冒号
/// 必须转义为 `%3A`，此处还原）；不匹配模板时兼容旧 draft 的 `:authority`
/// 直接携带 `host:port` 形态。端口合法范围 1-65535。
pub(crate) fn parse_connect_udp_target(path: &str, authority: Option<&str>) -> Option<(String, u16)> {
    const WELL_KNOWN_PREFIX: &str = "/.well-known/masque/udp/";
    if let Some(rest) = path.strip_prefix(WELL_KNOWN_PREFIX) {
        let mut segments = rest.split('/');
        let (host_raw, port_raw) = (segments.next()?, segments.next()?);
        if host_raw.is_empty() {
            return None;
        }
        // RFC 9298 §3.4：target_host 中冒号转义 %3A，只做该字符还原
        let host = host_raw.replace("%3A", ":").replace("%3a", ":");
        let port = port_raw.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        return Some((host, port));
    }
    // 旧 draft 兼容：目标写在 :authority（host:port）
    let authority = authority?;
    let idx = authority.rfind(':')?;
    let host = &authority[..idx];
    let port = authority[idx + 1..].parse::<u16>().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

/// 按 URL 路径前缀匹配（与 webtransport 注册表同语义：全等或
/// `{prefix}/` 开头）取 CONNECT-UDP 会话处理器。
pub(crate) fn find_connect_udp_handler(
    items: &[PipeContextItem],
    path: &str,
) -> Option<Arc<ConnectUdpHandler>> {
    for item in items.iter() {
        if let PipeContextItem::ConnectUdp((cu_path, handler)) = item {
            if path == cu_path || path.starts_with(&format!("{cu_path}/")) {
                return Some(Arc::clone(handler));
            }
        }
    }
    None
}

/// 同 [`find_connect_udp_handler`]，CONNECT-IP 注册表。
pub(crate) fn find_connect_ip_handler(
    items: &[PipeContextItem],
    path: &str,
) -> Option<Arc<ConnectIpHandler>> {
    for item in items.iter() {
        if let PipeContextItem::ConnectIp((ci_path, handler)) = item {
            if path == ci_path || path.starts_with(&format!("{ci_path}/")) {
                return Some(Arc::clone(handler));
            }
        }
    }
    None
}

// ---------- capsule 隧道（h1/h2 流承载） ----------

/// h1/h2 CONNECT capsule 隧道：单 HTTP 流上的 capsule 帧双向收发。内部
/// Arc + 互斥体支持 send/recv 并发调用（跨任务会话循环），锁开销仅落在
/// capsule 会话路径，常规请求零接触。
///
/// 流所有权：h2 路径为独占流（`from_h2_stream` 产物包 Arc），h1 路径复用
/// 升级分支附着的服务端共享 Arc（连接循环持同款引用直至 break，与
/// websocket 升级同构），故统一以 `Arc<Mutex<HttpStream>>` 承载。
pub(crate) struct CapsuleTunnel {
    state: Arc<tokio::sync::Mutex<TunnelState>>,
}

struct TunnelState {
    stream: Arc<tokio::sync::Mutex<HttpStream>>,
    decoder: CapsuleDecoder,
}

impl CapsuleTunnel {
    /// 独占流形态（h2 `from_h2_stream` 产物）。
    pub fn new(stream: HttpStream) -> Self {
        Self::from_shared(Arc::new(tokio::sync::Mutex::new(stream)))
    }

    /// 服务端共享流形态（h1 升级分支附着的 `req.stream` Arc）。
    pub fn from_shared(stream: Arc<tokio::sync::Mutex<HttpStream>>) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(TunnelState {
                stream,
                decoder: CapsuleDecoder::new(CAPSULE_MAX_FRAME),
            })),
        }
    }

    /// 发送一个 capsule 帧（编码 + 写出 + 冲刷）。
    pub async fn send_capsule(&self, frame: &CapsuleFrame) -> Result<()> {
        let st = self.state.lock().await;
        let mut stream = st.stream.lock().await;
        stream.write_all(&frame.encode()).await?;
        stream.flush().await?;
        Ok(())
    }

    /// 接收下一个 capsule 帧。跨读取凑帧（残余留解码器缓冲），流在帧中间
    /// EOF 或 capsule 帧超限即 Err。
    pub async fn recv_capsule(&self) -> Result<CapsuleFrame> {
        let mut st = self.state.lock().await;
        Self::recv_capsule_locked(&mut st).await
    }

    /// [`recv_capsule`](Self::recv_capsule) 的已锁内变量（供会话状态机
    /// 复用同一把外层锁，避免嵌套锁序问题；内层流锁仅在 IO 时短暂持有，
    /// 无锁环）。
    async fn recv_capsule_locked(st: &mut TunnelState) -> Result<CapsuleFrame> {
        loop {
            if let Some(frame) = st.decoder.next_frame().map_err(capsule_err)? {
                return Ok(frame);
            }
            let mut buf = [0u8; 16384];
            let n = {
                let mut stream = st.stream.lock().await;
                stream.read(&mut buf).await?
            };
            if n == 0 {
                return Err(anyhow::anyhow!("capsule tunnel closed mid-frame"));
            }
            st.decoder.extend(&buf[..n]);
        }
    }

    /// 接收下一个 DATAGRAM capsule（Context ID 0）载荷：未知 capsule 类型
    /// 与非零 Context 按 RFC 9297 §3.2/§4.4 静默跳过，直到取到数据载荷或
    /// 流结束。
    async fn recv_datagram_locked(st: &mut TunnelState) -> Result<Vec<u8>> {
        loop {
            let frame = Self::recv_capsule_locked(st).await?;
            if frame.ty == crate::utils::capsule::types::DATAGRAM {
                match decode_datagram_capsule_value(&frame.payload).map_err(capsule_err)? {
                    Some(payload) => return Ok(payload),
                    // 未知 Context ID：静默跳过
                    None => continue,
                }
            }
            // 未知/其他类型 capsule：静默跳过（RFC 9297 §3.2）
        }
    }
}

/// [`CapsuleError`] 统一 anyhow 化。
fn capsule_err(e: CapsuleError) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

// ---------- CONNECT-UDP 会话（RFC 9298） ----------

/// RFC 9298 MASQUE CONNECT-UDP 会话：h3 扩展 CONNECT（HTTP 数据报承载）或
/// h1/h2 capsule 隧道（DATAGRAM capsule 承载）双传输统一表面。
///
/// 低阶 [`ConnectUdpSession::recv_datagram`]/[`ConnectUdpSession::send_datagram`]
/// 自行处理拆装；高阶 [`ConnectUdpSession::pump_to_udp`] 自建 UDP socket 直连
/// 目标端点双向搬运，代理场景一行接好。会话存续期间 CONNECT 流保持开放
/// （请求流的关闭即会话结束信号）。
pub struct ConnectUdpSession {
    inner: ConnectUdpInner,
    target_host: String,
    target_port: u16,
    remote_addr: SocketAddr,
}

enum ConnectUdpInner {
    /// HTTP/3：QUIC DATAGRAM 帧（Quarter Stream ID + Context ID 0 封装）。
    #[cfg(feature = "http3")]
    H3 {
        conn: Connection,
        quarter_stream_id: u64,
    },
    /// h1/h2：CONNECT 流上的 DATAGRAM capsule。
    Stream { tunnel: CapsuleTunnel },
}

impl ConnectUdpSession {
    #[cfg(feature = "http3")]
    pub(crate) fn new_h3(
        connection: Connection,
        quarter_stream_id: u64,
        target_host: String,
        target_port: u16,
        remote_addr: SocketAddr,
    ) -> Self {
        Self {
            inner: ConnectUdpInner::H3 {
                conn: connection,
                quarter_stream_id,
            },
            target_host,
            target_port,
            remote_addr,
        }
    }

    pub(crate) fn new_stream(
        tunnel: CapsuleTunnel,
        target_host: String,
        target_port: u16,
        remote_addr: SocketAddr,
    ) -> Self {
        Self {
            inner: ConnectUdpInner::Stream { tunnel },
            target_host,
            target_port,
            remote_addr,
        }
    }

    /// 会话目标端点（IPv6 字面量为还原冒号后的裸地址形态）。
    pub fn target(&self) -> (&str, u16) {
        (&self.target_host, self.target_port)
    }

    /// 客户端地址。
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// 关联 CONNECT 流的 Quarter Stream ID（RFC 9297 §2.1，仅 h3 承载有
    /// 意义；h1/h2 capsule 形态无此字段返回 None）。
    pub fn quarter_stream_id(&self) -> Option<u64> {
        match &self.inner {
            #[cfg(feature = "http3")]
            ConnectUdpInner::H3 {
                quarter_stream_id, ..
            } => Some(*quarter_stream_id),
            ConnectUdpInner::Stream { .. } => None,
        }
    }

    /// 发送一个 UDP 数据报：h3 承载封装为 QUIC DATAGRAM 帧（Quarter Stream
    /// ID + Context ID 0），h1/h2 承载封装为 DATAGRAM capsule（Context ID
    /// 0）。`udp_payload` 允许为空。
    pub async fn send_datagram(&self, udp_payload: &[u8]) -> Result<()> {
        match &self.inner {
            #[cfg(feature = "http3")]
            ConnectUdpInner::H3 {
                conn,
                quarter_stream_id,
            } => {
                let frame = crate::utils::capsule::encode_h3_datagram(
                    *quarter_stream_id,
                    udp_payload,
                )
                .ok_or_else(|| anyhow::anyhow!("quarter stream id out of range"))?;
                conn.send_datagram(frame.into())
                    .map_err(|e| anyhow::anyhow!("Failed to send datagram: {e}"))?;
                Ok(())
            }
            ConnectUdpInner::Stream { tunnel } => {
                tunnel
                    .send_capsule(&encode_datagram_capsule(udp_payload))
                    .await
            }
        }
    }

    /// 接收一个 UDP 数据报。非本会话 Quarter Stream ID 与未知 Context ID 的
    /// 数据报按 RFC 9297 §2.1 / RFC 9298 §5 静默丢弃后继续等待；h1/h2 承载
    /// 下未知 capsule 类型同样静默跳过。
    pub async fn recv_datagram(&self) -> Result<Vec<u8>> {
        match &self.inner {
            #[cfg(feature = "http3")]
            ConnectUdpInner::H3 {
                conn,
                quarter_stream_id,
            } => {
                let quarter = *quarter_stream_id;
                loop {
                    let data = match conn.read_datagram().await {
                        Ok(data) => data,
                        Err(quinn::ConnectionError::ApplicationClosed(_))
                        | Err(quinn::ConnectionError::ConnectionClosed(_)) => {
                            return Err(anyhow::anyhow!("CONNECT-UDP session closed"));
                        }
                        Err(e) => {
                            return Err(anyhow::anyhow!("Failed to read datagram: {e}"))
                        }
                    };
                    match crate::utils::capsule::decode_h3_datagram(&data, quarter) {
                        Ok(Some(payload)) => return Ok(payload),
                        Ok(None) => continue,
                        Err(_) => return Err(anyhow::anyhow!("malformed HTTP/3 datagram")),
                    }
                }
            }
            ConnectUdpInner::Stream { tunnel } => {
                let mut st = tunnel.state.lock().await;
                CapsuleTunnel::recv_datagram_locked(&mut st).await
            }
        }
    }

    /// 高阶便捷通道：解析目标 UDP 端点建 socket，双向搬运直到任一侧结束
    /// （连接关闭 / UDP 出错）。任务生命周期挂在调用方 handler 上，
    /// handler 返回即整体结束。
    pub async fn pump_to_udp(&self) -> Result<()> {
        // 目标为 IPv6 时本机需绑 v6 出口，否则 connect 无从路由
        let bind_addr = match self.target_host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(_)) => "[::]:0",
            _ => "0.0.0.0:0",
        };
        let udp = tokio::net::UdpSocket::bind(bind_addr).await?;
        udp.connect((self.target_host.as_str(), self.target_port))
            .await?;

        #[cfg(feature = "http3")]
        if let ConnectUdpInner::H3 { conn, .. } = &self.inner {
            // h3 承载：quinn 连接级 datagram 队列由独立任务串行消费
            // （select 取消重建 future 可能吞掉已出队的 QUIC 数据报），经
            // channel 交还本循环。capsule 隧道形态的数据驻留解码器缓冲，
            // select 取消不丢数据，可直接 select。
            let (datagram_tx, mut datagram_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            let inner = conn.clone();
            let quarter = self.quarter_stream_id().unwrap_or(0);
            tokio::spawn(async move {
                loop {
                    match inner.read_datagram().await {
                        Ok(data) => {
                            match crate::utils::capsule::decode_h3_datagram(&data, quarter) {
                                Ok(Some(payload)) => {
                                    if datagram_tx.send(payload).await.is_err() {
                                        break;
                                    }
                                }
                                // 非本会话数据报 / 未知 Context ID：静默丢弃
                                Ok(None) => continue,
                                Err(_) => break,
                            }
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            loop {
                tokio::select! {
                    r = udp.recv(&mut buf) => match r {
                        Ok(n) => self.send_datagram(&buf[..n]).await?,
                        Err(e) => return Err(anyhow::anyhow!("UDP recv failed: {e}")),
                    },
                    r = datagram_rx.recv() => match r {
                        Some(payload) => {
                            if udp.send(&payload).await.is_err() {
                                return Err(anyhow::anyhow!("UDP send failed"));
                            }
                        }
                        // 读任务结束：会话通道断开
                        None => return Err(anyhow::anyhow!("CONNECT-UDP session closed")),
                    },
                }
            }
        } else {
            Self::pump_stream_variant(self, &udp).await
        }

        #[cfg(not(feature = "http3"))]
        Self::pump_stream_variant(self, &udp).await
    }

    /// capsule 隧道形态的泵循环（数据驻留解码器缓冲，select 取消安全）。
    async fn pump_stream_variant(session: &Self, udp: &tokio::net::UdpSocket) -> Result<()> {
        let mut buf = vec![0u8; 65535];
        loop {
            tokio::select! {
                r = udp.recv(&mut buf) => match r {
                    Ok(n) => session.send_datagram(&buf[..n]).await?,
                    Err(e) => return Err(anyhow::anyhow!("UDP recv failed: {e}")),
                },
                r = session.recv_datagram() => match r {
                    Ok(payload) => {
                        if udp.send(&payload).await.is_err() {
                            return Err(anyhow::anyhow!("UDP send failed"));
                        }
                    }
                    Err(_) => return Err(anyhow::anyhow!("CONNECT-UDP session closed")),
                },
            }
        }
    }
}

#[cfg(feature = "masque")]
pub type ConnectUdpHandler = Box<
    dyn Fn(ConnectUdpSession) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + Sync,
>;

// ---------- CONNECT-IP 会话（RFC 9486 / RFC 9484） ----------

/// CONNECT-IP 会话消息：IP 包（DATAGRAM/HTTP 数据报，Context ID 0）或
/// 控制 capsule（ADDRESS_ASSIGN / ADDRESS_REQUEST / ROUTE_ADVERTISEMENT，
/// RFC 9484 §7）。未知 capsule 类型按 RFC 9297 §3.2 静默跳过不上抛。
#[derive(Debug)]
pub enum ConnectIpMessage {
    /// 一个 IP 包（可能是空载荷，协议允许）。
    IpPacket(Vec<u8>),
    /// 一个控制 capsule（类型见 [`crate::utils::capsule::types`] 常量）。
    Capsule(CapsuleFrame),
}

/// RFC 9486 MASQUE CONNECT-IP 会话：IP 层代理（VPN 形态）的载荷收发表面。
/// IP 包走 DATAGRAM capsule（h1/h2）或 HTTP 数据报（h3），控制 capsule 走
/// CONNECT 流。TUN 设备对接与地址协商语义由调用方 handler 承担（编解码
/// 助手见 [`crate::utils::capsule::AddressItem`]）。
pub struct ConnectIpSession {
    state: Arc<tokio::sync::Mutex<ConnectIpState>>,
    remote_addr: SocketAddr,
}

enum ConnectIpState {
    /// HTTP/3：载荷走 QUIC DATAGRAM 帧，控制 capsule 经分发层泵出的
    /// channel（CONNECT 流收发半部由 http3 分发的后台任务持有）。
    #[cfg(feature = "http3")]
    H3 {
        conn: Connection,
        quarter_stream_id: u64,
        ctrl_rx: tokio::sync::mpsc::Receiver<CapsuleFrame>,
        ctrl_tx: tokio::sync::mpsc::Sender<CapsuleFrame>,
    },
    /// h1/h2：载荷与控制 capsule 同走 CONNECT 流，按 capsule 类型分流。
    Stream { tunnel: CapsuleTunnel },
}

impl ConnectIpSession {
    #[cfg(feature = "http3")]
    pub(crate) fn new_h3(
        connection: Connection,
        quarter_stream_id: u64,
        ctrl_rx: tokio::sync::mpsc::Receiver<CapsuleFrame>,
        ctrl_tx: tokio::sync::mpsc::Sender<CapsuleFrame>,
        remote_addr: SocketAddr,
    ) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(ConnectIpState::H3 {
                conn: connection,
                quarter_stream_id,
                ctrl_rx,
                ctrl_tx,
            })),
            remote_addr,
        }
    }

    pub(crate) fn new_stream(tunnel: CapsuleTunnel, remote_addr: SocketAddr) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(ConnectIpState::Stream { tunnel })),
            remote_addr,
        }
    }

    /// 客户端地址。
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// 接收下一条消息（IP 包或控制 capsule）。h3 承载下同时监听数据报与
    /// CONNECT 流控制 capsule；h1/h2 承载下按 capsule 类型分流，未知类型
    /// 静默跳过。
    pub async fn recv(&self) -> Result<ConnectIpMessage> {
        let mut st = self.state.lock().await;
        match &mut *st {
            #[cfg(feature = "http3")]
            ConnectIpState::H3 {
                conn,
                quarter_stream_id,
                ctrl_rx,
                ..
            } => {
                let quarter = *quarter_stream_id;
                loop {
                    tokio::select! {
                        r = conn.read_datagram() => match r {
                            Ok(data) => match crate::utils::capsule::decode_h3_datagram(&data, quarter) {
                                Ok(Some(payload)) => {
                                    return Ok(ConnectIpMessage::IpPacket(payload))
                                }
                                Ok(None) => continue,
                                Err(_) => {
                                    return Err(anyhow::anyhow!("malformed HTTP/3 datagram"))
                                }
                            },
                            Err(quinn::ConnectionError::ApplicationClosed(_))
                            | Err(quinn::ConnectionError::ConnectionClosed(_)) => {
                                return Err(anyhow::anyhow!("CONNECT-IP session closed"));
                            }
                            Err(e) => {
                                return Err(anyhow::anyhow!("Failed to read datagram: {e}"))
                            }
                        },
                        r = ctrl_rx.recv() => match r {
                            Some(frame) => return Ok(ConnectIpMessage::Capsule(frame)),
                            None => return Err(anyhow::anyhow!("CONNECT-IP session closed")),
                        },
                    }
                }
            }
            ConnectIpState::Stream { tunnel } => loop {
                let frame = tunnel.recv_capsule().await?;
                if frame.ty == crate::utils::capsule::types::DATAGRAM {
                    match decode_datagram_capsule_value(&frame.payload).map_err(capsule_err)? {
                        Some(payload) => return Ok(ConnectIpMessage::IpPacket(payload)),
                        None => continue,
                    }
                }
                match frame.ty {
                    crate::utils::capsule::types::ADDRESS_ASSIGN
                    | crate::utils::capsule::types::ADDRESS_REQUEST
                    | crate::utils::capsule::types::ROUTE_ADVERTISEMENT => {
                        return Ok(ConnectIpMessage::Capsule(frame));
                    }
                    // 未知 capsule 类型：静默跳过（RFC 9297 §3.2）
                    _ => continue,
                }
            },
        }
    }

    /// 发送一个 IP 包（Context ID 0 载荷）。
    pub async fn send_ip_packet(&self, packet: &[u8]) -> Result<()> {
        match &*self.state.lock().await {
            #[cfg(feature = "http3")]
            ConnectIpState::H3 {
                conn,
                quarter_stream_id,
                ..
            } => {
                let frame = crate::utils::capsule::encode_h3_datagram(
                    *quarter_stream_id,
                    packet,
                )
                .ok_or_else(|| anyhow::anyhow!("quarter stream id out of range"))?;
                conn.send_datagram(frame.into())
                    .map_err(|e| anyhow::anyhow!("Failed to send datagram: {e}"))?;
                Ok(())
            }
            ConnectIpState::Stream { tunnel } => {
                tunnel.send_capsule(&encode_datagram_capsule(packet)).await
            }
        }
    }

    /// 发送一个控制 capsule（ADDRESS_ASSIGN / ADDRESS_REQUEST /
    /// ROUTE_ADVERTISEMENT 等，h1/h2 承载下任意类型均可透传）。
    pub async fn send_capsule(&self, frame: &CapsuleFrame) -> Result<()> {
        match &mut *self.state.lock().await {
            #[cfg(feature = "http3")]
            ConnectIpState::H3 { ctrl_tx, .. } => {
                if ctrl_tx.send(frame.clone()).await.is_err() {
                    return Err(anyhow::anyhow!("CONNECT-IP session closed"));
                }
                Ok(())
            }
            ConnectIpState::Stream { tunnel } => tunnel.send_capsule(frame).await,
        }
    }
}

#[cfg(feature = "masque")]
pub type ConnectIpHandler = Box<
    dyn Fn(ConnectIpSession) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + Sync,
>;

// ---------- h1 分发（Upgrade 握手形态，RFC 9298 §3.2 / RFC 9484 §4） ----------

/// h1 请求 Upgrade 头是否声明 capsule 协议（connect-udp / connect-ip，
/// 大小写不敏感）。命中返回协议名（用于 101 响应的 Upgrade 回显与分发
/// 类型校验）；None 表示普通请求，调用方零成本跳过。
pub(crate) fn capsule_upgrade_protocol(req: &HttpRequest) -> Option<&'static str> {
    let upgrade = req.get_header("upgrade")?;
    for token in upgrade.split(',') {
        let t = token.trim();
        if t.eq_ignore_ascii_case("connect-udp") {
            return Some("connect-udp");
        }
        if t.eq_ignore_ascii_case("connect-ip") {
            return Some("connect-ip");
        }
    }
    None
}

/// h1 管线臂的 CONNECT-UDP 拦截（RFC 9298 §3.2 HTTP/1.1 形态）：GET +
/// Connection: Upgrade + Upgrade: connect-udp + 绝对形式 well-known 目标。
/// 注册路径命中且 Upgrade 协议匹配即以 101 Switching Protocols +
/// Capsule-Protocol: ?1 接管底层流并驱动 handler；未命中/不匹配返回 None
/// 回落常规管线。仅在请求带附着流（h1 Upgrade 分支）时生效。
pub(crate) async fn maybe_handle_h1_capsule_udp(
    req: &mut HttpRequest,
    prefix: &str,
    handler: &ConnectUdpHandler,
) -> Option<crate::HttpResponse> {
    use crate::{ConnectUdpSession, HttpResponse};
    // capsule 隧道需要附着流（h1 Upgrade 分支专属形态）
    req.stream.as_ref()?;
    // Upgrade 协议须与注册表类型一致（udp 模板不接 connect-ip）
    if capsule_upgrade_protocol(req) != Some("connect-udp") {
        return None;
    }
    if req.url_path != prefix && !req.url_path.starts_with(&format!("{prefix}/")) {
        return None;
    }
    // 目标地址：well-known 模板优先，Host 头兜底（旧 draft 形态）
    let Some((target_host, target_port)) =
        parse_connect_udp_target(&req.url_path, req.get_header_host())
    else {
        // 注册路径命中但目标不可解析：代理拒绝该 target（与 h3
        // 分发的 404 语义一致）
        return Some(HttpResponse::text("connect-udp target not found").with_status(404));
    };
    let tunnel = match upgrade_h1_capsule_tunnel(req, "connect-udp").await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[potato] capsule tunnel upgrade error: {e}");
            return Some(HttpResponse::error("capsule tunnel upgrade failed"));
        }
    };
    let session = ConnectUdpSession::new_stream(
        CapsuleTunnel::from_shared(tunnel),
        target_host,
        target_port,
        client_addr_or_default(req).await,
    );
    handler(session).await;
    // 流已接管：空响应（h1 连接循环检测 stream 缺失即终止，不再写
    // HTTP 响应）
    Some(HttpResponse::new())
}

/// 同 [`maybe_handle_h1_capsule_udp`]，CONNECT-IP（RFC 9484 §4）注册表。
pub(crate) async fn maybe_handle_h1_capsule_ip(
    req: &mut HttpRequest,
    prefix: &str,
    handler: &ConnectIpHandler,
) -> Option<crate::HttpResponse> {
    use crate::{ConnectIpSession, HttpResponse};
    req.stream.as_ref()?;
    if capsule_upgrade_protocol(req) != Some("connect-ip") {
        return None;
    }
    if req.url_path != prefix && !req.url_path.starts_with(&format!("{prefix}/")) {
        return None;
    }
    let tunnel = match upgrade_h1_capsule_tunnel(req, "connect-ip").await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[potato] capsule tunnel upgrade error: {e}");
            return Some(HttpResponse::error("capsule tunnel upgrade failed"));
        }
    };
    let session = ConnectIpSession::new_stream(
        CapsuleTunnel::from_shared(tunnel),
        client_addr_or_default(req).await,
    );
    handler(session).await;
    Some(HttpResponse::new())
}

/// h1 Upgrade 握手应答（RFC 9298 §3.2 响应形态）：101 + Connection:
/// Upgrade + Upgrade: {protocol} + Capsule-Protocol: ?1，随后返回服务端
/// 共享流 Arc 供 capsule 会话收发（升级分支连接循环持同款引用直至 break，
/// 与 websocket 升级同构——不可 Arc::try_unwrap）。
async fn upgrade_h1_capsule_tunnel(
    req: &mut HttpRequest,
    protocol: &str,
) -> anyhow::Result<Arc<tokio::sync::Mutex<HttpStream>>> {
    let stream = req
        .stream
        .take()
        .ok_or_else(|| anyhow::anyhow!("no attached stream (capsule upgrade is h1 only)"))?;
    {
        let mut s = stream.lock().await;
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {protocol}\r\nCapsule-Protocol: ?1\r\n\r\n"
        );
        s.write_all(head.as_bytes()).await?;
        s.flush().await?;
    }
    Ok(stream)
}

/// 客户端地址兜底（极少数无地址信息的构造请求形态；正常 h1 请求恒有值）。
async fn client_addr_or_default(req: &HttpRequest) -> SocketAddr {
    match req.get_client_addr().await {
        Ok(addr) => addr,
        Err(_) => "0.0.0.0:0".parse().expect("valid fallback addr"),
    }
}

// ---------- h2 分发（扩展 CONNECT 分支调用） ----------

/// RFC 9298 CONNECT-UDP over h2：`:protocol = connect-udp` 扩展 CONNECT，
/// 载荷以 DATAGRAM capsule 在 CONNECT 流上承载（RFC 9297 §4.4，无 Quarter
/// Stream ID 字段）。注册表按 `:path` 前缀匹配；未注册路径按代理未授权
/// 语义回 404（与 h3 分发一致）。
#[cfg(feature = "http2")]
pub(crate) async fn handle_connect_udp_over_h2(
    req_head: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<bytes::Bytes>,
    pipe_ctx: &PipeContext,
    client_addr: SocketAddr,
) -> anyhow::Result<()> {
    let path = req_head.uri().path().to_string();
    let authority = req_head.uri().authority().map(|a| a.as_str()).map(str::to_owned);
    let Some(handler) = find_connect_udp_handler(&pipe_ctx.items, &path) else {
        respond_404_h2(&mut respond).await?;
        return Ok(());
    };
    let Some((target_host, target_port)) = parse_connect_udp_target(&path, authority.as_deref())
    else {
        respond_404_h2(&mut respond).await?;
        return Ok(());
    };
    let send_stream = respond_capsule_ok_h2(&mut respond).await?;
    let tunnel = CapsuleTunnel::new(HttpStream::from_h2_stream(
        req_head.into_body(),
        send_stream,
    ));
    let session = ConnectUdpSession::new_stream(tunnel, target_host, target_port, client_addr);
    handler(session).await;
    Ok(())
}

/// RFC 9486 CONNECT-IP over h2：`:protocol = connect-ip` 扩展 CONNECT，
/// 载荷以 DATAGRAM capsule 承载（Context ID 0 = IP 包），控制 capsule 同流
/// 透传（RFC 9484 §7）。
#[cfg(feature = "http2")]
pub(crate) async fn handle_connect_ip_over_h2(
    req_head: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<bytes::Bytes>,
    pipe_ctx: &PipeContext,
    client_addr: SocketAddr,
) -> anyhow::Result<()> {
    let path = req_head.uri().path().to_string();
    let Some(handler) = find_connect_ip_handler(&pipe_ctx.items, &path) else {
        respond_404_h2(&mut respond).await?;
        return Ok(());
    };
    let send_stream = respond_capsule_ok_h2(&mut respond).await?;
    let tunnel = CapsuleTunnel::new(HttpStream::from_h2_stream(
        req_head.into_body(),
        send_stream,
    ));
    let session = ConnectIpSession::new_stream(tunnel, client_addr);
    handler(session).await;
    Ok(())
}

/// h2 分发 404 应答（END_STREAM）。
#[cfg(feature = "http2")]
async fn respond_404_h2(
    respond: &mut h2::server::SendResponse<bytes::Bytes>,
) -> anyhow::Result<()> {
    let response = http::Response::builder()
        .status(404)
        .body(())
        .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
    let _ = respond.send_response(response, true);
    Ok(())
}

/// h2 分发 capsule 会话 200 应答：`capsule-protocol: ?1` 标记（RFC 9298
/// §3.5 同款），不带 END_STREAM——流保持开放进入 capsule 双向收发。
#[cfg(feature = "http2")]
async fn respond_capsule_ok_h2(
    respond: &mut h2::server::SendResponse<bytes::Bytes>,
) -> anyhow::Result<h2::SendStream<bytes::Bytes>> {
    let response = http::Response::builder()
        .status(200)
        .header("capsule-protocol", "?1")
        .body(())
        .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
    respond
        .send_response(response, false)
        .map_err(|e| anyhow::anyhow!("Failed to send capsule handshake: {e}"))
}
