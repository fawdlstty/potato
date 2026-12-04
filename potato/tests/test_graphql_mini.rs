#![cfg(all(feature = "std", feature = "graphql"))]

#[potato::graphql]
struct Post {
    id: u64,
    title: String,
}

#[potato::graphql(mutation)]
impl Post {
    async fn rename(_id: u64, new_name: String) -> anyhow::Result<String> {
        Ok(new_name)
    }
    fn touch(id: u64) -> u64 {
        id
    }
    fn archive(_id: u64) -> bool {
        true
    }
}

// 未标注 impl 块：普通 Rust 关联函数，不进方法表
impl Post {
    #[allow(dead_code)]
    fn helper(x: u32) -> u32 {
        x
    }
}

/// 端点分流处的探测形态镜像（**具体类型语境**：泛型 helper 里探测恒退化）。
fn post_mutation_probe() -> (
    Option<&'static [potato::graphql::GqlMutationDesc]>,
    potato::graphql::MutExecFn,
) {
    use potato::graphql::{MutationEmit as _, MutationTableProbe as _};
    let table = (&&potato::graphql::MutationProbe::<Post>::new()).gql_mutation_table();
    let exec: potato::graphql::MutExecFn = Box::new(|entry, ctx| {
        Box::pin(async move {
            (&&potato::graphql::MutationProbe::<Post>::new())
                .gql_mutation_exec(entry, ctx)
                .await
        })
    });
    (table, exec)
}

fn post_mutation_table() -> Option<&'static [potato::graphql::GqlMutationDesc]> {
    use potato::graphql::MutationTableProbe as _;
    (&&potato::graphql::MutationProbe::<Post>::new()).gql_mutation_table()
}

#[test]
fn mutation_table_contents() {
    use potato::graphql::GraphqlMutations;
    let t = <Post as GraphqlMutations>::GQL_MUTATIONS;
    let names: Vec<_> = t.iter().map(|m| m.name).collect();
    assert_eq!(names, ["rename", "touch", "archive"], "method table mismatch");
    // 具体类型语境的 autoref 探测（宏展开处同形态）
    assert_eq!(post_mutation_table().map(|t| t.len()), Some(3));
}

#[tokio::test]
async fn mutation_exec_works() {
    use potato::graphql::{execute, mutate, parse_request, Graphql, GraphqlMutations};
    let mk = || Graphql::bare(PostBuilder! { id: 1u64, title: "t".to_string() });
    // query 点方法 → 双向隔离 unknown field
    let r = execute("{ rename(id: 1) }", Default::default(), None, mk()).await;
    assert!(r.is_err(), "query must not see mutation methods");
    // mutation 点 struct 字段 → 双向隔离 unknown field
    let r = execute("mutation { id }", Default::default(), None, mk()).await;
    assert!(r.is_err(), "mutation must not see struct fields");
    // 未标注块的方法（helper）不进方法表
    let names: Vec<_> = <Post as GraphqlMutations>::GQL_MUTATIONS
        .iter()
        .map(|m| m.name)
        .collect();
    assert!(!names.contains(&"helper"), "unannotated impl must not register");

    // 端点分流路径：具体语境探测 + mutate（跳过 handler、根对象不需要存在）
    let parsed = parse_request(
        "mutation { rename(id: 1, new_name: \"x\") archive(id: 2) touch(id: 3) }",
        Default::default(),
        None,
    )
    .expect("parse ok");
    let resp = mutate::<Post>(parsed, post_mutation_table(), post_mutation_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert!(v.get("errors").is_none(), "{body}");
    assert_eq!(v["data"]["rename"], "x");
    assert_eq!(v["data"]["archive"], true);
    assert_eq!(v["data"]["touch"], 3);

    // 校验失败（未知 mutation 字段）= 请求级错误：仅 errors 无 data 键
    let parsed =
        parse_request("mutation { nope }", Default::default(), None).expect("parse ok");
    let resp = mutate::<Post>(parsed, post_mutation_table(), post_mutation_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert!(v.get("data").is_none(), "request-level errors carry no data: {body}");
    assert!(v["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("unknown mutation field `nope`"), "{body}");
}
