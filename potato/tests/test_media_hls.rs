#![cfg(feature = "hls")]
//! HLS 服务端集成测试：`HlsEndpointHandler` 直调 + `potato::push` 直推
//! （无网络端口，与 test_media_flv 同模式）。覆盖：
//! 1. 全流程：伪 H264 两 GOP → m3u8（m3u8-rs 解析合规）→ init.mp4 /
//!    seg0.m4s（moof 头字节）→ mp4 crate 读回（codec/样本数）→ 发布者
//!    下线 → ENDLIST；
//! 2. 鉴权：play_auth 拒绝 403 / 过期 410（原因透出）；
//! 3. 路径语义：非 HLS 形态 / 挂载外 / 非 GET → None 回落；
//! 4. key_uri（EXT-X-KEY 逐段）+ EXT-X-PLAYLIST-TYPE；
//! 5. 时间戳回跳 → DISCONTINUITY；
//! 6. LL-HLS：part 取用（段闭合即 404）、阻塞 reload 三态（Satisfied /
//!    OutOfRange 400 / Slow 503）；
//! 7. 窗口淘汰 → MEDIA-SEQUENCE 递增。
//!
//! 时序说明：出流泵是独立任务，包经总线通道异步到达切片器；playlist /
//! 段的可达性一律轮询等待（5s 超时上限），避免与泵竞争引入抖动。
//! 媒体总线是进程单例：并行用例共用同一总线，流 path 带 "hls-*" 用例
//! 前缀保证全文件唯一。

use std::time::Duration;

use tokio::time::timeout;

use potato::media::hls::{HlsConfig, HlsEndpointHandler, PlaylistType};
use potato::media::{
    build_avcc, AuthReject, Codec, CodecConfig, MediaPacket, MediaProtocol, MediaRequest,
    Publisher, TrackKind,
};
use potato::{HttpMethod, HttpRequest};

/// 常见 baseline 档 SPS（同 test_media_flv 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 常见 PPS
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

/// H264 视频轨（avcC 解码配置）
fn h264_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Video,
        codec: Codec::H264,
        config: build_avcc(SPS, PPS),
    }
}

/// 视频包（两 NAL Annex B：4 字节起始码 + 3 字节起始码）
fn vpkt(ts: u64, key: bool, tag: u8) -> MediaPacket {
    let mut payload = vec![0, 0, 0, 1, 0x65, tag, 0x01];
    payload.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x02]);
    MediaPacket {
        track_id: 1,
        timestamp_ms: ts,
        keyframe: key,
        payload,
    }
}

/// 推一个 GOP：关键帧 + 3 间帧（33ms 步进）
async fn push_gop(publisher: &Publisher, start_ts: u64, tag: u8) {
    publisher.send(vpkt(start_ts, true, tag)).await;
    for i in 1..4u64 {
        publisher
            .send(vpkt(start_ts + i * 33, false, tag + i as u8))
            .await;
    }
}

/// 直调 handler 的 GET 请求构造
fn hls_request(path: &str) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    req.client_addr = Some("127.0.0.1:24100".parse().expect("addr"));
    req
}

/// 直调并断言有响应
async fn call(
    handler: &HlsEndpointHandler,
    path: &str,
) -> potato::HttpResponse {
    let mut req = hls_request(path);
    timeout(Duration::from_secs(10), handler.handle_request(&mut req))
        .await
        .expect("handler call timeout")
        .expect("handler must answer mounted hls path")
}

/// 轮询 m3u8 直至条件满足（泵任务异步切片，与响应时序解耦）
async fn poll_playlist(
    handler: &HlsEndpointHandler,
    path: &str,
    cond: impl Fn(&str) -> bool,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res = call(handler, path).await;
        let body = match &res.body {
            potato::HttpResponseBody::Data(d) => String::from_utf8_lossy(d).to_string(),
            _ => panic!("playlist response must be data body"),
        };
        if res.http_code == 200 && cond(&body) {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "playlist condition not met within 5s; last body:\n{body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 轮询段字节直至闭合（Some 才算）
async fn poll_segment(handler: &HlsEndpointHandler, path: &str) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res = call(handler, path).await;
        if res.http_code == 200 {
            if let potato::HttpResponseBody::Data(d) = res.body {
                return d;
            }
            panic!("segment response must be data body");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "segment {path} not closed within 5s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// m3u8-rs 解析并要求为 media playlist
fn parse_media(text: &str) -> m3u8_rs::MediaPlaylist {
    match m3u8_rs::parse_playlist_res(text.as_bytes()).expect("m3u8-rs must parse") {
        m3u8_rs::Playlist::MediaPlaylist(m) => m,
        m3u8_rs::Playlist::MasterPlaylist(_) => panic!("media playlist expected"),
    }
}

// ============================================================
// 1. 全流程：两 GOP → m3u8 / init / seg → mp4 crate 读回 → ENDLIST
// ============================================================
#[tokio::test]
async fn hls_endpoint_full_flow() {
    let publisher = potato::push(&MediaRequest::publish("hls-ff/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let track_id = publisher.add_track(h264_config()).await;
    // 两 GOP（关键帧 200ms 步进，fragment 0.1s：第二关键帧闭合段 0）
    push_gop(&publisher, 0, 10).await;
    push_gop(&publisher, 200, 20).await;

    let handler = HlsEndpointHandler::new(
        "/hls",
        HlsConfig {
            fragment_secs: 0.1,
            ..HlsConfig::default()
        },
    );

    // playlist：Content-Type / CORS 头 + m3u8-rs 解析合规
    let text = poll_playlist(&handler, "/hls/hls-ff/live.m3u8", |b| b.contains("seg0.m4s")).await;
    let media = parse_media(&text);
    assert_eq!(media.segments.len(), 1, "one closed segment");
    assert_eq!(media.segments[0].uri, "seg0.m4s");
    assert!(media.segments[0].map.is_some(), "EXT-X-MAP on first segment");
    assert!(!media.end_list);
    let res = call(&handler, "/hls/hls-ff/live.m3u8").await;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.get_header("Content-Type"), Some("application/vnd.apple.mpegurl"));
    assert_eq!(res.get_header("Access-Control-Allow-Origin"), Some("*"));

    // init：ftyp 头 + video/mp4
    let init = poll_segment(&handler, "/hls/hls-ff/live/init.mp4").await;
    assert_eq!(&init[4..8], b"ftyp", "init starts with ftyp box");
    let res = call(&handler, "/hls/hls-ff/live/init.mp4").await;
    assert_eq!(res.get_header("Content-Type"), Some("video/mp4"));

    // seg0：moof 头 + video/iso.segment
    let seg0 = poll_segment(&handler, "/hls/hls-ff/live/seg0.m4s").await;
    assert_eq!(&seg0[4..8], b"moof", "segment starts with moof box");
    let res = call(&handler, "/hls/hls-ff/live/seg0.m4s").await;
    assert_eq!(res.get_header("Content-Type"), Some("video/iso.segment"));

    // mp4 crate 读回：init + seg0 拼接 → codec / 样本数（exact size 收口）
    {
        let mut blob = init.clone();
        blob.extend_from_slice(&seg0);
        let size = blob.len() as u64;
        let reader =
            mp4::Mp4Reader::read_header(std::io::Cursor::new(blob), size).expect("mp4 parse");
        assert_eq!(reader.major_brand().to_string(), "iso6");
        assert_eq!(reader.tracks().len(), 1);
        let t = reader.tracks().get(&track_id).expect("video track");
        assert_eq!(t.media_type().expect("codec"), mp4::MediaType::H264);
        assert_eq!(t.sequence_parameter_set().expect("sps"), SPS);
        assert_eq!(reader.sample_count(track_id).expect("count"), 4, "GOP1 samples");
        assert_eq!(reader.moofs.len(), 1);
        let traf = &reader.moofs[0].trafs[0];
        assert_eq!(traf.trun.as_ref().expect("trun").sample_count, 4);
    }

    // 未闭合段 404
    let res = call(&handler, "/hls/hls-ff/live/seg9.m4s").await;
    assert_eq!(res.http_code, 404);

    // 发布者下线 → 泵收尾 → ENDLIST
    drop(publisher);
    let text = poll_playlist(&handler, "/hls/hls-ff/live.m3u8", |b| b.contains("ENDLIST")).await;
    let media = parse_media(&text);
    assert!(media.end_list);
    assert!(media.segments.len() >= 2, "both GOPs flushed as segments");
}

// ============================================================
// 2. 鉴权：403 拒绝 / 410 过期（原因透出）
// ============================================================
#[tokio::test]
async fn hls_auth_reject_maps_status() {
    // 新口径：play_auth 随发布请求逐流标注（随流存续），不再是总线级
    // 设置面；发布句柄绑定保 entry 存活（订阅先查 entry 再过流级钩子）
    let _pub403 = potato::push!("hls-auth/s1",
        play_auth = |_req: potato::media::MediaRequest| async {
            Err::<(), AuthReject>(AuthReject::forbidden("hls play denied by test"))
        },
    )
    .await
    .expect("publish ok");
    let handler = HlsEndpointHandler::new("/hls", HlsConfig::default());
    let res = call(&handler, "/hls/hls-auth/s1.m3u8").await;
    assert_eq!(res.http_code, 403, "AuthReject 403 maps to HTTP 403");
    let body = match &res.body {
        potato::HttpResponseBody::Data(d) => String::from_utf8_lossy(d).to_string(),
        _ => panic!("error response must be text data"),
    };
    assert!(body.contains("hls play denied by test"), "reason surfaces: {body}");

    let _pub410 = potato::push!("hls-auth/s2",
        play_auth = |_req: potato::media::MediaRequest| async {
            Err::<(), AuthReject>(AuthReject::expired("signature expired"))
        },
    )
    .await
    .expect("publish ok");
    let res = call(&handler, "/hls/hls-auth/s2.m3u8").await;
    assert_eq!(res.http_code, 410, "AuthReject 410 maps to HTTP 410");
}

// ============================================================
// 3. 路径语义：非 HLS 形态 / 挂载外 / 非 GET → None 回落
// ============================================================
#[tokio::test]
async fn hls_path_fallthrough() {
    let handler = HlsEndpointHandler::new("/hls", HlsConfig::default());
    for path in [
        "/hls/app1/s1",          // 无 .m3u8 / 资源后缀
        "/hls/solo.m3u8",        // 无 app/stream 分隔
        "/other/app1/s1.m3u8",   // 挂载外
        "/hlsx/app1/s1.m3u8",    // 前缀相似
        "/hls/app1/s1/seg.m4s",  // 段名不带编号
        "/hls/app1/s1/foo.m4s",  // 非 seg/part 资源名
    ] {
        let mut req = hls_request(path);
        assert!(
            handler.handle_request(&mut req).await.is_none(),
            "path {path} must fall through"
        );
    }
    // 非 GET：回落管线
    let mut req = hls_request("/hls/app1/s1.m3u8");
    req.method = HttpMethod::POST;
    assert!(handler.handle_request(&mut req).await.is_none(), "POST falls through");
}

// ============================================================
// 4. key_uri + EXT-X-PLAYLIST-TYPE 渲染
// ============================================================
#[tokio::test]
async fn hls_key_uri_and_playlist_type() {
    let publisher = potato::push(&MediaRequest::publish("hls-key/enc", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    publisher.add_track(h264_config()).await;
    push_gop(&publisher, 0, 30).await;
    push_gop(&publisher, 200, 40).await;

    let handler = HlsEndpointHandler::new(
        "/hls",
        HlsConfig {
            fragment_secs: 0.1,
            key_uri: Some("keys/live.key".to_string()),
            playlist_type: Some(PlaylistType::Event),
            ..HlsConfig::default()
        },
    );
    let text =
        poll_playlist(&handler, "/hls/hls-key/enc.m3u8", |b| b.contains("seg0.m4s")).await;
    assert!(text.contains("#EXT-X-PLAYLIST-TYPE:EVENT\n"));
    assert!(text.contains("#EXT-X-KEY:METHOD=AES-128,URI=\"keys/live.key\"\n"));
    let media = parse_media(&text);
    assert_eq!(media.playlist_type, Some(m3u8_rs::MediaPlaylistType::Event));
    for seg in &media.segments {
        let key = seg.key.as_ref().expect("segment key");
        assert_eq!(key.method, m3u8_rs::KeyMethod::AES128);
        assert_eq!(key.uri, Some("keys/live.key".to_string()));
    }
    drop(publisher);
}

// ============================================================
// 5. 时间戳回跳 → DISCONTINUITY
// ============================================================
#[tokio::test]
async fn hls_ts_regression_inserts_discontinuity() {
    let publisher = potato::push(&MediaRequest::publish("hls-ts/jump", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    publisher.add_track(h264_config()).await;
    // 两个正常 GOP（200ms 步进：0..600 / 800..1400）
    for g in 0..2u64 {
        let base = g * 800;
        publisher.send(vpkt(base, true, 50 + g as u8)).await;
        for i in 1..4u64 {
            publisher.send(vpkt(base + i * 200, false, 51 + g as u8)).await;
        }
    }

    let handler = HlsEndpointHandler::new(
        "/hls",
        HlsConfig {
            fragment_secs: 0.1,
            ..HlsConfig::default()
        },
    );
    // 等段 0 闭合（关键帧 800 切）
    poll_playlist(&handler, "/hls/hls-ts/jump.m3u8", |b| b.contains("seg0.m4s")).await;

    // 回跳（> 500ms）：1400 → 100
    publisher.send(vpkt(100, true, 60)).await;
    for i in 1..5u64 {
        publisher.send(vpkt(100 + i * 200, i == 4, 61)).await;
    }
    let text = poll_playlist(&handler, "/hls/hls-ts/jump.m3u8", |b| {
        b.contains("#EXT-X-DISCONTINUITY")
    })
    .await;
    let media = parse_media(&text);
    let disc_idx = media
        .segments
        .iter()
        .position(|s| s.discontinuity)
        .expect("discontinuity on some segment");
    // 回跳前的段无 DISCONTINUITY，回跳后首段带 DISCONTINUITY
    assert!(media.segments[..disc_idx].iter().all(|s| !s.discontinuity));
    drop(publisher);
}

// ============================================================
// 6. LL-HLS：part 取用 + 阻塞 reload 三态
// ============================================================
#[tokio::test]
async fn hls_llhls_parts_and_blocking_reload() {
    let publisher = potato::push(&MediaRequest::publish("hls-ll/ll", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    publisher.add_track(h264_config()).await;
    push_gop(&publisher, 0, 70).await;
    push_gop(&publisher, 200, 80).await;

    let handler = HlsEndpointHandler::new(
        "/hls",
        HlsConfig {
            fragment_secs: 0.1,
            llhls: true,
            // part target 30ms < 帧步进 33ms：每帧都能触发边界推进
            part_target_secs: 0.03,
            ..HlsConfig::default()
        },
    );

    // LL-HLS 形态：PART-INF / SERVER-CONTROL / 开放段 EXT-X-PART
    let text = poll_playlist(&handler, "/hls/hls-ll/ll.m3u8", |b| {
        b.contains("seg0.m4s") && b.contains("#EXT-X-PART")
    })
    .await;
    assert!(text.contains("#EXT-X-PART-INF:PART-TARGET=0.030\n"));
    assert!(text.contains("CAN-BLOCK-RELOAD=YES"));
    assert!(text.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part1."));
    let media = parse_media(&text);
    assert_eq!(media.target_duration, 1, "TD = ceil(0.2s GOP) = 1");
    assert!(!media.end_list);

    // 开放段已闭合 part 可取（moof 头）
    let part = poll_segment(&handler, "/hls/hls-ll/ll/part1.0.m4s").await;
    assert_eq!(&part[4..8], b"moof");

    // 阻塞 reload：目标 part 未攒出 → 挂起；下一段闭合后满足
    let handler2 = handler.clone();
    let blocked = tokio::spawn(async move {
        let mut req = hls_request("/hls/hls-ll/ll.m3u8");
        req.url_query.insert("_HLS_msn".into(), "1".into());
        req.url_query.insert("_HLS_part".into(), "9".into());
        handler2.handle_request(&mut req).await.expect("must answer")
    });
    // 给挂起任务一点时间进入等待态
    tokio::time::sleep(Duration::from_millis(100)).await;
    // 推 GOP3：关键帧 400 闭合段 1 → 阻塞请求被满足
    push_gop(&publisher, 400, 90).await;
    let res = timeout(Duration::from_secs(5), blocked)
        .await
        .expect("blocking reload must resolve after next segment")
        .expect("join");
    assert_eq!(res.http_code, 200);
    let body = match &res.body {
        potato::HttpResponseBody::Data(d) => String::from_utf8_lossy(d).to_string(),
        _ => panic!("data body"),
    };
    assert!(body.contains("seg1.m4s"), "closed segment now visible: {body}");

    // 段闭合后 part 不可取 → 404
    let res = call(&handler, "/hls/hls-ll/ll/part1.0.m4s").await;
    assert_eq!(res.http_code, 404, "part of closed segment is released");

    // OutOfRange：msn 超过最新段号 +2 → 400（query 经 url_query 传入）
    let mut req = hls_request("/hls/hls-ll/ll.m3u8");
    req.url_query.insert("_HLS_msn".into(), "99".into());
    let res = timeout(Duration::from_secs(10), handler.handle_request(&mut req))
        .await
        .expect("call timeout")
        .expect("must answer");
    assert_eq!(res.http_code, 400);

    // Slow：目标 part 永远不会出现 → 3×TD 超时 → 503
    let mut req = hls_request("/hls/hls-ll/ll.m3u8");
    req.url_query.insert("_HLS_msn".into(), "2".into());
    req.url_query.insert("_HLS_part".into(), "99".into());
    let res = timeout(Duration::from_secs(10), handler.handle_request(&mut req))
        .await
        .expect("slow reload must time out")
        .expect("must answer");
    assert_eq!(res.http_code, 503, "blocking reload timeout maps to 503");

    drop(publisher);
}

// ============================================================
// 7. 窗口淘汰 → MEDIA-SEQUENCE 递增
// ============================================================
#[tokio::test]
async fn hls_window_eviction_bumps_media_sequence() {
    let publisher = potato::push(&MediaRequest::publish("hls-win/win", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    publisher.add_track(h264_config()).await;

    let handler = HlsEndpointHandler::new(
        "/hls",
        HlsConfig {
            fragment_secs: 0.1,
            window_secs: 0.3,
            ..HlsConfig::default()
        },
    );
    // 6 个 GOP（每 GOP ≈132ms）→ 窗口 0.3s 必然淘汰旧段
    for g in 0..6u64 {
        push_gop(&publisher, g * 132, 100 + g as u8).await;
    }
    let text = poll_playlist(&handler, "/hls/hls-win/win.m3u8", |b| {
        parse_media(b).media_sequence >= 1
    })
    .await;
    let media = parse_media(&text);
    assert!(media.media_sequence >= 1, "oldest segments evicted");
    assert!(media.segments.len() <= 3, "window keeps a bounded suffix");
    // 段号连续：media_sequence + 保留数 = 已闭合段数
    let total_closed = media.media_sequence + media.segments.len() as u64;
    assert!(total_closed >= 4, "several segments closed: {total_closed}");
    // 淘汰后旧段不可取
    let res = call(&handler, "/hls/hls-win/win/seg0.m4s").await;
    assert_eq!(res.http_code, 404, "evicted segment gone");
    drop(publisher);
}
