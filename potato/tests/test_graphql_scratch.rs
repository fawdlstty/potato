#![cfg(all(feature = "std", feature = "graphql"))]
//! scratch：端点级编译验证（宏形态 + handler 侧 mutation 分流；迭代期临时文件，
//! 正式化后并入 test_graphql.rs）。

use potato::graphql::GraphqlContext;
use potato::HttpServer;
use std::sync::atomic::{AtomicUsize, Ordering};

/// handler 副作用计数（mutation 分流跳过 handler 的铁证探针）
static HANDLER_HITS: AtomicUsize = AtomicUsize::new(0);
/// GET 变体独立计数（仅 WS 测试路径触达，避免并发测试共享竞态）
static WS_HITS: AtomicUsize = AtomicUsize::new(0);

#[potato::graphql]
struct Post {
    id: u64,
    title: String,
}

#[potato::graphql]
struct User {
    id: u64,
    name: String,
    email: String,
    posts: Vec<Post>,
}

// 形态 A：块级 (mutation) 全量标注——块内全部方法 = mutation 字段
#[potato::graphql(mutation)]
impl User {
    async fn rename(_id: u64, new_name: String) -> anyhow::Result<String> {
        Ok(new_name)
    }
    fn touch(id: u64) -> u64 {
        id
    }
}

#[potato::graphql]
enum Pet {
    Dog { name: String },
    Cat { lives: u32 },
}

/// 回归载体：对象型 union 变体字段（此前 Wrap 双引用退化到 Serialize 叶子
/// 路径，选择集必报错）+ 跨变体 fragment 跳过
#[potato::graphql]
enum Owner {
    Org { profile: Post },
    Bot { id: u32 },
}

#[potato::graphql]
struct Repo {
    owner: Owner,
    stars: u32,
}

async fn load_email(id: u64) -> String {
    format!("u{id}@x")
}

async fn load_posts(id: u64, limit: Option<u64>) -> Vec<Post> {
    vec![PostBuilder! {
        id: id,
        title: format!("p{limit:?}"),
    }]
}

#[potato::graphql]
#[potato::http_post("/graphql/user")]
async fn get_user(id: u64, g: &GraphqlContext) -> anyhow::Result<User> {
    HANDLER_HITS.fetch_add(1, Ordering::Relaxed);
    if g.contains("posts") {
        // 预取演示位
    }
    Ok(UserBuilder! {
        id: id,
        name: format!("user-{id}"),
        email: async move { load_email(id).await },
        posts: |ctx| async move {
            let limit = ctx.get("limit").and_then(|v| v.as_u64());
            load_posts(id, limit).await
        },
    }.build(g))
}

#[test]
fn scratch_compiles() {
    let _ = HttpServer::new("127.0.0.1:32600");
}

#[tokio::test]
async fn union_object_variant_field_and_cross_member_skip() {
    use std::time::Duration;
    let server_addr = "127.0.0.1:32604";
    let mut server = HttpServer::new(server_addr);
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let post_gql = |body: String| {
        let url = format!("http://{server_addr}/graphql/repo");
        async move {
            potato::post(
                &url,
                body.into_bytes(),
                vec![potato::Headers::Content_Type("application/json".into())],
            )
            .await
            .expect("post ok")
        }
    };
    let json_of = |r: potato::HttpResponse| {
        let b = match r.body {
            potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
            _ => panic!("unexpected stream body"),
        };
        potato::serde_json::from_str::<potato::serde_json::Value>(&b)
            .unwrap_or_else(|e| panic!("bad json: {e}: {b}"))
    };

    // 匹配变体的对象型字段经 fragment 正常解析（回归 Wrap 双引用）
    let v = json_of(
        post_gql(
            r#"{"query":"{ owner { __typename ... on Org { profile { id title } } } }"}"#
                .to_string(),
        )
        .await,
    );
    assert!(v.get("errors").is_none(), "{}", v);
    assert_eq!(v["data"]["owner"]["__typename"], "Org", "{}", v);
    assert_eq!(v["data"]["owner"]["profile"]["title"], "t", "{}", v);

    // 非匹配变体的 fragment 字段被跳过：不产出也不报错（此前误报
    // unknown field `id` on union member `Org`）
    let v = json_of(
        post_gql(
            r#"{"query":"{ owner { ... on Org { profile { title } } ... on Bot { id } } }"}"#
                .to_string(),
        )
        .await,
    );
    assert!(v.get("errors").is_none(), "{}", v);
    assert!(v["data"]["owner"].get("id").is_none(), "{}", v);
    assert_eq!(v["data"]["owner"]["profile"]["title"], "t", "{}", v);

    // 匹配 Bot 变体：id 字段经 fragment 正常解析（覆盖 Bot 实际构造路径）
    let v = json_of(
        post_gql(
            r#"{"query":"query($variant:String){ owner { __typename ... on Bot { id } ... on Org { profile { title } } } }","variables":{"variant":"bot"}}"#.to_string(),
        )
        .await,
    );
    assert!(v.get("errors").is_none(), "{}", v);
    assert_eq!(v["data"]["owner"]["__typename"], "Bot", "{}", v);
    assert_eq!(v["data"]["owner"]["id"], 7, "{}", v);
    assert!(v["data"]["owner"].get("profile").is_none(), "{}", v);

    server_handle.abort();
}

#[potato::graphql]
#[potato::http_post("/graphql/repo")]
async fn get_repo(g: &GraphqlContext) -> anyhow::Result<Repo> {
    let owner = if g.get("variant").and_then(|v| v.as_str()) == Some("bot") {
        Owner::Bot { id: 7 }
    } else {
        Owner::Org {
            profile: PostBuilder! { id: 1, title: "t".to_string() },
        }
    };
    Ok(RepoBuilder! {
        owner,
        stars: 5,
    })
}

#[tokio::test]
async fn mutation_endpoint_end_to_end() {
    use std::time::Duration;
    let server_addr = "127.0.0.1:32601";
    let mut server = HttpServer::new(server_addr);
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let post_gql = |body: String| {
        let url = format!("http://{server_addr}/graphql/user");
        async move {
            potato::post(
                &url,
                body.into_bytes(),
                vec![potato::Headers::Content_Type("application/json".into())],
            )
            .await
            .expect("post ok")
        }
    };
    let body_of = |r: potato::HttpResponse| match r.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let json_of = |r: potato::HttpResponse| {
        let b = body_of(r);
        potato::serde_json::from_str::<potato::serde_json::Value>(&b).unwrap_or_else(|e| panic!("bad json: {e}: {b}"))
    };

    // query → handler 触发（副作用 +1）
    let v = json_of(
        post_gql(r#"{"query":"{ id }","variables":{"id":7}}"#.to_string()).await,
    );
    assert_eq!(v["data"]["id"], 7, "{}", v);
    assert_eq!(HANDLER_HITS.load(Ordering::Relaxed), 1, "query must hit handler");

    // mutation → 方法触发、handler 副作用零增量（分流在 handler 调用前）
    let v = json_of(
        post_gql(
            r#"{"query":"mutation { touch(id: 3) rename(id: 1, new_name: \"x\") }"}"#.to_string(),
        )
        .await,
    );
    assert!(v.get("errors").is_none(), "{}", v);
    assert_eq!(v["data"]["touch"], 3);
    assert_eq!(v["data"]["rename"], "x");
    assert_eq!(
        HANDLER_HITS.load(Ordering::Relaxed),
        1,
        "mutation must skip handler entirely"
    );

    // 再一次 query → handler 再次触发
    let v = json_of(
        post_gql(r#"{"query":"{ id }","variables":{"id":8}}"#.to_string()).await,
    );
    assert_eq!(v["data"]["id"], 8, "{}", v);
    assert_eq!(HANDLER_HITS.load(Ordering::Relaxed), 2);

    // query 点 mutation 方法 → 请求级 unknown field（双向隔离）
    let v = json_of(
        post_gql(
            r#"{"query":"{ touch(id: 1) }","variables":{"id":1}}"#.to_string(),
        )
        .await,
    );
    assert!(v.get("data").is_none(), "{}", v);
    assert!(v["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unknown field `touch`"), "{}", v);

    // introspection：mutationType 从方法表输出
    let v = json_of(
        post_gql(
            r#"{"query":"{ __schema { mutationType { name fields { name } } } }","variables":{"id":1}}"#.to_string(),
        )
        .await,
    );
    let mt = &v["data"]["__schema"]["mutationType"];
    assert_eq!(mt["name"], "User", "{}", v);
    let fields: Vec<&str> = mt["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["rename", "touch"], "{}", v);

    server_handle.abort();
}

#[tokio::test]
async fn ws_mutation_rejected_before_handler() {
    use std::time::Duration;
    let server_addr = "127.0.0.1:32603";
    let mut server = HttpServer::new(server_addr);
    let server_handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut ws = potato::Websocket::connect(&format!("ws://{server_addr}/graphql/user_get"), vec![])
        .await
        .expect("ws connect ok");
    ws.send_text(r#"{"type":"connection_init"}"#).await.expect("send init");
    // 等 connection_ack
    loop {
        match ws.recv().await.expect("recv ack") {
            potato::WsFrame::Text(t) => {
                if t.contains("connection_ack") {
                    break;
                }
            }
            potato::WsFrame::Close(_) => panic!("closed before ack"),
            _ => {}
        }
    }
    // subscribe 携带 mutation → 请求级 error 帧，handler 副作用零触发
    ws.send_text(
        r#"{"type":"subscribe","id":"1","payload":{"query":"mutation { touch(id: 1) }"}}"#,
    )
    .await
    .expect("send subscribe");
    let mut got_error = false;
    for _ in 0..5 {
        match ws.recv().await.expect("recv error") {
            potato::WsFrame::Text(t) => {
                if t.contains("\"error\"") && t.contains("HTTP channel") {
                    got_error = true;
                    break;
                }
                if t.contains("connection_ack") {
                    continue;
                }
                panic!("unexpected frame: {t}");
            }
            potato::WsFrame::Close(_) => break,
            _ => {}
        }
    }
    assert!(got_error, "mutation subscribe must be rejected with error frame");
    assert_eq!(
        WS_HITS.load(Ordering::Relaxed),
        0,
        "ws mutation must not hit handler"
    );
    server_handle.abort();
}

// 同路径 GET 变体：GET query 通道 + WebSocket 升级入口（订阅/mutation 拒绝）
#[potato::graphql]
#[potato::http_get("/graphql/user_get")]
async fn get_user_get(id: u64, g: &GraphqlContext) -> anyhow::Result<User> {
    WS_HITS.fetch_add(1, Ordering::Relaxed);
    get_user(id, g).await
}

