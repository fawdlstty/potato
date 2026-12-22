#![cfg(feature = "http3")]

use crate::HttpRequest;
use anyhow::Result;
use bytes::Buf;
use h3::server as h3_server;
use quinn::crypto::rustls::QuicServerConfig;
#[cfg(feature = "webtransport")]
use quinn::Connection;
#[cfg(feature = "webtransport")]
use quinn::{RecvStream, SendStream, VarInt};
#[cfg(feature = "webtransport")]
use std::future::Future;
use std::net::SocketAddr;
#[cfg(feature = "webtransport")]
use std::pin::Pin;
use std::sync::Arc;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

use super::PipeContext;

/// 实验性 WebTransport 会话；会话协议尚未完整实现。
#[cfg(feature = "webtransport")]
pub struct WebTransportSession {
    inner: Connection,
    remote_addr: SocketAddr,
}

#[cfg(feature = "webtransport")]
impl WebTransportSession {
    pub(crate) fn new(connection: Connection) -> Self {
        let remote_addr = connection.remote_address();
        Self {
            inner: connection,
            remote_addr,
        }
    }

    /// 接受一个新的双向流
    pub async fn accept_bi(&self) -> Result<Option<WebTransportStream>> {
        match self.inner.accept_bi().await {
            Ok((send, recv)) => Ok(Some(WebTransportStream::new(send, recv))),
            Err(quinn::ConnectionError::ApplicationClosed(_)) => Ok(None),
            Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(
                "Failed to accept bidirectional stream: {}",
                e
            )),
        }
    }

    /// 打开一个新的双向流（服务器主动发起）
    pub async fn open_bi(&self) -> Result<WebTransportStream> {
        let (send, recv) = self.inner.open_bi().await?;
        Ok(WebTransportStream::new(send, recv))
    }

    /// 打开一个新的单向流（服务器主动发送）
    pub async fn open_uni(&self) -> Result<SendStream> {
        let send = self.inner.open_uni().await?;
        Ok(send)
    }

    /// 接受一个新的单向接收流
    pub async fn accept_uni(&self) -> Result<Option<RecvStream>> {
        match self.inner.accept_uni().await {
            Ok(recv) => Ok(Some(recv)),
            Err(quinn::ConnectionError::ApplicationClosed(_)) => Ok(None),
            Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(
                "Failed to accept unidirectional stream: {}",
                e
            )),
        }
    }

    /// 接收数据报
    pub async fn recv_datagram(&self) -> Result<Vec<u8>> {
        match self.inner.read_datagram().await {
            Ok(data) => Ok(data.to_vec()),
            Err(quinn::ConnectionError::ApplicationClosed(_)) => {
                Err(anyhow::anyhow!("WebTransport session closed"))
            }
            Err(quinn::ConnectionError::ConnectionClosed(_)) => {
                Err(anyhow::anyhow!("WebTransport connection closed"))
            }
            Err(e) => Err(anyhow::anyhow!("Failed to read datagram: {e}")),
        }
    }

    /// 发送数据报
    pub async fn send_datagram(&self, data: &[u8]) -> Result<()> {
        self.inner.send_datagram(data.to_vec().into())?;
        Ok(())
    }

    /// 获取远程地址
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// 关闭会话
    pub fn close(&self, error_code: u32, reason: &str) {
        self.inner
            .close(VarInt::from_u32(error_code), reason.as_bytes());
    }
}

/// WebTransport 双向流
#[cfg(feature = "webtransport")]
pub struct WebTransportStream {
    send: SendStream,
    recv: RecvStream,
    /// 已优雅 finish：Drop 不再 reset（quinn 对"已 finish 未被对端确认"
    /// 的流仍会补发 RESET_STREAM 覆盖 FIN，对端读端会看到 reset 而非 EOF）
    finished: bool,
}

#[cfg(feature = "webtransport")]
impl Drop for WebTransportStream {
    fn drop(&mut self) {
        // 未优雅收尾的流（半途丢弃/异常路径）reset 立即释放资源；
        // 已 finish 的流 reset 会覆盖 FIN（见字段注释），必须跳过
        if !self.finished {
            let _ = self.send.reset(VarInt::from_u32(0));
        }
    }
}

#[cfg(feature = "webtransport")]
impl WebTransportStream {
    pub(crate) fn new(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send,
            recv,
            finished: false,
        }
    }

    /// 发送数据
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        self.send.write_all(data).await?;
        Ok(())
    }

    /// 接收数据
    /// 返回 None 表示流已关闭
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        Box::pin(self.recv_inner()).await
    }

    async fn recv_inner(&mut self) -> Result<Option<Vec<u8>>> {
        match self.recv.read_chunk(usize::MAX, false).await {
            Ok(Some(chunk)) if chunk.bytes.is_empty() => Box::pin(self.recv_inner()).await,
            Ok(Some(chunk)) => Ok(Some(chunk.bytes.to_vec())),
            // 流已正常关闭
            Ok(None) => Ok(None),
            // 连接丢失，视为流关闭
            Err(quinn::ReadError::ConnectionLost(_)) => Ok(None),
            // 流被对端重置，视为流关闭
            Err(quinn::ReadError::Reset(_)) => Ok(None),
            Err(quinn::ReadError::ClosedStream) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("Failed to read from stream: {e}")),
        }
    }

    /// 完成发送，关闭发送端
    pub async fn finish(&mut self) -> Result<()> {
        self.send.finish()?;
        self.finished = true;
        Ok(())
    }
}

#[cfg(feature = "webtransport")]
pub type WebTransportHandler = Box<
    dyn Fn(WebTransportSession) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + Sync,
>;

/// RFC 9298 CONNECT-UDP / RFC 9486 CONNECT-IP 会话与跨传输共享件已上移
/// [`super::masque`]（h1/h2 capsule 隧道 + h3 数据报统一表面）；此处仅
/// 引入 h3 分发所需项。
#[cfg(feature = "masque")]
use super::masque::{
    classify_extended_connect, extract_protocol_pseudo, find_connect_ip_handler,
    find_connect_udp_handler, parse_connect_udp_target, CAPSULE_MAX_FRAME, ConnectIpSession,
    ExtendedConnectKind,
};
#[cfg(feature = "masque")]
use crate::utils::capsule::CapsuleDecoder;

/// quinn 服务端配置共用件：h3 ALPN + 传输参数（双向/单向各 100 并发流）。
/// PEM 文件入口与自签名入口共用。
fn quinn_server_config_from_certs(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> anyhow::Result<quinn::ServerConfig> {
    super::init_rustls_crypto_provider();

    let provider = crate::crypto::default_crypto_provider_arc();
    let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;

    server_config.alpn_protocols = vec![b"h3".to_vec()];

    let server_config = QuicServerConfig::try_from(server_config)?;

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(server_config));

    let transport_config = Arc::get_mut(&mut config.transport)
        .ok_or_else(|| anyhow::anyhow!("Failed to get mutable reference to transport config"))?;
    transport_config.max_concurrent_bidi_streams(100u32.into());
    transport_config.max_concurrent_uni_streams(100u32.into());

    Ok(config)
}

pub async fn serve_http3_impl(
    addr: &str,
    cert_file: &str,
    key_file: &str,
    pipe_ctx: Arc<PipeContext>,
) -> anyhow::Result<()> {
    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    pipe_ctx.init_jemalloc_if_configured()?;

    let addr: SocketAddr = addr.parse()?;
    let certs = CertificateDer::pem_file_iter(cert_file)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key_file)?;
    let server_config = quinn_server_config_from_certs(certs, key)?;
    let endpoint = quinn::Endpoint::server(server_config, addr)?;

    serve_h3_connections(endpoint, pipe_ctx).await;
    Ok(())
}

/// 统一 serve 入口（serve([Proto::...])）的 h3 并跑件集合：resolver 变体
/// 服务端配置 + rcgen 自签名兜底 + 独立 task 派发。
///
/// resolver 变体（证书表选证）：with_cert_resolver 替代 with_single_cert，
/// SNI 按域选证（握手期读证书表当前快照，热更新后新连接取新表）；
/// h3 ALPN 与传输参数与 [`quinn_server_config_from_certs`] 一致。
fn quinn_server_config_from_resolver(
    resolver: Arc<dyn rustls::server::ResolvesServerCert>,
) -> anyhow::Result<quinn::ServerConfig> {
    super::init_rustls_crypto_provider();

    let provider = crate::crypto::default_crypto_provider_arc();
    let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(resolver);

    server_config.alpn_protocols = vec![b"h3".to_vec()];

    let server_config = QuicServerConfig::try_from(server_config)?;

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(server_config));

    let transport_config = Arc::get_mut(&mut config.transport)
        .ok_or_else(|| anyhow::anyhow!("Failed to get mutable reference to transport config"))?;
    transport_config.max_concurrent_bidi_streams(100u32.into());
    transport_config.max_concurrent_uni_streams(100u32.into());

    Ok(config)
}

/// 无证书 h3 兜底：rcgen 自签名（QUIC 强制 TLS 1.3，自签名让无证书场景
/// 也能跑 h3；客户端需跳过验证）。语义与
/// serve_http3_without_encrypt_impl 的自签构造一致。
fn quinn_server_config_self_signed() -> anyhow::Result<quinn::ServerConfig> {
    let certified_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let certs = vec![certified_key.cert.der().clone()];
    let key = PrivateKeyDer::try_from(certified_key.signing_key.serialize_der())
        .map_err(|e| anyhow::anyhow!("Failed to parse private key: {}", e))?;
    quinn_server_config_from_certs(certs, key)
}

/// 统一 serve 入口 h3 并跑：绑定 UDP endpoint（与 TCP 同端口），accept
/// 循环挂独立 task（endpoint wait_idle 语义不变），返回（endpoint 控制
/// 句柄，task 句柄）。停机协同：TCP 侧停机后调用方 close endpoint
/// （accept 返回 None → 循环退出 → wait_idle）并在宽限期内收拢 task。
/// 证书表非空走 resolver 选证，空表 rcgen 自签名兜底。
pub(crate) fn spawn_h3_unified(
    addr: &SocketAddr,
    certs: super::CertTableHandle,
    pipe_ctx: Arc<PipeContext>,
) -> anyhow::Result<(quinn::Endpoint, tokio::task::JoinHandle<()>)> {
    let server_config = if certs.is_empty() {
        quinn_server_config_self_signed()?
    } else {
        quinn_server_config_from_resolver(Arc::new(super::DynamicCertResolver {
            table: certs,
        }))?
    };
    let endpoint = quinn::Endpoint::server(server_config, *addr)?;
    let loop_endpoint = endpoint.clone();
    let task = tokio::spawn(async move {
        serve_h3_connections(loop_endpoint, pipe_ctx).await;
    });
    Ok((endpoint, task))
}

pub async fn serve_http3_without_encrypt_impl(
    addr: &str,
    pipe_ctx: Arc<PipeContext>,
) -> anyhow::Result<()> {
    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    pipe_ctx.init_jemalloc_if_configured()?;

    let addr: SocketAddr = addr.parse()?;

    let certified_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let cert_der = certified_key.cert.der();
    let key_der = certified_key.signing_key.serialize_der();

    let certs = vec![cert_der.clone()];
    let key = PrivateKeyDer::try_from(key_der)
        .map_err(|e| anyhow::anyhow!("Failed to parse private key: {}", e))?;

    let server_config = quinn_server_config_from_certs(certs, key)?;
    let endpoint = quinn::Endpoint::server(server_config, addr)?;

    serve_h3_connections(endpoint, pipe_ctx).await;
    Ok(())
}

/// h3 连接接受与请求流分发主循环（加密/自签名双入口共用）。
/// endpoint 关闭（wait_idle）后返回。
async fn serve_h3_connections(endpoint: quinn::Endpoint, pipe_ctx: Arc<PipeContext>) {
    while let Some(new_conn) = endpoint.accept().await {
        let pipe_ctx2 = Arc::clone(&pipe_ctx);
        super::HttpServer::spawn_connection(&pipe_ctx, async move {
            let conn = match new_conn.await {
                Ok(conn) => conn,
                Err(_) => return,
            };
            let client_addr = conn.remote_address();
            // 为 WebTransport / CONNECT-UDP 克隆连接
            #[cfg(any(feature = "webtransport", feature = "masque"))]
            let wt_conn = conn.clone();
            // masque（RFC 9298）依赖 HTTP/3 数据报与扩展 CONNECT 能力协商：
            // SETTINGS_H3_DATAGRAM（RFC 9297 §2.1.1，建议支持方恒发送 1）与
            // 扩展 CONNECT（RFC 9298 §3.4 会话建立前提）。masque 关闭时维持
            // 默认构建路径不变。
            #[cfg(feature = "masque")]
            let mut h3_conn: h3_server::Connection<_, bytes::Bytes> = {
                let mut builder = h3_server::builder();
                builder.enable_datagram(true);
                builder.enable_extended_connect(true);
                match builder.build(h3_quinn::Connection::new(conn)).await {
                    Ok(conn) => conn,
                    Err(_) => return,
                }
            };
            #[cfg(not(feature = "masque"))]
            let mut h3_conn: h3_server::Connection<_, bytes::Bytes> =
                match h3_server::Connection::new(h3_quinn::Connection::new(conn)).await {
                    Ok(conn) => conn,
                    Err(_) => return,
                };

            // WebTransport 会话建立后，本连接的后续流全归 WT handler 的
            // 裸 quinn 面（raw 直通形态），h3 层必须停止 accept——否则
            // h3 driver 会把 WT 会话流当 HTTP 请求流解析（非 HEADERS
            // 字节 → H3_FRAME_ERROR 连级关停）。watch 通道由 WT 分发
            // 置位，本循环收到后退出（handler 走 untracked 存活不受影响）
            #[cfg(feature = "webtransport")]
            let (wt_active_tx, mut wt_active_rx) = tokio::sync::watch::channel(false);
            #[cfg(feature = "webtransport")]
            let mut wt_session_started = false;

            loop {
                #[cfg(feature = "webtransport")]
                let resolver = tokio::select! {
                    changed = wt_active_rx.changed() => {
                        match changed {
                            // WT 会话已建立：本连接 h3 accept 立即退出
                            Ok(()) if *wt_active_rx.borrow() => {
                                wt_session_started = true;
                                break;
                            }
                            Ok(()) => continue,
                            Err(_) => break,
                        }
                    }
                    accepted = h3_conn.accept() => match accepted {
                        Ok(Some(resolver)) => resolver,
                        Ok(None) => break,
                        Err(_) => break,
                    },
                };
                #[cfg(not(feature = "webtransport"))]
                let resolver = match h3_conn.accept().await {
                    Ok(Some(resolver)) => resolver,
                    Ok(None) => break,
                    Err(_) => break,
                };
                // 请求头内联解析后再 spawn：扩展 CONNECT（WT/MASQUE）的
                // 分发决策必须同步完成——若解析走 spawn 与循环并发，h3
                // accept 可能在 WT 置位前抢先接受 WT 会话流并按 HTTP 解析
                // （非 HEADERS 字节 → 连级 H3_FRAME_ERROR / 流 reset）。
                // 内联后响应发出与置位均先于循环重进 accept
                let (req_head, mut stream) = match resolver.resolve_request().await {
                    Ok(req_stream) => req_stream,
                    Err(_) => continue,
                };
                let pipe_ctx3 = Arc::clone(&pipe_ctx2);
                #[cfg(any(feature = "webtransport", feature = "masque"))]
                let wt_conn = wt_conn.clone();
                #[cfg(feature = "webtransport")]
                let wt_active_tx = wt_active_tx.clone();
                super::HttpServer::spawn_connection_untracked(&pipe_ctx2, async move {

                    // RFC 9298 CONNECT-UDP / RFC 9486 CONNECT-IP 与未注册扩展
                    // 协议分发：在 webtransport 专属分支之前独立匹配，互不影响
                    // （connect-udp / connect-ip 命中即消费请求，websocket 未
                    // 注册显式 501，其余协议原样放行）。
                    #[cfg(feature = "masque")]
                    if req_head.method() == http::Method::CONNECT {
                        if let Some(protocol) = extract_protocol_pseudo(&req_head) {
                            match classify_extended_connect(&protocol) {
                                Some(ExtendedConnectKind::ConnectUdp) => {
                                    let path = req_head.uri().path();
                                    if let Some(handler) =
                                        find_connect_udp_handler(&pipe_ctx3.items, path)
                                    {
                                        // 目标地址：:path well-known 模板（RFC 9298
                                        // §3.4），兼容旧 draft 的 :authority 形态
                                        let target = parse_connect_udp_target(
                                            path,
                                            req_head.uri().authority().map(|a| a.as_str()),
                                        );
                                        let target = match target {
                                            Some(t) => t,
                                            None => {
                                                let response = match http::Response::builder()
                                                    .status(404)
                                                    .body(())
                                                {
                                                    Ok(resp) => resp,
                                                    Err(_) => return,
                                                };
                                                let _ = stream.send_response(response).await;
                                                let _ = stream.finish().await;
                                                return;
                                            }
                                        };
                                        // RFC 9298 §3.5：响应须 2xx 并带
                                        // capsule-protocol: ?1（capsule 协议启用标记）
                                        let response = match http::Response::builder()
                                            .status(200)
                                            .header("capsule-protocol", "?1")
                                            .body(())
                                        {
                                            Ok(resp) => resp,
                                            Err(_) => return,
                                        };
                                        if stream.send_response(response).await.is_err() {
                                            return;
                                        }
                                        // 会话存续期间 CONNECT 流保持开放（不
                                        // finish）；数据报关联流关闭后对端数据报
                                        // 依 RFC 9297 §2.1 由接收侧静默丢弃。
                                        // Quarter Stream ID = QUIC 流 ID / 4；h3 的
                                        // StreamId 无裸值导出，客户端双向流的
                                        // index()（低 2 位 initiator=client、
                                        // dir=bi 均为 0）正是流 ID/4
                                        debug_assert!(stream.id().is_request());
                                        let quarter = stream.id().index();
                                        let (target_host, target_port) = target;
                                        let session = super::masque::ConnectUdpSession::new_h3(
                                            wt_conn,
                                            quarter,
                                            target_host,
                                            target_port,
                                            client_addr,
                                        );
                                        handler(session).await;
                                        return;
                                    }
                                    // 无注册处理器：客户端已明确请求 connect-udp
                                    // 协议，回落常规 HTTP 管线无意义，按代理
                                    // 未授权该 target 语义回 404
                                    let response =
                                        match http::Response::builder().status(404).body(()) {
                                            Ok(resp) => resp,
                                            Err(_) => return,
                                        };
                                    let _ = stream.send_response(response).await;
                                    let _ = stream.finish().await;
                                    return;
                                }
                                Some(ExtendedConnectKind::ConnectIp) => {
                                    // RFC 9486：IP 层代理，载荷走 HTTP 数据报
                                    // （Context ID 0），控制 capsule 走 CONNECT 流
                                    //（当前受 h3 0.0.8 :protocol 白名单限制，此
                                    // 分支待上游放行后生效）。路径前缀匹配
                                    // `/.well-known/masque/ip` 注册表。
                                    let path = req_head.uri().path();
                                    if let Some(handler) =
                                        find_connect_ip_handler(&pipe_ctx3.items, path)
                                    {
                                        let response = match http::Response::builder()
                                            .status(200)
                                            .header("capsule-protocol", "?1")
                                            .body(())
                                        {
                                            Ok(resp) => resp,
                                            Err(_) => return,
                                        };
                                        if stream.send_response(response).await.is_err() {
                                            return;
                                        }
                                        debug_assert!(stream.id().is_request());
                                        let quarter = stream.id().index();
                                        // CONNECT 流拆收发半部：收半部解码控制
                                        // capsule 入 channel，发半部由 channel
                                        // 驱动（两任务并行，会话侧 recv/select
                                        // 数据报与控制 capsule）
                                        let (ctrl_tx, ctrl_rx) =
                                            tokio::sync::mpsc::channel::<
                                                crate::utils::capsule::CapsuleFrame,
                                            >(16);
                                        let (out_tx, mut out_rx) =
                                            tokio::sync::mpsc::channel::<
                                                crate::utils::capsule::CapsuleFrame,
                                            >(16);
                                        // split() 返回序为（发半部, 收半部）
                                        let (mut send_half, mut recv_half) = stream.split();
                                        let mut decoder =
                                            CapsuleDecoder::new(CAPSULE_MAX_FRAME);
                                        super::HttpServer::spawn_connection_untracked(
                                            &pipe_ctx3,
                                            async move {
                                                loop {
                                                    match recv_half.recv_data().await {
                                                        Ok(Some(mut chunk)) => {
                                                            decoder.extend(
                                                                &chunk.copy_to_bytes(
                                                                    chunk.remaining(),
                                                                ),
                                                            );
                                                            loop {
                                                                match decoder.next_frame() {
                                                                    Ok(Some(frame)) => {
                                                                        if ctrl_tx.send(frame).await.is_err() {
                                                                            return;
                                                                        }
                                                                    }
                                                                    Ok(None) => break,
                                                                    Err(_) => return,
                                                                }
                                                            }
                                                        }
                                                        Ok(None) | Err(_) => return,
                                                    }
                                                }
                                            },
                                        );
                                        super::HttpServer::spawn_connection_untracked(
                                            &pipe_ctx3,
                                            async move {
                                                while let Some(frame) = out_rx.recv().await {
                                                    if send_half
                                                        .send_data(bytes::Bytes::from(
                                                            frame.encode(),
                                                        ))
                                                        .await
                                                        .is_err()
                                                    {
                                                        return;
                                                    }
                                                }
                                            },
                                        );
                                        let session = ConnectIpSession::new_h3(
                                            wt_conn,
                                            quarter,
                                            ctrl_rx,
                                            out_tx,
                                            client_addr,
                                        );
                                        handler(session).await;
                                        return;
                                    }
                                    let response =
                                        match http::Response::builder().status(404).body(()) {
                                            Ok(resp) => resp,
                                            Err(_) => return,
                                        };
                                    let _ = stream.send_response(response).await;
                                    let _ = stream.finish().await;
                                    return;
                                }
                                // RFC 9220 websocket over h3：注册点已预留，
                                // 处理通道尚未实现，显式拒绝
                                Some(ExtendedConnectKind::WebSocket) => {
                                    let response =
                                        match http::Response::builder().status(501).body(()) {
                                            Ok(resp) => resp,
                                            Err(_) => return,
                                        };
                                    let _ = stream.send_response(response).await;
                                    let _ = stream.finish().await;
                                    return;
                                }
                                // webtransport 交由下方专属分支；未知协议无语义
                                Some(ExtendedConnectKind::WebTransport) | None => {}
                            }
                        }
                    }


                    // 检查是否是 WebTransport CONNECT 请求
                    #[cfg(feature = "webtransport")]
                    if req_head.method() == http::Method::CONNECT {
                        // `:protocol` 双通道识别：headers 字面量（qpack 按字面
                        // 编码的形态）与 h3 0.0.8 扩展对象（服务端解码把
                        // Protocol 放 extensions 而非 headers，headers 恒无
                        // 此伪头——仅查 headers 时标准 h3 客户端的 WT 会话
                        // 全部落空，客户端侧即 H3_FRAME_UNEXPECTED）
                        let wt_requested = req_head
                            .headers()
                            .get(":protocol")
                            .and_then(|v| v.to_str().ok())
                            .map(|v| v == "webtransport")
                            .unwrap_or_else(|| {
                                req_head
                                    .extensions()
                                    .get::<h3::ext::Protocol>()
                                    .is_some_and(|p| p.as_str() == "webtransport")
                            });
                        if wt_requested {
                            let path = req_head.uri().path();
                            let mut wt_handler: Option<&WebTransportHandler> = None;

                            for item in pipe_ctx3.items.iter() {
                                if let super::PipeContextItem::WebTransport((
                                    wt_path,
                                    handler,
                                )) = item
                                {
                                    if path == wt_path
                                        || path.starts_with(&format!("{wt_path}/"))
                                    {
                                        wt_handler = Some(handler);
                                        break;
                                    }
                                }
                            }

                            if let Some(handler) = wt_handler {
                                // 发送 200 响应接受 WebTransport 会话
                                let response =
                                    match http::Response::builder().status(200).body(()) {
                                        Ok(resp) => resp,
                                        Err(_) => return,
                                    };
                                if stream.send_response(response).await.is_err() {
                                    return;
                                }
                                // 注意：不要调用 stream.finish()，因为 WebTransport 会话需要保持开放
                                // HTTP/3 的 CONNECT 流在 WebTransport 会话期间应该保持开放

                                // 置位后本连接 h3 accept 循环退出（见上方
                                // watch 通道说明）：后续流归 WT handler
                                let _ = wt_active_tx.send(true);

                                let wt_session = WebTransportSession::new(wt_conn);
                                handler(wt_session).await;
                                return;
                            }
                        }
                    }

                    let method = match super::h2_method_to_http_method(req_head.method()) {
                        Ok(method) => method,
                        Err(_) => return,
                    };
                    let mut req = match super::build_h2_like_request(
                        method,
                        req_head.uri(),
                        req_head.headers(),
                        30,
                        client_addr,
                    ) {
                        Ok(req) => req,
                        Err(_) => {
                            // Host 头与 :authority 不一致 → 400
                            let response = match http::Response::builder().status(400).body(()) {
                                Ok(resp) => resp,
                                Err(_) => return,
                            };
                            let _ = stream.send_response(response).await;
                            let _ = stream.finish().await;
                            return;
                        }
                    };

                    let mut request_body = Vec::new();
                    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
                    // 请求体读取受请求超时约束，防止慢速客户端长期占用流
                    let request_timeout =
                        crate::global_config::ServerConfig::get_request_timeout().await;
                    let read_body = async {
                        loop {
                            match stream.recv_data().await {
                                Ok(Some(mut chunk)) => {
                                    let chunk_len = chunk.remaining();
                                    if request_body.len() + chunk_len > max_body_bytes {
                                        // true = 超限（回 413），false = 读流错误
                                        return Err(true);
                                    }
                                    request_body.extend_from_slice(
                                        &chunk.copy_to_bytes(chunk.remaining()),
                                    );
                                }
                                Ok(None) => return Ok(()),
                                Err(_) => return Err(false),
                            }
                        }
                    };
                    match tokio::time::timeout(request_timeout, read_body).await {
                        Ok(Ok(())) => {}
                        // 超限必须拒绝，不能带着截断的 body 继续处理
                        Ok(Err(true)) => {
                            let response = match http::Response::builder().status(413).body(()) {
                                Ok(resp) => resp,
                                Err(_) => return,
                            };
                            let _ = stream.send_response(response).await;
                            let _ = stream.finish().await;
                            return;
                        }
                        // 上游读流错误：静默关闭
                        Ok(Err(false)) => return,
                        Err(_elapsed) => {
                            let response = match http::Response::builder().status(408).body(()) {
                                Ok(resp) => resp,
                                Err(_) => return,
                            };
                            let _ = stream.send_response(response).await;
                            let _ = stream.finish().await;
                            return;
                        }
                    }
                    req.body = request_body.into();
                    // 与 h1 路径一致地解析 body_pairs/body_files，
                    // 保证带类型参数的 handler 在 h3 下可用
                    HttpRequest::parse_body_content(&mut req);

                    let res = PipeContext::handle_request(pipe_ctx3.as_ref(), &mut req, 0).await;

                    let response = match super::push_h2_like_response_headers(
                        http::Response::builder().status(res.http_code),
                        &res,
                    )
                    .body(())
                    {
                        Ok(resp) => resp,
                        Err(_) => return,
                    };
                    if stream.send_response(response).await.is_err() {
                        return;
                    }

                    let trailers = super::build_h2_like_trailers(&res);
                    let suppress_body =
                        super::should_suppress_response_body(res.http_code, req.method);
                    if !suppress_body {
                        match res.body {
                            crate::HttpResponseBody::Data(data) => {
                                if !data.is_empty()
                                    && stream.send_data(bytes::Bytes::from(data)).await.is_err()
                                {
                                    return;
                                }
                            }
                            crate::HttpResponseBody::Static { data, .. } => {
                                // 静态体：Bytes::from_static 零拷贝直发
                                if !data.is_empty()
                                    && stream
                                        .send_data(bytes::Bytes::from_static(data))
                                        .await
                                        .is_err()
                                {
                                    return;
                                }
                            }
                            crate::HttpResponseBody::Stream(mut rx) => {
                                while let Some(chunk) = rx.recv().await {
                                    if stream.send_data(bytes::Bytes::from(chunk)).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    if !res.trailers.is_empty() {
                        let _ = stream.send_trailers(trailers).await;
                    }

                    let _ = stream.finish().await;
                });
            }

            // WT 裸直通连接：h3 层 Connection 的 Drop 会无条件以
            // H3_NO_ERROR 关停底层 quinn 连接（h3 0.0.8 无 detach API），
            // 会话存续期间不能触发——有意泄漏 h3 层对象，连接句柄由
            // WT handler 持有的 wt_conn 维持（进程生命周期内随连接回收）
            #[cfg(feature = "webtransport")]
            if wt_session_started {
                std::mem::forget(h3_conn);
            }
        });
    }

    endpoint.wait_idle().await;
}
