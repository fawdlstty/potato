#![allow(non_camel_case_types)]
#![cfg(feature = "http3")]

use super::SERVER_STR;
use crate::utils::refstr::Headers;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use anyhow::anyhow;
use bytes::Buf;
use h3_quinn::quinn;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_rustls::rustls;

/// 不验证证书的验证器 (用于开发/测试环境)
#[derive(Debug)]
struct NoCertificateVerification;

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
        // 创建 TLS 配置，ALPN 协议设置为 h3
        let tls_config = super::client_tls_config(vec![b"h3".to_vec()]);
        let endpoint = make_h3_endpoint(tls_config)?;

        // 连接到服务器（域名先做 DNS 解析，quinn 需要 SocketAddr）
        let socket_addr = tokio::net::lookup_host((host.as_str(), port))
            .await?
            .next()
            .ok_or_else(|| anyhow!("DNS resolution returned no address for {host}"))?;
        let quic_conn = quic_connect(&endpoint, socket_addr, &host).await?;
        let (send_request, driver_handle) = init_h3_client(quic_conn).await?;

        Ok(H3SessionImpl {
            unique_host: (host, port),
            endpoint,
            send_request,
            driver_handle,
            use_encrypt: true,
        })
    }

    pub async fn new_without_encrypt(host: String, port: u16) -> anyhow::Result<Self> {
        // 创建 TLS 配置，但不验证证书 (类似无加密效果)
        let mut tls_config = tokio_rustls::rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
            .with_no_client_auth();
        tls_config.alpn_protocols = vec![b"h3".to_vec()];
        let endpoint = make_h3_endpoint(tls_config)?;

        // 直接构造地址，避免DNS解析延迟
        // 注意：需要先将localhost解析为127.0.0.1，因为SocketAddr不支持主机名
        let host_addr = if host == "localhost" { "127.0.0.1" } else { host.as_str() };
        let socket_addr: std::net::SocketAddr = format!("{host_addr}:{port}")
            .parse()
            .map_err(|e| anyhow!("Invalid address {host_addr}:{port}: {e}"))?;
        let quic_conn = quic_connect(&endpoint, socket_addr, &host).await?;
        let (send_request, driver_handle) = init_h3_client(quic_conn).await?;

        Ok(H3SessionImpl {
            unique_host: (host, port),
            endpoint,
            send_request,
            driver_handle,
            use_encrypt: false,
        })
    }
}

pub struct H3Session {
    pub sess_impl: Option<H3SessionImpl>,
}

use super::define_session_method;
use super::{build_response, content_type_is_event_stream, define_client_method, http_method_of};

impl Default for H3Session {
    fn default() -> Self {
        Self::new()
    }
}

impl H3Session {
    pub fn new() -> Self {
        Self { sess_impl: None }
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
            // 根据 URL scheme 自动选择加密模式
            if use_encrypt {
                self.sess_impl = Some(H3SessionImpl::new(host, port).await?);
            } else {
                self.sess_impl = Some(H3SessionImpl::new_without_encrypt(host, port).await?);
            }
        }

        req.apply_header(Headers::User_Agent(SERVER_STR.clone()));
        req.version = 30; // HTTP/3 version

        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;

        Ok((req, sess_impl))
    }

    async fn do_request(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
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

        let method_str = http_method_of(&req.method);

        let mut builder = http::Request::builder().method(method_str).uri(uri);

        // 添加请求头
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

        // 发送请求
        let mut stream = sess_impl
            .send_request
            .send_request(request)
            .await
            .map_err(|e| anyhow!("Failed to send request: {e}"))?;

        // 如果有请求体，发送数据
        if has_body {
            stream
                .send_data(bytes::Bytes::from(req.body.to_vec()))
                .await
                .map_err(|e| anyhow!("Failed to send request body: {e}"))?;
        }

        // 完成请求发送
        stream
            .finish()
            .await
            .map_err(|e| anyhow!("Failed to finish request: {e}"))?;

        // 接收响应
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

        // 检查是否是 SSE 响应
        let is_sse = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| content_type_is_event_stream(value))
            .unwrap_or(false);

        if is_sse {
            // 处理 SSE 流式响应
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

            Ok(build_response(
                status,
                &response_headers,
                HttpResponseBody::Stream(rx),
            ))
        } else {
            // 处理普通响应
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

            Ok(build_response(
                status,
                &response_headers,
                HttpResponseBody::Data(body_data),
            ))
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
        // 解析 URL
        let uri: http::Uri = url.parse()?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow!("Invalid URL: missing host"))?;
        let port = uri.port_u16().unwrap_or(443);
        let path = uri.path().to_string();

        // 创建 TLS 配置与 QUIC 端点
        let endpoint = make_h3_endpoint(super::client_tls_config(vec![b"h3".to_vec()]))?;

        // 连接到服务器
        let connection = endpoint
            .connect(format!("{host}:{port}").parse()?, host)?
            .await
            .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;

        // 发送 HTTP/3 CONNECT 请求以建立 WebTransport 会话
        let (mut send_request, driver_handle) = init_h3_client(connection.clone()).await?;

        // 构建 CONNECT 请求
        let req = http::Request::builder()
            .method(http::Method::CONNECT)
            .uri(&path)
            .header(":protocol", "webtransport")
            .header(":scheme", "https")
            .header(":authority", format!("{host}:{port}"))
            .body(())
            .map_err(|e| anyhow!("Failed to build CONNECT request: {e}"))?;

        // 发送 CONNECT 请求
        let mut stream = send_request
            .send_request(req)
            .await
            .map_err(|e| anyhow!("Failed to send CONNECT request: {e}"))?;

        // 等待响应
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
