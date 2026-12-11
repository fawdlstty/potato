//! `google.api.http` 转码规则生成：trait 关联常量 `GRPC_TRANSCODING`。
//!
//! 每条绑定生成一个静态 [`::potato::grpc::TranscodingRule`]（HTTP 方法 /
//! URI 模板 / dotted gRPC 路径 / body 选择器 / 请求消息字段描述符树）。
//! 描述符树按请求消息的字段类型递归展开（循环引用的消息引用处截断为
//! 空孩子表——路径/query 绑定不涉足循环深度）。

use crate::ast::WkKind;
use crate::codegen::Gen;
use crate::resolve::{FKind, ServiceGen};

/// 服务 trait 的 `GRPC_TRANSCODING` 常量生成（无注解方法时为空表，
/// `#[potato::grpc]` 宏恒引用本常量）。
pub fn gen_transcoding_const(g: &Gen, s: &ServiceGen) -> String {
    let mut rules = Vec::new();
    for r in &s.rpcs {
        if r.http.is_empty() {
            continue;
        }
        if r.client_stream {
            panic!(
                "potato-build: rpc `{}` (service {}) has a google.api.http annotation, \
                 but client-streaming methods cannot be transcoded to REST",
                r.proto_name, s.full_name
            );
        }
        let grpc_path = format!("/.{}/{}", s.full_name, r.proto_name);
        let req_desc = match r.req_msg_idx {
            Some(idx) => gen_desc_expr(g, idx, &mut Vec::new()),
            None => "&::potato::grpc::MessageDesc { fields: &[] }".to_string(),
        };
        for rule in &r.http {
            rules.push(format!(
                "    ::potato::grpc::TranscodingRule {{\n        http_method: {method:?},\n        template: {template:?},\n        grpc_path: {path:?},\n        body: {body:?},\n        request: {desc},\n    }}",
                method = rule.method.as_str(),
                template = rule.template,
                path = grpc_path,
                body = rule.body.as_deref().unwrap_or(""),
                desc = req_desc,
            ));
        }
    }
    format!(
        "    /// google.api.http 转码规则（REST+JSON 形态；主选择器与\n    /// additional_bindings 依序展开；空表 = 无注解方法）\n    const GRPC_TRANSCODING: &'static [::potato::grpc::TranscodingRule] = &[{}];\n",
        if rules.is_empty() {
            String::new()
        } else {
            format!("\n{}\n    ", rules.join(",\n"))
        }
    )
}

/// 消息描述符表达式（`&MessageDesc { fields: &[...] }`）。
fn gen_desc_expr(g: &Gen, idx: usize, visiting: &mut Vec<usize>) -> String {
    format!(
        "&::potato::grpc::MessageDesc {{ fields: {} }}",
        gen_fields_expr(g, idx, visiting)
    )
}

/// 字段表表达式（`&[FieldDesc { .. }, ..]`；循环引用处截断为空表）。
fn gen_fields_expr(g: &Gen, idx: usize, visiting: &mut Vec<usize>) -> String {
    if visiting.contains(&idx) {
        // 循环引用：该层孩子表截断为空（转码绑定不下钻循环深度）
        return "&[]".to_string();
    }
    visiting.push(idx);
    let m = &g.model.messages[idx];
    let fields: Vec<String> = m
        .fields
        .iter()
        .map(|f| {
            // map 字段不可经路径/query 绑定，整体按 Opaque 处理
            let (kind, children) = if f.map.is_some() {
                ("::potato::grpc::FieldKind::Opaque".to_string(), "&[]".to_string())
            } else {
                match &f.kind {
                    FKind::Msg(t) => (
                        "::potato::grpc::FieldKind::Message".to_string(),
                        gen_fields_expr(g, *t, visiting),
                    ),
                    kind => (kind_expr(kind), "&[]".to_string()),
                }
            };
            format!(
                "\n        ::potato::grpc::FieldDesc {{ name: {name:?}, kind: {kind}, repeated: {repeated}, children: {children} }},",
                name = f.proto_name,
                repeated = f.repeated,
            )
        })
        .collect();
    visiting.pop();
    format!("&[{}\n    ]", fields.join(""))
}

/// 字段类型 → FieldKind 表达式。
fn kind_expr(kind: &FKind) -> String {
    match kind {
        FKind::Scalar(p) => {
            use crate::ast::Prim::*;
            match p {
                Double | Float => "::potato::grpc::FieldKind::F64",
                Int32 | SInt32 | SFixed32 => "::potato::grpc::FieldKind::I32",
                Int64 | SInt64 | SFixed64 => "::potato::grpc::FieldKind::I64",
                UInt32 | Fixed32 => "::potato::grpc::FieldKind::U32",
                UInt64 | Fixed64 => "::potato::grpc::FieldKind::U64",
                Bool => "::potato::grpc::FieldKind::Bool",
                Str => "::potato::grpc::FieldKind::String",
                Bytes => "::potato::grpc::FieldKind::Bytes",
            }
            .to_string()
        }
        FKind::Msg(_) => "::potato::grpc::FieldKind::Message".to_string(),
        FKind::Enum(_) => "::potato::grpc::FieldKind::Enum".to_string(),
        FKind::Wk(w) => match w {
            WkKind::Timestamp
            | WkKind::Duration
            | WkKind::FieldMask
            | WkKind::Wrapper(_)
            // Empty 只作 rpc 输入整体形态（ReqShape::None），不会作为字段出现
            | WkKind::Empty => "::potato::grpc::FieldKind::JsonString".to_string(),
            WkKind::Any | WkKind::Struct | WkKind::Value | WkKind::ListValue => {
                "::potato::grpc::FieldKind::Opaque".to_string()
            }
        },
    }
}
