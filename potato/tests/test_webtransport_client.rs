#![cfg(all(feature = "std", feature = "webtransport"))]
//! WebTransport 客户端补全回归测试：
//!
//! 1. `webtransport_client_e2e_raw_echo`：potato h3 服务端（无加密形态 +
//!    `use_webtransport`）双端互通——标准扩展 CONNECT 建会话（`:protocol`
//!    经 h3 扩展对象携带 + datagram/extended connect 协商开启）、raw 双向/
//!    单向流与数据报回环、`close` 后服务端 handler 感知关闭、客户端
//!    `drain` 完成等待。
//! 2. `webtransport_client_rejects_unregistered_path`：未注册路径的
//!    扩展 CONNECT 被拒（非 2xx）→ connect 报错。
//!
//! raw 系列对齐 potato 服务端的裸 quinn 直通形态；封装（会话 ID STREAM
//! 头/数据报前缀）的字节级正确性由 client::webtransport 模块内单元测试
//! 覆盖（`session_prefix_roundtrip`）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use potato::client::webtransport::WebTransportClient;
use potato::HttpServer;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31500);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 启动 potato h3 服务器（自签名/无加密模式）：WebTransport 回环处理器
/// （双向流 echo / 单向流 echo 回发 / 数据报 echo）。返回 (端口, 关闭
/// 通知器)——客户端 close 后服务端 handler 退出即 notify。
async fn start_wt_server() -> anyhow::Result<(u16, Arc<Notify>)> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    let closed = Arc::new(Notify::new());
    let closed_for_handler = closed.clone();
    server.configure(move |ctx| {
        let closed_for_handler = closed_for_handler.clone();
        ctx.use_webtransport("/wt", move |session| {
            let closed_for_handler = closed_for_handler.clone();
            async move {
                loop {
                    tokio::select! {
                        st = session.accept_bi() => match st {
                            Ok(Some(mut stream)) => {
                                tokio::spawn(async move {
                                    while let Ok(Some(data)) = stream.recv().await {
                                        if stream.send(&data).await.is_err() {
                                            break;
                                        }
                                    }
                                    // WebTransportStream::finish 为 async：
                                    // 不 await 则 future 丢弃、流经 Drop 的
                                    // reset(0) 关闭，回环读端会看到 reset
                                    let _ = stream.finish().await;
                                });
                            }
                            _ => break,
                        },
                        uni = session.accept_uni() => match uni {
                            Ok(Some(mut recv)) => {
                                // 读到 EOF 后把载荷经新单向流回发
                                let payload = match recv.read_to_end(65536).await {
                                    Ok(data) => data,
                                    Err(_) => break,
                                };
                                if let Ok(mut send) = session.open_uni().await {
                                    if send.write_all(&payload).await.is_err() {
                                        break;
                                    }
                                    let _ = send.finish();
                                }
                            }
                            _ => break,
                        },
                        dg = session.recv_datagram() => match dg {
                            Ok(data) => {
                                if session.send_datagram(&data).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        },
                    }
                }
                // 客户端关闭（accept/datagram 全部断开）→ 通知测试
                closed_for_handler.notify_waiters();
            }
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http3_without_encrypt().await;
    });
    // QUIC 服务器无 TCP 探活入口，固定等待窗口（同既有 h3 测试口径）
    sleep(Duration::from_millis(500)).await;
    Ok((port, closed))
}

/// 跳过服务器证书验证（测试自签名环境）
fn skip_verify_tls() -> potato::client::ClientTlsConfig {
    potato::client::ClientTlsConfig::new().with_dangerous_skip_verification()
}

#[tokio::test]
async fn webtransport_client_e2e_raw_echo() -> anyhow::Result<()> {
    let (port, server_closed) = start_wt_server().await?;
    let url = format!("https://127.0.0.1:{port}/wt");

    let client = timeout(
        Duration::from_secs(10),
        WebTransportClient::connect_with_tls(&url, skip_verify_tls()),
    )
    .await
    .map_err(|_| anyhow::anyhow!("connect timeout"))?
    .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
    // CONNECT 流是本连接首个客户端双向流：流 ID ≡ 0 (mod 4)，本会话恒为 0
    assert_eq!(
        client.session_id() % 4,
        0,
        "session id = CONNECT stream id (client-initiated bidi)"
    );

    // raw 双向流回环
    let (mut send, mut recv) = client.open_bi_raw().await?;
    send.write_all(b"ping-wt-bi-1").await?;
    send.finish()?;
    let echoed = recv.read_to_end(65536).await?;
    assert_eq!(echoed, b"ping-wt-bi-1".to_vec(), "bi stream echo mismatch");

    // raw 数据报回环
    client.send_datagram_raw(b"ping-dg-1")?;
    let dg = timeout(Duration::from_secs(5), client.recv_datagram_raw())
        .await
        .map_err(|_| anyhow::anyhow!("datagram echo timeout"))??;
    assert_eq!(dg, b"ping-dg-1".to_vec(), "datagram echo mismatch");

    // raw 单向流回环（客户端 finish 后服务端读 EOF 回发）。直通形态下
    // 客户端 h3 层建连期自建的 uni 流（control/qpack）会残留在服务端
    // 会话接受队列并被原样回显，需容错跳过直至命中目标回显
    let mut uni = client.open_uni_raw().await?;
    uni.write_all(b"uni-ping").await?;
    uni.finish()?;
    let mut uni_echoed = None;
    for _ in 0..5 {
        let mut uni_recv = timeout(Duration::from_secs(5), client.accept_uni_raw())
            .await
            .map_err(|_| anyhow::anyhow!("uni echo timeout"))?
            .map_err(|e| anyhow::anyhow!("accept uni failed: {e}"))?
            .expect("server-initiated uni stream expected");
        let data = uni_recv.read_to_end(65536).await?;
        if data == b"uni-ping".to_vec() {
            uni_echoed = Some(data);
            break;
        }
    }
    assert_eq!(
        uni_echoed,
        Some(b"uni-ping".to_vec()),
        "uni stream echo mismatch"
    );

    // 会话生命周期：close → 服务端 handler 感知 → 本端 drain 完成
    client.close(0, "test done");
    timeout(Duration::from_secs(10), client.drain())
        .await
        .map_err(|_| anyhow::anyhow!("drain timeout"))?;
    timeout(Duration::from_secs(5), server_closed.notified())
        .await
        .map_err(|_| anyhow::anyhow!("server handler did not observe close"))?;

    Ok(())
}

#[tokio::test]
async fn webtransport_client_rejects_unregistered_path() -> anyhow::Result<()> {
    let (port, _closed) = start_wt_server().await?;
    let url = format!("https://127.0.0.1:{port}/not-registered");
    let result = timeout(
        Duration::from_secs(10),
        WebTransportClient::connect_with_tls(&url, skip_verify_tls()),
    )
    .await
    .expect("connect timeout");
    assert!(result.is_err(), "unregistered path must be rejected");

    Ok(())
}
