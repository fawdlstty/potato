use potato_build::Builder;

const GREETER: &str = r#"
syntax = "proto3";
package demo.v1;

import "google/protobuf/timestamp.proto";
import "google/protobuf/empty.proto";
import "google/protobuf/wrappers.proto";
import "google/protobuf/struct.proto";

enum Color {
  COLOR_UNSPECIFIED = 0;
  COLOR_RED = 1;
  COLOR_BLUE = 2;
}

message Address {
  string city = 1;
  Color color = 2;
}

message SayHelloReq {
  string name = 1;
  int32 age = 2;
  Address addr = 3;
  optional string title = 4;
  repeated int64 nums = 5;
  map<string, Address> addrs = 6;
  oneof choice {
    string nickname = 7;
    Address home = 8;
    google.protobuf.BytesValue att = 15;
  }
  google.protobuf.Timestamp ts = 9;
  google.protobuf.DoubleValue ratio = 10;
  google.protobuf.Struct extra = 11;
  sint64 zz = 12;
  fixed32 f32 = 13;
  bytes blob = 14;
}

message HelloResp {
  string message = 1;
  repeated string tags = 2;
}

message Tree {
  Tree left = 1;
  repeated Tree children = 2;
  google.protobuf.Empty nothing = 3;
}

message Inner {
  message Detail {
    string note = 1;
  }
  Detail detail = 1;
  Inner.Detail other = 2;
}

service Greeter {
  rpc SayHello(SayHelloReq) returns (HelloResp);
  rpc LotsOfReplies(SayHelloReq) returns (stream HelloResp);
  rpc Ping(google.protobuf.Empty) returns (google.protobuf.Empty);
  rpc Now(google.protobuf.Empty) returns (google.protobuf.Timestamp);
  rpc EchoString(google.protobuf.StringValue) returns (google.protobuf.StringValue);
}

"#;

#[test]
fn parse_and_generate_smoke() {
    let code = Builder::new()
        .add_proto_str("demo.proto", GREETER)
        .generate_to_string()
        .unwrap();

    // 消息 struct 与 Option presence
    assert!(code.contains("pub struct SayHelloReq"));
    assert!(code.contains("pub name: ::std::option::Option<::std::string::String>"));
    // optional 与 implicit 同为 Option，打散参数区分
    assert!(code.contains("pub trait Greeter"));
    // 打散签名钉测（一层打散；implicit 剥壳、optional 保 Option）
    assert!(code.contains(
        "fn say_hello(&self, name: ::std::string::String, age: i32, addr: Address, title: ::std::option::Option<::std::string::String>, nums: ::std::vec::Vec<i64>, addrs: ::std::collections::HashMap<::std::string::String, Address>, choice: ::std::option::Option<Choice>, ts: ::std::time::SystemTime, ratio: f64, extra: ::potato::serde_json::Map<::std::string::String, ::potato::serde_json::Value>, zz: i64, f32: u32, blob: ::std::vec::Vec<u8>)"
    ));
    // 路径常量
    assert!(code.contains("\"/.demo.v1.Greeter/SayHello\""));
    // oneof 枚举（变体消息 Box；XxxValue 包装成员变体载荷裸 prim）
    assert!(code.contains("pub enum Choice"));
    assert!(code.contains("Home(::std::boxed::Box<Address>)"));
    assert!(code.contains("Att(::std::vec::Vec<u8>)"));
    // 递归消息 Box
    assert!(code.contains("pub left: ::std::option::Option<::std::boxed::Box<Tree>>"));
    assert!(code.contains("pub children: ::std::vec::Vec<Tree>"));
    // 嵌套 mod
    assert!(code.contains("pub mod inner"));
    assert!(code.contains("pub struct Detail"));
    // 枚举 Unknown 变体
    assert!(code.contains("Unknown(i32)"));
    // client
    assert!(code.contains("pub struct GreeterClient"));
    assert!(code.contains("impl Greeter for GreeterClient"));
    // server-streaming
    assert!(code.contains("::potato::grpc::Streaming<HelloResp>"));
    // WK 响应映射（Result 为 potato::grpc::Result 别名，0.5.0 起不再展开 Status）
    assert!(code.contains("fn now(&self) -> impl ::std::future::Future<Output = ::potato::grpc::Result<::std::time::SystemTime>> + Send"));
    // 打散适配器
    assert!(code.contains("fn __grpc_decode_say_hello"));
    assert!(code.contains("fn __grpc_finish_say_hello"));
}

#[test]
fn client_streaming_rejected() {
    let proto = "syntax = \"proto3\"; message M { int32 a = 1; } service S { rpc U(stream M) returns (M); }";
    let err = Builder::new()
        .add_proto_str("demo.proto", proto)
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("client-streaming"), "got: {err}");
}

#[test]
fn proto2_rejected() {
    let err = Builder::new()
        .add_proto_str("a.proto", "syntax = \"proto2\"; message M { optional int32 a = 1; }")
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("only proto3 is supported"), "got: {err}");
}

#[test]
fn unresolved_type_rejected() {
    let err = Builder::new()
        .add_proto_str("a.proto", "syntax = \"proto3\"; message M { Nope n = 1; }")
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("unresolved type"), "got: {err}");
}

#[test]
fn duplicate_field_number_rejected() {
    let err = Builder::new()
        .add_proto_str(
            "a.proto",
            "syntax = \"proto3\"; message M { int32 a = 1; int32 b = 1; }",
        )
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("duplicate field number"), "got: {err}");
}

#[test]
fn reserved_conflict_rejected() {
    let err = Builder::new()
        .add_proto_str(
            "a.proto",
            "syntax = \"proto3\"; message M { reserved 5; int32 a = 5; }",
        )
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("reserved range"), "got: {err}");
}

#[test]
fn scope_resolution_inner_to_outer() {
    // 同 package 跨消息引用 + 相对引用
    let code = Builder::new()
        .add_proto_str(
            "a.proto",
            "syntax = \"proto3\"; package p; message A { message B { string x = 1; } B b = 1; } message C { A.B ab = 1; }",
        )
        .generate_to_string()
        .unwrap();
    assert!(code.contains("pub struct B"));
    assert!(code.contains("pub struct C"));
    // C 在包 scope 引用嵌套消息：inner::B
    assert!(code.contains("pub ab: ::std::option::Option<a::B>"));
}

#[test]
fn missing_import_rejected() {
    let err = Builder::new()
        .add_proto_str(
            "a.proto",
            "syntax = \"proto3\"; import \"other.proto\"; message M { N n = 1; }",
        )
        .generate_to_string()
        .unwrap_err();
    assert!(err.0.contains("not found"), "got: {err}");
}

#[test]
fn unknown_import_wkt_ok() {
    // well-known import 内建
    let code = Builder::new()
        .add_proto_str(
            "a.proto",
            "syntax = \"proto3\"; import \"google/protobuf/duration.proto\"; message M { google.protobuf.Duration d = 1; }",
        )
        .generate_to_string()
        .unwrap();
    assert!(code.contains("::std::time::Duration"));
}

#[test]
fn len_templates_no_double_count() {
    // 2026-12-03 rrs→ds 实测回归（对端 prost 报 buffer underflow）：
    // wire::ld_len(x) 语义是「长度前缀 varint + 载荷」两段合一，encoded_len
    // 模板不得再叠加一次载荷——旧模板 packed 标量 `ld_len(payload) + payload`、
    // map 条目 `ld_len(entry) + entry` 均双计，令子消息长度前缀虚大
    // （Int32Values 声明 14 实写 8，对端按声明长度切片即越界）。
    let code = Builder::new()
        .add_proto_str("demo.proto", GREETER)
        .generate_to_string()
        .unwrap();
    // packed 标量：payload 只能在 ld_len 参数里出现一次
    assert!(!code.contains("+ payload;"), "packed 标量 encoded_len 双计 payload");
    assert!(
        code.lines().any(|l| l.contains("wire::ld_len(payload);")),
        "packed 标量 encoded_len 应为 tag_len + ld_len(payload)"
    );
    // map 条目：ld_len(入口内 tag_len(1)+k+tag_len(2)+val) 之后不得重复拼接同段
    let map_lines: Vec<&str> = code
        .lines()
        .filter(|l| l.contains("tag_len(6)") && l.contains("ld_len("))
        .collect();
    assert!(!map_lines.is_empty(), "GREETER addrs map 的 encoded_len 行缺失");
    for line in map_lines {
        assert_eq!(
            line.matches("wire::tag_len(1) +").count(),
            1,
            "map 条目 encoded_len 双计 entry 载荷: {line}"
        );
    }
}
