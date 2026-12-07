#![cfg(feature = "vod")]
//! DVR 录像与点播集成测试：`Recorder` + `VodEndpointHandler` 直调 +
//! hub 直推（无网络端口，与 test_media_hls 同模式）。覆盖：
//! 1. session 型：伪 H264+AAC → mp4 crate Mp4Writer 落盘 → Mp4Reader
//!    读回断言（codec / 样本数 / 时长 / 样本字节）+ on_record 事件 +
//!    路径模板 {app}/{stream}/{date} 目录展开；
//! 2. segment 型：按时长 + 等关键帧切 → init + 段文件序列 → mp4 crate
//!    读回（段置顶 blob，样本数 / tfdt 基准）+ on_record 事件序列；
//! 3. VodEndpointHandler：/list timespans JSON、/get fMP4（窗口裁剪 +
//!    session 整文件）、/hls playlist 合规、回落与错误路径；
//! 4. HLS-VOD playlist 文本合规（EXTM3U / VERSION:7 / VOD / MAP /
//!    MEDIA-SEQUENCE / 段 URI 对应 / ENDLIST）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::timeout;

use potato::media::auth::{AuthReject, MediaAction, MediaProtocol};
use potato::media::vod::{RecordConfig, RecordEvent, Recorder, VodEndpointHandler, VodSource};
use potato::media::{build_avcc, Codec, CodecConfig, MediaHub, MediaPacket, Publisher, TrackKind};
use potato::{HttpMethod, HttpRequest, HttpResponseBody};

/// 常见 baseline 档 SPS（同 fmp4/packet 样例，1280x720）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
/// 常见 PPS
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

// ============================================================
// 测试脚手架
// ============================================================

/// 临时目录守卫：构造建目录，drop 全量清理（测试结束不残留）
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potato_vod_{tag}_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).expect("create temp root");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// H264 视频轨（avcC 解码配置）
fn h264_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Video,
        codec: Codec::H264,
        config: build_avcc(SPS, PPS),
    }
}

/// AAC 音频轨（ASC：AOT 2 / 44.1kHz / 双声道 → 0x1210）
fn aac_config() -> CodecConfig {
    CodecConfig {
        kind: TrackKind::Audio,
        codec: Codec::Aac,
        config: vec![0x12, 0x10],
    }
}

/// 视频帧（Annex B：4 字节起始码 + 3 字节起始码，带区分字节）
fn vframe(tag: u8) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, 0x65, tag, 0x01, 0x02];
    v.extend_from_slice(&[0, 0, 1, 0x41, tag, 0x03]);
    v
}

/// AAC 裸帧（无 ADTS）
fn aframe(tag: u8) -> Vec<u8> {
    vec![0x21, tag, 0x33, 0x44]
}

/// 伪流推送：视频 20 帧（40ms 步进，关键帧 ts 0/200/400/600）+ 音频
/// 40 帧（20ms 步进），按时间戳交错推（同毫秒视频先推——关键帧先到，
/// 切段边界归新段，音频不落前段）
async fn push_stream(publisher: &Publisher, video_id: u32, audio_id: u32) {
    for i in 0..40u64 {
        let ts = i * 20;
        if i % 2 == 0 {
            let vi = i / 2;
            publisher
                .send(MediaPacket {
                    track_id: video_id,
                    timestamp_ms: ts,
                    keyframe: vi % 5 == 0,
                    payload: vframe(vi as u8 + 1),
                })
                .await;
        }
        publisher
            .send(MediaPacket {
                track_id: audio_id,
                timestamp_ms: ts,
                keyframe: false,
                payload: aframe(i as u8 + 1),
            })
            .await;
    }
}

/// 直调 handler 的 GET 请求构造
fn request(path: &str, query: &[(&str, &str)]) -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::GET;
    req.url_path = path.into();
    for (k, v) in query {
        req.url_query.insert((*k).into(), (*v).into());
    }
    req.client_addr = Some("127.0.0.1:24500".parse().expect("addr"));
    req
}

/// 直调并要求有响应
async fn call(handler: &VodEndpointHandler, req: HttpRequest) -> potato::HttpResponse {
    let mut req = req;
    timeout(Duration::from_secs(10), handler.handle_request(&mut req))
        .await
        .expect("handler call timeout")
        .expect("handler must answer mounted vod route")
}

/// 响应体 Data 字节
fn body_bytes(res: &potato::HttpResponse) -> Vec<u8> {
    match &res.body {
        HttpResponseBody::Data(d) => d.clone(),
        _ => panic!("response must be data body"),
    }
}

/// 收集 on_record 事件的槽
type EventLog = Arc<Mutex<Vec<RecordEvent>>>;

fn event_log() -> EventLog {
    Arc::new(Mutex::new(Vec::new()))
}

/// mp4 crate 读文件（完整文件形态）
fn mp4_read_file(path: &Path) -> mp4::Mp4Reader<std::io::BufReader<std::fs::File>> {
    let file = std::fs::File::open(path).expect("open recording");
    let size = file.metadata().expect("meta").len();
    mp4::Mp4Reader::read_header(std::io::BufReader::new(file), size).expect("mp4 parse")
}

// ============================================================
// 1. session 型：mp4 crate 写 → Mp4Reader 读回 + 模板展开 + 事件
// ============================================================
#[tokio::test]
async fn session_record_mp4_readback() {
    let root = TempRoot::new("session");
    let hub = MediaHub::new();
    let publisher = hub
        .publish(&potato::media::MediaRequest::publish(
            "live/s1",
            MediaProtocol::Rtmp,
        ))
        .await
        .expect("publish ok");
    let video_id = publisher.add_track(h264_config()).await;
    let audio_id = publisher.add_track(aac_config()).await;
    assert_eq!(video_id, 1, "video registered first");
    assert_eq!(audio_id, 2);

    let source = VodSource::local_fs(root.path());
    let job = Recorder::start(&hub, "live/s1", &source, RecordConfig::session())
        .await
        .expect("recorder start");
    let log = event_log();
    job.on_record(Arc::new({
        let log = Arc::clone(&log);
        move |ev| log.lock().unwrap_or_else(|p| p.into_inner()).push(ev)
    }));

    push_stream(&publisher, video_id, audio_id).await;
    // 断流收尾（窗口 0：Drop 即断订阅通道 → 泵收尾）
    drop(publisher);
    let session_dir = job.session_dir().to_path_buf();
    let meta = timeout(Duration::from_secs(10), job.finish())
        .await
        .expect("finish timeout")
        .expect("finish ok");

    // ---- meta 与落盘布局（路径模板 {app}/{stream}/{date} 展开）----
    assert!(meta.finished);
    assert_eq!(meta.path, "live/s1");
    assert_eq!(meta.start_ms, 0, "首包 ts 0");
    assert_eq!(meta.end_ms, 780, "末包 ts 780");
    assert_eq!(meta.segments.len(), 1, "session 型单条目");
    assert!(meta.init_file.is_none(), "session 型无独立 init");

    let entries = std::fs::read_dir(&session_dir).expect("session dir exists").count();
    assert_eq!(entries, 2, "目录内恰好 mp4 + meta.json 两个文件");
    // 模板展开：root/live/s1/{Y-m-d}（日期形态在 vod.rs 单测覆盖）
    let rel = session_dir
        .strip_prefix(root.path())
        .expect("under root")
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(rel.len(), 3, "模板展开出 3 层：{{app}}/{{stream}}/{{date}}");
    assert_eq!(rel[0], "live");
    assert_eq!(rel[1], "s1");
    assert_eq!(rel[2].len(), 10, "date 形态 Y-m-d（10 字符）");
    assert_eq!(&rel[2][4..5], "-");
    assert_eq!(&rel[2][7..8], "-");
    assert!(rel[2].bytes().all(|b| b.is_ascii_digit() || b == b'-'));

    // ---- mp4 crate 读回铁证 ----
    let mp4_path = session_dir.join(&meta.segments[0].file);
    assert!(mp4_path.exists(), "mp4 落盘：{}", mp4_path.display());
    let mut reader = mp4_read_file(&mp4_path);
    assert_eq!(reader.tracks().len(), 2, "H264 + AAC 双轨");
    let t1 = reader.tracks().get(&1).expect("video track");
    let t2 = reader.tracks().get(&2).expect("audio track");
    assert_eq!(t1.media_type().expect("codec 1"), mp4::MediaType::H264);
    assert_eq!(t2.media_type().expect("codec 2"), mp4::MediaType::AAC);
    assert_eq!(t1.timescale(), 1000);
    assert_eq!(t1.sequence_parameter_set().expect("sps"), SPS);
    assert_eq!(t1.picture_parameter_set().expect("pps"), PPS);
    assert_eq!(t1.width(), 1280);
    assert_eq!(t1.height(), 720);
    assert_eq!(
        t2.audio_profile().expect("aot"),
        mp4::AudioObjectType::AacLowComplexity
    );
    assert_eq!(
        t2.sample_freq_index().expect("freq"),
        mp4::SampleFreqIndex::Freq44100
    );
    assert_eq!(t2.channel_config().expect("chan"), mp4::ChannelConfig::Stereo);

    // 样本数：视频 20 帧、音频 40 帧（推送全集都落盘）
    assert_eq!(reader.sample_count(1).expect("vc"), 20);
    assert_eq!(reader.sample_count(2).expect("ac"), 40);
    // 时长：mvhd = 800ms（末样本 duration 按前一间隔收尾；视频末帧
    // ts 760 + 40 / 音频末帧 780 + 20）
    assert_eq!(reader.duration(), Duration::from_millis(800));

    // 样本字节：视频 = 长度前缀形态（Annex B 转换）、音频裸帧原样
    let s = reader.read_sample(1, 1).expect("read v1").expect("v1");
    assert_eq!(s.bytes.as_ref(), &potato::media::annex_b_to_length_prefixed(&vframe(1)));
    assert!(s.is_sync, "首视频样本为关键帧");
    let s = reader.read_sample(1, 2).expect("read v2").expect("v2");
    assert!(!s.is_sync, "间帧非关键帧");
    let s = reader.read_sample(2, 1).expect("read a1").expect("a1");
    assert_eq!(s.bytes.as_ref(), &aframe(1));

    // ---- on_record 事件（session 型：收尾单事件）----
    let events = log.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(events.len(), 1, "session 型恰好一个收尾事件");
    let ev = &events[0];
    assert!(ev.finished);
    assert_eq!(ev.stream_path, "live/s1");
    assert_eq!(ev.start_ms, 0);
    assert_eq!(ev.end_ms, 780);
    assert_eq!(ev.duration_ms, 780);
    assert!(ev.bytes > 0);
    assert_eq!(ev.file, mp4_path);
    assert_eq!(ev.session_dir, session_dir);
}

// ============================================================
// 2. segment 型：时长 + 等关键帧切 → init + 段序列读回 + 事件序列
// ============================================================
#[tokio::test]
async fn segment_record_files_readback() {
    let root = TempRoot::new("segment");
    let hub = MediaHub::new();
    let publisher = hub
        .publish(&potato::media::MediaRequest::publish(
            "live/s1",
            MediaProtocol::Rtmp,
        ))
        .await
        .expect("publish ok");
    let video_id = publisher.add_track(h264_config()).await;
    let audio_id = publisher.add_track(aac_config()).await;

    let source = VodSource::local_fs(root.path());
    // 目标 200ms：切点 = ts 200/400/600 关键帧（等关键帧），finish 冲尾段
    let job = Recorder::start(&hub, "live/s1", &source, RecordConfig::segment(0.2))
        .await
        .expect("recorder start");
    let log = event_log();
    job.on_record(Arc::new({
        let log = Arc::clone(&log);
        move |ev| log.lock().unwrap_or_else(|p| p.into_inner()).push(ev)
    }));

    push_stream(&publisher, video_id, audio_id).await;
    drop(publisher);
    let session_dir = job.session_dir().to_path_buf();
    let meta = timeout(Duration::from_secs(10), job.finish())
        .await
        .expect("finish timeout")
        .expect("finish ok");

    // ---- meta / 文件形态 ----
    assert!(meta.finished);
    assert_eq!(meta.segments.len(), 4, "200/400/600 三切点 + 收尾冲段");
    assert!(meta.init_file.is_some());
    let init_path = session_dir.join(meta.init_file.as_ref().expect("init"));
    let init = std::fs::read(&init_path).expect("init file");
    assert_eq!(&init[4..8], b"ftyp", "init 以 ftyp 开头");
    assert!(init[8..12].starts_with(b"iso6"), "fMP4 init 品牌区");

    for (i, seg) in meta.segments.iter().enumerate() {
        let path = session_dir.join(&seg.file);
        let bytes = std::fs::read(&path).expect("seg file");
        assert_eq!(&bytes[4..8], b"moof", "段以 moof 开头");
        assert_eq!(seg.bytes as usize, bytes.len(), "meta 字节数与实际一致");
        assert_eq!(seg.start_ms, (i as u64) * 200, "段起点对齐切点");
        assert_eq!(seg.duration_ms, 200, "段时长 200ms（末样本按前间隔收尾）");
        assert!(seg.keyframe);
    }
    assert_eq!(meta.end_ms, 780);

    // ---- mp4 crate 读回：段置顶 blob（fMP4 段独立成文件语义）----
    for (i, seg) in meta.segments.iter().enumerate() {
        let mut blob = std::fs::read(session_dir.join(&seg.file)).expect("seg bytes");
        blob.extend_from_slice(&init);
        let size = blob.len() as u64;
        let reader =
            mp4::Mp4Reader::read_header(std::io::Cursor::new(blob), size).expect("mp4 parse");
        // 每段：视频 5 帧（40ms）+ 音频 10 帧（20ms）
        assert_eq!(reader.sample_count(video_id).expect("vc"), 5, "seg{i}");
        assert_eq!(reader.sample_count(audio_id).expect("ac"), 10, "seg{i}");
        let vtraf = reader
            .moofs[0]
            .trafs
            .iter()
            .find(|t| t.tfhd.track_id == video_id)
            .expect("v traf");
        // tfdt 基准 = 段起点（0/200/400/600）
        assert_eq!(
            vtraf.tfdt.as_ref().expect("tfdt").base_media_decode_time,
            (i as u64) * 200
        );
        // 段首样本为关键帧（sync sample flags 0x02000000）
        assert_eq!(
            vtraf.trun.as_ref().expect("trun").sample_flags[0],
            0x0200_0000
        );
        assert_eq!(
            vtraf.trun.as_ref().expect("trun").sample_durations,
            vec![40u32; 5]
        );
    }

    // ---- on_record 事件序列：3 个段闭合 + 1 个收尾 ----
    let events = log.lock().unwrap_or_else(|p| p.into_inner()).clone();
    assert_eq!(events.len(), 4);
    for (i, ev) in events.iter().enumerate() {
        assert_eq!(ev.finished, i == 3, "仅末事件 finished");
        assert_eq!(ev.start_ms, (i as u64) * 200);
        assert_eq!(ev.duration_ms, 200);
        assert!(ev.file.exists(), "事件路径已落盘");
        assert!(ev.bytes > 0);
    }

    // VodSource.sessions 扫描：按 meta.path 归属
    let sessions = source.sessions("live/s1").expect("sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].meta, meta);
}

// ============================================================
// 3. VodEndpointHandler：/list /get /hls + 回落与错误路径
// ============================================================
#[tokio::test]
async fn endpoint_list_get_hls() {
    let root = TempRoot::new("endpoint");
    let source = VodSource::local_fs(root.path());

    // --- 造两份录像：segment 型 live/s1 + session 型 live/s2 ---
    record_segment_fixture(&source, "live/s1").await;
    record_session_fixture(&source, "live/s2").await;

    let handler = VodEndpointHandler::new(source.clone(), "/vod");

    // ---- /list：timespans JSON 形态 ----
    let res = call(
        &handler,
        request("/vod/list", &[("path", "live/s1")]),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.get_header("Content-Type"), Some("application/json"));
    assert_eq!(res.get_header("Access-Control-Allow-Origin"), Some("*"));
    let body = body_bytes(&res);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let spans = json["timespans"].as_array().expect("timespans array");
    assert_eq!(spans.len(), 1);
    let s0 = &spans[0];
    assert_eq!(s0["path"], "live/s1");
    assert!(s0["finished"].as_bool().expect("finished"));
    assert_eq!(s0["start_ms"], 0);
    assert_eq!(s0["end_ms"], 780);
    assert_eq!(s0["segments"].as_array().expect("segments").len(), 4);
    let session_rel = s0["session"].as_str().expect("session rel").to_string();
    assert!(session_rel.starts_with("live/s1/"), "session 目录形如 live/s1/{{date}}");
    assert_eq!(session_rel.split('/').count(), 3, "{{app}}/{{stream}}/{{date}} 三层");

    // list 窗口过滤：窗口在录像之外 → 空
    let res = call(
        &handler,
        request(
            "/vod/list",
            &[("path", "live/s1"), ("start", "1000"), ("end", "2000")],
        ),
    )
    .await;
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(&res)).expect("json");
    assert_eq!(json["timespans"].as_array().expect("arr").len(), 0, "窗口外无区间");
    // list 窗口过滤：相交保留
    let res = call(
        &handler,
        request(
            "/vod/list",
            &[("path", "live/s1"), ("start", "700"), ("end", "800")],
        ),
    )
    .await;
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(&res)).expect("json");
    assert_eq!(json["timespans"].as_array().expect("arr").len(), 1, "相交保留");

    // 多流隔离：live/s2 的 list 只含 session 型条目
    let res = call(&handler, request("/vod/list", &[("path", "live/s2")])).await;
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(&res)).expect("json");
    let spans = json["timespans"].as_array().expect("arr");
    assert_eq!(spans.len(), 1);
    assert!(spans[0]["init_file"].is_null(), "session 型无 init_file");

    // ---- /get：segment 型窗口裁剪（init + 相交段按序拼接）----
    let seg_meta = source.sessions("live/s1").expect("sessions").remove(0).meta;
    let init_bytes = std::fs::read(
        root.path()
            .join(&session_rel)
            .join(seg_meta.init_file.as_ref().expect("init")),
    )
    .expect("init");
    let seg0 = std::fs::read(root.path().join(&session_rel).join(&seg_meta.segments[0].file))
        .expect("seg0");
    let seg1 = std::fs::read(root.path().join(&session_rel).join(&seg_meta.segments[1].file))
        .expect("seg1");
    let seg2 = std::fs::read(root.path().join(&session_rel).join(&seg_meta.segments[2].file))
        .expect("seg2");

    // 窗口 [0,200)：恰 init + seg0
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/s1"), ("start", "0"), ("duration", "200")],
        ),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.get_header("Content-Type"), Some("video/mp4"));
    let mut expect = init_bytes.clone();
    expect.extend_from_slice(&seg0);
    assert_eq!(body_bytes(&res), expect, "窗口 [0,200) = init + seg0");

    // 窗口 [200,600)：init + seg1 + seg2（端点相接的段不混入）
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/s1"), ("start", "200"), ("duration", "400")],
        ),
    )
    .await;
    let mut expect = init_bytes.clone();
    expect.extend_from_slice(&seg1);
    expect.extend_from_slice(&seg2);
    assert_eq!(body_bytes(&res), expect, "窗口 [200,600) = init + seg1 + seg2");

    // 完整窗口：init + 全部段（可进 <video> 的连续 fMP4）
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/s1"), ("start", "0"), ("duration", "10000")],
        ),
    )
    .await;
    let full = body_bytes(&res);
    let size = full.len() as u64;
    let reader = mp4::Mp4Reader::read_header(std::io::Cursor::new(full), size)
        .expect("拼接结果可被 mp4 crate 整体解析");
    assert_eq!(reader.sample_count(1).expect("vc"), 20, "全量视频帧");
    assert_eq!(reader.sample_count(2).expect("ac"), 40, "全量音频帧");

    // ---- /get：session 型整文件返回（字节与落盘一致）----
    let s2_session = source.sessions("live/s2").expect("sessions").remove(0);
    let s2_meta = s2_session.meta.clone();
    let s2_bytes = std::fs::read(s2_session.dir.join(&s2_meta.segments[0].file)).expect("s2 file");
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/s2"), ("start", "0"), ("duration", "10000")],
        ),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(body_bytes(&res), s2_bytes, "session 型 get = 完整文件字节");

    // ---- /hls：playlist 合规 ----
    let res = call(
        &handler,
        request("/vod/hls", &[("session", session_rel.as_str())]),
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(
        res.get_header("Content-Type"),
        Some("application/vnd.apple.mpegurl")
    );
    let text = String::from_utf8(body_bytes(&res)).expect("m3u8 utf8");
    assert!(text.starts_with("#EXTM3U\n"));
    assert!(text.contains("#EXT-X-VERSION:7\n"));
    assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
    assert!(text.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
    assert!(text.contains(&format!(
        "#EXT-X-MAP:URI=\"{}\"\n",
        seg_meta.init_file.as_ref().expect("init")
    )));
    assert!(text.contains("#EXT-X-ENDLIST\n"));
    // 段 URI 与实际文件一一对应
    for seg in &seg_meta.segments {
        assert!(text.contains(&format!("#EXTINF:0.200,\n{}\n", seg.file)));
        assert!(root.path().join(&session_rel).join(&seg.file).exists());
    }
    // 与 meta.hls_playlist() 直出一致
    assert_eq!(text, seg_meta.hls_playlist());

    // ---- 回落与错误路径 ----
    let mut req = request("/vod/other", &[]);
    assert!(handler.handle_request(&mut req).await.is_none(), "未知路由回落");
    let mut req = request("/vodx/list", &[("path", "live/s1")]);
    assert!(handler.handle_request(&mut req).await.is_none(), "前缀相似不误吞");
    let mut req = {
        let mut r = request("/vod/list", &[]);
        r.method = HttpMethod::POST;
        r
    };
    assert!(handler.handle_request(&mut req).await.is_none(), "非 GET 回落");

    let res = call(&handler, request("/vod/list", &[])).await;
    assert_eq!(res.http_code, 400, "缺 path → 400");
    let res = call(
        &handler,
        request("/vod/get", &[("path", "live/s1"), ("start", "0")]),
    )
    .await;
    assert_eq!(res.http_code, 400, "缺 duration → 400");
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/none"), ("start", "0"), ("duration", "100")],
        ),
    )
    .await;
    assert_eq!(res.http_code, 404, "无录像 → 404");
    let res = call(&handler, request("/vod/hls", &[])).await;
    assert_eq!(res.http_code, 400, "缺 session → 400");
    let res = call(&handler, request("/vod/hls", &[("session", "live/none/x")])).await;
    assert_eq!(res.http_code, 404, "未知 session → 404");
    // 路径穿越拒绝
    let res = call(
        &handler,
        request("/vod/hls", &[("session", "../../etc")]),
    )
    .await;
    assert_eq!(res.http_code, 404, "穿越路径不命中");
}

// ============================================================
// 4. HLS-VOD playlist 直出（session 型形态）
// ============================================================
#[tokio::test]
async fn hls_vod_playlist_session_type() {
    let root = TempRoot::new("hls_session");
    let source = VodSource::local_fs(root.path());
    record_session_fixture(&source, "live/s1").await;
    let rec = source.sessions("live/s1").expect("sessions").remove(0);
    let text = rec.meta.hls_playlist();
    assert!(text.starts_with("#EXTM3U\n"));
    assert!(text.contains("#EXT-X-VERSION:7\n"));
    assert!(text.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
    assert!(!text.contains("EXT-X-MAP"), "session 型无独立 init 段");
    assert!(text.contains("#EXT-X-ENDLIST\n"));
    assert!(text.contains(&format!("#EXTINF:0.780,\n{}\n", rec.meta.segments[0].file)));
}

// ============================================================
// 4. with_auth：可选鉴权钩子（拒绝 403/410、放行参数透传、回落不耗鉴权）
// ============================================================
#[tokio::test]
async fn endpoint_with_auth_rejects_and_passes() {
    let root = TempRoot::new("endpoint_auth");
    let source = VodSource::local_fs(root.path());
    record_segment_fixture(&source, "live/s1").await;

    // ---- 拒绝：forbidden → 403 + reason 文本（path 取请求 path 参数）----
    let handler = VodEndpointHandler::with_auth(
        source.clone(),
        "/vod",
        Arc::new(|mreq| {
            Box::pin(async move {
                Err(AuthReject::forbidden(format!("no token for {}", mreq.path)))
            })
        }),
    );
    let res = call(&handler, request("/vod/list", &[("path", "live/s1")])).await;
    assert_eq!(res.http_code, 403);
    assert_eq!(
        String::from_utf8_lossy(&body_bytes(&res)),
        "no token for live/s1"
    );

    // ---- 过期：expired → 410 ----
    let handler = VodEndpointHandler::with_auth(
        source.clone(),
        "/vod",
        Arc::new(|_mreq| Box::pin(async move { Err(AuthReject::expired("url expired")) })),
    );
    let res = call(
        &handler,
        request(
            "/vod/get",
            &[("path", "live/s1"), ("start", "0"), ("duration", "200")],
        ),
    )
    .await;
    assert_eq!(res.http_code, 410);
    assert_eq!(String::from_utf8_lossy(&body_bytes(&res)), "url expired");

    // ---- 放行：200 + 钩子收到的 MediaRequest 形态（play/Vod、path、
    // url_params 全量透传、remote_addr）----
    let seen: Arc<Mutex<Vec<potato::media::MediaRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_hook = Arc::clone(&seen);
    let handler = VodEndpointHandler::with_auth(
        source.clone(),
        "/vod",
        Arc::new(move |mreq| {
            let seen_hook = Arc::clone(&seen_hook);
            Box::pin(async move {
                seen_hook
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(mreq);
                Ok(())
            })
        }),
    );
    let res = call(
        &handler,
        request("/vod/list", &[("path", "live/s1"), ("token", "abc")]),
    )
    .await;
    assert_eq!(res.http_code, 200, "放行后正常出 timespans");
    let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(seen.len(), 1);
    let mreq = &seen[0];
    assert_eq!(mreq.action, MediaAction::Play);
    assert_eq!(mreq.protocol, MediaProtocol::Vod);
    assert_eq!(mreq.path, "live/s1");
    assert_eq!(
        mreq.url_params.get("path").map(String::as_str),
        Some("live/s1")
    );
    assert_eq!(mreq.url_params.get("token").map(String::as_str), Some("abc"));
    assert_eq!(
        mreq.remote_addr,
        Some("127.0.0.1:24500".parse().expect("addr"))
    );
}

#[tokio::test]
async fn endpoint_with_auth_skipped_on_fallthrough() {
    let root = TempRoot::new("endpoint_auth_fallthrough");
    let source = VodSource::local_fs(root.path());
    let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&denied);
    let handler = VodEndpointHandler::with_auth(
        source,
        "/vod",
        Arc::new(move |_mreq| {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move { Err(AuthReject::forbidden("denied")) })
        }),
    );

    // 非 GET / 未知路由 / 挂载外：回落 None，鉴权未被调用
    let mut req = request("/vod/other", &[]);
    req.method = HttpMethod::POST;
    assert!(
        handler.handle_request(&mut req).await.is_none(),
        "非 GET 回落"
    );
    let mut req = request("/vod/other", &[]);
    assert!(
        handler.handle_request(&mut req).await.is_none(),
        "未知路由回落"
    );
    let mut req = request("/vodx/list", &[]);
    assert!(
        handler.handle_request(&mut req).await.is_none(),
        "挂载外回落"
    );
    assert!(
        !denied.load(std::sync::atomic::Ordering::Relaxed),
        "回落路径不消耗鉴权"
    );

    // 已知路由仍走鉴权：拒绝按 status 透出
    let res = call(&handler, request("/vod/hls", &[("session", "x")])).await;
    assert_eq!(res.http_code, 403);
}

// ============================================================
// 录像 fixture（端点测试用；断言本体在前两个用例）
// ============================================================

/// segment 型录像一份（live/{stream}，200ms 切）
async fn record_segment_fixture(source: &VodSource, stream_path: &str) {
    let hub = MediaHub::new();
    let publisher = hub
        .publish(&potato::media::MediaRequest::publish(
            stream_path,
            MediaProtocol::Rtmp,
        ))
        .await
        .expect("publish ok");
    let video_id = publisher.add_track(h264_config()).await;
    let audio_id = publisher.add_track(aac_config()).await;
    let job = Recorder::start(&hub, stream_path, source, RecordConfig::segment(0.2))
        .await
        .expect("recorder start");
    push_stream(&publisher, video_id, audio_id).await;
    drop(publisher);
    timeout(Duration::from_secs(10), job.finish())
        .await
        .expect("finish timeout")
        .expect("finish ok");
}

/// session 型录像一份（live/{stream}）
async fn record_session_fixture(source: &VodSource, stream_path: &str) {
    let hub = MediaHub::new();
    let publisher = hub
        .publish(&potato::media::MediaRequest::publish(
            stream_path,
            MediaProtocol::Rtmp,
        ))
        .await
        .expect("publish ok");
    let video_id = publisher.add_track(h264_config()).await;
    let audio_id = publisher.add_track(aac_config()).await;
    let job = Recorder::start(&hub, stream_path, source, RecordConfig::session())
        .await
        .expect("recorder start");
    push_stream(&publisher, video_id, audio_id).await;
    drop(publisher);
    timeout(Duration::from_secs(10), job.finish())
        .await
        .expect("finish timeout")
        .expect("finish ok");
}
