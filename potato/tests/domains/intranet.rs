//! IP 站点（#[domain(ip)]）：Host 剥端口后为任意合法 IP 字面量即命中
//! （IPv4/IPv6 自适应，不写死具体 IP）；req.domain() 返回实际 IP 字面量。

#[potato::http_get("/status")]
async fn status(req: &mut potato::HttpRequest) -> String {
    format!("intranet-ok {}", req.domain().unwrap_or("unknown"))
}
