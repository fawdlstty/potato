//! tus 1.0.0 客户端（feature = "tus"）：服务端 [`crate::tus::TusServer`] 的
//! 对等上传面（core 协议 + termination 扩展）。
//!
//! 全生命周期：[`TusClient::capabilities`] OPTIONS 能力发现 →
//! [`TusClient::create`] POST 创建（Upload-Length / Upload-Defer-Length /
//! Upload-Metadata，值自动 base64）→ [`TusClient::offset`] HEAD 查询进度
//! （断点恢复依据）→ [`TusClient::upload_chunk`] / [`TusClient::upload`]
//! PATCH 追加（`application/offset+octet-stream` + Upload-Offset 头）→
//! [`TusClient::delete`] DELETE 终止。每个请求携带 `Tus-Resumable: 1.0.0`
//! 版本头；[`TusClient::upload`] 在其上叠加分块 + 自动断点续传：以服务器
//! 权威 offset 为准，PATCH 失败自动 HEAD 重同步后续传。

use std::time::Duration;

use base64::Engine as _;

use crate::client::Session;
use crate::tus::TUS_VERSION;
use crate::{Headers, HttpMethod, HttpResponse, HttpResponseBody};

/// PATCH 请求体 Content-Type（tus core 协议要求）
const OFFSET_OCTET_STREAM: &str = "application/offset+octet-stream";

/// PATCH 失败后 HEAD 重同步的最大次数（超过即整单报错）
const MAX_OFFSET_RESYNC: u32 = 3;

/// `Tus-Resumable: 1.0.0` 版本头
fn tus_resumable_header() -> Headers {
    Headers::Custom(("Tus-Resumable".to_string(), TUS_VERSION.to_string()))
}

/// tus 响应状态校验：不在期望集合内即报错（错误信息含状态码与响应体）
fn ensure_status(res: &HttpResponse, expected: &[u16]) -> anyhow::Result<()> {
    if expected.contains(&res.http_code) {
        return Ok(());
    }
    let body = match &res.body {
        HttpResponseBody::Data(data) => String::from_utf8_lossy(data).into_owned(),
        HttpResponseBody::Static { data, .. } => String::from_utf8_lossy(data).into_owned(),
        HttpResponseBody::Stream(_) => String::new(),
    };
    anyhow::bail!(
        "tus request failed with status {} (expected one of {expected:?}): {}",
        res.http_code,
        body.trim()
    )
}

/// 相对 Location（如 `/files/<id>`）拼接 base URL authority 得绝对 URL；
/// 绝对 URL 原样返回
fn resolve_url(base_url: &str, location: &str) -> anyhow::Result<String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_string());
    }
    let uri = base_url
        .parse::<http::Uri>()
        .map_err(|e| anyhow::anyhow!("invalid tus base url {base_url:?}: {e}"))?;
    let host = uri
        .host()
        .ok_or_else(|| anyhow::anyhow!("tus base url missing host: {base_url:?}"))?;
    let scheme = uri.scheme_str().unwrap_or("http");
    let authority = match uri.port_u16() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    if location.starts_with('/') {
        Ok(format!("{scheme}://{authority}{location}"))
    } else {
        Ok(format!("{scheme}://{authority}/{location}"))
    }
}

/// OPTIONS 能力发现结果
#[derive(Debug, Clone, Default)]
pub struct TusCapabilities {
    /// `Tus-Version` 头（服务端支持的最高版本）
    pub version: String,
    /// `Tus-Extension` 头逗号拆分（如 `termination`）
    pub extensions: Vec<String>,
    /// `Tus-Max-Size` 头（单文件大小上限；未宣告为 `None`）
    pub max_size: Option<u64>,
}

/// Upload-Metadata 键值对：值自动 base64 编码（tus 元数据线格式
/// `key base64值`，逗号分隔多对）
#[derive(Debug, Clone)]
pub struct TusMetadata {
    pub key: String,
    /// 无值元数据为 `None`（线格式仅含键）
    pub value: Option<Vec<u8>>,
}

impl TusMetadata {
    /// 无值元数据项
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: None,
        }
    }

    /// 带值元数据项（值自动 base64 编码）
    pub fn with_value(key: impl Into<String>, value: impl AsRef<[u8]>) -> Self {
        Self {
            key: key.into(),
            value: Some(value.as_ref().to_vec()),
        }
    }

    /// 线格式编码：`key` 或 `key base64值`
    fn encode_header_value(&self) -> String {
        match &self.value {
            Some(v) => format!(
                "{} {}",
                self.key,
                base64::engine::general_purpose::STANDARD.encode(v)
            ),
            None => self.key.clone(),
        }
    }
}

/// tus 上传客户端：持有 [`Session`] 复用同 host 连接，全部方法携带
/// `Tus-Resumable: 1.0.0` 头
pub struct TusClient {
    base_url: String,
    session: Session,
}

impl TusClient {
    /// 新建客户端：`base_url` 为 tus 服务挂载点（如 `http://host:port/files`）
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            session: Session::new(),
        }
    }

    /// 配置客户端 TLS（自定义根 CA / mTLS / 跳过校验）
    #[cfg(feature = "tls")]
    pub fn with_tls_config(mut self, config: crate::client::ClientTlsConfig) -> Self {
        self.session.set_tls_config(config);
        self
    }

    /// 配置请求级超时（整请求：写出 + 响应全程）
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.session.set_request_timeout(timeout);
        self
    }

    /// tus 服务挂载点 URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// OPTIONS 能力发现：版本 / 扩展 / 大小上限
    pub async fn capabilities(&mut self) -> anyhow::Result<TusCapabilities> {
        let res = self
            .session
            .options(&self.base_url, vec![tus_resumable_header()])
            .await?;
        ensure_status(&res, &[200, 204])?;
        let version = res
            .get_header("Tus-Version")
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| TUS_VERSION.to_string());
        let extensions = res
            .get_header("Tus-Extension")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let max_size = res
            .get_header("Tus-Max-Size")
            .and_then(|v| v.trim().parse::<u64>().ok());
        Ok(TusCapabilities {
            version,
            extensions,
            max_size,
        })
    }

    /// POST 创建上传单元：`length` 为声明总长，`metadata` 为元数据键值对
    /// （值自动 base64）。返回上传 Location（绝对 URL，创建/续传/删除均以
    /// 它为目标）。
    pub async fn create(
        &mut self,
        length: u64,
        metadata: &[TusMetadata],
    ) -> anyhow::Result<String> {
        self.create_internal(Some(length), metadata).await
    }

    /// defer-length 创建：长度后补声明（PATCH 首包可带 Upload-Length）
    pub async fn create_deferred(&mut self, metadata: &[TusMetadata]) -> anyhow::Result<String> {
        self.create_internal(None, metadata).await
    }

    async fn create_internal(
        &mut self,
        length: Option<u64>,
        metadata: &[TusMetadata],
    ) -> anyhow::Result<String> {
        let mut headers = vec![tus_resumable_header()];
        match length {
            Some(n) => headers.push(Headers::Custom((
                "Upload-Length".to_string(),
                n.to_string(),
            ))),
            None => headers.push(Headers::Custom((
                "Upload-Defer-Length".to_string(),
                "1".to_string(),
            ))),
        }
        if !metadata.is_empty() {
            let value = metadata
                .iter()
                .map(TusMetadata::encode_header_value)
                .collect::<Vec<_>>()
                .join(",");
            headers.push(Headers::Custom(("Upload-Metadata".to_string(), value)));
        }
        let res = self.session.post(&self.base_url, Vec::new(), headers).await?;
        ensure_status(&res, &[201])?;
        let location = res
            .get_header("Location")
            .map(|v| v.trim().to_string())
            .ok_or_else(|| anyhow::anyhow!("tus create response missing Location header"))?;
        resolve_url(&self.base_url, &location)
    }

    /// HEAD 查询上传进度：`(已传字节数, 声明总长)`（defer-length 未声明时
    /// 长度为 `None`）。断点恢复的权威依据。
    pub async fn offset(&mut self, location: &str) -> anyhow::Result<(u64, Option<u64>)> {
        let res = self
            .session
            .head(location, vec![tus_resumable_header()])
            .await?;
        ensure_status(&res, &[200])?;
        let offset = res
            .get_header("Upload-Offset")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| anyhow::anyhow!("tus HEAD response missing Upload-Offset header"))?;
        let length = res
            .get_header("Upload-Length")
            .and_then(|v| v.trim().parse::<u64>().ok());
        Ok((offset, length))
    }

    /// PATCH 追加单块：在 `offset` 处写入 `data`，返回服务器确认的新
    /// offset（与请求不一致即服务端状态漂移，调用方可 HEAD 复核）
    pub async fn upload_chunk(
        &mut self,
        location: &str,
        offset: u64,
        data: &[u8],
    ) -> anyhow::Result<u64> {
        let headers = vec![
            tus_resumable_header(),
            Headers::Content_Type(OFFSET_OCTET_STREAM.to_string()),
            Headers::Custom(("Upload-Offset".to_string(), offset.to_string())),
        ];
        // Session::patch 不带 body 参数：PATCH 请求手工装配（body 为 tus
        // 数据块，Content-Length 请求体形态）
        let mut req = self
            .session
            .new_request(HttpMethod::PATCH, location)
            .await?;
        for header in headers {
            req.apply_header(header);
        }
        req.body = data.to_vec().into();
        let res = self.session.do_request(req).await?;
        ensure_status(&res, &[204])?;
        res.get_header("Upload-Offset")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| anyhow::anyhow!("tus PATCH response missing Upload-Offset header"))
    }

    /// 分块上传 + 断点续传：先 HEAD 取服务器权威 offset（应用重启/换连接
    /// 场景的恢复点），从该处按 `chunk_size` 逐块 PATCH；PATCH 失败（含
    /// offset 冲突 409）自动 HEAD 重同步后续传，重同步超
    /// [`MAX_OFFSET_RESYNC`] 次即整单报错。返回最终 offset。
    pub async fn upload(
        &mut self,
        location: &str,
        data: &[u8],
        chunk_size: usize,
    ) -> anyhow::Result<u64> {
        let chunk_size = chunk_size.max(1);
        let mut failures = 0u32;
        let mut offset = self.offset(location).await?.0;
        if offset > data.len() as u64 {
            anyhow::bail!(
                "tus server offset {offset} beyond payload length {}",
                data.len()
            );
        }
        while offset < data.len() as u64 {
            let end = (offset as usize + chunk_size).min(data.len());
            match self
                .upload_chunk(location, offset, &data[offset as usize..end])
                .await
            {
                Ok(new_offset) => {
                    if new_offset <= offset {
                        anyhow::bail!("tus server offset did not advance: {offset} -> {new_offset}");
                    }
                    offset = new_offset;
                    failures = 0;
                }
                Err(err) => {
                    failures += 1;
                    if failures > MAX_OFFSET_RESYNC {
                        return Err(anyhow::anyhow!(
                            "tus upload failed after {failures} resync attempts: {err}"
                        ));
                    }
                    // 断点恢复：重查服务器权威 offset 后续传
                    offset = self.offset(location).await?.0;
                }
            }
        }
        Ok(offset)
    }

    /// DELETE 终止并删除上传单元（termination 扩展）
    pub async fn delete(&mut self, location: &str) -> anyhow::Result<()> {
        let res = self
            .session
            .delete(location, vec![tus_resumable_header()])
            .await?;
        ensure_status(&res, &[204])?;
        Ok(())
    }
}
