#![cfg(all(feature = "std", feature = "graphql"))]
//! mutation 改版全清单测试：方法表形态 / 执行语义 / 参数提取 / introspection。

use potato::graphql::{
    introspect_schema, mutate, parse_request, GraphqlContext, GraphqlMutations, GqlMutationDesc,
    MutExecFn, MutationProbe,
};
use std::sync::Mutex;

// ---------- 形态 B：裸块级锚点 + 方法级 #[mutation] ----------

#[potato::graphql]
struct Cfg {
    mode: u32,
}

#[potato::graphql]
impl Cfg {
    #[mutation]
    fn set_mode(mode: u32) -> u32 {
        mode
    }
    // 未标记 = 普通关联函数，不进方法表
    fn unmarked(x: u32) -> u32 {
        x
    }
    // 精确单 ident 匹配：#[mutation_x] 这类近似标记不被剥除收集（不进表），
    // 保留原样交 rustc 处理——作为未注册属性即原生 unknown attribute 硬报错，
    // 不可能静默登记（编译失败形态，无法在可编译测试文件中直接断言）
}

// ---------- 执行/参数测试类型 ----------

#[potato::graphql]
struct Item {
    id: u64,
    label: String,
}

static ORDER_LOG: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

#[potato::graphql(mutation)]
impl Item {
    async fn fail(id: u64) -> anyhow::Result<String> {
        if id == 0 {
            Err(anyhow::anyhow!("boom-{id}"))
        } else {
            Ok(format!("ok-{id}"))
        }
    }
    async fn step_a() -> u32 {
        ORDER_LOG.lock().unwrap().push("a-start");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        ORDER_LOG.lock().unwrap().push("a-end");
        1
    }
    async fn step_b() -> u32 {
        ORDER_LOG.lock().unwrap().push("b-start");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        ORDER_LOG.lock().unwrap().push("b-end");
        2
    }
    fn touch(id: u64) -> u64 {
        id
    }
    fn opt(x: Option<u32>) -> String {
        format!("{x:?}")
    }
    // 上下文注入：叶子返回直接观察 contains（本方法字段名不在选择集内）
    fn ctx_peek(g: &GraphqlContext) -> String {
        if g.contains("make_with_ctx") {
            "seen-root-sibling".to_string()
        } else if g.contains("ctx_peek") {
            "seen-self".to_string()
        } else {
            "unseen".to_string()
        }
    }
    // 上下文注入：子选择集视图可见（返回对象，按声明了哪些子字段判断）
    fn make_with_ctx(g: &GraphqlContext) -> Item {
        let label = if g.contains("label") {
            "with-label"
        } else {
            "without-label"
        };
        ItemBuilder! { id: 1u64, label: label.to_string() }
    }
    async fn make(id: u64) -> anyhow::Result<Item> {
        Ok(ItemBuilder! {
            id: id,
            label: format!("l{id}"),
        })
    }
}

/// 具体类型语境的探测镜像（宏端点展开处同形态；泛型 helper 里探测恒退化）。
fn item_probe() -> (Option<&'static [GqlMutationDesc]>, MutExecFn) {
    use potato::graphql::{MutationEmit as _, MutationTableProbe as _};
    let table = (&&MutationProbe::<Item>::new()).gql_mutation_table();
    let exec: MutExecFn = Box::new(|entry, ctx| {
        Box::pin(async move {
            (&&MutationProbe::<Item>::new())
                .gql_mutation_exec(entry, ctx)
                .await
        })
    });
    (table, exec)
}

fn cfg_table() -> Option<&'static [GqlMutationDesc]> {
    use potato::graphql::MutationTableProbe as _;
    (&&MutationProbe::<Cfg>::new()).gql_mutation_table()
}

fn item_table() -> Option<&'static [GqlMutationDesc]> {
    use potato::graphql::MutationTableProbe as _;
    (&&MutationProbe::<Item>::new()).gql_mutation_table()
}

// ---------- 方法表形态 ----------

#[test]
fn anchored_impl_partial_table() {
    // 形态 B：仅 #[mutation] 标记方法进表；未标记/mutation_x 不进
    let names: Vec<_> = cfg_table().unwrap().iter().map(|m| m.name).collect();
    assert_eq!(names, ["set_mode"], "{names:?}");
    // 原方法保留可直调
    assert_eq!(Cfg::set_mode(7), 7);
    assert_eq!(Cfg::unmarked(3), 3);
}

#[test]
fn vec_root_forwards_table() {
    use potato::graphql::MutationTableProbe as _;
    // Vec<T> 根转发元素类型方法表
    assert_eq!(
        <Vec<Item> as GraphqlMutations>::GQL_MUTATIONS.len(),
        <Item as GraphqlMutations>::GQL_MUTATIONS.len()
    );
    let vt = (&&MutationProbe::<Vec<Item>>::new()).gql_mutation_table();
    assert_eq!(vt.map(|t| t.len()), item_table().map(|t| t.len()));
}

// ---------- 执行语义 ----------

#[tokio::test]
async fn result_err_null_propagation() {
    let parsed = parse_request("mutation { fail(id: 0) }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    // NonNull 上溯：根字段 Err → 整个 data null + errors
    assert_eq!(v["data"], potato::serde_json::Value::Null, "{body}");
    assert!(v["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("boom-0"), "{body}");
}

#[tokio::test]
async fn serial_execution_order() {
    ORDER_LOG.lock().unwrap().clear();
    let parsed = parse_request("mutation { step_a step_b }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    assert!(body.contains("\"step_a\":1"), "{body}");
    let log = ORDER_LOG.lock().unwrap().clone();
    // 串行：上一字段完整执行（含 await 完成）后再下一个
    assert_eq!(log, ["a-start", "a-end", "b-start", "b-end"], "{log:?}");
}

#[tokio::test]
async fn object_subselection_recursive() {
    let parsed =
        parse_request("mutation { make(id: 9) { id label } }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["make"]["id"], 9, "{body}");
    assert_eq!(v["data"]["make"]["label"], "l9", "{body}");
}

// ---------- 参数提取五项 ----------

#[tokio::test]
async fn field_args_shadow_variables() {
    // 字段级参数优先 variables（遮蔽）
    let mut vars = potato::serde_json::Map::new();
    vars.insert("id".into(), potato::serde_json::json!(1u64));
    let parsed = parse_request("mutation { touch(id: 5) }", vars, None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["touch"], 5, "{body}");

    // variables 兜底
    let mut vars = potato::serde_json::Map::new();
    vars.insert("id".into(), potato::serde_json::json!(2u64));
    let parsed = parse_request("mutation { touch }", vars, None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["touch"], 2, "{body}");
}

#[tokio::test]
async fn missing_required_request_level() {
    // 必填缺失 → 请求级错误（无 data 键）
    let parsed = parse_request("mutation { touch }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert!(v.get("data").is_none(), "{body}");
    assert!(v["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("missing required argument `id`"), "{body}");
}

#[tokio::test]
async fn type_mismatch_exec_level() {
    // 类型不匹配留执行期 → per-field 错误（data 键在场，字段 null）
    let mut vars = potato::serde_json::Map::new();
    vars.insert("id".into(), potato::serde_json::json!("notanumber"));
    let parsed = parse_request("mutation { touch }", vars, None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert!(v.get("data").is_some(), "{body}");
    assert_eq!(v["data"]["touch"], potato::serde_json::Value::Null, "{body}");
    assert!(v["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("variable type mismatch"), "{body}");
}

#[tokio::test]
async fn option_defaults_none() {
    // Option 缺省 None
    let parsed = parse_request("mutation { opt }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["opt"], "None", "{body}");

    let mut vars = potato::serde_json::Map::new();
    vars.insert("x".into(), potato::serde_json::json!(3u32));
    let parsed = parse_request("mutation { opt }", vars, None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["opt"], "Some(3)", "{body}");
}

#[tokio::test]
async fn context_injection_sees_subselection() {
    // &GraphqlContext 注入：方法层 ctx = 请求级 + 本方法子选择集视图。
    // 返回对象方法：contains 按"本方法声明的子字段"判定（非根选择集）
    let parsed = parse_request(
        "mutation { make_with_ctx { id label } }",
        Default::default(),
        None,
    )
    .unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["make_with_ctx"]["label"], "with-label", "{body}");

    // 叶子方法 ctx_peek：本方法字段名在其自身层不可见（contains 查的是
    // 字段子选择集，非兄弟字段）→ "unseen"
    let parsed = parse_request("mutation { ctx_peek }", Default::default(), None).unwrap();
    let resp = mutate::<Item>(parsed, item_table(), item_probe().1).await;
    let body = match resp.body {
        potato::HttpResponseBody::Data(b) => String::from_utf8(b.to_vec()).unwrap(),
        _ => panic!("unexpected stream body"),
    };
    let v: potato::serde_json::Value = potato::serde_json::from_str(&body).unwrap();
    assert_eq!(v["data"]["ctx_peek"], "unseen", "{body}");
}

// ---------- introspection ----------

#[test]
fn mutation_type_null_without_block() {
    // 无方法表 → mutationType null；有方法表 → 根类型名 + 方法表字段。
    // __schema 子选择集经真实解析产物取得（introspect 按子集裁剪输出键）
    let parsed = parse_request(
        "{ __schema { mutationType { name fields { name } } } }",
        Default::default(),
        None,
    )
    .unwrap();
    let entry = parsed
        .context()
        .selection()
        .entry("__schema")
        .and_then(|e| e.sub.clone())
        .expect("__schema subselection");
    let sub = &entry;

    #[potato::graphql]
    struct Bare {
        x: u32,
    }
    let root = <Bare as potato::graphql::GraphqlObject>::gql_root_ref();
    let v = introspect_schema(&root, sub, None);
    assert_eq!(v["mutationType"], potato::serde_json::Value::Null, "{v}");

    let root = <Item as potato::graphql::GraphqlObject>::gql_root_ref();
    let v = introspect_schema(&root, sub, item_table());
    assert_eq!(v["mutationType"]["name"], "Item", "{v}");
    let fields: Vec<&str> = v["mutationType"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        fields,
        ["fail", "step_a", "step_b", "touch", "opt", "ctx_peek", "make_with_ctx", "make"],
        "{v}"
    );
}

// 双向隔离 / 跳过 handler / 端到端分流 → test_graphql_scratch.rs（HTTP 端点级）
// query 点方法隔离（execute 通道） → test_graphql_mini.rs
