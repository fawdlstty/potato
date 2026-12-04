//! h3 扩展 CONNECT 客户端公共件（WebTransport / MASQUE 客户端共用）。
//!
//! 现有 [`super::http3`] 的会话构建路径（`h3::client::new`）不开启
//! datagram 与扩展 CONNECT 协商，承载不了扩展 CONNECT 会话；本模块独立
//! 构建：QUIC 端点 + h3 客户端（`enable_datagram` + `enable_extended_connect`）。
//!
//! `:protocol` 伪头经 `h3::ext::Protocol` 的 extensions 通道携带（h3 0.0.8
//! 编码侧只认 extensions，headers 字面量会产生重复伪头）；`http://` 目标
//! 走「跳过证书校验」无加密形态，仅限 loopback（与 [`super::http3`] 同规则）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use h3_quinn::quinn;

use super::ClientTlsConfig;

/// h3 请求发送端（clone 后每请求独立流）
pub(crate) type H3SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>;

/// 扩展 CONNECT 流（会话存续期间必须持有：drop 即流关闭，等于会话结束）
pub(crate) type H3ConnectStream =
    h3::client::RequestStream<h3_quinn::BidiStream<bytes::Bytes>, bytes::Bytes>;

/// h3 驱动任务句柄（drop 时 abort）
pub(crate) type H3DriverHandle = tokio::task::JoinHandle<()>;

/// 扩展 CONNECT 的目标描述（经 URL 解析）
pub(crate) struct H3Target {
    pub host: String,
    pub port: u16,
    /// 路径（含 query，如带）
    pub path: String,
    /// true = https（常规 TLS），false = http（跳过校验，仅 loopback）
    pub use_encrypt: bool,
}

/// 解析扩展 CONNECT 目标 URL：`https://host:port/path`（常规）或
/// `http://`（无加密形态，仅 loopback，见模块文档）。
pub(crate) fn parse_ext_connect_url(url: &str) -> anyhow::Result<H3Target> {
    let uri: http::Uri = url
        .parse()
        .map_err(|e| anyhow!("invalid url '{url}': {e}"))?;
    let use_encrypt = match uri.scheme_str() {
        Some("https") => true,
        Some("http") => false,
        other => anyhow::bail!("unsupported scheme {other:?} (https:// or http:// required)"),
    };
    let host = uri
        .host()
        .ok_or_else(|| anyhow!("url missing host"))?
        .to_string();
    if !use_encrypt {
        ensure_loopback_host(&host)?;
    }
    let port = uri.port_u16().unwrap_or(if use_encrypt { 443 } else { 80 });
    let mut path = uri.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(query) = uri.query() {
        path.push('?');
        path.push_str(query);
    }
    Ok(H3Target {
        host,
        port,
        path,
        use_encrypt,
    })
}

/// 无加密目标仅限 loopback（自签名/测试环境；生产走 https）
pub(crate) fn ensure_loopback_host(host: &str) -> anyhow::Result<()> {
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
            "refusing request to '{host}' over http:// (no certificate verification); \
             use https:// or an explicit skip-verification TLS config on a loopback target"
        ))
    }
}

/// 构建 TLS 配置：显式配置优先（ALPN 缺省补 h3），https 无配置回落
/// webpki-roots 默认，http 无配置为跳过校验形态
pub(crate) fn build_tls_config(
    target: &H3Target,
    tls: Option<&ClientTlsConfig>,
) -> anyhow::Result<tokio_rustls::rustls::ClientConfig> {
    match tls {
        Some(cfg) => cfg.build_client_config(vec![b"h3".to_vec()]),
        None if target.use_encrypt => {
            ClientTlsConfig::new().build_client_config(vec![b"h3".to_vec()])
        }
        None => ClientTlsConfig::new()
            .with_dangerous_skip_verification()
            .build_client_config(vec![b"h3".to_vec()]),
    }
}

/// 建 QUIC 端点并绑定默认客户端配置（bind 地址由目标地址族决定）
pub(crate) fn make_h3_endpoint(
    tls_config: tokio_rustls::rustls::ClientConfig,
    ipv4: bool,
) -> anyhow::Result<quinn::Endpoint> {
    // QUIC 握手目标地址族必须与本地 socket 族匹配（Windows 默认 V6ONLY，
    // [::] socket 收发不了 IPv4 目的地址）
    let bind: SocketAddr = if ipv4 { "0.0.0.0:0" } else { "[::]:0" }.parse()?;
    let mut endpoint = quinn::Endpoint::client(bind)?;
    let client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)?,
    ));
    endpoint.set_default_client_config(client_config);
    Ok(endpoint)
}

/// QUIC 建连（happy-eyeballs 竞速）：localhost 常同时解析出 `::1` 与
/// `127.0.0.1`，而服务器可能只监听其中一族——此前只取 DNS 首地址会在
/// 错族地址上空等到超时。按地址族各建端点并发握手，取最先完成者，
/// 其余任务随 JoinSet drop 自动中止。返回 (连接, 胜出端点句柄)。
pub(crate) async fn quic_connect_first_ok(
    tls_config: tokio_rustls::rustls::ClientConfig,
    host: &str,
    port: u16,
    overall_timeout: Option<Duration>,
) -> anyhow::Result<(quinn::Connection, quinn::Endpoint)> {
    let inner = async {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| anyhow!("DNS resolution failed for {host}: {e}"))?
            .collect();
        anyhow::ensure!(
            !addrs.is_empty(),
            "DNS resolution returned no address for {host}"
        );
        let mut set = tokio::task::JoinSet::new();
        for ipv4 in [true, false] {
            if !addrs.iter().any(|a| a.is_ipv4() == ipv4) {
                continue;
            }
            let endpoint = make_h3_endpoint(tls_config.clone(), ipv4)?;
            for addr in addrs.iter().filter(|a| a.is_ipv4() == ipv4) {
                let endpoint = endpoint.clone();
                let host = host.to_owned();
                let addr = *addr;
                set.spawn(async move {
                    let connecting = endpoint
                        .connect(addr, host.as_str())
                        .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;
                    let conn = tokio::time::timeout(Duration::from_secs(10), connecting)
                        .await
                        .map_err(|_| anyhow!("QUIC connection timeout: deadline has elapsed"))?
                        .map_err(|e| anyhow!("QUIC connection failed: {e}"))?;
                    anyhow::Ok((conn, endpoint))
                });
            }
        }
        let mut last_err = None;
        loop {
            match set.join_next().await {
                Some(Ok(Ok(pair))) => return Ok(pair),
                Some(Ok(Err(e))) => last_err = Some(e),
                Some(Err(e)) => last_err = Some(anyhow!("connect task failed: {e}")),
                None => {
                    return Err(last_err.unwrap_or_else(|| anyhow!("no QUIC connect attempted")))
                }
            }
        }
    };
    match overall_timeout {
        Some(d) => tokio::time::timeout(d, inner)
            .await
            .map_err(|_| anyhow!("connect timeout after {d:?}"))?,
        None => inner.await,
    }
}

/// QUIC + h3 建连（含 10s 硬超时与可选 connect_timeout；扩展 CONNECT
/// 协商已开启），返回 (连接, 请求发送端, 驱动任务句柄)。
pub(crate) async fn connect_h3_extended(
    target: &H3Target,
    tls: Option<&ClientTlsConfig>,
    connect_timeout: Option<Duration>,
) -> anyhow::Result<(quinn::Connection, H3SendRequest, H3DriverHandle)> {
    let tls_config = build_tls_config(target, tls)?;
    let (quic_conn, _endpoint) =
        quic_connect_first_ok(tls_config, &target.host, target.port, connect_timeout).await?;

    let (mut driver, send_request) = h3::client::builder()
        .enable_datagram(true)
        .enable_extended_connect(true)
        .build(h3_quinn::Connection::new(quic_conn.clone()))
        .await
        .map_err(|e| anyhow!("HTTP/3 client initialization failed: {e}"))?;
    let driver_handle = tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    Ok((quic_conn, send_request, driver_handle))
}

/// 发送扩展 CONNECT（`:protocol` 经 extensions 通道）并等待响应头。
/// 返回 CONNECT 流（调用方持有以维持会话）。
pub(crate) async fn send_extended_connect(
    send_request: &mut H3SendRequest,
    target: &H3Target,
    protocol: h3::ext::Protocol,
) -> anyhow::Result<(H3ConnectStream, http::Response<()>)> {
    let uri: http::Uri = format!("https://{}:{}{}", target.host, target.port, target.path)
        .parse()
        .map_err(|e| anyhow!("invalid CONNECT uri: {e}"))?;
    let mut req = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri(uri)
        .body(())
        .map_err(|e| anyhow!("failed to build CONNECT request: {e}"))?;
    req.extensions_mut().insert(protocol);

    let mut stream = send_request
        .send_request(req)
        .await
        .map_err(|e| anyhow!("failed to send CONNECT request: {e}"))?;
    let response = stream
        .recv_response()
        .await
        .map_err(|e| anyhow!("failed to receive CONNECT response: {e}"))?;
    Ok((stream, response))
}

/// 从 quinn 接收流读取一个 QUIC varint（逐字节读，流无回退能力；
/// `read_exact` 用 quinn RecvStream 的同名固有方法，错误即流关闭）
pub(crate) async fn read_varint_from(recv: &mut quinn::RecvStream) -> anyhow::Result<u64> {
    let mut first = [0u8; 1];
    recv.read_exact(&mut first)
        .await
        .map_err(|e| anyhow!("read session header failed: {e}"))?;
    let len = 1usize << (first[0] >> 6);
    let mut buf = vec![0u8; len];
    buf[0] = first[0];
    if len > 1 {
        recv.read_exact(&mut buf[1..])
            .await
            .map_err(|e| anyhow!("read session header failed: {e}"))?;
    }
    let (value, consumed) = crate::utils::capsule::decode_varint(&buf)
        .map_err(|e| anyhow!("malformed varint: {e}"))?
        .ok_or_else(|| anyhow!("malformed varint: empty buffer"))?;
    debug_assert_eq!(consumed, len);
    Ok(value)
}

/// QUIC varint 编码到缓冲
pub(crate) fn push_varint(value: u64, out: &mut Vec<u8>) {
    crate::utils::capsule::encode_varint(value, out);
}
