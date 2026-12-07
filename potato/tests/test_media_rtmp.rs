#![cfg(feature = "std")]
#![cfg(feature = "rtmp")]
//! RTMP 端到端集成测试：真实 TcpStream 上跑「手写最小 RTMP 客户端 ↔
//! serve 独立 TCP 服务器」全链路——推流（Enhanced/经典 AVC + AAC 入
//! hub）、拉流（序列头先行 + 帧序一致 + onStatus 形态）、play 鉴权拒绝、
//! 64KB 大消息跨 chunk、SetChunkSize 双向协商、max_connections 上限。
//!
//! 客户端基于本库 ChunkEncoder/ChunkDecoder/amf0 构造（协议核公开 API），
//! 服务端经类型化三件套 `media::rtmp::RtmpServer` 挂载（本测试直接打
//! TCP 端口）。
//!
//! 端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口守卫要求）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use potato::media::rtmp::{
    Amf0Value, AmfCommand, ChunkDecoder, ChunkEncoder, RtmpConfig, RtmpMessage, RtmpServer,
    MSG_AUDIO, MSG_COMMAND_AMF0, MSG_DATA_AMF0, MSG_SET_CHUNK_SIZE, MSG_USER_CONTROL, MSG_VIDEO,
    decode_command_message, decode_data, encode_command,
};
use potato::media::{
    annex_b_to_length_prefixed, build_avcc, length_prefixed_to_annex_b, AuthReject,
    MediaHub, MediaProtocol, MediaRequest, sign_url, verify_url,
};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24600);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS/PPS（同 test_media_flv 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// AAC AudioSpecificConfig（44.1kHz stereo 常见形态）
const ASC: &[u8] = &[0x12, 0x10];

/// AVC 序列头消息体：0x17 + AVCPacketType 0 + SI24 0 + avcC（flv.rs 口径）
fn avc_seq_body() -> Vec<u8> {
    let mut body = vec![0x17, 0x00, 0, 0, 0];
    body.extend_from_slice(&build_avcc(SPS, PPS));
    body
}

/// 两 NAL Annex B 载荷（tag 字节区分帧序；同 test_media_flv 的 vpkt 形态）
fn annexb_two_nals(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    v
}

/// AVC 帧数据消息体：FrameType|CodecID + AVCPacketType 1 + SI24 0 +
/// 长度前缀 NAL 流
fn avc_frame_body(key: bool, tag: u8) -> Vec<u8> {
    let mut body = vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
    body.extend_from_slice(&annex_b_to_length_prefixed(&annexb_two_nals(tag)));
    body
}

/// AAC 序列头消息体：0xAF + AACPacketType 0 + ASC
fn aac_seq_body() -> Vec<u8> {
    let mut body = vec![0xAF, 0x00];
    body.extend_from_slice(ASC);
    body
}

/// AAC 帧数据消息体：0xAF + AACPacketType 1 + 裸帧
fn aac_frame_body(tag: u8) -> Vec<u8> {
    vec![0xAF, 0x01, tag, tag, tag]
}

/// 手写最小 RTMP 客户端（simple 握手 + 本库 chunk/amf0 协议核）
struct TestClient {
    stream: TcpStream,
    enc: ChunkEncoder,
    dec: ChunkDecoder,
}

impl TestClient {
    /// 连接 + simple 握手（重试等服务端 bind 完成）
    /// 单次重试套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
    /// SYN 会被静默丢弃直到 OS 级超时，不设上限会把重试拖到 ~130s
    async fn connect(addr: &str) -> Self {
        let mut stream = None;
        for _ in 0..200 {
            let attempt = TcpStream::connect(addr);
            if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_millis(200), attempt).await {
                stream = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut stream = stream.expect("connect to rtmp server");
        stream.set_nodelay(true).ok();
        // C0 + C1（确定性伪随机段）
        let mut c1 = vec![0u8; 1536];
        for (i, b) in c1.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        stream.write_all(&[3u8]).await.expect("write c0");
        stream.write_all(&c1).await.expect("write c1");
        // S0 + S1 + S2（3073 字节）
        let mut s0s1s2 = vec![0u8; 3073];
        timeout_read(&mut stream, &mut s0s1s2, true).await;
        assert_eq!(s0s1s2[0], 3, "S0 版本字节");
        assert_eq!(&s0s1s2[1537..], &c1[..], "S2 = C1 原文 echo");
        // C2 = C1 echo
        stream.write_all(&c1).await.expect("write c2");
        let mut client = Self {
            stream,
            enc: ChunkEncoder::new(128),
            dec: ChunkDecoder::new(4096, 16 * 1024 * 1024),
        };
        // 宣告出向 chunk size 4096（对齐服务端默认上限）后切换
        client
            .send_message(&RtmpMessage::set_chunk_size(4096))
            .await;
        client.enc.set_chunk_size(4096);
        client
    }

    /// 编码并写出一条消息
    async fn send_message(&mut self, msg: &RtmpMessage) {
        let mut out = Vec::new();
        self.enc.encode(msg, &mut out);
        self.stream.write_all(&out).await.expect("write message");
    }

    /// 编码并写出一条 AMF0 命令
    async fn send_command(&mut self, name: &str, tid: f64, args: &[Amf0Value], sid: u32) {
        let payload = encode_command(name, tid, args);
        self.send_message(&RtmpMessage {
            type_id: MSG_COMMAND_AMF0,
            stream_id: sid,
            timestamp_ms: 0,
            payload,
        })
        .await;
    }

    /// 读网络字节直到谓词成立（返回期间解码出的全部消息），带总超时
    async fn read_until(
        &mut self,
        mut predicate: impl FnMut(&[RtmpMessage]) -> bool,
        what: &'static str,
    ) -> Vec<RtmpMessage> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got: Vec<RtmpMessage> = Vec::new();
        loop {
            if predicate(&got) {
                return got;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timeout waiting for {what}"
            );
            let mut tmp = [0u8; 8192];
            let n = tokio::time::timeout(left, self.stream.read(&mut tmp))
                .await
                .expect("read timeout")
                .expect("socket read error");
            assert!(n > 0, "connection closed while waiting for {what}");
            got.extend(self.dec.feed(&tmp[..n]).expect("client decode"));
        }
    }

    /// 读到指定命令名出现为止（返回该命令；期间消息缓存供后续断言）
    async fn wait_command(&mut self, name: &str) -> (AmfCommand, Vec<RtmpMessage>) {
        let mut seen: Vec<RtmpMessage> = Vec::new();
        let mut found = None;
        let msgs = self
            .read_until(
                |all| {
                    for m in &all[seen.len().min(all.len())..] {
                        seen.push(m.clone());
                        let is_command = m.type_id == MSG_COMMAND_AMF0 || m.type_id == 17;
                        if !is_command {
                            continue;
                        }
                        if let Ok(cmd) = decode_command_message(m.type_id, &m.payload) {
                            if cmd.name == name {
                                found = Some(cmd);
                                return true;
                            }
                        }
                    }
                    false
                },
                "command",
            )
            .await;
        (found.expect("command found"), msgs)
    }

    /// 读到对端关闭（EOF）；返回是否在超时内收到 EOF
    async fn read_eof(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let mut tmp = [0u8; 4096];
            match tokio::time::timeout(left, self.stream.read(&mut tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(n)) => {
                    let _ = self.dec.feed(&tmp[..n]);
                }
                Err(_) => return false,
            }
        }
    }
}

/// 带超时整读（测试握手用；exact = 是否要求读满）
async fn timeout_read(stream: &mut TcpStream, buf: &mut [u8], exact: bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut done = 0usize;
    while done < buf.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "handshake read timeout");
        let n = tokio::time::timeout(left, stream.read(&mut buf[done..]))
            .await
            .expect("handshake read timeout")
            .expect("handshake read error");
        assert!(n > 0, "handshake closed early");
        done += n;
    }
    let _ = exact;
}

/// 起服务器（spawn RtmpServer::serve；bind 失败由连接重试暴露）
async fn start_server(hub: MediaHub) -> String {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtmpServer::new(&addr);
    tokio::spawn(async move { server.serve(hub).await });
    addr
}

/// 从对象属性里取字符串
fn obj_str(cmd: &AmfCommand, idx: usize, key: &str) -> Option<String> {
    cmd.values
        .get(idx)
        .and_then(|v| v.clone().get_object_properties())
        .and_then(|props| props.get(key).and_then(|v| v.clone().get_string()))
}

// ============================================================
// 1. 推流全链路：connect → createStream → publish → AVC/AAC 媒体入 hub
// ============================================================
#[tokio::test]
async fn publish_end_to_end_feeds_hub() {
    let hub = MediaHub::new();
    let addr = start_server(hub.clone()).await;
    let mut c = TestClient::connect(&addr).await;

    // connect → _result（含 NetConnection.Connect.Success）+ 协议前置消息
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (cmd, msgs) = c.wait_command("_result").await;
    assert_eq!(cmd.transaction_id, 1.0);
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetConnection.Connect.Success")
    );
    assert_eq!(obj_str(&cmd, 1, "level").as_deref(), Some("status"));
    // 握手后宣告：SetChunkSize(4096) + WindowAckSize(2500000) 先于 _result
    assert!(
        msgs.iter()
            .any(|m| m.type_id == MSG_SET_CHUNK_SIZE && m.payload == 4096u32.to_be_bytes()),
        "服务端须宣告出向 chunk size"
    );
    assert!(
        msgs.iter()
            .any(|m| m.type_id == 5 && m.payload == 2_500_000u32.to_be_bytes()),
        "服务端须宣告窗口大小"
    );
    // createStream → _result（stream id 从 1 起）
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    assert_eq!(cmd.transaction_id, 2.0);
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    assert_eq!(sid, 1);
    // publish → onStatus NetStream.Publish.Start
    c.send_command(
        "publish",
        3.0,
        &[
            Amf0Value::Null,
            Amf0Value::Utf8String("mystream".to_string()),
        ],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Start")
    );

    // hub 侧订阅（发布者已就位）
    let mut sub = hub
        .subscribe(&MediaRequest::play("live/mystream", MediaProtocol::Rtmp))
        .await
        .expect("hub subscribe");
    // AVC 序列头 + 两 GOP（K P P K P P）+ AAC 序列头 + 两帧
    c.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: avc_seq_body(),
    })
    .await;
    let video_frames = [(0u32, true, 10u8), (33, false, 11), (66, false, 12), (100, true, 13), (133, false, 14), (166, false, 15)];
    for (ts, key, tag) in video_frames {
        c.send_message(&RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: sid,
            timestamp_ms: ts,
            payload: avc_frame_body(key, tag),
        })
        .await;
    }
    c.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: aac_seq_body(),
    })
    .await;
    c.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: aac_frame_body(1),
    })
    .await;
    c.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 20,
        payload: aac_frame_body(2),
    })
    .await;

    // tracks 元信息：H264（avcC）+ AAC（ASC）
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 2, "video + audio 两轨");
    let video = tracks.iter().find(|t| t.codec == potato::media::Codec::H264).expect("h264 track");
    assert_eq!(video.config, build_avcc(SPS, PPS));
    let audio = tracks.iter().find(|t| t.codec == potato::media::Codec::Aac).expect("aac track");
    assert_eq!(audio.config, ASC.to_vec());

    // 8 个 MediaPacket：Annex B 载荷、keyframe 正确、顺序与时间戳一致
    for (ts, key, tag) in video_frames {
        let p = sub.recv().await.expect("video packet");
        assert_eq!(p.timestamp_ms, u64::from(ts));
        assert_eq!(p.keyframe, key);
        let expected = length_prefixed_to_annex_b(&annex_b_to_length_prefixed(&annexb_two_nals(tag)));
        assert_eq!(p.payload, expected, "Annex B 形态（起始码归一 4 字节）");
        assert_eq!(p.track_id, video.track_id);
    }
    for ts in [0u32, 20] {
        let p = sub.recv().await.expect("audio packet");
        assert_eq!(p.timestamp_ms, u64::from(ts));
        assert!(!p.keyframe, "音频包 keyframe 恒 false");
        assert_eq!(p.track_id, audio.track_id);
    }
}

// ============================================================
// 2. 拉流全链路：第二连接 play → 序列头先行、帧序一致、onStatus 形态
// ============================================================
#[tokio::test]
async fn play_end_to_end_streams_media() {
    let hub = MediaHub::new();
    let addr = start_server(hub.clone()).await;
    // 发布侧全流程（复用测试 1 的推进逻辑，推满 8 条媒体）
    let mut pub_conn = TestClient::connect(&addr).await;
    publish_and_push(&mut pub_conn, "mystream").await;

    // 第二连接 play
    let mut viewer = TestClient::connect(&addr).await;
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    viewer.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = viewer.wait_command("_result").await;
    viewer.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = viewer.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    viewer.send_command(
        "play",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("mystream".to_string())],
        sid,
    )
    .await;

    // 收齐：StreamBegin + 2 条 onStatus + |RtmpSampleAccess + 10 条媒体
    let msgs = viewer
        .read_until(
            |all| {
                let statuses = all
                    .iter()
                    .filter(|m| m.type_id == MSG_COMMAND_AMF0)
                    .filter_map(|m| decode_command_message(m.type_id, &m.payload).ok())
                    .filter(|c| c.name == "onStatus")
                    .count();
                let media = all.iter().filter(|m| m.type_id == MSG_VIDEO || m.type_id == MSG_AUDIO).count();
                statuses >= 2 && media >= 10
            },
            "play statuses + media",
        )
        .await;

    // onStatus 形态：Reset → Start
    let statuses: Vec<_> = msgs
        .iter()
        .filter(|m| m.type_id == MSG_COMMAND_AMF0)
        .filter_map(|m| decode_command_message(m.type_id, &m.payload).ok())
        .filter(|c| c.name == "onStatus")
        .collect();
    assert_eq!(
        obj_str(&statuses[0], 1, "code").as_deref(),
        Some("NetStream.Play.Reset")
    );
    assert_eq!(
        obj_str(&statuses[1], 1, "code").as_deref(),
        Some("NetStream.Play.Start")
    );
    // |RtmpSampleAccess 数据消息
    let access = msgs
        .iter()
        .find(|m| m.type_id == MSG_DATA_AMF0)
        .expect("|RtmpSampleAccess data message");
    let values = decode_data(&access.payload).expect("decode sample access");
    assert_eq!(
        values[0].clone().get_string(),
        Some("|RtmpSampleAccess".to_string())
    );
    // StreamBegin user control
    assert!(
        msgs.iter()
            .any(|m| m.type_id == MSG_USER_CONTROL && m.payload == [0, 0, 0, 0, 0, sid as u8]),
        "StreamBegin({sid})"
    );

    // 媒体消息序列：视频序列头先行、帧序/时间戳与推流侧一致、AAC 同理
    let media: Vec<_> = msgs
        .iter()
        .filter(|m| m.type_id == MSG_VIDEO || m.type_id == MSG_AUDIO)
        .collect();
    assert_eq!(media.len(), 10);
    // [vseq, v0, v33, v66, v100, v133, v166, aseq, a0, a20]
    assert_eq!(media[0].payload[..2], [0x17, 0x00], "视频序列头先行");
    assert_eq!(&media[0].payload[5..], &build_avcc(SPS, PPS)[..]);
    for (i, (ts, key, tag)) in [(0u32, true, 10u8), (33, false, 11), (66, false, 12), (100, true, 13), (133, false, 14), (166, false, 15)]
        .iter()
        .enumerate()
    {
        let m = media[1 + i];
        assert_eq!(m.timestamp_ms, *ts, "帧序与时间戳一致");
        assert_eq!(m.payload[0], if *key { 0x17 } else { 0x27 });
        let expected = annex_b_to_length_prefixed(&annexb_two_nals(*tag));
        assert_eq!(&m.payload[5..], &expected[..], "帧载荷 = 长度前缀形态");
    }
    assert_eq!(media[7].payload[..2], [0xAF, 0x00], "音频序列头先行");
    assert_eq!(&media[7].payload[2..], ASC);
    assert_eq!(media[8].timestamp_ms, 0);
    assert_eq!(media[8].payload, aac_frame_body(1));
    assert_eq!(media[9].timestamp_ms, 20);
    assert_eq!(media[9].payload, aac_frame_body(2));
}

/// 发布侧推进：connect → createStream → publish → 推 8 条媒体
/// （测试 2 专用；测试 1 内联展开以便逐条断言）
async fn publish_and_push(client: &mut TestClient, stream: &str) {
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    client.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = client.wait_command("_result").await;
    client.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = client.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    client.send_command(
        "publish",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String(stream.to_string())],
        sid,
    )
    .await;
    let (cmd, _) = client.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Start")
    );
    client.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: avc_seq_body(),
    })
    .await;
    for (ts, key, tag) in [(0u32, true, 10u8), (33, false, 11), (66, false, 12), (100, true, 13), (133, false, 14), (166, false, 15)] {
        client.send_message(&RtmpMessage {
            type_id: MSG_VIDEO,
            stream_id: sid,
            timestamp_ms: ts,
            payload: avc_frame_body(key, tag),
        })
        .await;
    }
    client.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: aac_seq_body(),
    })
    .await;
    client.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: aac_frame_body(1),
    })
    .await;
    client.send_message(&RtmpMessage {
        type_id: MSG_AUDIO,
        stream_id: sid,
        timestamp_ms: 20,
        payload: aac_frame_body(2),
    })
    .await;
}

// ============================================================
// 3. play 鉴权拒绝：流名 query 非法 → onStatus Rejected 后断开
// ============================================================
#[tokio::test]
async fn play_auth_rejected_closes_connection() {
    // play_auth 钩子按 url_params 校验 URL 签名（非法即拒）
    let hub = MediaHub::new().play_auth(|req| async move {
        if verify_url(&req.url_params, "s3cret", &req.path, None).is_ok() {
            Ok(())
        } else {
            Err(AuthReject::forbidden("bad auth"))
        }
    });
    let addr = start_server(hub).await;
    let mut c = TestClient::connect(&addr).await;
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = c.wait_command("_result").await;
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    // play 带 query（服务端解析进 url_params；签名非法 → 拒绝 + close）
    c.send_command(
        "play",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("s1?auth=garbage".to_string())],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    let code = obj_str(&cmd, 1, "code").expect("status code");
    assert!(
        code.contains("Reject") || code.contains("BadName"),
        "拒绝码形态，got {code}"
    );
    assert_eq!(obj_str(&cmd, 1, "level").as_deref(), Some("error"));
    // 拒绝后服务端断开连接
    assert!(c.read_eof().await, "rejected play must close connection");
}

// ============================================================
// 4. 大消息：64KB 视频帧跨 chunk 传输（客户端 SetChunkSize 对齐）
// ============================================================
#[tokio::test]
async fn big_frame_crosses_chunks() {
    let hub = MediaHub::new();
    let addr = start_server(hub.clone()).await;
    let mut c = TestClient::connect(&addr).await;
    // connect（客户端已宣告 chunk 4096 并切换出向切片）
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = c.wait_command("_result").await;
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    c.send_command(
        "publish",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("big".to_string())],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Start")
    );
    let mut sub = hub
        .subscribe(&MediaRequest::play("live/big", MediaProtocol::Rtmp))
        .await
        .expect("hub subscribe");

    // 先发 AVC 序列头注册轨道（服务端语义：帧先于序列头即拒绝断连）
    c.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: avc_seq_body(),
    })
    .await;

    // 64KB 单 NAL 帧：消息体 ≈ 65546 字节 → 4096 切片 17 个 chunk
    let nal = {
        let mut v = vec![0x65u8];
        v.extend_from_slice(&vec![0xAB_u8; 65535]);
        v
    };
    let mut prefixed = (nal.len() as u32).to_be_bytes().to_vec();
    prefixed.extend_from_slice(&nal);
    let mut body = vec![0x17, 0x01, 0, 0, 0];
    body.extend_from_slice(&prefixed);
    c.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 7,
        payload: body,
    })
    .await;

    let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("recv big frame")
        .expect("big frame packet");
    assert_eq!(p.timestamp_ms, 7);
    assert!(p.keyframe);
    let mut expected = vec![0, 0, 0, 1];
    expected.extend_from_slice(&nal);
    assert_eq!(p.payload, expected, "64KB 帧跨 chunk 重组逐字节一致");
    assert_eq!(p.payload.len(), 4 + 65536);
}

// ============================================================
// 5. SetChunkSize 双向：客户端发 512 → 服务端镜像回告 + 出向按 512 切片
// ============================================================
#[tokio::test]
async fn set_chunk_size_bidirectional() {
    let hub = MediaHub::new();
    let addr = start_server(hub.clone()).await;
    let mut c = TestClient::connect(&addr).await;
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = c.wait_command("_result").await;
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    c.send_command(
        "publish",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("csz".to_string())],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Start")
    );

    // 客户端宣告 512：服务端须镜像回告 SetChunkSize(512)
    c.send_message(&RtmpMessage::set_chunk_size(512)).await;
    let msgs = c
        .read_until(
            |all| {
                all.iter()
                    .any(|m| m.type_id == MSG_SET_CHUNK_SIZE && m.payload == 512u32.to_be_bytes())
            },
            "server mirrored SetChunkSize(512)",
        )
        .await;
    assert!(
        msgs.iter()
            .any(|m| m.type_id == MSG_SET_CHUNK_SIZE && m.payload == 512u32.to_be_bytes()),
        "服务端镜像回告 SetChunkSize(512)"
    );
    // 客户端出向切换 512（此后客户端消息按 512 切片，服务端解码器同步切换）
    c.enc.set_chunk_size(512);

    // 先发 AVC 序列头注册轨道（服务端语义：帧先于序列头即拒绝断连），
    // 再推 3000 字节帧（客户端按 512 切片上行）
    c.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 0,
        payload: avc_seq_body(),
    })
    .await;
    let nal = vec![0x65u8; 3000];
    let mut prefixed = (nal.len() as u32).to_be_bytes().to_vec();
    prefixed.extend_from_slice(&nal);
    let mut body = vec![0x17, 0x01, 0, 0, 0];
    body.extend_from_slice(&prefixed);
    c.send_message(&RtmpMessage {
        type_id: MSG_VIDEO,
        stream_id: sid,
        timestamp_ms: 9,
        payload: body,
    })
    .await;

    // 同连接 play：回放该帧（服务端出向按镜像后的 512 切片）
    c.send_command(
        "play",
        4.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("csz".to_string())],
        sid,
    )
    .await;
    let msgs = c
        .read_until(
            |all| {
                all.iter()
                    .filter(|m| m.type_id == MSG_VIDEO)
                    .count()
                    >= 2
            },
            "echoed seq header + frame",
        )
        .await;
    // 客户端 in chunk size 已随镜像回告切换为 512
    assert_eq!(c.dec.in_chunk_size(), 512, "客户端解码器已按回告切换");
    let media: Vec<_> = msgs.iter().filter(|m| m.type_id == MSG_VIDEO).collect();
    assert_eq!(media.len(), 2, "序列头 + 回放帧");
    assert_eq!(media[0].payload[..2], [0x17, 0x00]);
    assert_eq!(media[1].timestamp_ms, 9);
    // 回放帧按 512 切片传输仍逐字节还原（大帧 > 512 → 服务端确按 512 切片）
    assert_eq!(&media[1].payload[5..], &prefixed[..]);
}

// ============================================================
// 6. max_connections=1：第二条连接立即被断
// ============================================================
#[tokio::test]
async fn max_connections_limit_drops_excess() {
    let hub = MediaHub::new();
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtmpServer::new(&addr);
    server
        .configure(|config| {
            config.read_timeout_secs = 5;
            config.max_connections = 1;
        })
        .unwrap();
    tokio::spawn(async move { server.serve(hub).await });
    // 第一条连接：完整握手可用（重试等服务端 bind 完成）
    let mut first = None;
    for _ in 0..200 {
        let attempt = TcpStream::connect(&addr);
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_millis(200), attempt).await {
            first = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut first = first.expect("first connect");
    first.set_nodelay(true).ok();
    let c1 = vec![0u8; 1536];
    first.write_all(&[3u8]).await.expect("c0");
    first.write_all(&c1).await.expect("c1");
    let mut s0s1s2 = vec![0u8; 3073];
    timeout_read(&mut first, &mut s0s1s2, true).await;
    assert_eq!(s0s1s2[0], 3);
    first.write_all(&c1).await.expect("c2");
    // 第二条连接：accept 即被断（读端 EOF / 错误）
    let mut second = TcpStream::connect(&addr).await.expect("second connect");
    second.set_nodelay(true).ok();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tmp = [0u8; 64];
    let eof = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "second connection not closed in time");
        match tokio::time::timeout(left, second.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break true,
            Ok(Ok(_)) => continue,
            Err(_) => break false,
        }
    };
    assert!(eof, "excess connection must be dropped immediately");
    // 第一条连接不受影响（写 C2 完成握手后读参数宣告仍可达）
    let mut announce = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), first.read(&mut announce))
        .await
        .expect("first conn alive")
        .expect("read announce");
    assert!(n > 0, "first connection must keep working");
}

// ============================================================
// 7. require_publish_auth：无签名 publish 拒绝断连，合法签名放行
// ============================================================
#[tokio::test]
async fn publish_auth_required_rejects_unsigned_and_accepts_signed() {
    let hub = MediaHub::new();
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = RtmpServer::new(&addr);
    server
        .configure(|config| {
            config.require_publish_auth = true;
            config.auth_secret = Some("s3cret".to_string());
        })
        .unwrap();
    tokio::spawn(async move { server.serve(hub).await });

    // 无签名 → onStatus Publish.Rejected + 断连（server 便捷校验先于 hub）
    let mut c = TestClient::connect(&addr).await;
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = c.wait_command("_result").await;
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    c.send_command(
        "publish",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String("unsigned".to_string())],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Rejected")
    );
    assert!(c.read_eof().await, "rejected publish must close connection");

    // 合法签名（sign_url 签发，path = "live/signed"）→ Publish.Start
    let mut c = TestClient::connect(&addr).await;
    let mut props = std::collections::HashMap::new();
    props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
    props.insert(
        "tcUrl".to_string(),
        Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
    );
    c.send_command("connect", 1.0, &[Amf0Value::Object(props)], 0).await;
    let (_, _) = c.wait_command("_result").await;
    c.send_command("createStream", 2.0, &[Amf0Value::Null], 0).await;
    let (cmd, _) = c.wait_command("_result").await;
    let sid = cmd.values[1].clone().get_number().expect("stream id") as u32;
    let auth = sign_url("s3cret", "live/signed", Duration::from_secs(60), None);
    c.send_command(
        "publish",
        3.0,
        &[Amf0Value::Null, Amf0Value::Utf8String(format!("signed?{auth}"))],
        sid,
    )
    .await;
    let (cmd, _) = c.wait_command("onStatus").await;
    assert_eq!(
        obj_str(&cmd, 1, "code").as_deref(),
        Some("NetStream.Publish.Start")
    );
}

// ============================================================
// 8. deprecated 薄别名 serve / serve_with_config：转发 RtmpServer::serve
// ============================================================
#[tokio::test]
#[allow(deprecated)]
async fn deprecated_free_fn_aliases_forward_to_rtmp_server() {
    use potato::media::rtmp::{serve, serve_with_config};

    // serve（默认配置）
    let hub = MediaHub::new();
    let addr = format!("127.0.0.1:{}", get_test_port());
    let listen_addr = addr.clone();
    tokio::spawn(async move { serve(&listen_addr, hub).await });
    let mut c = TestClient::connect(&addr).await;
    publish_and_push(&mut c, "alias1").await;

    // serve_with_config（自定义配置）
    let hub = MediaHub::new();
    let addr = format!("127.0.0.1:{}", get_test_port());
    let listen_addr = addr.clone();
    let config = RtmpConfig {
        read_timeout_secs: 5,
        ..RtmpConfig::default()
    };
    tokio::spawn(async move { serve_with_config(&listen_addr, hub, config).await });
    let mut c = TestClient::connect(&addr).await;
    publish_and_push(&mut c, "alias2").await;
}
