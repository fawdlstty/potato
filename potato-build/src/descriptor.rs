//! FileDescriptorProto 产出：把解析模型映射为 prost_types 描述符并序列化，
//! 以静态字节表形式写进生成的 `potato_grpc.rs`，供运行时 gRPC Server
//! Reflection 按需下发（`grpcurl` 等客户端经描述符理解未编译的协议）。
//!
//! 结构与名字一律取自解析 AST（保留 proto 原名），字段类型取自 resolve
//! 后的模型（FKind 已完成跨文件解析），两者按「全名 → 模型下标」对齐。
//! 映射不到的 proto 特性（options/reserved 等）直接省略——描述符的用途是
//! 类型发现与编解码指导，不影响 wire 兼容性。

use std::collections::HashMap;

use prost::Message as _;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
    FileDescriptorProto, MessageOptions, MethodDescriptorProto, OneofDescriptorProto,
    ServiceDescriptorProto,
};

use crate::ast::{self, Prim, WkKind};
use crate::resolve::{FKind, FieldGen, Model};
use crate::BuildError;

/// 单个 proto 文件的描述符产出。
pub struct FileDescriptor {
    /// proto 文件名（import 路径原样，如 `health.proto`）。
    pub name: String,
    /// 非 well-known import 依赖文件名列表（闭包计算的边）。
    pub deps: Vec<String>,
    /// FileDescriptorProto 序列化字节。
    pub encoded: Vec<u8>,
    /// 本文件定义的符号全名（message/enum/service，嵌套展开）。
    pub symbols: Vec<String>,
}

/// 符号种类（service in/out 类型解析用；well-known 一律按消息处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymKind {
    Msg,
    Enum,
}

/// 全量产出：入参为 (文件名, AST) 对与 resolve 后模型（两者同源）。
pub fn build(
    files: &[(String, ast::File)],
    model: &Model,
) -> Result<Vec<FileDescriptor>, BuildError> {
    // 符号表：消息/枚举全名 + well-known 全名（service in/out 与嵌套枚举
    // 归属解析用）
    let mut syms: HashMap<String, SymKind> = HashMap::new();
    let mut msg_idx: HashMap<String, usize> = HashMap::new();
    for (i, m) in model.messages.iter().enumerate() {
        let full = m.proto_full.join(".");
        syms.insert(full.clone(), SymKind::Msg);
        msg_idx.insert(full, i);
    }
    let mut enum_idx: HashMap<String, usize> = HashMap::new();
    for (i, e) in model.enums.iter().enumerate() {
        let full = e.proto_full.join(".");
        syms.insert(full.clone(), SymKind::Enum);
        enum_idx.insert(full, i);
    }
    // well-known 十七件套内建映射（不在文件集合内，仅参与符号解析）
    const WK_NAMES: [&str; 17] = [
        "Timestamp", "Duration", "Empty", "FieldMask", "Any", "Struct", "Value", "ListValue",
        "DoubleValue", "FloatValue", "Int64Value", "UInt64Value", "Int32Value", "UInt32Value",
        "BoolValue", "StringValue", "BytesValue",
    ];
    for n in WK_NAMES {
        syms.insert(format!("google.protobuf.{n}"), SymKind::Msg);
    }

    let mut out = Vec::with_capacity(files.len());
    for (name, file) in files {
        out.push(build_one(name, file, model, &syms, &msg_idx, &enum_idx)?);
    }
    Ok(out)
}

fn build_one(
    name: &str,
    file: &ast::File,
    model: &Model,
    syms: &HashMap<String, SymKind>,
    msg_idx: &HashMap<String, usize>,
    enum_idx: &HashMap<String, usize>,
) -> Result<FileDescriptor, BuildError> {
    let pkg: Vec<String> = file.package.clone();
    let mut fd = FileDescriptorProto {
        name: Some(name.to_string()),
        package: (!pkg.is_empty()).then(|| pkg.join(".")),
        syntax: Some("proto3".to_string()),
        // well-known 七件套内建（不在文件集合内、无法下发其描述符），
        // 依赖列表只收录可下发的文件
        dependency: file
            .imports
            .iter()
            .filter(|i| !ast::is_well_known_file(i))
            .cloned()
            .collect(),
        ..Default::default()
    };

    let mut symbols = Vec::new();
    for m in &file.messages {
        let full = qualify(&pkg, std::slice::from_ref(&m.name));
        let idx = model_index(msg_idx, &full, "message")?;
        fd.message_type.push(message_descriptor(m, &[], &pkg, idx, model, enum_idx)?);
        collect_symbols_msg(m, &pkg, &mut symbols);
    }
    for e in &file.enums {
        fd.enum_type.push(enum_descriptor(e));
        symbols.push(qualify(&pkg, std::slice::from_ref(&e.name)));
    }
    for s in &file.services {
        fd.service.push(service_descriptor(s, &pkg, syms)?);
        symbols.push(qualify(&pkg, std::slice::from_ref(&s.name)));
    }

    Ok(FileDescriptor {
        name: name.to_string(),
        deps: fd.dependency.clone(),
        encoded: fd.encode_to_vec(),
        symbols,
    })
}

/// 模型下标查询（resolve 已保证全部命中，防御性转 BuildError）。
fn model_index(
    map: &HashMap<String, usize>,
    full: &str,
    kind: &str,
) -> Result<usize, BuildError> {
    map.get(full).copied().ok_or_else(|| {
        BuildError(format!("descriptor: {kind} '{full}' not found in resolved model"))
    })
}

fn qualify(package: &[String], rest: &[String]) -> String {
    package.iter().chain(rest.iter()).cloned().collect::<Vec<_>>().join(".")
}

// ---------- 消息 ----------

/// 单个消息的 DescriptorProto（递归覆盖嵌套消息/枚举/oneof/map entry）。
/// `outer` 为外层消息名链（不含自身）。
fn message_descriptor(
    m: &ast::Message,
    outer: &[String],
    pkg: &[String],
    idx: usize,
    model: &Model,
    enum_idx: &HashMap<String, usize>,
) -> Result<DescriptorProto, BuildError> {
    let mut chain: Vec<String> = outer.to_vec();
    chain.push(m.name.clone());
    let full = qualify(pkg, &chain);
    let gen = &model.messages[idx];

    let mut out = DescriptorProto {
        name: Some(m.name.clone()),
        ..Default::default()
    };

    // 合成 oneof：proto3 optional 字段在描述符里必须挂一个 `_字段名`
    // synthetic oneof（protoc 同款行为），排在显式 oneof 之后
    let synthetic: Vec<&FieldGen> = gen
        .fields
        .iter()
        .filter(|f| f.explicit_presence && f.oneof_index.is_none() && f.map.is_none())
        .collect();
    let synthetic_base = m.oneofs.len() as i32;
    let mut synthetic_idx: HashMap<&str, i32> = HashMap::new();
    for (i, f) in synthetic.iter().enumerate() {
        synthetic_idx.insert(f.proto_name.as_str(), synthetic_base + i as i32);
        out.oneof_decl.push(OneofDescriptorProto {
            name: Some(format!("_{}", f.proto_name)),
            ..Default::default()
        });
    }

    let mut map_entries: Vec<DescriptorProto> = Vec::new();
    for f in &gen.fields {
        out.field.push(field_descriptor(f, &full, &synthetic_idx, &mut map_entries, model)?);
    }
    for od in &m.oneofs {
        out.oneof_decl.push(OneofDescriptorProto {
            name: Some(od.name.clone()),
            ..Default::default()
        });
    }

    // 嵌套：AST 声明顺序（消息下标走模型 nested，枚举按全名回查）
    for (ni, nm) in m.nested_messages.iter().enumerate() {
        let child = gen.nested[ni];
        out.nested_type
            .push(message_descriptor(nm, &chain, pkg, child, model, enum_idx)?);
    }
    for ne in &m.nested_enums {
        let child_full = format!("{full}.{}", ne.name);
        let _ = model_index(enum_idx, &child_full, "enum")?;
        out.enum_type.push(enum_descriptor(ne));
    }

    // map entry 合成类型排在显式嵌套类型之后（符号按名解析不依赖位置）
    out.nested_type.append(&mut map_entries);
    Ok(out)
}

fn field_descriptor(
    f: &FieldGen,
    parent_full: &str,
    synthetic_idx: &HashMap<&str, i32>,
    map_entries: &mut Vec<DescriptorProto>,
    model: &Model,
) -> Result<FieldDescriptorProto, BuildError> {
    let mut fd = FieldDescriptorProto {
        name: Some(f.proto_name.clone()),
        number: Some(f.number as i32),
        json_name: Some(json_name(&f.proto_name)),
        ..Default::default()
    };
    if let Some((k, v)) = &f.map {
        // map 字段 = repeated 消息字段指向合成 entry 类型（protoc 同款）
        fd.label = Some(Label::Repeated as i32);
        fd.r#type = Some(Type::Message as i32);
        let entry_name = format!("{}Entry", crate::resolve::pascal(&f.proto_name));
        fd.type_name = Some(format!(".{parent_full}.{entry_name}"));
        map_entries.push(map_entry_descriptor(&entry_name, *k, v, model));
        return Ok(fd);
    }
    fd.label = if f.repeated {
        Some(Label::Repeated as i32)
    } else {
        Some(Label::Optional as i32)
    };
    match &f.kind {
        FKind::Scalar(p) => fd.r#type = Some(scalar_type(*p)),
        FKind::Msg(t) => {
            fd.r#type = Some(Type::Message as i32);
            fd.type_name = Some(model_full(&model.messages[*t].proto_full));
        }
        FKind::Enum(t) => {
            fd.r#type = Some(Type::Enum as i32);
            fd.type_name = Some(model_full(&model.enums[*t].proto_full));
        }
        FKind::Wk(w) => {
            // well-known 字段在描述符形态里就是普通消息字段（其描述符由
            // 接收端内建，potato 不下发 google/protobuf/*.proto）
            fd.r#type = Some(Type::Message as i32);
            fd.type_name = Some(format!(".{}", wk_full_name(*w)));
        }
    }
    if let Some(oi) = f.oneof_index {
        fd.oneof_index = Some(oi as i32);
    } else if f.explicit_presence {
        fd.proto3_optional = Some(true);
        fd.oneof_index = synthetic_idx.get(f.proto_name.as_str()).copied();
    }
    Ok(fd)
}

/// map entry 合成消息（key=1 / value=2，options.map_entry = true）。
fn map_entry_descriptor(name: &str, k: Prim, v: &FKind, model: &Model) -> DescriptorProto {
    let mut entry = DescriptorProto {
        name: Some(name.to_string()),
        options: Some(MessageOptions {
            map_entry: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    entry.field.push(FieldDescriptorProto {
        name: Some("key".to_string()),
        number: Some(1),
        label: Some(Label::Optional as i32),
        r#type: Some(scalar_type(k)),
        json_name: Some("key".to_string()),
        ..Default::default()
    });
    let mut value = FieldDescriptorProto {
        name: Some("value".to_string()),
        number: Some(2),
        label: Some(Label::Optional as i32),
        json_name: Some("value".to_string()),
        ..Default::default()
    };
    match v {
        FKind::Scalar(p) => value.r#type = Some(scalar_type(*p)),
        FKind::Enum(t) => {
            value.r#type = Some(Type::Enum as i32);
            value.type_name = Some(model_full(&model.enums[*t].proto_full));
        }
        FKind::Msg(t) => {
            value.r#type = Some(Type::Message as i32);
            value.type_name = Some(model_full(&model.messages[*t].proto_full));
        }
        FKind::Wk(w) => {
            value.r#type = Some(Type::Message as i32);
            value.type_name = Some(format!(".{}", wk_full_name(*w)));
        }
    }
    entry.field.push(value);
    entry
}

// ---------- 枚举 / 服务 ----------

fn enum_descriptor(e: &ast::EnumDef) -> EnumDescriptorProto {
    EnumDescriptorProto {
        name: Some(e.name.clone()),
        value: e
            .values
            .iter()
            .map(|(n, num)| EnumValueDescriptorProto {
                name: Some(n.clone()),
                number: Some(*num),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn service_descriptor(
    s: &ast::Service,
    pkg: &[String],
    syms: &HashMap<String, SymKind>,
) -> Result<ServiceDescriptorProto, BuildError> {
    let mut sd = ServiceDescriptorProto {
        name: Some(s.name.clone()),
        ..Default::default()
    };
    for r in &s.rpcs {
        sd.method.push(MethodDescriptorProto {
            name: Some(r.name.clone()),
            input_type: Some(resolve_type(syms, pkg, &r.input)?),
            output_type: Some(resolve_type(syms, pkg, &r.output)?),
            server_streaming: r.server_stream.then_some(true),
            client_streaming: r.client_stream.then_some(true),
            ..Default::default()
        });
    }
    Ok(sd)
}

/// rpc in/out 类型名解析（作用域规则与 resolve.rs 一致：内层向外第一段
/// 命中不回溯；返回前导点全限定名）。
fn resolve_type(
    syms: &HashMap<String, SymKind>,
    pkg: &[String],
    name: &str,
) -> Result<String, BuildError> {
    if let Some(abs) = name.strip_prefix('.') {
        return if syms.contains_key(abs) {
            Ok(abs.to_string())
        } else {
            Err(BuildError(format!("descriptor: unresolved type '{name}'")))
        };
    }
    let segs: Vec<&str> = name.split('.').collect();
    let first = segs[0];
    for i in (0..=pkg.len()).rev() {
        let prefix = pkg[..i].join(".");
        let key =
            if prefix.is_empty() { first.to_string() } else { format!("{prefix}.{first}") };
        if syms.contains_key(&key) {
            let mut cur = key;
            for s in &segs[1..] {
                cur = format!("{cur}.{s}");
                if !syms.contains_key(&cur) {
                    return Err(BuildError(format!(
                        "descriptor: unresolved type '{name}' (chain breaks at '{cur}')"
                    )));
                }
            }
            return Ok(format!(".{cur}"));
        }
    }
    // 全名兜底（resolve.rs resolve_ref 同款）：引用串本身就是全限定名，
    // 如 well-known 的 google.protobuf.Int64Value
    syms.get(name)
        .map(|_| format!(".{name}"))
        .ok_or_else(|| BuildError(format!("descriptor: unresolved type '{name}'")))
}

/// 递归收集一个消息（含嵌套消息/枚举）定义的符号全名。
fn collect_symbols_msg(m: &ast::Message, outer: &[String], out: &mut Vec<String>) {
    let mut chain: Vec<String> = outer.to_vec();
    chain.push(m.name.clone());
    let full = chain.join(".");
    out.push(full.clone());
    for nm in &m.nested_messages {
        collect_symbols_msg(nm, &chain, out);
    }
    for ne in &m.nested_enums {
        out.push(format!("{full}.{}", ne.name));
    }
}

// ---------- 标量与 well-known 映射 ----------

fn scalar_type(p: Prim) -> i32 {
    (match p {
        Prim::Double => Type::Double,
        Prim::Float => Type::Float,
        Prim::Int32 => Type::Int32,
        Prim::Int64 => Type::Int64,
        Prim::UInt32 => Type::Uint32,
        Prim::UInt64 => Type::Uint64,
        Prim::SInt32 => Type::Sint32,
        Prim::SInt64 => Type::Sint64,
        Prim::Fixed32 => Type::Fixed32,
        Prim::Fixed64 => Type::Fixed64,
        Prim::SFixed32 => Type::Sfixed32,
        Prim::SFixed64 => Type::Sfixed64,
        Prim::Bool => Type::Bool,
        Prim::Str => Type::String,
        Prim::Bytes => Type::Bytes,
    }) as i32
}

/// well-known 映射类型 → proto 全名（字段 type_name 用）。
fn wk_full_name(w: WkKind) -> &'static str {
    match w {
        WkKind::Timestamp => "google.protobuf.Timestamp",
        WkKind::Duration => "google.protobuf.Duration",
        WkKind::Empty => "google.protobuf.Empty",
        WkKind::FieldMask => "google.protobuf.FieldMask",
        WkKind::Any => "google.protobuf.Any",
        WkKind::Struct => "google.protobuf.Struct",
        WkKind::Value => "google.protobuf.Value",
        WkKind::ListValue => "google.protobuf.ListValue",
        WkKind::Wrapper(p) => wrapper_full_name(p),
    }
}

/// Wrapper prim → XxxValue 全名（zigzag/fixed 族没有对应 wrapper 类型，
/// wk_by_full_name 不会产出这些变体，兜底到同宽类型防不可达分支）。
fn wrapper_full_name(p: Prim) -> &'static str {
    match p {
        Prim::Double => "google.protobuf.DoubleValue",
        Prim::Float => "google.protobuf.FloatValue",
        Prim::Int32 | Prim::SInt32 | Prim::SFixed32 => "google.protobuf.Int32Value",
        Prim::Int64 | Prim::SInt64 | Prim::SFixed64 => "google.protobuf.Int64Value",
        Prim::UInt32 | Prim::Fixed32 => "google.protobuf.UInt32Value",
        Prim::UInt64 | Prim::Fixed64 => "google.protobuf.UInt64Value",
        Prim::Bool => "google.protobuf.BoolValue",
        Prim::Str => "google.protobuf.StringValue",
        Prim::Bytes => "google.protobuf.BytesValue",
    }
}

/// 模型 proto 全路径 → 前导点全限定名。
fn model_full(proto_full: &[String]) -> String {
    format!(".{}", proto_full.join("."))
}

/// protoc 同款 json_name：snake_case → lowerCamelCase（下划线后首字母大写）。
fn json_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

// ---------- 静态表发射 ----------

/// 生成写入 `potato_grpc.rs` 尾部的三个静态表：描述符字节、依赖边、符号
/// → 文件归属。运行时 reflection 服务直接读表，无需解析描述符本体。
pub fn emit_statics(descriptors: &[FileDescriptor]) -> String {
    let mut s = String::new();
    s.push_str(
        "\n// ===== Server Reflection 描述符静态表（potato-build 产出，勿手改）=====\n\n",
    );

    s.push_str(
        "/// (proto 文件名, FileDescriptorProto 序列化字节)：reflection 服务\n/// 按文件名查询时下发的描述符载荷。\n",
    );
    s.push_str("#[allow(dead_code, clippy::all)]\npub static POTATO_FILE_DESCRIPTORS: &[(&str, &[u8])] = &[\n");
    for d in descriptors {
        s.push_str(&format!("    ({:?}, &[", d.name));
        for (i, b) in d.encoded.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            if i % 20 == 19 {
                s.push_str("\n        ");
            }
            s.push_str(&format!("0x{b:02x}"));
        }
        s.push_str("]),\n");
    }
    s.push_str("];\n\n");

    s.push_str(
        "/// (proto 文件名, 非 well-known import 依赖列表)：file_by_filename\n/// 响应按「传递依赖在前」闭包拼装的去重边。\n",
    );
    s.push_str("#[allow(dead_code)]\npub static POTATO_FILE_DEPENDENCIES: &[(&str, &[&str])] = &[\n");
    for d in descriptors {
        let deps: Vec<String> = d.deps.iter().map(|x| format!("{x:?}")).collect();
        s.push_str(&format!("    ({:?}, &[{}]),\n", d.name, deps.join(", ")));
    }
    s.push_str("];\n\n");

    s.push_str(
        "/// (符号全名, 所属文件名)：file_containing_symbol 的精确路由表\n/// （message/enum/service；字段级符号不入表）。\n",
    );
    s.push_str("#[allow(dead_code)]\npub static POTATO_SYMBOL_FILES: &[(&str, &str)] = &[\n");
    for d in descriptors {
        for sym in &d.symbols {
            s.push_str(&format!("    ({sym:?}, {:?}),\n", d.name));
        }
    }
    s.push_str("];\n");
    s
}
