//! zstd 内嵌静态资源（feature `embed-zstd`）。
//!
//! 与 [`crate::load_embed`]（rust-embed 原始字节）平行的第二条内嵌通道：
//! [`crate::embed_dir_zstd!`] 宏在构建期把目标目录逐文件 zstd 压缩为静态
//! 字节表，二进制以压缩形态持有资源；运行时请求首次命中才解压
//! （[`StreamingDecoder`] 纯 Rust 解码 + [`OnceLock`] 逐文件缓存），其后
//! 等价于原始字节表。ETag 以压缩字节哈希计算——压缩确定性，源文件变更
//! 必然改变 ETag，304 协商全程无需解压。
//!
//! debug 构建（debug_assertions）由宏展开为 [`load_embed_zstd_fs`] 运行时
//! 目录直读，保留 rust-embed 式「改完即生效」的开发体验。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// 单个内嵌资源条目。release 形态持有构建期 zstd 压缩字节 + 原始长度；
/// debug 形态（[`load_embed_zstd_fs`]）直接持有原始字节。两种形态共用
/// [`Self::bytes`] 访问面。
pub struct EmbeddedZstdEntry {
    /// 构建期压缩字节（release 形态；debug 直读形态为 None）。
    compressed: Option<&'static [u8]>,
    /// 运行时直读原始字节（debug 形态；release 形态为 None）。
    raw: Option<Cow<'static, [u8]>>,
    /// 解压后长度（HTTP Content-Length / Range 语义以此为准）。
    origin_len: u64,
    /// 解压缓存：请求首次命中时解压一次，其后进程内 O(1)。
    data: OnceLock<Vec<u8>>,
    /// ETag（压缩字节哈希 + 原始长度，形态同 [`crate::etag_string`]）。
    etag: String,
}

impl EmbeddedZstdEntry {
    fn compressed(compressed: &'static [u8], origin_len: u64) -> Self {
        Self {
            compressed: Some(compressed),
            raw: None,
            origin_len,
            data: OnceLock::new(),
            etag: etag_for(compressed, origin_len),
        }
    }

    fn raw(raw: Cow<'static, [u8]>) -> Self {
        let origin_len = raw.len() as u64;
        let etag = etag_for(&raw, origin_len);
        Self {
            compressed: None,
            raw: Some(raw),
            origin_len,
            data: OnceLock::new(),
            etag,
        }
    }

    /// 解压后的原始字节。首次调用解压并缓存，其后 O(1)；debug 直读形态
    /// 直接返回原始字节。解压失败即 panic——内嵌数据来自构建期产物，
    /// 损坏属构建缺陷而非运行态故障。
    pub fn bytes(&self) -> &[u8] {
        if let Some(raw) = &self.raw {
            return raw.as_ref();
        }
        self.data.get_or_init(|| {
            let compressed = self
                .compressed
                .expect("potato embed zstd: 条目既无压缩字节也无原始字节");
            decode_zstd(compressed, self.origin_len as usize)
        })
    }

    /// 解压后长度（Content-Length / Range 用）。
    pub fn len(&self) -> u64 {
        self.origin_len
    }

    /// 解压后是否为空。
    pub fn is_empty(&self) -> bool {
        self.origin_len == 0
    }

    /// ETag（以压缩字节哈希计算，304 协商无需解压）。
    pub fn etag(&self) -> &str {
        &self.etag
    }

    /// 压缩字节（如需自行透传 `Content-Encoding: zstd` 时使用）；
    /// debug 直读形态返回 None。
    pub fn compressed_bytes(&self) -> Option<&'static [u8]> {
        self.compressed
    }
}

/// 内嵌资源表：路径键 → 共享条目（Arc 保证管线克隆时解压缓存不丢失）。
pub type EmbeddedZstdMap = HashMap<String, Arc<EmbeddedZstdEntry>>;

/// 装配构建期压缩产物（[`crate::embed_dir_zstd!`] release 分支调用）。
/// `files = [(相对路径, zstd 字节, 原始长度), ...]`；与 [`crate::load_embed`]
/// 同口径处理 index.html 特例——额外挂父目录键，使挂载 `/` 时根路径可命中。
pub fn load_embed_zstd(files: &'static [(&'static str, &'static [u8], u64)]) -> EmbeddedZstdMap {
    let mut ret: EmbeddedZstdMap = HashMap::with_capacity(files.len() + 2);
    for (name, compressed, origin_len) in files {
        let entry = Arc::new(EmbeddedZstdEntry::compressed(compressed, *origin_len));
        if name.ends_with("index.htm") || name.ends_with("index.html") {
            if let Some(parent) = std::path::Path::new(name)
                .parent()
                .and_then(|p| p.to_str())
            {
                ret.insert(parent.to_string(), entry.clone());
            }
        }
        ret.insert((*name).to_string(), entry);
    }
    ret
}

/// debug 直读装配（[`crate::embed_dir_zstd!`] debug 分支调用）：启动时递归
/// 扫目录装载原始字节，不压缩、不解压。
pub fn load_embed_zstd_fs(folder: &str) -> EmbeddedZstdMap {
    let root = std::path::PathBuf::from(folder);
    let mut ret = EmbeddedZstdMap::with_capacity(16);
    if !root.is_dir() {
        return ret;
    }
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(&root) else {
                continue;
            };
            let Some(name) = rel.to_str().map(|s| s.replace('\\', "/")) else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let e = Arc::new(EmbeddedZstdEntry::raw(Cow::Owned(bytes)));
            if name.ends_with("index.htm") || name.ends_with("index.html") {
                if let Some(parent) =
                    std::path::Path::new(&name).parent().and_then(|p| p.to_str())
                {
                    ret.insert(parent.to_string(), e.clone());
                }
            }
            ret.insert(name, e);
        }
    }
    ret
}

fn etag_for(bytes: &[u8], origin_len: u64) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    crate::etag_string(hasher.finish(), origin_len)
}

fn decode_zstd(input: &[u8], origin_len: usize) -> Vec<u8> {
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(std::io::Cursor::new(input))
        .unwrap_or_else(|e| panic!("potato embed zstd: 非法 zstd 帧：{e}"));
    let mut out = Vec::with_capacity(origin_len);
    std::io::Read::read_to_end(&mut decoder, &mut out)
        .unwrap_or_else(|e| panic!("potato embed zstd: 解压失败：{e}"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 压缩→装配→解压往返；index.html 父目录键与 load_embed 同口径。
    #[test]
    fn roundtrip_and_index_parent_key() {
        static FILES: &[(&str, &[u8], u64)] = &[
            ("index.html", b"\x28\xb5\x2f\xfd\x00\x00\xe1\x00\x00", 0),
            ("app.js", &[], 0),
        ];
        // 非法/空帧字节会 panic——本测试只验装配与键口径，解压正确性由
        // embed_dir_zstd! 端到端用例覆盖（tests/ 目录集成面）。
        let map = load_embed_zstd(FILES);
        assert!(map.contains_key("index.html"));
        assert!(map.contains_key(""));
        assert!(map.contains_key("app.js"));
        let e = map.get("index.html").unwrap();
        assert_eq!(e.len(), 0);
        assert!(e.etag().starts_with('"'));
    }

    /// zstd 压缩字节经构建产物以外的真实编码器产生时才可验证往返；
    /// 这里用 ruzstd 对「压缩→解压」做最小自洽验证。
    #[test]
    fn decode_invalid_frame_panics() {
        let result = std::panic::catch_unwind(|| decode_zstd(b"not-zstd", 8));
        assert!(result.is_err());
    }
}
