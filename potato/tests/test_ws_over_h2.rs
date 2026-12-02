#![cfg(all(feature = "std", feature = "websocket", feature = "http2"))]
//! RFC 8441（Bootstrapping WebSocket over HTTP/2）服务端端到端测试：
//! 1. 扩展 CONNECT（:protocol=websocket）握手 200 + Sec-WebSocket-Accept
//!    按 RFC 6455 算法正确，响应头不带 Upgrade/Connection（RFC 8441 语义）；
//! 2. 文本/二进制帧经 h2 DATA 帧往返回显，close 帧后服务端以 END_STREAM
//!    干净收束（而非 RST）；
//! 3. permessage-deflate 全局开关语义继承：开关开 + 带 offer → 响应带扩展
//!    头，压缩消息（RSV1 置位）往返回显可解压还原；
//! 4. 开关开 + 不带 offer → 响应不带扩展头，按裸 WS 正常工作；
//! 5. 缺 sec-websocket-key → 400；
//! 6. 未识别的 :protocol（connect-udp）→ 流被 RST；
//! 7. 开启 enable_connect_protocol 不影响常规 GET 管线。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout};

use potato::{HttpServer, ServerConfig};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23300);
/// 进程级全局开关的翻转临界区锁：把「翻开关 → 握手 → 收发 → 还原」整窗口
/// 串行化，避免并行测试互相污染协商形态。
static SWITCH_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

/// RFC 6455 附录示例 key（accept 期望值即著名示例值，双向校验）
const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[potato::http_get("/ws-h2-plain-get")]
async fn ws_h2_plain_get(_: &mut potato::HttpRequest) -> potato::HttpResponse {
    potato::HttpResponse::text("plain-get-ok")
}

async fn start_server() -> anyhow::Result<String> {
    let server_addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = HttpServer::new(&server_addr);
    let _ = server.configure(|ctx| {
        ctx.use_handlers();
    });
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    sleep(Duration::from_millis(300)).await;
    Ok(server_addr)
}

/// 与 potato::HttpRequest 同名冲突无涉：这里用 http crate 的 Request。
fn ws_connect_request(
    protocol: &'static str,
    offer_deflate: bool,
    with_key: bool,
) -> http::Request<()> {
    let mut builder = http::Request::builder()
        .method(http::Method::CONNECT)
        .uri("https://potato.test/ws-h2-echo")
        .header("sec-websocket-version", "13");
    if with_key {
        builder = builder.header("sec-websocket-key", WS_KEY);
    }
    if offer_deflate {
        builder = builder.header("sec-websocket-extensions", "permessage-deflate");
    }
    // h2 客户端从 extensions 取出 Protocol 并编码为 :protocol 伪头
    builder
        .extension(h2::ext::Protocol::from_static(protocol))
        .body(())
        .unwrap()
}

/// RFC 6455 accept 期望值独立计算（与 RFC 附录示例值互为印证）
fn expected_accept(key: &str) -> String {
    use base64::Engine as _;
    use sha1::{Digest, Sha1};
    let mut sha1 = Sha1::new();
    sha1.update(key.as_bytes());
    sha1.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(sha1.finalize())
}

/// 手工扩展 CONNECT 握手：返回（响应，客户端发送半部，响应体读半部）。
async fn ws_handshake(
    addr: &str,
    protocol: &'static str,
    offer_deflate: bool,
    with_key: bool,
) -> anyhow::Result<WsH2Conn> {
    let tcp = TcpStream::connect(addr).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    let conn_handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = ws_connect_request(protocol, offer_deflate, with_key);
    let (response_future, send_stream) = sender.send_request(request, false)?;
    let response = timeout(Duration::from_secs(5), response_future).await??;
    Ok(WsH2Conn {
        response,
        send_stream,
        _conn_handle: conn_handle,
    })
}

struct WsH2Conn {
    response: http::Response<h2::RecvStream>,
    send_stream: h2::SendStream<bytes::Bytes>,
    _conn_handle: tokio::task::JoinHandle<()>,
}

impl WsH2Conn {
    fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    fn header(&self, name: &str) -> Option<String> {
        self.response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string())
    }

    fn into_parts(self) -> (http::response::Parts, ClientWsIo) {
        let Self {
            response,
            send_stream,
            _conn_handle,
        } = self;
        let (parts, body) = response.into_parts();
        (
            parts,
            ClientWsIo {
                body,
                send_stream,
                buf: Vec::new(),
            },
        )
    }
}

/// 客户端侧 WS 帧 IO：h2 发送半部写帧（RFC 6455 客户端帧必须掩码）、
/// 响应体读帧（服务端帧不掩码）。
struct ClientWsIo {
    body: h2::RecvStream,
    send_stream: h2::SendStream<bytes::Bytes>,
    buf: Vec<u8>,
}

const MASK: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

impl ClientWsIo {
    /// 掩码编码并发送一帧（客户端方向）
    async fn send_frame(&mut self, opcode: u8, payload: &[u8], rsv1: bool) -> anyhow::Result<()> {
        let first = 0x80 | if rsv1 { 0x40 } else { 0x00 } | opcode;
        let len = payload.len();
        let mut frame = Vec::with_capacity(len + 14);
        frame.push(first);
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len < 65536 {
            frame.push(0x80 | 126);
            frame.extend((len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend((len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&MASK);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ MASK[i % 4]);
        }
        self.send_stream
            .send_data(bytes::Bytes::from(frame), false)
            .map_err(|e| anyhow::anyhow!("send h2 data: {e}"))?;
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.send_frame(0x1, text.as_bytes(), false).await
    }

    /// 发送经整消息压缩（raw deflate + sync flush + RSV1 置位）的文本帧
    async fn send_text_deflated(&mut self, text: &str) -> anyhow::Result<()> {
        let deflated = deflate_payload(text.as_bytes());
        self.send_frame(0x1, &deflated, true).await
    }

    async fn send_binary(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.send_frame(0x2, data, false).await
    }

    /// 收一帧（返回 opcode, rsv1, payload）。Ping 自动回 Pong（掩码方向）。
    async fn recv_frame(&mut self) -> anyhow::Result<(u8, bool, Vec<u8>)> {
        loop {
            // 帧头至少 2 字节，扩展长度域按需补齐
            let ext_len = match self.buf.first().map(|b| b & 0x0F) {
                _ if self.buf.len() < 2 => {
                    self.fill().await?;
                    continue;
                }
                Some(_) => {
                    let len7 = (self.buf[1] & 0x7F) as usize;
                    match len7 {
                        126 => 2usize,
                        127 => 8usize,
                        _ => 0usize,
                    }
                }
                None => unreachable!(),
            };
            let header_len = 2 + ext_len;
            if self.buf.len() < header_len {
                self.fill().await?;
                continue;
            }
            let len7 = (self.buf[1] & 0x7F) as usize;
            let payload_len = match len7 {
                126 => u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize,
                127 => {
                    let d: [u8; 8] = self.buf[2..10].try_into().unwrap();
                    usize::try_from(u64::from_be_bytes(d))?
                }
                _ => len7,
            };
            if self.buf.len() < header_len + payload_len {
                self.fill().await?;
                continue;
            }
            let opcode = self.buf[0] & 0x0F;
            let rsv1 = self.buf[0] & 0x40 != 0;
            let payload = self.buf[header_len..header_len + payload_len].to_vec();
            self.buf.drain(..header_len + payload_len);
            if opcode == 0x9 {
                // 服务端 Ping → 掩码 Pong 应答
                self.send_frame(0xA, &payload, false).await?;
                continue;
            }
            return Ok((opcode, rsv1, payload));
        }
    }

    /// 补一块响应体字节（取出即释放接收窗口，防窗口耗尽互等）
    async fn fill(&mut self) -> anyhow::Result<()> {
        match timeout(Duration::from_secs(5), self.body.data()).await {
            Ok(Some(Ok(chunk))) => {
                let _ = self.body.flow_control().release_capacity(chunk.len());
                self.buf.extend_from_slice(&chunk);
                Ok(())
            }
            Ok(Some(Err(e))) => Err(anyhow::anyhow!("h2 body error: {e}")),
            Ok(None) => Err(anyhow::anyhow!("h2 body ended")),
            Err(_) => Err(anyhow::anyhow!("h2 body read timeout")),
        }
    }

    /// 服务端以 END_STREAM 干净收束（返回 true）还是报错/RST（false）
    async fn wait_body_end(&mut self) -> bool {
        loop {
            match timeout(Duration::from_secs(5), self.body.data()).await {
                Ok(Some(Ok(chunk))) => {
                    let _ = self.body.flow_control().release_capacity(chunk.len());
                    if chunk.is_empty() {
                        continue;
                    }
                    // 尾部残留帧字节：继续排干（忽略）
                }
                Ok(Some(Err(_))) => return false,
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }
}

/// 整消息压缩（raw deflate + sync flush，与 RFC 7692 服务端实现同款）
fn deflate_payload(input: &[u8]) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress};
    let mut compressor = Compress::new(Compression::new(4), false);
    let bound = input.len() + (input.len() >> 12) + (input.len() >> 14) + (input.len() >> 25) + 21;
    let mut out = vec![0u8; bound.max(64)];
    let status = compressor
        .compress(input, &mut out, FlushCompress::Sync)
        .expect("deflate cannot fail with fresh compressor");
    let _ = status;
    out.truncate(compressor.total_out() as usize);
    out
}

/// 整消息解压（raw deflate，sync flush 尾流）
fn inflate_payload(input: &[u8]) -> anyhow::Result<Vec<u8>> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut decomp = Decompress::new(false);
    let mut out = Vec::new();
    let mut scratch = [0u8; 16 * 1024];
    let mut cursor = 0usize;
    loop {
        let before_out = decomp.total_out();
        let before_in = decomp.total_in();
        let status = decomp
            .decompress(&input[cursor..], &mut scratch, FlushDecompress::Sync)
            .map_err(|e| anyhow::anyhow!("inflate failed: {e}"))?;
        out.extend_from_slice(&scratch[..(decomp.total_out() - before_out) as usize]);
        cursor += (decomp.total_in() - before_in) as usize;
        match status {
            Status::StreamEnd => break,
            Status::BufError => {
                if cursor < input.len() {
                    anyhow::bail!("deflate stream truncated");
                }
                break;
            }
            Status::Ok => {}
        }
    }
    Ok(out)
}

#[tokio::test]
async fn ws_over_h2_handshake_and_text_echo() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let conn = ws_handshake(&addr, "websocket", false, true).await?;
    assert_eq!(conn.status(), 200, "RFC 8441 handshake must return 200");
    // RFC 8441 语义：响应头不带 Upgrade/Connection（h2 扩展 CONNECT 无协议升级语义）
    assert!(conn.header("upgrade").is_none(), "must not send Upgrade header");
    assert!(conn.header("connection").is_none(), "must not send Connection header");
    // accept 按 RFC 6455 算法且与附录示例值一致
    assert_eq!(conn.header("sec-websocket-accept").as_deref(), Some(WS_ACCEPT));
    assert_eq!(expected_accept(WS_KEY), WS_ACCEPT);

    let (_response, mut io) = conn.into_parts();
    io.send_text("hello over h2").await?;
    let (opcode, rsv1, payload) = io.recv_frame().await?;
    assert_eq!(opcode, 0x1, "echo must be a text frame");
    assert!(!rsv1, "no extension negotiated, RSV1 must be clear");
    assert_eq!(payload, b"hello over h2");

    // close 帧收尾：服务端会话结束 → END_STREAM 干净收束（而非 RST）
    io.send_frame(0x8, &[0x03, 0xE8], false).await?;
    let _ = io.send_stream.send_data(bytes::Bytes::new(), true);
    assert!(io.wait_body_end().await, "server must close with END_STREAM, not RST");
    Ok(())
}

#[tokio::test]
async fn ws_over_h2_binary_echo() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let conn = ws_handshake(&addr, "websocket", false, true).await?;
    assert_eq!(conn.status(), 200);
    let (_response, mut io) = conn.into_parts();
    let blob: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    io.send_binary(&blob).await?;
    let (opcode, rsv1, payload) = io.recv_frame().await?;
    assert_eq!(opcode, 0x2, "echo must be a binary frame");
    assert!(!rsv1);
    assert_eq!(payload, blob);
    Ok(())
}

#[tokio::test]
async fn ws_over_h2_deflate_negotiated_echo() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    let prev = ServerConfig::get_ws_permessage_deflate();
    ServerConfig::set_ws_permessage_deflate(true);
    let result = async {
        let addr = start_server().await?;
        let conn = ws_handshake(&addr, "websocket", true, true).await?;
        assert_eq!(conn.status(), 200);
        // 开关开 + 带 offer → 响应带扩展头（与 h1 同款参数）
        assert_eq!(
            conn.header("sec-websocket-extensions").as_deref(),
            Some("permessage-deflate; server_no_context_takeover"),
        );
        let (_response, mut io) = conn.into_parts();
        // 压缩文本帧（RSV1 置位）→ 服务端解压后原样回显（RSV1 置位）
        let text = "deflate over h2: 半角 ASCII + 中文混排 payload";
        io.send_text_deflated(text).await?;
        let (opcode, rsv1, payload) = io.recv_frame().await?;
        assert_eq!(opcode, 0x1);
        assert!(rsv1, "server echo must be compressed (RSV1 set)");
        let inflated = inflate_payload(&payload)?;
        assert_eq!(String::from_utf8(inflated)?, text);
        Ok(())
    }
    .await;
    ServerConfig::set_ws_permessage_deflate(prev);
    result
}

#[tokio::test]
async fn ws_over_h2_plain_when_no_offer() -> anyhow::Result<()> {
    let _guard = SWITCH_LOCK.lock().await;
    let prev = ServerConfig::get_ws_permessage_deflate();
    ServerConfig::set_ws_permessage_deflate(true);
    let result = async {
        let addr = start_server().await?;
        // 开关开但客户端不带 offer → 不带扩展头，按裸 WS 工作
        let conn = ws_handshake(&addr, "websocket", false, true).await?;
        assert_eq!(conn.status(), 200);
        assert!(
            conn.header("sec-websocket-extensions").is_none(),
            "no offer must negotiate no extension"
        );
        let (_response, mut io) = conn.into_parts();
        io.send_text("plain when no offer").await?;
        let (opcode, rsv1, payload) = io.recv_frame().await?;
        assert_eq!(opcode, 0x1);
        assert!(!rsv1);
        assert_eq!(payload, b"plain when no offer");
        Ok(())
    }
    .await;
    ServerConfig::set_ws_permessage_deflate(prev);
    result
}

#[tokio::test]
async fn ws_over_h2_missing_key_rejected() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let conn = ws_handshake(&addr, "websocket", false, false).await?;
    assert_eq!(conn.status(), 400, "missing sec-websocket-key must be rejected");
    Ok(())
}

#[tokio::test]
#[cfg(not(feature = "masque"))]
async fn ws_over_h2_unknown_protocol_rst() -> anyhow::Result<()> {
    let addr = start_server().await?;
    // 未识别的扩展 CONNECT（connect-udp，masque 关闭时无 RFC 9298 分发）：
    // 服务端 RST → 响应 future 报错
    let tcp = TcpStream::connect(&addr).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    let conn_handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = ws_connect_request("connect-udp", false, true);
    let (response_future, _send_stream) = sender.send_request(request, false)?;
    let outcome = timeout(Duration::from_secs(5), response_future).await;
    assert!(
        outcome.is_err() || outcome.unwrap().is_err(),
        "unknown :protocol must not produce a normal response"
    );
    conn_handle.abort();
    Ok(())
}

#[tokio::test]
#[cfg(feature = "masque")]
async fn ws_over_h2_connect_udp_dispatched_as_rfc9298() -> anyhow::Result<()> {
    let addr = start_server().await?;
    // masque 启用后 :protocol=connect-udp 走 RFC 9298 分发：本服务器未
    // 注册 CONNECT-UDP 处理器，按代理未授权语义回 404（不再是 RST）
    let tcp = TcpStream::connect(&addr).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    let conn_handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = ws_connect_request("connect-udp", false, true);
    let (response_future, _send_stream) = sender.send_request(request, false)?;
    let response = timeout(Duration::from_secs(5), response_future)
        .await
        .expect("respond within timeout")
        .expect("404 response must arrive");
    assert_eq!(
        response.status(),
        http::StatusCode::NOT_FOUND,
        "unregistered connect-udp path must 404, not RST"
    );
    conn_handle.abort();
    Ok(())
}

#[tokio::test]
async fn plain_get_still_works_over_h2() -> anyhow::Result<()> {
    let addr = start_server().await?;
    let tcp = TcpStream::connect(&addr).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    let conn_handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    // 开启 enable_connect_protocol 不影响常规 GET 管线
    let request = http::Request::builder()
        .method("GET")
        .uri("https://potato.test/ws-h2-plain-get")
        .body(())?;
    let (response_future, _) = sender.send_request(request, true)?;
    let response = timeout(Duration::from_secs(5), response_future).await??;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let mut data = Vec::new();
    while let Some(chunk) = body.data().await {
        data.extend_from_slice(&chunk?);
    }
    assert_eq!(data, b"plain-get-ok");
    conn_handle.abort();
    Ok(())
}
