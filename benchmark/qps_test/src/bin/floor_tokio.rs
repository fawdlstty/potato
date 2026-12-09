//! 极简 tokio 地板服务器：与 potato 相同拓扑（SO_REUSEPORT + per-core
//! current-thread runtime + ultraspeed 62B 响应），不做任何 HTTP 解析与
//! 响应构造——每请求 read → write 固定字节。用于测出 tokio 引擎税地板。
//! 用法：floor_tokio <port>；BENCH2 对照 bench2 <port> 128 5 1 /
#![deny(unsafe_code)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// potato ultraspeed GET / 响应字节（62B 同形）
const RESP: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n";

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(18071);
    let addr = format!("0.0.0.0:{port}");
    let std_listener = make_reuse_listener(&addr).expect("bind failed");
    let nworkers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut handles = Vec::with_capacity(nworkers);
    for _ in 0..nworkers {
        let l = std_listener.try_clone().expect("clone listener");
        handles.push(std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(l).expect("to tokio listener");
                loop {
                    let (stream, _) = match l.accept().await {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let _ = stream.set_nodelay(true);
                    tokio::spawn(handle(stream));
                }
            });
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

async fn handle(mut stream: TcpStream) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if stream.write_all(RESP).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// 与 potato 相同的 SO_REUSEPORT 监听构造（非 Windows）
#[cfg(not(windows))]
fn make_reuse_listener(addr: &str) -> std::io::Result<std::net::TcpListener> {
    use std::net::SocketAddr;
    let addr: SocketAddr = addr.parse().expect("bad addr");
    let sock = socket2::Socket::new(
        if addr.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        },
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    sock.set_reuse_port(true)?;
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(128)?;
    Ok(sock.into())
}

#[cfg(windows)]
fn make_reuse_listener(_addr: &str) -> std::io::Result<std::net::TcpListener> {
    panic!("windows 不支持本实验台")
}
