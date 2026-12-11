//! DNS 查询客户端：一个入口四种承载——`dns://` 标准 DNS（53 端口 UDP，
//! TC 截断自动转 TCP）、`tls://` DoT（RFC 7858）、`quic://` DoQ（RFC 9250，
//! 需 `doq` feature，均 853 端口缺省）与 `http(s)://` DoH（RFC 8484）。
//!
//! 运行：先起 36_doh_server（或任意 DoH/DNS 服务器），再跑本示例。
//! 依赖：potato（feature "dns" / DoQ 另需 "doq"）、tokio、anyhow。
//!
//! 返回语义：`Ok(None)` = NXDOMAIN；`Ok(Some(vec![]))` = NODATA（无该类
//! 记录）；`Err` = 网络/协议错误。自签/私有解析器场景用宽形态
//! `dns_query_with_tls` / `dns_query_records_with_tls` 携带 TLS 配置
//! （追加根证书 / mTLS / 跳过校验），公共解析器用主形态即可。

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // DoH：http(s):// 形态（端口与路径任意）
    let ip = potato::dns_query("http://127.0.0.1:8080/dns-query", "my.test").await?;
    println!("my.test (DoH) -> {ip:?}"); // Some(192.0.2.10)

    // 标准 DNS：dns:// 形态，端口缺省 53（网关/公共 DNS 即填 IP）
    let ip = potato::dns_query("dns://8.8.8.8", "example.com").await?;
    println!("example.com (UDP DNS) -> {ip:?}");

    // DoT：tls:// 形态，端口缺省 853（Cloudflare/Google 公共解析器均支持）
    let ip = potato::dns_query("tls://one.one.one.one", "example.com").await?;
    println!("example.com (DoT) -> {ip:?}");

    // DoQ：quic:// 形态（feature "doq"），端口缺省 853
    let ip = potato::dns_query("quic://dns.adguard-dns.com", "example.com").await?;
    println!("example.com (DoQ) -> {ip:?}");

    // 标准协议查询任意记录类型（TXT/MX/SRV/CNAME/NS/PTR/Raw(u16)……）
    let txt = potato::dns_query_records(
        "http://127.0.0.1:8080/dns-query",
        "my.test",
        potato::dns::RecordType::Txt,
    )
    .await?;
    println!("my.test TXT -> {txt:?}");

    // 自签/私有解析器：宽形态携带 TLS 配置（这里跳过校验；生产建议
    // with_root_cert_pem 信任自签根）
    let tls = potato::client::ClientTlsConfig::new().with_dangerous_skip_verification();
    let ip = potato::dns_query_with_tls("tls://127.0.0.1:8853", "my.test", Some(&tls)).await?;
    println!("my.test (DoT self-signed) -> {ip:?}");
    Ok(())
}
