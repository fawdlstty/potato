//! 域内子文件路由（api_example1_com 的子模块）：动态路由 `/users/{id}`
//! 零标注自动归属 api.example1.com（域表动态分表命中）。

#[potato::http_get("/users/{id}")]
async fn user(id: u64) -> String {
    format!("user #{id}")
}
