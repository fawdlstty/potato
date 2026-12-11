//! 流媒体总线（StreamHub）：path（"app/stream"）为键的流表，发布/观看
//! 与协议解耦。
//!
//! 总线形态（进程单例）：[`MediaHub`] 不进公开 API，同进程经 [`bus()`]
//! 取用同一实例（MediaMTX 一进程一总线模型）——同进程 RtmpServer /
//! RtspServer / #[http_live] 等挂载与 push!/push 自动同总线互通。推流参数
//! （鉴权钩子 / webhook / 断连窗口 / GOP cache 覆盖）不设总线级设置面，
//! 全部随发布请求（[`MediaRequest`]）逐流标注。
//!
//! 红线：不起后台线程/任务——断连窗口与 webhook kick_at 到期都在「任何
//! hub 操作触达 entry」时惰性清理；send 热路径一次锁定完成统计 + GOP +
//! 逐订阅者分发；订阅者通道满即断开，不阻塞发布者。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::auth::{unix_now_ms, AuthHook, AuthReject, MediaProtocol, MediaRequest};
use super::gop::GopCache;
use super::packet::{CodecConfig, MediaPacket, TrackInfo, TrackKind};
use super::track::TrackTable;

/// 订阅者通道容量（慢消费者灌满即断开）
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 4096;
/// 默认 GOP cache 开启（单流可经 `MediaRequest::gop_cache` 覆盖）
const DEFAULT_GOP_ENABLED: bool = true;
/// 默认 GOP cache 帧数上限
const DEFAULT_GOP_MAX_FRAMES: usize = 2500;
/// on_publish webhook 超时
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// webhook 响应体上限
const WEBHOOK_MAX_RESPONSE: usize = 64 * 1024;

/// 进程媒体总线单例（OnceLock；同进程全部媒体协议共用）
static BUS: OnceLock<MediaHub> = OnceLock::new();

/// 取进程媒体总线（首触达即惰性构造，之后全进程同一实例）
pub(crate) fn bus() -> MediaHub {
    BUS.get_or_init(MediaHub::new).clone()
}

/// 流内可变状态（由 [`StreamEntry`] 的 Mutex 保护）
struct EntryState {
    /// 活跃发布者在位（Publisher 句柄存在且未显式下线）
    publisher_alive: bool,
    /// 发布者协议（Display 进 StreamInfo；窗口期保留旧值）
    protocol: Option<MediaProtocol>,
    /// 轨道表（断连窗口内保留，重推复用）
    tracks: TrackTable,
    /// GOP 缓存
    gop: GopCache,
    /// 订阅者集合（通道 sender；移除即断开该订阅者）
    subscribers: Vec<SubscriberHandle>,
    /// 配置版本（同 codec 重注册 add_track 时 bump，端点侧据此重发配置帧）
    config_version: u64,
    /// 累计包数
    total_packets: u64,
    /// 累计字节数
    total_bytes: u64,
    /// entry 创建时刻（unix 毫秒）
    created_at_ms: u64,
    /// 发布者下线时刻（断连窗口起点；None = 发布中）
    offline_at: Option<Instant>,
    /// webhook 下发的 kick_at（unix 毫秒），到期自动断发布者
    kick_at_ms: Option<u64>,
    /// 断连窗口时长（建 entry 时随发布请求标注，Drop 同步路径可读）
    continue_push_ms: u64,
    /// 推流鉴权钩子（随发布请求标注，随流存续；窗口内重推缺省时沿用）
    publish_hook: Option<AuthHook>,
    /// 拉流鉴权钩子（随发布请求标注，随流存续）
    play_hook: Option<AuthHook>,
    /// on_publish webhook URL（随发布请求标注，随流存续）
    webhook_url: Option<String>,
}

/// 流条目：一个 path 一条
struct StreamEntry {
    path: String,
    state: Mutex<EntryState>,
}

impl StreamEntry {
    /// 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的表操作）
    fn lock(&self) -> std::sync::MutexGuard<'_, EntryState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// 订阅者登记项
struct SubscriberHandle {
    tx: mpsc::Sender<MediaPacket>,
}

/// hub 内部共享态（无进程级设置面：推流参数全部随 [`MediaRequest`]
/// 逐流标注）
struct HubInner {
    /// path -> 流条目
    streams: Mutex<HashMap<String, Arc<StreamEntry>>>,
    /// 订阅者 id 分配器
    next_subscriber_id: AtomicU64,
}

/// 流媒体总线：path("app/stream") -> StreamEntry{发布者, 轨道表, GOP
/// cache, 订阅者集}。结构体本身 Clone（内含 Arc，全部 clone 共享同一
/// 流表）。不进公开 API：外部统一经进程单例（[`bus()`]，同 crate 内）
/// 或 crate 根的 [`push`](crate::push) / [`media::subscribe`](super)
/// 等自由函数使用。
pub(crate) struct MediaHub {
    inner: Arc<HubInner>,
}

impl Clone for MediaHub {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl Default for MediaHub {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaHub {
    /// 构造（默认 GOP cache 开启、上限 2500 帧、断连窗口 0、无鉴权钩子；
    /// 推流参数全部随发布请求标注，无 builder 设置面）
    pub fn new() -> Self {
        Self {
            inner: Arc::new(HubInner {
                streams: Mutex::new(HashMap::new()),
                next_subscriber_id: AtomicU64::new(1),
            }),
        }
    }

    /// 锁毒化时取回内部数据继续工作
    fn lock_streams(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<StreamEntry>>> {
        self.inner
            .streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 惰性清理：到期断连窗口的空 entry 移除、kick_at 到期的流整流下线。
    /// 所有 hub 操作（push/subscribe/streams/kick/path_exists）触达前调用。
    /// 断连窗口为逐流参数（随发布请求标注），各自结算。
    fn sweep(&self) {
        let now = Instant::now();
        let now_ms = unix_now_ms();
        self.lock_streams().retain(|_, entry| {
            let mut st = entry.lock();
            // webhook kick_at 到期：断发布者 = 流下线（订阅者通道全关）
            if let Some(kick) = st.kick_at_ms {
                if now_ms >= kick {
                    st.subscribers.clear();
                    st.publisher_alive = false;
                    return false;
                }
            }
            if st.publisher_alive {
                st.offline_at = None;
                return true;
            }
            let Some(offline_at) = st.offline_at else {
                // 无发布者也无窗口起点：空壳（如窗口 0 时 Drop 登记前的残留），删
                return false;
            };
            let window = st.continue_push_ms;
            !(window == 0 || now.duration_since(offline_at) >= Duration::from_millis(window))
        });
    }

    /// 发布：过推流鉴权钩子（先）→ 过 on_publish webhook（后）→ 建/复用
    /// entry。鉴权钩子与 webhook 取本次请求标注（缺省沿用 entry 既有流级
    /// 设置——断连窗口内重推可不重复携带），命中后随本次请求更新 entry。
    ///
    /// 断连续推窗口内重推：保留轨道表与全部订阅者（发布者需重新
    /// add_track，同 codec 替换 config），GOP 缓存清空（旧发布者的回放段
    /// 不再衔接）。同 path 已有活跃发布者 → Err(403 "path already
    /// publishing")。
    pub async fn push(&self, req: &MediaRequest) -> Result<Publisher, AuthReject> {
        self.sweep();
        // 鉴权钩子在前（本次请求标注优先，缺省沿用 entry 既有流级设置；
        // await 期间不持锁，只借 Arc 克隆）
        let publish_hook = {
            let existing = self.lock_streams().get(&req.path).cloned();
            let stored = existing.as_ref().map(|e| e.lock().publish_hook.clone());
            req.publish_auth.clone().or(stored.flatten())
        };
        if let Some(hook) = publish_hook {
            hook(req.clone()).await?;
        }
        // webhook 在后（None = 未标注且既有流级也无，跳过）
        let webhook_url = {
            let existing = self.lock_streams().get(&req.path).cloned();
            let stored = existing.as_ref().map(|e| e.lock().webhook_url.clone());
            req.on_publish_webhook.clone().or(stored.flatten())
        };
        let kick_at_ms = match &webhook_url {
            Some(url) => call_on_publish_webhook(url, req).await?,
            None => None,
        };

        let gop_enabled = req.gop_cache.unwrap_or(DEFAULT_GOP_ENABLED);
        let gop_max_frames = DEFAULT_GOP_MAX_FRAMES;
        let continue_push_ms = req.continue_push_ms.unwrap_or(0);

        let entry = {
            let mut streams = self.lock_streams();
            if let Some(existing) = streams.get(&req.path) {
                let mut st = existing.lock();
                if st.publisher_alive {
                    return Err(AuthReject::forbidden("path already publishing"));
                }
                // 断连窗口内重推：保留轨道表与订阅者，清旧 GOP，重挂发布者；
                // 本次请求有标注的流级参数（窗口/钩子/webhook）随推更新
                st.publisher_alive = true;
                st.protocol = Some(req.protocol);
                st.offline_at = None;
                st.kick_at_ms = kick_at_ms;
                st.gop = GopCache::new(gop_enabled, gop_max_frames);
                if let Some(ms) = req.continue_push_ms {
                    st.continue_push_ms = ms;
                }
                if req.publish_auth.is_some() {
                    st.publish_hook = req.publish_auth.clone();
                }
                if req.play_auth.is_some() {
                    st.play_hook = req.play_auth.clone();
                }
                if req.on_publish_webhook.is_some() {
                    st.webhook_url = req.on_publish_webhook.clone();
                }
                existing.clone()
            } else {
                let entry = Arc::new(StreamEntry {
                    path: req.path.clone(),
                    state: Mutex::new(EntryState {
                        publisher_alive: true,
                        protocol: Some(req.protocol),
                        tracks: TrackTable::default(),
                        gop: GopCache::new(gop_enabled, gop_max_frames),
                        subscribers: Vec::new(),
                        config_version: 0,
                        total_packets: 0,
                        total_bytes: 0,
                        created_at_ms: unix_now_ms(),
                        offline_at: None,
                        kick_at_ms,
                        continue_push_ms,
                        publish_hook: req.publish_auth.clone(),
                        play_hook: req.play_auth.clone(),
                        webhook_url: req.on_publish_webhook.clone(),
                    }),
                });
                streams.insert(req.path.clone(), entry.clone());
                entry
            }
        };
        Ok(Publisher { entry })
    }

    /// 订阅：过流级 play_auth 钩子 → 无活跃发布者且不在断连窗口 →
    /// Err(403 "stream not found")；GOP cache 开启则先把缓存整段灌进
    /// 订阅者通道（新订阅者从关键帧起，锁内完成灌 cache 与登记两步防
    /// 乱序）；cache 关闭则订阅者丢弃视频包直到首个关键帧（音频放行）。
    pub async fn subscribe(&self, req: &MediaRequest) -> Result<Subscriber, AuthReject> {
        self.sweep();
        // 流级钩子（push 参数标注，随流存续）；await 期间不持锁
        let play_hook = {
            let entry = self
                .lock_streams()
                .get(&req.path)
                .cloned()
                .ok_or_else(|| AuthReject::forbidden("stream not found"))?;
            let hook = entry.lock().play_hook.clone();
            hook
        };
        if let Some(hook) = play_hook {
            hook(req.clone()).await?;
        }

        let (tx, rx) = mpsc::channel::<MediaPacket>(SUBSCRIBER_CHANNEL_CAPACITY);
        let id = self
            .inner
            .next_subscriber_id
            .fetch_add(1, Ordering::Relaxed);

        let (entry, waiting_keyframe) = {
            let streams = self.lock_streams();
            let entry = streams
                .get(&req.path)
                .ok_or_else(|| AuthReject::forbidden("stream not found"))?
                .clone();
            // 内层 scope：先灌 cache 再登记 live 分发（锁内两步避免乱序），
            // guard 在内层结束，外层才能 move entry
            let waiting_keyframe = {
                let mut st = entry.lock();
                // 活跃发布者或断连窗口内均可订阅；sweep 已删掉窗口过期的空壳
                if !st.publisher_alive && st.offline_at.is_none() {
                    return Err(AuthReject::forbidden("stream not found"));
                }
                let waiting = if st.gop.is_empty() {
                    // 无缓存可灌（cache 关闭或发布刚开始）：等首个视频关键帧
                    true
                } else {
                    // 灌失败（缓存超通道容量）按丢弃处理，live 分发仍正常
                    for packet in st.gop.replay() {
                        let _ = tx.try_send(packet.clone());
                    }
                    false
                };
                st.subscribers.push(SubscriberHandle { tx });
                waiting
            };
            (entry, waiting_keyframe)
        };
        Ok(Subscriber {
            entry,
            id,
            rx,
            waiting_keyframe,
        })
    }

    /// 流信息列表（管理 API 用；先 sweep 保证窗口过期的流不出现）
    pub async fn streams(&self) -> Vec<StreamInfo> {
        self.sweep();
        let now_ms = unix_now_ms();
        let streams = self.lock_streams();
        let mut infos: Vec<StreamInfo> = streams
            .values()
            .map(|entry| {
                let st = entry.lock();
                let elapsed_ms = now_ms.saturating_sub(st.created_at_ms).max(1);
                StreamInfo {
                    path: entry.path.clone(),
                    publishing: st.publisher_alive,
                    protocol: st.protocol.map(|p| p.to_string()).unwrap_or_default(),
                    tracks: st.tracks.all().to_vec(),
                    viewers: st.subscribers.len(),
                    total_packets: st.total_packets,
                    // 累计字节 / 存活秒折算 kbps：bytes/ms 数值上等于 kB/s
                    avg_kbps: st.total_bytes * 8 / elapsed_ms,
                    created_at_ms: st.created_at_ms,
                }
            })
            .collect();
        infos.sort_by(|a, b| a.path.cmp(&b.path));
        infos
    }

    /// 踢发布者 = 流下线：关闭所有订阅者通道，entry 移除（不走断连窗口）。
    /// 返回 path 是否存在。
    pub fn kick_publisher(&self, path: &str) -> bool {
        self.sweep();
        let mut streams = self.lock_streams();
        let existed = match streams.get(path) {
            Some(entry) => {
                let mut st = entry.lock();
                st.subscribers.clear();
                st.publisher_alive = false;
                true
            }
            None => false,
        };
        if existed {
            streams.remove(path);
        }
        existed
    }

    /// 断全部观看者，发布者保留。返回断开人数；path 不存在返回 0。
    pub fn kick_viewers(&self, path: &str) -> usize {
        self.sweep();
        let streams = self.lock_streams();
        match streams.get(path) {
            Some(entry) => {
                let mut st = entry.lock();
                let n = st.subscribers.len();
                st.subscribers.clear();
                n
            }
            None => 0,
        }
    }

    /// path 是否存在（含断连窗口内的 entry）
    pub fn path_exists(&self, path: &str) -> bool {
        self.sweep();
        self.lock_streams().contains_key(path)
    }
}

/// 流信息（管理 API 用）
#[derive(Clone, Debug, serde::Serialize)]
pub struct StreamInfo {
    /// 流路径 "app/stream"
    pub path: String,
    /// 是否有活跃发布者
    pub publishing: bool,
    /// 发布者协议（Display 小写蛇形；无发布者为空串）
    pub protocol: String,
    /// 轨道元信息
    pub tracks: Vec<TrackInfo>,
    /// 观看者数量
    pub viewers: usize,
    /// 累计包数
    pub total_packets: u64,
    /// 累计字节/存活秒折算（kbps）
    pub avg_kbps: u64,
    /// 创建时刻（unix 毫秒）
    pub created_at_ms: u64,
}

/// 发布句柄：Drop 自动下线（记入断连续推窗口）；跨任务 Send。
///
/// Drop 为同步下线登记（std Mutex 内完成，不走 async）：窗口 > 0 时订阅
/// 者保留等待重推；窗口 = 0 时订阅者通道立即关闭（recv 返回 None），
/// entry 空壳待下次 hub 操作 sweep 移除。
pub struct Publisher {
    entry: Arc<StreamEntry>,
}

impl Publisher {
    /// 流路径
    pub fn path(&self) -> &str {
        &self.entry.path
    }

    /// 注册轨道，返回 track_id；同 (kind,codec) 重注册 = 替换 config
    /// （bump 配置版本）
    pub async fn add_track(&self, config: CodecConfig) -> u32 {
        let mut st = self.entry.lock();
        st.config_version += 1;
        st.tracks.register(&config)
    }

    /// 分发一包：更新统计 / GOP cache / 逐订阅者通道。订阅者通道满
    /// （或已关闭）即断开该订阅者（drop 其 sender，recv 将返回 None），
    /// 不阻塞发布者。
    pub async fn send(&self, packet: MediaPacket) {
        let mut st = self.entry.lock();
        if !st.publisher_alive {
            // 已下线（Drop/finish 之后到达的残留包）：丢弃
            return;
        }
        // webhook kick_at 到期（惰性触达 entry 时结算）：断发布者 = 流下线
        if let Some(kick) = st.kick_at_ms {
            if unix_now_ms() >= kick {
                st.subscribers.clear();
                st.publisher_alive = false;
                st.offline_at = Some(Instant::now());
                st.kick_at_ms = None;
                return;
            }
        }
        st.total_packets += 1;
        st.total_bytes += packet.payload.len() as u64;
        st.gop.push(&packet);
        // 逐订阅者 clone 分发；try_send 失败（慢消费者满 / 已断开）即断开
        st.subscribers
            .retain(|sub| sub.tx.try_send(packet.clone()).is_ok());
    }

    /// 显式下线（等价 drop）
    pub async fn finish(self) {}
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let mut st = self.entry.lock();
        if !st.publisher_alive {
            return;
        }
        st.publisher_alive = false;
        st.offline_at = Some(Instant::now());
        st.kick_at_ms = None;
        // 窗口为 0（立即清理）：订阅者通道随登记项移除而关闭；
        // 窗口 > 0：订阅者保留等待窗口内重推
        if st.continue_push_ms == 0 {
            st.subscribers.clear();
        }
    }
}

/// 订阅句柄
pub struct Subscriber {
    entry: Arc<StreamEntry>,
    id: u64,
    rx: mpsc::Receiver<MediaPacket>,
    /// true = 等首个视频关键帧（GOP cache 关闭 / 为空时开启；期间丢弃
    /// 视频包，音频包放行；流无视频轨时收到音频包即解锁）
    waiting_keyframe: bool,
}

impl Subscriber {
    /// 订阅者 id（hub 内单调分配）
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 流路径
    pub fn path(&self) -> &str {
        &self.entry.path
    }

    /// 轨道表快照（可能在发布早期为空）
    pub fn tracks(&self) -> Vec<TrackInfo> {
        self.entry.lock().tracks.all().to_vec()
    }

    /// 等轨道表非空（HLS/FLV 端点起流前用它），超时 false
    pub async fn wait_tracks(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.tracks().is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 收下一包：None = 发布者结束 / 被踢 / 通道断开（慢消费者被断）
    pub async fn recv(&mut self) -> Option<MediaPacket> {
        loop {
            let packet = self.rx.recv().await?;
            if self.waiting_keyframe {
                let st = self.entry.lock();
                let has_video = st.tracks.video().is_some();
                let is_video_keyframe = !has_video
                    || (st
                        .tracks
                        .get(packet.track_id)
                        .map(|t| t.kind == TrackKind::Video)
                        .unwrap_or(false)
                        && packet.keyframe);
                if is_video_keyframe {
                    // 关键帧到达（或流无视频轨）解锁
                    self.waiting_keyframe = false;
                    return Some(packet);
                }
                // 音频随到随放（解锁前不积压），非关键帧视频丢弃
                let is_audio = st
                    .tracks
                    .get(packet.track_id)
                    .map(|t| t.kind == TrackKind::Audio)
                    .unwrap_or(false);
                if is_audio {
                    return Some(packet);
                }
                continue;
            }
            return Some(packet);
        }
    }
}

/// on_publish webhook（SRS 语义）：POST JSON 到 `http://` URL，2xx 且
/// 响应 JSON code==0 放行；可带 "kick_at"（unix 毫秒）到期断发布者。
/// 实现为 tokio TcpStream 手写最小 HTTP/1.1 POST（Connection: close，
/// 响应读至上限 64KB / 连接关闭，整体 5 秒超时）；https URL 与任何
/// 失败均拒绝发布。
async fn call_on_publish_webhook(
    url: &str,
    req: &MediaRequest,
) -> Result<Option<u64>, AuthReject> {
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(AuthReject::forbidden(format!(
            "on_publish webhook only supports http:// (got {url:?})"
        )));
    };
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(parsed) if !h.is_empty() => (h, parsed),
            _ => (host_port, 80),
        },
        None => (host_port, 80),
    };
    // IPv6 字面量去方括号
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let body = serde_json::json!({
        "action": "on_publish",
        "app": req.app,
        "stream": req.stream,
        "params": req.url_params,
        "ip": req
            .remote_addr
            .map(|a| a.ip().to_string())
            .unwrap_or_default(),
        "protocol": req.protocol.to_string(),
    })
    .to_string();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );

    let call = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect((host, port))
            .await
            .map_err(|e| {
                AuthReject::forbidden(format!("on_publish webhook connect failed: {e}"))
            })?;
        stream.write_all(request.as_bytes()).await.map_err(|e| {
            AuthReject::forbidden(format!("on_publish webhook write failed: {e}"))
        })?;
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            if buf.len() > WEBHOOK_MAX_RESPONSE {
                break;
            }
            let n = stream.read(&mut chunk).await.map_err(|e| {
                AuthReject::forbidden(format!("on_publish webhook read failed: {e}"))
            })?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok::<Vec<u8>, AuthReject>(buf)
    };
    let resp = tokio::time::timeout(WEBHOOK_TIMEOUT, call)
        .await
        .map_err(|_| AuthReject::forbidden("on_publish webhook timeout"))??;

    // 状态行 + 头部与 body 的分隔
    let Some(head_end) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(AuthReject::forbidden("on_publish webhook bad response"));
    };
    let head = String::from_utf8_lossy(&resp[..head_end]);
    let status_line = head.lines().next().unwrap_or_default();
    let Some(status) = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
    else {
        return Err(AuthReject::forbidden("on_publish webhook bad status line"));
    };
    if !(200..300).contains(&status) {
        return Err(AuthReject::forbidden(format!(
            "on_publish webhook returned {status}"
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&resp[head_end + 4..])
        .map_err(|_| AuthReject::forbidden("on_publish webhook response not json"))?;
    if value.get("code").and_then(serde_json::Value::as_i64) != Some(0) {
        return Err(AuthReject::forbidden("on_publish webhook rejected"));
    }
    Ok(value.get("kick_at").and_then(serde_json::Value::as_u64))
}

// ===================== media 级自由函数（进程总线单例） =====================
// MediaHub 类型已转 pub(crate)：编程式推/拉/管理统一走这组入口与
// `potato::push`，不直接持有 hub 实例（进程内全协议自动同总线）。

/// 订阅进程总线上的流（等价 hub.subscribe，供不持有总线句柄的场景用）。
pub async fn subscribe(req: &MediaRequest) -> Result<Subscriber, AuthReject> {
    bus().subscribe(req).await
}

/// 断流管理：踢掉指定流的发布者（返回是否在位）。
pub fn kick_publisher(path: &str) -> bool {
    bus().kick_publisher(path)
}

/// 断流管理：踢掉指定流的全部观看者（返回踢掉人数）。
pub fn kick_viewers(path: &str) -> usize {
    bus().kick_viewers(path)
}

/// 流信息快照（惰性清理随取触发）。
pub async fn streams() -> Vec<StreamInfo> {
    bus().streams().await
}

/// 指定流是否在总线上（活跃发布者或断连窗口内）。
pub fn path_exists(path: &str) -> bool {
    bus().path_exists(path)
}
