// serve_may_wfb <端口> — may_minihttp 榜单同形复刻（WFB rust/may_minihttp/src/main.rs 逐行同源）
// 用途：本地量化榜首框架与 potato 共享拓扑 d1 的差距构成。
// 处理路径：may 协程每连接任务 + 阻塞式 IO（WouldBlock 才 wait_io）、
// 贪心读到缓冲满、响应 encode 进连续缓冲后单次 write、零 timer。
use std::io;

use may_minihttp::{HttpServer, HttpService, Request, Response};

#[derive(Clone)]
struct WebFramework;

impl HttpService for WebFramework {
    fn call(&mut self, req: Request, rsp: &mut Response) -> io::Result<()> {
        let method = req.method();
        let path = req.path();

        match (method, path) {
            ("GET", "/") => {
                rsp.header("Content-Type: text/plain");
            }
            (method_, path_) if path_.starts_with("/user") => {
                if method_ == "GET" {
                    let id = path_.split("/").last().unwrap();
                    rsp.header("Content-Type: text/plain");
                    rsp.body_mut().extend_from_slice(id.as_bytes());
                } else if method_ == "POST" {
                    rsp.status_code(200, "OK");
                }
            }
            ("POST", "/user") => {
                rsp.header("Content-Type: text/plain");
            }
            _ => {
                rsp.status_code(404, "Not Found");
            }
        }

        Ok(())
    }
}

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18087);
    let ip = std::env::var("SRV_BIND_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{}:{}", ip, port);
    let http_server = HttpServer(WebFramework);
    let server = http_server.start(addr).unwrap();
    server.join().unwrap();
}
