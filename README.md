# potato

![version](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Ffawdlstty%2Fpotato%2Fmain%2F/potato/Cargo.toml&query=package.version&label=version)
![status](https://img.shields.io/github/actions/workflow/status/fawdlstty/potato/rust.yml)

English | [简体中文](README.zh.md)

High-performance, concise HTTP framework with HTTP/1.1, HTTP/2, and HTTP/3 support.

# Usage

[Online Documentation](https://potato.fawdlstty.com)

Add the library reference:

```sh
cargo add potato --features full
cargo add tokio --features full
```

### Hello Server

```rust
// http://127.0.0.1:8080/hello
#[potato::http_get("/hello")]
async fn hello() -> potato::HttpResponse {
    potato::HttpResponse::html("hello world")
}

#[tokio::main]
async fn main() {
    let mut server = potato::HttpServer::new("0.0.0.0:8080");
    _ = server.serve_http().await;
}
```

### Hello Client

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut res = potato::get!("https://www.fawdlstty.com").await?;
    println!("{}", String::from_utf8(res.body.data().await.to_vec())?);
    Ok(())
}
```

### gRPC / gRPC-Web

Zero-dependency compile-time codegen (no protoc / tonic), coexisting with normal routes on the same port. See the [documentation](https://potato.fawdlstty.com/en/guide/11_grpc.html).

```rust
#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    async fn say_hello(&self, name: String) -> Result<HelloReply, potato::grpc::Status> {
        Ok(HelloReply { message: Some(format!("Hello, {name}!")), ..Default::default() })
    }
}

// server.serve_http2_without_encrypt().await  // gRPC (h2c) + gRPC-Web + plain routes on one port
```

### More Examples

Please refer to: <https://github.com/fawdlstty/potato/tree/main/examples>

