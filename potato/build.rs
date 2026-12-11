// grpc feature 下把共享 proto 编译进 OUT_DIR：conformance 供
// tests/test_grpc_conformance.rs 做全字段往返回归；health 为内置
// grpc.health.v1 健康检查服务（full/grpc/health.rs include 使用）；
// reflection 为 Server Reflection 协议消息（full/grpc/reflection.rs
// include 使用，仅 message 不含 service）；streaming 供
// tests/test_grpc_streaming_client.rs 做 client-streaming/bidi 与
// Connect/gRPC-Web 客户端回归。
// 其余 feature 组合零开销跳过。
fn main() {
    println!("cargo:rerun-if-changed=proto/conformance.proto");
    println!("cargo:rerun-if-changed=proto/conformance_child.proto");
    println!("cargo:rerun-if-changed=proto/health.proto");
    println!("cargo:rerun-if-changed=proto/reflection.proto");
    println!("cargo:rerun-if-changed=proto/streaming.proto");
    println!("cargo:rerun-if-changed=proto/transcoding.proto");
    if std::env::var("CARGO_FEATURE_GRPC").is_err() {
        return;
    }
    potato_build::Builder::new()
        .add_proto_str(
            "conformance_child.proto",
            include_str!("proto/conformance_child.proto"),
        )
        .add_proto_str("conformance.proto", include_str!("proto/conformance.proto"))
        .add_proto_str("health.proto", include_str!("proto/health.proto"))
        .add_proto_str("reflection.proto", include_str!("proto/reflection.proto"))
        .add_proto_str("streaming.proto", include_str!("proto/streaming.proto"))
        .add_proto_str("transcoding.proto", include_str!("proto/transcoding.proto"))
        .compile()
        .expect("conformance proto compile failed");
}
