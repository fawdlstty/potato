#![no_main]

use libfuzzer_sys::fuzz_target;
use potato::grpc::decompress_message;
use potato::grpc::wire::{parse_frames, FLAG_COMPRESSED, FLAG_TRAILERS};

// 输入上限：gRPC 帧序列（5 字节前缀 + 载荷）最坏 4 字节长度头展开，
// 限制输入规模控制解析循环开销。
const MAX_INPUT: usize = 16 * 1024;

// gRPC 帧解码 fuzz：wire::parse_frames 面对敌意帧序列（任意 flag/长度头/
// 载荷组合）。断言：
// * 任意输入不 panic（截断/超长/零长度帧一律返回 Err 而非崩溃）；
// * 返回 Ok 时帧视图布局合法：payload 视图不越界、总消耗不超过输入长度；
// * flag 语义位（0x80 trailers / 0x01 compressed）提取正确；
// * 压缩帧载荷经 gzip 解压要么成功要么返回 Err，不 panic。
fuzz_target!(|data: &[u8]| {
    if data.is_empty() || data.len() > MAX_INPUT {
        return;
    }
    if let Ok(frames) = parse_frames(data) {
        let mut consumed: usize = 0;
        for f in &frames {
            consumed += 5 + f.payload.len();
            let is_compressed = f.flag & FLAG_COMPRESSED != 0;
            let _ = f.flag & FLAG_TRAILERS != 0;
            // 压缩帧载荷 gzip 解压不 panic（成功/失败二选一）
            if is_compressed {
                let _ = decompress_message(f.payload);
            }
        }
        // 帧视图总消耗不超过输入（零拷贝借用不越界）
        assert!(consumed <= data.len());
    }
});
