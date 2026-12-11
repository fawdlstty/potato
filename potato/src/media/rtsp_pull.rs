//! RTSP 拉流代理（feature `rtsp-pull`）。
//!
//! rtsp-types sans-io 客户端（DESCRIBE/SETUP/PLAY，TCP interleaved 模式）
//! 配自研 RFC 6184 H264 depacketize（interleaved `$` 帧取 RTP 载荷并做
//! NAL 重组 Annex B），注入进程媒体总线（[`super::hub`]，协议
//! `MediaProtocol::Rtsp`）；SDP sprop-parameter-sets 提参数集。
//!
//! 职责分界：
//! - **信令面**：rtsp-types 只做报文编解码（sans-io），网络层由本模块
//!   自管——tokio TcpStream + 读缓冲逐条解析 `Message`，按 CSeq 把
//!   应答配到请求，状态沿 Connecting → Signaling → Playing 推进（见
//!   [`PullState`]）；
//! - **媒体面**：interleaved `$` 帧 = 裸 RTP 包，本模块自解析 RTP 头
//!   （版本/CSRC/padding/extension 跳过，取 timestamp 与载荷），再经
//!   [`H264Depay`]（RFC 6184：单 NAL / STAP-A / FU-A）重组为 Annex B
//!   注入 hub；参数集（SPS/PPS）不进媒体载荷，转 avcC 注册轨道；
//! - **时间戳口径**：RTP 90kHz ÷ 90 折毫秒，首个视频 RTP 包时间戳为
//!   base 归零（u32 环回安全，`wrapping_sub`）。
//!
//! 入口：[`RtspPuller::start(url, &hub, path, auth_params)`]。断线
//! （连接断开 / 信令失败 / RTP 中断）即任务退出，[`Publisher`] Drop →
//! hub 侧流 ended；[`RtspPuller::stop`] 显式停拉。

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::auth::{MediaProtocol, MediaRequest};
use super::hub::Publisher;
use super::packet::{build_avcc, Codec, CodecConfig, MediaPacket, TrackKind};

/// RTSP 默认端口（RFC 2326 §3.2；url crate 不认 rtsp scheme 默认端口，
/// 本模块自兜底）
const DEFAULT_RTSP_PORT: u16 = 554;
/// RTP 视频时钟 90kHz → 毫秒的除数（90kHz / 1000；rtsp_server 共用）
pub(crate) const RTP_CLOCK_DIV: u64 = 90;
/// TCP interleaved 默认通道（RTP=0 / RTCP=1；服务端应答未带 interleaved
/// 时的兜底，正常应答以协商结果为准）
pub(crate) const DEFAULT_INTERLEAVED: (u8, u8) = (0, 1);
/// 信令单步超时（连接 / DESCRIBE / SETUP / PLAY 各自计）
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);
/// 读缓冲上限（信令报文 + 单个 interleaved 帧的合法上界；超界视为对端
/// 异常，断链）
pub(crate) const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Annex B 起始码（NAL 重组统一用 4 字节形态）
const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// RFC 6184 NAL type：IDR（keyframe 判定）
const NAL_IDR: u8 = 5;
/// RFC 6184 NAL type：SPS（参数集，不进媒体载荷）
const NAL_SPS: u8 = 7;
/// RFC 6184 NAL type：PPS（参数集，不进媒体载荷）
const NAL_PPS: u8 = 8;
/// RFC 6184 NAL type：AUD（剥离不进 hub 载荷）
const NAL_AUD: u8 = 9;
/// RFC 6184 NAL type：STAP-A 聚合包
const NAL_STAP_A: u8 = 24;
/// RFC 6184 NAL type：FU-A 分片包
const NAL_FU_A: u8 = 28;
/// NAL 头低 5 位 = type 的掩码
const NAL_TYPE_MASK: u8 = 0x1F;

/// 拉流状态（[`RtspPuller::state`] / [`RtspPuller::wait_playing`] 观测）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullState {
    /// 建 TCP 连接中
    Connecting,
    /// 信令往返中（DESCRIBE/SETUP/PLAY）
    Signaling,
    /// PLAY 成功，RTP 流接收中
    Playing,
    /// 已结束（断线 / 信令失败 / 显式 stop）
    Ended,
}

/// RTSP 拉流句柄：任务在后台跑，断线自动结束；[`RtspPuller::stop`]
/// 显式停拉。
pub struct RtspPuller {
    /// 状态观测（task 持 sender，drop 后 changed() 报错）
    state_rx: watch::Receiver<PullState>,
    /// 拉流任务句柄（stop = abort；Publisher 随任务退出 Drop → hub ended）
    task: JoinHandle<()>,
}

impl RtspPuller {
    /// 启动拉流：连接 `url`（`rtsp://host[:port]/path`，默认端口 554），
    /// DESCRIBE → SETUP（TCP interleaved）→ PLAY，把 RTP H264 流重组为
    /// Annex B 注入进程媒体总线的 `path`（"app/stream"，协议
    /// [`MediaProtocol::Rtsp`]）。
    ///
    /// `auth_params` 填入总线发布请求的 url_params（供 publish_auth
    /// 钩子鉴权）。总线 push 被拒绝（同 path 已有发布者 / 钩子拒绝）
    /// 或 URL 非法时返回 Err；返回 Ok 后信令失败只会令流 ended（观测
    /// [`PullState`]），不回传错误。
    pub async fn start(
        url: &str,
        path: impl Into<String>,
        auth_params: HashMap<String, String>,
    ) -> Result<RtspPuller> {
        let url = rtsp_types::Url::parse(url).map_err(|e| anyhow!("invalid rtsp url: {e}"))?;
        if url.scheme() != "rtsp" {
            bail!("rtsp url scheme must be rtsp, got {:?}", url.scheme());
        }
        let mut req = MediaRequest::publish(path, MediaProtocol::Rtsp);
        req.url_params = auth_params;
        let publisher = super::hub::bus()
            .push(&req)
            .await
            .map_err(|e| anyhow!("publish rejected: {e}"))?;
        let (state_tx, state_rx) = watch::channel(PullState::Connecting);
        let task = tokio::spawn(run(url, publisher, state_tx));
        Ok(RtspPuller { state_rx, task })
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
async fn run(url: rtsp_types::Url, publisher: Publisher, state_tx: watch::Sender<PullState>) {
    let _ = run_inner(&url, &publisher, &state_tx).await;
    let _ = state_tx.send(PullState::Ended);
}

/// 信令 + 收流全流程。Err 只表示连接级失败（断链 / 解析错 / 超时），
/// 上层统一按断线收尾。
async fn run_inner(
    url: &rtsp_types::Url,
    publisher: &Publisher,
    state_tx: &watch::Sender<PullState>,
) -> Result<()> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("rtsp url missing host"))?
        .to_string();
    let port = url.port().unwrap_or(DEFAULT_RTSP_PORT);
    let stream = tokio::time::timeout(
        SIGNAL_TIMEOUT,
        TcpStream::connect((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow!("rtsp connect timeout"))?
    .map_err(|e| anyhow!("rtsp connect {host}:{port} failed: {e}"))?;
    let _ = state_tx.send(PullState::Signaling);

    let mut cli = SignalClient {
        stream,
        buf: Vec::new(),
        cseq: 0,
        early_data: Vec::new(),
    };

    // ---- DESCRIBE：取 SDP，解析 H264 轨控制路径与 sprop 参数集 ----
    cli.cseq += 1;
    let req = rtsp_types::Request::builder(rtsp_types::Method::Describe, rtsp_types::Version::V1_0)
        .request_uri(url.clone())
        .header(rtsp_types::headers::CSEQ, cli.cseq.to_string())
        .header(rtsp_types::headers::ACCEPT, "application/sdp")
        .empty();
    cli.send(&req).await?;
    let resp = cli.wait_response(cli.cseq).await?;
    if !resp.status().is_success() {
        bail!("DESCRIBE failed: {}", resp.status());
    }
    let sdp = String::from_utf8_lossy(resp.body());
    let video = parse_sdp_video(&sdp).ok_or_else(|| anyhow!("no H264 video track in SDP"))?;
    let mut depay = H264Depay::default();
    if let (Some(sps), Some(pps)) = (&video.sprop_sps, &video.sprop_pps) {
        // SDP 带外参数集预置：先于带内 NAL 7/8（首个数据 NAL 即可触发注册）
        depay.set_parameter_sets(sps.clone(), pps.clone());
    }
    let setup_uri = resolve_control(url, video.control.as_deref());

    // ---- SETUP：TCP interleaved，读服务端协商出的通道号与 session ----
    cli.cseq += 1;
    let setup_url = rtsp_types::Url::parse(&setup_uri)
        .map_err(|e| anyhow!("bad setup control uri {setup_uri:?}: {e}"))?;
    let req = rtsp_types::Request::builder(rtsp_types::Method::Setup, rtsp_types::Version::V1_0)
        .request_uri(setup_url)
        .header(rtsp_types::headers::CSEQ, cli.cseq.to_string())
        .header(rtsp_types::headers::TRANSPORT, "RTP/AVP/TCP;interleaved=0-1")
        .empty();
    cli.send(&req).await?;
    let resp = cli.wait_response(cli.cseq).await?;
    if !resp.status().is_success() {
        bail!("SETUP failed: {}", resp.status());
    }
    let session_id = resp
        .header(&rtsp_types::headers::SESSION)
        .map(|v| v.as_str().split(';').next().unwrap_or_default().trim().to_string())
        .filter(|s| !s.is_empty());
    let transport = resp
        .header(&rtsp_types::headers::TRANSPORT)
        .map(|v| v.as_str().to_string())
        .unwrap_or_default();
    let (rtp_channel, _rtcp_channel) =
        parse_interleaved(&transport).unwrap_or(DEFAULT_INTERLEAVED);

    // ---- PLAY：应答 200 即进入流媒体循环 ----
    cli.cseq += 1;
    let req = rtsp_types::Request::builder(rtsp_types::Method::Play, rtsp_types::Version::V1_0)
        .request_uri(url.clone())
        .header(rtsp_types::headers::CSEQ, cli.cseq.to_string())
        .header(rtsp_types::headers::SESSION, session_id.unwrap_or_default())
        .empty();
    cli.send(&req).await?;
    let resp = cli.wait_response(cli.cseq).await?;
    if !resp.status().is_success() {
        bail!("PLAY failed: {}", resp.status());
    }
    let _ = state_tx.send(PullState::Playing);

    // PLAY 应答前已到的 Data 帧先喂（正常应在应答后，防御性处理）
    let mut feed = FeedState::default();
    for d in std::mem::take(&mut cli.early_data) {
        feed_interleaved(publisher, &mut depay, &mut feed, d.channel_id(), d.as_slice(), rtp_channel)
            .await;
    }

    // ---- 收流循环：interleaved `$` 帧注入 hub；连接断开即结束 ----
    loop {
        while let Some((msg, n)) = parse_step(&cli.buf)? {
            cli.buf.drain(..n);
            if let rtsp_types::Message::Data(d) = msg {
                feed_interleaved(
                    publisher,
                    &mut depay,
                    &mut feed,
                    d.channel_id(),
                    d.as_slice(),
                    rtp_channel,
                )
                .await;
            }
        }
        cli.read_more().await?;
    }
}

/// 信令客户端：tokio TCP + 读缓冲 + CSeq 计数（rtsp-types 只管编解码，
/// 网络与配对由本结构自管）
struct SignalClient {
    stream: TcpStream,
    /// 未消费的字节流（完整消息解析后头部 drain 掉）
    buf: Vec<u8>,
    /// 请求序号（发请求前自增，首个请求 CSeq=1）
    cseq: u32,
    /// 进入收流前收到的 Data 帧（正常不存在，防御性暂存）
    early_data: Vec<rtsp_types::Data<Vec<u8>>>,
}

impl SignalClient {
    /// 序列化并发送请求
    async fn send(&mut self, req: &rtsp_types::Request<rtsp_types::Empty>) -> Result<()> {
        let mut out = Vec::new();
        req.write(&mut out)
            .map_err(|e| anyhow!("serialize rtsp request: {e}"))?;
        self.stream
            .write_all(&out)
            .await
            .map_err(|e| anyhow!("rtsp write: {e}"))
    }

    /// 从连接续读一块进缓冲；EOF = 对端断开
    async fn read_more(&mut self) -> Result<()> {
        let mut chunk = [0u8; 8192];
        let n = self
            .stream
            .read(&mut chunk)
            .await
            .map_err(|e| anyhow!("rtsp read: {e}"))?;
        if n == 0 {
            bail!("rtsp connection closed by server");
        }
        self.buf.extend_from_slice(&chunk[..n]);
        if self.buf.len() > MAX_MESSAGE_BYTES {
            bail!("rtsp message buffer overflow");
        }
        Ok(())
    }

    /// 等待指定 CSeq 的应答；途中到的 Data 帧暂存 [`Self::early_data`]，
    /// 序号不符的陈旧应答与对端反向请求忽略。单步信令超时兜底。
    async fn wait_response(&mut self, cseq: u32) -> Result<rtsp_types::Response<Vec<u8>>> {
        let wait = async {
            loop {
                while let Some((msg, n)) = parse_step(&self.buf)? {
                    self.buf.drain(..n);
                    match msg {
                        rtsp_types::Message::Response(r) => {
                            let got = r
                                .header(&rtsp_types::headers::CSEQ)
                                .and_then(|v| v.as_str().trim().parse::<u32>().ok());
                            if got == Some(cseq) {
                                return Ok(r);
                            }
                            // CSeq 不符：陈旧应答，忽略
                        }
                        rtsp_types::Message::Data(d) => self.early_data.push(d),
                        rtsp_types::Message::Request(_) => {}
                    }
                }
                self.read_more().await?;
            }
        };
        tokio::time::timeout(SIGNAL_TIMEOUT, wait)
            .await
            .map_err(|_| anyhow!("rtsp signaling timeout (wait CSeq {cseq})"))?
    }
}

/// 从缓冲解析一条完整 RTSP 消息：Ok(None) = 数据不足需续读；
/// Err = 报文损坏（连接级失败）。rtsp_server 读循环共用。
pub(crate) fn parse_step(
    buf: &[u8],
) -> Result<Option<(rtsp_types::Message<Vec<u8>>, usize)>> {
    match rtsp_types::Message::parse(buf) {
        Ok((msg, consumed)) => Ok(Some((msg, consumed))),
        Err(rtsp_types::ParseError::Incomplete(_)) => Ok(None),
        Err(e) => Err(anyhow!("rtsp parse error: {e}")),
    }
}

/// 媒体注入状态：时间戳 base（首包归零）与 hub 轨道 id（0 = 未注册）。
/// rtsp_server 的 ingest 侧共用同款口径。
#[derive(Default)]
pub(crate) struct FeedState {
    /// 首个视频 RTP 包的 timestamp（u32；后续 wrapping_sub 归零）
    pub(crate) base_ts: Option<u32>,
    /// add_track 返回的轨道 id（0 = 尚未注册，帧丢弃）
    pub(crate) track_id: u32,
}

/// 喂一个 interleaved `$` 帧（裸 RTP 包）：通道匹配 → 解 RTP 头 →
/// 时间戳折毫秒（首包归零）→ H264 depay → 注册轨道（参数集齐备）/
/// 注入 MediaPacket（Annex B）。未注册前到达的数据帧丢弃（无参数集
/// 下游无法解码，透传无意义）。rtsp_server 的 ingest 侧共用。
pub(crate) async fn feed_interleaved(
    publisher: &Publisher,
    depay: &mut H264Depay,
    feed: &mut FeedState,
    channel: u8,
    frame: &[u8],
    rtp_channel: u8,
) {
    if channel != rtp_channel {
        return;
    }
    let Some(rtp) = parse_rtp(frame) else {
        return;
    };
    let base = *feed.base_ts.get_or_insert(rtp.timestamp);
    let ts_ms = u64::from(rtp.timestamp.wrapping_sub(base)) / RTP_CLOCK_DIV;
    let out = depay.feed(rtp.payload);
    if let Some(config) = out.config {
        feed.track_id = publisher
            .add_track(CodecConfig {
                kind: TrackKind::Video,
                codec: Codec::H264,
                config,
            })
            .await;
    }
    if let Some((payload, keyframe)) = out.frame {
        if feed.track_id != 0 {
            publisher
                .send(MediaPacket {
                    track_id: feed.track_id,
                    timestamp_ms: ts_ms,
                    keyframe,
                    payload,
                })
                .await;
        }
    }
}

/// SDP 解析出的 H264 视频轨信息（rtsp_server 的 ingest ANNOUNCE 侧共用）
pub(crate) struct SdpVideo {
    /// 媒体级 a=control（None = 无媒体级控制，回落 session 级 / 流 URL）
    pub(crate) control: Option<String>,
    /// sprop-parameter-sets 解出的 SPS（NAL 本体，含 NAL 头字节）
    pub(crate) sprop_sps: Option<Vec<u8>>,
    /// sprop-parameter-sets 解出的 PPS（NAL 本体）
    pub(crate) sprop_pps: Option<Vec<u8>>,
}

/// 最小 SDP 解析：定位 `m=video` 段，要求 `a=rtpmap:<pt> H264/<clock>`
/// 确认 H264 轨道存在；取媒体级 / session 级 `a=control` 与该 PT 的
/// `a=fmtp` `sprop-parameter-sets`（base64 SPS,PPS）。无 H264 轨返回
/// None。行式解析容忍 \r\n / \n；不支持多视频轨（取首个）。
pub(crate) fn parse_sdp_video(sdp: &str) -> Option<SdpVideo> {
    let mut session_control: Option<String> = None;
    let mut control: Option<String> = None;
    let mut sprop_sps: Option<Vec<u8>> = None;
    let mut sprop_pps: Option<Vec<u8>> = None;
    // rtpmap 确认的 H264 payload type（fmtp 行按它过滤）
    let mut h264_pt: Option<u8> = None;
    let mut in_video = false;
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            // m=video <port> <proto> <fmt...>：进入 / 离开视频段
            in_video = rest.split_whitespace().next() == Some("video");
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=control:") {
            let val = rest.trim().to_string();
            if in_video {
                control = Some(val);
            } else {
                session_control = Some(val);
            }
            continue;
        }
        if !in_video {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            // a=rtpmap:<pt> <encoding>/<clock>[/<params>]
            if let Some((pt, enc_clock)) = rest.trim().split_once(' ') {
                let pt = pt.trim().parse::<u8>().ok();
                let mut parts = enc_clock.trim().split('/');
                let enc = parts.next().unwrap_or_default().to_ascii_uppercase();
                if enc == "H264" {
                    h264_pt = pt;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            // a=fmtp:<pt> key=val;key=val
            if let (Some((pt, params)), Some(target)) = (rest.trim().split_once(' '), h264_pt) {
                if pt.trim().parse::<u8>() == Ok(target) {
                    for kv in params.split(';') {
                        if let Some((k, v)) = kv.split_once('=') {
                            if k.trim().eq_ignore_ascii_case("sprop-parameter-sets") {
                                let mut it = v.trim().split(',');
                                sprop_sps = it.next().and_then(decode_base64);
                                sprop_pps = it.next().and_then(decode_base64);
                            }
                        }
                    }
                }
            }
        }
    }
    h264_pt.map(|_| SdpVideo {
        control: control.or(session_control),
        sprop_sps,
        sprop_pps,
    })
}

/// base64 解码（标准字母表；容忍带 / 不带 padding 两种形态——SDP
/// sprop-parameter-sets 两种都常见）
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let s = s.trim();
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s).ok())
}

/// 解析媒体级控制路径为 SETUP 用的绝对 URL（RFC 2326 §C.1.3）：
/// - 绝对 URL（含 "://"）原样；
/// - `*` = 聚合控制，回落流 URL；
/// - 以 `/` 开头 = 相对 scheme+host；
/// - 其余 = 相对路径，按 live555 惯例拼在流路径最后一段之后
///   （`rtsp://h/live` + `trackID=1` → `rtsp://h/live/trackID=1`）；
/// - 无 control 时回落流 URL（聚合操作）。
fn resolve_control(base: &rtsp_types::Url, control: Option<&str>) -> String {
    let Some(control) = control else {
        return base.to_string();
    };
    let control = control.trim();
    if control.contains("://") {
        return control.to_string();
    }
    if control == "*" {
        return base.to_string();
    }
    let scheme = base.scheme();
    let host = base.host_str().unwrap_or_default();
    let port = base.port().map(|p| format!(":{p}")).unwrap_or_default();
    if let Some(path) = control.strip_prefix('/') {
        return format!("{scheme}://{host}{port}/{path}");
    }
    // 相对路径：拼在 base 路径最后一段之后
    let path = base.path();
    // 流路径末尾即分段边界：无尾 '/' 补一个再拼 control
    let sep = if path.ends_with('/') { "" } else { "/" };
    format!("{scheme}://{host}{port}{path}{sep}{control}")
}

/// 解析 Transport 应答里的 `interleaved=<rtp>-<rtcp>`；无则 None（调用
/// 侧回落默认 0-1）
fn parse_interleaved(transport: &str) -> Option<(u8, u8)> {
    for part in transport.split(';') {
        if let Some(v) = part.trim().strip_prefix("interleaved=") {
            let (a, b) = v.trim().split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

/// 最小 RTP 包解析（RFC 3550 §5.1）：校验版本 2，跳过 CSRC / extension
/// / padding，取 timestamp 与载荷。PT / marker / seq 本模块不消费
/// （interleaved 通道已区分轨；毫秒时间戳不含 B 帧重排语义），不解析
/// 出字段。损坏（长度越界 / 版本不符）返回 None。
fn parse_rtp(buf: &[u8]) -> Option<RtpPacket<'_>> {
    if buf.len() < 12 {
        return None;
    }
    if buf[0] >> 6 != 2 {
        return None;
    }
    let padding = buf[0] & 0x20 != 0;
    let extension = buf[0] & 0x10 != 0;
    let csrc = usize::from(buf[0] & 0x0F);
    let header_len = 12 + csrc * 4;
    if buf.len() < header_len {
        return None;
    }
    let timestamp = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let mut end = buf.len();
    if padding {
        // 末字节 = padding 总长（含自身），RFC 3550 要求 >= 1
        let pad = usize::from(buf[end - 1]);
        if pad == 0 || pad > end {
            return None;
        }
        end -= pad;
    }
    if end < header_len {
        return None;
    }
    let mut cursor = header_len;
    if extension {
        // extension：profile(2B) + length(2B，32bit 字数) + 4*length
        if cursor + 4 > end {
            return None;
        }
        let words = usize::from(u16::from_be_bytes([buf[cursor + 2], buf[cursor + 3]]));
        cursor += 4 + words * 4;
        if cursor > end {
            return None;
        }
    }
    Some(RtpPacket {
        timestamp,
        payload: &buf[cursor..end],
    })
}

/// 解析出的 RTP 载荷（本模块消费的仅 timestamp + payload）
struct RtpPacket<'a> {
    timestamp: u32,
    payload: &'a [u8],
}

/// RFC 6184 H264 depacketize 状态机（每路视频轨一个）：
/// - 单 NAL（type 1-23）：整包即一 NAL；
/// - STAP-A（24）：拆 size 前缀多 NAL；
/// - FU-A（28）：S/E 位重组（断片丢弃——收到无 S 的续片直接丢，等下
///   一个 S 起新帧，不做跨包恢复）；
/// - NAL 7/8 收进参数集（齐备时产出 avcC 注册事件，一次）；NAL 9（AUD）
///   剥离；其余 NAL 记为数据 NAL，重排为 Annex B（`00 00 00 01` 起始码）
///   作为一个媒体帧输出；含 IDR（5）即 keyframe。
#[derive(Default)]
pub(crate) struct H264Depay {
    /// FU-A 重组缓冲（重构出的完整 NAL 本体，含 NAL 头字节）
    fu_buf: Vec<u8>,
    /// FU-A 重组中（已见 S 位首片）
    fu_active: bool,
    /// 带内 / 带外参数集（NAL 本体）
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// avcC 注册事件已产出（参数集后续变化只更新字段不重注册）
    registered: bool,
}

/// 单次 [`H264Depay::feed`] 的输出
pub(crate) struct DepayOut {
    /// 参数集首次齐备 → build_avcc 结果（注册轨道用；仅一次）
    pub(crate) config: Option<Vec<u8>>,
    /// 重组完成的媒体帧（Annex B 载荷，是否含 IDR）
    pub(crate) frame: Option<(Vec<u8>, bool)>,
}

impl H264Depay {
    /// 预置带外参数集（SDP sprop-parameter-sets；NAL 本体形态）
    pub(crate) fn set_parameter_sets(&mut self, sps: Vec<u8>, pps: Vec<u8>) {
        self.sps = Some(sps);
        self.pps = Some(pps);
    }

    /// 喂一个 RTP 载荷（H264 RTP payload format），出 0/1 个注册事件 +
    /// 0/1 个媒体帧（一个 RTP 包至多重组出一帧）。
    pub(crate) fn feed(&mut self, payload: &[u8]) -> DepayOut {
        let mut data_nals: Vec<Vec<u8>> = Vec::new();
        let mut finished_nal: Option<Vec<u8>> = None;
        match payload.first().map(|b| b & NAL_TYPE_MASK) {
            // 单 NAL 包（type 1-23 整包即一 NAL）
            Some(t) if (1..=23).contains(&t) => self.push_nal(payload, &mut data_nals),
            // STAP-A：size(2B BE) 前缀多 NAL；损坏即止（丢尾）
            Some(NAL_STAP_A) => {
                let mut cur = &payload[1.min(payload.len())..];
                while cur.len() >= 2 {
                    let n = usize::from(u16::from_be_bytes([cur[0], cur[1]]));
                    if n == 0 || cur.len() < 2 + n {
                        break;
                    }
                    self.push_nal(&cur[2..2 + n], &mut data_nals);
                    cur = &cur[2 + n..];
                }
            }
            // FU-A：S/E 位重组（载荷不足 2 字节视为损坏，忽略）
            Some(NAL_FU_A) if payload.len() >= 2 => {
                let start = payload[1] & 0x80 != 0;
                let end = payload[1] & 0x40 != 0;
                let fu_type = payload[1] & NAL_TYPE_MASK;
                if start {
                    // 重构原 NAL 头：F/NRI 取 FU indicator，type 取 FU header
                    let header = (payload[0] & 0xE0) | fu_type;
                    self.fu_buf.clear();
                    self.fu_buf.push(header);
                    self.fu_buf.extend_from_slice(&payload[2..]);
                    self.fu_active = true;
                } else if self.fu_active {
                    self.fu_buf.extend_from_slice(&payload[2..]);
                } else {
                    // 断片（缺首片）：丢弃，等下一个 S 起新帧
                    return DepayOut {
                        config: None,
                        frame: None,
                    };
                }
                if end {
                    self.fu_active = false;
                    finished_nal = Some(std::mem::take(&mut self.fu_buf));
                }
            }
            // 其余聚合形态（STAP-B/FU-B/MTAP 等）不支持，忽略
            _ => {}
        }
        if let Some(nal) = finished_nal {
            self.push_nal(&nal, &mut data_nals);
        }
        self.finalize(data_nals)
    }

    /// 归类一个 NAL：参数集收字段、AUD 剥离、其余为数据 NAL
    fn push_nal(&mut self, nal: &[u8], data_nals: &mut Vec<Vec<u8>>) {
        if nal.is_empty() {
            return;
        }
        match nal[0] & NAL_TYPE_MASK {
            NAL_SPS => self.sps = Some(nal.to_vec()),
            NAL_PPS => self.pps = Some(nal.to_vec()),
            NAL_AUD => {} // AUD 剥离不进 hub 载荷
            _ => data_nals.push(nal.to_vec()),
        }
    }

    /// 参数集齐备则产出注册事件（一次），数据 NAL 重排 Annex B 帧输出
    fn finalize(&mut self, data_nals: Vec<Vec<u8>>) -> DepayOut {
        let mut config = None;
        if !self.registered {
            if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                self.registered = true;
                config = Some(build_avcc(sps, pps));
            }
        }
        let frame = if data_nals.is_empty() {
            None
        } else {
            let keyframe = data_nals.iter().any(|n| n[0] & NAL_TYPE_MASK == NAL_IDR);
            let mut annexb = Vec::new();
            for nal in &data_nals {
                annexb.extend_from_slice(&START_CODE);
                annexb.extend_from_slice(nal);
            }
            Some((annexb, keyframe))
        };
        DepayOut { config, frame }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常见 baseline 档 SPS（同 packet.rs / test_media_hub 样例）
    const SPS: &[u8] = &[
        0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
        0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
        0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];
    /// 常见 PPS
    const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

    /// 拼一个 RTP 包（v2 / 无 padding / 无 extension / PT 96）
    fn rtp(seq: u16, ts: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80u8, 96];
        p.extend_from_slice(&seq.to_be_bytes());
        p.extend_from_slice(&ts.to_be_bytes());
        p.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        p.extend_from_slice(payload);
        p
    }

    #[test]
    fn depay_single_nal_idr_keyframe() {
        let mut d = H264Depay::default();
        d.set_parameter_sets(SPS.to_vec(), PPS.to_vec());
        let out = d.feed(&[0x65, 0x11, 0x22]);
        // 参数集带外预置：首个数据包即产出注册
        let config = out.config.expect("config on first frame");
        assert_eq!(config, build_avcc(SPS, PPS));
        let (payload, key) = out.frame.expect("frame out");
        let mut expect = Vec::from(&START_CODE[..]);
        expect.extend_from_slice(&[0x65, 0x11, 0x22]);
        assert_eq!(payload, expect);
        assert!(key, "IDR → keyframe");
        // 后续包不再重复注册
        let out = d.feed(&[0x41, 0x01]);
        assert!(out.config.is_none());
        assert!(!out.frame.unwrap().1, "非 IDR 非 keyframe");
    }

    #[test]
    fn depay_fu_a_reassembly() {
        let mut d = H264Depay::default();
        d.set_parameter_sets(SPS.to_vec(), PPS.to_vec());
        d.feed(&[0x65, 0xAA]); // 占位：保证预置注册已完成
        let nal = [0x65u8, 0x11, 0x22, 0x33, 0x44, 0x55];
        // 首片（S=1, type=5）：indicator=0x7C（NRI=3 | type 28）
        let out1 = d.feed(&[0x7C, 0x80 | 5, 0x11, 0x22]);
        assert!(out1.config.is_none() && out1.frame.is_none(), "中间片无输出");
        // 末片（E=1）
        let out = d.feed(&[0x7C, 0x40 | 5, 0x33, 0x44, 0x55]);
        let (payload, key) = out.frame.expect("reassembled frame");
        let mut expect = Vec::from(&START_CODE[..]);
        expect.extend_from_slice(&nal);
        assert_eq!(payload, expect, "FU-A 重构 NAL 头 + 拼载荷");
        assert!(key);
    }

    #[test]
    fn depay_fu_a_broken_slice_dropped() {
        let mut d = H264Depay::default();
        d.set_parameter_sets(SPS.to_vec(), PPS.to_vec());
        // 无 S 的续片（缺首片）：丢弃不 panic
        let out = d.feed(&[0x7C, 0x40 | 5, 0x33]);
        assert!(out.frame.is_none());
        // 下一帧从 S 起正常重组
        let out = d.feed(&[0x7C, 0x80 | 5, 0x11]);
        assert!(out.frame.is_none());
        let out = d.feed(&[0x7C, 0x40 | 5, 0x22]);
        assert!(out.frame.is_some());
    }

    #[test]
    fn depay_stap_a_multi_nal() {
        let mut d = H264Depay::default();
        d.set_parameter_sets(SPS.to_vec(), PPS.to_vec());
        // 预置注册已被首个包消费（与信令路径行为一致）
        let _ = d.feed(&[0x41, 0x01]);
        // STAP-A：IDR + 非 IDR 两 NAL
        let mut stap = vec![0x78u8];
        stap.extend_from_slice(&3u16.to_be_bytes());
        stap.extend_from_slice(&[0x65, 0x01, 0x02]);
        stap.extend_from_slice(&2u16.to_be_bytes());
        stap.extend_from_slice(&[0x41, 0x03]);
        let out = d.feed(&stap);
        assert!(out.config.is_none(), "sprop 预置后无再注册");
        let (payload, key) = out.frame.expect("stap-a frame");
        let mut expect: Vec<u8> = Vec::new();
        expect.extend_from_slice(&START_CODE);
        expect.extend_from_slice(&[0x65, 0x01, 0x02]);
        expect.extend_from_slice(&START_CODE);
        expect.extend_from_slice(&[0x41, 0x03]);
        assert_eq!(payload, expect);
        assert!(key, "聚合包含 IDR → keyframe");
    }

    #[test]
    fn depay_inband_param_sets_and_aud_strip() {
        let mut d = H264Depay::default();
        // 真实 NAL 头的 SPS（type 7）/PPS（type 8）样例
        let mut sps_nal = vec![0x67u8];
        sps_nal.extend_from_slice(SPS);
        let mut pps_nal = vec![0x68u8];
        pps_nal.extend_from_slice(PPS);
        // STAP-A：AUD + SPS + PPS + IDR（带内参数集一包全带）
        let mut stap = vec![0x78u8];
        for nal in [&[0x09u8, 0xF0][..], &sps_nal[..], &pps_nal[..], &[0x65, 0x01][..]] {
            stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap.extend_from_slice(nal);
        }
        let out = d.feed(&stap);
        // 注册事件：avcC 由带内参数集构造
        assert_eq!(
            out.config.expect("inband config"),
            build_avcc(&sps_nal, &pps_nal)
        );
        // 帧载荷：AUD/SPS/PPS 全剥离，只留 IDR
        let (payload, key) = out.frame.expect("frame with idr");
        let mut expect = Vec::from(&START_CODE[..]);
        expect.extend_from_slice(&[0x65, 0x01]);
        assert_eq!(payload, expect);
        assert!(key);
    }

    #[test]
    fn parse_rtp_header_variants() {
        // 基础 12 字节头
        let pkt = rtp(7, 90_000, &[1, 2, 3]);
        let p = parse_rtp(&pkt).expect("basic rtp");
        assert_eq!(p.timestamp, 90_000);
        assert_eq!(p.payload, &[1, 2, 3]);
        // 带 padding：载荷尾部 3 字节 padding
        let mut padded = rtp(8, 90_090, &[4, 5, 6, 0, 0, 3]);
        padded[0] |= 0x20;
        let p = parse_rtp(&padded).expect("padded rtp");
        assert_eq!(p.payload, &[4, 5, 6]);
        // 带 extension：载荷 = profile(2B)+len(2B，1 word) + 4B ext 数据
        // + 4B 真载荷（extension 总消耗 4+4*words 字节）
        let mut ext = rtp(9, 90_180, &[0xAB, 0xCD, 0, 1, 0x55, 0x66, 0x77, 0x88, 1, 2, 3, 4]);
        ext[0] |= 0x10;
        let p = parse_rtp(&ext).expect("ext rtp");
        assert_eq!(p.timestamp, 90_180);
        assert_eq!(p.payload, &[1, 2, 3, 4], "extension 跳过");
        // CSRC：1 个（头 16 字节）
        let mut csrc = rtp(10, 1, &[9]);
        csrc[0] |= 0x01;
        csrc.insert(12, 0xAA);
        csrc.insert(13, 0xBB);
        csrc.insert(14, 0xCC);
        csrc.insert(15, 0xDD);
        let p = parse_rtp(&csrc).expect("csrc rtp");
        assert_eq!(p.payload, &[9]);
        // 损坏：长度不足 / 版本错 / padding 越界
        assert!(parse_rtp(&[0u8; 5]).is_none());
        assert!(parse_rtp(&[0x40, 96, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
        let mut bad_pad = rtp(11, 1, &[1, 0, 0, 9]);
        bad_pad[0] |= 0x20;
        assert!(parse_rtp(&bad_pad).is_none());
    }

    #[test]
    fn parse_interleaved_transport_header() {
        assert_eq!(
            parse_interleaved("RTP/AVP/TCP;interleaved=0-1"),
            Some((0, 1))
        );
        assert_eq!(
            parse_interleaved("RTP/AVP/TCP;unicast;interleaved=4-5;ssrc=1"),
            Some((4, 5))
        );
        assert_eq!(parse_interleaved("RTP/AVP/UDP;client_port=1-2"), None);
        assert_eq!(parse_interleaved("RTP/AVP/TCP;interleaved=x"), None);
    }

    #[test]
    fn sdp_parse_video_track() {
        let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=T\r\nt=0 0\r\n\
             a=control:rtsp://h/live\r\n\
             m=video 0 RTP/AVP 96\r\n\
             a=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1;sprop-parameter-sets=ZAAfrNlAUAW7AWwGKCBgPFADYBZwAAADAAEAAAMAMg8WLZY=,aOvssiw=\r\n\
             a=control:trackID=1\r\n";
        let v = parse_sdp_video(sdp).expect("h264 track");
        assert_eq!(v.control.as_deref(), Some("trackID=1"));
        assert_eq!(v.sprop_sps.as_deref(), Some(SPS));
        assert_eq!(v.sprop_pps.as_deref(), Some(PPS));
        // 非 H264 轨 → None
        let non_h264 =
            "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 MP4V-ES/90000\r\n";
        assert!(parse_sdp_video(non_h264).is_none());
        // 无媒体级 control 回落 session 级
        let session_ctrl = "v=0\r\na=control:rtsp://h/live\r\n\
             m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n";
        let v = parse_sdp_video(session_ctrl).expect("session control fallback");
        assert_eq!(v.control.as_deref(), Some("rtsp://h/live"));
    }

    #[test]
    fn resolve_control_variants() {
        let base = rtsp_types::Url::parse("rtsp://127.0.0.1:8554/live").expect("url");
        // 绝对 URL 原样
        assert_eq!(
            resolve_control(&base, Some("rtsp://other/x")),
            "rtsp://other/x"
        );
        // * 与缺失回落流 URL
        assert_eq!(resolve_control(&base, Some("*")), base.to_string());
        assert_eq!(resolve_control(&base, None), base.to_string());
        // 根相对
        assert_eq!(
            resolve_control(&base, Some("/abs/track")),
            "rtsp://127.0.0.1:8554/abs/track"
        );
        // 相对路径：拼在流路径后（live555 惯例）
        assert_eq!(
            resolve_control(&base, Some("trackID=1")),
            "rtsp://127.0.0.1:8554/live/trackID=1"
        );
        // 显式端口缺省时不带端口（默认 554 隐含）
        let no_port = rtsp_types::Url::parse("rtsp://cam/live").expect("url");
        assert_eq!(
            resolve_control(&no_port, Some("trackID=2")),
            "rtsp://cam/live/trackID=2"
        );
    }

    #[test]
    fn timestamp_zeroing_wrapping() {
        // 首包归零 + u32 环回（wrapping_sub）口径
        let base: u32 = 4_294_967_000;
        let next = 120u32; // 环回后
        let delta_ms = u64::from(next.wrapping_sub(base)) / RTP_CLOCK_DIV;
        assert_eq!(delta_ms, 4, "环回后 delta=416 tick → 4ms");
        // 常规换算：90000 tick = 1000ms
        assert_eq!(u64::from(90_000u32.wrapping_sub(0)) / RTP_CLOCK_DIV, 1000);
    }
}
