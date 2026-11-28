// grpc feature 下把共享 conformance proto 编译进 OUT_DIR，供
// tests/test_grpc_conformance.rs 做全字段往返回归；其余 feature 组合零开销跳过。
fn main() {
    println!("cargo:rerun-if-changed=proto/conformance.proto");
    println!("cargo:rerun-if-changed=proto/conformance_child.proto");
    if std::env::var("CARGO_FEATURE_GRPC").is_err() {
        return;
    }
    potato_build::Builder::new()
        .add_proto_str(
            "conformance_child.proto",
            include_str!("proto/conformance_child.proto"),
        )
        .add_proto_str("conformance.proto", include_str!("proto/conformance.proto"))
        .compile()
        .expect("conformance proto compile failed");
}
