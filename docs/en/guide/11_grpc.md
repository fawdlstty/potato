# gRPC / gRPC-Web

Potato ships zero-dependency gRPC and gRPC-Web support: a hand-written proto3 parser generates message codecs and service/client code at compile time, and the runtime coexists with ordinary HTTP routes on the same port. No protoc / prost / tonic required.

## Differences from tonic

| Aspect | potato | tonic |
| --- | --- | --- |
| Well-known types | Always mapped to native Rust types (Timestamp→SystemTime, StringValue→Option\<T>, Empty→no parameter, Struct/Value→serde_json, etc.) | Generates wrapper structs |
| Non-streaming params | Top-level request fields are spread into individual parameters (symmetric on client and server; responses are not spread) | One Request message parameter |
| Service interface | Controller-style trait (server implements the trait, client `XxxClient` implements the same trait, mockable) | service::Xxx trait |
| Context | `self.grpc_ctx()` inside the impl for client IP / metadata / grpc-timeout / transport | tonic::Request container |

## Quick Start

### 1. Project setup

```toml
[dependencies]
potato = { version = "0.4", features = ["full"] }
tokio = { version = "1", features = ["full"] }

[build-dependencies]
potato-build = { path or crates.io version }
```

### 2. Proto file (protos/greeter.proto)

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

Generated code goes to `$OUT_DIR/potato_grpc.rs`. For custom (non well-known) imports, register each file with `add_proto`/`add_proto_str` — import names are matched against the registered name strings.

### 4. Include generated code

```rust
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}
```

## Server

Implement the generated trait and register it with `#[potato::grpc(constructor expression)]`:

```rust
use pb::demo::v1::{Greeter, HelloReply};
use potato::grpc::{GrpcCtxAccess, Result, Streaming};

pub struct MyGreeter;

#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    async fn say_hello(&self, name: String) -> Result<HelloReply> {
        let ctx = self.grpc_ctx();          // client addr / metadata / timeout / transport
        println!("from {:?} via {:?}", ctx.client_addr(), ctx.transport());
        Ok(HelloReply { message: Some(format!("Hello, {name}!")), ..Default::default() })
    }

    // Server-streaming: return Streaming<T>; prefer a background pump so sends
    // cannot block the response from returning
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
    server.serve_http2_without_encrypt().await     // Native gRPC (h2c cleartext) + gRPC-Web
}
```

Notes:

- The service instance is a long-lived singleton; every method takes `&self`. The constructor expression is deferred until the first gRPC request.
- `serve_http2_without_encrypt()` provides the plaintext h2 entry (for `http://` clients); `serve_https()` uses TLS + ALPN h2 (for `https://` clients). h1 ports automatically support gRPC-Web (native gRPC is h2 only).
- Ordinary `#[http_get]` routes coexist on the same port: gRPC dispatch only claims grpc-family content-types against the registered path table; anything else falls through to the normal pipeline.

## Client

The generated `GreeterClient` implements the same trait (mockable via generics):

```rust
use pb::demo::v1::{Greeter, GreeterClient};

let mut client = GreeterClient::connect("http://127.0.0.1:35200")?;   // https:// = TLS+ALPN
client.set_default_metadata(&[("authorization", "Bearer token")]);

let reply = client.say_hello("potato".to_string()).await?;
println!("{}", reply.message.unwrap_or_default());

// Per-call metadata (chained)
let authed = client.with_metadata(&[("x-request-id", "demo-1")]);

// Server-streaming: pull item by item; None at end of stream
let mut stream = client.lots_of_replies("potato".to_string()).await?;
while let Some(item) = stream.recv().await {
    match item {
        Ok(reply) => println!("{}", reply.message.unwrap_or_default()),
        Err(status) => eprintln!("stream error: {status}"),
    }
}
```

Connections are established lazily and reconnect once on failure; metadata overrides by name, `te`/`content-type` are protected.

## Parameter Spreading Rules

Top-level request fields are spread one level deep (not recursively). Rust type mapping:

| proto | Generated parameter |
| --- | --- |
| Implicit-presence scalar / enum | Bare type (missing shells off via `unwrap_or_default`) |
| `optional` scalar / message | `Option<T>` |
| `repeated` | `Vec<T>` |
| `map` | `HashMap<K, V>` |
| `oneof` | Single parameter of the member enum, `Option<Enum>` |
| Nested message types | Nested mods (`nested::Sub`) |
| Well-known top-level types | Native mapping (`Timestamp`→`SystemTime`, Wrapper→bare value / `Option<T>`, `Empty`→no parameter) |
| Zero-field message | No parameters |

Return values are never spread: always `potato::grpc::Result<T>` (`Err` is `Status`, one type parameter) — unary returns `Result<Message>`, server-streaming returns `Result<Streaming<Message>>`.

## Supported Field Types

- All 15 scalars: `double` `float` `int32` `int64` `uint32` `uint64` `sint32` `sint64` `fixed32` `fixed64` `sfixed32` `sfixed64` `bool` `string` `bytes`
- Enums (negative values, allow_alias), nested enums / nested messages (generated as nested mods), recursive messages auto-Boxed
- `optional` / `repeated` (packed scalars) / `map` (keys: all integers, bool, string)
- Well-known: Timestamp, Duration, Empty, FieldMask, Any, Struct, Value, ListValue, and the nine XxxValue wrappers
- reserved / option / comments / package / import (well-known built in; custom imports registered explicitly)

## gRPC-Web

For browser-side access over gRPC-Web; supported on both h1 and h2 with no extra configuration:

| content-type | Form |
| --- | --- |
| `application/grpc-web+proto` | Binary frames |
| `application/grpc-web-text+proto` | Whole frame sequence base64-encoded |
| `application/grpc-web+json` | JSON codec (server side only; client sends proto only) |

## JSON Codec

The server negotiates `+json` content-types: messages are encoded as canonical proto JSON (field names are the original proto names, 64-bit integers as strings, bytes as base64, NaN/Infinity as strings).

## Current Limitations

- Client-streaming / bidirectional streaming are not implemented (the generator rejects them at compile time); planned for phase 3
- rpc input/output types cannot be enums
- Client only encodes proto (no +json client)
- Compression is gzip only (frame flag + grpc-encoding header as double insurance)
- Native gRPC client is h2 only (h2c / TLS+ALPN); h1 carries gRPC-Web only (by design)
- No gRPC interception on HTTP/3

## Full Examples

- `examples/grpc_demo/`: minimal runnable project (unary / Wrapper / server-streaming / Empty)
- `examples/grpc_fields_demo/`: full-field conformance project — 15 scalars × four forms, oneof, nesting, recursion, the whole well-known family, cross-file imports, gRPC-Web; the client asserts round-trip equality field by field. Run with `cargo run --bin server` + `cargo run --bin client`
- Regression in the main repo: `test_grpc_conformance.rs` in `cargo test --features full` continuously guards field-combination correctness
