# potato

![version](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Ffawdlstty%2Fpotato%2Fmain%2F/potato/Cargo.toml&query=package.version&label=version)
![status](https://img.shields.io/github/actions/workflow/status/fawdlstty/potato/rust.yml)

[English](README.md) | 简体中文

高性能、简洁语法的 HTTP 框架，支持 HTTP/1.1、HTTP/2、HTTP/3。

# 用法

[在线文档](https://potato.fawdlstty.com)

加入库的引用：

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

零依赖编译期生成（无需 protoc / tonic），与同端口普通路由共存，详见[文档](https://potato.fawdlstty.com/guide/11_grpc.html)。

```rust
#[potato::grpc(MyGreeter)]
impl Greeter for MyGreeter {
    async fn say_hello(&self, name: String) -> Result<HelloReply, potato::grpc::Status> {
        Ok(HelloReply { message: Some(format!("Hello, {name}!")), ..Default::default() })
    }
}

// server.serve_http2_without_encrypt().await  // gRPC (h2c) + gRPC-Web + 普通路由同端口
```

### 更多示例

请参考：<https://github.com/fawdlstty/potato/tree/main/examples>

