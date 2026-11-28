// potato-build 用法示例：解析共享 conformance proto（与主仓 cargo test 同一份），
// 生成代码写 $OUT_DIR/potato_grpc.rs（include! 引入）。
// import 名按注册名字符串匹配，自定义 import 用 add_proto_str 注册短名。
fn main() {
    potato_build::Builder::new()
        .add_proto_str(
            "conformance_child.proto",
            include_str!("../../potato/proto/conformance_child.proto"),
        )
        .add_proto_str(
            "conformance.proto",
            include_str!("../../potato/proto/conformance.proto"),
        )
        .compile()
        .unwrap();
}
