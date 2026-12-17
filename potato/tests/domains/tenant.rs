//! 通配域名站点（*.tenant.example1.com，模块归属形态）：`*.x` 单层标签
//! 通配与 use_vhost 匹配规则一致。

#[potato::http_get("/tenant-info")]
async fn tenant_info(req: &mut potato::HttpRequest) -> String {
    format!("tenant {}", req.domain().unwrap_or("unknown"))
}
