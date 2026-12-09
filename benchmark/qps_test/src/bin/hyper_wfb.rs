//! hyper 榜单形态复刻台：与榜单仓 rust/hyper 同构（http1::Builder +
//! pipeline_flush + TokioIo + multi-thread runtime），GET / + POST /user
//! 空响应。WFB_BYTES=62 时附加 Connection: keep-alive 头（对齐 potato 62B
//! 字节形态，分离引擎差与字节差）；默认自然形态 ≈36B。
#![deny(unsafe_code)]

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Bytes;
use hyper::header::{HeaderValue, CONNECTION};
use hyper::server;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18101);
    let bytes62 = std::env::var("WFB_BYTES").as_deref() == Ok("62");
    let listener = TcpListener::bind(("0.0.0.0", port)).await.expect("bind failed");
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let _ = stream.set_nodelay(true);
        let io = TokioIo::new(stream);
        tokio::task::spawn(async move {
            let _ = server::conn::http1::Builder::new()
                .pipeline_flush(true)
                .serve_connection(io, service_fn(move |req| async move {
                    handle(req, bytes62).await
                }))
                .await;
        });
    }
}

async fn handle(
    req: Request<hyper::body::Incoming>,
    bytes62: bool,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    let mut resp = match (req.method(), req.uri().path()) {
        (&Method::GET, "/") | (&Method::POST, "/user") => Response::new(empty()),
        _ => {
            let mut r = Response::new(empty());
            *r.status_mut() = hyper::StatusCode::NOT_FOUND;
            r
        }
    };
    if bytes62 {
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    Ok(resp)
}

#[inline]
fn empty() -> BoxBody<Bytes, hyper::Error> {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

// 榜单原版另有 full()（GET /user/{id} 回显），SHARED_ROUTES 用不到，略。
#[allow(dead_code)]
#[inline]
fn full<T: Into<Bytes>>(chunk: T) -> BoxBody<Bytes, hyper::Error> {
    Full::new(chunk.into())
        .map_err(|never| match never {})
        .boxed()
}
