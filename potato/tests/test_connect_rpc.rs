#![cfg(feature = "grpc")]
//! Connect RPC 协议回归（Buf Connect）：application/proto|json unary、
//! application/connect+proto|json streaming、错误映射、未注册路径回落、
//! 原生 gRPC / 普通路由共存，h2c 与 h1 双口各验一遍。
//!
//! 测试载体：复用 potato build.rs 在 grpc feature 下编译进 OUT_DIR 的
//! conformance 生成物（与 tests/test_grpc_conformance.rs 同一机制，proto
//! 单一来源 potato/proto/conformance*.proto）：unary 用 EchoChild（真实
//! 消息字段往返），streaming 用 StreamInner（有限流 + 流中段失败控制）。
//! streaming 分支的协议层路径（gzip envelope 解压、末帧/多条拒绝）另由
//! full::grpc::connect 的单元测试覆盖。
//!
//! 端口 22700-22799 段（无冲突）。

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

use pb::conformance::v1::{
    AllScalars, ChildEnum, ChildMsg, Choice, Deep, EnumMsg, Fields, Inner, Maps, Mid, Mixed,
    Nested, Oneofs, Optionals, Outer, Recursive, Repeateds, ReservedMsg, TopLevelEnum,
    WellKnowns, ZeroFields, nested, outer,
};
use potato::grpc::{Result, Status};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

const H2_ADDR: &str = "127.0.0.1:22710";
const H1_ADDR: &str = "127.0.0.1:22711";
const PATH_ECHO_CHILD: &str = "/.conformance.v1.Fields/EchoChild";
const PATH_STREAM_INNER: &str = "/.conformance.v1.Fields/StreamInner";
/// 流中段失败触发标记（stream_inner 收到即在第 n 条后推 Err）
const FAIL_TAG: &str = "__fail";

/// 回显服务：Connect 测试专用。与 test_grpc_conformance 分属不同测试
/// 二进制，inventory 各自收集，同路径注册互不冲突。
struct ConnectEcho;

#[potato::grpc(ConnectEcho)]
impl Fields for ConnectEcho {
    async fn echo_child(&self, name: String, size: i64) -> Result<ChildMsg> {
        if name == "__not_found" {
            return Err(Status::not_found("no such child"));
        }
        Ok(ChildMsg { name: Some(name), size: Some(size) })
    }

    async fn stream_inner(
        &self,
        value: i32,
        tag: String,
    ) -> Result<potato::grpc::Streaming<Inner>> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let n = value.max(0);
            for i in 0..n {
                // 流中段失败：发完 n-1 条后推 Err 终止（EndStreamResponse 错误形态）
                if tag == FAIL_TAG && i == n - 1 {
                    let _ = tx.send(Err(Status::resource_exhausted("stream exhausted"))).await;
                    return;
                }
                let msg = Inner { value: Some(i), tag: Some(tag.clone()) };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
            }
            if tag == FAIL_TAG && n == 0 {
                let _ = tx.send(Err(Status::resource_exhausted("stream exhausted"))).await;
            }
        });
        Ok(rx)
    }

    // ---- 以下方法不在本测试面内：生成 trait 无默认实现，逐个给出占位 ----

    async fn echo_scalars(
        &self,
        f_double: f64,
        f_float: f32,
        f_int32: i32,
        f_int64: i64,
        f_uint32: u32,
        f_uint64: u64,
        f_sint32: i32,
        f_sint64: i64,
        f_fixed32: u32,
        f_fixed64: u64,
        f_sfixed32: i32,
        f_sfixed64: i64,
        f_bool: bool,
        f_string: String,
        f_bytes: Vec<u8>,
    ) -> Result<AllScalars> {
        let _ = (
            f_double, f_float, f_int32, f_int64, f_uint32, f_uint64, f_sint32, f_sint64,
            f_fixed32, f_fixed64, f_sfixed32, f_sfixed64, f_bool, f_string, f_bytes,
        );
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_optionals(
        &self,
        o_int32: Option<i32>,
        o_int64: Option<i64>,
        o_bool: Option<bool>,
        o_double: Option<f64>,
        o_string: Option<String>,
        o_bytes: Option<Vec<u8>>,
        o_enum: Option<TopLevelEnum>,
        o_msg: Option<Inner>,
    ) -> Result<Optionals> {
        let _ = (o_int32, o_int64, o_bool, o_double, o_string, o_bytes, o_enum, o_msg);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_repeateds(
        &self,
        r_int32: Vec<i32>,
        r_double: Vec<f64>,
        r_sint64: Vec<i64>,
        r_bool: Vec<bool>,
        r_string: Vec<String>,
        r_bytes: Vec<Vec<u8>>,
        r_enum: Vec<TopLevelEnum>,
        r_msg: Vec<Inner>,
    ) -> Result<Repeateds> {
        let _ = (r_int32, r_double, r_sint64, r_bool, r_string, r_bytes, r_enum, r_msg);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_maps(
        &self,
        m_str_i32: HashMap<String, i32>,
        m_str_str: HashMap<String, String>,
        m_i32_str: HashMap<i32, String>,
        m_i64_f64: HashMap<i64, f64>,
        m_u32_bool: HashMap<u32, bool>,
        m_u64_bytes: HashMap<u64, Vec<u8>>,
        m_bool_str: HashMap<bool, String>,
        m_si64_si32: HashMap<i64, i32>,
        m_str_enum: HashMap<String, TopLevelEnum>,
        m_str_msg: HashMap<String, Inner>,
    ) -> Result<Maps> {
        let _ = (
            m_str_i32, m_str_str, m_i32_str, m_i64_f64, m_u32_bool, m_u64_bytes, m_bool_str,
            m_si64_si32, m_str_enum, m_str_msg,
        );
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_oneofs(&self, choice: Option<Choice>, before: i32) -> Result<Oneofs> {
        let _ = (choice, before);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_nested(
        &self,
        kind: nested::Kind,
        sub: nested::Sub,
        plain: Inner,
        cross_level: outer::Level,
    ) -> Result<Nested> {
        let _ = (kind, sub, plain, cross_level);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_deep(&self, mid: Mid, direct: outer::Direct) -> Result<Deep> {
        let _ = (mid, direct);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_recursive(&self, depth: i32, child: Recursive) -> Result<Recursive> {
        let _ = (depth, child);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_well_knowns(
        &self,
        ts: SystemTime,
        dur: Duration,
        st: potato::serde_json::Map<String, potato::serde_json::Value>,
        val: potato::serde_json::Value,
        list: Vec<potato::serde_json::Value>,
        mask: String,
        any: potato::grpc::Any,
        w_double: f64,
        w_float: f32,
        w_int32: i32,
        w_int64: i64,
        w_uint32: u32,
        w_uint64: u64,
        w_bool: bool,
        w_string: String,
        w_bytes: Vec<u8>,
    ) -> Result<WellKnowns> {
        let _ = (
            ts, dur, st, val, list, mask, any, w_double, w_float, w_int32, w_int64, w_uint32,
            w_uint64, w_bool, w_string, w_bytes,
        );
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_mixed(
        &self,
        child: ChildMsg,
        ce: ChildEnum,
        reserved: ReservedMsg,
        outer: Outer,
    ) -> Result<Mixed> {
        let _ = (child, ce, reserved, outer);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_reserved(&self, keep: i32, kept: String) -> Result<ReservedMsg> {
        let _ = (keep, kept);
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_i64(&self, v: i64) -> Result<Option<i64>> {
        let _ = v;
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_str(&self, v: String) -> Result<Option<String>> {
        let _ = v;
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn echo_ts(&self, v: SystemTime) -> Result<SystemTime> {
        let _ = v;
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn ping(&self) -> Result<()> {
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn ping_zero(&self) -> Result<ZeroFields> {
        Err(Status::unimplemented("unused in connect tests"))
    }

    async fn stream_enums(&self, count: i32, base: TopLevelEnum) -> Result<EnumMsgStream> {
        let _ = (count, base);
        Err(Status::unimplemented("unused in connect tests"))
    }
}

/// stream_enums 的返回类型别名（生成 trait 为 Streaming<EnumMsg> 的具名形态）
type EnumMsgStream = potato::grpc::Streaming<EnumMsg>;

/// 同端口普通 HTTP 路由（共存验证：非 Connect content-type 不被拦截）。
#[potato::http_get("/api/connect_plain")]
async fn plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain ok")
}

async fn wait_port(addr: &str) {
    for _ in 0..100 {
        if std::net::TcpListener::bind(addr).is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("server port not ready: {addr}");
}

// ===== 测试辅助 =====

fn encode_child(m: &ChildMsg) -> Vec<u8> {
    let mut buf = Vec::with_capacity(m.encoded_len());
    m.encode(&mut buf);
    buf
}

fn encode_inner(m: &Inner) -> Vec<u8> {
    let mut buf = Vec::with_capacity(m.encoded_len());
    m.encode(&mut buf);
    buf
}

/// Connect streaming 请求体：恰好一条消息 envelope
fn connect_request_envelope(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    potato::grpc::wire::write_frame(&mut buf, potato::grpc::wire::FLAG_DATA, payload);
    buf
}

/// 拆 Connect streaming 响应：(消息载荷序列, EndStreamResponse 载荷)
fn parse_connect_stream(body: &[u8]) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
    let mut msgs = Vec::new();
    let mut end = None;
    for f in potato::grpc::wire::parse_frames(body).expect("valid connect envelopes") {
        if f.flag & 0x02 != 0 {
            end = Some(f.payload.to_vec());
        } else {
            msgs.push(f.payload.to_vec());
        }
    }
    (msgs, end)
}

/// 明文 h2c prior knowledge 客户端 POST（potato 公共 h2 会话 +
/// new_plaintext 预置连接；URL 用 https:// 仅为了过 new_request 的 TLS
/// 断言，实际链路是明文 TCP 上的 h2）。
async fn h2c_post(port: u16, path: &str, body: Vec<u8>, content_type: &str) -> potato::HttpResponse {
    let mut sess = potato::client::http2::H2Session::new();
    sess.sess_impl = Some(
        potato::client::http2::H2SessionImpl::new_plaintext("127.0.0.1".to_string(), port)
            .await
            .expect("h2c handshake"),
    );
    let url = format!("https://127.0.0.1:{port}{path}");
    sess.post(
        &url,
        body,
        vec![
            // h2 客户端 :authority 带端口，Host 覆盖为同形避免 400
            potato::Headers::Custom((
                "Host".into(),
                format!("127.0.0.1:{port}"),
            )),
            potato::Headers::Content_Type(content_type.to_string()),
        ],
    )
    .await
    .expect("h2 post")
}

fn response_content_type(res: &potato::HttpResponse) -> String {
    // h1 客户端存原始大小写、h2 存小写：双写查找
    ["Content-Type", "content-type"]
        .iter()
        .find_map(|k| res.headers.get(k).map(|v| v.to_string()))
        .unwrap_or_default()
}

// ===== h2c 口 =====

#[tokio::test]
async fn connect_rpc_h2() {
    let mut server = potato::HttpServer::new(H2_ADDR);
    server.configure(|ctx| ctx.use_handlers()).expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    wait_port(H2_ADDR).await;
    let port = 22710;

    // ---- 普通路由共存：非 Connect content-type 与普通 GET 不受影响 ----
    let mut sess = potato::client::http2::H2Session::new();
    sess.sess_impl = Some(
        potato::client::http2::H2SessionImpl::new_plaintext("127.0.0.1".to_string(), port)
            .await
            .expect("h2c handshake"),
    );
    let res = sess
        .get(
            "https://127.0.0.1:22710/api/connect_plain",
            vec![potato::Headers::Custom((
                "Host".into(),
                format!("127.0.0.1:{port}"),
            ))],
        )
        .await
        .expect("plain get");
    assert_eq!(res.http_code, 200);

    // ---- application/proto unary 往返（真消息字节）----
    let child = ChildMsg { name: Some("cats".to_string()), size: Some(42) };
    let mut res = h2c_post(port, PATH_ECHO_CHILD, encode_child(&child), "application/proto").await;
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/proto");
    let back = ChildMsg::decode(res.body.data().await).expect("proto decode");
    assert_eq!(back, child);

    // ---- application/json unary 往返（canonical proto JSON）----
    let mut res = h2c_post(
        port,
        PATH_ECHO_CHILD,
        r#"{"name":"j✓","size":-5}"#.as_bytes().to_vec(),
        "application/json",
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/json");
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(res.body.data().await).expect("json");
    assert_eq!(v["name"], "j✓");
    assert_eq!(v["size"], "-5");

    // ---- 错误映射：handler Err(not_found) → HTTP 404 + Connect error JSON ----
    let child = ChildMsg { name: Some("__not_found".to_string()), size: None };
    let mut res = h2c_post(port, PATH_ECHO_CHILD, encode_child(&child), "application/proto").await;
    assert_eq!(res.http_code, 404);
    assert_eq!(response_content_type(&res), "application/json");
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(res.body.data().await).expect("error json");
    assert_eq!(v["code"], "not_found");
    assert_eq!(v["message"], "no such child");

    // ---- 未注册路径回落普通 HTTP 管线（404，而非 Connect 形态）----
    let res = h2c_post(port, "/no.such.pkg.Svc/M", b"xx".to_vec(), "application/proto").await;
    assert_eq!(res.http_code, 404);

    // ---- application/grpc 家族仍走原生 gRPC（生成客户端正常）----
    let client =
        pb::conformance::v1::FieldsClient::connect("http://127.0.0.1:22710").expect("connect");
    let back = client.echo_child("native".to_string(), 7).await.expect("native grpc");
    assert_eq!(back.name.as_deref(), Some("native"));
    assert_eq!(back.size, Some(7));

    // ---- application/connect+proto streaming：3 条消息 + EndStreamResponse {} ----
    let req = Inner { value: Some(3), tag: Some("st".to_string()) };
    let mut res = h2c_post(
        port,
        PATH_STREAM_INNER,
        connect_request_envelope(&encode_inner(&req)),
        "application/connect+proto",
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/connect+proto");
    let (msgs, end) = parse_connect_stream(res.body.data().await);
    assert_eq!(msgs.len(), 3);
    let back = Inner::decode(msgs[0].as_slice()).expect("stream msg decode");
    assert_eq!(back.value, Some(0));
    assert_eq!(back.tag.as_deref(), Some("st"));
    let last = Inner::decode(msgs[2].as_slice()).expect("stream msg decode");
    assert_eq!(last.value, Some(2));
    let end = end.expect("end stream frame");
    let v: potato::serde_json::Value = potato::serde_json::from_slice(&end).expect("end json");
    assert_eq!(v, potato::serde_json::json!({}));

    // ---- application/connect+json streaming：canonical JSON 消息帧 ----
    let mut res = h2c_post(
        port,
        PATH_STREAM_INNER,
        connect_request_envelope(br#"{"value":2,"tag":"sj"}"#),
        "application/connect+json",
    )
    .await;
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/connect+json");
    let (msgs, end) = parse_connect_stream(res.body.data().await);
    assert_eq!(msgs.len(), 2);
    // 已知上游缺口：生成代码的 streaming finish 适配器目前对流载荷恒用
    // proto 编码（`let _ = codec; msg.encode(..)`，与原生 gRPC/gRPC-Web 的
    // +json streaming 行为一致）；Connect 传输层按注册表载荷透传，此处按
    // 现状以 proto 解码断言。请求侧 JSON 解码（codec-aware）已被本请求覆盖。
    let back = Inner::decode(msgs[1].as_slice()).expect("stream msg decode");
    assert_eq!(back.value, Some(1));
    assert_eq!(back.tag.as_deref(), Some("sj"));
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(&end.expect("end frame")).expect("end json");
    assert_eq!(v, potato::serde_json::json!({}));

    // ---- 流中段失败：Err(Status) → EndStreamResponse 错误（HTTP 恒 200）----
    let req = Inner { value: Some(3), tag: Some(FAIL_TAG.to_string()) };
    let mut res = h2c_post(
        port,
        PATH_STREAM_INNER,
        connect_request_envelope(&encode_inner(&req)),
        "application/connect+proto",
    )
    .await;
    assert_eq!(res.http_code, 200);
    let (msgs, end) = parse_connect_stream(res.body.data().await);
    assert_eq!(msgs.len(), 2);
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(&end.expect("end frame")).expect("error json");
    assert_eq!(v["error"]["code"], "resource_exhausted");
    assert_eq!(v["error"]["message"], "stream exhausted");

    // ---- 空流（0 条消息）+ 正常 EndStreamResponse ----
    let req = Inner { value: Some(0), tag: Some("empty".to_string()) };
    let mut res = h2c_post(
        port,
        PATH_STREAM_INNER,
        connect_request_envelope(&encode_inner(&req)),
        "application/connect+proto",
    )
    .await;
    assert_eq!(res.http_code, 200);
    let (msgs, end) = parse_connect_stream(res.body.data().await);
    assert!(msgs.is_empty());
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(&end.expect("end frame")).expect("end json");
    assert_eq!(v, potato::serde_json::json!({}));

    // ---- streaming 请求多条 envelope = 协议层错误（HTTP 400 + JSON 错误体）----
    let mut body = connect_request_envelope(&encode_inner(&req));
    body.extend_from_slice(&connect_request_envelope(&encode_inner(&req)));
    let mut res = h2c_post(port, PATH_STREAM_INNER, body, "application/connect+proto").await;
    assert_eq!(res.http_code, 400);
    assert_eq!(response_content_type(&res), "application/json");
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(res.body.data().await).expect("error json");
    assert_eq!(v["code"], "invalid_argument");
}

// ===== h1 口 =====

#[tokio::test]
async fn connect_rpc_h1() {
    let mut server = potato::HttpServer::new(H1_ADDR);
    server.configure(|ctx| ctx.use_handlers()).expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    wait_port(H1_ADDR).await;
    let base = "http://127.0.0.1:22711";

    // ---- 普通路由共存 ----
    let res = potato::get!("http://127.0.0.1:22711/api/connect_plain").await.expect("plain get");
    assert_eq!(res.http_code, 200);

    // ---- application/proto unary 往返 ----
    let child = ChildMsg { name: Some("h1-π".to_string()), size: Some(-7) };
    let mut res = potato::post!(
        format!("{base}{PATH_ECHO_CHILD}"),
        encode_child(&child),
        Content_Type = "application/proto"
    )
    .await
    .expect("connect unary proto");
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/proto");
    let back = ChildMsg::decode(res.body.data().await).expect("proto decode");
    assert_eq!(back, child);

    // ---- application/json unary 往返 ----
    let mut res = potato::post!(
        format!("{base}{PATH_ECHO_CHILD}"),
        r#"{"name":"甲","size":9}"#.as_bytes().to_vec(),
        Content_Type = "application/json"
    )
    .await
    .expect("connect unary json");
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/json");
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(res.body.data().await).expect("json");
    assert_eq!(v["name"], "甲");
    assert_eq!(v["size"], "9");

    // ---- 错误映射：404 + not_found ----
    let child = ChildMsg { name: Some("__not_found".to_string()), size: None };
    let mut res = potato::post!(
        format!("{base}{PATH_ECHO_CHILD}"),
        encode_child(&child),
        Content_Type = "application/proto"
    )
    .await
    .expect("connect unary error");
    assert_eq!(res.http_code, 404);
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(res.body.data().await).expect("error json");
    assert_eq!(v["code"], "not_found");

    // ---- 未注册路径回落普通 HTTP 管线 ----
    let res = potato::post!(
        format!("{base}/no.such.pkg.Svc/M"),
        Vec::new(),
        Content_Type = "application/proto"
    )
    .await
    .expect("unregistered path");
    assert_eq!(res.http_code, 404);

    // ---- application/connect+proto streaming（h1 chunked 流式）----
    let req = Inner { value: Some(2), tag: Some("h1s".to_string()) };
    let mut res = potato::post!(
        format!("{base}{PATH_STREAM_INNER}"),
        connect_request_envelope(&encode_inner(&req)),
        Content_Type = "application/connect+proto"
    )
    .await
    .expect("connect streaming");
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/connect+proto");
    let (msgs, end) = parse_connect_stream(res.body.data().await);
    assert_eq!(msgs.len(), 2);
    let back = Inner::decode(msgs[1].as_slice()).expect("stream msg decode");
    assert_eq!(back.value, Some(1));
    assert_eq!(back.tag.as_deref(), Some("h1s"));
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(&end.expect("end frame")).expect("end json");
    assert_eq!(v, potato::serde_json::json!({}));

    // ---- gRPC-Web 家族在 h1 上仍走 gRPC-Web 拦截（Connect 不抢）----
    let mut framed = Vec::new();
    potato::grpc::wire::write_frame(
        &mut framed,
        potato::grpc::wire::FLAG_DATA,
        &encode_child(&child),
    );
    let mut res = potato::post!(
        format!("{base}{PATH_ECHO_CHILD}"),
        framed,
        Content_Type = "application/grpc-web+proto"
    )
    .await
    .expect("grpc-web unary");
    assert_eq!(res.http_code, 200);
    assert_eq!(response_content_type(&res), "application/grpc-web+proto");
    // 未知服务触发 gRPC-Web 尾帧错误形态（not_found 走 grpc-web 而非 Connect）
    let body = res.body.data().await;
    let frames = potato::grpc::wire::parse_frames(body).expect("grpc-web frames");
    let trailer = frames.iter().find(|f| f.flag & potato::grpc::wire::FLAG_TRAILERS != 0);
    let trailer = trailer.expect("trailer frame");
    let text = std::str::from_utf8(trailer.payload).expect("trailer text");
    assert!(text.contains("grpc-status: 5"), "trailer: {text}");
}
