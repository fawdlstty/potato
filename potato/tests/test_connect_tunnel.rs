#![cfg(feature = "std")]
//! CONNECT 正向代理回归测试：隧道接管（200 + 字节透传）、authority 门控
//! 拒绝回落 501、以及无注册时 CONNECT 仍回 501。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(22000);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[potato::http_get("/tunnel-echo")]
async fn tunnel_echo() -> HttpResponse {
    HttpResponse::text("through-the-tunnel")
}

use potato::{HttpResponse, HttpServer};

async fn start_echo_server() -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

async fn start_proxy_server(gate: bool) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(move |ctx| {
        ctx.use_connect_tunnel(move |req| {
            Box::pin(async move {
                let authority = req.url_path.to_string();
                // gate=true 只放行 443 端口目标；其余目标返回 None 回落 501
                if gate && !authority.ends_with(":443") {
                    return None;
                }
                let _ = req.connect_tunnel_to(&authority).await;
                None
            })
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(port)
}

async fn read_until_headers(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf = vec![0u8; 8192];
    let mut headers = String::new();
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut buf)).await;
        let n = n??;
        if n == 0 {
            anyhow::bail!("connection closed while reading headers");
        }
        headers.push_str(&String::from_utf8_lossy(&buf[..n]));
        if headers.contains("\r\n\r\n") {
            return Ok(headers);
        }
    }
}

#[tokio::test]
async fn connect_tunnel_relays_bytes() -> anyhow::Result<()> {
    let echo_port = start_echo_server().await?;
    let proxy_port = start_proxy_server(false).await?;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{proxy_port}")).await?;
    stream
        .write_all(
            format!(
                "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: 127.0.0.1:{echo_port}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    let resp = read_until_headers(&mut stream).await?;
    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "expected 200 Connection Established, got: {resp}"
    );

    // 隧道内发真实请求，应穿代理拿到 echo 服务的响应
    stream
        .write_all(b"GET /tunnel-echo HTTP/1.1\r\nHost: inner\r\n\r\n")
        .await?;
    let mut inner = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut buf)).await??;
        inner.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&inner);
        if text.contains("through-the-tunnel") {
            break;
        }
        if inner.len() > 64 * 1024 {
            anyhow::bail!("tunnel response too large");
        }
    }
    let text = String::from_utf8_lossy(&inner);
    assert!(text.contains("through-the-tunnel"));
    Ok(())
}

#[tokio::test]
async fn connect_tunnel_declined_falls_back_to_501() -> anyhow::Result<()> {
    let proxy_port = start_proxy_server(true).await?;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{proxy_port}")).await?;
    stream
        .write_all(b"CONNECT 127.0.0.1:8080 HTTP/1.1\r\nHost: x\r\n\r\n")
        .await?;
    let resp = read_until_headers(&mut stream).await?;
    assert!(
        resp.starts_with("HTTP/1.1 501"),
        "expected 501 fallback, got: {resp}"
    );
    Ok(())
}

#[tokio::test]
async fn connect_without_tunnel_registry_is_501() -> anyhow::Result<()> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;

    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    stream
        .write_all(b"CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: x\r\n\r\n")
        .await?;
    let resp = read_until_headers(&mut stream).await?;
    assert!(
        resp.starts_with("HTTP/1.1 501"),
        "expected 501 without registry, got: {resp}"
    );
    Ok(())
}
