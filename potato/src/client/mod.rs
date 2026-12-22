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

/// HttpMethod 映射为 http::Method（标准方法直映射，WebDAV 系扩展方法
/// （REPORT/MKCALENDAR/MKADDRESSBOOK 等）按名字构造，未知值回落 GET；
/// h2/h3 客户端共用）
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
        _ => http::Method::from_bytes(method.to_string().as_bytes())
            .unwrap_or(http::Method::GET),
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
#[cfg(feature = "tls")]
use tokio_rustls::rustls;

/// 不验证服务端证书的验证器（自签名/内网测试环境用）：原 h3 侧私有实现
/// 挪为 h1/h2/h3 客户端共享
#[cfg(feature = "tls")]
#[derive(Debug)]
pub(crate) struct NoCertificateVerification;

#[cfg(feature = "tls")]
impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
        ]
    }
}

/// 客户端 TLS 配置面（h1/h2/h3/WS 连接点共用）：默认信任 webpki-roots，
/// 可追加自定义根证书（内网 PKI/自建 CA）、mTLS 客户端身份、跳过服务端
/// 证书校验、覆盖 ALPN。
#[cfg(feature = "tls")]
#[derive(Clone, Default)]
pub struct ClientTlsConfig {
    /// 追加信任的自定义根证书（PEM 字节，可含多证书）
    extra_root_certs_pem: Vec<Vec<u8>>,
    /// mTLS 客户端身份（证书链 PEM + 私钥 PEM）
    client_identity_pem: Option<(Vec<u8>, Vec<u8>)>,
    /// 跳过服务端证书校验（自签名/测试环境；生产慎用）
    skip_verification: bool,
    /// ALPN 覆盖（缺省按协议填默认值：h1 空 / h2 [h2] / h3 [h3]）
    alpn_override: Option<Vec<Vec<u8>>>,
}

#[cfg(feature = "tls")]
impl ClientTlsConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加自定义根证书（PEM；可多次调用累积）
    pub fn with_root_cert_pem(mut self, pem: impl Into<Vec<u8>>) -> Self {
        self.extra_root_certs_pem.push(pem.into());
        self
    }

    /// 配置 mTLS 客户端身份（证书链 PEM + 私钥 PEM）
    pub fn with_client_identity_pem(
        mut self,
        cert_pem: impl Into<Vec<u8>>,
        key_pem: impl Into<Vec<u8>>,
    ) -> Self {
        self.client_identity_pem = Some((cert_pem.into(), key_pem.into()));
        self
    }

    /// 跳过服务端证书校验（自签名/测试环境；生产环境慎用）
    pub fn with_dangerous_skip_verification(mut self) -> Self {
        self.skip_verification = true;
        self
    }

    /// 覆盖 ALPN 协议列表（缺省由调用方按协议填默认值）
    pub fn with_alpn(mut self, alpn: Vec<Vec<u8>>) -> Self {
        self.alpn_override = Some(alpn);
        self
    }

    /// mTLS 身份装配（校验与跳过校验两条构建路径共用）
    fn apply_client_auth(
        &self,
        stage: rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>,
    ) -> anyhow::Result<rustls::ClientConfig> {
        use rustls_pki_types::pem::PemObject;
        match &self.client_identity_pem {
            Some((cert_pem, key_pem)) => {
                let certs: Vec<rustls_pki_types::CertificateDer<'static>> =
                    rustls_pki_types::CertificateDer::pem_slice_iter(cert_pem)
                        .collect::<Result<_, _>>()?;
                let key = rustls_pki_types::PrivateKeyDer::from_pem_slice(key_pem)?;
                Ok(stage.with_client_auth_cert(certs, key)?)
            }
            None => Ok(stage.with_no_client_auth()),
        }
    }

    /// 构建 rustls ClientConfig；`default_alpn` 为调用方协议的默认 ALPN，
    /// 未显式覆盖时使用
    pub(crate) fn build_client_config(
        &self,
        default_alpn: Vec<Vec<u8>>,
    ) -> anyhow::Result<rustls::ClientConfig> {
        use rustls_pki_types::pem::PemObject;
        // 幂等安装 aws-lc-rs 后量子优先 provider（ML-KEM / ML-DSA）
        crate::crypto::install_default_crypto_provider();
        let alpn = self.alpn_override.clone().unwrap_or(default_alpn);
        let provider = crate::crypto::default_crypto_provider_arc();
        let builder = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?;
        let mut config = if self.skip_verification {
            self.apply_client_auth(
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(std::sync::Arc::new(
                        NoCertificateVerification,
                    )),
            )?
        } else {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for pem in &self.extra_root_certs_pem {
                for cert in rustls_pki_types::CertificateDer::pem_slice_iter(pem) {
                    let cert = cert.map_err(|e| anyhow!("invalid root cert PEM: {e}"))?;
                    roots
                        .add(cert)
                        .map_err(|e| anyhow!("root cert rejected: {e}"))?;
                }
            }
            self.apply_client_auth(builder.with_root_certificates(roots))?
        };
        config.alpn_protocols = alpn;
        Ok(config)
    }
}

/// 非 tls 构建形态下的私有占位配置：让内部管线签名（connect_host /
/// connect_host_via_proxy / SessionImpl::connect_opts 参数与 Session.tls
/// 字段）在 tls 关闭时同样成立，调用点无需按 feature 分叉。pub(crate)
/// 而非 pub——占位类型不得进入公共接口（E0446）；公共 TLS 面（本类型
/// 真身与 Session::with_tls_config / set_tls_config）一律由
/// `#[cfg(feature = "tls")]` 剔除。此形态下 TLS 功能整体缺席：
/// use_ssl=true 在运行时返回"TLS 功能未启用"错误。
#[cfg(not(feature = "tls"))]
#[derive(Clone, Default)]
pub(crate) struct ClientTlsConfig;

/// 构建校验 webpki-roots 的默认客户端 TLS 配置（alpn 可选：h1 空 / h2 / h3）
#[cfg(feature = "tls")]
fn client_tls_config(alpn_protocols: Vec<Vec<u8>>) -> tokio_rustls::rustls::ClientConfig {
    ClientTlsConfig::new()
        .build_client_config(alpn_protocols)
        .expect("default client TLS config cannot fail")
}

/// 客户端正向代理配置：http/https 目标统一经本代理转发（https 目标走
/// CONNECT 隧道后叠加 TLS，http 目标走绝对 URL 请求目标形态）
#[derive(Clone)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    /// Basic 认证（用户名, 密码）；None = 匿名
    pub auth: Option<(String, String)>,
}

impl ProxyConfig {
    /// 解析代理 URL：`http://[user:pass@]host[:port]`（端口缺省 80）
    pub fn from_url(url: &str) -> anyhow::Result<Self> {
        let uri = url
            .parse::<http::Uri>()
            .map_err(|e| anyhow!("invalid proxy url: {e}"))?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("proxy url missing host"))?
            .to_string();
        let auth = {
            let authority = uri.authority().map(|a| a.as_str()).unwrap_or("");
            authority
                .rsplit_once('@')
                .map(|(userinfo, _)| userinfo)
                .filter(|userinfo| !userinfo.is_empty())
                .map(|userinfo| {
                    let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
                    (user.to_string(), pass.to_string())
                })
        };
        Ok(ProxyConfig {
            host,
            port: uri.port_u16().unwrap_or(80),
            auth,
        })
    }

    /// 从环境变量取代理配置：https 目标读 `https_proxy`/`HTTPS_PROXY`，
    /// http 目标读 `http_proxy`/`HTTP_PROXY`；两者皆无时兜底
    /// `all_proxy`/`ALL_PROXY`。无配置返回 None。
    pub fn from_env(target_is_https: bool) -> Option<Self> {
        let candidates: &[(&str, &str)] = if target_is_https {
            &[("https_proxy", "HTTPS_PROXY"), ("all_proxy", "ALL_PROXY")]
        } else {
            &[("http_proxy", "HTTP_PROXY"), ("all_proxy", "ALL_PROXY")]
        };
        for (lower, upper) in candidates {
            if let Ok(url) = std::env::var(lower)
                .or_else(|_| std::env::var(upper))
            {
                let url = url.trim();
                if url.is_empty() {
                    continue;
                }
                // 环境变量惯例允许省略 scheme，补 http:// 便于统一解析
                let url = if url.contains("://") {
                    url.to_string()
                } else {
                    format!("http://{url}")
                };
                if let Ok(cfg) = ProxyConfig::from_url(&url) {
                    return Some(cfg);
                }
            }
        }
        None
    }

    fn authorization_header(&self) -> Option<String> {
        use base64::Engine as _;
        self.auth.as_ref().map(|(user, pass)| {
            let raw = format!("{user}:{pass}");
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
            )
        })
    }
}

/// 建连超时包装：None = 不限制
async fn connect_tcp_with_timeout(
    host: &str,
    port: u16,
    timeout: Option<std::time::Duration>,
) -> anyhow::Result<TcpStream> {
    let fut = TcpStream::connect((host, port));
    match timeout {
        Some(d) => Ok(tokio::time::timeout(d, fut)
            .await
            .map_err(|_| anyhow!("connect timeout after {d:?}"))??),
        None => Ok(fut.await?),
    }
}

/// 在既有 TCP 连接上做 TLS 握手（CONNECT 隧道叠加 TLS 与直连共用）
#[cfg(feature = "tls")]
async fn tls_handshake_over_tcp(
    tcp_stream: TcpStream,
    host: &str,
    config: tokio_rustls::rustls::ClientConfig,
) -> anyhow::Result<ClientTlsStream<TcpStream>> {
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let dnsname = rustls_pki_types::ServerName::try_from(host.to_string())?;
    Ok(connector.connect(dnsname, tcp_stream).await?)
}

/// 建立带 ALPN 的客户端 TLS 连接（h1 复用与 h2 握手共用）；`tls_cfg`
/// 为 None 时使用默认 webpki-roots 配置
#[cfg(feature = "tls")]
async fn connect_host_tls(
    host: &str,
    port: u16,
    alpn_default: &[&[u8]],
    tls_cfg: Option<&ClientTlsConfig>,
    connect_timeout: Option<std::time::Duration>,
) -> anyhow::Result<ClientTlsStream<TcpStream>> {
    let config = match tls_cfg {
        Some(cfg) => cfg.build_client_config(alpn_default.iter().map(|p| p.to_vec()).collect())?,
        None => client_tls_config(alpn_default.iter().map(|p| p.to_vec()).collect()),
    };
    let tcp_stream = connect_tcp_with_timeout(host, port, connect_timeout).await?;
    tls_handshake_over_tcp(tcp_stream, host, config).await
}

/// 建立到目标主机的客户端连接：TLS 或明文 TCP
async fn connect_host(
    host: &str,
    port: u16,
    use_ssl: bool,
    tls_cfg: Option<&ClientTlsConfig>,
    connect_timeout: Option<std::time::Duration>,
) -> anyhow::Result<HttpStream> {
    match use_ssl {
        #[cfg(feature = "tls")]
        true => Ok(HttpStream::from_client_tls(
            connect_host_tls(host, port, &[], tls_cfg, connect_timeout).await?,
        )),
        #[cfg(not(feature = "tls"))]
        true => {
            // tls_cfg 仅 TLS 路径消费（tls-off 形态占位引用）
            let _ = tls_cfg;
            Err(anyhow!(
                "TLS 功能未启用：需启用 tls feature 与 aws-lc/ring 加密后端之一"
            ))?
        }
        false => {
            let tcp_stream = connect_tcp_with_timeout(host, port, connect_timeout).await?;
            Ok(HttpStream::from_tcp(tcp_stream))
        }
    }
}

/// 经代理向 https 目标建立 CONNECT 隧道并叠加 TLS：返回隧道化 TLS 流
#[cfg(feature = "tls")]
async fn connect_https_via_proxy(
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
    tls_cfg: Option<&ClientTlsConfig>,
    connect_timeout: Option<std::time::Duration>,
) -> anyhow::Result<ClientTlsStream<TcpStream>> {
    let mut tcp = connect_tcp_with_timeout(&proxy.host, proxy.port, connect_timeout).await?;
    let mut req = format!(
        "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n"
    );
    if let Some(auth) = proxy.authorization_header() {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tcp.write_all(req.as_bytes()).await?;
    tcp.flush().await?;

    // 读到响应头结束（恶意代理永不补全时按全局 header 上限截断）
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    loop {
        if let Some((res, _)) = HttpResponse::from_headers_part(&buf[..])? {
            if !(200..300).contains(&res.http_code) {
                anyhow::bail!(
                    "proxy CONNECT tunnel rejected with status {}",
                    res.http_code
                );
            }
            break;
        }
        if buf.len() > crate::global_config::ServerConfig::get_max_header_bytes() {
            anyhow::bail!("proxy CONNECT response header section too large");
        }
        let n = tcp.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("proxy closed connection during CONNECT handshake");
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let config = match tls_cfg {
        Some(cfg) => cfg.build_client_config(Vec::new())?,
        None => client_tls_config(Vec::new()),
    };
    tls_handshake_over_tcp(tcp, host, config).await
}

/// 经代理建立到目标主机的 h1 连接：https 目标走 CONNECT 隧道 + TLS；
/// http 目标直接复用代理连接（请求侧需绝对 URL 目标形态 +
/// Proxy-Authorization，由 SessionImpl.proxy_plain 标记）
async fn connect_host_via_proxy(
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
    use_ssl: bool,
    tls_cfg: Option<&ClientTlsConfig>,
    connect_timeout: Option<std::time::Duration>,
) -> anyhow::Result<HttpStream> {
    match use_ssl {
        #[cfg(feature = "tls")]
        true => Ok(HttpStream::from_client_tls(
            connect_https_via_proxy(proxy, host, port, tls_cfg, connect_timeout).await?,
        )),
        #[cfg(not(feature = "tls"))]
        true => {
            // host/port/tls_cfg 仅 TLS 路径消费（tls-off 形态占位引用）
            let _ = (host, port, tls_cfg);
            Err(anyhow!(
                "TLS 功能未启用：需启用 tls feature 与 aws-lc/ring 加密后端之一"
            ))?
        }
        false => {
            let tcp = connect_tcp_with_timeout(&proxy.host, proxy.port, connect_timeout).await?;
            Ok(HttpStream::from_tcp(tcp))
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

/// 103 Early Hints：收集 Link 头（含重复值）
fn collect_link_headers(res: &HttpResponse, out: &mut Vec<String>) {
    if let Some(link) = res.get_header("Link") {
        out.push(link.to_string());
    }
    for (key, value) in &res.multi_headers {
        if key.as_ref().eq_ignore_ascii_case("link") {
            out.push(value.to_string());
        }
    }
}

/// Content-Type 白名单匹配：忽略参数段（`multipart/x-mixed-replace;
/// boundary=x` 命中 `multipart/x-mixed-replace`），大小写不敏感
fn content_type_matches(value: &str, pattern: &str) -> bool {
    value
        .split(';')
        .next()
        .map(|v| v.trim().eq_ignore_ascii_case(pattern.trim()))
        .unwrap_or(false)
}

/// 响应头读取（含 103 Early Hints 收集与流式化决策）。
/// 返回 `(响应, 是否已流式接管)`：SSE 响应与强制流式/白名单命中响应把
/// 会话流替换为 duplex 并启动后台解码任务。
async fn read_response_head_policy(
    sess_impl: &mut SessionImpl,
    buf: &mut Vec<u8>,
    policies: &SessionPolicies,
    force_stream: bool,
    request_method: HttpMethod,
) -> anyhow::Result<(HttpResponse, bool)> {
    let mut early_hints: Vec<String> = Vec::new();
    let (mut res, hdr_len) = loop {
        let (r, h) = read_until_headers_complete(&mut sess_impl.stream, buf).await?;
        if r.http_code == 103 {
            // 1xx 中间响应（103）：收集 hints 后继续读真正的响应头
            collect_link_headers(&r, &mut early_hints);
            buf.drain(..h.min(buf.len()));
            continue;
        }
        break (r, h);
    };
    res.early_hints = early_hints;

    let body_allowed =
        request_method != HttpMethod::HEAD && !response_disallows_body(res.http_code);
    let content_type = res.get_header("Content-Type").unwrap_or("").to_string();
    let is_chunked = res
        .get_header("Transfer-Encoding")
        .map(transfer_encoding_has_chunked)
        .unwrap_or(false);
    let no_content_length = !res.headers.contains_key("Content-Length");
    let whitelist_hit = policies
        .streaming_content_types
        .iter()
        .any(|t| content_type_matches(&content_type, t));
    let is_sse = is_sse_response(&res);
    // SSE content-type 但响应缺 Transfer-Encoding: chunked（HTTP/1.0
    // until-close 载体，2026-12-13 strata 引擎实报：Python BaseHTTP 回
    // `HTTP/1.0 200` + `Content-Type: text/event-stream` 无 chunked/无
    // Content-Length——旧判定只认「SSE+chunked」，该形态既不流式也无
    // Content-Length 可读，连接在响应头后被关闭，上游 LLM 端表现为请求
    // cancelled、流空收场）。无 Content-Length 且 content-type 为 SSE 时
    // 同样走流式；带 Content-Length 的 SSE 保持旧路径不动。
    let sse_no_chunked =
        !is_chunked && no_content_length && content_type_is_event_stream(&content_type);
    let force_uncapped = (force_stream || whitelist_hit || sse_no_chunked)
        && (is_chunked || no_content_length);
    let gunzip = policies.auto_decompress
        && res
            .get_header("Content-Encoding")
            .is_some_and(|e| e.eq_ignore_ascii_case("gzip"));

    if body_allowed && (is_sse || force_uncapped) {
        let body_buf = buf[hdr_len..].to_vec();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (duplex_stream, _) = tokio::io::duplex(1);
        let stream = std::mem::replace(
            &mut sess_impl.stream,
            HttpStream::from_duplex_stream(duplex_stream),
        );
        if is_sse && !force_uncapped {
            // SSE：chunked 总量上限语义保留（bomb 防护）
            tokio::spawn(async move {
                _ = stream_chunked_body_to_channel(stream, body_buf, tx).await;
            });
        } else {
            // 强制流式/白名单/无 chunked SSE：无总量上限，chunked 与非
            // chunked 分支共用（非 chunked = until-close 直转发）
            tokio::spawn(async move {
                _ = stream_body_to_channel(stream, body_buf, tx, is_chunked).await;
            });
        }
        res.body = HttpResponseBody::Stream(rx);
        if gunzip {
            // 压缩流外包解压泵（bomb 上限随解压输出计数）
            let HttpResponseBody::Stream(rx) = res.body else {
                unreachable!("body just set to stream");
            };
            res.body = HttpResponseBody::Stream(spawn_gunzip_pump(rx));
            res.headers
                .retain(|k, _| !k.as_ref().eq_ignore_ascii_case("content-encoding"));
        }
        return Ok((res, true));
    }
    Ok((res, false))
}

/// 数据路径收尾：读完整响应体并按策略自动解压
async fn read_full_after_head(
    sess_impl: &mut SessionImpl,
    buf: &mut Vec<u8>,
    auto_decompress: bool,
    request_method: HttpMethod,
    early_hints: Vec<String>,
) -> anyhow::Result<HttpResponse> {
    let (mut res, consumed) = HttpResponse::from_stream_with_request_method(
        buf,
        &mut sess_impl.stream,
        Some(request_method),
    )
    .await?;
    // 丢弃已消费的数据，避免影响后续请求解析
    if consumed > 0 && consumed <= buf.len() {
        buf.drain(..consumed);
    }
    // 头解析阶段收集的 103 hints 回填（重解析生成的新响应不含）
    res.early_hints = early_hints;
    decompress_data_response(&mut res, auto_decompress)?;
    Ok(res)
}

/// 写请求 + 读响应头 + （非流式接管时）读完整响应体并自动解压
async fn write_and_read_full(
    req: &HttpRequest,
    sess_impl: &mut SessionImpl,
    buf: &mut Vec<u8>,
    policies: &SessionPolicies,
    force_stream: bool,
    request_method: HttpMethod,
) -> anyhow::Result<(HttpResponse, bool)> {
    write_request_to_stream(&mut sess_impl.stream, req).await?;
    let (mut res, took_over) = read_response_head_policy(
        sess_impl,
        buf,
        policies,
        force_stream,
        request_method,
    )
    .await?;
    if took_over {
        return Ok((res, true));
    }
    let early_hints = std::mem::take(&mut res.early_hints);
    let res_full = read_full_after_head(
        sess_impl,
        buf,
        policies.auto_decompress,
        request_method,
        early_hints,
    )
    .await?;
    Ok((res_full, false))
}

/// Data 体自动解压：Content-Encoding: gzip → 解压并消头（更新
/// Content-Length）；空体（HEAD 等）不处理
fn decompress_data_response(res: &mut HttpResponse, auto_decompress: bool) -> anyhow::Result<()> {
    if !auto_decompress {
        return Ok(());
    }
    let is_gzip = res
        .get_header("Content-Encoding")
        .is_some_and(|e| e.eq_ignore_ascii_case("gzip"));
    if !is_gzip {
        return Ok(());
    }
    if let HttpResponseBody::Data(data) = &res.body {
        if data.is_empty() {
            return Ok(());
        }
        let decoded = data
            .decompress()
            .map_err(|e| anyhow!("gzip decompress failed: {e}"))?;
        res.body = HttpResponseBody::Data(decoded);
        res.headers
            .retain(|k, _| !k.as_ref().eq_ignore_ascii_case("content-encoding"));
        if let HttpResponseBody::Data(decoded) = &res.body {
            res.headers.insert(
                "Content-Length".to_string().into(),
                decoded.len().to_string().into(),
            );
        }
    }
    Ok(())
}

/// gzip 字节块读取器（std mpsc 桥接）：块大于读出缓冲时跨 read 调用缓存
struct StdChunkReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    pos: usize,
}

impl std::io::Read for StdChunkReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.pos < self.pending.len() {
                let n = (self.pending.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos >= self.pending.len() {
                    self.pending = Vec::new();
                    self.pos = 0;
                }
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                // 上游通道关闭 = 字节流自然结束
                Err(_) => return Ok(0),
            }
        }
    }
}

/// 压缩流解压泵：chunk 解码后的 gzip 字节流 → 解压后字节流。
/// spawn_blocking + std mpsc 桥接 flate2 同步 GzDecoder；解压输出总量超
/// MAX_DECOMPRESSED_BYTES（压缩炸弹防护）即断流（消费方读到流结束）。
fn spawn_gunzip_pump(
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, new_rx) = tokio::sync::mpsc::channel(64);
    let (std_tx, std_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    // 上半程：异步块 → std 通道（无界 send，永不阻塞）
    tokio::spawn(async move {
        let mut rx = rx;
        while let Some(chunk) = rx.recv().await {
            if std_tx.send(chunk).is_err() {
                break;
            }
        }
    });
    // 下半程：阻塞线程内同步解压 → 异步通道
    tokio::task::spawn_blocking(move || {
        let reader = StdChunkReader {
            rx: std_rx,
            pending: Vec::new(),
            pos: 0,
        };
        let mut decoder = flate2::read::GzDecoder::new(reader);
        let mut out_buf = [0u8; 16 * 1024];
        let mut total = 0u64;
        loop {
            match std::io::Read::read(&mut decoder, &mut out_buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n as u64;
                    if total > crate::utils::bytes::MAX_DECOMPRESSED_BYTES {
                        break;
                    }
                    if tx.blocking_send(out_buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                // 流损坏：断流（消费方读到流结束）
                Err(_) => break,
            }
        }
    });
    new_rx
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
/// 将读取到的原始数据（chunked 会解码）发送到 channel（chunked 路径保留
/// 总量上限语义；强制流式的不设上限场景走本函数的非 chunked 分支或
/// 上层直接分流）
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
    // 非 chunked 模式：直接转发已有数据和后续读取的数据（无总量上限：
    // 该分支仅在强制流式/白名单命中路径使用）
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

/// 客户端会话行为策略集（响应处理管线共用的小配置集）
#[derive(Clone)]
pub(crate) struct SessionPolicies {
    pub connect_timeout: Option<std::time::Duration>,
    pub request_timeout: Option<std::time::Duration>,
    /// 跟随重定向的最大跳数（None = 不跟随）
    pub follow_redirects_max: Option<usize>,
    /// 命中即自动流式化（转 Stream、不设总量上限）的响应 Content-Type 白名单
    pub streaming_content_types: Vec<String>,
    /// 自动解压：默认开启（请求自动携带 Accept-Encoding: gzip，响应按
    /// Content-Encoding 自动解压并消头）
    pub auto_decompress: bool,
}

impl Default for SessionPolicies {
    fn default() -> Self {
        Self {
            connect_timeout: None,
            request_timeout: None,
            follow_redirects_max: None,
            streaming_content_types: Vec::new(),
            auto_decompress: true,
        }
    }
}

/// h1 多主机连接池：换 host 会话不再丢弃旧连接，回池待同 host 复用。
/// 陈旧连接（服务端已关）由 execute_once 的失败重建兜底：池内取出的连接
/// 首次写/读失败即重拨一次。
pub(crate) struct ConnPool {
    max_idle: usize,
    idle: HashMap<(String, bool, u16), SessionImpl>,
}

impl ConnPool {
    fn new(max_idle: usize) -> Self {
        Self {
            max_idle: max_idle.max(1),
            idle: HashMap::new(),
        }
    }

    /// 旧连接回池（池满丢弃最旧条目——HashMap 无序，任意淘汰即可）
    fn stash(&mut self, sess_impl: SessionImpl) {
        if self.idle.len() >= self.max_idle {
            // 任意淘汰一个（连接池语义不敏感于具体条目）
            if let Some(key) = self.idle.keys().next().cloned() {
                self.idle.remove(&key);
            }
        }
        let mut sess_impl = sess_impl;
        sess_impl.from_pool = false;
        self.idle.insert(sess_impl.unique_host.clone(), sess_impl);
    }

    /// 取同 host 连接（标记 from_pool，首用失败重建）
    fn take(&mut self, key: &(String, bool, u16)) -> Option<SessionImpl> {
        let mut sess_impl = self.idle.remove(key)?;
        sess_impl.from_pool = true;
        Some(sess_impl)
    }
}

pub struct SessionImpl {
    pub unique_host: (String, bool, u16),
    pub stream: HttpStream,
    /// http 目标经明文代理：Some(Proxy-Authorization 可选头值)，请求目标
    /// 需改写为绝对 URL 形态并注入代理认证头
    pub(crate) proxy_plain: Option<Option<String>>,
    /// 连接取自连接池：首次写/读失败视为陈旧连接，重建后重试一次
    pub(crate) from_pool: bool,
    /// 101 升级响应同 TCP 段捎带的应用字节：响应头解析只消费到头结束，
    /// 同段到达的 WS 帧字节滞留于此；升级方（Websocket::connect）接管
    /// 连接时必须取走回填帧读缓冲，否则帧流整体错位（此前这些字节随
    /// 局部 buf 直接丢弃）
    pub(crate) upgraded_residual: Vec<u8>,
}

impl SessionImpl {
    pub async fn new(host: String, use_ssl: bool, port: u16) -> anyhow::Result<Self> {
        Self::connect_opts(host, use_ssl, port, None, None, None).await
    }

    /// 完整建连入口：TLS 配置 / 代理 / 建连超时全量可选
    pub(crate) async fn connect_opts(
        host: String,
        use_ssl: bool,
        port: u16,
        tls: Option<&ClientTlsConfig>,
        proxy: Option<&ProxyConfig>,
        connect_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<Self> {
        let (stream, proxy_plain) = match proxy {
            Some(proxy) => (
                connect_host_via_proxy(proxy, &host, port, use_ssl, tls, connect_timeout).await?,
                if use_ssl {
                    None
                } else {
                    Some(proxy.authorization_header())
                },
            ),
            None => (
                connect_host(&host, port, use_ssl, tls, connect_timeout).await?,
                None,
            ),
        };
        Ok(SessionImpl {
            unique_host: (host, use_ssl, port),
            stream,
            proxy_plain,
            from_pool: false,
            upgraded_residual: Vec::new(),
        })
    }
}

pub struct Session {
    pub sess_impl: Option<SessionImpl>,
    pub(crate) tls: Option<ClientTlsConfig>,
    pub(crate) proxy: Option<ProxyConfig>,
    /// 环境变量代理开关：self.proxy 为空时按目标 scheme 查
    /// https_proxy/http_proxy/all_proxy
    pub(crate) proxy_from_env: bool,
    pub(crate) policies: SessionPolicies,
    /// Cookie jar（挂载后自动收发 Cookie）
    pub(crate) cookie_jar: Option<crate::client::cookie::CookieJar>,
    /// 多主机连接池
    pub(crate) pool: Option<ConnPool>,
    /// get_streaming 单发标记：下一次请求一概流式化
    pub(crate) force_stream: bool,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

/// 请求快照：重定向重建请求用（剥离 Host/Cookie，重定向链按需重挂）
struct RequestSnapshot {
    method: HttpMethod,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// 请求级超时包装
async fn with_request_timeout<T>(
    timeout: Option<std::time::Duration>,
    fut: impl core::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match timeout {
        Some(d) => tokio::time::timeout(d, fut)
            .await
            .map_err(|_| anyhow!("request timeout after {d:?}"))?,
        None => fut.await,
    }
}

/// http 目标经明文代理：请求目标改写为绝对 URL 形态（request_target()
/// 直接拼接 url_path，url_path 置为完整绝对 URL 即可）并注入认证头
fn rewrite_request_for_plain_proxy(
    req: &mut HttpRequest,
    unique_host: &(String, bool, u16),
    auth: Option<String>,
) {
    if req.method == HttpMethod::CONNECT {
        // CONNECT 自带 authority-form 目标，无需改写
        return;
    }
    let (host, _, port) = unique_host;
    let authority = if *port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let path = req.url_path.to_string();
    req.url_path = hipstr::HipStr::from(format!("http://{authority}{path}"));
    if let Some(auth) = auth {
        req.set_header("Proxy-Authorization", auth);
    }
}

/// 3xx 重定向判定：返回 Location 头值（仅 301/302/303/307/308 可跟随）
fn redirect_location(res: &HttpResponse) -> Option<String> {
    if !matches!(res.http_code, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    res.get_header("Location").map(str::to_string)
}

/// Location 解析（RFC 3986 简化版）：绝对 URL 直用；绝对路径拼 authority；
/// 相对路径基于当前路径目录合并并做点段消解
fn resolve_redirect_url(
    location: &str,
    scheme: &str,
    authority: &str,
    base_path: &str,
) -> String {
    if location.contains("://") {
        return location.to_string();
    }
    if let Some(rest) = location.strip_prefix('/') {
        return format!("{scheme}://{authority}/{rest}");
    }
    // 相对路径：取基准路径目录部分（保留末尾 '/'），拼接后消解 "."/".."
    let dir = match base_path.rsplit_once('/') {
        Some((prefix, _)) => prefix,
        None => "",
    };
    let merged = format!("{dir}/{location}");
    let mut segments: Vec<&str> = Vec::new();
    let (merged_path, query) = match merged.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (merged.as_str(), None),
    };
    for seg in merged_path.split('/') {
        match seg {
            "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut url = format!("{scheme}://{authority}{}", segments.join("/"));
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    url
}

/// 重定向后的方法/体语义：301/302/303 转 GET 清体，307/308 保方法保体
fn redirect_method_and_body(
    status: u16,
    method: HttpMethod,
    body: &[u8],
) -> (HttpMethod, Vec<u8>) {
    match status {
        301..=303 => (HttpMethod::GET, Vec::new()),
        _ => (method, body.to_vec()),
    }
}

/// 两请求是否跨 host（authority 含端口形态差异不敏感：与
/// format_host_header_value 的规范化口径一致）
fn is_cross_host(a: &str, b: &str) -> bool {
    !a.eq_ignore_ascii_case(b)
}

impl Session {
    pub fn new() -> Self {
        Self {
            sess_impl: None,
            tls: None,
            proxy: None,
            proxy_from_env: false,
            policies: SessionPolicies::default(),
            cookie_jar: None,
            pool: None,
            force_stream: false,
        }
    }

    /// 配置客户端 TLS（自定义根 CA / mTLS / 跳过校验 / ALPN 覆盖）
    #[cfg(feature = "tls")]
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.tls = Some(config);
        self
    }

    /// 就地设置客户端 TLS 配置
    #[cfg(feature = "tls")]
    pub fn set_tls_config(&mut self, config: ClientTlsConfig) {
        self.tls = Some(config);
    }

    /// 就地设置 HTTP 正向代理
    pub fn set_proxy_config(&mut self, proxy: ProxyConfig) {
        self.proxy = Some(proxy);
    }

    /// 就地设置建连超时
    pub fn set_connect_timeout(&mut self, timeout: std::time::Duration) {
        self.policies.connect_timeout = Some(timeout);
    }

    /// 就地设置请求级超时
    pub fn set_request_timeout(&mut self, timeout: std::time::Duration) {
        self.policies.request_timeout = Some(timeout);
    }

    /// 配置 HTTP 正向代理（`http://[user:pass@]host[:port]`）：https 目标
    /// 走 CONNECT 隧道叠加 TLS，http 目标走绝对 URL 请求目标形态
    pub fn with_proxy(mut self, url: &str) -> anyhow::Result<Self> {
        self.proxy = Some(ProxyConfig::from_url(url)?);
        Ok(self)
    }

    /// 以配置对象设置正向代理
    pub fn with_proxy_config(mut self, proxy: ProxyConfig) -> Self {
        self.proxy = Some(proxy);
        self
    }

    /// 启用环境变量代理：目标为 https 时读 `https_proxy`/`HTTPS_PROXY`，
    /// http 时读 `http_proxy`/`HTTP_PROXY`，兜底 `all_proxy`/`ALL_PROXY`
    pub fn with_proxy_from_env(mut self) -> Self {
        self.proxy_from_env = true;
        self
    }

    /// 配置建连超时（TCP 连接 + TLS 握手全程）
    pub fn with_connect_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.policies.connect_timeout = Some(timeout);
        self
    }

    /// 配置请求级超时（整请求：写出 + 响应头 + 响应体读取全程；流式
    /// 响应的 Stream 消费在后台任务，不受本超时约束）
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.policies.request_timeout = Some(timeout);
        self
    }

    /// 跟随重定向（最多 max 跳；301/302/303 转 GET 清体，307/308 保方法
    /// 保体；跨 host 请求剥离 Authorization/Cookie；循环检测命中时原样
    /// 返回最后一份响应）
    pub fn with_follow_redirects(mut self, max: usize) -> Self {
        self.policies.follow_redirects_max = Some(max);
        self
    }

    /// 设置响应自动流式化 Content-Type 白名单（如 `multipart/x-mixed-replace`）：
    /// 命中响应一概转 Stream 不设总量上限
    pub fn set_streaming_content_types<I, S>(&mut self, types: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.policies.streaming_content_types = types.into_iter().map(Into::into).collect();
    }

    /// 关闭自动解压（默认开启）
    pub fn without_auto_decompress(mut self) -> Self {
        self.policies.auto_decompress = false;
        self
    }

    /// 挂载内存 Cookie jar（自动收发 Cookie；Domain/Path/Expires/Max-Age
    /// 语义见 client::cookie）
    pub fn with_cookie_jar(mut self) -> Self {
        self.cookie_jar = Some(crate::client::cookie::CookieJar::new());
        self
    }

    /// 访问已挂载的 Cookie jar
    pub fn cookie_jar_mut(&mut self) -> Option<&mut crate::client::cookie::CookieJar> {
        self.cookie_jar.as_mut()
    }

    /// 启用多主机连接池（换 host 时旧连接回池复用；max_idle 为池容量）
    pub fn with_connection_pool(mut self, max_idle: usize) -> Self {
        self.pool = Some(ConnPool::new(max_idle));
        self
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
        let conn_key = (host.clone(), use_ssl, port);
        let mut is_same_host = false;
        if let Some(sess_impl) = &mut self.sess_impl {
            if sess_impl.unique_host == conn_key {
                is_same_host = true;
            }
        }
        if !is_same_host {
            // 换 host：旧连接回池待复用（未启用池则照旧丢弃）
            if let Some(old) = self.sess_impl.take() {
                if let Some(pool) = &mut self.pool {
                    pool.stash(old);
                }
            }
            if let Some(sess_impl) = self.pool.as_mut().and_then(|p| p.take(&conn_key)) {
                self.sess_impl = Some(sess_impl);
            } else {
                let proxy = match self.proxy.clone() {
                    Some(proxy) => Some(proxy),
                    None if self.proxy_from_env => ProxyConfig::from_env(use_ssl),
                    None => None,
                };
                let tls = self.tls.clone();
                self.sess_impl = Some(
                    SessionImpl::connect_opts(
                        host,
                        use_ssl,
                        port,
                        tls.as_ref(),
                        proxy.as_ref(),
                        self.policies.connect_timeout,
                    )
                    .await?,
                );
            }
        }
        req.apply_header(Headers::User_Agent(SERVER_STR.clone()));
        // 自动解压：缺省携带 Accept-Encoding: gzip（用户已显式设置则不覆盖）
        if self.policies.auto_decompress && req.get_header("Accept-Encoding").is_none() {
            req.apply_header(Headers::Custom((
                "Accept-Encoding".to_string(),
                "gzip".to_string(),
            )));
        }
        // Cookie jar：请求注入匹配 Cookie（用户已显式设置则不覆盖）
        if self.cookie_jar.is_some() && req.get_header("Cookie").is_none() {
            let path = req.url_path.to_string();
            if let Some(header) = self.cookie_header_for(&conn_key.0, &path, use_ssl) {
                req.apply_header(Headers::Custom(("Cookie".to_string(), header)));
            }
        }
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

    fn cookie_header_for(&self, host: &str, path: &str, secure: bool) -> Option<String> {
        self.cookie_jar
            .as_ref()?
            .cookie_header_for(host, path, secure)
    }

    /// 发送请求并返回完整响应（请求级超时 + 重定向跟随 + 连接复用）
    pub async fn do_request(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let timeout = self.policies.request_timeout;
        let res = with_request_timeout(timeout, self.execute(req, false)).await;
        self.force_stream = false;
        res
    }

    /// 发送请求并返回完整响应（独立请求模式：一概不复用连接）
    pub async fn do_request_isolated(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let timeout = self.policies.request_timeout;
        let res = with_request_timeout(timeout, self.execute(req, true)).await;
        self.force_stream = false;
        res
    }

    /// 执行入口：重定向循环包住单次执行
    async fn execute(
        &mut self,
        req: HttpRequest,
        isolated: bool,
    ) -> anyhow::Result<HttpResponse> {
        let mut snapshot = {
            let headers: Vec<(String, String)> = req
                .headers
                .iter()
                .map(|(k, v)| (k.to_str().to_string(), v.to_string()))
                .collect();
            RequestSnapshot {
                method: req.method,
                headers,
                body: req.body.to_vec(),
            }
        };
        let mut current = req;
        let max_hops = self.policies.follow_redirects_max.unwrap_or(0);
        let mut hops = 0usize;
        let mut visited = std::collections::HashSet::new();
        loop {
            let current_path = current.url_path.to_string();
            let res = self.execute_once(current, isolated).await?;
            let Some(location) = redirect_location(&res) else {
                return Ok(res);
            };
            if hops >= max_hops {
                return Ok(res);
            }
            // 以当前会话连接为基准解析下一跳 URL
            let (authority, scheme) = {
                let sess_impl = self.session_impl()?;
                let (host, use_ssl, port) = &sess_impl.unique_host;
                (
                    format_host_header_value(host, *port, *use_ssl),
                    if *use_ssl { "https" } else { "http" },
                )
            };
            let next_url = resolve_redirect_url(&location, scheme, &authority, &current_path);
            // 下一跳 authority（与当前发送目标比对判跨 host）
            let next_authority = {
                let uri: http::Uri = next_url.parse()?;
                let h = uri.host().unwrap_or("127.0.0.1").to_string();
                let s = uri.scheme() == Some(&http::uri::Scheme::HTTPS);
                let p = uri.port_u16().unwrap_or(if s { 443 } else { 80 });
                format_host_header_value(&h, p, s)
            };
            let fingerprint = (snapshot.method, next_url.clone());
            if !visited.insert(fingerprint) {
                // 循环检测命中：原样返回最后一份响应
                return Ok(res);
            }
            let cross_host = is_cross_host(&next_authority, &authority);
            let (method, body) =
                redirect_method_and_body(res.http_code, snapshot.method, &snapshot.body);
            snapshot.method = method;
            snapshot.body = body;
            current = self
                .build_redirect_request(&next_url, &snapshot, cross_host)
                .await?;
            hops += 1;
        }
    }

    /// 重定向请求重建：经 new_request 换 host 建连后重挂快照头
    async fn build_redirect_request(
        &mut self,
        url: &str,
        snapshot: &RequestSnapshot,
        cross_host: bool,
    ) -> anyhow::Result<HttpRequest> {
        let mut req = self.new_request(snapshot.method, url).await?;
        for (key, value) in &snapshot.headers {
            let lower = key.to_ascii_lowercase();
            // Host 由 new_request 重算；Cookie 交由 jar 按域重挂
            if lower == "host" || lower == "cookie" {
                continue;
            }
            // 跨 host 安全剥离凭据类头
            if cross_host && (lower == "authorization" || lower == "proxy-authorization") {
                continue;
            }
            req.set_header(key.as_str(), value.as_str());
        }
        req.body = snapshot.body.clone().into();
        Ok(req)
    }

    /// 单次请求执行：代理形态改写 → 写出 → 响应头（103 收集/流式化决策）
    /// → 响应体（自动解压）→ Cookie 捕获 → 池化陈旧连接重试
    async fn execute_once(
        &mut self,
        mut req: HttpRequest,
        isolated: bool,
    ) -> anyhow::Result<HttpResponse> {
        let request_method = req.method;
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut redialed = false;
        loop {
            let Self {
                sess_impl,
                tls,
                proxy,
                policies,
                cookie_jar,
                force_stream,
                ..
            } = self;
            let sess_opt: &mut Option<SessionImpl> = sess_impl;
            let sess_impl = sess_opt
                .as_mut()
                .ok_or_else(|| anyhow!("session implementation not initialized"))?;
            if let Some(auth) = sess_impl.proxy_plain.clone() {
                rewrite_request_for_plain_proxy(&mut req, &sess_impl.unique_host, auth);
            }
            let host_key = sess_impl.unique_host.clone();
            let stale_pool_conn = sess_impl.from_pool && !redialed;
            let head = write_and_read_full(
                &req,
                sess_impl,
                &mut buf,
                policies,
                *force_stream,
                request_method,
            )
            .await;
            match head {
                Ok((res, took_over_stream)) => {
                    if let Some(jar) = cookie_jar {
                        let path = req.url_path.to_string();
                        jar.capture(&host_key.0, host_key.1, &path, &res);
                    }
                    if took_over_stream {
                        // 流式连接已被后台任务接管：一概不复用
                        *sess_opt = None;
                        return Ok(res);
                    }
                    // 101 协议升级（Websocket 等）：同 TCP 段捎带的应用字节
                    // （WS 帧首片）滞留 buf，回填到会话上交升级方取走，丢弃
                    // 会致帧流错位。会话保持 Some——升级方经移动 stream 字段
                    // 接管连接，提前置 None 会令其拿到 "session impl is null"
                    if res.http_code == 101 {
                        sess_impl.upgraded_residual = std::mem::take(&mut buf);
                        return Ok(res);
                    }
                    if isolated {
                        *sess_opt = None;
                        return Ok(res);
                    }
                    // Connection: close / HEAD 不复用连接（HEAD 响应可能带
                    // 违规 body，滞留字节会污染下一次响应解析）
                    let close = res
                        .get_header("Connection")
                        .is_some_and(|conn| conn.eq_ignore_ascii_case("close"));
                    if close || request_method == HttpMethod::HEAD {
                        *sess_opt = None;
                    }
                    return Ok(res);
                }
                Err(_err) if stale_pool_conn => {
                    // 池化陈旧连接：重建后重试一次
                    let fresh = SessionImpl::connect_opts(
                        host_key.0.clone(),
                        host_key.1,
                        host_key.2,
                        tls.as_ref(),
                        proxy.as_ref(),
                        policies.connect_timeout,
                    )
                    .await?;
                    *sess_opt = Some(fresh);
                    buf.clear();
                    redialed = true;
                }
                Err(err) => {
                    // 非池化失败或重试后仍失败：原样上抛
                    return Err(err);
                }
            }
        }
    }

    fn session_impl(&mut self) -> anyhow::Result<&mut SessionImpl> {
        self.sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))
    }

    /// 强制流式入口：任意 chunked / 无 Content-Length 响应一律转 Stream
    /// （不设总量上限），供 MJPEG / 无限流消费
    pub async fn get_streaming(
        &mut self,
        url: &str,
        args: Vec<Headers>,
    ) -> anyhow::Result<HttpResponse> {
        let (mut req, _) = self.new_request_pair(HttpMethod::GET, url).await?;
        for arg in args.into_iter() {
            req.apply_header(arg);
        }
        self.force_stream = true;
        let res = self.do_request(req).await;
        self.force_stream = false;
        res
    }

    /// 流式请求体上传（chunked 请求体）：body 为任意 AsyncRead，h1 逐块
    /// chunked 编码直写（每块 flush，与 full 侧实测结论对齐）
    pub async fn post_stream(
        &mut self,
        url: &str,
        body: impl tokio::io::AsyncRead + Unpin,
        args: Vec<Headers>,
    ) -> anyhow::Result<HttpResponse> {
        self.send_request_streaming(HttpMethod::POST, url, body, args)
            .await
    }

    /// 流式请求体上传的通用入口（任意方法）
    pub async fn send_request_streaming(
        &mut self,
        method: HttpMethod,
        url: &str,
        body: impl tokio::io::AsyncRead + Unpin,
        args: Vec<Headers>,
    ) -> anyhow::Result<HttpResponse> {
        let (mut req, _) = self.new_request_pair(method, url).await?;
        for arg in args.into_iter() {
            req.apply_header(arg);
        }
        req.apply_header(Headers::Custom((
            "Transfer-Encoding".to_string(),
            "chunked".to_string(),
        )));
        let timeout = self.policies.request_timeout;
        let res = with_request_timeout(timeout, self.execute_streaming(req, body)).await;
        self.force_stream = false;
        res
    }

    /// multipart/form-data 表单直发：Content-Type 由表单 boundary 生成，
    /// body 为按 RFC 7578 编码好的完整表单字节
    pub async fn post_multipart(
        &mut self,
        url: &str,
        form: crate::client::multipart::MultipartForm,
        args: Vec<Headers>,
    ) -> anyhow::Result<HttpResponse> {
        let (mut req, _) = self.new_request_pair(HttpMethod::POST, url).await?;
        for arg in args.into_iter() {
            req.apply_header(arg);
        }
        req.apply_header(Headers::Custom((
            "Content-Type".to_string(),
            form.content_type(),
        )));
        req.body = form.into_body().into();
        let timeout = self.policies.request_timeout;
        with_request_timeout(timeout, self.execute(req, false)).await
    }

    /// 流式上传单次执行：先写请求头（不含 body），随后逐块 chunked 编码
    /// 写出，最后走标准读路径收响应
    async fn execute_streaming(
        &mut self,
        mut req: HttpRequest,
        body: impl tokio::io::AsyncRead + Unpin,
    ) -> anyhow::Result<HttpResponse> {
        let request_method = req.method;
        let Self {
            sess_impl,
            tls,
            proxy,
            policies,
            cookie_jar,
            ..
        } = self;
        let sess_opt: &mut Option<SessionImpl> = sess_impl;
        let sess_impl = sess_opt
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;
        // 池化陈旧连接直接重建（流式写中途失败不便整体重试）
        if sess_impl.from_pool {
            let key = sess_impl.unique_host.clone();
            *sess_impl = SessionImpl::connect_opts(
                key.0,
                key.1,
                key.2,
                tls.as_ref(),
                proxy.as_ref(),
                policies.connect_timeout,
            )
            .await?;
        }
        if let Some(auth) = sess_impl.proxy_plain.clone() {
            rewrite_request_for_plain_proxy(&mut req, &sess_impl.unique_host, auth);
        }
        let host_key = sess_impl.unique_host.clone();
        // 请求头先行写出（Transfer-Encoding: chunked 已声明，无 Content-Length）
        let head_bytes = req.head_bytes();
        sess_impl.stream.write_all(&head_bytes).await?;
        sess_impl.stream.flush().await?;
        // 逐块 chunked 编码直写（每块 flush：写完即发出，与写侧实测结论对齐）
        let mut chunk = [0u8; 8192];
        {
            let mut reader = body;
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut reader, &mut chunk).await?;
                if n == 0 {
                    break;
                }
                let frame_head = format!("{n:x}\r\n");
                sess_impl.stream.write_all(frame_head.as_bytes()).await?;
                sess_impl.stream.write_all(&chunk[..n]).await?;
                sess_impl.stream.write_all(b"\r\n").await?;
                sess_impl.stream.flush().await?;
            }
        }
        sess_impl.stream.write_all(b"0\r\n\r\n").await?;
        sess_impl.stream.flush().await?;
        // 标准读路径收响应（仅读不写）
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let (mut res, took_over_stream) =
            read_response_head_policy(sess_impl, &mut buf, policies, false, request_method).await?;
        if !took_over_stream {
            // 数据路径：读完整响应体并自动解压
            let early_hints = std::mem::take(&mut res.early_hints);
            let res_full = read_full_after_head(
                sess_impl,
                &mut buf,
                policies.auto_decompress,
                request_method,
                early_hints,
            )
            .await?;
            if let Some(jar) = cookie_jar {
                let path = req.url_path.to_string();
                jar.capture(&host_key.0, host_key.1, &path, &res_full);
            }
            let close = res_full
                .get_header("Connection")
                .is_some_and(|conn| conn.eq_ignore_ascii_case("close"));
            if close {
                *sess_opt = None;
            }
            return Ok(res_full);
        }
        // 流式接管：连接已被后台泵持有
        if let Some(jar) = cookie_jar {
            let path = req.url_path.to_string();
            jar.capture(&host_key.0, host_key.1, &path, &res);
        }
        *sess_opt = None;
        Ok(res)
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

/// SSE 事件解析器与响应侧 Range 解析等客户端基础件子模块
pub mod sse;
pub mod cookie;
pub mod multipart;
/// Mercure 客户端（feature = "mercure"）：hub 发布 + SSE 订阅
#[cfg(feature = "mercure")]
pub mod mercure;
/// tus 1.0.0 客户端（feature = "tus"）：断点续传上传
#[cfg(feature = "tus")]
pub mod tus;
/// h3 扩展 CONNECT 公共件（WebTransport / MASQUE 客户端共用）
#[cfg(feature = "http3")]
pub(crate) mod h3_connect;
/// WebTransport 客户端（feature = "webtransport"）：draft-02 会话补全
#[cfg(feature = "webtransport")]
pub mod webtransport;
/// MASQUE CONNECT-UDP 客户端（feature = "masque"，RFC 9298）
#[cfg(feature = "masque")]
pub mod masque;
/// WebDAV 客户端（feature = "webdav"）：DAV 方法族 + 207 解析
#[cfg(feature = "webdav")]
pub mod dav;
/// HLS 拉流客户端（feature = "hls"，RFC 8216）：VOD/LIVE 双模式，
/// key 元信息透传不做解密
#[cfg(feature = "hls")]
pub mod hls;
/// RTMP 推流客户端（feature = "rtmp"）：复用 media::rtmp sans-io 核，
/// FLV 文件/内存流推流
#[cfg(feature = "rtmp")]
pub mod rtmp;
/// RTMP 拉流客户端（feature = "rtmp"）：play → 逐 MediaPacket / 总线
/// 桥接（RtmpPuller）
#[cfg(feature = "rtmp")]
pub mod rtmp_play;
/// 通用拉流面（feature = "rtmp" / "flv" / "rtsp-pull" 任一）：`pull(url)`
/// 单函数 scheme 自动分流（RTMP play / RTSP / HTTP-FLV / WS-FLV），统一
/// 收 MediaPacket 与轨表
#[cfg(any(feature = "rtmp", feature = "flv", feature = "rtsp-pull"))]
pub mod pull;
/// `pull` 自由函数提到 client 模块面（`potato::client::pull(url)`——模块
/// `pull` 与函数 `pull` 分属类型/值命名空间，同名共存）
#[cfg(any(feature = "rtmp", feature = "flv", feature = "rtsp-pull"))]
pub use pull::pull;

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
    (http11($url:expr)) => {
        $crate::client::http11($url)
    };
    (http2($url:expr)) => {
        $crate::client::http2($url)
    };
    (http3($url:expr)) => {
        $crate::client::http3($url)
    };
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
                None => connect_host(&dest_host, dest_port, dest_use_ssl, None, None).await?,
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
            // 非流式：完整读取响应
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
#[allow(deprecated)] // 实验入口 deprecated（迁移至 client::webtransport::WebTransportClient），re-export 保旧路径可用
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
