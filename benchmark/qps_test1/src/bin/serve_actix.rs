//! serve_actix — actix-web 4 hello world 对手方，端口 18086。
//!
//! TLS 模式（同一端口，明文/TLS 二选一不同时监听，roster 脚本端口可复用）：
//!   serve_actix               # 明文 18086（默认，行为零变化）
//!   serve_actix 18086         # 明文自定端口
//!   serve_actix tls           # TLS 18086
//!   serve_actix tls 18087     # TLS 自定端口
//!   SERVE_TLS=1 serve_actix   # env 开关进 TLS（端口仍取数字参数或默认值）
//!
//! TLS 证书与 serve2 potato-tls 变体、bench2 BENCH_TLS=1 对齐：
//! /tmp/potato_tls_bench/{cert.pem,key.pem}（缺失则 rcgen 生成，SAN=localhost），
//! bench2 侧 SNI=localhost、信任根 cert.pem，无需改代码即可连。

use actix_web::{web, App, HttpResponse, HttpServer};
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;

async fn hello() -> HttpResponse {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .insert_header(("Server", "serve_actix"))
        .body("Hello, World!")
}

/// 解析参数：位置段 "tls" 进 TLS 模式，纯数字段作端口；SERVE_TLS=1 同样进 TLS。
fn parse_args() -> (bool, u16) {
    let mut tls = std::env::var("SERVE_TLS").as_deref() == Ok("1");
    let mut port = 18086;
    for arg in std::env::args().skip(1) {
        if arg.eq_ignore_ascii_case("tls") {
            tls = true;
        } else if let Ok(p) = arg.parse() {
            port = p;
        }
    }
    (tls, port)
}

/// 加载/生成自签证书并构建 rustls ServerConfig（与 serve2 potato-tls 变体
/// 同一落盘约定；rustls 全仓仅启用 ring provider 特性，builder() 自动选定）。
fn tls_server_config() -> std::io::Result<ServerConfig> {
    let dir = std::path::Path::new("/tmp/potato_tls_bench");
    std::fs::create_dir_all(dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    if !cert_path.exists() || !key_path.exists() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        std::fs::write(&cert_path, cert.cert.pem())?;
        std::fs::write(&key_path, cert.signing_key.serialize_pem())?;
    }
    let certs: Vec<CertificateDer> = CertificateDer::pem_file_iter(&cert_path)
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| std::io::Error::other(e.to_string()))
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let (tls, port) = parse_args();
    if tls {
        let cfg = tls_server_config()?;
        println!("serve_actix listening on 0.0.0.0:{port} (GET /hello, https)");
        HttpServer::new(|| App::new().route("/hello", web::to(hello)))
            .workers(12)
            .bind_rustls_0_23(("0.0.0.0", port), cfg)?
            .run()
            .await
    } else {
        println!("serve_actix listening on 0.0.0.0:{port} (GET /hello)");
        HttpServer::new(|| App::new().route("/hello", web::to(hello)))
            .workers(12)
            .bind(("0.0.0.0", port))?
            .run()
            .await
    }
}
