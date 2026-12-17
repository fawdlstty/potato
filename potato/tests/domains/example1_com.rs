//! 单文件形态域站点（domains/example1_com.rs）：域内路由零标注自动归属
//! （模块归属推导），子文件经模块路径段天然命中。

#[potato::http_get("/")]
async fn home() -> potato::HttpResponse {
    potato::HttpResponse::html("site1-home")
}

// req.domain() 访问器：返回去端口后的 Host 匹配键
#[potato::http_get("/who")]
async fn who(req: &mut potato::HttpRequest) -> String {
    req.domain().unwrap_or("unknown").to_string()
}

// 域内 HEAD 回退与 OPTIONS Allow 语义样本（本域仅 GET 一条）
#[potato::http_get("/head-opts")]
async fn head_opts() -> potato::HttpResponse {
    potato::HttpResponse::text("head-opts-body")
}

// 归属冲突样本：显式 domain 参数与模块归属（example1.com）不同，以显式
// 参数为准（收集期 warn 提示）；example1.com 下本路径 404
#[potato::http_get("/conflict", domain = "conflict.example1.com")]
async fn conflict_route() -> potato::HttpResponse {
    potato::HttpResponse::text("explicit-wins")
}

// 单文件形态子模块：rustc 原生规则落 example1_com/inner.rs（两形态 mod
// 树同构），子文件路由同样零标注自动归属本域名
mod inner;
