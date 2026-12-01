//! serve_axum — axum 0.8 hello world 对手方，端口 18085。
//! 启动时格式化一次 RFC1123 Date，每响应复用（静态 Date 头对齐字节）。

use std::sync::OnceLock;

use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;

static DATE: OnceLock<String> = OnceLock::new();

fn date() -> &'static str {
    DATE.get_or_init(worker::rfc1123_date_now)
}

async fn hello() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::DATE, date()),
            (header::SERVER, "serve_axum"),
            (header::CONNECTION, "keep-alive"),
        ],
        "Hello, World!",
    )
}

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(12)
        .enable_all()
        .build()?;
    runtime.block_on(serve())
}

async fn serve() -> anyhow::Result<()> {
    let app = Router::new().route("/hello", get(hello));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:18085").await?;
    println!("serve_axum listening on 0.0.0.0:18085 (GET /hello)");
    // 手动接 hyper-util 连接层：axum::serve 不暴露 pipeline_flush，depth=8
    // 流水线响应滞留合并窗口塌到 ~25k QPS；对手方口径必须取其合法最快形态
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::task::spawn(async move {
            let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                let mut app = app.clone();
                async move {
                    use tower::Service as _;
                    app.call(req.map(axum::body::Body::new)).await
                }
            });
            let _ = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                .http1()
                .pipeline_flush(true)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                .await;
        });
    }
}
