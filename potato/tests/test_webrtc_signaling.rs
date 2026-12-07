#![cfg(feature = "std")]
//! WebRTC信令分发回归测试
//!
//! 历史 bug：SignalingParams 曾用 `#[serde(untagged)]` 按声明序试解，
//! 首个变体 CreateRoomParams 只要求 room_id 字段（未知字段被忽略），
//! 导致 join_room / ice_candidate 等含 room_id 的消息全部被解析成
//! CreateRoom 变体，信令处理链的 JoinRoom/Publish/Subscribe/IceCandidate/
//! LeaveRoom 分支永不可达。现在 SignalingMessage 反序列化按 method
//! 显式分发解析 params，本文件锁定该行为不再回退。

#[cfg(feature = "webrtc")]
mod signaling_parse {
    use potato::webrtc::signaling::{SignalingMessage, SignalingMethod, SignalingParams};

    fn parse(text: &str) -> SignalingMessage {
        potato::serde_json::from_str(text).expect("signaling message must parse")
    }

    /// join_room 必须进入 JoinRoom 分支（而非被首个 room_id 变体吞掉）
    #[test]
    fn join_room_dispatches_to_join_params() {
        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"join_room","params":{"room_id":"r1","peer_id":"p1"},"id":1}"#,
        );
        assert_eq!(msg.method, SignalingMethod::JoinRoom);
        assert_eq!(msg.id, Some(1));
        match msg.params {
            SignalingParams::JoinRoom(p) => {
                assert_eq!(p.room_id, "r1");
                assert_eq!(p.peer_id, "p1");
            }
            other => panic!("expected JoinRoom params, got {other:?}"),
        }
    }

    #[test]
    fn ice_candidate_dispatches_to_ice_params() {
        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"ice_candidate","params":{"room_id":"r1","peer_id":"p1","candidate":"candidate:1 1 UDP","sdp_mid":"0","sdp_mline_index":0},"id":null}"#,
        );
        assert_eq!(msg.method, SignalingMethod::IceCandidate);
        match msg.params {
            SignalingParams::IceCandidate(p) => {
                assert_eq!(p.candidate, "candidate:1 1 UDP");
                assert_eq!(p.sdp_mid, "0");
                assert_eq!(p.sdp_mline_index, 0);
            }
            other => panic!("expected IceCandidate params, got {other:?}"),
        }
    }

    #[test]
    fn publish_and_subscribe_dispatch_to_own_params() {
        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"publish","params":{"room_id":"r1","peer_id":"p1","sdp":"v=0"},"id":2}"#,
        );
        assert_eq!(msg.method, SignalingMethod::Publish);
        assert!(matches!(msg.params, SignalingParams::Publish(_)));

        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"subscribe","params":{"room_id":"r1","publisher_id":"p1","subscriber_id":"p2","sdp":"v=0","type":"offer"},"id":3}"#,
        );
        assert_eq!(msg.method, SignalingMethod::Subscribe);
        match msg.params {
            SignalingParams::Subscribe(p) => {
                assert_eq!(p.publisher_id, "p1");
                assert_eq!(p.subscriber_id, "p2");
                assert_eq!(p.sdp.as_deref(), Some("v=0"));
            }
            other => panic!("expected Subscribe params, got {other:?}"),
        }
    }

    /// 服务端 answer 响应（含多余的 type 字段）须解析为 SdpParams
    #[test]
    fn answer_response_dispatches_to_sdp_params() {
        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"answer","params":{"room_id":"r1","peer_id":"p1","sdp":"v=0","type":"answer"},"id":4}"#,
        );
        assert_eq!(msg.method, SignalingMethod::Answer);
        match msg.params {
            SignalingParams::Answer(p) => {
                assert_eq!(p.sdp, "v=0");
            }
            other => panic!("expected Answer params, got {other:?}"),
        }
    }

    #[test]
    fn leave_room_dispatches_to_leave_params() {
        let msg = parse(
            r#"{"jsonrpc":"2.0","method":"leave_room","params":{"room_id":"r1","peer_id":"p1"},"id":null}"#,
        );
        assert_eq!(msg.method, SignalingMethod::LeaveRoom);
        assert!(matches!(msg.params, SignalingParams::LeaveRoom(_)));
    }
}

#[cfg(feature = "webrtc")]
mod signaling_end_to_end {
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::Duration;

    use potato::HttpServer;
    use tokio::net::TcpStream;
    use tokio::time::{sleep, timeout};

    static PORT_COUNTER: AtomicU16 = AtomicU16::new(14600);

    fn get_test_port() -> u16 {
        PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
    }

    /// 启动 server，返回任务句柄与 shutdown 发送端（发送端保活期间 server 持续运行）
    fn spawn_server(
        mut srv: HttpServer,
    ) -> anyhow::Result<(
        tokio::task::JoinHandle<anyhow::Result<()>>,
        tokio::sync::oneshot::Sender<()>,
    )> {
        let shutdown = srv.shutdown_signal()?;
        let task = tokio::spawn(async move { srv.serve_http().await });
        Ok((task, shutdown))
    }

    /// 轮询连接直到 listener 就绪
    /// 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
    /// SYN 会被静默丢弃直到 OS 级超时，不设上限会把探测拖到 ~130s
    async fn wait_server_ready(addr: &str) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("server not ready within 5s: {addr}");
            }
            let attempt = TcpStream::connect(addr);
            if timeout(Duration::from_millis(200), attempt)
                .await
                .is_ok_and(|r| r.is_ok())
            {
                return Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    /// 端到端：join_room 经真实信令处理链（WebSocket 升级 → 消息解析 →
    /// JoinRoom 分支 → 房间创建 → 响应回传）拿到 join_room 响应。
    /// 变体遮蔽未修复时该请求会因服务端分支不可达而 30s 超时失败。
    #[tokio::test]
    async fn join_room_dispatches_through_real_signaling_chain() -> anyhow::Result<()> {
        let port = get_test_port();
        let addr = format!("127.0.0.1:{port}");

        let mut srv = HttpServer::new(addr.clone());
        srv.configure(|ctx| {
            ctx.use_webrtc().finish();
        })?;
        let (_task, _guard) = spawn_server(srv)?;
        wait_server_ready(&addr).await?;

        let signaling =
            potato::webrtc::signaling::websocket::WebSocketSignaling::connect(&format!(
                "ws://{addr}/ws"
            ))
            .await?;

        let response = timeout(
            Duration::from_secs(10),
            signaling.request(
                potato::webrtc::signaling::SignalingMethod::JoinRoom,
                potato::webrtc::signaling::SignalingParams::JoinRoom(
                    potato::webrtc::signaling::JoinRoomParams {
                        room_id: "e2e_room".to_string(),
                        peer_id: "peer_e2e".to_string(),
                        peers: None,
                    },
                ),
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("join_room timed out: signaling branch unreachable"))?
        .expect("join_room must get a response over the real signaling chain");

        match response.params {
            potato::webrtc::signaling::SignalingParams::JoinRoom(params) => {
                assert_eq!(params.room_id, "e2e_room");
                assert_eq!(params.peer_id, "peer_e2e");
            }
            other => panic!("expected JoinRoom params, got {other:?}"),
        }
        Ok(())
    }
}
