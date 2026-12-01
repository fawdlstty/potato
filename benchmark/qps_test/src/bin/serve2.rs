// serve2 <端口> — potato 压测服务端
// /hello  : 静态模板快路径（宏自动登记要求：零参、同步、-> &'static str、
//           单一字符串字面量函数体；async 形态不登记模板，故此处用同步 fn）
// /pipe   : 普通管线（-> String，不命中模板）
#[potato::http_get("/hello")]
fn hello() -> &'static str {
    "Hello, World!"
}

#[potato::http_get("/pipe")]
async fn pipe() -> String {
    "Hello, World!".to_string()
}

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18080);
    // 默认 127.0.0.1（原生 Linux 环回）；SRV_BIND_IP 可覆盖（WSL2 走 docker0 口径用）
    let ip = std::env::var("SRV_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{}:{}", ip, port);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async move {
        let mut server = potato::HttpServer::new(addr);
        // 极简响应头模式（须在 serve 前设置；响应/模板字节形态按开启时刻固化）
        server.ultraspeed(true);
        if let Err(e) = server.serve_http().await {
            eprintln!("serve_http error: {e:#}");
            std::process::exit(1);
        }
    });
}
