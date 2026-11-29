// grpc_demo client：生成客户端（无需宏），签名与服务端对称打散。
use pb::demo::v1::{Greeter, GreeterClient};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // http:// = 明文 h2c prior knowledge；https:// = TLS + ALPN h2（同步调用，惰性建连）
    let mut client = GreeterClient::connect("http://127.0.0.1:35200")
        .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
    client.set_default_metadata(&[("authorization", "Bearer demo-token")]);

    // unary
    let reply = client.say_hello("potato".to_string()).await?;
    println!("say_hello -> {}", reply.message.unwrap_or_default());

    // 调用级链式 metadata（返回携带覆盖头的轻量句柄）
    let authed = client.with_metadata(&[("x-request-id", "demo-1")]);
    let squared = authed.square(6.0).await?;
    println!("square(6) -> {squared:?}");

    // server-streaming（阻塞逐条拉取，流结束返回 None）
    let mut stream = client.lots_of_replies("potato".to_string(), 5).await?;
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
    //（potato 普通客户端 h2 仅支持 TLS；共存的回归验证见 tests/test_grpc_runtime.rs）
    println!("plain http -> coexists (verify via curl --http2-prior-knowledge)");

    Ok(())
}
