#![cfg(feature = "rtmp")]
//! RTMP 拉流客户端集成测试：`RtmpServer` + `RtmpPushClient` 推流，
//! `RtmpPullClient` play 回收断言 demux（轨道注册 / Annex B / keyframe /
//! 毫秒时间戳 / AAC 裸帧）；push finish 后 pull 观察流结束（recv →
//! None）；play 不存在的流走 `NetStream.Play.Rejected` 报错路径；
//! `RtmpPuller` 桥接进程总线（add_track 跟随 + 帧注入，源/桥两条独立
//! path 互不干扰）。
//!
//! 端口一律 127.0.0.1:249xx（1024-32767 空隙段，CI 端口守卫要求）。
//! 总线为进程单例：并行用例按唯一 path（"live/rpN*" / "bridge/rpN*"
//! 前缀）隔离。

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::client::rtmp::RtmpPushClient;
use potato::client::rtmp_play::{PullState, RtmpPullClient, RtmpPuller};
use potato::media::flv::{flv_header, FlvTag};
use potato::media::rtmp::RtmpServer;
use potato::media::{
    annex_b_to_length_prefixed, build_avcc, Codec, MediaPacket, MediaProtocol, MediaRequest,
};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24900);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS/PPS（同 test_rtmp_client 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// AAC AudioSpecificConfig（44.1kHz stereo 常见形态）
const ASC: &[u8] = &[0x12, 0x10];

/// AVC 序列头 tag body：0x17 + AVCPacketType 0 + SI24 0 + avcC（flv.rs 口径）
fn avc_seq_body() -> Vec<u8> {
    let mut body = vec![0x17, 0x00, 0, 0, 0];
    body.extend_from_slice(&build_avcc(SPS, PPS));
    body
}

/// 两 NAL Annex B 载荷（tag 字节区分帧序）
fn annexb_two_nals(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    v
}

/// AVC 帧数据 tag body：FrameType|CodecID + AVCPacketType 1 + SI24 0 +
/// 长度前缀 NAL 流
fn avc_frame_body(key: bool, tag: u8) -> Vec<u8> {
    let mut body = vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0];
    body.extend_from_slice(&annex_b_to_length_prefixed(&annexb_two_nals(tag)));
    body
}

/// AAC 序列头 tag body：0xAF + AACPacketType 0 + ASC
fn aac_seq_body() -> Vec<u8> {
    let mut body = vec![0xAF, 0x00];
    body.extend_from_slice(ASC);
    body
}

/// AAC 帧数据 tag body：0xAF + AACPacketType 1 + 裸帧
fn aac_frame_body(tag: u8) -> Vec<u8> {
    vec![0xAF, 0x01, tag, tag, tag]
}

/// 组装伪 FLV 文件字节：文件头 + 逐 tag（11B tag 头 + body + 4B 前序长度）
fn flv_bytes(tags: &[FlvTag]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&flv_header(true, true));
    for t in tags {
        let len = t.serialized_len();
        t.serialize_into(&mut out);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out
}

/// 标准 FLV 推流源：视频序列头 + 3 视频帧（K P P）+ 音频序列头 + 2 音频帧
fn standard_tags() -> Vec<FlvTag> {
    vec![
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_seq_body() },
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_frame_body(true, 10) },
        FlvTag { tag_type: 9, timestamp_ms: 33, body: avc_frame_body(false, 11) },
        FlvTag { tag_type: 9, timestamp_ms: 66, body: avc_frame_body(false, 12) },
        FlvTag { tag_type: 8, timestamp_ms: 0, body: aac_seq_body() },
        FlvTag { tag_type: 8, timestamp_ms: 0, body: aac_frame_body(1) },
        FlvTag { tag_type: 8, timestamp_ms: 20, body: aac_frame_body(2) },
    ]
}

/// 起服务器（spawn RtmpServer::serve，内部自动桥进程总线；bind 失败由
/// 连接重试暴露）；返回 rtmp:// 形态 URL
async fn start_server() -> String {
    let addr = format!("rtmp://127.0.0.1:{}", get_test_port());
    let listen_addr = addr.trim_start_matches("rtmp://").to_string();
    let mut server = RtmpServer::new(&listen_addr);
    tokio::spawn(async move { server.serve().await });
    addr
}

/// 带重试的推流客户端连接（等服务端 bind 完成）
async fn connect_push_with_retry(addr: &str) -> RtmpPushClient {
    let mut client = None;
    let mut last_err = None;
    for _ in 0..200 {
        match RtmpPushClient::connect(addr).await {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(e) => last_err = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    match client {
        Some(c) => c,
        None => panic!("connect to rtmp server failed: {:?}", last_err),
    }
}

/// 带重试的拉流客户端连接（等服务端 bind 完成）
async fn connect_pull_with_retry(addr: &str) -> RtmpPullClient {
    let mut client = None;
    let mut last_err = None;
    for _ in 0..200 {
        match RtmpPullClient::connect(addr).await {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(e) => last_err = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    match client {
        Some(c) => c,
        None => panic!("pull connect to rtmp server failed: {:?}", last_err),
    }
}

/// 带超时的单帧回收（超时 panic 快速失败）
async fn recv_with_timeout(pull: &mut RtmpPullClient) -> Option<MediaPacket> {
    tokio::time::timeout(Duration::from_secs(5), pull.recv())
        .await
        .expect("recv timeout")
        .expect("recv protocol error")
}

// ============================================================
// 1. 拉流全链路：play → 逐包回收（Annex B / keyframe / 时间戳）→
//    push finish → pull 观察流结束
// ============================================================
#[tokio::test]
async fn pull_end_to_end_receives_media() {
    let url = start_server().await;
    let mut push = connect_push_with_retry(&url).await;
    push.connect_app("live").await.expect("connect_app");
    push.publish("rp1").await.expect("publish");
    let summary = push
        .send_media(Cursor::new(flv_bytes(&standard_tags())))
        .await
        .expect("send_media");
    assert_eq!(summary.video_tags, 4, "视频序列头 + 3 帧");
    assert_eq!(summary.audio_tags, 3, "音频序列头 + 2 帧");

    let mut pull = connect_pull_with_retry(&url).await;
    pull.connect_app("live").await.expect("pull connect_app");
    assert_eq!(pull.app(), Some("live"));
    pull.play("rp1").await.expect("play");
    assert_eq!(pull.play_path(), Some("rp1"));

    // 首包 = 视频关键帧（视频序列头已在内部注册轨；音频序列头随流后到）
    let first = recv_with_timeout(&mut pull).await.expect("first packet");
    assert!(first.keyframe, "首视频包应为关键帧");
    assert_eq!(&first.payload[..4], &[0, 0, 0, 1], "Annex B 起始码");
    assert_eq!(first.timestamp_ms, 0);
    let tracks = pull.tracks();
    assert_eq!(tracks.len(), 1, "首包时应只有视频轨: {tracks:?}");
    let video_id = tracks[0].track_id;
    assert_eq!(tracks[0].codec, Codec::H264);
    assert_eq!(tracks[0].config, build_avcc(SPS, PPS));

    // 剩余 4 包：视频 P P + 音频 ×2（tag 到达序；时间戳透传毫秒；音频轨
    // id 顺序分配在视频轨之后）
    let rest = [
        (video_id, 33u64, true),
        (video_id, 66, true),
        (video_id + 1, 0, false),
        (video_id + 1, 20, false),
    ];
    for (track_id, ts, is_video) in rest {
        let p = recv_with_timeout(&mut pull).await.expect("packet");
        assert_eq!(p.track_id, track_id, "轨道归属");
        assert_eq!(p.timestamp_ms, ts, "时间戳透传");
        assert_eq!(p.keyframe, is_video && ts == 0, "keyframe 仅首视频帧");
    }

    // 全部序列头走完后轨道表齐：H264（avcC）+ AAC（ASC）
    let tracks = pull.tracks();
    assert_eq!(tracks.len(), 2, "video + audio 两轨: {tracks:?}");
    let audio = tracks.iter().find(|t| t.codec == Codec::Aac).expect("aac track");
    assert_eq!(audio.config, ASC.to_vec());

    // push 收尾（FCUnpublish/deleteStream + FIN）→ 服务端 StreamEof →
    // pull 观察流正常结束（recv → None）
    push.finish().await.expect("finish");
    let ended = tokio::time::timeout(Duration::from_secs(5), pull.recv())
        .await
        .expect("wait stream end")
        .expect("no protocol error at end")
        .is_none();
    assert!(ended, "push finish 后 pull 必须观察到流结束");
}

// ============================================================
// 2. play 不存在的流：NetStream.Play.Rejected 报错上抛
// ============================================================
#[tokio::test]
async fn play_missing_stream_rejected() {
    let url = start_server().await;
    let mut push = connect_push_with_retry(&url).await;
    push.connect_app("live").await.expect("connect_app");
    push.publish("rp2").await.expect("publish");
    push.send_media(Cursor::new(flv_bytes(&standard_tags())))
        .await
        .expect("send_media");

    let mut pull = connect_pull_with_retry(&url).await;
    pull.connect_app("live").await.expect("pull connect_app");
    let err = pull.play("rp2-missing").await.expect_err("play missing stream must fail");
    assert!(
        err.to_string().contains("Rejected"),
        "错误应携带 NetStream.Play.Rejected: {err}"
    );
}

// ============================================================
// 3. RtmpPuller 桥接：RTMP 源 → 进程总线（add_track 跟随 + 帧注入；
// 源 path "live/rp3src" 与桥 path "bridge/rp3src" 互不干扰）
// ============================================================
#[tokio::test]
async fn puller_bridges_to_hub() {
    let url = start_server().await;
    let mut push = connect_push_with_retry(&url).await;
    push.connect_app("live").await.expect("connect_app");
    push.publish("rp3src").await.expect("publish");
    push.send_media(Cursor::new(flv_bytes(&standard_tags())))
        .await
        .expect("send_media");

    // 桥接进进程总线的 bridge/rp3src（puller URL 需完整 app/stream 两段；
    // 桥 path 与源 path 不同，同总线互不干扰）
    let puller = RtmpPuller::start(&format!("{url}/live/rp3src"), "bridge/rp3src", HashMap::new())
        .await
        .expect("start puller");
    assert_eq!(puller.state(), PullState::Connecting);
    assert!(
        puller.wait_playing(Duration::from_secs(5)).await,
        "puller 应进入 playing"
    );
    assert_eq!(puller.state(), PullState::Playing);

    // 总线侧订阅断言：视频轨先就绪（音频序列头随流后到）
    let mut sub =
        potato::media::subscribe(&MediaRequest::play("bridge/rp3src", MediaProtocol::Rtmp))
            .await
            .expect("bus subscribe");
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    let tracks = sub.tracks();
    assert!(!tracks.is_empty(), "桥接后应有轨道");
    let video = tracks.iter().find(|t| t.codec == Codec::H264).expect("h264 track");
    assert_eq!(video.config, build_avcc(SPS, PPS));

    // 5 个 MediaPacket（视频 3 帧 + 音频 2 帧；时间戳透传毫秒）
    for (ts, key) in [(0u64, true), (33, false), (66, false)] {
        let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("video packet")
            .expect("packet");
        assert_eq!(p.track_id, video.track_id);
        assert_eq!(p.timestamp_ms, ts);
        assert_eq!(p.keyframe, key);
    }
    // 音频序列头走完后音频轨就绪
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 2, "video + audio 两轨: {tracks:?}");
    let audio = tracks.iter().find(|t| t.codec == Codec::Aac).expect("aac track");
    assert_eq!(audio.config, ASC.to_vec());
    for ts in [0u64, 20] {
        let p = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("audio packet")
            .expect("packet");
        assert_eq!(p.track_id, audio.track_id);
        assert_eq!(p.timestamp_ms, ts);
        assert!(!p.keyframe);
    }

    // push 收尾 → 源流结束 → puller 任务退出 → 桥侧流 ended
    push.finish().await.expect("finish");
    let ended = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("wait stream end")
        .is_none();
    assert!(ended, "源 finish 后桥侧必须观察到流结束");
    puller.stop();
}
