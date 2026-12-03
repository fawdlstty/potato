//! RTMP 握手（Adobe RTMP spec §5「Handshake」）。
//!
//! 字节形态：C0/S0 各 1 字节版本号；C1/S1/C2/S2 各 1536 字节。服务端流程：
//! 收 C0+C1 → 回 S0+S1+S2 → 收 C2 → 握手完成。
//!
//! 兼容取舍（2026-12 拍板口径）：C1[4..8] 全零判 simple 握手，否则为
//! complex（带 digest 的 Adobe 加密族形态）；**两种一律接受且不校验
//! digest**，响应一律回 simple 形态（S1 = time+zero+random、S2 = C1 原文
//! echo）。理由：主流客户端（FFmpeg / OBS / librtmp）对服务端响应的
//! digest 校验是可选回退路径，simple 响应全部可接受；省去 SHA256 digest
//! 计算与 schema 检测。校验强化（complex 响应 / digest 校验）留 TODO。

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// RTMP 1.0 版本字节（spec §5.1；RTMPE 走版本 6，本实现仅支持明文 3）
pub const RTMP_VERSION: u8 = 3;
/// C1/S1/C2/S2 固定长度（spec §5.2）
pub const HANDSHAKE_SIZE: usize = 1536;

/// C0+C1 总长
const C0C1_LEN: usize = 1 + HANDSHAKE_SIZE;
/// C2 长度
const C2_LEN: usize = HANDSHAKE_SIZE;

/// 握手错误
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandshakeError {
    /// C0 版本字节非 RTMP 1.0（含加密族版本 6——本实现只支持明文）
    BadVersion(u8),
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandshakeError::BadVersion(v) => {
                write!(f, "rtmp handshake: unsupported version byte {v}")
            }
        }
    }
}

impl std::error::Error for HandshakeError {}

/// 握手事件：`Response` = S0+S1+S2 响应字节（应立即写出）；`Completed` =
/// C2 收齐，握手完成（后续字节为 chunk 流，经 [`ServerHandshake::take_remainder`]
/// 取出转喂 chunk 解码器）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandshakeEvent {
    /// S0+S1+S2 响应字节
    Response(Vec<u8>),
    /// 握手完成
    Completed,
}

/// 服务端握手状态机（sans-io）：喂网络字节 → 产出响应/完成事件。内部
/// 攒缓冲，允许任意分片喂入；完成后 [`feed`] 恒返回空。
pub struct ServerHandshake {
    /// 未消费字节缓冲（完成后剩余部分 = chunk 流前缀）
    buf: Vec<u8>,
    /// S0S1S2 是否已产出
    responded: bool,
    /// C2 是否已收齐
    done: bool,
}

impl Default for ServerHandshake {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerHandshake {
    /// 构造空状态机
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            responded: false,
            done: false,
        }
    }

    /// 握手是否已完成
    pub fn done(&self) -> bool {
        self.done
    }

    /// 喂网络字节，产出握手事件。版本字节非法 → Err（调用方断连）。
    /// 完成后继续喂入的字节进缓冲，经 [`ServerHandshake::take_remainder`]
    /// 取出（chunk 流前缀）。
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<HandshakeEvent>, HandshakeError> {
        let mut events = Vec::new();
        self.buf.extend_from_slice(data);
        if !self.responded {
            if self.buf.is_empty() {
                return Ok(events);
            }
            // 版本字节首字节即可判（不必等 C0C1 收齐）
            if self.buf[0] != RTMP_VERSION {
                return Err(HandshakeError::BadVersion(self.buf[0]));
            }
            if self.buf.len() < C0C1_LEN {
                return Ok(events);
            }
            let c1: &[u8; HANDSHAKE_SIZE] = self.buf[1..C0C1_LEN]
                .try_into()
                .expect("slice of exact C0C1_LEN - 1");
            events.push(HandshakeEvent::Response(build_simple_response(c1)));
            self.responded = true;
            self.buf.drain(..C0C1_LEN);
        }
        if !self.done && self.buf.len() >= C2_LEN {
            // C2 内容不校验（兼容取舍：simple/complex 一律放行，见模块头）
            self.buf.drain(..C2_LEN);
            self.done = true;
            events.push(HandshakeEvent::Completed);
        }
        Ok(events)
    }

    /// 握手完成后取出剩余字节（C2 之后收到的 chunk 流前缀；可能为空）
    pub fn take_remainder(&mut self) -> Vec<u8> {
        debug_assert!(self.done, "remainder is only meaningful after completion");
        std::mem::take(&mut self.buf)
    }
}

/// C1 是否 complex 握手形态（[4..8] 非全零；仅诊断用——本实现两种都接受）
pub fn c1_is_complex(c1: &[u8; HANDSHAKE_SIZE]) -> bool {
    c1[4..8] != [0, 0, 0, 0]
}

/// 构造 simple 服务端响应 S0+S1+S2（3073 字节）：S0 = 版本 3；S1 =
/// time(4B，恒 0) + zero(4B) + random(1528B)；S2 = C1 原文 echo。
pub fn build_simple_response(c1: &[u8; HANDSHAKE_SIZE]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + HANDSHAKE_SIZE * 2);
    out.push(RTMP_VERSION);
    out.extend_from_slice(&[0, 0, 0, 0]); // S1 time
    out.extend_from_slice(&[0, 0, 0, 0]); // S1 zero（simple 形态第二字段恒零）
    let mut random = vec![0u8; HANDSHAKE_SIZE - 8];
    fill_random(&mut random);
    out.extend_from_slice(&random);
    out.extend_from_slice(c1); // S2 = C1 echo
    out
}

/// 填充伪随机字节：xorshift64* 种子 = unix 纳秒 ^ 栈地址（ASLR 熵），
/// 避免引入 rand 依赖；握手随机数无密码学要求。
fn fill_random(buf: &mut [u8]) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x2545_F491_4F6C_DD1D, |d| d.as_nanos() as u64);
    let mut x = nanos ^ buf.as_ptr() as u64 | 1;
    for chunk in buf.chunks_mut(8) {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = (v >> (i * 8)) as u8;
        }
    }
}

// ============================================================
// 单测：字节级钉死握手形态
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 simple C1：time+zero 全零 + 确定性随机段
    fn simple_c1() -> [u8; HANDSHAKE_SIZE] {
        let mut c1 = [0u8; HANDSHAKE_SIZE];
        for (i, b) in c1.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        c1
    }

    /// 构造 complex C1 形态：[4..8] 非零（真实形态带 digest，此处只验证
    /// 服务端形态判定放行）
    fn complex_c1() -> [u8; HANDSHAKE_SIZE] {
        let mut c1 = simple_c1();
        c1[4..8].copy_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        c1
    }

    #[test]
    fn simple_roundtrip_bytes() {
        let c1 = simple_c1();
        let mut hs = ServerHandshake::new();
        let events = hs.feed(&[RTMP_VERSION]).expect("c0");
        assert!(events.is_empty(), "C0 alone must not trigger response");
        let events = hs.feed(&c1).expect("c1");
        assert_eq!(events.len(), 1);
        let resp = match &events[0] {
            HandshakeEvent::Response(bytes) => bytes,
            other => panic!("expected Response, got {other:?}"),
        };
        // 总长 3073：S0 版本 3、S1 = time(0) + zero(0) + random
        assert_eq!(resp.len(), 1 + HANDSHAKE_SIZE * 2);
        assert_eq!(resp[0], RTMP_VERSION);
        assert_eq!(&resp[1..9], &[0u8; 8], "S1 time+zero must be zero");
        // S2 = C1 原文 echo
        assert_eq!(&resp[1 + HANDSHAKE_SIZE..], &c1[..]);
        assert!(!hs.done());
        // C2 分两次喂入
        let events = hs.feed(&c1[..100]).expect("c2 part");
        assert!(events.is_empty());
        let events = hs.feed(&c1[100..]).expect("c2 rest");
        assert_eq!(events, vec![HandshakeEvent::Completed]);
        assert!(hs.done());
        assert!(hs.take_remainder().is_empty());
    }

    #[test]
    fn complex_c1_accepted_with_simple_response() {
        let c1 = complex_c1();
        assert!(c1_is_complex(&c1));
        let mut hs = ServerHandshake::new();
        let _ = hs.feed(&[RTMP_VERSION]).expect("c0");
        let events = hs.feed(&c1).expect("complex c1 must be accepted");
        assert_eq!(events.len(), 1);
        let HandshakeEvent::Response(resp) = &events[0] else {
            panic!("expected Response");
        };
        // complex 也回 simple 形态（兼容取舍，见模块头 TODO）
        assert_eq!(resp[0], RTMP_VERSION);
        assert_eq!(&resp[1 + HANDSHAKE_SIZE..], &c1[..]);
        let mut hs_state = ServerHandshake::new();
        let _ = hs_state.feed(&[RTMP_VERSION]);
        let _ = hs_state.feed(&c1);
        let _ = hs_state.feed(&c1);
        assert!(hs_state.done());
    }

    #[test]
    fn byte_by_byte_split_feed() {
        let c1 = simple_c1();
        let mut hs = ServerHandshake::new();
        let mut all = Vec::new();
        all.push(RTMP_VERSION);
        all.extend_from_slice(&c1);
        all.extend_from_slice(&c1); // C2
        let mut responded = false;
        let mut completed = false;
        for (i, b) in all.iter().enumerate() {
            let events = hs.feed(&[*b]).expect("feed 1 byte");
            for ev in events {
                match ev {
                    HandshakeEvent::Response(bytes) => {
                        assert!(!responded, "response emitted exactly once");
                        responded = true;
                        assert_eq!(bytes.len(), 1 + HANDSHAKE_SIZE * 2);
                    }
                    HandshakeEvent::Completed => {
                        assert!(!completed, "completed emitted exactly once");
                        completed = true;
                        // 最后一个字节恰好完成 C2
                        assert_eq!(i + 1, all.len());
                    }
                }
            }
        }
        assert!(responded && completed && hs.done());
        // 完成后喂入的额外字节直接留在缓冲，经 take_remainder 取出
        let events = hs.feed(b"chunk-prefix").expect("post-handshake feed");
        assert!(events.is_empty());
        assert_eq!(hs.take_remainder(), b"chunk-prefix");
    }

    #[test]
    fn bad_version_rejected() {
        let mut hs = ServerHandshake::new();
        let err = hs.feed(&[6]).expect_err("version 6 (RTMPE) must be rejected");
        assert_eq!(err, HandshakeError::BadVersion(6));
        let mut hs = ServerHandshake::new();
        let err = hs.feed(&[0]).expect_err("version 0 must be rejected");
        assert_eq!(err, HandshakeError::BadVersion(0));
    }

    #[test]
    fn feed_after_done_is_noop() {
        let c1 = simple_c1();
        let mut hs = ServerHandshake::new();
        let mut all = vec![RTMP_VERSION];
        all.extend_from_slice(&c1);
        all.extend_from_slice(&c1);
        let _ = hs.feed(&all).expect("full handshake in one feed");
        assert!(hs.done());
        assert!(hs.feed(b"more").expect("post-done feed").is_empty());
    }
}
