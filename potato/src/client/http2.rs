#![allow(non_camel_case_types)]
#![cfg(feature = "http2")]

use super::SERVER_STR;
use super::{
    build_response, content_type_is_event_stream, define_client_method, decompress_data_response,
    spawn_gunzip_pump, ClientTlsConfig, ProxyConfig,
};
use super::{define_session_method, http_method_of};
use crate::utils::refstr::Headers;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use anyhow::anyhow;
use bytes::Bytes;
use std::str::FromStr;
use tokio::sync::mpsc;

type H2Sender = h2::client::SendRequest<Bytes>;

pub struct H2SessionImpl {
    pub unique_host: (String, u16),
    pub sender: H2Sender,
    pub conn_handle: tokio::task::JoinHandle<()>,
    /// 会话是否 TLS（false = h2c 明文，请求 :scheme 为 http）
    pub tls: bool,
}

impl H2SessionImpl {
    /// TLS + ALPN h2 会话（get!/post! 等 h2 客户端入口使用）
    pub async fn new(host: String, port: u16) -> anyhow::Result<Self> {
        Self::connect_opts(host, port, true, None, None, None).await
    }

    /// 明文 h2c prior knowledge 会话（gRPC h2c 等内网明文 h2 场景）
    pub async fn new_plaintext(host: String, port: u16) -> anyhow::Result<Self> {
        use tokio::net::TcpStream;

        let tcp_stream = TcpStream::connect((host.as_str(), port)).await?;
        let _ = tcp_stream.set_nodelay(true);

        let (sender, connection) = h2::client::handshake(tcp_stream).await?;

        let conn_handle = tokio::spawn(async move {
            let _ = connection.await;
        });

        Ok(H2SessionImpl {
            unique_host: (host, port),
            sender,
            conn_handle,
            tls: false,
        })
    }

    /// 完整建连入口：TLS 配置 / 代理 / 建连超时全量可选（https 目标经代理
    /// 走 CONNECT 隧道叠加 TLS；http 目标走 h2c prior knowledge）
    pub(crate) async fn connect_opts(
        host: String,
        port: u16,
        use_tls: bool,
        tls_cfg: Option<&ClientTlsConfig>,
        proxy: Option<&ProxyConfig>,
        connect_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<Self> {
        let (stream, tls) = match (use_tls, proxy) {
            (true, Some(proxy)) => {
                // connect_host_via_proxy 返回的已是建成的 HttpStream
                let stream =
                    super::connect_host_via_proxy(proxy, &host, port, true, tls_cfg, connect_timeout)
                        .await?;
                (stream, true)
            }
            (false, Some(proxy)) => {
                let tcp =
                    super::connect_tcp_with_timeout(&proxy.host, proxy.port, connect_timeout)
                        .await?;
                (super::HttpStream::from_tcp(tcp), false)
            }
            (true, None) => {
                let tls_stream =
                    super::connect_host_tls(&host, port, &[b"h2"], tls_cfg, connect_timeout)
                        .await?;
                (super::HttpStream::from_client_tls(tls_stream), true)
            }
            (false, None) => return Self::new_plaintext(host, port).await,
        };
        let (sender, connection) = h2::client::handshake(stream).await?;
        let conn_handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(H2SessionImpl {
            unique_host: (host, port),
            sender,
            conn_handle,
            tls,
        })
    }
}

/// h2 请求核心（会话 do_request 与 SharedH2Client 并发句柄共用）：headers
/// 已应用到 `req`，此处组装 http::Request、发送、收响应并装配（trailers、
/// 自动解压、SSE 起流）。
async fn h2_roundtrip(
    sender: &mut H2Sender,
    req: HttpRequest,
    scheme: &str,
    host: &str,
    port: u16,
    auto_decompress: bool,
) -> anyhow::Result<HttpResponse> {
    let uri_str = format!("{scheme}://{host}:{port}{}", req.url_path);
    let uri: http::Uri = if !req.url_query.is_empty() {
        format!("{uri_str}{}", req.query_string()).parse()?
    } else {
        uri_str.parse()?
    };

    let method_str = http_method_of(&req.method);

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

    let (response_future, stream) = sender.send_request(request, !has_body)?;

    if has_body {
        let mut send_stream = stream;
        send_stream
            .send_data(Bytes::from(req.body.to_vec()), true)
            .map_err(|e| anyhow!("Failed to send request body: {e}"))?;
    }

    let response = response_future.await?;
    let status = response.status().as_u16();
    let response_headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            let value_str = value.to_str().ok()?.to_string();
            Some((name.to_string(), value_str))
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
        let mut body = response.into_body();

        tokio::spawn(async move {
            while let Some(chunk_result) = body.data().await {
                match chunk_result {
                    Ok(chunk) => {
                        if tx.send(chunk.to_vec()).await.is_err() {
                            break;
                        }
                    }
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
            strip_content_encoding(&mut res);
        }
        return Ok(res);
    }

    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    let mut body = response.into_body();
    let mut body_data = Vec::new();
    while let Some(chunk_result) = body.data().await {
        let chunk = chunk_result?;
        body_data.extend_from_slice(&chunk);
        if body_data.len() > max_body_bytes {
            return Err(anyhow!(
                "response body too large: exceeds {max_body_bytes} bytes"
            ));
        }
    }
    let mut res = build_response(status, &response_headers, HttpResponseBody::Data(body_data));
    // trailers（h2 响应尾帧，与 h1 对齐入库）
    if let Some(trailers) = body.trailers().await.ok().flatten() {
        for (name, value) in trailers.iter() {
            if let Ok(v) = value.to_str() {
                res.trailers.insert(name.to_string().into(), v.to_string().into());
            }
        }
    }
    if gunzip {
        decompress_data_response(&mut res, true)?;
    }
    Ok(res)
}

fn strip_content_encoding(res: &mut HttpResponse) {
    res.headers
        .retain(|k, _| !k.as_ref().eq_ignore_ascii_case("content-encoding"));
}

pub struct H2Session {
    pub sess_impl: Option<H2SessionImpl>,
    pub(crate) tls: Option<ClientTlsConfig>,
    pub(crate) proxy: Option<ProxyConfig>,
    pub(crate) proxy_from_env: bool,
    pub(crate) connect_timeout: Option<std::time::Duration>,
    pub(crate) request_timeout: Option<std::time::Duration>,
    pub(crate) auto_decompress: bool,
}

impl Default for H2Session {
    fn default() -> Self {
        Self::new()
    }
}

impl H2Session {
    pub fn new() -> Self {
        Self {
            sess_impl: None,
            tls: None,
            proxy: None,
            proxy_from_env: false,
            connect_timeout: None,
            request_timeout: None,
            auto_decompress: true,
        }
    }

    /// 配置客户端 TLS（自定义根 CA / mTLS / 跳过校验）
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.tls = Some(config);
        self
    }

    /// 配置 HTTP 正向代理（https 目标走 CONNECT 隧道叠加 TLS，http 目标
    /// 走 h2c）
    pub fn with_proxy(mut self, url: &str) -> anyhow::Result<Self> {
        self.proxy = Some(ProxyConfig::from_url(url)?);
        Ok(self)
    }

    /// 启用环境变量代理
    pub fn with_proxy_from_env(mut self) -> Self {
        self.proxy_from_env = true;
        self
    }

    /// 配置建连超时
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

    async fn new_request(
        &mut self,
        method: HttpMethod,
        url: &str,
    ) -> anyhow::Result<(HttpRequest, &mut H2SessionImpl)> {
        let (mut req, use_ssl, port) = HttpRequest::from_url(url, method)?;
        let host = url
            .parse::<http::Uri>()?
            .host()
            .unwrap_or("127.0.0.1")
            .to_string();

        let mut is_same_host = false;
        if let Some(sess_impl) = &mut self.sess_impl {
            let (host1, port1) = &sess_impl.unique_host;
            if (host1, port1) == (&host, &port) {
                is_same_host = true;
            }
        }

        if !is_same_host {
            // 如果已有连接，先关闭
            if let Some(old_impl) = self.sess_impl.take() {
                old_impl.conn_handle.abort();
            }
            // http:// 明文目标走 h2c prior knowledge（对等服务端
            // serve_http2_without_encrypt）；https 目标 TLS + ALPN h2
            let proxy = match self.proxy.clone() {
                Some(proxy) => Some(proxy),
                None if self.proxy_from_env => ProxyConfig::from_env(use_ssl),
                None => None,
            };
            self.sess_impl = Some(
                H2SessionImpl::connect_opts(
                    host,
                    port,
                    use_ssl,
                    self.tls.as_ref(),
                    proxy.as_ref(),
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
        req.version = 20; // HTTP/2 version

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
        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;
        let scheme = if sess_impl.tls { "https" } else { "http" };
        let auto_decompress = self.auto_decompress;
        let (host, port) = sess_impl.unique_host.clone();
        let sender = &mut sess_impl.sender;
        h2_roundtrip(sender, req, scheme, &host, port, auto_decompress).await
    }

    /// 导出可克隆并发句柄（多路复用并发调用，见 SharedH2Client）
    pub fn share(&self) -> anyhow::Result<SharedH2Client> {
        let sess_impl = self
            .sess_impl
            .as_ref()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;
        Ok(SharedH2Client {
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(Some(sess_impl.sender.clone()))),
            host: sess_impl.unique_host.0.clone(),
            port: sess_impl.unique_host.1,
            tls: sess_impl.tls,
            tls_cfg: self.tls.clone(),
            proxy: self.proxy.clone(),
            proxy_from_env: self.proxy_from_env,
            connect_timeout: self.connect_timeout,
            request_timeout: self.request_timeout,
            auto_decompress: self.auto_decompress,
        })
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

/// h2 并发调用句柄：clone 共享同一底层 h2 连接（SendRequest 天然多路复用，
/// 每请求独立 stream）；`from_session`/`H2Session::share` 从现有会话导出，
/// sender 失效自动重建。直连构造用 [`SharedH2Client::connect`]（惰性建连）。
#[derive(Clone)]
pub struct SharedH2Client {
    inner: std::sync::Arc<tokio::sync::Mutex<Option<H2Sender>>>,
    host: String,
    port: u16,
    tls: bool,
    tls_cfg: Option<ClientTlsConfig>,
    proxy: Option<ProxyConfig>,
    proxy_from_env: bool,
    connect_timeout: Option<std::time::Duration>,
    request_timeout: Option<std::time::Duration>,
    auto_decompress: bool,
}

impl SharedH2Client {
    /// 经既有会话导出句柄（共享已建立的连接）
    pub fn from_session(sess: &H2Session) -> anyhow::Result<Self> {
        sess.share()
    }

    /// 直连目标构造（惰性建连：首次 request 时建立）。url 形态
    /// `http://host:port`（h2c）或 `https://host:port`（TLS）。
    pub fn connect(url: &str) -> anyhow::Result<Self> {
        let uri: http::Uri = url.parse().map_err(|e| anyhow!("invalid h2 url: {e}"))?;
        let tls = match uri.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => anyhow::bail!("h2 url scheme must be http (h2c) or https (TLS)"),
        };
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("h2 url missing host"))?
            .to_string();
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Ok(Self {
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
            host,
            port,
            tls,
            tls_cfg: None,
            proxy: None,
            proxy_from_env: false,
            connect_timeout: None,
            request_timeout: None,
            auto_decompress: true,
        })
    }

    /// 配置客户端 TLS（直连构造路径）
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.tls_cfg = Some(config);
        self
    }

    /// 配置 HTTP 正向代理（直连构造路径）
    pub fn with_proxy(mut self, url: &str) -> anyhow::Result<Self> {
        self.proxy = Some(ProxyConfig::from_url(url)?);
        Ok(self)
    }

    /// 配置建连超时（直连构造路径）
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

    async fn ensure_sender(&self) -> anyhow::Result<H2Sender> {
        let mut guard = self.inner.lock().await;
        if let Some(sender) = guard.as_ref() {
            if sender.clone().ready().await.is_ok() {
                return Ok(sender.clone());
            }
            // sender 已死：重建
            *guard = None;
        }
        let proxy = match self.proxy.clone() {
            Some(proxy) => Some(proxy),
            None if self.proxy_from_env => ProxyConfig::from_env(self.tls),
            None => None,
        };
        let fresh = H2SessionImpl::connect_opts(
            self.host.clone(),
            self.port,
            self.tls,
            self.tls_cfg.as_ref(),
            proxy.as_ref(),
            self.connect_timeout,
        )
        .await?;
        // conn_handle drop 后任务脱管继续运行（JoinHandle drop 不 abort），
        // 连接驱动随 sender 存活
        let sender = fresh.sender.clone();
        *guard = Some(fresh.sender);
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
        let mut sender = self.ensure_sender().await?;
        // 经 from_url 组装请求（Host 头/路径解析与会话语义一致）
        let scheme = if self.tls { "https" } else { "http" };
        let full_url = format!("{scheme}://{}:{}{url_path}", self.host, self.port);
        let (mut req, _, _) = HttpRequest::from_url(&full_url, method)?;
        for arg in headers {
            req.apply_header(arg);
        }
        req.body = body.into();
        h2_roundtrip(&mut sender, req, scheme, &self.host, self.port, self.auto_decompress).await
    }
}

define_client_method!(H2Session, get);
define_client_method!(H2Session, post, post_json, post_json_str);
define_client_method!(H2Session, put, put_json, put_json_str);
define_client_method!(H2Session, delete);
define_client_method!(H2Session, head);
define_client_method!(H2Session, options);
define_client_method!(H2Session, patch);
define_client_method!(H2Session, connect);
define_client_method!(H2Session, trace);
