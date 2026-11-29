//! gRPC / gRPC-Web 运行时集成测试：手动 `GrpcDispatch` + `inventory` 注册，
//! 覆盖 h2c 回环（unary / server-streaming / 错误状态 / gzip 压缩帧）、
//! h1 普通路由共存与 gRPC-Web（二进制 / base64 text / JSON codec）。
// 默认 features 不含 grpc：非 grpc 构建下整体编译为空
#![cfg(feature = "grpc")]

use potato::grpc::{
    BoxGrpcFuture, GrpcChannel, GrpcContext, GrpcDispatch, GrpcResponse, MessageCodec, Status,
    Streaming,
};
use std::sync::{Arc, LazyLock};

const PATH_UNARY: &str = "/.test.Echo/Unary";
const PATH_STREAM: &str = "/.test.Echo/Stream";
const PATH_FAIL: &str = "/.test.Echo/Fail";
const PATHS: &[&str] = &[PATH_UNARY, PATH_STREAM, PATH_FAIL];

/// 测试用回声服务：Unary 原样回传载荷；Stream 回传 3 条带序号载荷；
/// Fail 返回 not_found。JSON codec 时 Unary 返回标记载荷以验证 codec 协商。
struct EchoDispatch;

impl GrpcDispatch for EchoDispatch {
    fn paths(&self) -> &'static [&'static str] {
        PATHS
    }

    fn dispatch(
        &self,
        path: &str,
        _ctx: GrpcContext,
        codec: MessageCodec,
        payload: Vec<u8>,
    ) -> BoxGrpcFuture<'_> {
        match path {
            p if p == PATH_UNARY => {
                let body = match codec {
                    MessageCodec::Proto => payload,
                    MessageCodec::Json => b"json-echo".to_vec(),
                };
                Box::pin(async move { GrpcResponse::Message(body) })
            }
            p if p == PATH_STREAM => Box::pin(async move {
                let (tx, rx) = Streaming::channel(4);
                tokio::spawn(async move {
                    for i in 0..3u8 {
                        if tx.send(Ok(vec![b'#', i])).await.is_err() {
                            return;
                        }
                    }
                });
                GrpcResponse::Stream(Box::pin(rx))
            }),
            p if p == PATH_FAIL => {
                Box::pin(async move { GrpcResponse::Error(Status::not_found("no such thing")) })
            }
            _ => Box::pin(async move {
                GrpcResponse::Error(Status::unimplemented("no such grpc method"))
            }),
        }
    }
}

static ECHO_LAZY: LazyLock<Arc<dyn GrpcDispatch>> =
    LazyLock::new(|| Arc::new(EchoDispatch));

potato::inventory::submit! {
    potato::grpc::GrpcServiceFlag::new(PATHS, &ECHO_LAZY)
}

/// 同端口普通 HTTP 路由（共存验证用）。
#[potato::http_get("/api/grpc_plain")]
async fn grpc_plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain ok")
}

fn write_data_frame(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    potato::grpc::wire::write_frame(&mut buf, potato::grpc::wire::FLAG_DATA, payload);
    buf
}

/// 解析 grpc-web 响应体：首个 DATA 帧载荷（二进制形态）。
fn first_data_payload(body: &[u8]) -> Option<Vec<u8>> {
    potato::grpc::wire::parse_frames(body)
        .ok()?
        .into_iter()
        .find(|f| f.flag & potato::grpc::wire::FLAG_TRAILERS == 0)
        .map(|f| f.payload.to_vec())
}

const H2C_ADDR: &str = "127.0.0.1:15601";
const H1_ADDR: &str = "127.0.0.1:15602";

#[tokio::test]
async fn grpc_h2c_loopback_unary_stream_status_gzip() {
    let mut server = potato::HttpServer::new(H2C_ADDR);
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    // 等待端口就绪
    for _ in 0..100 {
        if std::net::TcpListener::bind(H2C_ADDR).is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let channel = GrpcChannel::connect(&format!("http://{H2C_ADDR}")).expect("connect");

    // unary 回声（客户端声明 gzip，服务端压缩响应，验证压缩帧标志往返）
    let payload = write_data_frame(b"hello grpc");
    let resp = channel.invoke_unary(PATH_UNARY, payload).await.expect("unary");
    let frames = potato::grpc::wire::parse_frames(&resp).expect("frames");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].payload, b"hello grpc");

    // server-streaming：3 条带序号消息
    let stream = channel
        .invoke_server_streaming(PATH_STREAM, Vec::new())
        .await
        .expect("stream");
    let mut got = Vec::new();
    let mut s = stream;
    while let Some(item) = potato::grpc::Streaming::try_recv(&mut s) {
        got.push(item.expect("stream item"));
    }
    // try_recv 非阻塞，等待泵任务完成后再收尾
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    while let Some(item) = potato::grpc::Streaming::try_recv(&mut s) {
        got.push(item.expect("stream item"));
    }
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], vec![b'#', 0u8]);
    assert_eq!(got[2], vec![b'#', 2u8]);

    // 业务错误状态：dispatch 返回 not_found -> 客户端收到同码
    let err = channel
        .invoke_unary(PATH_FAIL, Vec::new())
        .await
        .expect_err("should fail");
    assert_eq!(err.code, potato::grpc::Status::NOT_FOUND);
    assert_eq!(err.message, "no such thing");

    // 未注册路径 -> unimplemented
    let err = channel
        .invoke_unary("/.test.Echo/Missing", Vec::new())
        .await
        .expect_err("should fail");
    assert_eq!(err.code, potato::grpc::Status::UNIMPLEMENTED);
}

#[tokio::test]
async fn grpc_h1_coexistence_and_grpc_web() {
    let mut server = potato::HttpServer::new(H1_ADDR);
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    for _ in 0..100 {
        if std::net::TcpListener::bind(H1_ADDR).is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 普通 HTTP 路由：gRPC 分发不拦截非 grpc content-type 请求
    let res = potato::get!("http://127.0.0.1:15602/api/grpc_plain").await.expect("plain get");
    assert_eq!(res.http_code, 200);

    // 普通 POST（带点号路径 + 二进制体）：GET 路由不接受 POST，404 即
    // 客户端栈本身可用（不炸协议层）
    let res = potato::post!(
        "http://127.0.0.1:15602/api/grpc_plain",
        b"plain-body".to_vec(),
        Content_Type = "text/plain"
    )
    .await
    .expect("plain post");
    assert_eq!(res.http_code, 404);

    // gRPC-Web 二进制：帧载荷回声
    let body = write_data_frame(b"web echo");
    let mut res = match potato::post!(
        "http://127.0.0.1:15602/.test.Echo/Unary",
        body,
        Content_Type = "application/grpc-web+proto"
    )
    .await
    {
        Ok(r) => r,
        Err(e) => panic!("grpc-web unary failed: {e:#}"),
    };
    assert_eq!(res.http_code, 200);
    let payload = first_data_payload(res.body.data().await).expect("data frame");
    assert_eq!(payload, b"web echo");

    // gRPC-Web text（base64）：请求与响应体均为 base64 编码帧
    let body = potato::grpc::base64_encode(&write_data_frame(b"text echo")).into_bytes();
    let mut res = potato::post!(
        "http://127.0.0.1:15602/.test.Echo/Unary",
        body,
        Content_Type = "application/grpc-web-text+proto"
    )
    .await
    .expect("grpc-web-text unary");
    assert_eq!(res.http_code, 200);
    let decoded = potato::grpc::base64_decode(std::str::from_utf8(res.body.data().await).expect("utf8"))
        .expect("base64");
    let payload = first_data_payload(&decoded).expect("data frame");
    assert_eq!(payload, b"text echo");

    // JSON codec：content-type +json 后缀 -> dispatch 收到 MessageCodec::Json
    let body = write_data_frame(b"{}");
    let mut res = potato::post!(
        "http://127.0.0.1:15602/.test.Echo/Unary",
        body,
        Content_Type = "application/grpc-web+json"
    )
    .await
    .expect("grpc-web json");
    assert_eq!(res.http_code, 200);
    let payload = first_data_payload(res.body.data().await).expect("data frame");
    assert_eq!(payload, b"json-echo");
}
