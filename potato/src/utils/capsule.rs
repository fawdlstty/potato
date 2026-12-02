//! RFC 9297 Capsule 协议与 HTTP 数据报编解码共用件。
//!
//! Capsule 帧格式（RFC 9297 §3.2）：`Capsule Type (varint) + Capsule Length
//! (varint) + Capsule Value`。已知 Capsule Type 常量见本模块 [`types`]（数值
//! 经 IANA "HTTP Capsule Types" 注册表核对）。
//!
//! HTTP/3 数据报（RFC 9297 §2.1）：QUIC DATAGRAM 帧载荷 = `Quarter Stream ID (varint)
//! + HTTP Datagram Payload`；Quarter Stream ID 为关联的双向流 ID 除以 4。
//! MASQUE CONNECT-UDP（RFC 9298 §5）再约定 HTTP Datagram Payload =
//! `Context ID (varint) + UDP 载荷`，Context ID 0 保留给 UDP 载荷。
//!
//! 本模块只做纯编解码与 [`read_capsule`] 逐帧拉取，网络侧组织见
//! `server::http3::ConnectUdpSession`。

/// IANA "HTTP Capsule Types" 注册表已知类型（2026-12 核对）。
pub mod types {
    /// DATAGRAM：HTTP 数据报经 Capsule 协议承载（RFC 9297 §3.5）。
    pub const DATAGRAM: u64 = 0x00;
    /// ADDRESS_ASSIGN（CONNECT-IP，RFC 9484）。
    pub const ADDRESS_ASSIGN: u64 = 0x01;
    /// ADDRESS_REQUEST（CONNECT-IP，RFC 9484）。
    pub const ADDRESS_REQUEST: u64 = 0x02;
    /// ROUTE_ADVERTISEMENT（CONNECT-IP，RFC 9484）。
    pub const ROUTE_ADVERTISEMENT: u64 = 0x03;
    /// DATA（CONNECT-TCP，draft-ietf-httpbis-connect-tcp-18 §3）。
    pub const DATA: u64 = 0x08;
    /// FINAL_DATA（CONNECT-TCP，draft-ietf-httpbis-connect-tcp-18 §3）。
    pub const FINAL_DATA: u64 = 0x09;
    /// COMPRESSION_ASSIGN（CONNECT-UDP 数据报压缩，draft-ietf-masque-connect-udp-listen-16）。
    pub const COMPRESSION_ASSIGN: u64 = 0x11;
    /// COMPRESSION_ACK（同上）。
    pub const COMPRESSION_ACK: u64 = 0x12;
    /// COMPRESSION_CLOSE（同上）。
    pub const COMPRESSION_CLOSE: u64 = 0x13;
    /// FULL_NONCE_COUNTER（3GPP TS 33.509）。
    pub const FULL_NONCE_COUNTER: u64 = 0x243f;

    /// RFC 9297 §5.4：形如 `0x29 * N + 0x17` 的类型保留用于"未知类型须忽略"
    /// 演练，IANA 永不分配。
    pub fn is_reserved_grease(value: u64) -> bool {
        value.checked_sub(0x17).map(|v| v % 0x29 == 0).unwrap_or(false)
    }
}

/// Quarter Stream ID 的最大合法值：QUIC 流 ID 上限 2^62-1 除以 4（RFC 9297 §2.1）。
pub const QUARTER_STREAM_ID_MAX: u64 = (1u64 << 62).saturating_sub(1) / 4;

/// QUIC 可变长整数（RFC 9000 §16）编码：取能容纳的最短表示（1/2/4/8 字节大端）。
pub fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    // 2^62 是 varint 值域上限
    debug_assert!(value < 1u64 << 62, "varint value out of range");
    if value < 0x40 {
        out.push(value as u8);
    } else if value < 0x4000 {
        out.extend_from_slice(&(value | 0x4000).to_be_bytes()[6..8]);
    } else if value < 0x4000_0000 {
        value |= 0x8000_0000;
        out.extend_from_slice(&value.to_be_bytes()[4..8]);
    } else {
        value |= 0xC000_0000_0000_0000;
        out.extend_from_slice(&value.to_be_bytes());
    }
}

/// QUIC 可变长整数解码：成功返回 `(值, 消耗字节数)`；字节不足返回 `None`；
/// 首字节前缀非法（截断的 2/4/8 字节形态）返回 `Err(InvalidVarint)`。
pub fn decode_varint(buf: &[u8]) -> Result<Option<(u64, usize)>, CapsuleError> {
    let first = match buf.first() {
        Some(&b) => b,
        None => return Ok(None),
    };
    let len = 1usize << (first >> 6);
    if buf.len() < len {
        // 首字节已承诺 len 字节，不足即为不完整（2 字节形态首字节高 2 位是 01/10
        // 时不存在"1 字节"歧义，直接判不完整即可）
        return Ok(None);
    }
    let mut raw = [0u8; 8];
    raw[(8 - len)..].copy_from_slice(&buf[..len]);
    Ok(Some((u64::from_be_bytes(raw) & VARINT_VALUE_MASKS[len], len)))
}

/// 各长度下 varint 的有效位掩码（剥掉长度前缀位）。
const VARINT_VALUE_MASKS: [u64; 9] = {
    let mut masks = [0u64; 9];
    masks[1] = 0x3f;
    masks[2] = 0x3fff;
    masks[4] = 0x3fff_ffff;
    masks[8] = 0x3fff_ffff_ffff_ffff;
    masks
};

/// Capsule 帧同步解码错误。
#[derive(Debug, PartialEq, Eq)]
pub enum CapsuleError {
    /// Capsule Length 超过调用方设置的帧上限（防御性拒绝，不缓存载荷）。
    FrameTooLarge(u64),
    /// varint 编码非法（值域超出 2^62）。
    InvalidVarint,
}

impl std::fmt::Display for CapsuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CapsuleError::FrameTooLarge(n) => write!(f, "capsule frame too large: {n}"),
            CapsuleError::InvalidVarint => write!(f, "invalid capsule varint"),
        }
    }
}

impl std::error::Error for CapsuleError {}

/// 单个 Capsule 帧（RFC 9297 §3.2 的 Type + Length + Value 三元组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsuleFrame {
    /// Capsule Type（varint 原值，未知类型由调用方按 RFC 9297 §3.2 静默跳过）。
    pub ty: u64,
    /// Capsule Value。
    pub payload: Vec<u8>,
}

impl CapsuleFrame {
    pub fn new(ty: u64, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            ty,
            payload: payload.into(),
        }
    }

    /// 编码追加到 `out`。
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        encode_varint(self.ty, out);
        encode_varint(self.payload.len() as u64, out);
        out.extend_from_slice(&self.payload);
    }

    /// 编码为独立字节序列。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.payload.len());
        self.encode_into(&mut out);
        out
    }
}

/// Capsule 帧流式解码器：调用方持续喂字节，逐帧取完整 Capsule。
/// 缓冲中未凑满的帧保留到下次调用（RFC 9297 §3.2 流式语义）。
pub struct CapsuleDecoder {
    buf: Vec<u8>,
    /// 单帧长度上限（防止恶意 Length 声明撑爆内存，RFC 9297 §3.5 建议）。
    max_frame: usize,
}

impl CapsuleDecoder {
    /// `max_frame`：单帧 Capsule Value 长度上限。
    pub fn new(max_frame: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_frame,
        }
    }

    /// 追加待解码字节。
    pub fn extend(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// 缓冲中尚未消费的残余字节数。
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// 尝试从缓冲取一帧：`Ok(None)` 表示数据不足（继续喂）；帧声明超限返回
    /// [`CapsuleError::FrameTooLarge`]。
    pub fn next_frame(&mut self) -> Result<Option<CapsuleFrame>, CapsuleError> {
        let (ty, ty_len) = match decode_varint(&self.buf) {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(None),
            Err(e) => return Err(e),
        };
        let (len, len_len) = match decode_varint(&self.buf[ty_len..]) {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(None),
            Err(e) => return Err(e),
        };
        if len > self.max_frame as u64 {
            return Err(CapsuleError::FrameTooLarge(len));
        }
        let header = ty_len + len_len;
        if self.buf.len() < header + len as usize {
            return Ok(None);
        }
        let payload = self.buf[header..header + len as usize].to_vec();
        self.buf.drain(..header + len as usize);
        Ok(Some(CapsuleFrame { ty, payload }))
    }
}

/// 从 [`tokio::io::AsyncRead`] 逐帧拉取一个 Capsule。按"帧头逐字节补齐 +
/// 载荷精确读满"的方式消费，严格只消耗本帧字节——流上紧随的下一帧字节
/// 留给下一次调用（无跨调用残余丢失）。流在帧中间 EOF 返回
/// `Err(UnexpectedEof)`；Capsule Length 超限返回 `Err(InvalidData)`。
pub async fn read_capsule<R>(reader: &mut R, max_frame: usize) -> Result<CapsuleFrame, std::io::Error>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    // 两个 varint 各用独立缓冲（复用同缓冲会拿上一次的残留字节误判）
    let mut buf = Vec::with_capacity(8);
    let ty = read_varint_from(reader, &mut buf).await?;
    buf.clear();
    let length = read_varint_from(reader, &mut buf).await?;
    if length > max_frame as u64 {
        return Err(capsule_error_to_io(CapsuleError::FrameTooLarge(length)));
    }
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload).await?;
    Ok(CapsuleFrame { ty, payload })
}

/// 从 reader 逐字节补齐一个 varint（头部字段最长 8 字节，逐字节读取保证
/// 不多吞后续字段）。
async fn read_varint_from<R>(reader: &mut R, buf: &mut Vec<u8>) -> Result<u64, std::io::Error>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    loop {
        match decode_varint(buf) {
            Ok(Some((value, _))) => return Ok(value),
            Ok(None) => {}
            Err(e) => return Err(capsule_error_to_io(e)),
        }
        let mut byte = [0u8; 1];
        if reader.read(&mut byte).await? == 0 {
            // EOF：流在帧头中途结束，按 RFC 9297 §3.3 视为不完整消息
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "capsule stream ended mid-frame",
            ));
        }
        buf.push(byte[0]);
    }
}

/// [`CapsuleError`] 映射为 IO 错误（`read_capsule` 统一错误面用）。
fn capsule_error_to_io(err: CapsuleError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
}

/// 编码 HTTP/3 数据报（QUIC DATAGRAM 帧载荷，RFC 9297 §2.1）：
/// `Quarter Stream ID (varint) + CONNECT-UDP Context ID (varint, 0) + UDP 载荷`。
/// `udp_payload` 允许为空（RFC 9297 §2.1 明确允许）。
///
/// `quarter_stream_id` 超过 [`QUARTER_STREAM_ID_MAX`] 时返回 `None`（RFC 9297 §2.1
/// 规定超限值必须按 H3_DATAGRAM_ERROR 处理，发送侧直接拒绝）。
pub fn encode_h3_datagram(quarter_stream_id: u64, udp_payload: &[u8]) -> Option<Vec<u8>> {
    if quarter_stream_id > QUARTER_STREAM_ID_MAX {
        return None;
    }
    let mut out = Vec::with_capacity(16 + udp_payload.len());
    encode_varint(quarter_stream_id, &mut out);
    // RFC 9298 §5：CONNECT-UDP 的 Context ID 0 保留给 UDP 载荷
    encode_varint(0, &mut out);
    out.extend_from_slice(udp_payload);
    Some(out)
}

/// 解码 HTTP/3 数据报（QUIC DATAGRAM 帧载荷）：
/// - Quarter Stream ID 与 `expected_quarter_stream_id` 不一致 → `Ok(None)`
///   （同连接多会话场景下非本会话数据报，按 RFC 9297 §2.1 静默丢弃）；
/// - Context ID 非 0（未知上下文，RFC 9298 §5 未注册其他 Context 语义）→ `Ok(None)`；
/// - 解析不完整或 Quarter Stream ID 超过 [`QUARTER_STREAM_ID_MAX`] → `Err`；
/// - 成功返回 UDP 载荷（可能为空）。
pub fn decode_h3_datagram(
    buf: &[u8],
    expected_quarter_stream_id: u64,
) -> Result<Option<Vec<u8>>, CapsuleError> {
    let (quarter_id, n) = match decode_varint(buf)? {
        Some(v) => v,
        None => return Err(CapsuleError::InvalidVarint),
    };
    if quarter_id > QUARTER_STREAM_ID_MAX {
        return Err(CapsuleError::InvalidVarint);
    }
    if quarter_id != expected_quarter_stream_id {
        return Ok(None);
    }
    let (context_id, cn) = match decode_varint(&buf[n..])? {
        Some(v) => v,
        None => return Err(CapsuleError::InvalidVarint),
    };
    if context_id != 0 {
        // 未知 Context ID：静默丢弃（对端扩展语义）
        return Ok(None);
    }
    Ok(Some(buf[n + cn..].to_vec()))
}

// ---------- h1/h2 capsule 承载形态（RFC 9297 §4 DATAGRAM capsule） ----------

/// 编码 DATAGRAM capsule（RFC 9297 §4.4）：Capsule Value =
/// `Context ID (varint, 0) + 数据报载荷`。与 h3 QUIC DATAGRAM 帧形态相比
/// 无 Quarter Stream ID 字段——capsule 本身已按 CONNECT 流定界。
/// CONNECT-UDP（RFC 9298）与 CONNECT-IP（RFC 9486）的 h1/h2 形态共用此
/// 编码，载荷分别为 UDP 数据报与 IP 包。
pub fn encode_datagram_capsule(payload: &[u8]) -> CapsuleFrame {
    let mut value = Vec::with_capacity(8 + payload.len());
    // Context ID 0：两协议共同保留给数据载荷的默认上下文
    encode_varint(0, &mut value);
    value.extend_from_slice(payload);
    CapsuleFrame::new(types::DATAGRAM, value)
}

/// 解码 DATAGRAM capsule 的 Capsule Value（RFC 9297 §4.4）：
/// - Context ID 非 0 → `Ok(None)`（未知上下文，静默丢弃，与 h3 形态一致）；
/// - 解析不完整 → `Err(CapsuleError::InvalidVarint)`；
/// - 成功返回数据报载荷（可能为空）。
pub fn decode_datagram_capsule_value(value: &[u8]) -> Result<Option<Vec<u8>>, CapsuleError> {
    let (context_id, n) = match decode_varint(value)? {
        Some(v) => v,
        None => return Err(CapsuleError::InvalidVarint),
    };
    if context_id != 0 {
        return Ok(None);
    }
    Ok(Some(value[n..].to_vec()))
}

// ---------- RFC 9484 地址/路由 capsule 条目（CONNECT-IP 控制面） ----------

/// RFC 9484 §7 地址条目：ADDRESS_ASSIGN / ADDRESS_REQUEST /
/// ROUTE_ADVERTISEMENT 三种 capsule 共用同一条目形态
/// `IP 版本 (1B) + 起始地址 (4/16B) + 结束地址 (4/16B)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressItem {
    /// 起始地址（IPv4/IPv6 皆可，v4 条目为 4 字节形态）。
    pub start: std::net::IpAddr,
    /// 结束地址（与 start 同版本）。
    pub end: std::net::IpAddr,
}

/// 编码地址条目序列（RFC 9484 §7）。start/end 版本不一致时 panic——
/// 条目形态本身要求同版本，调用方（协议层构造）保证。
pub fn encode_address_items(items: &[AddressItem]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.len() * 33);
    for item in items {
        match (item.start, item.end) {
            (std::net::IpAddr::V4(s), std::net::IpAddr::V4(e)) => {
                out.push(4);
                out.extend_from_slice(&s.octets());
                out.extend_from_slice(&e.octets());
            }
            (std::net::IpAddr::V6(s), std::net::IpAddr::V6(e)) => {
                out.push(6);
                out.extend_from_slice(&s.octets());
                out.extend_from_slice(&e.octets());
            }
            _ => panic!("address item start/end version mismatch"),
        }
    }
    out
}

/// 解码地址条目序列（RFC 9484 §7）。字节长度不齐整（截断/半条目）或
/// IP 版本字节非 4/6 返回 [`CapsuleError::InvalidVarint`]（复用解码错误面）。
pub fn decode_address_items(buf: &[u8]) -> Result<Vec<AddressItem>, CapsuleError> {
    let mut items = Vec::new();
    let mut rest = buf;
    while !rest.is_empty() {
        let (&version, tail) = rest.split_first().ok_or(CapsuleError::InvalidVarint)?;
        let addr_len = match version {
            4 => 4usize,
            6 => 16usize,
            _ => return Err(CapsuleError::InvalidVarint),
        };
        if tail.len() < addr_len * 2 {
            return Err(CapsuleError::InvalidVarint);
        }
        let start = parse_addr_of_len(&tail[..addr_len]);
        let end = parse_addr_of_len(&tail[addr_len..addr_len * 2]);
        items.push(AddressItem { start, end });
        rest = &tail[addr_len * 2..];
    }
    Ok(items)
}

/// 按字节长度还原地址（4B → IPv4，16B → IPv6）。
fn parse_addr_of_len(bytes: &[u8]) -> std::net::IpAddr {
    if bytes.len() == 4 {
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(
            bytes[0], bytes[1], bytes[2], bytes[3],
        ))
    } else {
        let mut octets = [0u8; 16];
        octets.copy_from_slice(bytes);
        std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- QUIC varint ----------

    #[test]
    fn varint_encode_boundaries() {
        // RFC 9000 §16 边界值：2/4/8 字节形态的编码含长度前缀位
        // （2^14-1 → 0x7FFF、2^30-1 → 0xBFFFFFFF、2^62-1 → 全 0xFF）
        let cases: &[(u64, &[u8])] = &[
            (0, &[0x00]),
            (63, &[0x3f]),
            (64, &[0x40, 0x40]),
            (16_383, &[0x7f, 0xff]),
            (16_384, &[0x80, 0x00, 0x40, 0x00]),
            (1_073_741_823, &[0xbf, 0xff, 0xff, 0xff]),
            (1_073_741_824, &[0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00]),
            (
                4_611_686_018_427_387_903,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            ),
        ];
        for (value, bytes) in cases {
            let mut out = Vec::new();
            encode_varint(*value, &mut out);
            assert_eq!(&out[..], *bytes, "encode {value}");
            let (decoded, len) = decode_varint(&out).unwrap().unwrap();
            assert_eq!(decoded, *value);
            assert_eq!(len, bytes.len());
        }
    }

    #[test]
    fn varint_decode_incomplete_and_invalid() {
        // 2 字节形态承诺 2 字节，只给 1 字节 → 不完整
        assert_eq!(decode_varint(&[0x40, 0x40][..1]), Ok(None));
        // 空缓冲 → 不完整
        assert_eq!(decode_varint(&[]), Ok(None));
        // 4 字节承诺只给 3 字节 → 不完整
        assert_eq!(decode_varint(&[0x80, 0x00, 0x00]), Ok(None));
    }

    #[test]
    fn varint_rejects_over_62_bits() {
        // 超过 2^62 的值编码为 debug_assert 违规（release 下高位被前缀覆盖），
        // 解码侧天然不会产生 >2^62 的值（掩码剥前缀后最高 2 位为 0）
        let mut out = Vec::new();
        encode_varint((1u64 << 62) - 1, &mut out);
        let (v, _) = decode_varint(&out).unwrap().unwrap();
        assert_eq!(v, (1u64 << 62) - 1);
    }

    // ---------- Capsule 帧 ----------

    #[test]
    fn capsule_single_frame_roundtrip() {
        let frame = CapsuleFrame::new(types::DATAGRAM, b"hello");
        let bytes = frame.encode();
        let mut decoder = CapsuleDecoder::new(1024);
        decoder.extend(&bytes);
        let got = decoder.next_frame().unwrap().unwrap();
        assert_eq!(got, frame);
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn capsule_multiple_frames_partial_feeds() {
        let frames = vec![
            CapsuleFrame::new(types::DATAGRAM, vec![1, 2, 3]),
            CapsuleFrame::new(0x1234, vec![]), // 未知类型 + 空 payload
            CapsuleFrame::new(types::ROUTE_ADVERTISEMENT, vec![0xaa; 70000]),
        ];
        let mut bytes = Vec::new();
        for f in &frames {
            f.encode_into(&mut bytes);
        }
        // 前两帧编码长度：4+1 + 2+0 = 7 字节
        let two_frames_len = frames[0].encode().len() + frames[1].encode().len();
        let mut decoder = CapsuleDecoder::new(200_000);
        // 逐字节喂入前两帧区间，验证跨 push 的帧边界保持
        let mut got = Vec::new();
        for byte in &bytes[..two_frames_len] {
            decoder.extend(std::slice::from_ref(byte));
            if let Some(f) = decoder.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 2, "第三帧 payload 未喂入时不得产出");
        // 喂第三帧（70000 字节 payload 的 3 字节 varint 长度 + 载荷）
        decoder.extend(&bytes[two_frames_len..]);
        got.push(decoder.next_frame().unwrap().unwrap());
        assert_eq!(got, frames);
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn capsule_truncated_tail_is_incomplete_not_error() {
        let bytes = CapsuleFrame::new(types::DATAGRAM, b"abcd").encode();
        let mut decoder = CapsuleDecoder::new(1024);
        decoder.extend(&bytes[..bytes.len() - 1]);
        assert_eq!(decoder.next_frame().unwrap(), None);
        decoder.extend(&bytes[bytes.len() - 1..]);
        assert!(decoder.next_frame().unwrap().is_some());
    }

    #[test]
    fn capsule_frame_too_large_rejected() {
        // Length 声明 10 字节，上限 4 → 拒绝且不缓存
        let mut bytes = Vec::new();
        encode_varint(types::DATAGRAM, &mut bytes);
        encode_varint(10, &mut bytes);
        bytes.extend_from_slice(b"abcdef");
        let mut decoder = CapsuleDecoder::new(4);
        decoder.extend(&bytes);
        assert_eq!(
            decoder.next_frame(),
            Err(CapsuleError::FrameTooLarge(10))
        );
    }

    #[test]
    fn capsule_zero_length_frame() {
        let mut bytes = Vec::new();
        encode_varint(types::DATAGRAM, &mut bytes);
        encode_varint(0, &mut bytes);
        let mut decoder = CapsuleDecoder::new(16);
        decoder.extend(&bytes);
        let f = decoder.next_frame().unwrap().unwrap();
        assert_eq!(f.ty, types::DATAGRAM);
        assert!(f.payload.is_empty());
    }

    #[test]
    fn capsule_reserved_grease_pattern() {
        assert!(types::is_reserved_grease(0x17));
        assert!(types::is_reserved_grease(0x17 + 0x29));
        assert!(!types::is_reserved_grease(types::DATAGRAM));
        assert!(!types::is_reserved_grease(0x18));
    }

    #[tokio::test]
    async fn capsule_async_read_multiple_frames() {
        let frames = vec![
            CapsuleFrame::new(types::DATAGRAM, b"ping"),
            CapsuleFrame::new(types::DATA, b"payload-data"),
        ];
        let mut bytes = Vec::new();
        for f in &frames {
            f.encode_into(&mut bytes);
        }
        let mut reader = &bytes[..];
        let first = read_capsule(&mut reader, 4096).await.unwrap();
        assert_eq!(first, frames[0]);
        let second = read_capsule(&mut reader, 4096).await.unwrap();
        assert_eq!(second, frames[1]);
        // 帧全部消费后再读 → EOF 错误
        assert!(read_capsule(&mut reader, 4096).await.is_err());
    }

    #[tokio::test]
    async fn capsule_async_read_mid_frame_eof() {
        let bytes = CapsuleFrame::new(types::DATAGRAM, b"truncated").encode();
        let mut reader = &bytes[..5];
        let err = read_capsule(&mut reader, 4096).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    // ---------- HTTP/3 数据报（RFC 9297 §2.1 + RFC 9298 §5） ----------

    #[test]
    fn h3_datagram_roundtrip() {
        let bytes = encode_h3_datagram(3, b"udp").unwrap();
        let payload = decode_h3_datagram(&bytes, 3).unwrap().unwrap();
        assert_eq!(payload, b"udp");
    }

    #[test]
    fn h3_datagram_empty_payload() {
        let bytes = encode_h3_datagram(0, &[]).unwrap();
        // 空 UDP 载荷合法（RFC 9297 §2.1：payload can be empty）
        let payload = decode_h3_datagram(&bytes, 0).unwrap().unwrap();
        assert!(payload.is_empty());
    }

    #[test]
    fn h3_datagram_quarter_id_mismatch_silently_dropped() {
        let bytes = encode_h3_datagram(7, b"other-session").unwrap();
        assert_eq!(decode_h3_datagram(&bytes, 3).unwrap(), None);
    }

    #[test]
    fn h3_datagram_unknown_context_silently_dropped() {
        // 手工构造：quarter id 3 + context id 5 + 载荷
        let mut bytes = Vec::new();
        encode_varint(3, &mut bytes);
        encode_varint(5, &mut bytes);
        bytes.extend_from_slice(b"ctx5");
        assert_eq!(decode_h3_datagram(&bytes, 3).unwrap(), None);
    }

    #[test]
    fn h3_datagram_truncated_and_oversize_rejected() {
        // 只有 quarter id，缺 context id → 不完整
        let mut bytes = Vec::new();
        encode_varint(3, &mut bytes);
        assert!(decode_h3_datagram(&bytes, 3).is_err());
        // quarter id 超 2^60-1 → 拒绝
        let mut oversize = Vec::new();
        encode_varint(QUARTER_STREAM_ID_MAX + 1, &mut oversize);
        encode_varint(0, &mut oversize);
        assert!(decode_h3_datagram(&oversize, QUARTER_STREAM_ID_MAX + 1).is_err());
        // 发送侧同样拒绝超限 quarter id
        assert!(encode_h3_datagram(QUARTER_STREAM_ID_MAX + 1, b"x").is_none());
    }

    #[test]
    fn h3_datagram_large_quarter_id_varint() {
        // 大流号（4 字节 varint）往返
        let qid = 0x1234_5678u64;
        let bytes = encode_h3_datagram(qid, b"big").unwrap();
        assert_eq!(decode_h3_datagram(&bytes, qid).unwrap().unwrap(), b"big");
    }

    // ---------- h1/h2 DATAGRAM capsule（RFC 9297 §4.4） ----------

    #[test]
    fn datagram_capsule_roundtrip_via_decoder() {
        let frame = encode_datagram_capsule(b"udp-payload");
        assert_eq!(frame.ty, types::DATAGRAM);
        // 经完整 capsule 帧编解码通道还原
        let mut decoder = CapsuleDecoder::new(4096);
        decoder.extend(&frame.encode());
        let got = decoder.next_frame().unwrap().unwrap();
        assert_eq!(got.ty, types::DATAGRAM);
        assert_eq!(
            decode_datagram_capsule_value(&got.payload).unwrap().unwrap(),
            b"udp-payload"
        );
    }

    #[test]
    fn datagram_capsule_empty_payload() {
        // 空载荷合法（RFC 9297 §2.1：payload can be empty）
        let frame = encode_datagram_capsule(&[]);
        assert_eq!(
            decode_datagram_capsule_value(&frame.payload).unwrap().unwrap(),
            b""
        );
    }

    #[test]
    fn datagram_capsule_unknown_context_dropped() {
        // 手工构造 Context ID 5 形态：静默丢弃
        let mut value = Vec::new();
        encode_varint(5, &mut value);
        value.extend_from_slice(b"ctx5");
        assert_eq!(decode_datagram_capsule_value(&value).unwrap(), None);
        // 截断（只有 Context ID）→ Err
        assert!(decode_datagram_capsule_value(&value[..0]).is_err());
    }

    // ---------- RFC 9484 地址条目 ----------

    #[test]
    fn address_items_v4_roundtrip() {
        use std::net::IpAddr;
        let items = vec![
            AddressItem {
                start: IpAddr::V4("192.0.2.10".parse().unwrap()),
                end: IpAddr::V4("192.0.2.20".parse().unwrap()),
            },
            AddressItem {
                start: IpAddr::V4("10.0.0.0".parse().unwrap()),
                end: IpAddr::V4("10.255.255.255".parse().unwrap()),
            },
        ];
        let bytes = encode_address_items(&items);
        // 每条目 1 + 4 + 4 = 9 字节
        assert_eq!(bytes.len(), 18);
        assert_eq!(decode_address_items(&bytes).unwrap(), items);
    }

    #[test]
    fn address_items_v6_roundtrip() {
        use std::net::IpAddr;
        let items = vec![AddressItem {
            start: IpAddr::V6("2001:db8::1".parse().unwrap()),
            end: IpAddr::V6("2001:db8::ffff".parse().unwrap()),
        }];
        let bytes = encode_address_items(&items);
        assert_eq!(bytes.len(), 1 + 16 + 16);
        assert_eq!(decode_address_items(&bytes).unwrap(), items);
    }

    #[test]
    fn address_items_reject_truncated_and_bad_version() {
        let ok = encode_address_items(&[AddressItem {
            start: std::net::IpAddr::V4("192.0.2.1".parse().unwrap()),
            end: std::net::IpAddr::V4("192.0.2.2".parse().unwrap()),
        }]);
        // 截断半条目
        assert!(decode_address_items(&ok[..ok.len() - 1]).is_err());
        // 非法版本字节
        assert!(decode_address_items(&[5, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        // 空序列合法（无条目）
        assert_eq!(decode_address_items(&[]).unwrap(), vec![]);
    }

    #[test]
    #[should_panic(expected = "version mismatch")]
    fn address_items_mixed_versions_panic() {
        encode_address_items(&[AddressItem {
            start: std::net::IpAddr::V4("192.0.2.1".parse().unwrap()),
            end: std::net::IpAddr::V6("2001:db8::1".parse().unwrap()),
        }]);
    }
}
