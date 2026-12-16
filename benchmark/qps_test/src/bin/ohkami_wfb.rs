// ohkami_wfb <端口> — ohkami(0.24, rt_tokio) web-frameworks-benchmark 同形复刻台
// 与榜单仓 rust/ohkami-tokio/src/main.rs 逐行同源（三路由同形），仅端口
// 参数化以便 ABBA 对拍。ohkami 侧无任何调优开关（上游原样）。
use ohkami::prelude::*;

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000);
    let addr = format!("0.0.0.0:{port}");
    Ohkami::new((
        "/".GET(async || { Response::OK() }),
        "/user".POST(async || { Response::OK() }),
        "/user/:id".GET(async |Path(id): Path<String>| { id }),
    ))
    .howl(addr)
    .await
}
