//! serve_hyper — hyper 1.x hello world 对手方，端口 18084。
//! 启动时格式化一次 RFC1123 Date，每响应复用（静态 Date 头对齐字节）。

use std::net::SocketAddr;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, CONTENT_TYPE, DATE, SERVER};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ConnBuilder;

const BODY: &[u8] = b"Hello, World!";

fn main() -> anyhow::Result<()> {
    let date = worker::rfc1123_date_now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(12)
        .enable_all()
        .build()?;
    runtime.block_on(serve(date))
}

async fn serve(date: String) -> anyhow::Result<()> {
    let addr = SocketAddr::from(([0, 0, 0, 0], 18084));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("serve_hyper listening on 0.0.0.0:18084 (GET /hello)");
    loop {
        let (stream, _) = listener.accept().await?;
        let date = date.clone();
        tokio::task::spawn(async move {
            let svc = service_fn(move |req: Request<Incoming>| {
                let date = date.clone();
                async move { Ok::<_, std::convert::Infallible>(handle(req, date)) }
            });
            let _ = ConnBuilder::new(TokioExecutor::new())
                .http1()
                // 流水线响应尽快冲刷：hyper h1 默认滞留合并窗口，depth=8 下
                // 实测塌到 ~25k QPS（对手方口径必须取其合法最快形态）
                .pipeline_flush(true)
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });
    }
}

fn handle(_req: Request<Incoming>, date: String) -> Response<Full<Bytes>> {
    Response::builder()
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(DATE, date)
        .header(SERVER, "serve_hyper")
        .header(CONNECTION, "keep-alive")
        .body(Full::new(Bytes::from_static(BODY)))
        .expect("static response build cannot fail")
}
