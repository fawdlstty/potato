//! 生成的 proto 类型（供两个 bin 复用）；服务 impl 与 `#[potato::grpc]`
//! 注册在 server bin 内（inventory 条目须与最终二进制同链）。
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}
