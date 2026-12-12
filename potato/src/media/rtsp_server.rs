//! RTSP 1.0（RFC 2326）独立监听服务器（feature `rtsp-server`，含
//! `rtsp-pull`）。
//!
//! 形态：类型化三件套 [`RtspServer`]（`new` / `configure` /
//! `shutdown_signal` / `set_shutdown_grace` / `serve`）——bind + accept
//! 循环 + 每连接一个 tokio 任务，select shutdown 信号；退出时广播排空
//! 信号，等待至多 grace 时长后强制终止残留连接（与 RtmpServer 同构；
//! RTSP 自有状态机，不挂 HTTP 管线）。
//!
//! 双端点（流媒体矩阵收口）：
//! - **ingest**：相机/编码器 ANNOUNCE（SDP）→ SETUP → RECORD 推流入
//!   hub（协议 [`MediaProtocol::Rtsp`]，与 rtsp_pull 同标识）；媒体面
//!   复用 rtsp_pull 的 [`H264Depay`]（RFC 6184）与 SDP 参数集通道
//!   （sprop-parameter-sets / 带内 NAL 7/8 双路）；
//! - **playback**：hub 流经 DESCRIBE（SDP 生成）→ SETUP → PLAY 喂
//!   VLC/ffplay/NVR/电视盒；RTP 封包 H264 = RFC 6184（出侧单 NAL +
//!   FU-A，keyframe 前注入 SPS/PPS）、AAC = RFC 3640 mpeg4-generic
//!   （AAC-hbr，单 AU 每包）。
//!
//! 传输面：TCP interleaved（`$` 帧）先行；UDP RTP 协商不支持
//! （461 UnsupportedTransport）。会话模型：一连接一会话（session id
//! 服务端 SETUP 起分配），ingest/play 互斥；鉴权三件套——ingest 走
//! URL 签名便捷校验 + hub `publish_auth`，playback 走 hub `play_auth`。
//! GOP cache 保证播放器从可解码起点出流；PAUSE 断播放泵（订阅释放），
//! PLAY 重订阅续播（seq/时间戳 base 保持）。
//!
//! 限制：ingest 只支持 H264 视频轨（SDP 音频轨忽略）；playback 只分发
//! H264/AAC 轨（其余 codec 不进 SDP，透明跳过）；RTSP 2.0（RFC 7826）
//! 部署面为零不做。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rtsp_types::{
    headers::{CONTENT_TYPE, CSEQ, PUBLIC, SESSION, TRANSPORT},
    Method, StatusCode, Url, Version,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::auth::{MediaProtocol, MediaRequest};
use super::hub::{MediaHub, Publisher, Subscriber};
use super::packet::{split_annex_b, Codec, MediaPacket, TrackInfo, TrackKind};
use super::rtsp_pull::{
    feed_interleaved, parse_sdp_video, parse_step, FeedState, H264Depay, DEFAULT_INTERLEAVED,
    MAX_MESSAGE_BYTES, RTP_CLOCK_DIV,
};

/// 每连接出流通道容量（响应字节块；慢对端灌满即背压读循环/播放泵）
const OUT_CHANNEL_CAPACITY: usize = 64;
/// 读缓冲（单次 read 切片大小）
const READ_BUFFER_SIZE: usize = 16 * 1024;
/// 会话空闲超时（RTSP 层无 OPTIONS 保活也无媒体帧即断开）
const DEFAULT_READ_TIMEOUT_SECS: u64 = 30;
/// playback DESCRIBE 起流前轨道表就绪等待（发布早期 add_track 未完成兜底）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 应答 Session 头宣告的存活超时（秒；RFC 2326 §12.37）
const SESSION_TIMEOUT: u64 = 60;
/// OPTIONS 应答的 Public 头（能力宣告）
const PUBLIC_METHODS: &str =
    "OPTIONS, DESCRIBE, SETUP, TEARDOWN, PLAY, PAUSE, ANNOUNCE, RECORD, GET_PARAMETER, \
     SET_PARAMETER";
/// 单 NAL RTP 包化阈值：超过即拆 FU-A 分片（TCP interleaved 无 MTU 限制，
/// 保守取值兼容玩家侧按 UDP 形态假设的抖动缓冲）
const RTP_MTU: usize = 1400;
/// H264 动态 payload type（SDP 生成与 RTP 封包共用）
const PT_H264: u8 = 96;
/// AAC 动态 payload type
const PT_AAC: u8 = 97;
/// RFC 6184 NAL type：SPS / PPS / AUD / FU-A（封包过滤与 FU-A 构造用）
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_FU_A: u8 = 28;
/// NAL 头低 5 位 = type 的掩码
const NAL_TYPE_MASK: u8 = 0x1F;

/// RTSP 服务器配置（[`RtspServer::configure`] 的回调入参）
#[derive(Clone, Debug)]
pub struct RtspConfig {
    /// 会话空闲超时（秒；无信令请求且无媒体帧即断开）
    pub read_timeout_secs: u64,
    /// 最大并发连接数（超限直接断）
    pub max_connections: usize,
    /// ingest 鉴权便捷开关：true 时 ANNOUNCE 推流必须携带合法 URL 签名
    /// `auth=...`（[`crate::media::verify_url`] 按 [`auth_secret`] 校验，
    /// 签名 message = `"{expire:x}:{path}"`，不绑 IP），缺参/签名不符按
    /// 403、过期按 410 语义拒绝。与 hub 级 `publish_auth` 钩子并存：先
    /// 本便捷校验后 hub 裁决。playback 不经本开关，鉴权走 hub 的
    /// `play_auth` 钩子。
    pub require_publish_auth: bool,
    /// URL 签名密钥（nginx secure_link 语义，[`crate::media::sign_url`]
    /// 签发）；`require_publish_auth = true` 时必须配置，否则
    /// [`RtspServer::serve`] 启动即报错
    pub auth_secret: Option<String>,
}

impl Default for RtspConfig {
    fn default() -> Self {
        Self {
            read_timeout_secs: DEFAULT_READ_TIMEOUT_SECS,
            max_connections: 1024,
            require_publish_auth: false,
            auth_secret: None,
        }
    }
}

/// RTSP 类型化服务器三件套（`new` / `configure` / `shutdown_signal` /
/// `set_shutdown_grace` / `serve`）：独立 TCP 监听 + 优雅关闭，生命周期
/// 方法形态与 [`crate::HttpServer`] 对齐。
pub struct RtspServer {
    addr: String,
    config: RtspConfig,
    shutdown_signal: Option<oneshot::Receiver<()>>,
    shutdown_grace: Duration,
    serving: bool,
}

impl RtspServer {
    /// 新建 RTSP 服务器（默认配置：空闲超时 30s / 最大连接 1024 /
    /// ingest 鉴权关 / 排空上限 30s）
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            config: RtspConfig::default(),
            shutdown_signal: None,
            shutdown_grace: Duration::from_secs(30),
            serving: false,
        }
    }

    /// 配置（收 Fn 可重复调，与 [`crate::HttpServer::configure`] 同构）；
    /// serving 中不可改
    pub fn configure(&mut self, callback: impl Fn(&mut RtspConfig)) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server configuration cannot be changed while serving");
        }
        callback(&mut self.config);
        Ok(())
    }

    /// 注册一次性 shutdown 信号（重复注册报错）；`serve` 收到信号后进入
    /// grace 排空并正常返回
    pub fn shutdown_signal(&mut self) -> anyhow::Result<oneshot::Sender<()>> {
        if self.shutdown_signal.is_some() {
            anyhow::bail!("signal already set");
        }
        let (tx, rx) = oneshot::channel();
        self.shutdown_signal = Some(rx);
        Ok(tx)
    }

    /// 设置优雅关闭排空等待上限（超时强制终止残留连接）
    pub fn set_shutdown_grace(&mut self, grace: Duration) {
        self.shutdown_grace = grace;
    }

    /// bind + accept 循环 + select shutdown 信号，bind 失败返回 Err；
    /// 注册 shutdown 信号时退出即正常返回（排空已连连接），否则永不返回。
    /// 媒体流衔接进程媒体总线单例（同进程 #[http_live]/RTMP/MoQ 自动互通）。
    pub async fn serve(&mut self) -> anyhow::Result<()> {
        if self.serving {
            anyhow::bail!("server is already serving");
        }
        // 便捷鉴权一致性：开关开启而无 secret，启动即报错（而非运行期静默放行）
        if self.config.require_publish_auth && self.config.auth_secret.is_none() {
            anyhow::bail!("require_publish_auth is enabled but auth_secret is not configured");
        }
        let listener = TcpListener::bind(&self.addr).await?;
        self.serving = true;
        let shutdown = self.shutdown_signal.take();
        let grace = self.shutdown_grace;
        let config = self.config.clone();
        let hub = super::hub::bus();
        let conns = Arc::new(Mutex::new(HashMap::<u64, JoinHandle<()>>::new()));
        let (drain_tx, drain_rx) = watch::channel(false);
        // shutdown 臂：无信号永久挂起（accept 循环永不返回语义）；oneshot
        // 的 Future 只实现于 owned Receiver，一次性 move 进独立 future
        let mut shutdown_fut = std::pin::pin!(async move {
            match shutdown {
                Some(rx) => {
                    let _ = rx.await;
                }
                None => std::future::pending::<()>().await,
            }
        });
        let mut next_conn_id = 0u64;
        loop {
            let accept = listener.accept();
            tokio::select! {
                biased;
                _ = &mut shutdown_fut => break,
                pair = accept => match pair {
                    Ok((stream, peer)) => {
                        if lock_table(&conns).len() >= config.max_connections {
                            drop(stream);
                            continue;
                        }
                        let id = next_conn_id;
                        next_conn_id += 1;
                        let hub = hub.clone();
                        let config = config.clone();
                        let drain_rx = drain_rx.clone();
                        let table = Arc::clone(&conns);
                        let handle = tokio::spawn(async move {
                            let _guard = ConnGuard { id, table };
                            handle_connection(stream, peer, hub, config, drain_rx).await;
                        });
                        lock_table(&conns).insert(id, handle);
                    }
                    Err(_) => continue,
                },
            }
        }

        // ---- 优雅排空：广播 drain，等待至多 grace 后强制终止残留 ----
        let _ = drain_tx.send(true);
        drop(listener);
        let mut handles: Vec<JoinHandle<()>> = {
            let mut table = lock_table(&conns);
            table.drain().map(|(_, h)| h).collect()
        };
        if !handles.is_empty() {
            let wait = async {
                for h in handles.iter_mut() {
                    let _ = h.await;
                }
            };
            let _ = tokio::time::timeout(grace, wait).await;
            for h in handles {
                h.abort();
            }
        }
        self.serving = false;
        Ok(())
    }
}

/// 连接任务表锁毒化时取回内部数据继续工作
type ConnTable = HashMap<u64, JoinHandle<()>>;

fn lock_table(table: &Mutex<ConnTable>) -> MutexGuard<'_, ConnTable> {
    table.lock().unwrap_or_else(|p| p.into_inner())
}

/// 连接计数守护（任务结束自动自摘出表）
struct ConnGuard {
    id: u64,
    table: Arc<Mutex<ConnTable>>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        lock_table(&self.table).remove(&self.id);
    }
}

/// 会话 id 分配器（首个 SETUP 取用；十六进制串）
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// 单连接状态（读循环独占持有，无跨任务共享协议核；播放泵只碰
/// out_tx 与 Arc<Mutex<PumpState>>）
struct ConnState {
    hub: MediaHub,
    remote: SocketAddr,
    out_tx: mpsc::Sender<Vec<u8>>,
    /// ingest 便捷鉴权密钥（require_publish_auth 开启时 Some）
    auth_secret: Option<String>,
    /// 服务端会话 id（首个 SETUP 分配；应答 Session 头携带）
    session_id: Option<String>,
    role: Role,
}

/// 连接角色：空闲 / ingest 推流 / playback 播放（互斥）
enum Role {
    Idle,
    Ingest(IngestState),
    Play(PlayState),
}

/// ingest 会话（ANNOUNCE+RECORD 推流入 hub）
struct IngestState {
    publisher: Publisher,
    depay: H264Depay,
    feed: FeedState,
    /// SETUP 协商的 RTP interleaved 通道（None = 尚未 SETUP）
    rtp_channel: Option<u8>,
    /// RECORD 后才接收媒体帧（SETUP 与 RECORD 间隙的帧丢弃；PAUSE 置否）
    recording: bool,
}

/// playback 会话（DESCRIBE/SETUP/PLAY 喂播放器）
struct PlayState {
    /// 流路径（PAUSE 后 PLAY 重订阅用）
    path: String,
    /// DESCRIBE 时建立的订阅（PLAY 泵取走；PAUSE 泵中止随之释放）
    subscriber: Option<Subscriber>,
    /// 封包状态（seq/ssrc/时间戳 base 跨 PAUSE/PLAY 保持）
    pump: Arc<Mutex<PumpState>>,
    /// 播放泵任务句柄（PAUSE abort / 连接结束 abort）
    pump_task: Option<JoinHandle<()>>,
}

/// 播放封包状态：会话时间戳 base + 每轨 RTP 发送器（仅播放泵触碰，
/// Mutex 隔离读循环）
struct PumpState {
    /// 会话首包毫秒时间戳（归零基点；跨 PAUSE 保持）
    base_ms: Option<u64>,
    tracks: Vec<PlayTrack>,
}

/// 单轨 RTP 发送器
struct PlayTrack {
    track_id: u32,
    kind: TrackKind,
    /// interleaved RTP 通道（None = 未 SETUP，不分发）
    channel: Option<u8>,
    pt: u8,
    seq: u16,
    ssrc: u32,
    /// H264 参数集（keyframe 前注入；None = avcC 缺参数集）
    h264_params: Option<(Vec<u8>, Vec<u8>)>,
}

impl PumpState {
    /// hub 包 → interleaved `$` 帧字节序列（未 SETUP 轨道与不支持 codec
    /// 静默跳过；时间戳 base 取会话首包）
    fn encode_packet(&mut self, packet: &MediaPacket) -> Vec<u8> {
        let Some(track) = self.tracks.iter_mut().find(|t| t.track_id == packet.track_id) else {
            return Vec::new();
        };
        let Some(channel) = track.channel else {
            return Vec::new();
        };
        let base = *self.base_ms.get_or_insert(packet.timestamp_ms);
        // 毫秒 → 90kHz（u64 差值乘 90 后截 u32，环回语义与 RTP 一致）
        let ts = ((packet.timestamp_ms.saturating_sub(base)) * RTP_CLOCK_DIV) as u32;
        let mut frames: Vec<Vec<u8>> = Vec::new();
        match track.kind {
            TrackKind::Video => h264_packetize(track, ts, packet, &mut frames),
            TrackKind::Audio => aac_packetize(track, ts, packet, &mut frames),
        }
        let mut out = Vec::new();
        for rtp in frames {
            let mut buf = Vec::with_capacity(4 + rtp.len());
            buf.push(b'$');
            buf.push(channel);
            buf.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
            buf.extend_from_slice(&rtp);
            out.extend_from_slice(&buf);
        }
        out
    }
}

/// H264 封包（RFC 6184 出侧）：过滤参数集/AUD → keyframe 前注入
/// SPS/PPS（单 NAL）→ 数据 NAL 单包（≤MTU）或 FU-A 分片；AU 末包置
/// marker。
fn h264_packetize(
    track: &mut PlayTrack,
    ts: u32,
    packet: &MediaPacket,
    out: &mut Vec<Vec<u8>>,
) {
    let nals: Vec<&[u8]> = split_annex_b(&packet.payload)
        .into_iter()
        .filter(|n| {
            let t = n[0] & NAL_TYPE_MASK;
            !(t == NAL_SPS || t == NAL_PPS || t == NAL_AUD)
        })
        .collect();
    if nals.is_empty() {
        return;
    }
    // keyframe 前注入参数集（单 NAL 包，同 AU 时间戳；marker=0）；
    // clone 出借用再发包（build_rtp 需 &mut track 推进 seq）
    let params = if packet.keyframe {
        track.h264_params.clone()
    } else {
        None
    };
    // AU 总包数含注入的参数集两包（marker 只在真正末包）
    let total = nals.len() + if params.is_some() { 2 } else { 0 };
    let mut sent = 0usize;
    if let Some((sps, pps)) = &params {
        out.push(build_rtp(track, ts, false, sps));
        out.push(build_rtp(track, ts, false, pps));
        sent += 2;
    }
    for nal in nals {
        let last = sent + 1 >= total;
        if nal.len() <= RTP_MTU {
            out.push(build_rtp(track, ts, last, nal));
            sent += 1;
        } else {
            // FU-A：首片带 S 位（原 NAL 头信息重构进 indicator/header），
            // 末片置 E 位；marker 在末片
            let indicator = (nal[0] & 0xE0) | NAL_FU_A;
            let fu_type = nal[0] & NAL_TYPE_MASK;
            let chunks: Vec<&[u8]> = nal[1..].chunks(RTP_MTU).collect();
            let frag_total = chunks.len();
            for (i, chunk) in chunks.iter().enumerate() {
                let bits = match i {
                    0 => 0x80u8,
                    j if j + 1 == frag_total => 0x40u8,
                    _ => 0x00u8,
                };
                let mut payload = Vec::with_capacity(2 + chunk.len());
                payload.push(indicator);
                payload.push(bits | fu_type);
                payload.extend_from_slice(chunk);
                out.push(build_rtp(track, ts, last && i + 1 == frag_total, &payload));
                sent += 1;
            }
        }
    }
}

/// AAC 封包（RFC 3640 AAC-hbr，单 AU 每包）：AU-headers-length(16) +
/// AU-header(size:13|index:3) + 裸 AAC 帧；恒 marker。帧超 13 位 size
/// 上限（8191B）静默丢弃。
fn aac_packetize(
    track: &mut PlayTrack,
    ts: u32,
    packet: &MediaPacket,
    out: &mut Vec<Vec<u8>>,
) {
    let size = packet.payload.len();
    if size == 0 || size > 0x1FFF {
        return;
    }
    let au = (size as u16) << 3;
    let mut payload = Vec::with_capacity(4 + size);
    payload.extend_from_slice(&16u16.to_be_bytes());
    payload.extend_from_slice(&au.to_be_bytes());
    payload.extend_from_slice(&packet.payload);
    out.push(build_rtp(track, ts, true, &payload));
}

/// 构造一个 RTP 包并推进该轨 seq（v2 / 无 padding / 无 extension；
/// payload 已是 RTP 载荷形态——单 NAL / FU-A / AU 头+帧）
fn build_rtp(track: &mut PlayTrack, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + payload.len());
    p.push(0x80);
    p.push(track.pt | if marker { 0x80 } else { 0 });
    p.extend_from_slice(&track.seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&track.ssrc.to_be_bytes());
    p.extend_from_slice(payload);
    track.seq = track.seq.wrapping_add(1);
    p
}

impl ConnState {
    /// 分派一条 RTSP 请求（协议层拒绝一律以响应码表达，连接保留；
    /// 断连只来自 IO 层）
    async fn handle_request(&mut self, req: rtsp_types::Request<Vec<u8>>) {
        let Some(cseq) = req
            .header(&CSEQ)
            .and_then(|v| v.as_str().trim().parse::<u32>().ok())
        else {
            self.send(rtsp_response(StatusCode::BadRequest, None, None, Vec::new()))
                .await;
            return;
        };
        let url = req.request_uri().cloned();
        let transport = req
            .header(&TRANSPORT)
            .map(|v| v.as_str().to_string())
            .unwrap_or_default();
        let body = req.body().clone();
        match req.method() {
            Method::Options => {
                self.send(rtsp_response_with_public(StatusCode::Ok, cseq))
                    .await;
            }
            Method::GetParameter | Method::SetParameter => {
                // 保活/参数探针：恒 200
                self.send(rtsp_response(
                    StatusCode::Ok,
                    Some(cseq),
                    self.session_id.as_deref(),
                    Vec::new(),
                ))
                .await;
            }
            Method::Announce => self.handle_announce(cseq, url, body).await,
            Method::Setup => self.handle_setup(cseq, url, &transport).await,
            Method::Record => self.handle_record(cseq).await,
            Method::Describe => self.handle_describe(cseq, url).await,
            Method::Play => self.handle_play(cseq).await,
            Method::Pause => self.handle_pause(cseq).await,
            Method::Teardown => self.handle_teardown(cseq).await,
            _ => {
                self.send(rtsp_response(
                    StatusCode::NotImplemented,
                    Some(cseq),
                    None,
                    Vec::new(),
                ))
                .await;
            }
        }
    }

    /// ANNOUNCE（ingest 入口）：URI path = 发布路径，SDP body 解析 H264
    /// 视频轨；便捷 URL 签名校验 → hub publish → 建 ingest 会话。
    async fn handle_announce(&mut self, cseq: u32, url: Option<Url>, body: Vec<u8>) {
        if !matches!(self.role, Role::Idle) {
            self.send(rtsp_response(
                StatusCode::MethodNotValidInThisState,
                Some(cseq),
                None,
                b"already in a session".to_vec(),
            ))
            .await;
            return;
        }
        let Some(url) = url else {
            self.send(rtsp_response(
                StatusCode::BadRequest,
                Some(cseq),
                None,
                b"missing request uri".to_vec(),
            ))
            .await;
            return;
        };
        let Some(path) = uri_path(&url) else {
            self.send(rtsp_response(
                StatusCode::BadRequest,
                Some(cseq),
                None,
                b"missing path".to_vec(),
            ))
            .await;
            return;
        };
        let sdp = String::from_utf8_lossy(&body);
        let Some(video) = parse_sdp_video(&sdp) else {
            self.send(rtsp_response(
                StatusCode::UnsupportedMediaType,
                Some(cseq),
                None,
                b"no H264 video track in SDP".to_vec(),
            ))
            .await;
            return;
        };
        let mut hub_req = MediaRequest::publish(path, MediaProtocol::Rtsp);
        hub_req.url_params = url_query(&url);
        hub_req.remote_addr = Some(self.remote);
        // server 便捷鉴权（URL 签名）先于 hub 钩子裁决
        if let Some(secret) = self.auth_secret.as_deref() {
            if let Err(rej) =
                crate::media::verify_url(&hub_req.url_params, secret, &hub_req.path, None)
            {
                self.send(rtsp_response(
                    status_from_u16(rej.status),
                    Some(cseq),
                    None,
                    rej.reason.into_bytes(),
                ))
                .await;
                return;
            }
        }
        match self.hub.push(&hub_req).await {
            Ok(publisher) => {
                let mut depay = H264Depay::default();
                if let (Some(sps), Some(pps)) = (&video.sprop_sps, &video.sprop_pps) {
                    depay.set_parameter_sets(sps.clone(), pps.clone());
                }
                self.role = Role::Ingest(IngestState {
                    publisher,
                    depay,
                    feed: FeedState::default(),
                    rtp_channel: None,
                    recording: false,
                });
                self.send(rtsp_response(StatusCode::Ok, Some(cseq), None, Vec::new()))
                    .await;
            }
            Err(rej) => {
                self.send(rtsp_response(
                    status_from_u16(rej.status),
                    Some(cseq),
                    None,
                    rej.reason.into_bytes(),
                ))
                .await;
            }
        }
    }

    /// SETUP：ingest（单视频轨，TCP interleaved）/ playback（trackID=N
    /// 对轨分配通道）；UDP 协商 461。
    async fn handle_setup(&mut self, cseq: u32, url: Option<Url>, transport: &str) {
        let Some(url) = url else {
            self.send(rtsp_response(
                StatusCode::BadRequest,
                Some(cseq),
                None,
                b"missing request uri".to_vec(),
            )).await;
            return;
        };
        if !transport.contains("RTP/AVP/TCP") {
            self.send(rtsp_response(
                StatusCode::UnsupportedTransport,
                Some(cseq),
                None,
                b"only TCP interleaved is supported".to_vec(),
            )).await;
            return;
        }
        let client_pair = parse_interleaved(transport);
        match &mut self.role {
            Role::Idle => {
                // playback SETUP 需先 DESCRIBE（会话建立轨道表）
                self.send(rtsp_response(
                    StatusCode::MethodNotValidInThisState,
                    Some(cseq),
                    None,
                    b"DESCRIBE required before SETUP".to_vec(),
                )).await;
            }
            Role::Ingest(ing) => {
                if ing.rtp_channel.is_some() {
                    // 已 SETUP 过：ingest 只支持单视频轨
                    self.send(rtsp_response(
                        StatusCode::UnsupportedTransport,
                        Some(cseq),
                        None,
                        b"only one ingest track is supported".to_vec(),
                    )).await;
                    return;
                }
                let pair = client_pair.unwrap_or(DEFAULT_INTERLEAVED);
                ing.rtp_channel = Some(pair.0);
                let sid = self.assign_session_id();
                self.send(rtsp_response_with_transport(
                    StatusCode::Ok,
                    cseq,
                    &sid,
                    &format!("RTP/AVP/TCP;interleaved={}-{}", pair.0, pair.1),
                )).await;
            }
            Role::Play(play) => {
                let Some(track_idx) = setup_track_index(&url) else {
                    self.send(rtsp_response(
                        StatusCode::BadRequest,
                        Some(cseq),
                        None,
                        b"cannot resolve track from setup uri".to_vec(),
                    )).await;
                    return;
                };
                let pair = client_pair.unwrap_or((
                    (track_idx as u8).wrapping_mul(2),
                    (track_idx as u8).wrapping_mul(2).wrapping_add(1),
                ));
                let assigned = {
                    let mut pump = lock_pump(&play.pump);
                    match pump.tracks.get_mut(track_idx) {
                        Some(t) => {
                            t.channel = Some(pair.0);
                            true
                        }
                        None => false,
                    }
                };
                if !assigned {
                    self.send(rtsp_response(
                        StatusCode::NotFound,
                        Some(cseq),
                        None,
                        b"unknown track".to_vec(),
                    )).await;
                    return;
                }
                let sid = self.assign_session_id();
                self.send(rtsp_response_with_transport(
                    StatusCode::Ok,
                    cseq,
                    &sid,
                    &format!("RTP/AVP/TCP;interleaved={}-{}", pair.0, pair.1),
                )).await;
            }
        }
    }

    /// RECORD（ingest 激活媒体接收）
    async fn handle_record(&mut self, cseq: u32) {
        match &mut self.role {
            Role::Ingest(ing) if ing.rtp_channel.is_some() => {
                ing.recording = true;
                let sid = self.assign_session_id();
                self.send(rtsp_response(StatusCode::Ok, Some(cseq), Some(&sid), Vec::new())).await;
            }
            Role::Ingest(_) => {
                self.send(rtsp_response(
                    StatusCode::MethodNotValidInThisState,
                    Some(cseq),
                    None,
                    b"SETUP required before RECORD".to_vec(),
                )).await;
            }
            _ => {
                self.send(rtsp_response(
                    StatusCode::MethodNotValidInThisState,
                    Some(cseq),
                    None,
                    Vec::new(),
                )).await;
            }
        }
    }

    /// DESCRIBE（playback 入口）：hub subscribe + 等轨道表 → 生成 SDP。
    /// 订阅者句柄随会话保持（GOP cache 立即灌流，PLAY 起泵出流）。
    async fn handle_describe(&mut self, cseq: u32, url: Option<Url>) {
        if !matches!(self.role, Role::Idle) {
            self.send(rtsp_response(
                StatusCode::MethodNotValidInThisState,
                Some(cseq),
                None,
                Vec::new(),
            ))
            .await;
            return;
        }
        let Some(url) = url else {
            self.send(rtsp_response(
                StatusCode::BadRequest,
                Some(cseq),
                None,
                b"missing request uri".to_vec(),
            ))
            .await;
            return;
        };
        let Some(path) = uri_path(&url) else {
            self.send(rtsp_response(
                StatusCode::BadRequest,
                Some(cseq),
                None,
                b"missing path".to_vec(),
            ))
            .await;
            return;
        };
        let mut hub_req = MediaRequest::play(path, MediaProtocol::Rtsp);
        hub_req.url_params = url_query(&url);
        hub_req.remote_addr = Some(self.remote);
        let mut sub = match self.hub.subscribe(&hub_req).await {
            Ok(sub) => sub,
            Err(rej) => {
                // hub 的"stream not found"哨兵（403 语义）对播放器按 404 表达
                let status = if rej.reason == "stream not found" {
                    StatusCode::NotFound
                } else {
                    status_from_u16(rej.status)
                };
                self.send(rtsp_response(status, Some(cseq), None, rej.reason.into_bytes()))
                    .await;
                return;
            }
        };
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            self.send(rtsp_response(
                StatusCode::NotFound,
                Some(cseq),
                None,
                b"stream has no tracks".to_vec(),
            ))
            .await;
            return;
        }
        let tracks = sub.tracks();
        // SDP 轨道描述与封包器同轮构造（zip 配对防跳轨错位）
        let mut sdp_tracks: Vec<SdpTrack> = Vec::new();
        let mut play_tracks: Vec<PlayTrack> = Vec::new();
        for info in &tracks {
            if let Some(sdp_t) = sdp_track(info) {
                play_tracks.push(PlayTrack {
                    track_id: info.track_id,
                    kind: info.kind,
                    channel: None,
                    pt: sdp_t.pt,
                    seq: random_u16(),
                    ssrc: random_u32(),
                    h264_params: sdp_t.h264_params.clone(),
                });
                sdp_tracks.push(sdp_t);
            }
        }
        if sdp_tracks.is_empty() {
            self.send(rtsp_response(
                StatusCode::UnsupportedMediaType,
                Some(cseq),
                None,
                b"no deliverable track (H264 video / AAC audio only)".to_vec(),
            ))
            .await;
            return;
        }
        let sdp = build_sdp(&hub_req.path, &sdp_tracks);
        self.role = Role::Play(PlayState {
            path: hub_req.path.clone(),
            subscriber: Some(sub),
            pump: Arc::new(Mutex::new(PumpState {
                base_ms: None,
                tracks: play_tracks,
            })),
            pump_task: None,
        });
        self.send(rtsp_response_with_content_type(
            StatusCode::Ok,
            cseq,
            "application/sdp",
            sdp.into_bytes(),
        ))
        .await;
    }

    /// PLAY：起播放泵（GOP cache 自可解码起点出流）；PAUSE 后重订阅续播
    async fn handle_play(&mut self, cseq: u32) {
        match &mut self.role {
            Role::Play(play) => {
                if play.pump_task.is_some() {
                    // 重复 PLAY：幂等 200
                    self.send(rtsp_response(
                        StatusCode::Ok,
                        Some(cseq),
                        self.session_id.as_deref(),
                        Vec::new(),
                    ))
                    .await;
                    return;
                }
                let sub = match play.subscriber.take() {
                    Some(sub) => sub,
                    None => {
                        // PAUSE 泵中止已释放订阅：重新订阅（GOP cache 重灌，
                        // 从可解码起点续播）
                        let mut hub_req = MediaRequest::play(play.path.clone(), MediaProtocol::Rtsp);
                        hub_req.remote_addr = Some(self.remote);
                        match self.hub.subscribe(&hub_req).await {
                            Ok(sub) => sub,
                            Err(rej) => {
                                let status = if rej.reason == "stream not found" {
                                    StatusCode::NotFound
                                } else {
                                    status_from_u16(rej.status)
                                };
                                self.send(rtsp_response(
                                    status,
                                    Some(cseq),
                                    None,
                                    rej.reason.into_bytes(),
                                ))
                                .await;
                                return;
                            }
                        }
                    }
                };
                play.pump_task = Some(spawn_play_pump(
                    sub,
                    Arc::clone(&play.pump),
                    self.out_tx.clone(),
                ));
                self.send(rtsp_response(
                    StatusCode::Ok,
                    Some(cseq),
                    self.session_id.as_deref(),
                    Vec::new(),
                ))
                .await;
            }
            _ => {
                self.send(rtsp_response(
                    StatusCode::MethodNotValidInThisState,
                    Some(cseq),
                    None,
                    Vec::new(),
                ))
                .await;
            }
        }
    }

    /// PAUSE：停播放泵（订阅释放；seq/时间戳 base 保持，PLAY 重订阅续播）；
    /// ingest 停收帧（RECORD 恢复）
    async fn handle_pause(&mut self, cseq: u32) {
        match &mut self.role {
            Role::Play(play) => {
                if let Some(task) = play.pump_task.take() {
                    task.abort();
                }
                self.send(rtsp_response(
                    StatusCode::Ok,
                    Some(cseq),
                    self.session_id.as_deref(),
                    Vec::new(),
                )).await;
            }
            Role::Ingest(ing) => {
                ing.recording = false;
                self.send(rtsp_response(
                    StatusCode::Ok,
                    Some(cseq),
                    self.session_id.as_deref(),
                    Vec::new(),
                )).await;
            }
            Role::Idle => {
                self.send(rtsp_response(
                    StatusCode::MethodNotValidInThisState,
                    Some(cseq),
                    None,
                    Vec::new(),
                )).await;
            }
        }
    }

    /// TEARDOWN：结束会话（发布者 Drop / 泵停 / 订阅释放），连接回 Idle
    async fn handle_teardown(&mut self, cseq: u32) {
        self.teardown_role();
        let sid = self.session_id.take();
        self.send(rtsp_response(
            StatusCode::Ok,
            Some(cseq),
            sid.as_deref(),
            Vec::new(),
        )).await;
    }

    /// 收尾会话（TEARDOWN / 连接关闭共用）
    fn teardown_role(&mut self) {
        match &mut self.role {
            Role::Play(play) => {
                if let Some(task) = play.pump_task.take() {
                    task.abort();
                }
                self.role = Role::Idle;
            }
            Role::Ingest(_) => {
                // IngestState Drop → Publisher Drop → hub 流下线
                self.role = Role::Idle;
            }
            Role::Idle => {}
        }
    }

    /// 首次调用分配会话 id（hex 串）
    fn assign_session_id(&mut self) -> String {
        self.session_id
            .get_or_insert_with(|| format!("{:x}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)))
            .clone()
    }

    /// 序列化响应入出流通道
    async fn send(&self, resp: rtsp_types::Response<Vec<u8>>) {
        let mut out = Vec::new();
        let _ = rtsp_types::Message::Response(resp).write(&mut out);
        let _ = self.out_tx.send(out).await;
    }

    /// interleaved `$` 帧处理：仅 ingest 录制态接收，通道匹配后喂 hub
    async fn handle_data(&mut self, data: &rtsp_types::Data<Vec<u8>>) {
        let Role::Ingest(ing) = &mut self.role else {
            return;
        };
        let Some(channel) = ing.rtp_channel else {
            return;
        };
        if !ing.recording || data.channel_id() != channel {
            return;
        }
        feed_interleaved(
            &ing.publisher,
            &mut ing.depay,
            &mut ing.feed,
            data.channel_id(),
            data.as_slice(),
            channel,
        )
        .await;
    }
}

/// 播放泵：循环 recv → 封包（PumpState 锁内）→ 出流通道。发布者下线 /
/// 被踢（recv None）/ 出流通道断开即结束（连接收尾侧 abort 兜底）。
fn spawn_play_pump(
    mut sub: Subscriber,
    pump: Arc<Mutex<PumpState>>,
    out_tx: mpsc::Sender<Vec<u8>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(packet) = sub.recv().await {
            let bytes = lock_pump(&pump).encode_packet(&packet);
            if !bytes.is_empty() && out_tx.send(bytes).await.is_err() {
                break;
            }
        }
    })
}

/// 锁毒化时取回内部数据继续工作（临界区内只有封包编码）
fn lock_pump(pump: &Mutex<PumpState>) -> MutexGuard<'_, PumpState> {
    pump.lock().unwrap_or_else(|p| p.into_inner())
}

/// 单连接处理：读循环（select 排空信号）+ 写任务 + 会话清理
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    hub: MediaHub,
    config: RtspConfig,
    mut drain: watch::Receiver<bool>,
) {
    stream.set_nodelay(true).ok();
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_CHANNEL_CAPACITY);
    let (mut rd, mut wr) = tokio::io::split(stream);
    // 写任务：排空出流通道（读循环与播放泵共用）
    let writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut state = ConnState {
        hub,
        remote: peer,
        // 克隆挂入 state；原句柄留在本函数，清尾 drop 才能关闭写任务通道
        out_tx: out_tx.clone(),
        auth_secret: if config.require_publish_auth {
            config.auth_secret
        } else {
            None
        },
        session_id: None,
        role: Role::Idle,
    };
    let read_timeout = Duration::from_secs(config.read_timeout_secs.max(1));
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; READ_BUFFER_SIZE];
    loop {
        // server 优雅关闭广播到达即收尾（biased：drain 优先于读）
        let n = tokio::select! {
            biased;
            _ = drain.changed() => break,
            read = tokio::time::timeout(read_timeout, rd.read(&mut chunk)) => {
                match read {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => n,
                }
            }
        };
        pending.extend_from_slice(&chunk[..n]);
        if pending.len() > MAX_MESSAGE_BYTES {
            break;
        }
        let mut broken = false;
        while let Some((msg, consumed)) = match parse_step(&pending) {
            Ok(step) => step,
            Err(_) => {
                // 报文损坏：断连（网络输入路径不做流内恢复）
                broken = true;
                None
            }
        } {
            pending.drain(..consumed);
            match msg {
                rtsp_types::Message::Request(req) => state.handle_request(req).await,
                rtsp_types::Message::Data(ref d) => state.handle_data(d).await,
                rtsp_types::Message::Response(_) => {}
            }
        }
        if broken {
            break;
        }
    }
    // 清理：泵停 + 发布者 Drop（流下线）+ 关出流通道（写任务退出）
    state.teardown_role();
    drop(state);
    drop(out_tx);
    let _ = writer.await;
}

// ============================================================
// 报文小工具
// ============================================================

/// 请求 URI 的发布/播放路径（去前导 `/`；空路径 None）
fn uri_path(url: &Url) -> Option<String> {
    let path = url.path().trim_matches('/');
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// 请求 URI 的 query → 鉴权参数表
fn url_query(url: &Url) -> HashMap<String, String> {
    match url.query() {
        Some(q) if !q.is_empty() => MediaRequest::parse_query(q),
        _ => HashMap::new(),
    }
}

/// 解析 Transport 头的 `interleaved=<rtp>-<rtcp>`；无则 None
fn parse_interleaved(transport: &str) -> Option<(u8, u8)> {
    for part in transport.split(';') {
        if let Some(v) = part.trim().strip_prefix("interleaved=") {
            let (a, b) = v.trim().split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

/// SETUP URI → SDP 轨下标（`trackID=N` 尾段 → N-1；其他形态 None）
fn setup_track_index(url: &Url) -> Option<usize> {
    let idx = url.path().rsplit('/').next()?.strip_prefix("trackID=")?;
    let n: usize = idx.trim().parse().ok()?;
    n.checked_sub(1)
}

/// hub AuthReject.status → RTSP 状态码（403/404/410 直映射，其余 500）
fn status_from_u16(code: u16) -> StatusCode {
    match code {
        403 => StatusCode::Forbidden,
        404 => StatusCode::NotFound,
        410 => StatusCode::Gone,
        _ => StatusCode::InternalServerError,
    }
}

// ============================================================
// 应答构造
// ============================================================

/// 应答构造基座：CSeq 必带；Session / Content-Type 可选；body 非空自动
/// Content-Length（rtsp-types 序列化器行为）
fn build_response(
    status: StatusCode,
    cseq: Option<u32>,
    session: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> rtsp_types::Response<Vec<u8>> {
    let mut b = rtsp_types::Response::builder(Version::V1_0, status);
    if let Some(cseq) = cseq {
        b = b.header(CSEQ, cseq.to_string());
    }
    if let Some(sid) = session {
        b = b.header(SESSION, sid);
    }
    if let Some(ct) = content_type {
        b = b.header(CONTENT_TYPE, ct);
    }
    b.build(body)
}

/// 通用应答
fn rtsp_response(
    status: StatusCode,
    cseq: Option<u32>,
    session: Option<&str>,
    body: Vec<u8>,
) -> rtsp_types::Response<Vec<u8>> {
    build_response(status, cseq, session, None, body)
}

/// OPTIONS 应答（附 Public 能力宣告）
fn rtsp_response_with_public(status: StatusCode, cseq: u32) -> rtsp_types::Response<Vec<u8>> {
    rtsp_types::Response::builder(Version::V1_0, status)
        .header(CSEQ, cseq.to_string())
        .header(PUBLIC, PUBLIC_METHODS)
        .build(Vec::new())
}

/// DESCRIBE 应答（application/sdp）
fn rtsp_response_with_content_type(
    status: StatusCode,
    cseq: u32,
    content_type: &str,
    body: Vec<u8>,
) -> rtsp_types::Response<Vec<u8>> {
    build_response(status, Some(cseq), None, Some(content_type), body)
}

/// SETUP 应答（Session + Transport 协商回显）
fn rtsp_response_with_transport(
    status: StatusCode,
    cseq: u32,
    session: &str,
    transport: &str,
) -> rtsp_types::Response<Vec<u8>> {
    let mut b = rtsp_types::Response::builder(Version::V1_0, status);
    b = b.header(CSEQ, cseq.to_string());
    // Session 头宣告存活超时（RFC 2326 §12.37）
    b = b.header(SESSION, format!("{session};timeout={SESSION_TIMEOUT}").as_str());
    b = b.header(TRANSPORT, transport);
    b.build(Vec::new())
}

// ============================================================
// SDP 生成与轨道描述
// ============================================================

/// SDP 轨道描述（DESCRIBE 生成侧）
struct SdpTrack {
    pt: u8,
    /// m= 行类别（video / audio）
    media: &'static str,
    /// rtpmap 编码名与时钟（"H264/90000"、"MPEG4-GENERIC/44100/2"）
    rtpmap: String,
    /// fmtp 参数（不带 "a=fmtp:<pt> " 前缀）
    fmtp: String,
    /// H264 参数集（keyframe 注入与 sprop 生成共用）
    h264_params: Option<(Vec<u8>, Vec<u8>)>,
}

/// TrackInfo → SDP 轨道描述；不支持的 codec 返回 None（透明跳过）
fn sdp_track(info: &TrackInfo) -> Option<SdpTrack> {
    match (info.kind, info.codec) {
        (TrackKind::Video, Codec::H264) => {
            let (sps, pps) = avcc_parameter_sets(&info.config)?;
            if sps.len() < 4 {
                return None;
            }
            let profile = format!("{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]);
            let mut fmtp = format!("packetization-mode=1;profile-level-id={profile}");
            fmtp.push_str(&format!(
                ";sprop-parameter-sets={},{}",
                base64::engine::general_purpose::STANDARD.encode(&sps),
                base64::engine::general_purpose::STANDARD.encode(&pps)
            ));
            Some(SdpTrack {
                pt: PT_H264,
                media: "video",
                rtpmap: "H264/90000".to_string(),
                fmtp,
                h264_params: Some((sps, pps)),
            })
        }
        (TrackKind::Audio, Codec::Aac) => {
            let (rate, channels) = aac_asc_info(&info.config)?;
            Some(SdpTrack {
                pt: PT_AAC,
                media: "audio",
                rtpmap: format!("MPEG4-GENERIC/{rate}/{channels}"),
                fmtp: format!(
                    "streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;\
                     indexdeltalength=3;config={}",
                    hex_upper(&info.config)
                ),
                h264_params: None,
            })
        }
        _ => None,
    }
}

/// 由 SDP 轨道描述生成 SDP 报文（session 级 control = `*`，track 级
/// `a=control:trackID=<序号>`；序号从 1 起，SETUP 按 trackID=N 定位）
fn build_sdp(path: &str, tracks: &[SdpTrack]) -> String {
    let sid = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut sdp = format!("v=0\r\no=- {sid} 1 IN IP4 0.0.0.0\r\ns={path}\r\nt=0 0\r\na=control:*\r\n");
    for (i, t) in tracks.iter().enumerate() {
        sdp.push_str(&format!(
            "m={} 0 RTP/AVP {}\r\na=rtpmap:{} {}\r\na=fmtp:{} {}\r\na=control:trackID={}\r\n",
            t.media, t.pt, t.pt, t.rtpmap, t.pt, t.fmtp, i + 1
        ));
    }
    sdp
}

/// avcC（AVCDecoderConfigurationRecord，不含 box 头）→（SPS, PPS）NAL
/// 本体（含 NAL 头字节；build_avcc 的逆运算，单 SPS 单 PPS 形态）。
/// 形态异常返回 None。
fn avcc_parameter_sets(config: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    // [0]=version [1..4]=profile [4]=0xFF [5]=0xE1(1 SPS) [6..8]=sps_len
    if config.len() < 8 || config[5] & 0x1F != 1 {
        return None;
    }
    let sps_len = usize::from(u16::from_be_bytes([config[6], config[7]]));
    let sps_end = 8usize.checked_add(sps_len)?;
    let sps = config.get(8..sps_end)?.to_vec();
    // [sps_end]=pps count(1) [sps_end+1..+3]=pps_len
    if *config.get(sps_end)? != 1 {
        return None;
    }
    let len_pos = sps_end.checked_add(1)?;
    let pps_len = usize::from(u16::from_be_bytes([
        *config.get(len_pos)?,
        *config.get(len_pos.checked_add(1)?)?,
    ]));
    let pps_start = len_pos.checked_add(2)?;
    let pps = config.get(pps_start..pps_start.checked_add(pps_len)?)?.to_vec();
    Some((sps, pps))
}

/// ASC（AudioSpecificConfig）→（采样率, 通道数）；MPEG4-GENERIC rtpmap
/// 生成用。AOT 扩展形态（31 → +6 位）与显式 24bit 采样率（index 15）
/// 均覆盖；解析失败 None。
fn aac_asc_info(config: &[u8]) -> Option<(u32, u8)> {
    fn bits(data: &[u8], pos: usize, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for i in 0..n {
            let at = pos + i as usize;
            let byte = *data.get(at / 8)?;
            let bit = (byte >> (7 - at % 8)) & 1;
            value = (value << 1) | u32::from(bit);
        }
        Some(value)
    }
    let mut pos = 0usize;
    let mut aot = bits(config, pos, 5)?;
    pos += 5;
    if aot == 31 {
        aot = 32 + bits(config, pos, 6)?;
        pos += 6;
    }
    let _ = aot;
    let freq_index = bits(config, pos, 4)?;
    pos += 4;
    let rate = if freq_index == 15 {
        let explicit = bits(config, pos, 24)?;
        pos += 24;
        explicit
    } else {
        const TABLE: [u32; 13] = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350,
        ];
        *TABLE.get(freq_index as usize).filter(|r| **r != 0)?
    };
    let channels = bits(config, pos, 4)?;
    if channels == 0 {
        return None;
    }
    Some((rate, channels as u8))
}

/// 大写十六进制串（ASC config 写入 fmtp）
fn hex_upper(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// 伪随机 u16（RTP 初始 seq）与 u32（SSRC）：unix 纳秒 ^ 单调计数
/// 派生（无密码学要求，避免引 rand）
fn random_u16() -> u16 {
    random_u64() as u16
}

fn random_u32() -> u32 {
    (random_u64() >> 16) as u32
}

fn random_u64() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x2545_F491_4F6C_DD1D, |d| d.as_nanos() as u64);
    nanos
        ^ NEXT_SESSION_ID
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 baseline 档 SPS（同 packet.rs / rtsp_pull 样例）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
    /// 44100Hz 双声道 AAC-LC 的 ASC
    const ASC_44100_STEREO: &[u8] = &[0x12, 0x10];

    fn sample_track(kind: TrackKind, codec: Codec, config: &[u8]) -> TrackInfo {
        TrackInfo {
            track_id: 1,
            kind,
            codec,
            config: config.to_vec(),
        }
    }

    #[test]
    fn avcc_parameter_sets_roundtrip() {
        let avcc = super::super::packet::build_avcc(SPS, PPS);
        let (sps, pps) = avcc_parameter_sets(&avcc).expect("extract from avcC");
        assert_eq!(sps, SPS);
        assert_eq!(pps, PPS);
        // 形态异常：截断 / SPS 数不符
        assert!(avcc_parameter_sets(&avcc[..6]).is_none());
        let mut two_sps = avcc.clone();
        two_sps[5] = 0xE2; // numOfSequenceParameterSets = 2
        assert!(avcc_parameter_sets(&two_sps).is_none());
    }

    #[test]
    fn aac_asc_info_variants() {
        // 44100Hz 双声道 AAC-LC（AOT=2, freq idx=4, ch=2）
        assert_eq!(aac_asc_info(ASC_44100_STEREO), Some((44100, 2)));
        // 显式采样率（idx=15）：AOT=2, idx=15, rate=16000(24bit), ch=1
        let mut bits_buf: Vec<bool> = Vec::new();
        let put = |v: u32, n: u32, buf: &mut Vec<bool>| {
            for i in (0..n).rev() {
                buf.push((v >> i) & 1 == 1);
            }
        };
        put(2, 5, &mut bits_buf); // AOT
        put(15, 4, &mut bits_buf); // freq index = 15
        put(16000, 24, &mut bits_buf); // explicit rate
        put(1, 4, &mut bits_buf); // channels
        while !bits_buf.len().is_multiple_of(8) {
            bits_buf.push(false);
        }
        let mut explicit = vec![0u8; bits_buf.len() / 8];
        for (i, bit) in bits_buf.iter().enumerate() {
            if *bit {
                explicit[i / 8] |= 1 << (7 - i % 8);
            }
        }
        assert_eq!(aac_asc_info(&explicit), Some((16000, 1)));
        // 通道数 0 → None
        assert_eq!(aac_asc_info(&[0x12, 0x00]), None);
    }

    #[test]
    fn sdp_track_and_build_sdp() {
        let avcc = super::super::packet::build_avcc(SPS, PPS);
        let video = sdp_track(&sample_track(TrackKind::Video, Codec::H264, &avcc))
            .expect("h264 sdp track");
        assert_eq!(video.pt, PT_H264);
        assert_eq!(video.media, "video");
        let sps_b64 = base64::engine::general_purpose::STANDARD.encode(SPS);
        let pps_b64 = base64::engine::general_purpose::STANDARD.encode(PPS);
        assert!(
            video.fmtp.contains(&format!("sprop-parameter-sets={sps_b64},{pps_b64}")),
            "fmtp 应带 sprop: {}",
            video.fmtp
        );
        assert!(video.fmtp.contains("profile-level-id=001fac"), "SPS[1..4]: {}", video.fmtp);

        let audio = sdp_track(&sample_track(TrackKind::Audio, Codec::Aac, ASC_44100_STEREO))
            .expect("aac sdp track");
        assert_eq!(audio.pt, PT_AAC);
        assert_eq!(audio.rtpmap, "MPEG4-GENERIC/44100/2");
        assert!(audio.fmtp.contains("mode=AAC-hbr"));
        assert!(audio.fmtp.contains("config=1210"));

        // 不支持 codec：H265 / Opus 跳过
        assert!(sdp_track(&sample_track(TrackKind::Video, Codec::H265, &[])).is_none());
        assert!(sdp_track(&sample_track(TrackKind::Audio, Codec::Opus, &[])).is_none());

        let sdp = build_sdp("live/cam", &[video, audio]);
        assert!(sdp.contains("v=0\r\n"), "SDP 版本行");
        assert!(sdp.contains("s=live/cam\r\n"), "会话名 = path");
        assert!(sdp.contains("a=control:*\r\n"), "session 级 control");
        assert!(sdp.contains("m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n"), "video m 行");
        assert!(sdp.contains("m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/44100/2\r\n"), "audio m 行");
        assert!(sdp.contains("a=control:trackID=1\r\n"), "track1");
        assert!(sdp.contains("a=control:trackID=2\r\n"), "track2");
    }

    fn play_track(kind: TrackKind) -> PlayTrack {
        let avcc = super::super::packet::build_avcc(SPS, PPS);
        let sdp_t = sdp_track(&sample_track(
            kind,
            match kind {
                TrackKind::Video => Codec::H264,
                TrackKind::Audio => Codec::Aac,
            },
            match kind {
                TrackKind::Video => &avcc,
                TrackKind::Audio => ASC_44100_STEREO,
            },
        ))
        .expect("sdp track");
        PlayTrack {
            track_id: 1,
            kind,
            channel: Some(0),
            pt: sdp_t.pt,
            seq: 100,
            ssrc: 0x1234_5678,
            h264_params: sdp_t.h264_params,
        }
    }

    /// 从 RTP 包取（seq, marker, payload）
    fn rtp_parts(pkt: &[u8]) -> (u16, bool, &[u8]) {
        assert_eq!(pkt[0] >> 6, 2, "RTP v2");
        let marker = pkt[1] & 0x80 != 0;
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        (seq, marker, &pkt[12..])
    }

    #[test]
    fn h264_packetize_single_nal_and_param_injection() {
        let mut track = play_track(TrackKind::Video);
        // 非关键帧单 NAL：不注入参数集，单包 marker=1
        let frame = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: {
                let mut p = vec![0, 0, 0, 1];
                p.extend_from_slice(&[0x41, 0x01, 0x02]);
                p
            },
        };
        let mut out = Vec::new();
        h264_packetize(&mut track, 0, &frame, &mut out);
        assert_eq!(out.len(), 1);
        let (seq, marker, payload) = rtp_parts(&out[0]);
        assert_eq!(seq, 100, "初始 seq");
        assert!(marker, "AU 末包 marker");
        assert_eq!(payload, &[0x41, 0x01, 0x02]);
        assert_eq!(track.seq, 101, "seq 推进");

        // 关键帧：SPS/PPS 注入（marker=0）+ IDR（marker=1），且帧内自带
        // 参数集被过滤（不重复发）
        let mut idr_payload = Vec::new();
        idr_payload.extend_from_slice(&[0, 0, 0, 1]);
        let mut sps_nal = vec![0x67u8];
        sps_nal.extend_from_slice(SPS);
        idr_payload.extend_from_slice(&sps_nal);
        idr_payload.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x11]);
        let keyframe = MediaPacket {
            track_id: 1,
            timestamp_ms: 100,
            keyframe: true,
            payload: idr_payload,
        };
        let mut out = Vec::new();
        h264_packetize(&mut track, 9000, &keyframe, &mut out);
        assert_eq!(out.len(), 3, "SPS + PPS + IDR（帧内 SPS 过滤）");
        let (_, m0, p0) = rtp_parts(&out[0]);
        assert!(!m0 && p0 == SPS, "注入的 SPS（NAL 本体）");
        let (_, _, p1) = rtp_parts(&out[1]);
        assert_eq!(p1, PPS, "注入的 PPS");
        let (_, m2, p2) = rtp_parts(&out[2]);
        assert!(m2, "IDR 为 AU 末包");
        assert_eq!(p2, &[0x65, 0x11], "IDR 载荷");
    }

    #[test]
    fn h264_packetize_fu_a_fragmentation() {
        let mut track = play_track(TrackKind::Video);
        let mut big_nal = vec![0x65u8];
        big_nal.extend((0..3000usize).map(|i| (i % 251) as u8));
        let frame = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: {
                let mut p = vec![0, 0, 0, 1];
                p.extend_from_slice(&big_nal);
                p
            },
        };
        let mut out = Vec::new();
        h264_packetize(&mut track, 0, &frame, &mut out);
        // 3000-1=2999 数据 → chunks(1400) = 3 片（1400+1400+199）
        assert_eq!(out.len(), 3);
        let indicator = (big_nal[0] & 0xE0) | NAL_FU_A;
        let fu_type = big_nal[0] & NAL_TYPE_MASK;
        for (i, pkt) in out.iter().enumerate() {
            let (_, marker, payload) = rtp_parts(pkt);
            assert_eq!(payload[0], indicator, "FU indicator");
            let expect_bits = match i {
                0 => 0x80u8,
                2 => 0x40u8,
                _ => 0x00u8,
            };
            assert_eq!(payload[1], expect_bits | fu_type, "FU header S/E 位");
            assert_eq!(marker, i == 2, "marker 仅末片");
        }
        // 重构：三片数据拼回原 NAL
        let mut rebuilt = vec![big_nal[0]];
        for pkt in &out {
            rebuilt.extend_from_slice(&rtp_parts(pkt).2[2..]);
        }
        assert_eq!(rebuilt, big_nal);
    }

    #[test]
    fn aac_packetize_rfc3640_shape() {
        let mut track = play_track(TrackKind::Audio);
        let frame = vec![0x21, 0x0C, 0xAA, 0xBB];
        let packet = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: frame.clone(),
        };
        let mut out = Vec::new();
        aac_packetize(&mut track, 4410, &packet, &mut out);
        assert_eq!(out.len(), 1);
        let (_, marker, payload) = rtp_parts(&out[0]);
        assert!(marker, "AAC 恒 marker");
        // AU-headers-length=16 + AU-header=(4<<3)|0 + 帧数据
        assert_eq!(&payload[..2], &16u16.to_be_bytes());
        assert_eq!(&payload[2..4], &((4u16) << 3).to_be_bytes());
        assert_eq!(&payload[4..], &frame[..]);
        // 超长帧丢弃
        let big = MediaPacket {
            track_id: 1,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![0u8; 0x2000],
        };
        let mut out = Vec::new();
        aac_packetize(&mut track, 0, &big, &mut out);
        assert!(out.is_empty(), "13 位 size 上限外的帧丢弃");
    }

    #[test]
    fn pump_encode_packet_channels_and_base() {
        let mut pump = PumpState {
            base_ms: None,
            tracks: vec![PlayTrack {
                track_id: 7,
                kind: TrackKind::Video,
                channel: Some(2),
                pt: PT_H264,
                seq: 5,
                ssrc: 42,
                h264_params: Some((SPS.to_vec(), PPS.to_vec())),
            }],
        };
        let frame = MediaPacket {
            track_id: 7,
            timestamp_ms: 1000,
            keyframe: true,
            payload: vec![0, 0, 0, 1, 0x65, 0x01],
        };
        let bytes = pump.encode_packet(&frame);
        // 写块 = 3 个 interleaved 帧拼接（SPS/PPS/IDR）：'$' + channel + len + RTP
        assert_eq!(bytes[0], b'$');
        assert_eq!(bytes[1], 2, "SETUP 分配的通道");
        let mut cursor = 0usize;
        let mut frames = 0;
        while cursor < bytes.len() {
            let len = u16::from_be_bytes([bytes[cursor + 2], bytes[cursor + 3]]) as usize;
            cursor += 4 + len;
            frames += 1;
        }
        assert_eq!(cursor, bytes.len(), "写块内帧长度自洽");
        assert_eq!(frames, 3, "keyframe 注入 SPS/PPS + IDR");
        // base 归零：首包 1000ms → ts=0
        let first_len = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        let rtp = &bytes[4..4 + first_len];
        let ts = u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]);
        assert_eq!(ts, 0, "首包时间戳归零");
        // 未知轨道静默跳过
        let other = MediaPacket {
            track_id: 99,
            timestamp_ms: 1,
            keyframe: false,
            payload: vec![1, 2, 3],
        };
        assert!(pump.encode_packet(&other).is_empty());
    }

    #[test]
    fn uri_and_transport_helpers() {
        let url = Url::parse("rtsp://127.0.0.1:8554/live/cam?token=abc").expect("url");
        assert_eq!(uri_path(&url).as_deref(), Some("live/cam"));
        let q = url_query(&url);
        assert_eq!(q.get("token").map(String::as_str), Some("abc"));
        let bare = Url::parse("rtsp://h/").expect("url");
        assert_eq!(uri_path(&bare), None);

        assert_eq!(
            parse_interleaved("RTP/AVP/TCP;unicast;interleaved=0-1"),
            Some((0, 1))
        );
        assert_eq!(parse_interleaved("RTP/AVP/UDP;client_port=1-2"), None);

        let track_url = Url::parse("rtsp://h/live/trackID=2").expect("url");
        assert_eq!(setup_track_index(&track_url), Some(1));
        let stream_url = Url::parse("rtsp://h/live").expect("url");
        assert_eq!(setup_track_index(&stream_url), None);
        let zero = Url::parse("rtsp://h/live/trackID=0").expect("url");
        assert_eq!(setup_track_index(&zero), None);

        assert_eq!(status_from_u16(403), StatusCode::Forbidden);
        assert_eq!(status_from_u16(410), StatusCode::Gone);
        assert_eq!(status_from_u16(404), StatusCode::NotFound);
        assert_eq!(status_from_u16(500), StatusCode::InternalServerError);
    }

    #[test]
    fn response_headers_shape() {
        let resp = rtsp_response_with_transport(StatusCode::Ok, 3, "6789", "RTP/AVP/TCP;interleaved=0-1");
        let mut out = Vec::new();
        rtsp_types::Message::Response(resp).write(&mut out).expect("serialize");
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("RTSP/1.0 200 OK\r\n"), "状态行: {text}");
        assert!(text.contains("CSeq: 3\r\n"));
        assert!(text.contains("Session: 6789;timeout=60\r\n"), "Session 头带存活超时宣告: {text}");
        assert!(text.contains("Transport: RTP/AVP/TCP;interleaved=0-1\r\n"));

        let sdp_body = b"v=0\r\n".to_vec();
        let resp = rtsp_response_with_content_type(StatusCode::Ok, 1, "application/sdp", sdp_body);
        let mut out = Vec::new();
        rtsp_types::Message::Response(resp).write(&mut out).expect("serialize");
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("Content-Type: application/sdp\r\n"), "{text}");
        assert!(text.contains("Content-Length: 5\r\n"), "body 非空自动长度: {text}");

        let resp = rtsp_response_with_public(StatusCode::Ok, 2);
        let mut out = Vec::new();
        rtsp_types::Message::Response(resp).write(&mut out).expect("serialize");
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("Public: OPTIONS, DESCRIBE"), "{text}");
    }
}
