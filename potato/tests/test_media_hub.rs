//! 媒体总线（进程单例）集成测试：发布/订阅往返、GOP replay、慢订阅者
//! 断开、鉴权钩子（随 push! 参数流级标注）、URL 签名组合、on_publish
//! webhook、踢流与流信息统计、断连续推。
//!
//! 同步纪律：不用 sleep 轮询——订阅者收包靠 recv 阻塞语义、状态断言靠
//! 总线操作自带的 sweep 惰性清理；确需等待的仅 wait_tracks（内部小步轮
//! 询 + 总超时）。端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口
//! 守卫要求）；并行用例按唯一 path 前缀隔离（进程单例总线）。
#![cfg(feature = "std")]
#![cfg(feature = "media")]

use std::collections::HashMap;
use std::time::Duration;

use potato::media::{
    AuthReject, Codec, CodecConfig, MediaPacket, MediaProtocol, MediaRequest, TrackKind,
    sign_url, verify_url,
};

/// 测试用 H264 解码配置（build_avcc 的常见 baseline SPS/PPS 样例）
const SPS: &[u8] = &[
    0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x6C, 0x06, 0x28, 0x20, 0x60,
    0x3C, 0x50, 0x03, 0x60, 0x16, 0x70, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x32, 0x0F, 0x16, 0x2D, 0x96,
];
const PPS: &[u8] = &[0x68, 0xEB, 0xEC, 0xB2, 0x2C];

/// 构造视频包（payload 首字节为序号指纹）
fn vpkt(track_id: u32, ts: u64, key: bool, tag: u8) -> MediaPacket {
    MediaPacket {
        track_id,
        timestamp_ms: ts,
        keyframe: key,
        payload: vec![tag],
    }
}

/// 注册 H264 视频轨
async fn add_video_track(pub_handle: &potato::media::Publisher) -> u32 {
    pub_handle
        .add_track(CodecConfig {
            kind: TrackKind::Video,
            codec: Codec::H264,
            config: potato::media::build_avcc(SPS, PPS),
        })
        .await
}

// ============================================================
// 1. 发布 → 订阅往返（含 tracks() 元信息可见）
// ============================================================
#[tokio::test]
async fn publish_subscribe_roundtrip() {
    let pub_handle = potato::push!("live/rt-test", gop_cache = "false")
        .await
        .expect("push ok");
    let track_id = add_video_track(&pub_handle).await;
    assert_eq!(pub_handle.path(), "live/rt-test");

    let sub = potato::media::subscribe(&MediaRequest::play("live/rt-test", MediaProtocol::HttpFlv))
        .await
        .expect("subscribe ok");
    assert_eq!(sub.path(), "live/rt-test");
    let mut sub = sub;
    // 轨道表元信息可见
    let tracks = sub.tracks();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].track_id, track_id);
    assert_eq!(tracks[0].kind, TrackKind::Video);
    assert_eq!(tracks[0].codec, Codec::H264);
    assert!(!tracks[0].config.is_empty());

    // 关键帧 + 后续包按序到达
    pub_handle.send(vpkt(track_id, 0, true, 10)).await;
    pub_handle.send(vpkt(track_id, 33, false, 11)).await;
    let p1 = sub.recv().await.expect("first packet");
    assert!(p1.keyframe && p1.payload[0] == 10 && p1.timestamp_ms == 0);
    let p2 = sub.recv().await.expect("second packet");
    assert!(!p2.keyframe && p2.payload[0] == 11);

    // 默认（窗口 0）发布者下线 → 订阅者通道关闭
    drop(pub_handle);
    assert!(sub.recv().await.is_none());
}

// ============================================================
// 2. GOP replay：推满 2500 帧上限触发整 GOP 淘汰，新订阅者首包为
//    存活 GOP 的关键帧
// ============================================================
#[tokio::test]
async fn gop_replay_starts_at_latest_keyframe() {
    // 上限 2500 帧（内部默认）：GOP1 = K+1249 帧，GOP2 = K+1252 帧
    // ——GOP2 的第 1252 帧入队后总数超限，GOP1 整段淘汰
    let pub_handle = potato::push!("live/rt-gop").await.expect("push ok");
    let track_id = add_video_track(&pub_handle).await;
    // GOP1：K1 + 1249 个 P 帧
    pub_handle.send(vpkt(track_id, 1, true, 1)).await;
    for tag in 2u16..=1250 {
        pub_handle
            .send(vpkt(track_id, u64::from(tag), false, tag as u8))
            .await;
    }
    // GOP2：K1251 + 1252 个 P 帧（最后一批触发 GOP1 淘汰）
    pub_handle.send(vpkt(track_id, 1251, true, 5)).await;
    for i in 0..1252u32 {
        let tag = (6u64 + u64::from(i % 250)) as u8;
        pub_handle.send(vpkt(track_id, 1252 + u64::from(i), false, tag)).await;
    }
    // 订阅（发布者存活时）：整段回放缓存（GOP2 全部 1253 帧）同步入通道
    let mut sub = potato::media::subscribe(&MediaRequest::play("live/rt-gop", MediaProtocol::Hls))
        .await
        .expect("subscribe ok");
    let first = sub.recv().await.expect("replayed first packet");
    assert!(first.keyframe);
    // 发布者下线（默认窗口 0）：订阅者耗尽通道内回放段后 recv → None
    drop(pub_handle);
    let mut replayed = 1usize;
    while sub.recv().await.is_some() {
        replayed += 1;
    }
    assert_eq!(replayed, 1253, "replay covers exactly the surviving GOP");
}

// ============================================================
// 3. 慢订阅者被断开（不消费、灌满 4096+ 包后 recv 最终 None）
// ============================================================
#[tokio::test]
async fn slow_subscriber_disconnected() {
    let pub_handle = potato::push!("live/rt-slow").await.expect("push ok");
    let track_id = add_video_track(&pub_handle).await;
    // 关键帧先进缓存，慢订阅者订阅时被灌 1 帧
    pub_handle.send(vpkt(track_id, 0, true, 0)).await;
    let mut slow =
        potato::media::subscribe(&MediaRequest::play("live/rt-slow", MediaProtocol::HttpFlv))
            .await
            .expect("subscribe ok");

    // 订阅时通道占 1（关键帧），此后灌 4200 包：前 4095 个入通道，
    // 第 4096 个 try_send 失败 → 订阅者被断开
    for i in 1u8..=200 {
        for _ in 0..21 {
            pub_handle.send(vpkt(track_id, u64::from(i), false, i)).await;
        }
    }
    // 消费完通道内 4096 包后应得到 None（断开）
    let mut consumed = 0usize;
    while slow.recv().await.is_some() {
        consumed += 1;
    }
    assert_eq!(consumed, 4096, "slow subscriber should drain then disconnect");
}

// ============================================================
// 4. publish_auth / play_auth（push! 参数流级标注）拒绝 → Err 且 status 正确
// ============================================================
#[tokio::test]
async fn auth_hooks_reject_and_accept() {
    // publish 拒绝：403
    let err = match potato::push!("live/rt-deny", publish_auth = |req: potato::media::MediaRequest| {
        let allowed = req.app == "open";
        async move {
            if allowed {
                Ok(())
            } else {
                Err(AuthReject::forbidden("publish denied"))
            }
        }
    })
    .await
    {
        Err(e) => e,
        Ok(_) => panic!("publish should be rejected"),
    };
    assert_eq!(err.status, 403);

    // publish 放行（app=open）+ play_auth 流级拒绝：410（发布句柄须绑定
    // 保 entry 存活——订阅先查 entry 再过流级钩子）
    let _pub = potato::push!("open/ok",
        publish_auth = |req: potato::media::MediaRequest| {
            let allowed = req.app == "open";
            async move {
                if allowed {
                    Ok(())
                } else {
                    Err(AuthReject::forbidden("publish denied"))
                }
            }
        },
        play_auth = |_req: potato::media::MediaRequest| async {
            Err::<(), AuthReject>(AuthReject::expired("play expired"))
        },
    )
    .await
    .expect("publish allowed");
    let err = match potato::media::subscribe(&MediaRequest::play("open/ok", MediaProtocol::HttpFlv))
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("play should be rejected"),
    };
    assert_eq!(err.status, 410);
}

// ============================================================
// 5. sign_url / verify_url 与流级 publish_auth 钩子组合端到端
// ============================================================
#[tokio::test]
async fn signed_url_with_hub_hook_end_to_end() {
    const SECRET: &str = "media-secret";
    let hook = potato::media::auth_hook(move |req: MediaRequest| {
        let remote_ip = req.remote_addr.map(|a| a.ip());
        async move {
            verify_url(&req.url_params, SECRET, &req.path, remote_ip)?;
            Ok(())
        }
    });

    // 带合法签名：放行
    let signed = sign_url(
        SECRET,
        "live/rt-sec",
        Duration::from_secs(60),
        Some(std::net::IpAddr::from([10u8, 0, 0, 9])),
    );
    let mut params = HashMap::new();
    let (_k, v) = signed.split_once('=').expect("auth= k=v");
    params.insert("auth".to_string(), v.to_string());
    let mut req = MediaRequest::publish("live/rt-sec", MediaProtocol::Whip);
    req.remote_addr = Some("10.0.0.9:5000".parse().expect("addr"));
    req.url_params = params;
    req.publish_auth = Some(hook.clone());
    potato::push(&req).await.expect("signed publish allowed");

    // 无签名：403（上一次 push 的发布者随语句结束 drop，窗口 0 即清，
    // 本 push 触达的是同一钩子重推场景的干净 entry）
    let mut req2 = MediaRequest::publish("live/rt-sec", MediaProtocol::Whip);
    req2.remote_addr = Some("10.0.0.9:5000".parse().expect("addr"));
    req2.publish_auth = Some(hook);
    let err = match potato::push(&req2).await {
        Err(e) => e,
        Ok(_) => panic!("unsigned publish rejected"),
    };
    assert_eq!(err.status, 403);
}

// ============================================================
// 6. on_publish webhook（push! 参数）：{"code":0} 放行 / {"code":1} 拒绝
// ============================================================
/// 起一次性假 webhook 服务：读完请求后回 `body_json`（HTTP/1.1 200）
async fn spawn_fake_webhook(port: u16, body_json: &'static str) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind fake webhook");
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            // 读请求头（找 \r\n\r\n），再按 Content-Length 补 body
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            let head_end = loop {
                if let Some(pos) = find_sub(&buf, b"\r\n\r\n") {
                    break pos;
                }
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break buf.len(),
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            };
            let content_length = String::from_utf8_lossy(&buf[..head_end])
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while buf.len() < head_end + 4 + content_length {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body_json}",
                body_json.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
            // drop 即关闭（Connection: close）
        }
    });
}

/// 字节序列查找
fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn webhook_code_zero_allows_and_code_one_rejects() {
    // 放行路径
    spawn_fake_webhook(24111, r#"{"code":0}"#).await;
    potato::push!("live/rt-wh", on_publish_webhook = "http://127.0.0.1:24111/on_publish")
        .await
        .expect("webhook code=0 allows publish");

    // 拒绝路径
    spawn_fake_webhook(24112, r#"{"code":1}"#).await;
    let err = match potato::push!("live/rt-wh", on_publish_webhook = "http://127.0.0.1:24112/on_publish")
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("webhook code=1 rejects publish"),
    };
    assert_eq!(err.status, 403);

    // kick_at（unix 毫秒，给过去时刻）→ publish 放行，但下一次任何总线
    // 操作触达 entry（sweep 惰性结算）即整流下线：path 不存在、订阅被拒
    spawn_fake_webhook(24113, r#"{"code":0,"kick_at":1}"#).await;
    let pub_handle = potato::push!("live/rt-kick", on_publish_webhook = "http://127.0.0.1:24113/on_publish")
        .await
        .expect("kick_at webhook allows publish initially");
    assert!(!potato::media::path_exists("live/rt-kick"));
    let err = match potato::media::subscribe(&MediaRequest::play("live/rt-kick", MediaProtocol::HttpFlv))
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("subscribe after kick_at expiry should fail"),
    };
    assert_eq!(err.status, 403);
    drop(pub_handle);
}

// ============================================================
// 7. kick_publisher / kick_viewers 行为与 streams() 统计字段
// ============================================================
#[tokio::test]
async fn kick_and_streams_stats() {
    let pub_handle = potato::push!("live/rt-k").await.expect("push ok");
    let track_id = add_video_track(&pub_handle).await;
    let mut sub1 =
        potato::media::subscribe(&MediaRequest::play("live/rt-k", MediaProtocol::HttpFlv))
            .await
            .expect("sub1");
    let _sub2 = potato::media::subscribe(&MediaRequest::play("live/rt-k", MediaProtocol::WsFlv))
        .await
        .expect("sub2");
    pub_handle.send(vpkt(track_id, 0, true, 1)).await;
    pub_handle.send(vpkt(track_id, 40, false, 2)).await;
    let _ = sub1.recv().await;

    let infos = potato::media::streams().await;
    let info = infos
        .iter()
        .find(|i| i.path == "live/rt-k")
        .expect("our stream visible (parallel tests share the process bus)");
    assert!(info.publishing);
    assert_eq!(info.protocol, "rtmp");
    assert_eq!(info.tracks.len(), 1);
    assert_eq!(info.tracks[0].codec, Codec::H264);
    assert_eq!(info.viewers, 2);
    assert_eq!(info.total_packets, 2);
    assert!(info.avg_kbps > 0);
    assert!(info.created_at_ms > 0);

    // kick_viewers：断 2 个观看者，发布者保留
    assert_eq!(potato::media::kick_viewers("live/rt-k"), 2);
    let info = potato::media::streams().await;
    let info = info.iter().find(|i| i.path == "live/rt-k").unwrap();
    assert_eq!(info.viewers, 0);
    assert!(info.publishing);
    pub_handle.send(vpkt(track_id, 80, false, 3)).await;
    let info = potato::media::streams().await;
    let info = info.iter().find(|i| i.path == "live/rt-k").unwrap();
    assert_eq!(info.total_packets, 3);

    // kick_publisher：整流下线
    assert!(potato::media::kick_publisher("live/rt-k"));
    assert!(!potato::media::path_exists("live/rt-k"));
    assert!(!potato::media::streams().await.iter().any(|i| i.path == "live/rt-k"));
    assert!(!potato::media::kick_publisher("live/rt-k"));
    assert_eq!(potato::media::kick_viewers("live/rt-k"), 0);
    // 被踢流的订阅者：踢后再 send 的包不再到达（缓冲残留耗尽后即 None）
    pub_handle.send(vpkt(track_id, 120, false, 4)).await;
    let mut got_post_kick = false;
    while let Some(p) = sub1.recv().await {
        if p.payload[0] == 4 {
            got_post_kick = true;
        }
    }
    assert!(!got_post_kick);
}

// ============================================================
// 8. 断连续推：continue_push_ms（push! 参数，流级）窗口内重推，旧订阅
//    者继续收到新流数据；重推缺省时沿用已存窗口
// ============================================================
#[tokio::test]
async fn continue_push_window_reconnect() {
    let pub1 = potato::push!("live/rt-cont", continue_push_ms = "60000")
        .await
        .expect("first push");
    let track_id = add_video_track(&pub1).await;
    pub1.send(vpkt(track_id, 0, true, 1)).await;
    let mut sub =
        potato::media::subscribe(&MediaRequest::play("live/rt-cont", MediaProtocol::HttpFlv))
            .await
            .expect("subscribe during first publisher");
    let p = sub.recv().await.expect("first keyframe");
    assert_eq!(p.payload[0], 1);

    // 发布者下线：窗口内 entry 保留（订阅者等待重推）
    drop(pub1);
    assert!(potato::media::path_exists("live/rt-cont"));
    let infos = potato::media::streams().await;
    let info = infos
        .iter()
        .find(|i| i.path == "live/rt-cont")
        .expect("entry kept within continue_push window");
    assert!(!info.publishing);

    // 窗口内重推（不重带窗口参数 → 沿用已存 60000）：不拒绝，轨道表保留
    //（同 codec 重注册返回原 id）
    let pub2 = potato::push!("live/rt-cont").await.expect("re-push within window");
    let track_id2 = add_video_track(&pub2).await;
    assert_eq!(track_id2, track_id, "same codec reuses track id");
    pub2.send(vpkt(track_id2, 1000, true, 2)).await;
    // 旧订阅者继续收到新流数据
    let p = sub.recv().await.expect("new stream data for old subscriber");
    assert_eq!(p.payload[0], 2);
    assert!(p.keyframe);

    // 活跃发布者在位时重复 push 被拒
    let err = match potato::push!("live/rt-cont").await {
        Err(e) => e,
        Ok(_) => panic!("double publish rejected"),
    };
    assert_eq!(err.status, 403);
    drop(pub2);
}
