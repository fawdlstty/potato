#![cfg(feature = "http2")]

use crate::{HttpMethod, HttpRequest};
use h2::server as h2_server;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsAcceptor;

use super::PipeContext;

pub async fn serve_http2_impl(
    addr: &str,
    cert_file: &str,
    key_file: &str,
    pipe_ctx: Arc<PipeContext>,
    reuse_port: bool,
) -> anyhow::Result<()> {
    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    pipe_ctx.init_jemalloc_if_configured()?;

    // gRPC 注册表预热（收集 + 冲突检测）
    #[cfg(feature = "grpc")]
    crate::grpc::startup_prepare();

    let addr: SocketAddr = addr.parse()?;
    let acceptor = super::HttpServer::tls_acceptor_with_alpn(
        cert_file,
        key_file,
        Some(vec![b"h2".to_vec(), b"http/1.1".to_vec()]),
    )?;

    // 每核 current-thread 拓扑（实验）：TLS 握手与 h2 连接
    // 处理均落在 worker 本地 runtime（accept 不被握手阻塞）。平台不支持
    // SO_REUSEPORT 时静默回退共享监听拓扑。
    if super::HttpServer::per_core_enabled() && super::HttpServer::reuseport_supported() {
        let handle_conn: super::PerCoreConnHandler = std::sync::Arc::new(move |pipe_ctx, client_addr, stream| {
            let acceptor = acceptor.clone();
            super::HttpServer::spawn_connection(&pipe_ctx, handle_http2_connection(
                acceptor,
                Arc::clone(&pipe_ctx),
                client_addr,
                stream,
            ));
        });
        return super::HttpServer::serve_per_core(addr, pipe_ctx, handle_conn).await;
    }

    // Windows 无 SO_REUSEPORT：per-core 拓扑退化为专用 accept 线程 +
    // 分发到各 worker current-thread runtime（连接终身单线程）。
    #[cfg(windows)]
    if super::HttpServer::per_core_enabled() {
        let acceptor = acceptor.clone();
        let handle_conn: super::PerCoreConnHandler = std::sync::Arc::new(move |pipe_ctx, client_addr, stream| {
            let acceptor = acceptor.clone();
            super::HttpServer::spawn_connection(&pipe_ctx, handle_http2_connection(
                acceptor,
                Arc::clone(&pipe_ctx),
                client_addr,
                stream,
            ));
        });
        return super::HttpServer::serve_per_core_dispatched(addr, pipe_ctx, handle_conn).await;
    }

    let listener = super::bind_reuse_listener(addr, reuse_port).await?;

    loop {
        let (stream, client_addr) = listener.accept().await?;
        _ = stream.set_nodelay(true);
        let acceptor = acceptor.clone();
        let pipe_ctx2 = Arc::clone(&pipe_ctx);
        super::HttpServer::spawn_connection(&pipe_ctx, handle_http2_connection(
            acceptor,
            pipe_ctx2,
            client_addr,
            stream,
        ));
    }
}

/// 明文 HTTP/2 入口（h2 prior knowledge，跳过 TLS/ALPN）。
/// 内网 gRPC 明文 h2c 主流部署形态；请求处理路径与 serve_http2 完全同源。
pub async fn serve_http2_without_encrypt_impl(
    addr: &str,
    pipe_ctx: Arc<PipeContext>,
    reuse_port: bool,
) -> anyhow::Result<()> {
    #[cfg(all(feature = "jemalloc", not(target_os = "windows")))]
    pipe_ctx.init_jemalloc_if_configured()?;

    #[cfg(feature = "grpc")]
    crate::grpc::startup_prepare();

    let addr: SocketAddr = addr.parse()?;

    if super::HttpServer::per_core_enabled() && super::HttpServer::reuseport_supported() {
        let handle_conn: super::PerCoreConnHandler = std::sync::Arc::new(
            move |pipe_ctx, client_addr, stream| {
                super::HttpServer::spawn_connection(&pipe_ctx, handle_h2c_connection(
                    Arc::clone(&pipe_ctx),
                    client_addr,
                    stream,
                ));
            },
        );
        return super::HttpServer::serve_per_core(addr, pipe_ctx, handle_conn).await;
    }

    // Windows 无 SO_REUSEPORT：h2c 同样走专用 accept 线程 + worker
    // current-thread runtime 拓扑（与 serve_http2_impl、http1 同构）。
    #[cfg(windows)]
    if super::HttpServer::per_core_enabled() {
        let handle_conn: super::PerCoreConnHandler = std::sync::Arc::new(
            move |pipe_ctx, client_addr, stream| {
                super::HttpServer::spawn_connection(&pipe_ctx, handle_h2c_connection(
                    Arc::clone(&pipe_ctx),
                    client_addr,
                    stream,
                ));
            },
        );
        return super::HttpServer::serve_per_core_dispatched(addr, pipe_ctx, handle_conn).await;
    }

    let listener = super::bind_reuse_listener(addr, reuse_port).await?;

    loop {
        let (stream, client_addr) = listener.accept().await?;
        _ = stream.set_nodelay(true);
        let pipe_ctx2 = Arc::clone(&pipe_ctx);
        super::HttpServer::spawn_connection(&pipe_ctx, handle_h2c_connection(
            pipe_ctx2,
            client_addr,
            stream,
        ));
    }
}

/// h2 连接级资源限制（与 HTTP/3 server 对齐）：限制单连接并发流数量与
/// 头表大小，防止单连接放大内存压力。TLS 与 h2c 两入口共用。
fn h2_server_builder() -> h2_server::Builder {
    let mut h2_builder = h2_server::Builder::new();
    h2_builder
        .max_concurrent_streams(128)
        .max_header_list_size(16 * 1024)
        .max_frame_size(16 * 1024)
        // RFC 8441：发布 SETTINGS_ENABLE_CONNECT_PROTOCOL 放行扩展 CONNECT
        //（:protocol 伪头）承载 WebSocket；未开启时 h2 库会对带 :protocol
        // 的请求直接 RST（PROTOCOL_ERROR）
        .enable_connect_protocol();
    h2_builder
}

/// 明文 h2 单连接处理：直接 h2 握手（prior knowledge）→ 请求流循环。
/// 泛型流形态：收裸 TcpStream，也收包装已读字节的回放缓存流
/// （统一 serve 入口明文首行嗅探分流共用本入口——嗅探已读字节经
/// WithPreRead 包装回放，h2 握手看到完整 preface）。
pub(crate) async fn handle_h2c_connection<T>(
    pipe_ctx: Arc<PipeContext>,
    client_addr: SocketAddr,
    stream: T,
) where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut h2_conn = match h2_server_builder().handshake(stream).await {
        Ok(conn) => conn,
        Err(_) => return,
    };

    while let Some(next) = h2_conn.accept().await {
        let (req_head, respond) = match next {
            Ok(parts) => parts,
            Err(_) => break,
        };
        let pipe_ctx3 = Arc::clone(&pipe_ctx);
        super::HttpServer::spawn_connection_untracked(&pipe_ctx, async move {
            let _ = handle_h2_request(req_head, respond, pipe_ctx3, client_addr).await;
        });
    }
}

/// 单连接处理：TLS 握手（限时）→ ALPN 分派（h2 / HTTP/1.1 回落）。
/// 共享监听与每核拓扑共用此入口，保证两条路径行为一致。
/// 统一 serve 入口（serve([Proto::...])）的 TLS 路径同样复用本入口：
/// 连接首字节 0x16 嗅探命中后整条流交到这里，握手后按 ALPN 分派。
pub(crate) async fn handle_http2_connection(
    acceptor: TlsAcceptor,
    pipe_ctx: Arc<PipeContext>,
    client_addr: SocketAddr,
    stream: tokio::net::TcpStream,
) {
    let handshake = tokio::time::timeout(
        crate::global_config::ServerConfig::get_tls_handshake_timeout().await,
        acceptor.accept(stream),
    )
    .await;
    let stream = match handshake {
        Ok(Ok(stream)) => stream,
        _ => return,
    };

    let negotiated_h2 = stream
        .get_ref()
        .1
        .alpn_protocol()
        .map(|p| p == b"h2")
        .unwrap_or(false);

    if !negotiated_h2 {
        use crate::utils::tcp_stream::HttpStream;
        super::HttpServer::spawn_http1_connection(
            pipe_ctx,
            client_addr,
            HttpStream::from_server_tls(stream),
        );
        return;
    }

    let mut h2_conn = match h2_server_builder().handshake(stream).await {
        Ok(conn) => conn,
        Err(_) => return,
    };

    while let Some(next) = h2_conn.accept().await {
        let (req_head, respond) = match next {
            Ok(parts) => parts,
            Err(_) => break,
        };
        let pipe_ctx3 = Arc::clone(&pipe_ctx);
        // 每个请求流不占连接配额（连接本身已计数，流数量由
        // max_concurrent_streams 限制）
        super::HttpServer::spawn_connection_untracked(&pipe_ctx, async move {
            let _ = handle_h2_request(req_head, respond, pipe_ctx3, client_addr).await;
        });
    }
}

// grpc 拦截点把 req_head/respond 移入 try_handle_h2 后经 Fallback 带回，
// 参数本身的 mut 在 grpc 形态下不再使用
#[cfg_attr(feature = "grpc", allow(unused_mut))]
async fn handle_h2_request(
    mut req_head: http::Request<h2::RecvStream>,
    mut respond: h2_server::SendResponse<bytes::Bytes>,
    pipe_ctx: Arc<PipeContext>,
    client_addr: SocketAddr,
) -> anyhow::Result<()> {
    // RFC 8441 分支：扩展 CONNECT（:protocol 伪头）在普通管线之前拦截。
    // h2 库仅在服务端开启 enable_connect_protocol 时放行该形态，并把
    // :protocol 值放进请求 extensions（::h2::ext::Protocol）
    if req_head.method() == http::Method::CONNECT {
        let protocol = req_head
            .extensions()
            .get::<h2::ext::Protocol>()
            .map(|p| p.as_str().to_lowercase());
        match protocol.as_deref() {
            Some("websocket") => {
                return handle_websocket_over_h2(req_head, respond).await;
            }
            // RFC 9298 CONNECT-UDP / RFC 9486 CONNECT-IP（capsule 承载，
            // masque feature）：注册表分发，未注册路径按代理未授权回 404
            #[cfg(feature = "masque")]
            Some("connect-udp") => {
                return super::masque::handle_connect_udp_over_h2(
                    req_head,
                    respond,
                    &pipe_ctx,
                    client_addr,
                )
                .await;
            }
            #[cfg(feature = "masque")]
            Some("connect-ip") => {
                return super::masque::handle_connect_ip_over_h2(
                    req_head,
                    respond,
                    &pipe_ctx,
                    client_addr,
                )
                .await;
            }
            // 未识别的扩展 CONNECT 协议（websocket over h3 等，RFC 9220
            // 系列）：不认识即 RST，留出后续协议分支位
            Some(_) => {
                respond.send_reset(h2::Reason::REFUSED_STREAM);
                return Ok(());
            }
            // 无 :protocol 的普通 CONNECT：照旧走普通管线（与既有行为一致）
            None => {}
        }
    }

    let mut req = match super::build_h2_like_request(
        super::h2_method_to_http_method(req_head.method())?,
        req_head.uri(),
        req_head.headers(),
        20,
        client_addr,
    ) {
        Ok(req) => req,
        Err(()) => {
            // Host 头与 :authority 不一致 → 400
            let response = http::Response::builder()
                .status(400)
                .body(())
                .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
            let _ = respond.send_response(response, true);
            return Ok(());
        }
    };

    // gRPC 拦截点（serve_http2 TLS 与 serve_http2_without_encrypt 共用，唯一一处）：
    // content-type 是 grpc 家族或 Connect 家族且方法为 POST 时尝试分发；
    // 或转码路由表可能命中（google.api.http REST 形态可承载任意方法）。
    // 路径不在注册表内 → Fallback，原样回落普通 HTTP 管线（共存硬保证）。
    #[cfg(feature = "grpc")]
    let (mut req_head, mut respond) = {
        let take_over = (req.method == HttpMethod::POST
            && req
                .get_header("content-type")
                .map(|ct| {
                    crate::grpc::is_grpc_content_type(ct)
                        || crate::grpc::connect::is_connect_content_type(ct)
                })
                .unwrap_or(false))
            || crate::grpc::registry::transcode_may_handle(
                crate::grpc::transcode::method_name(req.method),
                &req.url_path,
            );
        if take_over {
            match crate::grpc::try_handle_h2(req_head, respond, &mut req, Arc::clone(&pipe_ctx), client_addr).await? {
                crate::grpc::H2GrpcOutcome::Handled => return Ok(()),
                crate::grpc::H2GrpcOutcome::Fallback(pair) => *pair,
            }
        } else {
            (req_head, respond)
        }
    };

    let mut request_body = Vec::new();
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    // 整个请求体读取阶段受请求超时约束，防止慢速客户端长期占用流任务
    let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
    let read_request_body = async {
        while let Some(chunk) = req_head.body_mut().data().await {
            let chunk = chunk?;
            // 必须释放接收窗口，否则客户端在发满 64KB（默认窗口）后
            // 等待 WINDOW_UPDATE，形成死锁
            let _ = req_head
                .body_mut()
                .flow_control()
                .release_capacity(chunk.len());
            if request_body.len() + chunk.len() > max_body_bytes {
                return Err(anyhow::anyhow!("request body too large"));
            }
            request_body.extend_from_slice(&chunk);
        }
        Ok::<(), anyhow::Error>(())
    };
    match tokio::time::timeout(request_timeout, read_request_body).await {
        Ok(Ok(())) => {}
        Ok(Err(_too_large)) => {
            let response = http::Response::builder()
                .status(413)
                .body(())
                .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
            let _ = respond.send_response(response, true);
            return Ok(());
        }
        Err(_elapsed) => {
            let response = http::Response::builder()
                .status(408)
                .body(())
                .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
            let _ = respond.send_response(response, true);
            return Ok(());
        }
    }
    req.body = request_body.into();
    // 与 h1 路径一致地解析 body_pairs/body_files，保证带类型参数的
    // handler 在 h2 下可用
    HttpRequest::parse_body_content(&mut req);

    let res = PipeContext::handle_request(pipe_ctx.as_ref(), &mut req, 0).await;

    let response = super::push_h2_like_response_headers(
        http::Response::builder().status(res.http_code),
        &res,
    )
    .body(())
    .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;

    let suppress_body = super::should_suppress_response_body(res.http_code, req.method);
    let eos = suppress_body && res.trailers.is_empty();

    // trailers 先行过滤构建（res.body 部分移动前完成整体借用）
    let trailers = super::build_h2_like_trailers(&res);

    let mut stream = respond.send_response(response, eos)?;

    if !suppress_body {
        match res.body {
            crate::HttpResponseBody::Data(data) => {
                if !data.is_empty() {
                    let eos = res.trailers.is_empty();
                    stream
                        .send_data(bytes::Bytes::from(data), eos)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                } else if res.trailers.is_empty() {
                    // Empty body without trailers still needs END_STREAM,
                    // otherwise the stream is aborted with RST_STREAM.
                    stream
                        .send_data(bytes::Bytes::new(), true)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                }
            }
            crate::HttpResponseBody::Static { data, .. } => {
                // 静态体：Bytes::from_static 零拷贝直发（内容编译期固定）
                if !data.is_empty() {
                    let eos = res.trailers.is_empty();
                    stream
                        .send_data(bytes::Bytes::from_static(data), eos)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                } else if res.trailers.is_empty() {
                    stream
                        .send_data(bytes::Bytes::new(), true)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                }
            }
            crate::HttpResponseBody::Stream(mut rx) => {
                while let Some(chunk) = rx.recv().await {
                    if chunk.is_empty() {
                        break;
                    }
                    stream
                        .send_data(bytes::Bytes::from(chunk), false)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                }
                // 无 trailers 时必须显式发送 END_STREAM 空帧，否则客户端
                // 会把 RST_STREAM 当作响应截断。
                if res.trailers.is_empty() {
                    stream
                        .send_data(bytes::Bytes::new(), true)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                } else {
                    stream
                        .send_data(bytes::Bytes::new(), false)
                        .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
                }
            }
        }
    }

    if !res.trailers.is_empty() {
        if trailers.is_empty() {
            // 所有 trailer 均被过滤时退化为空数据帧收尾
            stream
                .send_data(bytes::Bytes::new(), true)
                .map_err(|e| anyhow::anyhow!("Failed to send data: {e}"))?;
        } else {
            stream
                .send_trailers(trailers)
                .map_err(|e| anyhow::anyhow!("Failed to send trailers: {e}"))?;
        }
    }

    Ok(())
}

/// RFC 8441 WebSocket over HTTP/2 单流处理：校验 RFC 6455 握手头（扩展
/// CONNECT 本身不带 Upgrade/Connection 头，只看 version/key），以 200 +
/// Sec-WebSocket-Accept 应答（RFC 8441 语义：响应头不带 Upgrade/
/// Connection）后把 h2 流包装进与 h1 升级路径同一类型的 WebSocket 会话，
/// permessage-deflate 全局开关语义自动继承。
async fn handle_websocket_over_h2(
    req_head: http::Request<h2::RecvStream>,
    mut respond: h2_server::SendResponse<bytes::Bytes>,
) -> anyhow::Result<()> {
    use crate::global_config::ServerConfig;

    let headers = req_head.headers();
    let get_str = |name: &str| -> Option<&str> { headers.get(name).and_then(|v| v.to_str().ok()) };
    // RFC 6455 §4.2.1 同款校验（与 full::is_websocket 语义一致）：version
    // 必须为 13，key 必须为 24 字符 base64 字符集
    let version_ok = get_str("sec-websocket-version") == Some("13");
    let key_ok = get_str("sec-websocket-key")
        .map(|val| {
            val.len() == 24
                && val
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
        })
        .unwrap_or(false);
    if !version_ok || !key_ok {
        let response = http::Response::builder()
            .status(400)
            .body(())
            .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
        let _ = respond.send_response(response, true);
        return Ok(());
    }
    let ws_key = get_str("sec-websocket-key").unwrap_or("").to_string();
    // RFC 7692 协商：全局开关开启且请求携带 permessage-deflate offer 才
    // 接受（与 h1 upgrade_websocket 同款语义，响应参数也一致）
    let deflate = ServerConfig::get_ws_permessage_deflate()
        && get_str("sec-websocket-extensions")
            .map(crate::full::accepts_permessage_deflate)
            .unwrap_or(false);
    // Sec-WebSocket-Accept 计算复用 h1 握手助手：from_websocket 构造的
    // 101 响应内含按 RFC 6455 算好的 accept 值，此处仅取用
    let ws_accept = crate::HttpResponse::from_websocket(&ws_key)
        .get_header("Sec-WebSocket-Accept")
        .unwrap_or("")
        .to_string();

    let mut builder = http::Response::builder().status(200);
    builder = builder.header("sec-websocket-accept", ws_accept);
    if deflate {
        builder = builder.header(
            "sec-websocket-extensions",
            "permessage-deflate; server_no_context_takeover",
        );
    }
    let response = builder
        .body(())
        .map_err(|e| anyhow::anyhow!("Failed to build response: {e}"))?;
    // 不带 END_STREAM：流保持打开进入双向帧传输
    let send_stream = respond
        .send_response(response, false)
        .map_err(|e| anyhow::anyhow!("Failed to send handshake response: {e}"))?;

    let stream = Arc::new(tokio::sync::Mutex::new(
        crate::utils::tcp_stream::HttpStream::from_h2_stream(req_head.into_body(), send_stream),
    ));
    let mut ws = crate::Websocket::from_negotiated_stream(stream, deflate);
    // 会话循环：h2 扩展 CONNECT 无路由分发（h1 的 webrtc 等处理器按
    // GET + 路径分发，不认扩展 CONNECT），默认按回显语义驱动帧层；上层
    // 需要自定义语义时在此挂接分发。close 帧或链路断开即结束。
    loop {
        match ws.recv().await {
            Ok(crate::WsFrame::Text(text)) => {
                if ws.send_text(&text).await.is_err() {
                    break;
                }
            }
            Ok(crate::WsFrame::Binary(bin)) => {
                if ws.send_binary(bin).await.is_err() {
                    break;
                }
            }
            // close 帧：recv 已自动回握手，会话结束
            Ok(crate::WsFrame::Close(_)) => break,
            // 链路断开：会话结束
            Err(_) => break,
        }
    }
    Ok(())
}
