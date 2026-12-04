//! schema 类型描述（`#[graphql]` 宏生成的第四件套数据）+ introspection
//! （`__schema`/`__type`/`__typename`）+ 执行前校验。对象字段引用指向字段
//! 类型自己的描述，introspection 沿引用闭包遍历，无全局注册表。

use serde_json::{Map, Value};

use super::executor::SelectionEntry;
use super::lexer::SourcePos;
use super::{GraphqlError, GraphqlOperation, GraphqlSelection};

/// schema 类型种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GqlKind {
    Object,
    Scalar,
    Union,
}

/// 类型描述（宏按 `#[graphql]` 结构体/枚举生成关联常量）。
#[derive(Debug)]
pub struct GqlTypeDesc {
    pub name: &'static str,
    pub kind: GqlKind,
    pub description: &'static str,
    pub fields: &'static [GqlFieldDesc],
    /// union 成员：(变体类型名, 描述)。
    pub members: &'static [(&'static str, &'static GqlTypeDesc)],
}

/// 字段描述。
#[derive(Debug)]
pub struct GqlFieldDesc {
    pub name: &'static str,
    pub ty: &'static GqlTypeRef,
    /// 仅 subscription operation 可执行（`#[graphql(subscription)]`，描述
    /// 归组元数据；运行期以 `Field::Stream` 变体为准）。
    pub subscription_only: bool,
    pub description: &'static str,
}

/// mutation 方法参数描述。
#[derive(Debug)]
pub struct GqlArgDesc {
    pub name: &'static str,
    pub ty: &'static GqlTypeRef,
    /// 非 `Option` 参数必填；必填缺失是请求级错误（标准口径）。
    pub required: bool,
    pub description: &'static str,
}

/// mutation 方法表条目（`#[potato::graphql]`/`#[potato::graphql(mutation)]`
/// 标注 impl 块生成；方法名即 mutation 根字段名，双向隔离见 design）。
#[derive(Debug)]
pub struct GqlMutationDesc {
    pub name: &'static str,
    pub args: &'static [GqlArgDesc],
    pub ty: &'static GqlTypeRef,
    pub description: &'static str,
}

/// 字段类型引用树（静态，宏生成；可空性/列表包装 + 具名类型/标量）。
#[derive(Debug)]
pub enum GqlTypeRef {
    NonNull(&'static GqlTypeRef),
    Nullable(&'static GqlTypeRef),
    List(&'static GqlTypeRef),
    Named(&'static GqlTypeDesc),
}

/// 运行时类型引用树（容器根类型组装用；校验沿本树行走）。
#[derive(Debug)]
pub enum RtTypeRef {
    NonNull(Box<RtTypeRef>),
    Nullable(Box<RtTypeRef>),
    List(Box<RtTypeRef>),
    Named(&'static GqlTypeDesc),
}

impl RtTypeRef {
    /// 静态树 → 运行时树（字段级校验递归用）。
    pub fn from_static(ty: &'static GqlTypeRef) -> RtTypeRef {
        match ty {
            GqlTypeRef::NonNull(inner) => RtTypeRef::NonNull(Box::new(RtTypeRef::from_static(inner))),
            GqlTypeRef::Nullable(inner) => {
                RtTypeRef::Nullable(Box::new(RtTypeRef::from_static(inner)))
            }
            GqlTypeRef::List(inner) => RtTypeRef::List(Box::new(RtTypeRef::from_static(inner))),
            GqlTypeRef::Named(desc) => RtTypeRef::Named(desc),
        }
    }

    /// 剥包装取具名描述（可空性/List 递归剥壳）。
    pub fn named_of(&self) -> Option<&'static GqlTypeDesc> {
        match self {
            RtTypeRef::Named(d) => Some(d),
            RtTypeRef::NonNull(inner) | RtTypeRef::Nullable(inner) | RtTypeRef::List(inner) => {
                inner.named_of()
            }
        }
    }
}

// ---------- 内置标量 ----------

/// 内置标量描述（宏侧叶子类型映射目标）。
pub const GQL_SCALAR_STRING: &GqlTypeDesc = &GqlTypeDesc {
    name: "String",
    kind: GqlKind::Scalar,
    description: "Built-in String scalar",
    fields: &[],
    members: &[],
};
/// 内置 Int 标量。
pub const GQL_SCALAR_INT: &GqlTypeDesc = &GqlTypeDesc {
    name: "Int",
    kind: GqlKind::Scalar,
    description: "Built-in Int scalar",
    fields: &[],
    members: &[],
};
/// 内置 Float 标量。
pub const GQL_SCALAR_FLOAT: &GqlTypeDesc = &GqlTypeDesc {
    name: "Float",
    kind: GqlKind::Scalar,
    description: "Built-in Float scalar",
    fields: &[],
    members: &[],
};
/// 内置 Boolean 标量。
pub const GQL_SCALAR_BOOLEAN: &GqlTypeDesc = &GqlTypeDesc {
    name: "Boolean",
    kind: GqlKind::Scalar,
    description: "Built-in Boolean scalar",
    fields: &[],
    members: &[],
};
/// 内置 ID 标量。
pub const GQL_SCALAR_ID: &GqlTypeDesc = &GqlTypeDesc {
    name: "ID",
    kind: GqlKind::Scalar,
    description: "Built-in ID scalar",
    fields: &[],
    members: &[],
};

/// Rust 叶子类型 token → 内置标量描述名（宏侧映射用）。
pub fn builtin_scalar_name(ty: &str) -> Option<&'static str> {
    match ty {
        "String" | "str" => Some("String"),
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
            Some("Int")
        }
        "f32" | "f64" => Some("Float"),
        "bool" => Some("Boolean"),
        _ => None,
    }
}

/// 标量名 → 内置标量描述（运行时 introspection 用）。
pub fn scalar_desc(name: &str) -> &'static GqlTypeDesc {
    match name {
        "String" => GQL_SCALAR_STRING,
        "Float" => GQL_SCALAR_FLOAT,
        "Boolean" => GQL_SCALAR_BOOLEAN,
        "ID" => GQL_SCALAR_ID,
        _ => GQL_SCALAR_INT,
    }
}

// ---------- 校验（执行前，请求级错误） ----------

/// 校验折叠后的根选择集：未知字段、mutation 归组、叶子带子选择集、
/// 对象/union 缺子选择集、union/对象类型条件不可满足、introspection 形态。
pub fn validate(
    root: &RtTypeRef,
    sel: &GraphqlSelection,
    op: GraphqlOperation,
    mutations: Option<&'static [GqlMutationDesc]>,
    variables: &Map<String, Value>,
) -> Vec<GraphqlError> {
    let mut errors = Vec::new();
    // mutation 根层只查方法表（标准：mutation root 字段集独立于 query root；
    // 双向隔离由此自然成立，无需专用检查分支）
    if op == GraphqlOperation::Mutation {
        validate_mutations(mutations, sel, variables, &mut errors);
        return errors;
    }
    // 标准：subscription 根层必须恰好一个字段
    if op == GraphqlOperation::Subscription && sel.len() != 1 {
        errors.push(GraphqlError::new(format!(
            "subscription must select exactly one root field (got {})",
            sel.len()
        )));
    }
    let _ = &root;
    validate_sel(root, sel, &mut errors);
    errors
}

/// mutation 根层校验：未知字段（不在方法表）、未知参数名、必填参数缺失
/// （请求级错误；类型不匹配留执行期走 per-field 错误）。
fn validate_mutations(
    mutations: Option<&'static [GqlMutationDesc]>,
    sel: &GraphqlSelection,
    variables: &Map<String, Value>,
    errors: &mut Vec<GraphqlError>,
) {
    let table = match mutations {
        Some(t) if !t.is_empty() => t,
        // 无 mutation 块或方法表空：根层任意字段都 unknown
        _ => {
            for entry in sel.iter() {
                if !matches!(entry.name.as_str(), "__typename" | "__schema" | "__type") {
                    errors.push(err_at("no mutation fields are exposed", entry.pos));
                }
            }
            return;
        }
    };
    for entry in sel.iter() {
        match entry.name.as_str() {
            "__typename" | "__schema" | "__type" => continue,
            _ => {}
        }
        match table.iter().find(|m| m.name == entry.name) {
            None => errors.push(err_at(
                format!("unknown mutation field `{}`", entry.name),
                entry.pos,
            )),
            Some(m) => {
                for (k, _) in entry.args.iter() {
                    if !m.args.iter().any(|a| a.name == k) {
                        errors.push(err_at(
                            format!("unknown argument `{k}` on mutation field `{}`", m.name),
                            entry.pos,
                        ));
                    }
                }
                // 校验层 args 已是变量代入后的值：参数名在场即视为已提供
                //（变量缺失在折叠代入期报 undefined variable）
                for a in m.args.iter() {
                    // 字段级参数优先、variables 兜底（§5.8）：任一处提供即视为已提供
                    if a.required
                        && entry.args.iter().all(|(k, _)| k != a.name)
                        && !variables.contains_key(a.name)
                    {
                        errors.push(err_at(
                            format!(
                                "missing required argument `{}` on mutation field `{}`",
                                a.name, m.name
                            ),
                            entry.pos,
                        ));
                    }
                }
            }
        }
    }
}

fn err_at(message: impl Into<String>, pos: SourcePos) -> GraphqlError {
    GraphqlError::new(message).with_location(pos.line, pos.column)
}

fn validate_sel(ty: &RtTypeRef, sel: &GraphqlSelection, errors: &mut Vec<GraphqlError>) {
    for entry in sel.iter() {
        match entry.name.as_str() {
            "__typename" => {
                if entry.sub.is_some() {
                    errors.push(err_at("__typename must not have a subselection", entry.pos));
                }
                continue;
            }
            "__schema" | "__type" => {
                let sub = entry.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
                // meta_validate 的 name 参数约定为元类型名（__Schema/__Type），
                // 根字段名与元类型名大小写不同，需在此换名
                let meta_ty = if entry.name == "__schema" {
                    "__Schema"
                } else {
                    "__Type"
                };
                meta_validate(meta_ty, sub, entry.pos, errors);
                continue;
            }
            _ => {}
        }
        match ty.named_of() {
            None => errors.push(err_at("cannot select field on non-named type", entry.pos)),
            Some(desc) => match desc.kind {
                GqlKind::Scalar => {
                    if entry.sub.is_some() {
                        errors.push(err_at(
                            format!("leaf field `{}` must not have a subselection", entry.name),
                            entry.pos,
                        ));
                    }
                }
                GqlKind::Object => match desc.fields.iter().find(|f| f.name == entry.name) {
                    None => errors.push(err_at(
                        format!("unknown field `{}` on type `{}`", entry.name, desc.name),
                        entry.pos,
                    )),
                    Some(field) => {
                        // 对象层的 inline fragment 类型条件仅允许同型
                        if let Some(cond) = &entry.cond {
                            if cond != desc.name {
                                errors.push(err_at(
                                    format!(
                                        "fragment type condition `{cond}` cannot be satisfied on `{}`",
                                        desc.name
                                    ),
                                    entry.pos,
                                ));
                                continue;
                            }
                        }
                        if scalar_target(field.ty) {
                            if entry.sub.is_some() {
                                errors.push(err_at(
                                    format!(
                                        "leaf field `{}` must not have a subselection",
                                        entry.name
                                    ),
                                    entry.pos,
                                ));
                            }
                        } else {
                            match &entry.sub {
                                None => errors.push(err_at(
                                    format!("field `{}` requires a subselection", entry.name),
                                    entry.pos,
                                )),
                                Some(sub) => validate_sel(
                                    &RtTypeRef::from_static(field.ty),
                                    sub,
                                    errors,
                                ),
                            }
                        }
                    }
                },
                GqlKind::Union => match &entry.cond {
                    None => errors.push(err_at(
                        format!(
                            "union type `{}` requires inline fragments for field `{}`",
                            desc.name, entry.name
                        ),
                        entry.pos,
                    )),
                    Some(cond) => match desc.members.iter().find(|(n, _)| *n == cond) {
                        None => errors.push(err_at(
                            format!(
                                "fragment type condition `{cond}` cannot be satisfied on union `{}`",
                                desc.name
                            ),
                            entry.pos,
                        )),
                        Some((_, member)) => {
                            // 条件命中的变体成员按对象语义校验：entry 是成员
                            // 的一个字段（此前把 entry.sub 当成成员类型上的
                            // 选择集校验，嵌套对象字段一概误报 unknown field）
                            match member.fields.iter().find(|f| f.name == entry.name) {
                                None => errors.push(err_at(
                                    format!(
                                        "unknown field `{}` on type `{}`",
                                        entry.name, member.name
                                    ),
                                    entry.pos,
                                )),
                                Some(field) => {
                                    if scalar_target(field.ty) {
                                        if entry.sub.is_some() {
                                            errors.push(err_at(
                                                format!(
                                                    "leaf field `{}` must not have a subselection",
                                                    entry.name
                                                ),
                                                entry.pos,
                                            ));
                                        }
                                    } else {
                                        match &entry.sub {
                                            None => errors.push(err_at(
                                                format!(
                                                    "field `{}` requires a subselection",
                                                    entry.name
                                                ),
                                                entry.pos,
                                            )),
                                            Some(sub) => validate_sel(
                                                &RtTypeRef::from_static(field.ty),
                                                sub,
                                                errors,
                                            ),
                                        }
                                    }
                                }
                            }
                        }
                    },
                },
            },
        }
    }
}

/// 字段目标类型是否叶子（标量）。
fn scalar_target(ty: &'static GqlTypeRef) -> bool {
    fn walk(ty: &GqlTypeRef) -> bool {
        match ty {
            GqlTypeRef::Named(d) => d.kind == GqlKind::Scalar,
            GqlTypeRef::NonNull(inner) | GqlTypeRef::Nullable(inner) | GqlTypeRef::List(inner) => {
                walk(inner)
            }
        }
    }
    walk(ty)
}

// ---------- introspection 元 schema ----------

const META_SCHEMA_FIELDS: [&str; 6] = [
    "description",
    "types",
    "queryType",
    "mutationType",
    "subscriptionType",
    "directives",
];
const META_TYPE_FIELDS: [&str; 10] = [
    "kind",
    "name",
    "description",
    "fields",
    "interfaces",
    "possibleTypes",
    "enumValues",
    "inputFields",
    "ofType",
    "specifiedByURL",
];
const META_FIELD_FIELDS: [&str; 6] = [
    "name",
    "description",
    "args",
    "type",
    "isDeprecated",
    "deprecationReason",
];
const META_INPUT_VALUE_FIELDS: [&str; 6] = [
    "name",
    "description",
    "type",
    "defaultValue",
    "isDeprecated",
    "deprecationReason",
];
const META_ENUM_VALUE_FIELDS: [&str; 4] = [
    "name",
    "description",
    "isDeprecated",
    "deprecationReason",
];
const META_DIRECTIVE_FIELDS: [&str; 5] = [
    "name",
    "description",
    "locations",
    "args",
    "isRepeatable",
];
/// 叶子级 introspection 键（携带子选择集即错）。
const META_LEAF_FIELDS: [&str; 8] = [
    "kind",
    "name",
    "description",
    "isDeprecated",
    "deprecationReason",
    "defaultValue",
    "isRepeatable",
    "specifiedByURL",
];

/// 元字段类型规格（introspection 标准形态；`!` 非空、`[T]` 列表）。此前
/// `type.name` 误填字段名，GraphiQL 类型树全错。
fn meta_field_type_spec(meta_ty: &str, field: &str) -> Option<&'static str> {
    Some(match (meta_ty, field) {
        ("__Schema", "description") => "String",
        ("__Schema", "types") => "[__Type!]!",
        ("__Schema", "queryType") => "__Type!",
        ("__Schema", "mutationType") => "__Type",
        ("__Schema", "subscriptionType") => "__Type",
        ("__Schema", "directives") => "[__Directive!]!",
        ("__Type", "kind") => "__TypeKind!",
        ("__Type", "name") => "String",
        ("__Type", "description") => "String",
        ("__Type", "specifiedByURL") => "String",
        ("__Type", "fields") => "[__Field!]",
        ("__Type", "interfaces") => "[__Type!]",
        ("__Type", "possibleTypes") => "[__Type!]",
        ("__Type", "enumValues") => "[__EnumValue!]",
        ("__Type", "inputFields") => "[__InputValue!]",
        ("__Type", "ofType") => "__Type",
        ("__Field", "name") => "String!",
        ("__Field", "description") => "String",
        ("__Field", "args") => "[__InputValue!]!",
        ("__Field", "type") => "__Type!",
        ("__Field", "isDeprecated") => "Boolean!",
        ("__Field", "deprecationReason") => "String",
        ("__InputValue", "name") => "String!",
        ("__InputValue", "description") => "String",
        ("__InputValue", "type") => "__Type!",
        ("__InputValue", "defaultValue") => "String",
        ("__EnumValue", "name") => "String!",
        ("__EnumValue", "description") => "String",
        ("__EnumValue", "isDeprecated") => "Boolean!",
        ("__EnumValue", "deprecationReason") => "String",
        ("__Directive", "name") => "String!",
        ("__Directive", "description") => "String",
        ("__Directive", "locations") => "[__DirectiveLocation!]!",
        ("__Directive", "args") => "[__InputValue!]!",
        ("__Directive", "isRepeatable") => "Boolean!",
        _ => return None,
    })
}

/// 解析规格串为（具名类型, 由外向内包装链）。
fn parse_spec_chain(spec: &str) -> (&str, Vec<&'static str>) {
    let mut wrappers: Vec<&'static str> = Vec::new();
    let mut rest = spec;
    if let Some(r) = rest.strip_suffix('!') {
        wrappers.push("NON_NULL");
        rest = r;
    }
    if rest.starts_with('[') && rest.ends_with(']') {
        rest = &rest[1..rest.len() - 1];
        wrappers.push("LIST");
        if let Some(r) = rest.strip_suffix('!') {
            wrappers.push("NON_NULL");
            rest = r;
        }
    }
    (rest, wrappers)
}

/// 具名元类型的 kind（String/Boolean 标量、__TypeKind/__DirectiveLocation 枚举、
/// 其余对象）。
fn meta_named_kind(name: &str) -> &'static str {
    match name {
        "String" | "Boolean" => "SCALAR",
        "__TypeKind" | "__DirectiveLocation" => "ENUM",
        _ => "OBJECT",
    }
}

/// 按规格串渲染 __Type 包装链（尊重请求的 kind/name/ofType 键；包装层的
/// name 按 introspection 规范为 null）。
fn render_meta_type_spec(spec: &str, sub: &GraphqlSelection) -> Value {
    fn render(named: &str, kind: &str, wrappers: &[&'static str], sub: &GraphqlSelection) -> Value {
        let mut out = Map::new();
        match wrappers.split_first() {
            None => {
                if want(sub, "kind").is_some() {
                    out.insert("kind".into(), s(kind));
                }
                if want(sub, "name").is_some() {
                    out.insert("name".into(), s(named));
                }
            }
            Some((wrapper, rest)) => {
                if want(sub, "kind").is_some() {
                    out.insert("kind".into(), s(wrapper));
                }
                if want(sub, "name").is_some() {
                    out.insert("name".into(), Value::Null);
                }
                if let Some(e) = want(sub, "ofType") {
                    let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
                    out.insert("ofType".into(), render(named, kind, rest, isub));
                }
            }
        }
        out.insert("__typename".into(), s("__Type"));
        Value::Object(out)
    }
    let (named, wrappers) = parse_spec_chain(spec);
    render(named, meta_named_kind(named), &wrappers, sub)
}

fn meta_validate(
    name: &str,
    sub: &GraphqlSelection,
    pos: SourcePos,
    errors: &mut Vec<GraphqlError>,
) {
    for entry in sub.iter() {
        if entry.name == "__typename" {
            continue;
        }
        if META_LEAF_FIELDS.contains(&entry.name.as_str()) {
            if entry.sub.is_some() {
                errors.push(err_at(
                    format!("introspection field `{}` must not have a subselection", entry.name),
                    entry.pos,
                ));
            }
            continue;
        }
        let allowed: &[&str] = match name {
            "__Schema" => &META_SCHEMA_FIELDS,
            "__Type" | "ofType" | "type" | "queryType" | "mutationType" | "subscriptionType"
            | "possibleTypes" | "interfaces" => &META_TYPE_FIELDS,
            "__Field" | "fields" => &META_FIELD_FIELDS,
            "__InputValue" | "args" | "inputFields" => &META_INPUT_VALUE_FIELDS,
            "__EnumValue" | "enumValues" => &META_ENUM_VALUE_FIELDS,
            "__Directive" | "directives" => &META_DIRECTIVE_FIELDS,
            "locations" => {
                if entry.sub.is_some() {
                    errors.push(err_at(
                        "introspection field `locations` must not have a subselection".to_string(),
                        entry.pos,
                    ));
                }
                continue;
            }
            _ => {
                errors.push(err_at(format!("unknown introspection field `{name}`"), pos));
                return;
            }
        };
        if !allowed.contains(&entry.name.as_str()) {
            errors.push(err_at(
                format!("unknown introspection field `{}` on `{name}`", entry.name),
                entry.pos,
            ));
            continue;
        }
        match &entry.sub {
            None => {
                // 组级键允许缺省子选择集（仅取键的存在性）
                if !META_LEAF_FIELDS.contains(&entry.name.as_str()) {
                    continue;
                }
            }
            Some(sub) => meta_validate(entry.name.as_str(), sub, entry.pos, errors),
        }
    }
}

fn want<'a>(sub: &'a GraphqlSelection, field: &str) -> Option<&'a SelectionEntry> {
    sub.entry(field)
}

fn s(v: &str) -> Value {
    Value::from(v)
}

/// __Type 形态输出（类型引用树；Nullable 包装在 introspection 中无独立
/// 节点，直接渲染内层）。
fn type_ref_json(ty: &GqlTypeRef, sub: &GraphqlSelection) -> Value {
    let mut out = Map::new();
    match ty {
        GqlTypeRef::NonNull(inner) => {
            out.insert("kind".into(), s("NON_NULL"));
            put_of_type(&mut out, sub, inner);
        }
        GqlTypeRef::List(inner) => {
            out.insert("kind".into(), s("LIST"));
            put_of_type(&mut out, sub, inner);
        }
        GqlTypeRef::Nullable(inner) => return type_ref_json(inner, sub),
        GqlTypeRef::Named(desc) => {
            // kind 按描述映射（此前硬编码 OBJECT，标量/union 在 ofType 链
            // 与 GraphiQL 类型浏览器中全部错类）
            out.insert(
                "kind".into(),
                s(match desc.kind {
                    GqlKind::Object => "OBJECT",
                    GqlKind::Scalar => "SCALAR",
                    GqlKind::Union => "UNION",
                }),
            );
            if want(sub, "name").is_some() {
                out.insert("name".into(), s(desc.name));
            }
        }
    }
    out.insert("__typename".into(), s("__Type"));
    Value::Object(out)
}

fn put_of_type(out: &mut Map<String, Value>, sub: &GraphqlSelection, inner: &GqlTypeRef) {
    if let Some(e) = want(sub, "ofType") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        out.insert("ofType".into(), type_ref_json(inner, isub));
    }
}

/// __Type 完整形态（具名描述）。
fn type_desc_json(desc: &GqlTypeDesc, sub: &GraphqlSelection) -> Value {
    let mut out = Map::new();
    out.insert(
        "kind".into(),
        s(match desc.kind {
            GqlKind::Object => "OBJECT",
            GqlKind::Scalar => "SCALAR",
            GqlKind::Union => "UNION",
        }),
    );
    if want(sub, "name").is_some() {
        out.insert("name".into(), s(desc.name));
    }
    if want(sub, "description").is_some() {
        out.insert("description".into(), s(desc.description));
    }
    if let Some(e) = want(sub, "fields") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        if desc.kind == GqlKind::Object {
            let fields: Vec<Value> = desc
                .fields
                .iter()
                .map(|f| field_desc_json(f, isub))
                .collect();
            out.insert("fields".into(), Value::Array(fields));
        } else {
            out.insert("fields".into(), Value::Null);
        }
    }
    if want(sub, "interfaces").is_some() {
        out.insert("interfaces".into(), Value::Null);
    }
    if let Some(e) = want(sub, "possibleTypes") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        if desc.kind == GqlKind::Union {
            let members: Vec<Value> = desc
                .members
                .iter()
                .map(|(_, m)| type_desc_json(m, isub))
                .collect();
            out.insert("possibleTypes".into(), Value::Array(members));
        } else {
            out.insert("possibleTypes".into(), Value::Null);
        }
    }
    if let Some(e) = want(sub, "enumValues") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        if want(isub, "name").is_some() {
            // 对象/标量类型无 enum 值
            out.insert("enumValues".into(), Value::Null);
        } else {
            out.insert("enumValues".into(), Value::Null);
        }
    }
    if want(sub, "inputFields").is_some() {
        out.insert("inputFields".into(), Value::Null);
    }
    if let Some(e) = want(sub, "ofType") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        let _ = isub;
        out.insert("ofType".into(), Value::Null);
    }
    if want(sub, "specifiedByURL").is_some() {
        out.insert("specifiedByURL".into(), Value::Null);
    }
    out.insert("__typename".into(), s("__Type"));
    Value::Object(out)
}

fn field_desc_json(f: &GqlFieldDesc, sub: &GraphqlSelection) -> Value {
    let mut out = Map::new();
    out.insert("name".into(), s(f.name));
    if want(sub, "description").is_some() {
        out.insert("description".into(), s(f.description));
    }
    if want(sub, "args").is_some() {
        // 动态参数模型：schema 层不声明字段级参数
        out.insert("args".into(), Value::Array(Vec::new()));
    }
    if let Some(e) = want(sub, "type") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        out.insert("type".into(), type_ref_json(f.ty, isub));
    }
    if want(sub, "isDeprecated").is_some() {
        out.insert("isDeprecated".into(), Value::from(false));
    }
    if want(sub, "deprecationReason").is_some() {
        out.insert("deprecationReason".into(), Value::Null);
    }
    out.insert("__typename".into(), s("__Field"));
    Value::Object(out)
}

/// 沿引用闭包收集全部具名类型（含内置标量与 introspection 元类型）。
fn collect_types(root: &RtTypeRef) -> Vec<&'static GqlTypeDesc> {
    let mut seen: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    let mut out: Vec<&'static GqlTypeDesc> = Vec::new();
    walk_rt(root, &mut seen, &mut out);
    for sc in [
        GQL_SCALAR_STRING,
        GQL_SCALAR_INT,
        GQL_SCALAR_FLOAT,
        GQL_SCALAR_BOOLEAN,
        GQL_SCALAR_ID,
    ] {
        if seen.insert(sc.name) {
            out.push(sc);
        }
    }
    out
}

fn walk_rt(
    ty: &RtTypeRef,
    seen: &mut std::collections::HashSet<&'static str>,
    out: &mut Vec<&'static GqlTypeDesc>,
) {
    match ty {
        RtTypeRef::NonNull(inner) | RtTypeRef::Nullable(inner) | RtTypeRef::List(inner) => {
            walk_rt(inner, seen, out)
        }
        RtTypeRef::Named(desc) => walk_desc(desc, seen, out),
    }
}

fn walk_desc(
    desc: &'static GqlTypeDesc,
    seen: &mut std::collections::HashSet<&'static str>,
    out: &mut Vec<&'static GqlTypeDesc>,
) {
    if !seen.insert(desc.name) {
        return;
    }
    out.push(desc);
    for f in desc.fields {
        walk_rt(&RtTypeRef::from_static(f.ty), seen, out);
    }
    for (_, m) in desc.members {
        walk_desc(m, seen, out);
    }
}

/// `__schema { ... }` 输出。mutationType 从根类型方法表输出（`GQL_MUTATIONS`
/// 非空时），无 mutation 块或表空仍为 null（标准允许）；subscriptionType 恒 null。
pub fn introspect_schema(
    root: &RtTypeRef,
    sub: &GraphqlSelection,
    mutations: Option<&'static [GqlMutationDesc]>,
) -> Value {
    let mut out = Map::new();
    if want(sub, "description").is_some() {
        out.insert("description".into(), Value::Null);
    }
    let root_named = root.named_of();
    for key in ["queryType", "mutationType", "subscriptionType"] {
        if let Some(e) = want(sub, key) {
            let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
            out.insert(
                key.into(),
                match (root_named, key) {
                    (Some(d), "queryType") => type_desc_json(d, isub),
                    (Some(d), "mutationType") => match mutations {
                        Some(t) if !t.is_empty() => mutation_type_json(d, t, isub),
                        _ => Value::Null,
                    },
                    _ => Value::Null,
                },
            );
        }
    }
    if let Some(e) = want(sub, "types") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        let mut types: Vec<Value> = collect_types(root)
            .into_iter()
            .map(|d| type_desc_json(d, isub))
            .collect();
        types.extend(meta_types_json(isub));
        out.insert("types".into(), Value::Array(types));
    }
    if let Some(e) = want(sub, "directives") {
        let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
        out.insert("directives".into(), meta_directives_json(isub));
    }
    out.insert("__typename".into(), s("__Schema"));
    Value::Object(out)
}

/// mutation root 类型 JSON：复用根类型名，字段集取方法表。
fn mutation_type_json(
    d: &GqlTypeDesc,
    table: &'static [GqlMutationDesc],
    sub: &GraphqlSelection,
) -> Value {
    let mut out = Map::new();
    if want(sub, "name").is_some() {
        out.insert("name".into(), s(d.name));
    }
    if want(sub, "fields").is_some() {
        let isub = sub;
        let fields: Vec<Value> = table
            .iter()
            .map(|m| {
                let mut f = Map::new();
                if want(isub, "name").is_some() {
                    f.insert("name".into(), s(m.name));
                }
                if want(isub, "description").is_some() {
                    f.insert("description".into(), s(m.description));
                }
                if want(isub, "args").is_some() {
                    let args: Vec<Value> = m
                        .args
                        .iter()
                        .map(|a| {
                            let mut am = Map::new();
                            if want(isub, "name").is_some() {
                                am.insert("name".into(), s(a.name));
                            }
                            if want(isub, "description").is_some() {
                                am.insert("description".into(), s(a.description));
                            }
                            if want(isub, "type").is_some() {
                                am.insert("type".into(), type_ref_json(a.ty, isub));
                            }
                            if want(isub, "defaultValue").is_some() {
                                am.insert("defaultValue".into(), Value::Null);
                            }
                            Value::Object(am)
                        })
                        .collect();
                    f.insert("args".into(), Value::Array(args));
                }
                if want(isub, "type").is_some() {
                    f.insert("type".into(), type_ref_json(m.ty, isub));
                }
                if want(isub, "isDeprecated").is_some() {
                    f.insert("isDeprecated".into(), Value::Bool(false));
                }
                if want(isub, "deprecationReason").is_some() {
                    f.insert("deprecationReason".into(), Value::Null);
                }
                Value::Object(f)
            })
            .collect();
        out.insert("fields".into(), Value::Array(fields));
    }
    if want(sub, "kind").is_some() {
        out.insert("kind".into(), s("OBJECT"));
    }
    out.insert("__typename".into(), s("__Type"));
    Value::Object(out)
}

/// introspection 元类型（运行时构建，不进 GqlTypeDesc 体系以避开循环常量）。
fn meta_types_json(sub: &GraphqlSelection) -> Vec<Value> {
    let names = [
        ("__Schema", "OBJECT"),
        ("__Type", "OBJECT"),
        ("__Field", "OBJECT"),
        ("__InputValue", "OBJECT"),
        ("__EnumValue", "OBJECT"),
        ("__Directive", "OBJECT"),
        ("__TypeKind", "ENUM"),
        ("__DirectiveLocation", "ENUM"),
    ];
    names
        .into_iter()
        .map(|(name, kind)| {
            let mut out = Map::new();
            out.insert("kind".into(), s(kind));
            if want(sub, "name").is_some() {
                out.insert("name".into(), s(name));
            }
            if let Some(e) = want(sub, "fields") {
                let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
                let fields: &[&str] = match name {
                    "__Schema" => &META_SCHEMA_FIELDS,
                    "__Type" => &META_TYPE_FIELDS,
                    "__Field" => &META_FIELD_FIELDS,
                    "__InputValue" => &META_INPUT_VALUE_FIELDS,
                    "__EnumValue" => &META_ENUM_VALUE_FIELDS,
                    "__Directive" => &META_DIRECTIVE_FIELDS,
                    _ => &[],
                };
                let list: Vec<Value> = fields
                    .iter()
                    .map(|f| {
                        let mut fo = Map::new();
                        fo.insert("name".into(), s(f));
                        if let Some(fs) = want(isub, "type") {
                            let fsub = fs.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
                            if let Some(spec) = meta_field_type_spec(name, f) {
                                fo.insert("type".into(), render_meta_type_spec(spec, fsub));
                            }
                        }
                        fo.insert("__typename".into(), s("__Field"));
                        Value::Object(fo)
                    })
                    .collect();
                out.insert("fields".into(), Value::Array(list));
            }
            if want(sub, "ofType").is_some() {
                out.insert("ofType".into(), Value::Null);
            }
            if want(sub, "possibleTypes").is_some() {
                out.insert("possibleTypes".into(), Value::Null);
            }
            if want(sub, "enumValues").is_some() {
                out.insert("enumValues".into(), Value::Null);
            }
            if want(sub, "interfaces").is_some() {
                out.insert("interfaces".into(), Value::Null);
            }
            if want(sub, "inputFields").is_some() {
                out.insert("inputFields".into(), Value::Null);
            }
            if want(sub, "description").is_some() {
                out.insert("description".into(), Value::Null);
            }
            if want(sub, "specifiedByURL").is_some() {
                out.insert("specifiedByURL".into(), Value::Null);
            }
            out.insert("__typename".into(), s("__Type"));
            Value::Object(out)
        })
        .collect()
}

fn meta_directives_json(sub: &GraphqlSelection) -> Value {
    let defs = [
        ("skip", vec!["FIELD", "FRAGMENT_SPREAD", "INLINE_FRAGMENT"]),
        ("include", vec!["FIELD", "FRAGMENT_SPREAD", "INLINE_FRAGMENT"]),
        ("deprecated", vec!["FIELD_DEFINITION", "ENUM_VALUE"]),
    ];
    let mut list = Vec::new();
    for (name, locations) in defs {
        let mut out = Map::new();
        out.insert("name".into(), s(name));
        if want(sub, "description").is_some() {
            out.insert("description".into(), Value::Null);
        }
        if want(sub, "locations").is_some() {
            out.insert(
                "locations".into(),
                Value::Array(locations.iter().map(|l| s(l)).collect()),
            );
        }
        if let Some(e) = want(sub, "args") {
            let isub = e.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
            let arg = match name {
                "deprecated" => "reason",
                _ => "if",
            };
            let mut ao = Map::new();
            ao.insert("name".into(), s(arg));
            if let Some(te) = want(isub, "type") {
                let tsub = te.sub.as_deref().unwrap_or(GraphqlSelection::empty_ref());
                let mut to = Map::new();
                to.insert("kind".into(), s("NON_NULL"));
                if want(tsub, "name").is_some() {
                    to.insert(
                        "name".into(),
                        s(if arg == "if" { "Boolean" } else { "String" }),
                    );
                }
                to.insert("__typename".into(), s("__Type"));
                ao.insert("type".into(), Value::Object(to));
            }
            ao.insert("__typename".into(), s("__InputValue"));
            out.insert("args".into(), Value::Array(vec![Value::Object(ao)]));
        }
        if want(sub, "isRepeatable").is_some() {
            out.insert("isRepeatable".into(), Value::from(false));
        }
        out.insert("__typename".into(), s("__Directive"));
        list.push(Value::Object(out));
    }
    Value::Array(list)
}

/// `__type(name: "...")` 输出（具名类型在引用闭包或内置/元类型名单内）。
pub fn introspect_type(name: &str, root: &RtTypeRef, sub: &GraphqlSelection) -> Value {
    for d in collect_types(root) {
        if d.name == name {
            return type_desc_json(d, sub);
        }
    }
    for (mname, kind) in [
        ("__Schema", "OBJECT"),
        ("__Type", "OBJECT"),
        ("__Field", "OBJECT"),
        ("__InputValue", "OBJECT"),
        ("__EnumValue", "OBJECT"),
        ("__Directive", "OBJECT"),
        ("__TypeKind", "ENUM"),
        ("__DirectiveLocation", "ENUM"),
    ] {
        if mname == name {
            let mut out = Map::new();
            out.insert("kind".into(), s(kind));
            out.insert("name".into(), s(mname));
            out.insert("__typename".into(), s("__Type"));
            return Value::Object(out);
        }
    }
    Value::Null
}
