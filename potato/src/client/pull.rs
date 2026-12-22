//! 通用拉流面（feature `rtmp` / `flv` / `rtsp-pull` 任一）：`pull(url)`
//! 单自由函数按 scheme 自动分流，统一收 [`MediaPacket`](crate::media::MediaPacket)
//! （视频 Annex B / AAC 裸帧，毫秒时间戳）与轨表（[`TrackInfo`](crate::media::TrackInfo)
//! 携 avcC / hvcC / ASC 解码配置）。
//!
//! - `rtmp://host[:port]/app/stream` → RTMP play（[`RtmpPullClient`]）
//! - `rtsp://host[:port]/app/stream` → RTSP（[`crate::media::RtspPuller`]
//!   拉进进程媒体总线 + 总线订阅泵出；该流同总线可见，进程内其他观看者
//!   可共享——级联桥接随拉流免费成立；同 path 已有发布者 → connect 即
//!   Err(403)）
//! - `http(s)://…/app/stream.flv` → HTTP-FLV（Session::get_streaming 接管
//!   chunked；`.m3u8` 结尾 Err 提示走 HlsClient——HLS 段粒度与
//!   MediaPacket 粒度不同，不在通用拉流面）
//! - `ws(s)://…/app/stream` → WS-FLV（binary 帧 FLV 字节流；graphql-ws
//!   等同 scheme 其他子协议走 websocket 客户端 API 不经 pull）
//!
//! `recv()` 语义：断链 / chunked 终结 / WS Close → `Ok(None)`（与 RTMP 拉
//! 流 EOF 同口径）；FLV 序列头 / script 标签内部消化（注册轨），不冒泡。

use crate::media::flv::{flv_tag_shape, flv_tag_to_packet, FlvParser, FlvTag};
use crate::media::packet::{Codec, CodecConfig, TrackKind};
use crate::media::track::TrackTable;
use crate::media::{MediaPacket, TrackInfo};

/// 通用拉流句柄：scheme 分流后的统一消费面
pub struct PullStream {
    transport: Transport,
    /// rtsp 臂的拉流桥任务（Drop 时显式 stop 断上游；None = 其他臂）
    rtsp_puller: Option<crate::media::rtsp_pull::RtspPuller>,
    /// rtsp 臂轨道缓存（随 recv 刷新；其余臂即时取核心面）
    tracks_cache: Vec<TrackInfo>,
}

/// 内部传输臂（FLV 两核模块私有，不公开构造面）
enum Transport {
    #[cfg(feature = "rtmp")]
    Rtmp(Box<crate::client::rtmp_play::RtmpPullClient>),
    #[cfg(feature = "rtsp-pull")]
    Rtsp(crate::media::Subscriber),
    #[cfg(feature = "flv")]
    HttpFlv(HttpFlvCore),
    #[cfg(feature = "flv")]
    WsFlv(WsFlvCore),
}

/// HTTP-FLV 拉流核（模块私有）：chunked 字节流 → [`FlvParser`] → 轨注册
/// / [`MediaPacket`] 泵
struct HttpFlvCore {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    parser: FlvParser,
    table: TrackTable,
    /// 解析产出待消化 tag 队列（一次 feed 产出多 tag 时逐个处理不丢包）
    pending: std::collections::VecDeque<FlvTag>,
}

/// WS-FLV 拉流核（模块私有）：binary 帧 → 同上
struct WsFlvCore {
    ws: crate::Websocket,
    parser: FlvParser,
    table: TrackTable,
    pending: std::collections::VecDeque<FlvTag>,
}

/// FLV 单 tag 消化：序列头 → 轨注册（同 codec 替换 config）、script /
/// 未知形态 → 跳过、帧 → [`MediaPacket`]（无轨可挂的帧丢弃——序列头
/// 先行）
fn pump_one_tag(table: &mut TrackTable, tag: &FlvTag) -> anyhow::Result<Option<MediaPacket>> {
    // 形态判别：None = 不认识的 codec / packet type（与服务端 demux 同
    // 口径跳过），不报错
    let Some((codec, seq_config)) = flv_tag_shape(tag.tag_type, &tag.body) else {
        return Ok(None);
    };
    match seq_config {
        // 序列头：注册 / 更新轨（内部消化，不产出包）
        Some(config) => {
            let kind = match codec {
                Codec::Aac | Codec::Opus | Codec::Mp3 => TrackKind::Audio,
                Codec::H264 | Codec::H265 | Codec::Av1 => TrackKind::Video,
            };
            table.register(&CodecConfig {
                kind,
                codec,
                config: config.to_vec(),
            });
            Ok(None)
        }
        // 帧：须已有同 codec 轨（codec 唯一决定 kind）
        None => match table.all().iter().find(|t| t.codec == codec) {
            Some(t) => flv_tag_to_packet(t.track_id, tag),
            None => Ok(None),
        },
    }
}

/// FLV 核共用 recv 循环：先消化 pending 存量 tag，见底再拉下一块字节
async fn pump_flv_core(
    rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    parser: &mut FlvParser,
    table: &mut TrackTable,
    pending: &mut std::collections::VecDeque<FlvTag>,
) -> anyhow::Result<Option<MediaPacket>> {
    loop {
        if let Some(tag) = pending.pop_front() {
            if let Some(packet) = pump_one_tag(table, &tag)? {
                return Ok(Some(packet));
            }
            continue;
        }
        let Some(chunk) = rx.recv().await else {
            // chunked 终结（服务端断发布者 / 被踢 / 断连窗口过期）
            return Ok(None);
        };
        for tag in parser.feed(&chunk) {
            pending.push_back(tag);
        }
    }
}

impl PullStream {
    /// 收一包：断链 / 流终结 → `Ok(None)`；解析错误 / 连接错误 → Err。
    /// 序列头与 script 标签内部消化（注册轨后不冒泡）。
    pub async fn recv(&mut self) -> anyhow::Result<Option<MediaPacket>> {
        match &mut self.transport {
            #[cfg(feature = "rtmp")]
            Transport::Rtmp(client) => Ok(client.recv().await?),
            #[cfg(feature = "rtsp-pull")]
            Transport::Rtsp(sub) => {
                let packet = sub.recv().await;
                // 轨表快照随包刷新（序列头到达即补）
                self.tracks_cache = sub.tracks();
                Ok(packet)
            }
            #[cfg(feature = "flv")]
            Transport::HttpFlv(core) => {
                let HttpFlvCore {
                    rx,
                    parser,
                    table,
                    pending,
                } = core;
                pump_flv_core(rx, parser, table, pending).await
            }
            #[cfg(feature = "flv")]
            Transport::WsFlv(core) => loop {
                if let Some(tag) = core.pending.pop_front() {
                    if let Some(packet) = pump_one_tag(&mut core.table, &tag)? {
                        return Ok(Some(packet));
                    }
                    continue;
                }
                match core.ws.recv().await {
                    // WS Close / 断链 = 流结束（同 RTMP EOF 口径）
                    Ok(crate::WsFrame::Close(_)) | Err(_) => return Ok(None),
                    Ok(crate::WsFrame::Binary(data)) => {
                        for tag in core.parser.feed(&data) {
                            core.pending.push_back(tag);
                        }
                    }
                    // 文本帧非 WS-FLV 语义：静默跳过
                    Ok(crate::WsFrame::Text(_)) => {}
                }
            },
        }
    }

    /// 轨道表快照：随序列头到达增长（RTSP 臂 = 总线侧随包刷新的缓存）
    pub fn tracks(&self) -> &[TrackInfo] {
        match &self.transport {
            #[cfg(feature = "rtmp")]
            Transport::Rtmp(client) => client.tracks(),
            #[cfg(feature = "rtsp-pull")]
            Transport::Rtsp(_) => &self.tracks_cache,
            #[cfg(feature = "flv")]
            Transport::HttpFlv(core) => core.table.all(),
            #[cfg(feature = "flv")]
            Transport::WsFlv(core) => core.table.all(),
        }
    }
}

impl Drop for PullStream {
    fn drop(&mut self) {
        // rtsp 桥任务：stop = abort（Publisher 随任务退出 Drop → 总线下线）
        if let Some(puller) = self.rtsp_puller.take() {
            puller.stop();
        }
    }
}

/// 通用拉流入口：url 的 scheme 自动决定通道（不设显式协议参数）。
pub async fn pull(url: &str) -> anyhow::Result<PullStream> {
    let scheme = url
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .ok_or_else(|| anyhow::anyhow!("pull: url missing scheme: {url}"))?;
    match scheme.as_str() {
        "rtsp" => pull_rtsp_dispatch(url).await,
        "http" | "https" => pull_http_flv_dispatch(url).await,
        "ws" | "wss" => pull_ws_flv_dispatch(url).await,
        "rtmp" => pull_rtmp_dispatch(url).await,
        other => anyhow::bail!(
            "pull: unsupported scheme {other:?} (rtmp/rtsp/http/https/ws/wss)"
        ),
    }
}

/// scheme 分派包装（feature 关闭态 = 显式 Err，文案提示所需 feature）
#[cfg(feature = "rtsp-pull")]
async fn pull_rtsp_dispatch(url: &str) -> anyhow::Result<PullStream> {
    pull_rtsp(url).await
}
#[cfg(not(feature = "rtsp-pull"))]
async fn pull_rtsp_dispatch(_url: &str) -> anyhow::Result<PullStream> {
    anyhow::bail!("pull: rtsp:// requires the \"rtsp-pull\" feature")
}

#[cfg(feature = "flv")]
async fn pull_http_flv_dispatch(url: &str) -> anyhow::Result<PullStream> {
    pull_http_flv(url).await
}
#[cfg(not(feature = "flv"))]
async fn pull_http_flv_dispatch(_url: &str) -> anyhow::Result<PullStream> {
    anyhow::bail!("pull: http(s):// http-flv requires the \"flv\" feature")
}

#[cfg(feature = "flv")]
async fn pull_ws_flv_dispatch(url: &str) -> anyhow::Result<PullStream> {
    pull_ws_flv(url).await
}
#[cfg(not(feature = "flv"))]
async fn pull_ws_flv_dispatch(_url: &str) -> anyhow::Result<PullStream> {
    anyhow::bail!("pull: ws(s):// ws-flv requires the \"flv\" feature")
}

#[cfg(feature = "rtmp")]
async fn pull_rtmp_dispatch(url: &str) -> anyhow::Result<PullStream> {
    let (base, app, stream) = crate::client::rtmp_play::split_rtmp_stream_url(url)?;
    let mut client = crate::client::rtmp_play::RtmpPullClient::connect(&base).await?;
    client.connect_app(&app).await?;
    client.play(&stream).await?;
    Ok(PullStream {
        transport: Transport::Rtmp(Box::new(client)),
        rtsp_puller: None,
        tracks_cache: Vec::new(),
    })
}
#[cfg(not(feature = "rtmp"))]
async fn pull_rtmp_dispatch(_url: &str) -> anyhow::Result<PullStream> {
    anyhow::bail!("pull: rtmp:// requires the \"rtmp\" feature")
}

/// rtsp 臂：RtspPuller 桥任务拉进进程媒体总线（同 path 已有发布者 →
/// start 即 Err(403)），总线订阅泵出。副作用 = 该流同总线可见，进程内
/// 其他观看者可共享。
#[cfg(feature = "rtsp-pull")]
async fn pull_rtsp(url: &str) -> anyhow::Result<PullStream> {
    // bus path = URL path 段（去 query、去首尾 '/'；须为 "app/stream" 形态）
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let after_authority = rest
        .split_once('/')
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow::anyhow!("pull: rtsp url missing path: {url}"))?;
    let bus_path = after_authority
        .split(['?', '&'])
        .next()
        .unwrap_or(after_authority)
        .trim_matches('/')
        .to_string();
    anyhow::ensure!(
        TrackTable::split_stream_path(&bus_path).is_ok(),
        "pull: rtsp url path must be \"app/stream\": {bus_path:?}"
    );
    let puller =
        crate::media::rtsp_pull::RtspPuller::start(url, bus_path.clone(), Default::default())
            .await?;
    // 信令全通过（DESCRIBE/SETUP/PLAY）再订阅；失败则停桥返回 Err
    if !puller
        .wait_playing(std::time::Duration::from_secs(10))
        .await
    {
        puller.stop();
        anyhow::bail!("pull: rtsp signaling not completed within 10s");
    }
    let mreq = crate::media::MediaRequest::play(&bus_path, crate::media::MediaProtocol::Rtsp);
    let subscriber = crate::media::subscribe(&mreq)
        .await
        .map_err(|e| anyhow::anyhow!("pull: bus subscribe rejected: {e}"))?;
    let tracks_cache = subscriber.tracks();
    Ok(PullStream {
        transport: Transport::Rtsp(subscriber),
        rtsp_puller: Some(puller),
        tracks_cache,
    })
}

/// HTTP-FLV 臂：非 2xx 读 body 报 Err（鉴权 403/410/无轨 404 在 connect
/// 即浮出）；chunked 流交 [`HttpFlvCore`]
#[cfg(feature = "flv")]
async fn pull_http_flv(url: &str) -> anyhow::Result<PullStream> {
    // HLS playlist 不在通用拉流面：后缀提示走 HlsClient（query 先剥）
    let path = url.split(['?', '&']).next().unwrap_or(url);
    anyhow::ensure!(
        !path.ends_with(".m3u8"),
        "pull: HLS playlist url (use HlsClient; pull covers live FLV only)"
    );
    let mut session = crate::client::Session::new();
    let mut res = session.get_streaming(url, Vec::new()).await?;
    if !(200..300).contains(&res.http_code) {
        let body = res.body.data().await;
        let head = String::from_utf8_lossy(&body[..body.len().min(200)]);
        anyhow::bail!("pull: http-flv got HTTP {} {head}", res.http_code);
    }
    let rx = match res.body {
        crate::HttpResponseBody::Stream(rx) => rx,
        crate::HttpResponseBody::Data(_) | crate::HttpResponseBody::Static { .. } => {
            anyhow::bail!("pull: http-flv response is not a streaming body (chunked required)")
        }
    };
    Ok(PullStream {
        transport: Transport::HttpFlv(HttpFlvCore {
            rx,
            parser: FlvParser::new(),
            table: TrackTable::default(),
            pending: std::collections::VecDeque::new(),
        }),
        rtsp_puller: None,
        tracks_cache: Vec::new(),
    })
}

/// WS-FLV 臂：升级后按 binary 帧拼 FLV 字节流（服务端 1MiB 拆帧由
/// [`FlvParser`] 任意分片天然兼容）
#[cfg(feature = "flv")]
async fn pull_ws_flv(url: &str) -> anyhow::Result<PullStream> {
    let ws = crate::Websocket::connect(url, Vec::new()).await?;
    Ok(PullStream {
        transport: Transport::WsFlv(WsFlvCore {
            ws,
            parser: FlvParser::new(),
            table: TrackTable::default(),
            pending: std::collections::VecDeque::new(),
        }),
        rtsp_puller: None,
        tracks_cache: Vec::new(),
    })
}
