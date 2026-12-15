#![cfg(all(feature = "std", feature = "graphql"))]
//! GraphQL 客户端端到端：`XxxQuery!` 宏四臂 + 每方法 mutation 宏
//! （`UserRename!` 系）+ GraphqlClient 收发 + graphql-transport-ws 订阅
//! 闭环。服务端复用真实 handler 形态（变量提取参数 / mutation 方法表 /
//! Stream 订阅字段）。

use potato::graphql::client::GraphqlClient;
use potato::graphql::{GraphqlContext, GraphqlError, GraphqlStream};
use potato::HttpServer;
use std::pin::Pin;
use std::time::Duration;

// ---------- 服务端形态（与客户端共用同一定义） ----------

#[potato::graphql]
#[derive(Debug, serde::Deserialize)]
struct Post {
    id: u64,
    title: String,
}

#[potato::graphql]
#[derive(Debug, serde::Deserialize)]
struct User {
    id: u64,
    name: String,
    email: String,
    posts: Vec<Post>,
}

#[potato::graphql(mutation)]
impl User {
    async fn rename(_id: u64, new_name: String) -> anyhow::Result<String> {
        Ok(new_name)
    }
    /// 对象返回 mutation：选择集按方法表返回类型自动追加
    async fn promote(id: u64) -> anyhow::Result<User> {
        Ok(fake_user(id, "promoted"))
    }
}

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

#[potato::graphql]
#[derive(Debug, serde::Deserialize)]
struct Tick {
    seq: u64,
    label: String,
}

/// 订阅载体：Stream 字段即订阅源（`#[graphql(subscription)]` 归组）
#[potato::graphql]
struct Live {
    #[graphql(subscription)]
    tick: Tick,
}

fn fake_user(id: u64, name: &str) -> User {
    UserBuilder! {
        id: id,
        name: name.to_string(),
        email: format!("{name}@x"),
        posts: vec![PostBuilder! { id: 1, title: "t".to_string() }],
    }
}

fn tick_stream(
    ctx: &GraphqlContext,
) -> Pin<Box<dyn GraphqlStream<Item = anyhow::Result<Tick, GraphqlError>> + Send>> {
    let limit = ctx.get("limit").and_then(|v| v.as_u64()).unwrap_or(3);
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        for i in 0..limit {
            let item = TickBuilder! {
                seq: i,
                label: format!("t{i}"),
            };
            if tx.send(Ok(item)).await.is_err() {
                break;
            }
        }
    });
    Box::pin(potato::graphql::channel_stream(rx))
}

#[potato::graphql]
#[potato::http_post("/gql/user")]
async fn get_user(id: u64, _g: &GraphqlContext) -> anyhow::Result<User> {
    Ok(fake_user(id, &format!("user-{id}")))
}

#[potato::graphql]
#[potato::http_post("/gql/users")]
async fn get_users(_g: &GraphqlContext) -> anyhow::Result<Vec<User>> {
    Ok(vec![fake_user(1, "a"), fake_user(2, "b")])
}

#[potato::graphql]
#[potato::http_post("/gql/repo")]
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

#[potato::graphql]
#[potato::http_post("/gql/live")]
async fn get_live(_g: &GraphqlContext) -> anyhow::Result<Live> {
    // 订阅源字段走裸结构体字面量（Builder! 的表达式臂会再包一层
    // Field::Value，与 Field::stream 直传冲突）
    Ok(Live {
        tick: potato::graphql::Field::stream(tick_stream),
    })
}

/// WS 升级入口（订阅走 GET 变体同路径）
#[potato::graphql]
#[potato::http_get("/gql/live_ws")]
async fn get_live_ws(_g: &GraphqlContext) -> anyhow::Result<Live> {
    // 订阅源字段走裸结构体字面量（Builder! 的表达式臂会再包一层
    // Field::Value，与 Field::stream 直传冲突）
    Ok(Live {
        tick: potato::graphql::Field::stream(tick_stream),
    })
}

// ---------- 测试 ----------

async fn start_server(addr: &str) -> tokio::task::JoinHandle<()> {
    let mut server = HttpServer::new(addr);
    let handle = tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle
}

#[tokio::test]
async fn client_query_shapes() {
    let addr = "127.0.0.1:32620";
    let server = start_server(addr).await;
    let gql = GraphqlClient::new(format!("http://{addr}"));

    // query 带参：值内联进宏 → variables 信封；选择集全字段自动生成
    let u: User = gql.query("/gql/user", UserQuery!(id: 7)).await.expect("query ok");
    assert_eq!(*u.id(), 7);
    assert_eq!(u.name().as_str(), "user-7");
    assert_eq!(u.email().as_str(), "user-7@x");
    assert_eq!(u.posts().len(), 1);
    assert_eq!(u.posts()[0].title().as_str(), "t");

    // query 无参 + Vec 形态
    let us: Vec<User> = gql.query("/gql/users", UserQuery!()).await.expect("vec query ok");
    assert_eq!(us.len(), 2);
    assert_eq!(us[1].name().as_str(), "b");

    // union 选择集：__typename + 内联片段自动展开
    let repo: potato::serde_json::Value =
        gql.query("/gql/repo", RepoQuery!(variant: "bot")).await.expect("union query ok");
    assert_eq!(repo["owner"]["__typename"], "Bot", "{}", repo);
    assert_eq!(repo["owner"]["id"], 7, "{}", repo);

    server.abort();
}

#[tokio::test]
async fn client_mutation_scalar_and_object() {
    let addr = "127.0.0.1:32621";
    let server = start_server(addr).await;
    let gql = GraphqlClient::new(format!("http://{addr}"));

    // 标量返回：选择集为空（方法宏展开期已知返回 String）
    let name: String = gql
        .mutate("/gql/user", UserRename!(id: 1, new_name: "bob"))
        .await
        .expect("scalar mutation ok");
    assert_eq!(name, "bob");

    // 对象返回：返回类型选择集按展开期返回类型自动追加
    let u: User = gql
        .mutate("/gql/user", UserPromote!(id: 9))
        .await
        .expect("object mutation ok");
    assert_eq!(*u.id(), 9);
    assert_eq!(u.name().as_str(), "promoted");

    server.abort();
}

#[tokio::test]
async fn client_query_raw_escape_hatch() {
    let addr = "127.0.0.1:32622";
    let server = start_server(addr).await;
    let gql = GraphqlClient::new(format!("http://{addr}"));

    // 手写部分选择（别名/指令等高级特性逃生门）
    let v: potato::serde_json::Value = gql
        .query_raw("/gql/users", "{ id name }")
        .await
        .expect("raw query ok");
    assert_eq!(v[0]["id"], 1, "{}", v);
    assert!(v[0].get("email").is_none(), "{}", v);

    // 错误形态：信封 errors 原样（unknown field 校验错误；打无需参数
    // 的端点，避开 /gql/user 的必填变量拦截）
    let errs = gql
        .query_raw::<potato::serde_json::Value>("/gql/users", "{ nope }")
        .await
        .expect_err("unknown field must error");
    assert!(
        errs.iter().any(|e| e.message.contains("unknown field")),
        "{errs:?}"
    );

    server.abort();
}

#[tokio::test]
async fn client_subscription_lifecycle() {
    let addr = "127.0.0.1:32623";
    let server = start_server(addr).await;
    let gql = GraphqlClient::new(format!("http://{addr}"));

    // 带参订阅：limit 经 variables → Stream 字段逐帧 next
    let mut sub = gql
        .subscribe("/gql/live_ws", LiveQuery!(tick, limit: 2))
        .await
        .expect("subscribe ok");
    let t1: Tick = sub.recv().await.expect("recv 1").expect("some");
    assert_eq!(*t1.seq(), 0);
    assert_eq!(t1.label().as_str(), "t0");
    let t2 = sub.recv().await.expect("recv 2").expect("some");
    assert_eq!(*t2.seq(), 1);
    // 服务端流结束 → complete → recv 恒 None
    assert!(sub.recv().await.expect("end").is_none());
    sub.complete().await;

    // 无参订阅（默认 limit 3）+ 主动取消后 recv 恒 None
    let mut sub2 = gql
        .subscribe("/gql/live_ws", LiveQuery!(tick))
        .await
        .expect("subscribe ok");
    let first: Tick = sub2.recv().await.expect("recv").expect("some");
    assert_eq!(*first.seq(), 0);
    sub2.complete().await;
    assert!(sub2.recv().await.expect("after complete").is_none());

    server.abort();
}
