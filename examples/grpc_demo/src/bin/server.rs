// grpc_demo server：serve_http2_without_encrypt + 同端口普通路由共存。
use pb::demo::v1::{Greeter, HelloReply};
use potato::grpc::{GrpcCtxAccess, Status, Streaming};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

/// 服务实现（长生命周期单例，方法一律 &self）；上下文经 self.grpc_ctx()。
pub struct MyGreeter;

// 宏注册：构造表达式延迟到首次 gRPC 请求执行；展开物 = GrpcCtxAccess 挂载 +
// GrpcDispatch 包装 + inventory 注册。
#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    async fn say_hello(&self, name: String) -> Result<HelloReply, Status> {
        let ctx = self.grpc_ctx();
        println!(
            "say_hello from {:?} via {:?}",
            ctx.client_addr(),
            ctx.transport()
        );
        Ok(HelloReply {
            message: Some(format!("Hello, {name}!")),
            ..Default::default()
        })
    }

    // DoubleValue 请求裸传 f64，响应 Option<f64>
    async fn square(&self, v: f64) -> Result<Option<f64>, Status> {
        Ok(Some(v * v))
    }

    async fn lots_of_replies(
        &self,
        name: String,
        count: i32,
    ) -> Result<Streaming<HelloReply>, Status> {
        let (tx, rx) = Streaming::channel(16);
        for i in 0..count.max(0) {
            let msg = HelloReply {
                message: Some(format!("[{i}] hi, {name}")),
                ..Default::default()
            };
            if tx.send(Ok(msg)).await.is_err() {
                break;
            }
        }
        Ok(rx)
    }

    // Empty -> 无参 / 返回 ()
    async fn ping(&self) -> Result<(), Status> {
        Ok(())
    }
}

// 同端口普通 HTTP 路由（gRPC 分发只认 grpc 家族 content-type + 注册路径表）。
#[potato::http_get("/api/plain")]
async fn plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain http response, coexists with grpc on the same port")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:35200");
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .map_err(|e| anyhow::anyhow!("configure failed: {e}"))?;
    println!("gRPC (h2c): 127.0.0.1:35200 /demo.v1.Greeter/*");
    println!("plain HTTP: http://127.0.0.1:35200/api/plain");
    server.serve_http2_without_encrypt().await
}
