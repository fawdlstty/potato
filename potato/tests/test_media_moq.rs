#![cfg(all(feature = "moq", feature = "media"))]
//! MoQ（Media over QUIC，实验子集）端到端集成测试：进程内 webtransport
//! loopback——真实 quinn 连接上跑「手写最小 MoQ 客户端 ↔
//! `MoqSession::serve_with_params`」全链路：
//!
//! 1. CLIENT_SETUP / SERVER_SETUP 版本协商往返；
//! 2. 版本不匹配 → ERROR（406）并关会话；
//! 3. ANNOUNCE → SUBSCRIBE → SUBSCRIBE_OK 信令链（含未存在流 /
//!    SUBSCRIBE_ERROR）；
//! 4. hub 打通：发布侧推伪 H264 对象 → 订阅侧逐字段收包断言（GOP cache
//!    回放 + 直播续帧）；
//! 5. publish_auth 拒绝 → ANNOUNCE_ERROR（403 透传）；
//! 6. play_auth 拒绝 → SUBSCRIBE_ERROR（410 透传）。
//!
//! 客户端基于本库公开协议核（`ControlMessage` / `MoqObject` 帧编解码 +
//! `WebTransportClient` raw 直通形态）构造。对象面选型为 uni stream（每
//! 对象一条流），双方建连期 h3 层的 control/qpack 单向流会残留在 WT 会话
//! 接受队列且保持打开，收对象一律「带超时整读 + 解析失败/超时跳过」。
//!
//! 端口一律 127.0.0.1:24xxx（1024-32767 空隙段，CI 端口守卫要求）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use base64::Engine;
use tokio::time::{sleep, timeout};

use potato::client::webtransport::WebTransportClient;
use potato::media::moq::{
    read_control_frame, write_control_frame, Catalog, CatalogTrack, ControlMessage, MoqObject,
    MoqSession, ERR_VERSION_MISMATCH, MAX_OBJECT_BYTES, PROTOCOL_VERSION,
};
use potato::media::{auth_hook, AuthReject, MediaProtocol, MediaRequest};
use potato::HttpServer;

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24060);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 常见 baseline 档 avcC 形态的字节（仅作 base64 config 载体，不参与解码）
const AVC_CONFIG: &[u8] = &[0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1];

/// 启动 potato h3 服务器 + MoQ 会话处理器。`url_params` 模拟真实接线层
/// 从 WT CONNECT query 解析后传入 `serve_with_params` 的鉴权参数
/// （`WebTransportSession` 不透出请求头，挂载层代解——服务端会话入口即
/// 本测试所直连的同一函数，链路等价）。
async fn start_moq_server(url_params: HashMap<String, String>) -> anyhow::Result<u16> {
    let port = get_test_port();
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    server.configure(move |ctx| {
        let params = url_params.clone();
        ctx.use_webtransport("/moq", move |session| {
            let params = params.clone();
            async move {
                let _ = MoqSession::serve_with_params(session, params).await;
            }
        });
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http3_without_encrypt().await;
    });
    // QUIC 服务器无 TCP 探活入口，固定等待窗口（同既有 h3 测试口径）
    sleep(Duration::from_millis(500)).await;
    Ok(port)
}

/// 跳过服务器证书验证（测试自签名环境）
fn skip_verify_tls() -> potato::client::ClientTlsConfig {
    potato::client::ClientTlsConfig::new().with_dangerous_skip_verification()
}

/// 手写最小 MoQ 客户端：WT 会话 + 控制流收发 + uni stream 对象收发
struct MoqTestClient {
    wt: WebTransportClient,
    ctrl_send: quinn::SendStream,
    ctrl_recv: quinn::RecvStream,
}

impl MoqTestClient {
    async fn connect(port: u16) -> anyhow::Result<Self> {
        let url = format!("https://127.0.0.1:{port}/moq");
        let wt = timeout(
            Duration::from_secs(10),
            WebTransportClient::connect_with_tls(&url, skip_verify_tls()),
        )
        .await
        .map_err(|_| anyhow::anyhow!("moq connect timeout"))?
        .map_err(|e| anyhow::anyhow!("moq connect failed: {e}"))?;
        // 控制流 = 建连后首条双向流（raw 直通，无会话头封装）
        let (ctrl_send, ctrl_recv) = wt.open_bi_raw().await?;
        Ok(Self {
            wt,
            ctrl_send,
            ctrl_recv,
        })
    }

    /// SETUP 协商：CLIENT_SETUP（仅声明 potato 版本）→ SERVER_SETUP
    async fn setup(&mut self) -> anyhow::Result<()> {
        self.send_msg(&ControlMessage::ClientSetup {
            versions: vec![PROTOCOL_VERSION],
        })
        .await?;
        let reply = self.recv_ctrl().await?;
        assert_eq!(
            reply,
            ControlMessage::ServerSetup {
                version: PROTOCOL_VERSION
            },
            "SERVER_SETUP version negotiation mismatch"
        );
        Ok(())
    }

    async fn send_msg(&mut self, msg: &ControlMessage) -> anyhow::Result<()> {
        write_control_frame(&mut self.ctrl_send, msg).await
    }

    /// 等一条服务端控制应答（控制流上只有协议消息，无需跳帧）
    async fn recv_ctrl(&mut self) -> anyhow::Result<ControlMessage> {
        timeout(Duration::from_secs(10), read_control_frame(&mut self.ctrl_recv))
            .await
            .map_err(|_| anyhow::anyhow!("control reply timeout"))?
            .map_err(|e| anyhow::anyhow!("control frame read failed: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("control stream closed by server"))
    }

    /// 单向流推一个对象（每对象一条流，写完即 finish）
    async fn send_object(&mut self, obj: &MoqObject) -> anyhow::Result<()> {
        let mut send = self.wt.open_uni_raw().await?;
        send.write_all(&obj.encode()).await?;
        send.finish()?;
        Ok(())
    }

    /// 收下一个对象：带超时整读 + 解析失败/超时跳过（建连期服务端 h3 层
    /// 的 control/qpack 流残留且保持打开，需淘汰）
    async fn recv_object(&mut self) -> anyhow::Result<MoqObject> {
        for _ in 0..16 {
            let mut recv = timeout(Duration::from_secs(5), self.wt.accept_uni_raw())
                .await
                .map_err(|_| anyhow::anyhow!("accept uni timeout"))?
                .map_err(|e| anyhow::anyhow!("accept uni failed: {e}"))?
                .ok_or_else(|| anyhow::anyhow!("connection closed while waiting object"))?;
            let data = match timeout(
                Duration::from_secs(2),
                recv.read_to_end(MAX_OBJECT_BYTES),
            )
            .await
            {
                Ok(Ok(data)) => data,
                // 残留 h3 流保持打开：超时丢弃（drop 即 STOP_SENDING）
                _ => continue,
            };
            if let Ok(obj) = MoqObject::decode(&data) {
                return Ok(obj);
            }
        }
        Err(anyhow::anyhow!("no valid moq object received"))
    }
}

/// 发布端本地 catalog（track id 为占位值 9，服务端将重分配）
fn publisher_catalog(path: &str) -> Catalog {
    Catalog {
        path: path.to_string(),
        tracks: vec![CatalogTrack {
            track_id: 9,
            kind: "video".to_string(),
            codec: "h264".to_string(),
            config: base64::engine::general_purpose::STANDARD.encode(AVC_CONFIG),
        }],
    }
}

/// 发布端完成 SETUP + ANNOUNCE，断言 hub 重分配的权威 catalog
/// （单轨道 → track_id == 1）
async fn connect_publisher(client: &mut MoqTestClient, path: &str) -> anyhow::Result<()> {
    client.setup().await?;
    client
        .send_msg(&ControlMessage::Announce {
            path: path.to_string(),
            catalog: publisher_catalog(path),
        })
        .await?;
    let reply = client.recv_ctrl().await?;
    match reply {
        ControlMessage::AnnounceOk { catalog } => {
            assert_eq!(catalog.path, path);
            assert_eq!(catalog.tracks.len(), 1, "one declared track expected");
            assert_eq!(catalog.tracks[0].track_id, 1, "hub reassigns track ids");
            assert_eq!(catalog.tracks[0].codec, "h264");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&catalog.tracks[0].config)
                .map_err(|e| anyhow::anyhow!("config base64 decode failed: {e}"))?;
            assert_eq!(decoded, AVC_CONFIG.to_vec(), "config bytes must roundtrip");
        }
        other => panic!("expected ANNOUNCE_OK, got {other:?}"),
    }
    Ok(())
}

/// SETUP 版本协商往返
#[tokio::test]
async fn moq_setup_version_negotiation_roundtrip() -> anyhow::Result<()> {
    let port = start_moq_server(HashMap::new()).await?;
    let mut client = MoqTestClient::connect(port).await?;
    client.setup().await?;
    client.wt.close(0, "test done");
    Ok(())
}

/// 版本不匹配：ERROR（406）后服务端关会话
#[tokio::test]
async fn moq_version_mismatch_yields_error() -> anyhow::Result<()> {
    let port = start_moq_server(HashMap::new()).await?;
    let mut client = MoqTestClient::connect(port).await?;
    // 声明一个 potato 子集之外的版本（MoQ draft 区间）
    client
        .send_msg(&ControlMessage::ClientSetup {
            versions: vec![0xFF00_00B7, 0xFF00_0012],
        })
        .await?;
    let reply = client.recv_ctrl().await?;
    match reply {
        ControlMessage::Error { code, reason } => {
            assert_eq!(code, ERR_VERSION_MISMATCH, "error code must be 406");
            assert!(reason.contains("version"), "reason: {reason}");
        }
        other => panic!("expected ERROR, got {other:?}"),
    }
    // 服务端随即关会话：drain 等到关闭传播
    timeout(Duration::from_secs(5), client.wt.drain())
        .await
        .map_err(|_| anyhow::anyhow!("session close not observed"))?;
    Ok(())
}

/// 信令链：ANNOUNCE → SUBSCRIBE → SUBSCRIBE_OK；未存在流 → SUBSCRIBE_ERROR
#[tokio::test]
async fn moq_announce_subscribe_signal_chain() -> anyhow::Result<()> {
    let port = start_moq_server(HashMap::new()).await?;

    // 发布侧：SETUP + ANNOUNCE（ hub publish + 轨道注册）
    let mut publisher = MoqTestClient::connect(port).await?;
    connect_publisher(&mut publisher, "live/moq").await?;

    // 订阅侧：未存在流先打一发，得到 403 透传的 SUBSCRIBE_ERROR
    let mut viewer = MoqTestClient::connect(port).await?;
    viewer.setup().await?;
    viewer
        .send_msg(&ControlMessage::Subscribe {
            subscribe_id: 1,
            path: "live/none".to_string(),
        })
        .await?;
    match viewer.recv_ctrl().await? {
        ControlMessage::SubscribeError {
            subscribe_id,
            code,
            reason,
        } => {
            assert_eq!(subscribe_id, 1);
            assert_eq!(code, 403, "hub not-found must surface as 403");
            assert!(reason.contains("not found"), "reason: {reason}");
        }
        other => panic!("expected SUBSCRIBE_ERROR, got {other:?}"),
    }

    // 正常订阅：SUBSCRIBE_OK 携 hub 权威 catalog
    viewer
        .send_msg(&ControlMessage::Subscribe {
            subscribe_id: 2,
            path: "live/moq".to_string(),
        })
        .await?;
    match viewer.recv_ctrl().await? {
        ControlMessage::SubscribeOk {
            subscribe_id,
            catalog,
        } => {
            assert_eq!(subscribe_id, 2, "subscribe id must echo");
            assert_eq!(catalog.path, "live/moq");
            assert_eq!(catalog.tracks.len(), 1);
            assert_eq!(catalog.tracks[0].track_id, 1);
            assert_eq!(catalog.tracks[0].kind, "video");
            assert_eq!(catalog.tracks[0].codec, "h264");
        }
        other => panic!("expected SUBSCRIBE_OK, got {other:?}"),
    }

    // UNANNOUNCE：发布下线（无应答消息，静默生效）。UNANNOUNCE 与订阅
    // 分属两个连接，服务端处理顺序无保证——轮询重试直至 hub 观察到流
    // 下线（404），而非单发一枪赌时序
    publisher
        .send_msg(&ControlMessage::Unannounce {
            path: "live/moq".to_string(),
        })
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut subscribe_id = 3u64;
    loop {
        viewer
            .send_msg(&ControlMessage::Subscribe {
                subscribe_id,
                path: "live/moq".to_string(),
            })
            .await?;
        match viewer.recv_ctrl().await? {
            ControlMessage::SubscribeError {
                subscribe_id: sid, ..
            } => {
                assert_eq!(sid, subscribe_id, "unannounce must take the stream offline");
                break;
            }
            // 竞态窗口：UNANNOUNCE 尚未被 hub 处理，短暂等待后重试
            ControlMessage::SubscribeOk { .. } => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "unannounce never took effect within 5s"
                );
                subscribe_id += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            other => panic!("expected SUBSCRIBE_OK or SUBSCRIBE_ERROR, got {other:?}"),
        }
    }
    Ok(())
}

/// hub 打通端到端：发布侧推伪 H264 对象 → 订阅侧逐字段断言
/// （GOP cache 回放 + 直播续帧，对象经 uni stream 双向下发）
#[tokio::test]
async fn moq_media_objects_end_to_end_via_hub() -> anyhow::Result<()> {
    let port = start_moq_server(HashMap::new()).await?;

    // 发布侧 ANNOUNCE（track id 重分配为 1）
    let mut publisher = MoqTestClient::connect(port).await?;
    connect_publisher(&mut publisher, "live/moqmedia").await?;

    // 推关键帧 + 非关键帧（伪 H264 Annex B：起始码 + NAL）
    let keyframe = MoqObject {
        track_id: 1,
        timestamp_ms: 0,
        keyframe: true,
        payload: vec![0, 0, 0, 1, 0x65, 0x88, 0x84],
    };
    let delta0 = MoqObject {
        track_id: 1,
        timestamp_ms: 33,
        keyframe: false,
        payload: vec![0, 0, 1, 0x41, 0x9A],
    };
    publisher.send_object(&keyframe).await?;
    publisher.send_object(&delta0).await?;

    // 订阅侧中途加入：先收到 GOP cache 回放（关键帧起）
    let mut viewer = MoqTestClient::connect(port).await?;
    viewer.setup().await?;
    viewer
        .send_msg(&ControlMessage::Subscribe {
            subscribe_id: 5,
            path: "live/moqmedia".to_string(),
        })
        .await?;
    match viewer.recv_ctrl().await? {
        ControlMessage::SubscribeOk { .. } => {}
        other => panic!("expected SUBSCRIBE_OK, got {other:?}"),
    }
    let got_kf = viewer.recv_object().await?;
    assert_eq!(
        got_kf, keyframe,
        "gop cache replay must lead with the keyframe"
    );
    let got_d0 = viewer.recv_object().await?;
    assert_eq!(got_d0, delta0, "cached delta frame must follow");

    // 发布侧续推直播帧：订阅侧实时收到（live 路径）
    let delta1 = MoqObject {
        track_id: 1,
        timestamp_ms: 66,
        keyframe: false,
        payload: b"live-frame".to_vec(),
    };
    publisher.send_object(&delta1).await?;
    let got_d1 = viewer.recv_object().await?;
    // 逐字段断言（track id / 毫秒时间戳 / keyframe 标志 / payload）
    assert_eq!(got_d1.track_id, 1, "hub track id");
    assert_eq!(got_d1.timestamp_ms, 66, "millisecond timestamp");
    assert!(!got_d1.keyframe, "delta flag");
    assert_eq!(got_d1.payload, b"live-frame".to_vec(), "payload bytes");
    assert_eq!(got_d1, delta1, "full object equality");

    // 发布侧推第二个关键帧（GOP cache 重置为该帧），新内容直播续推
    let keyframe2 = MoqObject {
        track_id: 1,
        timestamp_ms: 100,
        keyframe: true,
        payload: vec![0, 0, 0, 1, 0x67, 0x64],
    };
    publisher.send_object(&keyframe2).await?;
    let got_kf2 = viewer.recv_object().await?;
    assert_eq!(got_kf2, keyframe2, "live keyframe must pass through");

    client_cleanup(vec![publisher, viewer]).await;
    Ok(())
}

/// publish_auth 拒绝 → ANNOUNCE_ERROR（403 透传 hub 鉴权语义）：
/// publish_auth 随发布请求标注、存续到总线 entry；先编程式推流登记钩子
/// 并保持发布者在位（引导请求带 token=good 放行，否则钩子会拒绝建
/// entry 的那次推送本身），MoQ ANNOUNCE 同 path 时本次请求未标注 →
/// hub 沿用存量钩子裁决（url_params 取会话级参数）
#[tokio::test]
async fn moq_publish_auth_reject_yields_announce_error() -> anyhow::Result<()> {
    let mut pre = MediaRequest::publish("live/auth", MediaProtocol::Rtmp);
    pre.url_params.insert("token".to_string(), "good".to_string());
    pre.publish_auth = Some(auth_hook(|req: MediaRequest| async move {
        if req.url_params.get("token").map(String::as_str) == Some("good") {
            Ok(())
        } else {
            Err(AuthReject::forbidden("bad publish token"))
        }
    }));
    let _pre_pub = potato::push(&pre).await.expect("pre publish ok");

    let mut params = HashMap::new();
    params.insert("token".to_string(), "bad".to_string());
    let port = start_moq_server(params).await?;

    let mut publisher = MoqTestClient::connect(port).await?;
    publisher.setup().await?;
    publisher
        .send_msg(&ControlMessage::Announce {
            path: "live/auth".to_string(),
            catalog: publisher_catalog("live/auth"),
        })
        .await?;
    match publisher.recv_ctrl().await? {
        ControlMessage::AnnounceError { code, reason } => {
            assert_eq!(code, 403, "AuthReject::forbidden must surface as 403");
            assert!(reason.contains("bad publish token"), "reason: {reason}");
        }
        other => panic!("expected ANNOUNCE_ERROR, got {other:?}"),
    }
    publisher.wt.close(0, "test done");
    Ok(())
}

/// play_auth 拒绝 → SUBSCRIBE_ERROR（410 过期语义透传）：play_auth 随
/// 发布请求存续到总线 entry；先带断连窗口登记钩子再让出发布位（窗口内
/// entry 连同存量钩子保留），MoQ 发布者窗口内重推（沿用存量 play_auth），
/// 订阅侧被 410 拒绝
#[tokio::test]
async fn moq_play_auth_expired_yields_subscribe_error() -> anyhow::Result<()> {
    let mut pre = MediaRequest::publish("live/playauth", MediaProtocol::Rtmp);
    pre.play_auth = Some(auth_hook(|_req: MediaRequest| async move {
        Err(AuthReject::expired("play token expired"))
    }));
    pre.continue_push_ms = Some(60_000);
    // 让出发布位：entry（含 play_auth）在断连窗口内存续，等 MoQ 重推
    drop(potato::push(&pre).await.expect("pre publish ok"));

    let port = start_moq_server(HashMap::new()).await?;

    // 发布侧无 publish 钩子：窗口内重推 ANNOUNCE 正常建立
    let mut publisher = MoqTestClient::connect(port).await?;
    connect_publisher(&mut publisher, "live/playauth").await?;

    // 订阅侧被 play_auth 拒绝：410 透传
    let mut viewer = MoqTestClient::connect(port).await?;
    viewer.setup().await?;
    viewer
        .send_msg(&ControlMessage::Subscribe {
            subscribe_id: 9,
            path: "live/playauth".to_string(),
        })
        .await?;
    match viewer.recv_ctrl().await? {
        ControlMessage::SubscribeError {
            subscribe_id,
            code,
            reason,
        } => {
            assert_eq!(subscribe_id, 9);
            assert_eq!(code, 410, "AuthReject::expired must surface as 410");
            assert!(reason.contains("expired"), "reason: {reason}");
        }
        other => panic!("expected SUBSCRIBE_ERROR, got {other:?}"),
    }
    client_cleanup(vec![publisher, viewer]).await;
    Ok(())
}

/// 收尾：关闭全部客户端连接，等服务端会话感知（防端口/任务泄漏串扰）
async fn client_cleanup(clients: Vec<MoqTestClient>) {
    for client in clients {
        client.wt.close(0, "test done");
    }
    sleep(Duration::from_millis(100)).await;
}
