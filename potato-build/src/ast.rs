//! proto3 AST 与 well-known 内建定义。

/// 解析产物：单个 proto 文件。
#[derive(Debug, Clone)]
pub struct File {
    pub package: Vec<String>,
    pub imports: Vec<String>,
    pub messages: Vec<Message>,
    pub enums: Vec<EnumDef>,
    pub services: Vec<Service>,
}

/// message 定义。`fields` 含 oneof 内字段（按声明顺序展开，`oneof_index` 标记归属）。
#[derive(Debug, Clone)]
pub struct Message {
    pub name: String,
    pub fields: Vec<Field>,
    pub oneofs: Vec<OneofDef>,
    pub nested_messages: Vec<Message>,
    pub nested_enums: Vec<EnumDef>,
    pub reserved: Reserved,
}

#[derive(Debug, Clone, Default)]
pub struct Reserved {
    /// 闭区间段。
    pub numbers: Vec<(u32, u32)>,
    pub names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub number: u32,
    pub kind: FieldType,
    pub repeated: bool,
    /// proto3 `optional` 关键字（显式 presence；本生成器 presence 统一 Option，
    /// 该标志仅用于 JSON/打散参数语义区分）。
    pub explicit_presence: bool,
    pub oneof_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum FieldType {
    Scalar(Prim),
    /// 原文引用（相对或绝对，含点分段）。
    Named(String),
    Map { key: Prim, value: Box<FieldType> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prim {
    Double,
    Float,
    Int32,
    Int64,
    UInt32,
    UInt64,
    SInt32,
    SInt64,
    Fixed32,
    Fixed64,
    SFixed32,
    SFixed64,
    Bool,
    Str,
    Bytes,
}

#[derive(Debug, Clone)]
pub struct OneofDef {
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct EnumDef {
    pub name: String,
    pub values: Vec<(String, i32)>,
}

#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub rpcs: Vec<Rpc>,
}

#[derive(Debug, Clone)]
pub struct Rpc {
    pub name: String,
    pub input: String,
    pub output: String,
    pub client_stream: bool,
    pub server_stream: bool,
    /// `google.api.http` 绑定（主选择器在前，`additional_bindings` 依序
    /// 追加）；空 = 未注解，不生成 REST 转码路由。
    pub http: Vec<HttpRule>,
}

/// `google.api.http` 注解的单条 HTTP 绑定。
#[derive(Debug, Clone)]
pub struct HttpRule {
    pub method: HttpBindingMethod,
    /// URI 模板（`/v1/users/{user_id}` 形态，可含 `{var=*}`/`{var=**}`/
    /// `{a.b}` 嵌套绑定与 `:verb` 后缀）。
    pub template: String,
    /// 请求体映射：None = 无 body（字段走 query）；`Some("*")` = 整消息；
    /// `Some(name)` = 指定字段（点分段嵌套）。
    pub body: Option<String>,
}

/// google.api.http 支持的 HTTP 动词（custom 动词不支持，解析期拒绝）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpBindingMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpBindingMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            HttpBindingMethod::Get => "GET",
            HttpBindingMethod::Post => "POST",
            HttpBindingMethod::Put => "PUT",
            HttpBindingMethod::Patch => "PATCH",
            HttpBindingMethod::Delete => "DELETE",
        }
    }
}

/// well-known 类型映射（运行时原生类型，不生成代码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WkKind {
    Timestamp,
    Duration,
    Empty,
    FieldMask,
    Any,
    Struct,
    Value,
    ListValue,
    Wrapper(Prim),
}

/// well-known 全名 -> 映射。解析引用时直接命中。
pub fn wk_by_full_name(full: &str) -> Option<WkKind> {
    match full {
        "google.protobuf.Timestamp" => Some(WkKind::Timestamp),
        "google.protobuf.Duration" => Some(WkKind::Duration),
        "google.protobuf.Empty" => Some(WkKind::Empty),
        "google.protobuf.FieldMask" => Some(WkKind::FieldMask),
        "google.protobuf.Any" => Some(WkKind::Any),
        "google.protobuf.Struct" => Some(WkKind::Struct),
        "google.protobuf.Value" => Some(WkKind::Value),
        "google.protobuf.ListValue" => Some(WkKind::ListValue),
        "google.protobuf.DoubleValue" => Some(WkKind::Wrapper(Prim::Double)),
        "google.protobuf.FloatValue" => Some(WkKind::Wrapper(Prim::Float)),
        "google.protobuf.Int64Value" => Some(WkKind::Wrapper(Prim::Int64)),
        "google.protobuf.UInt64Value" => Some(WkKind::Wrapper(Prim::UInt64)),
        "google.protobuf.Int32Value" => Some(WkKind::Wrapper(Prim::Int32)),
        "google.protobuf.UInt32Value" => Some(WkKind::Wrapper(Prim::UInt32)),
        "google.protobuf.BoolValue" => Some(WkKind::Wrapper(Prim::Bool)),
        "google.protobuf.StringValue" => Some(WkKind::Wrapper(Prim::Str)),
        "google.protobuf.BytesValue" => Some(WkKind::Wrapper(Prim::Bytes)),
        _ => None,
    }
}

/// 七件套 well-known 文件名（import 直接命中内建，不要求用户提供）。
pub fn is_well_known_file(name: &str) -> bool {
    matches!(
        name,
        "google/protobuf/timestamp.proto"
            | "google/protobuf/duration.proto"
            | "google/protobuf/empty.proto"
            | "google/protobuf/wrappers.proto"
            | "google/protobuf/struct.proto"
            | "google/protobuf/field_mask.proto"
            | "google/protobuf/any.proto"
    )
}
