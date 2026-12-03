#![cfg(feature = "hls")]
//! HLS 拉流客户端集成测试：本地裸 TcpListener 手写最小 HTTP 服务伺服预置
//! m3u8 与伪 TS segment（字节随意非真 TS），覆盖：
//! 1. VOD 顺序下载（含 BYTERANGE 单条，Range 头与切片校验、ENDLIST 后结束）
//! 2. master playlist 缺省选带宽最高 variant 与 with_variant_selector 自定义
//! 3. LIVE 滚动窗口：服务端两轮 playlist 内容递进，Media Sequence 去重
//!    （重叠段不重复产出）与新 segment 产出
//! 4. segments() 快照字段（url/duration/sequence/是否加密，含 EXT-X-KEY
//!    继承与 METHOD=NONE 清密）
//! 5. get_streaming() 字节流总长 = 全部 segment 之和
//!
//! 端口全部取自 29400..32768（<32768 约束），bind 冲突自动顺延。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use potato::client::hls::{HlsClient, VariantInfo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// 通用助手
// ---------------------------------------------------------------------------

/// 在 29400..32768 内取一个空闲端口绑定（bind 原子探测，冲突自动顺延）
async fn bind_listener() -> anyhow::Result<TcpListener> {
    for port in 29400..32768u16 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            return Ok(listener);
        }
    }
    anyhow::bail!("no free port in 29400..32768")
}

struct RawReq {
    request_line: String,
    headers: Vec<(String, String)>,
}

fn req_path(req: &RawReq) -> String {
    req.request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string()
}

fn req_header<'a>(req: &'a RawReq, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 读一个完整 GET 请求（头区；测试服务只收无 body 请求）
async fn read_raw_request(stream: &mut TcpStream) -> anyhow::Result<RawReq> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("peer closed before request head completed");
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(RawReq {
        request_line,
        headers,
    })
}

/// 完整响应（自动补 Content-Length）
fn resp(status_line: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!("{status_line}\r\n").into_bytes();
    out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

fn ok(body: &[u8]) -> Vec<u8> {
    resp("HTTP/1.1 200 OK", body)
}

fn not_found() -> Vec<u8> {
    resp("HTTP/1.1 404 Not Found", b"missing")
}

/// accept 循环：共服务 total_requests 个请求（30s 兜底防挂死）；连接内
/// 首请求无限等、keep-alive 后续请求等 2.5s（覆盖 LIVE reload 间隔的
/// 连接复用窗口）后断开（客户端重连即可）
async fn serve_requests(
    listener: TcpListener,
    total_requests: usize,
    mut handle: impl FnMut(RawReq) -> Vec<u8>,
) {
    let started = std::time::Instant::now();
    let mut served = 0usize;
    while served < total_requests && started.elapsed() < Duration::from_secs(30) {
        let Ok((mut stream, _)) = listener.accept().await else {
            break;
        };
        let mut first_on_conn = true;
        loop {
            let read_fut = read_raw_request(&mut stream);
            let outcome = if first_on_conn {
                Some(read_fut.await)
            } else {
                tokio::time::timeout(Duration::from_millis(2500), read_fut)
                    .await
                    .ok()
            };
            first_on_conn = false;
            let req = match outcome {
                Some(Ok(req)) => req,
                _ => break,
            };
            let out = handle(req);
            if stream.write_all(&out).await.is_err() {
                break;
            }
            let _ = stream.flush().await;
            served += 1;
            if served >= total_requests {
                break;
            }
        }
    }
}

/// 伪 TS segment 字节：按名字生成确定性内容（非真 TS，仅验字节流）
fn seg_body(name: &str, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| name.len() as u8 ^ (i as u8).wrapping_mul(31))
        .collect()
}

/// "bytes=start-end" 解析
fn parse_range(value: &str) -> Option<(u64, u64)> {
    let rest = value.strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

// ---------------------------------------------------------------------------
// 1. VOD 顺序下载（含 BYTERANGE 单条）
// ---------------------------------------------------------------------------

const VOD_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:5.0,title-a
seg0.ts
#EXTINF:6.0,
#EXT-X-BYTERANGE:400@200
big.bin
#EXTINF:2.5,title-c
#EXT-X-DISCONTINUITY
seg2.ts
#EXT-X-ENDLIST
";

#[tokio::test]
async fn vod_downloads_segments_in_order_with_byterange() -> anyhow::Result<()> {
    let listener = bind_listener().await?;
    let port = listener.local_addr()?.port();
    let big_bin = seg_body("big", 1024);
    // 闭包 move 走原始副本，断言侧留独立对照
    let big_bin_expected = big_bin.clone();
    let ranges_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let ranges_in_server = ranges_seen.clone();
    let server = tokio::spawn(serve_requests(listener, 4, move |req| {
        if let Some(range) = req_header(&req, "Range") {
            ranges_in_server.lock().unwrap().push(range.to_string());
        }
        match req_path(&req).as_str() {
            "/vod.m3u8" => ok(VOD_PLAYLIST.as_bytes()),
            "/seg0.ts" => ok(&seg_body("seg0", 300)),
            "/seg2.ts" => ok(&seg_body("seg2", 200)),
            "/big.bin" => match req_header(&req, "Range").and_then(parse_range) {
                Some((start, end)) => {
                    let slice = &big_bin[start as usize..=(end as usize).min(big_bin.len() - 1)];
                    resp("HTTP/1.1 206 Partial Content", slice)
                }
                None => ok(&big_bin),
            },
            _ => not_found(),
        }
    }));

    let mut session = HlsClient::new(format!("http://127.0.0.1:{port}/vod.m3u8"))?
        .start()
        .await?;
    assert!(!session.is_live());
    assert!(session.playlist_url().ends_with("/vod.m3u8"));

    let s0 = session.next_segment().await.expect("seg0");
    assert!(s0.url.ends_with("/seg0.ts"));
    assert_eq!(s0.duration_secs, 5.0);
    assert_eq!(s0.title.as_deref(), Some("title-a"));
    assert!(!s0.discontinuity);
    assert!(s0.byte_range.is_none());
    assert!(s0.key.is_none());
    assert_eq!(s0.data, seg_body("seg0", 300));

    let s1 = session.next_segment().await.expect("big.bin slice");
    assert!(s1.url.ends_with("/big.bin"));
    assert_eq!(s1.byte_range, Some((200, 400)));
    assert_eq!(s1.title, None);
    assert_eq!(s1.data, big_bin_expected[200..600].to_vec());

    let s2 = session.next_segment().await.expect("seg2");
    assert!(s2.url.ends_with("/seg2.ts"));
    assert!(s2.discontinuity);
    assert_eq!(s2.duration_secs, 2.5);
    assert_eq!(s2.title.as_deref(), Some("title-c"));
    assert_eq!(s2.data, seg_body("seg2", 200));

    // ENDLIST：播完即结束
    assert!(session.next_segment().await.is_none());

    // BYTERANGE 按区间头请求（offset=200, length=400 -> 200-599）
    assert_eq!(
        ranges_seen.lock().unwrap().as_slice(),
        ["bytes=200-599"]
    );
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. master playlist：缺省选带宽最高 / 自定义钩子
// ---------------------------------------------------------------------------

const MASTER_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:BANDWIDTH=500000,CODECS=\"avc1\"
media_lo.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"avc1.4d001f\",RESOLUTION=1280x720
media_hi.m3u8
";

const MEDIA_HI_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:4.0,
hi_0.ts
#EXTINF:4.0,
hi_1.ts
#EXT-X-ENDLIST
";

const MEDIA_LO_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:4.0,
lo_0.ts
#EXTINF:4.0,
lo_1.ts
#EXT-X-ENDLIST
";

#[tokio::test]
async fn master_playlist_variant_selection() -> anyhow::Result<()> {
    let listener = bind_listener().await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(serve_requests(listener, 8, move |req| {
        match req_path(&req).as_str() {
            "/master.m3u8" => ok(MASTER_PLAYLIST.as_bytes()),
            "/media_hi.m3u8" => ok(MEDIA_HI_PLAYLIST.as_bytes()),
            "/media_lo.m3u8" => ok(MEDIA_LO_PLAYLIST.as_bytes()),
            "/hi_0.ts" => ok(&seg_body("hi_0", 700)),
            "/hi_1.ts" => ok(&seg_body("hi_1", 900)),
            "/lo_0.ts" => ok(&seg_body("lo_0", 110)),
            "/lo_1.ts" => ok(&seg_body("lo_1", 130)),
            _ => not_found(),
        }
    }));

    // 缺省：选带宽最高的 hi 变体
    let mut session = HlsClient::new(format!("http://127.0.0.1:{port}/master.m3u8"))?
        .start()
        .await?;
    assert!(session.playlist_url().ends_with("/media_hi.m3u8"));
    let hi0 = session.next_segment().await.expect("hi_0");
    assert!(hi0.url.ends_with("/hi_0.ts"));
    assert_eq!(hi0.data, seg_body("hi_0", 700));
    let hi1 = session.next_segment().await.expect("hi_1");
    assert_eq!(hi1.data, seg_body("hi_1", 900));
    assert!(session.next_segment().await.is_none());

    // 自定义钩子：强制选 lo 变体（钩子内顺带校验 VariantInfo 字段）
    let selector = Arc::new(|infos: &[VariantInfo]| {
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].bandwidth, 500_000);
        assert_eq!(infos[1].bandwidth, 2_000_000);
        assert_eq!(infos[1].average_bandwidth, None);
        assert_eq!(infos[0].codecs.as_deref(), Some("avc1"));
        assert_eq!(infos[1].resolution.as_deref(), Some("1280x720"));
        assert!(infos[0].url.ends_with("/media_lo.m3u8"));
        0
    });
    let mut session = HlsClient::new(format!("http://127.0.0.1:{port}/master.m3u8"))?
        .with_variant_selector(selector)
        .start()
        .await?;
    assert!(session.playlist_url().ends_with("/media_lo.m3u8"));
    let lo0 = session.next_segment().await.expect("lo_0");
    assert!(lo0.url.ends_with("/lo_0.ts"));
    assert_eq!(lo0.data, seg_body("lo_0", 110));
    assert!(session.next_segment().await.is_some());
    assert!(session.next_segment().await.is_none());

    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. LIVE 滚动窗口：Media Sequence 去重
// ---------------------------------------------------------------------------

const LIVE_GEN1: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:1
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:1.0,
a0.ts
#EXTINF:1.0,
a1.ts
";

const LIVE_GEN2: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:1
#EXT-X-MEDIA-SEQUENCE:1
#EXTINF:1.0,
a1.ts
#EXTINF:1.0,
a2.ts
#EXT-X-ENDLIST
";

#[tokio::test]
async fn live_follows_rolling_window_with_sequence_dedup() -> anyhow::Result<()> {
    let listener = bind_listener().await?;
    let port = listener.local_addr()?.port();
    let playlist_hits = Arc::new(AtomicUsize::new(0));
    let hits_in_server = playlist_hits.clone();
    let server = tokio::spawn(serve_requests(listener, 5, move |req| {
        match req_path(&req).as_str() {
            "/live.m3u8" => {
                let generation = hits_in_server.fetch_add(1, Ordering::SeqCst);
                if generation == 0 {
                    ok(LIVE_GEN1.as_bytes())
                } else {
                    ok(LIVE_GEN2.as_bytes())
                }
            }
            "/a0.ts" => ok(&seg_body("a0", 64)),
            "/a1.ts" => ok(&seg_body("a1", 96)),
            "/a2.ts" => ok(&seg_body("a2", 128)),
            _ => not_found(),
        }
    }));

    let mut session = HlsClient::new(format!("http://127.0.0.1:{port}/live.m3u8"))?
        .start()
        .await?;
    assert!(session.is_live());

    let mut names = Vec::new();
    let mut datas = Vec::new();
    while let Some(segment) = session.next_segment().await {
        names.push(segment.url.rsplit('/').next().unwrap().to_string());
        datas.push(segment.data);
    }
    // 两轮窗口重叠段 a1 只产出一次（Media Sequence 去重），新段 a2 跟进
    assert_eq!(names, ["a0.ts", "a1.ts", "a2.ts"]);
    assert_eq!(datas[0], seg_body("a0", 64));
    assert_eq!(datas[1], seg_body("a1", 96));
    assert_eq!(datas[2], seg_body("a2", 128));
    // playlist 拉了两轮（gen1 -> reload -> gen2），reload 出现 ENDLIST 后
    // 会话转为收尾，不再发起第三次 playlist 请求
    assert_eq!(playlist_hits.load(Ordering::SeqCst), 2);
    assert!(!session.is_live());

    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. segments() 快照（含 EXT-X-KEY 继承与 METHOD=NONE 清密）
// ---------------------------------------------------------------------------

const ENC_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k1\",IV=0x1234abcd
#EXTINF:4.0,
e0.ts
#EXTINF:4.0,
e1.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4.0,
e2.ts
#EXT-X-ENDLIST
";

#[tokio::test]
async fn segments_snapshot_reports_fields_and_key_inheritance() -> anyhow::Result<()> {
    let listener = bind_listener().await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(serve_requests(listener, 5, move |req| {
        match req_path(&req).as_str() {
            "/enc.m3u8" => ok(ENC_PLAYLIST.as_bytes()),
            "/e0.ts" => ok(&seg_body("e0", 40)),
            "/e1.ts" => ok(&seg_body("e1", 41)),
            "/e2.ts" => ok(&seg_body("e2", 42)),
            _ => not_found(),
        }
    }));

    let mut session = HlsClient::new(format!("http://127.0.0.1:{port}/enc.m3u8"))?
        .start()
        .await?;
    let metas = session.segments().await?;
    assert_eq!(metas.len(), 3);
    assert!(metas[0].url.ends_with("/e0.ts"));
    assert!(metas[1].url.ends_with("/e1.ts"));
    assert!(metas[2].url.ends_with("/e2.ts"));
    assert_eq!(metas[0].duration_secs, 4.0);
    assert_eq!(metas[1].duration_secs, 4.0);
    assert_eq!(metas[2].duration_secs, 4.0);
    // 全局媒体序号 = EXT-X-MEDIA-SEQUENCE(7) + 段内偏移
    assert_eq!(metas[0].sequence, 7);
    assert_eq!(metas[1].sequence, 8);
    assert_eq!(metas[2].sequence, 9);
    // RFC key 继承：e0 显式 AES-128，e1 隐式继承，e2 被 METHOD=NONE 清密
    assert!(metas[0].encrypted);
    assert!(metas[1].encrypted);
    assert!(!metas[2].encrypted);

    // next_segment 侧 key 元信息透传同口径
    let s0 = session.next_segment().await.expect("e0");
    let key0 = s0.key.as_ref().expect("aes key passthrough");
    assert_eq!(key0.method, "AES-128");
    assert_eq!(key0.uri.as_deref(), Some("keys/k1"));
    assert_eq!(key0.iv.as_deref(), Some("0x1234abcd"));
    let s1 = session.next_segment().await.expect("e1");
    assert_eq!(s1.key, s0.key);
    let s2 = session.next_segment().await.expect("e2");
    assert!(s2.key.is_none());
    assert!(session.next_segment().await.is_none());

    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. get_streaming：字节流总长 = 全部 segment 之和
// ---------------------------------------------------------------------------

const STREAM_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TARGETDURATION:3
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:3.0,
s0.ts
#EXTINF:3.0,
s1.ts
#EXTINF:3.0,
s2.ts
#EXT-X-ENDLIST
";

#[tokio::test]
async fn get_streaming_concatenates_all_segment_bytes() -> anyhow::Result<()> {
    let listener = bind_listener().await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(serve_requests(listener, 4, move |req| {
        match req_path(&req).as_str() {
            "/stream.m3u8" => ok(STREAM_PLAYLIST.as_bytes()),
            "/s0.ts" => ok(&seg_body("s0", 100)),
            "/s1.ts" => ok(&seg_body("s1", 200)),
            "/s2.ts" => ok(&seg_body("s2", 300)),
            _ => not_found(),
        }
    }));

    let session = HlsClient::new(format!("http://127.0.0.1:{port}/stream.m3u8"))?
        .start()
        .await?;
    let mut rx = session.get_streaming().await?;
    let mut all = Vec::new();
    while let Some(chunk) = rx.recv().await {
        all.extend_from_slice(&chunk);
    }
    let expected = [
        seg_body("s0", 100),
        seg_body("s1", 200),
        seg_body("s2", 300),
    ]
    .concat();
    assert_eq!(all.len(), 600);
    assert_eq!(all, expected);

    server.await.unwrap();
    Ok(())
}
