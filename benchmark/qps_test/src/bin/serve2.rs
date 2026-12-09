// serve2 <端口> — potato 压测服务端
// /hello  : 静态模板快路径（宏自动登记要求：零参、同步、-> &'static str、
//           单一字符串字面量函数体；async 形态不登记模板，故此处用同步 fn）
// /pipe   : 普通管线（-> String，不命中模板）
// 以下四条为 web-frameworks-benchmark（the-benchmarker/web-frameworks）
// 受测路由的同形复刻（当前 SHARED_ROUTES = GET / + POST /user，
// /user/{id} 与 /serialization 为 v2 全量切换后的受测路由，先备着）：
// 处理逻辑与榜单仓 rust/potato/src/main.rs 逐行同源，仅去掉 serde/sha2
// 依赖未覆盖的两条 POST 路由（deserialization/upload 未受测不加）。
#[potato::http_get("/hello")]
fn hello() -> &'static str {
    "Hello, World!"
}

// 模板路径 × 空 body：与 / （管线空响应）构成「路径形态」单变量对照，
// 验证「GET / 改 &'static str 模板登记」提案的本地收益
#[potato::http_get("/tpl")]
fn tpl() -> &'static str {
    ""
}

#[potato::http_get("/pipe")]
async fn pipe() -> String {
    "Hello, World!".to_string()
}

fn code(status: u16) -> potato::HttpResponse {
    let mut r = potato::HttpResponse::empty();
    r.http_code = status;
    r
}

/// ultraspeed 模式响应不带默认头，JSON 响应需显式补 Content-Type
fn json(mut r: potato::HttpResponse) -> potato::HttpResponse {
    r.add_header("Content-Type".into(), "application/json".into());
    r
}

#[potato::http_get("/")]
fn wfb_index() -> potato::HttpResponse {
    potato::HttpResponse::empty()
}

#[potato::http_post("/user")]
fn wfb_create_user() -> potato::HttpResponse {
    potato::HttpResponse::empty()
}

#[potato::http_get("/user/{id}")]
fn wfb_get_user(id: String) -> potato::HttpResponse {
    if id.len() == 8 && id.bytes().all(|b| b.is_ascii_digit()) {
        json(potato::HttpResponse::json(format!(r#"{{"id":"{id}"}}"#)))
    } else {
        code(400)
    }
}

#[potato::http_get("/serialization")]
fn wfb_serialization(req: &mut potato::HttpRequest) -> potato::HttpResponse {
    use potato::utils::string::StringExt;
    let Some(q) = req.raw_query() else { return code(400) };
    let mut parts = q.split('&');
    let Some((name, value)) = parts.next().and_then(|s| s.split_once('=')) else {
        return code(400);
    };
    if parts.next().is_some() || name.url_decode() != "seed" {
        return code(400);
    }
    let seed = value.url_decode();
    if seed.len() != 8 || !seed.bytes().all(|b| b.is_ascii_lowercase()) {
        return code(400);
    }
    let mut body = String::with_capacity(2 + 100 * (14 + seed.len()));
    body.push('[');
    for _ in 0..100 {
        body.push_str(r#"{"seed":""#);
        body.push_str(&seed);
        body.push_str("\"},");
    }
    body.pop();
    body.push(']');
    json(potato::HttpResponse::json(body))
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
