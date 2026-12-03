#![cfg(all(feature = "std", feature = "websocket"))]
//! WebSocket permessage-deflate（RFC 7692）端到端行为测试：
//! 1. 开关关：握手响应不带扩展头（即使客户端带 offer）；
//! 2. 开关开：响应带 `permessage-deflate; server_no_context_takeover`；
//! 3. 客户端手工构造压缩帧（raw deflate + sync flush + RSV1）→ 服务端
//!    recv 解压得原文；服务端回显经原始 TCP 抓包验证 RSV1 置位且可解压
//!    还原；
//! 4. 服务端控制帧（Ping）不压缩（RSV1=0）；
//! 5. 未压缩消息（RSV1=0）在启用连接上正常收发；
//! 6. 未协商（开关关/客户端不带 offer）的服务端连接收发纯文本不压缩；
//! 7. potato 自带客户端 `Websocket::connect` 随开关协商并双向压缩透传。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};

use potato::{HttpRequest, HttpServer, ServerConfig, Websocket, WsFrame};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(22400);
/// 进程级全局开关的翻转临界区锁：把「翻开关 → 建连 → 收发 → 还原」整窗口
/// 串行化，避免并行测试互相污染对端协商形态。
static SWITCH_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[potato::http_get("/ws-deflate")]
async fn ws_deflate_handler(req: &mut HttpRequest) -> anyhow::Result<()> {
    let mut ws = req.upgrade_websocket().await?;
    ws.send_ping().await?;
    loop {
        match ws.recv().await? {
            WsFrame::Text(text) => ws.send_text(&text).await?,
            WsFrame::Binary(bin) => ws.send_binary(bin).await?,
            WsFrame::Close(_) => break Ok(()),
        }
    }
}

async fn start_server() -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
    let port = get_test_port();
    let server_addr = format!("127.0.0.1:{port}");
    let mut server = HttpServer::new(&server_addr);
    let _ = server.configure(|ctx| {
        ctx.use_handlers();
    });
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok((server_addr, server_handle))
}

/// 手工 WS 升级握手（可选携带 permessage-deflate offer）。返回
/// （响应头原文，紧随响应尾的剩余字节，TCP 流）。
async fn handshake(
    addr: &str,
    offer_deflate: bool,
) -> anyhow::Result<(String, Vec<u8>, TcpStream)> {
    let mut stream = TcpStream::connect(addr).await?;
    // RFC 6455 附录示例 key（本测试不校验 Accept 值，占位即可）
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let offer = if offer_deflate {
        "Sec-WebSocket-Extensions: permessage-deflate\r\n"
    } else {
        ""
    };
    let req = format!(
        "GET /ws-deflate HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         {offer}\
         \r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed during handshake");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos + 4]).to_string();
            anyhow::ensure!(
                head.starts_with("HTTP/1.1 101"),
                "unexpected handshake response: {head:?}"
            );
            let leftover = buf[pos + 4..].to_vec();
            return Ok((head, leftover, stream));
        }
        anyhow::ensure!(buf.len() < 16 * 1024, "handshake response too large");
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 解析帧头前缀：Some((byte0, 帧头总长, payload 长度))；字节不足返回 None。
/// 服务端帧不掩码，掩码位不参与解析。
fn parse_frame_prefix(buf: &[u8]) -> Option<(u8, usize, usize)> {
    let b0 = *buf.first()?;
    let len7 = (*buf.get(1)?) & 0x7F;
    match len7 {
        126 => {
            if buf.len() < 4 {
                return None;
            }
            Some((b0, 4, u16::from_be_bytes([buf[2], buf[3]]) as usize))
        }
        127 => {
            if buf.len() < 10 {
                return None;
            }
            let declared = u64::from_be_bytes([
                buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
            ]);
            Some((b0, 10, declared as usize))
        }
        _ => Some((b0, 2, len7 as usize)),
    }
}

/// 从流读取一帧（leftover 为跨读缓冲），返回 (byte0, payload)。
async fn read_frame(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
) -> anyhow::Result<(u8, Vec<u8>)> {
    loop {
        if let Some((b0, hdr_len, payload_len)) = parse_frame_prefix(leftover) {
            if leftover.len() >= hdr_len + payload_len {
                let payload = leftover[hdr_len..hdr_len + payload_len].to_vec();
                leftover.drain(..hdr_len + payload_len);
                return Ok((b0, payload));
            }
        }
        let mut chunk = [0u8; 4096];
        let n = timeout(Duration::from_secs(3), stream.read(&mut chunk)).await??;
        anyhow::ensure!(n > 0, "connection closed while reading frame");
        leftover.extend_from_slice(&chunk[..n]);
    }
}

/// 手工构造客户端帧（RFC 6455：客户端帧必须掩码）。byte0 由调用方拼装
/// （FIN/RSV1/opcode），掩码键固定值仅测试用。
fn build_masked_frame(byte0: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(byte0);
    let mask_bit = 0x80u8;
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8 | mask_bit);
    } else if len < 65536 {
        frame.push(126 | mask_bit);
        frame.extend((len as u16).to_be_bytes());
    } else {
        frame.push(127 | mask_bit);
        frame.extend((len as u64).to_be_bytes());
    }
    let mask_key = [0x37, 0xa5, 0x11, 0xc3];
    frame.extend_from_slice(&mask_key);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask_key[i % 4]));
    frame
}

/// raw deflate + sync flush（与实现同参：无 zlib 头，尾部 `00 00 ff ff`）。
fn deflate_raw(payload: &[u8]) -> Vec<u8> {
    let mut compressor = Compress::new(Compression::new(4), false);
    let bound = payload.len() + (payload.len() >> 12) + (payload.len() >> 14) + 64;
    let mut out = vec![0u8; bound.max(64)];
    compressor
        .compress(payload, &mut out, FlushCompress::Sync)
        .expect("deflate with sufficient output buffer cannot fail");
    out.truncate(compressor.total_out() as usize);
    out
}

/// raw inflate（无 zlib 头；sync-flush 结尾流以「输入耗尽且零产出」为终点）。
fn inflate_raw(data: &[u8]) -> Vec<u8> {
    let mut decomp = Decompress::new(false);
    let mut out = Vec::new();
    let mut scratch = [0u8; 16 * 1024];
    let mut cursor = 0usize;
    loop {
        let before_out = decomp.total_out();
        let before_in = decomp.total_in();
        let status = decomp
            .decompress(&data[cursor..], &mut scratch, FlushDecompress::Sync)
            .expect("inflate of a stream produced by deflate_raw cannot fail");
        out.extend_from_slice(&scratch[..(decomp.total_out() - before_out) as usize]);
        cursor += (decomp.total_in() - before_in) as usize;
        match status {
            Status::StreamEnd => break,
            Status::BufError => {
                assert!(
                    cursor >= data.len(),
                    "truncated deflate stream in test helper"
                );
                break;
            }
            Status::Ok => {}
        }
    }
    out
}

/// 开关关：即使客户端携带 offer，握手响应也不带扩展头。
#[tokio::test]
async fn switch_off_handshake_has_no_extension_header() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    ServerConfig::set_ws_permessage_deflate(false);
    let (addr, handle) = start_server().await?;
    let (head, _leftover, mut stream) = handshake(&addr, true).await?;
    assert!(
        !head.to_lowercase().contains("sec-websocket-extensions"),
        "switch off but response carries extension header: {head:?}"
    );
    stream.shutdown().await?;
    handle.abort();
    ServerConfig::set_ws_permessage_deflate(false);
    Ok(())
}

/// 开关开 + 客户端 offer：响应带 `permessage-deflate; server_no_context_takeover`。
#[tokio::test]
async fn switch_on_handshake_negotiates_deflate() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    ServerConfig::set_ws_permessage_deflate(true);
    let (addr, handle) = start_server().await?;
    let (head, _leftover, mut stream) = handshake(&addr, true).await?;
    assert!(
        head.contains("Sec-WebSocket-Extensions: permessage-deflate; server_no_context_takeover"),
        "expected negotiated extension header, got: {head:?}"
    );
    stream.shutdown().await?;
    handle.abort();
    ServerConfig::set_ws_permessage_deflate(false);
    Ok(())
}

/// 开关开但客户端不带 offer：服务端不得启用压缩（响应无扩展头，回显纯文
/// 本帧 RSV1=0 且 payload 即原文）。
#[tokio::test]
async fn no_offer_means_no_compression() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    ServerConfig::set_ws_permessage_deflate(true);
    let (addr, handle) = start_server().await?;
    let (head, mut leftover, mut stream) = handshake(&addr, false).await?;
    assert!(
        !head.to_lowercase().contains("sec-websocket-extensions"),
        "no offer but response carries extension header: {head:?}"
    );

    // 服务端首帧 Ping：控制帧永远不压缩
    let (b0, _payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0 & 0x0F, 0x9, "first server frame should be ping");
    assert_eq!(b0 & 0x40, 0, "control frame must not set RSV1");
    assert_eq!(b0 & 0x80, 0x80, "ping frame must be final");

    // 发未压缩文本（RSV1=0），服务端未协商方向也不压缩：回显 RSV1=0 原文
    let text = "plain text on non-negotiated connection";
    stream
        .write_all(&build_masked_frame(0x81, text.as_bytes()))
        .await?;
    let (b0, payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0, 0x81, "echo frame must be plain final text (no RSV1)");
    assert_eq!(String::from_utf8(payload)?, text);

    stream.shutdown().await?;
    handle.abort();
    ServerConfig::set_ws_permessage_deflate(false);
    Ok(())
}

/// 启用连接全链路：客户端手工压缩帧 → 服务端解压回显；抓包验证服务端
/// 回显 RSV1 置位且可解压还原；未压缩消息同连接直通；控制帧不压缩；
/// 二进制消息压缩往返。
#[tokio::test]
async fn compressed_roundtrip_on_negotiated_connection() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    ServerConfig::set_ws_permessage_deflate(true);
    let (addr, handle) = start_server().await?;
    let (head, mut leftover, mut stream) = handshake(&addr, true).await?;
    assert!(
        head.contains("permessage-deflate"),
        "expected negotiated extension header, got: {head:?}"
    );

    // 服务端首帧 Ping：控制帧不压缩（RSV1=0）
    let (b0, _payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0 & 0x0F, 0x9, "first server frame should be ping");
    assert_eq!(b0 & 0x40, 0, "control frame must not set RSV1");

    // 客户端发手工压缩文本帧（fin + RSV1 + opcode 0x1 = 0xC1），
    // 服务端 recv 解压得原文后回显：抓包断言回显帧 RSV1 置位且可还原
    let text = "hello permessage-deflate, compressed round trip!";
    let compressed = deflate_raw(text.as_bytes());
    stream
        .write_all(&build_masked_frame(0xC1, &compressed))
        .await?;
    let (b0, payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0, 0xC1, "server echo must be fin text with RSV1 set");
    assert_ne!(payload.as_slice(), text.as_bytes());
    assert_eq!(String::from_utf8(inflate_raw(&payload))?, text);

    // 未压缩消息（RSV1=0）在启用连接上直通：服务端正常收发
    let plain = "uncompressed passthrough on deflate connection";
    stream
        .write_all(&build_masked_frame(0x81, plain.as_bytes()))
        .await?;
    let (b0, payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0, 0xC1, "server echo of negotiated connection compresses");
    assert_eq!(String::from_utf8(inflate_raw(&payload))?, plain);

    // 客户端发手工压缩二进制帧（fin + RSV1 + opcode 0x2 = 0xC2）
    let bin: Vec<u8> = (0..512u32).map(|i| (i % 251) as u8).collect();
    stream
        .write_all(&build_masked_frame(0xC2, &deflate_raw(&bin)))
        .await?;
    let (b0, payload) = read_frame(&mut stream, &mut leftover).await?;
    assert_eq!(b0, 0xC2, "server echo must be fin binary with RSV1 set");
    assert_eq!(inflate_raw(&payload), bin);

    stream.shutdown().await?;
    handle.abort();
    ServerConfig::set_ws_permessage_deflate(false);
    Ok(())
}

/// potato 自带客户端协商路径：开关开时 connect 携带 offer 并按响应头启用
/// 压缩，send_text/recv 全自动压缩解压透传；开关关时 connect 不带 offer，
/// 收发走普通 WS。
#[tokio::test]
async fn potato_client_negotiates_and_transparently_compresses() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;

    // 开关关：不带 offer，普通 WS 直通
    ServerConfig::set_ws_permessage_deflate(false);
    let (addr, handle) = start_server().await?;
    let url = format!("ws://{addr}/ws-deflate");
    {
        let mut ws = Websocket::connect(&url, vec![]).await?;
        ws.send_text("plain when switch off").await?;
        match ws.recv().await? {
            WsFrame::Text(text) => assert_eq!(text, "plain when switch off"),
            other => panic!("expected text echo, got {other:?}"),
        }
        ws.send_close().await?;
    }

    // 开关开：connect 携带 offer，双向透明压缩
    ServerConfig::set_ws_permessage_deflate(true);
    let (addr, handle2) = start_server().await?;
    let url = format!("ws://{addr}/ws-deflate");
    {
        let mut ws = Websocket::connect(&url, vec![]).await?;
        let text = "transparent deflate via potato client";
        ws.send_text(text).await?;
        match ws.recv().await? {
            WsFrame::Text(got) => assert_eq!(got, text),
            other => panic!("expected text echo, got {other:?}"),
        }
        let bin: Vec<u8> = (0..1024u32).map(|i| (i % 253) as u8).collect();
        ws.send_binary(bin.clone()).await?;
        match ws.recv().await? {
            WsFrame::Binary(got) => assert_eq!(got, bin),
            other => panic!("expected binary echo, got {other:?}"),
        }
        ws.send_close().await?;
    }

    handle.abort();
    handle2.abort();
    ServerConfig::set_ws_permessage_deflate(false);
    Ok(())
}
