//! DNS 查询客户端：一个入口两种协议——`dns://` 标准 DNS（53 端口 UDP，
//! TC 截断自动转 TCP）与 `http(s)://` DoH（RFC 8484）。
//!
//! 运行：先起 36_doh_server（或任意 DoH/DNS 服务器），再跑本示例。
//! 依赖：potato（feature "dns"）、tokio、anyhow。
//!
//! 返回语义：`Ok(None)` = NXDOMAIN；`Ok(Some(vec![]))` = NODATA（无该类
//! 记录）；`Err` = 网络/协议错误。

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // DoH：http(s):// 形态（端口与路径任意）
    let ip = potato::dns_query("http://127.0.0.1:8080/dns-query", "my.test").await?;
    println!("my.test (DoH) -> {ip:?}"); // Some(192.0.2.10)

    // 标准 DNS：dns:// 形态，端口缺省 53（网关/公共 DNS 即填 IP）
    let ip = potato::dns_query("dns://8.8.8.8", "example.com").await?;
    println!("example.com (UDP DNS) -> {ip:?}");

    // 标准协议查询任意记录类型（TXT/MX/SRV/CNAME/NS/PTR/Raw(u16)……）
    let txt = potato::dns_query_records(
        "http://127.0.0.1:8080/dns-query",
        "my.test",
        potato::dns::RecordType::Txt,
    )
    .await?;
    println!("my.test TXT -> {txt:?}");
    Ok(())
}
