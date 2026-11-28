//! 服务 trait 与生成客户端（`XxxClient`）的代码生成。
//!
//! trait 形态（Controller 风格，唯一接口）：
//! - 业务方法：`fn m(&self, args...) -> impl Future<Output = Result<R, Status>> + Send`
//!   （实现者可写 async fn；`+ Send` 保证宏包装层可跨任务分发）；
//! - `__grpc_decode_*`：payload -> 打散参数元组（trait 默认体，生成器展开）；
//! - `__grpc_finish_*`：`Result<R, Status> -> GrpcResponse`（trait 默认体）。
//!
//! 宏生成的包装类型只读方法名与元数即可完成分发，无需感知编解码细节。

use crate::ast::WkKind;
use crate::codegen::{prim_rust, wk_rust_ty, Gen};
use crate::resolve::{FKind, ParamKind, ReqShape, RespKind, RpcGen, ServiceGen};

/// rpc 方法路径常量名：PATH_SAY_HELLO。
fn path_const(name: &str) -> String {
    let snake = crate::resolve::to_snake_case(name);
    format!("PATH_{}", snake.to_ascii_uppercase())
}

pub fn gen_service(g: &Gen, s: &ServiceGen) -> String {
    let scope = &s.rust_scope;
    let mut out = String::new();
    out.push_str(&format!(
        "/// proto service `{full}`（服务端：实现此 trait + `#[potato::grpc]` 注册；客户端：`{n}Client`）\n",
        full = s.full_name,
        n = s.name,
    ));
    out.push_str(&format!(
        "pub trait {}: ::std::marker::Send + ::std::marker::Sync + 'static {{\n",
        s.name
    ));

    out.push_str(&format!("    const GRPC_SERVICE: &'static str = {:?};\n", s.full_name));
    let paths: Vec<String> = s
        .rpcs
        .iter()
        .map(|r| format!("\"/.{}/{}\"", s.full_name, r.proto_name))
        .collect();
    out.push_str(&format!(
        "    const GRPC_PATHS: &'static [&'static str] = &[{}];\n",
        paths.join(", ")
    ));
    for r in &s.rpcs {
        out.push_str(&format!(
            "    const {}: &'static str = {:?};\n",
            path_const(&r.name),
            format!("/.{}/{}", s.full_name, r.proto_name)
        ));
    }
    out.push('\n');

    for r in &s.rpcs {
        out.push_str(&gen_trait_method(g, scope, s, r));
        out.push('\n');
        out.push_str(&gen_decode_adapter(g, scope, r));
        out.push('\n');
        out.push_str(&gen_finish_adapter(g, scope, r));
    }
    out.push_str("}\n\n");

    out.push_str(&gen_client(g, scope, s));
    out
}

/// 响应业务类型串（不含 Streaming 外壳）。
fn resp_ty(g: &Gen, scope: &[String], out: &RespKind) -> String {
    match out {
        RespKind::None => "()".to_string(),
        RespKind::Bare(k) => g.bare_kind_ty(scope, k),
        RespKind::Opt(k) => match k {
            FKind::Wk(WkKind::Wrapper(p)) => {
                format!("::std::option::Option<{}>", prim_rust(*p))
            }
            other => format!("::std::option::Option<{}>", g.singular_kind_ty(scope, other)),
        },
    }
}

fn wrapped_resp_ty(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    let inner = resp_ty(g, scope, &r.output);
    if r.server_stream {
        format!("::potato::grpc::Streaming<{inner}>")
    } else {
        inner
    }
}

fn method_params(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    let mut params = String::new();
    match &r.input {
        ReqShape::None => {}
        ReqShape::Fields(list) => {
            for p in list {
                params.push_str(&format!(", {}: {}", p.name, param_ty(g, scope, &p.kind)));
            }
        }
        ReqShape::Single(p) => {
            params.push_str(&format!(", {}: {}", p.name, param_ty(g, scope, &p.kind)));
        }
    }
    params
}

fn gen_trait_method(g: &Gen, scope: &[String], s: &ServiceGen, r: &RpcGen) -> String {
    let ret = wrapped_resp_ty(g, scope, r);
    format!(
        "    /// rpc `/{full}/{proto}`{stream}\n    fn {m}(&self{params}) -> impl ::std::future::Future<Output = ::std::result::Result<{ret}, ::potato::grpc::Status>> + Send;\n",
        full = s.full_name,
        proto = r.proto_name,
        stream = if r.server_stream { "（server-streaming）" } else { "" },
        m = r.name,
        params = method_params(g, scope, r),
        ret = ret,
    )
}

/// 打散参数类型串。
fn param_ty(g: &Gen, scope: &[String], kind: &ParamKind) -> String {
    match kind {
        ParamKind::Bare(k) => match k {
            FKind::Wk(WkKind::Wrapper(p)) => prim_rust(*p).to_string(),
            other => g.bare_kind_ty(scope, other),
        },
        ParamKind::Opt(k) => match k {
            FKind::Wk(WkKind::Wrapper(p)) => {
                format!("::std::option::Option<{}>", prim_rust(*p))
            }
            other => format!("::std::option::Option<{}>", g.singular_kind_ty(scope, other)),
        },
        ParamKind::Vec(k) => format!("::std::vec::Vec<{}>", g.singular_kind_ty(scope, k)),
        ParamKind::Map(key, v) => format!(
            "::std::collections::HashMap<{}, {}>",
            prim_rust(*key),
            g.bare_kind_ty(scope, v)
        ),
        ParamKind::Oneof(msg, oi) => {
            let oneof = &g.model.messages[*msg].oneofs[*oi];
            let ty = rel_to_oneof_enum(g, scope, *msg, *oi);
            format!("::std::option::Option<{ty}>")
            .replace(
                "{}",
                &oneof.name,
            )
        }
    }
}

/// 从 scope 到消息 oneof 成员枚举的路径。
fn rel_to_oneof_enum(g: &Gen, scope: &[String], msg: usize, oi: usize) -> String {
    let m = &g.model.messages[msg];
    let name = &m.oneofs[oi].name;
    crate::codegen::rel_path(scope, &m.rust_scope, name)
}

fn req_msg_ty(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    let idx = r.req_msg_idx.expect("ReqShape::Fields requires req_msg_idx");
    g.msg_path(scope, idx)
}

/// 打散参数 -> 元组元素表达式（req.f 引用形态）。
fn unpack_expr(g: &Gen, p: &crate::resolve::Param) -> String {
    let field = format!("req.{}", p.name);
    match &p.kind {
        ParamKind::Bare(FKind::Msg(t)) => {
            if g.model.boxed[*t] {
                format!("*{field}.unwrap_or_default()")
            } else {
                format!("{field}.unwrap_or_default()")
            }
        }
        ParamKind::Opt(_) | ParamKind::Oneof(_, _) => field,
        // repeated/map 字段非 Option（Vec/HashMap 本身即缺省空集合）
        ParamKind::Vec(_) | ParamKind::Map(_, _) => field,
        // Timestamp/Duration 无 Default：proto 缺省值分别是 UNIX_EPOCH / ZERO
        ParamKind::Bare(FKind::Wk(WkKind::Timestamp)) => {
            format!("{field}.unwrap_or(::std::time::UNIX_EPOCH)")
        }
        ParamKind::Bare(FKind::Wk(WkKind::Duration)) => {
            format!("{field}.unwrap_or(::std::time::Duration::ZERO)")
        }
        ParamKind::Bare(_) => format!("{field}.unwrap_or_default()"),
    }
}

/// `__grpc_decode_*`：payload -> 打散参数元组。
fn gen_decode_adapter(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    let mut s = String::new();
    // 元组类型（尾逗号保证单元素是元组）
    let tuple_elems: Vec<String> = match &r.input {
        ReqShape::None => vec![],
        ReqShape::Fields(list) => list.iter().map(|p| param_ty(g, scope, &p.kind)).collect(),
        ReqShape::Single(p) => vec![param_ty(g, scope, &p.kind)],
    };
    let tuple_ty = match tuple_elems.as_slice() {
        [one] => format!("({one},)"),
        list => format!("({})", list.join(", ")),
    };

    s.push_str(&format!(
        "    #[doc(hidden)]\n    fn __grpc_decode_{m}(payload: &[u8], codec: ::potato::grpc::MessageCodec) -> ::std::result::Result<{tuple_ty}, ::potato::grpc::DecodeError> {{\n",
        m = r.name,
    ));
    match &r.input {
        ReqShape::None => {
            s.push_str(
                "        let _ = payload;\n        let _ = codec;\n        ::std::result::Result::Ok(())\n    }\n",
            );
        }
        ReqShape::Fields(list) => {
            let msg = req_msg_ty(g, scope, r);
            let unpack: Vec<String> = list.iter().map(|p| unpack_expr(g, p)).collect();
            s.push_str(&format!(
                "        match codec {{\n            ::potato::grpc::MessageCodec::Proto => {{\n                let req = {msg}::decode(payload)?;\n                ::std::result::Result::Ok(({unpack},))\n            }}\n            ::potato::grpc::MessageCodec::Json => {{\n                let v = ::potato::serde_json::from_slice::<::potato::serde_json::Value>(payload)\n                    .map_err(|e| ::potato::grpc::DecodeError::invalid_well_known(e.to_string()))?;\n                let req = {msg}::from_json(&v).map_err(::potato::grpc::DecodeError::invalid_well_known)?;\n                ::std::result::Result::Ok(({unpack},))\n            }}\n        }}\n    }}\n",
                unpack = unpack.join(", "),
            ));
        }
        ReqShape::Single(p) => {
            let ParamKind::Bare(FKind::Wk(w)) = &p.kind else {
                unreachable!("Single param is always WK")
            };
            let ty = wk_rust_ty(*w);
            let proto_expr = format!(
                "<{ty} as ::potato::grpc::WellKnownMessage>::msg_decode(slice)?"
            );
            let json_expr = format!(
                "<{ty} as ::potato::grpc::WellKnownMessage>::msg_from_json(&vj).map_err(::potato::grpc::DecodeError::invalid_well_known)?"
            );
            // Wrapper 的映射本身是 Option<T>：剥 Some（None = 缺失值，诚实拒绝）
            if matches!(w, WkKind::Wrapper(_)) {
                s.push_str(&format!(
                    "        let slice = payload;\n        match codec {{\n            ::potato::grpc::MessageCodec::Proto => {{\n                let v = {proto_expr}.ok_or_else(|| ::potato::grpc::DecodeError::invalid_well_known(\"missing wrapper value\"))?;\n                ::std::result::Result::Ok((v,))\n            }}\n            ::potato::grpc::MessageCodec::Json => {{\n                let vj = ::potato::serde_json::from_slice::<::potato::serde_json::Value>(payload)\n                    .map_err(|e| ::potato::grpc::DecodeError::invalid_well_known(e.to_string()))?;\n                let v = {json_expr}.ok_or_else(|| ::potato::grpc::DecodeError::invalid_well_known(\"missing wrapper value\"))?;\n                ::std::result::Result::Ok((v,))\n            }}\n        }}\n    }}\n",
                ));
            } else {
                s.push_str(&format!(
                    "        let slice = payload;\n        match codec {{\n            ::potato::grpc::MessageCodec::Proto => {{\n                let v = {proto_expr};\n                ::std::result::Result::Ok((v,))\n            }}\n            ::potato::grpc::MessageCodec::Json => {{\n                let vj = ::potato::serde_json::from_slice::<::potato::serde_json::Value>(payload)\n                    .map_err(|e| ::potato::grpc::DecodeError::invalid_well_known(e.to_string()))?;\n                let v = {json_expr};\n                ::std::result::Result::Ok((v,))\n            }}\n        }}\n    }}\n",
                ));
            }
        }
    }
    s
}

/// 流式 item 解码闭包体（客户端：bytes -> T）。
fn stream_item_map(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    match &r.output {
        RespKind::None => "|_bytes| ::std::result::Result::Ok(())".to_string(),
        RespKind::Bare(FKind::Wk(w)) => {
            let ty = wk_rust_ty(*w);
            format!(
                "|bytes| {{ <{ty} as ::potato::grpc::WellKnownMessage>::msg_decode(&bytes).map_err(|e| ::potato::grpc::Status::internal(format!(\"decode stream item failed: {{e}}\"))) }}"
            )
        }
        _ => {
            let ty = resp_ty(g, scope, &r.output);
            format!(
                "|bytes| {ty}::decode(&bytes).map_err(|e| ::potato::grpc::Status::internal(format!(\"decode stream item failed: {{e}}\")))"
            )
        }
    }
}

/// 流式 item 编码闭包体（服务端 finish：T -> bytes）。
fn stream_item_encode(r: &RpcGen) -> String {
    match &r.output {
        RespKind::None => "|_msg| ::std::result::Result::Ok(::std::vec::Vec::new())".to_string(),
        RespKind::Bare(FKind::Wk(w)) => {
            let ty = wk_rust_ty(*w);
            format!(
                "|msg| {{\n                    let mut buf = ::std::vec::Vec::with_capacity(<{ty} as ::potato::grpc::WellKnownMessage>::msg_encoded_len(&msg));\n                    <{ty} as ::potato::grpc::WellKnownMessage>::msg_encode(&msg, &mut buf);\n                    ::std::result::Result::Ok(buf)\n                }}"
            )
        }
        _ => {
            "|msg| {{\n                    let mut buf = ::std::vec::Vec::with_capacity(msg.encoded_len());\n                    msg.encode(&mut buf);\n                    ::std::result::Result::Ok(buf)\n                }}".to_string()
        }
    }
}

/// `__grpc_finish_*`：Result<R, Status> -> GrpcResponse。
fn gen_finish_adapter(g: &Gen, scope: &[String], r: &RpcGen) -> String {
    let mut s = String::new();
    let ret_ty = wrapped_resp_ty(g, scope, r);
    s.push_str(&format!(
        "    #[doc(hidden)]\n    fn __grpc_finish_{m}(res: ::std::result::Result<{ret_ty}, ::potato::grpc::Status>, codec: ::potato::grpc::MessageCodec) -> ::potato::grpc::GrpcResponse {{\n",
        m = r.name,
    ));

    if r.server_stream {
        let enc = stream_item_encode(r);
        s.push_str("        let _ = codec;\n");
        s.push_str(&format!(
            "        match res {{\n            ::std::result::Result::Ok(stream) => {{\n                let mapped = stream.map_decode({enc});\n                ::potato::grpc::GrpcResponse::Stream(::std::boxed::Box::pin(mapped))\n            }}\n            ::std::result::Result::Err(st) => ::potato::grpc::GrpcResponse::Error(st),\n        }}\n    }}\n",
        ));
        return s;
    }

    // unary：Ok(msg) -> Message(payload)
    let ok_body = match &r.output {
        RespKind::None => "{ let _ = (msg, codec); ::potato::grpc::GrpcResponse::Message(match codec { ::potato::grpc::MessageCodec::Proto => ::std::vec::Vec::new(), ::potato::grpc::MessageCodec::Json => ::std::vec::Vec::from(&b\"{}\"[..]) }) }".to_string(),
        RespKind::Bare(FKind::Msg(_)) => {
            "{\n                match codec {\n                    ::potato::grpc::MessageCodec::Proto => {\n                        let mut buf = ::std::vec::Vec::with_capacity(msg.encoded_len());\n                        msg.encode(&mut buf);\n                        ::potato::grpc::GrpcResponse::Message(buf)\n                    }\n                    ::potato::grpc::MessageCodec::Json => {\n                        let bytes = ::potato::serde_json::to_vec(&msg.to_json()).unwrap_or_default();\n                        ::potato::grpc::GrpcResponse::Message(bytes)\n                    }\n                }\n            }".to_string()
        }
        RespKind::Bare(FKind::Wk(w)) => {
            let ty = wk_rust_ty(*w);
            format!(
                "{{\n                match codec {{\n                    ::potato::grpc::MessageCodec::Proto => {{\n                        let mut buf = ::std::vec::Vec::with_capacity(<{ty} as ::potato::grpc::WellKnownMessage>::msg_encoded_len(&msg));\n                        <{ty} as ::potato::grpc::WellKnownMessage>::msg_encode(&msg, &mut buf);\n                        ::potato::grpc::GrpcResponse::Message(buf)\n                    }}\n                    ::potato::grpc::MessageCodec::Json => {{\n                        let bytes = ::potato::serde_json::to_vec(&<{ty} as ::potato::grpc::WellKnownMessage>::msg_to_json(&msg)).unwrap_or_default();\n                        ::potato::grpc::GrpcResponse::Message(bytes)\n                    }}\n                }}\n            }}"
            )
        }
        RespKind::Opt(FKind::Wk(WkKind::Wrapper(p))) => {
            let ty = format!("::std::option::Option<{}>", prim_rust(*p));
            format!(
                "{{\n                match codec {{\n                    ::potato::grpc::MessageCodec::Proto => {{\n                        let mut buf = ::std::vec::Vec::with_capacity(<{ty} as ::potato::grpc::WellKnownMessage>::msg_encoded_len(&msg));\n                        <{ty} as ::potato::grpc::WellKnownMessage>::msg_encode(&msg, &mut buf);\n                        ::potato::grpc::GrpcResponse::Message(buf)\n                    }}\n                    ::potato::grpc::MessageCodec::Json => {{\n                        let bytes = ::potato::serde_json::to_vec(&<{ty} as ::potato::grpc::WellKnownMessage>::msg_to_json(&msg)).unwrap_or_default();\n                        ::potato::grpc::GrpcResponse::Message(bytes)\n                    }}\n                }}\n            }}"
            )
        }
        RespKind::Opt(_) => unreachable!("Opt only for Wrapper"),
        // resolve 阶段不会产出（rpc output 不接受标量/枚举）
        RespKind::Bare(FKind::Scalar(_)) | RespKind::Bare(FKind::Enum(_)) => {
            unreachable!("scalar/enum rpc output rejected at resolve")
        }
    };
    s.push_str(&format!(
        "        match res {{\n            ::std::result::Result::Ok(msg) => {ok_body}\n            ::std::result::Result::Err(st) => ::potato::grpc::GrpcResponse::Error(st),\n        }}\n    }}\n",
    ));
    s
}

/// 生成客户端类型（connect / metadata / impl Trait）。
fn gen_client(g: &Gen, scope: &[String], s: &ServiceGen) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "/// 生成的 gRPC 客户端（实现 [`{trait}`]；测试可对 `T: {trait}` 用假实现替换）\n",
        trait = s.name,
    ));
    out.push_str("#[derive(Clone)]\n");
    out.push_str(&format!(
        "pub struct {}Client {{ __chan: ::potato::grpc::GrpcChannel }}\n\n",
        s.name
    ));
    out.push_str(&format!("impl {}Client {{\n", s.name));
    out.push_str(
        "    /// 连接 `http://host:port`（明文 h2c prior knowledge）或 `https://host:port`（TLS + ALPN h2）；\n    /// 惰性连接：本调用只校验 URL，真实建连发生在首次请求\n    pub fn connect(url: &str) -> ::std::result::Result<Self, ::potato::grpc::Status> {\n        ::potato::grpc::GrpcChannel::connect(url).map(|c| Self { __chan: c })\n    }\n\n",
    );
    out.push_str(
        "    /// 调用级附加 metadata（覆盖同名默认值；返回轻量句柄，共享底层连接）\n    pub fn with_metadata(&self, kv: &[(&str, &str)]) -> Self {\n        Self { __chan: self.__chan.with_metadata(kv) }\n    }\n\n",
    );
    out.push_str(
        "    /// 设置客户端级默认 metadata\n    pub fn set_default_metadata(&mut self, kv: &[(&str, &str)]) {\n        self.__chan.set_default_metadata(kv);\n    }\n",
    );
    out.push_str("}\n\n");

    out.push_str(&format!("impl {} for {}Client {{\n", s.name, s.name));
    for r in &s.rpcs {
        out.push_str(&gen_client_method(g, scope, s, r));
        out.push('\n');
    }
    out.push_str("}\n\n");
    out
}

/// 打散参数 -> struct 字段初始化表达式（参数名为拥有值）。
fn pack_field_expr(g: &Gen, p: &crate::resolve::Param) -> String {
    match &p.kind {
        ParamKind::Bare(FKind::Msg(t)) => {
            if g.model.boxed[*t] {
                format!("::std::option::Option::Some(::std::boxed::Box::new({}))", p.name)
            } else {
                format!("::std::option::Option::Some({})", p.name)
            }
        }
        ParamKind::Bare(_) => format!("::std::option::Option::Some({})", p.name),
        ParamKind::Opt(_) | ParamKind::Vec(_) | ParamKind::Map(_, _) | ParamKind::Oneof(_, _) => {
            p.name.clone()
        }
    }
}

fn gen_client_method(g: &Gen, scope: &[String], s: &ServiceGen, r: &RpcGen) -> String {
    let mut out = String::new();
    let ret = wrapped_resp_ty(g, scope, r);
    out.push_str(&format!(
        "    fn {m}(&self{params}) -> impl ::std::future::Future<Output = ::std::result::Result<{ret}, ::potato::grpc::Status>> + Send {{\n",
        m = r.name,
        params = method_params(g, scope, r),
    ));

    // 请求打包（client 只走 proto 编码）
    let pack = match &r.input {
        ReqShape::None => "        let buf = ::std::vec::Vec::new();\n".to_string(),
        ReqShape::Fields(list) => {
            let msg = req_msg_ty(g, scope, r);
            let mut fields = String::new();
            for p in list {
                fields.push_str(&format!("            {}: {},\n", p.name, pack_field_expr(g, p)));
            }
            format!(
                "        let req = {msg} {{\n{fields}            ..::std::default::Default::default()\n        }};\n        let mut buf = ::std::vec::Vec::with_capacity(req.encoded_len());\n        req.encode(&mut buf);\n",
            )
        }
        ReqShape::Single(p) => {
            let ParamKind::Bare(FKind::Wk(w)) = &p.kind else {
                unreachable!("Single param is always WK")
            };
            let ty = wk_rust_ty(*w);
            // 先绑定再两处引用，避免 Wrapper 形态 move 参数后二次使用
            let bind = if matches!(w, WkKind::Wrapper(_)) {
                format!("        let __wk_msg = ::std::option::Option::Some({});\n", p.name)
            } else {
                format!("        let __wk_msg = {};\n", p.name)
            };
            format!(
                "{bind}        let mut buf = ::std::vec::Vec::with_capacity(<{ty} as ::potato::grpc::WellKnownMessage>::msg_encoded_len(&__wk_msg));\n        <{ty} as ::potato::grpc::WellKnownMessage>::msg_encode(&__wk_msg, &mut buf);\n"
            )
        }
    };
    out.push_str(&pack);

    let path_expr = format!("<Self as {}>::{}", s.name, path_const(&r.name));
    if r.server_stream {
        let dec = stream_item_map(g, scope, r);
        out.push_str(&format!(
            "        async move {{\n            let stream = self.__chan.invoke_server_streaming({path}, buf).await?;\n            ::std::result::Result::Ok(stream.map_decode({dec}))\n        }}\n    }}\n",
            path = path_expr,
            dec = dec,
        ));
    } else {
        // None 响应不绑定 payload，避免 unused 警告
        if matches!(r.output, RespKind::None) {
            out.push_str(&format!(
                "        async move {{\n            self.__chan.invoke_unary({path}, buf).await?;\n            ::std::result::Result::Ok(())\n        }}\n    }}\n",
                path = path_expr,
            ));
        } else {
            let dec = match &r.output {
                RespKind::Opt(FKind::Wk(WkKind::Wrapper(p))) => {
                    let ty = format!("::std::option::Option<{}>", prim_rust(*p));
                    let inner = "decode response failed: {e}".to_string();
                    format!(
                        "<{ty} as ::potato::grpc::WellKnownMessage>::msg_decode(&payload).map_err(|e| ::potato::grpc::Status::internal(format!({inner:?})))"
                    )
                }
                RespKind::Bare(FKind::Wk(w)) => {
                    let ty = wk_rust_ty(*w);
                    format!(
                        "<{ty} as ::potato::grpc::WellKnownMessage>::msg_decode(&payload).map_err(|e| ::potato::grpc::Status::internal(format!(\"decode response failed: {{e}}\")))"
                    )
                }
                _ => {
                let ty = resp_ty(g, scope, &r.output);
                format!(
                    "{ty}::decode(&payload).map_err(|e| ::potato::grpc::Status::internal(format!(\"decode response failed: {{e}}\")))"
                )
            }
        };
        out.push_str(&format!(
            "        async move {{\n            let payload = self.__chan.invoke_unary({path}, buf).await?;\n            {dec}\n        }}\n    }}\n",
            path = path_expr,
            dec = dec,
        ));
        }
    }
    out
}

