//! HLS 拉流客户端（feature = "hls"，RFC 8216）。
//!
//! 定位：HTTP Live Streaming 拉流面——master playlist 解析与 variant 选择
//! （缺省选带宽最高，[`HlsClient::with_variant_selector`] 可自定义钩子）、
//! VOD（含 EXT-X-ENDLIST）顺序下载全部 segment 与 LIVE（无 ENDLIST）
//! 滚动窗口跟随（按 target duration / 可配除数 sleep 后 reload，Media
//! Sequence Number 单调去重）、EXT-X-BYTERANGE 分段按 Range 头请求、
//! reload 404/410 回退初始入口 URL、reload 连续失败超限后 session 结束。
//!
//! 不支持 AES-128/SAMPLE-AES 解密：EXT-X-KEY 只透传元信息（[`KeyInfo`]），
//! segment body 原样返回，由调用方自行解密。
//!
//! 入口：[`HlsClient::new`]（构造入 URL）→ [`HlsClient::start`] 得
//! [`HlsSession`] → [`HlsSession::next_segment`] 逐段拉取，或
//! [`HlsSession::get_streaming`] 把全部 segment 字节按序合成一条流；
//! [`HlsSession::segments`] 为只读元数据快照（不下载 body）。
//! 底层请求复用 h1 [`Session`]（连接复用/自动解压/重定向），playlist
//! 解析用 m3u8_rs；解析字段缺失按 RFC 缺省容忍（EXT-X-TARGETDURATION
//! 缺席时取 segment 时长上取整）。Content-Type 不强校验。

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use m3u8_rs::{MediaPlaylist, MediaSegment, Playlist};

use super::format_host_header_value;
use super::resolve_redirect_url;
use super::Session;
use crate::{Headers, HttpMethod};

/// 变体流选择钩子：入参为按 master playlist 顺序整理的变体列表，
/// 返回选中下标（越界即报错）
pub type VariantSelector = Arc<dyn Fn(&[VariantInfo]) -> usize + Send + Sync>;

/// master playlist 中的一个变体流信息（供选择钩子决策）
#[derive(Debug, Clone, PartialEq)]
pub struct VariantInfo {
    /// playlist 内原始 URI（可能为相对路径）
    pub uri: String,
    /// 基于 master URL 解析后的绝对 URL
    pub url: String,
    /// BANDWIDTH（峰值带宽，bps）
    pub bandwidth: u64,
    /// AVERAGE-BANDWIDTH（服务端宣告时存在）
    pub average_bandwidth: Option<u64>,
    /// CODECS
    pub codecs: Option<String>,
    /// RESOLUTION（"宽x高"）
    pub resolution: Option<String>,
}

/// EXT-X-KEY 元信息透传（本客户端不做解密）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// 加密方法（"AES-128" / "SAMPLE-AES" / 其它自定义串）
    pub method: String,
    /// 密钥获取地址（未解析为绝对 URL，保持 playlist 原文）
    pub uri: Option<String>,
    /// IV（十六进制串原文）
    pub iv: Option<String>,
}

impl KeyInfo {
    fn from_raw(key: &m3u8_rs::Key) -> Self {
        Self {
            method: key.method.to_string(),
            uri: key.uri.clone(),
            iv: key.iv.clone(),
        }
    }
}

/// 媒体片段元数据快照条目（[`HlsSession::segments`] 产出，不下载 body）
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentMeta {
    /// 解析后的绝对 URL
    pub url: String,
    /// EXTINF 时长（秒）
    pub duration_secs: f32,
    /// 全局媒体序号（EXT-X-MEDIA-SEQUENCE + 段内偏移）
    pub sequence: u64,
    /// 是否处于加密状态（含 EXT-X-KEY 的 RFC 继承语义）
    pub encrypted: bool,
    /// EXTINF 标题
    pub title: Option<String>,
    /// 段前带 EXT-X-DISCONTINUITY
    pub discontinuity: bool,
}

/// 单个媒体片段（含已下载的 body）
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentData {
    /// 解析后的绝对 URL
    pub url: String,
    /// 已应用的字节区间（offset, length）；None = 非 BYTERANGE 段
    pub byte_range: Option<(u64, u64)>,
    /// EXTINF 时长（秒）
    pub duration_secs: f32,
    /// EXTINF 标题
    pub title: Option<String>,
    /// 段前带 EXT-X-DISCONTINUITY
    pub discontinuity: bool,
    /// 生效的 EXT-X-KEY 元信息（含 RFC"持续到下一个 EXT-X-KEY"继承）；
    /// None = 未加密
    pub key: Option<KeyInfo>,
    /// segment body（BYTERANGE 段为区间内字节）
    pub data: Vec<u8>,
}

/// 相对 URI 解析为绝对 URL（基于 playlist URL）：绝对 URL 直用；绝对路径
/// 拼 authority；相对路径按基准路径目录合并并消解 "."/".." 点段
fn absolutize(base: &str, uri: &str) -> anyhow::Result<String> {
    if uri.contains("://") {
        return Ok(uri.to_string());
    }
    let parsed = base
        .parse::<http::Uri>()
        .map_err(|e| anyhow!("invalid playlist url {base:?}: {e}"))?;
    let scheme = parsed.scheme_str().unwrap_or("http");
    let host = parsed
        .host()
        .ok_or_else(|| anyhow!("playlist url missing host: {base:?}"))?;
    let port = parsed.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    let authority = format_host_header_value(host, port, scheme == "https");
    Ok(resolve_redirect_url(uri, scheme, &authority, parsed.path()))
}

/// m3u8 字节解析（master / media 自适应）
fn parse_playlist_bytes(bytes: &[u8]) -> anyhow::Result<Playlist> {
    m3u8_rs::parse_playlist_res(bytes)
        .map_err(|e| anyhow!("m3u8 parse failed: {e:?}"))
}

/// m3u8 字节解析为 media playlist（master 即报错）
fn parse_media_bytes(bytes: &[u8], url: &str) -> anyhow::Result<MediaPlaylist> {
    match parse_playlist_bytes(bytes)? {
        Playlist::MediaPlaylist(pl) => Ok(pl),
        Playlist::MasterPlaylist(_) => {
            anyhow::bail!("expected media playlist at {url}, got master playlist")
        }
    }
}

/// 收集 master playlist 中可用变体（剔除 I-FRAME 流与空 URI 项），
/// URI 按 master URL 解析为绝对 URL
fn variant_infos(master: &m3u8_rs::MasterPlaylist, base: &str) -> anyhow::Result<Vec<VariantInfo>> {
    let mut infos = Vec::new();
    for variant in &master.variants {
        if variant.is_i_frame || variant.uri.is_empty() {
            continue;
        }
        infos.push(VariantInfo {
            url: absolutize(base, &variant.uri)?,
            uri: variant.uri.clone(),
            bandwidth: variant.bandwidth,
            average_bandwidth: variant.average_bandwidth,
            codecs: variant.codecs.clone(),
            resolution: variant.resolution.as_ref().map(ToString::to_string),
        });
    }
    Ok(infos)
}

/// 缺省变体选择：带宽最高者优先（平局按平均带宽）
fn default_variant_index(infos: &[VariantInfo]) -> usize {
    infos
        .iter()
        .enumerate()
        .max_by_key(|(_, v)| (v.bandwidth, v.average_bandwidth.unwrap_or(0)))
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// 变体选择共用入口（start 与 reload 404/410 恢复两处共用）：应用自定义
/// 钩子（越界报错）或缺省最高带宽，返回选中变体的绝对 URL
fn select_variant_url(
    selector: &Option<VariantSelector>,
    master: &m3u8_rs::MasterPlaylist,
    base: &str,
) -> anyhow::Result<String> {
    let infos = variant_infos(master, base)?;
    anyhow::ensure!(
        !infos.is_empty(),
        "master playlist at {base} has no usable variant"
    );
    let index = match selector {
        Some(selector) => {
            let index = selector(&infos);
            anyhow::ensure!(
                index < infos.len(),
                "variant selector returned index {index} out of range ({})",
                infos.len()
            );
            index
        }
        None => default_variant_index(&infos),
    };
    Ok(infos[index].url.clone())
}

/// LIVE 轮询间隔：EXT-X-TARGETDURATION / poll_divisor；TARGETDURATION 缺席
/// 按 RFC 缺省容忍取 segment 时长上取整（仍无段则 2s 兜底），间隔下限
/// 100ms 防忙轮询
fn poll_interval(playlist: &MediaPlaylist, poll_divisor: u32) -> Duration {
    let target = if playlist.target_duration > 0 {
        playlist.target_duration
    } else {
        let max_secs = playlist
            .segments
            .iter()
            .map(|s| s.duration as f64)
            .fold(0.0_f64, f64::max);
        if max_secs > 0.0 {
            max_secs.ceil() as u64
        } else {
            2
        }
    };
    let secs = target as f64 / poll_divisor.max(1) as f64;
    Duration::from_secs_f64(secs.max(0.1))
}

/// 单次 GET（复用会话连接）：可选 Range 头，返回 (状态码, body 字节)
async fn fetch_once(
    sess: &mut Session,
    url: &str,
    range: Option<&str>,
) -> anyhow::Result<(u16, Vec<u8>)> {
    let mut req = sess.new_request(HttpMethod::GET, url).await?;
    if let Some(range) = range {
        req.apply_header(Headers::Custom(("Range".to_string(), range.to_string())));
    }
    let mut res = sess.do_request(req).await?;
    let body = res.body.data().await.to_vec();
    Ok((res.http_code, body))
}

/// 带重试 GET：仅传输层失败（超时/连接失败等）按策略重试；HTTP 状态码
/// 错误不重试（那是服务端的确定性答复）。默认 retry_max = 1 即不重试。
/// 失败后清空会话连接强制重连（中途失败的流状态不可信）。
async fn fetch_with_retry(
    sess: &mut Session,
    url: &str,
    range: Option<&str>,
    retry_max: u32,
    backoff: Duration,
) -> anyhow::Result<(u16, Vec<u8>)> {
    let mut attempt = 1u32;
    loop {
        match fetch_once(sess, url, range).await {
            Ok(pair) => return Ok(pair),
            Err(_) if attempt < retry_max => {
                attempt += 1;
                sess.sess_impl = None;
                if !backoff.is_zero() {
                    tokio::time::sleep(backoff).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn status_ok(code: u16) -> bool {
    (200..300).contains(&code)
}

/// 识别落入 unknown_tags 的 `#EXT-X-KEY:METHOD=NONE`：m3u8-rs 6.0.1 对该
/// 形态（无 IV）的 IV 校验逻辑反转致 key 解析失败，整行走 Unknown 兜底；
/// 在此识别恢复 RFC 8216 的显式清密语义
fn explicit_none_key(segment: &MediaSegment) -> bool {
    segment.unknown_tags.iter().any(|tag| {
        // m3u8-rs 的 ExtTag.tag 不含 "#EXT-" 前缀（"X-KEY" 形态），
        // 兼容带前缀的极端形态
        let name = tag.tag.strip_prefix("EXT-").unwrap_or(&tag.tag);
        name.eq_ignore_ascii_case("X-KEY")
            && tag
                .rest
                .as_deref()
                .unwrap_or("")
                .split(',')
                .any(|attr| attr.trim().eq_ignore_ascii_case("METHOD=NONE"))
    })
}

/// HLS 客户端入口：持有目标 URL 与拉流策略，经 [`HlsClient::start`] 换取
/// 播放会话 [`HlsSession`]
pub struct HlsClient {
    url: String,
    variant_selector: Option<VariantSelector>,
    retry_max: u32,
    retry_backoff: Duration,
    reload_fail_max: u32,
    poll_divisor: u32,
}

impl HlsClient {
    /// 以 playlist URL（master 或 media 均可）构造
    pub fn new(url: impl Into<String>) -> anyhow::Result<Self> {
        let url = url.into();
        let uri = url
            .parse::<http::Uri>()
            .map_err(|e| anyhow!("invalid hls url '{url}': {e}"))?;
        if uri.scheme_str().is_none() || uri.host().is_none() {
            anyhow::bail!("hls url must be absolute (scheme://host/path)");
        }
        Ok(Self {
            url,
            variant_selector: None,
            retry_max: 1,
            retry_backoff: Duration::from_millis(200),
            reload_fail_max: 3,
            poll_divisor: 2,
        })
    }

    /// 自定义 master playlist 变体选择钩子（缺省选带宽最高）
    pub fn with_variant_selector(mut self, selector: VariantSelector) -> Self {
        self.variant_selector = Some(selector);
        self
    }

    /// 请求传输失败重试策略：`max_attempts` 为总尝试次数（默认 1 = 不重试），
    /// 每次重试间隔 `backoff_ms` 毫秒
    pub fn with_retry(mut self, max_attempts: u32, backoff_ms: u64) -> Self {
        self.retry_max = max_attempts.max(1);
        self.retry_backoff = Duration::from_millis(backoff_ms);
        self
    }

    /// LIVE reload 连续失败上限（默认 3）：连续失败达到该次数后 session 结束
    pub fn with_reload_fail_max(mut self, n: u32) -> Self {
        self.reload_fail_max = n.max(1);
        self
    }

    /// LIVE 轮询间隔除数：每轮 sleep EXT-X-TARGETDURATION / 除数（默认 2）
    pub fn with_poll_divisor(mut self, divisor: u32) -> Self {
        self.poll_divisor = divisor.max(1);
        self
    }

    /// 拉取入口 playlist 并解析：master → 选变体 → 换取 media playlist；
    /// media 直接进入播放。返回播放会话。
    pub async fn start(self) -> anyhow::Result<HlsSession> {
        let mut sess = Session::new();
        let entry_url = self.url.clone();
        let (code, bytes) = fetch_with_retry(
            &mut sess,
            &entry_url,
            None,
            self.retry_max,
            self.retry_backoff,
        )
        .await?;
        anyhow::ensure!(
            status_ok(code),
            "playlist fetch {entry_url} returned status {code}"
        );
        // 入口已是 media playlist 时直接复用本次响应，不重复拉取
        let (media, playlist_url) = match parse_playlist_bytes(&bytes)? {
            Playlist::MediaPlaylist(pl) => (pl, entry_url.clone()),
            Playlist::MasterPlaylist(master) => {
                let playlist_url =
                    select_variant_url(&self.variant_selector, &master, &entry_url)?;
                let (code, bytes) = fetch_with_retry(
                    &mut sess,
                    &playlist_url,
                    None,
                    self.retry_max,
                    self.retry_backoff,
                )
                .await?;
                anyhow::ensure!(
                    status_ok(code),
                    "media playlist fetch {playlist_url} returned status {code}"
                );
                (parse_media_bytes(&bytes, &playlist_url)?, playlist_url)
            }
        };
        let live = !media.end_list;
        let next_seq = media.media_sequence;
        Ok(HlsSession {
            sess,
            entry_url,
            playlist_url,
            playlist: media,
            live,
            next_seq,
            effective_key: None,
            last_range_end: None,
            reload_failures: 0,
            variant_selector: self.variant_selector,
            retry_max: self.retry_max,
            retry_backoff: self.retry_backoff,
            reload_fail_max: self.reload_fail_max,
            poll_divisor: self.poll_divisor,
        })
    }
}

/// HLS 播放会话：驱动 VOD 顺序下载或 LIVE 滚动跟随，逐段产出
/// [`SegmentData`]
pub struct HlsSession {
    sess: Session,
    /// 初始入口 URL（master 或 media）；reload 404/410 时的回退目标
    entry_url: String,
    /// 当前 media playlist URL（master 场景为选中的变体 URL）
    playlist_url: String,
    /// 当前 playlist 快照
    playlist: MediaPlaylist,
    /// LIVE 模式（playlist 无 EXT-X-ENDLIST）；reload 到 ENDLIST 后转 false
    live: bool,
    /// 下一个待产出 segment 的媒体序号（Media Sequence 去重游标）
    next_seq: u64,
    /// 生效中的加密 key 继承态
    effective_key: Option<KeyInfo>,
    /// BYTERANGE 偏移继承链：最近一次 (URI, 区间末尾)
    last_range_end: Option<(String, u64)>,
    /// reload 连续失败计数
    reload_failures: u32,
    variant_selector: Option<VariantSelector>,
    retry_max: u32,
    retry_backoff: Duration,
    reload_fail_max: u32,
    poll_divisor: u32,
}

impl HlsSession {
    /// 当前 media playlist URL（master 场景为选中的变体 URL）
    pub fn playlist_url(&self) -> &str {
        &self.playlist_url
    }

    /// 是否处于 LIVE 跟随模式（playlist 无 EXT-X-ENDLIST）
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// 产出下一个媒体片段（VOD 顺序遍历到 EXT-X-ENDLIST 结束；LIVE 按滚动
    /// 窗口跟随，Media Sequence 单调去重）。返回 None 表示 session 结束：
    /// VOD 播完、LIVE reload 连续失败超限、或 segment 下载终局失败。
    /// 下载/重载过程中的错误不外抛（以 None 收敛为流结束语义）。
    pub async fn next_segment(&mut self) -> Option<SegmentData> {
        loop {
            let index = self
                .next_seq
                .checked_sub(self.playlist.media_sequence)
                .map(|offset| offset as usize);
            if let Some(index) = index {
                if index < self.playlist.segments.len() {
                    let segment = self.playlist.segments[index].clone();
                    match self.download_segment(&segment).await {
                        Ok(data) => {
                            self.next_seq += 1;
                            return Some(data);
                        }
                        // 下载终局失败（含重试耗尽）：session 结束
                        Err(_) => return None,
                    }
                }
            }
            if !self.live {
                return None;
            }
            if !self.reload().await {
                return None;
            }
        }
    }

    /// 便利快照：重新拉取当前 media playlist 并解析为元数据列表
    /// （url/duration/sequence/是否加密等），不下载 segment body。
    /// 不影响 next_segment 的取段游标。
    pub async fn segments(&mut self) -> anyhow::Result<Vec<SegmentMeta>> {
        let url = self.playlist_url.clone();
        let (code, bytes) = fetch_with_retry(
            &mut self.sess,
            &url,
            None,
            self.retry_max,
            self.retry_backoff,
        )
        .await?;
        anyhow::ensure!(
            status_ok(code),
            "playlist fetch {url} returned status {code}"
        );
        let playlist = parse_media_bytes(&bytes, &url)?;
        let mut metas = Vec::with_capacity(playlist.segments.len());
        let mut effective_key: Option<KeyInfo> = None;
        for (offset, segment) in playlist.segments.iter().enumerate() {
            if let Some(key) = &segment.key {
                // m3u8_rs 每 URI 后重置 key 字段，RFC"持续到下一个
                // EXT-X-KEY"继承语义在此补回；METHOD=NONE 显式清密
                effective_key = if key.method == m3u8_rs::KeyMethod::None {
                    None
                } else {
                    Some(KeyInfo::from_raw(key))
                };
            } else if explicit_none_key(segment) {
                effective_key = None;
            }
            metas.push(SegmentMeta {
                url: absolutize(&url, &segment.uri)?,
                duration_secs: segment.duration,
                sequence: playlist.media_sequence + offset as u64,
                encrypted: effective_key.is_some(),
                title: segment.title.clone(),
                discontinuity: segment.discontinuity,
            });
        }
        Ok(metas)
    }

    /// 批量形态：把后续全部 segment 字节按序推成一条流（与
    /// `HttpResponseBody::Stream` 同构的 `Receiver<Vec<u8>>`，整段一块）。
    /// 后台任务驱动 [`HlsSession::next_segment`] 直到 session 结束；
    /// 消费方 drop receiver 后任务自然退出。
    pub async fn get_streaming(mut self) -> anyhow::Result<tokio::sync::mpsc::Receiver<Vec<u8>>> {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(segment) = self.next_segment().await {
                if tx.send(segment.data).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    /// 下载单个 segment 并组装 SegmentData（BYTERANGE 用 Range 头请求，
    /// key 元信息透传不做解密）
    async fn download_segment(&mut self, segment: &MediaSegment) -> anyhow::Result<SegmentData> {
        let url = absolutize(&self.playlist_url, &segment.uri)?;
        let mut range_header = None;
        let mut byte_range = None;
        if let Some(range) = &segment.byte_range {
            // RFC 8216：offset 缺省继承同一资源前一段的区间末尾
            let offset = match range.offset {
                Some(offset) => offset,
                None => match &self.last_range_end {
                    Some((uri, end)) if uri == &segment.uri => *end,
                    _ => 0,
                },
            };
            let last_byte = offset.saturating_add(range.length.saturating_sub(1));
            range_header = Some(format!("bytes={offset}-{last_byte}"));
            byte_range = Some((offset, range.length));
            self.last_range_end = Some((segment.uri.clone(), offset.saturating_add(range.length)));
        }
        let key = match (&segment.key, explicit_none_key(segment)) {
            (Some(raw), _) => {
                let info = KeyInfo::from_raw(raw);
                self.effective_key = if raw.method == m3u8_rs::KeyMethod::None {
                    None
                } else {
                    Some(info.clone())
                };
                Some(info)
            }
            // 解析失败落 unknown_tags 的 METHOD=NONE：显式清密
            (None, true) => {
                self.effective_key = None;
                None
            }
            (None, false) => self.effective_key.clone(),
        };
        let data = self
            .fetch_segment_data(&url, range_header.as_deref())
            .await?;
        Ok(SegmentData {
            url,
            byte_range,
            duration_secs: segment.duration,
            title: segment.title.clone(),
            discontinuity: segment.discontinuity,
            key,
            data,
        })
    }

    async fn fetch_segment_data(&mut self, url: &str, range: Option<&str>) -> anyhow::Result<Vec<u8>> {
        let (code, data) = fetch_with_retry(
            &mut self.sess,
            url,
            range,
            self.retry_max,
            self.retry_backoff,
        )
        .await?;
        anyhow::ensure!(
            status_ok(code),
            "segment fetch {url} returned status {code}"
        );
        Ok(data)
    }

    /// LIVE 窗口耗尽后的一轮 playlist 重载：先按轮询间隔 sleep，再拉新
    /// playlist；成功返回 true 并应用新窗口，连续失败超限返回 false。
    async fn reload(&mut self) -> bool {
        let wait = poll_interval(&self.playlist, self.poll_divisor);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        match self.try_reload_media().await {
            Ok(playlist) => {
                self.reload_failures = 0;
                self.apply_media_playlist(playlist);
                true
            }
            Err(_) => {
                self.reload_failures += 1;
                self.reload_failures < self.reload_fail_max
            }
        }
    }

    /// 一轮重载：常规拉当前 playlist；404/410（滚动窗口 URL 失效）时回退
    /// 初始入口 URL 重试（重新 master→variant 解析）；其余状态码即失败
    async fn try_reload_media(&mut self) -> anyhow::Result<MediaPlaylist> {
        let url = self.playlist_url.clone();
        let (code, bytes) = fetch_with_retry(
            &mut self.sess,
            &url,
            None,
            self.retry_max,
            self.retry_backoff,
        )
        .await?;
        if status_ok(code) {
            return parse_media_bytes(&bytes, &url);
        }
        if matches!(code, 404 | 410) {
            let (entry_code, entry_bytes) = fetch_with_retry(
                &mut self.sess,
                &self.entry_url,
                None,
                self.retry_max,
                self.retry_backoff,
            )
            .await?;
            anyhow::ensure!(
                status_ok(entry_code),
                "entry url retry {code} -> {entry_code}"
            );
            return match parse_playlist_bytes(&entry_bytes)? {
                Playlist::MediaPlaylist(playlist) => {
                    self.playlist_url = self.entry_url.clone();
                    Ok(playlist)
                }
                Playlist::MasterPlaylist(master) => {
                    let selected =
                        select_variant_url(&self.variant_selector, &master, &self.entry_url)?;
                    let (selected_code, selected_bytes) = fetch_with_retry(
                        &mut self.sess,
                        &selected,
                        None,
                        self.retry_max,
                        self.retry_backoff,
                    )
                    .await?;
                    anyhow::ensure!(
                        status_ok(selected_code),
                        "recovered media playlist fetch {selected} returned status {selected_code}"
                    );
                    let playlist = parse_media_bytes(&selected_bytes, &selected)?;
                    self.playlist_url = selected;
                    Ok(playlist)
                }
            };
        }
        anyhow::bail!("playlist reload {url} returned status {code}")
    }

    /// 应用新拉取的 media playlist：ENDLIST 出现即转 VOD 收尾；服务端窗口
    /// 越过本地游标（MEDIA-SEQUENCE 已大于待取序号）时对齐新窗口——缺段
    /// 永不再回窗口，等待无意义；EXT-X-DISCONTINUITY（编码流重启）出现时
    /// 按规范重置去重计数。Media Sequence 游标只进不退，保证已产出序号
    /// 不会被重复拉取。
    fn apply_media_playlist(&mut self, playlist: MediaPlaylist) {
        if playlist.end_list {
            self.live = false;
        }
        if playlist.media_sequence > self.next_seq {
            self.next_seq = playlist.media_sequence;
        }
        self.playlist = playlist;
    }
}
