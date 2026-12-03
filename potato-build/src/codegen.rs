//! 代码生成：消息 struct（proto 编解码 + canonical JSON + serde）、枚举、
//! oneof 枚举与 mod 树组装。服务 trait 与客户端生成见 [`crate::service`]。
//!
//! 约定：所有“值表达式”参数统一为**引用形态**（`v` / `it` / `k` 等，
//! 类型 `&T`）；wire 辅助内部自行适配（trait 方法直传，值函数加 `*`）。

use crate::ast::{Prim, WkKind};
use crate::resolve::{FKind, FieldGen, FlatEnum, Model};

// ---------- 标量辅助 ----------

/// rust 标量类型。
pub fn prim_rust(p: Prim) -> &'static str {
    match p {
        Prim::Double => "f64",
        Prim::Float => "f32",
        Prim::Int32 | Prim::SInt32 | Prim::SFixed32 => "i32",
        Prim::Int64 | Prim::SInt64 | Prim::SFixed64 => "i64",
        Prim::UInt32 | Prim::Fixed32 => "u32",
        Prim::UInt64 | Prim::Fixed64 => "u64",
        Prim::Bool => "bool",
        Prim::Str => "::std::string::String",
        Prim::Bytes => "::std::vec::Vec<u8>",
    }
}

/// wire 常量（生成代码里以 ::potato::grpc:: 前缀使用）。
pub fn prim_wire(p: Prim) -> &'static str {
    match p {
        Prim::Int32 | Prim::Int64 | Prim::UInt32 | Prim::UInt64 | Prim::SInt32 | Prim::SInt64
        | Prim::Bool => "::potato::grpc::wire::WIRE_VARINT",
        Prim::Fixed32 | Prim::SFixed32 | Prim::Float => "::potato::grpc::wire::WIRE_FIXED32",
        Prim::Fixed64 | Prim::SFixed64 | Prim::Double => "::potato::grpc::wire::WIRE_FIXED64",
        Prim::Str | Prim::Bytes => "::potato::grpc::wire::WIRE_LEN",
    }
}

pub fn prim_packable(p: Prim) -> bool {
    !matches!(p, Prim::Str | Prim::Bytes)
}

/// 裸编码语句表达式（var 引用形态；LEN 型自带长度前缀）。
pub fn prim_enc(p: Prim, v: &str, buf: &str) -> String {
    match p {
        Prim::SInt32 => format!("::potato::grpc::wire::put_sint32({buf}, *{v})"),
        Prim::SInt64 => format!("::potato::grpc::wire::put_sint64({buf}, *{v})"),
        Prim::Fixed32 => format!("::potato::grpc::wire::put_fixed32({buf}, *{v})"),
        Prim::Fixed64 => format!("::potato::grpc::wire::put_fixed64({buf}, *{v})"),
        Prim::SFixed32 => format!("::potato::grpc::wire::put_sfixed32({buf}, *{v})"),
        Prim::SFixed64 => format!("::potato::grpc::wire::put_sfixed64({buf}, *{v})"),
        Prim::Float => format!("::potato::grpc::wire::put_f32({buf}, *{v})"),
        Prim::Double => format!("::potato::grpc::wire::put_f64({buf}, *{v})"),
        _ => format!(
            "<{} as ::potato::grpc::wire::PrimitiveWire>::prim_encode({v}, {buf})",
            prim_rust(p)
        ),
    }
}

/// 裸解码表达式（LEN 型自带长度前缀读取），Result<T, DecodeError>。
pub fn prim_dec(p: Prim, buf: &str) -> String {
    match p {
        Prim::SInt32 => format!("::potato::grpc::wire::get_sint32({buf})"),
        Prim::SInt64 => format!("::potato::grpc::wire::get_sint64({buf})"),
        Prim::Fixed32 => format!("::potato::grpc::wire::get_fixed32({buf})"),
        Prim::Fixed64 => format!("::potato::grpc::wire::get_fixed64({buf})"),
        Prim::SFixed32 => format!("::potato::grpc::wire::get_sfixed32({buf})"),
        Prim::SFixed64 => format!("::potato::grpc::wire::get_sfixed64({buf})"),
        Prim::Float => format!("::potato::grpc::wire::get_f32({buf})"),
        Prim::Double => format!("::potato::grpc::wire::get_f64({buf})"),
        _ => format!(
            "<{} as ::potato::grpc::wire::PrimitiveWire>::prim_decode({buf})",
            prim_rust(p)
        ),
    }
}

/// 裸长度表达式（var 引用形态；LEN 型自带前缀字节）。
pub fn prim_len(p: Prim, v: &str) -> String {
    match p {
        Prim::SInt32 => format!("::potato::grpc::wire::zigzag32_len(*{v})"),
        Prim::SInt64 => format!("::potato::grpc::wire::zigzag64_len(*{v})"),
        Prim::Fixed32 | Prim::SFixed32 | Prim::Float => "4".to_string(),
        Prim::Fixed64 | Prim::SFixed64 | Prim::Double => "8".to_string(),
        _ => format!(
            "<{} as ::potato::grpc::wire::PrimitiveWire>::prim_encoded_len({v})",
            prim_rust(p)
        ),
    }
}

/// well-known 映射类型（Wrapper 为 Option<prim>，字段层不 double wrap）。
pub fn wk_rust_ty(w: WkKind) -> String {
    match w {
        WkKind::Timestamp => "::std::time::SystemTime".to_string(),
        WkKind::Duration => "::std::time::Duration".to_string(),
        WkKind::Empty => "()".to_string(),
        WkKind::FieldMask => "::std::string::String".to_string(),
        WkKind::Any => "::potato::grpc::Any".to_string(),
        WkKind::Struct => {
            "::potato::serde_json::Map<::std::string::String, ::potato::serde_json::Value>".to_string()
        }
        WkKind::Value => "::potato::serde_json::Value".to_string(),
        WkKind::ListValue => "::std::vec::Vec<::potato::serde_json::Value>".to_string(),
        WkKind::Wrapper(p) => format!("::std::option::Option<{}>", prim_rust(p)),
    }
}

/// JSON 编码（标量 -> Value 表达式；64 位整数为 canonical 字符串形态）。
pub fn json_enc_prim(p: Prim, v: &str) -> String {
    match p {
        Prim::Int64 | Prim::SInt64 | Prim::SFixed64 | Prim::Fixed64 | Prim::UInt64 => {
            format!("::potato::serde_json::Value::String({v}.to_string())")
        }
        Prim::Float => format!("::potato::grpc::json_f32(*{v})"),
        Prim::Double => format!("::potato::grpc::json_f64(*{v})"),
        Prim::Bool => format!("::potato::serde_json::Value::Bool(*{v})"),
        Prim::Str => format!("::potato::serde_json::Value::String({v}.to_string())"),
        Prim::Bytes => format!("::potato::serde_json::Value::String(::potato::grpc::base64_encode({v}))"),
        _ => format!("::potato::serde_json::Value::from(*{v})"),
    }
}

/// JSON 解码（Value 引用 -> Result<T, String>，可 `?`）。
pub fn json_dec_prim(p: Prim, v: &str) -> String {
    match p {
        Prim::Int32 | Prim::SInt32 | Prim::SFixed32 => format!("::potato::grpc::json_i32({v})?"),
        Prim::Int64 | Prim::SInt64 | Prim::SFixed64 => format!("::potato::grpc::json_i64({v})?"),
        Prim::UInt32 | Prim::Fixed32 => format!("::potato::grpc::json_u32({v})?"),
        Prim::UInt64 | Prim::Fixed64 => format!("::potato::grpc::json_u64({v})?"),
        Prim::Float => format!(
            "::potato::grpc::parse_json_f32({v}).ok_or_else(|| \"expected float\".to_string())?"
        ),
        Prim::Double => format!(
            "::potato::grpc::parse_json_f64({v}).ok_or_else(|| \"expected double\".to_string())?"
        ),
        Prim::Bool => format!("{v}.as_bool().ok_or_else(|| \"expected bool\".to_string())?"),
        Prim::Str => format!(
            "{v}.as_str().ok_or_else(|| \"expected string\".to_string())?.to_string()"
        ),
        Prim::Bytes => format!(
            "::potato::grpc::base64_decode({v}.as_str().ok_or_else(|| \"expected base64 string\".to_string())?).ok_or_else(|| \"invalid base64\".to_string())?"
        ),
    }
}

/// map key 的 JSON 解码（serde_json::Map 的 key: String -> Result<K, String>；
/// proto JSON 规范：数值/布尔 key 均序列化为字符串形态）。
fn json_dec_map_key(k: Prim, v: &str) -> String {
    match k {
        Prim::Bool => format!("{v}.parse::<bool>().map_err(|_| \"expected bool key\".to_string())?"),
        Prim::Str => format!("{v}.to_string()"),
        Prim::Int32 | Prim::SInt32 => format!(
            "{v}.parse::<i32>().map_err(|_| \"expected int32 key\".to_string())?"
        ),
        Prim::SFixed32 => format!(
            "{v}.parse::<i32>().map_err(|_| \"expected sfixed32 key\".to_string())?"
        ),
        Prim::Int64 | Prim::SInt64 => format!(
            "{v}.parse::<i64>().map_err(|_| \"expected int64 key\".to_string())?"
        ),
        Prim::SFixed64 => format!(
            "{v}.parse::<i64>().map_err(|_| \"expected sfixed64 key\".to_string())?"
        ),
        Prim::UInt32 | Prim::Fixed32 => format!(
            "{v}.parse::<u32>().map_err(|_| \"expected uint32 key\".to_string())?"
        ),
        Prim::UInt64 | Prim::Fixed64 => format!(
            "{v}.parse::<u64>().map_err(|_| \"expected uint64 key\".to_string())?"
        ),
        _ => unreachable!("map key double/float rejected at parse"),
    }
}

/// 相对路径：from（引用处 mod 链）到 to_scope + name。
pub fn rel_path(from: &[String], to_scope: &[String], name: &str) -> String {
    let common = from.iter().zip(to_scope.iter()).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec!["super"; from.len() - common];
    for seg in &to_scope[common..] {
        parts.push(seg);
    }
    parts.push(name);
    parts.join("::")
}

/// 切出 length-delimited 负载的语句块（产出 `sub: &[u8]`，buf 前移）。
fn cut_ld_stmt() -> &'static str {
    "let n = ::potato::grpc::wire::get_uvarint(buf)? as usize;\n                    if n > buf.len() { return ::std::result::Result::Err(::potato::grpc::DecodeError::unexpected_eof()); }\n                    let mut sub = &buf[..n];\n                    *buf = &buf[n..];\n"
}

// ---------- 生成器主体 ----------

pub struct Gen<'a> {
    pub model: &'a Model,
}

impl<'a> Gen<'a> {
    pub fn new(model: &'a Model) -> Self {
        Gen { model }
    }

    pub fn msg_path(&self, from: &[String], t: usize) -> String {
        let m = &self.model.messages[t];
        rel_path(from, &m.rust_scope, &m.name)
    }

    pub fn enum_path(&self, from: &[String], t: usize) -> String {
        let e = &self.model.enums[t];
        rel_path(from, &e.rust_scope, &e.name)
    }

    /// 单值类型（Option 内层；消息带 Box）。
    pub fn singular_kind_ty(&self, from: &[String], kind: &FKind) -> String {
        match kind {
            FKind::Scalar(p) => prim_rust(*p).to_string(),
            FKind::Msg(t) => {
                let p = self.msg_path(from, *t);
                if self.model.boxed[*t] {
                    format!("::std::boxed::Box<{p}>")
                } else {
                    p
                }
            }
            FKind::Enum(t) => self.enum_path(from, *t),
            FKind::Wk(w) => wk_rust_ty(*w),
        }
    }

    /// 裸类型（无 Option/Box：剥壳参数与 map value）。
    pub fn bare_kind_ty(&self, from: &[String], kind: &FKind) -> String {
        match kind {
            FKind::Msg(t) => self.msg_path(from, *t),
            other => self.singular_kind_ty(from, other),
        }
    }

    /// 字段完整类型（外壳按 map/repeated/Option）。
    pub fn field_ty(&self, from: &[String], f: &FieldGen) -> String {
        if let Some((k, v)) = &f.map {
            return format!(
                "::std::collections::HashMap<{}, {}>",
                prim_rust(*k),
                self.bare_kind_ty(from, v)
            );
        }
        if f.repeated {
            // Vec 自带堆间接，元素不带 Box
            return format!("::std::vec::Vec<{}>", self.bare_kind_ty(from, &f.kind));
        }
        match &f.kind {
            FKind::Wk(WkKind::Wrapper(p)) => format!("::std::option::Option<{}>", prim_rust(*p)),
            other => format!("::std::option::Option<{}>", self.singular_kind_ty(from, other)),
        }
    }

    // ===== 值三件套（var 引用形态）=====

    /// tag 之后的 payload 编码语句。
    fn val_enc_stmt(&self, scope: &[String], kind: &FKind, var: &str) -> String {
        match kind {
            FKind::Scalar(p) => prim_enc(*p, var, "buf"),
            FKind::Enum(t) => format!(
                "::potato::grpc::wire::put_uvarint(buf, {}::to_wire(*{var}) as u64)",
                self.enum_path(scope, *t)
            ),
            FKind::Msg(t) => format!(
                "::potato::grpc::wire::put_uvarint(buf, {var}.encoded_len() as u64);\n                    {}::encode({var}, buf);",
                self.msg_path(scope, *t)
            ),
            // XxxValue 包装字段：映射本身即 Option（此处 var 已解包为 &prim），
            // 子消息编码 = 单字段 {1: value}，直接 prim 编码不走 WellKnown
            FKind::Wk(WkKind::Wrapper(p)) => format!(
                "::potato::grpc::wire::put_uvarint(buf, (::potato::grpc::wire::tag_len(1) + <{} as ::potato::grpc::wire::PrimitiveWire>::prim_encoded_len({var})) as u64);\n                    ::potato::grpc::wire::put_tag(buf, 1, {});\n                    {};",
                prim_rust(*p),
                prim_wire(*p),
                prim_enc(*p, var, "buf"),
            ),
            FKind::Wk(w) => {
                let ty = wk_rust_ty(*w);
                format!(
                    "::potato::grpc::wire::put_uvarint(buf, <{ty} as ::potato::grpc::WellKnown>::wb_encoded_len({var}) as u64);\n                    <{ty} as ::potato::grpc::WellKnown>::wb_encode({var}, buf);"
                )
            }
        }
    }

    /// payload 长度表达式。
    fn val_len_expr(&self, scope: &[String], kind: &FKind, var: &str) -> String {
        match kind {
            FKind::Scalar(p) => prim_len(*p, var),
            FKind::Enum(t) => format!(
                "::potato::grpc::wire::uvarint_len({}::to_wire(*{var}) as u64)",
                self.enum_path(scope, *t)
            ),
            FKind::Msg(_) => format!(
                "::potato::grpc::wire::uvarint_len({var}.encoded_len() as u64) + {var}.encoded_len()"
            ),
            FKind::Wk(WkKind::Wrapper(p)) => format!(
                "::potato::grpc::wire::tag_len(1) + <{} as ::potato::grpc::wire::PrimitiveWire>::prim_encoded_len({var})",
                prim_rust(*p)
            ),
            FKind::Wk(w) => {
                let ty = wk_rust_ty(*w);
                format!("<{ty} as ::potato::grpc::WellKnown>::wb_encoded_len({var})")
            }
        }
    }

    /// 标量/枚举/WK 的解码表达式（buf: &mut &[u8]）。
    fn val_dec_expr(&self, scope: &[String], kind: &FKind, buf: &str) -> String {
        match kind {
            FKind::Scalar(p) => prim_dec(*p, buf),
            FKind::Enum(t) => format!(
                "{}::from_wire(::potato::grpc::wire::get_uvarint({buf})? as u32 as i32)",
                self.enum_path(scope, *t)
            ),
            FKind::Msg(_) => unreachable!("msg decode handled by caller"),
            FKind::Wk(w) => {
                let ty = wk_rust_ty(*w);
                format!("<{ty} as ::potato::grpc::WellKnown>::wb_decode({buf}, depth)?")
            }
        }
    }

    fn map_value_default(&self, scope: &[String], v: &FKind) -> String {
        match v {
            FKind::Scalar(p) => format!("<{} as ::std::default::Default>::default()", prim_rust(*p)),
            FKind::Enum(t) => format!("{}::from_wire(0)", self.enum_path(scope, *t)),
            FKind::Msg(t) => format!("{}::default()", self.msg_path(scope, *t)),
            FKind::Wk(w) => format!("<{} as ::std::default::Default>::default()", wk_rust_ty(*w)),
        }
    }

    // ===== JSON =====

    /// 裸 kind（值）-> Value 表达式（var 引用形态）。
    fn json_enc_kind(&self, scope: &[String], kind: &FKind, var: &str) -> String {
        match kind {
            FKind::Scalar(p) => json_enc_prim(*p, var),
            // Wrapper 字段 JSON 即底层值形态（proto JSON 规范）
            FKind::Wk(WkKind::Wrapper(p)) => json_enc_prim(*p, var),
            FKind::Msg(t) => format!("{}::to_json({var})", self.msg_path(scope, *t)),
            // enum 为 Copy，to_json 按值收 self，调用处解引用
            FKind::Enum(t) => format!("{}::to_json(*{var})", self.enum_path(scope, *t)),
            FKind::Wk(w) => {
                let ty = wk_rust_ty(*w);
                format!("<{ty} as ::potato::grpc::WellKnown>::wb_to_json({var})")
            }
        }
    }

    /// Value 引用 -> 裸 kind 的 Result 表达式（`?`）。
    fn json_dec_kind(&self, scope: &[String], kind: &FKind, var: &str) -> String {
        match kind {
            FKind::Scalar(p) => json_dec_prim(*p, var),
            FKind::Msg(t) => format!("{}::from_json({var})?", self.msg_path(scope, *t)),
            FKind::Enum(t) => format!("{}::from_json({var})?", self.enum_path(scope, *t)),
            FKind::Wk(w) => {
                let ty = wk_rust_ty(*w);
                format!("<{ty} as ::potato::grpc::WellKnown>::wb_from_json({var})?")
            }
        }
    }

    /// 字段值 -> Value（含 map/repeated 外壳展开；var 引用形态，可为
    /// `&self.f` 带前缀 & 的表达式，故整体加括号防 & 污染方法链）。
    fn json_enc_plain(&self, scope: &[String], f: &FieldGen, var: &str) -> String {
        if let Some((_, v)) = &f.map {
            return format!(
                // proto JSON 规范：非字符串 key（整数/布尔）序列化为字符串形态
                "::potato::serde_json::Value::Object(({var}).iter().map(|(k, val)| (k.to_string(), {})).collect())",
                self.json_enc_kind(scope, v, "val"),
            );
        }
        if f.repeated {
            return format!(
                "::potato::serde_json::Value::Array(({var}).iter().map(|it| {}).collect())",
                self.json_enc_kind(scope, &f.kind, "it"),
            );
        }
        self.json_enc_kind(scope, &f.kind, var)
    }

    /// Value 引用 -> 字段整体值（含外壳；可直接 `= {expr};`）。
    fn json_dec_field(&self, scope: &[String], f: &FieldGen, var: &str) -> String {
        if let Some((k, v)) = &f.map {
            return format!(
                "{{ let mut m = ::std::collections::HashMap::new();\n                let obj = {var}.as_object().ok_or_else(|| \"expected JSON object\".to_string())?;\n                for (k, vv) in obj {{ m.insert({}, {}); }}\n                m }}",
                json_dec_map_key(*k, "k"),
                self.json_dec_kind(scope, v, "vv"),
            );
        }
        if f.repeated {
            return format!(
                "{{ let arr = {var}.as_array().ok_or_else(|| \"expected JSON array\".to_string())?;\n                let mut out = ::std::vec::Vec::with_capacity(arr.len());\n                for it in arr {{ out.push({}); }}\n                out }}",
                self.json_dec_kind(scope, &f.kind, "it"),
            );
        }
        match &f.kind {
            // Wrapper：映射本身是 Option（值即 wb_from_json 结果）
            FKind::Wk(WkKind::Wrapper(w)) => {
                let ty = format!("::std::option::Option<{}>", prim_rust(*w));
                format!("<{ty} as ::potato::grpc::WellKnown>::wb_from_json({var})?")
            }
            FKind::Msg(t) if self.model.boxed[*t] => {
                let inner = self.json_dec_kind(scope, &f.kind, var);
                format!("::std::option::Option::Some(::std::boxed::Box::new({inner}))")
            }
            other => format!("::std::option::Option::Some({})", self.json_dec_kind(scope, other, var)),
        }
    }

    // ===== 消息 =====

    pub fn gen_message(&self, idx: usize) -> String {
        let m = &self.model.messages[idx];
        let mut s = String::new();
        s.push_str(&format!("/// proto message `{}`\n", m.proto_full.join(".")));
        s.push_str("#[derive(Clone, Debug, Default, PartialEq)]\n");
        s.push_str(&format!("pub struct {} {{\n", m.name));
        for f in &m.fields {
            if f.oneof_index.is_some() {
                continue;
            }
            s.push_str(&format!("    pub {}: {},\n", f.name, self.field_ty(&m.rust_scope, f)));
        }
        for o in &m.oneofs {
            s.push_str(&format!(
                "    pub {}: ::std::option::Option<{}>,\n",
                o.param_name, o.name
            ));
        }
        s.push_str("}\n\n");

        for oi in 0..m.oneofs.len() {
            s.push_str(&self.gen_oneof_enum(idx, oi));
        }
        s.push_str(&self.gen_message_impl(idx));
        s
    }

    fn gen_oneof_enum(&self, idx: usize, oi: usize) -> String {
        let m = &self.model.messages[idx];
        let oneof = &m.oneofs[oi];
        let fields: Vec<&FieldGen> =
            m.fields.iter().filter(|f| f.oneof_index == Some(oi)).collect();
        let scope = &m.rust_scope;

        let mut s = String::new();
        s.push_str("/// proto oneof 成员枚举（JSON 拍平为单字段对象形态）\n");
        s.push_str("#[derive(Clone, Debug, PartialEq)]\n");
        s.push_str(&format!("pub enum {} {{\n", oneof.name));
        for f in &fields {
            let variant = crate::resolve::pascal(&f.proto_name);
            let ty = match &f.kind {
                // oneof 变体内消息一律 Box 断环
                FKind::Msg(t) => format!("::std::boxed::Box<{}>", self.msg_path(scope, *t)),
                // XxxValue 包装成员：变体载荷持裸 prim（包装 Option 在变体边界
                // 解掉，与标量成员裸载荷一致——编码臂以 &prim 直编，解码臂补
                // Some 包回；否则编码/长度/JSON 臂拿到 &Option<prim> 与裸 prim
                // 表达式类型不符，生成代码无法编译）
                FKind::Wk(WkKind::Wrapper(p)) => prim_rust(*p).to_string(),
                other => self.singular_kind_ty(scope, other),
            };
            s.push_str(&format!("    {variant}({ty}),\n"));
        }
        s.push_str("}\n\n");

        let mut to_arms = String::new();
        let mut from_arms = String::new();
        let mut names = String::new();
        for f in &fields {
            let variant = crate::resolve::pascal(&f.proto_name);
            to_arms.push_str(&format!(
                "            Self::{variant}(v) => {{\n                let mut obj = ::potato::serde_json::Map::new();\n                obj.insert({pn:?}.to_string(), {expr});\n                ::potato::serde_json::Value::Object(obj)\n            }}\n",
                pn = f.proto_name,
                expr = self.json_enc_kind(scope, &f.kind, "v"),
            ));
            from_arms.push_str(&format!(
                "                    {pn:?} => ::std::result::Result::Ok(Self::{variant}({expr})),\n",
                pn = f.proto_name,
                expr = {
                    // 变体值消息为 Box；XxxValue 包装成员变体载荷为裸 prim，
                    // wb_from_json 产 Option<prim>（proto3 包装内无 presence，
                    // 缺省即零值），解包落裸 prim
                    if matches!(f.kind, FKind::Msg(_)) {
                        format!(
                            "::std::boxed::Box::new({})",
                            self.json_dec_kind(scope, &f.kind, "fv")
                        )
                    } else if matches!(f.kind, FKind::Wk(WkKind::Wrapper(_))) {
                        format!(
                            "{}.unwrap_or_default()",
                            self.json_dec_kind(scope, &f.kind, "fv")
                        )
                    } else {
                        self.json_dec_kind(scope, &f.kind, "fv")
                    }
                },
            ));
            names.push_str(&format!("{:?} | ", f.proto_name));
        }

        s.push_str(&format!(
            "impl {name} {{\n\
             \x20   pub fn to_json(&self) -> ::potato::serde_json::Value {{\n\
             \x20       match self {{\n{to_arms}\
             \x20       }}\n\
             \x20   }}\n\n\
             \x20   pub fn from_json(v: &::potato::serde_json::Value) -> ::std::result::Result<Self, ::std::string::String> {{\n\
             \x20       let obj = v.as_object().ok_or_else(|| \"expected JSON object\".to_string())?;\n\
             \x20       match obj.into_iter().next() {{\n\
             \x20           Some((k, fv)) => match k.as_str() {{\n{from_arms}\
             \x20               _ => ::std::result::Result::Err(\"unknown oneof member\".to_string()),\n\
             \x20           }},\n\
             \x20           None => ::std::result::Result::Err(\"empty oneof object\".to_string()),\n\
             \x20       }}\n\
             \x20   }}\n\
             }}\n\n\
             impl ::potato::serde::Serialize for {name} {{\n\
             \x20   fn serialize<S: ::potato::serde::Serializer>(&self, serializer: S) -> ::std::result::Result<S::Ok, S::Error> {{\n\
             \x20       ::potato::serde_json::Value::serialize(&self.to_json(), serializer)\n\
             \x20   }}\n\
             }}\n\n\
             impl<'de> ::potato::serde::Deserialize<'de> for {name} {{\n\
             \x20   fn deserialize<D: ::potato::serde::Deserializer<'de>>(deserializer: D) -> ::std::result::Result<Self, D::Error> {{\n\
             \x20       let v = <::potato::serde_json::Value as ::potato::serde::Deserialize<'de>>::deserialize(deserializer)?;\n\
             \x20       Self::from_json(&v).map_err(::potato::serde::de::Error::custom)\n\
             \x20   }}\n\
             }}\n\n",
            name = oneof.name,
            to_arms = to_arms,
            from_arms = from_arms,
        ));
        s
    }

    fn gen_message_impl(&self, idx: usize) -> String {
        let m = &self.model.messages[idx];
        let scope = &m.rust_scope;
        let plain: Vec<&FieldGen> = m.fields.iter().filter(|f| f.oneof_index.is_none()).collect();
        let oneof_groups: Vec<(&crate::resolve::OneofGen, Vec<&FieldGen>)> = m
            .oneofs
            .iter()
            .enumerate()
            .map(|(oi, o)| (o, m.fields.iter().filter(|f| f.oneof_index == Some(oi)).collect()))
            .collect();

        let mut s = String::new();
        s.push_str(&format!("impl {} {{\n", m.name));

        // encode（父消息嵌套编码同样调用本方法，不另设字段级编码入口）
        s.push_str("    /// proto 二进制编码（payload 直写缓冲）\n    pub fn encode(&self, buf: &mut ::std::vec::Vec<u8>) {\n");
        for f in &plain {
            s.push_str(&self.gen_encode_field(scope, f));
        }
        for (o, group) in &oneof_groups {
            s.push_str(&self.gen_encode_oneof(scope, group, &o.name, &o.param_name));
        }
        s.push_str("    }\n\n");

        // encoded_len
        s.push_str("    pub fn encoded_len(&self) -> usize {\n        let mut n = 0usize;\n");
        for f in &plain {
            s.push_str(&self.gen_len_field(scope, f));
        }
        for (o, group) in &oneof_groups {
            s.push_str(&self.gen_len_oneof(scope, group, &o.name, &o.param_name));
        }
        s.push_str("        n\n    }\n\n");

        // decode / merge_fields
        s.push_str(
            "    /// proto 二进制解码（未知字段跳过；同字段重复出现按 merge 语义）\n    pub fn decode(buf: &[u8]) -> ::std::result::Result<Self, ::potato::grpc::DecodeError> {\n        let mut msg = Self::default();\n        let mut slice = buf;\n        msg.merge_fields(&mut slice, ::potato::grpc::wire::MAX_RECURSION_DEPTH)?;\n        ::std::result::Result::Ok(msg)\n    }\n\n",
        );
        s.push_str(
            "    pub(crate) fn merge_fields(&mut self, buf: &mut &[u8], depth: u8) -> ::std::result::Result<(), ::potato::grpc::DecodeError> {\n        while !buf.is_empty() {\n            let (field, wire) = ::potato::grpc::wire::get_tag(buf)?;\n            match (field, wire) {\n",
        );
        for f in &plain {
            s.push_str(&self.gen_merge_field(scope, f));
        }
        for (o, group) in &oneof_groups {
            for f in group {
                s.push_str(&self.gen_merge_oneof_field(scope, f, &o.name, &o.param_name));
            }
        }
        s.push_str(
            "                _ => ::potato::grpc::wire::skip_field(buf, wire, depth)?,\n            }\n        }\n        ::std::result::Result::Ok(())\n    }\n",
        );

        // json
        s.push_str(&self.gen_json_methods(scope, &plain, &oneof_groups));
        s.push_str("}\n\n");

        // serde
        s.push_str(&format!(
            "impl ::potato::serde::Serialize for {n} {{\n    fn serialize<S: ::potato::serde::Serializer>(&self, serializer: S) -> ::std::result::Result<S::Ok, S::Error> {{\n        ::potato::serde_json::Value::serialize(&self.to_json(), serializer)\n    }}\n}}\n\nimpl<'de> ::potato::serde::Deserialize<'de> for {n} {{\n    fn deserialize<D: ::potato::serde::Deserializer<'de>>(deserializer: D) -> ::std::result::Result<Self, D::Error> {{\n        let v = <::potato::serde_json::Value as ::potato::serde::Deserialize<'de>>::deserialize(deserializer)?;\n        Self::from_json(&v).map_err(::potato::serde::de::Error::custom)\n    }}\n}}\n\n",
            n = m.name,
        ));
        s
    }

    // ---- encode 片段 ----

    fn gen_encode_field(&self, scope: &[String], f: &FieldGen) -> String {
        let n = f.number;
        let acc = format!("&self.{}", f.name);
        let mut s = String::new();
        if let Some((k, v)) = &f.map {
            let entry_len = format!(
                "::potato::grpc::wire::tag_len(1) + {} + ::potato::grpc::wire::tag_len(2) + {}",
                prim_len(*k, "k"),
                self.val_len_expr(scope, v, "val"),
            );
            let val_wire = match v {
                FKind::Msg(_) | FKind::Wk(_) => "::potato::grpc::wire::WIRE_LEN",
                FKind::Enum(_) => "::potato::grpc::wire::WIRE_VARINT",
                FKind::Scalar(p) => prim_wire(*p),
            };
            s.push_str(&format!(
                "        for (k, val) in ({acc}).iter() {{\n            ::potato::grpc::wire::put_tag(buf, {n}, ::potato::grpc::wire::WIRE_LEN);\n            let entry_len = {entry_len};\n            ::potato::grpc::wire::put_uvarint(buf, entry_len as u64);\n            ::potato::grpc::wire::put_tag(buf, 1, {});\n            {};\n            ::potato::grpc::wire::put_tag(buf, 2, {val_wire});\n            {}\n        }}\n",
                prim_wire(*k),
                prim_enc(*k, "k", "buf"),
                self.val_enc_stmt(scope, v, "val"),
            ));
            return s;
        }
        if f.repeated {
            match &f.kind {
                FKind::Scalar(p) if prim_packable(*p) => {
                    s.push_str(&format!(
                        "        if !({acc}).is_empty() {{\n            ::potato::grpc::wire::put_tag(buf, {n}, ::potato::grpc::wire::WIRE_LEN);\n            let payload: usize = ({acc}).iter().map(|it| {}).sum();\n            ::potato::grpc::wire::put_uvarint(buf, payload as u64);\n            for it in ({acc}) {{ {} }}\n        }}\n",
                        prim_len(*p, "it"),
                        prim_enc(*p, "it", "buf"),
                    ));
                }
                FKind::Scalar(_) => {
                    // string/bytes 不可 packed：逐项 tag + 裸编码（自带 len 前缀）
                    if let FKind::Scalar(p) = &f.kind {
                        s.push_str(&format!(
                            "        for it in ({acc}) {{\n            ::potato::grpc::wire::put_tag(buf, {n}, ::potato::grpc::wire::WIRE_LEN);\n            {}\n        }}\n",
                            prim_enc(*p, "it", "buf"),
                        ));
                    }
                }
                other => {
                    let wire = match other {
                        FKind::Enum(_) => "::potato::grpc::wire::WIRE_VARINT",
                        _ => "::potato::grpc::wire::WIRE_LEN",
                    };
                    s.push_str(&format!(
                        "        for it in ({acc}) {{\n            ::potato::grpc::wire::put_tag(buf, {n}, {wire});\n            {}\n        }}\n",
                        self.val_enc_stmt(scope, &f.kind, "it"),
                    ));
                }
            }
            return s;
        }
        // 单值 Option
        match &f.kind {
            FKind::Scalar(p) => {
                s.push_str(&format!(
                    "        if let Some(v) = {acc} {{\n            ::potato::grpc::wire::put_tag(buf, {n}, {});\n            {}\n        }}\n",
                    prim_wire(*p),
                    prim_enc(*p, "v", "buf"),
                ));
            }
            other => {
                let wire = match other {
                    FKind::Msg(_) | FKind::Wk(_) => "::potato::grpc::wire::WIRE_LEN",
                    FKind::Enum(_) => "::potato::grpc::wire::WIRE_VARINT",
                    FKind::Scalar(_) => unreachable!(),
                };
                s.push_str(&format!(
                    "        if let Some(v) = {acc} {{\n            ::potato::grpc::wire::put_tag(buf, {n}, {wire});\n            {}\n        }}\n",
                    self.val_enc_stmt(scope, other, "v"),
                ));
            }
        }
        s
    }

    fn gen_encode_oneof(
        &self,
        scope: &[String],
        fields: &[&FieldGen],
        enum_name: &str,
        param_name: &str,
    ) -> String {
        let mut arms = String::new();
        for f in fields {
            let variant = crate::resolve::pascal(&f.proto_name);
            let wire = match &f.kind {
                FKind::Msg(_) | FKind::Wk(_) => "::potato::grpc::wire::WIRE_LEN",
                FKind::Enum(_) => "::potato::grpc::wire::WIRE_VARINT",
                FKind::Scalar(p) => prim_wire(*p),
            };
            arms.push_str(&format!(
                "                {enum_name}::{variant}(v) => {{\n                    ::potato::grpc::wire::put_tag(buf, {}, {wire});\n                    {}\n                }}\n",
                f.number,
                self.val_enc_stmt(scope, &f.kind, "v"),
            ));
        }
        format!(
            "        if let Some(choice) = &self.{param} {{\n            match choice {{\n{arms}            }}\n        }}\n",
            param = param_name,
            arms = arms,
        )
    }

    // ---- encoded_len 片段 ----

    fn gen_len_field(&self, scope: &[String], f: &FieldGen) -> String {
        let n = f.number;
        let acc = format!("&self.{}", f.name);
        let mut s = String::new();
        if let Some((k, v)) = &f.map {
            let entry_len = format!(
                "::potato::grpc::wire::tag_len(1) + {} + ::potato::grpc::wire::tag_len(2) + {}",
                prim_len(*k, "k"),
                self.val_len_expr(scope, v, "val"),
            );
            s.push_str(&format!(
                "        for (k, val) in ({acc}).iter() {{\n            n += ::potato::grpc::wire::tag_len({n}) + ::potato::grpc::wire::ld_len({entry_len});\n        }}\n",
            ));
            return s;
        }
        if f.repeated {
            match &f.kind {
                FKind::Scalar(p) if prim_packable(*p) => {
                    s.push_str(&format!(
                        "        if !({acc}).is_empty() {{\n            let payload: usize = ({acc}).iter().map(|it| {}).sum();\n            n += ::potato::grpc::wire::tag_len({n}) + ::potato::grpc::wire::ld_len(payload);\n        }}\n",
                        prim_len(*p, "it"),
                    ));
                }
                FKind::Scalar(p) => {
                    s.push_str(&format!(
                        "        for it in ({acc}) {{\n            n += ::potato::grpc::wire::tag_len({n}) + {};\n        }}\n",
                        prim_len(*p, "it"),
                    ));
                }
                _ => {
                    s.push_str(&format!(
                        "        for it in ({acc}) {{\n            n += ::potato::grpc::wire::tag_len({n}) + {};\n        }}\n",
                        self.val_len_expr(scope, &f.kind, "it"),
                    ));
                }
            }
            return s;
        }
        match &f.kind {
            FKind::Scalar(p) => {
                s.push_str(&format!(
                    "        if let Some(v) = {acc} {{\n            n += ::potato::grpc::wire::tag_len({n}) + {};\n        }}\n",
                    prim_len(*p, "v"),
                ));
            }
            other => {
                s.push_str(&format!(
                    "        if let Some(v) = {acc} {{\n            n += ::potato::grpc::wire::tag_len({n}) + {};\n        }}\n",
                    self.val_len_expr(scope, other, "v"),
                ));
            }
        }
        s
    }

    fn gen_len_oneof(
        &self,
        scope: &[String],
        fields: &[&FieldGen],
        enum_name: &str,
        param_name: &str,
    ) -> String {
        let mut arms = String::new();
        for f in fields {
            let variant = crate::resolve::pascal(&f.proto_name);
            arms.push_str(&format!(
                "                {enum_name}::{variant}(v) => n += ::potato::grpc::wire::tag_len({}) + {},\n",
                f.number,
                self.val_len_expr(scope, &f.kind, "v"),
            ));
        }
        format!(
            "        if let Some(choice) = &self.{param} {{\n            match choice {{\n{arms}            }}\n        }}\n",
            param = param_name,
            arms = arms,
        )
    }

    // ---- merge/decode 片段 ----

    fn gen_merge_field(&self, scope: &[String], f: &FieldGen) -> String {
        let n = f.number;
        let dst = format!("self.{}", f.name);
        let mut s = String::new();
        if let Some((k, v)) = &f.map {
            let val_dec = match v {
                FKind::Msg(t) => {
                    let mp = self.msg_path(scope, *t);
                    // entry 循环内 `sub` 已被载荷切片占用：在 sub 上再切 value 子消息
                    //（cut_ld_stmt 的 buf/sub 名在此上下文会与外层冲突，故不用）
                    format!(
                        "{{\n                        let n = ::potato::grpc::wire::get_uvarint(&mut sub)? as usize;\n                        if n > sub.len() {{ return ::std::result::Result::Err(::potato::grpc::DecodeError::unexpected_eof()); }}\n                        let mut vsub = &sub[..n];\n                        sub = &sub[n..];\n                        {mp}::decode(&mut vsub)?\n                    }}"
                    )
                }
                // 标量裸解码返回 Result 需 `?`；Enum from_wire 直接返回 Self；
                // Wk 自带 `?`
                FKind::Scalar(_) => format!("{}?", self.val_dec_expr(scope, v, "&mut sub")),
                other => self.val_dec_expr(scope, other, "&mut sub"),
            };
            s.push_str(&format!(
                "                ({n}, _) => {{\n                    {}\
                     \x20                   let mut k = <{} as ::std::default::Default>::default();\n\
                     \x20                   let mut val = {};\n\
                     \x20                   while !sub.is_empty() {{\n\
                     \x20                       let (f2, w2) = ::potato::grpc::wire::get_tag(&mut sub)?;\n\
                     \x20                       match f2 {{\n\
                     \x20                           1 => {{ k = {}?; }}\n\
                     \x20                           2 => {{ val = {val_dec}; }}\n\
                     \x20                           _ => ::potato::grpc::wire::skip_field(&mut sub, w2, depth)?,\n\
                     \x20                       }}\n\
                     \x20                   }}\n\
                     \x20                   {dst}.insert(k, val);\n\
                     \x20               }}\n",
                cut_ld_stmt(),
                prim_rust(*k),
                self.map_value_default(scope, v),
                prim_dec(*k, "&mut sub"),
            ));
            return s;
        }
        if f.repeated {
            match &f.kind {
                FKind::Scalar(p) if prim_packable(*p) => {
                    // packed（LEN 臂：长度前缀 + 连续裸值，proto3 默认）与
                    // unpacked（裸 wire 臂：逐项 tag）双臂并存，两种合法形态都收
                    s.push_str(&format!(
                        "                ({n}, ::potato::grpc::wire::WIRE_LEN) => {{\n                    {}\
                         \x20                   while !sub.is_empty() {{\n\
                         \x20                       let v = {}?;\n\
                         \x20                       {dst}.push(v);\n\
                         \x20                   }}\n\
                         \x20               }}\n",
                        cut_ld_stmt(),
                        prim_dec(*p, "&mut sub"),
                    ));
                    s.push_str(&format!(
                        "                ({n}, {}) => {{ let v = {}?; {dst}.push(v); }}\n",
                        prim_wire(*p),
                        prim_dec(*p, "buf"),
                    ));
                }
                FKind::Scalar(p) => {
                    // string/bytes 不可 packed：逐项 tag + 裸编码（自带 len 前缀）
                    s.push_str(&format!(
                        "                ({n}, _) => {{ let v = {}?; {dst}.push(v); }}\n",
                        prim_dec(*p, "buf"),
                    ));
                }
                FKind::Msg(t) => {
                    let mp = self.msg_path(scope, *t);
                    s.push_str(&format!(
                        "                ({n}, _) => {{\n                    {}\
                         \x20                   let it = {mp}::decode(sub)?;\n\
                         \x20                   {dst}.push(it);\n\
                         \x20               }}\n",
                        cut_ld_stmt(),
                    ));
                }
                FKind::Enum(_) => {
                    // proto3 repeated enum：prost 等发送端默认 packed（LEN 臂），
                    // unpacked（VARINT 臂）也合法，双臂并存
                    s.push_str(&format!(
                        "                ({n}, ::potato::grpc::wire::WIRE_VARINT) => {{ let v = {}; {dst}.push(v); }}\n",
                        self.val_dec_expr(scope, &f.kind, "buf"),
                    ));
                    s.push_str(&format!(
                        "                ({n}, ::potato::grpc::wire::WIRE_LEN) => {{\n                    {}\
                         \x20                   while !sub.is_empty() {{\n\
                         \x20                       let v = {};\n\
                         \x20                       {dst}.push(v);\n\
                         \x20                   }}\n\
                         \x20               }}\n",
                        cut_ld_stmt(),
                        self.val_dec_expr(scope, &f.kind, "&mut sub"),
                    ));
                }
                FKind::Wk(_) => {
                    s.push_str(&format!(
                        "                ({n}, _) => {{ let v = {}; {dst}.push(v); }}\n",
                        self.val_dec_expr(scope, &f.kind, "buf"),
                    ));
                }
            }
            return s;
        }
        // 单值
        match &f.kind {
            FKind::Scalar(p) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{ {dst} = ::std::option::Option::Some({}?); }}\n",
                    prim_dec(*p, "buf"),
                ));
            }
            FKind::Enum(_) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{ {dst} = ::std::option::Option::Some({}); }}\n",
                    self.val_dec_expr(scope, &f.kind, "buf"),
                ));
            }
            FKind::Msg(t) => {
                let mp = self.msg_path(scope, *t);
                let construct = if self.model.boxed[*t] {
                    format!("::std::option::Option::Some(::std::boxed::Box::new({mp}::decode(sub)?))")
                } else {
                    format!("::std::option::Option::Some({mp}::decode(sub)?)")
                };
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   if depth == 0 {{ return ::std::result::Result::Err(::potato::grpc::DecodeError::depth_exceeded()); }}\n\
                     \x20                   if {dst}.is_none() {{ {dst} = {construct}; }}\n\
                     \x20                   else {{ {dst}.as_mut().unwrap().merge_fields(&mut sub, depth - 1)?; }}\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                ));
            }
            FKind::Wk(WkKind::Wrapper(_)) => {
                // Wrapper 字段映射本身即 Option<T>（不双包），wb_decode 返回值直接赋
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   {dst} = {};\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                    self.val_dec_expr(scope, &f.kind, "&mut sub"),
                ));
            }
            FKind::Wk(_) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   {dst} = ::std::option::Option::Some({});\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                    self.val_dec_expr(scope, &f.kind, "&mut sub"),
                ));
            }
        }
        s
    }

    fn gen_merge_oneof_field(
        &self,
        scope: &[String],
        f: &FieldGen,
        enum_name: &str,
        param_name: &str,
    ) -> String {
        let n = f.number;
        let dst = format!("self.{param_name}");
        let variant = crate::resolve::pascal(&f.proto_name);
        let mut s = String::new();
        match &f.kind {
            FKind::Scalar(p) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{ {dst} = ::std::option::Option::Some({enum_name}::{variant}({}?)); }}\n",
                    prim_dec(*p, "buf"),
                ));
            }
            FKind::Enum(_) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{ {dst} = ::std::option::Option::Some({enum_name}::{variant}({})); }}\n",
                    self.val_dec_expr(scope, &f.kind, "buf"),
                ));
            }
            FKind::Msg(t) => {
                let mp = self.msg_path(scope, *t);
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   if depth == 0 {{ return ::std::result::Result::Err(::potato::grpc::DecodeError::depth_exceeded()); }}\n\
                     \x20                   {dst} = ::std::option::Option::Some({enum_name}::{variant}(::std::boxed::Box::new({mp}::decode(sub)?)));\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                ));
            }
            FKind::Wk(WkKind::Wrapper(_)) => {
                // 包装成员变体载荷为裸 prim：wb_decode 产 Option<prim>
                //（proto3 包装内无 presence，缺省即零值），解包落裸 prim
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   {dst} = ::std::option::Option::Some({enum_name}::{variant}({}.unwrap_or_default()));\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                    self.val_dec_expr(scope, &f.kind, "&mut sub"),
                ));
            }
            FKind::Wk(_) => {
                s.push_str(&format!(
                    "                ({n}, _) => {{\n                    {}\
                     \x20                   {dst} = ::std::option::Option::Some({enum_name}::{variant}({}));\n\
                     \x20               }}\n",
                    cut_ld_stmt(),
                    self.val_dec_expr(scope, &f.kind, "&mut sub"),
                ));
            }
        }
        s
    }

    // ---- json 片段 ----

    fn gen_json_methods(
        &self,
        scope: &[String],
        plain: &[&FieldGen],
        oneof_groups: &[(&crate::resolve::OneofGen, Vec<&FieldGen>)],
    ) -> String {
        let mut to_inserts = String::new();
        for f in plain {
            // repeated/map 字段非 Option（Vec/HashMap 即缺省空集合），直接整段插入
            if f.repeated || f.map.is_some() {
                to_inserts.push_str(&format!(
                    "        obj.insert({pn:?}.to_string(), {expr});\n",
                    pn = f.proto_name,
                    expr = self.json_enc_plain(scope, f, &format!("&self.{}", f.name)),
                ));
            } else {
                to_inserts.push_str(&format!(
                    "        if let Some(v) = &self.{f} {{\n            obj.insert({pn:?}.to_string(), {expr});\n        }}\n",
                    f = f.name,
                    pn = f.proto_name,
                    expr = self.json_enc_plain(scope, f, "v"),
                ));
            }
        }
        for (o, group) in oneof_groups {
            let mut arms = String::new();
            for f in group {
                let variant = crate::resolve::pascal(&f.proto_name);
                arms.push_str(&format!(
                    "                {en}::{variant}(v) => obj.insert({pn:?}.to_string(), {expr}),\n",
                    en = o.name,
                    variant = variant,
                    pn = f.proto_name,
                    expr = self.json_enc_kind(scope, &f.kind, "v"),
                ));
            }
            to_inserts.push_str(&format!(
                "        if let Some(choice) = &self.{param} {{\n            match choice {{\n{arms}                }};\n        }}\n",
                param = o.param_name,
                arms = arms,
            ));
        }

        let mut from_gets = String::new();
        for f in plain {
            from_gets.push_str(&format!(
                "        if let Some(fv) = obj.get({pn:?}) {{\n            msg.{f} = {expr};\n        }}\n",
                f = f.name,
                pn = f.proto_name,
                expr = self.json_dec_field(scope, f, "fv"),
            ));
        }
        for (o, group) in oneof_groups {
            let mut arms = String::new();
            for f in group {
                let variant = crate::resolve::pascal(&f.proto_name);
                let val = if matches!(f.kind, FKind::Msg(_)) {
                    format!(
                        "::std::boxed::Box::new({})",
                        self.json_dec_kind(scope, &f.kind, "fv")
                    )
                } else if matches!(f.kind, FKind::Wk(WkKind::Wrapper(_))) {
                    // 包装成员变体载荷为裸 prim：wb_from_json 产 Option<prim>
                    //（proto3 包装内无 presence，缺省即零值），解包落裸 prim
                    format!(
                        "{}.unwrap_or_default()",
                        self.json_dec_kind(scope, &f.kind, "fv")
                    )
                } else {
                    self.json_dec_kind(scope, &f.kind, "fv")
                };
                arms.push_str(&format!(
                    "                {pn:?} => {{ msg.{param} = ::std::option::Option::Some({en}::{variant}({val})); break; }}\n",
                    pn = f.proto_name,
                    param = o.param_name,
                    en = o.name,
                    variant = variant,
                    val = val,
                ));
            }
            from_gets.push_str(&format!(
                "        for (k, fv) in obj {{\n            match k.as_str() {{\n{arms}                _ => {{}}\n            }}\n        }}\n",
                arms = arms,
            ));
        }

        format!(
            "    /// canonical proto JSON（字段名 = proto 原名；64 位整数为字符串形态）\n    pub fn to_json(&self) -> ::potato::serde_json::Value {{\n        let mut obj = ::potato::serde_json::Map::new();\n{to_inserts}        ::potato::serde_json::Value::Object(obj)\n    }}\n\n    pub fn from_json(v: &::potato::serde_json::Value) -> ::std::result::Result<Self, ::std::string::String> {{\n        let obj = v.as_object().ok_or_else(|| \"expected JSON object\".to_string())?;\n        let mut msg = Self::default();\n{from_gets}        ::std::result::Result::Ok(msg)\n    }}\n",
        )
    }
}

// ---------- 枚举生成 ----------

impl<'a> Gen<'a> {
    pub fn gen_enum(&self, idx: usize) -> String {
        let e: &FlatEnum = &self.model.enums[idx];
        let mut s = String::new();
        s.push_str(&format!("/// proto enum `{}`\n", e.proto_full.join(".")));
        s.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\n#[repr(i32)]\n");
        s.push_str(&format!("pub enum {} {{\n", e.name));
        for (vname, num) in &e.values {
            let variant = crate::resolve::rust_type_name(vname);
            s.push_str(&format!("    {variant} = {num},\n"));
        }
        s.push_str("    /// 未知值透传（proto enum 开放集合）\n    Unknown(i32),\n}\n\n");

        let mut wire_from = String::new();
        let mut wire_to = String::new();
        let mut json_to = String::new();
        let mut json_from = String::new();
        for (vname, num) in &e.values {
            let variant = crate::resolve::rust_type_name(vname);
            wire_from.push_str(&format!("            {num} => Self::{variant},\n"));
            wire_to.push_str(&format!("            Self::{variant} => {num},\n"));
            json_to.push_str(&format!(
                "            Self::{variant} => ::potato::serde_json::Value::String({vname:?}.to_string()),\n"
            ));
            json_from.push_str(&format!(
                "                {vname:?} => ::std::result::Result::Ok(Self::{variant}),\n"
            ));
        }

        s.push_str(&format!(
            "impl {name} {{\n\
             \x20   /// wire 值 -> 枚举（未知值进 Unknown）\n\
             \x20   pub fn from_wire(v: i32) -> Self {{\n\
             \x20       match v {{\n{wire_from}\
             \x20           v => Self::Unknown(v),\n\
             \x20       }}\n\
             \x20   }}\n\n\
             \x20   pub fn to_wire(self) -> i32 {{\n\
             \x20       match self {{\n{wire_to}\
             \x20           Self::Unknown(v) => v,\n\
             \x20       }}\n\
             \x20   }}\n\n\
             \x20   pub fn to_json(self) -> ::potato::serde_json::Value {{\n\
             \x20       match self {{\n{json_to}\
             \x20           Self::Unknown(v) => ::potato::serde_json::Value::from(v),\n\
             \x20       }}\n\
             \x20   }}\n\n\
             \x20   pub fn from_json(v: &::potato::serde_json::Value) -> ::std::result::Result<Self, ::std::string::String> {{\n\
             \x20       if let Some(sv) = v.as_str() {{\n\
             \x20           return match sv {{\n{json_from}\
             \x20               _ => ::std::result::Result::Err(\"unknown enum name\".to_string()),\n\
             \x20           }};\n\
             \x20       }}\n\
             \x20       if let Some(n) = v.as_i64() {{\n\
             \x20           return ::std::result::Result::Ok(Self::from_wire(n as i32));\n\
             \x20       }}\n\
             \x20       ::std::result::Result::Err(\"expected enum name or number\".to_string())\n\
             \x20   }}\n\
             }}\n\n\
             impl ::std::default::Default for {name} {{\n\
             \x20   fn default() -> Self {{\n\
             \x20       Self::{first}\n\
             \x20   }}\n\
             }}\n\n\
             impl ::potato::serde::Serialize for {name} {{\n\
             \x20   fn serialize<S: ::potato::serde::Serializer>(&self, serializer: S) -> ::std::result::Result<S::Ok, S::Error> {{\n\
             \x20       ::potato::serde_json::Value::serialize(&self.to_json(), serializer)\n\
             \x20   }}\n\
             }}\n\n\
             impl<'de> ::potato::serde::Deserialize<'de> for {name} {{\n\
             \x20   fn deserialize<D: ::potato::serde::Deserializer<'de>>(deserializer: D) -> ::std::result::Result<Self, D::Error> {{\n\
             \x20       let v = <::potato::serde_json::Value as ::potato::serde::Deserialize<'de>>::deserialize(deserializer)?;\n\
             \x20       Self::from_json(&v).map_err(::potato::serde::de::Error::custom)\n\
             \x20   }}\n\
             }}\n\n",
            name = e.name,
            wire_from = wire_from,
            wire_to = wire_to,
            json_to = json_to,
            json_from = json_from,
            first = crate::resolve::rust_type_name(&e.values[0].0),
        ));
        s
    }
}

// ---------- 生成入口与 mod 树 ----------

/// 生成全部代码（mod 树形态，顶层带 allow 壳）。
pub fn generate(model: &Model) -> String {
    let g = Gen::new(model);
    let mut items: Vec<GenItem> = Vec::new();
    for (i, m) in model.messages.iter().enumerate() {
        items.push((m.rust_scope.clone(), g.gen_message(i)));
    }
    for (i, e) in model.enums.iter().enumerate() {
        items.push((e.rust_scope.clone(), g.gen_enum(i)));
    }
    for s in &model.services {
        let scope = s.rust_scope.clone();
        items.push((scope, crate::service::gen_service(&g, s)));
    }
    let body = build_mod_tree(&items);
    // include! 上下文不可放 inner attribute；allow 壳在各 package mod 内
    format!("// @generated by potato-build — do not edit\n{body}")
}

type GenItem = (Vec<String>, String);

fn build_mod_tree(items: &[GenItem]) -> String {
    fn emit(items: &[GenItem]) -> String {
        let mut out = String::new();
        let mut groups: Vec<(String, Vec<GenItem>)> = Vec::new();
        for it in items {
            if it.0.is_empty() {
                out.push_str(&it.1);
                continue;
            }
            let seg = it.0[0].clone();
            let rest: Vec<String> = it.0[1..].to_vec();
            match groups.iter_mut().find(|(s, _)| *s == seg) {
                Some((_, v)) => v.push((rest, it.1.clone())),
                None => groups.push((seg, vec![(rest, it.1.clone())])),
            }
        }
        for (seg, sub) in groups {
            out.push_str(&format!(
                "pub mod {seg} {{\n    #![allow(dead_code, unused_qualifications, unused_variables, unused_mut, unused_parens, clippy::all, non_camel_case_types, non_snake_case)]\n"
            ));
            out.push_str(&emit(&sub));
            out.push_str("}\n\n");
        }
        out
    }
    emit(items)
}
