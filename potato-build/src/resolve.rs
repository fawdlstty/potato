//! 符号表构建、作用域解析、校验与生成模型构建。
//!
//! resolve 只负责“形状”：字段/参数/响应的类型用 flatten 索引与 WkKind 表示；
//! rust 类型串的生成（含相对路径、Box）统一在 codegen 完成。

use crate::ast::*;
use std::collections::{BTreeSet, HashMap};

pub type RResult<T> = Result<T, String>;

/// 符号：生成消息 / 生成枚举 / well-known 映射。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sym {
    Msg(usize),
    Enum(usize),
    Wk(WkKind),
}

/// 展平后的生成消息。
#[derive(Debug, Clone)]
pub struct FlatMsg {
    /// proto 全路径段（package + 外层消息 + 自身）。
    pub proto_full: Vec<String>,
    /// rust mod 链（package 段 mod + 前辈消息 mod 段），不含自身 mod 段。
    pub rust_scope: Vec<String>,
    /// rust struct 名。
    pub name: String,
    pub fields: Vec<FieldGen>,
    pub oneofs: Vec<OneofGen>,
    /// 子消息 idx（声明顺序）。
    pub nested: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct OneofGen {
    /// rust enum 类型名（Pascal）。
    pub name: String,
    /// 打散参数名（snake）。
    pub param_name: String,
}

#[derive(Debug, Clone)]
pub struct FieldGen {
    pub name: String,
    /// proto 原名（serde rename / JSON 字段名 / oneof 变体名）。
    pub proto_name: String,
    pub number: u32,
    pub kind: FKind,
    pub repeated: bool,
    pub explicit_presence: bool,
    /// map 字段：Some((key, value))，此时 repeated/kind 走 map 分支。
    pub map: Option<(Prim, FKind)>,
    pub oneof_index: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum FKind {
    Scalar(Prim),
    Msg(usize),
    Enum(usize),
    Wk(WkKind),
}

#[derive(Debug, Clone)]
pub struct FlatEnum {
    pub proto_full: Vec<String>,
    pub rust_scope: Vec<String>,
    pub name: String,
    pub values: Vec<(String, i32)>,
}

/// 打散参数：剥壳后的业务类型形状（类型串由 codegen 展开）。
#[derive(Debug, Clone)]
pub enum ParamKind {
    /// implicit 单值：裸类型（decode 缺省 unwrap_or_default）。
    Bare(FKind),
    /// optional：Option 包裹。
    Opt(FKind),
    Vec(FKind),
    Map(Prim, FKind),
    /// oneof：按其成员枚举作单参数（Option 包裹）。
    Oneof(usize, usize),
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub kind: ParamKind,
}

/// rpc 请求形态。
#[derive(Debug, Clone)]
pub enum ReqShape {
    /// Empty 或零字段消息：无业务参数。
    None,
    /// 普通消息：顶层字段打散。
    Fields(Vec<Param>),
    /// WK 单参（映射类型裸传）。
    Single(Param),
}

/// rpc 响应形态。
#[derive(Debug, Clone)]
pub enum RespKind {
    /// Empty → ()。
    None,
    /// 普通消息 / 非 Wrapper WK → 裸业务类型。
    Bare(FKind),
    /// Wrapper → Option<T>。
    Opt(FKind),
}

#[derive(Debug, Clone)]
pub struct RpcGen {
    pub name: String,
    pub proto_name: String,
    pub input: ReqShape,
    pub output: RespKind,
    /// server-streaming（响应为 Streaming<output>）。
    pub server_stream: bool,
    /// 打散请求的原始消息 idx（ReqShape::Fields 时必填）。
    pub req_msg_idx: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ServiceGen {
    /// rust trait 名（同 proto service 名）。
    pub name: String,
    /// 完整服务名（package.Service）。
    pub full_name: String,
    /// rust mod 链（package 段）。
    pub rust_scope: Vec<String>,
    pub rpcs: Vec<RpcGen>,
}

#[derive(Debug, Default)]
pub struct Model {
    pub messages: Vec<FlatMsg>,
    pub enums: Vec<FlatEnum>,
    pub services: Vec<ServiceGen>,
    /// 字段消息类型是否需要 Box（按目标消息 idx）。
    pub boxed: Vec<bool>,
}

struct Resolver {
    syms: HashMap<String, Sym>,
    messages: Vec<FlatMsg>,
    enums: Vec<FlatEnum>,
    services: Vec<ServiceGen>,
}

pub fn resolve(files: Vec<File>) -> RResult<Model> {
    let mut r = Resolver {
        syms: HashMap::new(),
        messages: Vec::new(),
        enums: Vec::new(),
        services: Vec::new(),
    };

    // 1) well-known 符号
    const WK_NAMES: [&str; 17] = [
        "Timestamp", "Duration", "Empty", "FieldMask", "Any", "Struct", "Value", "ListValue",
        "DoubleValue", "FloatValue", "Int64Value", "UInt64Value", "Int32Value", "UInt32Value",
        "BoolValue", "StringValue", "BytesValue",
    ];
    for n in WK_NAMES {
        let full = format!("google.protobuf.{n}");
        let wk = wk_by_full_name(&full).unwrap();
        r.syms.insert(full, Sym::Wk(wk));
    }

    // 2) 递归注册消息/枚举（携带 rust scope）
    for f in &files {
        let pkg_mods: Vec<String> = f.package.iter().map(|s| snake_mod(s)).collect();
        let pkg_proto: Vec<String> = f.package.clone();
        for m in &f.messages {
            r.register_message(m, &pkg_proto, &pkg_mods, &[], None)?;
        }
        for e in &f.enums {
            r.register_enum(e, &pkg_proto, &pkg_mods, &[])?;
        }
    }

    // 3) 字段类型解析 + 字段号校验
    for f in &files {
        for m in &f.messages {
            let full = qualify(&f.package, std::slice::from_ref(&m.name));
            let idx = match r.syms.get(&full) {
                Some(Sym::Msg(i)) => *i,
                _ => return Err(format!("internal: message {full} not registered")),
            };
            r.resolve_message_fields(idx, m)?;
        }
    }

    // 4) 递归 Box 判定
    let boxed = compute_boxed(&r.messages);

    // 5) 服务
    for f in &files {
        for s in &f.services {
            let svc = r.resolve_service(s, &f.package)?;
            r.services.push(svc);
        }
    }

    Ok(Model {
        messages: r.messages,
        enums: r.enums,
        services: r.services,
        boxed,
    })
}

fn qualify(package: &[String], rest: &[String]) -> String {
    package.iter().chain(rest.iter()).cloned().collect::<Vec<_>>().join(".")
}

impl Resolver {
    fn register_message(
        &mut self,
        m: &Message,
        pkg_proto: &[String],
        pkg_mods: &[String],
        outer_proto: &[String],
        parent: Option<usize>,
    ) -> RResult<()> {
        let mut proto_full: Vec<String> =
            pkg_proto.iter().chain(outer_proto.iter()).cloned().collect();
        proto_full.push(m.name.clone());
        let key = proto_full.join(".");
        let idx = self.messages.len();
        if self.syms.insert(key.clone(), Sym::Msg(idx)).is_some() {
            return Err(format!("duplicate symbol: {key}"));
        }
        if let Some(p) = parent {
            self.messages[p].nested.push(idx);
        }

        let mut fields = Vec::new();
        for f in &m.fields {
            fields.push(FieldGen {
                name: rust_field_name(&f.name),
                proto_name: f.name.clone(),
                number: f.number,
                kind: FKind::Scalar(Prim::Bool), // 占位，第二遍解析
                repeated: f.repeated,
                explicit_presence: f.explicit_presence,
                map: None,
                oneof_index: f.oneof_index,
            });
        }
        let oneofs = m
            .oneofs
            .iter()
            .map(|od| OneofGen { name: pascal(&od.name), param_name: rust_field_name(&od.name) })
            .collect();

        let mut rust_scope: Vec<String> = pkg_mods.to_vec();
        rust_scope.extend(outer_proto.iter().map(|s| snake_mod(s)));

        // 嵌套先注册（借用拆分）
        self.messages.push(FlatMsg {
            proto_full,
            rust_scope,
            name: rust_type_name(&m.name),
            fields,
            oneofs,
            nested: Vec::new(),
        });

        for nested in &m.nested_messages {
            self.register_message(
                nested,
                pkg_proto,
                pkg_mods,
                &outer_proto_for(m, outer_proto),
                Some(idx),
            )?;
        }
        for e in &m.nested_enums {
            self.register_enum(e, pkg_proto, pkg_mods, &outer_proto_for(m, outer_proto))?;
        }
        Ok(())
    }

    fn register_enum(
        &mut self,
        e: &EnumDef,
        pkg_proto: &[String],
        pkg_mods: &[String],
        outer_proto: &[String],
    ) -> RResult<()> {
        let mut proto_full: Vec<String> =
            pkg_proto.iter().chain(outer_proto.iter()).cloned().collect();
        proto_full.push(e.name.clone());
        let key = proto_full.join(".");
        let idx = self.enums.len();
        if self.syms.insert(key.clone(), Sym::Enum(idx)).is_some() {
            return Err(format!("duplicate symbol: {key}"));
        }
        for (vname, _) in &e.values {
            if vname == "Unknown" {
                return Err(format!(
                    "enum {key}: variant name 'Unknown' is reserved by potato-build"
                ));
            }
        }
        let mut rust_scope: Vec<String> = pkg_mods.to_vec();
        rust_scope.extend(outer_proto.iter().map(|s| snake_mod(s)));
        self.enums.push(FlatEnum {
            proto_full,
            rust_scope,
            name: rust_type_name(&e.name),
            values: e.values.clone(),
        });
        Ok(())
    }

    fn resolve_message_fields(&mut self, idx: usize, m: &Message) -> RResult<()> {
        let mut seen = BTreeSet::new();
        for (fi, f) in m.fields.iter().enumerate() {
            if !seen.insert(f.number) {
                return Err(format!(
                    "message {}: duplicate field number {} (field {})",
                    m.name, f.number, f.name
                ));
            }
            for (lo, hi) in &m.reserved.numbers {
                if f.number >= *lo && f.number <= *hi {
                    return Err(format!(
                        "message {}: field number {} falls into reserved range {lo}-{hi}",
                        m.name, f.number
                    ));
                }
            }
            if m.reserved.names.contains(&f.name) {
                return Err(format!("message {}: field name '{}' is reserved", m.name, f.name));
            }
            let scope = self.messages[idx].proto_full.clone();
            if let FieldType::Map { key, value } = &f.kind {
                let v = self.resolve_field_type(value, &scope)?;
                self.messages[idx].fields[fi].kind = v.clone();
                self.messages[idx].fields[fi].map = Some((*key, v));
            } else {
                let kind = self.resolve_field_type(&f.kind, &scope)?;
                self.messages[idx].fields[fi].kind = kind;
            }
        }
        for (ni, nm) in m.nested_messages.iter().enumerate() {
            let child = self.messages[idx].nested[ni];
            self.resolve_message_fields(child, nm)?;
        }
        Ok(())
    }

    fn resolve_field_type(&mut self, ty: &FieldType, scope: &[String]) -> RResult<FKind> {
        match ty {
            FieldType::Scalar(p) => Ok(FKind::Scalar(*p)),
            FieldType::Named(name) => match self.resolve_ref(scope, name)? {
                Sym::Msg(i) => Ok(FKind::Msg(i)),
                Sym::Enum(i) => Ok(FKind::Enum(i)),
                Sym::Wk(w) => Ok(FKind::Wk(w)),
            },
            FieldType::Map { .. } => unreachable!("map handled by resolve_message_fields"),
        }
    }

    /// proto 作用域解析：从最内层向外找第一段命中（不回溯），全未命中按绝对名兜底。
    fn resolve_ref(&self, scope: &[String], name: &str) -> RResult<Sym> {
        if let Some(abs) = name.strip_prefix('.') {
            return self
                .syms
                .get(abs)
                .copied()
                .ok_or_else(|| format!("unresolved type '{name}'"));
        }
        let segs: Vec<&str> = name.split('.').collect();
        let first = segs[0];
        for i in (0..=scope.len()).rev() {
            let prefix = scope[..i].join(".");
            let key = if prefix.is_empty() { first.to_string() } else { format!("{prefix}.{first}") };
            if self.syms.contains_key(&key) {
                let mut cur = key;
                for s in &segs[1..] {
                    cur = format!("{cur}.{s}");
                    if !self.syms.contains_key(&cur) {
                        return Err(format!(
                            "unresolved type '{name}': segment chain breaks at '{cur}'"
                        ));
                    }
                }
                return Ok(self.syms[&cur]);
            }
        }
        self.syms
            .get(name)
            .copied()
            .ok_or_else(|| format!("unresolved type '{name}'"))
    }

    fn resolve_service(&mut self, s: &Service, package: &[String]) -> RResult<ServiceGen> {
        let full_name = format!("{}.{}", package.join("."), s.name);
        let scope: Vec<String> = package.iter().map(|p| snake_mod(p)).collect();
        let mut rpcs = Vec::new();
        for rpc in &s.rpcs {
            if rpc.client_stream {
                return Err(format!(
                    "service {full_name}.{}: client-streaming rpcs are not supported yet (planned for phase 3)",
                    rpc.name
                ));
            }
            let input = match self.resolve_ref(package, &rpc.input)? {
                Sym::Msg(i) => {
                    if self.messages[i].fields.is_empty() && self.messages[i].oneofs.is_empty() {
                        ReqShape::None
                    } else {
                        let params = self.flatten_params(i)?;
                        ReqShape::Fields(params)
                    }
                }
                Sym::Wk(WkKind::Empty) => ReqShape::None,
                Sym::Wk(w) => ReqShape::Single(Param {
                    name: "request".to_string(),
                    kind: ParamKind::Bare(FKind::Wk(w)),
                }),
                Sym::Enum(_) => {
                    return Err(format!(
                        "service {full_name}.{}: rpc input cannot be an enum",
                        rpc.name
                    ));
                }
            };
            let output = match self.resolve_ref(package, &rpc.output)? {
                Sym::Msg(i) => {
                    if self.messages[i].fields.is_empty() && self.messages[i].oneofs.is_empty() {
                        // 零字段生成消息：返回类型保留 struct（诚实生成物）
                        RespKind::Bare(FKind::Msg(i))
                    } else {
                        RespKind::Bare(FKind::Msg(i))
                    }
                }
                Sym::Wk(WkKind::Empty) => RespKind::None,
                Sym::Wk(WkKind::Wrapper(p)) => RespKind::Opt(FKind::Wk(WkKind::Wrapper(p))),
                Sym::Wk(w) => RespKind::Bare(FKind::Wk(w)),
                Sym::Enum(_) => {
                    return Err(format!(
                        "service {full_name}.{}: rpc output cannot be an enum",
                        rpc.name
                    ));
                }
            };
            let req_msg_idx = if let ReqShape::Fields(_) = input {
                match self.resolve_ref(package, &rpc.input)? {
                    Sym::Msg(i) => Some(i),
                    _ => None,
                }
            } else {
                None
            };
            rpcs.push(RpcGen {
                name: snake_mod(&rpc.name),
                proto_name: rpc.name.clone(),
                input,
                output,
                server_stream: rpc.server_stream,
                req_msg_idx,
            });
        }
        Ok(ServiceGen {
            name: rust_type_name(&s.name),
            full_name,
            rust_scope: scope,
            rpcs,
        })
    }

    /// 消息顶层字段打散为剥壳参数（oneof 聚合为其成员枚举单参数）。
    fn flatten_params(&self, idx: usize) -> RResult<Vec<Param>> {
        let m = &self.messages[idx];
        let mut out = Vec::new();
        let mut done_oneofs: Vec<usize> = Vec::new();
        for f in &m.fields {
            if let Some(oi) = f.oneof_index {
                if done_oneofs.contains(&oi) {
                    continue;
                }
                done_oneofs.push(oi);
                out.push(Param {
                    name: m.oneofs[oi].param_name.clone(),
                    kind: ParamKind::Oneof(idx, oi),
                });
                continue;
            }
            let kind = if let Some((k, v)) = &f.map {
                ParamKind::Map(*k, v.clone())
            } else if f.repeated {
                ParamKind::Vec(f.kind.clone())
            } else if f.explicit_presence {
                ParamKind::Opt(f.kind.clone())
            } else {
                ParamKind::Bare(f.kind.clone())
            };
            out.push(Param { name: f.name.clone(), kind });
        }
        Ok(out)
    }
}

/// 单数 message 字段边可达性：目标消息可达字段所属消息则需 Box。
fn compute_boxed(messages: &[FlatMsg]) -> Vec<bool> {
    let n = messages.len();
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, m) in messages.iter().enumerate() {
        for f in &m.fields {
            if f.map.is_some() || f.repeated {
                continue;
            }
            if let FKind::Msg(t) = &f.kind {
                edges[i].push(*t);
            }
        }
    }
    let mut boxed = vec![false; n];
    for i in 0..n {
        for &t in &edges[i] {
            if reachable_dfs(t, i, &edges, n) {
                boxed[i] = true;
            }
        }
    }
    boxed
}

fn reachable_dfs(from: usize, to: usize, edges: &[Vec<usize>], n: usize) -> bool {
    // 迭代 DFS，避免深链爆栈
    let mut visited = vec![false; n];
    let mut stack = vec![from];
    visited[from] = true;
    while let Some(cur) = stack.pop() {
        if cur == to {
            return true;
        }
        for &next in &edges[cur] {
            if !visited[next] {
                visited[next] = true;
                stack.push(next);
            }
        }
    }
    false
}

/// 嵌套消息的 proto 作用域（外层链 + 自身名）。
fn outer_proto_for(m: &Message, outer: &[String]) -> Vec<String> {
    let mut v: Vec<String> = outer.to_vec();
    v.push(m.name.clone());
    v
}

// ---------- rust 命名辅助 ----------

const RUST_KEYWORDS: [&str; 52] = [
    "as", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe",
    "use", "where", "while", "async", "await", "box", "try", "abstract", "become", "do", "final",
    "macro", "override", "priv", "typeof", "unsized", "virtual", "yield", "gen",
];

/// 字段/参数名：snake_case + 关键字加 `_`。
pub fn rust_field_name(name: &str) -> String {
    let s = to_snake_case(name);
    if RUST_KEYWORDS.contains(&s.as_str()) {
        format!("{s}_")
    } else {
        s
    }
}

/// mod 名：snake_case + 关键字加 `_`。
pub fn snake_mod(name: &str) -> String {
    rust_field_name(name)
}

/// 类型名：保持 Pascal/原名 + 关键字加 `_`。
pub fn rust_type_name(name: &str) -> String {
    if RUST_KEYWORDS.contains(&name) {
        format!("{name}_")
    } else {
        name.to_string()
    }
}

/// Pascal（oneof 等需要时用）。
pub fn pascal(name: &str) -> String {
    let snake = to_snake_case(name);
    let mut out = String::new();
    let mut upper = true;
    for c in snake.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    if out.is_empty() || out.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        out = format!("_{out}");
    }
    out
}

/// snake_case（camelCase / SCREAMING_SNAKE / 原生 snake 都收敛）。
pub fn to_snake_case(name: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev_lower = i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
            if i > 0 && (prev_lower || (chars[i - 1].is_ascii_uppercase() && next_lower)) {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}
