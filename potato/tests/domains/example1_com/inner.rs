//! 域内子文件路由（example1_com.rs 的 `mod inner;` → example1_com/inner.rs，
//! rustc 原生落点）：零标注自动归属 example1.com。

#[potato::http_get("/inner")]
async fn inner_route() -> potato::HttpResponse {
    potato::HttpResponse::text("site1-inner")
}
