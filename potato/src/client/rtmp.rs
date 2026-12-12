//! RTMP 推流客户端（feature `rtmp`）。
//!
//! 复用 [`crate::media::rtmp`] sans-io 核的客户端形态：TCP 连接 + 握手 →
//! connect → createStream → publish → 推媒体数据。入口链式语义：
//! `RtmpPushClient::connect(url) -> connect_app(app) -> publish(path) ->
//! send_media(reader)`；收尾 `finish()`（FCUnpublish + deleteStream +
//! 半关写半部，服务端随之下线发布者，订阅端观察到流结束）。
//!
//! 与 media/rtmp 核的复用边界：
//! - 直接复用 [`ChunkEncoder`] / [`ChunkDecoder`]（chunk 双向编解码）、
//!   `encode_command` / `decode_command_message`（AMF0 命令）、`RTMP_VERSION`
//!   / `HANDSHAKE_SIZE` / 消息类型常量与 `RtmpMessage` 控制消息构造器；
//! - 握手核（[`crate::media::rtmp::ServerHandshake`]）只暴露服务端形态，
//!   客户端侧 C0/C1/C2 与 S0S1S2 校验在本模块自行组合底层原语（simple
//!   形态：C1[4..8] 全零，服务端回 simple S1 + C1 原文 echo S2 时校验
//!   echo 一致）；
//! - FLV 解复用直接复用 [`FlvParser`] / [`FlvTag`]（media::flv 无独立
//!   feature 门），FLV tag body 原样作为 RTMP 音/视频/脚本消息体
//!   （RTMP 与 FLV 同构，media::flv 模块头口径）。
//!
//! 推流模式（`send_media` 族）：
//! - 全速推 [`send_media`](RtmpPushClient::send_media)：tag 解出即写，
//!   不按时间戳节流（离线转推 / 测试用）；
//! - 实时推 [`send_media_realtime`](RtmpPushClient::send_media_realtime)：
//!   按 FLV 内嵌时间戳相对首 tag 节流（模拟直播实时源）。
//!
//! MP4 文件转推（`send_mp4` 族，feature `hls` / `vod` 任一启用）：
//! - [`send_mp4`](RtmpPushClient::send_mp4) 全速 /
//!   [`send_mp4_realtime`](RtmpPushClient::send_mp4_realtime) 实时节流：
//!   mp4 crate 解封装（H264/AAC 直通）→ 序列头 + 样本 tag → 同一条
//!   RTMP 连接，转推本地 MP4（离线转推 / 轮播源 / 测试源）。
//!
//! 输入源统一为 `impl AsyncRead + Unpin`（`&[u8]`、`std::io::Cursor`、
//! `tokio::fs::File` 均可直接传入）；尾部不完整 tag 丢弃，文件头签名
//! 非法报错上抛（MP4 源整体读入内存后解析——解封装需 Read + Seek）。
//!
//! 注意：本模块在 std 体系（client/），底层核在 media feature；
//! `rtmp` feature 同时启用两者。

use std::collections::HashMap;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::media::flv::{FlvParser, FlvTag};
use crate::media::rtmp::{
    decode_command_message, encode_command, Amf0Value, AmfCommand, ChunkDecoder, ChunkEncoder,
    RtmpMessage, DEFAULT_CHUNK_SIZE, DEFAULT_MAX_CHUNK_SIZE, DEFAULT_MAX_MESSAGE_SIZE,
    HANDSHAKE_SIZE, MSG_AUDIO, MSG_COMMAND_AMF0, MSG_COMMAND_AMF3, MSG_DATA_AMF0, MSG_VIDEO,
    MSG_USER_CONTROL, MSG_WINDOW_ACK_SIZE, RTMP_VERSION, USER_CONTROL_PING_REQUEST,
};

/// RTMP 默认端口（spec 惯例；URL 未显式给端口时使用）
pub(crate) const DEFAULT_RTMP_PORT: u16 = 1935;
/// 客户端出向 chunk size（连接期经 Set Chunk Size 向服务端宣告；须不超
/// 服务端默认 max_chunk_size 4096）
pub(crate) const OUT_CHUNK_SIZE: u32 = 4096;
/// 命令应答等待上限（本地/慢网通用裕量）
pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// 推流期间对端 Ack 窗口缺省值（服务端宣告 WindowAckSize 后覆盖）
pub(crate) const DEFAULT_ACK_WINDOW: u32 = 2_500_000;
/// FLV 喂入读缓冲（单次 AsyncRead 切片大小）
pub(crate) const READ_BUFFER_SIZE: usize = 8 * 1024;
/// FLV tag 类型：音频（与 RTMP 音频消息 type 8 同值）
const TAG_TYPE_AUDIO: u8 = 8;
/// FLV tag 类型：视频（与 RTMP 视频消息 type 9 同值）
const TAG_TYPE_VIDEO: u8 = 9;
/// FLV tag 类型：脚本（与 RTMP AMF0 数据消息 type 18 同值）
const TAG_TYPE_SCRIPT: u8 = 18;

/// 一次推流的汇总统计（tag 计数与时间跨度）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PushSummary {
    /// 已推视频 tag 数（含序列头 tag）
    pub video_tags: u32,
    /// 已推音频 tag 数（含序列头 tag）
    pub audio_tags: u32,
    /// 已推脚本 tag 数（onMetaData 等）
    pub script_tags: u32,
    /// 时间跨度（毫秒）：最大 tag 时间戳 − 首 tag 时间戳（无 tag 时为 0；
    /// 音视频交错时取全流最大值，即 FLV 内容时间轴总长）
    pub duration_ms: u32,
}

/// RTMP 推流客户端：一条连接走完
/// connect → connect_app → publish → send_media → finish 全生命周期。
///
/// 协议核状态（chunk 编解码器、事务 id 计数、流绑定）在结构体内，
/// 网络 I/O 由各方法就地驱动；不跨任务共享，方法均取 `&mut self`。
pub struct RtmpPushClient {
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
    /// createStream 分配的媒体流 id（publish 成功后绑定）
    stream_id: Option<u32>,
    /// 已发布的流名（finish 的 FCUnpublish 用）
    publish_path: Option<String>,
    /// 对端宣告的 Ack 窗口（字节；WindowAckSize 到达更新）
    peer_ack_window: u32,
    /// 推流/读应答间隙收到的命令缓存（wait_command 先查这里）
    pending_commands: Vec<AmfCommand>,
}

impl RtmpPushClient {
    /// 第一步：TCP 连接 + RTMP 握手（C0/C1/C2，simple 形态）。
    ///
    /// `url` 形态 `rtmp://host[:port][/...]`（端口缺省 1935，路径段忽略——
    /// app 由 [`connect_app`](Self::connect_app) 显式给出）。握手中读出
    /// S0S1S2：S0 版本非法报错；S1 为 simple 形态（[4..8] 全零）时校验
    /// S2 = C1 原文 echo；complex 形态服务端不回 echo，跳过校验（本库
    /// 服务端恒回 simple，见 handshake 模块头的兼容取舍）。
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
            publish_path: None,
            peer_ack_window: DEFAULT_ACK_WINDOW,
            pending_commands: Vec::new(),
        };
        // 宣告出向 chunk size 并切换（宣告消息本身仍按默认 128 切片编码）
        client
            .write_message(&RtmpMessage::set_chunk_size(OUT_CHUNK_SIZE))
            .await?;
        client.encoder.set_chunk_size(OUT_CHUNK_SIZE);
        Ok(client)
    }

    /// 第二步：connect 命令（AMF0）。组装 tcUrl = `{base}/{app}`，等待
    /// `_result` 并校验 info.code == `NetConnection.Connect.Success`；
    /// `_error` / 非 Success 码报错上抛。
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

    /// 第三步：createStream + publish 命令（stream key = `path`）。
    ///
    /// 等待 createStream `_result` 取流 id，再等 publish 的 onStatus：
    /// error level / Reject 类码（`NetStream.Publish.Rejected` 等）报错
    /// 上抛（鉴权拒绝路径）；`NetStream.Publish.Start` 即发布就位。
    pub async fn publish(&mut self, path: &str) -> anyhow::Result<()> {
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

        // publish：等待 onStatus（事务 id 回带；宽容 tid=0 的异形服务端）
        let tid = self.alloc_tid();
        self.send_command(
            "publish",
            tid,
            &[
                Amf0Value::Null,
                Amf0Value::Utf8String(path.to_string()),
                Amf0Value::Utf8String("live".to_string()),
            ],
            sid,
        )
        .await?;
        let cmd = self
            .wait_command("publish onStatus", |c| {
                c.name == "onStatus" && (c.transaction_id == tid || c.transaction_id == 0.0)
            })
            .await?;
        let (code, desc) = status_code_and_description(&cmd);
        let rejected = code.as_deref().is_some_and(|c| {
            c.contains("Reject")
                || c.contains("Failed")
                || c.contains("BadName")
                || c.contains("Error")
        });
        anyhow::ensure!(
            !rejected,
            "rtmp client: publish rejected: {} {}",
            code.unwrap_or_else(|| "unknown".to_string()),
            desc.unwrap_or_default()
        );
        self.publish_path = Some(path.to_string());
        Ok(())
    }

    /// 第四步：推媒体数据（全速模式）。
    ///
    /// `reader` 为 FLV 字节源（`&[u8]` / `Cursor` / `File` 等任意
    /// `AsyncRead + Unpin`）。逐 tag 解析：FLV tag body 原样作为 RTMP
    /// 音/视频/AMF0 数据消息体（复用 flv.rs 同构口径，序列头随首帧），
    /// 不按时间戳节流。尾部不完整 tag 丢弃；文件头签名非法报错。
    /// 返回推流汇总。
    pub async fn send_media(
        &mut self,
        reader: impl AsyncRead + Unpin,
    ) -> anyhow::Result<PushSummary> {
        self.pump_media(reader, false).await
    }

    /// 第四步（实时模式）：同 [`send_media`](Self::send_media)，但按 FLV
    /// 内嵌时间戳相对首 tag 节流——tag 时间戳领先墙钟时不写（sleep 补齐），
    /// 模拟直播实时源；时间戳倒退/持平不加速。
    pub async fn send_media_realtime(
        &mut self,
        reader: impl AsyncRead + Unpin,
    ) -> anyhow::Result<PushSummary> {
        self.pump_media(reader, true).await
    }

    /// 第四步：推媒体数据（MP4 文件转推，全速模式；feature `hls` /
    /// `vod` 任一启用）。
    ///
    /// `reader` 为 MP4 字节源（整体读入内存后解析——解封装需
    /// Read + Seek 形态）。H264 视频轨 + AAC 音频轨直通（透传不转码，
    /// 红线一）：avcC / ASC 参数集作序列头先行，样本视频转 Annex B、
    /// AAC 裸帧原样；时间戳按轨道 timescale 折毫秒，composition time
    /// 不拆分（hub 毫秒单时间戳口径，flv.rs cts 恒 0 同款）；其余轨
    /// 忽略，无任何可用轨报错。返回推流汇总。
    #[cfg(any(feature = "hls", feature = "vod"))]
    pub async fn send_mp4(
        &mut self,
        reader: impl AsyncRead + Unpin,
    ) -> anyhow::Result<PushSummary> {
        self.pump_mp4(reader, false).await
    }

    /// 第四步（实时模式）：同 [`send_mp4`](Self::send_mp4)，但按内嵌
    /// 时间戳相对首样本节流（模拟直播实时源；轮播源 / 测试源用）。
    #[cfg(any(feature = "hls", feature = "vod"))]
    pub async fn send_mp4_realtime(
        &mut self,
        reader: impl AsyncRead + Unpin,
    ) -> anyhow::Result<PushSummary> {
        self.pump_mp4(reader, true).await
    }

    /// 收尾：FCUnpublish + deleteStream 后半关写半部（发 FIN）。服务端
    /// 处理 deleteStream 后下线发布者，订阅端观察到流结束；未 publish
    /// 过则直接半关。连接本体随客户端 Drop 完全关闭。
    pub async fn finish(&mut self) -> anyhow::Result<()> {
        if let Some(sid) = self.stream_id {
            if let Some(path) = self.publish_path.take() {
                let tid = self.alloc_tid();
                self.send_command(
                    "FCUnpublish",
                    tid,
                    &[Amf0Value::Null, Amf0Value::Utf8String(path)],
                    sid,
                )
                .await?;
            }
            let tid = self.alloc_tid();
            self.send_command(
                "deleteStream",
                tid,
                &[Amf0Value::Null, Amf0Value::Number(f64::from(sid))],
                sid,
            )
            .await?;
            self.stream_id = None;
        }
        // 半关写半部：已排队命令字节先行，服务端读侧随后见 FIN
        self.stream.shutdown().await?;
        Ok(())
    }

    /// 已连接的 app（connect_app 成功后记录）
    pub fn app(&self) -> Option<&str> {
        self.app.as_deref()
    }

    /// createStream 分配的媒体流 id（publish 成功后绑定）
    pub fn stream_id(&self) -> Option<u32> {
        self.stream_id
    }

    // ============================================================
    // 内部：命令收发与 FLV 泵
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

    /// 等待满足谓词的命令：先查推流间隙攒下的缓存，再循环读网络
    /// （带总超时；EOF / 超时报错）。期间协议控制消息就地处理。
    async fn wait_command(
        &mut self,
        what: &str,
        matches: impl Fn(&AmfCommand) -> bool,
    ) -> anyhow::Result<AmfCommand> {
        if let Some(pos) = self.pending_commands.iter().position(&matches) {
            return Ok(self.pending_commands.remove(pos));
        }
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let mut tmp = [0u8; READ_BUFFER_SIZE];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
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
    /// Ack 到期回 ack）→ 命令入缓存供 wait_command 匹配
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
                    self.pending_commands.push(cmd);
                }
                _ => {}
            }
        }
        if let Some(total) = self.decoder.take_ack_if_due(self.peer_ack_window) {
            self.write_message(&RtmpMessage::acknowledgement(total)).await?;
        }
        Ok(())
    }

    /// 推流间隙非阻塞排空入向（服务端 Ack / 参数宣告 / ping），保持
    /// 协议礼节（Ack 到期即回）且不阻塞推流节奏
    async fn drain_inbound(&mut self) -> anyhow::Result<()> {
        let mut tmp = [0u8; READ_BUFFER_SIZE];
        loop {
            match self.stream.try_read(&mut tmp) {
                Ok(0) => anyhow::bail!("rtmp client: connection closed by server"),
                Ok(n) => self.ingest(&tmp[..n]).await?,
                // 暂无数据：排空完毕
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// FLV 泵：AsyncRead → FlvParser → 逐 tag 作为 RTMP 消息写出。
    /// `pace` = 是否按内嵌时间戳相对首 tag 节流（实时模式）。
    async fn pump_media(
        &mut self,
        mut reader: impl AsyncRead + Unpin,
        pace: bool,
    ) -> anyhow::Result<PushSummary> {
        let sid = self.stream_id.ok_or_else(|| {
            anyhow::anyhow!("rtmp client: publish() must complete before send_media")
        })?;
        let mut parser = FlvParser::new();
        let mut summary = PushSummary::default();
        let mut first_ts: Option<u32> = None;
        let mut max_ts = 0u32;
        let started = Instant::now();
        let mut buf = [0u8; READ_BUFFER_SIZE];
        loop {
            let n = reader.read(&mut buf).await?;
            let eof = n == 0;
            for tag in parser.feed(&buf[..n]) {
                if pace {
                    pace_wait(&mut first_ts, tag.timestamp_ms, started).await;
                }
                first_ts.get_or_insert(tag.timestamp_ms);
                max_ts = max_ts.max(tag.timestamp_ms);
                let type_id = self.write_flv_tag(tag, sid).await?;
                count_tag(&mut summary, type_id);
            }
            // 推流间隙回服务端 Ack / pong，防止长推流期间窗口积压
            self.drain_inbound().await?;
            if eof {
                break;
            }
        }
        anyhow::ensure!(
            !parser.poisoned(),
            "rtmp client: FLV source has invalid header signature"
        );
        summary.duration_ms = max_ts.saturating_sub(first_ts.unwrap_or(0));
        Ok(summary)
    }

    /// MP4 泵：AsyncRead 整读 → mp4 解封装（H264/AAC 直通）→ 序列头 +
    /// 样本 tag 作为 RTMP 消息写出。`pace` = 按样本时间戳相对首个样本
    /// 节流（实时模式；序列头 tag 时间戳恒 0 不参与基线）。
    #[cfg(any(feature = "hls", feature = "vod"))]
    async fn pump_mp4(
        &mut self,
        mut reader: impl AsyncRead + Unpin,
        pace: bool,
    ) -> anyhow::Result<PushSummary> {
        use crate::media::flv::{config_tags, packet_to_flv_tag};
        use crate::media::mp4_demux::Mp4Source;

        let sid = self.stream_id.ok_or_else(|| {
            anyhow::anyhow!("rtmp client: publish() must complete before send_mp4")
        })?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;
        let mut source = Mp4Source::from_bytes(bytes)?;
        let mut summary = PushSummary::default();
        let mut first_ts: Option<u32> = None;
        let mut max_ts = 0u32;
        let started = Instant::now();

        // 序列头先行（与 send_media 的 FLV 序列头 tag 同形态；时间戳恒 0）
        for track in source.tracks() {
            for tag in config_tags(track) {
                let type_id = self.write_flv_tag(tag, sid).await?;
                count_tag(&mut summary, type_id);
            }
        }

        // 样本合流泵：逐包转 FLV tag 写出，间隙回服务端 Ack / pong
        let mut frames = 0u32;
        while let Some(packet) = source.next_packet() {
            let track = source
                .tracks()
                .iter()
                .find(|t| t.track_id == packet.track_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("rtmp client: mp4 track {} missing info", packet.track_id)
                })?;
            let tag = packet_to_flv_tag(track, &packet)?;
            if pace {
                pace_wait(&mut first_ts, tag.timestamp_ms, started).await;
            }
            first_ts.get_or_insert(tag.timestamp_ms);
            max_ts = max_ts.max(tag.timestamp_ms);
            let type_id = self.write_flv_tag(tag, sid).await?;
            count_tag(&mut summary, type_id);
            frames += 1;
            if frames.is_multiple_of(32) {
                self.drain_inbound().await?;
            }
        }
        self.drain_inbound().await?;
        summary.duration_ms = max_ts.saturating_sub(first_ts.unwrap_or(0));
        Ok(summary)
    }

    /// 写出一个 FLV tag 对应的 RTMP 消息（tag body 原样作消息体），
    /// 返回消息类型 id（MSG_AUDIO / MSG_VIDEO / MSG_DATA_AMF0）
    async fn write_flv_tag(&mut self, tag: FlvTag, sid: u32) -> anyhow::Result<u8> {
        let type_id = tag_message_type(tag.tag_type)?;
        self.write_message(&RtmpMessage {
            type_id,
            stream_id: sid,
            timestamp_ms: tag.timestamp_ms,
            payload: tag.body,
        })
        .await?;
        Ok(type_id)
    }
}

/// TCP 连接 + RTMP 握手（推/拉客户端共用）：C0/C1 → S0S1 → S2。simple
/// 形态（S1 [4..8] 全零）校验 S2 = C1 原文 echo，complex 形态服务端不
/// 回 echo 跳过校验；C2 = C1 原文。返回连接与 base url
/// （`rtmp://host:port`，tcUrl 组装用）。
pub(crate) async fn connect_and_handshake(url: &str) -> anyhow::Result<(TcpStream, String)> {
    let (host, port, base_url) = parse_rtmp_url(url)?;
    let mut stream = TcpStream::connect((host.as_str(), port)).await?;
    stream.set_nodelay(true).ok();
    let mut c1 = [0u8; HANDSHAKE_SIZE];
    // C1 = time(4B 恒 0) + zero(4B 恒 0) + random(1528B)；全零判 simple
    fill_random(&mut c1[8..]);
    stream.write_all(&[RTMP_VERSION]).await?;
    stream.write_all(&c1).await?;
    // S0 + S1
    let mut s0s1 = [0u8; 1 + HANDSHAKE_SIZE];
    stream.read_exact(&mut s0s1).await?;
    anyhow::ensure!(
        s0s1[0] == RTMP_VERSION,
        "rtmp client: server handshake version {} unsupported",
        s0s1[0]
    );
    // S2
    let mut s2 = [0u8; HANDSHAKE_SIZE];
    stream.read_exact(&mut s2).await?;
    if !c1_is_complex(&s0s1[1..]) {
        anyhow::ensure!(
            s2 == c1,
            "rtmp client: S2 must echo C1 for simple handshake"
        );
    }
    // C2 = C1 原文
    stream.write_all(&c1).await?;
    Ok((stream, base_url))
}

/// URL 解析：`rtmp://host[:port][/...]` → (host, port, base)。
/// 仅支持明文 rtmp scheme（rtmps 走 TLS，本实现不支持）；路径段忽略
/// （app 由 connect_app 显式给出）。
pub(crate) fn parse_rtmp_url(url: &str) -> anyhow::Result<(String, u16, String)> {
    let Some((scheme, rest)) = url.split_once("://") else {
        anyhow::bail!("rtmp client: url missing scheme: {url}");
    };
    anyhow::ensure!(
        scheme.eq_ignore_ascii_case("rtmp"),
        "rtmp client: unsupported scheme {scheme:?} (only plaintext rtmp)"
    );
    let authority = rest.split(['/']).next().unwrap_or(rest);
    anyhow::ensure!(
        !authority.is_empty(),
        "rtmp client: url missing host: {url}"
    );
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p
                .parse::<u16>()
                .map_err(|_| anyhow::anyhow!("rtmp client: invalid port in url: {url}"))?;
            (h.to_string(), port)
        }
        None => (authority.to_string(), DEFAULT_RTMP_PORT),
    };
    anyhow::ensure!(
        !host.is_empty(),
        "rtmp client: url missing host: {url}"
    );
    let base = format!("rtmp://{authority}");
    Ok((host, port, base))
}

/// S1 是否 complex 握手形态（[4..8] 非全零；与 handshake.rs 服务端同口径，
/// 该判别原语未公开导出，客户端侧本地复刻）
pub(crate) fn c1_is_complex(s1: &[u8]) -> bool {
    s1.len() >= 8 && s1[4..8] != [0, 0, 0, 0]
}

/// 填充伪随机字节：xorshift64*（种子 = unix 纳秒 ^ 栈地址），与
/// handshake.rs 服务端同款做法（握手随机数无密码学要求，避免引 rand）
pub(crate) fn fill_random(buf: &mut [u8]) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x2545_F491_4F6C_DD1D, |d| d.as_nanos() as u64);
    let mut x = nanos ^ buf.as_ptr() as u64 | 1;
    for chunk in buf.chunks_mut(8) {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = (v >> (i * 8)) as u8;
        }
    }
}

/// FLV tag 类型 → RTMP 消息类型 id（音/视频消息体 = tag body 同构直通；
/// 脚本 tag 走 AMF0 数据消息；其余类型不支持报错）
fn tag_message_type(tag_type: u8) -> anyhow::Result<u8> {
    match tag_type {
        TAG_TYPE_AUDIO => Ok(MSG_AUDIO),
        TAG_TYPE_VIDEO => Ok(MSG_VIDEO),
        TAG_TYPE_SCRIPT => Ok(MSG_DATA_AMF0),
        other => Err(anyhow::anyhow!(
            "rtmp client: unsupported FLV tag type {other}"
        )),
    }
}

/// 实时模式节流等待：tag 时间戳领先墙钟时 sleep 补齐（基线 = 首个
/// 媒体 tag 的时间戳，取自/写入 `first_ts`）
async fn pace_wait(first_ts: &mut Option<u32>, tag_ts: u32, started: Instant) {
    let base = *first_ts.get_or_insert(tag_ts);
    let target = Duration::from_millis(u64::from(tag_ts.saturating_sub(base)));
    let elapsed = started.elapsed();
    if target > elapsed {
        tokio::time::sleep(target - elapsed).await;
    }
}

/// 按消息类型累计推流汇总（音/视频/脚本三类；其余不出现）
fn count_tag(summary: &mut PushSummary, type_id: u8) {
    match type_id {
        MSG_AUDIO => summary.audio_tags += 1,
        MSG_VIDEO => summary.video_tags += 1,
        _ => summary.script_tags += 1,
    }
}

/// 从命令参数对象中取 onStatus/_result 的 code 与 description
/// （首个带 code 键的对象生效）
pub(crate) fn status_code_and_description(cmd: &AmfCommand) -> (Option<String>, Option<String>) {
    for value in &cmd.values {
        if let Some(props) = value.clone().get_object_properties() {
            let code = props
                .get("code")
                .and_then(|v| v.clone().get_string());
            if code.is_some() {
                let desc = props
                    .get("description")
                    .and_then(|v| v.clone().get_string());
                return (code, desc);
            }
        }
    }
    (None, None)
}
