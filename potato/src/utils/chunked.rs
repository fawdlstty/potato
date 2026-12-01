//! chunked 传输编码字节级解析共用件。
//!
//! full 侧请求/响应两个 `read_chunked_body` 与 client 侧流式解码
//! （`stream_chunked_body_to_channel`）的内层循环原本三处逐行同构，
//! 本模块把「行扫描 / 大小行解析 / chunk 体补读+终结符校验」抽成单一
//! 实现（泛型缓冲单态化，零额外分配），语义与三处原实现逐字等价。
//!
//! EOF 语义差异由调用方消化：流 EOF 时行扫描/补读返回 `None`/`false`，
//! 客户端侧视为干净结束直接收尾，服务端侧转 "connection closed" 错。

use super::tcp_stream::HttpStream;

/// chunked 帧行级元数据（大小行/trailer 行）单行上限
pub(crate) const CHUNK_METADATA_LINE_MAX: usize = 16 * 1024;

/// 行扫描：找 `buf[cursor..]` 内下一个 CRLF，返回行尾偏移（不含 CRLF）。
/// 行超限即拒；流 EOF 返回 `None`。
pub(crate) async fn read_chunked_line_end<const N: usize>(
    buf: &mut Vec<u8>,
    stream: &mut HttpStream,
    cursor: usize,
    tmp_buf: &mut [u8; N],
    kind: &str,
) -> anyhow::Result<Option<usize>> {
    loop {
        if let Some(pos) = buf[cursor..].windows(2).position(|part| part == b"\r\n") {
            return Ok(Some(cursor + pos));
        }
        if buf.len() - cursor >= CHUNK_METADATA_LINE_MAX {
            anyhow::bail!("chunk {kind} line too large");
        }
        let n = stream.read(&mut tmp_buf[..]).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend(&tmp_buf[..n]);
    }
}

/// chunked 大小行解析：UTF-8 → 剥 `;` chunk 扩展 → 十六进制；空 token 即拒
pub(crate) fn parse_chunked_size(
    buf: &[u8],
    cursor: usize,
    line_end: usize,
) -> anyhow::Result<usize> {
    let size_line = str::from_utf8(&buf[cursor..line_end])?;
    let size_token = size_line
        .split_once(';')
        .map_or(size_line, |(size, _)| size)
        .trim();
    if size_token.is_empty() {
        Err(anyhow::anyhow!("invalid chunk size"))?;
    }
    Ok(usize::from_str_radix(size_token, 16)?)
}

/// chunk 体补读：确保 buf 拥有 `[cursor, cursor+chunk_size+2)` 全部字节并
/// 校验终结 CRLF。流 EOF 返回 `false`（未做终结符校验，调用方按各自语义
/// 收尾）；`true` = 数据齐且终结符合法。
pub(crate) async fn read_chunked_payload<const N: usize>(
    buf: &mut Vec<u8>,
    stream: &mut HttpStream,
    cursor: usize,
    chunk_size: usize,
    tmp_buf: &mut [u8; N],
) -> anyhow::Result<bool> {
    let Some(chunk_end) = cursor.checked_add(chunk_size).and_then(|v| v.checked_add(2)) else {
        anyhow::bail!("chunk size overflow");
    };
    while buf.len() < chunk_end {
        let n = stream.read(&mut tmp_buf[..]).await?;
        if n == 0 {
            return Ok(false);
        }
        buf.extend(&tmp_buf[..n]);
    }
    if &buf[cursor + chunk_size..cursor + chunk_size + 2] != b"\r\n" {
        Err(anyhow::anyhow!("invalid chunk terminator"))?;
    }
    Ok(true)
}
