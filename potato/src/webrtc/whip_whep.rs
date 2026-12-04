//! WHIP / WHEP（WebRTC-HTTP Ingestion / Egress Protocol）标准端点模块。
//!
//! 实现 draft-ietf-wish-whip 形态的 HTTP 信令端点，支持两种后端形态：
//!
//! **hub 形态**（[`WhipWhepHandler::with_hub`]，需 `media` feature；
//! video.md 4.2/6.4 节口径）：媒体总线（StreamHub）直连——`POST
//! {mount}/{app}/{stream}` 携带 SDP offer → 鉴权（`hub.publish` /
//! `hub.subscribe`）→ `201` + answer SDP + `Location:
//! {mount}/{app}/{stream}/{session_id}`；`DELETE {mount}/{app}/{stream}/
//! {session_id}` 销毁会话。WHIP 推流会话把远端 RTP 经
//! [`RtpInbound`](crate::webrtc::hub_bridge::RtpInbound) 解包为
//! [`MediaPacket`](crate::media::MediaPacket) 注入 hub（Publisher 生命周期
//! 与会话绑定，DELETE/断连即下线）；WHEP 拉流会话订阅 hub，经
//! [`RtpOutbound`](crate::webrtc::hub_bridge::RtpOutbound) 打包 RTP 写入
//! 本地轨下发。hub 形态完全不经房间（video.md 第 8 节「房间改为 hub 内
//! stream」），PC 的 MediaEngine 收窄为仅 H264(packetization-mode=1) +
//! Opus——透传不转码约束（hub [`Codec`](crate::media::Codec) 枚举无
//! VP8/VP9，缺省注册集会让其协商进来产生 hub 无法表示的轨）。
//!
//! **room 形态**（legacy，[`WhipWhepHandler::new`] /
//! [`WhipWhepHandler::with_mount`]）：共享进程级单例房间（[`shared_room`]），
//! `POST {mount}` / `DELETE {mount}/{session_id}` 语义，与 WebSocket 信令
//! 的 SFU 房间衔接。该形态保留既有行为零破坏（含 VP8 转发），仅作过渡；
//! 新部署用 hub 形态。
//!
//! 与 WHIP/WEP 规范的差异（实现口径）：
//! - **非 trickle（vanilla ICE）**：webrtc crate 的候选收集在
//!   `set_local_description` 之后异步进行，本模块等待收集完成（上限
//!   [`GATHER_TIMEOUT`]，超时回退无候选 answer）后取 `local_description()`
//!   （核心会把已收集候选内嵌进 SDP），offer/answer 自带全部 ICE 候选，
//!   因此不实现 WHIP 的 PATCH trickle ICE 扩展（PATCH → 405）。
//! - **默认仅 host 候选**：PeerConnection 的 ICE 配置留空（无 STUN/TURN），
//!   WHIP/WHEP 服务端通常部署在客户端可达的直连网络，外部候选依赖留待
//!   需要时经配置入口扩展。
//! - **AAC→Opus 不转码**（产品拍板口径）：hub 轨道无任何 WebRTC 可传
//!   codec（纯 AAC 音轨 / H265 视频轨）时 WHEP 回 415 并提示改用
//!   HTTP-FLV/HLS；混合流（视频 + AAC 音频）只发视频轨。
//! - **PLI 尽力而为**：WHEP 订阅建立时对同 hub path 的 WHIP 发布轨发
//!   RTCP PLI（RFC 4585）请求关键帧；发布轨由处理器内登记表维护
//!   （会话注册/注销时增删）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState,
    RTCSessionDescription,
};

#[cfg(feature = "media")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "media")]
use rtc::media_stream::MediaStreamTrack;
#[cfg(feature = "media")]
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RTCPFeedback, RtpCodecKind,
};
#[cfg(feature = "media")]
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
#[cfg(feature = "media")]
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
#[cfg(feature = "media")]
use webrtc::media_stream::track_local::TrackLocal;

use crate::utils::path::normalize_mount;
use crate::webrtc::peer::Peer;
use crate::webrtc::room::Room;
use crate::{HttpMethod, HttpRequest, HttpResponse};

#[cfg(feature = "media")]
use crate::media::{AuthReject, Codec, MediaHub, MediaProtocol, MediaRequest, TrackInfo};
#[cfg(feature = "media")]
use crate::webrtc::hub_bridge::{InboundEvent, RtpInbound, RtpOutbound};

/// answer 前等待 ICE 候选收集完成的上限（非 trickle，超时回退无候选 answer）
const GATHER_TIMEOUT: Duration = Duration::from_secs(3);

/// WHIP/WHEP 共享房间的房间号（进程级单例，HTTP 端点专用；legacy room 形态）
const SHARED_ROOM_ID: &str = "whip-whep";
/// 共享房间最大人数（与 [`crate::webrtc::WebRTCConfig`] 默认值一致）
const SHARED_ROOM_MAX_PEERS: u32 = 100;

/// hub 形态媒体泵的空闲轮询节拍：DELETE 置位关闭标志后泵在此周期内退出
#[cfg(feature = "media")]
const PUMP_IDLE_TICK: Duration = Duration::from_millis(300);

/// WHEP 起流前等轨道表非空的上限
#[cfg(feature = "media")]
const WAIT_TRACKS_TIMEOUT: Duration = Duration::from_secs(5);

/// WHEP 订阅泵等 PC 完全建连（ICE+DTLS）的上限：建连前写出的 RTP 会被
/// 传输层丢弃，超时视为对端不可达，泵退出。
#[cfg(feature = "media")]
const CONNECT_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// WHIP/WHEP 端点共享的进程级单例房间（legacy room 形态专用）。
///
/// WHIP 与 WHEP 是两个独立挂载的处理器实例，推拉流衔接依赖二者看到
/// 同一个房间；OnceLock 保证同进程内所有实例复用同一 [`Room`]。
/// hub 形态（[`WhipWhepHandler::with_hub`]）不经房间，流衔接在 hub 内。
fn shared_room() -> Arc<Room> {
    static ROOM: OnceLock<Arc<Room>> = OnceLock::new();
    ROOM.get_or_init(|| Arc::new(Room::new(SHARED_ROOM_ID, SHARED_ROOM_MAX_PEERS)))
        .clone()
}

/// hub 形态发布轨登记项：WHEP 订阅建立时按 hub path 找同流发布轨发 PLI
#[cfg(feature = "media")]
struct PublisherTrack {
    hub_path: String,
    session_id: String,
    /// 远端轨 id（注销粒度：同会话多轨独立泵，按轨注销）
    remote_track_id: String,
    track: Arc<dyn TrackRemote>,
}

/// 发布轨登记表（处理器与各 WHIP 发布泵共享）
#[cfg(feature = "media")]
type PublisherTrackRegistry = Arc<Mutex<Vec<PublisherTrack>>>;

/// hub 形态 WHIP 发布泵上下文（on_track 处理器 → 泵任务传递）
#[cfg(feature = "media")]
#[derive(Clone)]
struct HubInboundCtx {
    publisher: Arc<crate::media::Publisher>,
    /// hub 句柄：PC 异常关闭（Closed/Failed）时显式踢流下线用——PC 内部
    /// 存在引用环（PeerConnectionRef ↔ transceiver），handler 的 Drop 不可
    /// 依赖，publisher 离线必须显式触发
    hub: MediaHub,
    hub_path: String,
    session_id: String,
    /// 会话关闭标志（DELETE 置位，泵退出）
    closed: Arc<AtomicBool>,
    registry: PublisherTrackRegistry,
}

#[cfg(feature = "media")]
impl HubInboundCtx {
    /// 登记表访问（锁毒化时取回内部数据继续工作：临界区内只有无 panic
    /// 风险的表操作）
    fn lock_registry(&self) -> std::sync::MutexGuard<'_, Vec<PublisherTrack>> {
        self.registry.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// WHIP/WHEP 会话
struct WhipWhepSession {
    /// 房间内的 peer_id（与 session_id 同值）
    peer_id: String,
    /// 会话的 PeerConnection（DELETE 时兜底关闭）
    peer_connection: Arc<dyn PeerConnection>,
    /// hub 形态：媒体泵关闭标志（DELETE 置位，泵 ≤[`PUMP_IDLE_TICK`] 退出）
    #[cfg(feature = "media")]
    hub_close: Option<Arc<AtomicBool>>,
    /// hub 形态 WHIP 会话的发布 path（DELETE 时显式踢流下线：PC 内部
    /// 引用环使 publisher 的 Drop 兜底不可依赖，见 [`HubInboundCtx`]）
    #[cfg(feature = "media")]
    hub_publish_path: Option<String>,
}

/// WHIP/WHEP HTTP 信令端点
///
/// 两种后端形态（互斥，构造期决定）：
/// - room 形态（[`Self::new`] / [`Self::with_mount`]）：`room = Some`、
///   hub 无，路径 `{mount}` / `{mount}/{session_id}`；
/// - hub 形态（[`Self::with_hub`]）：room 无、`hub = Some`，路径
///   `{mount}/{app}/{stream}[/{session_id}]`。
pub struct WhipWhepHandler {
    /// true = WHIP（推流端点），false = WHEP（拉流端点）
    publish: bool,
    /// 挂载前缀（"/whip" 或 "/whep"，可 with_mount 覆盖）
    mount_path: String,
    /// session_id -> 会话
    sessions: Mutex<HashMap<String, WhipWhepSession>>,
    /// legacy room 形态的共享房间（hub 形态为 None）
    room: Option<Arc<Room>>,
    /// hub 形态的媒体总线（room 形态为 None）
    #[cfg(feature = "media")]
    hub: Option<MediaHub>,
    /// hub 形态发布轨登记表（PLI 尽力而为用）
    #[cfg(feature = "media")]
    publisher_tracks: PublisherTrackRegistry,
}

/// PeerConnection 事件处理器：等待候选收集完成 + WHIP 远端 track 泵转发。
///
/// hub 形态（`hub_inbound` 在位）：RTP 经 [`RtpInbound`] 解包注入 hub；
/// room 形态（legacy）：等待 `{peer_id}_rtp` 转发器出现后把 RTP 包泵进
/// broadcast sender。on_ice_candidate 不外发（非 trickle，候选由核心内嵌
/// 进 local description）。
struct WhipWhepPeerHandler {
    room: Option<Arc<Room>>,
    peer_id: String,
    gather_complete_tx: tokio::sync::watch::Sender<bool>,
    forward_media: bool,
    /// hub 形态 WHIP 发布上下文（None = room 形态或 WHEP）
    #[cfg(feature = "media")]
    hub_inbound: Option<HubInboundCtx>,
    /// PC 完全建连（ICE+DTLS）信号（hub 形态在位，WHEP 订阅泵据此等待
    /// 建连后再写 RTP；None = room 形态，无下行泵）
    #[cfg(feature = "media")]
    conn_connected_tx: Option<tokio::sync::watch::Sender<bool>>,
}

#[async_trait]
impl PeerConnectionEventHandler for WhipWhepPeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.send(true);
        }
    }

    /// PC 状态 → Connected（ICE+DTLS 均就绪）即点亮建连信号：此前写出的
    /// RTP 会被传输层丢弃（WHEP 下行泵的写入门控依据）。Closed/Failed 时
    /// 对 WHIP 发布会话显式踢流下线（断连即下线；publisher 的 Drop 兜底
    /// 因 PC 内部引用环不可依赖）。
    #[cfg(feature = "media")]
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            if let Some(tx) = &self.conn_connected_tx {
                let _ = tx.send(true);
            }
        }
        if matches!(
            state,
            RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed
        ) {
            if let Some(ctx) = &self.hub_inbound {
                let _ = ctx.hub.kick_publisher(&ctx.hub_path);
            }
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if !self.forward_media {
            return;
        }

        // hub 形态：解包注入 hub（每远端轨一个泵任务）
        #[cfg(feature = "media")]
        if let Some(ctx) = &self.hub_inbound {
            let ctx = ctx.clone();
            tokio::spawn(whip_hub_pump(track, ctx));
            return;
        }

        // room 形态（legacy）：泵进房间 RTP 转发器
        let Some(room) = self.room.clone() else {
            return;
        };
        let peer_id = self.peer_id.clone();
        tokio::spawn(async move {
            let forwarder_key = format!("{peer_id}_rtp");
            // 最多等待 5 秒；转发器被删除（会话销毁）后退出而非永久自旋
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let sender = loop {
                {
                    let forwarders = room.rtp_forwarders.lock().await;
                    if let Some(sender) = forwarders.get(&forwarder_key) {
                        break sender.clone();
                    }
                }
                if std::time::Instant::now() >= deadline {
                    eprintln!("等待 {forwarder_key} 的 RTP 转发器超时，放弃转发");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };

            while let Some(event) = track.poll().await {
                if let TrackRemoteEvent::OnRtpPacket(packet) = event {
                    let _ = sender.send(packet);
                } else if matches!(event, TrackRemoteEvent::OnEnded) {
                    break;
                }
            }
        });
    }
}

impl WhipWhepHandler {
    /// 创建端点：`publish = true` 建 WHIP（推流，挂载 `/whip`），
    /// `publish = false` 建 WHEP（拉流，挂载 `/whep`）。
    ///
    /// legacy room 形态：推拉流经进程级单例房间衔接（见模块文档）。
    pub fn new(publish: bool) -> Arc<Self> {
        Self::with_mount(if publish { "/whip" } else { "/whep" }, publish)
    }

    /// 以自定义挂载路径与推拉方向创建端点（路径自动归一化为 `/xxx` 形态）。
    /// legacy room 形态，语义同 [`Self::new`]。
    pub fn with_mount(mount: impl Into<String>, publish: bool) -> Arc<Self> {
        Arc::new(Self {
            publish,
            mount_path: normalize_mount(&mount.into()),
            sessions: Mutex::new(HashMap::new()),
            room: Some(shared_room()),
            #[cfg(feature = "media")]
            hub: None,
            #[cfg(feature = "media")]
            publisher_tracks: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// hub 形态端点：媒体总线（StreamHub）直连，不经房间。
    ///
    /// - WHIP（`publish = true`）：`POST {mount}/{app}/{stream}` →
    ///   `hub.publish` 鉴权 + 会话绑定的 Publisher（解包 RTP 注入 hub）；
    /// - WHEP（`publish = false`）：`POST {mount}/{app}/{stream}` →
    ///   `hub.subscribe` 鉴权 + 订阅泵（hub 包打包 RTP 下发）。
    ///
    /// 需 `media` feature。
    #[cfg(feature = "media")]
    pub fn with_hub(mount: impl Into<String>, publish: bool, hub: MediaHub) -> Arc<Self> {
        Arc::new(Self {
            publish,
            mount_path: normalize_mount(&mount.into()),
            sessions: Mutex::new(HashMap::new()),
            room: None,
            hub: Some(hub),
            publisher_tracks: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// 当前存活会话数
    pub fn session_count(&self) -> usize {
        self.lock_sessions().len()
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, WhipWhepSession>> {
        // 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的表操作）
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 管线挂载入口：路径不匹配挂载前缀返回 `None`，匹配则完整处理。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        // hub 形态走独立分支（多段路径 = {app}/{stream}，与 room 形态的
        // 单段 session 语义不同）
        #[cfg(feature = "media")]
        if self.hub.is_some() {
            return self.handle_request_hub(req).await;
        }
        self.handle_request_room(req).await
    }

    // ====================================================================
    // room 形态（legacy）：{mount} / {mount}/{session_id}
    // ====================================================================

    /// room 形态请求分发（原 `{mount}` / `{mount}/{session_id}` 语义不变）
    async fn handle_request_room(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let path = req.url_path.as_str();
        let mount = self.mount_path.as_str();

        // 拆挂载点本体与资源 id：本体 = 恰好挂载路径（可带尾 '/'）；
        // 资源 = 挂载路径 + '/' + 单段 id（段内不得再含 '/'）；其余不匹配。
        let is_mount;
        let id: Option<String>;
        match path.strip_prefix(mount) {
            None => return None,
            Some("") => {
                is_mount = true;
                id = None;
            }
            Some(rest) => {
                let Some(id_part) = rest.strip_prefix('/') else {
                    // /whipabc 之类前缀相似路径不属于本挂载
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

        let response = match (req.method, id.as_deref()) {
            // OPTIONS 能力发现：CORS 头由管线既有 CORS 体系附加，此处不特殊处理
            (HttpMethod::OPTIONS, _) => HttpResponse::empty().with_status(200),
            (HttpMethod::POST, None) if is_mount => self.handle_ingest_room(req).await,
            (HttpMethod::DELETE, Some(id)) => self.handle_delete_room(id).await,
            // trickle ICE（PATCH）不实现：offer/answer 内嵌全部 ICE 候选
            (HttpMethod::PATCH, _) => HttpResponse::text(
                "trickle ICE (PATCH) not supported; SDP carries all ICE candidates",
            )
            .with_status(405),
            _ => HttpResponse::text("method not allowed").with_status(405),
        };
        Some(response)
    }

    /// room 形态 POST {mount}：校验 Content-Type 与 SDP → 建 PeerConnection
    /// 协商 answer → 201 + answer SDP + Location 头。
    async fn handle_ingest_room(&self, req: &mut HttpRequest) -> HttpResponse {
        let sdp_text = match parse_sdp_offer(req) {
            Ok(sdp) => sdp,
            Err(res) => return *res,
        };

        let session_id = uuid::Uuid::new_v4().to_string();
        let Some(room) = self.room.clone() else {
            return HttpResponse::text("handler not bound to a room").with_status(500);
        };

        let (peer_connection, mut gather_rx) = match self
            .build_room_peer_connection(room.clone(), &session_id, self.publish)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("创建 WHIP/WHEP PeerConnection 失败: {e}");
                return HttpResponse::text("peer connection error").with_status(500);
            }
        };

        if let Err(res) = apply_remote_offer(&peer_connection, &sdp_text).await {
            return *res;
        }

        // WHEP：房间内已有推流 peer（publishing 且转发器在位）则接流；
        // 顺序与 server.rs handle_subscribe 同构（set_remote → add_peer →
        // forward_track → create_answer）。无发布者时跳过，answer 无媒体转发。
        let mut peer_added = false;
        if !self.publish {
            let publisher_id = find_publisher_peer_id(&room).await;
            let mut peer = Peer::new(&session_id, &room.room_id, peer_connection.clone());
            if let Some(publisher) = &publisher_id {
                peer.add_subscription(publisher.clone());
            }
            match room.add_peer(&session_id, Arc::new(peer)).await {
                Ok(()) => peer_added = true,
                Err(e) => {
                    eprintln!("WHEP 会话加入房间失败: {e}");
                    let _ = peer_connection.close().await;
                    return HttpResponse::text("room unavailable").with_status(503);
                }
            }
            if let Some(publisher_id) = publisher_id {
                if let Err(e) = room.forward_track(&publisher_id, &session_id).await {
                    // 接流失败回退空媒体 answer（仍 201，WHEP 允许）
                    eprintln!("WHEP 接流失败（回退空媒体 answer）: {e}");
                }
            }
        }

        let answer_sdp = match create_gathered_answer(&peer_connection, &mut gather_rx).await {
            Ok(sdp) => sdp,
            Err(e) => {
                eprintln!("WHIP/WHEP 协商失败: {e}");
                if peer_added {
                    let _ = room.remove_peer(&session_id).await;
                }
                let _ = peer_connection.close().await;
                return HttpResponse::text("negotiation failed").with_status(500);
            }
        };

        // WHIP：注册进房间并建 RTP 转发器（顺序与 server.rs handle_offer 同构：
        // 协商完成后 publishing=true + forwarder，远端 track 到达即泵入房间）
        if self.publish {
            let mut peer = Peer::new(&session_id, &room.room_id, peer_connection.clone());
            peer.set_publishing(true);
            if let Err(e) = room.add_peer(&session_id, Arc::new(peer)).await {
                eprintln!("WHIP 会话加入房间失败: {e}");
                let _ = peer_connection.close().await;
                return HttpResponse::text("room unavailable").with_status(503);
            }
            if let Err(e) = room.create_rtp_forwarder(&session_id).await {
                eprintln!("创建 RTP 转发器失败: {e}");
                let _ = room.remove_peer(&session_id).await;
                let _ = peer_connection.close().await;
                return HttpResponse::text("forwarder error").with_status(500);
            }
        }

        self.lock_sessions().insert(
            session_id.clone(),
            WhipWhepSession {
                peer_id: session_id.clone(),
                peer_connection,
                #[cfg(feature = "media")]
                hub_close: None,
                #[cfg(feature = "media")]
                hub_publish_path: None,
            },
        );

        let mut res = HttpResponse::text(answer_sdp).with_status(201);
        res.add_header("Content-Type".into(), "application/sdp".into());
        res.add_header(
            "Location".into(),
            format!("{}/{session_id}", self.mount_path).into(),
        );
        res
    }

    /// room 形态 DELETE {mount}/{session_id}：销毁会话（房间移除 peer 会
    /// 关闭 PeerConnection 并清理轨道与转发器）。
    async fn handle_delete_room(&self, session_id: &str) -> HttpResponse {
        let Some(session) = self.lock_sessions().remove(session_id) else {
            return HttpResponse::not_found();
        };
        if let Some(room) = &self.room {
            if let Err(e) = room.remove_peer(&session.peer_id).await {
                eprintln!("从房间移除会话 {} 失败: {e}", session.peer_id);
                let _ = session.peer_connection.close().await;
            }
        }
        HttpResponse::empty().with_status(200)
    }

    /// room 形态会话 PeerConnection（与 server.rs 的 build_peer_connection
    /// 同构；ICE 配置留空：默认仅收集 host 候选，见模块文档差异说明；
    /// MediaEngine 用缺省注册集——VP8 等仅此形态支持）
    async fn build_room_peer_connection(
        &self,
        room: Arc<Room>,
        peer_id: &str,
        forward_media: bool,
    ) -> anyhow::Result<(Arc<dyn PeerConnection>, tokio::sync::watch::Receiver<bool>)> {
        let config = RTCConfigurationBuilder::new().build();
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let (gather_complete_tx, gather_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(WhipWhepPeerHandler {
            room: Some(room),
            peer_id: peer_id.to_string(),
            gather_complete_tx,
            forward_media,
            #[cfg(feature = "media")]
            hub_inbound: None,
            #[cfg(feature = "media")]
            conn_connected_tx: None,
        });
        let peer_connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media_engine)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0".to_string(), "127.0.0.1:0".to_string()]) // 0.21 起 0.0.0.0 展开为各非 loopback 接口并跳过回环；显式列出 127.0.0.1 保 loopback 候选（rtc-ice 无 loopback 开关）
                .build()
                .await?,
        );
        Ok((peer_connection, gather_rx))
    }
}

// ========================================================================
// hub 形态（with_hub）：{mount}/{app}/{stream}[/{session_id}]
// ========================================================================

#[cfg(feature = "media")]
impl WhipWhepHandler {
    /// hub 形态请求分发。
    ///
    /// 路径语义（与 room 形态不同）：`POST {mount}[/{app}/{stream}]`、
    /// `DELETE {mount}/{app}/{stream}/{session_id}`；`OPTIONS` 200、
    /// `PATCH` 405（非 trickle）、其余 405；前缀相似路径（如 `/whipabc`）
    /// 返回 None 回落普通路由。
    async fn handle_request_hub(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let path = req.url_path.as_str();
        let mount = self.mount_path.as_str();
        let rest = path.strip_prefix(mount)?;
        // 恰好挂载本体（/whip 或 /whip/）属于本挂载：segments 为空，POST
        // 回 400「path must be {app}/{stream}」；前缀相似路径（/whipabc）
        // 不属于，返回 None 回落普通路由
        let rest = match rest.strip_prefix('/') {
            Some(r) => r,
            None if rest.is_empty() => "",
            None => return None,
        };
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();

        let response = match req.method {
            HttpMethod::OPTIONS => HttpResponse::empty().with_status(200),
            HttpMethod::PATCH => HttpResponse::text(
                "trickle ICE (PATCH) not supported; SDP carries all ICE candidates",
            )
            .with_status(405),
            HttpMethod::POST => {
                let hub_path = segments.join("/");
                if !hub_path.contains('/') {
                    // 空（POST {mount}）或单段 = 无流名：hub 形态要求 {app}/{stream}
                    HttpResponse::text("path must be {app}/{stream}").with_status(400)
                } else {
                    self.handle_ingest_hub(req, &hub_path).await
                }
            }
            HttpMethod::DELETE => {
                if segments.len() < 3 {
                    // hub 形态 DELETE 要求 {app}/{stream}/{session_id}
                    HttpResponse::not_found()
                } else {
                    let session_id = segments[segments.len() - 1].to_string();
                    let hub_path = segments[..segments.len() - 1].join("/");
                    self.handle_delete_hub(&hub_path, &session_id).await
                }
            }
            _ => HttpResponse::text("method not allowed").with_status(405),
        };
        Some(response)
    }

    /// hub 形态 POST {mount}/{app}/{stream}：按推拉方向分别走
    /// [`Self::ingest_hub_whip`] / [`Self::ingest_hub_whep`]。
    async fn handle_ingest_hub(&self, req: &mut HttpRequest, hub_path: &str) -> HttpResponse {
        let sdp_text = match parse_sdp_offer(req) {
            Ok(sdp) => sdp,
            Err(res) => return *res,
        };
        if self.publish {
            self.ingest_hub_whip(req, hub_path, sdp_text).await
        } else {
            self.ingest_hub_whep(req, hub_path, sdp_text).await
        }
    }

    /// 鉴权请求构造：url query → url_params、client_addr → remote_addr
    fn build_media_request(&self, hub_path: &str, req: &HttpRequest) -> MediaRequest {
        let mut mreq = MediaRequest::publish(
            hub_path,
            if self.publish {
                MediaProtocol::Whip
            } else {
                MediaProtocol::Whep
            },
        );
        mreq.url_params = req
            .url_query
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
            .collect();
        mreq.remote_addr = req.client_addr;
        mreq
    }

    /// AuthReject → 按钩子给定的 HTTP 语义状态码（403 无效 / 410 过期）回响应
    fn auth_reject_response(reject: AuthReject) -> HttpResponse {
        HttpResponse::text(reject.reason).with_status(reject.status)
    }

    /// hub 形态 WHIP：鉴权（hub.publish）→ 收窄引擎建 PC → 协商 → 会话
    /// 注册（Publisher 生命周期与会话绑定，DELETE/断连即下线——下线靠
    /// DELETE 显式 [`MediaHub::kick_publisher`] 与 PC Closed/Failed 钩子
    /// 兜底，publisher 的 Drop 不可依赖：PC 内部存在引用环）。
    async fn ingest_hub_whip(
        &self,
        req: &mut HttpRequest,
        hub_path: &str,
        sdp_text: String,
    ) -> HttpResponse {
        let Some(hub) = self.hub.as_ref() else {
            return HttpResponse::text("handler not bound to a hub").with_status(500);
        };
        let mreq = self.build_media_request(hub_path, req);
        // 鉴权钩子/webhook 在 hub.publish 内完成；拒绝按 status 回 403/410
        let publisher = match hub.publish(&mreq).await {
            Ok(p) => Arc::new(p),
            Err(reject) => return Self::auth_reject_response(reject),
        };

        let session_id = uuid::Uuid::new_v4().to_string();
        let closed = Arc::new(AtomicBool::new(false));
        let (peer_connection, mut gather_rx, _conn_rx) = match self
            .build_hub_peer_connection(
                &session_id,
                Some(HubInboundCtx {
                    publisher: publisher.clone(),
                    hub: hub.clone(),
                    hub_path: hub_path.to_string(),
                    session_id: session_id.clone(),
                    closed: closed.clone(),
                    registry: self.publisher_tracks.clone(),
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("创建 WHIP PeerConnection 失败: {e}");
                // PC 未建成：handler 不在位，显式踢流下线
                let _ = hub.kick_publisher(hub_path);
                return HttpResponse::text("peer connection error").with_status(500);
            }
        };

        if let Err(res) = apply_remote_offer(&peer_connection, &sdp_text).await {
            // 协商失败：PC 状态机不会到 Closed/Failed（对端未连），显式踢流
            let _ = hub.kick_publisher(hub_path);
            return *res;
        }
        let answer_sdp = match create_gathered_answer(&peer_connection, &mut gather_rx).await {
            Ok(sdp) => sdp,
            Err(e) => {
                eprintln!("WHIP hub 协商失败: {e}");
                let _ = peer_connection.close().await;
                // 协商未完成时 PC 到不了 Closed/Failed 状态，显式踢流下线
                let _ = hub.kick_publisher(hub_path);
                return HttpResponse::text("negotiation failed").with_status(500);
            }
        };

        self.lock_sessions().insert(
            session_id.clone(),
            WhipWhepSession {
                peer_id: session_id.clone(),
                peer_connection,
                hub_close: Some(closed),
                hub_publish_path: Some(hub_path.to_string()),
            },
        );

        let mut res = HttpResponse::text(answer_sdp).with_status(201);
        res.add_header("Content-Type".into(), "application/sdp".into());
        res.add_header(
            "Location".into(),
            format!("{}/{hub_path}/{session_id}", self.mount_path).into(),
        );
        res
    }

    /// hub 形态 WHEP：鉴权（hub.subscribe）→ 等轨道表 → WebRTC 可传 codec
    /// 过滤（无则 415）→ 建发送轨（先 add_track 再 create_answer，answer
    /// SDP 才含 sendonly 媒体行）→ 从 answer SDP 扫 PT → 订阅泵下发 +
    /// 对同流发布轨发 PLI。
    async fn ingest_hub_whep(
        &self,
        req: &mut HttpRequest,
        hub_path: &str,
        sdp_text: String,
    ) -> HttpResponse {
        let Some(hub) = self.hub.as_ref() else {
            return HttpResponse::text("handler not bound to a hub").with_status(500);
        };
        let mreq = self.build_media_request(hub_path, req);
        let mut subscriber = match hub.subscribe(&mreq).await {
            Ok(s) => s,
            Err(reject) => return Self::auth_reject_response(reject),
        };

        // 等轨道表非空（发布者刚起流时轨道可能尚未注册；超时按无可传 codec 处理）
        subscriber.wait_tracks(WAIT_TRACKS_TIMEOUT).await;

        // WebRTC 可传 codec 过滤：H264 视频轨 + Opus 音频轨。
        // - H265 轨跳过：hub 形态 MediaEngine 收窄未注册 H265（缺省注册集
        //   亦无 H265），协商不出去；
        // - AAC 音轨跳过（拍板口径：AAC→Opus 不转码；混合流只发视频轨，
        //   audio-only AAC 整体 415 提示走 HTTP-FLV/HLS）。
        let plan: Vec<(TrackInfo, Codec)> = subscriber
            .tracks()
            .into_iter()
            .filter_map(|info| match info.codec {
                Codec::H264 => Some((info, Codec::H264)),
                Codec::Opus => Some((info, Codec::Opus)),
                // 其余（H265/AAC/MP3/AV1…）不转码透传，不进 WebRTC
                _ => None,
            })
            .collect();
        if plan.is_empty() {
            return HttpResponse::text(
                "stream has no WebRTC-compatible codec (AAC is not transcoded; use HTTP-FLV/HLS)",
            )
            .with_status(415);
        }

        let session_id = uuid::Uuid::new_v4().to_string();
        let closed = Arc::new(AtomicBool::new(false));
        let (peer_connection, mut gather_rx, conn_rx) =
            match self.build_hub_peer_connection(&session_id, None).await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("创建 WHEP PeerConnection 失败: {e}");
                    return HttpResponse::text("peer connection error").with_status(500);
                }
            };

        if let Err(res) = apply_remote_offer(&peer_connection, &sdp_text).await {
            return *res;
        }

        // 建发送轨：先 add_track 再 create_answer，answer SDP 才含 sendonly
        // 媒体行（顺序同 room.rs forward_track / server.rs handle_subscribe）
        let mut locals: Vec<(u32, Codec, u32, Arc<dyn TrackLocal>)> = Vec::new();
        for (info, codec) in &plan {
            let ssrc = rand::random::<u32>();
            let media_track = hub_media_track(*codec, ssrc, hub_path);
            let track_local: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(media_track));
            if let Err(e) = peer_connection.add_track(track_local.clone()).await {
                eprintln!("WHEP 添加发送轨失败: {e}");
                let _ = peer_connection.close().await;
                return HttpResponse::text("track setup failed").with_status(500);
            }
            locals.push((info.track_id, *codec, ssrc, track_local));
        }

        let answer_sdp = match create_gathered_answer(&peer_connection, &mut gather_rx).await {
            Ok(sdp) => sdp,
            Err(e) => {
                eprintln!("WHEP hub 协商失败: {e}");
                let _ = peer_connection.close().await;
                return HttpResponse::text("negotiation failed").with_status(500);
            }
        };

        // 从 answer SDP 扫协商出的 PT（answer 用 offer 的 PT 匹配 codec）
        let pt_h264 = scan_payload_type(&answer_sdp, "video", "H264");
        let pt_opus = scan_payload_type(&answer_sdp, "audio", "opus");
        let mut by_track: HashMap<u32, (RtpOutbound, Arc<dyn TrackLocal>)> = HashMap::new();
        for (hub_track_id, codec, ssrc, track_local) in locals {
            let pt = match codec {
                Codec::H264 => pt_h264,
                Codec::Opus => pt_opus,
                _ => None,
            };
            let Some(pt) = pt else {
                // answer 未协商出该 codec（收窄引擎下不应发生）；跳过该轨
                continue;
            };
            by_track.insert(hub_track_id, (RtpOutbound::new(codec, pt, ssrc), track_local));
        }
        if by_track.is_empty() {
            let _ = peer_connection.close().await;
            return HttpResponse::text(
                "stream has no WebRTC-compatible codec (AAC is not transcoded; use HTTP-FLV/HLS)",
            )
            .with_status(415);
        }

        self.lock_sessions().insert(
            session_id.clone(),
            WhipWhepSession {
                peer_id: session_id.clone(),
                peer_connection,
                hub_close: Some(closed.clone()),
                hub_publish_path: None,
            },
        );

        // 订阅泵：hub 包 → RtpOutbound 打包 → TrackLocalStaticRTP 下发；
        // recv None（发布者下线/被踢）或 DELETE 关闭标志 → 泵退出
        tokio::spawn(whep_hub_pump(subscriber, by_track, closed, conn_rx));

        // PLI 尽力而为：请同流发布者立刻出关键帧（加速 WHEP 首屏）
        self.send_pli_to_publishers(hub_path);

        let mut res = HttpResponse::text(answer_sdp).with_status(201);
        res.add_header("Content-Type".into(), "application/sdp".into());
        res.add_header(
            "Location".into(),
            format!("{}/{hub_path}/{session_id}", self.mount_path).into(),
        );
        res
    }

    /// hub 形态 DELETE {mount}/{app}/{stream}/{session_id}：置关闭标志
    /// （泵 ≤[`PUMP_IDLE_TICK`] 内退出）→ WHIP 发布会话显式踢流下线
    /// （订阅者通道全关；PC 内部引用环使 publisher 的 Drop 兜底不可依赖，
    /// 见 [`HubInboundCtx`]）→ 注销 PLI 登记 → 关闭 PC。
    async fn handle_delete_hub(&self, _hub_path: &str, session_id: &str) -> HttpResponse {
        let Some(session) = self.lock_sessions().remove(session_id) else {
            return HttpResponse::not_found();
        };
        if let Some(closed) = &session.hub_close {
            closed.store(true, Ordering::Relaxed);
        }
        // WHIP 发布会话：显式踢流下线（WHEP 会话 hub_publish_path 为 None）
        if let (Some(hub), Some(path)) = (&self.hub, &session.hub_publish_path) {
            let _ = hub.kick_publisher(path);
        }
        // PLI 登记同步注销（泵退出时 retain 幂等）
        self.lock_publisher_tracks()
            .retain(|e| e.session_id != session_id);
        let _ = session.peer_connection.close().await;
        HttpResponse::empty().with_status(200)
    }

    fn lock_publisher_tracks(&self) -> std::sync::MutexGuard<'_, Vec<PublisherTrack>> {
        // 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的表操作）
        self.publisher_tracks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 对同 hub path 的发布轨发 RTCP PLI（RFC 4585，尽力而为：失败仅记日志）。
    ///
    /// sender_ssrc 取 0——RFC 4585 允许（无独立反馈 SSRC 场景），主流
    /// WebRTC 栈均接受。
    fn send_pli_to_publishers(&self, hub_path: &str) {
        let tracks: Vec<Arc<dyn TrackRemote>> = self
            .lock_publisher_tracks()
            .iter()
            .filter(|e| e.hub_path == hub_path)
            .map(|e| e.track.clone())
            .collect();
        for track in tracks {
            tokio::spawn(async move {
                let ssrcs = track.ssrcs().await;
                let Some(media_ssrc) = ssrcs.first().copied() else {
                    return;
                };
                let pli = PictureLossIndication {
                    sender_ssrc: 0,
                    media_ssrc,
                };
                if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await {
                    eprintln!("发送 PLI 失败（尽力而为）: {e}");
                }
            });
        }
    }

    /// hub 形态会话 PeerConnection：MediaEngine 收窄为仅 H264
    /// (packetization-mode=1) + Opus（透传不转码约束，见模块文档）；
    /// `hub_inbound` 仅 WHIP 发布会话携带。返回值附建连信号接收端
    /// （Connected = ICE+DTLS 就绪，WHEP 下行泵据此门控写入）。
    async fn build_hub_peer_connection(
        &self,
        peer_id: &str,
        hub_inbound: Option<HubInboundCtx>,
    ) -> anyhow::Result<(
        Arc<dyn PeerConnection>,
        tokio::sync::watch::Receiver<bool>,
        tokio::sync::watch::Receiver<bool>,
    )> {
        let config = RTCConfigurationBuilder::new().build();
        let media_engine = build_hub_media_engine()?;
        let (gather_complete_tx, gather_rx) = tokio::sync::watch::channel(false);
        let (conn_connected_tx, conn_connected_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(WhipWhepPeerHandler {
            room: None,
            peer_id: peer_id.to_string(),
            gather_complete_tx,
            forward_media: hub_inbound.is_some(),
            hub_inbound,
            conn_connected_tx: Some(conn_connected_tx),
        });
        let peer_connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media_engine)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0".to_string(), "127.0.0.1:0".to_string()]) // 0.21 起 0.0.0.0 展开为各非 loopback 接口并跳过回环；显式列出 127.0.0.1 保 loopback 候选（rtc-ice 无 loopback 开关）
                .build()
                .await?,
        );
        Ok((peer_connection, gather_rx, conn_connected_rx))
    }
}

// ========================================================================
// hub 形态媒体泵与工具（全部 media feature 门控）
// ========================================================================

/// WHIP 发布泵：远端 RTP → [`RtpInbound`] 解包 → hub Publisher 注入。
///
/// 每远端轨一个任务；RegisterTrack → `publisher.add_track`（同载荷附带的
/// 首帧随后补发，并登记发布轨供 WHEP 发 PLI），Packet → `publisher.send`。
/// 会话 DELETE 置位关闭标志或远端轨 OnEnded 即退出，退出时按（session,
/// remote track）注销登记。
#[cfg(feature = "media")]
async fn whip_hub_pump(track: Arc<dyn TrackRemote>, ctx: HubInboundCtx) {
    // codec 判定走协商结果（SDP mime）；非 H264/Opus 轨直接忽略
    // （透传不转码约束：hub 无 VP8/H265/AAC 的 WebRTC 表示）
    let Some((codec, channels, sprop)) = detect_track_codec(&track).await else {
        eprintln!("WHIP 轨道 codec 不支持入 hub（仅 H264/Opus），忽略该轨");
        return;
    };
    let mut inbound = RtpInbound::with_opus_channels(codec, channels);
    // SDP sprop-parameter-sets 优先预置（RFC 6184 §8.1）：首个数据 NAL 即
    // 可注册 avcC，不必等参数集随 RTP 到达；带内 NAL 7/8 仍可覆盖更新
    if let Some((sps, pps)) = sprop {
        inbound.set_parameter_sets(sps, pps);
    }
    // 时间戳：RTP 90kHz → ÷90 回毫秒，首包 base 归零（hub 毫秒单调小数值）
    let mut ts_base: Option<u32> = None;

    loop {
        let event = tokio::select! {
            ev = track.poll() => ev,
            _ = tokio::time::sleep(PUMP_IDLE_TICK) => {
                // 会话已 DELETE 而远端 OnEnded 迟迟未到：兜底退出
                if ctx.closed.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
        };
        let Some(event) = event else {
            break;
        };
        match event {
            TrackRemoteEvent::OnRtpPacket(packet) => {
                let base = *ts_base.get_or_insert(packet.header.timestamp);
                let ts_ms = u64::from(packet.header.timestamp.wrapping_sub(base)) / 90;
                match inbound.feed(&packet.payload, ts_ms) {
                    Ok(InboundEvent::RegisterTrack(config)) => {
                        let track_id = ctx.publisher.add_track(config).await;
                        inbound.track_id = track_id;
                        // 若同载荷附带首帧（SPS/PPS+IDR 同包），注册后立即补发
                        if let Some(frame) = inbound.take_pending() {
                            ctx.publisher.send(frame).await;
                        }
                        let remote_track_id = track.track_id().await;
                        ctx.lock_registry().push(PublisherTrack {
                            hub_path: ctx.hub_path.clone(),
                            session_id: ctx.session_id.clone(),
                            remote_track_id,
                            track: Arc::clone(&track),
                        });
                    }
                    Ok(InboundEvent::Packet(mp)) => {
                        ctx.publisher.send(mp).await;
                    }
                    Ok(InboundEvent::None_) => {}
                    Err(e) => eprintln!("WHIP 入向解包失败（丢弃该载荷）: {e}"),
                }
            }
            TrackRemoteEvent::OnEnded => break,
            _ => {}
        }
    }
    // 退出：仅注销本轨登记（同会话其他轨的泵继续工作）
    let remote_track_id = track.track_id().await;
    ctx.lock_registry()
        .retain(|e| !(e.session_id == ctx.session_id && e.remote_track_id == remote_track_id));
}

/// WHEP 订阅泵：hub 包 → [`RtpOutbound`] 打包 → TrackLocalStaticRTP 下发。
///
/// 写入前先等 PC 完全建连（ICE+DTLS，`Connected` 信号）：建连前写出的
/// RTP 会被传输层丢弃——GOP cache 回放包在订阅时一次性灌进通道，若不等
/// 建连就写，首屏帧全丢。recv None（发布者下线/被踢/通道断开）即退出；
/// DELETE 关闭标志经空闲节拍兜底退出（`Subscriber::recv` 为 tokio mpsc，
/// 取消安全，select 中被打断不丢包）。写 RTP 失败（PC 已关闭等）静默
/// 丢弃——会话收尾由 DELETE 负责。
#[cfg(feature = "media")]
async fn whep_hub_pump(
    mut subscriber: crate::media::Subscriber,
    mut by_track: HashMap<u32, (RtpOutbound, Arc<dyn TrackLocal>)>,
    closed: Arc<AtomicBool>,
    mut conn_rx: tokio::sync::watch::Receiver<bool>,
) {
    // 建连门控：Connected 前不写 RTP（见函数文档）。PC 已销毁或超时视为
    // 对端不可达，泵退出；DELETE 先到同样直接退出。
    if !*conn_rx.borrow_and_update() {
        let deadline = tokio::time::Instant::now() + CONNECT_WAIT_TIMEOUT;
        loop {
            tokio::select! {
                changed = conn_rx.changed() => {
                    if changed.is_err() {
                        return; // handler/PC 已释放，永远等不到建连
                    }
                    if *conn_rx.borrow_and_update() {
                        break;
                    }
                }
                _ = tokio::time::sleep(PUMP_IDLE_TICK) => {
                    if closed.load(Ordering::Relaxed) {
                        return; // 会话已 DELETE，泵无存在意义
                    }
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("WHEP 订阅泵等待建连超时，退出");
                        return;
                    }
                }
            }
        }
    }
    loop {
        let packet = tokio::select! {
            p = subscriber.recv() => p,
            _ = tokio::time::sleep(PUMP_IDLE_TICK) => {
                if closed.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
        };
        let Some(mp) = packet else {
            break; // 发布者结束/被踢
        };
        let Some((outbound, track_local)) = by_track.get_mut(&mp.track_id) else {
            continue; // 未协商进 WebRTC 的轨（如混合流的 AAC 音轨），静默跳过
        };
        match outbound.packetize(&mp) {
            Ok(packets) => {
                for packet in packets {
                    let _ = track_local.write_rtp(packet).await;
                }
            }
            Err(e) => eprintln!("WHEP 下行打包失败（丢弃该帧）: {e}"),
        }
    }
}

/// 从协商结果判定远端轨 codec：仅 H264 / Opus 可入 hub（返回值附 Opus
/// 声道数，取自 SDP channels，缺省 2；H264 附 SDP sprop-parameter-sets
/// 解出的带外参数集，缺失为 None）；其余 mime（VP8/VP9/H265/AAC…）
/// 返回 None，上层忽略该轨。
#[cfg(feature = "media")]
async fn detect_track_codec(
    track: &Arc<dyn TrackRemote>,
) -> Option<(Codec, u8, Option<(Vec<u8>, Vec<u8>)>)> {
    for ssrc in track.ssrcs().await {
        let Some(codec) = track.codec(ssrc).await else {
            continue;
        };
        let mime = codec.mime_type.to_ascii_lowercase();
        if mime.ends_with("/h264") {
            let sprop = parse_sprop_parameter_sets(&codec.sdp_fmtp_line);
            return Some((Codec::H264, 0, sprop));
        }
        if mime.ends_with("/opus") {
            let channels = if codec.channels == 0 {
                2
            } else {
                codec.channels.min(255) as u8
            };
            return Some((Codec::Opus, channels, None));
        }
    }
    None
}

/// 从 SDP fmtp 解析 sprop-parameter-sets（RFC 6184 §8.1）：
/// `sprop-parameter-sets=<base64 SPS>,<base64 PPS>` → 解码字节对。
/// 缺失 / 畸形 / 任一段为空返回 None（回落带内 NAL 7/8 提取）。
#[cfg(feature = "media")]
fn parse_sprop_parameter_sets(fmtp: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    use base64::Engine;
    let value = fmtp
        .split(';')
        .map(str::trim)
        .find_map(|kv| kv.strip_prefix("sprop-parameter-sets="))?;
    let mut parts = value.split(',');
    let sps_b64 = parts.next()?.trim();
    let pps_b64 = parts.next()?.trim();
    if sps_b64.is_empty() || pps_b64.is_empty() {
        return None;
    }
    let sps = base64::engine::general_purpose::STANDARD
        .decode(sps_b64)
        .ok()?;
    let pps = base64::engine::general_purpose::STANDARD
        .decode(pps_b64)
        .ok()?;
    if sps.is_empty() || pps.is_empty() {
        return None;
    }
    Some((sps, pps))
}

/// hub 形态发送轨构造（调用方保证仅 H264/Opus 进入；其余 codec 在
/// `plan` 过滤时已被剔除）
#[cfg(feature = "media")]
fn hub_media_track(codec: Codec, ssrc: u32, hub_path: &str) -> MediaStreamTrack {
    let (kind, rtp_codec, label) = match codec {
        Codec::H264 => (
            RtpCodecKind::Video,
            RTCRtpCodec {
                mime_type: "video/H264".to_string(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                        .to_string(),
                rtcp_feedback: Vec::new(),
            },
            format!("{hub_path}_video"),
        ),
        _ => (
            RtpCodecKind::Audio,
            RTCRtpCodec {
                mime_type: "audio/opus".to_string(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_string(),
                rtcp_feedback: Vec::new(),
            },
            format!("{hub_path}_audio"),
        ),
    };
    MediaStreamTrack::new(
        format!("{hub_path}_stream"),
        uuid::Uuid::new_v4().to_string(),
        label,
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: rtp_codec,
            ..Default::default()
        }],
    )
}

/// hub 形态 MediaEngine：仅注册 H264（packetization-mode=1，RFC 6184）
/// 与 Opus（RFC 7587）。缺省注册集含 VP8/VP9 等，会让其协商进来产生 hub
/// 无法表示的轨（Codec 枚举无对应项）——透传不转码约束下必须收窄。
/// VP8 仅 legacy room 形态支持。
#[cfg(feature = "media")]
fn build_hub_media_engine() -> anyhow::Result<MediaEngine> {
    let mut engine = MediaEngine::default();
    // H264：PT 102 + NACK/PLI/REMB 反馈（与缺省集同款反馈集，客户端可
    // 经 PLI 请求关键帧）
    engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/H264".to_string(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                        .to_string(),
                rtcp_feedback: vec![
                    RTCPFeedback {
                        typ: "nack".to_string(),
                        parameter: String::new(),
                    },
                    RTCPFeedback {
                        typ: "nack".to_string(),
                        parameter: "pli".to_string(),
                    },
                    RTCPFeedback {
                        typ: "goog-remb".to_string(),
                        parameter: String::new(),
                    },
                ],
            },
            payload_type: 102,
        },
        RtpCodecKind::Video,
    )?;
    // Opus：PT 111（与缺省集同款 fmtp）
    engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "audio/opus".to_string(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_string(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: 111,
        },
        RtpCodecKind::Audio,
    )?;
    Ok(engine)
}

/// 从 answer SDP 扫指定媒体类型下某 codec 的 payload type：匹配
/// `m=<media_kind>` 段内 `a=rtpmap:<pt> <name>/<clock>` 行（大小写
/// 不敏感）。收窄引擎下每种 codec 只注册一条，首个命中即用。
#[cfg(feature = "media")]
fn scan_payload_type(sdp: &str, media_kind: &str, codec_name: &str) -> Option<u8> {
    let mut current_media = String::new();
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(m) = line.strip_prefix("m=") {
            current_media = m
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            continue;
        }
        if current_media != media_kind.to_ascii_lowercase() {
            continue;
        }
        let Some(rtpmap) = line.strip_prefix("a=rtpmap:") else {
            continue;
        };
        // "<pt> <name>/<clock>[/<ch>]"
        let mut parts = rtpmap.splitn(2, ' ');
        let Ok(pt) = parts.next().unwrap_or("").trim().parse::<u8>() else {
            continue;
        };
        let name = parts.next().unwrap_or("").split('/').next().unwrap_or("");
        if name.eq_ignore_ascii_case(codec_name) {
            return Some(pt);
        }
    }
    None
}

// ========================================================================
// 两形态共用工具
// ========================================================================

/// 校验请求体为 SDP offer 文本：Content-Type 非 application/sdp → 406，
/// 非 UTF-8 → 400。room / hub 两形态共用；错误响应以 Box 装箱（HttpResponse
/// 尺寸较大，避免 clippy::result_large_err 的大 Err 变体）。
fn parse_sdp_offer(req: &mut HttpRequest) -> Result<String, Box<HttpResponse>> {
    // 对非 application/sdp 的 Content-Type 回 406（取 media type 本体，
    // 忽略 ;charset 等参数）
    let content_type_ok = req
        .get_header("Content-Type")
        .and_then(|v| v.split(';').next())
        .map(|media_type| media_type.trim().eq_ignore_ascii_case("application/sdp"))
        .unwrap_or(false);
    if !content_type_ok {
        return Err(Box::new(
            HttpResponse::text("content-type must be application/sdp").with_status(406),
        ));
    }
    match std::str::from_utf8(&req.body[..]) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => Err(Box::new(
            HttpResponse::text("SDP offer must be UTF-8 text").with_status(400),
        )),
    }
}

/// 应用 SDP offer：解析失败 → 400 "invalid SDP offer"；核心拒收 → 400
/// "rejected SDP offer"（错误响应 Box 装箱，理由同 [`parse_sdp_offer`]）。
async fn apply_remote_offer(
    peer_connection: &Arc<dyn PeerConnection>,
    sdp_text: &str,
) -> Result<(), Box<HttpResponse>> {
    let offer = match RTCSessionDescription::offer(sdp_text.to_string()) {
        Ok(offer) => offer,
        Err(e) => {
            eprintln!("解析 SDP offer 失败: {e}");
            return Err(Box::new(HttpResponse::text("invalid SDP offer").with_status(400)));
        }
    };
    if let Err(e) = peer_connection.set_remote_description(offer).await {
        eprintln!("应用 SDP offer 失败: {e}");
        return Err(Box::new(
            HttpResponse::text("rejected SDP offer").with_status(400),
        ));
    }
    Ok(())
}

/// 共用协商尾段：create_answer → set_local → 等候选收集（非 trickle，
/// 超时回退 create_answer 原文）→ 取内嵌全部候选的 local description。
async fn create_gathered_answer(
    peer_connection: &Arc<dyn PeerConnection>,
    gather_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<String> {
    let answer = peer_connection.create_answer(None).await?;
    peer_connection.set_local_description(answer.clone()).await?;
    if !*gather_rx.borrow_and_update() {
        let _ = tokio::time::timeout(GATHER_TIMEOUT, gather_rx.changed()).await;
    }
    Ok(match peer_connection.local_description().await {
        Some(desc) if !desc.sdp.is_empty() => desc.sdp,
        _ => answer.sdp,
    })
}

/// 找房间内可接流的发布者：publishing 且 RTP 转发器在位的第一个 peer
/// （legacy room 形态）
async fn find_publisher_peer_id(room: &Room) -> Option<String> {
    let peers = room.peers.lock().await;
    let forwarders = room.rtp_forwarders.lock().await;
    peers
        .iter()
        .find(|(id, peer)| peer.publishing && forwarders.contains_key(&format!("{id}_rtp")))
        .map(|(id, _)| id.clone())
}
