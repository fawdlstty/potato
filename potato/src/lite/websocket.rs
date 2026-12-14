//! WebSocket frame and handshake helpers (RFC 6455).

use alloc::string::String;
use alloc::vec::Vec;
use core::future::Future;

// ---------------------------------------------------------------------------
// Socket abstraction
// ---------------------------------------------------------------------------

/// Minimal async I/O contract required by the WebSocket implementation.
pub trait WebsocketIo {
    type Error: core::fmt::Debug;

    fn read<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> impl Future<Output = Result<usize, Self::Error>> + 'a;

    fn write<'a>(
        &'a mut self,
        data: &'a [u8],
    ) -> impl Future<Output = Result<usize, Self::Error>> + 'a;

    fn flush(&mut self) -> impl Future<Output = Result<(), Self::Error>> + '_;
}

// ---------------------------------------------------------------------------
// Frame types
// ---------------------------------------------------------------------------

/// WebSocket data frame exposed to users.
#[derive(Debug)]
pub enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    /// Close 帧已收到（附对端状态码；RFC 6455 §5.5.1，None = 空载荷）
    Close(Option<u16>),
}

enum WsFrameImpl {
    /// Close 帧：None = 空载荷；Some((状态码, reason 字节)) = 带码关闭
    Close(Option<(u16, Vec<u8>)>),
    Ping,
    Pong,
    Binary(Vec<u8>),
    Text(Vec<u8>),
    PartData(Vec<u8>),
}

enum WebsocketRole {
    Client,
    Server,
}
// ---------------------------------------------------------------------------
// Websocket
// ---------------------------------------------------------------------------

/// 当前帧的已解析帧头（帧体未到齐期间挂在连接上，跨取消恢复）。
struct FrameHeader {
    opcode: u8,
    /// RFC 7692 permessage-deflate：RSV1 置位 = 该消息经整消息压缩。
    rsv1: bool,
    payload_len: usize,
    /// 帧头总字节数（2 + 扩展长度域 + 掩码键）。
    header_len: usize,
    mask_key: Option<[u8; 4]>,
}

/// WebSocket connection backed by a user-provided async socket.
pub struct Websocket<S, R> {
    socket: S,
    rng: R,
    /// 内部读缓冲（半帧安全垫）：调用方以 `timeout`/`select!` 掐掉 `recv`
    /// future 时（尽力排干 / 空闲轮询 / 桥接转发形态），已从 socket 读出的
    /// 字节留存于此，下次 `recv` 从断点继续——无缓冲直读形态下该竞态会把
    /// 部分字节永久丢出字节流，后续解析整体错位（表现为好端端的连接被误
    /// 判帧错误/EOF）。
    rbuf: Vec<u8>,
    /// 进行中帧的已解析帧头（见 [`Websocket::recv`] 两阶段解析）：帧头一旦
    /// 解析落定即挂在此处，帧体补齐前被取消也能从原断点续读。帧完整即复
    /// 位为 None。仅字节安全垫（rbuf）+ 本字段共同构成完整的取消安全：字节
    /// 不丢、帧解析进度不丢。
    frame: Option<FrameHeader>,
}

impl<S, R> Websocket<S, R> {
    pub const fn from_socket(socket: S, rng: R) -> Self {
        Self { socket, rng, rbuf: Vec::new(), frame: None }
    }

    pub fn into_inner(self) -> S {
        self.socket
    }
}

impl<S: WebsocketIo, R: FnMut(&mut [u8])> Websocket<S, R> {
    /// Receives a complete WebSocket message.
    ///
    /// 两阶段解析（取消安全）：调用方普遍以 `timeout`/`select!` 包裹本方法
    /// （尽力排干的 1ms 轮询、桥接转发的 tick 分支等），取消点可能落在帧
    /// 解析中途。因此帧读取不走「顺序解析遇缺即读」的单遍形态，而是：帧头
    /// （2+扩展+掩码键）从 rbuf 纯函数解析并缓存于 `self.frame`；帧体
    /// 未到齐只做「向 rbuf 补字节」一种 await（字节永不消费）。被取消后
    /// 重入：帧头缓存仍在、rbuf 字节仍在，从断点继续——绝不从半帧中间重
    /// 新按帧头解析（那会把帧体字节当帧头读，字节流整体错位）。
    pub async fn recv(&mut self) -> anyhow::Result<WsFrame> {
        // 客户端角色只收服务器帧（RFC 6455 方向规则：服务器帧不得掩码）
        assemble_message(
            &mut self.socket,
            true,
            &mut self.rng,
            &mut self.rbuf,
            &mut self.frame,
        )
        .await
    }

    /// Sends a text message.
    pub async fn send_text(&mut self, data: &str) -> anyhow::Result<()> {
        send_client_frame(
            &mut self.socket,
            WsFrameImpl::Text(data.as_bytes().to_vec()),
            &mut self.rng,
        )
        .await
    }

    /// Sends binary data.
    pub async fn send_binary(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        send_client_frame(&mut self.socket, WsFrameImpl::Binary(data), &mut self.rng).await
    }

    /// Sends a ping frame.
    pub async fn send_ping(&mut self) -> anyhow::Result<()> {
        send_client_frame(&mut self.socket, WsFrameImpl::Ping, &mut self.rng).await
    }

    /// Sends a close frame.
    pub async fn send_close(&mut self) -> anyhow::Result<()> {
        send_client_frame(&mut self.socket, WsFrameImpl::Close(None), &mut self.rng).await
    }
}

// ---------------------------------------------------------------------------
// Client handshake
// ---------------------------------------------------------------------------

/// Writes a client handshake using a caller-provided random generator and
/// validates the RFC 6455 `Sec-WebSocket-Accept` response.
pub async fn client_handshake_with_rng<S, R>(
    socket: &mut S,
    host: &str,
    port: u16,
    path: &str,
    rng: &mut R,
) -> anyhow::Result<()>
where
    S: WebsocketIo,
    R: FnMut(&mut [u8]),
{
    let mut key_bytes = [0u8; 16];
    rng(&mut key_bytes);
    let key = base64_encode(&key_bytes);

    let host_header = if port != 80 {
        alloc::format!("{}:{}", host, port)
    } else {
        String::from(host)
    };
    let request = alloc::format!(
        "GET {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {}\r\n\
         \r\n",
        path,
        host_header,
        key,
    );

    ws_write_all(socket, request.as_bytes()).await?;
    socket_flush(socket).await?;

    let mut buf = [0u8; 1024];
    let mut pos = 0usize;
    loop {
        if pos >= buf.len() {
            return Err(anyhow::anyhow!("response header too large"));
        }
        let n = socket_read(socket, &mut buf[pos..]).await?;
        if n == 0 {
            return Err(anyhow::anyhow!("connection closed during handshake"));
        }
        pos += n;

        if let Some(hdr_end) = find_header_end(&buf[..pos]) {
            let status_line = core::str::from_utf8(&buf[..hdr_end])
                .map_err(|_| anyhow::anyhow!("invalid UTF-8 in handshake response"))?
                .split("\r\n")
                .next()
                .ok_or_else(|| anyhow::anyhow!("no status line in handshake response"))?;
            let mut parts = status_line.splitn(3, ' ');
            let _version = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("no version in handshake status line"))?;
            let code: u16 = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("no status code in handshake status line"))?
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid status code in handshake"))?;
            if code != 101 {
                return Err(anyhow::anyhow!(
                    "server did not accept WebSocket upgrade, got status {}",
                    code
                ));
            }
            let response = core::str::from_utf8(&buf[..hdr_end])
                .map_err(|_| anyhow::anyhow!("invalid UTF-8 in handshake response"))?;
            let expected_accept = compute_ws_accept(&key);
            if find_header_value(response, "Sec-WebSocket-Accept") != Some(&expected_accept) {
                send_client_frame(socket, WsFrameImpl::Close(None), rng).await?;
                return Err(anyhow::anyhow!("invalid Sec-WebSocket-Accept in handshake"));
            }
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------------------
// URL parsing
// ---------------------------------------------------------------------------

/// Parses a WebSocket URL in the form `ws://host[:port]/path`.
pub fn parse_ws_url(url: &str) -> anyhow::Result<(String, u16, String)> {
    let rest = if let Some(stripped) = url.strip_prefix("ws://") {
        stripped
    } else {
        return Err(anyhow::anyhow!("WebSocket URL must start with ws://"));
    };

    let (authority, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, "/"),
    };

    let (host, port) = match authority.rfind(':') {
        Some(pos) => {
            let port_str = &authority[pos + 1..];
            let port = port_str
                .parse::<u16>()
                .map_err(|_| anyhow::anyhow!("invalid port in WebSocket URL: {}", port_str))?;
            (&authority[..pos], port)
        }
        None => (authority, 80u16),
    };

    if host.is_empty() {
        return Err(anyhow::anyhow!("empty host in WebSocket URL"));
    }

    Ok((String::from(host), port, String::from(path)))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn find_header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Base64 helpers
// ---------------------------------------------------------------------------

const BASE64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 2 < data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | (data[i + 2] as u32);
        out.push(BASE64_CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[((n >> 6) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let remaining = data.len() - i;
    if remaining == 1 {
        let n = (data[i] as u32) << 16;
        out.push(BASE64_CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if remaining == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(BASE64_CHARS[((n >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[((n >> 12) & 0x3F) as usize] as char);
        out.push(BASE64_CHARS[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

// ---------------------------------------------------------------------------
// Server handshake helpers
// ---------------------------------------------------------------------------

pub fn compute_ws_accept(ws_key: &str) -> String {
    // std 构建走 crate::crypto::sha1_parts（aws-lc / ring 后端或 RustCrypto
    // 兜底实现）；no_std lite 无 std 树，握手摘要退化为内联 SHA-1（仅
    // RFC 6455 魔数常数，无其他加密面）
    #[cfg(feature = "std")]
    {
        let digest = crate::crypto::sha1_parts(&[
            ws_key.as_bytes(),
            b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11",
        ]);
        base64_encode(&digest)
    }
    #[cfg(not(feature = "std"))]
    {
        base64_encode(&sha1_digest(&[
            ws_key.as_bytes(),
            b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11",
        ]))
    }
}

/// no_std 专用内联 SHA-1（RFC 3174，20 字节摘要）：仅 RFC 6455 WebSocket
/// 握手 Sec-WebSocket-Accept 计算用；std 构建不走此路径。
#[cfg(not(feature = "std"))]
fn sha1_digest(parts: &[&[u8]]) -> [u8; 20] {
    const H0: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut h = H0;
    let mut total_len = 0usize;
    let mut tail: [u8; 64] = [0u8; 64];
    let mut tail_len = 0usize;

    let mut block = |h: &mut [u32; 5], buf: &[u8]| {
        let mut w = [0u32; 16];
        for (i, word) in w.iter_mut().enumerate() {
            *word = u32::from_be_bytes([
                buf[i * 4],
                buf[i * 4 + 1],
                buf[i * 4 + 2],
                buf[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            let v = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16];
            w[i] = v.rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    };

    for part in parts {
        total_len = total_len.wrapping_add(part.len());
        let mut rest = part;
        if tail_len > 0 {
            let take = core::cmp::min(64 - tail_len, rest.len());
            tail[tail_len..tail_len + take].copy_from_slice(&rest[..take]);
            tail_len += take;
            rest = &rest[take..];
            if tail_len == 64 {
                block(&mut h, &tail);
                tail_len = 0;
            }
        }
        while rest.len() >= 64 {
            block(&mut h, &rest[..64]);
            rest = &rest[64..];
        }
        if !rest.is_empty() {
            tail[..rest.len()].copy_from_slice(rest);
            tail_len = rest.len();
        }
    }

    // padding：0x80、零填充、8 字节大端比特长度
    tail[tail_len] = 0x80;
    let padded_end = if tail_len + 1 <= 56 { 56 } else { 64 + 56 };
    for b in tail[tail_len + 1..padded_end].iter_mut() {
        *b = 0;
    }
    let bits = (total_len as u64).wrapping_mul(8);
    tail[padded_end..padded_end + 8].copy_from_slice(&bits.to_be_bytes());
    block(&mut h, &tail);

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn build_ws_upgrade_response(ws_key: &str) -> Vec<u8> {
    let accept = compute_ws_accept(ws_key);
    let response = alloc::format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Accept: {}\r\n\
         \r\n",
        accept,
    );
    response.into_bytes()
}

// ---------------------------------------------------------------------------
// Frame I/O
// ---------------------------------------------------------------------------

/// Hard caps for no_std targets where `ServerConfig` is unavailable:
/// a single frame may claim up to 16 MiB and one assembled message at most
/// 64 MiB before the connection is failed.
const LITE_WS_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
const LITE_WS_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// permessage-deflate helpers (RFC 7692) — std 构建专属（flate2 随 std 启用）
// ---------------------------------------------------------------------------

/// permessage-deflate 压缩级别（0-9）：固定 4（中低档，CPU 成本与压缩率折
/// 中；如需调整改此常量即可）。
#[cfg(feature = "std")]
const WS_DEFLATE_LEVEL: u32 = 4;

/// 整消息压缩（raw deflate，无 zlib 头）：每消息新建 Compress 并以 Sync
/// flush 收尾——产出 permessage-deflate 标准尾部 `00 00 FF FF`（空存储块），
/// 且压缩器不复用，即 server_no_context_takeover（每消息独立上下文）语义。
#[cfg(feature = "std")]
pub(crate) fn ws_deflate_message(input: &[u8]) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress, Status};

    let mut compressor = Compress::new(Compression::new(WS_DEFLATE_LEVEL), false);
    // 输出上界按 zlib compressBound 口径（n + n>>12 + n>>14 + n>>25 + 13，
    // 该式已含 sync flush 尾部与位对齐垫的余量）再放 8 字节余量，一次调用
    // 必容纳全部输出。fresh compressor + 足量输出下 CompressError 不可能出现
    //（zlib deflate 仅在内部状态非法时报错）。
    let bound = input.len() + (input.len() >> 12) + (input.len() >> 14) + (input.len() >> 25) + 21;
    let mut out = vec![0u8; bound.max(64)];
    let status = compressor
        .compress(input, &mut out, FlushCompress::Sync)
        .expect("deflate with fresh compressor and compressBound-sized output cannot fail");
    debug_assert!(matches!(status, Status::Ok | Status::StreamEnd | Status::BufError));
    out.truncate(compressor.total_out() as usize);
    out
}

/// 整消息解压（raw deflate，无 zlib 头）：输入以 sync flush 尾（`00 00 FF FF`
/// 空存储块）收尾、无 BFINAL 收尾块，解压循环以「输入耗尽且零产出」为自然
/// 终点。输出截断到 `max_size`（防压缩炸弹），超限即协议错误。
#[cfg(feature = "std")]
pub(crate) fn ws_inflate_message(input: &[u8], max_size: usize) -> anyhow::Result<Vec<u8>> {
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
            .map_err(|e| anyhow::anyhow!("WebSocket deflate decompress failed: {e}"))?;
        out.extend_from_slice(&scratch[..(decomp.total_out() - before_out) as usize]);
        cursor += (decomp.total_in() - before_in) as usize;
        if out.len() > max_size {
            anyhow::bail!("WebSocket decompressed message too large: exceeds {max_size} bytes");
        }
        match status {
            // 收尾块解出 = 完整 deflate 流终点
            Status::StreamEnd => break,
            // BufError = 零进展：输入耗尽即 sync-flush 结尾流的自然终点；
            // 输入尚有剩余 = 流被截断/损坏，按协议错误报错（防死循环）
            Status::BufError => {
                if cursor < input.len() {
                    anyhow::bail!("WebSocket deflate stream truncated");
                }
                break;
            }
            Status::Ok => {}
        }
    }
    Ok(out)
}

/// 从 rbuf 纯函数解析帧头（不消费任何字节）。`client_role` = 本端为客户端
/// （只收服务器帧）；RFC 6455 §5.1 方向规则：client 帧必须掩码，server 帧
/// 必须不掩码，违例即字节流已错位。`Ok(None)` = 字节不足，需补读。
fn parse_ws_header(rbuf: &[u8], client_role: bool) -> anyhow::Result<Option<FrameHeader>> {
    if rbuf.len() < 2 {
        return Ok(None);
    }
    let opcode = rbuf[0] & 0b0000_1111;
    // RFC 7692：RSV1（0x40）= 该数据消息经 permessage-deflate 整消息压缩。
    // 仅提取记录，语义（校验/解压）由消息组装点按构建目标决定。
    let rsv1 = rbuf[0] & 0b0100_0000 != 0;
    let masked = rbuf[1] & 0b1000_0000 != 0;
    if masked == client_role {
        return Err(anyhow::anyhow!(
            "WebSocket frame masking violates RFC 6455 direction rules"
        ));
    }
    let len7 = (rbuf[1] & 0b0111_1111) as usize;
    let ext_len = match len7 {
        126 => 2usize,
        127 => 8usize,
        _ => 0usize,
    };
    if rbuf.len() < 2 + ext_len {
        return Ok(None);
    }
    let payload_len = match len7 {
        126 => u16::from_be_bytes([rbuf[2], rbuf[3]]) as usize,
        127 => {
            let declared = u64::from_be_bytes([
                rbuf[2], rbuf[3], rbuf[4], rbuf[5], rbuf[6], rbuf[7], rbuf[8], rbuf[9],
            ]);
            usize::try_from(declared)
                .map_err(|_| anyhow::anyhow!("WebSocket frame length exceeds address space"))?
        }
        _ => len7,
    };
    if payload_len > LITE_WS_MAX_FRAME_SIZE {
        return Err(anyhow::anyhow!(
            "WebSocket frame too large: {payload_len} bytes exceeds {LITE_WS_MAX_FRAME_SIZE}"
        ));
    }
    let mask_key = if masked {
        if rbuf.len() < 2 + ext_len + 4 {
            return Ok(None);
        }
        Some([
            rbuf[2 + ext_len],
            rbuf[3 + ext_len],
            rbuf[4 + ext_len],
            rbuf[5 + ext_len],
        ])
    } else {
        None
    };
    Ok(Some(FrameHeader {
        opcode,
        rsv1,
        payload_len,
        header_len: 2 + ext_len + if masked { 4 } else { 0 },
        mask_key,
    }))
}

/// 向 rbuf 补一块字节（尽力一块；调用方循环判断够不够）。连接关闭 = 错。
async fn rbuf_fill<S: WebsocketIo>(socket: &mut S, rbuf: &mut Vec<u8>) -> anyhow::Result<()> {
    let mut tmp = [0u8; 8192];
    let n = socket_read(socket, &mut tmp).await?;
    if n == 0 {
        return Err(anyhow::anyhow!("connection closed during read"));
    }
    rbuf.extend_from_slice(&tmp[..n]);
    Ok(())
}

/// 取一帧（可恢复两阶段，[`Websocket::recv`] 与自由函数形态共用）：帧头从
/// rbuf 纯解析、落定即缓存于 `frame`，帧体未到齐只做「向 rbuf 补字节」一种
/// await（字节永不消费）；帧体整帧进 rbuf 后才一次性消费解掩码。中途被取
/// 消重入：帧头缓存仍在、rbuf 字节仍在，从断点续齐——绝不把帧体中段当帧
/// 头读（那会让字节流整体错位）。返回值附带 RSV1 位（RFC 7692 整消息压缩
/// 标志），语义由消息组装点解释。
async fn recv_frame<S: WebsocketIo>(
    socket: &mut S,
    client_role: bool,
    rbuf: &mut Vec<u8>,
    frame: &mut Option<FrameHeader>,
) -> anyhow::Result<(WsFrameImpl, bool)> {
    let (opcode, rsv1, payload_len, header_len, mask_key) = loop {
        if let Some(done) = frame.as_ref() {
            break (done.opcode, done.rsv1, done.payload_len, done.header_len, done.mask_key);
        }
        match parse_ws_header(rbuf, client_role)? {
            Some(done) => *frame = Some(done),
            None => rbuf_fill(socket, rbuf).await?,
        }
    };
    while rbuf.len() < header_len + payload_len {
        rbuf_fill(socket, rbuf).await?;
    }
    let mut payload: Vec<u8> = rbuf[header_len..header_len + payload_len].to_vec();
    rbuf.drain(..header_len + payload_len);
    *frame = None;
    if let Some(mk) = mask_key {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mk[i % 4];
        }
    }
    Ok(match opcode {
        0x0 => (WsFrameImpl::PartData(payload), rsv1),
        0x1 => (WsFrameImpl::Text(payload), rsv1),
        0x2 => (WsFrameImpl::Binary(payload), rsv1),
        0x8 => (WsFrameImpl::Close(None), rsv1),
        0x9 => (WsFrameImpl::Ping, rsv1),
        0xA => (WsFrameImpl::Pong, rsv1),
        _ => return Err(anyhow::anyhow!("unsupported WebSocket opcode: {opcode:#04x}")),
    })
}

/// 组装完整消息（[`Websocket::recv`] 与自由函数形态共用）：Ping 自动按角
/// 色回 Pong；分片重组（PartData 累积）+ 64MiB 消息上限。std 构建额外承
/// 接 RFC 7692 语义：首数据帧 RSV1 置位 = 整消息压缩，全部分片重组完成后
/// 整消息解压（压缩作用于整消息而非单帧）；RSV1 出现在续帧/控制帧按协议
/// 错误处理。no_std 下 RSV1 信息直接忽略，行为与无扩展时代零变化。
async fn assemble_message<S: WebsocketIo, R: FnMut(&mut [u8])>(
    socket: &mut S,
    client_role: bool,
    rng: &mut R,
    rbuf: &mut Vec<u8>,
    frame: &mut Option<FrameHeader>,
) -> anyhow::Result<WsFrame> {
    let mut accum: Vec<u8> = Vec::new();
    #[cfg(feature = "std")]
    let mut compressed = false;
    loop {
        let (msg, rsv1) = recv_frame(socket, client_role, rbuf, frame).await?;
        // RSV1 语义校验与解压钩子仅在 std 构建参与（flate2 随 std 启用）
        #[cfg(feature = "std")]
        match msg {
            WsFrameImpl::Close(_) | WsFrameImpl::Ping | WsFrameImpl::Pong => {
                if rsv1 {
                    return Err(anyhow::anyhow!(
                        "WebSocket protocol error: RSV1 set on control frame"
                    ));
                }
            }
            // 续帧一律不得携带 RSV1（压缩标志只出现在消息首帧）
            WsFrameImpl::PartData(_) => {
                if rsv1 {
                    return Err(anyhow::anyhow!(
                        "WebSocket protocol error: RSV1 set on continuation frame"
                    ));
                }
            }
            WsFrameImpl::Binary(_) | WsFrameImpl::Text(_) => compressed = rsv1,
        }
        #[cfg(not(feature = "std"))]
        let _ = rsv1;
        match msg {
            WsFrameImpl::Close(_) => return Err(anyhow::anyhow!("WebSocket close frame received")),
            WsFrameImpl::Ping => {
                if client_role {
                    send_client_frame(socket, WsFrameImpl::Pong, rng).await?;
                } else {
                    send_server_frame(socket, WsFrameImpl::Pong).await?;
                }
            }
            WsFrameImpl::Pong => {}
            WsFrameImpl::Binary(data) => {
                accum.extend(data);
                #[cfg(feature = "std")]
                if compressed {
                    return Ok(WsFrame::Binary(ws_inflate_message(
                        &accum,
                        LITE_WS_MAX_MESSAGE_SIZE,
                    )?));
                }
                return Ok(WsFrame::Binary(accum));
            }
            WsFrameImpl::Text(data) => {
                accum.extend(data);
                #[cfg(feature = "std")]
                if compressed {
                    let inflated = ws_inflate_message(&accum, LITE_WS_MAX_MESSAGE_SIZE)?;
                    let text = String::from_utf8(inflated)
                        .map_err(|_| anyhow::anyhow!("invalid UTF-8 in WebSocket text frame"))?;
                    return Ok(WsFrame::Text(text));
                }
                let text = String::from_utf8(accum)
                    .map_err(|_| anyhow::anyhow!("invalid UTF-8 in WebSocket text frame"))?;
                return Ok(WsFrame::Text(text));
            }
            WsFrameImpl::PartData(data) => {
                accum.extend(data);
                if accum.len() > LITE_WS_MAX_MESSAGE_SIZE {
                    return Err(anyhow::anyhow!(
                        "WebSocket message too large: exceeds {LITE_WS_MAX_MESSAGE_SIZE} bytes"
                    ));
                }
            }
        }
    }
}

pub async fn ws_recv<S: WebsocketIo>(socket: &mut S) -> anyhow::Result<WsFrame> {
    ws_recv_with_role(socket, WebsocketRole::Server, &mut no_rng).await
}

async fn ws_recv_with_role<S: WebsocketIo, R: FnMut(&mut [u8])>(
    socket: &mut S,
    role: WebsocketRole,
    rng: &mut R,
) -> anyhow::Result<WsFrame> {
    // 自由函数形态无跨调用状态：单次调用内缓冲（行为与直读等价）。
    let mut rbuf = Vec::new();
    ws_recv_with_role_buffered(socket, role, rng, &mut rbuf).await
}

async fn ws_recv_with_role_buffered<S: WebsocketIo, R: FnMut(&mut [u8])>(
    socket: &mut S,
    role: WebsocketRole,
    rng: &mut R,
    rbuf: &mut Vec<u8>,
) -> anyhow::Result<WsFrame> {
    // 帧头缓存为局部变量：跨取消保存在本 future 内，帧体补齐前被取消也能
    // 从断点续读（与 Websocket 形态的持久 frame 字段同语义）。
    let mut frame_cache: Option<FrameHeader> = None;
    assemble_message(socket, matches!(role, WebsocketRole::Client), rng, rbuf, &mut frame_cache).await
}

async fn send_client_frame<S: WebsocketIo, R: FnMut(&mut [u8])>(
    socket: &mut S,
    frame: WsFrameImpl,
    rng: &mut R,
) -> anyhow::Result<()> {
    send_frame(socket, frame, true, rng).await
}

async fn send_server_frame<S: WebsocketIo>(
    socket: &mut S,
    frame: WsFrameImpl,
) -> anyhow::Result<()> {
    send_frame(socket, frame, false, &mut no_rng).await
}

async fn send_frame<S: WebsocketIo, R: FnMut(&mut [u8])>(
    socket: &mut S,
    frame: WsFrameImpl,
    masked: bool,
    rng: &mut R,
) -> anyhow::Result<()> {
    let (fin, opcode, payload) = match frame {
        WsFrameImpl::Close(code_reason) => {
            // RFC 6455 §5.5.1：载荷 = 2 字节 BE 状态码 + reason（空载荷合法）
            let payload = match code_reason {
                None => Vec::new(),
                Some((code, reason)) => {
                    let mut p = (code).to_be_bytes().to_vec();
                    p.extend_from_slice(&reason);
                    p
                }
            };
            (true, 0x8u8, payload)
        }
        WsFrameImpl::Ping => (true, 0x9, Vec::new()),
        WsFrameImpl::Pong => (true, 0xA, Vec::new()),
        WsFrameImpl::Binary(data) => (true, 0x2, data),
        WsFrameImpl::Text(data) => (true, 0x1, data),
        WsFrameImpl::PartData(data) => (false, 0x0, data),
    };

    let payload_len = payload.len();
    let mut hdr = Vec::with_capacity(if masked { 14 } else { 10 });
    hdr.push(if fin { 0x80 | opcode } else { opcode });

    let mask_bit = if masked { 0x80 } else { 0 };
    if payload_len < 126 {
        hdr.push((payload_len as u8) | mask_bit);
    } else if payload_len < 65536 {
        hdr.push(126 | mask_bit);
        hdr.extend((payload_len as u16).to_be_bytes());
    } else {
        hdr.push(127 | mask_bit);
        hdr.extend((payload_len as u64).to_be_bytes());
    }

    if masked {
        let mut mask_key = [0u8; 4];
        rng(&mut mask_key);
        hdr.extend_from_slice(&mask_key);
        ws_write_all(socket, &hdr).await?;

        if payload_len > 0 {
            let mut masked_payload = Vec::with_capacity(payload_len);
            for (i, &b) in payload.iter().enumerate() {
                masked_payload.push(b ^ mask_key[i % 4]);
            }
            ws_write_all(socket, &masked_payload).await?;
        }
    } else {
        ws_write_all(socket, &hdr).await?;
        if payload_len > 0 {
            ws_write_all(socket, &payload).await?;
        }
    }

    socket_flush(socket).await
}

fn no_rng(_bytes: &mut [u8]) {}

pub async fn ws_send_text<S: WebsocketIo>(socket: &mut S, data: &str) -> anyhow::Result<()> {
    send_server_frame(socket, WsFrameImpl::Text(data.as_bytes().to_vec())).await
}

pub async fn ws_send_binary<S: WebsocketIo>(socket: &mut S, data: Vec<u8>) -> anyhow::Result<()> {
    send_server_frame(socket, WsFrameImpl::Binary(data)).await
}

pub async fn ws_send_ping<S: WebsocketIo>(socket: &mut S) -> anyhow::Result<()> {
    send_server_frame(socket, WsFrameImpl::Ping).await
}

pub async fn ws_send_close<S: WebsocketIo>(socket: &mut S) -> anyhow::Result<()> {
    send_server_frame(socket, WsFrameImpl::Close(None)).await
}

async fn ws_write_all<S: WebsocketIo>(socket: &mut S, data: &[u8]) -> anyhow::Result<()> {
    let mut written = 0usize;
    while written < data.len() {
        let n = socket_write(socket, &data[written..]).await?;
        if n == 0 {
            return Err(anyhow::anyhow!("write failed: connection closed"));
        }
        written += n;
    }
    Ok(())
}

async fn socket_read<S: WebsocketIo>(socket: &mut S, buf: &mut [u8]) -> anyhow::Result<usize> {
    socket
        .read(buf)
        .await
        .map_err(|e| anyhow::anyhow!("read failed: {:?}", e))
}

async fn socket_write<S: WebsocketIo>(socket: &mut S, data: &[u8]) -> anyhow::Result<usize> {
    socket
        .write(data)
        .await
        .map_err(|e| anyhow::anyhow!("write failed: {:?}", e))
}

async fn socket_flush<S: WebsocketIo>(socket: &mut S) -> anyhow::Result<()> {
    socket
        .flush()
        .await
        .map_err(|e| anyhow::anyhow!("flush failed: {:?}", e))
}
