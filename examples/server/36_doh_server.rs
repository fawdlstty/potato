//! DoH (RFC 8484) 服务器：宏标注形态——标注即注册，协议处理全库内。
//!
//! 运行：拷进独立工程编译运行（本仓库 examples/ 不挂 cargo）。
//! 依赖：potato（feature "dns"）、tokio、anyhow。
//!
//! GET `?dns=` / POST 双形态由宏自动分流；wire 编解码、ID 回显、
//! NXDOMAIN、Cache-Control 全部库内处理。返回文本 IP 零分配
//! （IPv4/IPv6 均可，如 "2001:db8::1"；None = NXDOMAIN）。
//! 标准协议形态（TXT/MX/SRV 等任意记录类型）见 37_dns_server.rs 注释。
//! 生产部署把 serve_http 换成 serve_https("cert.pem", "key.pem")，
//! DoH 强制 HTTPS；标准 DNS 53 端口监听（UDP+TCP）同样复用本 handler。

/// DoH 端点：`&str` 形参注入查询域名（统一小写）。
#[potato::dns_query("/dns-query")]
async fn dns_query(host: &str) -> Option<&'static str> {
    // 192.0.2.0/24 为 RFC 5737 文档段
    match host {
        "my.test" => Some("192.0.2.10"),
        "gw.test" => Some("192.0.2.11"),
        _ => None,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:8080");
    println!("DoH endpoint: http://127.0.0.1:8080/dns-query");
    server.serve_http().await
}
