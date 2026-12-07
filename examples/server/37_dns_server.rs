//! 标准 DNS 服务器（UDP + TCP 同端口，RFC 1035）：DnsServer 三件套形态，
//! 与 DoH 复用同一 handler（`#[dns_query]` 宏生成的 `*_resolver`）。
//!
//! 运行：拷进独立工程编译运行（本仓库 examples/ 不挂 cargo）。
//! 依赖：potato（feature "dns"）、tokio、anyhow。
//!
//! 5353 免特权；生产 53 端口需 root/NET_BIND_SERVICE。
//! 验证：dig @127.0.0.1 -p 5353 my.test A
//!       curl -s "http://127.0.0.1:8080/dns-query?dns=<base64url>" -H "Accept: application/dns-message"

/// 同一 handler 同时服务标准 DNS 与 DoH：`&str` 形参注入查询域名
/// （统一小写），再声明 `RecordType` 形参即升级为标准协议形态（任意
/// 记录类型）。`None` = NXDOMAIN，`Some(vec![])` = NODATA。
#[potato::dns_query("/dns-query")]
async fn dns_query(host: &str, rtype: potato::dns::RecordType) -> Option<Vec<potato::dns::DohRecord>> {
    // 192.0.2.0/24、2001:db8::/32 均为 RFC 文档段
    match (host, rtype) {
        ("my.test", potato::dns::RecordType::A) => Some(vec!["192.0.2.10".into()]),
        ("my.test", potato::dns::RecordType::Aaaa) => Some(vec!["2001:db8::10".into()]),
        ("my.test", potato::dns::RecordType::Txt) => {
            Some(vec![potato::dns::DohRecord::txt(["v=spf1 -all"]).ttl(300)])
        }
        ("gw.test", potato::dns::RecordType::Mx) => {
            Some(vec![potato::dns::DohRecord::mx(10, "mx1.my.test")])
        }
        _ => None,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // DoH 承载（可选）：宏标注即注册进 HttpServer 路由表
    let mut server = potato::HttpServer::new("0.0.0.0:8080");
    tokio::spawn(async move { server.serve_http().await });

    // 标准 DNS 独立监听（规则二三件套）：同一 handler 经 *_resolver 复用
    let mut srv = potato::DnsServer::new("0.0.0.0:5353");
    srv.configure(|cfg| cfg.max_concurrent = 1024)?;
    println!("DNS endpoint: 127.0.0.1:5353 (dig @127.0.0.1 -p 5353 my.test A)");
    // 优雅关闭：let stop = srv.shutdown_signal()?; 信号到达后排空在途查询
    srv.serve(potato::dns::to_resolver(dns_query_resolver)).await
}
