#![cfg(feature = "rtmp")]
//! RTMP 推流客户端端到端集成测试：`RtmpPushClient` 对本地 `RtmpServer`
//! 起的 RTMP 服务全链路推流——伪 FLV（文件头 + AVC/AAC 序列头 + 帧序列）
//! 经 connect → connect_app → publish → send_media 推入进程总线，总线侧
//! 订阅断言 MediaPacket（Annex B / keyframe / 时间戳）；finish 后订阅端
//! 流 ended；实时节流模式与 publish 鉴权拒绝路径。
//!
//! 端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口守卫要求）。
//! 总线为进程单例：并行用例按唯一 path（"live/rcN" 前缀）隔离。

use std::io::Cursor;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use potato::client::rtmp::RtmpPushClient;
use potato::media::flv::{flv_header, FlvTag};
use potato::media::rtmp::RtmpServer;
use potato::media::{
    annex_b_to_length_prefixed, build_avcc, length_prefixed_to_annex_b, AuthReject,
    MediaProtocol, MediaRequest, verify_url,
};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24700);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 SPS/PPS（同 test_media_rtmp 样例）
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
/// 连接重试暴露）；返回 rtmp:// 形态 URL（RtmpPushClient::connect 的
/// 入参契约）
async fn start_server() -> String {
    let addr = format!("rtmp://127.0.0.1:{}", get_test_port());
    let listen_addr = addr.trim_start_matches("rtmp://").to_string();
    let mut server = RtmpServer::new(&listen_addr);
    tokio::spawn(async move { server.serve().await });
    addr
}

/// 带重试的客户端连接（等服务端 bind 完成；失败保留最后一次错误）
async fn connect_with_retry(addr: &str) -> RtmpPushClient {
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

// ============================================================
// 1. 推流全链路：connect → connect_app → publish → send_media（&[u8]）
//    → 总线侧收到 MediaPacket → finish → 流 ended
// ============================================================
#[tokio::test]
async fn push_end_to_end_feeds_hub() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    client.publish("rc1").await.expect("publish");

    // 总线侧订阅（发布者就位、推流开始前）
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rc1", MediaProtocol::Rtmp))
        .await
        .expect("bus subscribe");

    // 全速推伪 FLV（&[u8] 直接作 AsyncRead 源）
    let flv = flv_bytes(&standard_tags());
    let summary = client.send_media(&flv[..]).await.expect("send_media");
    assert_eq!(summary.video_tags, 4, "视频序列头 + 3 帧");
    assert_eq!(summary.audio_tags, 3, "音频序列头 + 2 帧");
    assert_eq!(summary.script_tags, 0);
    assert_eq!(summary.duration_ms, 66);

    // 轨道元信息：H264（avcC）+ AAC（ASC）
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 2, "video + audio 两轨");
    let video = tracks.iter().find(|t| t.codec == potato::media::Codec::H264).expect("h264 track");
    assert_eq!(video.config, build_avcc(SPS, PPS));
    let audio = tracks.iter().find(|t| t.codec == potato::media::Codec::Aac).expect("aac track");
    assert_eq!(audio.config, ASC.to_vec());

    // 5 个 MediaPacket：Annex B 载荷、keyframe 正确、顺序与时间戳一致
    let video_frames = [(0u32, true, 10u8), (33, false, 11), (66, false, 12)];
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

    // finish（FCUnpublish + deleteStream + FIN）→ 发布者下线 → 流 ended
    client.finish().await.expect("finish");
    let ended = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("wait stream end")
        .is_none();
    assert!(ended, "finish 后订阅端必须观察到流结束");
}

// ============================================================
// 2. 实时节流模式：send_media_realtime（Cursor 源）按内嵌时间戳节流
// ============================================================
#[tokio::test]
async fn realtime_mode_paces_by_timestamps() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    client.publish("rc2").await.expect("publish");
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rc2", MediaProtocol::Rtmp))
        .await
        .expect("bus subscribe");

    // 序列头 ts 0 + 帧间隔 200ms 的三帧（K P P）：实时推总跨度 ≥ ~400ms
    let tags = vec![
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_seq_body() },
        FlvTag { tag_type: 9, timestamp_ms: 0, body: avc_frame_body(true, 20) },
        FlvTag { tag_type: 9, timestamp_ms: 200, body: avc_frame_body(false, 21) },
        FlvTag { tag_type: 9, timestamp_ms: 400, body: avc_frame_body(false, 22) },
    ];
    let flv = flv_bytes(&tags);
    let started = Instant::now();
    let summary = client
        .send_media_realtime(Cursor::new(flv))
        .await
        .expect("send_media_realtime");
    let elapsed = started.elapsed();
    assert_eq!(summary.video_tags, 4);
    assert_eq!(summary.duration_ms, 400);
    assert!(
        elapsed >= Duration::from_millis(380),
        "实时模式须按时间戳节流（400ms 跨度），实际 {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(5), "节流不得显著超时，实际 {elapsed:?}");

    // 三帧全部到达且时间戳正确
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    for (ts, key, tag) in [(0u32, true, 20u8), (200, false, 21), (400, false, 22)] {
        let p = sub.recv().await.expect("paced packet");
        assert_eq!(p.timestamp_ms, u64::from(ts));
        assert_eq!(p.keyframe, key);
        let expected = length_prefixed_to_annex_b(&annex_b_to_length_prefixed(&annexb_two_nals(tag)));
        assert_eq!(p.payload, expected);
    }
    client.finish().await.expect("finish");
}

// ============================================================
// 3. publish 鉴权拒绝：流级 publish_auth 拒 → publish() 报错上抛
// （编程式建流标注钩子后释放句柄：entry 留在断连窗口，RTMP 重推同
// path 时沿用流级钩子裁决；建流请求自带合法签名过自家钩子）
// ============================================================
#[tokio::test]
async fn publish_auth_rejected_surfaces_error() {
    // 总线侧建流 + 标 publish_auth 钩子（按 url_params 校验 URL 签名，
    // 非法即拒）；continue_push_ms 保断连窗口内钩子随 entry 存续。
    // 注意钩子对建流请求本身同样生效 → url_params 预置合法签名放行。
    let mut req = potato::media::MediaRequest::publish("live/rc3", MediaProtocol::Rtmp);
    let auth = potato::media::sign_url("s3cret", "live/rc3", Duration::from_secs(60), None);
    req.url_params = potato::media::MediaRequest::parse_query(&auth);
    req.continue_push_ms = Some(60_000);
    req.publish_auth = Some(potato::media::auth_hook(
        |req: potato::media::MediaRequest| {
            let ok = verify_url(&req.url_params, "s3cret", &req.path, None).is_ok();
            async move {
                if ok {
                    Ok(())
                } else {
                    Err(AuthReject::forbidden("bad auth"))
                }
            }
        },
    ));
    let _pub = potato::push(&req).await.expect("push ok");
    drop(_pub); // 释放句柄 → entry 进入断连窗口（钩子/窗口随流存续）

    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    // 流名带非法签名 query → 总线钩子拒绝 → 服务端 onStatus
    // Publish.Rejected + 断连
    let err = client.publish("rc3?auth=garbage").await.expect_err("publish must be rejected");
    assert!(
        err.to_string().contains("Reject"),
        "错误信息须带拒绝码，got {err}"
    );
}

// ============================================================
// 4. 状态守卫：未 publish 就 send_media 报错上抛
// ============================================================
#[tokio::test]
async fn send_media_before_publish_errors() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    let flv = flv_bytes(&standard_tags());
    let err = client.send_media(&flv[..]).await.expect_err("send_media before publish");
    assert!(
        err.to_string().contains("publish"),
        "错误须提示先 publish，got {err}"
    );
}

// ============================================================
// 5. MP4 文件转推：send_mp4（mp4 crate 写侧 fixture → RTMP → 总线断言）
//    （feature any(hls, vod)：send_mp4 依赖 mp4 解封装，与 demux 模块
//    同门控；全 feature 测试构建下生效）
// ============================================================

/// 伪视频样本（Annex B 两 NAL → 4 字节长度前缀形态，mdat 存储口径）
#[cfg(any(feature = "hls", feature = "vod"))]
fn mp4_vframe(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    annex_b_to_length_prefixed(&v)
}

/// 组装 MP4 文件字节（mp4 crate Mp4Writer；两轨 timescale 恒 1000，
/// 时间戳毫秒直通）：video_frames 帧（关键帧 i%5==0）+ audio_frames 帧
/// （AAC 裸帧伪样本）。仅 video_frames=0 / audio_frames=0 时省略对应轨。
#[cfg(any(feature = "hls", feature = "vod"))]
fn mp4_bytes(video_frames: usize, video_step_ms: u64, audio_frames: usize, audio_step_ms: u64) -> Vec<u8> {
    let brand: mp4::FourCC = "isom".parse().expect("fourcc");
    let config = mp4::Mp4Config {
        major_brand: brand,
        minor_version: 512,
        compatible_brands: vec![brand],
        timescale: 1000,
    };
    let mut writer =
        mp4::Mp4Writer::write_start(Cursor::new(Vec::new()), &config).expect("writer start");
    if video_frames > 0 {
        writer
            .add_track(&mp4::TrackConfig {
                track_type: mp4::TrackType::Video,
                timescale: 1000,
                language: "und".to_string(),
                media_conf: mp4::MediaConfig::AvcConfig(mp4::AvcConfig {
                    width: 0,
                    height: 0,
                    seq_param_set: SPS.to_vec(),
                    pic_param_set: PPS.to_vec(),
                }),
            })
            .expect("add video track");
    }
    if audio_frames > 0 {
        writer
            .add_track(&mp4::TrackConfig {
                track_type: mp4::TrackType::Audio,
                timescale: 1000,
                language: "und".to_string(),
                media_conf: mp4::MediaConfig::AacConfig(mp4::AacConfig {
                    bitrate: 0,
                    profile: mp4::AudioObjectType::AacLowComplexity,
                    freq_index: mp4::SampleFreqIndex::Freq44100,
                    chan_conf: mp4::ChannelConfig::Stereo,
                }),
            })
            .expect("add audio track");
    }
    for i in 0..video_frames as u64 {
        writer
            .write_sample(
                1,
                &mp4::Mp4Sample {
                    start_time: i * video_step_ms,
                    duration: video_step_ms as u32,
                    rendering_offset: 0,
                    is_sync: i % 5 == 0,
                    bytes: mp4_vframe(i as u8 + 1).into(),
                },
            )
            .expect("write video sample");
    }
    let audio_track = if video_frames > 0 { 2 } else { 1 };
    for i in 0..audio_frames as u64 {
        writer
            .write_sample(
                audio_track,
                &mp4::Mp4Sample {
                    start_time: i * audio_step_ms,
                    duration: audio_step_ms as u32,
                    rendering_offset: 0,
                    is_sync: false,
                    bytes: vec![0x21, i as u8 + 1, 0x33, 0x44].into(),
                },
            )
            .expect("write audio sample");
    }
    writer.write_end().expect("write end");
    writer.into_writer().into_inner()
}

#[cfg(any(feature = "hls", feature = "vod"))]
#[tokio::test]
async fn mp4_push_end_to_end_feeds_hub() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    client.publish("rc4").await.expect("publish");

    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rc4", MediaProtocol::Rtmp))
        .await
        .expect("bus subscribe");

    // 视频轨 10 帧（40ms 步进，关键帧 i%5==0）+ 音频轨 20 帧（20ms 步进）
    let mp4 = mp4_bytes(10, 40, 20, 20);
    let summary = client.send_mp4(Cursor::new(mp4)).await.expect("send_mp4");
    assert_eq!(summary.video_tags, 11, "视频序列头 + 10 帧");
    assert_eq!(summary.audio_tags, 21, "音频序列头 + 20 帧");
    assert_eq!(summary.script_tags, 0);
    assert_eq!(summary.duration_ms, 380, "音频末帧 ts 380 为全流跨度");

    // 轨道元信息：avcC / ASC 经 mp4 容器往返后同构
    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 2);
    let video = tracks.iter().find(|t| t.codec == potato::media::Codec::H264).expect("h264 track");
    assert_eq!(video.config, build_avcc(SPS, PPS), "avcC 往返一致");
    let audio = tracks.iter().find(|t| t.codec == potato::media::Codec::Aac).expect("aac track");
    assert_eq!(audio.config, ASC.to_vec(), "ASC 往返一致");

    // 30 包按轨分拣断言：时间戳序列 / keyframe 位 / Annex B 载荷往返
    let mut video_seen = Vec::new();
    let mut audio_seen = Vec::new();
    let mut last_ts = 0u64;
    for _ in 0..30 {
        let p = sub.recv().await.expect("packet");
        assert!(p.timestamp_ms >= last_ts, "合流时间戳单调");
        last_ts = p.timestamp_ms;
        if p.track_id == video.track_id {
            video_seen.push((p.timestamp_ms, p.keyframe, p.payload));
        } else {
            assert_eq!(p.track_id, audio.track_id);
            assert!(!p.keyframe);
            audio_seen.push((p.timestamp_ms, p.payload));
        }
    }
    assert_eq!(video_seen.len(), 10);
    for (i, (ts, key, payload)) in video_seen.iter().enumerate() {
        assert_eq!(*ts, i as u64 * 40);
        assert_eq!(*key, i % 5 == 0, "关键帧位 i%5==0");
        let expected = length_prefixed_to_annex_b(&mp4_vframe(i as u8 + 1));
        assert_eq!(payload, &expected, "Annex B 形态（起始码归一 4 字节）");
    }
    assert_eq!(audio_seen.len(), 20);
    for (i, (ts, payload)) in audio_seen.iter().enumerate() {
        assert_eq!(*ts, i as u64 * 20);
        assert_eq!(payload, &vec![0x21, i as u8 + 1, 0x33, 0x44], "AAC 裸帧原样");
    }

    client.finish().await.expect("finish");
    let ended = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("wait stream end")
        .is_none();
    assert!(ended, "finish 后订阅端必须观察到流结束");
}

#[cfg(any(feature = "hls", feature = "vod"))]
#[tokio::test]
async fn mp4_realtime_mode_paces_by_timestamps() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    client.publish("rc5").await.expect("publish");
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rc5", MediaProtocol::Rtmp))
        .await
        .expect("bus subscribe");

    // 仅视频轨 3 帧（200ms 步进）：实时推总跨度 ≥ ~400ms
    let mp4 = mp4_bytes(3, 200, 0, 0);
    let started = Instant::now();
    let summary = client
        .send_mp4_realtime(Cursor::new(mp4))
        .await
        .expect("send_mp4_realtime");
    let elapsed = started.elapsed();
    assert_eq!(summary.video_tags, 4, "序列头 + 3 帧");
    assert_eq!(summary.audio_tags, 0);
    assert_eq!(summary.duration_ms, 400);
    assert!(
        elapsed >= Duration::from_millis(380),
        "实时模式须按时间戳节流（400ms 跨度），实际 {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(5), "节流不得显著超时，实际 {elapsed:?}");

    assert!(sub.wait_tracks(Duration::from_secs(5)).await, "tracks ready");
    for (ts, key, tag) in [(0u64, true, 1u8), (200, false, 2), (400, false, 3)] {
        let p = sub.recv().await.expect("paced packet");
        assert_eq!(p.timestamp_ms, ts);
        assert_eq!(p.keyframe, key);
        let expected = length_prefixed_to_annex_b(&mp4_vframe(tag));
        assert_eq!(p.payload, expected);
    }
    client.finish().await.expect("finish");
}

#[cfg(any(feature = "hls", feature = "vod"))]
#[tokio::test]
async fn mp4_bad_input_errors() {
    let addr = start_server().await;
    let mut client = connect_with_retry(&addr).await;
    client.connect_app("live").await.expect("connect_app");
    client.publish("rc6").await.expect("publish");
    let err = client
        .send_mp4(&b"not an mp4 file at all"[..])
        .await
        .expect_err("garbage must fail");
    assert!(err.to_string().contains("mp4"), "错误须带 mp4 说明，got {err}");
}
