// potato-build 用法示例：解析 protos/greeter.proto，
// 生成代码写 $OUT_DIR/potato_grpc.rs（include! 引入）。
fn main() {
    potato_build::Builder::new()
        .add_proto("protos/greeter.proto")
        .compile()
        .unwrap();
}
