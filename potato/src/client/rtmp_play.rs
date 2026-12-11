//! RTMP 拉流（play）客户端（feature `rtmp`）。
//!
//! 与 [`RtmpPushClient`](super::rtmp::RtmpPushClient) 镜像的拉流面：
//! [`RtmpPullClient`] 一条连接走完 connect → connect_app → play → 逐
//! [`MediaPacket`] recv → finish 全生命周期；[`RtmpPuller`] 为后台 hub
//! 桥接形态（RTMP 源 → StreamHub path，与 [`RtspPuller`](crate::media::rtsp_pull::RtspPuller)
//! 同构），消费端直连 hub 的录制/转推/再分发端点。
//!
//! demux 口径与 [`crate::media::flv`] / [`crate::media::rtmp::session`]
//! 同构：序列头注册轨（[`TrackInfo`] 携 [`CodecConfig`]），帧 tag 复用
//! [`flv_tag_to_packet`] 解包出视频 Annex B / AAC 裸帧；不支持形态
//! （非 AVC/HEVC/AV1/Opus/AAC）宽容跳过不断链——与推流侧 `send_media`
//! 直通 tag body 对偶，两端只认同一组 codec。

// FLV tag 字节口径判形与常量下沉在 crate::media::flv（flv_tag_shape），
// 本模块不再本地镜像。

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::rtmp::{
    connect_and_handshake, status_code_and_description, DEFAULT_ACK_WINDOW, OUT_CHUNK_SIZE,
    READ_BUFFER_SIZE, RESPONSE_TIMEOUT,
};
use crate::media::flv::{flv_tag_shape, flv_tag_to_packet, FlvTag, TAG_AUDIO, TAG_VIDEO};
use crate::media::rtmp::{
    decode_command_message, encode_command, Amf0Value, AmfCommand, ChunkDecoder, ChunkEncoder,
    RtmpMessage, DEFAULT_CHUNK_SIZE, DEFAULT_MAX_CHUNK_SIZE, DEFAULT_MAX_MESSAGE_SIZE, MSG_AUDIO,
    MSG_COMMAND_AMF0, MSG_COMMAND_AMF3, MSG_USER_CONTROL, MSG_VIDEO, MSG_WINDOW_ACK_SIZE,
    USER_CONTROL_PING_REQUEST, USER_CONTROL_STREAM_EOF,
};
use crate::media::{
    CodecConfig, MediaPacket, MediaProtocol, MediaRequest, Publisher, TrackInfo,
};

/// RTMP 拉流客户端：一条连接走完
/// connect → connect_app → play → recv → finish 全生命周期。
///
/// 协议核状态（chunk 编解码器、事务 id 计数、流绑定）在结构体内，
/// 网络 I/O 由各方法就地驱动；不跨任务共享，方法均取 `&mut self`。
pub struct RtmpPullClient {
    /// RTMP 连接（握手后同一条 TCP）
    stream: TcpStream,
    /// chunk 编码器（出向；初始 128，宣告 4096 后切换）
    encoder: ChunkEncoder,
    /// chunk 解码器（入向；Set Chunk Size 到达自动切换）
    decoder: ChunkDecoder,
    /// 下一个 AMF0 命令事务 id（从 1 起递增）
    next_transaction_id: f64,
    /// 连接目标 base（`rtmp://host:port`，tcUrl 组装用）
    base_url: String,
    /// 已连接的 app（connect_app 成功后记录）
    app: Option<String>,
    /// createStream 分配的媒体流 id（play 成功后绑定）
    stream_id: Option<u32>,
    /// 正在播放的流名（play 成功后记录）
    play_path: Option<String>,
    /// 对端宣告的 Ack 窗口（字节；WindowAckSize 到达更新）
    peer_ack_window: u32,
    /// 信令间隙收到的命令缓存（wait_command 先查这里）
    pending_commands: Vec<AmfCommand>,
    /// 已注册轨道（序列头到达即追加；hub 桥接按此补 add_track）
    tracks: Vec<TrackInfo>,
    /// 下一轨道 id
    next_track_id: u32,
    /// 已解出的媒体消息队列（recv 先排空再读网络，防截批丢帧）
    pending_media: VecDeque<RtmpMessage>,
    /// 流已结束（EOF / onStatus Stop 类码 / StreamEof）
    ended: bool,
}

impl RtmpPullClient {
    /// 第一步：TCP 连接 + RTMP 握手（与推流客户端共用
    /// [`connect_and_handshake`]，simple 形态校验 S2 = C1 echo）。
    ///
    /// `url` 形态 `rtmp://host[:port][/...]`（端口缺省 1935，路径段忽略
    /// ——app 由 [`connect_app`](Self::connect_app) 显式给出）。
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let (stream, base_url) = connect_and_handshake(url).await?;
        let mut client = Self {
            stream,
            encoder: ChunkEncoder::new(DEFAULT_CHUNK_SIZE),
            decoder: ChunkDecoder::new(DEFAULT_MAX_CHUNK_SIZE, DEFAULT_MAX_MESSAGE_SIZE),
            next_transaction_id: 1.0,
            base_url,
            app: None,
            stream_id: None,
            play_path: None,
            peer_ack_window: DEFAULT_ACK_WINDOW,
            pending_commands: Vec::new(),
            tracks: Vec::new(),
            next_track_id: 1,
            pending_media: VecDeque::new(),
            ended: false,
        };
        // 宣告出向 chunk size 并切换（宣告消息本身仍按默认 128 切片编码）
        client
            .write_message(&RtmpMessage::set_chunk_size(OUT_CHUNK_SIZE))
            .await?;
        client.encoder.set_chunk_size(OUT_CHUNK_SIZE);
        Ok(client)
    }

    /// 第二步：connect 命令（AMF0）。组装 tcUrl = `{base}/{app}`，等待
    /// `_result`；`_error` / 非 `NetConnection.Connect.Success` 报错上抛。
    pub async fn connect_app(&mut self, app: &str) -> anyhow::Result<()> {
        let tid = self.alloc_tid();
        let mut props = HashMap::new();
        props.insert("app".to_string(), Amf0Value::Utf8String(app.to_string()));
        props.insert(
            "tcUrl".to_string(),
            Amf0Value::Utf8String(format!("{}/{}", self.base_url, app)),
        );
        props.insert("fpad".to_string(), Amf0Value::Boolean(false));
        props.insert("audioCodecs".to_string(), Amf0Value::Number(3191.0));
        props.insert("videoCodecs".to_string(), Amf0Value::Number(252.0));
        props.insert("videoFunction".to_string(), Amf0Value::Number(1.0));
        self.send_command("connect", tid, &[Amf0Value::Object(props)], 0)
            .await?;
        let cmd = self
            .wait_command("connect _result", |c| {
                (c.name == "_result" || c.name == "_error") && c.transaction_id == tid
            })
            .await?;
        if cmd.name == "_error" {
            let (code, desc) = status_code_and_description(&cmd);
            anyhow::bail!(
                "rtmp client: connect rejected: {} {}",
                code.unwrap_or_else(|| "unknown".to_string()),
                desc.unwrap_or_default()
            );
        }
        let (code, _) = status_code_and_description(&cmd);
        anyhow::ensure!(
            code.as_deref() == Some("NetConnection.Connect.Success"),
            "rtmp client: connect did not succeed: {}",
            code.unwrap_or_else(|| "no status code".to_string())
        );
        self.app = Some(app.to_string());
        Ok(())
    }

    /// 第三步：createStream + play 命令（stream key = `path`）。
    ///
    /// 等待 createStream `_result` 取流 id，再等 play 的 onStatus：
    /// Reject 类码（`NetStream.Play.StreamNotFound` / `Rejected` 等）
    /// 报错上抛；`NetStream.Play.Start` 即播放就位（`Reset` 等前置状态
    /// 码继续等）。
    pub async fn play(&mut self, path: &str) -> anyhow::Result<()> {
        // createStream：_result [tid, null, stream id]
        let tid = self.alloc_tid();
        self.send_command("createStream", tid, &[Amf0Value::Null], 0)
            .await?;
        let cmd = self
            .wait_command("createStream _result", |c| {
                (c.name == "_result" || c.name == "_error") && c.transaction_id == tid
            })
            .await?;
        if cmd.name == "_error" {
            anyhow::bail!("rtmp client: createStream rejected");
        }
        let sid = cmd
            .values
            .get(1)
            .and_then(|v| v.clone().get_number())
            .ok_or_else(|| anyhow::anyhow!("rtmp client: createStream _result missing stream id"))?;
        let sid = sid as u32;
        self.stream_id = Some(sid);

        // play：等待 onStatus（事务 id 回带；宽容 tid=0 的异形服务端）
        let tid = self.alloc_tid();
        self.send_command(
            "play",
            tid,
            &[Amf0Value::Null, Amf0Value::Utf8String(path.to_string())],
            sid,
        )
        .await?;
        loop {
            let cmd = self
                .wait_command("play onStatus", |c| {
                    c.name == "onStatus" && (c.transaction_id == tid || c.transaction_id == 0.0)
                })
                .await?;
            let (code, desc) = status_code_and_description(&cmd);
            let code_str = code.clone().unwrap_or_default();
            let rejected = code_str.contains("Reject")
                || code_str.contains("Failed")
                || code_str.contains("BadName")
                || code_str.contains("NotFound")
                || code_str.contains("Error");
            anyhow::ensure!(
                !rejected,
                "rtmp client: play rejected: {} {}",
                code.unwrap_or_else(|| "unknown".to_string()),
                desc.unwrap_or_default()
            );
            if code_str.contains("Start") {
                self.play_path = Some(path.to_string());
                return Ok(());
            }
            // NetStream.Play.Reset 等前置状态码：继续等 Start
        }
    }

    /// 第四步：收下一帧。序列头 / 控制消息 / onStatus 在内部消化
    /// （序列头注册轨，[`tracks`](Self::tracks) 随之增长），返回
    /// `Some(MediaPacket)`（视频 Annex B / AAC 裸帧，毫秒时间戳）；
    /// 服务端断链 / 播放中 Stop 类状态码 / StreamEof → `Ok(None)`
    /// （流结束，正常收尾形态）。协议级错误（chunk 解码失败等）报 Err。
    pub async fn recv(&mut self) -> anyhow::Result<Option<MediaPacket>> {
        loop {
            // 先排空已解出的媒体消息（上次 read 批内可能有多帧）
            while let Some(msg) = self.pending_media.pop_front() {
                if let Some(packet) = self.demux_media_message(&msg)? {
                    return Ok(Some(packet));
                }
            }
            if self.ended {
                return Ok(None);
            }
            let mut tmp = [0u8; READ_BUFFER_SIZE];
            let n = self.stream.read(&mut tmp).await?;
            if n == 0 {
                // 服务端断链视为流结束
                self.ended = true;
                return Ok(None);
            }
            self.ingest(&tmp[..n]).await?;
        }
    }

    /// 收尾：deleteStream 后半关写半部（发 FIN）。服务端处理后停止
    /// 推流；连接本体随客户端 Drop 完全关闭。
    pub async fn finish(&mut self) -> anyhow::Result<()> {
        self.ended = true;
        if let Some(sid) = self.stream_id.take() {
            let tid = self.alloc_tid();
            self.send_command(
                "deleteStream",
                tid,
                &[Amf0Value::Null, Amf0Value::Number(f64::from(sid))],
                sid,
            )
            .await?;
        }
        self.stream.shutdown().await?;
        Ok(())
    }

    /// 已连接的 app（connect_app 成功后记录）
    pub fn app(&self) -> Option<&str> {
        self.app.as_deref()
    }

    /// 已注册轨道快照（序列头到达即增长）
    pub fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    /// 正在播放的流名（play 成功后记录）
    pub fn play_path(&self) -> Option<&str> {
        self.play_path.as_deref()
    }

    // ============================================================
    // 内部：命令收发与媒体 demux
    // ============================================================

    /// 分配下一个事务 id
    fn alloc_tid(&mut self) -> f64 {
        let tid = self.next_transaction_id;
        self.next_transaction_id += 1.0;
        tid
    }

    /// 编码并写出一条 AMF0 命令消息
    async fn send_command(
        &mut self,
        name: &str,
        tid: f64,
        args: &[Amf0Value],
        sid: u32,
    ) -> anyhow::Result<()> {
        let payload = encode_command(name, tid, args);
        self.write_message(&RtmpMessage {
            type_id: MSG_COMMAND_AMF0,
            stream_id: sid,
            timestamp_ms: 0,
            payload,
        })
        .await
    }

    /// 编码并写出一条消息（chunk 切片按编码器当前 out chunk size）
    async fn write_message(&mut self, msg: &RtmpMessage) -> anyhow::Result<()> {
        let mut out = Vec::new();
        self.encoder.encode(msg, &mut out);
        self.stream.write_all(&out).await?;
        Ok(())
    }

    /// 等待满足谓词的命令：先查缓存，再循环读网络（带总超时；EOF /
    /// 超时 / 流已结束报错）。期间媒体消息照常入队不丢帧。
    async fn wait_command(
        &mut self,
        what: &str,
        matches: impl Fn(&AmfCommand) -> bool,
    ) -> anyhow::Result<AmfCommand> {
        if let Some(pos) = self.pending_commands.iter().position(&matches) {
            return Ok(self.pending_commands.remove(pos));
        }
        let deadline = std::time::Instant::now() + RESPONSE_TIMEOUT;
        let mut tmp = [0u8; READ_BUFFER_SIZE];
        loop {
            anyhow::ensure!(
                !self.ended,
                "rtmp client: stream ended while waiting for {what}"
            );
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            anyhow::ensure!(!left.is_zero(), "rtmp client: timeout waiting for {what}");
            let n = match tokio::time::timeout(left, self.stream.read(&mut tmp)).await {
                Ok(res) => res?,
                Err(_) => anyhow::bail!("rtmp client: timeout waiting for {what}"),
            };
            anyhow::ensure!(
                n > 0,
                "rtmp client: connection closed while waiting for {what}"
            );
            self.ingest(&tmp[..n]).await?;
            if let Some(pos) = self.pending_commands.iter().position(&matches) {
                return Ok(self.pending_commands.remove(pos));
            }
        }
    }

    /// 喂入网络字节：解码 → 协议控制就地处理（窗口更新 / ping 回 pong /
    /// Ack 到期回 ack）→ 命令入缓存（wait_command 匹配）、媒体消息入
    /// 队列（recv 排空）。播放中 Stop 类状态码就地置流结束——信令期与
    /// 收流期共用同一条入口，保证 play Start 前已到的序列头/帧不丢。
    async fn ingest(&mut self, data: &[u8]) -> anyhow::Result<()> {
        for msg in self.decoder.feed(data)? {
            match msg.type_id {
                MSG_WINDOW_ACK_SIZE => {
                    if msg.payload.len() >= 4 {
                        self.peer_ack_window = u32::from_be_bytes([
                            msg.payload[0],
                            msg.payload[1],
                            msg.payload[2],
                            msg.payload[3],
                        ]);
                    }
                }
                MSG_USER_CONTROL
                    if msg.payload.len() >= 2
                        && u16::from_be_bytes([msg.payload[0], msg.payload[1]])
                            == USER_CONTROL_STREAM_EOF =>
                {
                    // 服务端播完（StreamEof）：流结束
                    self.ended = true;
                }
                MSG_USER_CONTROL
                    if msg.payload.len() >= 6
                        && u16::from_be_bytes([msg.payload[0], msg.payload[1]])
                            == USER_CONTROL_PING_REQUEST =>
                {
                    let data = u32::from_be_bytes([
                        msg.payload[2],
                        msg.payload[3],
                        msg.payload[4],
                        msg.payload[5],
                    ]);
                    self.write_message(&RtmpMessage::user_control_pong(data))
                        .await?;
                }
                MSG_COMMAND_AMF0 | MSG_COMMAND_AMF3 => {
                    let cmd = decode_command_message(msg.type_id, &msg.payload)?;
                    if cmd.name == "onStatus" {
                        let (code, _) = status_code_and_description(&cmd);
                        // Start 前状态码留给 play() 匹配；播放中途的
                        // Stop / Reject 类码（UnpublishNotify 等）视为流结束
                        let stop = code.as_deref().is_some_and(|c| {
                            c.contains("Stop")
                                || c.contains("Reject")
                                || c.contains("Failed")
                                || c.contains("NotFound")
                                || c.contains("Error")
                        });
                        if stop {
                            self.ended = true;
                        }
                    }
                    self.pending_commands.push(cmd);
                }
                MSG_AUDIO | MSG_VIDEO => self.pending_media.push_back(msg),
                _ => {}
            }
        }
        if let Some(total) = self.decoder.take_ack_if_due(self.peer_ack_window) {
            self.write_message(&RtmpMessage::acknowledgement(total)).await?;
        }
        Ok(())
    }

    /// 媒体消息 demux：序列头注册轨（返回 `None`），帧 tag 复用
    /// [`flv_tag_to_packet`] 出 [`MediaPacket`]；不支持形态（未知 codec /
    /// 截断 / 未知 packet type）宽容跳过。
    fn demux_media_message(&mut self, msg: &RtmpMessage) -> anyhow::Result<Option<MediaPacket>> {
        let tag_type = if msg.type_id == MSG_VIDEO {
            TAG_VIDEO
        } else {
            TAG_AUDIO
        };
        let Some((codec, seq)) = flv_tag_shape(tag_type, &msg.payload) else {
            return Ok(None);
        };
        if let Some(config) = seq {
            // 序列头：新 codec 注册轨（重复序列头忽略）
            if !self.tracks.iter().any(|t| t.codec == codec) {
                let track_id = self.next_track_id;
                self.next_track_id += 1;
                self.tracks.push(TrackInfo {
                    track_id,
                    kind: codec.kind(),
                    codec,
                    config: config.to_vec(),
                });
            }
            return Ok(None);
        }
        // 帧：轨道未就位（序列头未到）跳过
        let Some(track_id) = self
            .tracks
            .iter()
            .find(|t| t.codec == codec)
            .map(|t| t.track_id)
        else {
            return Ok(None);
        };
        let tag = FlvTag {
            tag_type,
            timestamp_ms: msg.timestamp_ms,
            body: msg.payload.clone(),
        };
        flv_tag_to_packet(track_id, &tag)
    }
}

/// 拉流状态（[`RtmpPuller::state`] / [`RtmpPuller::wait_playing`] 观测）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullState {
    /// 建 TCP 连接中
    Connecting,
    /// 信令往返中（connect/createStream/play）
    Signaling,
    /// play 成功，媒体流接收中
    Playing,
    /// 已结束（断线 / 信令失败 / 服务端 Stop / 显式 stop）
    Ended,
}

/// RTMP 拉流句柄：任务在后台跑，断线 / 服务端 Stop 自动结束；
/// [`RtmpPuller::stop`] 显式停拉。
pub struct RtmpPuller {
    /// 状态观测（task 持 sender，drop 后 changed() 报错）
    state_rx: watch::Receiver<PullState>,
    /// 拉流任务句柄（stop = abort；Publisher 随任务退出 Drop → hub ended）
    task: JoinHandle<()>,
}

impl RtmpPuller {
    /// 启动拉流桥接：连接 `url`（`rtmp://host[:port]/app/stream`——末段
    /// 为流名、前段为 app）→ play → 逐包注入进程媒体总线的 `path`（协议
    /// [`MediaProtocol::Rtmp`]），序列头到达即补 `add_track`。
    ///
    /// `auth_params` 填入总线发布请求的 url_params（供 publish_auth
    /// 钩子鉴权）。总线 push 被拒绝（同 path 已有发布者 / 钩子拒绝）
    /// 或 URL 非法时返回 Err；返回 Ok 后信令失败只会令流 ended（观测
    /// [`PullState`]），不回传错误。
    pub async fn start(
        url: &str,
        path: impl Into<String>,
        auth_params: HashMap<String, String>,
    ) -> anyhow::Result<RtmpPuller> {
        let (base, app, stream) = split_rtmp_stream_url(url)?;
        let mut req = MediaRequest::publish(path, MediaProtocol::Rtmp);
        req.url_params = auth_params;
        let publisher = crate::media::hub::bus()
            .push(&req)
            .await
            .map_err(|e| anyhow::anyhow!("publish rejected: {e}"))?;
        let (state_tx, state_rx) = watch::channel(PullState::Connecting);
        let task = tokio::spawn(run_pull(base, app, stream, publisher, state_tx));
        Ok(RtmpPuller { state_rx, task })
    }

    /// 当前状态快照
    pub fn state(&self) -> PullState {
        *self.state_rx.borrow()
    }

    /// 等待进入 [`PullState::Playing`]（信令全通过），超时 false。
    /// 已 Ended 直接 false。
    pub async fn wait_playing(&self, timeout: Duration) -> bool {
        let mut rx = self.state_rx.clone();
        tokio::time::timeout(timeout, async {
            loop {
                if *rx.borrow_and_update() == PullState::Playing {
                    return true;
                }
                // sender 全部 drop（任务已结束）：返回最终状态判定
                if rx.changed().await.is_err() {
                    return *rx.borrow() == PullState::Playing;
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    /// 显式停拉：中止后台任务，Publisher 随之 Drop，hub 侧流 ended。
    pub fn stop(self) {
        self.task.abort();
    }
}

/// 后台拉流主任务：跑完信令 + 收流循环，任何失败静默退出（状态置
/// Ended，Publisher Drop → hub ended）。
async fn run_pull(
    url: String,
    app: String,
    stream: String,
    publisher: Publisher,
    state_tx: watch::Sender<PullState>,
) {
    let _ = run_pull_inner(&url, &app, &stream, &publisher, &state_tx).await;
    let _ = state_tx.send(PullState::Ended);
}

/// 信令 + 收流全流程。Err 只表示连接级失败（断链 / 解析错 / 超时），
/// 上层统一按断线收尾。
async fn run_pull_inner(
    url: &str,
    app: &str,
    stream: &str,
    publisher: &Publisher,
    state_tx: &watch::Sender<PullState>,
) -> anyhow::Result<()> {
    let mut client = RtmpPullClient::connect(url).await?;
    client.connect_app(app).await?;
    let _ = state_tx.send(PullState::Signaling);
    client.play(stream).await?;
    let _ = state_tx.send(PullState::Playing);
    // 已向 hub 注册的轨道数（client.tracks() 随序列头到达增长，跟随补注册）
    let mut registered = 0usize;
    while let Some(packet) = client.recv().await? {
        let tracks = client.tracks();
        if tracks.len() > registered {
            for t in &tracks[registered..] {
                publisher
                    .add_track(CodecConfig {
                        kind: t.kind,
                        codec: t.codec,
                        config: t.config.clone(),
                    })
                    .await;
            }
            registered = tracks.len();
        }
        publisher.send(packet).await;
    }
    Ok(())
}

/// URL 拆流：`rtmp://host[:port]/app/stream` → (连接 base
/// `rtmp://host[:port]`, app, 流名)。流名取末段（带斜杠的 stream key
/// 不在本实现口径内——服务端 path 同样按 `app/stream` 两段解析）。
pub(crate) fn split_rtmp_stream_url(url: &str) -> anyhow::Result<(String, String, String)> {
    let Some((scheme, rest)) = url.split_once("://") else {
        anyhow::bail!("rtmp client: url missing scheme: {url}");
    };
    anyhow::ensure!(
        scheme.eq_ignore_ascii_case("rtmp"),
        "rtmp client: unsupported scheme {scheme:?} (only plaintext rtmp)"
    );
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, p),
        None => anyhow::bail!("rtmp client: url missing app/stream path: {url}"),
    };
    anyhow::ensure!(!authority.is_empty(), "rtmp client: url missing host: {url}");
    let path = path.trim_end_matches('/');
    let Some((app, stream)) = path.rsplit_once('/') else {
        anyhow::bail!("rtmp client: url needs app/stream (two path segments): {url}");
    };
    anyhow::ensure!(
        !app.is_empty() && !stream.is_empty(),
        "rtmp client: empty app or stream in url: {url}"
    );
    Ok((format!("rtmp://{authority}"), app.to_string(), stream.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_url_variants() {
        let (base, app, stream) = split_rtmp_stream_url("rtmp://127.0.0.1:1935/live/cam1").unwrap();
        assert_eq!(base, "rtmp://127.0.0.1:1935");
        assert_eq!(app, "live");
        assert_eq!(stream, "cam1");
        // 缺端口默认形态照常
        let (base, app, stream) = split_rtmp_stream_url("rtmp://host/live/s").unwrap();
        assert_eq!(base, "rtmp://host");
        assert_eq!((app.as_str(), stream.as_str()), ("live", "s"));
        // 尾斜杠宽容
        let (_, app, stream) = split_rtmp_stream_url("rtmp://host/live/s/").unwrap();
        assert_eq!((app.as_str(), stream.as_str()), ("live", "s"));
        // 非法形态
        assert!(split_rtmp_stream_url("rtmp://host/live").is_err());
        assert!(split_rtmp_stream_url("rtmp://host").is_err());
        assert!(split_rtmp_stream_url("http://host/a/b").is_err());
        assert!(split_rtmp_stream_url("no-scheme").is_err());
    }
}
