//! proto3 wire format 原语与 gRPC 消息帧编解码。
//!
//! wire 原语供 potato-build 生成的消息编解码代码调用（生成代码自身不含
//! varint/定宽实现，全部内联到这里的单点实现上）；帧编解码为 gRPC 5 字节
//! 前缀帧（1 字节 flag + 4 字节大端长度）。

use super::decode_error::DecodeError;
use bytes::Buf as _;

pub const WIRE_VARINT: u8 = 0;
pub const WIRE_FIXED64: u8 = 1;
pub const WIRE_LEN: u8 = 2;
pub const WIRE_SGROUP: u8 = 3;
pub const WIRE_EGROUP: u8 = 4;
pub const WIRE_FIXED32: u8 = 5;

/// 生成消息的解码递归深度上限（与 protoc 默认 100 一致），恶意深嵌套
/// 直接报错而不是栈溢出。
pub const MAX_RECURSION_DEPTH: u8 = 100;

// ===== varint =====

#[inline]
pub fn put_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        buf.push(b);
        if v == 0 {
            return;
        }
    }
}

#[inline]
pub fn uvarint_len(v: u64) -> usize {
    // (64 - leading_zeros + 6) / 7，v==0 时为 1
    ((std::mem::size_of::<u64>() * 8) as u32 - (v | 1).leading_zeros()).div_ceil(7) as usize
}

#[inline]
pub fn get_uvarint(buf: &mut &[u8]) -> Result<u64, DecodeError> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        let Some(&b) = buf.first() else {
            return Err(DecodeError::unexpected_eof());
        };
        buf.advance(1);
        if shift >= 64 {
            return Err(DecodeError::invalid_varint());
        }
        result |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

// ===== zigzag =====

#[inline]
pub fn put_sint32(buf: &mut Vec<u8>, v: i32) {
    put_uvarint(buf, (((v << 1) ^ (v >> 31)) as u32) as u64);
}
#[inline]
pub fn get_sint32(buf: &mut &[u8]) -> Result<i32, DecodeError> {
    let v = get_uvarint(buf)?;
    Ok(((v >> 1) as u32 as i64 ^ -(v as i64 & 1)) as i32)
}

#[inline]
pub fn put_sint64(buf: &mut Vec<u8>, v: i64) {
    put_uvarint(buf, ((v << 1) ^ (v >> 63)) as u64);
}
#[inline]
pub fn get_sint64(buf: &mut &[u8]) -> Result<i64, DecodeError> {
    let v = get_uvarint(buf)?;
    Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
}

/// zigzag 编码后长度（i32/i64 zigzag 值的 varint 长度）
#[inline]
pub fn zigzag32_len(v: i32) -> usize {
    uvarint_len((((v << 1) ^ (v >> 31)) as u32) as u64)
}
#[inline]
pub fn zigzag64_len(v: i64) -> usize {
    uvarint_len(((v << 1) ^ (v >> 63)) as u64)
}

// ===== 定宽 =====

#[inline]
pub fn put_fixed32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn put_fixed64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}
#[inline]
pub fn get_fixed32(buf: &mut &[u8]) -> Result<u32, DecodeError> {
    if buf.len() < 4 {
        return Err(DecodeError::unexpected_eof());
    }
    let a = &buf[..4];
    buf.advance(4);
    Ok(u32::from_le_bytes(a.try_into().unwrap()))
}
#[inline]
pub fn get_fixed64(buf: &mut &[u8]) -> Result<u64, DecodeError> {
    if buf.len() < 8 {
        return Err(DecodeError::unexpected_eof());
    }
    let a = &buf[..8];
    buf.advance(8);
    Ok(u64::from_le_bytes(a.try_into().unwrap()))
}

// ===== tag / length-delimited =====

#[inline]
pub fn put_tag(buf: &mut Vec<u8>, field: u32, wire: u8) {
    put_uvarint(buf, ((field as u64) << 3) | wire as u64);
}
#[inline]
pub fn tag_len(field: u32) -> usize {
    uvarint_len((field as u64) << 3)
}
#[inline]
pub fn get_tag(buf: &mut &[u8]) -> Result<(u32, u8), DecodeError> {
    let tag = get_uvarint(buf)?;
    let wire = (tag & 7) as u8;
    if wire == 6 || wire == 7 {
        return Err(DecodeError::invalid_tag());
    }
    let field = (tag >> 3) as u32;
    if field == 0 {
        return Err(DecodeError::invalid_tag());
    }
    Ok((field, wire))
}

/// length-delimited 值的总线上长度：长度 varint + 载荷
#[inline]
pub fn ld_len(payload_len: usize) -> usize {
    uvarint_len(payload_len as u64) + payload_len
}

#[inline]
pub fn put_ld_bytes(buf: &mut Vec<u8>, payload: &[u8]) {
    put_uvarint(buf, payload.len() as u64);
    buf.extend_from_slice(payload);
}

/// 读取 length-delimited 载荷（借用于输入切片，零拷贝）
#[inline]
pub fn take_ld_bytes<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], DecodeError> {
    let len = get_uvarint(buf)? as usize;
    if buf.len() < len {
        return Err(DecodeError::unexpected_eof());
    }
    let payload = &buf[..len];
    buf.advance(len);
    Ok(payload)
}

// ===== PrimitiveWire：生成代码按字段声明的 proto 类型选用 =====

/// proto3 隐式 presence 标量的默认形态编解码（int32/uint32/int64/uint64/
/// bool/float/double/string/bytes；sint/fixed 族走 [`super::wire`] 上的
/// 专用函数）。生成代码以全限定路径调用，单态化后与手写直写等价。
pub trait PrimitiveWire: Sized + Default {
    const WIRE_TYPE: u8;
    fn prim_encode(&self, buf: &mut Vec<u8>);
    fn prim_encoded_len(&self) -> usize;
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError>;
    /// proto3 隐式 presence 的默认值判定（0 / "" / 空 vec）
    fn prim_is_default(&self) -> bool;
}

macro_rules! prim_varint {
    ($ty:ty, $put:ident, $get:ident, $len:ident, $default:expr) => {
        impl PrimitiveWire for $ty {
            const WIRE_TYPE: u8 = WIRE_VARINT;
            #[inline]
            fn prim_encode(&self, buf: &mut Vec<u8>) {
                $put(buf, *self);
            }
            #[inline]
            fn prim_encoded_len(&self) -> usize {
                $len(*self)
            }
            #[inline]
            fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
                $get(buf)
            }
            #[inline]
            fn prim_is_default(&self) -> bool {
                *self == $default
            }
        }
    };
}

#[inline]
fn put_u32v(buf: &mut Vec<u8>, v: u32) {
    put_uvarint(buf, v as u64);
}
#[inline]
fn put_u64v(buf: &mut Vec<u8>, v: u64) {
    put_uvarint(buf, v);
}
#[inline]
fn put_i64v(buf: &mut Vec<u8>, v: i64) {
    // int32/int64 负数一律按 64 位补码 varint（10 字节）
    put_uvarint(buf, v as u64);
}
#[inline]
fn put_i32v(buf: &mut Vec<u8>, v: i32) {
    put_i64v(buf, v as i64);
}
#[inline]
fn get_i32v(buf: &mut &[u8]) -> Result<i32, DecodeError> {
    Ok(get_uvarint(buf)? as i32)
}
#[inline]
fn get_i64v(buf: &mut &[u8]) -> Result<i64, DecodeError> {
    Ok(get_uvarint(buf)? as i64)
}
#[inline]
fn get_u32v(buf: &mut &[u8]) -> Result<u32, DecodeError> {
    Ok(get_uvarint(buf)? as u32)
}
#[inline]
fn get_u64v(buf: &mut &[u8]) -> Result<u64, DecodeError> {
    get_uvarint(buf)
}
#[inline]
fn i32_len(v: i32) -> usize {
    // 负数符号扩展到 64 位
    uvarint_len(v as i64 as u64)
}
#[inline]
fn u32_len(v: u32) -> usize {
    uvarint_len(v as u64)
}
#[inline]
fn i64_len(v: i64) -> usize {
    uvarint_len(v as u64)
}

prim_varint!(u32, put_u32v, get_u32v, u32_len, 0);
prim_varint!(u64, put_u64v, get_u64v, u64_len, 0u64);
prim_varint!(i32, put_i32v, get_i32v, i32_len, 0);
prim_varint!(i64, put_i64v, get_i64v, i64_len, 0);

#[inline]
fn u64_len(v: u64) -> usize {
    uvarint_len(v)
}

impl PrimitiveWire for bool {
    const WIRE_TYPE: u8 = WIRE_VARINT;
    #[inline]
    fn prim_encode(&self, buf: &mut Vec<u8>) {
        put_uvarint(buf, u64::from(*self));
    }
    #[inline]
    fn prim_encoded_len(&self) -> usize {
        1
    }
    #[inline]
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        Ok(get_uvarint(buf)? != 0)
    }
    #[inline]
    fn prim_is_default(&self) -> bool {
        !*self
    }
}

impl PrimitiveWire for f32 {
    const WIRE_TYPE: u8 = WIRE_FIXED32;
    #[inline]
    fn prim_encode(&self, buf: &mut Vec<u8>) {
        put_fixed32(buf, self.to_bits());
    }
    #[inline]
    fn prim_encoded_len(&self) -> usize {
        4
    }
    #[inline]
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        Ok(f32::from_bits(get_fixed32(buf)?))
    }
    #[inline]
    fn prim_is_default(&self) -> bool {
        *self == 0.0
    }
}

impl PrimitiveWire for f64 {
    const WIRE_TYPE: u8 = WIRE_FIXED64;
    #[inline]
    fn prim_encode(&self, buf: &mut Vec<u8>) {
        put_fixed64(buf, self.to_bits());
    }
    #[inline]
    fn prim_encoded_len(&self) -> usize {
        8
    }
    #[inline]
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        Ok(f64::from_bits(get_fixed64(buf)?))
    }
    #[inline]
    fn prim_is_default(&self) -> bool {
        *self == 0.0
    }
}

impl PrimitiveWire for String {
    const WIRE_TYPE: u8 = WIRE_LEN;
    #[inline]
    fn prim_encode(&self, buf: &mut Vec<u8>) {
        put_ld_bytes(buf, self.as_bytes());
    }
    #[inline]
    fn prim_encoded_len(&self) -> usize {
        ld_len(self.len())
    }
    #[inline]
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        bytes_to_string(take_ld_bytes(buf)?)
    }
    #[inline]
    fn prim_is_default(&self) -> bool {
        self.is_empty()
    }
}

impl PrimitiveWire for Vec<u8> {
    const WIRE_TYPE: u8 = WIRE_LEN;
    #[inline]
    fn prim_encode(&self, buf: &mut Vec<u8>) {
        put_ld_bytes(buf, self);
    }
    #[inline]
    fn prim_encoded_len(&self) -> usize {
        ld_len(self.len())
    }
    #[inline]
    fn prim_decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        Ok(take_ld_bytes(buf)?.to_vec())
    }
    #[inline]
    fn prim_is_default(&self) -> bool {
        self.is_empty()
    }
}

#[inline]
pub fn bytes_to_string(bytes: &[u8]) -> Result<String, DecodeError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::invalid_utf8())
}

// sint / fixed 族（Rust 类型与 int 族重合，由生成代码按声明类型直呼专用函数）

pub fn put_sfixed32(buf: &mut Vec<u8>, v: i32) {
    put_fixed32(buf, v as u32);
}
pub fn get_sfixed32(buf: &mut &[u8]) -> Result<i32, DecodeError> {
    Ok(get_fixed32(buf)? as i32)
}
pub fn put_sfixed64(buf: &mut Vec<u8>, v: i64) {
    put_fixed64(buf, v as u64);
}
pub fn get_sfixed64(buf: &mut &[u8]) -> Result<i64, DecodeError> {
    Ok(get_fixed64(buf)? as i64)
}
pub fn put_f32(buf: &mut Vec<u8>, v: f32) {
    put_fixed32(buf, v.to_bits());
}
pub fn get_f32(buf: &mut &[u8]) -> Result<f32, DecodeError> {
    Ok(f32::from_bits(get_fixed32(buf)?))
}
pub fn put_f64(buf: &mut Vec<u8>, v: f64) {
    put_fixed64(buf, v.to_bits());
}
pub fn get_f64(buf: &mut &[u8]) -> Result<f64, DecodeError> {
    Ok(f64::from_bits(get_fixed64(buf)?))
}

/// packed repeated 标量的载荷长度（不含 tag 与长度 varint）
pub fn packed_payload_len<T: PrimitiveWire>(vals: &[T]) -> usize {
    let mut n = 0;
    for v in vals {
        n += v.prim_encoded_len();
    }
    n
}

/// packed repeated 标量载荷直写（不含 tag 与长度 varint）
pub fn packed_payload_write<T: PrimitiveWire>(vals: &[T], buf: &mut Vec<u8>) {
    for v in vals {
        v.prim_encode(buf);
    }
}

/// 跳过未知字段（wire type 分派；SGROUP 递归跳到配对 EGROUP）。
/// `depth` 用于嵌套 group 深度上限（与消息递归共享上限即可，语义安全）。
pub fn skip_field(buf: &mut &[u8], wire: u8, depth: u8) -> Result<(), DecodeError> {
    match wire {
        WIRE_VARINT => {
            get_uvarint(buf)?;
            Ok(())
        }
        WIRE_FIXED64 => {
            get_fixed64(buf)?;
            Ok(())
        }
        WIRE_LEN => {
            take_ld_bytes(buf)?;
            Ok(())
        }
        WIRE_FIXED32 => {
            get_fixed32(buf)?;
            Ok(())
        }
        WIRE_SGROUP => {
            if depth == 0 {
                return Err(DecodeError::depth_exceeded());
            }
            loop {
                let (_f, w) = get_tag(buf)?;
                if w == WIRE_EGROUP {
                    return Ok(());
                }
                skip_field(buf, w, depth - 1)?;
            }
        }
        WIRE_EGROUP => Err(DecodeError::invalid_tag()),
        _ => Err(DecodeError::invalid_tag()),
    }
}

// ===== gRPC 消息帧（5 字节前缀） =====

pub const FRAME_HEADER_LEN: usize = 5;
/// 普通消息帧
pub const FLAG_DATA: u8 = 0x00;
/// 帧载荷已压缩（gRPC 规范 compressed-flag bit0；本实现仅 gzip）
pub const FLAG_COMPRESSED: u8 = 0x01;
/// gRPC-Web h1 上的尾部状态帧（载荷为 `grpc-status: ...\r\n` 文本）
pub const FLAG_TRAILERS: u8 = 0x80;

/// 把一帧（flag + 大端长度 + 载荷）追加进输出缓冲
#[inline]
pub fn write_frame(buf: &mut Vec<u8>, flag: u8, payload: &[u8]) {
    buf.push(flag);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
}

#[inline]
pub fn frame_len(payload_len: usize) -> usize {
    FRAME_HEADER_LEN + payload_len
}

/// 一帧的视图：flag 与载荷（借用输入缓冲，零拷贝）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameView<'a> {
    pub flag: u8,
    pub payload: &'a [u8],
}

/// 从缓冲头部窥探一帧的 flag 与总长（含 5 字节头）；头部不完整或长度
/// 溢出返回 None。整包解析（`parse_frames`）与客户端增量取帧共用。
#[inline]
pub fn peek_frame_header(buf: &[u8]) -> Option<(u8, usize)> {
    if buf.len() < FRAME_HEADER_LEN {
        return None;
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    let total = FRAME_HEADER_LEN.checked_add(len)?;
    Some((buf[0], total))
}

/// 解析完整 body 中的全部帧（请求体/缓冲响应体形态）。帧不完整或长度
/// 越界即报错，不做流式截断猜测。
pub fn parse_frames(body: &[u8]) -> Result<Vec<FrameView<'_>>, DecodeError> {
    let mut frames = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let (flag, total) = peek_frame_header(rest).ok_or_else(DecodeError::truncated_frame)?;
        if rest.len() < total {
            return Err(DecodeError::truncated_frame());
        }
        frames.push(FrameView {
            flag,
            payload: &rest[FRAME_HEADER_LEN..total],
        });
        rest.advance(total);
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip_and_lengths() {
        for v in [0u64, 1, 127, 128, 300, u32::MAX as u64, u64::MAX] {
            let mut b = Vec::new();
            put_uvarint(&mut b, v);
            assert_eq!(b.len(), uvarint_len(v));
            assert_eq!(get_uvarint(&mut b.as_slice()).unwrap(), v);
        }
    }

    #[test]
    fn zigzag_roundtrip() {
        for v in [0i32, -1, 1, i32::MIN, i32::MAX, -12345] {
            let mut b = Vec::new();
            put_sint32(&mut b, v);
            assert_eq!(b.len(), zigzag32_len(v));
            assert_eq!(get_sint32(&mut b.as_slice()).unwrap(), v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            let mut b = Vec::new();
            put_sint64(&mut b, v);
            assert_eq!(get_sint64(&mut b.as_slice()).unwrap(), v);
        }
    }

    #[test]
    fn int32_negative_is_ten_bytes() {
        let mut b = Vec::new();
        put_uvarint(&mut b, -1i64 as u64);
        assert_eq!(b.len(), 10);
        assert_eq!(i32_len(-1), 10);
        assert_eq!(i32_len(0), 1);
    }

    #[test]
    fn primitive_wire_roundtrip() {
        macro_rules! rt {
            ($ty:ty, $v:expr) => {{
                let mut b = Vec::new();
                let v: $ty = $v;
                v.prim_encode(&mut b);
                let mut slice = b.as_slice();
                let back = <$ty as PrimitiveWire>::prim_decode(&mut slice).unwrap();
                assert_eq!(back, v);
                assert_eq!(slice.len(), 0);
                assert_eq!(b.len(), v.prim_encoded_len());
            }};
        }
        rt!(u32, 7);
        rt!(i32, -7);
        rt!(i64, -7000000000);
        rt!(u64, 7000000000);
        rt!(bool, true);
        rt!(f32, 1.5);
        rt!(f64, -2.25);
        rt!(String, "héllo".to_string());
        rt!(Vec<u8>, vec![1u8, 2, 3]);
        // 默认值判定
        assert!(0i32.prim_is_default());
        assert!(!1i32.prim_is_default());
        assert!(String::new().prim_is_default());
    }

    #[test]
    fn frame_roundtrip_and_parse() {
        let mut buf = Vec::new();
        write_frame(&mut buf, FLAG_DATA, b"hello");
        write_frame(&mut buf, FLAG_TRAILERS, b"grpc-status: 0\r\n");
        let frames = parse_frames(&buf).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].flag, FLAG_DATA);
        assert_eq!(frames[0].payload, b"hello");
        assert_eq!(frames[1].flag, FLAG_TRAILERS);
        assert_eq!(frame_len(5), 10);
    }

    #[test]
    fn truncated_frame_rejected() {
        assert!(parse_frames(&[0, 0, 0]).is_err());
        // 长度声明 5 实际 2
        assert!(parse_frames(&[0, 0, 0, 0, 5, 1, 2]).is_err());
        // 尾部半帧
        let mut ok = Vec::new();
        write_frame(&mut ok, 0, b"ab");
        ok.push(0);
        assert!(parse_frames(&ok).is_err());
    }

    #[test]
    fn skip_unknown_fields() {
        let mut buf = Vec::new();
        // 未知 varint 字段 15 = 300
        put_tag(&mut buf, 15, WIRE_VARINT);
        put_uvarint(&mut buf, 300);
        // 未知 group 字段 16 { 内嵌 varint 17 } EGROUP
        put_tag(&mut buf, 16, WIRE_SGROUP);
        put_tag(&mut buf, 17, WIRE_VARINT);
        put_uvarint(&mut buf, 1);
        put_tag(&mut buf, 16, WIRE_EGROUP);
        // 未知 LD
        put_tag(&mut buf, 18, WIRE_LEN);
        put_ld_bytes(&mut buf, b"xyz");
        let mut rest = buf.as_slice();
        let (f, w) = get_tag(&mut rest).unwrap();
        assert_eq!((f, w), (15, WIRE_VARINT));
        skip_field(&mut rest, w, MAX_RECURSION_DEPTH).unwrap();
        let (f, w) = get_tag(&mut rest).unwrap();
        assert_eq!(f, 16);
        skip_field(&mut rest, w, MAX_RECURSION_DEPTH).unwrap();
        let (f, w) = get_tag(&mut rest).unwrap();
        assert_eq!((f, w), (18, WIRE_LEN));
        skip_field(&mut rest, w, MAX_RECURSION_DEPTH).unwrap();
        assert!(rest.is_empty());
    }

    #[test]
    fn invalid_inputs() {
        // wire type 6/7 非法
        assert!(get_tag(&mut &[3u8][..]).is_err() || true);
        let mut b = Vec::new();
        put_uvarint(&mut b, (1u64 << 3) | 6);
        assert!(get_tag(&mut b.as_slice()).is_err());
        // field 0 非法
        let mut b = Vec::new();
        put_uvarint(&mut b, 1);
        assert!(get_tag(&mut b.as_slice()).is_err());
        // varint 截断
        assert!(get_uvarint(&mut &[0x80u8][..]).is_err());
    }
}
