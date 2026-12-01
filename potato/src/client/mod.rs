#![allow(non_camel_case_types)]
#[cfg(feature = "http2")]
pub mod http2;
#[cfg(feature = "http3")]
pub mod http3;

use super::SERVER_STR;
use crate::utils::bytes::CompressExt;
use crate::utils::chunked::{parse_chunked_size, read_chunked_line_end, read_chunked_payload};
use crate::utils::path::strip_path_prefix;
use crate::utils::refstr::{HeaderItem, Headers};
use crate::utils::tcp_stream::HttpStream;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use anyhow::anyhow;
use std::collections::HashMap;
use tokio::net::TcpStream;
use tokio::sync::mpsc::Sender;

fn transfer_encoding_has_chunked(value: &str) -> bool {
    value
        .split(',')
        .any(|item| item.trim().eq_ignore_ascii_case("chunked"))
}

fn response_disallows_body(http_code: u16) -> bool {
    (100..200).contains(&http_code) || http_code == 204 || http_code == 304
}

/// Content-Type 是否指向 text/event-stream（h1/h2/h3 客户端共用）
fn content_type_is_event_stream(value: &str) -> bool {
    value
        .split(';')
        .next()
        .map(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        .unwrap_or(false)
}

fn is_sse_response(res: &HttpResponse) -> bool {
    let is_sse = res
        .get_header("Content-Type")
        .map(content_type_is_event_stream)
        .unwrap_or(false);
    let has_chunked = res
        .get_header("Transfer-Encoding")
        .map(transfer_encoding_has_chunked)
        .unwrap_or(false);
    is_sse && has_chunked
}

/// HttpMethod 映射为 http::Method（未知值回落 GET，h2/h3 客户端共用）
#[cfg(any(feature = "http2", feature = "http3"))]
fn http_method_of(method: &HttpMethod) -> http::Method {
    match method {
        HttpMethod::GET => http::Method::GET,
        HttpMethod::POST => http::Method::POST,
        HttpMethod::PUT => http::Method::PUT,
        HttpMethod::DELETE => http::Method::DELETE,
        HttpMethod::HEAD => http::Method::HEAD,
        HttpMethod::OPTIONS => http::Method::OPTIONS,
        HttpMethod::PATCH => http::Method::PATCH,
        HttpMethod::CONNECT => http::Method::CONNECT,
        HttpMethod::TRACE => http::Method::TRACE,
        _ => http::Method::GET,
    }
}

/// 由状态码与头列表构建 HttpResponse（h2/h3 客户端共用）
#[cfg(any(feature = "http2", feature = "http3"))]
fn build_response(
    status: u16,
    response_headers: &[(String, String)],
    body: HttpResponseBody,
) -> HttpResponse {
    let mut res = HttpResponse::new();
    res.http_code = status;
    for (name, value) in response_headers {
        res.headers.insert(name.clone().into(), value.clone().into());
    }
    res.body = body;
    res
}

/// 从转发头推断上游是否为 https（正向代理两处共用）
fn forward_proto_is_https(req: &HttpRequest) -> bool {
    req.get_header("X-Forwarded-Proto")
        .is_some_and(|proto| proto == "https")
        || req.get_header("X-Forwarded-Proto-Https").is_some()
}

#[cfg(feature = "tls")]
use tokio_rustls::client::TlsStream as ClientTlsStream;

/// 构建校验 webpki-roots 的客户端 TLS 配置（alpn 可选：h1 空 / h2 / h3）
#[cfg(feature = "tls")]
fn client_tls_config(alpn_protocols: Vec<Vec<u8>>) -> tokio_rustls::rustls::ClientConfig {
    let mut root_cert = tokio_rustls::rustls::RootCertStore::empty();
    root_cert.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = tokio_rustls::rustls::ClientConfig::builder()
        .with_root_certificates(root_cert)
        .with_no_client_auth();
    config.alpn_protocols = alpn_protocols;
    config
}

/// 建立带 ALPN 的客户端 TLS 连接（h1 复用与 h2 握手共用）
#[cfg(feature = "tls")]
async fn connect_host_tls(
    host: &str,
    port: u16,
    alpn: &[&[u8]],
) -> anyhow::Result<ClientTlsStream<TcpStream>> {
    let config = client_tls_config(alpn.iter().map(|p| p.to_vec()).collect());
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let dnsname = rustls_pki_types::ServerName::try_from(host.to_string())?;
    let tcp_stream = TcpStream::connect((host, port)).await?;
    let stream = connector.connect(dnsname, tcp_stream).await?;
    Ok(stream)
}

/// 建立到目标主机的客户端连接：TLS 或明文 TCP
async fn connect_host(host: &str, port: u16, use_ssl: bool) -> anyhow::Result<HttpStream> {
    match use_ssl {
        #[cfg(feature = "tls")]
        true => Ok(HttpStream::from_client_tls(
            connect_host_tls(host, port, &[]).await?,
        )),
        #[cfg(not(feature = "tls"))]
        true => Err(anyhow!("unsupported tls during non-tls build"))?,
        false => {
            let tcp_stream = TcpStream::connect((host, port)).await?;
            Ok(HttpStream::from_tcp(tcp_stream))
        }
    }
}

/// 写出请求字节并 flush（flush 必须显式执行的原因见函数体注释）
async fn write_request_to_stream(
    stream: &mut HttpStream,
    req: &HttpRequest,
) -> anyhow::Result<()> {
    stream.write_all(&req.as_bytes()).await?;
    // 写完必须 flush：write_all 返回时密文可能仍滞留 tokio-rustls
    // 内部缓冲（请求超过 socket 发送缓冲 ~64KiB 必现），不 flush 则
    // 尾部永不发出，服务端按 Content-Length 等不到完整 body 后长挂
    // 直至超时（实测部分上游服务回 502）。
    stream.flush().await?;
    Ok(())
}

/// 循环读取直到响应头完整；恶意上游永不补全响应头时按 max_header_bytes 截断
async fn read_until_headers_complete(
    stream: &mut HttpStream,
    buf: &mut Vec<u8>,
) -> anyhow::Result<(HttpResponse, usize)> {
    loop {
        if let Some((res, hdr_len)) = HttpResponse::from_headers_part(&buf[..])? {
            return Ok((res, hdr_len));
        }
        // 恶意服务器可发送永不完整的响应头：限制 header 区大小
        if buf.len() > crate::global_config::ServerConfig::get_max_header_bytes() {
            return Err(anyhow!("response header section too large"));
        }
        let mut tmp_buf = [0u8; 4096];
        let n = stream.read(&mut tmp_buf).await?;
        if n == 0 {
            return Err(anyhow!("connection closed"));
        }
        buf.extend_from_slice(&tmp_buf[..n]);
    }
}

/// 读取响应头；若为 SSE 流式响应则把会话流替换为 duplex 并启动后台解码
/// 任务，返回 `(响应, true)`。由 do_request / do_request_isolated 共用。
async fn read_response_head_or_start_sse(
    sess_impl: &mut SessionImpl,
    buf: &mut Vec<u8>,
    request_method: HttpMethod,
) -> anyhow::Result<(HttpResponse, bool)> {
    let (mut res, hdr_len) = read_until_headers_complete(&mut sess_impl.stream, buf).await?;
    if request_method != HttpMethod::HEAD
        && !response_disallows_body(res.http_code)
        && is_sse_response(&res)
    {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let body_buf = buf[hdr_len..].to_vec();
        res.body = HttpResponseBody::Stream(rx);

        let (duplex_stream, _) = tokio::io::duplex(1);
        let stream = std::mem::replace(
            &mut sess_impl.stream,
            HttpStream::from_duplex_stream(duplex_stream),
        );
        tokio::spawn(async move {
            _ = stream_chunked_body_to_channel(stream, body_buf, tx).await;
        });
        return Ok((res, true));
    }
    Ok((res, false))
}

async fn stream_chunked_body_to_channel(
    mut stream: HttpStream,
    mut buf: Vec<u8>,
    tx: Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    // 恶意服务器可声明超大 chunk 滴数据：限制单 chunk 与元数据行大小
    // （字节级解析循环与 full 侧请求/响应 read_chunked_body 共用
    // utils::chunked；本侧 EOF 语义为干净结束）
    let max_body = crate::global_config::ServerConfig::get_max_body_bytes();
    let mut total_body = 0usize;
    let mut cursor = 0usize;
    let mut tmp_buf = [0u8; 8192];
    loop {
        let Some(line_end) =
            read_chunked_line_end(&mut buf, &mut stream, cursor, &mut tmp_buf, "metadata")
                .await?
        else {
            return Ok(());
        };
        let chunk_size = parse_chunked_size(&buf, cursor, line_end)?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            return Ok(());
        }
        if chunk_size > max_body || total_body.saturating_add(chunk_size) > max_body {
            return Err(anyhow!("response body too large: exceeds {max_body} bytes"));
        }
        total_body += chunk_size;

        if !read_chunked_payload(&mut buf, &mut stream, cursor, chunk_size, &mut tmp_buf).await? {
            return Ok(());
        }

        if tx
            .send(buf[cursor..cursor + chunk_size].to_vec())
            .await
            .is_err()
        {
            return Ok(());
        }

        cursor += chunk_size + 2;
        if cursor > 8192 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }
}

/// 通用流式 body 读取函数，支持 chunked 和非 chunked 模式
/// 将读取到的原始数据（chunked 会解码）发送到 channel
async fn stream_body_to_channel(
    stream: HttpStream,
    buf: Vec<u8>,
    tx: Sender<Vec<u8>>,
    is_chunked: bool,
) -> anyhow::Result<()> {
    if is_chunked {
        // chunked 模式与 SSE 透传共用同一解码实现
        return stream_chunked_body_to_channel(stream, buf, tx).await;
    }
    // 非 chunked 模式：直接转发已有数据和后续读取的数据
    let mut stream = stream;
    if !buf.is_empty() && tx.send(buf).await.is_err() {
        return Ok(());
    }
    let mut tmp_buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp_buf).await?;
        if n == 0 {
            break;
        }
        if tx.send(tmp_buf[..n].to_vec()).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// 会话便捷方法族生成（h1/h2/h3 三类会话共用）：`$dispatch` 选择
/// do_request / do_request_isolated，`$new_req` 为 new_request 类方法名
/// （各会话的该方法统一返回 `(HttpRequest, _)` 元组形态）。
macro_rules! define_session_method {
    ($dispatch:ident, $new_req:ident, $fn_name:ident, $method:ident) => {
        pub async fn $fn_name(
            &mut self,
            url: &str,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            let (mut req, _) = self.$new_req(HttpMethod::$method, url).await?;
            for arg in args.into_iter() {
                req.apply_header(arg);
            }
            self.$dispatch(req).await
        }
    };

    ($dispatch:ident, $new_req:ident, $fn_name:ident, $fn_name2:ident, $fn_name3:ident, $method:ident) => {
        pub async fn $fn_name(
            &mut self,
            url: &str,
            body: Vec<u8>,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            let (mut req, _) = self.$new_req(HttpMethod::$method, url).await?;
            req.body = body.into();
            for arg in args.into_iter() {
                req.apply_header(arg);
            }
            self.$dispatch(req).await
        }

        pub async fn $fn_name2(
            &mut self,
            url: &str,
            body: serde_json::Value,
            mut args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            args.push(Headers::Content_Type("application/json".into()));
            self.$fn_name(url, serde_json::to_vec(&body)?, args).await
        }

        pub async fn $fn_name3(
            &mut self,
            url: &str,
            body: String,
            mut args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            args.push(Headers::Content_Type("application/json".into()));
            self.$fn_name(url, body.into_bytes(), args).await
        }
    };
}
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) use define_session_method;

pub struct SessionImpl {
    pub unique_host: (String, bool, u16),
    pub stream: HttpStream,
}

impl SessionImpl {
    pub async fn new(host: String, use_ssl: bool, port: u16) -> anyhow::Result<Self> {
        let stream = connect_host(&host, port, use_ssl).await?;
        Ok(SessionImpl {
            unique_host: (host, use_ssl, port),
            stream,
        })
    }
}

pub struct Session {
    pub sess_impl: Option<SessionImpl>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Self { sess_impl: None }
    }

    pub async fn new_request(
        &mut self,
        method: HttpMethod,
        url: &str,
    ) -> anyhow::Result<HttpRequest> {
        let (mut req, use_ssl, port) = HttpRequest::from_url(url, method)?;
        let host = url
            .parse::<http::Uri>()?
            .host()
            .unwrap_or("127.0.0.1")
            .to_string();
        let mut is_same_host = false;
        if let Some(sess_impl) = &mut self.sess_impl {
            let (host1, use_ssl1, port1) = &sess_impl.unique_host;
            if (host1, use_ssl1, port1) == (&host, &use_ssl, &port) {
                is_same_host = true;
            }
        }
        if !is_same_host {
            self.sess_impl = Some(SessionImpl::new(host, use_ssl, port).await?);
        }
        req.apply_header(Headers::User_Agent(SERVER_STR.clone()));
        Ok(req)
    }

    /// new_request 的元组化包装：define_session_method! 宏要求所有会话的
    /// new_request 类方法统一返回 `(HttpRequest, _)` 形态
    async fn new_request_pair(
        &mut self,
        method: HttpMethod,
        url: &str,
    ) -> anyhow::Result<(HttpRequest, ())> {
        let req = self.new_request(method, url).await?;
        Ok((req, ()))
    }

    pub async fn do_request(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let request_method = req.method;
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut sse_response: Option<HttpResponse> = None;
        {
            let sess_impl = self.session_impl()?;
            write_request_to_stream(&mut sess_impl.stream, &req).await?;
            let (res, is_sse) =
                read_response_head_or_start_sse(sess_impl, &mut buf, request_method).await?;
            if is_sse {
                sse_response = Some(res);
            }
        }
        if let Some(res) = sse_response {
            self.sess_impl = None;
            return Ok(res);
        }
        let sess_impl = self.session_impl()?;
        let (res, consumed) = HttpResponse::from_stream_with_request_method(
            &mut buf,
            &mut sess_impl.stream,
            Some(request_method),
        )
        .await?;
        // 丢弃已消费的数据，避免影响后续请求解析
        if consumed > 0 && consumed <= buf.len() {
            buf.drain(..consumed);
        }
        // 如果响应头中包含 Connection: close，关闭连接避免复用已断开的连接
        if let Some(conn) = res.get_header("Connection") {
            if conn.eq_ignore_ascii_case("close") {
                self.sess_impl = None;
            }
        }
        // 恶意服务器可能对 HEAD 响应附带 body（RFC 禁止）；skip_body 后
        // 这些字节会滞留在连接中污染下一次响应解析，HEAD 一律不复用连接
        if request_method == HttpMethod::HEAD {
            self.sess_impl = None;
        }
        Ok(res)
    }

    /// 发送请求并返回完整响应（自动处理连接建立和响应读取）
    pub async fn do_request_isolated(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let request_method = req.method;
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        {
            let sess_impl = self.session_impl()?;
            write_request_to_stream(&mut sess_impl.stream, &req).await?;
            let (res, is_sse) =
                read_response_head_or_start_sse(sess_impl, &mut buf, request_method).await?;
            if is_sse {
                // SSE 连接已被后台任务接管；独立请求模式一概不复用连接
                self.sess_impl = None;
                return Ok(res);
            }
        }
        // 在独立的代码块中读取响应体，避免借用冲突
        let (res, _consumed) = {
            let sess_impl = self.session_impl()?;
            HttpResponse::from_stream_with_request_method(
                &mut buf,
                &mut sess_impl.stream,
                Some(request_method),
            )
            .await?
        };
        // 独立请求模式：总是关闭连接
        self.sess_impl = None;
        Ok(res)
    }

    fn session_impl(&mut self) -> anyhow::Result<&mut SessionImpl> {
        self.sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))
    }

    define_session_method!(do_request, new_request_pair, get, GET);
    define_session_method!(do_request, new_request_pair, post, post_json, post_json_str, POST);
    define_session_method!(do_request, new_request_pair, put, put_json, put_json_str, PUT);
    define_session_method!(do_request, new_request_pair, delete, DELETE);
    define_session_method!(do_request, new_request_pair, head, HEAD);
    define_session_method!(do_request, new_request_pair, options, OPTIONS);
    define_session_method!(do_request, new_request_pair, connect, CONNECT);
    define_session_method!(do_request, new_request_pair, patch, PATCH);
    define_session_method!(do_request, new_request_pair, trace, TRACE);

    define_session_method!(do_request_isolated, new_request_pair, get_isolated, GET);
    define_session_method!(
        do_request_isolated,
        new_request_pair,
        post_isolated,
        post_json_isolated,
        post_json_str_isolated,
        POST
    );
    define_session_method!(
        do_request_isolated,
        new_request_pair,
        put_isolated,
        put_json_isolated,
        put_json_str_isolated,
        PUT
    );
    define_session_method!(do_request_isolated, new_request_pair, delete_isolated, DELETE);
    define_session_method!(do_request_isolated, new_request_pair, head_isolated, HEAD);
    define_session_method!(do_request_isolated, new_request_pair, options_isolated, OPTIONS);
    define_session_method!(do_request_isolated, new_request_pair, connect_isolated, CONNECT);
    define_session_method!(do_request_isolated, new_request_pair, patch_isolated, PATCH);
    define_session_method!(do_request_isolated, new_request_pair, trace_isolated, TRACE);
}

/// 无会话便捷入口族生成（每次新建会话，h1/h2/h3 共用）
macro_rules! define_client_method {
    ($session:ident, $fn_name:ident) => {
        pub async fn $fn_name(url: &str, args: Vec<Headers>) -> anyhow::Result<HttpResponse> {
            $session::new().$fn_name(url, args).await
        }
    };
    ($session:ident, $fn_name:ident, $fn_name2:ident, $fn_name3:ident) => {
        pub async fn $fn_name(
            url: &str,
            body: Vec<u8>,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            $session::new().$fn_name(url, body, args).await
        }

        pub async fn $fn_name2(
            url: &str,
            body: serde_json::Value,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            $session::new().$fn_name2(url, body, args).await
        }

        pub async fn $fn_name3(
            url: &str,
            body: String,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            $session::new().$fn_name3(url, body, args).await
        }
    };
}
#[cfg(any(feature = "http2", feature = "http3"))]
pub(crate) use define_client_method;
define_client_method!(Session, get);
define_client_method!(Session, post, post_json, post_json_str);
define_client_method!(Session, put, put_json, put_json_str);
define_client_method!(Session, delete);
define_client_method!(Session, head);
define_client_method!(Session, options);
define_client_method!(Session, connect);
define_client_method!(Session, patch);
define_client_method!(Session, trace);

/// HTTP 协议版本选择器
#[derive(Clone, Debug)]
pub enum HttpVersion {
    /// HTTP/1.1 (默认)
    Http11,
    /// HTTP/2
    #[cfg(feature = "http2")]
    Http2,
    /// HTTP/3 (根据URL scheme自动选择加密模式)
    #[cfg(feature = "http3")]
    Http3,
}

/// URL 包装器，用于指定 HTTP 协议版本
pub struct VersionedUrl {
    pub url: String,
    pub version: HttpVersion,
}

/// 创建 HTTP/1.1 URL（默认，可省略）
pub fn http11(url: impl Into<String>) -> VersionedUrl {
    VersionedUrl {
        url: url.into(),
        version: HttpVersion::Http11,
    }
}

/// 创建 HTTP/2 URL
#[cfg(feature = "http2")]
pub fn http2(url: impl Into<String>) -> VersionedUrl {
    VersionedUrl {
        url: url.into(),
        version: HttpVersion::Http2,
    }
}

/// 创建 HTTP/3 URL (根据URL scheme自动选择加密模式: https=加密, http=无加密)
#[cfg(feature = "http3")]
pub fn http3(url: impl Into<String>) -> VersionedUrl {
    VersionedUrl {
        url: url.into(),
        version: HttpVersion::Http3,
    }
}

/// 版本分发便捷函数族生成：`$fn_name` 为生成的 `*_versioned` 函数名，
/// `$base` 为按 VersionedUrl 分发的底层实现函数名
macro_rules! define_versioned_method {
    ($doc:literal, $fn_name:ident, $base:ident) => {
        #[doc = $doc]
        pub async fn $fn_name(
            versioned_url: VersionedUrl,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            match versioned_url.version {
                HttpVersion::Http11 => $base(&versioned_url.url, args).await,
                #[cfg(feature = "http2")]
                HttpVersion::Http2 => crate::client::http2::$base(&versioned_url.url, args).await,
                #[cfg(feature = "http3")]
                HttpVersion::Http3 => crate::client::http3::$base(&versioned_url.url, args).await,
            }
        }
    };
    ($doc:literal, $fn_name:ident, $base:ident, $body_ty:ty) => {
        #[doc = $doc]
        pub async fn $fn_name(
            versioned_url: VersionedUrl,
            body: $body_ty,
            args: Vec<Headers>,
        ) -> anyhow::Result<HttpResponse> {
            match versioned_url.version {
                HttpVersion::Http11 => $base(&versioned_url.url, body, args).await,
                #[cfg(feature = "http2")]
                HttpVersion::Http2 => {
                    crate::client::http2::$base(&versioned_url.url, body, args).await
                }
                #[cfg(feature = "http3")]
                HttpVersion::Http3 => {
                    crate::client::http3::$base(&versioned_url.url, body, args).await
                }
            }
        }
    };
}
define_versioned_method!(
    "统一的 GET 请求函数，根据 URL 版本选择器自动选择协议",
    get_versioned,
    get
);
define_versioned_method!("统一的 POST 请求函数", post_versioned, post, Vec<u8>);
define_versioned_method!(
    "统一的 POST JSON 请求函数",
    post_json_versioned,
    post_json,
    serde_json::Value
);
define_versioned_method!(
    "统一的 POST JSON String 请求函数",
    post_json_str_versioned,
    post_json_str,
    String
);
define_versioned_method!("统一的 PUT 请求函数", put_versioned, put, Vec<u8>);
define_versioned_method!(
    "统一的 PUT JSON 请求函数",
    put_json_versioned,
    put_json,
    serde_json::Value
);
define_versioned_method!(
    "统一的 PUT JSON String 请求函数",
    put_json_str_versioned,
    put_json_str,
    String
);
define_versioned_method!("统一的 DELETE 请求函数", delete_versioned, delete);
define_versioned_method!("统一的 HEAD 请求函数", head_versioned, head);
define_versioned_method!("统一的 OPTIONS 请求函数", options_versioned, options);
define_versioned_method!("统一的 PATCH 请求函数", patch_versioned, patch);

#[doc(hidden)]
#[macro_export]
macro_rules! __potato_headers_vec {
    () => {
        Vec::<$crate::Headers>::new()
    };
    ($($header:ident = $value:expr),+ $(,)?) => {{
        vec![$($crate::Headers::$header(($value).into())),+]
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __potato_push_header {
    ($headers:expr, $key:literal = $value:expr) => {{
        $headers.push($crate::Headers::Custom(($key.into(), ($value).into())));
    }};
    ($headers:expr, $header:ident = $value:expr) => {{
        $headers.push($crate::Headers::$header(($value).into()));
    }};
    ($headers:expr, Custom($key:expr) = $value:expr) => {{
        $headers.push($crate::Headers::Custom((($key).into(), ($value).into())));
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __potato_parse_headers {
    ($headers:expr,) => {};
    ($headers:expr, $key:literal = $value:expr, $($rest:tt)+) => {{
        $headers.push($crate::Headers::Custom(($key.into(), ($value).into())));
        $crate::__potato_parse_headers!($headers, $($rest)+);
    }};
    ($headers:expr, $header:ident = $value:expr, $($rest:tt)+) => {{
        $headers.push($crate::Headers::$header(($value).into()));
        $crate::__potato_parse_headers!($headers, $($rest)+);
    }};
    ($headers:expr, Custom($key:expr) = $value:expr, $($rest:tt)+) => {{
        $headers.push($crate::Headers::Custom((($key).into(), ($value).into())));
        $crate::__potato_parse_headers!($headers, $($rest)+);
    }};
    ($headers:expr, $key:literal = $value:expr) => {{
        $headers.push($crate::Headers::Custom(($key.into(), ($value).into())));
    }};
    ($headers:expr, $header:ident = $value:expr) => {{
        $headers.push($crate::Headers::$header(($value).into()));
    }};
    ($headers:expr, Custom($key:expr) = $value:expr) => {{
        $headers.push($crate::Headers::Custom((($key).into(), ($value).into())));
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! __potato_detect_url_version {
    // 检测 http11() 包装器
    (http11($url:expr)) => {
        $crate::client::http11($url)
    };
    // 检测 http2() 包装器
    (http2($url:expr)) => {
        $crate::client::http2($url)
    };
    // 检测 http3() 包装器
    (http3($url:expr)) => {
        $crate::client::http3($url)
    };
    // 默认情况：直接使用 URL（HTTP/1.1）
    ($url:expr) => {
        $crate::client::http11($url)
    };
}

/// 无 body 方法的版本分发展开（get!/delete!/head!/options!/patch! 共用）
#[doc(hidden)]
#[macro_export]
macro_rules! __potato_versioned_call {
    ($fn_name:ident, $url:expr $(,)?) => {{
        let versioned_url = $crate::__potato_detect_url_version!($url);
        $crate::$fn_name(versioned_url, $crate::__potato_headers_vec!())
    }};
    ($fn_name:ident, $url:expr, $($tt:tt)+) => {{
        let versioned_url = $crate::__potato_detect_url_version!($url);
        let mut headers = Vec::<$crate::Headers>::new();
        $crate::__potato_parse_headers!(headers, $($tt)+);
        $crate::$fn_name(versioned_url, headers)
    }};
}

/// 带 body 方法的版本分发展开（post!/put! 共用）
#[doc(hidden)]
#[macro_export]
macro_rules! __potato_versioned_body_call {
    ($fn_name:ident, $url:expr, $body:expr $(,)?) => {{
        let versioned_url = $crate::__potato_detect_url_version!($url);
        $crate::$fn_name(versioned_url, $body, $crate::__potato_headers_vec!())
    }};
    ($fn_name:ident, $url:expr, $body:expr, $($tt:tt)+) => {{
        let versioned_url = $crate::__potato_detect_url_version!($url);
        let mut headers = Vec::<$crate::Headers>::new();
        $crate::__potato_parse_headers!(headers, $($tt)+);
        $crate::$fn_name(versioned_url, $body, headers)
    }};
}

#[macro_export]
macro_rules! get {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_call!(get_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! delete {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_call!(delete_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! head {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_call!(head_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! options {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_call!(options_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! patch {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_call!(patch_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! connect {
    ($url:expr $(,)?) => {
        $crate::connect($url, $crate::__potato_headers_vec!())
    };
    ($url:expr, $($tt:tt)+) => {{
        let mut headers = Vec::<$crate::Headers>::new();
        $crate::__potato_parse_headers!(headers, $($tt)+);
        $crate::connect($url, headers)
    }};
}

#[macro_export]
macro_rules! trace {
    ($url:expr $(,)?) => {
        $crate::trace($url, $crate::__potato_headers_vec!())
    };
    ($url:expr, $($tt:tt)+) => {{
        let mut headers = Vec::<$crate::Headers>::new();
        $crate::__potato_parse_headers!(headers, $($tt)+);
        $crate::trace($url, headers)
    }};
}

#[macro_export]
macro_rules! post {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_body_call!(post_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! put {
    ($($arg:tt)*) => {
        $crate::__potato_versioned_body_call!(put_versioned, $($arg)*)
    };
}

#[macro_export]
macro_rules! websocket {
    ($url:expr $(,)?) => {
        $crate::Websocket::connect($url, $crate::__potato_headers_vec!())
    };
    ($url:expr, $($tt:tt)+) => {{
        let mut headers = Vec::<$crate::Headers>::new();
        $crate::__potato_parse_headers!(headers, $($tt)+);
        $crate::Websocket::connect($url, headers)
    }};
}

pub struct TransferSession {
    pub req_path_prefix: String,
    pub dest_url: Option<String>,
    #[cfg(feature = "ssh")]
    pub jumpbox_srv: Option<russh::client::Handle<AuthHandler>>,
    pub conns: HashMap<(String, bool, u16), HttpStream>,
}

fn parse_connection_option_tokens(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn is_known_hop_by_hop_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("Connection")
        || name.eq_ignore_ascii_case("Keep-Alive")
        || name.eq_ignore_ascii_case("Proxy-Authenticate")
        || name.eq_ignore_ascii_case("Proxy-Authorization")
        || name.eq_ignore_ascii_case("TE")
        || name.eq_ignore_ascii_case("Trailer")
        || name.eq_ignore_ascii_case("Transfer-Encoding")
        || name.eq_ignore_ascii_case("Upgrade")
        // Widely used de-facto hop-by-hop field in proxy deployments.
        || name.eq_ignore_ascii_case("Proxy-Connection")
}

fn format_host_header_value(host: &str, port: u16, use_ssl: bool) -> String {
    let normalized_host = if host.contains(':') && !host.starts_with('[') && !host.ends_with(']') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let default_port = if use_ssl { 443 } else { 80 };
    if port == default_port {
        normalized_host
    } else {
        format!("{normalized_host}:{port}")
    }
}

fn strip_hop_by_hop_request_headers(req: &mut HttpRequest) {
    let connection_tokens = req
        .get_header_key(HeaderItem::Connection)
        .map(parse_connection_option_tokens)
        .unwrap_or_default();
    req.headers.retain(|key, _| {
        let header_name = key.to_str();
        !is_known_hop_by_hop_header(header_name)
            && !connection_tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case(header_name))
    });
}

fn strip_hop_by_hop_response_headers(res: &mut HttpResponse) {
    let connection_tokens = res
        .get_header("Connection")
        .map(parse_connection_option_tokens)
        .unwrap_or_default();
    res.headers.retain(|key, _| {
        let header_name = key.as_ref();
        !is_known_hop_by_hop_header(header_name)
            && !connection_tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case(header_name))
    });
}

impl TransferSession {
    pub fn from_forward_proxy() -> Self {
        TransferSession {
            req_path_prefix: "/".to_string(),
            dest_url: None,
            #[cfg(feature = "ssh")]
            jumpbox_srv: None,
            conns: HashMap::new(),
        }
    }

    pub fn from_reverse_proxy(
        req_path_prefix: impl Into<String>,
        dest_url: impl Into<String>,
    ) -> Self {
        TransferSession {
            req_path_prefix: req_path_prefix.into(),
            dest_url: Some(dest_url.into()),
            #[cfg(feature = "ssh")]
            jumpbox_srv: None,
            conns: HashMap::new(),
        }
    }

    #[cfg(feature = "ssh")]
    pub async fn with_ssh_jumpbox(&mut self, jumpbox: &SshJumpboxInfo) -> anyhow::Result<()> {
        use std::sync::Arc;
        let config = Arc::new(russh::client::Config::default());

        let parsed_public_key = jumpbox
            .host_public_key
            .parse::<russh::keys::PublicKey>()
            .map_err(|err| anyhow!("Invalid SSH jumpbox host public key: {err}"))?;
        let host_public_key = russh::keys::PublicKey::new(parsed_public_key.key_data().clone(), "");
        let mut handle = russh::client::connect(
            config,
            (&jumpbox.host[..], jumpbox.port),
            AuthHandler { host_public_key },
        )
        .await?;

        let auth_result = handle
            .authenticate_password(jumpbox.username.clone(), jumpbox.password.clone())
            .await?;
        if auth_result != russh::client::AuthResult::Success {
            Err(anyhow!("Authentication failed for SSH jumpbox"))?;
        }
        self.jumpbox_srv = Some(handle);
        Ok(())
    }

    pub async fn transfer(
        &mut self,
        req: &mut HttpRequest,
        modify_content: bool,
    ) -> anyhow::Result<HttpResponse> {
        if req.is_websocket() {
            return self.transfer_websocket(req).await;
        }

        let (dest_host, dest_use_ssl, dest_port) = if let Some(ref dest_url) = self.dest_url {
            let uri = dest_url.parse::<http::Uri>()?;
            let host = uri.host().unwrap_or("localhost");
            let use_ssl = uri.scheme() == Some(&http::uri::Scheme::HTTPS);
            let port = uri.port_u16().unwrap_or(if use_ssl { 443 } else { 80 });

            if self.req_path_prefix != "/" {
                let orig_path = req.url_path.to_string();
                if let Some(new_path) = strip_path_prefix(&orig_path, &self.req_path_prefix) {
                    req.url_path = new_path.to_string().into();
                }
            }

            (host.to_string(), use_ssl, port)
        } else {
            let host_header = req.get_header("Host").unwrap_or("localhost");
            let authority = host_header
                .parse::<http::uri::Authority>()
                .ok()
                .or_else(|| {
                    format!("{host_header}:80")
                        .parse::<http::uri::Authority>()
                        .ok()
                });
            let host = authority
                .as_ref()
                .map(|a| a.host())
                .unwrap_or("localhost")
                .to_string();

            let (use_ssl, port) = if req.method == HttpMethod::CONNECT {
                (true, 443)
            } else {
                let port_from_header =
                    authority.as_ref().and_then(|a| a.port_u16()).or_else(|| {
                        host_header
                            .split_once(':')
                            .and_then(|(_, p)| p.parse::<u16>().ok())
                    });

                let use_ssl =
                    forward_proto_is_https(req) || port_from_header.is_some_and(|p| p == 443);
                let port = port_from_header.unwrap_or(if use_ssl { 443 } else { 80 });

                (use_ssl, port)
            };

            (host, use_ssl, port)
        };

        let conn_key = (dest_host.clone(), dest_use_ssl, dest_port);
        let mut stream = if let Some(stream) = self.conns.remove(&conn_key) {
            stream
        } else {
            #[cfg(not(feature = "ssh"))]
            let new_stream = None;
            #[cfg(feature = "ssh")]
            let mut new_stream = None;
            #[cfg(feature = "ssh")]
            if let Some(jumpbox_srv) = &self.jumpbox_srv {
                let mut channel = jumpbox_srv
                    .channel_open_direct_tcpip(&dest_host, dest_port as u32, "127.0.0.1", 0)
                    .await
                    .map_err(|p| anyhow!("Failed to connect {dest_host} over ssh: {p}"))?;

                let (stream1, stream2) = tokio::io::duplex(65536);

                let (mut reader, mut writer) = tokio::io::split(stream2);

                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buffer = vec![0u8; 8192];
                    loop {
                        tokio::select! {
                            msg = channel.wait() => {
                                match msg {
                                    Some(russh::ChannelMsg::Data { data }) => {
                                        if writer.write_all(&data).await.is_err() {
                                            break;
                                        }
                                        if writer.flush().await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(_) => continue,
                                    None => break,
                                }
                            },
                            result = reader.read(&mut buffer) => {
                                match result {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if channel.data(&buffer[..n]).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            },
                        }
                    }
                });

                new_stream = Some(HttpStream::from_duplex_stream(stream1));
            }
            match new_stream {
                Some(new_stream) => new_stream,
                None => connect_host(&dest_host, dest_port, dest_use_ssl).await?,
            }
        };

        strip_hop_by_hop_request_headers(req);
        req.version = 11;
        req.set_header(
            HeaderItem::Host,
            format_host_header_value(&dest_host, dest_port, dest_use_ssl),
        );
        let request_method = req.method;
        write_request_to_stream(&mut stream, req).await?;

        // 读取响应头，判断是否为流式响应
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let (mut res, hdr_len) = read_until_headers_complete(&mut stream, &mut buf).await?;

        let skip_body =
            request_method == HttpMethod::HEAD || response_disallows_body(res.http_code);
        let is_chunked = res
            .get_header("Transfer-Encoding")
            .map(transfer_encoding_has_chunked)
            .unwrap_or(false);
        let has_content_encoding = res.get_header("Content-Encoding").is_some();
        let is_streaming = !skip_body
            && !has_content_encoding
            && (is_chunked || !res.headers.contains_key("Content-Length"));

        if is_streaming {
            // 流式转发：将后续 body 数据通过后台任务写入 channel
            let body_buf = buf[hdr_len..].to_vec();
            let (tx, rx) = tokio::sync::mpsc::channel(64);

            tokio::spawn(async move {
                _ = stream_body_to_channel(stream, body_buf, tx, is_chunked).await;
            });

            res.body = HttpResponseBody::Stream(rx);
        } else {
            // 非流式：使用原有逻辑完整读取响应
            let (res_complete, _) = HttpResponse::from_stream_with_request_method(
                &mut buf,
                &mut stream,
                Some(request_method),
            )
            .await?;
            res = res_complete;
            // 上游宣告 close 的连接不可回池（复用会写失败或污染响应）
            let reusable = res
                .get_header("Connection")
                .map(|conn| !conn.eq_ignore_ascii_case("close"))
                .unwrap_or(true);
            if reusable {
                // 将连接放回连接池以便复用
                self.conns.insert(conn_key, stream);
            }
        }

        strip_hop_by_hop_response_headers(&mut res);

        if modify_content {
            let gzip_encoding = res
                .get_header("Content-Encoding")
                .map(|s| s.to_lowercase() == "gzip");
            if let HttpResponseBody::Data(ref mut body_data) = res.body {
                if let Some(ref dest_url) = self.dest_url {
                    let proxy_url = if dest_url.ends_with('/') {
                        &dest_url[..dest_url.len() - 1]
                    } else {
                        dest_url.as_str()
                    };
                    let path = if self.req_path_prefix.ends_with('/') {
                        &self.req_path_prefix[..self.req_path_prefix.len() - 1]
                    } else {
                        self.req_path_prefix.as_str()
                    };
                    // gzip 内容解压替换后再压缩回写；其余压缩格式跳过，明文直接替换
                    let replaced = match gzip_encoding {
                        Some(true) => body_data
                            .decompress()
                            .ok()
                            .and_then(|data| {
                                std::str::from_utf8(&data)
                                    .ok()
                                    .map(|s| s.replace(proxy_url, path).into_bytes())
                            })
                            .and_then(|data| data.compress().ok()),
                        Some(false) => None,
                        None => std::str::from_utf8(body_data)
                            .ok()
                            .map(|s| s.replace(proxy_url, path).into_bytes()),
                    };
                    if let Some(data) = replaced {
                        *body_data = data;
                    }
                }
            }
            if let HttpResponseBody::Data(ref body_data) = res.body {
                res.headers.insert(
                    "Content-Length".to_string().into(),
                    body_data.len().to_string().into(),
                );
            }
        }

        Ok(res)
    }

    async fn transfer_websocket(&mut self, req: &mut HttpRequest) -> anyhow::Result<HttpResponse> {
        fn build_websocket_url(
            scheme_opt: Option<&str>,
            host: &str,
            port: u16,
            path: &str,
            query_str: String,
        ) -> String {
            let scheme = match scheme_opt {
                Some("https") | Some("wss") => "wss",
                _ => "ws",
            };
            let port_str = match (scheme, port) {
                ("wss", 443) | ("ws", 80) => "".to_string(),
                _ => format!(":{port}"),
            };
            format!("{scheme}://{host}{port_str}{path}{query_str}")
        }

        let dest_url = if let Some(ref dest_url_str) = self.dest_url {
            let uri = dest_url_str.parse::<http::Uri>()?;
            let path = if self.req_path_prefix != "/" {
                let orig_path = req.url_path.to_string();
                strip_path_prefix(&orig_path, &self.req_path_prefix)
                    .unwrap_or(&orig_path)
                    .to_string()
            } else {
                req.url_path.to_string()
            };

            let host = uri.host().unwrap_or("localhost");
            let port =
                uri.port_u16()
                    .unwrap_or(if uri.scheme() == Some(&http::uri::Scheme::HTTPS) {
                        443
                    } else {
                        80
                    });
            build_websocket_url(uri.scheme_str(), host, port, &path, req.query_string())
        } else {
            let host = req.get_header_host().unwrap_or("localhost");

            // 目标 scheme 只由显式的转发头/路径决定；不要用域名后缀启发式
            // 猜测（`.com` 不代表 https），猜错会静默降级为明文 ws。
            let use_ssl = forward_proto_is_https(req)
                || req
                    .get_header("X-Forwarded-Proto")
                    .is_some_and(|proto| proto == "wss")
                || req.url_path.starts_with("https");

            let (host_part, port_part) = host.split_once(':').unwrap_or((host, ""));

            let port = port_part
                .parse::<u16>()
                .unwrap_or(if use_ssl { 443 } else { 80 });

            let query_str = req.query_string();

            build_websocket_url(
                if use_ssl { Some("https") } else { None },
                host_part,
                port,
                &req.url_path,
                query_str,
            )
        };

        let mut headers = Vec::new();
        for (key, value) in req.headers.iter() {
            if key.to_str() == "Host" {
                continue;
            }
            headers.push(crate::Headers::Custom((
                key.to_str().to_string(),
                value.to_string(),
            )));
        }

        let mut target_ws = crate::Websocket::connect(&dest_url, headers)
            .await
            .map_err(|err| anyhow::anyhow!("Failed to connect to {dest_url}: {err}"))?;

        let mut client_ws = req
            .upgrade_websocket()
            .await
            .map_err(|err| anyhow::anyhow!("Failed to upgrade to websocket: {err}"))?;

        loop {
            tokio::select! {
                frame = target_ws.recv() => {
                    match frame {
                        Ok(frame) => if client_ws.send(frame).await.is_err() {
                            break;
                        },
                        Err(_) => break,
                    }
                },
                frame = client_ws.recv() => {
                    match frame {
                        Ok(frame) => if target_ws.send(frame).await.is_err() {
                            break;
                        },
                        Err(_) => break,
                    }
                },
            };
        }

        Ok(HttpResponse::empty())
    }
}

#[cfg(feature = "ssh")]
pub struct AuthHandler {
    host_public_key: russh::keys::PublicKey,
}
#[cfg(feature = "ssh")]
impl russh::client::Handler for AuthHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(matches!(
            server_public_key,
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. }
                if *key == self.host_public_key
        ))
    }
}

#[derive(Clone)]
pub struct SshJumpboxInfo {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub host_public_key: String,
}

// WebTransport 客户端实现 - 完整的实现在 crate::webtransport 模块中
// webtransport 类型已通过 lib.rs 中的 `pub use webtransport::*;` 导出

#[cfg(feature = "webtransport")]
pub use http3::WebTransport;

#[cfg(test)]
mod tests {
    use super::format_host_header_value;
    #[cfg(feature = "ssh")]
    use super::{AuthHandler, SshJumpboxInfo};
    #[cfg(feature = "ssh")]
    use russh::client::Handler;

    #[cfg(feature = "ssh")]
    #[test]
    fn ssh_jumpbox_info_requires_host_public_key() {
        let jumpbox = SshJumpboxInfo {
            host: "jump.example".to_string(),
            port: 22,
            username: "user".to_string(),
            password: "password".to_string(),
            host_public_key:
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILfVeAL+lhYAjKCcZXMwe4/zvdtyvBzCZNDZgvY/Co05 test"
                    .to_string(),
        };
        assert_eq!(jumpbox.port, 22);
    }

    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn ssh_host_key_check_is_exact() {
        let expected =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILfVeAL+lhYAjKCcZXMwe4/zvdtyvBzCZNDZgvY/Co05"
                .parse::<russh::keys::PublicKey>()
                .unwrap();
        let mut handler = AuthHandler {
            host_public_key: expected,
        };
        let matching: russh::keys::PublicKeyOrCertificate =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILfVeAL+lhYAjKCcZXMwe4/zvdtyvBzCZNDZgvY/Co05"
                .parse::<russh::keys::PublicKey>()
                .unwrap()
                .into();
        let different =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILfVeAL+lhYAjKCcZXMwe4/zvdtyvBzCZNDZgvY/Co04"
                .parse::<russh::keys::PublicKey>()
                .map(russh::keys::PublicKeyOrCertificate::from);
        assert!(handler.check_server_key(&matching).await.unwrap());
        assert!(
            different.is_err() || !handler.check_server_key(&different.unwrap()).await.unwrap()
        );
    }

    #[test]
    fn host_header_formatter_handles_domain() {
        assert_eq!(
            format_host_header_value("example.com", 80, false),
            "example.com"
        );
        assert_eq!(
            format_host_header_value("example.com", 8080, false),
            "example.com:8080"
        );
    }

    #[test]
    fn host_header_formatter_wraps_ipv6_literal() {
        assert_eq!(
            format_host_header_value("2001:db8::1", 80, false),
            "[2001:db8::1]"
        );
        assert_eq!(
            format_host_header_value("2001:db8::1", 8080, false),
            "[2001:db8::1]:8080"
        );
    }
}
