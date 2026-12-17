//! 目录形态域站点（domains/api_example1_com/mod.rs）：域内路由零标注
//! 自动归属，子文件自动归属本域名。

#[potato::http_get("/users")]
async fn users() -> potato::HttpResponse {
    potato::HttpResponse::text("users-list")
}

// 子文件自动归属（api_example1_com/users_extra.rs）
mod users_extra;
