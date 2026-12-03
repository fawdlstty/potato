#![cfg(all(feature = "grpc", feature = "http2"))]
//! gRPC 客户端协议面回归（todo_client.md item 22/23/24）：
//!
//! - item22 Connect RPC 客户端：unary proto/json 双编码、错误 JSON/code
//!   映射、server-streaming envelope + EndStreamResponse 错误；
//! - item23 Health / Reflection 客户端公开化：check/watch 便捷入口、
//!   list_services / file_containing_symbol / file_by_filename；
//! - item24 gRPC-Web 客户端：h1 binary 与 text（base64）unary、
//!   server-streaming。

mod streaming_fixture;

use potato::grpc::health::{self, client as health_client};
use potato::grpc::{ConnectClient, GrpcWebClient, MessageCodec, Status};
use streaming_fixture::{
    encode_msg, start_h1_cors_credentials_server, start_h1_server, start_h2c_cors_server,
    start_h2c_server, CountMsg, TextMsg,
};

fn upper_msg(text: &str, repeat: i32) -> TextMsg {
    TextMsg {
        text: Some(text.to_string()),
        repeat: Some(repeat),
    }
}

// ===== item22：Connect RPC 客户端 =====

#[tokio::test]
async fn connect_unary_proto_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = ConnectClient::connect(&format!("http://{addr}"))?;

    let payload = client
        .unary(
            "/.streaming.v1.StreamOps/Upper",
            encode_msg(&upper_msg("ab", 3)),
            MessageCodec::Proto,
        )
        .await?;
    let back = TextMsg::decode(&payload).expect("decode response");
    assert_eq!(back.text.as_deref(), Some("ababab"));
    Ok(())
}

#[tokio::test]
async fn connect_unary_json_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = ConnectClient::connect(&format!("http://{addr}"))?;

    let request = upper_msg("xy", 2);
    let json = potato::serde_json::to_vec(&request.to_json())?;
    let payload = client
        .unary(
            "/.streaming.v1.StreamOps/Upper",
            json,
            MessageCodec::Json,
        )
        .await?;
    let value: potato::serde_json::Value = potato::serde_json::from_slice(&payload)?;
    assert_eq!(value["text"], "xyxy");
    Ok(())
}

#[tokio::test]
async fn connect_unary_error_code_mapping() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = ConnectClient::connect(&format!("http://{addr}"))?;

    let err = client
        .unary(
            "/.streaming.v1.StreamOps/Forbidden",
            encode_msg(&upper_msg("x", 1)),
            MessageCodec::Proto,
        )
        .await
        .expect_err("forbidden must fail");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "forbidden by policy");
    Ok(())
}

#[tokio::test]
async fn connect_server_streaming_roundtrip() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = ConnectClient::connect(&format!("http://{addr}"))?;

    let mut stream = client
        .server_streaming(
            "/.streaming.v1.StreamOps/StreamCount",
            encode_msg(&upper_msg("s", 4)),
            MessageCodec::Proto,
        )
        .await?;
    let mut indices = Vec::new();
    while let Some(item) = stream.recv().await {
        let payload = item?;
        let msg = CountMsg::decode(&payload).expect("decode count");
        indices.push(msg.index.expect("index"));
        assert_eq!(msg.text.as_deref(), Some("s"));
    }
    assert_eq!(indices, vec![0, 1, 2, 3]);
    Ok(())
}

#[tokio::test]
async fn connect_server_streaming_error_in_end_stream() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = ConnectClient::connect(&format!("http://{addr}"))?;

    let mut stream = client
        .server_streaming(
            "/.streaming.v1.StreamOps/ForbiddenStream",
            encode_msg(&upper_msg("x", 1)),
            MessageCodec::Proto,
        )
        .await?;
    let err = stream
        .recv()
        .await
        .expect("end-stream error must surface")
        .expect_err("forbidden stream must fail");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "stream forbidden");
    Ok(())
}

// ===== item23：Health / Reflection 客户端 =====

#[tokio::test]
async fn health_client_check_and_watch() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let channel = potato::grpc::GrpcChannel::connect(&format!("http://{addr}"))?;

    // 整体（空服务名）默认 SERVING；未登记服务 NOT_FOUND
    let status = health_client::check(&channel, "").await?;
    assert_eq!(status, health::ServingStatus::SERVING);
    let err = health_client::check(&channel, "no-such").await.unwrap_err();
    assert_eq!(err.code, Status::NOT_FOUND);

    // 登记与状态变化：Check 即时反映；Watch 推送变化帧
    health::set_serving("business.svc").await;
    let status = health_client::check(&channel, "business.svc").await?;
    assert_eq!(status, health::ServingStatus::SERVING);

    let mut stream = health_client::watch(&channel, "business.svc").await?;
    let first = stream.recv().await.expect("watch first frame")?;
    assert_eq!(first, health::ServingStatus::SERVING);
    health::set_not_serving("business.svc").await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(3), stream.recv())
        .await
        .expect("watch update timeout")
        .expect("stream alive")?;
    assert_eq!(second, health::ServingStatus::NOT_SERVING);
    Ok(())
}

#[tokio::test]
async fn reflection_client_queries() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let client = potato::grpc::reflection::ReflectionClient::connect(&format!("http://{addr}"))?;

    // list_services：至少含本文件注册的 StreamOps 与内置 Health/Reflection
    let services = client.list_services().await?;
    assert!(
        services.iter().any(|s| s == "streaming.v1.StreamOps"),
        "services: {services:?}"
    );
    assert!(services.iter().any(|s| s == "grpc.health.v1.Health"));

    // file_containing_symbol：目标 + 依赖闭包描述符字节
    let descriptors = client
        .file_containing_symbol("streaming.v1.StreamOps")
        .await
        .expect("symbol query must succeed");
    assert!(!descriptors.is_empty());
    assert!(descriptors[0].windows(b"streaming.proto".len()).any(|w| w == b"streaming.proto"));

    // 未命中符号回 NOT_FOUND
    let err = client
        .file_containing_symbol("no.such.Symbol")
        .await
        .expect_err("unknown symbol must fail");
    assert_eq!(err.code, Status::NOT_FOUND);

    // file_by_filename
    let descriptors = client
        .file_by_filename("streaming.proto")
        .await
        .expect("file query must succeed");
    assert!(descriptors
        .iter()
        .any(|d| d.windows(b"StreamOps".len()).any(|w| w == b"StreamOps")));
    Ok(())
}

// ===== item24：gRPC-Web 客户端 =====

#[tokio::test]
async fn grpc_web_unary_binary() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let client = GrpcWebClient::connect(&format!("http://{addr}"))?;

    let payload = client
        .invoke_unary("/.streaming.v1.StreamOps/Upper", encode_msg(&upper_msg("w", 2)))
        .await?;
    let back = TextMsg::decode(&payload).expect("decode response");
    assert_eq!(back.text.as_deref(), Some("ww"));
    Ok(())
}

#[tokio::test]
async fn grpc_web_server_streaming() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let client = GrpcWebClient::connect(&format!("http://{addr}"))?;

    let mut stream = client
        .invoke_server_streaming(
            "/.streaming.v1.StreamOps/StreamCount",
            encode_msg(&upper_msg("g", 3)),
        )
        .await?;
    let mut indices = Vec::new();
    while let Some(item) = stream.recv().await {
        let msg = CountMsg::decode(&item?)?;
        indices.push(msg.index.expect("index"));
    }
    assert_eq!(indices, vec![0, 1, 2]);
    Ok(())
}

#[tokio::test]
async fn grpc_web_text_base64_form() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    // text（base64 帧序列）请求形态：服务端镜像 +text 响应，客户端按
    // content-type 自动整体解码
    let client = GrpcWebClient::connect(&format!("http://{addr}"))?.with_text_frame(true);

    let payload = client
        .invoke_unary("/.streaming.v1.StreamOps/Upper", encode_msg(&upper_msg("t", 2)))
        .await?;
    let back = TextMsg::decode(&payload).expect("decode response");
    assert_eq!(back.text.as_deref(), Some("tt"));
    Ok(())
}

#[tokio::test]
async fn grpc_web_error_status_from_trailer() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let client = GrpcWebClient::connect(&format!("http://{addr}"))?;

    let err = client
        .invoke_unary("/.streaming.v1.StreamOps/Forbidden", encode_msg(&upper_msg("x", 1)))
        .await
        .expect_err("forbidden must fail");
    assert_eq!(err.code, Status::PERMISSION_DENIED, "got: {err}");
    assert_eq!(err.message, "forbidden by policy");
    Ok(())
}

// ===== item24 补充：gRPC-Web over h2 浏览器跨域（CORS 注入回归）=====

/// h2c prior knowledge 裸 h2 POST：返回响应头 parts 与响应 body 流
/// （h2 原生形态，gRPC-Web 在 h2 上 trailers 承载 grpc-status）。
async fn raw_h2_grpc_post(
    addr: &str,
    path: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: Vec<u8>,
) -> anyhow::Result<(http::response::Parts, h2::RecvStream)> {
    use h2::client;
    let port: u16 = addr.rsplit(':').next().unwrap().parse()?;
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut sender, connection) = client::handshake(tcp).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut builder = http::Request::builder()
        .method(http::Method::POST)
        .uri(format!("http://{addr}{path}"))
        .header("content-type", content_type);
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let request = builder.body(()).unwrap();
    let (response, mut stream) = sender.send_request(request, false)?;
    stream.send_data(bytes::Bytes::from(body), true)?;
    let response = response.await?;
    let (parts, body) = response.into_parts();
    Ok((parts, body))
}

/// gRPC-Web 请求帧序列：data 帧 + `grpc-status: 0` 状态尾帧（与
/// GrpcWebClient 请求侧同构；原生 gRPC 服务端对请求侧尾帧按规范忽略）。
fn grpc_web_request_body(payload: &[u8]) -> Vec<u8> {
    use potato::grpc::wire;
    let mut body = Vec::with_capacity(wire::frame_len(payload.len()) + 32);
    wire::write_frame(&mut body, wire::FLAG_DATA, payload);
    wire::write_frame(&mut body, wire::FLAG_TRAILERS, b"grpc-status: 0\r\n");
    body
}

fn header_value(parts: &http::response::Parts, name: &str) -> Option<String> {
    parts
        .headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// 读尽 h2 body（流控窗口释放）并断言成功 trailers（grpc-status: 0）。
async fn read_body_and_assert_ok(mut body: h2::RecvStream) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk?;
        let _ = body.flow_control().release_capacity(chunk.len());
        buf.extend_from_slice(&chunk);
    }
    let trailers = body
        .trailers()
        .await?
        .expect("grpc response must carry status trailers");
    assert_eq!(
        trailers.get("grpc-status").map(|v| v.as_bytes()),
        Some(&b"0"[..]),
        "rpc must succeed"
    );
    Ok(buf)
}

/// h2 grpc-web unary 带 Origin：响应头注入 Allow-Origin/Expose-Headers，
/// RPC 本身照常成功。
#[tokio::test]
async fn grpc_web_h2_cors_headers_on_response() -> anyhow::Result<()> {
    let addr = start_h2c_cors_server().await?;
    let body = grpc_web_request_body(&encode_msg(&upper_msg("w", 2)));
    let (parts, resp_body) = raw_h2_grpc_post(
        &addr,
        "/.streaming.v1.StreamOps/Upper",
        "application/grpc-web+proto",
        &[("origin", "https://browser.example")],
        body,
    )
    .await?;
    assert_eq!(parts.status.as_u16(), 200);
    assert_eq!(
        header_value(&parts, "access-control-allow-origin").as_deref(),
        Some("*")
    );
    assert_eq!(
        header_value(&parts, "access-control-expose-headers").as_deref(),
        Some("*")
    );
    assert_eq!(
        header_value(&parts, "access-control-allow-methods").as_deref(),
        Some("*")
    );
    let buf = read_body_and_assert_ok(resp_body).await?;
    let frames = potato::grpc::wire::parse_frames(&buf)?;
    assert!(
        frames.iter().any(|f| f.flag & potato::grpc::wire::FLAG_TRAILERS == 0),
        "grpc-web h2 response must contain a message frame"
    );
    Ok(())
}

/// h2 grpc-web 无 Origin 请求：不注入任何 CORS 头（fail-closed）。
#[tokio::test]
async fn grpc_web_h2_no_cors_headers_without_origin() -> anyhow::Result<()> {
    let addr = start_h2c_cors_server().await?;
    let body = grpc_web_request_body(&encode_msg(&upper_msg("n", 1)));
    let (parts, resp_body) = raw_h2_grpc_post(
        &addr,
        "/.streaming.v1.StreamOps/Upper",
        "application/grpc-web+proto",
        &[],
        body,
    )
    .await?;
    assert_eq!(parts.status.as_u16(), 200);
    assert!(header_value(&parts, "access-control-allow-origin").is_none());
    read_body_and_assert_ok(resp_body).await?;
    Ok(())
}

/// 原生 gRPC over h2 带 Origin：不受 CORS 配置影响（响应头无 CORS 注入，
/// RPC 照常成功）——原生 gRPC 客户端无浏览器跨域概念。
#[tokio::test]
async fn native_grpc_h2_not_affected_by_cors() -> anyhow::Result<()> {
    let addr = start_h2c_cors_server().await?;
    let body = grpc_web_request_body(&encode_msg(&upper_msg("g", 3)));
    let (parts, resp_body) = raw_h2_grpc_post(
        &addr,
        "/.streaming.v1.StreamOps/Upper",
        "application/grpc+proto",
        &[("origin", "https://browser.example"), ("te", "trailers")],
        body,
    )
    .await?;
    assert!(header_value(&parts, "access-control-allow-origin").is_none());
    read_body_and_assert_ok(resp_body).await?;
    Ok(())
}

/// 凭据态 CORS（origin=`*` + credentials=true）：响应镜像请求 Origin 而
/// 非缺失/通配（与 tower-http allow_origin(Any) + allow_credentials(true)
/// 语义一致），h1 grpc-web POST 生效。
#[tokio::test]
async fn cors_credentials_any_origin_mirrors_request_origin() -> anyhow::Result<()> {
    use potato::Headers;
    let addr = start_h1_cors_credentials_server().await?;
    let mut session = potato::client::Session::new();
    let body = grpc_web_request_body(&encode_msg(&upper_msg("m", 1)));
    let res = session
        .post(
            &format!("http://{addr}/.streaming.v1.StreamOps/Upper"),
            body,
            vec![
                Headers::Content_Type("application/grpc-web+proto".into()),
                Headers::Custom((
                    "origin".to_string(),
                    "https://app.example".to_string(),
                )),
            ],
        )
        .await?;
    assert_eq!(res.http_code, 200);
    let find_header = |name: &str| {
        res.headers
            .iter()
            .find(|(n, _)| n.as_ref().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_ref().to_string())
            .unwrap_or_default()
    };
    assert_eq!(find_header("access-control-allow-origin"), "https://app.example");
    assert_eq!(find_header("access-control-allow-credentials"), "true");
    Ok(())
}
