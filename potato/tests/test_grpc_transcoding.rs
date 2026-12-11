//! gRPC-JSON Transcoding 端到端回归（google.api.http 注解 -> REST+JSON）。
//!
//! 覆盖：GET 路径变量（int64 canonical 字符串形态）+ query（bool/string、
//! percent-decode）、repeated 同名多值聚合、POST body:"*"（整包 JSON）、
//! PUT 嵌套路径变量 + body 指定字段、PATCH :verb + additional_bindings、
//! DELETE、server-streaming 换行分隔 JSON、错误码 -> HTTP 状态映射、
//! 405 / 未知 query 拒绝 / body="*" 禁 query / 类型错误 400、无注解方法
//! 不进转码路由；h1（potato 客户端宏）与 h2c（h2 prior-knowledge）双形态。
//! 另含 gRPC-Web text 修复回归：h2 unary 整帧 base64 与 h1 畸形 body
//! INTERNAL。
#![cfg(feature = "grpc")]
#![allow(dead_code)]

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

use pb::potato::test::transcoding::{
    Author, Book, DeleteResponse, GetUserRequest, Rest, StreamRequest, User, UserPage,
};
use potato::grpc::{wire, Result, Status, Streaming};
use std::sync::atomic::{AtomicU16, Ordering};

// ===== 服务实现：把收到的参数回显进响应，测试据此断言转码装配正确 =====

struct RestImpl;

#[potato::grpc(RestImpl)]
impl Rest for RestImpl {
    /// GET /v1/users/{user_id}：int64 路径变量 + bool/string query
    async fn get_user(&self, user_id: i64, verbose: bool, view: String) -> Result<User> {
        Ok(User {
            display_name: Some(format!("user:{user_id}")),
            quota: Some(user_id),
            tags: if view.is_empty() { Vec::new() } else { vec![view] },
            profile: verbose.then(|| Author {
                name: Some("verbose".to_string()),
                age: None,
                book: None,
            }),
        })
    }

    /// GET /v1/users：repeated tags 同名多值 + 分页参数
    async fn list_users(
        &self,
        page_size: i32,
        page_token: String,
        tags: Vec<String>,
    ) -> Result<UserPage> {
        Ok(UserPage {
            names: tags,
            next_page_token: Some(format!("{page_size}|{page_token}")),
        })
    }

    /// POST /v1/users + body "*"：整包 JSON 回显
    async fn create_user(
        &self,
        display_name: String,
        quota: i64,
        tags: Vec<String>,
        profile: Author,
    ) -> Result<User> {
        Ok(User {
            display_name: Some(display_name),
            quota: Some(quota),
            tags,
            profile: Some(profile),
        })
    }

    /// PUT /v1/users/{user_id}/books/{profile.book.name} + body "display_name"：
    /// 嵌套路径变量经 profile.book.name 回显进 tags 与 profile
    async fn update_user_name(
        &self,
        user_id: i64,
        display_name: String,
        profile: Author,
    ) -> Result<User> {
        Ok(User {
            display_name: Some(display_name),
            quota: Some(user_id),
            tags: vec![profile
                .book
                .as_ref()
                .and_then(|b| b.name.clone())
                .unwrap_or_default()],
            profile: Some(profile),
        })
    }

    /// PATCH/POST /v1/users/{user_id}:rename（:verb 后缀）
    async fn rename_user(&self, user_id: i64, display_name: String) -> Result<User> {
        Ok(User {
            display_name: Some(display_name),
            quota: Some(user_id),
            tags: Vec::new(),
            profile: None,
        })
    }

    /// DELETE /v1/users/{user_id}：query verbose/view
    async fn delete_user(
        &self,
        user_id: i64,
        verbose: bool,
        view: String,
    ) -> Result<DeleteResponse> {
        let _ = user_id;
        Ok(DeleteResponse {
            deleted: Some(verbose || view == "purge"),
        })
    }

    /// GET /v1/names/{prefix}?count=N：server-streaming 换行分隔 JSON
    async fn stream_names(&self, count: i32, prefix: String) -> Result<Streaming<User>> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<User>>(8);
        for i in 0..count.max(0) {
            let msg = User {
                display_name: Some(format!("{prefix}-{i}")),
                quota: None,
                tags: Vec::new(),
                profile: None,
            };
            if tx.send(Ok(msg)).await.is_err() {
                break;
            }
        }
        Ok(rx)
    }

    /// GET /v1/fail/{user_id}：NOT_FOUND / INVALID_ARGUMENT 错误映射
    async fn fail_predictably(&self, user_id: i64) -> Result<()> {
        if user_id == 5 {
            return Err(Status::not_found("no such user 5"));
        }
        if user_id == 16 {
            return Err(Status::invalid_argument("bad id 16"));
        }
        Ok(())
    }

    /// 无注解方法：不出现在转码路由
    async fn not_annotated(&self, _user_id: i64, _verbose: bool, _view: String) -> Result<()> {
        Ok(())
    }
}

// ===== 测试服务器 =====

static PORT_COUNTER: AtomicU16 = AtomicU16::new(24600);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

async fn wait_port(addr: &str) {
    for _ in 0..100 {
        let attempt = tokio::net::TcpStream::connect(addr);
        if tokio::time::timeout(std::time::Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("transcoding test server did not come up at {addr}");
}

async fn start_h1_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

async fn start_h2c_server() -> anyhow::Result<String> {
    let addr = format!("127.0.0.1:{}", get_test_port());
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    wait_port(&addr).await;
    Ok(addr)
}

// ===== h1 辅助：PUT/PATCH 带 body 走裸 TCP（客户端 patch! 宏无 body 形态）=====

async fn h1_raw_request(
    addr: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> anyhow::Result<(u16, Vec<u8>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes()).await?;
    s.write_all(body).await?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await?;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no header/body split in h1 response"))?;
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("bad status line: {head}"))?;
    Ok((status, buf[split + 4..].to_vec()))
}

// ===== h2c 辅助：prior-knowledge 握手 + 任意方法请求 =====

async fn h2_request(
    addr: &str,
    method: &str,
    path_and_query: &str,
    body: Option<(&str, Vec<u8>)>,
) -> anyhow::Result<(http::StatusCode, Vec<u8>, Option<http::HeaderMap>)> {
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let (mut sender, connection) = h2::client::handshake(tcp).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut builder = http::Request::builder().method(method).uri(format!(
        "http://{addr}{path_and_query}"
    ));
    if let Some((ct, _)) = &body {
        builder = builder.header("content-type", *ct);
    }
    let request = builder.body(())?;
    let (resp_fut, mut send_stream) = sender.send_request(request, body.is_none())?;
    if let Some((_, data)) = body {
        send_stream
            .send_data(data.into(), true)
            .expect("send h2 request body");
    }
    let resp = resp_fut.await?;
    let status = resp.status();
    let mut body_bytes = Vec::new();
    let mut recv = resp.into_body();
    while let Some(chunk) = recv.data().await {
        let chunk = chunk?;
        body_bytes.extend_from_slice(&chunk);
        let _ = recv.flow_control().release_capacity(chunk.len());
    }
    // gRPC over h2 的 grpc-status 在 HTTP/2 trailers（body 收尽后可取）
    let trailers = std::future::poll_fn(|cx| recv.poll_trailers(cx)).await?;
    Ok((status, body_bytes, trailers))
}

fn json_ok(body: &[u8]) -> potato::serde_json::Value {
    potato::serde_json::from_slice(body).expect("response body is valid JSON")
}

// ===== h1 全形态 =====

#[tokio::test]
async fn h1_get_path_var_and_query() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let base = format!("http://{addr}");

    // int64 路径变量（canonical 字符串形态回显）+ bool/string query
    let mut res = potato::get!(format!("{base}/v1/users/42?verbose=true&view=basic").as_str())
        .await
        .expect("get user");
    assert_eq!(res.http_code, 200);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["display_name"], "user:42");
    assert_eq!(v["quota"], "42", "int64 响应须为 canonical 字符串形态");
    assert_eq!(v["tags"], potato::serde_json::json!(["basic"]));
    assert_eq!(v["profile"]["name"], "verbose");

    // query 值 percent-decode（%20 -> 空格）
    let mut res = potato::get!(format!("{base}/v1/users/1?view=hello%20world").as_str())
        .await
        .expect("get user percent");
    assert_eq!(res.http_code, 200);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["tags"], potato::serde_json::json!(["hello world"]));
    Ok(())
}

#[tokio::test]
async fn h1_list_repeated_query_aggregation() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    // potato 客户端宏会折叠同名 query 参数，同名多值用例走裸 TCP 保留原始串
    let (status, body) = h1_raw_request(
        &addr,
        "GET",
        "/v1/users?page_size=5&page_token=abc&tags=x&tags=y",
        b"",
    )
    .await
    .expect("list users");
    assert_eq!(status, 200);
    let v = json_ok(&body);
    assert_eq!(
        v["names"],
        potato::serde_json::json!(["x", "y"]),
        "repeated 同名 query 多次出现须聚合为数组"
    );
    assert_eq!(v["next_page_token"], "5|abc");
    Ok(())
}

#[tokio::test]
async fn h1_post_body_star() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let url = format!("http://{addr}/v1/users");
    let body = potato::serde_json::json!({
        "display_name": "Neo",
        "quota": "2048",
        "tags": ["red", "blue"],
        "profile": {
            "name": "Trinity",
            "age": 30,
            "book": { "name": "Zion", "isbn": "ISBN-1" }
        }
    })
    .to_string();
    let mut res =
        potato::post!(url.as_str(), body.into_bytes(), Content_Type = "application/json")
            .await
            .expect("create user");
    assert_eq!(res.http_code, 200);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["display_name"], "Neo");
    assert_eq!(v["quota"], "2048", "body 整包里的 int64 字符串形态须原样识别");
    assert_eq!(v["tags"], potato::serde_json::json!(["red", "blue"]));
    assert_eq!(v["profile"]["book"]["isbn"], "ISBN-1");
    Ok(())
}

#[tokio::test]
async fn h1_put_nested_path_var_and_body_field() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    // body:"display_name" = 字段 JSON 形态（字符串须带引号）；路径变量
    // %20 解码后经点分段落进 profile.book.name
    let (status, body) =
        h1_raw_request(&addr, "PUT", "/v1/users/7/books/Grammar%20Book", b"\"New Name\"").await?;
    assert_eq!(status, 200);
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "New Name");
    assert_eq!(v["quota"], "7");
    assert_eq!(v["tags"], potato::serde_json::json!(["Grammar Book"]));
    assert_eq!(v["profile"]["book"]["name"], "Grammar Book");
    Ok(())
}

#[tokio::test]
async fn h1_verb_patch_and_additional_binding() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;

    // PATCH 主绑定：body:"display_name"
    let (status, body) = h1_raw_request(&addr, "PATCH", "/v1/users/9:rename", b"\"Neo Prime\"").await?;
    assert_eq!(status, 200, "PATCH :verb 主绑定须命中");
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "Neo Prime");
    assert_eq!(v["quota"], "9");

    // additional_bindings 的 POST 形态：body:"*"；路径变量覆盖 body 同名字段
    let url = format!("http://{addr}/v1/users/9:rename");
    let payload = potato::serde_json::json!({
        "user_id": "11",
        "display_name": "Neo Post"
    })
    .to_string();
    let mut res =
        potato::post!(url.as_str(), payload.into_bytes(), Content_Type = "application/json")
            .await
            .expect("rename post binding");
    assert_eq!(res.http_code, 200, "additional_bindings POST 形态须命中");
    let v = json_ok(res.body.data().await);
    assert_eq!(v["display_name"], "Neo Post");
    assert_eq!(v["quota"], "9", "路径变量优先级须高于 body 同名字段");
    Ok(())
}

#[tokio::test]
async fn h1_delete_with_query() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let base = format!("http://{addr}");

    // view=purge 触发 true
    let mut res = potato::delete!(format!("{base}/v1/users/42?verbose=false&view=purge").as_str())
        .await
        .expect("delete");
    assert_eq!(res.http_code, 200);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["deleted"], true);

    // 无 query：deleted=false
    let mut res =
        potato::delete!(format!("{base}/v1/users/42").as_str()).await.expect("delete bare");
    assert_eq!(res.http_code, 200);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["deleted"], false);
    Ok(())
}

#[tokio::test]
async fn h1_server_streaming_newline_json() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let mut res = potato::get!(format!("http://{addr}/v1/names/abc?count=3").as_str())
        .await
        .expect("stream names");
    assert_eq!(res.http_code, 200);
    let body = res.body.data().await.to_vec();
    let text = String::from_utf8(body).expect("utf8");
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 3, "换行分隔 JSON 流应有 3 条消息：{text:?}");
    for (i, line) in lines.iter().enumerate() {
        let v: potato::serde_json::Value =
            potato::serde_json::from_str(line).expect("each line is JSON");
        assert_eq!(v["display_name"], format!("abc-{i}"));
    }
    Ok(())
}

#[tokio::test]
async fn h1_error_mapping() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let base = format!("http://{addr}");

    // NOT_FOUND -> 404 + Google 风格 JSON 错误体
    let mut res = potato::get!(format!("{base}/v1/fail/5").as_str()).await.expect("fail 5");
    assert_eq!(res.http_code, 404);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["code"], 5);
    assert_eq!(v["status"], "NOT_FOUND");
    assert_eq!(v["message"], "no such user 5");

    // INVALID_ARGUMENT -> 400
    let mut res = potato::get!(format!("{base}/v1/fail/16").as_str()).await.expect("fail 16");
    assert_eq!(res.http_code, 400);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["code"], 3);
    assert_eq!(v["status"], "INVALID_ARGUMENT");
    Ok(())
}

#[tokio::test]
async fn h1_rejects() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    let base = format!("http://{addr}");

    // 路径命中但方法不符 -> 405
    let mut res = potato::post!(
        format!("{base}/v1/users/42").as_str(),
        Vec::new(),
        Content_Type = "application/json"
    )
    .await
    .expect("post to get route");
    assert_eq!(res.http_code, 405, "路径命中方法不符应回 405");
    let v = json_ok(res.body.data().await);
    assert_eq!(v["status"], "CANCELLED");

    // 未知 query 参数严格拒绝 -> 400
    let mut res = potato::get!(format!("{base}/v1/users/42?bogus=1").as_str())
        .await
        .expect("unknown query");
    assert_eq!(res.http_code, 400);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["status"], "INVALID_ARGUMENT");

    // body:"*" 出现 query -> 400
    let payload = potato::serde_json::json!({ "display_name": "Neo" }).to_string();
    let mut res = potato::post!(
        format!("{base}/v1/users?extra=1").as_str(),
        payload.into_bytes(),
        Content_Type = "application/json"
    )
    .await
    .expect("body star with query");
    assert_eq!(res.http_code, 400);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["status"], "INVALID_ARGUMENT");

    // 路径变量类型不符（int64 收到非数字）-> 400
    let mut res = potato::get!(format!("{base}/v1/users/abc").as_str())
        .await
        .expect("non numeric id");
    assert_eq!(res.http_code, 400);
    let v = json_ok(res.body.data().await);
    assert_eq!(v["status"], "INVALID_ARGUMENT");
    Ok(())
}

#[tokio::test]
async fn h1_unannotated_not_routed() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    // 无注解方法不产生转码路由；未知路径回落普通管线 404
    let res = potato::get!(format!("http://{addr}/v1/none").as_str())
        .await
        .expect("no route");
    assert_eq!(res.http_code, 404);
    Ok(())
}

// ===== h2c 形态 =====

#[tokio::test]
async fn h2c_unary_get_and_post() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;

    let (status, body, _) =
        h2_request(&addr, "GET", "/v1/users/42?verbose=true&view=basic", None).await?;
    assert_eq!(status, http::StatusCode::OK);
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "user:42");
    assert_eq!(v["quota"], "42");
    assert_eq!(v["tags"], potato::serde_json::json!(["basic"]));

    // POST body:"*" + 嵌套 profile
    let payload = potato::serde_json::json!({
        "display_name": "Neo",
        "quota": "2048",
        "tags": ["red"],
        "profile": { "name": "T", "book": { "name": "Zion", "isbn": "I-1" } }
    })
    .to_string();
    let (status, body, _) = h2_request(&addr, "POST", "/v1/users", Some(("application/json", payload.into_bytes()))).await?;
    assert_eq!(status, http::StatusCode::OK);
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "Neo");
    assert_eq!(v["profile"]["book"]["name"], "Zion");
    Ok(())
}

#[tokio::test]
async fn h2c_put_nested_and_patch_verb() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;

    // PUT 嵌套路径变量 + body 指定字段
    let (status, body, _) = h2_request(
        &addr,
        "PUT",
        "/v1/users/7/books/Grammar%20Book",
        Some(("application/json", b"\"New Name\"".to_vec())),
    )
    .await?;
    assert_eq!(status, http::StatusCode::OK);
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "New Name");
    assert_eq!(v["quota"], "7");
    assert_eq!(v["profile"]["book"]["name"], "Grammar Book");

    // PATCH :verb
    let (status, body, _) = h2_request(
        &addr,
        "PATCH",
        "/v1/users/9:rename",
        Some(("application/json", b"\"Neo Prime\"".to_vec())),
    )
    .await?;
    assert_eq!(status, http::StatusCode::OK);
    let v = json_ok(&body);
    assert_eq!(v["display_name"], "Neo Prime");
    assert_eq!(v["quota"], "9");
    Ok(())
}

#[tokio::test]
async fn h2c_stream_and_errors() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;

    // server-streaming：换行分隔 JSON
    let (status, body, _) = h2_request(&addr, "GET", "/v1/names/abc?count=3", None).await?;
    assert_eq!(status, http::StatusCode::OK);
    let text = String::from_utf8(body).expect("utf8");
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 3);
    for (i, line) in lines.iter().enumerate() {
        let v: potato::serde_json::Value = potato::serde_json::from_str(line)?;
        assert_eq!(v["display_name"], format!("abc-{i}"));
    }

    // 错误映射 404
    let (status, body, _) = h2_request(&addr, "GET", "/v1/fail/5", None).await?;
    assert_eq!(status, http::StatusCode::NOT_FOUND);
    let v = json_ok(&body);
    assert_eq!(v["code"], 5);
    assert_eq!(v["status"], "NOT_FOUND");

    // 405：路径命中方法不符
    let (status, body, _) = h2_request(&addr, "POST", "/v1/users/42", Some(("application/json", Vec::new()))).await?;
    assert_eq!(status, http::StatusCode::METHOD_NOT_ALLOWED);
    let v = json_ok(&body);
    assert_eq!(v["status"], "CANCELLED");
    Ok(())
}

// ===== gRPC-Web text 修复回归 =====

#[tokio::test]
async fn h2c_grpc_web_text_unary_full_frame_base64() -> anyhow::Result<()> {
    use potato::grpc::base64_encode;
    let addr = start_h2c_server().await?;

    // 整帧序列 base64（规范主形态）：载荷保持原始字节
    let mut msg = Vec::new();
    GetUserRequest {
        user_id: Some(42),
        verbose: None,
        view: None,
    }
    .encode(&mut msg);
    let framed = {
        let mut buf = Vec::new();
        wire::write_frame(&mut buf, 0, &msg);
        buf
    };
    let framed_body = base64_encode(&framed).into_bytes();
    let (status, resp_body, trailers) = h2_request(
        &addr,
        "POST",
        "/.potato.test.transcoding.Rest/GetUser",
        Some(("application/grpc-web-text+proto", framed_body)),
    )
    .await?;
    assert_eq!(status, http::StatusCode::OK);
    let decoded = potato::grpc::base64_decode(std::str::from_utf8(&resp_body).expect("utf8"))
        .expect("response frames base64");
    let frames = wire::parse_frames(&decoded).expect("frames");
    let data = frames
        .iter()
        .find(|f| f.flag & wire::FLAG_TRAILERS == 0)
        .expect("data frame");
    let user = User::decode(data.payload).expect("user proto");
    assert_eq!(user.display_name.as_deref(), Some("user:42"));
    // h2 形态 grpc-status 走 HTTP/2 trailers（h1 才是 body 尾帧）
    let trailers = trailers.expect("h2 响应须带 trailers");
    assert_eq!(
        trailers.get("grpc-status").and_then(|v| v.to_str().ok()),
        Some("0")
    );
    Ok(())
}

#[tokio::test]
async fn h1_grpc_web_text_malformed_body_internal() -> anyhow::Result<()> {
    let addr = start_h1_server().await?;
    // text 形态 body 非法 base64 且非逐帧可解析 -> INTERNAL（不再静默回落）
    let mut res = potato::post!(
        format!("http://{addr}/.potato.test.transcoding.Rest/GetUser").as_str(),
        b"!!not-base64!!".to_vec(),
        Content_Type = "application/grpc-web-text+proto"
    )
    .await
    .expect("malformed text post");
    assert_eq!(res.http_code, 200, "gRPC 错误形态为 HTTP 200 + 状态尾帧");
    let decoded =
        potato::grpc::base64_decode(std::str::from_utf8(res.body.data().await).expect("utf8"))
            .expect("error trailer base64");
    let frames = wire::parse_frames(&decoded).expect("frames");
    let trailer = frames
        .iter()
        .find(|f| f.flag & wire::FLAG_TRAILERS != 0)
        .expect("trailer frame");
    let text = String::from_utf8_lossy(trailer.payload);
    assert!(
        text.contains("grpc-status: 13"),
        "畸形 text body 应回 INTERNAL(13)：{text:?}"
    );
    Ok(())
}

// StreamRequest 仅用于确认生成物存在（stream_names 走 query 组装不经解码）
#[allow(unused)]
fn _stream_request_exists(_r: StreamRequest) {}

// Book / Author 类型直接触达（book 由 Author 引用，防 dead_code 误删）
#[allow(unused)]
fn _types_exist(_b: Book) {}
