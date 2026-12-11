//! `#[potato::grpc(构造表达式)]` 宏：服务 impl 块标注注册。
//!
//! 展开：
//! - `impl GrpcCtxAccess for Type {}`（挂 `grpc_ctx()`）；
//! - 包装类型实现 `GrpcDispatch`（路径匹配 -> 解帧打散 -> 调用用户方法 ->
//!   编码响应；构造表达式经 `LazyLock` 延迟到首次 gRPC 请求执行）；
//! - `inventory::submit!` 注册（路径表来自生成 trait 的关联常量）。

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use rand::RngExt as _;
use syn::{parse_macro_input, Expr, ItemImpl};

/// rpc 方法名 -> 路径常量名（PATH_SAY_HELLO）。
/// 命名规则与 potato-build/src/service.rs 的 `path_const` 保持一致
/// （两 crate 无依赖关系，各自实现、注释互指）。
fn path_const_ident(method: &syn::Ident) -> syn::Ident {
    let snake = to_snake_case(&method.to_string());
    format_ident!("PATH_{}", snake.to_ascii_uppercase())
}

/// camelCase / snake_case -> snake_case。
/// 与 potato-build/src/resolve.rs 的 `to_snake_case` 保持逐字一致的实现
/// （两 crate 无依赖关系，不共享代码，改动任一侧需同步另一侧）。
fn to_snake_case(name: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev_lower =
                i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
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

/// 方法首参是否为 client-streaming 形态（`Streaming<..>` 入参）。生成
/// trait 的 client-streaming/bidi 方法首参类型路径末段恒为 `Streaming`
/// （`::potato::grpc::Streaming<T>`）；普通打散参数不会以此命名收尾。
fn first_arg_is_streaming(f: &syn::ImplItemFn) -> bool {
    let Some(first) = f
        .sig
        .inputs
        .iter()
        .find(|a| !matches!(a, syn::FnArg::Receiver(_)))
    else {
        return false;
    };
    let syn::FnArg::Typed(pat) = first else {
        return false;
    };
    match &*pat.ty {
        syn::Type::Path(p) => p
            .path
            .segments
            .last()
            .map(|s| s.ident == "Streaming")
            .unwrap_or(false),
        _ => false,
    }
}

pub fn grpc(attr: TokenStream, input: TokenStream) -> TokenStream {
    let ctor: Expr =
        syn::parse(attr).expect("#[potato::grpc(...)] requires a constructor expression");
    let item_impl = parse_macro_input!(input as ItemImpl);

    let trait_path = match &item_impl.trait_ {
        // syn 3：trait_ = Option<(Path, Token![for])>
        Some((p, _)) => p.clone(),
        None => panic!("#[potato::grpc] must annotate a trait impl block"),
    };
    let self_ty = &item_impl.self_ty;
    if !item_impl.generics.params.is_empty() {
        panic!("#[potato::grpc] does not support generic impl blocks");
    }

    // 方法清单：async fn 名（非 async 辅助函数跳过）+ client-streaming 标记
    let mut method_idents = Vec::new();
    let mut argcs = Vec::new();
    let mut streaming = Vec::new();
    for item in &item_impl.items {
        if let syn::ImplItem::Fn(f) = item {
            if f.sig.asyncness.is_none() {
                continue;
            }
            method_idents.push(f.sig.ident.clone());
            argcs.push(
                f.sig
                    .inputs
                    .iter()
                    .filter(|a| !matches!(a, syn::FnArg::Receiver(_)))
                    .count(),
            );
            streaming.push(first_arg_is_streaming(f));
        }
    }

    let suffix = rand::rng().random::<u64>();
    let wrapper = format_ident!("__potato_grpc_server_{suffix}");
    let lazy = format_ident!("__POTATO_GRPC_LAZY_{suffix}");

    // 单消息请求（unary / server-streaming）分发臂
    let arms: Vec<_> = method_idents
        .iter()
        .zip(&argcs)
        .zip(&streaming)
        .filter(|(_, is_stream)| !**is_stream)
        .map(|((name, argc), _)| {
            let path_const = path_const_ident(name);
            let decode = format_ident!("__grpc_decode_{name}");
            let finish = format_ident!("__grpc_finish_{name}");
            let arg_exprs: Vec<_> = (0..*argc)
                .map(|i| {
                    let idx = syn::Index::from(i);
                    quote! { args.#idx }
                })
                .collect();
            quote! {
                p if p == <#self_ty as #trait_path>::#path_const => {
                    let payload = payload;
                    let codec = codec;
                    ::std::boxed::Box::pin(async move {
                        match <#self_ty as #trait_path>::#decode(&payload, codec) {
                            ::std::result::Result::Ok(args) => {
                                let ret = self.0.#name(#(#arg_exprs,)*).await;
                                <#self_ty as #trait_path>::#finish(ret, codec)
                            }
                            ::std::result::Result::Err(e) => {
                                let st = ::potato::grpc::Status::internal(format!("decode failed: {e}"));
                                ::potato::grpc::GrpcResponse::Error(st)
                            }
                        }
                    })
                }
            }
        })
        .collect::<Vec<_>>();

    // client-streaming / bidi 分发臂：逐消息解码通道进 -> 用户方法 ->
    // finish 出（bidi 的 finish 本就产出 Stream 响应）
    let stream_arms = method_idents
        .iter()
        .zip(&streaming)
        .filter(|(_, is_stream)| **is_stream)
        .map(|(name, _)| {
            let path_const = path_const_ident(name);
            let decode = format_ident!("__grpc_decode_{name}");
            let finish = format_ident!("__grpc_finish_{name}");
            quote! {
                p if p == <#self_ty as #trait_path>::#path_const => {
                    let codec = codec;
                    ::std::boxed::Box::pin(async move {
                        let requests = ::potato::grpc::map_decode(requests, move |payload| {
                            <#self_ty as #trait_path>::#decode(&payload, codec).map_err(|e| {
                                ::potato::grpc::Status::internal(format!("decode failed: {e}"))
                            })
                        });
                        let ret = self.0.#name(requests).await;
                        <#self_ty as #trait_path>::#finish(ret, codec)
                    })
                }
            }
        })
        .collect::<Vec<_>>();

    // client-streaming 方法路径表（is_client_streaming 判定）；无流式方法
    // 时省略覆盖（trait 默认实现恒 false）
    let stream_paths: Vec<_> = method_idents
        .iter()
        .zip(&streaming)
        .filter(|(_, is_stream)| **is_stream)
        .map(|(name, _)| path_const_ident(name))
        .collect();

    let dispatch_streaming_impl = if stream_arms.is_empty() {
        quote! {}
    } else {
        quote! {
            fn dispatch_streaming(
                &self,
                path: &str,
                _ctx: ::potato::grpc::GrpcContext,
                codec: ::potato::grpc::MessageCodec,
                requests: ::potato::grpc::Streaming<::std::vec::Vec<u8>>,
            ) -> ::potato::grpc::BoxGrpcFuture<'_> {
                match path {
                    #(#stream_arms)*
                    _ => ::std::boxed::Box::pin(async {
                        ::potato::grpc::GrpcResponse::Error(::potato::grpc::Status::unimplemented(
                            "no such grpc method",
                        ))
                    }),
                }
            }
            fn is_client_streaming(&self, path: &str) -> bool {
                #(path == <#self_ty as #trait_path>::#stream_paths)||*
            }
        }
    };

    quote! {
        #item_impl

        impl ::potato::grpc::GrpcCtxAccess for #self_ty {
            fn grpc_ctx(&self) -> ::potato::grpc::GrpcContext {
                ::potato::grpc::current_grpc_context()
            }
        }

        #[doc(hidden)]
        struct #wrapper(::std::sync::Arc<#self_ty>);

        impl ::potato::grpc::GrpcDispatch for #wrapper {
            fn paths(&self) -> &'static [&'static str] {
                <#self_ty as #trait_path>::GRPC_PATHS
            }
            fn dispatch(
                &self,
                path: &str,
                _ctx: ::potato::grpc::GrpcContext,
                codec: ::potato::grpc::MessageCodec,
                payload: ::std::vec::Vec<u8>,
            ) -> ::potato::grpc::BoxGrpcFuture<'_> {
                // 上下文由运行时经 task-local 注入（self.grpc_ctx() 取用）；
                // 此处仅做路径匹配与全链路唯一一次装箱
                match path {
                    #(#arms)*
                    _ => ::std::boxed::Box::pin(async {
                        ::potato::grpc::GrpcResponse::Error(::potato::grpc::Status::unimplemented(
                            "no such grpc method",
                        ))
                    }),
                }
            }
            #dispatch_streaming_impl
        }

        #[doc(hidden)]
        static #lazy: ::std::sync::LazyLock<::std::sync::Arc<dyn ::potato::grpc::GrpcDispatch>> =
            ::std::sync::LazyLock::new(|| ::std::sync::Arc::new(#wrapper(::std::sync::Arc::new(#ctor))));

        ::potato::inventory::submit! {
            ::potato::grpc::GrpcServiceFlag::with_transcoding(
                <#self_ty as #trait_path>::GRPC_PATHS,
                &#lazy,
                <#self_ty as #trait_path>::GRPC_TRANSCODING,
            )
        }
    }
    .into()
}
