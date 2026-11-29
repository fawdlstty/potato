// 36：gRPC 客户端示例（potato-build 生成 GreeterClient，与服务端签名对称打散）
//
// 本文件是文档示例（examples 目录不挂 cargo），可运行工程见 examples/grpc_demo/：
// cargo run -p grpc_demo --bin client
//
// 客户端无需宏、生成即可用；GreeterClient 实现与服务端相同的生成 trait，
// 业务代码可对 `G: Greeter` 泛型编程（测试用假实现替换真客户端）。

use pb::demo::v1::{Greeter, GreeterClient};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // http:// = 明文 h2c prior knowledge；https:// = TLS + ALPN h2（同步调用，惰性建连）
    let mut client = GreeterClient::connect("http://127.0.0.1:35200")
        .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
    // 客户端级默认 metadata（覆盖同名内置头）
    client.set_default_metadata(&[("authorization", "Bearer demo-token")]);

    // unary：参数与服务端对称打散
    let reply = client.say_hello("potato".to_string()).await?;
    println!(
        "say_hello -> {}",
        reply.message.unwrap_or_default()
    );

    // Wrapper 请求裸传 f64，响应 Option<f64>；调用级链式 metadata（覆盖头句柄，共享底层连接）
    let authed = client.with_metadata(&[("x-request-id", "demo-1")]);
    let squared = authed.square(6.0).await?;
    println!("square(6) -> {squared:?}");

    // server-streaming（阻塞逐条拉取，流结束返回 None）
    let mut stream = client
        .lots_of_replies("potato".to_string(), 5)
        .await?;
    while let Some(item) = stream.recv().await {
        match item {
            Ok(reply) => println!("stream -> {}", reply.message.unwrap_or_default()),
            Err(status) => println!("stream error: {status}"),
        }
    }

    // Empty -> 无参
    client.ping().await?;
    println!("ping -> ok");

    // 同端口普通路由共存：serve_http2_without_encrypt 是纯 h2 栈，普通客户端用
    // `curl --http2-prior-knowledge http://127.0.0.1:35200/api/plain` 验证
    //（共存的回归验证见 tests/test_grpc_runtime.rs）
    println!("plain http -> coexists (verify via curl --http2-prior-knowledge)");

    Ok(())
}
