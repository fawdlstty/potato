//! DVR 录像与点播（feature `vod`）。
//!
//! 直播录像旁路落盘（hub 订阅 → fMP4 分段文件）与已完成录像的点播 API：
//! - 录制两型：plan = session（断流收尾，完整 fMP4 单文件，mp4 crate
//!   Mp4Writer 直接落盘）与 plan = segment（按时长 + 等关键帧切，自研
//!   fMP4 [`super::fmp4`] init + 每段一文件）；
//! - 路径模板 `{app}/{stream}/{date}` 变量展开（date = Y-m-d，UTC）；
//! - 切片完成事件钩子 [`OnRecordHook`]（可注册可清理）；
//! - 边录边点播 playback API：[`VodSource`]（local_fs 目录源） +
//!   [`VodEndpointHandler`]（`/list` timespans、`/get` fMP4 直进
//!   `<video>`、`/hls` HLS-VOD playlist）。
//!
//! 口径与限制：
//! - hub 时间戳即毫秒（timescale 1000），meta 里的 start_ms / end_ms /
//!   duration_ms 均为发布侧媒体时间轴（建议发布侧用绝对毫秒；同流多会
//!   话时间轴重叠时 `/get` 按会话起始顺序拼接）；
//! - session 型走 mp4 crate（0.14 能力面：仅 H264 视频轨 + AAC 音频轨，
//!   其余轨跳过；全无可用轨则启动失败）；segment 型走自研 fMP4（H264 /
//!   H265 / AAC / Opus）；
//! - 录制期参数集变更不重写 init / moov（不连续口径，与切片器一致地
//!   按启动快照封装）；
//! - 落盘布局：`{root}/{模板展开}/{会话起始 unix 毫秒}.json`（meta）+
//!   session 型同名 `.mp4` / segment 型 `{unix 毫秒}_init.mp4` +
//!   `{unix 毫秒}_seg{N:06}.m4s`。meta.json 在首段闭合（segment）或会话
//!   收尾（session）时写出——list / get 只暴露已有 meta 的会话，消费者
//!   永远看不到写了一半的文件；
//! - 断连窗口（continue_push）> 0 时录制跨重推续录（录制跟流不跟句柄，
//!   `RecordJob` drop 不停泵；hub entry 被 sweep 时泵自然收尾）。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use super::auth::{unix_now_ms, AuthReject, MediaProtocol, MediaRequest};
use super::fmp4::{self, FragmentBuilder};
use super::hub::{MediaHub, Subscriber};
use super::packet::{
    annex_b_to_length_prefixed, Codec, MediaPacket, TrackInfo, TrackKind,
};
use super::track::TrackTable;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};

/// 订阅侧轨道表就绪等待（FLV/HLS 端点同口径）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 目录递归扫描深度上限（防模板层数异常 / 环）
const SCAN_MAX_DEPTH: usize = 4;

// ============================================================
// 录制配置与路径模板
// ============================================================

/// 录制计划两型
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum RecordPlan {
    /// 会话型：断流收尾，输出完整 fMP4 单文件（mp4 crate Mp4Writer）
    Session,
    /// 分段型：按时长 + 等关键帧切，init + 每段一文件（自研 fMP4）
    Segment {
        /// 切段目标时长（秒；实际切点 = 达到时长后等到的首个视频关键帧）
        target_secs: f64,
    },
}

/// 录制配置
#[derive(Clone, Debug)]
pub struct RecordConfig {
    /// 路径模板（相对 [`VodSource`] root），变量 `{app}` / `{stream}` /
    /// `{date}`；默认 `"{app}/{stream}/{date}"`
    pub template: String,
    /// 录制计划
    pub plan: RecordPlan,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            template: "{app}/{stream}/{date}".to_string(),
            plan: RecordPlan::Segment { target_secs: 6.0 },
        }
    }
}

impl RecordConfig {
    /// 会话型配置（默认模板）
    pub fn session() -> Self {
        Self {
            template: "{app}/{stream}/{date}".to_string(),
            plan: RecordPlan::Session,
        }
    }

    /// 分段型配置（指定切段目标时长，秒）
    pub fn segment(target_secs: f64) -> Self {
        Self {
            template: "{app}/{stream}/{date}".to_string(),
            plan: RecordPlan::Segment { target_secs },
        }
    }
}

/// 路径模板变量展开：`{app}` / `{stream}` / `{date}` 替换（date 取
/// `unix_ms` 的 UTC 日期，Y-m-d 形态）。未知占位符原样保留。
pub fn expand_template(template: &str, app: &str, stream: &str, unix_ms: u64) -> String {
    let date = date_string(unix_ms);
    template
        .replace("{app}", app)
        .replace("{stream}", stream)
        .replace("{date}", &date)
}

/// unix 毫秒 → UTC 日期（Y-m-d）；时间戳异常回退 unix 纪元日
fn date_string(unix_ms: u64) -> String {
    chrono::DateTime::from_timestamp(unix_ms as i64 / 1000, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

// ============================================================
// 录制 meta（落盘 JSON，list / get / HLS-VOD 的数据源）
// ============================================================

/// 已闭合分段条目（segment 型每段一条；session 型整文件一条）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SegmentEntry {
    /// 文件名（相对录制会话目录）
    pub file: String,
    /// 起始（hub 毫秒时间轴）
    pub start_ms: u64,
    /// 结束（末样本时长按前一间隔近似折入）
    pub end_ms: u64,
    /// 时长（毫秒）
    pub duration_ms: u64,
    /// 文件字节数
    pub bytes: u64,
    /// 首样本是否关键帧（segment 型恒 true）
    pub keyframe: bool,
}

/// 单个录制会话的 meta（`{会话起始 unix 毫秒}.json`）
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecordingMeta {
    /// 流路径 "app/stream"
    pub path: String,
    /// 录制计划
    pub plan: RecordPlan,
    /// 会话起始（首个包的媒体毫秒）
    pub start_ms: u64,
    /// 已知结束（最后闭合分段的末尾；finished 后 = 末包毫秒）
    pub end_ms: u64,
    /// 是否已收尾
    #[serde(default)]
    pub finished: bool,
    /// init 文件名（segment 型；session 型 None——moov 在文件头内）
    #[serde(default)]
    pub init_file: Option<String>,
    /// 已闭合分段（旧 → 新）
    #[serde(default)]
    pub segments: Vec<SegmentEntry>,
}

impl RecordingMeta {
    /// 生成 HLS-VOD playlist 文本（手拼）：`EXT-X-PLAYLIST-TYPE:VOD` +
    /// VERSION:7 + MAP（segment 型 init）+ 段按序 + ENDLIST。引用的段
    /// URI 即 [`SegmentEntry::file`]（与录制文件一一对应）。
    pub fn hls_playlist(&self) -> String {
        let target = self
            .segments
            .iter()
            .map(|s| s.duration_ms)
            .max()
            .map(|ms| (ms / 1000).max(1))
            .unwrap_or(1);
        let mut out = String::with_capacity(256 + self.segments.len() * 48);
        out.push_str("#EXTM3U\n");
        out.push_str("#EXT-X-VERSION:7\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
        out.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
        out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        if let Some(init) = &self.init_file {
            out.push_str(&format!("#EXT-X-MAP:URI=\"{init}\"\n"));
        }
        for seg in &self.segments {
            out.push_str(&format!("#EXTINF:{:.3},\n", seg.duration_ms as f64 / 1000.0));
            out.push_str(&seg.file);
            out.push('\n');
        }
        out.push_str("#EXT-X-ENDLIST\n");
        out
    }
}

// ============================================================
// 切片完成事件钩子
// ============================================================

/// 切片完成事件：段文件（或 session 型整文件）落盘完成后发出
#[derive(Clone, Debug)]
pub struct RecordEvent {
    /// 流路径 "app/stream"
    pub stream_path: String,
    /// 录制会话目录（绝对路径）
    pub session_dir: PathBuf,
    /// 本次落盘文件（绝对路径）
    pub file: PathBuf,
    /// 录制计划
    pub plan: RecordPlan,
    /// 本段起始（hub 毫秒时间轴）
    pub start_ms: u64,
    /// 本段结束
    pub end_ms: u64,
    /// 本段时长（毫秒）
    pub duration_ms: u64,
    /// 文件字节数
    pub bytes: u64,
    /// 是否会话收尾事件（session 型唯一事件 / segment 型末段）
    pub finished: bool,
}

/// 切片完成事件钩子（可经 [`RecordJob::on_record`] 注册、
/// [`RecordJob::clear_on_record`] 清理）
pub type OnRecordHook = Arc<dyn Fn(RecordEvent) + Send + Sync + 'static>;

// ============================================================
// VodSource：已完成录像的本地目录源
// ============================================================

/// 扫描到的录制会话（meta + 目录）
#[derive(Clone, Debug)]
pub struct SessionRecord {
    /// 会话 meta
    pub meta: RecordingMeta,
    /// 会话目录（绝对路径）
    pub dir: PathBuf,
    /// 会话目录（相对 root，'/' 分隔）
    pub rel_dir: String,
}

/// 点播源：本地文件系统目录（已完成录像由录制旁路按 meta.json 组织）
#[derive(Clone, Debug)]
pub struct VodSource {
    root: PathBuf,
}

impl VodSource {
    /// 以本地目录为根构造点播源
    pub fn local_fs(dir: impl Into<PathBuf>) -> Self {
        Self { root: dir.into() }
    }

    /// 根目录
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 列出某流路径（"app/stream"）的全部录制会话，按 start_ms 升序。
    /// 扫描 `{root}/{app}/{stream}` 下的 `*.json`（深度上限 4，不跟随
    /// 符号链接），以 meta.path 归属为准（模板变化不影响命中）。
    pub fn sessions(&self, stream_path: &str) -> std::io::Result<Vec<SessionRecord>> {
        let (app, stream) = TrackTable::split_stream_path(stream_path)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let base = self.root.join(app).join(stream);
        if !base.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        collect_sessions(&self.root, &base, 0, &mut out)?;
        out.sort_by_key(|s| s.meta.start_ms);
        Ok(out)
    }

    /// 读某录制会话目录内的文件（会话目录与文件名均按相对路径安全校验）
    pub fn read_session_file(&self, rel_dir: &str, file: &str) -> std::io::Result<Vec<u8>> {
        let dir = sanitize_rel(rel_dir)
            .ok_or_else(|| invalid("bad session dir"))?;
        let name = sanitize_rel(file)
            .ok_or_else(|| invalid("bad file name"))?;
        std::fs::read(self.root.join(dir).join(name))
    }

    /// 读某录制会话的 meta（rel_dir 为 list 响应里的 session 字段）
    pub fn session_meta(&self, rel_dir: &str) -> std::io::Result<RecordingMeta> {
        let dir = sanitize_rel(rel_dir).ok_or_else(|| invalid("bad session dir"))?;
        let meta_file = find_meta_file(&self.root.join(dir))?
            .ok_or_else(|| invalid("no meta in session dir"))?;
        let raw = std::fs::read(meta_file)?;
        serde_json::from_slice(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}

/// 非法路径参数
fn invalid(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, msg)
}

/// 相对路径安全校验：拒绝空段 / `.` / `..` / 反斜杠，返回归一 PathBuf
fn sanitize_rel(rel: &str) -> Option<PathBuf> {
    if rel.contains('\\') {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in rel.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return None;
        }
        out.push(comp);
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 递归收集目录下的录制 meta（json 文件）；`root` 供相对路径换算，
/// 深度超限或解析失败静默跳过
fn collect_sessions(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<SessionRecord>,
) -> std::io::Result<()> {
    if depth > SCAN_MAX_DEPTH {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_sessions(root, &path, depth + 1, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let Ok(raw) = std::fs::read(&path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<RecordingMeta>(&raw) else {
                continue;
            };
            let dir_path = path.parent().unwrap_or(dir).to_path_buf();
            // 会话目录统一相对 source root（/hls 的 session 参数取值）
            let rel = dir_path
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            out.push(SessionRecord {
                meta,
                dir: dir_path,
                rel_dir: rel,
            });
        }
    }
    Ok(())
}

/// 找目录下唯一（最新修改）的 meta json
fn find_meta_file(dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let mtime = entry.metadata()?.modified().unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, path));
            }
        }
    }
    Ok(best.map(|(_, p)| p))
}

// ============================================================
// 录制泵（Recorder + RecordJob）
// ============================================================

/// 录制任务共享态（pump 写、句柄读）
struct JobShared {
    stream_path: String,
    /// 会话目录（绝对）
    session_dir: PathBuf,
    /// meta json 落盘路径
    meta_file: PathBuf,
    /// 切片完成钩子（可注册可清理）
    hook: Mutex<Option<OnRecordHook>>,
    /// 当前 meta（pump 更新 + 落盘；finish 后句柄读快照）
    meta: Mutex<RecordingMeta>,
}

impl JobShared {
    /// 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的表操作）
    fn lock_hook(&self) -> std::sync::MutexGuard<'_, Option<OnRecordHook>> {
        self.hook.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_meta(&self) -> std::sync::MutexGuard<'_, RecordingMeta> {
        self.meta.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 更新 meta 并落盘（meta.json 重写；消费侧以该文件出现为准）
    fn write_meta(&self, f: impl FnOnce(&mut RecordingMeta)) -> anyhow::Result<()> {
        let mut meta = self.lock_meta();
        f(&mut meta);
        let json = serde_json::to_vec_pretty(&*meta)?;
        std::fs::write(&self.meta_file, json)?;
        Ok(())
    }

    /// 发出切片完成事件（钩子在锁外调用；钩子 panic 只影响 pump 任务，
    /// 由 finish() 以 JoinError 形态透出）
    fn fire(&self, event: RecordEvent) {
        let hook = self.lock_hook().clone();
        if let Some(hook) = hook {
            hook(event);
        }
    }
}

/// 录制器：启动一条流的录制旁路（形态照 [`super::hls::HlsSegmenter`]）
pub struct Recorder;

impl Recorder {
    /// 启动录制：鉴权（hub play_auth，协议 `MediaProtocol::Vod`）→ 订阅
    /// → 等轨道（5s）→ 校验该计划下的可用轨 → 展开路径模板建目录 → 起
    /// 泵任务。失败（鉴权 / 无轨 / 无可用轨 / IO）→ Err，不做半成品目录。
    pub async fn start(
        hub: &MediaHub,
        stream_path: &str,
        source: &VodSource,
        config: RecordConfig,
    ) -> anyhow::Result<RecordJob> {
        let (app, stream) = TrackTable::split_stream_path(stream_path)
            .map_err(|e| anyhow::anyhow!("bad stream path {stream_path:?}: {e}"))?;

        let mreq = MediaRequest::play(stream_path, MediaProtocol::Vod);
        let mut sub = hub
            .subscribe(&mreq)
            .await
            .map_err(|e: AuthReject| anyhow::anyhow!("hub subscribe failed: {e}"))?;
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            anyhow::bail!("tracks not ready within 5s");
        }
        let tracks = sub.tracks();
        let allowed = match config.plan {
            RecordPlan::Session => allowed_mp4_tracks(&tracks),
            RecordPlan::Segment { .. } => allowed_fmp4_tracks(&tracks),
        };
        if allowed.is_empty() {
            anyhow::bail!(
                "no usable track for plan {:?} (session: h264/aac, segment: h264/h265/aac/opus)",
                config.plan
            );
        }

        // 展开模板建目录（会话标识 = 启动时刻 unix 毫秒）
        let unix_ms = unix_now_ms();
        let expanded = expand_template(&config.template, &app, &stream, unix_ms);
        let rel_parts = sanitize_rel(&expanded)
            .ok_or_else(|| anyhow::anyhow!("template expanded to unsafe path: {expanded:?}"))?;
        let session_dir = source.root.join(&rel_parts);
        std::fs::create_dir_all(&session_dir)?;
        let meta_file = session_dir.join(format!("{unix_ms}.json"));

        let shared = Arc::new(JobShared {
            stream_path: stream_path.to_string(),
            session_dir: session_dir.clone(),
            meta_file,
            hook: Mutex::new(None),
            meta: Mutex::new(RecordingMeta {
                path: stream_path.to_string(),
                plan: config.plan,
                start_ms: 0,
                end_ms: 0,
                finished: false,
                init_file: None,
                segments: Vec::new(),
            }),
        });

        let writer = match config.plan {
            RecordPlan::Session => RecordWriter::Session(SessionWriter::new(
                &session_dir,
                unix_ms,
                &tracks,
                &allowed,
            )?),
            RecordPlan::Segment { target_secs } => {
                RecordWriter::Segment(SegmentWriter::new(
                    &session_dir,
                    unix_ms,
                    &tracks,
                    &allowed,
                    target_secs,
                )?)
            }
        };

        let task = tokio::spawn(pump_record(sub, Arc::clone(&shared), writer));
        Ok(RecordJob { shared, task })
    }
}

/// 录制任务句柄：切片钩子注册 / 等收尾。drop 不停泵（录制跟流不跟句柄）。
pub struct RecordJob {
    shared: Arc<JobShared>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl RecordJob {
    /// 注册切片完成事件钩子（覆盖旧钩子）
    pub fn on_record(&self, hook: OnRecordHook) {
        *self.shared.lock_hook() = Some(hook);
    }

    /// 清理切片完成事件钩子
    pub fn clear_on_record(&self) {
        *self.shared.lock_hook() = None;
    }

    /// 录制会话目录（绝对路径）
    pub fn session_dir(&self) -> &Path {
        &self.shared.session_dir
    }

    /// 等泵收尾（发布者下线 / hub entry 清理后），返回最终 meta 快照。
    /// 泵内 IO 失败或钩子 panic 以 Err 透出。
    pub async fn finish(self) -> anyhow::Result<RecordingMeta> {
        match self.task.await {
            Ok(Ok(())) => Ok(self.shared.lock_meta().clone()),
            Ok(Err(e)) => Err(e),
            Err(join) => Err(anyhow::anyhow!("record pump task failed: {join}")),
        }
    }
}

/// 出流泵：订阅通道循环收包 → 录制器；通道关闭（发布者结束 / 被踢 /
/// 断连窗口过期 / hub entry sweep）→ 收尾落盘。
async fn pump_record(
    mut sub: Subscriber,
    shared: Arc<JobShared>,
    mut writer: RecordWriter,
) -> anyhow::Result<()> {
    loop {
        let Some(packet) = sub.recv().await else {
            break;
        };
        writer.feed(&shared, &packet)?;
    }
    writer.finish(&shared)
}

// ============================================================
// session 型（mp4 crate Mp4Writer）
// ============================================================

/// 待写样本（首样本 duration 由下一样本到达时定；finish 时按前一间隔收尾）
struct PendingSample {
    ts_ms: u64,
    keyframe: bool,
    /// 封装就绪的样本字节（视频已转 4 字节长度前缀形态）
    bytes: Vec<u8>,
}

/// session 型录制器：mp4 crate Mp4Writer 直写完整 fMP4 文件，finish 时
/// 写 moov 收尾（EOF 语义）。
struct SessionWriter {
    writer: mp4::Mp4Writer<std::fs::File>,
    /// hub track_id → mp4 track_id（add_track 顺序 1 起）
    track_map: HashMap<u32, u32>,
    /// 视频轨集合（hub track_id；payload 需 Annex B → 长度前缀）
    video_tracks: Vec<u32>,
    /// 各轨待写样本
    pending: HashMap<u32, PendingSample>,
    /// 各轨上次写入的 duration（末样本收尾用）
    last_dur: HashMap<u32, u32>,
    /// 首包毫秒（meta.start_ms）
    first_ts: Option<u64>,
    /// 末包毫秒
    last_ts: u64,
    /// 录制文件路径
    file_path: PathBuf,
}

/// session 型可用轨：H264 视频轨 + AAC 音频轨（mp4 crate 0.14 能力面）
fn allowed_mp4_tracks(tracks: &[TrackInfo]) -> Vec<u32> {
    tracks
        .iter()
        .filter(|t| {
            !t.config.is_empty()
                && matches!(
                    (t.kind, t.codec),
                    (TrackKind::Video, Codec::H264) | (TrackKind::Audio, Codec::Aac)
                )
        })
        .map(|t| t.track_id)
        .collect()
}

/// segment 型可用轨（fMP4 支持面；与 `fmp4::build_init` 的过滤一致）
fn allowed_fmp4_tracks(tracks: &[TrackInfo]) -> Vec<u32> {
    tracks
        .iter()
        .filter(|t| {
            !t.config.is_empty()
                && matches!(
                    (t.kind, t.codec),
                    (TrackKind::Video, Codec::H264 | Codec::H265)
                        | (TrackKind::Audio, Codec::Aac | Codec::Opus)
                )
        })
        .map(|t| t.track_id)
        .collect()
}

/// 由 avcC body 提取首个 SPS / PPS NAL 本体（mp4 crate AvcConfig 需裸
/// NAL，与 fmp4 原文直装 avcC 的口径相反）
fn extract_sps_pps_from_avcc(avcc: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    // configurationVersion(1) + profile/compat/level(3) + 0xFF + 0xE1 +
    // sps_len(2) + SPS + numOfPPS(1) + pps_len(2) + PPS
    if avcc.len() < 8 {
        return None;
    }
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    if avcc.len() < 8 + sps_len {
        return None;
    }
    let sps = avcc[8..8 + sps_len].to_vec();
    let p = 8 + sps_len;
    if avcc.len() < p + 3 {
        return None;
    }
    let pps_len = u16::from_be_bytes([avcc[p + 1], avcc[p + 2]]) as usize;
    if avcc.len() < p + 3 + pps_len {
        return None;
    }
    Some((sps, avcc[p + 3..p + 3 + pps_len].to_vec()))
}

/// hub H264 轨 → mp4 crate TrackConfig（AvcConfig：SPS/PPS 裸 NAL + SPS
/// 解析宽高；解析不动置 0）
fn mp4_avc_track(track: &TrackInfo) -> anyhow::Result<mp4::TrackConfig> {
    let (sps, pps) = extract_sps_pps_from_avcc(&track.config)
        .ok_or_else(|| anyhow::anyhow!("bad avcC body (sps/pps extraction failed)"))?;
    let (width, height) = fmp4::parse_h264_sps_dimensions(&sps).unwrap_or((0, 0));
    Ok(mp4::TrackConfig {
        track_type: mp4::TrackType::Video,
        timescale: 1000,
        language: "und".to_string(),
        media_conf: mp4::MediaConfig::AvcConfig(mp4::AvcConfig {
            width,
            height,
            seq_param_set: sps,
            pic_param_set: pps,
        }),
    })
}

/// ASC → mp4 crate AacConfig（fmp4 的 ASC 解析复用；解析失败按
/// AAC-LC / 44100 / 双声道兜底，与 fmp4 音频 sample entry 口径一致）
fn mp4_aac_track(track: &TrackInfo) -> mp4::TrackConfig {
    let asc = fmp4::parse_asc(&track.config);
    let (aot, freq_index, channels) = match asc {
        Some(a) => (
            a.audio_object_type,
            a.sampling_frequency_index,
            a.channels,
        ),
        None => (2, 4, 2),
    };
    mp4::TrackConfig {
        track_type: mp4::TrackType::Audio,
        timescale: 1000,
        language: "und".to_string(),
        media_conf: mp4::MediaConfig::AacConfig(mp4::AacConfig {
            bitrate: 0,
            profile: audio_object_type(aot),
            freq_index: sample_freq_index(freq_index),
            chan_conf: channel_config(channels),
        }),
    }
}

/// AOT u8 → mp4 crate AudioObjectType（未见值按 AAC-LC）
fn audio_object_type(aot: u8) -> mp4::AudioObjectType {
    match aot {
        1 => mp4::AudioObjectType::AacMain,
        2 => mp4::AudioObjectType::AacLowComplexity,
        3 => mp4::AudioObjectType::AacScalableSampleRate,
        4 => mp4::AudioObjectType::AacLongTermPrediction,
        _ => mp4::AudioObjectType::AacLowComplexity,
    }
}

/// 采样率表下标 → mp4 crate SampleFreqIndex（未见值按 44100）
fn sample_freq_index(index: u8) -> mp4::SampleFreqIndex {
    use mp4::SampleFreqIndex as F;
    match index {
        0 => F::Freq96000,
        1 => F::Freq88200,
        2 => F::Freq64000,
        3 => F::Freq48000,
        4 => F::Freq44100,
        5 => F::Freq32000,
        6 => F::Freq24000,
        7 => F::Freq22050,
        8 => F::Freq16000,
        9 => F::Freq12000,
        10 => F::Freq11025,
        11 => F::Freq8000,
        12 => F::Freq7350,
        _ => F::Freq44100,
    }
}

/// 通道数 → mp4 crate ChannelConfig（未见值按双声道）
fn channel_config(channels: u8) -> mp4::ChannelConfig {
    match channels {
        1 => mp4::ChannelConfig::Mono,
        2 => mp4::ChannelConfig::Stereo,
        3 => mp4::ChannelConfig::Three,
        4 => mp4::ChannelConfig::Four,
        5 => mp4::ChannelConfig::Five,
        6 => mp4::ChannelConfig::FiveOne,
        7 => mp4::ChannelConfig::SevenOne,
        _ => mp4::ChannelConfig::Stereo,
    }
}

/// 品牌四字符（非法输入已在常量上排除；错误仅防御性透传）
fn fourcc(s: &str) -> anyhow::Result<mp4::FourCC> {
    s.parse().map_err(|e| anyhow::anyhow!("bad fourcc {s:?}: {e}"))
}

impl SessionWriter {
    fn new(
        session_dir: &Path,
        unix_ms: u64,
        tracks: &[TrackInfo],
        allowed: &[u32],
    ) -> anyhow::Result<Self> {
        let file_path = session_dir.join(format!("{unix_ms}.mp4"));
        let config = mp4::Mp4Config {
            major_brand: fourcc("isom")?,
            minor_version: 512,
            compatible_brands: vec![fourcc("isom")?, fourcc("iso2")?, fourcc("avc1")?, fourcc("mp41")?],
            timescale: 1000,
        };
        let file = std::fs::File::create(&file_path)?;
        let mut writer = mp4::Mp4Writer::write_start(file, &config)?;
        let mut track_map = HashMap::new();
        let mut video_tracks = Vec::new();
        // mp4 track_id = add_track 顺序（1 起）；只录可用轨
        let mut mp4_id = 1u32;
        for track in tracks {
            if !allowed.contains(&track.track_id) {
                continue;
            }
            let conf = match (track.kind, track.codec) {
                (TrackKind::Video, Codec::H264) => {
                    video_tracks.push(track.track_id);
                    mp4_avc_track(track)?
                }
                (TrackKind::Audio, Codec::Aac) => mp4_aac_track(track),
                _ => continue,
            };
            writer.add_track(&conf)?;
            track_map.insert(track.track_id, mp4_id);
            mp4_id += 1;
        }
        Ok(Self {
            writer,
            track_map,
            video_tracks,
            pending: HashMap::new(),
            last_dur: HashMap::new(),
            first_ts: None,
            last_ts: 0,
            file_path,
        })
    }

    fn feed(&mut self, packet: &MediaPacket) -> anyhow::Result<()> {
        let Some(&mp4_id) = self.track_map.get(&packet.track_id) else {
            return Ok(());
        };
        if self.first_ts.is_none() {
            self.first_ts = Some(packet.timestamp_ms);
        }
        self.last_ts = self.last_ts.max(packet.timestamp_ms);
        // 冲刷同轨上一待写样本（duration = 相邻间隔）
        if let Some(p) = self.pending.remove(&packet.track_id) {
            let dur = u32::try_from(packet.timestamp_ms.saturating_sub(p.ts_ms))
                .unwrap_or(u32::MAX);
            self.writer.write_sample(mp4_id, &mp4_sample(&p, dur))?;
            self.last_dur.insert(packet.track_id, dur);
        }
        let bytes = if self.video_tracks.contains(&packet.track_id) {
            annex_b_to_length_prefixed(&packet.payload)
        } else {
            packet.payload.clone()
        };
        self.pending.insert(
            packet.track_id,
            PendingSample {
                ts_ms: packet.timestamp_ms,
                keyframe: packet.keyframe,
                bytes,
            },
        );
        Ok(())
    }

    fn finish(mut self, shared: &JobShared) -> anyhow::Result<()> {
        // 各轨末样本收尾（duration 取前一间隔；单样本轨取 0）
        for (track_id, p) in self.pending.drain() {
            let Some(&mp4_id) = self.track_map.get(&track_id) else {
                continue;
            };
            let dur = self.last_dur.get(&track_id).copied().unwrap_or(0);
            self.writer.write_sample(mp4_id, &mp4_sample(&p, dur))?;
        }
        // EOF 语义：write_end 回写 mdat 尺寸 + 落 moov；drop 关闭句柄
        self.writer.write_end()?;
        let bytes = std::fs::metadata(&self.file_path)?.len();
        let start_ms = self.first_ts.unwrap_or(0);
        let end_ms = self.last_ts;
        let file = self.file_path.clone();
        shared.write_meta(|m| {
            m.start_ms = start_ms;
            m.end_ms = end_ms;
            m.finished = true;
            m.init_file = None;
            m.segments = vec![SegmentEntry {
                file: file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                start_ms,
                end_ms,
                duration_ms: end_ms.saturating_sub(start_ms),
                bytes,
                keyframe: true,
            }];
        })?;
        shared.fire(RecordEvent {
            stream_path: shared.stream_path.clone(),
            session_dir: shared.session_dir.clone(),
            file,
            plan: shared.lock_meta().plan,
            start_ms,
            end_ms,
            duration_ms: end_ms.saturating_sub(start_ms),
            bytes,
            finished: true,
        });
        Ok(())
    }
}

/// mp4 crate 样本构造（start_time 即媒体毫秒；duration 毫秒）。bytes
/// 字段类型为 mp4 crate 传递依赖 bytes::Bytes——经 `.into()` 由目标类型
/// 推断，避免对本 crate 未启用依赖的直接引用。
fn mp4_sample(p: &PendingSample, duration: u32) -> mp4::Mp4Sample {
    mp4::Mp4Sample {
        start_time: p.ts_ms,
        duration,
        rendering_offset: 0,
        is_sync: p.keyframe,
        bytes: p.bytes.clone().into(),
    }
}

// ============================================================
// segment 型（自研 fMP4 FragmentBuilder）
// ============================================================

/// 开放段状态
struct OpenSegment {
    start_ms: u64,
    last_ts: u64,
    /// 最后一个样本相对同轨前一样本的间隔（末样本时长近似）
    last_delta: u64,
    /// 各轨前一样本毫秒
    prev_ts: HashMap<u32, u64>,
}

/// segment 型录制器：fmp4 init 单独落盘 + 每段（moof+mdat）一文件
struct SegmentWriter {
    builder: Option<FragmentBuilder>,
    /// 下一段 mfhd sequence（1 起）
    seq: u32,
    /// 已闭合段数
    closed: u64,
    /// 切段目标时长（毫秒）
    target_ms: u64,
    /// 无视频轨时按任意包时长切（有视频轨必须等关键帧）
    video_track: Option<u32>,
    allowed: Vec<u32>,
    open: Option<OpenSegment>,
    /// 首包毫秒（meta.start_ms）
    first_ts: Option<u64>,
    /// 末包毫秒
    last_ts: u64,
    unix_ms: u64,
    session_dir: PathBuf,
}

impl SegmentWriter {
    fn new(
        session_dir: &Path,
        unix_ms: u64,
        tracks: &[TrackInfo],
        allowed: &[u32],
        target_secs: f64,
    ) -> anyhow::Result<Self> {
        // init 段：只收可用轨（build_init 会再过滤，缺 config 的轨剔除）
        let usable: Vec<TrackInfo> = tracks
            .iter()
            .filter(|t| allowed.contains(&t.track_id))
            .cloned()
            .collect();
        let init = fmp4::build_init(&usable)?;
        let init_file = format!("{unix_ms}_init.mp4");
        std::fs::write(session_dir.join(&init_file), init)?;
        let video_track = usable
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.track_id);
        Ok(Self {
            builder: Some(FragmentBuilder::new_with_sequence(1)),
            seq: 1,
            closed: 0,
            target_ms: (target_secs * 1000.0).max(1.0) as u64,
            video_track,
            allowed: allowed.to_vec(),
            open: None,
            first_ts: None,
            last_ts: 0,
            unix_ms,
            session_dir: session_dir.to_path_buf(),
        })
    }

    fn feed(&mut self, shared: &JobShared, packet: &MediaPacket) -> anyhow::Result<()> {
        if !self.allowed.contains(&packet.track_id) {
            return Ok(());
        }
        if self.first_ts.is_none() {
            self.first_ts = Some(packet.timestamp_ms);
        }
        self.last_ts = self.last_ts.max(packet.timestamp_ms);

        // 切段判定：达到目标时长后，视频轨等关键帧（关键帧归属新段），
        // 无视频轨按时长直切
        let open_start = self.open.as_ref().map(|o| o.start_ms).unwrap_or(packet.timestamp_ms);
        let elapsed = packet.timestamp_ms.saturating_sub(open_start);
        let should_cut = elapsed >= self.target_ms
            && match self.video_track {
                Some(vt) => packet.track_id == vt && packet.keyframe,
                None => true,
            };
        if should_cut {
            self.close_segment(shared, false)?;
            self.open = Some(OpenSegment {
                start_ms: packet.timestamp_ms,
                last_ts: packet.timestamp_ms,
                last_delta: 0,
                prev_ts: HashMap::new(),
            });
        } else if self.open.is_none() {
            self.open = Some(OpenSegment {
                start_ms: packet.timestamp_ms,
                last_ts: packet.timestamp_ms,
                last_delta: 0,
                prev_ts: HashMap::new(),
            });
        }

        let open = self.open.as_mut().ok_or_else(|| {
            anyhow::anyhow!("segment writer: open segment missing after feed guard")
        })?;
        if let Some(prev) = open.prev_ts.insert(packet.track_id, packet.timestamp_ms) {
            open.last_delta = packet.timestamp_ms.saturating_sub(prev);
        }
        open.last_ts = open.last_ts.max(packet.timestamp_ms);
        self.builder
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("segment writer: builder missing"))?
            .push_sample(
                packet.track_id,
                packet.timestamp_ms,
                packet.keyframe,
                packet.payload.clone(),
            );
        Ok(())
    }

    /// 闭合当前段：写文件 + 更新 meta + 发事件（空段静默跳过）
    fn close_segment(&mut self, shared: &JobShared, finished: bool) -> anyhow::Result<()> {
        let builder = self
            .builder
            .take()
            .ok_or_else(|| anyhow::anyhow!("segment writer: builder already taken"))?;
        let bytes = builder.finish();
        // 换新 builder（sequence 递增）
        self.seq = self.seq.wrapping_add(1).max(1);
        self.builder = Some(FragmentBuilder::new_with_sequence(self.seq));

        let Some(open) = self.open.take() else {
            return Ok(());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        let duration_ms = open
            .last_ts
            .saturating_sub(open.start_ms)
            .saturating_add(open.last_delta);
        let end_ms = open.start_ms.saturating_add(duration_ms);
        let seg_file = format!("{}_seg{:06}.m4s", self.unix_ms, self.closed);
        let path = self.session_dir.join(&seg_file);
        let mut file = std::fs::File::create(&path)?;
        file.write_all(&bytes)?;
        file.flush()?;
        drop(file);
        let nbytes = std::fs::metadata(&path)?.len();
        self.closed += 1;

        let start_ms = self.first_ts.unwrap_or(open.start_ms);
        let seg_start = open.start_ms;
        shared.write_meta(|m| {
            m.start_ms = start_ms;
            m.end_ms = end_ms;
            m.finished = finished;
            m.init_file = Some(format!("{}_init.mp4", self.unix_ms));
            m.segments.push(SegmentEntry {
                file: seg_file,
                start_ms: seg_start,
                end_ms,
                duration_ms,
                bytes: nbytes,
                keyframe: true,
            });
        })?;
        shared.fire(RecordEvent {
            stream_path: shared.stream_path.clone(),
            session_dir: shared.session_dir.clone(),
            file: path,
            plan: shared.lock_meta().plan,
            start_ms: seg_start,
            end_ms,
            duration_ms,
            bytes: nbytes,
            finished,
        });
        Ok(())
    }

    fn finish(mut self, shared: &JobShared) -> anyhow::Result<()> {
        self.close_segment(shared, true)?;
        shared.write_meta(|m| {
            m.finished = true;
            if let Some(first) = self.first_ts {
                m.start_ms = first;
            }
            m.end_ms = self.last_ts;
        })?;
        Ok(())
    }
}

/// 录制器双型分派
enum RecordWriter {
    Session(SessionWriter),
    Segment(SegmentWriter),
}

impl RecordWriter {
    fn feed(&mut self, shared: &JobShared, packet: &MediaPacket) -> anyhow::Result<()> {
        match self {
            RecordWriter::Session(w) => w.feed(packet),
            RecordWriter::Segment(w) => w.feed(shared, packet),
        }
    }

    fn finish(self, shared: &JobShared) -> anyhow::Result<()> {
        match self {
            RecordWriter::Session(w) => w.finish(shared),
            RecordWriter::Segment(w) => w.finish(shared),
        }
    }
}

// ============================================================
// VodEndpointHandler：边录边点播 HTTP 端点
// ============================================================

/// list 响应条目（meta 平铺 + 会话目录）
#[derive(serde::Serialize)]
struct TimespanView<'a> {
    /// 会话目录（相对 root，'/' 分隔；`/hls` 的 session 参数取值）
    session: &'a str,
    #[serde(flatten)]
    meta: &'a RecordingMeta,
}

/// list 响应
#[derive(serde::Serialize)]
struct TimespansResponse<'a> {
    /// 流路径
    path: &'a str,
    /// 区间列表（按 start_ms 升序）
    timespans: Vec<TimespanView<'a>>,
}

/// VOD 点播端点鉴权钩子（形态照 [`super::hub::MediaHub::play_auth`]）：
/// 入参为 play 语义 [`MediaRequest`]（protocol
/// [`MediaProtocol::Vod`]；`list`/`get` 的 path 字段取请求 `path` query
/// 参数，`hls` 无该参数时留空，url_params 携带全部 query 供钩子按
/// session 等参数自行裁决），`Err(AuthReject)` 即拒绝。
pub type VodAuthHook = Arc<
    dyn Fn(MediaRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AuthReject>> + Send>>
        + Send
        + Sync
        + 'static,
>;

/// VOD 点播端点处理器（照 [`super::hls::HlsEndpointHandler`] 的
/// handle_request 同构形态；不匹配返回 None 回落管线）：
/// - `GET {mount}/list?path={app}/{stream}[&start&end]` —— timespans
///   JSON（start/end 毫秒可选，取与窗口相交的会话）；
/// - `GET {mount}/get?path={app}/{stream}&start&duration` —— fMP4 字节
///   （Content-Type `video/mp4` 直进 `<video>`；segment 型 = init + 与
///   窗口相交的段按序拼接，session 型 = 完整文件不裁剪）；
/// - `GET {mount}/hls?session={会话目录}` —— HLS-VOD playlist
///   （`application/vnd.apple.mpegurl`）。
///
/// 可选鉴权：经 [`Self::with_auth`] 构造时，在方法与挂载路由判定后、
/// 业务处理前过 [`VodAuthHook`]，拒绝按 [`AuthReject::status`] 原样透出
/// （403 无效 / 410 过期）。
pub struct VodEndpointHandler {
    source: VodSource,
    mount: String,
    /// 可选鉴权钩子（[`Self::new`] 为 None，[`Self::with_auth`] 在位）
    auth: Option<VodAuthHook>,
}

impl VodEndpointHandler {
    /// 构造（mount 归一化：补前导 '/'、去尾 '/'；无鉴权）
    pub fn new(source: VodSource, mount: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            source,
            mount: normalize_mount(&mount.into()),
            auth: None,
        })
    }

    /// 构造带鉴权钩子的端点（钩子形态见 [`VodAuthHook`]；mount 归一化同
    /// [`Self::new`]）。
    pub fn with_auth(
        source: VodSource,
        mount: impl Into<String>,
        auth_hook: VodAuthHook,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            mount: normalize_mount(&mount.into()),
            auth: Some(auth_hook),
        })
    }

    /// 点播源
    pub fn source(&self) -> &VodSource {
        &self.source
    }

    /// 管线挂载入口：非 GET / 挂载外 / 非 list/get/hls 路由 → None 回落；
    /// 在位鉴权钩子在路由判定后、业务处理前执行（见 [`Self::with_auth`]），
    /// 未知路由不消耗鉴权直接回落
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.method != HttpMethod::GET {
            return None;
        }
        let rel = strip_mount(&self.mount, req.url_path.as_str())?;
        if !matches!(rel, "list" | "get" | "hls") {
            return None;
        }
        let params: HashMap<String, String> = req
            .url_query
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();
        if let Some(auth) = &self.auth {
            if let Err(reject) = self.check_auth(auth, &params, req).await {
                return Some(text_response(reject.reason, reject.status));
            }
        }
        Some(match rel {
            "list" => self.handle_list(&params),
            "get" => self.handle_get(&params),
            _ => self.handle_hls(&params),
        })
    }

    /// 鉴权钩子调用：play 语义 MediaRequest，path 取 `path` query 参数
    /// （`hls` 无该参数留空，钩子经 url_params 的 session 自行裁决），
    /// query 全量进 url_params、对端地址进 remote_addr。
    async fn check_auth(
        &self,
        auth: &VodAuthHook,
        params: &HashMap<String, String>,
        req: &HttpRequest,
    ) -> Result<(), AuthReject> {
        let mut mreq = MediaRequest::play(
            params.get("path").map(String::as_str).unwrap_or(""),
            MediaProtocol::Vod,
        );
        mreq.url_params = params.clone();
        mreq.remote_addr = req.client_addr;
        auth(mreq).await
    }

    /// /list：timespans JSON
    fn handle_list(&self, params: &HashMap<String, String>) -> HttpResponse {
        let Some(path) = params.get("path") else {
            return text_response("missing path param", 400);
        };
        let sessions = match self.source.sessions(path) {
            Ok(s) => s,
            Err(e) => return text_response(format!("list failed: {e}"), 500),
        };
        // 可选窗口过滤（与会话区间相交）
        let (w_start, w_end) = (
            query_u64(params, "start"),
            query_u64(params, "end"),
        );
        let matched: Vec<&SessionRecord> = sessions
            .iter()
            .filter(|s| overlaps(s.meta.start_ms, s.meta.end_ms, w_start, w_end))
            .collect();
        let body = TimespansResponse {
            path,
            timespans: matched
                .iter()
                .map(|s| TimespanView {
                    session: s.rel_dir.as_str(),
                    meta: &s.meta,
                })
                .collect(),
        };
        match serde_json::to_vec(&body) {
            Ok(json) => bytes_response(json, "application/json"),
            Err(e) => text_response(format!("json encode failed: {e}"), 500),
        }
    }

    /// /get：fMP4 字节（init + 相交段按序拼接）
    fn handle_get(&self, params: &HashMap<String, String>) -> HttpResponse {
        let Some(path) = params.get("path") else {
            return text_response("missing path param", 400);
        };
        let Some(start) = query_u64(params, "start") else {
            return text_response("missing start param", 400);
        };
        let Some(duration) = query_u64(params, "duration") else {
            return text_response("missing duration param", 400);
        };
        if duration == 0 {
            return text_response("duration must be positive", 400);
        }
        let w_end = start.saturating_add(duration);
        let sessions = match self.source.sessions(path) {
            Ok(s) => s,
            Err(e) => return text_response(format!("get failed: {e}"), 500),
        };
        let mut out = Vec::new();
        for s in &sessions {
            if !overlaps(s.meta.start_ms, s.meta.end_ms, Some(start), Some(w_end)) {
                continue;
            }
            if let Some(init) = &s.meta.init_file {
                match self.source.read_session_file(&s.rel_dir, init) {
                    Ok(bytes) => out.extend_from_slice(&bytes),
                    Err(e) => return text_response(format!("read init failed: {e}"), 500),
                }
            }
            for seg in &s.meta.segments {
                // session 型（无 init）整文件返回不裁剪；segment 型按窗
                // 口取相交段
                if s.meta.init_file.is_some()
                    && !overlaps(seg.start_ms, seg.end_ms, Some(start), Some(w_end))
                {
                    continue;
                }
                match self.source.read_session_file(&s.rel_dir, &seg.file) {
                    Ok(bytes) => out.extend_from_slice(&bytes),
                    Err(e) => return text_response(format!("read segment failed: {e}"), 500),
                }
            }
        }
        if out.is_empty() {
            return text_response("no recording for requested window", 404);
        }
        bytes_response(out, "video/mp4")
    }

    /// /hls：HLS-VOD playlist（session 参数 = list 响应的 session 字段）
    fn handle_hls(&self, params: &HashMap<String, String>) -> HttpResponse {
        let Some(session) = params.get("session") else {
            return text_response("missing session param", 400);
        };
        match self.source.session_meta(session) {
            Ok(meta) => text_content_type(meta.hls_playlist(), "application/vnd.apple.mpegurl"),
            Err(e) => text_response(format!("session not found: {e}"), 404),
        }
    }
}

/// 区间相交（start/end 为 None 表示该侧不设限）；空区间不相交
fn overlaps(item_start: u64, item_end: u64, w_start: Option<u64>, w_end: Option<u64>) -> bool {
    let end_ok = w_end.map(|e| item_start < e).unwrap_or(true);
    let start_ok = w_start.map(|s| item_end > s).unwrap_or(true);
    end_ok && start_ok
}

/// query u64 解析
fn query_u64(params: &HashMap<String, String>, key: &str) -> Option<u64> {
    params.get(key).and_then(|v| v.parse::<u64>().ok())
}

/// 挂载 path 归一化（hls 同款口径）：补前导 '/'、去尾 '/'、空归 "/"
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

/// 挂载前缀剥离（hls 同款口径）：返回挂载内相对路径；mount "/" 特例
/// 吃掉首个 '/'；"/livex" 这类前缀相似路径不误吞
fn strip_mount<'a>(mount: &str, path: &'a str) -> Option<&'a str> {
    if mount == "/" {
        return path.strip_prefix('/');
    }
    let rest = path.strip_prefix(mount)?;
    rest.strip_prefix('/')
}

/// 错误文本响应（带 CORS）
fn text_response(body: impl Into<String>, status: u16) -> HttpResponse {
    let mut res = HttpResponse::text(body);
    res.add_header("Access-Control-Allow-Origin".into(), "*".into());
    res.with_status(status)
}

/// 文本响应（指定 Content-Type + CORS）
fn text_content_type(body: impl Into<String>, content_type: &str) -> HttpResponse {
    let mut res = HttpResponse::text(body);
    res.add_header("Content-Type".into(), content_type.to_owned().into());
    res.add_header("Access-Control-Allow-Origin".into(), "*".into());
    res
}

/// 字节响应（Content-Type + CORS）
fn bytes_response(bytes: Vec<u8>, content_type: &str) -> HttpResponse {
    let mut res = HttpResponse::empty();
    res.body = HttpResponseBody::Data(bytes);
    res.add_header("Content-Type".into(), content_type.to_owned().into());
    res.add_header("Access-Control-Allow-Origin".into(), "*".into());
    res
}

// ============================================================
// 单元测试（纯函数与文本形态；端到端见 tests/test_media_vod.rs）
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 baseline 档 SPS（同 packet.rs 样例）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    #[test]
    fn template_expansion() {
        // {date}：固定 unix 毫秒 → UTC Y-m-d
        // 2026-12-04T00:00:00Z = 1796342400 秒
        let day_ms: u64 = 1_796_342_400 * 1000;
        assert_eq!(
            expand_template("{app}/{stream}/{date}", "live", "s1", day_ms),
            "live/s1/2026-12-04"
        );
        // 无占位符原样保留；未知占位符不动
        assert_eq!(expand_template("flat", "a", "b", day_ms), "flat");
        assert_eq!(
            expand_template("{app}-{stream}-{unknown}", "a", "b", day_ms),
            "a-b-{unknown}"
        );
        // 日期形态（本时刻）：10 字符、第 4/7 位 '-'
        let now = expand_template("{date}", "x", "y", unix_now_ms());
        assert_eq!(now.len(), 10);
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[7..8], "-");
        assert!(now[..4].bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn avcc_sps_pps_extraction() {
        let avcc = super::super::packet::build_avcc(SPS, PPS);
        let (sps, pps) = extract_sps_pps_from_avcc(&avcc).expect("extract");
        assert_eq!(sps, SPS);
        assert_eq!(pps, PPS);
        // 截断防 panic
        assert!(extract_sps_pps_from_avcc(&avcc[..4]).is_none());
        assert!(extract_sps_pps_from_avcc(&[]).is_none());
    }

    fn seg_entry(i: u64, start: u64, dur: u64) -> SegmentEntry {
        SegmentEntry {
            file: format!("1733_seg{i:06}.m4s"),
            start_ms: start,
            end_ms: start + dur,
            duration_ms: dur,
            bytes: 100,
            keyframe: true,
        }
    }

    #[test]
    fn hls_vod_playlist_segment_shape() {
        let meta = RecordingMeta {
            path: "live/s1".to_string(),
            plan: RecordPlan::Segment { target_secs: 6.0 },
            start_ms: 0,
            end_ms: 800,
            finished: true,
            init_file: Some("1733_init.mp4".to_string()),
            segments: vec![seg_entry(0, 0, 200), seg_entry(1, 200, 200), seg_entry(2, 400, 200)],
        };
        let text = meta.hls_playlist();
        assert!(text.starts_with("#EXTM3U\n"));
        assert!(text.contains("#EXT-X-VERSION:7\n"));
        assert!(text.contains("#EXT-X-TARGETDURATION:1\n"), "200ms → ceil 1s");
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
        assert!(text.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(text.contains("#EXT-X-MAP:URI=\"1733_init.mp4\"\n"));
        assert!(text.contains("#EXTINF:0.200,\n1733_seg000000.m4s\n"));
        assert!(text.contains("#EXTINF:0.200,\n1733_seg000001.m4s\n"));
        assert!(text.contains("#EXT-X-ENDLIST\n"));
        // 段 URI 与 meta 分段文件一一对应
        for seg in &meta.segments {
            assert!(text.contains(&seg.file));
        }
    }

    #[test]
    fn hls_vod_playlist_session_shape() {
        // session 型：无 MAP，单 EXTINF + 完整文件 + ENDLIST
        let meta = RecordingMeta {
            path: "live/s1".to_string(),
            plan: RecordPlan::Session,
            start_ms: 0,
            end_ms: 400,
            finished: true,
            init_file: None,
            segments: vec![SegmentEntry {
                file: "1733.mp4".to_string(),
                start_ms: 0,
                end_ms: 400,
                duration_ms: 400,
                bytes: 4096,
                keyframe: true,
            }],
        };
        let text = meta.hls_playlist();
        assert!(!text.contains("EXT-X-MAP"), "session 型无独立 init");
        assert!(text.contains("#EXTINF:0.400,\n1733.mp4\n"));
        assert!(text.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(text.contains("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn record_plan_serde_roundtrip() {
        let json = serde_json::to_string(&RecordPlan::Session).expect("ser");
        assert_eq!(json, "\"Session\"");
        let back: RecordPlan = serde_json::from_str(&json).expect("de");
        assert_eq!(back, RecordPlan::Session);
        let json = serde_json::to_string(&RecordPlan::Segment { target_secs: 6.5 }).expect("ser");
        let back: RecordPlan = serde_json::from_str(&json).expect("de");
        assert_eq!(back, RecordPlan::Segment { target_secs: 6.5 });
    }

    #[test]
    fn overlap_window_semantics() {
        // [0,200) 与 [200,400)：端点相接不算相交
        assert!(overlaps(0, 200, Some(0), Some(200)));
        assert!(!overlaps(200, 400, Some(0), Some(200)));
        assert!(overlaps(199, 400, Some(0), Some(200)));
        // 单侧不设限：窗口 (-inf,500) 含 [0,100)、不含 [1000,2000)
        assert!(overlaps(0, 100, None, Some(500)));
        assert!(!overlaps(1000, 2000, None, Some(500)));
        // 窗口 (50,+inf) 含 [0,100)（尾相交）
        assert!(overlaps(0, 100, Some(50), None));
    }

    #[test]
    fn sanitize_rejects_traversal() {
        assert!(sanitize_rel("live/s1/2026-01-01").is_some());
        assert!(sanitize_rel("a/../../etc").is_none());
        assert!(sanitize_rel("a/./b").is_none());
        assert!(sanitize_rel("a\\b").is_none());
        assert!(sanitize_rel("").is_none());
    }

    #[test]
    fn mount_helpers() {
        assert_eq!(normalize_mount("vod/"), "/vod");
        assert_eq!(normalize_mount(""), "/");
        assert_eq!(strip_mount("/vod", "/vod/list"), Some("list"));
        assert_eq!(strip_mount("/vod", "/vodx/list"), None);
        assert_eq!(strip_mount("/", "/list"), Some("list"));
    }
}
