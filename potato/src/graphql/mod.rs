//! GraphQL 端点运行时（feature = "graphql"）。
//!
//! 自研解析器/执行器/introspection/graphql-transport-ws 订阅，零新增依赖；
//! `#[graphql]` 属性宏（potato-macro）为结构体生成 Field 包装 + Builder 宏 +
//! schema 描述四件套，为 handler 做签名翻译。设计要点（正本 design.md
//! GraphQL 节）：
//!
//! - `Field<T>` 四态：`Value`（已物化）/`Sync`（同步闭包，查询带该字段才
//!   执行）/`Async`（异步闭包，同选择集多异步字段并发；mutation 串行）/
//!   `Stream`（仅 subscription 可执行，graphql-transport-ws 泵）；
//! - 响应信封：全 200；执行已发生 `{"data": ...}`（字段错误附 `errors`）；
//!   请求级错误（无 query/语法/校验失败）仅 `{"errors": [...]}` 无 data 键；
//! - 叶子/对象分派：`Emit` 双探测（`&Wrap<T>` 对象步先命中 `GraphqlObject`、
//!   `Wrap<T>` 兜底步命中 `Serialize`），闭包返回值 `OutWrap` 探测兼容
//!   `T`（需 Clone，经 autoref 兜底步）与 `Result<T, Into<GraphqlError>>`
//!   （by-value 首步优先，无需 Clone）两形态；
//! - `GraphqlContext` 一个类型贯穿两层：handler 层 = 根选择集，字段闭包层 =
//!   该字段子选择集 + 字段级参数（同名遮蔽 variables）。

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use serde_json::{Map, Value};

use crate::HttpMethod;
use crate::{HttpRequest, HttpResponse};

pub mod client;
pub mod executor;
pub mod lexer;
pub mod parser;
pub mod schema;
pub(crate) mod ws;

pub use executor::{assemble, FieldSlot, GqlRequest, GraphqlSelection, SelectionEntry};
pub use lexer::SourcePos;
pub use parser::GqlValue;
pub use schema::{
    builtin_scalar_name, GqlArgDesc, GqlFieldDesc, GqlKind, GqlMutationDesc, GqlTypeDesc,
    GqlTypeRef, RtTypeRef, scalar_desc, GQL_SCALAR_BOOLEAN, GQL_SCALAR_FLOAT, GQL_SCALAR_ID,
    GQL_SCALAR_INT, GQL_SCALAR_STRING,
};
pub use schema::introspect_schema;

// ---------- 错误与路径 ----------

/// GraphQL 错误（message + locations + path，响应 errors 数组元素）。
#[derive(Debug, Clone)]
pub struct GraphqlError {
    pub message: String,
    pub locations: Vec<SourcePos>,
    pub path: Vec<PathSeg>,
}

/// 错误路径段：字段名或列表下标。
#[derive(Debug, Clone)]
pub enum PathSeg {
    Field(String),
    Index(usize),
}

impl GraphqlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            locations: Vec::new(),
            path: Vec::new(),
        }
    }

    /// 附语法/校验源位置。
    pub fn with_location(mut self, line: usize, column: usize) -> Self {
        self.locations.push(SourcePos { line, column });
        self
    }

    /// 附执行路径（字段名/列表下标链）。
    pub fn with_path(mut self, path: Vec<PathSeg>) -> Self {
        self.path = path;
        self
    }

    /// 响应 errors 数组元素形态。
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("message".into(), Value::from(self.message.as_str()));
        if !self.locations.is_empty() {
            let locs: Vec<Value> = self
                .locations
                .iter()
                .map(|l| {
                    let mut o = Map::new();
                    o.insert("line".into(), Value::from(l.line as u64));
                    o.insert("column".into(), Value::from(l.column as u64));
                    Value::Object(o)
                })
                .collect();
            obj.insert("locations".into(), Value::Array(locs));
        }
        if !self.path.is_empty() {
            let segs: Vec<Value> = self
                .path
                .iter()
                .map(|p| match p {
                    PathSeg::Field(name) => Value::from(name.as_str()),
                    PathSeg::Index(i) => Value::from(*i as u64),
                })
                .collect();
            obj.insert("path".into(), Value::Array(segs));
        }
        Value::Object(obj)
    }
}

impl From<anyhow::Error> for GraphqlError {
    fn from(e: anyhow::Error) -> Self {
        GraphqlError::new(format!("{e:#}"))
    }
}

/// operation 种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphqlOperation {
    Query,
    Mutation,
    Subscription,
}


impl From<String> for GraphqlError {
    fn from(message: String) -> Self {
        GraphqlError::new(message)
    }
}

impl From<&str> for GraphqlError {
    fn from(message: &str) -> Self {
        GraphqlError::new(message)
    }
}

// ---------- 执行上下文 ----------

struct SharedCtx {
    op: GraphqlOperation,
    op_name: Option<String>,
    variables: Arc<Map<String, Value>>,
}

struct LayerCtx {
    selection: Arc<GraphqlSelection>,
    /// 本层字段级参数（根层为空）。
    args: Arc<Map<String, Value>>,
}

/// 执行上下文：一个类型贯穿 handler 层与字段闭包层，视图按层收窄。
///
/// - `variables` 为 operation 级、全层可见；字段级参数仅本字段层可见
///   （`get` 查找时同名遮蔽 variables）；
/// - `selection` 恒为当前层选择集：handler 层 = 根选择集，字段闭包层 =
///   该字段子选择集；
/// - 带参闭包收到的不是传入 g 本体，而是由 `.build(g)` 绑定值逐层派生的
///   子层视图。
#[derive(Clone)]
pub struct GraphqlContext {
    shared: Arc<SharedCtx>,
    layer: Arc<LayerCtx>,
}

impl GraphqlContext {
    pub(crate) fn root(
        op: GraphqlOperation,
        op_name: Option<String>,
        variables: Arc<Map<String, Value>>,
        root_sel: Arc<GraphqlSelection>,
    ) -> Self {
        Self {
            shared: Arc::new(SharedCtx {
                op,
                op_name,
                variables,
            }),
            layer: Arc::new(LayerCtx {
                selection: root_sel,
                args: Arc::new(Map::new()),
            }),
        }
    }

    /// operation 种类。
    pub fn operation(&self) -> GraphqlOperation {
        self.shared.op
    }

    /// 用户点名的 operation 名（多 operation document 时）。
    pub fn operation_name(&self) -> Option<&str> {
        self.shared.op_name.as_deref()
    }

    /// 参数视图：先本层字段级参数，后 variables。
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.layer
            .args
            .get(name)
            .or_else(|| self.shared.variables.get(name))
    }

    /// 选择集视图：折叠（fragment/@skip/@include）后的当前层是否含该字段
    /// （按 schema 字段名，alias 不影响）。
    pub fn contains(&self, field: &str) -> bool {
        self.layer.selection.contains(field)
    }

    /// 当前层字段的子选择集。
    pub fn field(&self, field: &str) -> Option<&GraphqlSelection> {
        self.layer
            .selection
            .entry(field)
            .and_then(|e| e.sub.as_deref())
    }

    /// 当前层选择集整体视图。
    pub fn selection(&self) -> &GraphqlSelection {
        &self.layer.selection
    }

    /// 派生子层视图（字段闭包层）：子选择集 + 字段级参数并入。
    pub fn child(&self, entry: &SelectionEntry) -> GraphqlContext {
        GraphqlContext {
            shared: Arc::clone(&self.shared),
            layer: Arc::new(LayerCtx {
                selection: entry
                    .sub
                    .clone()
                    .unwrap_or_else(|| Arc::new(GraphqlSelection::empty())),
                args: Arc::clone(&entry.args),
            }),
        }
    }
}

// ---------- Field 四态 ----------

/// 同步字段闭包：查询带该字段才执行。
pub type SyncFieldFn<T> = Box<dyn Fn(&GraphqlContext) -> Result<T, GraphqlError> + Send + Sync>;
/// 异步字段闭包：同一选择集多异步字段并发执行（mutation 串行）。
pub type AsyncFieldFn<T> = Box<
    dyn Fn(&GraphqlContext) -> Pin<Box<dyn Future<Output = Result<T, GraphqlError>> + Send>>
        + Send
        + Sync,
>;
/// 订阅源闭包：仅 subscription operation 可执行。
pub type StreamFieldFn<T> = Box<
    dyn Fn(&GraphqlContext) -> Pin<Box<dyn GraphqlStream<Item = Result<T, GraphqlError>> + Send>>
        + Send
        + Sync,
>;

/// 字段四态包装（`#[graphql]` 宏把字段类型改写为本类型）。
pub enum Field<T> {
    /// 直接赋值（已物化）。
    Value(T),
    /// 同步计算：查询带该字段才执行。
    Sync(SyncFieldFn<T>),
    /// 异步计算：不选中不创建 future；同层多异步字段并发。
    Async(AsyncFieldFn<T>),
    /// 订阅源：仅 subscription operation 可执行（逃生门构造，不进宏分派）。
    Stream(StreamFieldFn<T>),
}

impl<T: Send + 'static> Field<T> {
    /// `Value` 快捷构造。
    pub fn value(v: T) -> Self {
        Field::Value(v)
    }

    /// 同步闭包构造（逃生门：宏 munch 匹配不动的形态）。
    pub fn sync(f: impl Fn(&GraphqlContext) -> Result<T, GraphqlError> + Send + Sync + 'static) -> Self {
        Field::Sync(Box::new(f))
    }

    /// 异步闭包构造（逃生门）。
    pub fn async_(
        f: impl Fn(&GraphqlContext) -> Pin<Box<dyn Future<Output = Result<T, GraphqlError>> + Send>>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Field::Async(Box::new(f))
    }

    /// 订阅源构造（逃生门）。
    pub fn stream(
        f: impl Fn(&GraphqlContext)
            -> Pin<Box<dyn GraphqlStream<Item = Result<T, GraphqlError>> + Send>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Field::Stream(Box::new(f))
    }

    /// 已物化值的只读访问（客户端反序列化产物恒为 `Value` 态；服务端侧
    /// Sync/Async/Stream 态返回 None）。
    pub fn value_of(&self) -> Option<&T> {
        match self {
            Field::Value(v) => Some(v),
            _ => None,
        }
    }
}

/// `Debug`：`Value` 透传内值，闭包/流态只显形态（客户端 `expect_err` 与
/// 诊断用）。
impl<T: std::fmt::Debug> std::fmt::Debug for Field<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Field::Value(v) => write!(f, "Field::Value({v:?})"),
            Field::Sync(_) => f.write_str("Field::Sync(..)"),
            Field::Async(_) => f.write_str("Field::Async(..)"),
            Field::Stream(_) => f.write_str("Field::Stream(..)"),
        }
    }
}

/// 反序列化：客户端把 GraphQL 响应直接收进 `#[potato::graphql]` 结构体
/// （字段物化为 `Value` 态，配 `value_of`/宏生成的字段访问器读取）。
impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Field<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        T::deserialize(d).map(Field::Value)
    }
}

// ---------- 最小 Stream 抽象 ----------

/// 内部最小 `poll_next` trait（不引入 futures 家族依赖）。
pub trait GraphqlStream {
    type Item;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>>;
}

/// `mpsc::Receiver` 订阅源适配（用户侧最常用形态）。
pub fn channel_stream<T>(rx: tokio::sync::mpsc::Receiver<T>) -> impl GraphqlStream<Item = T> {
    RxStream(rx)
}

struct RxStream<T>(tokio::sync::mpsc::Receiver<T>);

impl<T> GraphqlStream for RxStream<T> {
    type Item = T;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        // Receiver: Unpin
        let this = self.get_mut();
        this.0.poll_recv(cx)
    }
}

/// 字段执行产物：`(值或执行错误, errors)` 元组。
pub type ExecOut = (Result<Value, GraphqlError>, Vec<GraphqlError>);
/// 字段执行产物 future（mutation exec 与字段槽共用）。
pub type ExecFuture<'a> = Pin<Box<dyn Future<Output = ExecOut> + Send + 'a>>;
/// 订阅流逐项：`Result<(值, errors), 单项错误>`。
pub type StreamOut = Result<(Value, Vec<GraphqlError>), GraphqlError>;
/// 订阅流 mapper 返回的 future。
pub type StreamFuture = Pin<Box<dyn Future<Output = StreamOut> + Send>>;
/// 订阅流：逐项 [`StreamOut`]。
pub type ExecStream = Pin<Box<dyn GraphqlStream<Item = StreamOut> + Send>>;

/// 订阅源逐项经选择集发射映射（宏生成的 mapper 闭包携带本字段子选择集
/// 视图，把 `Result<T>` 逐项渲染为 `Result<(Value, errors)>`）。
pub fn map_stream<T, F>(
    inner: Pin<Box<dyn GraphqlStream<Item = Result<T, GraphqlError>> + Send>>,
    f: F,
) -> ExecStream
where
    T: Send + 'static,
    F: Fn(Result<T, GraphqlError>) -> StreamFuture + Send + 'static,
{
    Box::pin(MappedStream {
        inner,
        f,
        pending: None,
    })
}

struct MappedStream<T, F> {
    inner: Pin<Box<dyn GraphqlStream<Item = Result<T, GraphqlError>> + Send>>,
    f: F,
    pending: Option<StreamFuture>,
}

// 结构体自身从不依赖 F 的钉定语义（f 仅被调用、从不被 Pin 投影），安全断言 Unpin。
impl<T, F> Unpin for MappedStream<T, F> {}

impl<T, F> GraphqlStream for MappedStream<T, F>
where
    T: Send + 'static,
    F: Fn(Result<T, GraphqlError>)
        -> Pin<Box<dyn Future<Output = Result<(Value, Vec<GraphqlError>), GraphqlError>> + Send>>
        + Send
        + 'static,
{
    type Item = Result<(Value, Vec<GraphqlError>), GraphqlError>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(p) = &mut this.pending {
                match p.as_mut().poll(cx) {
                    Poll::Ready(v) => {
                        this.pending = None;
                        return Poll::Ready(Some(v));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(None),
                // Result 整体交闭包（Ok → 逐项 emit，Err → 闭包内决定终止形态）
                Poll::Ready(Some(item)) => {
                    let fut = (this.f)(item);
                    this.pending = Some(fut);
                }
            }
        }
    }
}

// ---------- 叶子/对象发射探测（autoref 特化） ----------

/// 值包装（autoref 探测载体）。
pub struct Wrap<'a, T: ?Sized>(pub &'a T);

/// 叶子/对象统一发射：`(&Wrap(&v)).gql_emit(..)` —— `&Wrap<T: GraphqlObject>`
/// 在首步 autoref 命中对象分支；`Wrap<T: Serialize>` 在 deref+autoref 兜底步
/// 命中叶子分支（对象优先、Serialize 兜底）。
pub trait Emit {
    #[allow(clippy::type_complexity)]
    fn gql_emit<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        ctx: &'a GraphqlContext,
        path: &'a mut Vec<PathSeg>,
        errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>>;
}

impl<T: GraphqlObject + ?Sized> Emit for &Wrap<'_, T> {
    fn gql_emit<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        ctx: &'a GraphqlContext,
        path: &'a mut Vec<PathSeg>,
        errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>> {
        self.0.resolve(sel, ctx, path, errors)
    }
}

impl<T: serde::Serialize + ?Sized> Emit for Wrap<'_, T> {
    fn gql_emit<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        _ctx: &'a GraphqlContext,
        _path: &'a mut Vec<PathSeg>,
        _errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>> {
        // 叶子序列化是同步活，eager 完成后包 ready future（免持引用过 Send 墙）
        if !sel.is_empty() {
            return Box::pin(std::future::ready(Err(GraphqlError::new(
                "leaf field must not have a subselection",
            ))));
        }
        let r = serde_json::to_value(self.0)
            .map_err(|e| GraphqlError::new(format!("serialize field failed: {e}")));
        Box::pin(std::future::ready(r))
    }
}

// ---------- 闭包返回值探测（T 与 Result<T, E> 双形态） ----------

/// 闭包返回值包装。
pub struct OutWrap<T>(pub T);

/// `OutWrap(v).into_field_result()`：`Result<T, E: Into<GraphqlError>>` 在
/// by-value 首步命中（map_err，无需 Clone）；裸 `T` 在 autoref 兜底步命中
/// （要求 `T: Clone`——字段载荷常态皆 Clone，需要免 Clone 的写 `Ok(v)`）。
pub trait FieldOut<T> {
    fn into_field_result(self) -> Result<T, GraphqlError>;
}

impl<T, E: Into<GraphqlError>> FieldOut<T> for OutWrap<Result<T, E>> {
    fn into_field_result(self) -> Result<T, GraphqlError> {
        self.0.map_err(Into::into)
    }
}

impl<T: Clone> FieldOut<T> for &OutWrap<T> {
    fn into_field_result(self) -> Result<T, GraphqlError> {
        Ok(self.0.clone())
    }
}

// ---------- GraphqlObject ----------
// ---------- mutation 方法表（impl 块宏生成，双向隔离见 design） ----------

/// mutation 方法表（`#[potato::graphql]`/`#[potato::graphql(mutation)]` 标注
/// impl 块生成）：方法名即 mutation 根字段名；关联函数无 self——mutation 请求
/// 跳过 handler、根对象不存在，输入全部来自请求参数。
pub trait GraphqlMutations: Send + Sync {
    /// 方法表静态描述（introspection mutationType 与 mutation 根层校验共用）。
    const GQL_MUTATIONS: &'static [GqlMutationDesc];

    /// 按名分派执行：参数提取（字段参数优先、variables 兜底）→ 调原关联
    /// 函数 → OutWrap 收敛 → Emit 发射（可空收口在实现内完成）。
    fn mutation_exec<'a>(
        name: &'a str,
        args: &'a Map<String, Value>,
        ctx: &'a GraphqlContext,
        sel: &'a GraphqlSelection,
    ) -> ExecFuture<'a>
    where
        Self: Sized;
}

/// 类型级探测载体（零大小，值无关——mutation 执行不需要根对象）。
pub struct MutationProbe<T: ?Sized>(PhantomData<fn() -> T>);

impl<T: ?Sized> MutationProbe<T> {
    pub fn new() -> Self {
        MutationProbe(PhantomData)
    }
}

// 注意：探测（`gql_mutation_table` / `gql_mutation_exec` 方法语法）只能
// 发生在具体类型语境——泛型体内方法解析按声明 bound 静态完成、实例化
// 不重解析，泛型 helper 里探测恒退化到无表兜底。探测表达式由宏在端点展开
// 处（类型具体）内联生成，运行时不提供泛型探测入口。

impl<T: ?Sized> Default for MutationProbe<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// mutation 探测 trait（与 [`Emit`] 的 `&Wrap`/`Wrap` 双 impl 同构；首步
/// autoref 命中方法表分支，deref 兜底步命中无方法表报错分支）。
pub trait MutationEmit {
    #[allow(clippy::type_complexity)]
    fn gql_mutation_exec<'a>(
        &'a self,
        entry: &'a SelectionEntry,
        ctx: &'a GraphqlContext,
    ) -> ExecFuture<'a>;
}

impl<T: GraphqlMutations> MutationEmit for &MutationProbe<T> {
    fn gql_mutation_exec<'a>(
        &'a self,
        entry: &'a SelectionEntry,
        ctx: &'a GraphqlContext,
    ) -> ExecFuture<'a> {
        // 方法层 ctx = 请求级上下文 + 本方法字段子选择集视图（§4.3）
        let ctx = ctx.child(entry);
        Box::pin(async move {
            T::mutation_exec(
                entry.name.as_str(),
                entry.args.as_ref(),
                &ctx,
                entry.sub_sel(),
            )
            .await
        })
    }
}

impl<T: ?Sized> MutationEmit for MutationProbe<T> {
    fn gql_mutation_exec<'a>(
        &'a self,
        entry: &'a SelectionEntry,
        _ctx: &'a GraphqlContext,
    ) -> Pin<Box<dyn Future<Output = (Result<Value, GraphqlError>, Vec<GraphqlError>)> + Send + 'a>> {
        Box::pin(std::future::ready((
            Err(GraphqlError::new(format!(
                "no mutation fields are exposed (field `{}`)",
                entry.name
            ))),
            Vec::new(),
        )))
    }
}

/// 方法表探测 trait（introspection mutationType 与校验共用）。
pub trait MutationTableProbe {
    fn gql_mutation_table(&self) -> Option<&'static [GqlMutationDesc]>;
}

impl<T: GraphqlMutations + ?Sized> MutationTableProbe for &MutationProbe<T> {
    fn gql_mutation_table(&self) -> Option<&'static [GqlMutationDesc]> {
        Some(T::GQL_MUTATIONS)
    }
}

impl<T: ?Sized> MutationTableProbe for MutationProbe<T> {
    fn gql_mutation_table(&self) -> Option<&'static [GqlMutationDesc]> {
        None
    }
}

pub trait GraphqlObject: Send + Sync {
    /// schema 类型描述（宏生成的关联常量）。
    const GQL_DESC: &'static GqlTypeDesc;

    /// 根类型引用（容器类型运行时组装包装层）。
    fn gql_root_ref() -> RtTypeRef
    where
        Self: Sized,
    {
        RtTypeRef::NonNull(Box::new(RtTypeRef::Named(Self::GQL_DESC)))
    }

    /// 按选择集逐字段解析。
    fn resolve<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        ctx: &'a GraphqlContext,
        path: &'a mut Vec<PathSeg>,
        errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>>;

    /// 订阅源提取：字段名命中 `Field::Stream` 变体时返回逐项渲染后的流。
    fn subscription_stream(
        &self,
        _name: &str,
        _entry: &SelectionEntry,
        _ctx: &GraphqlContext,
    ) -> Option<ExecStream> {
        None
    }
}

impl<T: GraphqlObject> GraphqlObject for Vec<T> {
    const GQL_DESC: &'static GqlTypeDesc = &GqlTypeDesc {
        name: "__List",
        kind: GqlKind::Object,
        description: "list container (never surfaced; introspection walks elements)",
        fields: &[],
        members: &[],
    };

    fn gql_root_ref() -> RtTypeRef {
        RtTypeRef::NonNull(Box::new(RtTypeRef::List(Box::new(RtTypeRef::NonNull(
            Box::new(RtTypeRef::Named(T::GQL_DESC)),
        )))))
    }

    fn resolve<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        ctx: &'a GraphqlContext,
        path: &'a mut Vec<PathSeg>,
        errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>> {
        Box::pin(async move {
            let mut arr = Vec::with_capacity(self.len());
            for (i, item) in self.iter().enumerate() {
                path.push(PathSeg::Index(i));
                let r = item.resolve(sel, ctx, path, errors).await;
                path.pop();
                arr.push(r?);
            }
            Ok(Value::Array(arr))
        })
    }
}

impl<T: GraphqlMutations> GraphqlMutations for Vec<T> {
    const GQL_MUTATIONS: &'static [GqlMutationDesc] = T::GQL_MUTATIONS;

    fn mutation_exec<'a>(
        name: &'a str,
        args: &'a Map<String, Value>,
        ctx: &'a GraphqlContext,
        sel: &'a GraphqlSelection,
    ) -> Pin<Box<dyn Future<Output = (Result<Value, GraphqlError>, Vec<GraphqlError>)> + Send + 'a>>
    where
        Self: Sized,
    {
        T::mutation_exec(name, args, ctx, sel)
    }
}

impl<T: GraphqlObject> GraphqlObject for Option<T> {
    const GQL_DESC: &'static GqlTypeDesc = &GqlTypeDesc {
        name: "__Option",
        kind: GqlKind::Object,
        description: "option container (never surfaced)",
        fields: &[],
        members: &[],
    };

    fn gql_root_ref() -> RtTypeRef {
        RtTypeRef::Nullable(Box::new(RtTypeRef::NonNull(Box::new(RtTypeRef::Named(
            T::GQL_DESC,
        )))))
    }

    fn resolve<'a>(
        &'a self,
        sel: &'a GraphqlSelection,
        ctx: &'a GraphqlContext,
        path: &'a mut Vec<PathSeg>,
        errors: &'a mut Vec<GraphqlError>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, GraphqlError>> + Send + 'a>> {
        Box::pin(async move {
            match self {
                Some(v) => v.resolve(sel, ctx, path, errors).await,
                None => Ok(Value::Null),
            }
        })
    }
}

// ---------- Graphql<T> 签名翻译载体 ----------

/// handler 返回值载体：`-> Graphql<T>` = 把 respond 从 handler 体内挪到
/// 签名上的糖；`.build(g)` 交接形态绑定本层上下文。
pub struct Graphql<T> {
    /// 业务值。
    pub value: T,
    ctx: Option<GraphqlContext>,
}

impl<T> Graphql<T> {
    /// 无上下文绑定构造（`From` 实现的基础）。
    pub fn bare(value: T) -> Self {
        Graphql { value, ctx: None }
    }

    /// `.build(g)` 交接构造：把本层上下文绑定进载体（cheap-clone 共享）。
    pub fn with_ctx(value: T, ctx: GraphqlContext) -> Self {
        Graphql {
            value,
            ctx: Some(ctx),
        }
    }

    /// 绑定的上下文（有 `.build(g)` 交接时优先）。
    pub fn ctx_opt(&self) -> Option<&GraphqlContext> {
        self.ctx.as_ref()
    }
}

impl<T> From<T> for Graphql<T> {
    fn from(value: T) -> Self {
        Graphql::bare(value)
    }
}

impl<T: Clone> Clone for Graphql<T> {
    fn clone(&self) -> Self {
        Graphql {
            value: self.value.clone(),
            ctx: self.ctx.clone(),
        }
    }
}

// ---------- 请求接入与响应信封 ----------

/// HTTP 请求解析产物形态。
pub enum Prepared {
    /// 正常 GraphQL 请求。
    Gql(GqlRequest),
    /// GET + `Accept: text/html` 协商命中 GraphiQL 页。
    Graphiql,
}

/// 从 HttpRequest 解析 query/variables/operationName 并折叠根选择集
/// （POST body JSON / GET url query 双官方通道）。请求级错误（无 query/
/// 非法 JSON/语法错误）以 errors 数组返回。
pub fn prepare_http(req: &HttpRequest) -> Result<Prepared, Vec<GraphqlError>> {
    let (query, variables_val, opname) = match req.method {
        HttpMethod::POST => {
            let payload: Value = serde_json::from_slice(&req.body)
                .map_err(|e| vec![GraphqlError::new(format!("invalid JSON body: {e}"))])?;
            let obj = match payload.as_object() {
                Some(o) => o,
                None => {
                    return Err(vec![GraphqlError::new(
                        "request body must be a JSON object",
                    )])
                }
            };
            let query = obj.get("query").and_then(Value::as_str).map(str::to_owned);
            let variables = obj.get("variables").cloned().unwrap_or(Value::Null);
            let opname = obj
                .get("operationName")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (query, variables, opname)
        }
        HttpMethod::GET => {
            let query = req.url_query.get("query").map(|v| v.as_str().to_owned());
            let variables = match req.url_query.get("variables") {
                Some(v) => serde_json::from_str::<Value>(v.as_str())
                    .map_err(|e| vec![GraphqlError::new(format!("invalid variables JSON: {e}"))])?,
                None => Value::Null,
            };
            let opname = req
                .url_query
                .get("operationName")
                .map(|v| v.as_str().to_owned());
            (query, variables, opname)
        }
        _ => (None, Value::Null, None),
    };
    let Some(query) = query else {
        // GET + Accept: text/html → GraphiQL 页
        if req.method == HttpMethod::GET
            && req
                .get_header("Accept")
                .is_some_and(|a| a.contains("text/html"))
        {
            return Ok(Prepared::Graphiql);
        }
        return Err(vec![GraphqlError::new("missing query parameter")]);
    };
    let variables = match variables_val {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => return Err(vec![GraphqlError::new("variables must be a JSON object")]),
    };
    executor::prepare(&query, variables, opname.as_deref()).map(Prepared::Gql)
}

/// GraphiQL 单文件页（text/html，静态资源走 CDN）。
pub fn graphiql_response() -> HttpResponse {
    HttpResponse::html(include_str!("graphiql.html"))
}

/// 请求级错误信封：仅 `{"errors": [...]}`，无 data 键，200。
pub fn errors_response(errors: Vec<GraphqlError>) -> HttpResponse {
    let arr: Vec<Value> = errors.iter().map(GraphqlError::to_json).collect();
    let mut obj = Map::new();
    obj.insert("errors".into(), Value::Array(arr));
    HttpResponse::json(Value::Object(obj).to_string())
}

fn data_response(data: Value, errors: &[GraphqlError]) -> HttpResponse {
    let mut obj = Map::new();
    obj.insert("data".into(), data);
    if !errors.is_empty() {
        obj.insert(
            "errors".into(),
            Value::Array(errors.iter().map(GraphqlError::to_json).collect()),
        );
    }
    HttpResponse::json(Value::Object(obj).to_string())
}

/// handler `Err(e)`（根构造失败，执行已开始）：`{"data": null, "errors": [...]}`
/// 信封。anyhow 链路保留 `{:#}` 形态。
pub fn respond_err(e: impl std::fmt::Display) -> HttpResponse {
    let mut obj = Map::new();
    obj.insert("data".into(), Value::Null);
    obj.insert(
        "errors".into(),
        Value::Array(vec![GraphqlError::new(format!("{e:#}")).to_json()]),
    );
    HttpResponse::json(Value::Object(obj).to_string())
}

/// 校验 + 执行 + 信封组装（HTTP 通道出口）：校验失败回请求级错误；执行
/// 错误按 NonNull null 传播语义随 data 返回。mutation operation 在调用方
/// （宏生成代码）已分流到 [`mutate`]——本函数是 query 路径出口；防御性
/// 兼容：直调本函数携带 mutation 请求时同样走方法表路径。
pub async fn respond<T: GraphqlObject>(parsed: GqlRequest, root: Graphql<T>) -> HttpResponse {
    match parsed.op_kind {
        // mutation 应在端点分流处（类型具体语境探测）处理；直落此处说明
        // 分流缺失，按无方法表兜底（安全降级，不触发 handler）
        GraphqlOperation::Mutation => {
            return match mutate_gql::<T>(&parsed, None, &fallback_exec()).await {
                Ok((data, errs)) => data_response(data, &errs),
                Err(es) => errors_response(es),
            };
        }
        // HTTP 通道不接受订阅 operation（走 WS）
        GraphqlOperation::Subscription => {
            return errors_response(vec![GraphqlError::new(
                "subscriptions are served over the WebSocket channel",
            )])
        }
        GraphqlOperation::Query => {}
    }
    let errors = schema::validate(
        &T::gql_root_ref(),
        &parsed.root_sel,
        parsed.op_kind,
        None,
        parsed.variables(),
    );
    if !errors.is_empty() {
        return errors_response(errors);
    }
    let (data, errs) = execute_gql(&parsed, &root).await;
    data_response(data, &errs)
}

/// 执行核心（respond 与 WS 单结果通道共用）：NonNull 传播语义由 resolve
/// 返回 Err 自然实现，触发点错误随 data null 返回。
pub(crate) async fn execute_gql<T: GraphqlObject>(
    parsed: &GqlRequest,
    root: &Graphql<T>,
) -> (Value, Vec<GraphqlError>) {
    let ctx = root.ctx_opt().cloned().unwrap_or_else(|| parsed.context());
    let mut path: Vec<PathSeg> = Vec::new();
    let mut errs: Vec<GraphqlError> = Vec::new();
    match root
        .value
        .resolve(&parsed.root_sel, &ctx, &mut path, &mut errs)
        .await
    {
        Ok(data) => (data, errs),
        Err(e) => {
            errs.push(e);
            (Value::Null, errs)
        }
    }
}

/// mutation 执行句柄：宏生成的端点展开处（具体类型语境）经方法语法探测
/// 生成——有方法表 → 查表分派；无 → per-field "no mutation fields"。
pub type MutExecFn = Box<dyn for<'a> Fn(&'a SelectionEntry, &'a GraphqlContext) -> ExecFuture<'a> + Send + Sync>;

/// 兜底执行句柄（无方法表语义：任何字段报 no mutation fields；直调
/// respond/execute 携带 mutation 请求时的防御路径用）。
pub(crate) fn fallback_exec() -> MutExecFn {
    Box::new(|entry, _ctx| {
        Box::pin(std::future::ready((
            Err(GraphqlError::new(format!(
                "no mutation fields are exposed (field `{}`)",
                entry.name
            ))),
            Vec::new(),
        )))
    })
}

/// mutation 执行核心：**跳过 handler**（根对象不存在），按方法表逐字段
/// **串行完整**执行（方法调用 + 子选择集发射完成再下一个）。校验（未知
/// 字段/参数）在入口完成，执行级错误随 data 返回。方法表与执行句柄由
/// 端点展开处探测提取后传入（见 [`MutExecFn]）。
pub(crate) async fn mutate_gql<T: GraphqlObject>(
    parsed: &GqlRequest,
    table: Option<&'static [GqlMutationDesc]>,
    exec: &MutExecFn,
) -> Result<(Value, Vec<GraphqlError>), Vec<GraphqlError>> {
    let errors = schema::validate(
        &T::gql_root_ref(),
        &parsed.root_sel,
        parsed.op_kind,
        table,
        parsed.variables(),
    );
    if !errors.is_empty() {
        // 校验失败是请求级错误（仅 errors 无 data 键）
        return Err(errors);
    }
    let ctx = parsed.context();
    let mut map = Map::new();
    let mut errs_all: Vec<GraphqlError> = Vec::new();
    let mut trigger: Option<GraphqlError> = None;
    for entry in parsed.root_sel.iter() {
        // 串行：上一字段完整执行（含子选择集发射）后再下一个
        let key = entry.output_key().to_owned();
        let (r, mut errs) = if entry.name == "__typename" {
            (Ok(Value::from("Mutation")), Vec::new())
        } else {
            exec(entry, &ctx).await
        };
        errs_all.append(&mut errs);
        match r {
            Ok(v) => {
                map.insert(key, v);
            }
            Err(e) => {
                // NonNull null 传播：首个上抛错误触发整个 data 为 null，
                // 后续错误仅入 errors（方法表 finish 已做可空收口）
                if trigger.is_none() {
                    trigger = Some(e);
                } else {
                    errs_all.push(e);
                }
            }
        }
    }
    match trigger {
        None => Ok((Value::Object(map), errs_all)),
        Some(e) => {
            errs_all.push(e);
            Ok((Value::Null, errs_all))
        }
    }
}

/// mutation 端点（宏生成代码在 handler 调用前按 op 分流到此——指定后即
/// 触发方法，handler 副作用零触发）。
pub async fn mutate<T: GraphqlObject>(
    parsed: GqlRequest,
    table: Option<&'static [GqlMutationDesc]>,
    exec: MutExecFn,
) -> HttpResponse {
    match mutate_gql::<T>(&parsed, table, &exec).await {
        Ok((data, errs)) => data_response(data, &errs),
        Err(es) => errors_response(es),
    }
}

/// 解析请求文本为请求对象（端点分流处与测试共用；HTTP 通道请走
/// [`prepare_http]）。
pub fn parse_request(
    query: &str,
    variables: Map<String, Value>,
    operation_name: Option<&str>,
) -> Result<GqlRequest, Vec<GraphqlError>> {
    executor::prepare(query, variables, operation_name)
}

/// 纯运行时执行入口（HTTP 通道与测试共用）：请求级错误（解析/校验失败）
/// 返回 `Err`，执行级错误随 `(data, errors)` 返回。
pub async fn execute<T: GraphqlObject>(
    query: &str,
    variables: Map<String, Value>,
    operation_name: Option<&str>,
    root: Graphql<T>,
) -> Result<(Value, Vec<GraphqlError>), Vec<GraphqlError>> {
    let parsed = executor::prepare(query, variables, operation_name)?;
    if parsed.op_kind == GraphqlOperation::Mutation {
        // 防御路径：探测属端点展开处职责，此处按无方法表兜底
        return mutate_gql::<T>(&parsed, None, &fallback_exec()).await;
    }
    if parsed.op_kind == GraphqlOperation::Subscription {
        return Err(vec![GraphqlError::new(
            "subscriptions are served over the WebSocket channel",
        )]);
    }
    let errors = schema::validate(
        &T::gql_root_ref(),
        &parsed.root_sel,
        parsed.op_kind,
        None,
        parsed.variables(),
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(execute_gql(&parsed, &root).await)
}

// ---------- WS 订阅 handler 形态与入口 ----------

/// WS 订阅 handler：每个 subscribe 消息以解析产物调用一次，返回带 Stream
/// 字段的根值（参数提取失败回请求级错误）。Arc 包装供多订阅共享。
pub type WsHandler<T> = Arc<
    dyn Fn(GqlRequest) -> Pin<Box<dyn Future<Output = Result<Graphql<T>, Vec<GraphqlError>>> + Send>>
        + Send
        + Sync,
>;

/// WebSocket 升级接管：升级握手后进入 graphql-transport-ws 协议循环
/// （connection_init→connection_ack、subscribe→next/error/complete）。
/// 返回值不会被写出（升级后连接讲 WS 协议）；升级失败回错误信封。
pub async fn ws_entry<T: GraphqlObject>(req: &mut HttpRequest, handler: WsHandler<T>) -> HttpResponse {
    match ws::serve(req, handler).await {
        Ok(()) => HttpResponse::empty(),
        Err(e) => errors_response(vec![GraphqlError::new(format!(
            "websocket upgrade failed: {e}"
        ))]),
    }
}

// ---------- WS handler 参数提取（宏生成的闭包共用） ----------

/// variables 值 → handler 具名参数（宏生成的 WS 闭包按 ARG_TYPES 集合使用）。
pub trait VarValue: Sized {
    fn from_var(v: &Value) -> Result<Self, GraphqlError>;
}

macro_rules! var_value_num {
    ($($t:ty => $as:ident),*) => {
        $(impl VarValue for $t {
            fn from_var(v: &Value) -> Result<Self, GraphqlError> {
                v.$as()
                    .and_then(|n| <$t>::try_from(n).ok())
                    .ok_or_else(|| {
                        GraphqlError::new(concat!(
                            "variable type mismatch: expected ",
                            stringify!($t)
                        ))
                    })
            }
        })*
    };
}

var_value_num! {
    i8 => as_i64, i16 => as_i64, i32 => as_i64, i64 => as_i64,
    u8 => as_u64, u16 => as_u64, u32 => as_u64, u64 => as_u64,
    usize => as_u64, isize => as_i64
}

impl VarValue for f32 {
    fn from_var(v: &Value) -> Result<Self, GraphqlError> {
        v.as_f64()
            .map(|f| f as f32)
            .ok_or_else(|| GraphqlError::new("variable type mismatch: expected f32"))
    }
}

impl VarValue for f64 {
    fn from_var(v: &Value) -> Result<Self, GraphqlError> {
        v.as_f64()
            .ok_or_else(|| GraphqlError::new("variable type mismatch: expected f64"))
    }
}

impl VarValue for bool {
    fn from_var(v: &Value) -> Result<Self, GraphqlError> {
        v.as_bool()
            .ok_or_else(|| GraphqlError::new("variable type mismatch: expected bool"))
    }
}

impl VarValue for String {
    fn from_var(v: &Value) -> Result<Self, GraphqlError> {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| GraphqlError::new("variable type mismatch: expected String"))
    }
}

impl VarValue for chrono::NaiveDateTime {
    fn from_var(v: &Value) -> Result<Self, GraphqlError> {
        let s = v
            .as_str()
            .ok_or_else(|| GraphqlError::new("variable type mismatch: expected NaiveDateTime"))?;
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
            .or_else(|_| Ok::<_, chrono::ParseError>(chrono::DateTime::parse_from_rfc3339(s)?.naive_utc()))
            .map_err(|_| GraphqlError::new("variable type mismatch: invalid NaiveDateTime"))
    }
}

/// 按 variables 名提取参数（缺失/类型不符 → 请求级错误）。
pub fn var_get<T: VarValue>(vars: &Map<String, Value>, name: &str) -> Result<T, GraphqlError> {
    let v = vars
        .get(name)
        .ok_or_else(|| GraphqlError::new(format!("missing variable `{name}`")))?;
    T::from_var(v).map_err(|_| GraphqlError::new(format!("invalid variable `{name}`")))
}


