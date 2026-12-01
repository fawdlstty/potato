//! serve_may — may + may_minihttp hello world 对手方，端口 18087。

use std::io;

use may_minihttp::{HttpServer, HttpService, Request, Response};

#[derive(Clone)]
struct Hello;

impl HttpService for Hello {
    fn call(&mut self, _req: Request, rsp: &mut Response) -> io::Result<()> {
        rsp.header("Content-Type: text/html; charset=utf-8")
            .body("Hello, World!");
        Ok(())
    }
}

fn main() {
    println!("serve_may listening on 0.0.0.0:18087 (GET /hello)");
    may::config().set_workers(12);
    let server = HttpServer(Hello)
        .start("0.0.0.0:18087")
        .expect("serve_may bind failed");
    server.join().expect("serve_may server exited");
}
