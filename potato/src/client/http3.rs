#![allow(non_camel_case_types)]
#![cfg(feature = "http3")]

use super::SERVER_STR;
use super::{build_response, decompress_data_response, spawn_gunzip_pump, ClientTlsConfig};
use super::{content_type_is_event_stream, define_client_method, http_method_of};
use crate::utils::refstr::Headers;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use anyhow::anyhow;
use bytes::Buf;
use h3_quinn::quinn;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::mpsc;

/// 由 TLS 配置创建 QUIC endpoint 并绑定默认客户端配置
fn make_h3_endpoint(tls_config: tokio_rustls::rustls::ClientConfig) -> anyhow::Result<quinn::Endpoint> {
    let mut endpoint = quinn::Endpoint::client("[::]:0".parse()?)?;
    let client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)?,
    ));
    endpoint.set_default_client_config(client_config);
    Ok(endpoint)
}

/// QUIC 连接（带 10s 超时，加密与无加密路径共用）
async fn quic_connect(
    endpoint: &quinn::Endpoint,
    socket_addr: std::net::SocketAddr,
    host: &str,
) -> anyhow::Result<quinn::Connection> {
    let connecting = endpoint
        .connect(socket_addr, host)
        .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;
    let quic_conn = tokio::time::timeout(std::time::Duration::from_secs(10), connecting)
        .await
        .map_err(|e| anyhow!("QUIC connection timeout: {e}"))?
        .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;
    Ok(quic_conn)
}

/// 初始化 HTTP/3 客户端并启动驱动任务
async fn init_h3_client(
    quic_conn: quinn::Connection,
) -> anyhow::Result<(
    h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    tokio::task::JoinHandle<()>,
)> {
    let (mut driver, send_request) = h3::client::new(h3_quinn::Connection::new(quic_conn))
        .await
        .map_err(|e| anyhow!("HTTP/3 client initialization failed: {e}"))?;

    // 启动驱动任务
    let driver_handle = tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    Ok((send_request, driver_handle))
}

pub struct H3SessionImpl {
    pub unique_host: (String, u16),
    pub endpoint: quinn::Endpoint,
    pub send_request: h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    pub driver_handle: tokio::task::JoinHandle<()>,
    pub use_encrypt: bool,
}

impl H3SessionImpl {
    pub async fn new(host: String, port: u16) -> anyhow::Result<Self> {
        Self::connect_opts(host, port, true, None, None).await
    }

    /// 完整建连入口：加密模式 / TLS 配置 / 建连超时全量可选
    /// （QUIC 无法经 HTTP 正向代理转发，代理场景请用 h1/h2 会话）
    pub(crate) async fn connect_opts(
        host: String,
        port: u16,
        use_encrypt: bool,
        tls_cfg: Option<&ClientTlsConfig>,
        connect_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<Self> {
        let endpoint = if use_encrypt {
            let default_cfg =
                ClientTlsConfig::new().with_alpn(vec![b"h3".to_vec()]);
            let config = match tls_cfg {
                Some(cfg) => cfg.build_client_config(vec![b"h3".to_vec()])?,
                None => default_cfg.build_client_config(vec![b"h3".to_vec()])?,
            };
            make_h3_endpoint(config)?
        } else {
            // 无加密形态 = 跳过证书校验（自签名回环开发场景）
            let config = ClientTlsConfig::new()
                .with_dangerous_skip_verification()
                .with_alpn(vec![b"h3".to_vec()])
                .build_client_config(vec![b"h3".to_vec()])?;
            make_h3_endpoint(config)?
        };

        let quic_connecting = || async {
            // 连接到服务器（域名先做 DNS 解析，quinn 需要 SocketAddr）
            let socket_addr = tokio::net::lookup_host((host.as_str(), port))
                .await?
                .next()
                .ok_or_else(|| anyhow!("DNS resolution returned no address for {host}"))?;
            quic_connect(&endpoint, socket_addr, &host).await
        };
        let quic_conn = match connect_timeout {
            Some(d) => tokio::time::timeout(d, quic_connecting())
                .await
                .map_err(|_| anyhow!("connect timeout after {d:?}"))??,
            None => quic_connecting().await?,
        };
        let (send_request, driver_handle) = init_h3_client(quic_conn).await?;

        Ok(H3SessionImpl {
            unique_host: (host, port),
            endpoint,
            send_request,
            driver_handle,
            use_encrypt,
        })
    }

    /// 无加密形态（自签名/测试环境；http:// URL 客户端入口自动选此形态，
    /// 仅限 loopback 目标）
    pub async fn new_without_encrypt(host: String, port: u16) -> anyhow::Result<Self> {
        Self::connect_opts(host, port, false, None, None).await
    }
}

pub struct H3Session {
    pub sess_impl: Option<H3SessionImpl>,
    pub(crate) tls: Option<ClientTlsConfig>,
    pub(crate) connect_timeout: Option<std::time::Duration>,
    pub(crate) request_timeout: Option<std::time::Duration>,
    pub(crate) auto_decompress: bool,
}

use super::define_session_method;

impl Default for H3Session {
    fn default() -> Self {
        Self::new()
    }
}

impl H3Session {
    pub fn new() -> Self {
        Self {
            sess_impl: None,
            tls: None,
            connect_timeout: None,
            request_timeout: None,
            auto_decompress: true,
        }
    }

    /// 配置客户端 TLS（自定义根 CA / mTLS；加密会话生效）
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.tls = Some(config);
        self
    }

    /// 配置建连超时（含 QUIC 握手）
    pub fn with_connect_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// 配置请求级超时
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// 关闭自动解压（默认开启）
    pub fn without_auto_decompress(mut self) -> Self {
        self.auto_decompress = false;
        self
    }

    /// 从URL判断是否使用加密 (https=加密, http=无加密)
    fn is_encrypt_url(url: &str) -> bool {
        url.starts_with("https://")
    }

    /// HTTP/3 always runs over TLS, so an `http://` URL silently selects the
    /// "skip certificate verification" session. Accept that dangerous default
    /// only for loopback targets (local development); anything else must opt
    /// in explicitly via `H3SessionImpl::new_without_encrypt`.
    fn ensure_insecure_target_allowed(host: &str) -> anyhow::Result<()> {
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let loopback = host == "localhost"
            || host == "::1"
            || host.starts_with("127.")
            || host.ends_with(".localhost");
        if loopback {
            Ok(())
        } else {
            Err(anyhow!(
                "refusing HTTP/3 request to '{host}' over http:// (no certificate verification); \
                 use https:// or an explicit H3SessionImpl::new_without_encrypt connection"
            ))
        }
    }

    async fn new_request(
        &mut self,
        method: HttpMethod,
        url: &str,
    ) -> anyhow::Result<(HttpRequest, &mut H3SessionImpl)> {
        let (mut req, _use_ssl, port) = HttpRequest::from_url(url, method)?;

        let use_encrypt = Self::is_encrypt_url(url);

        let host = url
            .parse::<http::Uri>()?
            .host()
            .unwrap_or("127.0.0.1")
            .to_string();

        if !use_encrypt {
            Self::ensure_insecure_target_allowed(&host)?;
        }

        let mut is_same_host = false;
        if let Some(sess_impl) = &mut self.sess_impl {
            let (host1, port1) = &sess_impl.unique_host;
            if (host1, port1) == (&host, &port) && sess_impl.use_encrypt == use_encrypt {
                is_same_host = true;
            }
        }

        if !is_same_host {
            // 如果已有连接，先关闭
            if let Some(old_impl) = self.sess_impl.take() {
                old_impl.driver_handle.abort();
                old_impl.endpoint.wait_idle().await;
            }
            self.sess_impl = Some(
                H3SessionImpl::connect_opts(
                    host,
                    port,
                    use_encrypt,
                    self.tls.as_ref(),
                    self.connect_timeout,
                )
                .await?,
            );
        }

        req.apply_header(Headers::User_Agent(SERVER_STR.clone()));
        // 自动解压：缺省携带 Accept-Encoding: gzip（用户已显式设置则不覆盖）
        if self.auto_decompress && req.get_header("Accept-Encoding").is_none() {
            req.apply_header(Headers::Custom((
                "Accept-Encoding".to_string(),
                "gzip".to_string(),
            )));
        }
        req.version = 30; // HTTP/3 version

        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;

        Ok((req, sess_impl))
    }

    async fn do_request(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let timeout = self.request_timeout;
        let fut = self.do_request_impl(req);
        match timeout {
            Some(d) => tokio::time::timeout(d, fut)
                .await
                .map_err(|_| anyhow!("request timeout after {d:?}"))?,
            None => fut.await,
        }
    }

    async fn do_request_impl(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let request_method = req.method;
        let auto_decompress = self.auto_decompress;
        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;

        // 构建 HTTP/3 请求 - HTTP/3 协议要求使用 https scheme
        // 即使是"无加密"模式(自签名证书+跳过验证),URI 仍需使用 https
        let host_with_port = if sess_impl.unique_host.1 == 443 {
            sess_impl.unique_host.0.clone()
        } else {
            format!("{}:{}", sess_impl.unique_host.0, sess_impl.unique_host.1)
        };
        let uri_str = format!("https://{}{}", host_with_port, req.url_path);
        let uri: http::Uri = if !req.url_query.is_empty() {
            format!("{uri_str}{}", req.query_string()).parse()?
        } else {
            uri_str.parse()?
        };

        let method_str = http_method_of(&request_method);

        let mut builder = http::Request::builder().method(method_str).uri(uri);

        for (key, value) in req.headers.iter() {
            if let (Ok(name), Ok(val)) = (
                http::header::HeaderName::from_str(key.to_str()),
                http::HeaderValue::from_str(value.as_ref()),
            ) {
                builder = builder.header(name, val);
            }
        }

        let has_body = !req.body.is_empty();
        let request = builder.body(())?;

        let mut stream = sess_impl
            .send_request
            .send_request(request)
            .await
            .map_err(|e| anyhow!("Failed to send request: {e}"))?;

        if has_body {
            stream
                .send_data(bytes::Bytes::from(req.body.to_vec()))
                .await
                .map_err(|e| anyhow!("Failed to send request body: {e}"))?;
        }

        stream
            .finish()
            .await
            .map_err(|e| anyhow!("Failed to finish request: {e}"))?;

        let response = stream
            .recv_response()
            .await
            .map_err(|e| anyhow!("Failed to receive response: {e}"))?;

        let status = response.status().as_u16();
        let response_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let name_str = name.to_string();
                let value_str = value.to_str().ok()?.to_string();
                Some((name_str, value_str))
            })
            .collect();

        let is_sse = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| content_type_is_event_stream(value))
            .unwrap_or(false);
        let gunzip = auto_decompress
            && response_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
                .is_some_and(|(_, value)| value.eq_ignore_ascii_case("gzip"));

        if is_sse {
            let (tx, rx) = mpsc::channel(64);

            tokio::spawn(async move {
                loop {
                    match stream.recv_data().await {
                        Ok(Some(mut chunk)) => {
                            let data = chunk.copy_to_bytes(chunk.remaining()).to_vec();
                            if tx.send(data).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
            });

            let mut res = build_response(status, &response_headers, HttpResponseBody::Stream(rx));
            if gunzip {
                let HttpResponseBody::Stream(rx) = res.body else {
                    unreachable!("body just set to stream");
                };
                res.body = HttpResponseBody::Stream(spawn_gunzip_pump(rx));
                res.headers
                    .retain(|k, _| !k.as_ref().eq_ignore_ascii_case("content-encoding"));
            }
            Ok(res)
        } else {
            let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
            let mut body_data = Vec::new();
            loop {
                match stream.recv_data().await {
                    Ok(Some(mut chunk)) => {
                        body_data.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
                        if body_data.len() > max_body_bytes {
                            return Err(anyhow!(
                                "response body too large: exceeds {max_body_bytes} bytes"
                            ));
                        }
                    }
                    Ok(None) => break,
                    Err(e) => return Err(anyhow!("Failed to read response body: {e}")),
                }
            }
            // trailers（h3 响应尾帧，与 h1/h2 对齐入库）
            let mut res =
                build_response(status, &response_headers, HttpResponseBody::Data(body_data));
            if let Ok(Some(trailers)) = stream.recv_trailers().await {
                for (name, value) in trailers.iter() {
                    if let Ok(v) = value.to_str() {
                        res.trailers
                            .insert(name.to_string().into(), v.to_string().into());
                    }
                }
            }
            if gunzip {
                decompress_data_response(&mut res, true)?;
            }
            Ok(res)
        }
    }

    define_session_method!(do_request, new_request, get, GET);
    define_session_method!(do_request, new_request, post, post_json, post_json_str, POST);
    define_session_method!(do_request, new_request, put, put_json, put_json_str, PUT);
    define_session_method!(do_request, new_request, delete, DELETE);
    define_session_method!(do_request, new_request, head, HEAD);
    define_session_method!(do_request, new_request, options, OPTIONS);
    define_session_method!(do_request, new_request, patch, PATCH);
    define_session_method!(do_request, new_request, connect, CONNECT);
    define_session_method!(do_request, new_request, trace, TRACE);
}

define_client_method!(H3Session, get);
define_client_method!(H3Session, post, post_json, post_json_str);
define_client_method!(H3Session, put, put_json, put_json_str);
define_client_method!(H3Session, delete);
define_client_method!(H3Session, head);
define_client_method!(H3Session, options);
define_client_method!(H3Session, patch);
define_client_method!(H3Session, connect);
define_client_method!(H3Session, trace);

/// h3 并发调用句柄：clone 共享同一底层 QUIC 连接（SendRequest 克隆后每
/// 请求独立流，天然多路复用）；`H3Session::share` 从现有会话导出，
/// sender 失效自动重连重建。
#[derive(Clone)]
pub struct SharedH3Client {
    inner: std::sync::Arc<
        tokio::sync::Mutex<Option<h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>>>,
    >,
    host: String,
    port: u16,
    use_encrypt: bool,
    tls_cfg: Option<ClientTlsConfig>,
    connect_timeout: Option<std::time::Duration>,
    request_timeout: Option<std::time::Duration>,
    auto_decompress: bool,
}

impl H3Session {
    /// 导出可克隆并发句柄
    pub fn share(&self) -> anyhow::Result<SharedH3Client> {
        let sess_impl = self
            .sess_impl
            .as_ref()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;
        Ok(SharedH3Client {
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(Some(
                sess_impl.send_request.clone(),
            ))),
            host: sess_impl.unique_host.0.clone(),
            port: sess_impl.unique_host.1,
            use_encrypt: sess_impl.use_encrypt,
            tls_cfg: self.tls.clone(),
            connect_timeout: self.connect_timeout,
            request_timeout: self.request_timeout,
            auto_decompress: self.auto_decompress,
        })
    }
}

impl SharedH3Client {
    /// 直连目标构造（惰性建连）。http:// 目标仅限 loopback（无加密形态
    /// 与会话同规则），https:// 为常规加密会话。
    pub fn connect(url: &str) -> anyhow::Result<Self> {
        let uri: http::Uri = url.parse().map_err(|e| anyhow!("invalid h3 url: {e}"))?;
        let use_encrypt = uri.scheme_str() == Some("https");
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("h3 url missing host"))?
            .to_string();
        let port = uri.port_u16().unwrap_or(if use_encrypt { 443 } else { 80 });
        if !use_encrypt {
            H3Session::ensure_insecure_target_allowed(&host)?;
        }
        Ok(Self {
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            host,
            port,
            use_encrypt,
            tls_cfg: None,
            connect_timeout: None,
            request_timeout: None,
            auto_decompress: true,
        })
    }

    /// 配置客户端 TLS
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.tls_cfg = Some(config);
        self
    }

    /// 配置请求级超时
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// 关闭自动解压（默认开启）
    pub fn without_auto_decompress(mut self) -> Self {
        self.auto_decompress = false;
        self
    }

    /// 取可用 sender：存量直接用（h3 SendRequest 无 ready 探活，失效由
    /// request_impl 发送失败触发重建）；无存量才建连
    async fn ensure_sender(
        &self,
    ) -> anyhow::Result<h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>> {
        let mut guard = self.inner.lock().await;
        if let Some(sender) = guard.as_ref() {
            return Ok(sender.clone());
        }
        let fresh = H3SessionImpl::connect_opts(
            self.host.clone(),
            self.port,
            self.use_encrypt,
            self.tls_cfg.as_ref(),
            self.connect_timeout,
        )
        .await?;
        let sender = fresh.send_request.clone();
        *guard = Some(fresh.send_request);
        Ok(sender)
    }

    /// 并发单请求：方法 + 路径（相对 authority，可含 query）+ 头 + 体
    pub async fn request(
        &self,
        method: HttpMethod,
        url_path: &str,
        headers: Vec<Headers>,
        body: Vec<u8>,
    ) -> anyhow::Result<HttpResponse> {
        let timeout = self.request_timeout;
        let fut = self.request_impl(method, url_path, headers, body);
        match timeout {
            Some(d) => tokio::time::timeout(d, fut)
                .await
                .map_err(|_| anyhow!("request timeout after {d:?}"))?,
            None => fut.await,
        }
    }

    async fn request_impl(
        &self,
        method: HttpMethod,
        url_path: &str,
        headers: Vec<Headers>,
        body: Vec<u8>,
    ) -> anyhow::Result<HttpResponse> {
        let sender = self.ensure_sender().await?;
        let (mut req, _, _) = HttpRequest::from_url(
            &format!("https://{}:{}{url_path}", self.host, self.port),
            method,
        )?;
        for arg in headers {
            req.apply_header(arg);
        }
        req.body = body.into();

        let mut header_pairs = Vec::new();
        for (key, value) in req.headers.iter() {
            if let (Ok(name), Ok(val)) = (
                http::header::HeaderName::from_str(key.to_str()),
                http::HeaderValue::from_str(value.as_ref()),
            ) {
                header_pairs.push((name, val));
            }
        }
        let method = http_method_of(&req.method);
        let uri = req.get_uri(true)?;
        let has_body = !req.body.is_empty();
        let body_bytes = req.body.to_vec();
        let send = |mut sender: h3::client::SendRequest<
            h3_quinn::OpenStreams,
            bytes::Bytes,
        >| {
            let method = method.clone();
            let uri = uri.clone();
            let header_pairs = &header_pairs;
            let body_bytes = &body_bytes;
            async move {
                let mut builder = http::Request::builder().method(method).uri(uri);
                for (name, val) in header_pairs.iter() {
                    builder = builder.header(name.as_str(), val);
                }
                let request = builder.body(())?;
                let mut stream = sender.send_request(request).await?;
                if has_body {
                    stream
                        .send_data(bytes::Bytes::copy_from_slice(body_bytes))
                        .await?;
                }
                stream.finish().await?;
                let response = stream.recv_response().await?;
                Ok::<_, anyhow::Error>((stream, response))
            }
        };
        let (mut stream, response) = match send(sender.clone()).await {
            Ok(ok) => ok,
            // 存量 sender 可能已死：重建一次后重试
            Err(_) => {
                let fresh = self.ensure_sender().await?;
                send(fresh).await?
            }
        };
        let status = response.status().as_u16();
        let response_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let v = value.to_str().ok()?.to_string();
                Some((name.to_string(), v))
            })
            .collect();
        let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
        let mut body_data = Vec::new();
        loop {
            match stream.recv_data().await {
                Ok(Some(mut chunk)) => {
                    body_data.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
                    if body_data.len() > max_body_bytes {
                        anyhow::bail!("response body too large: exceeds {max_body_bytes} bytes");
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(anyhow!("Failed to read response body: {e}")),
            }
        }
        let mut res = build_response(status, &response_headers, HttpResponseBody::Data(body_data));
        if let Ok(Some(trailers)) = stream.recv_trailers().await {
            for (name, value) in trailers.iter() {
                if let Ok(v) = value.to_str() {
                    res.trailers
                        .insert(name.to_string().into(), v.to_string().into());
                }
            }
        }
        decompress_data_response(&mut res, self.auto_decompress)?;
        Ok(res)
    }
}

/// 实验性 WebTransport 客户端；会话协议尚未完整实现。
#[cfg(feature = "webtransport")]
pub struct WebTransport {
    connection: quinn::Connection,
    driver_handle: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "webtransport")]
impl Drop for WebTransport {
    fn drop(&mut self) {
        self.driver_handle.abort();
    }
}

#[cfg(feature = "webtransport")]
impl WebTransport {
    /// 连接到 WebTransport 服务器
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let uri: http::Uri = url.parse()?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("Invalid URL: missing host"))?;
        let port = uri.port_u16().unwrap_or(443);
        let path = uri.path().to_string();

        let endpoint = make_h3_endpoint(super::client_tls_config(vec![b"h3".to_vec()]))?;

        let connection = endpoint
            .connect(format!("{host}:{port}").parse()?, host)?
            .await
            .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;

        // WebTransport 会话经扩展 CONNECT（:protocol = webtransport）建立，
        // 会话存续期间该 CONNECT 流保持开放
        let (mut send_request, driver_handle) = init_h3_client(connection.clone()).await?;

        let req = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri(&path)
            .header(":protocol", "webtransport")
            .header(":scheme", "https")
            .header(":authority", format!("{host}:{port}"))
            .body(())
            .map_err(|e| anyhow!("Failed to build CONNECT request: {e}"))?;

        let mut stream = send_request
            .send_request(req)
            .await
            .map_err(|e| anyhow!("Failed to send CONNECT request: {e}"))?;

        let response = stream
            .recv_response()
            .await
            .map_err(|e| anyhow!("Failed to get response: {e}"))?;

        if response.status() != 200 {
            return Err(anyhow!(
                "WebTransport connection failed with status: {}",
                response.status()
            ));
        }

        // 注意：不要调用 stream.finish()，因为 WebTransport 会话需要保持开放
        // HTTP/3 的 CONNECT 流在 WebTransport 会话期间应该保持开放

        Ok(Self {
            connection,
            driver_handle,
        })
    }

    /// 打开一个新的双向流
    pub async fn open_bi(&self) -> anyhow::Result<crate::WebTransportStream> {
        let (send, recv) = self.connection.open_bi().await?;
        Ok(crate::WebTransportStream::new(send, recv))
    }

    /// 打开一个新的单向流（客户端主动发送）
    pub async fn open_uni(&self) -> anyhow::Result<quinn::SendStream> {
        let send = self.connection.open_uni().await?;
        Ok(send)
    }

    /// 接受一个新的单向接收流
    pub async fn accept_uni(&self) -> anyhow::Result<Option<quinn::RecvStream>> {
        match self.connection.accept_uni().await {
            Ok(recv) => Ok(Some(recv)),
            Err(quinn::ConnectionError::ApplicationClosed(_)) => Ok(None),
            Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(
                "Failed to accept unidirectional stream: {}",
                e
            )),
        }
    }

    /// 发送数据报
    pub async fn send_datagram(&self, data: &[u8]) -> anyhow::Result<()> {
        self.connection.send_datagram(data.to_vec().into())?;
        Ok(())
    }

    /// 接收数据报
    pub async fn recv_datagram(&self) -> anyhow::Result<Vec<u8>> {
        let data = self.connection.read_datagram().await?;
        Ok(data.to_vec())
    }
}
