// 35：gRPC / gRPC-Web 服务端示例（potato-build 生成 + #[potato::grpc] 注册 + serve_http2_without_encrypt）
//
// 本文件是文档示例（examples 目录不挂 cargo），可运行工程见 examples/grpc_demo/，
// 配套 protos/greeter.proto 与 build.rs：
//
// ```rust
// // build.rs
// fn main() {
//     potato_build::Builder::new()
//         .add_proto("protos/greeter.proto")
//         .compile()
//         .unwrap();
// }
//
// // src 某处
// pub mod pb { include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs")); }
// ```
//
// 生成契约（potato-build 打散规则）：
// - 请求消息顶层字段逐个打散为方法参数（一层不递归）；Empty/零字段消息 -> 无参；
//   oneof -> 其成员枚举单参数；optional -> Option；implicit -> 裸类型；
// - 返回值不打散；server-streaming 返回 Streaming<Resp>；
// - well-known types 原生映射（Timestamp -> SystemTime、StringValue -> Option<T> 等）。
//
// 传输：gRPC 分发只认本服务注册的路径表；同端口普通 HTTP 路由零影响（共存）。
// 运行：cargo run -p grpc_demo --bin server（见 grpc_demo 工程）

use pb::demo::v1::{Greeter, HelloReply, StreamReq};

use potato::grpc::{GrpcCtxAccess, Status, Streaming};

/// gRPC 服务实现（长生命周期单例，方法一律 &self）；
/// 上下文（客户端 IP / metadata / grpc-timeout / 传输形态）经 self.grpc_ctx() 获取。
pub struct MyGreeter;

// 宏注册：标注在业务 impl 块上；构造表达式延迟到首次 gRPC 请求执行；
// 展开物 = GrpcCtxAccess 挂载 + GrpcDispatch 包装类型 + inventory 注册
//（路径表来自生成 trait 的关联常量）。
#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    /// rpc SayHello(HelloRequest) returns (HelloReply)
    /// HelloRequest { string name = 1; } -> 打散为单参数 name: String
    async fn say_hello(&self, name: String) -> Result<HelloReply, Status> {
        let ctx = self.grpc_ctx();
        let transport = ctx.transport();
        println!("say_hello from {:?} via {transport:?}", ctx.client_addr());
        Ok(HelloReply {
            message: Some(format!("Hello, {name}!")),
            ..Default::default()
        })
    }

    /// rpc Square(google.protobuf.DoubleValue) returns (google.protobuf.DoubleValue)
    /// Wrapper 请求裸传 f64；响应为 Option<f64>（None = 未设置）
    async fn square(&self, v: f64) -> Result<Option<f64>, Status> {
        Ok(Some(v * v))
    }

    /// rpc LotsOfReplies(StreamReq) returns (stream HelloReply)
    /// server-streaming：Streaming::channel 构造响应流
    async fn lots_of_replies(&self, name: String, count: i32) -> Result<Streaming<HelloReply>, Status> {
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

    /// rpc Ping(google.protobuf.Empty) returns (google.protobuf.Empty)
    /// Empty 请求 -> 无参；Empty 响应 -> ()
    async fn ping(&self) -> Result<(), Status> {
        Ok(())
    }
}

// 同端口普通 HTTP 路由共存：gRPC 分发只认 content-type 是 grpc 家族且路径在
// 注册表内的请求，其余原样走普通管线。
#[potato::http_get("/api/plain")]
async fn plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain http response, coexists with grpc on the same port")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:35200");
    server.configure(|ctx| {
        ctx.use_handlers();
    });
    println!("gRPC (h2c):     127.0.0.1:35200 /demo.v1.Greeter/SayHello");
    println!("gRPC-Web:       127.0.0.1:35200 /demo.v1.Greeter/*（h1/h2 皆可）");
    println!("plain HTTP:     http://127.0.0.1:35200/api/plain（共存验证）");
    server.serve_http2_without_encrypt().await
}
