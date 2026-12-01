# gRPC / gRPC-Web

Potato 内置零依赖的 gRPC 与 gRPC-Web 支持：proto3 自研解析器在编译期生成消息编解码与服务/客户端代码，运行时与同端口普通 HTTP 路由共存。无需 protoc / prost / tonic。

## 与 tonic 的差异

| 方面 | potato | tonic |
| --- | --- | --- |
| well-known types | 一概映射原生 Rust 类型（Timestamp→SystemTime、StringValue→Option\<T>、Empty→无参、Struct/Value→serde_json 等） | 生成包装 struct |
| 非流式参数 | 请求消息顶层字段逐个打散为参数（客户端服务端对称，返回值不打散） | 整个 Request 消息一个参数 |
| 服务接口 | Controller 风格 trait（服务端实现 trait，客户端 `XxxClient` 实现同一 trait 可 mock） | service::Xxx trait |
| 上下文 | impl 内 `self.grpc_ctx()` 取客户端 IP / metadata / grpc-timeout / 传输形态 | tonic::Request 容器 |

## 快速上手

### 1. 工程配置

```toml
[dependencies]
potato = { version = "0.4", features = ["full"] }
tokio = { version = "1", features = ["full"] }

[build-dependencies]
potato-build = { path 或 crates.io 版本号 }
```

### 2. proto 文件（protos/greeter.proto）

```protobuf
syntax = "proto3";
package demo.v1;

message HelloRequest { string name = 1; }
message HelloReply { string message = 1; }

service Greeter {
  rpc SayHello(HelloRequest) returns (HelloReply);
  rpc LotsOfReplies(HelloRequest) returns (stream HelloReply);
}
```

### 3. build.rs

```rust
fn main() {
    potato_build::Builder::new()
        .add_proto("protos/greeter.proto")
        .compile()
        .unwrap();
}
```

生成代码写至 `$OUT_DIR/potato_grpc.rs`。import 非 well-known 文件时需额外 `add_proto`/`add_proto_str` 注册（import 名按注册名字符串匹配）。

### 4. 引入生成代码

```rust
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}
```

## 服务端

实现生成 trait，并用 `#[potato::grpc(构造表达式)]` 注册：

```rust
use pb::demo::v1::{Greeter, HelloReply};
use potato::grpc::{GrpcCtxAccess, Result, Streaming};

pub struct MyGreeter;

#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    async fn say_hello(&self, name: String) -> Result<HelloReply> {
        let ctx = self.grpc_ctx();          // 客户端地址 / metadata / 超时 / 传输形态
        println!("from {:?} via {:?}", ctx.client_addr(), ctx.transport());
        Ok(HelloReply { message: Some(format!("Hello, {name}!")), ..Default::default() })
    }

    // server-streaming：返回 Streaming<T>；推荐后台泵推送，避免 send 阻塞返回
    async fn lots_of_replies(&self, name: String) -> Result<Streaming<HelloReply>> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            for i in 0..5 {
                if tx.send(Ok(HelloReply { message: Some(format!("[{i}] hi, {name}")), ..Default::default() })).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:35200");
    server.configure(|ctx| ctx.use_handlers())?;
    server.serve_http2_without_encrypt().await     // 原生 gRPC（h2c 明文）+ gRPC-Web
}
```

要点：

- 服务实例为长生命周期单例，方法一律 `&self`；构造表达式延迟到首次 gRPC 请求执行。
- `serve_http2_without_encrypt()` 提供 h2 明文入口（`http://` 客户端）；`serve_https()` 走 TLS + ALPN h2（`https://` 客户端）。h1 端口自动支持 gRPC-Web（原生 gRPC 仅 h2）。
- 同端口普通 `#[http_get]` 路由共存：gRPC 分发只认 grpc 家族 content-type + 注册路径表，未命中回落普通管线。

## 客户端

生成的 `GreeterClient` 实现同一 trait（可对泛型 mock）：

```rust
use pb::demo::v1::{Greeter, GreeterClient};

let mut client = GreeterClient::connect("http://127.0.0.1:35200")?;   // https:// = TLS+ALPN
client.set_default_metadata(&[("authorization", "Bearer token")]);

let reply = client.say_hello("potato".to_string()).await?;
println!("{}", reply.message.unwrap_or_default());

// 调用级 metadata（链式）
let authed = client.with_metadata(&[("x-request-id", "demo-1")]);

// server-streaming：逐条拉取，流结束返回 None
let mut stream = client.lots_of_replies("potato".to_string()).await?;
while let Some(item) = stream.recv().await {
    match item {
        Ok(reply) => println!("{}", reply.message.unwrap_or_default()),
        Err(status) => eprintln!("stream error: {status}"),
    }
}
```

连接惰性建立，断线自动重连一次；metadata 同名覆盖，`te`/`content-type` 受保护。

## 参数打散规则

请求消息顶层字段一层打散（不递归），Rust 类型映射：

| proto | 生成参数形态 |
| --- | --- |
| 隐式 presence 标量 / 枚举 | 裸类型（缺省剥壳 `unwrap_or_default`） |
| `optional` 标量 / 消息 | `Option<T>` |
| `repeated` | `Vec<T>` |
| `map` | `HashMap<K, V>` |
| `oneof` | 成员枚举单参数 `Option<枚举>` |
| 嵌套 message 类型 | 嵌套 mod（`nested::Sub`） |
| well-known 顶层类型 | 原生映射（`Timestamp`→`SystemTime`、Wrapper→裸值 / `Option<T>`、`Empty`→无参） |
| 零字段消息 | 无参 |

返回值不打散：一概 `potato::grpc::Result<T>`（`Err` 即 Status，T 只写一个类型）——unary 返回 `Result<消息>`，server-streaming 返回 `Result<Streaming<消息>>`。

## 字段类型支持

- 全部 15 种标量：`double` `float` `int32` `int64` `uint32` `uint64` `sint32` `sint64` `fixed32` `fixed64` `sfixed32` `sfixed64` `bool` `string` `bytes`
- 枚举（含负值变体、allow_alias）、嵌套枚举 / 嵌套消息（生成嵌套 mod）、递归消息自动 Box
- `optional` / `repeated`（标量 packed）/ `map`（key 支持全部整数、bool、string）
- well-known：Timestamp、Duration、Empty、FieldMask、Any、Struct、Value、ListValue、九种 XxxValue 包装
- reserved / option / 注释 / package / import（well-known 内建，自定义 import 显式注册）

## gRPC-Web

浏览器侧经 gRPC-Web 访问，h1 / h2 均支持，无需额外配置：

| content-type | 形态 |
| --- | --- |
| `application/grpc-web+proto` | 二进制帧 |
| `application/grpc-web-text+proto` | 帧序列整体 base64 |
| `application/grpc-web+json` | JSON codec（仅服务端；客户端仅 proto 编码） |

## JSON codec

服务端支持 `+json` 后缀 content-type 协商：消息以 canonical proto JSON 编解码（字段名为 proto 原始字段名、64 位整数为字符串形态、bytes 为 base64、NaN/Infinity 为字符串）。

## 当前限制

- client-streaming / 双向流未实现（生成器编译期报错拒收），规划第三期
- rpc 输入/输出不能是枚举
- 客户端仅 proto 编码（不支持 +json 客户端）
- 压缩仅 gzip（帧标志位 + grpc-encoding 头双保险）
- 原生 gRPC 客户端仅 h2（h2c / TLS+ALPN）；h1 上仅 gRPC-Web（刻意设计）
- HTTP/3 无 gRPC 拦截点

## 完整示例

- `examples/grpc_demo/`：最小可运行工程（unary / Wrapper / server-streaming / Empty）
- `examples/grpc_fields_demo/`：全字段 conformance 工程——15 种标量 × 四种形态、oneof、嵌套、递归、well-known 全家桶、跨文件 import、gRPC-Web，客户端逐字段断言往返一致，可直接 `cargo run --bin server` + `cargo run --bin client` 验证
- 主仓回归：`cargo test --features full` 中的 `test_grpc_conformance.rs` 持续保障字段组合正确性
