//! HTTP Range Requests 解析（RFC 9110 §14）。
//!
//! 纯解析模块：`bytes` 单位 ranges-specifier 的语法校验、越界判定、区间
//! 合并；响应侧构造（206/416/multipart/byteranges 分帧）见
//! [`crate::HttpResponse`] 的 `partial_content` / `multipart_byteranges`。
//!
//! 语义基线（RFC 9110 §14.1.1 / §14.2）：
//! - 语法非法（非 `bytes=` 前缀、非数字、`last-pos < first-pos`、空 spec
//!   等）→ 整个头忽略，按无 Range 请求回 200 完整响应；
//! - 语法合法但全部区间越界（first-pos ≥ size、suffix 0、空文件）→ 416；
//! - 混合可满足/不可满足 → 仅回可满足区间（206）；
//! - 区间按起始位置排序并合并相邻/重叠项（服务端 MAY 合并，§14.2）；
//! - 合并后条数超上限 → 整个头忽略回 200（防多区间请求放大内存，RFC
//!   允许 MAY ignore）。

/// 单个字节区间（闭区间，`end` 含在内；解析后保证 `end < size`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// 起始偏移（含）。
    pub start: u64,
    /// 结束偏移（含）。
    pub end: u64,
}

impl ByteRange {
    /// 区间字节长度。
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    /// 区间是否为空（`end < start`，解析器正常不产出）。
    pub fn is_empty(&self) -> bool {
        self.end < self.start
    }

    /// `Content-Range` 头值（RFC 9110 §14.4）：`bytes {start}-{end}/{total}`。
    pub fn content_range_value(&self, total_size: u64) -> String {
        format!("bytes {}-{}/{}", self.start, self.end, total_size)
    }
}

/// `Range: bytes=...` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeSpec {
    /// 头不存在/语法非法/合并后超上限 → 忽略 Range，按完整响应处理。
    Ignore,
    /// 语法合法但没有任何可满足区间 → 416（`Content-Range: bytes */{size}`）。
    Unsatisfiable,
    /// 可满足区间（已排序、已合并、已按 size 收敛）。
    Satisfiable(Vec<ByteRange>),
}

/// 合并后区间条数上限：超限整个头忽略（防 `bytes=0-,1-,2-,...` 型请求
/// 无界放大响应体）。
pub const MAX_RANGES: usize = 16;

/// 解析 `Range` 头值（原样字符串，含大小写变体与 OWS）。`size` 为资源
/// 总字节数。多区间用逗号分隔，逐项 OWS 容忍，`bytes` 前缀大小写不敏感。
pub fn parse_bytes_ranges(header: &str, size: u64) -> RangeSpec {
    let header = header.trim();
    // bytes= 前缀大小写不敏感（RFC 9110 §14.1 range units 大小写不敏感）；
    // 不识别的单位按「不理解的单位」忽略整个头（§14.2 MUST ignore）
    let Some(spec) = header.strip_prefix("bytes=").or_else(|| header.strip_prefix("Bytes="))
        .or_else(|| header.strip_prefix("BYTES="))
    else {
        return RangeSpec::Ignore;
    };

    let mut ranges: Vec<ByteRange> = Vec::new();
    let mut any_unsatisfiable = false;
    let mut raw_count = 0usize;
    for part in spec.split(',') {
        raw_count += 1;
        if raw_count > MAX_RANGES * 2 {
            // 原始条数无界增长（如超长攻击头）：直接按非法头忽略
            return RangeSpec::Ignore;
        }
        match parse_range_spec_part(part.trim(), size) {
            RangePart::Invalid => return RangeSpec::Ignore,
            RangePart::Unsatisfiable => any_unsatisfiable = true,
            RangePart::Range(r) => ranges.push(r),
        }
    }
    if ranges.is_empty() {
        // 没有任何可满足区间：合法语法 + 全越界 → 416；全非法已在上面返回
        return RangeSpec::Unsatisfiable;
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let merged = coalesce_ranges(&ranges);
    if merged.len() > MAX_RANGES {
        return RangeSpec::Ignore;
    }
    // any_unsatisfiable 且有可满足区间：仅回可满足区间（206）
    let _ = any_unsatisfiable;
    RangeSpec::Satisfiable(merged)
}

/// 合并排序后区间中的相邻/重叠项（`next.start <= cur.end + 1` 视为可并）。
fn coalesce_ranges(sorted: &[ByteRange]) -> Vec<ByteRange> {
    let mut merged: Vec<ByteRange> = Vec::with_capacity(sorted.len());
    for &r in sorted {
        match merged.last_mut() {
            Some(last) if r.start <= last.end.saturating_add(1) => {
                if r.end > last.end {
                    last.end = r.end;
                }
            }
            _ => merged.push(r),
        }
    }
    merged
}

/// 单个 range-spec 解析结果。
enum RangePart {
    /// 语法非法（整个头忽略，RFC 9110 §14.1.1）。
    Invalid,
    /// 语法合法但越界不可满足。
    Unsatisfiable,
    /// 可满足区间（已按 size 收敛）。
    Range(ByteRange),
}

/// 解析单个 range-spec（已 trim）：`start-end` / `start-` / `-suffix`。
fn parse_range_spec_part(part: &str, size: u64) -> RangePart {
    if part.is_empty() {
        return RangePart::Invalid;
    }
    let Some((first, last)) = part.split_once('-') else {
        return RangePart::Invalid;
    };
    let first = first.trim();
    let last = last.trim();

    if first.is_empty() {
        // 后缀形态 `-N`：取资源末尾 N 字节
        let Ok(suffix_len) = last.parse::<u64>() else {
            return RangePart::Invalid;
        };
        if suffix_len == 0 || size == 0 {
            return RangePart::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix_len);
        return RangePart::Range(ByteRange {
            start,
            end: size - 1,
        });
    }

    let Ok(start) = first.parse::<u64>() else {
        return RangePart::Invalid;
    };
    if last.is_empty() {
        // 开放形态 `start-`：到资源末尾
        if size == 0 || start >= size {
            return RangePart::Unsatisfiable;
        }
        return RangePart::Range(ByteRange {
            start,
            end: size - 1,
        });
    }

    // 闭区间形态 `start-end`：last-pos < first-pos 属语法非法（§14.1.1）
    let Ok(end) = last.parse::<u64>() else {
        return RangePart::Invalid;
    };
    if end < start {
        return RangePart::Invalid;
    }
    if size == 0 || start >= size {
        return RangePart::Unsatisfiable;
    }
    RangePart::Range(ByteRange {
        start,
        end: end.min(size - 1),
    })
}

// ---------------------------------------------------------------------------
// 响应侧解析（客户端消费 206 响应用）
// ---------------------------------------------------------------------------

/// `Content-Range` 响应头解析结果（206 单区间形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentRange {
    /// 起始偏移（含）。
    pub start: u64,
    /// 结束偏移（含）。
    pub end: u64,
    /// 资源总字节数；`bytes x-y/*` 形态（总长未知）为 None。
    pub total: Option<u64>,
}

/// 解析 `Content-Range` 响应头值：`bytes {start}-{end}/{total}`。
/// `*` 形态（`bytes */1234` 或 `bytes */*`）按非法返回错误（响应侧单区间
/// 消费只认完整区间形态）；非 `bytes` 单位同样拒绝。
pub fn parse_content_range(header: &str) -> anyhow::Result<ContentRange> {
    let header = header.trim();
    let spec = header
        .strip_prefix("bytes")
        .ok_or_else(|| anyhow::anyhow!("unsupported content-range unit"))?
        .trim_start();
    let (range_part, total_part) = spec
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("content-range missing '/'"))?;
    let (start, end) = range_part
        .split_once('-')
        .ok_or_else(|| anyhow::anyhow!("content-range missing '-'"))?;
    let start: u64 = start
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid content-range start"))?;
    let end: u64 = end
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid content-range end"))?;
    if end < start {
        anyhow::bail!("content-range end < start");
    }
    let total = match total_part.trim() {
        "*" => None,
        s => Some(
            s.parse::<u64>()
                .map_err(|_| anyhow::anyhow!("invalid content-range total"))?,
        ),
    };
    if let Some(t) = total {
        if end >= t {
            anyhow::bail!("content-range end out of total bounds");
        }
    }
    Ok(ContentRange { start, end, total })
}

/// multipart/byteranges 响应的单一分段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByterangePart {
    /// 段区间起始偏移（含，取自段头 `Content-Range`）。
    pub start: u64,
    /// 段区间结束偏移（含）。
    pub end: u64,
    /// 段体字节。
    pub data: Vec<u8>,
}

/// 拆解 multipart/byteranges 响应体（206 多区间）：boundary 取自响应
/// Content-Type 参数段，逐段解析头区 `Content-Range` 并提取段体。
/// 单区间响应（非 multipart）返回错误——调用方按响应 Content-Type 分流。
pub fn parse_multipart_byteranges(content_type: &str, body: &[u8]) -> anyhow::Result<Vec<ByterangePart>> {
    let boundary = content_type
        .split(';')
        .skip(1)
        .find_map(|param| {
            let param = param.trim();
            param
                .strip_prefix("boundary=")
                .map(|b| b.trim_matches('"').to_string())
        })
        .ok_or_else(|| anyhow::anyhow!("content-type missing boundary parameter"))?;
    let dash_boundary = format!("--{boundary}");
    let mut parts = Vec::new();
    // 逐段扫描：定位 --boundary 行 → 跳过到头区 → 解析 Content-Range →
    // 空行后取体至下一个 --boundary 行
    let mut cursor = 0usize;
    while let Some(pos) = find_subsequence(&body[cursor..], dash_boundary.as_bytes()) {
        let seg_start = cursor + pos + dash_boundary.len();
        // 终结 boundary（--boundary--）即扫描结束
        if body.get(seg_start..seg_start + 2) == Some(b"--") {
            break;
        }
        // 跳过 boundary 行的 CRLF
        let after_boundary = seg_start + 2;
        let head_start = after_boundary;
        // 找段体起点：头区与体以 CRLFCRLF 分隔
        let Some(body_off) = find_subsequence(&body[head_start..], b"\r\n\r\n") else {
            anyhow::bail!("byteranges part header not terminated");
        };
        let head = String::from_utf8_lossy(&body[head_start..head_start + body_off]).into_owned();
        let content_range = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-range")
                    .then(|| v.trim().to_string())
            })
            .ok_or_else(|| anyhow::anyhow!("byteranges part missing Content-Range"))?;
        let range = parse_content_range(&content_range)?;
        let data_start = head_start + body_off + 4;
        // 段体至下一个 boundary 行前（去掉尾部 CRLF）
        let rest = &body[data_start..];
        let Some(next) = find_subsequence(rest, dash_boundary.as_bytes()) else {
            anyhow::bail!("byteranges part body not terminated");
        };
        let mut data_end = next;
        if rest[..next].ends_with(b"\r\n") {
            data_end -= 2;
        }
        parts.push(ByterangePart {
            start: range.start,
            end: range.end,
            data: rest[..data_end].to_vec(),
        });
        cursor = data_start + next;
    }
    if parts.is_empty() {
        anyhow::bail!("no byteranges parts found");
    }
    Ok(parts)
}

/// 子序列查找（朴素实现；byteranges 段数有 MAX_RANGES 上限，规模有限）
fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sat(header: &str, size: u64) -> Vec<ByteRange> {
        match parse_bytes_ranges(header, size) {
            RangeSpec::Satisfiable(r) => r,
            other => panic!("expected satisfiable, got {other:?} for {header:?}"),
        }
    }

    #[test]
    fn single_range_basic() {
        assert_eq!(sat("bytes=0-99", 1000), vec![ByteRange { start: 0, end: 99 }]);
        assert_eq!(
            sat("bytes=100-", 1000),
            vec![ByteRange { start: 100, end: 999 }]
        );
        // end 越界收敛到 size-1
        assert_eq!(
            sat("bytes=100-999999", 1000),
            vec![ByteRange { start: 100, end: 999 }]
        );
    }

    #[test]
    fn suffix_range() {
        // 末尾 N 字节
        assert_eq!(
            sat("bytes=-100", 1000),
            vec![ByteRange { start: 900, end: 999 }]
        );
        // N 超过文件大小 → 全文件
        assert_eq!(
            sat("bytes=-9999", 1000),
            vec![ByteRange { start: 0, end: 999 }]
        );
        // N 超过 u32：saturating
        assert_eq!(sat("bytes=-18446744073709551615", 4), vec![ByteRange { start: 0, end: 3 }]);
    }

    #[test]
    fn case_and_ows_tolerated() {
        assert_eq!(sat("BYTES=0-1", 10), sat("bytes=0-1", 10));
        assert_eq!(sat(" Bytes=0-1 ", 10), sat("bytes=0-1", 10));
        assert_eq!(sat("bytes= 0 - 1 , 3 - 4 ", 10), sat("bytes=0-1,3-4", 10));
    }

    #[test]
    fn multi_range_sorted_and_coalesced() {
        // 乱序 + 相邻合并
        assert_eq!(
            sat("bytes=10-19,0-4,5-9", 100),
            vec![ByteRange { start: 0, end: 19 }]
        );
        // 重叠合并
        assert_eq!(
            sat("bytes=0-10,5-20", 100),
            vec![ByteRange { start: 0, end: 20 }]
        );
        // 不相邻保持多项
        assert_eq!(
            sat("bytes=0-4,10-14", 100),
            vec![
                ByteRange { start: 0, end: 4 },
                ByteRange { start: 10, end: 14 }
            ]
        );
    }

    #[test]
    fn invalid_specs_ignore_whole_header() {
        // 非法单位 / 非法语法 → 200 完整响应（RFC 9110 §14.1.1 invalid → ignore）
        for header in [
            "items=0-1",       // 不认识的单位
            "",                // 空
            "bytes=",          // 空 spec
            "bytes=,",         // 空 spec 列表
            "bytes=a-b",       // 非数字
            "bytes=5-2",       // last < first（语法非法，非 416）
            "bytes=0-1,",      // 尾随空 spec
            "bytes=0-1;foo=2", // 分号参数不支持
            "bytes=--1",       // 双负号
        ] {
            assert_eq!(
                parse_bytes_ranges(header, 100),
                RangeSpec::Ignore,
                "header {header:?} should be ignored"
            );
        }
    }

    #[test]
    fn unsatisfiable_specs() {
        // 全部越界 → 416
        for header in [
            "bytes=1000-",      // start == size
            "bytes=1000-2000",  // start > size
            "bytes=-0",         // suffix 0
            "bytes=-0,2000-",   // 全部越界（混合仅 416 当无任何可满足）
        ] {
            assert_eq!(
                parse_bytes_ranges(header, 1000),
                RangeSpec::Unsatisfiable,
                "header {header:?} should be unsatisfiable"
            );
        }
        // 空文件任何合法 spec 都不可满足
        assert_eq!(parse_bytes_ranges("bytes=0-", 0), RangeSpec::Unsatisfiable);
        assert_eq!(parse_bytes_ranges("bytes=-5", 0), RangeSpec::Unsatisfiable);
        // 混合：可满足的回 206，越界的静默丢弃
        assert_eq!(
            sat("bytes=0-4,2000-", 1000),
            vec![ByteRange { start: 0, end: 4 }]
        );
    }

    #[test]
    fn range_count_cap() {
        // 合并后仍超上限 → 整头忽略
        let mut header = String::from("bytes=");
        for i in 0..40u64 {
            if i > 0 {
                header.push(',');
            }
            header.push_str(&format!("{}-{}", i * 10, i * 10));
        }
        assert_eq!(parse_bytes_ranges(&header, 1000), RangeSpec::Ignore);
        // 合并能压回上限 → 正常满足（相邻区间被合并）
        let mut header = String::from("bytes=");
        for i in 0..20u64 {
            if i > 0 {
                header.push(',');
            }
            header.push_str(&format!("{}-{}", i * 5, i * 5 + 4));
        }
        assert_eq!(sat(&header, 1000), vec![ByteRange { start: 0, end: 99 }]);
    }

    #[test]
    fn content_range_value_format() {
        let r = ByteRange { start: 2, end: 5 };
        assert_eq!(r.len(), 4);
        assert_eq!(r.content_range_value(100), "bytes 2-5/100");
    }

    #[test]
    fn giant_start_no_overflow() {
        // u64 边界：start 越界（≥ size）→ 416，不发生回绕
        assert_eq!(
            parse_bytes_ranges("bytes=18446744073709551615-", 10),
            RangeSpec::Unsatisfiable
        );
        assert_eq!(
            parse_bytes_ranges("bytes=18446744073709551614-", 10),
            RangeSpec::Unsatisfiable
        );
        // 巨大 suffix 形态 saturating 到全文件
        assert_eq!(
            sat("bytes=-18446744073709551615", 10),
            vec![ByteRange { start: 0, end: 9 }]
        );
    }
}
