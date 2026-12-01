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

    // 方法清单：async fn 名（非 async 辅助函数跳过）
    let mut method_idents = Vec::new();
    let mut argcs = Vec::new();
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
        }
    }

    let suffix = rand::rng().random::<u64>();
    let wrapper = format_ident!("__potato_grpc_server_{suffix}");
    let lazy = format_ident!("__POTATO_GRPC_LAZY_{suffix}");

    let arms = method_idents.iter().zip(&argcs).map(|(name, argc)| {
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
    });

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
        }

        #[doc(hidden)]
        static #lazy: ::std::sync::LazyLock<::std::sync::Arc<dyn ::potato::grpc::GrpcDispatch>> =
            ::std::sync::LazyLock::new(|| ::std::sync::Arc::new(#wrapper(::std::sync::Arc::new(#ctor))));

        ::potato::inventory::submit! {
            ::potato::grpc::GrpcServiceFlag::new(
                <#self_ty as #trait_path>::GRPC_PATHS,
                &#lazy,
            )
        }
    }
    .into()
}
