//! 执行器基建：选择集折叠（fragment 展开、`@skip`/`@include` 求值、变量
//! 展开）、折叠后查找表（[`GraphqlSelection`]）、异步字段并发 join 与
//! 装配器（[`FieldSlot`]/[`assemble`]，宏生成的 resolve 以槽序列喂入）。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde_json::{Map, Value};

use super::lexer::SourcePos;
use super::parser::{
    parse_document, Directive, Document, GqlValue, OpKind, Operation, SelectionNode,
};
use super::{ExecFuture, ExecOut, GraphqlError, GraphqlOperation, PathSeg};

// ---------- 折叠后的选择集 ----------

/// 折叠后的单个字段条目（fragment 已展开、指令已求值、变量已代入）。
#[derive(Debug, Clone)]
pub struct SelectionEntry {
    /// schema 字段名（alias 不影响 contains 判定）。
    pub name: String,
    pub alias: Option<String>,
    /// 字段级参数（变量已展开；同名遮蔽 variables）。
    pub args: Arc<Map<String, Value>>,
    /// 子选择集。
    pub sub: Option<Arc<GraphqlSelection>>,
    /// inline fragment 类型条件（union 语义；对象层仅允许同型条件）。
    pub cond: Option<String>,
    pub pos: SourcePos,
}

impl SelectionEntry {
    /// 输出键：alias 优先，否则字段名。
    pub fn output_key(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    /// 子选择集（缺省空选择集）。
    pub fn sub_sel(&self) -> &GraphqlSelection {
        self.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref())
    }
}

/// 折叠后的选择集：字段名 → 条目查找表 + 查询顺序数组（entries 顺序即
/// 查询顺序，`contains` 与执行器共用同一数据源）。
#[derive(Debug, Clone, Default)]
pub struct GraphqlSelection {
    entries: Vec<SelectionEntry>,
}

impl GraphqlSelection {
    pub fn empty_ref() -> &'static GraphqlSelection {
        static EMPTY: GraphqlSelection = GraphqlSelection {
            entries: Vec::new(),
        };
        &EMPTY
    }

    /// 空选择集（宏生成的代码构造缺省子层视图用）。
    pub fn empty() -> GraphqlSelection {
        GraphqlSelection {
            entries: Vec::new(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &SelectionEntry> {
        self.entries.iter()
    }

    /// 按 schema 字段名查条目（alias 不影响）。
    pub fn entry(&self, field: &str) -> Option<&SelectionEntry> {
        self.entries.iter().find(|e| e.name == field)
    }

    /// 是否包含字段（alias 不影响）。
    pub fn contains(&self, field: &str) -> bool {
        self.entries.iter().any(|e| e.name == field)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

// ---------- 折叠 ----------

/// 折叠选择集：fragment 递归展开 + inline 类型条件继承 + `@skip`/`@include`
/// 求值裁剪 + 变量代入。fragment 循环引用在此拦截。
pub(crate) fn fold_selection(
    nodes: &[SelectionNode],
    doc: &Document,
    vars: &Map<String, Value>,
    stack: &mut Vec<String>,
    cond: Option<String>,
    out: &mut Vec<SelectionEntry>,
) -> Result<(), GraphqlError> {
    // fragment 链式展开深度护栏（不同名 fragment 相互引用不受循环检测
    // 保护，10k 链会打穿线程栈）
    const MAX_SPREAD_DEPTH: usize = 100;
    if stack.len() > MAX_SPREAD_DEPTH {
        return Err(GraphqlError::new(format!(
            "fragment nesting too deep (limit {MAX_SPREAD_DEPTH})"
        )));
    }
    for node in nodes {
        match node {
            SelectionNode::Field(f) => {
                if skip_by_directives(&f.directives, vars)? {
                    continue;
                }
                let args = resolve_args(&f.args, vars)?;
                let sub = if f.sel.is_empty() {
                    None
                } else {
                    let mut entries = Vec::new();
                    // 字段子选择集属于字段自己的类型：外层 fragment 的类型
                    // 条件只作用于本层条目，不下沉（内层 inline fragment
                    // 自带条件会在递归中各自设置）
                    fold_selection(&f.sel, doc, vars, stack, None, &mut entries)?;
                    Some(Arc::new(GraphqlSelection { entries }))
                };
                out.push(SelectionEntry {
                    name: f.name.clone(),
                    alias: f.alias.clone(),
                    args,
                    sub,
                    cond: cond.clone(),
                    pos: f.pos,
                });
            }
            SelectionNode::Spread(s) => {
                if skip_by_directives(&s.directives, vars)? {
                    continue;
                }
                if stack.contains(&s.name) {
                    return Err(GraphqlError::new(format!(
                        "fragment cycle detected: `{}`",
                        s.name
                    )));
                }
                let Some(frag) = doc.fragments.get(&s.name) else {
                    return Err(GraphqlError::new(format!("unknown fragment `{}`", s.name))
                        .with_location(s.pos.line, s.pos.column));
                };
                // fragment 自身的类型条件优先于展开点的上下文条件（展开点
                // 上下文只在 fragment 无类型条件时继承）
                let frag_cond = frag.cond.clone().or_else(|| cond.clone());
                stack.push(s.name.clone());
                let r = fold_selection(&frag.sel, doc, vars, stack, frag_cond, out);
                stack.pop();
                r?;
            }
            SelectionNode::Inline(inl) => {
                if skip_by_directives(&inl.directives, vars)? {
                    continue;
                }
                let inner_cond = inl.cond.clone().or_else(|| cond.clone());
                fold_selection(&inl.sel, doc, vars, stack, inner_cond, out)?;
            }
        }
    }
    Ok(())
}

/// `@skip(if:)`/`@include(if:)` 求值：true = 跳过。其余指令忽略。
fn skip_by_directives(
    directives: &[Directive],
    vars: &Map<String, Value>,
) -> Result<bool, GraphqlError> {
    for d in directives {
        match d.name.as_str() {
            "skip" if eval_if(&d.args, vars, d.pos)? => {
                return Ok(true);
            }
            "include" if !eval_if(&d.args, vars, d.pos)? => {
                return Ok(true);
            }
            _ => {}
        }
    }
    Ok(false)
}

fn eval_if(
    args: &[(String, GqlValue)],
    vars: &Map<String, Value>,
    pos: SourcePos,
) -> Result<bool, GraphqlError> {
    for (k, v) in args {
        if k == "if" {
            let val = match v {
                GqlValue::Variable(name) => vars.get(name).ok_or_else(|| {
                    GraphqlError::new(format!("undefined variable `${name}`"))
                        .with_location(pos.line, pos.column)
                })?,
                other => &other.to_json(),
            };
            return match val {
                Value::Bool(b) => Ok(*b),
                _ => Err(GraphqlError::new("`if` argument must be a boolean")
                    .with_location(pos.line, pos.column)),
            };
        }
    }
    Err(GraphqlError::new("directive requires `if` argument")
        .with_location(pos.line, pos.column))
}

/// 字段参数代入变量（变量缺省 → 请求级错误）。
fn resolve_args(
    args: &[(String, GqlValue)],
    vars: &Map<String, Value>,
) -> Result<Arc<Map<String, Value>>, GraphqlError> {
    if args.is_empty() {
        // 无参字段是绝对多数：共享一份空表免每请求每次段分配
        static EMPTY_ARGS: std::sync::OnceLock<Arc<Map<String, Value>>> = std::sync::OnceLock::new();
        return Ok(Arc::clone(EMPTY_ARGS.get_or_init(|| Arc::new(Map::new()))));
    }
    let mut out = Map::new();
    for (k, v) in args {
        out.insert(k.clone(), resolve_value(v, vars)?);
    }
    Ok(Arc::new(out))
}

fn resolve_value(v: &GqlValue, vars: &Map<String, Value>) -> Result<Value, GraphqlError> {
    Ok(match v {
        GqlValue::Variable(name) => vars
            .get(name)
            .ok_or_else(|| GraphqlError::new(format!("undefined variable `${name}`")))?
            .clone(),
        other => other.to_json(),
    })
}

// ---------- 异步字段并发 join ----------

/// 零依赖 join_all：轮转 poll 至全部完成，输出严格按输入槽位顺序收集
/// （完成顺序无关；输出槽位与输入一一对应）。
pub(crate) fn join_all<'a, O>(
    futs: Vec<Pin<Box<dyn Future<Output = O> + Send + 'a>>>,
) -> JoinAll<'a, O> {
    let n = futs.len();
    JoinAll {
        futs: futs.into_iter().map(Some).collect(),
        out: (0..n).map(|_| None).collect(),
        done: false,
    }
}

pub struct JoinAll<'a, O> {
    futs: Vec<Option<Pin<Box<dyn Future<Output = O> + Send + 'a>>>>,
    /// 按输入槽位顺序的结果（完成的槽位填 Some）。
    out: Vec<Option<O>>,
    done: bool,
}

impl<'a, O> Unpin for JoinAll<'a, O> {}

impl<'a, O> Future for JoinAll<'a, O> {
    type Output = Vec<O>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<O>> {
        let this = self.get_mut();
        if this.done {
            // 全部完成后再次被 poll：结果已取走，返回 Pending 让上层
            // select 语义不至于立刻重复消费（与 join_all 惯例一致）
            return Poll::Pending;
        }
        let mut pending = false;
        for (i, slot) in this.futs.iter_mut().enumerate() {
            if let Some(f) = slot {
                match f.as_mut().poll(cx) {
                    Poll::Ready(v) => {
                        this.out[i] = Some(v);
                        *slot = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            this.done = true;
            Poll::Ready(this.out.iter_mut().map(|o| o.take().expect("slot filled")).collect())
        }
    }
}

// ---------- 槽序列与装配器 ----------

/// 槽体：同步/已完成的现成结果，或待并发装配的 future。
pub(crate) enum SlotBody<'a> {
    Ready(Result<Value, GraphqlError>, Vec<GraphqlError>),
    Pending(ExecFuture<'a>),
}

/// 单字段装配槽（宏生成的 resolve 按 sel.iter() 顺序喂入）。
pub struct FieldSlot<'a> {
    pub(crate) key: String,
    pub(crate) body: SlotBody<'a>,
}

impl<'a> FieldSlot<'a> {
    #[doc(hidden)]
    pub fn ready(
        key: impl Into<String>,
        r: Result<Value, GraphqlError>,
        errs: Vec<GraphqlError>,
    ) -> Self {
        Self {
            key: key.into(),
            body: SlotBody::Ready(r, errs),
        }
    }

    #[doc(hidden)]
    pub fn pending(key: impl Into<String>, fut: ExecFuture<'a>) -> Self {
        Self {
            key: key.into(),
            body: SlotBody::Pending(fut),
        }
    }

    /// Nullable 语义收口：Err 且本字段可空 → 记错误、字段置 null；
    /// 不可空 → Err 上抛（NonNull null 传播，见 design §5.4 第 6 条）。
    #[doc(hidden)]
    pub fn finish(
        key: impl Into<String>,
        r: Result<Value, GraphqlError>,
        errs: Vec<GraphqlError>,
        base_path: Vec<PathSeg>,
        nullable: bool,
    ) -> Self {
        let (r, errs) = Self::finish_tuple(r, errs, base_path, nullable);
        Self::ready(key, r, errs)
    }

    /// finish 的元组形态（Pending future 的 Output 直接复用同一收口语义）。
    #[doc(hidden)]
    pub fn finish_tuple(
        r: Result<Value, GraphqlError>,
        mut errs: Vec<GraphqlError>,
        base_path: Vec<PathSeg>,
        nullable: bool,
    ) -> (Result<Value, GraphqlError>, Vec<GraphqlError>) {
        match r {
            Ok(v) => (Ok(v), errs),
            Err(e) => {
                let e = e.with_path(base_path);
                if nullable {
                    errs.push(e);
                    (Ok(Value::Null), errs)
                } else {
                    (Err(e), errs)
                }
            }
        }
    }
}

/// 装配产物：累计错误 + 触发上抛的首个 NonNull 错误。
pub struct FieldOutcome {
    pub errors: Vec<GraphqlError>,
    pub trigger: Option<GraphqlError>,
}

/// 装配槽序列：提取 Pending future 并发 join；按查询顺序组装输出 map；
/// 首个 Err 为触发错误，后续 Err 记入 errors。
#[doc(hidden)]
pub async fn assemble(mut slots: Vec<FieldSlot<'_>>) -> Result<Value, FieldOutcome> {
    let mut pending_idx = Vec::new();
    let mut futs = Vec::new();
    for (i, slot) in slots.iter_mut().enumerate() {
        if let SlotBody::Pending(f) = &mut slot.body {
            pending_idx.push(i);
            let f = std::mem::replace(
                f,
                Box::pin(std::future::ready((Ok(Value::Null), Vec::new()))),
            );
            futs.push(f);
        }
    }
    let results = join_all(futs).await;
    let mut settled: Vec<Option<ExecOut>> = (0..slots.len()).map(|_| None).collect();
    for (k, out) in results.into_iter().enumerate() {
        settled[pending_idx[k]] = Some(out);
    }
    let mut map = Map::new();
    let mut errs_all: Vec<GraphqlError> = Vec::new();
    let mut trigger: Option<GraphqlError> = None;
    for (i, slot) in slots.into_iter().enumerate() {
        let (r, le) = match slot.body {
            SlotBody::Ready(r, le) => (r, le),
            SlotBody::Pending(_) => settled[i]
                .take()
                .expect("joined future results align with pending slots"),
        };
        errs_all.extend(le);
        match r {
            Ok(v) => {
                map.insert(slot.key, v);
            }
            Err(e) => {
                if trigger.is_none() {
                    trigger = Some(e);
                } else {
                    errs_all.push(e);
                }
            }
        }
    }
    match trigger {
        None => Ok(Value::Object(map)),
        Some(t) => Err(FieldOutcome {
            errors: errs_all,
            trigger: Some(t),
        }),
    }
}

// ---------- 请求准备（HTTP 通道与 WS 订阅共用） ----------

/// 从 query/variables/operationName 组装解析产物。
pub(crate) fn prepare(
    query: &str,
    mut variables: Map<String, Value>,
    operation_name: Option<&str>,
) -> Result<GqlRequest, Vec<GraphqlError>> {
    let doc = parse_document(query)
        .map_err(|e| vec![GraphqlError::new(e.message).with_location(e.pos.line, e.pos.column)])?;
    if doc.ops.is_empty() {
        return Err(vec![GraphqlError::new("document contains no operations")]);
    }
    // 选 operation：点名优先；未点名时必须恰有一个 operation
    let op: &Operation = match operation_name {
        Some(name) => {
            let found = doc.ops.iter().find(|o| o.name.as_deref() == Some(name));
            if found.is_none() {
                return Err(vec![GraphqlError::new(format!(
                    "unknown operation named \"{name}\""
                ))]);
            }
            found.expect("checked above")
        }
        None => {
            if doc.ops.len() > 1 {
                return Err(vec![GraphqlError::new(
                    "must provide operation name if query contains multiple operations",
                )]);
            }
            &doc.ops[0]
        }
    };
    // 变量默认值
    for def in &op.var_defs {
        if !variables.contains_key(&def.name) {
            if let Some(d) = &def.default {
                match resolve_value(d, &variables) {
                    Ok(v) => {
                        variables.insert(def.name.clone(), v);
                    }
                    Err(e) => return Err(vec![e]),
                }
            }
        }
    }
    let vars = Arc::new(variables);
    let mut entries = Vec::new();
    let mut stack = Vec::new();
    fold_selection(&op.sel, &doc, &vars, &mut stack, None, &mut entries)
        .map_err(|e| vec![e])?;
    let root_sel = Arc::new(GraphqlSelection { entries });
    let op_kind = match op.kind {
        OpKind::Query => GraphqlOperation::Query,
        OpKind::Mutation => GraphqlOperation::Mutation,
        OpKind::Subscription => GraphqlOperation::Subscription,
    };
    Ok(GqlRequest {
        op_kind,
        op_name: op.name.clone(),
        variables: vars,
        root_sel,
    })
}

/// 解析产物：选定的 operation、变量表与折叠后的根选择集。
#[derive(Debug, Clone)]
pub struct GqlRequest {
    pub(crate) op_kind: GraphqlOperation,
    pub(crate) op_name: Option<String>,
    pub(crate) variables: Arc<Map<String, Value>>,
    pub(crate) root_sel: Arc<GraphqlSelection>,
}

impl GqlRequest {
    /// operation 种类（端点展开处按此分流 mutation）。
    pub fn op_kind(&self) -> GraphqlOperation {
        self.op_kind
    }

    /// operation 级变量表。
    pub fn variables(&self) -> &Map<String, Value> {
        &self.variables
    }

    /// 根层执行上下文（selection = 根选择集，字段级参数为空）。
    pub fn context(&self) -> super::GraphqlContext {
        super::GraphqlContext::root(
            self.op_kind,
            self.op_name.clone(),
            Arc::clone(&self.variables),
            Arc::clone(&self.root_sel),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：JoinAll 输出必须按输入槽位顺序（完成顺序无关），否则异步
    /// 字段值会互换键位。
    #[test]
    fn join_all_collects_in_input_order() {
        let futs: Vec<Pin<Box<dyn Future<Output = u32> + Send>>> = vec![
            // 慢任务排在前，快任务排在后：快者先完成
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                1
            }),
            Box::pin(async { 2 }),
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                3
            }),
        ];
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(join_all(futs));
        assert_eq!(out, vec![1, 2, 3]);
    }
}
