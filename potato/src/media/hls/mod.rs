//! HLS 服务端：切片器 + playlist 生成 + LL-HLS + HTTP 端点。
//!
//! 挂载形态（`HlsEndpointHandler`，与 `use_http_flv` 同款管线注册）：
//! - `GET {mount}/{app}/{stream}.m3u8` —— 媒体播放列表（支持 LL-HLS 阻塞
//!   reload 查询 `_HLS_msn` / `_HLS_part`）；
//! - `GET {mount}/{app}/{stream}/init.mp4` —— fMP4 init 段（ftyp + moov）；
//! - `GET {mount}/{app}/{stream}/seg{N}.m4s` —— fMP4 媒体段；
//! - `GET {mount}/{app}/{stream}/part{N}.{M}.m4s` —— LL-HLS part（仅在
//!   其段未闭合期间可取）；
//! - 不匹配的路径返回 None 回落管线；鉴权走 hub 的 play_auth 钩子
//!   （AuthReject 403/410 语义透出）；所有响应带
//!   `Access-Control-Allow-Origin: *`；m3u8 的 Content-Type 为
//!   `application/vnd.apple.mpegurl`，段为 `video/iso.segment`。
//!
//! 同 path 并发请求复用同一 [`HlsStream`]（`Mutex<HashMap>`，流断懒清
//! 理：已在 ENDLIST 的流在下一次同 path 请求到达时移除重建）。

pub mod llhls;
pub mod playlist;
pub mod segmenter;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::media::auth::{AuthReject, MediaProtocol, MediaRequest};
use crate::media::fmp4::build_init;
use crate::media::hub::{MediaHub, Subscriber};
use crate::media::track::TrackTable;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};

pub use playlist::PlaylistType;

/// 订阅侧轨道表就绪等待（FLV 端点同口径）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 阻塞 reload 等待上限系数：3×TARGETDURATION（秒）
const BLOCK_RELOAD_TD_FACTOR: u64 = 3;

/// 挂载 path 归一化：补前导 '/'、去尾 '/'、空归 "/"
fn normalize_mount(mount: &str) -> String {
    let trimmed = mount.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// 挂载前缀剥离：返回挂载内相对路径（不含前导 '/'）。mount "/" 特例
/// （吃掉路径首个 '/'）；"/livex" 这类前缀相似路径不误吞。
fn strip_mount<'a>(mount: &str, path: &'a str) -> Option<&'a str> {
    if mount == "/" {
        return path.strip_prefix('/');
    }
    let rest = path.strip_prefix(mount)?;
    rest.strip_prefix('/')
}

/// HLS 配置
#[derive(Clone, Debug)]
pub struct HlsConfig {
    /// 切段目标时长（秒；默认 6）
    pub fragment_secs: f64,
    /// 滑动窗口时长（秒；默认 60，0 = 不淘汰）
    pub window_secs: f64,
    /// LL-HLS 开关（默认关）
    pub llhls: bool,
    /// LL-HLS PART-TARGET（秒；默认 1.0）
    pub part_target_secs: f64,
    /// AES-128 key URI（EXT-X-KEY 挂钩位；playlist 逐段原样输出该 URI）
    pub key_uri: Option<String>,
    /// EXT-X-PLAYLIST-TYPE（None = 不输出该标签）
    pub playlist_type: Option<PlaylistType>,
}

impl Default for HlsConfig {
    fn default() -> Self {
        Self {
            fragment_secs: 6.0,
            window_secs: 60.0,
            llhls: false,
            part_target_secs: 1.0,
            key_uri: None,
            playlist_type: None,
        }
    }
}

/// playlist 请求错误形态
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistError {
    /// 阻塞 reload 超时（3×TARGETDURATION）→ 503 Slow
    Slow,
    /// `_HLS_msn` 超过最新段号 +2 → 400 OutOfRange
    OutOfRange,
}

/// 一条 HLS 流的共享读侧（init 缓存 + 切片器状态 + 状态版本 watch）。
/// 同 path 并发请求共享同一实例。
pub struct HlsStream {
    /// fMP4 init 段（ftyp + moov，attach 时一次构造缓存）
    init: Vec<u8>,
    /// 切片器状态（pump 任务写、HTTP 读，互斥）
    segmenter: Arc<Mutex<segmenter::Segmenter>>,
    /// 状态版本号（每次 feed/finish 后 bump，阻塞 reload 挂点）
    version_rx: watch::Receiver<u64>,
}

impl HlsStream {
    /// 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的表操作）
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, segmenter::Segmenter> {
        self.segmenter.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// fMP4 init 段字节
    pub fn init(&self) -> Vec<u8> {
        self.init.clone()
    }

    /// 段本体（`seg{N}.m4s`）；未闭合 / 已淘汰返回 None
    pub fn segment(&self, number: u64) -> Option<Vec<u8>> {
        self.lock().segment_bytes(number)
    }

    /// part 本体（`part{N}.{M}.m4s`）；仅段未闭合期间可取
    pub fn part(&self, number: u64, index: u64) -> Option<Vec<u8>> {
        self.lock().part_bytes(number, index)
    }

    /// 是否已终结（发布者下线 / finish）
    pub fn is_ended(&self) -> bool {
        self.lock().window_snapshot().ended
    }

    /// 取 playlist 文本。
    ///
    /// `msn = None`：直接渲染当前列表。`Some(msn)`：LL-HLS 阻塞 reload
    /// ——目标 part 可见（或后继段已存在）前挂起，最多等 3×TARGETDURATION
    /// （超时回 [`PlaylistError::Slow`]）；`msn` 超过最新段号 +2 回
    /// [`PlaylistError::OutOfRange`]；已 ENDLIST 的流不阻塞直接回当前。
    pub async fn playlist(
        &self,
        msn: Option<u64>,
        part: Option<u64>,
    ) -> Result<String, PlaylistError> {
        let Some(msn) = msn else {
            return Ok(playlist::render(&self.lock().playlist_snapshot()));
        };
        // 等待上限 = 3×TD（秒），TD 为 0 时兜底 1s
        let timeout = {
            let seg = self.lock();
            (BLOCK_RELOAD_TD_FACTOR * seg.target_duration()).max(1)
        };
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let mut rx = self.version_rx.clone();
        loop {
            {
                let seg = self.lock();
                match llhls::evaluate_reload(&seg.window_snapshot(), msn, part) {
                    llhls::ReloadStatus::Satisfied => {
                        return Ok(playlist::render(&seg.playlist_snapshot()))
                    }
                    llhls::ReloadStatus::OutOfRange => return Err(PlaylistError::OutOfRange),
                    llhls::ReloadStatus::Waiting => {
                        // 已 ENDLIST 的流不会有新段：直接回当前列表
                        if seg.window_snapshot().ended {
                            return Ok(playlist::render(&seg.playlist_snapshot()));
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PlaylistError::Slow);
            }
            match tokio::time::timeout(deadline - now, rx.changed()).await {
                Ok(Ok(())) => continue,
                // 超时 / watch 关闭（pump 已退出）→ Slow
                _ => return Err(PlaylistError::Slow),
            }
        }
    }
}

/// 订阅 + 切片泵的装配入口：`hub.subscribe(play(path, Hls))` → 等轨道 →
/// 记基线（codec/config）→ `build_init` 缓存 → 起 pump 任务（recv →
/// segmenter.feed → bump 版本）。
pub struct HlsSegmenter;

impl HlsSegmenter {
    /// attach 一条流：鉴权（hub play_auth）+ 订阅 + init 构造 + 泵任务。
    /// 失败形态：AuthReject 透传；轨道 5s 未就绪 / init 构造失败 → 403
    /// 语义 AuthReject。
    pub async fn attach(
        hub: &MediaHub,
        path: &str,
        params: HashMap<String, String>,
        remote_addr: Option<SocketAddr>,
        config: HlsConfig,
    ) -> Result<Arc<HlsStream>, AuthReject> {
        let mut mreq = MediaRequest::play(path, MediaProtocol::Hls);
        mreq.url_params = params;
        mreq.remote_addr = remote_addr;
        let mut sub = hub.subscribe(&mreq).await?;
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            return Err(AuthReject::forbidden("no tracks"));
        }
        let tracks = sub.tracks();
        let init = build_init(&tracks)
            .map_err(|e| AuthReject::forbidden(format!("fmp4 init failed: {e}")))?;
        let segmenter = Arc::new(Mutex::new(segmenter::Segmenter::new(&config, &tracks)));
        let (version_tx, version_rx) = watch::channel(0u64);
        tokio::spawn(pump_stream(sub, Arc::clone(&segmenter), version_tx));
        Ok(Arc::new(HlsStream {
            init,
            segmenter,
            version_rx,
        }))
    }
}

/// 出流泵：订阅通道循环收包 → 切片器；通道关闭（发布者结束 / 被踢 /
/// 断连窗口过期）→ 冲刷终段 + ENDLIST。
async fn pump_stream(
    mut sub: Subscriber,
    segmenter: Arc<Mutex<segmenter::Segmenter>>,
    version_tx: watch::Sender<u64>,
) {
    loop {
        let Some(packet) = sub.recv().await else {
            break;
        };
        // 每包刷新轨道快照：捕捉 codec/config 变化（不连续口径）
        let tracks = sub.tracks();
        {
            let mut seg = segmenter.lock().unwrap_or_else(|p| p.into_inner());
            seg.feed(&tracks, &packet);
        }
        version_tx.send_modify(|v| *v = v.wrapping_add(1));
    }
    {
        let mut seg = segmenter.lock().unwrap_or_else(|p| p.into_inner());
        seg.finish();
    }
    version_tx.send_modify(|v| *v = v.wrapping_add(1));
}

/// HLS HTTP 端点处理器：`HlsEndpointHandler::new(hub, mount, config)`
/// + `handle_request`，照 `use_http_flv` 模式经 `use_custom_async` 挂载。
pub struct HlsEndpointHandler {
    hub: MediaHub,
    mount: String,
    config: HlsConfig,
    /// path → 流（同 path 并发复用；流断懒清理）
    streams: Mutex<HashMap<String, Arc<HlsStream>>>,
}

impl HlsEndpointHandler {
    /// 构造（mount 归一化同 [`normalize_mount`]）
    pub fn new(hub: MediaHub, mount: impl Into<String>, config: HlsConfig) -> Arc<Self> {
        Arc::new(Self {
            hub,
            mount: normalize_mount(&mount.into()),
            config,
            streams: Mutex::new(HashMap::new()),
        })
    }

    /// 锁毒化时取回内部数据继续工作
    fn lock_streams(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<HlsStream>>> {
        self.streams.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 取（或建）指定 path 的流：已终结的旧流懒清理后重建。并发 attach
    /// 可能建出双订阅（后者 insert 覆盖前者），两者订阅同一 hub 流，无
    /// 正确性问题。
    async fn get_or_create(
        &self,
        path: &str,
        params: HashMap<String, String>,
        remote_addr: Option<SocketAddr>,
    ) -> Result<Arc<HlsStream>, AuthReject> {
        // 先取快照再判：if let 悬挂的 guard 临时值会活到块尾（Rust 2021
        // 语义），块内再 lock_streams 对同一非重入 Mutex 二次加锁即自死锁
        let existing = self.lock_streams().get(path).cloned();
        if let Some(existing) = existing {
            if !existing.is_ended() {
                return Ok(existing);
            }
            // ENDLIST 流：重建（新会话同 path 复播）。hub 侧流已清（发布者
            // 下线且无断连窗口）时重建必败——回退旧流终态列表（客户端能
            // 看到收尾 ENDLIST，而不是转瞬 403/404）
            match HlsSegmenter::attach(&self.hub, path, params, remote_addr, self.config.clone())
                .await
            {
                Ok(stream) => {
                    self.lock_streams().insert(path.to_string(), Arc::clone(&stream));
                    Ok(stream)
                }
                Err(_) if !self.hub.path_exists(path) => Ok(existing),
                Err(e) => Err(e),
            }
        } else {
            let stream =
                HlsSegmenter::attach(&self.hub, path, params, remote_addr, self.config.clone())
                    .await?;
            self.lock_streams().insert(path.to_string(), Arc::clone(&stream));
            Ok(stream)
        }
    }

    /// 管线挂载入口：非 GET / 路径不匹配挂载前缀 / 非 HLS 资源形态 →
    /// `None` 回落管线；其余完整处理（响应带 CORS 通配头）。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.method != HttpMethod::GET {
            return None;
        }
        let rel = strip_mount(self.mount.as_str(), req.url_path.as_str())?;
        let remote_addr = req.client_addr;
        let params: HashMap<String, String> = req
            .url_query
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();

        let action = parse_route(rel)?;
        match action {
            Route::Playlist(path) => {
                // LL-HLS 阻塞 reload 查询
                let msn = query_u64(&params, "_HLS_msn");
                let part = query_u64(&params, "_HLS_part");
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                match stream.playlist(msn, part).await {
                    Ok(text) => Some(text_response(text)),
                    Err(PlaylistError::Slow) => Some(
                        HttpResponse::text("slow down: blocking reload timeout").with_status(503),
                    ),
                    Err(PlaylistError::OutOfRange) => {
                        Some(HttpResponse::text("_HLS_msn out of range").with_status(400))
                    }
                }
            }
            Route::Init(path) => {
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                Some(bytes_response(stream.init(), "video/mp4"))
            }
            Route::Segment(path, number) => {
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                match stream.segment(number) {
                    Some(bytes) => Some(bytes_response(bytes, "video/iso.segment")),
                    None => Some(HttpResponse::text("segment not found").with_status(404)),
                }
            }
            Route::Part(path, number, index) => {
                // LL-HLS 未开启：part 资源不存在（先判再建流，不做无谓订阅）
                if !self.config.llhls {
                    return Some(HttpResponse::text("llhls disabled").with_status(404));
                }
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                match stream.part(number, index) {
                    Some(bytes) => Some(bytes_response(bytes, "video/iso.segment")),
                    None => {
                        // 段闭合即释放 part：按不可取口径回 404
                        Some(HttpResponse::text("part not available").with_status(404))
                    }
                }
            }
        }
    }
}

/// 请求路由（挂载内相对路径解析结果）
enum Route {
    /// `{app}/{stream}.m3u8`
    Playlist(String),
    /// `{app}/{stream}/init.mp4`
    Init(String),
    /// `{app}/{stream}/seg{N}.m4s`
    Segment(String, u64),
    /// `{app}/{stream}/part{N}.{M}.m4s`（LL-HLS）
    Part(String, u64, u64),
}

/// 相对路径 → 路由（不符合 HLS 资源形态返回 None 回落管线）
fn parse_route(rel: &str) -> Option<Route> {
    if let Some(path) = rel.strip_suffix(".m3u8") {
        return valid_stream_path(path).map(Route::Playlist);
    }
    if let Some(path) = rel.strip_suffix("/init.mp4") {
        return valid_stream_path(path).map(Route::Init);
    }
    if let Some(path) = rel.strip_suffix(".m4s") {
        let (stream_path, file) = path.rsplit_once('/')?;
        valid_stream_path(stream_path)?;
        if let Some(number) = file.strip_prefix("seg") {
            return number
                .parse::<u64>()
                .ok()
                .map(|n| Route::Segment(stream_path.to_string(), n));
        }
        if let Some(rest) = file.strip_prefix("part") {
            let (number, index) = rest.split_once('.')?;
            let number = number.parse::<u64>().ok()?;
            let index = index.parse::<u64>().ok()?;
            return Some(Route::Part(stream_path.to_string(), number, index));
        }
        return None;
    }
    None
}

/// 流路径合法性（"app/stream" 形态）
fn valid_stream_path(path: &str) -> Option<String> {
    match TrackTable::split_stream_path(path) {
        Ok(_) => Some(path.to_string()),
        Err(_) => None,
    }
}

/// 从 query 参数解析 u64
fn query_u64(params: &HashMap<String, String>, key: &str) -> Option<u64> {
    params.get(key).and_then(|v| v.parse::<u64>().ok())
}

/// AuthReject → 按钩子给定的 HTTP 语义状态码（403 无效 / 410 过期）回响应
fn auth_reject_response(reject: AuthReject) -> HttpResponse {
    HttpResponse::text(reject.reason).with_status(reject.status)
}

/// m3u8 响应（Content-Type + CORS 通配）
fn text_response(text: String) -> HttpResponse {
    let mut res = HttpResponse::text(text);
    res.add_header("Content-Type".into(), "application/vnd.apple.mpegurl".into());
    res.add_header("Access-Control-Allow-Origin".into(), "*".into());
    res
}

/// 段 / init 响应（Content-Type + CORS 通配）
fn bytes_response(bytes: Vec<u8>, content_type: &str) -> HttpResponse {
    let mut res = HttpResponse::empty();
    res.body = HttpResponseBody::Data(bytes);
    res.add_header("Content-Type".into(), content_type.to_owned().into());
    res.add_header("Access-Control-Allow-Origin".into(), "*".into());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_parsing() {
        // playlist
        match parse_route("app1/s1.m3u8") {
            Some(Route::Playlist(p)) => assert_eq!(p, "app1/s1"),
            _ => panic!("playlist route"),
        }
        // 多段 stream 名
        match parse_route("app1/b/c.m3u8") {
            Some(Route::Playlist(p)) => assert_eq!(p, "app1/b/c"),
            _ => panic!("playlist route"),
        }
        // init
        match parse_route("app1/s1/init.mp4") {
            Some(Route::Init(p)) => assert_eq!(p, "app1/s1"),
            _ => panic!("init route"),
        }
        // seg
        match parse_route("app1/s1/seg12.m4s") {
            Some(Route::Segment(p, n)) => {
                assert_eq!(p, "app1/s1");
                assert_eq!(n, 12);
            }
            _ => panic!("seg route"),
        }
        // part
        match parse_route("app1/s1/part3.2.m4s") {
            Some(Route::Part(p, n, m)) => {
                assert_eq!(p, "app1/s1");
                assert_eq!(n, 3);
                assert_eq!(m, 2);
            }
            _ => panic!("part route"),
        }
        // 非 HLS 形态回落
        assert!(parse_route("app1/s1.flv").is_none());
        assert!(parse_route("app1/s1").is_none());
        assert!(parse_route("app1/s1/other.m4s").is_none());
        assert!(parse_route("seg.m4s").is_none(), "无流路径的 .m4s 回落");
        assert!(parse_route("app1/init.mp4").is_none(), "无流路径的 init 回落");
        assert!(parse_route("/seg12.m4s").is_none());
        // 坏段号回落
        assert!(parse_route("app1/s1/segabc.m4s").is_none());
        assert!(parse_route("app1/s1/part1.x.m4s").is_none());
        // 坏流路径回落
        assert!(parse_route("nostream.m3u8").is_none());
    }

    #[test]
    fn mount_normalization_and_strip() {
        assert_eq!(normalize_mount("/live"), "/live");
        assert_eq!(normalize_mount("live/"), "/live");
        assert_eq!(normalize_mount(""), "/");
        assert_eq!(strip_mount("/live", "/live/app1/s1.m3u8"), Some("app1/s1.m3u8"));
        assert_eq!(strip_mount("/", "/app1/s1.m3u8"), Some("app1/s1.m3u8"));
        assert_eq!(strip_mount("/live", "/livex/s1.m3u8"), None);
        assert_eq!(strip_mount("/live", "/live"), None);
    }

    #[test]
    fn hls_config_defaults() {
        let cfg = HlsConfig::default();
        assert_eq!(cfg.fragment_secs, 6.0);
        assert_eq!(cfg.window_secs, 60.0);
        assert!(!cfg.llhls);
        assert_eq!(cfg.part_target_secs, 1.0);
        assert!(cfg.key_uri.is_none());
        assert!(cfg.playlist_type.is_none());
    }
}
