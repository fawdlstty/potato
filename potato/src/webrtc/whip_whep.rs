//! WHIP / WHEP（WebRTC-HTTP Ingestion / Egress Protocol）标准端点模块。
//!
//! 实现 draft-ietf-wish-whip 形态的 HTTP 信令端点：`POST {mount}` 携带
//! `Content-Type: application/sdp` 的 SDP offer → `201 Created` + answer
//! SDP（`Content-Type: application/sdp`，头 `Location: {mount}/{session_id}`）；
//! `DELETE {mount}/{session_id}` 销毁会话；`OPTIONS` 200；其余方法 405。
//! `publish = true` 建 WHIP（推流）端点，默认挂载 `/whip`；`publish = false`
//! 建 WHEP（拉流）端点，默认挂载 `/whep`（可用 [`WhipWhepHandler::with_mount`]
//! 调整挂载路径）。
//!
//! 与 WHIP/WHEP 规范的差异（实现口径）：
//! - **非 trickle（vanilla ICE）**：webrtc crate 的候选收集在
//!   `set_local_description` 之后异步进行，本模块等待收集完成（上限
//!   [`GATHER_TIMEOUT`]，超时回退无候选 answer）后取 `local_description()`
//!   （核心会把已收集候选内嵌进 SDP），offer/answer 自带全部 ICE 候选，
//!   因此不实现 WHIP 的 PATCH trickle ICE 扩展（PATCH → 405）。
//! - **默认仅 host 候选**：PeerConnection 的 ICE 配置留空（无 STUN/TURN），
//!   WHIP/WHEP 服务端通常部署在客户端可达的直连网络，外部候选依赖留待
//!   需要时经配置入口扩展。
//! - **房间衔接**：本模块不依赖 [`crate::webrtc::WebRTCSFU`] 信令管线
//!   （其 PeerConnection 构建函数为 server.rs 私有），WHIP/WHEP 端点共享
//!   进程级单例房间（[`shared_room`]），与 WebSocket 信令的 SFU 房间相互
//!   独立：WHIP 会话把远端 track 泵进房间的 RTP 转发器（复用
//!   `Room::create_rtp_forwarder` / `Peer` 模型，与 server.rs 的
//!   on_track 转发逻辑同构），WHEP 会话发现房间内 publishing 的 peer 后经
//!   `Room::forward_track` 接流；房间无发布者时 WHEP 也正常 201（answer
//!   无媒体转发，WHEP 规范允许后续协商加流，本实现不支持重协商）。
//!
//! 挂载经 `ctx.use_custom` 接入管线（`use_whip` / `use_whep` 便利方法的
//! 内部实现即本处理器）：`handle_request` 路径不匹配挂载前缀返回 `None`
//! 回落下一个处理器，匹配则完整处理并返回 `Some(res)`。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCSessionDescription,
};

use crate::webrtc::peer::Peer;
use crate::webrtc::room::Room;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// answer 前等待 ICE 候选收集完成的上限（非 trickle，超时回退无候选 answer）
const GATHER_TIMEOUT: Duration = Duration::from_secs(3);

/// WHIP/WHEP 共享房间的房间号（进程级单例，HTTP 端点专用）
const SHARED_ROOM_ID: &str = "whip-whep";
/// 共享房间最大人数（与 [`crate::webrtc::WebRTCConfig`] 默认值一致）
const SHARED_ROOM_MAX_PEERS: u32 = 100;

/// WHIP/WHEP 端点共享的进程级单例房间。
///
/// WHIP 与 WHEP 是两个独立挂载的处理器实例，推拉流衔接依赖二者看到
/// 同一个房间；OnceLock 保证同进程内所有实例复用同一 [`Room`]。
fn shared_room() -> Arc<Room> {
    static ROOM: OnceLock<Arc<Room>> = OnceLock::new();
    ROOM.get_or_init(|| Arc::new(Room::new(SHARED_ROOM_ID, SHARED_ROOM_MAX_PEERS)))
        .clone()
}

/// WHIP/WHEP 会话
struct WhipWhepSession {
    /// 房间内的 peer_id（与 session_id 同值）
    peer_id: String,
    /// 会话的 PeerConnection（DELETE 时兜底关闭）
    peer_connection: Arc<dyn PeerConnection>,
}

/// WHIP/WHEP HTTP 信令端点
pub struct WhipWhepHandler {
    /// true = WHIP（推流端点），false = WHEP（拉流端点）
    publish: bool,
    /// 挂载前缀（"/whip" 或 "/whep"，可 with_mount 覆盖）
    mount_path: String,
    /// session_id -> 会话
    sessions: Mutex<HashMap<String, WhipWhepSession>>,
    /// 共享房间（推拉流衔接）
    room: Arc<Room>,
}

/// PeerConnection 事件处理器：等待候选收集完成 + WHIP 远端 track 泵入房间转发器。
///
/// 与 server.rs 的 `ServerPeerHandler` 同构：on_track 等待
/// `{peer_id}_rtp` 转发器出现后把 RTP 包泵进 broadcast sender；
/// on_ice_candidate 不外发（非 trickle，候选由核心内嵌进 local description）。
struct WhipWhepPeerHandler {
    room: Arc<Room>,
    peer_id: String,
    gather_complete_tx: tokio::sync::watch::Sender<bool>,
    forward_media: bool,
}

#[async_trait]
impl PeerConnectionEventHandler for WhipWhepPeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.send(true);
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if !self.forward_media {
            return;
        }

        let room = self.room.clone();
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
    pub fn new(publish: bool) -> Arc<Self> {
        Self::with_mount(if publish { "/whip" } else { "/whep" }, publish)
    }

    /// 以自定义挂载路径与推拉方向创建端点（路径自动归一化为 `/xxx` 形态）。
    pub fn with_mount(mount: impl Into<String>, publish: bool) -> Arc<Self> {
        Arc::new(Self {
            publish,
            mount_path: normalize_mount(&mount.into()),
            sessions: Mutex::new(HashMap::new()),
            room: shared_room(),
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
            (HttpMethod::POST, None) if is_mount => self.handle_ingest(req).await,
            (HttpMethod::DELETE, Some(id)) => self.handle_delete(id).await,
            // trickle ICE（PATCH）不实现：offer/answer 内嵌全部 ICE 候选
            (HttpMethod::PATCH, _) => HttpResponse::text(
                "trickle ICE (PATCH) not supported; SDP carries all ICE candidates",
            )
            .with_status(405),
            _ => HttpResponse::text("method not allowed").with_status(405),
        };
        Some(response)
    }

    /// POST {mount}：校验 Content-Type 与 SDP → 建 PeerConnection 协商
    /// answer → 201 + answer SDP + Location 头。
    async fn handle_ingest(&self, req: &mut HttpRequest) -> HttpResponse {
        // 对非 application/sdp 的 Content-Type 回 406（取 media type 本体，
        // 忽略 ;charset 等参数）
        let content_type_ok = req
            .get_header("Content-Type")
            .and_then(|v| v.split(';').next())
            .map(|media_type| media_type.trim().eq_ignore_ascii_case("application/sdp"))
            .unwrap_or(false);
        if !content_type_ok {
            return HttpResponse::text("content-type must be application/sdp").with_status(406);
        }

        let sdp_text = match std::str::from_utf8(&req.body[..]) {
            Ok(s) => s.to_string(),
            Err(_) => return HttpResponse::text("SDP offer must be UTF-8 text").with_status(400),
        };

        let session_id = uuid::Uuid::new_v4().to_string();
        let room = self.room.clone();

        let (peer_connection, mut gather_rx) =
            match self.build_peer_connection(room.clone(), &session_id, self.publish).await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("创建 WHIP/WHEP PeerConnection 失败: {e}");
                    return HttpResponse::text("peer connection error").with_status(500);
                }
            };

        let offer = match RTCSessionDescription::offer(sdp_text) {
            Ok(offer) => offer,
            Err(e) => {
                eprintln!("解析 SDP offer 失败: {e}");
                return HttpResponse::text("invalid SDP offer").with_status(400);
            }
        };
        if let Err(e) = peer_connection.set_remote_description(offer).await {
            eprintln!("应用 SDP offer 失败: {e}");
            return HttpResponse::text("rejected SDP offer").with_status(400);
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

        let ingest = async {
            let answer = peer_connection.create_answer(None).await?;
            peer_connection.set_local_description(answer.clone()).await?;

            // 非 trickle：等候选收集完成后取内嵌全部候选的 local description；
            // 超时回退 create_answer 原文（无候选）
            if !*gather_rx.borrow_and_update() {
                let _ = tokio::time::timeout(GATHER_TIMEOUT, gather_rx.changed()).await;
            }
            let answer_sdp = match peer_connection.local_description().await {
                Some(desc) if !desc.sdp.is_empty() => desc.sdp,
                _ => answer.sdp,
            };
            Ok::<String, anyhow::Error>(answer_sdp)
        }
        .await;

        let answer_sdp = match ingest {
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

    /// DELETE {mount}/{session_id}：销毁会话（房间移除 peer 会关闭
    /// PeerConnection 并清理轨道与转发器）。
    async fn handle_delete(&self, session_id: &str) -> HttpResponse {
        let Some(session) = self.lock_sessions().remove(session_id) else {
            return HttpResponse::not_found();
        };
        if let Err(e) = self.room.remove_peer(&session.peer_id).await {
            eprintln!("从房间移除会话 {} 失败: {e}", session.peer_id);
            let _ = session.peer_connection.close().await;
        }
        HttpResponse::empty().with_status(200)
    }

    /// 构建会话 PeerConnection（与 server.rs 的 build_peer_connection 同构；
    /// ICE 配置留空：默认仅收集 host 候选，见模块文档差异说明）
    async fn build_peer_connection(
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
            room,
            peer_id: peer_id.to_string(),
            gather_complete_tx,
            forward_media,
        });
        let peer_connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media_engine)
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
                .build()
                .await?,
        );
        Ok((peer_connection, gather_rx))
    }
}

/// 归一化挂载路径：确保前导 '/'、去除尾随 '/'（根路径归为 "/"）
fn normalize_mount(mount: &str) -> String {
    let mut path = mount.trim().to_string();
    if path.is_empty() {
        return "/".to_string();
    }
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

/// 找房间内可接流的发布者：publishing 且 RTP 转发器在位的第一个 peer
async fn find_publisher_peer_id(room: &Room) -> Option<String> {
    let peers = room.peers.lock().await;
    let forwarders = room.rtp_forwarders.lock().await;
    peers
        .iter()
        .find(|(id, peer)| peer.publishing && forwarders.contains_key(&format!("{id}_rtp")))
        .map(|(id, _)| id.clone())
}
