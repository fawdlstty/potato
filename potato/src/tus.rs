//! tus 断点续传上传协议模块（feature = "tus"）。
//!
//! tus 1.0.0 核心协议 + termination 扩展：OPTIONS 能力发现、POST 创建
//! （Upload-Length / Upload-Defer-Length / Upload-Metadata）、PATCH 追加
//! （Content-Type `application/offset+octet-stream` + Upload-Offset 对齐
//! 校验）、HEAD 查询进度、DELETE 删除。每个响应都带 `Tus-Resumable: 1.0.0`
//! 头；`Tus-Resumable` 版本不匹配 → 412，缺失宽容放行。
//!
//! 存储经 [`TusStorage`] trait 抽象（RPITIT 异步接口，无需 dyn），内置
//! [`LocalFsStorage`] 本地文件系统实现（std::fs 同步 IO：面向小文件场景，
//! 一次请求一段、落盘耗时可忽略，避免引入异步文件 IO 复杂度）。
//!
//! defer-length 补声明记录在服务端内存表（`TusServer.deferred_lengths`），
//! 不落存储层——trait 保持任务口径的五方法签名，重启后未完成的 defer
//! 上传长度声明丢失属可接受代价。
//!
//! 挂载经 `ctx.use_tus(path, server)` 接入管线（`path` 覆盖构造时的默认
//! 挂载路径）：`handle_request` 路径不匹配挂载前缀返回 `None`，匹配则
//! 完整处理并返回 `Some(res)`。

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::fmt::Write as _;

use dashmap::DashMap;

use crate::utils::path::normalize_mount;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// 本模块支持的 tus 协议版本。
pub const TUS_VERSION: &str = "1.0.0";

/// tus 存储后端抽象：id 为上传单元主键，`length` 为声明的总长
/// （defer-length 场景为 `None`）。
pub trait TusStorage: Send + Sync + 'static {
    /// 创建上传单元（初始 offset = 0）。
    fn create(
        &self,
        id: &str,
        length: Option<u64>,
        metadata: Option<String>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
    /// 在 `offset` 处追加数据，返回新 offset。
    fn append(&self, id: &str, offset: u64, data: &[u8])
        -> impl std::future::Future<Output = anyhow::Result<u64>> + Send;
    /// 查询上传状态：(已传字节数, 声明总长)；id 不存在返回 `None`。
    fn status(&self, id: &str)
        -> impl std::future::Future<Output = anyhow::Result<Option<(u64, Option<u64>)>>> + Send;
    /// 读取全部已上传数据；id 不存在返回 `None`。
    fn read_all(&self, id: &str)
        -> impl std::future::Future<Output = anyhow::Result<Option<Vec<u8>>>> + Send;
    /// 删除上传单元。
    fn remove(&self, id: &str) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
}

/// id 合法性：仅 `[A-Za-z0-9_-]`，防路径穿越。
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 本地文件系统存储：`<root>/<id>` 为数据文件，`<root>/<id>.meta` 为
/// 三行文本元数据（offset / 声明总长（空行为未声明）/ Upload-Metadata 原文）。
pub struct LocalFsStorage {
    root: PathBuf,
}

/// meta 文件内容三元组：(offset, 声明总长, Upload-Metadata 原文)。
type StoredMeta = (u64, Option<u64>, Option<String>);

impl LocalFsStorage {
    /// 以 `root` 为根目录创建存储（目录在首次写入时按需创建）。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn data_path(&self, id: &str) -> anyhow::Result<PathBuf> {
        if !valid_id(id) {
            anyhow::bail!("invalid upload id: {id:?}");
        }
        Ok(self.root.join(id))
    }

    fn meta_path(&self, id: &str) -> anyhow::Result<PathBuf> {
        Ok(self.data_path(id)?.with_file_name(format!("{id}.meta")))
    }

    /// 读元数据：(offset, 声明总长, metadata 原文)；文件缺失返回 `None`。
    fn read_meta(&self, id: &str) -> anyhow::Result<Option<StoredMeta>> {
        let path = self.meta_path(id)?;
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(path)?;
        let mut lines = text.lines();
        let offset = lines.next().and_then(|l| l.parse::<u64>().ok()).unwrap_or(0);
        let length = lines.next().and_then(|l| l.parse::<u64>().ok());
        let metadata = lines.next().filter(|l| !l.is_empty()).map(String::from);
        Ok(Some((offset, length, metadata)))
    }

    /// 原子化重写元数据（保留未变的 length / metadata 字段）。
    fn write_meta(
        &self,
        id: &str,
        offset: u64,
        length: Option<u64>,
        metadata: Option<&str>,
    ) -> anyhow::Result<()> {
        let meta_text = format!(
            "{offset}\n{}\n{}\n",
            length.map(|l| l.to_string()).unwrap_or_default(),
            metadata.unwrap_or_default()
        );
        std::fs::write(self.meta_path(id)?, meta_text)?;
        Ok(())
    }
}

impl TusStorage for LocalFsStorage {
    async fn create(&self, id: &str, length: Option<u64>, metadata: Option<String>) -> anyhow::Result<()> {
        // id 校验在 data_path/meta_path 内统一做（防路径穿越）
        let data = self.data_path(id)?;
        std::fs::create_dir_all(&self.root)?;
        std::fs::write(&data, b"")?;
        self.write_meta(id, 0, length, metadata.as_deref())?;
        Ok(())
    }

    async fn append(&self, id: &str, offset: u64, data: &[u8]) -> anyhow::Result<u64> {
        let (current, length, metadata) = self
            .read_meta(id)?
            .ok_or_else(|| anyhow::anyhow!("upload not found: {id}"))?;
        if current != offset {
            anyhow::bail!("offset mismatch: expected {current}, got {offset}");
        }
        if let Some(len) = length {
            if offset.saturating_add(data.len() as u64) > len {
                anyhow::bail!("declared upload length exceeded");
            }
        }
        // 同步 IO 说明见模块注释（小文件场景足够）
        let mut file = std::fs::OpenOptions::new().append(true).open(self.data_path(id)?)?;
        std::io::Write::write_all(&mut file, data)?;
        std::io::Write::flush(&mut file)?;
        let new_offset = offset + data.len() as u64;
        self.write_meta(id, new_offset, length, metadata.as_deref())?;
        Ok(new_offset)
    }

    async fn status(&self, id: &str) -> anyhow::Result<Option<(u64, Option<u64>)>> {
        Ok(self.read_meta(id)?.map(|(offset, length, _)| (offset, length)))
    }

    async fn read_all(&self, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let path = self.data_path(id)?;
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read(path)?))
    }

    async fn remove(&self, id: &str) -> anyhow::Result<()> {
        let data = self.data_path(id)?;
        if !data.exists() {
            anyhow::bail!("upload not found: {id}");
        }
        std::fs::remove_file(data)?;
        if let Ok(meta) = self.meta_path(id) {
            let _ = std::fs::remove_file(meta);
        }
        Ok(())
    }
}

/// 默认 id 生成器：32 位随机 hex。
fn default_id_generator() -> String {
    let bytes: [u8; 16] = rand::random();
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Upload-Metadata 基本格式校验：逗号分隔 `键 Base64值` 对，键仅
/// `[A-Za-z0-9_.-]`，值若存在须为 base64 字母表字符（不要求可解码）。
fn validate_metadata(value: &str) -> Result<(), String> {
    for pair in value.split(',') {
        let pair = pair.trim();
        let mut tokens = pair.split_ascii_whitespace();
        let Some(key) = tokens.next() else {
            return Err("empty Upload-Metadata pair".to_string());
        };
        if !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        {
            return Err(format!("invalid Upload-Metadata key: {key}"));
        }
        if let Some(val) = tokens.next() {
            if !val
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
            {
                return Err(format!("invalid Upload-Metadata value: {val}"));
            }
        }
    }
    Ok(())
}

/// 给响应补 `Tus-Resumable: 1.0.0` 头（协议要求每个响应都带）。
fn tus_res(mut res: HttpResponse) -> HttpResponse {
    res.add_header("Tus-Resumable".into(), TUS_VERSION.into());
    res
}

/// tus 上传服务：挂载到管线，处理 core + termination 协议请求。
pub struct TusServer<S: TusStorage> {
    /// 挂载路径（RwLock 内部可变：挂载处 `use_tus(path, ..)` 可覆盖构造
    /// 默认值，Location 头与路径匹配都读该值）
    mount_path: RwLock<String>,
    storage: S,
    max_size: Option<u64>,
    id_generator: Arc<dyn Fn() -> String + Send + Sync + 'static>,
    /// defer-length 上传经 PATCH 首包 `Upload-Length` 补声明的记录
    /// （存储层 trait 不含改长接口，服务端内存记账）
    deferred_lengths: DashMap<String, u64>,
}

impl<S: TusStorage> TusServer<S> {
    /// 创建服务：`mount_path` 为挂载路径（如 `/files`），Location 由
    /// `{mount}/{id}` 构成。默认无大小上限、随机 hex id。
    pub fn new(mount_path: impl Into<String>, storage: S) -> Self {
        Self {
            mount_path: RwLock::new(normalize_mount(&mount_path.into())),
            storage,
            max_size: None,
            id_generator: Arc::new(default_id_generator),
            deferred_lengths: DashMap::new(),
        }
    }

    /// 覆盖挂载路径（挂载处 `ctx.use_tus(path, server)` 注册时调用，
    /// 后写覆盖先写）：路径匹配与 POST 响应的 `Location` 头一并生效。
    /// 路径自动归一化（补前导 '/'、去多余尾随 '/'）。
    pub fn set_mount_path(&self, path: impl Into<String>) {
        *self.mount_path.write().unwrap_or_else(|p| p.into_inner()) =
            normalize_mount(&path.into());
    }

    /// 读当前挂载路径（锁毒化时取回内部数据继续工作）。
    fn mount(&self) -> String {
        self.mount_path
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 设置单文件大小上限（POST 超限 413），默认无上限。
    pub fn with_max_size(&mut self, max: u64) -> &mut Self {
        self.max_size = Some(max);
        self
    }

    /// 自定义 id 生成器，默认随机 hex。
    pub fn with_id_generator<F>(&mut self, f: F) -> &mut Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.id_generator = Arc::new(f);
        self
    }

    /// 存储后端引用：上传完成后用户取文件用。
    pub fn storage(&self) -> &S {
        &self.storage
    }

    /// 管线挂载入口：路径不匹配挂载前缀 → `None`；匹配 → 完整处理。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let path = req.url_path.as_str();
        let mount = self.mount();

        // 拆挂载点本体与资源 id：本体 = 恰好挂载路径（可带尾 '/'）；
        // 资源 = 挂载路径 + '/' + 单段 id（无 '/' 段内嵌）；其余不匹配。
        let is_mount;
        let id: Option<String>;
        if mount == "/" {
            let rest = path.strip_prefix('/').unwrap_or(path);
            if rest.is_empty() {
                is_mount = true;
                id = None;
            } else if rest.contains('/') {
                return None;
            } else {
                is_mount = false;
                id = Some(rest.to_string());
            }
        } else {
            match path.strip_prefix(mount.as_str()) {
                None => return None,
                Some("") => {
                    is_mount = true;
                    id = None;
                }
                Some(rest) => {
                    let Some(id_part) = rest.strip_prefix('/') else {
                        // /filesabc 之类前缀相似路径不属于本挂载
                        return None;
                    };
                    if id_part.is_empty() {
                        is_mount = true;
                        id = None;
                    } else if id_part.contains('/') {
                        return None;
                    } else {
                        is_mount = false;
                        id = Some(id_part.to_string());
                    }
                }
            }
        }

        // 版本检查：带头且版本不符 → 412；缺失宽容放行（规范推荐）
        if let Some(v) = req.get_header("Tus-Resumable") {
            if v.trim() != TUS_VERSION {
                return Some(tus_res(
                    HttpResponse::text("unsupported tus version").with_status(412),
                ));
            }
        }

        let response = match (req.method, id.as_deref()) {
            (HttpMethod::OPTIONS, _) => self.handle_options(),
            (HttpMethod::POST, None) if is_mount => self.handle_create(req).await,
            (HttpMethod::HEAD, Some(id)) => self.handle_head(id).await,
            (HttpMethod::PATCH, Some(id)) => self.handle_patch(req, id).await,
            (HttpMethod::DELETE, Some(id)) => self.handle_delete(id).await,
            _ => tus_res(HttpResponse::text("method not allowed").with_status(405)),
        };
        Some(response)
    }

    fn handle_options(&self) -> HttpResponse {
        let mut res = HttpResponse::empty().with_status(204);
        res.add_header("Tus-Version".into(), TUS_VERSION.into());
        res.add_header("Tus-Extension".into(), "termination".into());
        if let Some(max) = self.max_size {
            res.add_header("Tus-Max-Size".into(), max.to_string().into());
        }
        tus_res(res)
    }

    async fn handle_create(&self, req: &HttpRequest) -> HttpResponse {
        let bad = |msg: &'static str| tus_res(HttpResponse::text(msg).with_status(400));
        let length_header = req.get_header("Upload-Length").map(str::trim);
        let defer_header = req.get_header("Upload-Defer-Length").map(str::trim);
        let length: Option<u64> = match (length_header, defer_header) {
            (Some(_), Some(_)) => {
                return bad("Upload-Length and Upload-Defer-Length are mutually exclusive");
            }
            (None, None) => return bad("missing Upload-Length"),
            (Some(h), None) => match h.parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => return bad("invalid Upload-Length"),
            },
            (None, Some("1")) => None,
            (None, Some(_)) => return bad("Upload-Defer-Length only supports 1"),
        };
        if let (Some(max), Some(n)) = (self.max_size, length) {
            if n > max {
                return tus_res(HttpResponse::text("upload too large").with_status(413));
            }
        }
        let metadata = req.get_header("Upload-Metadata").map(str::trim);
        if metadata.is_some_and(|meta| validate_metadata(meta).is_err()) {
            return bad("invalid Upload-Metadata");
        }
        let id = (self.id_generator)();
        if let Err(e) = self.storage.create(&id, length, metadata.map(String::from)).await {
            return tus_res(
                HttpResponse::text(format!("storage error: {e}")).with_status(500),
            );
        }
        let mut res = HttpResponse::empty().with_status(201);
        res.add_header(
            "Location".into(),
            format!("{}/{}", self.mount(), id).into(),
        );
        tus_res(res)
    }

    async fn handle_head(&self, id: &str) -> HttpResponse {
        let Ok(Some((offset, length))) = self.storage.status(id).await else {
            return tus_res(HttpResponse::text("upload not found").with_status(404));
        };
        let length = length.or_else(|| self.deferred_lengths.get(id).map(|e| *e));
        let mut res = HttpResponse::empty();
        res.add_header("Upload-Offset".into(), offset.to_string().into());
        if let Some(len) = length {
            res.add_header("Upload-Length".into(), len.to_string().into());
        }
        res.add_header("Cache-Control".into(), "no-store".into());
        tus_res(res)
    }

    async fn handle_patch(&self, req: &HttpRequest, id: &str) -> HttpResponse {
        // Content-Type 必须为 application/offset+octet-stream（忽略参数段）
        let content_type_ok = req
            .get_header("Content-Type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .is_some_and(|v| v.eq_ignore_ascii_case("application/offset+octet-stream"));
        if !content_type_ok {
            return tus_res(HttpResponse::text("unsupported media type").with_status(415));
        }
        let Some(offset_header) = req.get_header("Upload-Offset") else {
            return tus_res(HttpResponse::text("missing Upload-Offset").with_status(400));
        };
        let Ok(offset) = offset_header.trim().parse::<u64>() else {
            return tus_res(HttpResponse::text("invalid Upload-Offset").with_status(400));
        };
        let Ok(Some((current, length))) = self.storage.status(id).await else {
            return tus_res(HttpResponse::text("upload not found").with_status(404));
        };
        if offset != current {
            return tus_res(HttpResponse::text("offset conflict").with_status(409));
        }
        // defer-length：PATCH 首包可带 Upload-Length 补声明
        let mut effective_length = length;
        if effective_length.is_none() {
            if let Some(header) = req.get_header("Upload-Length") {
                match header.trim().parse::<u64>() {
                    Ok(n) => {
                        if let Some(max) = self.max_size {
                            if n > max {
                                return tus_res(
                                    HttpResponse::text("upload too large").with_status(413),
                                );
                            }
                        }
                        self.deferred_lengths.insert(id.to_string(), n);
                        effective_length = Some(n);
                    }
                    Err(_) => {
                        return tus_res(
                            HttpResponse::text("invalid Upload-Length").with_status(400),
                        );
                    }
                }
            }
        }
        if let Some(len) = effective_length {
            if offset.saturating_add(req.body.len() as u64) > len {
                return tus_res(
                    HttpResponse::text("exceeds declared upload length").with_status(400),
                );
            }
        }
        let body: &[u8] = &req.body[..];
        match self.storage.append(id, offset, body).await {
            Ok(new_offset) => {
                let mut res = HttpResponse::empty().with_status(204);
                res.add_header("Upload-Offset".into(), new_offset.to_string().into());
                tus_res(res)
            }
            Err(e) => {
                // append 内部有并发防御性二次校验
                let msg = e.to_string();
                let status = if msg.contains("offset mismatch") || msg.contains("not found") {
                    409
                } else {
                    500
                };
                tus_res(HttpResponse::text(msg).with_status(status))
            }
        }
    }

    async fn handle_delete(&self, id: &str) -> HttpResponse {
        match self.storage.remove(id).await {
            Ok(()) => tus_res(HttpResponse::empty().with_status(204)),
            Err(_) => tus_res(HttpResponse::text("upload not found").with_status(404)),
        }
    }
}
