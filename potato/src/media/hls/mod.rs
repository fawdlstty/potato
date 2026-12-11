//! HLS 服务端：切片器 + playlist 生成 + LL-HLS + HTTP 端点。
//!
//! 挂载形态两路：
//! - [`HlsEndpointHandler`]（`HlsEndpointHandler::new(mount, config)` +
//!   `handle_request`，编程式管线注册）；
//! - `#[potato::http_live(mount, Container, auth = .., ..)]` 声明式挂载
//!   （[`HttpLiveFlag`] inventory 登记 + [`HttpLiveEndpoint`] 三容器端点
//!   链：挂载级 auth → WS-FLV / HTTP-FLV / HLS 分流 → 每帧加工钩子 →
//!   容器切片器），`HttpServer::serve()` 自动装配，configure 零手挂。
//!
//! 路由（`HlsEndpointHandler`）：
//! - `GET {mount}/{app}/{stream}.m3u8` —— 媒体播放列表（支持 LL-HLS 阻塞
//!   reload 查询 `_HLS_msn` / `_HLS_part`）；
//! - `GET {mount}/{app}/{stream}/init.mp4` —— fMP4 init 段（ftyp + moov；
//!   TS 容器挂载下 404 文本，TS 无 init 段）；
//! - `GET {mount}/{app}/{stream}/seg{N}.m4s` —— fMP4 媒体段
//!   （`seg{N}.ts` —— TS 容器媒体段）；
//! - `GET {mount}/{app}/{stream}/part{N}.{M}.m4s` —— LL-HLS part（仅在
//!   其段未闭合期间可取；LL-HLS 仅 fMP4，TS 挂载 404）；
//! - 不匹配的路径返回 None 回落管线；鉴权走 hub 的 play_auth 钩子
//!   （AuthReject 403/410 语义透出）；所有响应带
//!   `Access-Control-Allow-Origin: *`；m3u8 的 Content-Type 为
//!   `application/vnd.apple.mpegurl`，段为 `video/iso.segment`（fMP4）/
//!   `video/mp2t`（TS）。
//!
//! TS 容器只直通 H264（Annex B）+ AAC（补 ADTS）；非直通兼容轨道
//! （VP8/Opus 等 WHIP 源）的流在 TS 挂载下不可播 → playlist 请求 404
//! 文本（H264/AAC 直通不转码）。
//!
//! 同 path 并发请求复用同一 [`HlsStream`]（`Mutex<HashMap>`，流断懒清
//! 理：已在 ENDLIST 的流在下一次同 path 请求到达时移除重建）。

pub mod llhls;
pub mod playlist;
pub mod segmenter;
pub mod ts;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::media::auth::{AuthReject, MediaProtocol, MediaRequest};
use crate::media::fmp4::build_init;
use crate::media::hub::Subscriber;
use crate::media::packet::{MediaPacket, TrackInfo, TrackKind};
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

/// HLS 段容器
///
/// 一个 `.m3u8` 只能列一种容器（TS 版列 `seg0.ts` 版本号 3，fMP4 版列
/// `init.mp4 + seg0.m4s` 版本号 7，互相矛盾），所以"选哪种容器"必须是
/// 挂载级配置（`#[http_live("/live", Ts)]` 标注第二参数；省略即 Fmp4）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HlsContainer {
    /// fMP4（默认）：init.mp4 + seg{N}.m4s，playlist 版本 7
    #[default]
    Fmp4,
    /// MPEG-TS：seg{N}.ts，playlist 版本 3，无 init 段；只直通
    /// H264/AAC（机顶盒 / 老安卓播放器目标形态）
    Ts,
}

/// HLS 配置
#[derive(Clone, Debug)]
pub struct HlsConfig {
    /// 段容器（默认 fMP4）
    pub container: HlsContainer,
    /// 切段目标时长（秒；默认 6）
    pub fragment_secs: f64,
    /// 滑动窗口时长（秒；默认 60，0 = 不淘汰）
    pub window_secs: f64,
    /// LL-HLS 开关（默认关；仅 fMP4——TS 组合在宏展开期 compile_error!）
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
            container: HlsContainer::Fmp4,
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

/// 每帧加工钩子（`#[http_live]` handler 归一形态）：本挂载消费的每个
/// [`MediaPacket`]（音频包同样逐包）在总线出口与容器切片器之间调用一次
/// （加工一次、切片后扇出多路接收者）；Err = 给推流端报错、中止推流
/// （该发布者推流会话终止，订阅者按发布者下线既有语义收尾）。返回的
/// future 只在单次调用期间存活（可借用帧本身，`+ '_`）。
pub type HttpLiveHandler = std::sync::Arc<
    dyn for<'a> Fn(&'a mut MediaPacket)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
        + Send
        + Sync
        + 'static,
>;

/// 挂载级鉴权钩子（`#[http_live(auth = ..)]` 归一形态；契约与
/// [`crate::media::AuthHook`] 一致）。裁决时序：挂载钩子先于流存在性
/// 判定（未授权探测一律 403，不泄露流存在性），过后照旧走 hub 流级
/// 钩子（发布者 push! 装的，两层叠加）。
pub type HttpLiveAuth = fn(
    MediaRequest,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), AuthReject>> + Send>,
>;

/// TS 容器直通兼容性：视频轨必须 H264、音频轨必须 AAC（其余轨道
/// VP8/Opus 等不可播 → playlist 404 文本）
fn ts_compatible(tracks: &[TrackInfo]) -> bool {
    use crate::media::packet::Codec;
    tracks.iter().all(|t| match t.kind {
        TrackKind::Video => t.codec == Codec::H264,
        TrackKind::Audio => t.codec == Codec::Aac,
    })
}

/// 订阅 + 切片泵的装配入口：`hub.subscribe(play(path, Hls))` → 等轨道 →
/// 记基线（codec/config）→ `build_init` 缓存 → 起 pump 任务（recv →
/// 加工钩子（可选）→ segmenter.feed → bump 版本）。
pub struct HlsSegmenter;

impl HlsSegmenter {
    /// attach 一条流：鉴权（流级 play_auth）+ 订阅 + init 构造 + 泵任务。
    /// 失败形态：AuthReject 透传（TS 挂载轨道不兼容按 404 文本）；轨道
    /// 5s 未就绪 / init 构造失败 → 403 语义 AuthReject。
    pub async fn attach(
        path: &str,
        params: HashMap<String, String>,
        remote_addr: Option<SocketAddr>,
        config: HlsConfig,
    ) -> Result<Arc<HlsStream>, AuthReject> {
        Self::attach_with_handler(path, params, remote_addr, config, None).await
    }

    /// [`Self::attach`] 宽形态（`#[http_live]` 装配入口）：`frame_handler`
    /// 为每帧加工钩子（None = 纯透传）。
    pub async fn attach_with_handler(
        path: &str,
        params: HashMap<String, String>,
        remote_addr: Option<SocketAddr>,
        config: HlsConfig,
        frame_handler: Option<HttpLiveHandler>,
    ) -> Result<Arc<HlsStream>, AuthReject> {
        let mut mreq = MediaRequest::play(path, MediaProtocol::Hls);
        mreq.url_params = params;
        mreq.remote_addr = remote_addr;
        let mut sub = crate::media::hub::bus().subscribe(&mreq).await?;
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            return Err(AuthReject::forbidden("no tracks"));
        }
        let tracks = sub.tracks();
        // TS 容器直通兼容性（playlist 请求 404 文本口径）
        if config.container == HlsContainer::Ts && !ts_compatible(&tracks) {
            return Err(AuthReject {
                status: 404,
                reason: "ts container requires h264/aac tracks".to_string(),
            });
        }
        let init = match config.container {
            HlsContainer::Fmp4 => build_init(&tracks)
                .map_err(|e| AuthReject::forbidden(format!("fmp4 init failed: {e}")))?,
            // TS 无 init 段（playlist 版本 3、无 EXT-X-MAP）
            HlsContainer::Ts => Vec::new(),
        };
        let segmenter = Arc::new(Mutex::new(segmenter::Segmenter::new(&config, &tracks)));
        let (version_tx, version_rx) = watch::channel(0u64);
        tokio::spawn(pump_stream(
            sub,
            Arc::clone(&segmenter),
            version_tx,
            frame_handler,
        ));
        Ok(Arc::new(HlsStream {
            init,
            segmenter,
            version_rx,
        }))
    }
}

/// 出流泵：订阅通道循环收包 → 加工钩子（Err = 中止推流：kick 发布者）
/// → 切片器；通道关闭（发布者结束 / 被踢 / 断连窗口过期）→ 冲刷终段 +
/// ENDLIST。
async fn pump_stream(
    mut sub: Subscriber,
    segmenter: Arc<Mutex<segmenter::Segmenter>>,
    version_tx: watch::Sender<u64>,
    frame_handler: Option<HttpLiveHandler>,
) {
    loop {
        let Some(mut packet) = sub.recv().await else {
            break;
        };
        // 每帧加工钩子（#[http_live] 函数体；Err = 给推流端报错、中止
        // 推流——发布者会话终止，订阅者按发布者下线既有语义收尾）
        if let Some(handler) = &frame_handler {
            if handler(&mut packet).await.is_err() {
                crate::media::kick_publisher(sub.path());
                break;
            }
        }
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

/// HLS HTTP 端点处理器：`HlsEndpointHandler::new(mount, config)`
/// + `handle_request`，照 `use_http_flv` 模式经 `use_custom_async` 挂载。
pub struct HlsEndpointHandler {
    mount: String,
    config: HlsConfig,
    /// 每帧加工钩子（`#[http_live]` 接线；None = 纯透传）
    frame_handler: Option<HttpLiveHandler>,
    /// path → 流（同 path 并发复用；流断懒清理）
    streams: Mutex<HashMap<String, Arc<HlsStream>>>,
}

impl HlsEndpointHandler {
    /// 构造（mount 归一化同 [`normalize_mount`]；流取进程媒体总线）
    pub fn new(mount: impl Into<String>, config: HlsConfig) -> Arc<Self> {
        Self::with_handler(mount, config, None)
    }

    /// 构造 + 每帧加工钩子（`#[http_live]` 装配入口）
    pub(crate) fn with_handler(
        mount: impl Into<String>,
        config: HlsConfig,
        frame_handler: Option<HttpLiveHandler>,
    ) -> Arc<Self> {
        Arc::new(Self {
            mount: normalize_mount(&mount.into()),
            config,
            frame_handler,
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
            // ENDLIST 流：重建（新会话同 path 复播）。总线侧流已清（发布者
            // 下线且无断连窗口）时重建必败——回退旧流终态列表（客户端能
            // 看到收尾 ENDLIST，而不是转瞬 403/404）
            match HlsSegmenter::attach_with_handler(
                path,
                params,
                remote_addr,
                self.config.clone(),
                self.frame_handler.clone(),
            )
            .await
            {
                Ok(stream) => {
                    self.lock_streams().insert(path.to_string(), Arc::clone(&stream));
                    Ok(stream)
                }
                Err(_) if !crate::media::path_exists(path) => Ok(existing),
                Err(e) => Err(e),
            }
        } else {
            let stream = HlsSegmenter::attach_with_handler(
                path,
                params,
                remote_addr,
                self.config.clone(),
                self.frame_handler.clone(),
            )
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
                // TS 容器无 init 段：init.mp4 请求 404 文本（与「llhls
                // disabled」同款先例）
                if self.config.container == HlsContainer::Ts {
                    return Some(HttpResponse::text(
                        "init segment not available (ts container)",
                    )
                    .with_status(404));
                }
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                Some(bytes_response(stream.init(), "video/mp4"))
            }
            Route::Segment(path, number, container) => {
                // 段扩展名与挂载容器不符 → 404（fMP4 挂载不认 .ts、反之亦然）
                if container != self.config.container {
                    return Some(HttpResponse::text("segment not found").with_status(404));
                }
                let stream = match self.get_or_create(&path, params, remote_addr).await {
                    Ok(stream) => stream,
                    Err(e) => return Some(auth_reject_response(e)),
                };
                match stream.segment(number) {
                    Some(bytes) => Some(bytes_response(
                        bytes,
                        match container {
                            HlsContainer::Fmp4 => "video/iso.segment",
                            HlsContainer::Ts => "video/mp2t",
                        },
                    )),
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
    /// `{app}/{stream}/seg{N}.m4s`（fMP4）/ `seg{N}.ts`（TS）
    Segment(String, u64, HlsContainer),
    /// `{app}/{stream}/part{N}.{M}.m4s`（LL-HLS，仅 fMP4）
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
    // 段名按容器分派：fMP4 seg{N}.m4s / TS seg{N}.ts（part 仅 fMP4）
    for (suffix, container) in [(".m4s", HlsContainer::Fmp4), (".ts", HlsContainer::Ts)] {
        if let Some(path) = rel.strip_suffix(suffix) {
            let (stream_path, file) = path.rsplit_once('/')?;
            valid_stream_path(stream_path)?;
            if let Some(number) = file.strip_prefix("seg") {
                return number
                    .parse::<u64>()
                    .ok()
                    .map(|n| Route::Segment(stream_path.to_string(), n, container));
            }
            if container == HlsContainer::Fmp4 {
                if let Some(rest) = file.strip_prefix("part") {
                    let (number, index) = rest.split_once('.')?;
                    let number = number.parse::<u64>().ok()?;
                    let index = index.parse::<u64>().ok()?;
                    return Some(Route::Part(stream_path.to_string(), number, index));
                }
            }
            return None;
        }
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

/// 每帧加工钩子的 fn 指针形态（宏生成的 wrapper；归一为引用可变 +
/// `Err = 中止推流` 内部契约，四形态矩阵在宏展开期分派；future 可借用
/// 帧，`+ '_`）
pub type HttpLiveFrame = for<'a> fn(
    &'a mut MediaPacket,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// `#[http_live]` 挂载登记（宏经 inventory 提交；`HttpServer::serve()`
/// 装配期收集构建 [`HttpLiveEndpoint`]——写了即挂载，configure 零手挂）。
pub struct HttpLiveFlag {
    /// 挂载前缀（"/live" 形态，同 `#[http_get]` 路径惯例）
    pub mount: &'static str,
    /// HLS 段容器（标注第二参数；省略即 Fmp4）
    pub container: HlsContainer,
    /// HLS 旋钮（标注命名参数合成的 config；fn 惰性构造规避 const 限制）
    pub config: fn() -> HlsConfig,
    /// 挂载级鉴权钩子（None = 无；对该挂载三种拉流形态统一生效）
    pub auth: Option<HttpLiveAuth>,
    /// 每帧加工钩子（标注函数体；返回即 dispatch）
    pub frame: HttpLiveFrame,
}

impl HttpLiveFlag {
    /// 构造（const，宏展开期提交）
    pub const fn new(
        mount: &'static str,
        container: HlsContainer,
        config: fn() -> HlsConfig,
        auth: Option<HttpLiveAuth>,
        frame: HttpLiveFrame,
    ) -> Self {
        Self {
            mount,
            container,
            config,
            auth,
            frame,
        }
    }
}

inventory::collect!(HttpLiveFlag);

/// `#[http_live]` 挂载端点（三容器端点链）：挂载级 auth（先于流存在性
/// 判定，未授权探测一律 403 不泄露流存在性）→ WS-FLV / HTTP-FLV / HLS
/// 分流 →（HLS 臂内部）每帧加工钩子 → 容器切片器（加工一次、切片后扇
/// 出多路接收者）。由 [`HttpLiveFlag`] 装配期构建，不进公开 API。
pub(crate) struct HttpLiveEndpoint {
    mount: String,
    ws_flv: Arc<crate::media::flv::WsFlvHandler>,
    http_flv: Arc<crate::media::flv::HttpFlvHandler>,
    hls: Arc<HlsEndpointHandler>,
    auth: Option<HttpLiveAuth>,
}

/// 挂载内相对路径 →（协议，流键）：挂载级 auth 构造 [`MediaRequest`] 用
/// （WS 升级形态无后缀，由调用方单独判定）。
fn live_route_target(rel: &str) -> Option<(MediaProtocol, String)> {
    if let Some(key) = rel.strip_suffix(".flv") {
        return valid_stream_path(key).map(|k| (MediaProtocol::HttpFlv, k));
    }
    match parse_route(rel) {
        Some(Route::Playlist(key)) => Some((MediaProtocol::Hls, key)),
        Some(Route::Init(key)) => Some((MediaProtocol::Hls, key)),
        Some(Route::Segment(key, ..)) => Some((MediaProtocol::Hls, key)),
        Some(Route::Part(key, ..)) => Some((MediaProtocol::Hls, key)),
        None => None,
    }
}

impl HttpLiveEndpoint {
    /// 从登记项构建（mount 归一化；容器覆写进 config）
    pub(crate) fn from_flag(flag: &HttpLiveFlag) -> Arc<Self> {
        let mount = normalize_mount(flag.mount);
        let mut config = (flag.config)();
        config.container = flag.container;
        let frame_fn = flag.frame;
        let frame_handler: Option<HttpLiveHandler> = Some(Arc::new(
            move |frame: &mut MediaPacket| Box::pin(frame_fn(frame)),
        ));
        Arc::new(Self {
            ws_flv: crate::media::flv::WsFlvHandler::new(mount.as_str()),
            http_flv: crate::media::flv::HttpFlvHandler::new(mount.as_str()),
            hls: HlsEndpointHandler::with_handler(mount.as_str(), config, frame_handler),
            mount,
            auth: flag.auth,
        })
    }

    /// 管线挂载入口：先判挂载拉流形态命中（WS 升级 / `.flv` / HLS 资源
    /// 形态），未命中 None 回落管线；命中且带挂载 auth 时先裁决（流存
    /// 在性之后才判定），过后走三分流。
    pub(crate) async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.method != HttpMethod::GET {
            return None;
        }
        let rel = strip_mount(self.mount.as_str(), req.url_path.as_str())?;
        let is_ws = req.is_websocket();
        // 挂载拉流形态命中判定（auth 前置——未授权探测一律 403，不泄露
        // 流存在性）
        let target = live_route_target(rel);
        if target.is_none() && !(is_ws && valid_stream_path(rel).is_some()) {
            return None;
        }
        let params: HashMap<String, String> = req
            .url_query
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();
        if let Some(auth) = self.auth {
            let (protocol, stream_key) = if is_ws {
                (MediaProtocol::WsFlv, valid_stream_path(rel).unwrap_or_default())
            } else {
                target.expect("matched route target")
            };
            let mut mreq = MediaRequest::play(stream_key, protocol);
            mreq.url_params = params.clone();
            mreq.remote_addr = req.client_addr;
            if let Err(e) = (auth)(mreq).await {
                return Some(auth_reject_response(e));
            }
        }
        // 依序：WS 升级（is_websocket 先判，避免 WsFlvHandler 把同挂载的
        // 非 WS 请求吃成 400）→ FLV 后缀 → HLS 试处理；均不命中回落管线
        if is_ws {
            if let Some(res) = self.ws_flv.handle_request(req).await {
                return Some(res);
            }
        }
        if let Some(res) = self.http_flv.handle_request(req).await {
            return Some(res);
        }
        self.hls.handle_request(req).await
    }
}

/// `HttpServer::serve()` 装配期收集全部 `#[http_live]` 登记并构建管线项
/// （feature `hls`；无登记时空 Vec）。
pub(crate) fn http_live_items() -> Vec<crate::server::CustomHandler> {
    let mut items = Vec::new();
    for flag in inventory::iter::<HttpLiveFlag> {
        let endpoint = HttpLiveEndpoint::from_flag(flag);
        items.push(crate::server::CustomHandler::Async(std::sync::Arc::new(
            move |req: &mut HttpRequest| {
                let endpoint = std::sync::Arc::clone(&endpoint);
                Box::pin(async move { endpoint.handle_request(req).await })
            },
        )));
    }
    items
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
        // seg（fMP4 / TS 双容器段名）
        match parse_route("app1/s1/seg12.m4s") {
            Some(Route::Segment(p, n, c)) => {
                assert_eq!(p, "app1/s1");
                assert_eq!(n, 12);
                assert_eq!(c, HlsContainer::Fmp4);
            }
            _ => panic!("seg route"),
        }
        match parse_route("app1/s1/seg7.ts") {
            Some(Route::Segment(p, n, c)) => {
                assert_eq!(p, "app1/s1");
                assert_eq!(n, 7);
                assert_eq!(c, HlsContainer::Ts);
            }
            _ => panic!("ts seg route"),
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
        assert!(parse_route("seg.ts").is_none(), "无流路径的 .ts 回落");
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
