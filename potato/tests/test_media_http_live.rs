#![cfg(feature = "hls")]
//! `#[http_live]` 声明式直播挂载端到端测试：宏标注 + inventory 登记 +
//! `PipeContext::new()` 自动装配 + handler 直调（无网络端口）。覆盖四臂：
//! 1. 容器臂：Ts 挂载 playlist 版本 3 / `seg{N}.ts` 段名 / 无 init 段
//!    （init.mp4 → 404、`seg{N}.m4s` → 404）/ 段字节 0x47 + 188 对齐；
//! 2. 鉴权臂：挂载 auth 对拉流统一生效（无参 403、带参 200），未授权
//!    探测不泄露流存在性（流不存在同样 403）；
//! 3. 透传臂：fMP4 默认容器 + 空函数体（最精简透传）；
//! 4. Err 中止臂：加工钩子 Err → 发布者被踢（path_exists 翻转）→
//!    playlist 收尾 ENDLIST。
//!
//! 另覆盖值形态（返回帧即下发帧，payload 改写经段字节可观测）与
//! Result 值形态（编译期矩阵验证）。
//!
//! 媒体总线是进程单例：流 path 带 "hl-*" 用例前缀保证全文件唯一；
//! 出流泵异步到达，可达性一律轮询等待。

use std::time::Duration;

use potato::media::{
    build_avcc, AuthReject, Codec, CodecConfig, MediaPacket, MediaProtocol, MediaRequest,
    TrackKind,
};
use potato::{HttpMethod, HttpRequest, PipeContext};

/// 常见 baseline 档 SPS（同 test_media_hls 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 常见 PPS
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];
/// AAC AudioSpecificConfig（AOT=2 LC，44.1kHz，双声道）
const ASC: &[u8] = &[0x12, 0x10];

fn h264_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Video,
        codec: Codec::H264,
        config: build_avcc(SPS, PPS),
    }
}

fn aac_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Audio,
        codec: Codec::Aac,
        config: ASC.to_vec(),
    }
}

/// 视频包（Annex B：关键帧 + 间帧）
fn vpkt(track_id: u32, ts: u64, key: bool) -> MediaPacket {
    let mut payload = vec![0, 0, 0, 1, 0x65, 0x11];
    payload.extend_from_slice(&[0, 0, 1, 0x41, 0x22]);
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: key,
        payload,
    }
}

fn apkt(track_id: u32, ts: u64) -> MediaPacket {
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: false,
        payload: vec![0x21, 0x01, 0x02],
    }
}

/// 推一个音视频混合 GOP（关键帧 + 3 间帧 + 每帧一音频包，50ms 步进）
async fn push_gop(publisher: &potato::media::Publisher, vt: u32, at: u32, start_ts: u64) {
    publisher.send(vpkt(vt, start_ts, true)).await;
    publisher.send(apkt(at, start_ts)).await;
    for i in 1..4u64 {
        publisher.send(vpkt(vt, start_ts + i * 50, false)).await;
        publisher.send(apkt(at, start_ts + i * 50)).await;
    }
}

/// 直调装配后管线的 GET 请求
async fn get(ctx: &PipeContext, path: &str) -> potato::HttpResponse {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    req.client_addr = Some("127.0.0.1:24600".parse().expect("addr"));
    PipeContext::handle_request(ctx, &mut req, 0).await
}

/// 直调带 query 的 GET（鉴权参数）
async fn get_with_query(ctx: &PipeContext, path: &str, query: &str) -> potato::HttpResponse {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        req.url_query.insert(k.into(), v.into());
    }
    req.client_addr = Some("127.0.0.1:24601".parse().expect("addr"));
    PipeContext::handle_request(ctx, &mut req, 0).await
}

fn body_text(res: &potato::HttpResponse) -> String {
    match &res.body {
        potato::HttpResponseBody::Data(d) => String::from_utf8_lossy(d).to_string(),
        _ => panic!("response must be data body"),
    }
}

/// m3u8-rs 解析并要求为 media playlist
fn parse_media(text: &str) -> m3u8_rs::MediaPlaylist {
    match m3u8_rs::parse_playlist_res(text.as_bytes()).expect("m3u8-rs must parse") {
        m3u8_rs::Playlist::MediaPlaylist(m) => m,
        m3u8_rs::Playlist::MasterPlaylist(_) => panic!("media playlist expected"),
    }
}

/// 轮询直至响应码与条件满足（泵任务异步切片，与响应时序解耦）
async fn poll(
    ctx: &PipeContext,
    path: &str,
    cond: impl Fn(&potato::HttpResponse) -> bool,
) -> potato::HttpResponse {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res = get(ctx, path).await;
        if res.http_code == 200 && cond(&res) {
            return res;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not met within 5s; last status={} body=\n{}",
            res.http_code,
            body_text(&res)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ============================================================
// 标注挂载（四个臂 + 值/只读形态；编译期矩阵验证）
// ============================================================

/// 挂载级鉴权钩子（契约：async fn(MediaRequest) -> Result<(), AuthReject>）
async fn token_check(req: MediaRequest) -> Result<(), AuthReject> {
    if req.url_params.contains_key("auth") {
        Ok(())
    } else {
        Err(AuthReject::forbidden("missing auth param"))
    }
}

/// 臂 3：透传（fMP4 默认容器，空函数体即透传）
#[potato::http_live("/hl-web", fragment = 0.15)]
async fn web_pass(frame: &mut MediaPacket) {
    let _ = frame;
}

/// 臂 2：挂载级鉴权
#[potato::http_live("/hl-auth", auth = token_check, fragment = 0.15)]
async fn guarded(frame: &mut MediaPacket) {
    let _ = frame;
}

/// 臂 4：Err 中止推流
#[potato::http_live("/hl-err", fragment = 0.15)]
async fn kill_stream(frame: &mut MediaPacket) -> anyhow::Result<()> {
    let _ = frame;
    anyhow::bail!("abort push by test")
}

/// 臂 1：TS 容器
#[potato::http_live("/hl-ts", Ts, fragment = 0.15)]
async fn ts_pass(frame: &mut MediaPacket) {
    let _ = frame;
}

/// 值形态：返回值即下发的帧（整体改写 payload 追加标记，段字节可观测）
#[potato::http_live("/hl-copy", fragment = 0.15)]
async fn copy_marked(frame: MediaPacket) -> MediaPacket {
    let mut out = frame;
    out.payload.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    out
}

/// Result 值形态（矩阵第四臂编译期验证；本测试不挂流消费）
#[potato::http_live("/hl-res", fragment = 0.15)]
async fn res_shape(frame: MediaPacket) -> anyhow::Result<MediaPacket> {
    Ok(frame)
}

/// 只读形态（观察/统计用，行为同 &mut）
#[potato::http_live("/hl-obs", fragment = 0.15)]
async fn observe(frame: &MediaPacket) {
    let _ = frame;
}

/// Ts + llhls 组合宏展开期 compile_error!：宏错误会阻断整个测试文件
/// 编译，无法在同一 crate 内断言展开失败——错误路径由宏侧单测覆盖
/// （标注形态留档）：
/// `#[potato::http_live("/hl-bad", Ts, llhls = true)]` → compile_error!

// ============================================================
// 臂 3：透传（fMP4 默认容器）
// ============================================================
#[tokio::test]
async fn http_live_pass_through_fmp4() {
    let publisher = potato::push(&MediaRequest::publish("hl-web/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let vt = publisher.add_track(h264_config()).await;
    let at = publisher.add_track(aac_config()).await;
    push_gop(&publisher, vt, at, 0).await;
    push_gop(&publisher, vt, at, 200).await;

    let ctx = PipeContext::new();
    let text = poll(&ctx, "/hl-web/hl-web/live.m3u8", |res| {
        body_text(res).contains("seg0.m4s")
    })
    .await;
    let media = parse_media(&body_text(&text));
    assert_eq!(media.version, Some(7), "fmp4 default container");
    assert!(media.segments[0].map.is_some(), "EXT-X-MAP present");
    let init = get(&ctx, "/hl-web/hl-web/live/init.mp4").await;
    assert_eq!(init.http_code, 200);
    // 段闭合
    poll(&ctx, "/hl-web/hl-web/live/seg0.m4s", |_| true).await;
    drop(publisher);
}

// ============================================================
// 臂 2：挂载级鉴权（403 不泄露流存在性）
// ============================================================
#[tokio::test]
async fn http_live_mount_auth() {
    let publisher = potato::push(&MediaRequest::publish("hl-auth/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let vt = publisher.add_track(h264_config()).await;
    let at = publisher.add_track(aac_config()).await;
    push_gop(&publisher, vt, at, 0).await;
    push_gop(&publisher, vt, at, 200).await;

    let ctx = PipeContext::new();
    // 无 auth 参数 → 挂载 403（流存在也不放行）
    let res = get(&ctx, "/hl-auth/hl-auth/live.m3u8").await;
    assert_eq!(res.http_code, 403, "no auth param rejected");
    assert!(body_text(&res).contains("missing auth param"));

    // 未授权探测不泄露流存在性：不存在的流同样 403（而非 404/403-stream）
    let res = get(&ctx, "/hl-auth/hl-auth/ghost.m3u8").await;
    assert_eq!(res.http_code, 403, "stream existence not leaked");

    // 带 auth → 放行进正常处理（playlist 可达且段闭合）
    let res = get_with_query(&ctx, "/hl-auth/hl-auth/live.m3u8", "auth=t").await;
    assert_eq!(res.http_code, 200, "auth param accepted");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res = get_with_query(&ctx, "/hl-auth/hl-auth/live.m3u8", "auth=t").await;
        if res.http_code == 200 && body_text(&res).contains("seg0.m4s") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "authed playlist should close segment 0; last:\n{}",
            body_text(&res)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(publisher);
}

// ============================================================
// 臂 4：Err 中止推流（kick 发布者 + ENDLIST 收尾）
// ============================================================
#[tokio::test]
async fn http_live_err_aborts_push() {
    let publisher = potato::push(&MediaRequest::publish("hl-err/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let vt = publisher.add_track(h264_config()).await;
    let at = publisher.add_track(aac_config()).await;
    push_gop(&publisher, vt, at, 0).await;

    let ctx = PipeContext::new();
    // playlist 请求触发 attach（订阅泵消费首包 → handler Err → kick）
    let _ = get(&ctx, "/hl-err/hl-err/live.m3u8").await;

    // 发布者被踢：path_exists 翻转（轮询等泵消费到首包）
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while potato::media::path_exists("hl-err/live") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "publisher should be kicked after handler Err"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 订阅侧按发布者下线既有语义收尾：playlist 回退旧流终态（ENDLIST）
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let res = get(&ctx, "/hl-err/hl-err/live.m3u8").await;
        if res.http_code == 200 && body_text(&res).contains("ENDLIST") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "playlist should fall back to ended stream with ENDLIST"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ============================================================
// 臂 1：TS 容器（playlist 版本 3 / seg{N}.ts / 无 init）
// ============================================================
#[tokio::test]
async fn http_live_ts_container() {
    let publisher = potato::push(&MediaRequest::publish("hl-ts/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let vt = publisher.add_track(h264_config()).await;
    let at = publisher.add_track(aac_config()).await;
    push_gop(&publisher, vt, at, 0).await;
    push_gop(&publisher, vt, at, 200).await;

    let ctx = PipeContext::new();
    // playlist：版本 3 + seg0.ts + 无 EXT-X-MAP（m3u8-rs 解析合规）
    let text = poll(&ctx, "/hl-ts/hl-ts/live.m3u8", |res| {
        body_text(res).contains("seg0.ts")
    })
    .await;
    let media = parse_media(&body_text(&text));
    assert_eq!(media.version, Some(3), "ts playlist version 3");
    assert_eq!(media.segments[0].uri, "seg0.ts");
    assert!(media.segments[0].map.is_none(), "no init segment in ts");

    // init.mp4 → 404 文本（TS 无 init 段）
    let res = get(&ctx, "/hl-ts/hl-ts/live/init.mp4").await;
    assert_eq!(res.http_code, 404, "init.mp4 not available on ts mount");
    // fMP4 段名在 TS 挂载 → 404
    let res = get(&ctx, "/hl-ts/hl-ts/live/seg0.m4s").await;
    assert_eq!(res.http_code, 404, "m4s suffix rejected on ts mount");

    // seg0.ts：TS 段字节（0x47 同步字节 + 188 对齐）
    let seg = poll(&ctx, "/hl-ts/hl-ts/live/seg0.ts", |_| true).await;
    let bytes = match seg.body {
        potato::HttpResponseBody::Data(d) => d,
        _ => panic!("segment must be data body"),
    };
    assert_eq!(bytes[0], 0x47, "ts sync byte");
    assert_eq!(bytes.len() % 188, 0, "ts packet aligned");
    // 段 Content-Type
    let res = get(&ctx, "/hl-ts/hl-ts/live/seg0.ts").await;
    assert_eq!(res.get_header("Content-Type"), Some("video/mp2t"));
    drop(publisher);
}

// ============================================================
// 值形态：返回值即下发的帧（payload 改写经段字节可观测）
// ============================================================
#[tokio::test]
async fn http_live_value_shape_rewrites_frames() {
    let publisher = potato::push(&MediaRequest::publish("hl-copy/live", MediaProtocol::Rtmp))
        .await
        .expect("publish ok");
    let vt = publisher.add_track(h264_config()).await;
    let at = publisher.add_track(aac_config()).await;
    push_gop(&publisher, vt, at, 0).await;
    push_gop(&publisher, vt, at, 200).await;

    let ctx = PipeContext::new();
    let text = poll(&ctx, "/hl-copy/hl-copy/live.m3u8", |res| {
        body_text(res).contains("seg0.m4s")
    })
    .await;
    let _ = parse_media(&body_text(&text));
    let seg = poll(&ctx, "/hl-copy/hl-copy/live/seg0.m4s", |_| true).await;
    let bytes = match seg.body {
        potato::HttpResponseBody::Data(d) => d,
        _ => panic!("segment must be data body"),
    };
    // handler 追加的标记出现在下发的帧里（fMP4 样本字节含标记）
    assert!(
        bytes.windows(4).any(|w| w == [0xDE, 0xAD, 0xBE, 0xEF]),
        "value-shape rewrite observed in segment bytes"
    );
    drop(publisher);
}

// ============================================================
// TS 挂载轨道不兼容 → playlist 404 文本（VP8 源不转码）
// ============================================================
#[tokio::test]
async fn http_live_ts_incompatible_tracks_404() {
    let publisher = potato::push(&MediaRequest::publish("hl-tsbad/live", MediaProtocol::Whip))
        .await
        .expect("publish ok");
    let vt = publisher
        .add_track(CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::Av1,
            config: Vec::new(),
        })
        .await;
    publisher.send(vpkt(vt, 0, true)).await;
    publisher.send(vpkt(vt, 100, false)).await;

    let ctx = PipeContext::new();
    let res = get(&ctx, "/hl-ts/hl-tsbad/live.m3u8").await;
    assert_eq!(res.http_code, 404, "incompatible tracks → 404 text");
    assert!(
        body_text(&res).contains("h264/aac"),
        "reason surfaces: {}",
        body_text(&res)
    );
    drop(publisher);
}
