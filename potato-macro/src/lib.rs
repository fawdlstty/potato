// The std generator intentionally remains in the source graph when emitting lite macros.
#![cfg_attr(not(feature = "std"), allow(dead_code))]

#[cfg(not(feature = "std"))]
mod lite;
mod graphql;
mod grpc;
mod utils;

#[cfg(not(feature = "std"))]
use lite::lite_http_handler;
use proc_macro::TokenStream;
use proc_macro2::{Ident, Span};
use quote::{format_ident, quote, ToTokens};
use rand::RngExt;
use serde_json::json;
use std::{collections::HashSet, sync::LazyLock};
use syn::Token;
use utils::StringExt as _;

/// CORS配置结构体(宏内部使用)
#[derive(Default)]
struct CorsAttrConfig {
    origin: Option<String>,
    methods: Option<String>,
    headers: Option<String>,
    max_age: Option<String>,
    credentials: bool,
    expose_headers: Option<String>,
}

/// 解析CORS属性
fn parse_cors_attr(tokens: &proc_macro2::TokenStream) -> CorsAttrConfig {
    if tokens.is_empty() {
        return CorsAttrConfig::default(); // 返回最小限制配置(origin="*", headers="*", methods自动计算)
    }

    // 解析 key = value 格式
    use syn::parse::Parser;

    fn parse_inner(input: syn::parse::ParseStream) -> syn::Result<CorsAttrConfig> {
        let mut config = CorsAttrConfig::default();

        let vars =
            syn::punctuated::Punctuated::<syn::MetaNameValue, Token![,]>::parse_terminated(input)?;
        for meta in vars {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            if let syn::Expr::Lit(expr_lit) = &meta.value {
                match &expr_lit.lit {
                    syn::Lit::Str(s) => {
                        let val = s.value();
                        match key.as_str() {
                            "origin" => config.origin = Some(val),
                            "methods" => config.methods = Some(val),
                            "headers" => config.headers = Some(val),
                            "max_age" => config.max_age = Some(val),
                            "expose_headers" => config.expose_headers = Some(val),
                            _ => {}
                        }
                    }
                    syn::Lit::Bool(b) if key == "credentials" => {
                        config.credentials = b.value();
                    }
                    _ => {}
                }
            }
        }
        Ok(config)
    }

    match parse_inner.parse2(tokens.clone()) {
        Ok(cfg) => cfg,
        Err(e) => panic!("Failed to parse cors attributes: {e}"),
    }
}

/// 判定属性是否为指定的 potato 标注（支持 `#[xxx]` 与 `#[potato::xxx]` 两种形式）
fn is_potato_attr(attr: &syn::Attribute, name: &str) -> bool {
    if attr.path().is_ident(name) {
        return true;
    }
    let segs: Vec<_> = attr.path().segments.iter().collect();
    segs.len() == 2 && segs[0].ident == "potato" && segs[1].ident == name
}

/// 路由属性解析结果：路径（必填）与可选 `domain` 命名参数
struct RoutePathAttr {
    path: String,
    /// 路由显式归属域名（`domain = "..."`，支持 `*.x` 单层通配）；
    /// None = 未声明，参与共享路由/模块归属推导
    domain: Option<String>,
}

/// 解析路由属性里的路径：支持 `"...path..."` 与 `path = "...path..."` 两种形态
/// （多个字面量时取最后一个）。与路径并列书写的 `Send` 标志不参与展开，
/// 作为裸标识静默跳过；`domain = "..."` 命名参数为路由显式归属域名。
/// 未知命名参数显式报错列出全部合法名（不静默忽略）。
fn parse_route_path_attr(attr: proc_macro2::TokenStream) -> RoutePathAttr {
    use syn::parse::Parser;
    if attr.is_empty() {
        return RoutePathAttr {
            path: String::new(),
            domain: None,
        };
    }
    let parser = |input: syn::parse::ParseStream| -> syn::Result<RoutePathAttr> {
        let mut path = String::new();
        let mut domain: Option<String> = None;
        while !input.is_empty() {
            if input.peek(syn::Ident) {
                let ident: Ident = input.parse()?;
                if ident == "path" {
                    input.parse::<Token![=]>()?;
                    path = input.parse::<syn::LitStr>()?.value();
                } else if ident == "domain" {
                    input.parse::<Token![=]>()?;
                    let value = input.parse::<syn::LitStr>()?.value();
                    if value.is_empty() {
                        panic!("route `domain` parameter must not be empty (omit it for shared routes)");
                    }
                    if value == "*" {
                        panic!(
                            "route `domain = \"*\"` is not supported; omit the parameter for shared routes"
                        );
                    }
                    domain = Some(value);
                } else if ident == "Send" {
                    // 历史裸标志：与路径并列书写的 Send 标志不参与展开，
                    // 静默跳过（test_send_flag_consistency 等既有用法）
                } else {
                    panic!("unknown route attribute parameter `{ident}` (valid: `path`, `domain`)");
                }
            } else if input.peek(syn::LitStr) {
                path = input.parse::<syn::LitStr>()?.value();
            } else {
                return Err(input.error("expected route path string literal"));
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(RoutePathAttr {
            path,
            domain,
        })
    };
    parser
        .parse2(attr)
        .unwrap_or_else(|e| panic!("invalid route attribute: {e}"))
}

/// (has_once_cache, has_session_cache) -> (内层签名缓存形参, 调用实参,
/// wrapper 解包实参)三段片段；preprocess/postprocess 适配器共用的组合派生。
fn cache_adapter_fragments(
    has_once_cache: bool,
    has_session_cache: bool,
) -> (
    Vec<proc_macro2::TokenStream>,
    Vec<proc_macro2::TokenStream>,
    Vec<proc_macro2::TokenStream>,
) {
    let mut sig_params = Vec::new();
    let mut call_args = Vec::new();
    let mut unwrap_args = Vec::new();
    if has_once_cache {
        sig_params.push(quote! { once_cache: &mut potato::OnceCache });
        call_args.push(quote! { once_cache });
        unwrap_args.push(quote! { once_cache.expect("OnceCache required but not provided") });
    }
    if has_session_cache {
        sig_params.push(quote! { session_cache: &mut potato::SessionCache });
        call_args.push(quote! { session_cache });
        unwrap_args
            .push(quote! { session_cache.expect("SessionCache required but not provided") });
    }
    (sig_params, call_args, unwrap_args)
}

static ARG_TYPES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "String", "bool", "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize",
        "f32", "f64",
    ]
    .into_iter()
    .collect()
});

/// 解析路径模板里的 `{name}` 参数段（编译期校验，非法模板直接 panic）。
/// 参数必须占满整段（与 actix/axum 同规则）；返回按出现顺序的参数名列表
fn parse_path_params(path: &str) -> Vec<String> {
    let mut ret = vec![];
    for seg in path.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg.starts_with('{') && seg.ends_with('}') {
            let name = &seg[1..seg.len() - 1];
            if name.is_empty() || name.contains('{') || name.contains('}') {
                panic!("invalid path parameter in route `{path}`: `{seg}`");
            }
            if ret.iter().any(|existing| existing == name) {
                panic!("duplicate path parameter `{{{name}}}` in route `{path}`");
            }
            ret.push(name.to_string());
        } else if seg.contains('{') || seg.contains('}') {
            panic!("path parameter must occupy a full segment in route `{path}`: `{seg}`");
        }
    }
    ret
}

/// 验证 Controller 结构体字段，返回 (OnceCache 字段名列表, SessionCache 字段名列表)
fn validate_controller_struct(item_struct: &syn::ItemStruct) -> (Vec<syn::Ident>, Vec<syn::Ident>) {
    let mut once_cache_fields = Vec::new();
    let mut session_cache_fields = Vec::new();

    if let syn::Fields::Named(fields_named) = &item_struct.fields {
        for field in &fields_named.named {
            let field_ident = field
                .ident
                .clone()
                .expect("named controller fields must have an identifier");
            let field_type_str = field.ty.to_token_stream().to_string().type_simplify();

            // 验证类型必须是 &OnceCache 或 &SessionCache（支持生命周期参数）
            if field_type_str.contains("OnceCache") {
                once_cache_fields.push(field_ident);
            } else if field_type_str.contains("SessionCache") {
                session_cache_fields.push(field_ident);
            } else {
                panic!(
                    "Controller field must be &OnceCache or &SessionCache, got: {}",
                    field_type_str
                );
            }
        }
    }

    (once_cache_fields, session_cache_fields)
}

/// 解析 header 标注的 tokens，返回 (key, value)
fn parse_header_attr(tokens: &proc_macro2::TokenStream) -> Result<(String, String), syn::Error> {
    use syn::parse::Parser;

    let parser = |input: syn::parse::ParseStream| {
        // 支持两种格式：
        // 1. Key = "value" (标准 header)
        // 2. Custom("key") = "value" (自定义 header)
        let key_ident: Ident = input.parse()?;
        let key_name = key_ident.to_string();

        if key_name == "Custom" {
            // Custom("key") = "value" 格式
            let content;
            syn::parenthesized!(content in input);
            let key_lit: syn::LitStr = content.parse()?;
            let key = key_lit.value();
            let _: Token![=] = input.parse()?;
            let value: syn::LitStr = input.parse()?;
            Ok((key, value.value()))
        } else {
            // Key = "value" 格式
            let _: Token![=] = input.parse()?;
            let value: syn::LitStr = input.parse()?;
            Ok((key_name, value.value()))
        }
    };

    parser.parse2(tokens.clone())
}

fn random_ident() -> Ident {
    let mut rng = rand::rng();
    let value = format!("__potato_id_{}", rng.random::<u64>());
    Ident::new(&value, Span::call_site())
}

/// 提取 handler 函数体可作为静态模板体的单一表达式：
/// `{ "literal" }` 字面量与 `{ CONST_ALIAS }` bare path 别名两种形态。
/// bare path（类型 `&'static str` 的单一路径表达式）必为 const/static
/// 项引用（safe Rust 下无其他可能），静态初始化必然合法，与字面量同等
/// 零破坏；其余形态（调用表达式、多条语句、带分号）返回 None，静默走
/// 正常响应路径。
fn extract_static_str_literal(func: &syn::ItemFn) -> Option<proc_macro2::TokenStream> {
    if func.block.stmts.len() != 1 {
        return None;
    }
    if let syn::Stmt::Expr(expr, None) = &func.block.stmts[0] {
        match expr {
            syn::Expr::Lit(expr_lit) => {
                if let syn::Lit::Str(_) = &expr_lit.lit {
                    return Some(quote! { #expr_lit });
                }
            }
            // const/static 别名：裸路径（单段标识符或模块限定路径）同属
            // const 可求值形态
            syn::Expr::Path(expr_path) if expr_path.attrs.is_empty() => {
                return Some(quote! { #expr_path });
            }
            _ => {}
        }
    }
    None
}

/// 静态响应模板自动登记判定（仅 http_get 走本路径）：零参、同步、
/// 返回 `&'static str` 且函数体为单一字符串字面量或 const/static 别名
/// 裸路径。命中时生成
/// `StaticTemplateFlag` 的 inventory 提交（运行时收集进模板表；
/// 命中受服务端默认管线形态守卫约束，带 CORS/预处理等管线项的
/// 实例不会命中模板，语义无损）。带 `domain` 参数的路由不参与自动
/// 登记：模板快路径按 url_path 全局命中，会绕过域名分流直接应答。
fn static_template_flag_submit(
    req_name: &str,
    has_receiver: bool,
    is_async: bool,
    ret_type: &str,
    final_path_expr: &proc_macro2::TokenStream,
    root_fn: &syn::ItemFn,
    domain: Option<&str>,
) -> Option<proc_macro2::TokenStream> {
    if domain.is_some() {
        return None;
    }
    if req_name != "GET"
        || has_receiver
        || is_async
        || !(ret_type == "& 'static str" || ret_type == "&'static str")
    {
        return None;
    }
    extract_static_str_literal(root_fn).map(|body| {
        quote! { potato::inventory::submit!{potato::StaticTemplateFlag::new(#final_path_expr, #body)} }
    })
}

fn attr_last_ident(attr: &syn::Attribute) -> Option<String> {
    attr.meta
        .path()
        .segments
        .iter()
        .next_back()
        .map(|segment| segment.ident.to_string())
}

fn parse_arg_name_attr(attr: &syn::Attribute) -> Option<String> {
    if attr_last_ident(attr).as_deref() != Some("name") {
        return None;
    }
    attr.parse_args::<syn::LitStr>().ok().map(|lit| lit.value())
}

fn parse_hook_attr_items(attr: &syn::Attribute, attr_name: &str) -> Vec<Ident> {
    let parser = syn::punctuated::Punctuated::<Ident, syn::Token![,]>::parse_terminated;
    let idents = attr.parse_args_with(parser).unwrap_or_else(|err| {
        panic!("invalid `{attr_name}` annotation: {err}");
    });
    if idents.is_empty() {
        panic!("`{attr_name}` annotation requires at least one function name");
    }
    idents.into_iter().collect()
}

fn collect_handler_hooks(root_fn: &mut syn::ItemFn) -> (Vec<Ident>, Vec<Ident>) {
    enum HookKind {
        Pre,
        Post,
    }
    let mut hooks = vec![];
    let mut new_attrs = Vec::with_capacity(root_fn.attrs.len());
    for attr in root_fn.attrs.iter() {
        match attr_last_ident(attr).as_deref() {
            Some("preprocess") => {
                hooks.extend(
                    parse_hook_attr_items(attr, "preprocess")
                        .into_iter()
                        .map(|item| (HookKind::Pre, item)),
                );
            }
            Some("postprocess") => {
                hooks.extend(
                    parse_hook_attr_items(attr, "postprocess")
                        .into_iter()
                        .map(|item| (HookKind::Post, item)),
                );
            }
            _ => new_attrs.push(attr.clone()),
        }
    }
    root_fn.attrs = new_attrs;
    let mut preprocess_fns = vec![];
    let mut postprocess_fns = vec![];
    for (kind, hook) in hooks.into_iter() {
        match kind {
            HookKind::Pre => preprocess_fns.push(hook),
            HookKind::Post => postprocess_fns.push(hook),
        }
    }
    (preprocess_fns, postprocess_fns)
}

fn validate_preprocess_signature(root_fn: &syn::ItemFn) -> (String, bool, bool) {
    if root_fn.sig.inputs.is_empty() || root_fn.sig.inputs.len() > 3 {
        panic!("`preprocess` function must accept one to three arguments");
    }
    let mut arg_types = vec![];
    for arg in root_fn.sig.inputs.iter() {
        match arg {
            syn::FnArg::Typed(arg) => {
                arg_types.push(arg.ty.to_token_stream().to_string().type_simplify())
            }
            _ => panic!("`preprocess` function does not support receiver argument"),
        }
    }
    if arg_types[0] != "& mut HttpRequest" {
        panic!(
            "`preprocess` first argument type must be `&mut potato::HttpRequest`, got `{}`",
            arg_types[0]
        );
    }

    let has_once_cache = arg_types.iter().any(|t| t == "& mut OnceCache");
    let has_session_cache = arg_types.iter().any(|t| t == "& mut SessionCache");

    if arg_types.len() == 2 && !has_once_cache && !has_session_cache {
        panic!(
            "`preprocess` second argument type must be `&mut potato::OnceCache` or `&mut potato::SessionCache`, got `{}`",
            arg_types[1]
        );
    }
    if arg_types.len() == 3 {
        if !has_once_cache {
            panic!("`preprocess` must have `&mut potato::OnceCache` as one of the arguments");
        }
        if !has_session_cache {
            panic!("`preprocess` must have `&mut potato::SessionCache` as one of the arguments");
        }
    }

    let ret_type = root_fn
        .sig
        .output
        .to_token_stream()
        .to_string()
        .type_simplify();
    match &ret_type[..] {
        "Result<Option<HttpResponse>>" | "Option<HttpResponse>" | "Result<()>" | "()" => {}
        _ => panic!(
            "unsupported `preprocess` return type: `{ret_type}`, expected `anyhow::Result<Option<potato::HttpResponse>>`, `Option<potato::HttpResponse>`, `anyhow::Result<()>`, or `()`"
        ),
    }
    (ret_type, has_once_cache, has_session_cache)
}

fn validate_postprocess_signature(root_fn: &syn::ItemFn) -> (String, bool, bool) {
    if !(2..=4).contains(&root_fn.sig.inputs.len()) {
        panic!("`postprocess` function must accept two to four arguments");
    }
    let mut arg_types = vec![];
    for arg in root_fn.sig.inputs.iter() {
        match arg {
            syn::FnArg::Typed(arg) => {
                arg_types.push(arg.ty.to_token_stream().to_string().type_simplify())
            }
            _ => panic!("`postprocess` function does not support receiver argument"),
        }
    }
    if arg_types[0] != "& mut HttpRequest" {
        panic!(
            "`postprocess` first argument must be `&mut potato::HttpRequest`, got `{}`",
            arg_types[0]
        );
    }
    if arg_types[1] != "& mut HttpResponse" {
        panic!(
            "`postprocess` second argument must be `&mut potato::HttpResponse`, got `{}`",
            arg_types[1]
        );
    }

    let remaining_args = &arg_types[2..];
    let has_once_cache = remaining_args.iter().any(|t| t == "& mut OnceCache");
    let has_session_cache = remaining_args.iter().any(|t| t == "& mut SessionCache");

    if arg_types.len() == 3 && !has_once_cache && !has_session_cache {
        panic!(
            "`postprocess` third argument must be `&mut potato::OnceCache` or `&mut potato::SessionCache`, got `{}`",
            arg_types[2]
        );
    }
    if arg_types.len() == 4 && (!has_once_cache || !has_session_cache) {
        panic!(
            "`postprocess` with 4 arguments must have both `&mut potato::OnceCache` and `&mut potato::SessionCache`"
        );
    }

    let ret_type = root_fn
        .sig
        .output
        .to_token_stream()
        .to_string()
        .type_simplify();
    match &ret_type[..] {
        "Result<()>" | "()" => {}
        _ => panic!(
            "unsupported `postprocess` return type: `{ret_type}`, expected `anyhow::Result<()>` or `()`"
        ),
    }
    (ret_type, has_once_cache, has_session_cache)
}

fn preprocess_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return input;
    }
    let root_fn = syn::parse_macro_input!(input as syn::ItemFn);
    let fn_name = root_fn.sig.ident.clone();
    let wrap_name = format_ident!("__potato_preprocess_adapter_{}", fn_name);
    let wrap_name_inner = format_ident!("__potato_preprocess_adapter_inner_{}", fn_name);
    let is_async = root_fn.sig.asyncness.is_some();
    let (ret_type, has_once_cache, has_session_cache) = validate_preprocess_signature(&root_fn);

    // 缓存形参/实参片段按组合派生（preprocess/postprocess 共用 helper）
    let (sig_params, call_args, unwrap_args) =
        cache_adapter_fragments(has_once_cache, has_session_cache);
    let wrap_signature = quote! {
        async fn #wrap_name_inner(
            req: &mut potato::HttpRequest,
            #(#sig_params,)*
        ) -> anyhow::Result<Option<potato::HttpResponse>>
    };

    let call = if is_async {
        quote! { #fn_name(req, #(#call_args,)*).await }
    } else {
        quote! { #fn_name(req, #(#call_args,)*) }
    };
    let call_body = match &ret_type[..] {
        "Result<Option<HttpResponse>>" => quote! { #call },
        "Option<HttpResponse>" => quote! { Ok(#call) },
        "Result<()>" => quote! { #call.map(|_| None) },
        "()" => quote! { { #call; Ok(None) } },
        _ => unreachable!(),
    };

    // 生成wrapper函数，根据cache需求调用inner函数
    let wrapper_body = quote! { #wrap_name_inner(req, #(#unwrap_args,)*).await };

    quote! {
        #root_fn

        #[doc(hidden)]
        #wrap_signature {
            #call_body
        }

        #[doc(hidden)]
        pub fn #wrap_name<'a>(
            req: &'a mut potato::HttpRequest,
            once_cache: Option<&'a mut potato::OnceCache>,
            session_cache: Option<&'a mut potato::SessionCache>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Option<potato::HttpResponse>>> + Send + 'a>> {
            Box::pin(async move {
                #wrapper_body
            })
        }
    }
    .into()
}

fn postprocess_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return input;
    }
    let root_fn = syn::parse_macro_input!(input as syn::ItemFn);
    let fn_name = root_fn.sig.ident.clone();
    let wrap_name = format_ident!("__potato_postprocess_adapter_{}", fn_name);
    let wrap_name_inner = format_ident!("__potato_postprocess_adapter_inner_{}", fn_name);
    let is_async = root_fn.sig.asyncness.is_some();
    let (ret_type, has_once_cache, has_session_cache) = validate_postprocess_signature(&root_fn);

    // 缓存形参/实参片段按组合派生（preprocess/postprocess 共用 helper）
    let (sig_params, call_args, unwrap_args) =
        cache_adapter_fragments(has_once_cache, has_session_cache);
    let wrap_signature = quote! {
        async fn #wrap_name_inner(
            req: &mut potato::HttpRequest,
            res: &mut potato::HttpResponse,
            #(#sig_params,)*
        ) -> anyhow::Result<()>
    };

    let call = if is_async {
        quote! { #fn_name(req, res, #(#call_args,)*).await }
    } else {
        quote! { #fn_name(req, res, #(#call_args,)*) }
    };
    let call_body = match &ret_type[..] {
        "Result<()>" => quote! { #call },
        "()" => quote! { { #call; Ok(()) } },
        _ => unreachable!(),
    };

    // 生成wrapper函数，根据cache需求调用inner函数
    let wrapper_body = quote! { #wrap_name_inner(req, res, #(#unwrap_args,)*).await };

    quote! {
        #root_fn

        #[doc(hidden)]
        #wrap_signature {
            #call_body
        }

        #[doc(hidden)]
        pub fn #wrap_name<'a>(
            req: &'a mut potato::HttpRequest,
            res: &'a mut potato::HttpResponse,
            once_cache: Option<&'a mut potato::OnceCache>,
            session_cache: Option<&'a mut potato::SessionCache>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
            Box::pin(async move {
                #wrapper_body
            })
        }
    }
    .into()
}

fn http_handler_macro(attr: TokenStream, input: TokenStream, req_name: &str) -> TokenStream {
    let req_name_str = req_name;
    let req_name = Ident::new(req_name, Span::call_site());

    // 只解析一次函数；同时检查是否有 receiver（&self / &mut self）
    let mut root_fn = syn::parse_macro_input!(input as syn::ItemFn);
    // 位置铁律（§3.3）：#[graphql] 必须写在 #[http_*] 上面（属性宏自上而下
    // 展开）；此处尚见 #[graphql] 标注即反写形态，定向报错
    for attr in root_fn.attrs.iter() {
        let p = attr.path().to_token_stream().to_string();
        if p.rsplit("::").next() == Some("graphql") {
            panic!(
                "#[graphql] must be placed ABOVE #[http_*] (attribute macros expand top-down); move it above so the return type is translated first"
            );
        }
    }
    let has_receiver = root_fn
        .sig
        .inputs
        .iter()
        .any(|arg| matches!(arg, syn::FnArg::Receiver(_)));

    let parsed_attr = parse_route_path_attr(attr.into());
    let route_domain = parsed_attr.domain;
    let route_path = {
        let route_path = parsed_attr.path;

        // 如果是 controller 方法，需要处理路径拼接
        let route_path = if has_receiver {
            if route_path.is_empty() {
                String::new()
            } else {
                route_path
            }
        } else {
            if route_path.is_empty() {
                panic!("`path` argument is required for non-controller methods");
            }
            route_path
        };

        if !route_path.is_empty() && !route_path.starts_with('/') {
            panic!("route path must start with '/'");
        }
        route_path
    };

    // 解析函数上的 #[potato::header(...)] 标注
    let mut fn_headers: Vec<(String, String)> = Vec::new();
    let mut cors_config: Option<CorsAttrConfig> = None;
    let mut max_concurrency: Option<usize> = None;
    let mut remaining_attrs = Vec::new();

    for attr in root_fn.attrs.iter() {
        // header 标注（支持 #[header(...)] 和 #[potato::header(...)] 两种形式）
        if is_potato_attr(attr, "header") {
            if let syn::Meta::List(meta_list) = &attr.meta {
                // 解析 header(Cache_Control = "no-store, no-cache, max-age=0") 或 header(Custom("key") = "value")
                if let Ok((key, value)) = parse_header_attr(&meta_list.tokens) {
                    fn_headers.push((key, value));
                }
            }
            continue;
        }

        // cors 标注
        if is_potato_attr(attr, "cors") {
            if let syn::Meta::List(meta_list) = &attr.meta {
                cors_config = Some(parse_cors_attr(&meta_list.tokens));
            } else {
                // 无参数时使用最小限制配置
                cors_config = Some(CorsAttrConfig::default());
            }
            continue;
        }

        // max_concurrency 标注
        if is_potato_attr(attr, "max_concurrency") {
            if let syn::Meta::List(meta_list) = &attr.meta {
                let tokens = &meta_list.tokens;
                if let Ok(lit_int) = syn::parse2::<syn::LitInt>(tokens.clone()) {
                    if let Ok(val) = lit_int.base10_parse::<usize>() {
                        if val == 0 {
                            panic!("max_concurrency must be greater than 0");
                        }
                        max_concurrency = Some(val);
                    } else {
                        panic!("invalid max_concurrency value");
                    }
                } else {
                    panic!(
                        "max_concurrency requires a numeric value, e.g., #[max_concurrency(10)]"
                    );
                }
            } else if let syn::Meta::NameValue(name_value) = &attr.meta {
                if let syn::Expr::Lit(expr_lit) = &name_value.value {
                    if let syn::Lit::Int(lit_int) = &expr_lit.lit {
                        if let Ok(val) = lit_int.base10_parse::<usize>() {
                            if val == 0 {
                                panic!("max_concurrency must be greater than 0");
                            }
                            max_concurrency = Some(val);
                        } else {
                            panic!("invalid max_concurrency value");
                        }
                    } else {
                        panic!("max_concurrency requires a numeric value");
                    }
                } else {
                    panic!("max_concurrency requires a numeric value");
                }
            } else {
                panic!("max_concurrency requires a numeric value, e.g., #[max_concurrency(10)]");
            }
            continue;
        }

        remaining_attrs.push(attr.clone());
    }

    let all_headers = fn_headers;

    root_fn.attrs = remaining_attrs;
    let (preprocess_fns, postprocess_fns) = collect_handler_hooks(&mut root_fn);

    // 检测handler自身是否需要缓存
    let handler_has_once_cache = root_fn.sig.inputs.iter().any(|arg| {
        if let syn::FnArg::Typed(arg) = arg {
            arg.ty.to_token_stream().to_string().type_simplify() == "& mut OnceCache"
        } else {
            false
        }
    });
    let handler_has_session_cache = root_fn.sig.inputs.iter().any(|arg| {
        if let syn::FnArg::Typed(arg) = arg {
            arg.ty.to_token_stream().to_string().type_simplify() == "& mut SessionCache"
        } else {
            false
        }
    });

    // need_* 只取决于 handler 自身参数：preprocess/postprocess 钩子需要的
    // 缓存由钩子自己的参数声明；handler 不需要缓存时不强制要求
    // Authorization header，避免给无需认证的 handler 强加认证要求
    let need_once_cache = handler_has_once_cache;
    let need_session_cache = handler_has_session_cache;

    let preprocess_adapters: Vec<Ident> = preprocess_fns
        .iter()
        .map(|name| format_ident!("__potato_preprocess_adapter_{}", name))
        .collect();
    let postprocess_adapters: Vec<Ident> = postprocess_fns
        .iter()
        .map(|name| format_ident!("__potato_postprocess_adapter_{}", name))
        .collect();
    let doc_show = {
        let mut doc_show = true;
        for attr in root_fn.attrs.iter() {
            if attr.meta.path().get_ident().map(|p| p.to_string()) == Some("doc".to_string()) {
                if let Ok(meta_list) = attr.meta.require_list() {
                    if meta_list.tokens.to_string() == "hidden" {
                        doc_show = false;
                        break;
                    }
                }
            }
        }
        doc_show
    };
    let doc_auth = need_session_cache;
    let doc_summary = {
        let mut docs = vec![];
        for attr in root_fn.attrs.iter() {
            if let Ok(attr) = attr.meta.require_name_value() {
                if attr.path.get_ident().map(|p| p.to_string()) == Some("doc".to_string()) {
                    let mut doc = attr.value.to_token_stream().to_string();
                    if doc.starts_with('\"') {
                        doc.remove(0);
                        doc.pop();
                    }
                    docs.push(doc);
                }
            }
        }
        if docs.iter().all(|d| d.starts_with(' ')) {
            for doc in docs.iter_mut() {
                doc.remove(0);
            }
        }
        docs.join("\n")
    };
    let doc_desp = "";
    let fn_name = root_fn.sig.ident.clone();
    let is_async = root_fn.sig.asyncness.is_some();

    // 生成最终路径（如果是 controller 方法，需要拼接）
    // 注意：由于路由注册需要编译期常量，路径拼接必须在宏展开时完成
    // 但 controller 宏和 http_get 宏是独立展开的，无法直接共享信息
    // 因此这里采用简化方案：直接使用 route_path，路径拼接由用户保证正确
    let final_path = if has_receiver {
        // Controller 方法：此处无法获取 controller base path，
        // 要求用户必须指定完整路径
        if route_path.is_empty() {
            panic!("Controller methods must specify a path (e.g., #[potato::http_get(\"/\")])");
        } else {
            route_path
        }
    } else {
        if route_path.is_empty() {
            panic!("`path` argument is required for non-controller methods");
        }
        route_path
    };

    let final_path_expr = quote! { #final_path };

    // 解析路径模板 `{name}` 参数段，并校验与函数参数一一对应
    let path_params = parse_path_params(&final_path);
    let fn_arg_name_strs: Vec<String> = root_fn
        .sig
        .inputs
        .iter()
        .filter_map(|arg| match arg {
            syn::FnArg::Typed(arg) => {
                let pat_str = arg.pat.to_token_stream().to_string();
                Some(
                    pat_str
                        .strip_prefix("mut ")
                        .unwrap_or(&pat_str[..])
                        .to_string(),
                )
            }
            _ => None,
        })
        .collect();
    for name in &path_params {
        if !fn_arg_name_strs.iter().any(|arg_name| arg_name == name) {
            panic!(
                "route `{final_path}` declares {{{name}}} but handler has no matching argument"
            );
        }
    }

    // 生成 tag 表达式（controller 方法的 tag 在 impl controller 宏展开时以类型名指定）
    let tag_expr = quote! { "" };

    // graphql 返回形态需在参数提取前判定（graphql 通道的参数走 variables
    // 按名提取，非 body_pairs/url_query）
    let ret_type = root_fn
        .sig
        .output
        .to_token_stream()
        .to_string()
        .type_simplify();
    let ret_is_graphql = parse_graphql_ret(&ret_type).is_some();

    let wrap_func_name = random_ident();
    let mut args = vec![];
    let mut arg_names = vec![];
    let mut arg_types = vec![];
    let mut doc_args = vec![];
    // graphql WS 订阅闭包的参数提取片段（与 args 顺序对齐；ws_ok = 全部
    // 参数可从 subscribe payload 的 variables 提取）
    let mut ws_lets: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut ws_call_args: Vec<Option<proc_macro2::TokenStream>> = Vec::new();
    let mut ws_ok = true;
    for arg in root_fn.sig.inputs.iter() {
        // 支持 receiver 参数（&self / &mut self）- controller 方法
        if let syn::FnArg::Receiver(_receiver) = arg {
            // 跳过 receiver，不生成参数绑定代码
            // controller 实例将在包装函数中创建
            continue;
        }

        if let syn::FnArg::Typed(arg) = arg {
            let arg_type_str = arg
                .ty
                .as_ref()
                .to_token_stream()
                .to_string()
                .type_simplify();
            let arg_name_str = arg.pat.to_token_stream().to_string();
            let arg_query_name = arg
                .attrs
                .iter()
                .find_map(parse_arg_name_attr)
                .unwrap_or_else(|| arg_name_str.clone());
            // 路径参数：参数名（mut 前缀剥除）命中路径模板 `{name}` 段时，
            // 生成从 req.path_param 提取并解析的专用代码，不走 query/body
            let arg_name_norm = arg_name_str
                .strip_prefix("mut ")
                .unwrap_or(&arg_name_str[..])
                .to_string();
            let arg_path_param = path_params
                .iter()
                .find(|param| **param == arg_name_norm)
                .map(|param| param.as_str());
            let arg_value = if let Some(path_param) = arg_path_param {
                if !ARG_TYPES.contains(arg_type_str.as_str()) {
                    panic!(
                        "path parameter {{{path_param}}} in route `{final_path}` has unsupported type `{arg_type_str}`; supported: String / bool / numeric types"
                    );
                }
                doc_args.push(json!(
                    { "name": path_param, "type": arg_type_str, "required": true, "in": "path" }
                ));
                if arg_type_str == "String" {
                    quote! {
                        match req.path_param(#path_param) {
                            Some(__potato_val) => __potato_val.into_owned(),
                            None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #path_param)),
                        }
                    }
                } else {
                    quote! {
                        match req.path_param(#path_param) {
                            Some(__potato_val) => match __potato_val.parse() {
                                Ok(__potato_parsed) => __potato_parsed,
                                Err(_) => return potato::HttpResponse::bad_request(format!("arg[{}] is not {} type", #path_param, #arg_type_str)),
                            },
                            None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #path_param)),
                        }
                    }
                }
            } else {
                match &arg_type_str[..] {
                "& GraphqlContext" => {
                    // 注入请求级执行上下文（§3.2/§4：声明即可见用户传递的
                    // 选择集与参数，豁免 variables 按名提取，不进 swagger 文档）
                    quote! { &__potato_gql_parsed.context() }
                }
                "& mut HttpRequest" => quote! { req },
                "& mut OnceCache" => {
                    quote! { __potato_once_cache.as_mut().expect("OnceCache not available") }
                }
                "& mut SessionCache" => {
                    quote! { __potato_session_cache.as_mut().expect("SessionCache not available") }
                }
                "PostFile" => {
                    doc_args.push(json!({ "name": arg_name_str, "type": arg_type_str }));
                    quote! {
                        match req.body_files.get(&potato::hipstr::HipStr::from(#arg_query_name)).cloned() {
                            Some(file) => file,
                            None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #arg_query_name)),
                        }
                    }
                }
                "chrono::NaiveDateTime" | "NaiveDateTime" => {
                    doc_args.push(
                        json!({ "name": arg_query_name, "type": arg_type_str, "required": true }),
                    );
                    quote! {
                        {
                            let __potato_raw = match req.body_pairs
                                .get(&potato::hipstr::HipStr::from(#arg_query_name))
                                .map(|p| p.to_string()) {
                                Some(val) => val,
                                None => match req.url_query
                                    .get(&potato::hipstr::HipStr::from(#arg_query_name))
                                    .map(|p| p.as_str().to_string()) {
                                    Some(val) => val,
                                    None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #arg_query_name)),
                                },
                            };
                            match chrono::NaiveDateTime::parse_from_str(&__potato_raw, "%Y-%m-%d %H:%M:%S") {
                                Ok(val) => val,
                                Err(_) => return potato::HttpResponse::bad_request(format!("arg[{}] is not {} type", #arg_query_name, #arg_type_str)),
                            }
                        }
                    }
                }
                "Option<chrono::NaiveDateTime>" | "Option<NaiveDateTime>" => {
                    doc_args.push(
                        json!({ "name": arg_query_name, "type": arg_type_str, "required": false }),
                    );
                    quote! {
                        match req.body_pairs
                            .get(&potato::hipstr::HipStr::from(#arg_query_name))
                            .map(|p| p.to_string())
                            .or_else(|| req.url_query
                                .get(&potato::hipstr::HipStr::from(#arg_query_name))
                                .map(|p| p.as_str().to_string()))
                        {
                            Some(val) if !val.is_empty() => {
                                match chrono::NaiveDateTime::parse_from_str(&val, "%Y-%m-%d %H:%M:%S") {
                                    Ok(val) => Some(val),
                                    Err(_) => return potato::HttpResponse::bad_request(format!("arg[{}] is not {} type", #arg_query_name, #arg_type_str)),
                                }
                            }
                            Some(_) | None => None,
                        }
                    }
                }
                arg_type_str if ARG_TYPES.contains(arg_type_str) => {
                    doc_args.push(
                        json!({ "name": arg_query_name, "type": arg_type_str, "required": true }),
                    );
                    if ret_is_graphql {
                        // graphql 通道：参数从请求 variables 按名提取（§5.8；
                        // var_get 已完成类型转换，无需再 parse）
                        args.push(quote! {
                            match potato::graphql::var_get(__potato_gql_parsed.variables(), #arg_query_name) {
                                std::result::Result::Ok(__potato_val) => __potato_val,
                                std::result::Result::Err(__potato_err) => {
                                    return potato::HttpResponse::bad_request(__potato_err.message)
                                }
                            }
                        });
                        arg_names.push(random_ident());
                        arg_types.push(arg_type_str.to_string());
                        // WS 闭包片段（下方公共逻辑复用 arg_types/arg_names）
                        let ws_binding = arg_names.last().cloned().expect("just pushed");
                        ws_lets.push(quote! {
                            let #ws_binding = match potato::graphql::var_get(__gq.variables(), #arg_query_name) {
                                std::result::Result::Ok(__potato_ws_val) => __potato_ws_val,
                                std::result::Result::Err(__potato_ws_err) => {
                                    return std::result::Result::Err(std::vec![__potato_ws_err]);
                                }
                            };
                        });
                        ws_call_args.push(Some(quote! { #ws_binding }));
                        continue;
                    }
                    let mut arg_value = quote! {
                        match req.body_pairs
                            .get(&potato::hipstr::HipStr::from(#arg_query_name))
                            .map(|p| p.to_string()) {
                            Some(val) => val,
                            None => match req.url_query
                                .get(&potato::hipstr::HipStr::from(#arg_query_name))
                                .map(|p| p.as_str().to_string()) {
                                Some(val) => val,
                                None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #arg_query_name)),
                            },
                        }
                    };
                    if arg_type_str != "String" {
                        arg_value = quote! {
                            match #arg_value.parse() {
                                Ok(val) => val,
                                Err(err) => return potato::HttpResponse::bad_request(format!("arg[{}] is not {} type", #arg_query_name, #arg_type_str)),
                            }
                        }
                    }
                    arg_value
                }
                    _ => panic!("unsupported arg type: [{arg_type_str}]"),
                }
            };
            args.push(arg_value);
            arg_names.push(random_ident());
            // 保存参数类型信息，用于后续生成 call_expr
            arg_types.push(arg_type_str);
            // graphql WS 闭包片段：按参数类型判定可提取性
            let ws_binding = arg_names.last().cloned().expect("just pushed");
            let arg_type_str = arg_types.last().cloned().expect("just pushed");
            if arg_type_str == "& GraphqlContext" {
                ws_call_args.push(Some(quote! { &__gq.context() }));
                ws_lets.push(quote! {});
            } else if matches!(
                arg_type_str.as_str(),
                "& mut HttpRequest"
                    | "& mut OnceCache"
                    | "& mut SessionCache"
                    | "PostFile"
                    | "Option<chrono::NaiveDateTime>"
                    | "Option<NaiveDateTime>"
            ) {
                ws_ok = false;
                ws_call_args.push(None);
                ws_lets.push(quote! {});
            } else if arg_type_str == "chrono::NaiveDateTime"
                || arg_type_str == "NaiveDateTime"
                || ARG_TYPES.contains(arg_type_str.as_str())
            {
                ws_lets.push(quote! {
                    let #ws_binding = match potato::graphql::var_get(__gq.variables(), #arg_query_name) {
                        std::result::Result::Ok(__potato_ws_val) => __potato_ws_val,
                        std::result::Result::Err(__potato_ws_err) => {
                            return std::result::Result::Err(std::vec![__potato_ws_err]);
                        }
                    };
                });
                ws_call_args.push(Some(quote! { #ws_binding }));
            } else {
                ws_ok = false;
                ws_call_args.push(None);
                ws_lets.push(quote! {});
            }
        }
    }
    let wrap_func_name2 = random_ident();
    let ws_branch: Option<proc_macro2::TokenStream> = if !ret_is_graphql {
        None
    } else if !ws_ok {
        Some(quote! {
            potato::graphql::errors_response(std::vec![potato::graphql::GraphqlError::new(
                "websocket subscriptions are not supported for this handler",
            )])
        })
    } else {
        let ws_call_args: Vec<_> = ws_call_args
            .into_iter()
            .map(|a| a.expect("ws_ok implies Some"))
            .collect();
        let base = quote! { #fn_name(#(#ws_call_args),*) };
        let ws_call = if is_async {
            quote! { #base.await }
        } else {
            base
        };
        let ret_map = match parse_graphql_ret(&ret_type) {
            Some(GraphqlRetShape::Plain) => quote! {
                std::result::Result::<_, std::vec::Vec<potato::graphql::GraphqlError>>::Ok(
                    __potato_gql_ws_ret,
                )
            },
            _ => quote! {
                match __potato_gql_ws_ret {
                    std::result::Result::Ok(__potato_gql_ws_ok) => {
                        std::result::Result::Ok(__potato_gql_ws_ok)
                    }
                    std::result::Result::Err(__potato_gql_ws_err) => {
                        std::result::Result::Err(std::vec![
                            potato::graphql::GraphqlError::new(format!(
                                "{__potato_gql_ws_err:#}"
                            ))
                        ])
                    }
                }
            },
        };
        Some(quote! {
            let __potato_ws_handler: potato::graphql::WsHandler<_> = std::sync::Arc::new(
                move |__gq: potato::graphql::GqlRequest| {
                    std::boxed::Box::pin(async move {
                        #(#ws_lets)*
                        let __gq_ctx = __gq.context();
                        let __potato_gql_ws_ret = #ws_call;
                        #ret_map
                    })
                },
            );
            potato::graphql::ws_entry(req, __potato_ws_handler).await
        })
    };

    // 为每个参数生成调用代码
    let call_args: Vec<_> = args
        .iter()
        .enumerate()
        .map(|(i, _arg)| {
            let arg_name = &arg_names[i];
            let arg_type = &arg_types[i];
            // 对于 HttpRequest，直接使用 req，不要通过中间变量
            if arg_type == "& mut HttpRequest" {
                quote! { req }
            } else if arg_type == "& GraphqlContext" {
                quote! { &__potato_gql_parsed.context() }
            } else {
                quote! { #arg_name }
            }
        })
        .collect();

    // 生成调用表达式（controller 方法与普通函数的展开完全一致，方法解析交给
    // 生成的调用上下文；暂不支持 controller 字段注入）
    let call_expr = match args.len() {
        0 => quote! { #fn_name() },
        1 => {
            let arg_name = &arg_names[0];
            let arg = &args[0];
            let arg_type = &arg_types[0];
            // HttpRequest 与 GraphqlContext 注入直内联：注入表达式的临时值
            // 活到调用语句末，经 let 中转会撞临时借用跨语句（E0716）
            if arg_type == "& mut HttpRequest" {
                quote! { #fn_name(req) }
            } else if arg_type == "& GraphqlContext" {
                quote! { #fn_name(&__potato_gql_parsed.context()) }
            } else {
                quote! {{
                    let #arg_name = #arg;
                    #fn_name(#arg_name)
                }}
            }
        }
        _ => {
            // 只为非注入类型（HttpRequest / GraphqlContext）的参数创建中间变量
            let let_bindings: Vec<_> = arg_types
                .iter()
                .zip(arg_names.iter())
                .zip(args.iter())
                .filter(|((arg_type, _), _)| {
                    *arg_type != "& mut HttpRequest" && *arg_type != "& GraphqlContext"
                })
                .map(|((_, arg_name), arg)| quote! { let #arg_name = #arg; })
                .collect();

            quote! {{
                #(#let_bindings)*
                #fn_name(#(#call_args),*)
            }}
        }
    };
    let handler_wrap_func_body = generate_response_handler(call_expr, &ret_type, is_async, ws_branch);
    let doc_args = serde_json::to_string(&doc_args).unwrap();

    // 生成添加headers的代码
    let add_headers_code = if all_headers.is_empty() {
        quote! {}
    } else {
        let header_statements = all_headers.iter().map(|(key, value)| {
            // 将下划线转换为HTTP标准命名 (例如 Cache_Control -> Cache-Control)
            let http_key = key.replace("_", "-");
            quote! {
                __potato_response.add_header(
                    std::borrow::Cow::Borrowed(#http_key),
                    std::borrow::Cow::Borrowed(#value)
                );
            }
        });
        quote! {
            #(#header_statements)*
        }
    };

    // 如果存在CORS配置,生成CORS headers注入代码
    let cors_headers_code = if let Some(cors) = &cors_config {
        let mut statements = vec![];

        // origin: 默认"*"
        let origin_val = cors.origin.as_deref().unwrap_or("*");
        statements.push(quote! {
            __potato_response.add_header(
                "Access-Control-Allow-Origin".into(),
                #origin_val.into()
            );
        });

        // methods: 仅在用户指定时添加,否则由OPTIONS请求自动计算
        if let Some(ref methods) = cors.methods {
            let mut methods_list: Vec<&str> = methods.split(',').map(|s| s.trim()).collect();
            if !methods_list.contains(&"HEAD") {
                methods_list.push("HEAD");
            }
            if !methods_list.contains(&"OPTIONS") {
                methods_list.push("OPTIONS");
            }
            let methods_str = methods_list.join(",");
            statements.push(quote! {
                __potato_response.add_header(
                    "Access-Control-Allow-Methods".into(),
                    #methods_str.into()
                );
            });
        }

        // headers: 默认"*"
        let headers_val = cors.headers.as_deref().unwrap_or("*");
        statements.push(quote! {
            __potato_response.add_header(
                "Access-Control-Allow-Headers".into(),
                #headers_val.into()
            );
        });

        // max_age: 默认"86400"
        if let Some(ref max_age) = cors.max_age {
            statements.push(quote! {
                __potato_response.add_header(
                    "Access-Control-Max-Age".into(),
                    #max_age.into()
                );
            });
        } else {
            statements.push(quote! {
                __potato_response.add_header(
                    "Access-Control-Max-Age".into(),
                    "86400".into()
                );
            });
        }

        if cors.credentials {
            statements.push(quote! {
                __potato_response.add_header(
                    "Access-Control-Allow-Credentials".into(),
                    "true".into()
                );
            });
        }

        if let Some(ref expose_headers) = cors.expose_headers {
            statements.push(quote! {
                __potato_response.add_header(
                    "Access-Control-Expose-Headers".into(),
                    #expose_headers.into()
                );
            });
        }

        quote! { #(#statements)* }
    } else {
        quote! {}
    };

    // 如果存在CORS配置且是PUT/POST/DELETE,自动生成HEAD handler
    let auto_head_handler = if cors_config.is_some()
        && (req_name == "POST" || req_name == "PUT" || req_name == "DELETE")
    {
        let head_wrap_name = format_ident!("__potato_cors_head_{}", fn_name);
        Some(quote! {
            #[doc(hidden)]
            fn #head_wrap_name(req: &mut potato::HttpRequest) -> potato::HttpResponse {
                // HEAD请求直接返回空响应,不执行原handler
                // CORS headers会通过postprocess机制自动添加
                potato::HttpResponse::html("")
            }
        })
    } else {
        None
    };

    // 如果指定了max_concurrency,生成静态信号量
    let semaphore_static = if let Some(max_conn) = max_concurrency {
        let semaphore_name =
            format_ident!("__POTATO_SEMAPHORE_{}", fn_name.to_string().to_uppercase());
        Some(quote! {
            #[doc(hidden)]
            #[allow(non_upper_case_globals)]
            static #semaphore_name: std::sync::LazyLock<tokio::sync::Semaphore> =
                std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(#max_conn));
        })
    } else {
        None
    };

    // 统一生成包装函数体（有/无信号量共用一套流程）：差异仅在 permit 的
    // 获取/释放两处——postprocess 出错提前返回前与函数结尾各释放一次；
    // 结尾释放必须位于 apply_cookies 之后，SessionCache 的 Set-Cookie
    // 才能写入响应。
    let (permit_acquire, permit_drop_err, permit_drop_end) = if max_concurrency.is_some() {
        let semaphore_name =
            format_ident!("__POTATO_SEMAPHORE_{}", fn_name.to_string().to_uppercase());
        (
            quote! { let __potato_permit = #semaphore_name.acquire().await; },
            quote! { drop(__potato_permit); },
            quote! { drop(__potato_permit); },
        )
    } else {
        (quote! {}, quote! {}, quote! {})
    };

    let wrap_func_body = quote! {
        #permit_acquire

        // 自定义错误处理器：进程内唯一，经 LazyLock 首次访问时从 inventory
        // 收集一次，避免每次请求重复遍历
        static __POTATO_ERROR_HANDLER: std::sync::LazyLock<Option<potato::ErrorHandler>> =
            std::sync::LazyLock::new(|| {
                let mut handler = None;
                for flag in potato::inventory::iter::<potato::ErrorHandlerFlag> {
                    handler = Some(flag.handler.clone());
                    break;
                }
                handler
            });
        let __potato_error_handler: Option<potato::ErrorHandler> =
            __POTATO_ERROR_HANDLER.clone();

        // 按需创建缓存对象
        let mut __potato_once_cache: Option<potato::OnceCache> = if #need_once_cache {
            Some(potato::OnceCache::new())
        } else {
            None
        };
        let mut __potato_session_cache: Option<potato::SessionCache> = if #need_session_cache {
            // 从 Authorization header 中提取 Bearer token 并加载 session
            if let Some(h) = req.headers.get(&potato::utils::refstr::HeaderOrHipStr::from_str("Authorization")) {
                let header_value = h.as_str();
                if let Some(token) = header_value.strip_prefix("Bearer ") {
                    potato::SessionCache::from_token(token).await.ok()
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // 如果 handler 需要 SessionCache 但没有提供 Authorization header，返回 401
        if #need_session_cache && __potato_session_cache.is_none() {
            let mut __potato_resp = potato::HttpResponse::text("Unauthorized: Missing or invalid Authorization header");
            __potato_resp.http_code = 401;
            return __potato_resp;
        }

        // 自动解析请求中的Cookie
        if let Some(ref mut session_cache) = __potato_session_cache {
            if let Some(cookie_header) = req.headers.get(&potato::utils::refstr::HeaderOrHipStr::from_str("Cookie")) {
                session_cache.parse_request_cookies(cookie_header.as_str());
            }
        }

        let mut __potato_pre_response: Option<potato::HttpResponse> = None;
        #(
            if __potato_pre_response.is_none() {
                __potato_pre_response = match #preprocess_adapters(
                    req,
                    __potato_once_cache.as_mut(),
                    __potato_session_cache.as_mut(),
                ).await {
                    Ok(Some(ret)) => Some(ret),
                    Ok(None) => None,
                    Err(err) => {
                        let handler = &__potato_error_handler;
                        Some(match handler {
                            Some(potato::ErrorHandler::Async(h)) => h(req, err).await,
                            Some(potato::ErrorHandler::Sync(h)) => h(req, err),
                            None => potato::HttpResponse::error("Internal Server Error"),
                        })
                    }
                };
            }
        )*

        let mut __potato_response = match __potato_pre_response {
            Some(ret) => ret,
            None => match #handler_wrap_func_body {
                Ok(resp) => resp,
                Err(err) => {
                    let handler = &__potato_error_handler;
                    match handler {
                        Some(potato::ErrorHandler::Async(h)) => h(req, err).await,
                        Some(potato::ErrorHandler::Sync(h)) => h(req, err),
                        None => potato::HttpResponse::error("Internal Server Error"),
                    }
                }
            },
        };

        #(
            if let Err(err) = #postprocess_adapters(
                req,
                &mut __potato_response,
                __potato_once_cache.as_mut(),
                __potato_session_cache.as_mut(),
            ).await {
                #permit_drop_err
                let handler = &__potato_error_handler;
                return match handler {
                    Some(potato::ErrorHandler::Async(h)) => h(req, err).await,
                    Some(potato::ErrorHandler::Sync(h)) => h(req, err),
                    None => potato::HttpResponse::error("Internal Server Error"),
                };
            }
        )*

        #add_headers_code
        #cors_headers_code

        // 自动应用SessionCache中的cookies到响应
        if let Some(ref session_cache) = __potato_session_cache {
            session_cache.apply_cookies(&mut __potato_response);
        }

        #permit_drop_end
        __potato_response
    };

    let handler_definition = if !is_async
        && max_concurrency.is_none()
        && !need_once_cache
        && !need_session_cache
        && preprocess_adapters.is_empty()
        && postprocess_adapters.is_empty()
        && !ret_is_graphql
    {
        quote! {
            #[doc(hidden)]
            fn #wrap_func_name2(req: &mut potato::HttpRequest) -> potato::HttpResponse {
                let mut __potato_response = match #handler_wrap_func_body {
                    Ok(resp) => resp,
                    // 错误链可能包含内部路径/上游信息：详情只进日志，对外返回通用文案
                    Err(err) => {
                        eprintln!("[potato] handler error: {err}");
                        potato::HttpResponse::error("Internal Server Error")
                    }
                };
                #add_headers_code
                #cors_headers_code
                __potato_response
            }
        }
    } else {
        let wrapper_sig = quote! { fn #wrap_func_name(req: &mut potato::HttpRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::HttpResponse> + Send + '_>> };
        quote! {
            #[doc(hidden)]
            async fn #wrap_func_name2(req: &mut potato::HttpRequest) -> potato::HttpResponse {
                #wrap_func_body
            }

            #[doc(hidden)]
            #wrapper_sig {
                Box::pin(#wrap_func_name2(req))
            }
        }
    };
    let handler_call = if !is_async
        && max_concurrency.is_none()
        && !need_once_cache
        && !need_session_cache
        && preprocess_adapters.is_empty()
        && postprocess_adapters.is_empty()
        && !ret_is_graphql
    {
        quote! { potato::HttpHandler::Sync(#wrap_func_name2) }
    } else {
        quote! { potato::HttpHandler::Async(#wrap_func_name) }
    };
    let static_template_submit = static_template_flag_submit(
        req_name_str,
        has_receiver,
        is_async,
        &ret_type,
        &final_path_expr,
        &root_fn,
        route_domain.as_deref(),
    );
    // 常函数登记（`const fn` 标识）：宏展开期额外生成 const item 强制
    // 编译期求值 handler——「输出恒定」由语言 const eval 背书（运行期
    // 可变 static 内容读取等恒定性破坏形态直接编译报错，'static 引用
    // 穿透无害放行），运行时据此登记静态模板表并开放请求行快扫（合法
    // 旁路解析/分发）。const fn 天然同步且不可带 receiver；带参则输出
    // 不再恒定（thunk 无法零参重放）、带 domain 则模板全局匹配会旁路
    // 域名切分、泛型使零参调用点类型不定、返回类型非 HttpResponse 缺
    // const 转换通道（快慢路径头集一致性亦依赖 const 构造形态）——四者
    // 展开期定向报错。
    let const_handler_submit = if root_fn.sig.constness.is_some() {
        if route_domain.is_some() {
            panic!(
                "`const fn` routes must not declare `domain`: template fast paths match url_path globally and would bypass the domain split"
            );
        }
        if has_receiver {
            panic!("`const fn` route handlers cannot take `self`");
        }
        if !root_fn.sig.inputs.is_empty() {
            panic!(
                "`const fn` route handlers must be zero-parameter (constant output requires no inputs)"
            );
        }
        if !root_fn.sig.generics.params.is_empty() || root_fn.sig.generics.where_clause.is_some()
        {
            panic!("`const fn` route handlers cannot be generic");
        }
        if ret_type != "HttpResponse" {
            panic!(
                "`const fn` route handlers must return `HttpResponse` (build it with the const constructor family, e.g. `HttpResponse::const_text`); other return types have no const conversion path"
            );
        }
        let fn_ident = &root_fn.sig.ident;
        let thunk_ident = syn::Ident::new(
            &format!("__potato_const_handler_{}", root_fn.sig.ident),
            Span::call_site(),
        );
        quote! {
            #[doc(hidden)]
            fn #thunk_ident() -> potato::HttpResponse {
                #fn_ident()
            }

            // 编译期强制求值：handler 必须可在 const 上下文完成求值（const
            // 构造家族形态），输出恒定性由语言 const eval 背书；结果经
            // mem::forget 消费（含 Drop 字段的 HttpResponse 无法在 const
            // 上下文析构，forget 回避 E0493，拦截力不受影响）
            const _: () = {
                let __potato_const_eval = #fn_ident();
                std::mem::forget(__potato_const_eval);
            };

            potato::inventory::submit!{potato::server::ConstHandlerFlag::new(
                #final_path_expr,
                potato::HttpMethod::#req_name,
                #thunk_ident
            )}
        }
    } else {
        quote! {}
    };
    // 路由归属字段：domain = 显式 `domain = "..."` 参数（空串 = 共享路由），
    // module = 声明处模块全路径（域名模块采纳的归属推导键，两者均为
    // 编译期常量，兼容 inventory::submit!）
    let route_domain_lit = route_domain.as_deref().unwrap_or("");
    quote! {
        #root_fn

        #auto_head_handler

        #semaphore_static

        #handler_definition

        potato::inventory::submit!{potato::RequestHandlerFlag::new(
            potato::HttpMethod::#req_name,
            #final_path_expr,
            #handler_call,
            potato::RequestHandlerFlagDoc::new(#doc_show, #doc_auth, #doc_summary, #doc_desp, #doc_args, #tag_expr),
            #route_domain_lit,
            module_path!()
        )}

        #static_template_submit

        #const_handler_submit
    }
    .into()
}

/// graphql 返回形态（`Graphql<T>` / `Result<Graphql<T>>`）。
#[derive(Clone, Copy)]
enum GraphqlRetShape {
    Plain,
    Resultful,
}

/// 提取 graphql 返回类型的根类型串（`Graphql<User>` → `User`；
/// `Result<Graphql<Vec<Post>>, E>` → `Vec<Post>`；深度感知配对尖括号）。
/// mutation 分流（端点展开处的具体类型探测）依赖此值。
fn graphql_ret_root(ret: &str) -> Option<&str> {
    let inner = ret
        .strip_prefix("Result<")
        .or_else(|| ret.strip_prefix("std::result::Result<"))
        .or_else(|| ret.strip_prefix("core::result::Result<"));
    let s = inner.unwrap_or(ret);
    let rest = s.strip_prefix("Graphql<")?;
    let bytes = rest.as_bytes();
    let mut depth = 1usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'<' => depth += 1,
            b'>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 识别（type_simplify 归一后的）graphql 返回类型串。
fn parse_graphql_ret(ret: &str) -> Option<GraphqlRetShape> {
    let inner = ret
        .strip_prefix("Result<")
        .or_else(|| ret.strip_prefix("std::result::Result<"))
        .or_else(|| ret.strip_prefix("core::result::Result<"));
    if let Some(s) = inner {
        // Result<Graphql<T>, E>：Graphql 占首参数位即 Resultful（E 任意）
        if s.starts_with("Graphql<") {
            return Some(GraphqlRetShape::Resultful);
        }
        return None;
    }
    if ret.starts_with("Graphql<") && ret.ends_with('>') {
        return Some(GraphqlRetShape::Plain);
    }
    None
}

/// 生成返回值处理代码（统一用于全局 handler 和 controller）
///
/// # 参数
/// - `call_expr`: 调用表达式（函数调用）
/// - `ret_type`: 返回值类型字符串
/// - `is_async`: 是否是异步函数（true 时会自动添加 .await）
/// - `ws_branch`: graphql 返回形态下 WS 升级分支（None 回固定错误信封）
fn generate_response_handler(
    call_expr: proc_macro2::TokenStream,
    ret_type: &str,
    is_async: bool,
    ws_branch: Option<proc_macro2::TokenStream>,
) -> proc_macro2::TokenStream {
    let call_with_await = if is_async {
        quote! { #call_expr.await }
    } else {
        quote! { #call_expr }
    };

    // Graphql<T> 家族臂族：WS 升级优先接管，否则按请求解析 + respond 信封；
    // mutation operation 在 handler 调用前分流（端点展开处 = 具体类型语境，
    // autoref 探测在此有效；泛型体内探测恒退化，运行时不做）
    if let Some(shape) = parse_graphql_ret(ret_type) {
        let root_ty: proc_macro2::TokenStream = graphql_ret_root(ret_type)
            .expect("graphql handler must return Graphql<T>")
            .parse()
            .expect("graphql root type token");
        let mutation_dispatch = quote! {
            if __potato_gql_parsed.op_kind() == potato::graphql::GraphqlOperation::Mutation {
                use potato::graphql::MutationEmit as _;
                use potato::graphql::MutationTableProbe as _;
                let __mut_table: std::option::Option<&'static [potato::graphql::GqlMutationDesc]> =
                    (&&potato::graphql::MutationProbe::<#root_ty>::new()).gql_mutation_table();
                let __mut_exec: potato::graphql::MutExecFn = std::boxed::Box::new(
                    |__mut_entry, __mut_ctx| {
                        std::boxed::Box::pin(async move {
                            (&&potato::graphql::MutationProbe::<#root_ty>::new())
                                .gql_mutation_exec(__mut_entry, __mut_ctx)
                                .await
                        })
                    },
                );
                return potato::graphql::mutate::<#root_ty>(__potato_gql_parsed, __mut_table, __mut_exec)
                    .await;
            }
        };
        let ws_expr = ws_branch.unwrap_or_else(|| {
            quote! {
                potato::graphql::errors_response(std::vec![potato::graphql::GraphqlError::new(
                    "websocket subscriptions are not supported for this handler",
                )])
            }
        });
        let prepare = match shape {
            GraphqlRetShape::Plain => quote! {
                match potato::graphql::prepare_http(req) {
                    Err(__potato_gql_errors) => {
                        potato::graphql::errors_response(__potato_gql_errors)
                    }
                    Ok(potato::graphql::Prepared::Graphiql) => potato::graphql::graphiql_response(),
                    Ok(potato::graphql::Prepared::Gql(__potato_gql_parsed)) => {
                        #mutation_dispatch
                        potato::graphql::respond(__potato_gql_parsed, #call_with_await).await
                    }
                }
            },
            GraphqlRetShape::Resultful => quote! {
                match potato::graphql::prepare_http(req) {
                    Err(__potato_gql_errors) => {
                        potato::graphql::errors_response(__potato_gql_errors)
                    }
                    Ok(potato::graphql::Prepared::Graphiql) => potato::graphql::graphiql_response(),
                    Ok(potato::graphql::Prepared::Gql(__potato_gql_parsed)) => {
                        #mutation_dispatch
                        match #call_with_await {
                        std::result::Result::Ok(__potato_gql_root) => {
                            potato::graphql::respond(__potato_gql_parsed, __potato_gql_root).await
                        }
                        std::result::Result::Err(__potato_gql_err) => {
                            potato::graphql::respond_err(__potato_gql_err)
                        }
                        }
                    },
                }
            },
        };
        return quote! {
            Ok::<potato::HttpResponse, anyhow::Error>({
                if req.is_websocket() {
                    #ws_expr
                } else {
                    #prepare
                }
            })
        };
    }

    match ret_type {
        // Result 类型
        "Result<()>" | "anyhow::Result<()>" => quote! {
            match #call_with_await {
                Ok(_) => Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::text("ok")),
                Err(err) => Err(err),
            }
        },
        "Result<HttpResponse>" | "anyhow::Result<HttpResponse>" => quote! {
            match #call_with_await {
                Ok(ret) => Ok(ret),
                Err(err) => Err(err),
            }
        },
        "Result<String>" | "anyhow::Result<String>" => quote! {
            match #call_with_await {
                Ok(ret) => Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::html(ret)),
                Err(err) => Err(err),
            }
        },
        "Result<& 'static str>" | "anyhow::Result<& 'static str>" => quote! {
            match #call_with_await {
                Ok(ret) => Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::html(ret)),
                Err(err) => Err(err),
            }
        },
        "Result<serde_json::Value>" | "anyhow::Result<serde_json::Value>" => quote! {
            match #call_with_await {
                Ok(ret) => Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::json(serde_json::to_string(&ret).unwrap_or_else(|_| "{}".to_string()))),
                Err(err) => Err(err),
            }
        },
        // 非 Result 类型
        "()" => quote! {
            {
                #call_with_await;
                Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::text("ok"))
            }
        },
        "HttpResponse" => quote! {
            Ok::<potato::HttpResponse, anyhow::Error>(#call_with_await)
        },
        "String" => quote! {
            Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::html(#call_with_await))
        },
        "& 'static str" => quote! {
            Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::html(#call_with_await))
        },
        "serde_json::Value" => quote! {
            Ok::<potato::HttpResponse, anyhow::Error>(potato::HttpResponse::json(serde_json::to_string(&#call_with_await).unwrap_or_else(|_| "{}".to_string())))
        },
        // 不支持的类型
        _ => panic!("unsupported ret type: {}", ret_type),
    }
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn grpc(attr: TokenStream, input: TokenStream) -> TokenStream {
    grpc::grpc(attr, input)
}

/// GraphQL 端点标注（结构体/枚举/函数三形态；本宏本体不设 feature 门，
/// 未开 potato `graphql` feature 时生成代码引用不到运行时类型即自然门控）：
/// - `#[graphql] struct User { .. }`：字段类型改写为 `Field<T>` 四态包装 +
///   `impl GraphqlObject`（选择集逐字段解析）+ `UserBuilder!` 构造宏（带参
///   闭包整体展开为中间类型 `UserBuilder`，续接 `.build(g)` 完成交接；全
///   零参闭包/普通表达式直出 `User` 字面量）+ schema 类型描述；
/// - `#[graphql] enum E { .. }`：union 类型（变体即成员类型，`__typename`
///   输出变体名，经 inline fragment 的类型条件取字段）；
/// - `#[graphql] fn handler(..) -> T / Result<T>`：签名翻译（必须写在
///   `#[http_get]`/`#[http_post]` 等的上面），函数体零改写地包进 async 块
///   尾接 `Into::into`；可选注入 `&GraphqlContext` 形参（声明即可见用户
///   传递的选择集与参数）。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn graphql(attr: TokenStream, input: TokenStream) -> TokenStream {
    graphql::graphql(attr, input)
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_get(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "GET")
}

/// 域名站点采纳宏（标注原生 mod 声明，路由方案一）：
/// `#[potato::domain("example.com")] mod example_com;` 或
/// `#[potato::domain(ip)] mod intranet;`（IP 站点归类，不写死具体 IP）。
/// 展开物 = mod 项原样转发 + `DomainSiteFlag` inventory 提交（域名 +
/// 模块路径；文件加载完全是 rustc 原生 mod 机制——`foo.rs` / `foo/mod.rs`
/// 两形态自动兼容，宏零文件探测零路径生成）。模块路径在展开处用
/// `concat!(module_path!(), "::", <mod 名>)` 编译期拼出：展开物内
/// `module_path!()` = 声明处路径（不含域段），域段取 mod 声明 ident 补齐，
/// 路由注册物的 module 字段按 `::` 段前缀匹配即得域内自动归属。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn domain(attr: TokenStream, input: TokenStream) -> TokenStream {
    domain_macro(attr.into(), input.into()).into()
}

/// [`domain`] 属性宏展开主体。
#[cfg(feature = "std")]
fn domain_macro(
    attr: proc_macro2::TokenStream,
    input: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let item_mod = match syn::parse2::<syn::ItemMod>(input) {
        Ok(item_mod) => item_mod,
        Err(err) => return err.to_compile_error(),
    };
    let module_name = item_mod.ident.to_string();

    // 参数解析：单字符串字面量（域名）或裸 ident `ip`（IP 站点归类）
    let mut groups: Vec<Vec<proc_macro2::TokenTree>> = vec![Vec::new()];
    for tt in attr {
        if matches!(&tt, proc_macro2::TokenTree::Punct(p) if p.as_char() == ',') {
            groups.push(Vec::new());
        } else {
            groups.last_mut().expect("groups seeded").push(tt);
        }
    }
    enum DomainArg {
        Named(String),
        Ip,
    }
    let mut arg: Option<DomainArg> = None;
    for group in groups {
        if group.is_empty() {
            continue;
        }
        if arg.is_some() {
            panic!("#[domain] accepts exactly one argument (a domain literal or `ip`)");
        }
        match &group[0] {
            proc_macro2::TokenTree::Literal(_) => {
                let lit: syn::LitStr = syn::parse2(group.iter().cloned().collect())
                    .expect("#[domain] domain must be a string literal");
                let value = lit.value();
                if value.is_empty() {
                    panic!("#[domain] domain must not be empty");
                }
                if value == "*" {
                    panic!(
                        "#[domain] bare `*` is not a domain; a module without #[domain] annotation has shared routes"
                    );
                }
                arg = Some(DomainArg::Named(value));
            }
            proc_macro2::TokenTree::Ident(id) if id == "ip" => {
                arg = Some(DomainArg::Ip);
            }
            proc_macro2::TokenTree::Ident(id) => {
                panic!(
                    "#[domain] unknown parameter `{id}` (expect a domain string literal or bare `ip`)"
                );
            }
            _ => panic!("#[domain] unexpected attribute token"),
        }
    }
    let arg = arg.unwrap_or_else(|| {
        panic!(
            "#[domain] requires an argument: a domain string literal (`#[domain(\"example.com\")]`) or bare `ip` (`#[domain(ip)]`)"
        )
    });

    let submit = match arg {
        DomainArg::Named(domain) => {
            let module_full = quote! { concat!(module_path!(), "::", #module_name) };
            quote! { potato::inventory::submit! { potato::DomainSiteFlag::new(#domain, #module_full) } }
        }
        DomainArg::Ip => {
            let module_full = quote! { concat!(module_path!(), "::", #module_name) };
            quote! { potato::inventory::submit! { potato::DomainSiteFlag::new_ip(#module_full) } }
        }
    };
    let item_mod = &item_mod;
    quote! {
        #item_mod

        #submit
    }
}

/// lite（no_std）无域名能力：mod 声明原样转发，域名采纳忽略（std 构建
/// 才生成 DomainSiteFlag 提交；路由宏的 `domain = "..."` 参数由
/// lite_http_handler 显式吞掉）。
#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn domain(_attr: TokenStream, input: TokenStream) -> TokenStream {
    input
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_get(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "GET").into()
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_post(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "POST")
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_post(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "POST").into()
}

/// DoH 端点标注（feature = "std"，RFC 8484 + JSON API）：写了即自动注册
/// 进路由表（GET `?dns=`/POST wire 双形态 + GET `?name=` JSON API 形态
/// 共用同一 wrapper，inventory 提交 GET+POST 两条 RequestHandlerFlag），
/// wire 编解码、JSON 编码、ID 回显、NXDOMAIN、Cache-Control 由
/// `potato::dns` 库内处理，handler 只描述"域名 → 记录"映射：
///
/// ```ignore
/// #[potato::dns_query("/dns-query")]
/// async fn dns_query(host: &str) -> Option<&'static str> {
///     match host { "my.test" => Some("192.0.2.10"), _ => None }
/// }
/// ```
///
/// JSON API（Google/Cloudflare 风格）：GET `?name=example.com&type=A`
/// （`type` 缺省 A，数字或名称均可）返回 `application/dns-json` 应答，
/// `Accept: application/dns-json` 下缺 `name` 参数报 missing name。
///
/// 参数注入按类型驱动（与顺序无关）：`&str` 注入查询域名（统一小写）；
/// 再声明 `potato::dns::RecordType` 形参即注入查询类型。返回类型支持
/// `Option<&'static str>`（文本 IP，零分配）/ `Option<String>` /
/// `Option<IpAddr>` / `Option<Vec<potato::dns::DohRecord>>`（标准协议
/// 形态）及其 `Result` 包装（`None` = NXDOMAIN，`Err` = SERVFAIL）。
/// 同时标注即注册标准 DNS 解析入口：`DnsServer::serve()`（标准 DNS 53
/// 端口监听）无参自动复用同一 handler。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn dns_query(attr: TokenStream, input: TokenStream) -> TokenStream {
    dns_query_macro(attr, input)
}

/// [`dns_query`] 属性宏展开主体。
fn dns_query_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    let root_fn = syn::parse_macro_input!(input as syn::ItemFn);
    if root_fn
        .sig
        .inputs
        .iter()
        .any(|arg| matches!(arg, syn::FnArg::Receiver(_)))
    {
        panic!("#[dns_query] does not support controller methods (&self)");
    }
    let parsed = parse_route_path_attr(attr.into());
    if parsed.domain.is_some() {
        panic!(
            "#[dns_query] does not support the `domain` parameter (domain routing is not implemented for DNS endpoints)"
        );
    }
    let route_path = parsed.path;
    if route_path.is_empty() {
        panic!("`path` argument is required, e.g. #[potato::dns_query(\"/dns-query\")]");
    }
    if !route_path.starts_with('/') {
        panic!("route path must start with '/'");
    }

    // 参数注入（按类型驱动，与顺序无关）：&str -> 查询域名；RecordType -> 查询类型
    let mut call_args = Vec::new();
    let mut resolver_args = Vec::new();
    let mut has_host = false;
    for arg in root_fn.sig.inputs.iter() {
        let syn::FnArg::Typed(arg) = arg else {
            continue;
        };
        let ty = arg.ty.to_token_stream().to_string().type_simplify();
        let ty_normalized = ty.replace("& ", "&");
        if ty_normalized == "&str" {
            has_host = true;
            call_args.push(quote! { &query.name });
            resolver_args.push(quote! { &name });
        } else if ty.contains("RecordType") {
            call_args.push(quote! { query.rtype });
            resolver_args.push(quote! { rtype });
        } else {
            panic!(
                "#[dns_query] unsupported parameter type `{}` (expect `&str` or `potato::dns::RecordType`)",
                ty
            );
        }
    }
    if !has_host {
        panic!("#[dns_query] requires a `&str` parameter receiving the queried host name");
    }

    // 返回类型分派（编译期字符串匹配，None = NXDOMAIN / Err = SERVFAIL）
    let ret_str = match &root_fn.sig.output {
        syn::ReturnType::Default => "()".to_string(),
        syn::ReturnType::Type(_, ty) => ty.to_token_stream().to_string().type_simplify(),
    };
    let is_result = strip_result_shell(&ret_str).is_some();
    let inner = strip_result_shell(&ret_str).unwrap_or(ret_str.as_str());
    // type_simplify 不消除 & 与 'static 间的空格（syn 渲染形态 "& 'static str"）
    let inner_normalized = inner.replace("& ", "&");
    let conv: Ident = if inner_normalized == "Option<&'static str>" {
        Ident::new("answer_from_ip_text", Span::call_site())
    } else if inner == "Option<String>" {
        Ident::new("answer_from_ip_string", Span::call_site())
    } else if inner == "Option<IpAddr>" || inner == "Option<std::net::IpAddr>" {
        Ident::new("answer_from_ip_addr", Span::call_site())
    } else if inner.starts_with("Option<Vec<") && inner.contains("DohRecord") && inner.ends_with(">>")
    {
        Ident::new("answer_from_records", Span::call_site())
    } else {
        panic!(
            "#[dns_query] unsupported return type `{}` (expect `Option<&'static str>` / `Option<String>` / `Option<IpAddr>` / `Option<Vec<DohRecord>>` and their `Result` wrappers)",
            inner
        );
    };

    let fn_ident = &root_fn.sig.ident;
    let await_tok = if root_fn.sig.asyncness.is_some() {
        quote! { .await }
    } else {
        quote! {}
    };
    let call = quote! { #fn_ident(#(#call_args),*)#await_tok };
    let answer_expr = if is_result {
        quote! {
            match #call {
                Ok(v) => potato::dns::#conv(v),
                Err(_) => potato::dns::DohAnswer::ServFail,
            }
        }
    } else {
        quote! { potato::dns::#conv(#call) }
    };
    let resolver_call = quote! { #fn_ident(#(#resolver_args),*)#await_tok };
    let resolver_answer = if is_result {
        quote! {
            match #resolver_call {
                Ok(v) => potato::dns::#conv(v),
                Err(_) => potato::dns::DohAnswer::ServFail,
            }
        }
    } else {
        quote! { potato::dns::#conv(#resolver_call) }
    };

    let wrapper_ident = format_ident!("__potato_dns_wrapper_{}", fn_ident);
    let resolver_ident = format_ident!("{}_resolver", fn_ident);
    quote! {
        #root_fn

        #[doc(hidden)]
        fn #wrapper_ident(
            req: &mut potato::HttpRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::HttpResponse> + Send + '_>>
        {
            Box::pin(async move {
                let query = match potato::dns::parse_doh_request(req).await {
                    Ok(query) => query,
                    Err(res) => return res,
                };
                let answer = #answer_expr;
                potato::dns::build_doh_response(&query, answer)
            })
        }

        /// DoH 端点对应的标准 DNS 解析入口（host 统一小写；随本标注经
        /// inventory 注册，`DnsServer::serve()` 无参自动复用）。
        pub fn #resolver_ident(
            host: &str,
            rtype: potato::dns::RecordType,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::dns::DohAnswer> + Send>>
        {
            let name = host.to_ascii_lowercase();
            Box::pin(async move { #resolver_answer })
        }

        potato::inventory::submit! {
            potato::RequestHandlerFlag::new(
                potato::HttpMethod::GET,
                #route_path,
                potato::HttpHandler::Async(#wrapper_ident),
                potato::RequestHandlerFlagDoc::new(false, false, "", "", "", ""),
                "",
                module_path!()
            )
        }
        potato::inventory::submit! {
            potato::RequestHandlerFlag::new(
                potato::HttpMethod::POST,
                #route_path,
                potato::HttpHandler::Async(#wrapper_ident),
                potato::RequestHandlerFlagDoc::new(false, false, "", "", "", ""),
                "",
                module_path!()
            )
        }
        // 标注即注册标准 DNS 解析入口：DnsServer::serve() 无参取用
        potato::inventory::submit! {
            potato::dns::DnsResolverFlag { resolve: #resolver_ident }
        }
    }
    .into()
}

/// Git smart HTTP 读面端点标注（feature = "std"，todo_git.md 方案 A）：
/// 覆盖该模板前缀下 upload-pack 的全部请求形态
/// （`GET <仓>/info/refs?service=git-upload-pack` 广告 +
/// `POST <仓>/git-upload-pack` 打包流式应答），协议引擎在 potato::git
/// 库内，handler 只描述「鉴权 + 开仓」：返回 `anyhow::Result<GitRepo>`——
/// Ok 即认可放行（框架接管广告/pack 协议面），Err 即拒绝（无凭据 → 401
/// 弹凭据重试，带凭据仍拒 → 404 与不存在同形）；URL 查询参数（`?service=`
/// 等）不注入 handler，经 `req` 的 query 直接读取。
///
/// ```ignore
/// #[potato::git_clone("/{username}/{reponame}.git")]
/// async fn serve_git_clone(
///     req: &mut potato::HttpRequest,
///     username: String,
///     reponame: String,
/// ) -> anyhow::Result<potato::GitRepo> {
///     let Some((user, pass)) = req.basic_auth_credentials() else {
///         anyhow::bail!("未携带凭据");
///     };
///     check_account(&user, &pass)?;
///     potato::GitRepo::open(format!("./repos/{username}/{reponame}.git"))
/// }
/// ```
///
/// 路径模板特例：末段允许「参数 + 字面后缀」形态（`{reponame}.git`，
/// `.git` 是 git 托管惯例不是业务段）；该特例只在 git 家族宏内部处理，
/// 通用路由宏「参数占满整段」规则不变。注入的路径参数值已剥字面后缀。
/// 标注面经 `use_handlers()` 随宏路由统一收编，无 git 专属挂载。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn git_clone(attr: TokenStream, input: TokenStream) -> TokenStream {
    git_route_macro(attr.into(), input.into(), "Clone").into()
}

/// Git smart HTTP 写面端点标注（feature = "std"）：覆盖 receive-pack
/// 形态（`GET <仓>/info/refs?service=git-receive-pack` 广告 +
/// `POST <仓>/git-receive-pack` 收包）。**挂上即允许推送**——写授权在
/// push handler 里判，只有可写账户返回 Ok。handler 形态与 [`git_clone`]
/// 完全同构（读写差异由宏名表达），同模板可并存。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn git_push(attr: TokenStream, input: TokenStream) -> TokenStream {
    git_route_macro(attr.into(), input.into(), "Push").into()
}

/// [`git_clone`] / [`git_push`] 属性宏展开主体。
fn git_route_macro(
    attr: proc_macro2::TokenStream,
    input: proc_macro2::TokenStream,
    op: &str,
) -> proc_macro2::TokenStream {
    let root_fn =
        syn::parse2::<syn::ItemFn>(input).expect("#[git_clone]/#[git_push] must annotate a function");
    if root_fn
        .sig
        .inputs
        .iter()
        .any(|arg| matches!(arg, syn::FnArg::Receiver(_)))
    {
        panic!("#[git_clone]/#[git_push] does not support controller methods (&self)");
    }
    if root_fn.sig.asyncness.is_none() {
        panic!("#[git_clone]/#[git_push] handler must be `async fn`");
    }
    let parsed = parse_route_path_attr(attr);
    if parsed.domain.is_some() {
        panic!(
            "#[git_clone]/#[git_push] does not support the `domain` parameter (git routes have no domain isolation)"
        );
    }
    let route_path = parsed.path;
    if route_path.is_empty() {
        panic!(
            "`path` argument is required, e.g. #[potato::git_clone(\"/{{username}}/{{reponame}}.git\")]"
        );
    }
    if !route_path.starts_with('/') {
        panic!("route path must start with '/'");
    }
    // 模板校验（与运行期 git 分发器 parse_git_template 同规则）：每段
    // `{name}` 或 `{name}+字面后缀`；段名必须与 handler 参数对应。
    let template_params: Vec<String> = route_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            let inner = seg.strip_prefix('{').unwrap_or_else(|| {
                panic!(
                    "git route path segments must be parameters, e.g. /{{username}}/{{reponame}}.git (got segment `{seg}`)"
                )
            });
            let (name, _) = inner.split_once('}').unwrap_or_else(|| {
                panic!("git route path segment `{seg}` missing closing brace")
            });
            if name.is_empty() || name.contains('{') {
                panic!("invalid git route path segment `{seg}`");
            }
            name.to_string()
        })
        .collect();

    let fn_ident = &root_fn.sig.ident;
    let mut param_lets: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut call_args: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut has_req = false;
    for arg in root_fn.sig.inputs.iter() {
        let syn::FnArg::Typed(arg) = arg else {
            continue;
        };
        let pat_str = arg.pat.to_token_stream().to_string();
        let arg_name = pat_str.strip_prefix("mut ").unwrap_or(&pat_str).to_string();
        let ty_str = arg.ty.to_token_stream().to_string().type_simplify();
        let ident = Ident::new(&arg_name, Span::call_site());
        if ty_str == "& mut HttpRequest" {
            has_req = true;
            call_args.push(quote! { req });
        } else if ARG_TYPES.contains(ty_str.as_str()) {
            if !template_params.contains(&arg_name) {
                panic!(
                    "#[git_clone]/#[git_push] parameter `{arg_name}` of type `{ty_str}` is not declared in route template `{route_path}`; git handlers only receive `&mut HttpRequest` and path parameters"
                );
            }
            if ty_str == "String" {
                param_lets.push(quote! {
                    let #ident: String = match req.path_param(#arg_name) {
                        Some(v) => v.into_owned(),
                        None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #arg_name)),
                    };
                });
            } else {
                let arg_ty = &arg.ty;
                param_lets.push(quote! {
                    let #ident: #arg_ty = match req.path_param(#arg_name) {
                        Some(v) => match v.parse() {
                            Ok(parsed) => parsed,
                            Err(_) => return potato::HttpResponse::bad_request(
                                format!("arg[{}] is not {} type", #arg_name, #ty_str),
                            ),
                        },
                        None => return potato::HttpResponse::bad_request(format!("miss arg: {}", #arg_name)),
                    };
                });
            }
            call_args.push(quote! { #ident });
        } else {
            panic!(
                "#[git_clone]/#[git_push] unsupported parameter `{arg_name}` of type `{ty_str}` (expect `&mut HttpRequest` or path parameters declared in the route template)"
            );
        }
    }
    if !has_req {
        panic!(
            "#[git_clone]/#[git_push] handler requires a `&mut potato::HttpRequest` parameter (auth state is read from the request)"
        );
    }

    // 返回类型校验：`anyhow::Result<GitRepo>`（Ok 放行 / Err 拒绝）。
    let ret_str = match &root_fn.sig.output {
        syn::ReturnType::Default => String::new(),
        syn::ReturnType::Type(_, ty) => ty.to_token_stream().to_string().type_simplify(),
    };
    let ret_inner = strip_result_shell(&ret_str);
    if ret_inner != Some("GitRepo") {
        panic!(
            "#[git_clone]/#[git_push] return type must be `anyhow::Result<GitRepo>`, got `{}`",
            if ret_str.is_empty() { "()" } else { &ret_str }
        );
    }

    let wrapper_ident = format_ident!("__potato_git_wrapper_{}", fn_ident);
    let op_ident = Ident::new(op, Span::call_site());
    let serve_call = match op {
        "Clone" => quote! { potato::git::serve_upload_pack(req, __potato_repo).await },
        "Push" => quote! { potato::git::serve_receive_pack(req, __potato_repo).await },
        _ => unreachable!(),
    };
    quote! {
        #root_fn

        #[doc(hidden)]
        fn #wrapper_ident(
            req: &mut potato::HttpRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::HttpResponse> + Send + '_>>
        {
            Box::pin(async move {
                #(#param_lets)*
                let __potato_repo = match #fn_ident(#(#call_args),*).await {
                    std::result::Result::Ok(repo) => repo,
                    std::result::Result::Err(err) => {
                        return potato::git::auth_reject_response(req, err);
                    }
                };
                #serve_call
            })
        }

        potato::inventory::submit! {
            potato::git::GitRouteFlag {
                path: #route_path,
                op: potato::git::GitOp::#op_ident,
                handler: #wrapper_ident,
            }
        }
    }
}

/// HLS 直播声明式挂载标注（feature = "std" + potato `hls`；写了即挂载，
/// `HttpServer::serve()` 自动装配，configure 零手挂）：
///
/// ```ignore
/// #[potato::http_live("/live", Ts, auth = token_check)]
/// async fn live(frame: &mut potato::media::MediaPacket) -> anyhow::Result<()> {
///     add_watermark(frame)?; // 用户加工位：水印/录制/统计……可省
///     Ok(())                 // Ok = 帧下发；Err = 中止推流
/// }
/// ```
///
/// 标注参数：首位挂载前缀文本字面量；可选容器 ident `Fmp4`（默认）/
/// `Ts`；可选 `auth = <函数路径>`（契约 `async fn(MediaRequest) ->
/// Result<(), AuthReject>`，对该挂载三种拉流形态统一生效，先于流存在
/// 性判定）；可选 HLS 旋钮命名参数 `fragment` / `window` / `llhls` /
/// `part_target` / `key_uri` / `playlist_type`（逐字对应
/// `potato::media::hls::HlsConfig` 六字段）。`Ts` + `llhls` 组合与矩阵
/// 外函数签名在宏展开期 `compile_error!`。
///
/// 函数体是每帧加工钩子（返回即 dispatch）：本挂载消费的每个
/// `MediaPacket`（音频包同样逐包）调用一次，串联在总线出口与容器切片
/// 器之间（加工一次、切片后扇出多路接收者）。四种合法形态：
/// - `&mut MediaPacket` -> `()`：就地加工，返回即下发（最精简透传 =
///   空函数体；`&MediaPacket` 只读形态同行为，观察/统计用）；
/// - `&mut MediaPacket` -> `anyhow::Result<()>`：Ok = 下发，Err = 中止
///   推流（发布者会话终止，推流端收到错误；订阅者按发布者下线收尾）；
/// - `MediaPacket` -> `MediaPacket`：返回值即下发的帧（整体替换）；
/// - `MediaPacket` -> `anyhow::Result<MediaPacket>`：Ok(帧) = 下发，
///   Err = 中止推流。
#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_live(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_live_macro(attr.into(), input.into()).into()
}

/// [`http_live`] 属性宏展开主体。
#[cfg(feature = "std")]
fn http_live_macro(attr: proc_macro2::TokenStream, input: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let root_fn = match syn::parse2::<syn::ItemFn>(input.clone()) {
        Ok(f) => f,
        Err(_) => {
            return quote! { #input compile_error!("#[http_live] can only be applied to a function"); };
        }
    };
    let fn_ident = &root_fn.sig.ident;
    if root_fn
        .sig
        .inputs
        .iter()
        .any(|arg| matches!(arg, syn::FnArg::Receiver(_)))
    {
        panic!("#[http_live] does not support controller methods (&self)");
    }

    // ---------- 标注参数解析（按逗号分组后逐组判定） ----------
    let mut mount: Option<String> = None;
    let mut container: Option<Ident> = None;
    let mut auth: Option<proc_macro2::TokenStream> = None;
    let mut fragment: Option<proc_macro2::TokenStream> = None;
    let mut window: Option<proc_macro2::TokenStream> = None;
    let mut llhls: Option<syn::LitBool> = None;
    let mut part_target: Option<proc_macro2::TokenStream> = None;
    let mut key_uri: Option<String> = None;
    let mut playlist_type: Option<Ident> = None;

    let mut groups: Vec<Vec<proc_macro2::TokenTree>> = vec![Vec::new()];
    for tt in attr {
        if matches!(&tt, proc_macro2::TokenTree::Punct(p) if p.as_char() == ',') {
            groups.push(Vec::new());
        } else {
            groups.last_mut().expect("groups seeded").push(tt);
        }
    }
    for group in groups {
        if group.is_empty() {
            continue;
        }
        match &group[0] {
            // 挂载路径（首位文本字面量）
            proc_macro2::TokenTree::Literal(_) => {
                let lit: syn::LitStr = syn::parse2(group.iter().cloned().collect())
                    .expect("#[http_live] mount path must be a string literal");
                mount = Some(lit.value());
            }
            // 容器 ident：Fmp4（默认）/ Ts
            proc_macro2::TokenTree::Ident(id)
                if id == "Fmp4" || id == "Ts" =>
            {
                if container.is_some() {
                    panic!("#[http_live] container specified more than once");
                }
                container = Some(id.clone());
            }
            // 命名参数：name = value
            proc_macro2::TokenTree::Ident(id) => {
                let name = id.to_string();
                // 形态核对：Ident '=' value…（缺 '=' 直接报错不静默）
                if !matches!(&group.get(1), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '=')
                {
                    panic!("#[http_live] parameter `{name}` expects `= value`");
                }
                let value: proc_macro2::TokenStream = group[2..].iter().cloned().collect();
                match name.as_str() {
                    "auth" => auth = Some(value),
                    "fragment" => fragment = Some(value),
                    "window" => window = Some(value),
                    "part_target" => part_target = Some(value),
                    "llhls" => {
                        llhls = Some(
                            syn::parse2(value)
                                .expect("#[http_live] llhls expects a bool literal"),
                        )
                    }
                    "key_uri" => {
                        let lit: syn::LitStr = syn::parse2(value)
                            .expect("#[http_live] key_uri expects a string literal");
                        key_uri = Some(lit.value());
                    }
                    "playlist_type" => {
                        let id: Ident = syn::parse2(value)
                            .expect("#[http_live] playlist_type expects `vod` or `event`");
                        let lower = id.to_string().to_ascii_lowercase();
                        if lower != "vod" && lower != "event" {
                            panic!("#[http_live] playlist_type expects `vod` or `event`");
                        }
                        playlist_type = Some(Ident::new(&lower, id.span()));
                    }
                    other => panic!(
                        "#[http_live] unknown parameter `{other}` (expect container `Fmp4`/`Ts` or `auth`/`fragment`/`window`/`llhls`/`part_target`/`key_uri`/`playlist_type`)"
                    ),
                }
            }
            _ => panic!("#[http_live] unexpected attribute token"),
        }
    }
    let Some(mount) = mount else {
        panic!("#[http_live] mount path is required, e.g. #[potato::http_live(\"/live\")]");
    };
    if !mount.starts_with('/') {
        panic!("#[http_live] mount path must start with '/'");
    }
    let container =
        container.unwrap_or_else(|| Ident::new("Fmp4", Span::call_site()));
    let llhls = llhls
        .map(|l| l.value())
        .unwrap_or(false);
    // Ts + llhls 组合在宏展开期硬拦（TS 容器不支持 LL-HLS，不静默降级）
    if container == "Ts" && llhls {
        return quote! {
            #input
            compile_error!("TS 容器不支持 LL-HLS（llhls 仅 fMP4）");
        };
    }

    // ---------- 函数签名解析（四形态矩阵） ----------
    let mut frame_arg: Option<FrameArgShape> = None;
    for arg in root_fn.sig.inputs.iter() {
        let syn::FnArg::Typed(arg) = arg else {
            continue;
        };
        let ty = arg.ty.to_token_stream().to_string().type_simplify();
        // 去空格归一（type_simplify 不消除 "& mut" / "&'a mut" 空格）
        let compact = ty.replace(' ', "");
        let shape = if compact.ends_with("MediaPacket") {
            if compact.starts_with("&mut") {
                FrameArgShape::RefMut
            } else if compact.starts_with('&') {
                FrameArgShape::Ref
            } else {
                FrameArgShape::Value
            }
        } else {
            FrameArgShape::Invalid(ty.clone())
        };
        if frame_arg.is_some() {
            panic!("#[http_live] handler takes exactly one frame parameter");
        }
        frame_arg = Some(shape);
    }
    let Some(shape) = frame_arg else {
        panic!("#[http_live] handler requires a frame parameter (MediaPacket)");
    };
    if let FrameArgShape::Invalid(ty) = &shape {
        panic!(
            "#[http_live] unsupported frame parameter `{ty}` (expect `&mut MediaPacket` / `&MediaPacket` / `MediaPacket`)"
        );
    }

    let ret_str = match &root_fn.sig.output {
        syn::ReturnType::Default => "()".to_string(),
        syn::ReturnType::Type(_, ty) => ty.to_token_stream().to_string().type_simplify(),
    };
    let ret_inner = strip_result_shell(&ret_str);
    let is_result = ret_inner.is_some();
    let ret_inner = ret_inner.unwrap_or(ret_str.as_str());
    let ret_shape = if ret_inner == "()" {
        RetShape::Unit
    } else if ret_inner.replace(' ', "").ends_with("MediaPacket") {
        RetShape::Packet
    } else {
        RetShape::Invalid(ret_inner.to_string())
    };

    // 矩阵外组合：引用形态只能配 ()/Result<()>，值形态只能配
    // MediaPacket/Result<MediaPacket>
    let ret_shape = match ret_shape {
        RetShape::Unit if matches!(shape, FrameArgShape::RefMut | FrameArgShape::Ref) => RetShape::Unit,
        RetShape::Packet if matches!(shape, FrameArgShape::Value) => RetShape::Packet,
        other => panic!(
            "#[http_live] unsupported handler signature `{}` -> `{}` (matrix: &mut MediaPacket -> () / anyhow::Result<()>; MediaPacket -> MediaPacket / anyhow::Result<MediaPacket>)",
            match &shape {
                FrameArgShape::RefMut => "&mut MediaPacket",
                FrameArgShape::Ref => "&MediaPacket",
                FrameArgShape::Value => "MediaPacket",
                FrameArgShape::Invalid(t) => t.as_str(),
            },
            match other {
                RetShape::Unit => "()".to_string(),
                RetShape::Packet => "MediaPacket".to_string(),
                RetShape::Invalid(t) => t,
            }
        ),
    };

    let await_tok = if root_fn.sig.asyncness.is_some() {
        quote! { .await }
    } else {
        quote! {}
    };

    // ---------- wrapper 生成（四形态 → 引用可变 + Err 中止归一契约） ----------
    let frame_wrapper = format_ident!("__potato_http_live_frame_{}", fn_ident);
    let call_body = match (&shape, ret_shape, is_result) {
        // 引用形态：就地加工，无返回帧（只读形态退化为 &*frame 借用）
        (_, RetShape::Unit, false) => match shape {
            FrameArgShape::Ref => quote! { #fn_ident(&*frame)#await_tok; },
            _ => quote! { #fn_ident(frame)#await_tok; },
        },
        (_, RetShape::Unit, true) => match shape {
            FrameArgShape::Ref => quote! { #fn_ident(&*frame)#await_tok?; },
            _ => quote! { #fn_ident(frame)#await_tok?; },
        },
        // 值形态：返回值即下发的帧（框架侧以返回帧覆盖原帧）
        (_, RetShape::Packet, false) => quote! { *frame = #fn_ident(frame.clone())#await_tok; },
        (_, RetShape::Packet, true) => {
            quote! { *frame = #fn_ident(frame.clone())#await_tok?; }
        }
        // 矩阵外组合已在上方 combo 校验 panic，此臂仅为穷尽性
        (_, RetShape::Invalid(_), _) => quote! {},
    };
    let frame_body = quote! {
        #call_body
        Ok::<(), anyhow::Error>(())
    };

    // ---------- 鉴权 wrapper（可选） ----------
    let (auth_wrapper, auth_field) = match auth {
        Some(auth_path) => {
            let wrapper = format_ident!("__potato_http_live_auth_{}", fn_ident);
            let gen = quote! {
                // auth = None 时本 wrapper 无人引用，allow 压 dead_code
                #[allow(dead_code)]
                #[doc(hidden)]
                fn #wrapper(
                    req: potato::media::MediaRequest,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<(), potato::media::AuthReject>> + Send>,
                > {
                    Box::pin(async move { #auth_path(req)#await_tok })
                }
            };
            (gen, quote! { Some(#wrapper) })
        }
        None => (quote! {}, quote! { None }),
    };

    // ---------- HLS 旋钮 config fn（fn 惰性构造规避 const String 限制） ----------
    let config_wrapper = format_ident!("__potato_http_live_config_{}", fn_ident);
    let fragment = fragment.unwrap_or_else(|| quote! { 6.0 });
    let window = window.unwrap_or_else(|| quote! { 60.0 });
    let part_target = part_target.unwrap_or_else(|| quote! { 1.0 });
    let key_uri_field = key_uri
        .map(|uri| quote! { Some(String::from(#uri)) })
        .unwrap_or_else(|| quote! { None });
    let playlist_type_field = playlist_type
        .map(|pt| quote! { Some(potato::media::hls::PlaylistType::#pt) })
        .unwrap_or_else(|| quote! { None });
    let config_body = quote! {
        #[doc(hidden)]
        fn #config_wrapper() -> potato::media::hls::HlsConfig {
            potato::media::hls::HlsConfig {
                container: potato::media::hls::HlsContainer::#container,
                fragment_secs: (#fragment) as f64,
                window_secs: (#window) as f64,
                llhls: #llhls,
                part_target_secs: (#part_target) as f64,
                key_uri: #key_uri_field,
                playlist_type: #playlist_type_field,
            }
        }
    };

    quote! {
        #root_fn

        #auth_wrapper

        #config_body

        #[doc(hidden)]
        fn #frame_wrapper(
            frame: &mut potato::media::MediaPacket,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>,
        > {
            Box::pin(async move { #frame_body })
        }

        potato::inventory::submit! {
            potato::media::hls::HttpLiveFlag::new(
                #mount,
                potato::media::hls::HlsContainer::#container,
                #config_wrapper,
                #auth_field,
                #frame_wrapper,
            )
        }
    }
}

/// `#[http_live]` frame 参数形态
#[derive(Clone, Debug)]
enum FrameArgShape {
    /// `&mut MediaPacket`（就地加工）
    RefMut,
    /// `&MediaPacket`（只读观察/统计，行为同 RefMut）
    Ref,
    /// `MediaPacket`（值，可整体替换）
    Value,
    /// 矩阵外类型（携带原类型串用于报错）
    Invalid(String),
}

/// `#[http_live]` 返回类型形态
#[derive(Clone, Debug)]
enum RetShape {
    /// `()`（引用形态：返回即下发；值形态非法组合）
    Unit,
    /// `MediaPacket`（值形态：返回值即下发的帧）
    Packet,
    /// 矩阵外类型
    Invalid(String),
}

/// 剥 `Result<T, E>` 外壳返回 `T`（配对扫描顶层分隔逗号；非二元形态返回
/// None）。
fn strip_result_shell(s: &str) -> Option<&str> {
    let inner = s.strip_prefix("Result<")?;
    if !inner.ends_with('>') {
        return None;
    }
    let bytes = inner.as_bytes();
    let mut depth = 1usize; // Result 的开括号已剥，视作深度 1
    let mut split = None;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'<' | b'(' | b'[' => depth += 1,
            b'>' | b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            b',' if depth == 1 => {
                split = Some(i);
                break;
            }
            _ => {}
        }
    }
    let i = match split {
        Some(i) => i,
        // 无顶层逗号 = 单参数 Result<T>（错误类型缺省，如 anyhow::Result<T>）；
        // 此时扫描终点即 inner 末尾的 '>'（Result 收尾括号），剥掉后返回
        None => {
            debug_assert!(inner.ends_with('>'));
            return Some(inner[..inner.len() - 1].trim());
        }
    };
    Some(inner[..i].trim())
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_put(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "PUT")
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_put(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "PUT").into()
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_delete(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "DELETE")
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_delete(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "DELETE").into()
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_options(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "OPTIONS")
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_options(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "OPTIONS").into()
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_head(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "HEAD")
}

#[cfg(feature = "std")]
#[proc_macro_attribute]
pub fn http_patch(attr: TokenStream, input: TokenStream) -> TokenStream {
    http_handler_macro(attr, input, "PATCH")
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_patch(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "PATCH").into()
}

#[cfg(not(feature = "std"))]
#[proc_macro_attribute]
pub fn http_head(attr: TokenStream, input: TokenStream) -> TokenStream {
    lite_http_handler(attr.into(), input.into(), "HEAD").into()
}

/// Controller 属性宏 - 定义控制器结构体
///
/// # 功能
/// - 为结构体的 impl 块中的所有方法提供统一的路由前缀
/// - 支持 preprocess/postprocess 中间件继承
/// - 自动为 Swagger 文档分组（tag 为结构体名称）
///
/// # 结构体字段限制
/// 只能包含以下类型的字段（0个或多个）：
/// - `&'a potato::OnceCache`
/// - `&'a potato::SessionCache`
///
/// # 示例
/// ```rust,ignore
/// #[potato::controller("/api/users")]
/// pub struct UsersController<'a> {
///     pub once_cache: &'a potato::OnceCache,
///     pub sess_cache: &'a potato::SessionCache,
/// }
///
/// #[potato::preprocess(my_preprocess)]
/// impl<'a> UsersController<'a> {
///     #[potato::http_get] // 地址为 "/api/users"
///     pub async fn get(&self) -> anyhow::Result<&'static str> {
///         Ok("get users data")
///     }
///
///     #[potato::http_get("/any")] // 地址为 "/api/users/any"
///     pub async fn get_any(&self) -> anyhow::Result<&'static str> {
///         Ok("get any data")
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn controller(attr: TokenStream, input: TokenStream) -> TokenStream {
    controller_macro(attr, input)
}

fn controller_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    // 尝试解析为 impl 块
    let input_clone = input.clone();
    if let Ok(item_impl) = syn::parse::<syn::ItemImpl>(input_clone) {
        // 这是 impl 块，需要提取方法并生成路由注册
        return controller_impl_macro(attr, item_impl);
    }

    // 否则解析为结构体
    let item_struct = syn::parse_macro_input!(input as syn::ItemStruct);

    // 解析 base path（结构体上的 controller 可以没有 path，由 impl 块指定）
    let base_path = if attr.is_empty() {
        // 结构体上没有 path，不生成常量，由 impl 块上的 controller 指定
        quote! {}
    } else {
        let attr_str = attr.to_string();
        let base_path = attr_str.trim_matches('"').to_string();
        quote! {
            #[doc(hidden)]
            const __POTATO_CONTROLLER_BASE_PATH: &str = #base_path;
        }
    };

    // 验证结构体字段并获取字段信息（has_session_cache 由字段列表非空推导）
    let (once_cache_fields, session_cache_fields) = validate_controller_struct(&item_struct);
    let has_session_cache = !session_cache_fields.is_empty();
    let struct_name = &item_struct.ident;
    let struct_name_str = struct_name.to_string();
    let once_cache_inits: Vec<_> = once_cache_fields
        .iter()
        .map(|field| quote! { #field: once_cache })
        .collect();
    let session_cache_inits: Vec<_> = session_cache_fields
        .iter()
        .map(|field| quote! { #field: session_cache })
        .collect();

    // 生成的 controller 字段直接持有缓存 Arc，避免请求结束后泄漏堆分配。
    let mut generated_struct = item_struct.clone();
    if let syn::Fields::Named(fields) = &mut generated_struct.fields {
        for field in fields.named.iter_mut() {
            let field_type = field.ty.to_token_stream().to_string().type_simplify();
            if field_type.contains("OnceCache") {
                field.ty = syn::parse_quote!(std::sync::Arc<potato::OnceCache>);
            } else if field_type.contains("SessionCache") {
                field.ty = syn::parse_quote!(std::sync::Arc<potato::SessionCache>);
            }
        }
    }
    let lifetime_markers = generated_struct
        .generics
        .params
        .iter()
        .filter_map(|param| match param {
            syn::GenericParam::Lifetime(lifetime) => Some(lifetime.lifetime.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let lifetime_marker_types = lifetime_markers
        .iter()
        .map(|lifetime| quote! { std::marker::PhantomData<&#lifetime ()> })
        .collect::<Vec<_>>();
    let lifetime_marker_values = lifetime_markers
        .iter()
        .map(|_| quote! { std::marker::PhantomData })
        .collect::<Vec<_>>();
    let lifetime_marker_init = if lifetime_markers.is_empty() {
        quote! {}
    } else {
        quote! { __potato_lifetime_markers: (#(#lifetime_marker_values,)*), }
    };
    if !lifetime_markers.is_empty() {
        if let syn::Fields::Named(fields) = &mut generated_struct.fields {
            fields.named.push(syn::parse_quote! {
                #[doc(hidden)]
                __potato_lifetime_markers: (
                    #(#lifetime_marker_types,)*
                )
            });
        }
    }

    // 生成隐藏的 controller 创建辅助函数（结构体定义与常量在下方统一输出）
    let controller_creation_fn = if has_session_cache {
        // 结构体有 SessionCache 字段，生成包含鉴权的创建函数
        // 直接创建并返回 Box<Self>
        quote! {
            #[doc(hidden)]
            #[allow(dead_code)]
            async fn __potato_create_controller(req: &potato::HttpRequest) -> Result<Box<Self>, potato::HttpResponse> {
                let once_cache = std::sync::Arc::new(potato::OnceCache::new());

                // 从 Authorization header 中提取 Bearer token 并加载 session
                let session_cache = {
                    if let Some(h) = req.headers.get(&potato::utils::refstr::HeaderOrHipStr::from_str("Authorization")) {
                        let header_value = h.as_str();
                        if let Some(token) = header_value.strip_prefix("Bearer ") {
                            potato::SessionCache::from_token(token).await.ok()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                let session_cache = match session_cache {
                    Some(cache) => cache,
                    None => {
                        let mut resp = potato::HttpResponse::text("Unauthorized: Missing or invalid Authorization header");
                        resp.http_code = 401;
                        return Err(resp);
                    }
                };
                let session_cache = std::sync::Arc::new(session_cache);

                // 创建 controller 实例
                let controller = Self {
                    #(#once_cache_inits,)*
                    #(#session_cache_inits,)*
                    #lifetime_marker_init
                };

                Ok(Box::new(controller))
            }
        }
    } else {
        // 结构体没有 SessionCache 字段，生成不包含鉴权的创建函数，
        // 直接构造实例返回 Box<Self>
        quote! {
            #[doc(hidden)]
            #[allow(dead_code)]
            async fn __potato_create_controller(_req: &potato::HttpRequest) -> Result<Box<Self>, potato::HttpResponse> {
                let once_cache = std::sync::Arc::new(potato::OnceCache::new());

                // 创建 controller 实例（不包含 sess_cache 字段）
                let controller = Self {
                    #(#once_cache_inits,)*
                    #lifetime_marker_init
                };

                Ok(Box::new(controller))
            }
        }
    };

    // 提取结构体的泛型参数（包括生命周期）
    let struct_generics = &item_struct.generics;
    let (impl_generics, type_generics, where_clause) = struct_generics.split_for_impl();

    let controller_name_const =
        quote::format_ident!("__POTATO_CONTROLLER_NAME_{}", struct_name_str);

    let output = quote! {
        #generated_struct

        #base_path

        #[doc(hidden)]
        const #controller_name_const: &str = #struct_name_str;

        // 生成隐藏的 controller 创建辅助函数
        impl #impl_generics #struct_name #type_generics #where_clause {
            #controller_creation_fn
        }
    };

    output.into()
}

/// controller 方法上 http_* 标注识别表：(属性名子串, HTTP 方法名)。
/// 子串匹配语义：`potato::http_get` 等限定路径同样命中。
const HTTP_ATTR_METHODS: [(&str, &str); 7] = [
    ("http_get", "GET"),
    ("http_post", "POST"),
    ("http_put", "PUT"),
    ("http_delete", "DELETE"),
    ("http_head", "HEAD"),
    ("http_patch", "PATCH"),
    ("http_options", "OPTIONS"),
];

/// 返回属性对应的 HTTP 方法名（非 http_* 标注返回 None）
fn http_attr_method(attr: &syn::Attribute) -> Option<&'static str> {
    let path_str = attr.path().to_token_stream().to_string();
    HTTP_ATTR_METHODS
        .iter()
        .find(|(name, _)| path_str.contains(name))
        .map(|(_, method)| *method)
}

/// 解析 impl 块 controller 属性：`"路径"` 单字面量，或 `"/路径", domain =
/// "域名"` 命名参数形态（controller 级 domain 作用到 impl 全部方法，
/// 方法级声明可覆盖）。返回（base path, controller 级域名）。
fn parse_controller_impl_attr(attr: proc_macro2::TokenStream) -> (Option<String>, Option<String>) {
    let mut groups: Vec<Vec<proc_macro2::TokenTree>> = vec![Vec::new()];
    for tt in attr {
        if matches!(&tt, proc_macro2::TokenTree::Punct(p) if p.as_char() == ',') {
            groups.push(Vec::new());
        } else {
            groups.last_mut().expect("groups seeded").push(tt);
        }
    }
    let mut base_path = None;
    let mut domain = None;
    for group in groups {
        if group.is_empty() {
            continue;
        }
        match &group[0] {
            // base path（首位文本字面量）
            proc_macro2::TokenTree::Literal(_) => {
                let lit: syn::LitStr = syn::parse2(group.iter().cloned().collect())
                    .expect("#[controller] base path must be a string literal");
                base_path = Some(lit.value());
            }
            // 命名参数：name = value
            proc_macro2::TokenTree::Ident(id) => {
                let name = id.to_string();
                if !matches!(&group.get(1), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '=')
                {
                    panic!("#[controller] parameter `{name}` expects `= value`");
                }
                let value: proc_macro2::TokenStream = group[2..].iter().cloned().collect();
                match name.as_str() {
                    "domain" => {
                        let lit: syn::LitStr = syn::parse2(value)
                            .expect("#[controller] domain expects a string literal");
                        if lit.value().is_empty() {
                            panic!("#[controller] domain must not be empty");
                        }
                        domain = Some(lit.value());
                    }
                    other => panic!("#[controller] unknown parameter `{other}` (valid: `domain`)"),
                }
            }
            _ => panic!("#[controller] unexpected attribute token"),
        }
    }
    (base_path, domain)
}

/// 处理 impl 块的 controller 宏
fn controller_impl_macro(attr: TokenStream, item_impl: syn::ItemImpl) -> TokenStream {
    // 解析 base path（如果 attr 为空，则从常量读取）
    let (base_path_str, controller_domain) = if attr.is_empty() {
        // 从结构体上的 controller 宏生成的常量读取
        // 这种情况暂不支持，因为宏展开时无法读取常量值
        (None, None)
    } else {
        parse_controller_impl_attr(attr.into())
    };

    // 从 impl 块中提取类型名称
    let self_type = &item_impl.self_ty;

    // 提取不带生命周期参数的类型名称（用于实例化）
    let self_type_name = match &*item_impl.self_ty {
        syn::Type::Path(type_path) => {
            // 获取路径的最后一段（类型名称），不包含泛型参数
            if let Some(segment) = type_path.path.segments.last() {
                let ident = &segment.ident;
                quote! { #ident }
            } else {
                quote! { #self_type }
            }
        }
        _ => quote! { #self_type },
    };

    // 提取不带生命周期参数的类型名称字符串（用于 Swagger tag）
    let self_type_tag = match &*item_impl.self_ty {
        syn::Type::Path(type_path) => {
            // 获取路径的最后一段（类型名称），不包含泛型参数
            if let Some(segment) = type_path.path.segments.last() {
                segment.ident.to_string()
            } else {
                self_type.to_token_stream().to_string()
            }
        }
        _ => self_type.to_token_stream().to_string(),
    };

    // 创建清理后的 impl 块（移除方法上的 http_* 标注）
    let mut cleaned_items = Vec::new();
    let mut generated_code = Vec::new();

    for item in &item_impl.items {
        if let syn::ImplItem::Fn(method) = item {
            let has_http_attr = method.attrs.iter().any(|attr| http_attr_method(attr).is_some());

            if has_http_attr {
                // 有 http_* 标注，创建清理后的方法（移除 http_* 标注）
                let mut cleaned_method = method.clone();
                cleaned_method.attrs = method
                    .attrs
                    .iter()
                    .filter(|attr| http_attr_method(attr).is_none())
                    .cloned()
                    .collect();

                cleaned_items.push(syn::ImplItem::Fn(cleaned_method));

                // 为每个 http_* 标注生成包装函数和路由注册
                for attr in &method.attrs {
                    if let Some(http_method) = http_attr_method(attr) {
                        // 提取 path/domain 参数（与路径并列书写的 Send 标志
                        // 不参与展开，静默跳过）；方法级 domain 可覆盖
                        // controller 级 domain
                        let method_attr = match &attr.meta {
                            syn::Meta::List(list) => parse_route_path_attr(list.tokens.clone()),
                            _ => RoutePathAttr {
                                path: String::new(),
                                domain: None,
                            },
                        };
                        let method_path = method_attr.path;
                        let route_domain =
                            method_attr.domain.or_else(|| controller_domain.clone());
                        let route_domain_lit = route_domain.as_deref().unwrap_or("");

                        // 拼接路径（在宏展开时完成）
                        let final_path = if let Some(ref base_path) = base_path_str {
                            // base path 已知，直接在宏展开时拼接
                            if method_path.is_empty() {
                                base_path.clone()
                            } else {
                                format!("{}{}", base_path, method_path)
                            }
                        } else {
                            // base path 未知（从常量读取），这种情况暂不支持
                            panic!("impl block controller must specify a base path, e.g., #[potato::controller(\"/api/users\")]");
                        };

                        let final_path_lit =
                            syn::LitStr::new(&final_path, proc_macro2::Span::call_site());

                        let fn_name = &method.sig.ident;
                        let wrapper_fn_name = quote::format_ident!("__potato_ctrl_{}", fn_name);
                        let is_async = method.sig.asyncness.is_some();

                        // 检测方法是否有 receiver，以及是否是 mutable
                        let (has_receiver, _is_mut_receiver) = method
                            .sig
                            .inputs
                            .iter()
                            .filter_map(|arg| {
                                if let syn::FnArg::Receiver(recv) = arg {
                                    Some((true, recv.mutability.is_some()))
                                } else {
                                    None
                                }
                            })
                            .next()
                            .unwrap_or((false, false));

                        // 提取非 receiver 参数
                        let other_params: Vec<_> = method
                            .sig
                            .inputs
                            .iter()
                            .filter_map(|arg| {
                                if let syn::FnArg::Typed(pat_type) = arg {
                                    Some(pat_type.clone())
                                } else {
                                    None
                                }
                            })
                            .collect();

                        // 检测非 receiver 参数中是否包含 SessionCache
                        let method_has_session_cache = other_params.iter().any(|pat_type| {
                            pat_type.ty.to_token_stream().to_string().type_simplify()
                                == "& mut SessionCache"
                        });

                        // 如果方法有 receiver（&self 或 &mut self），或者参数包含 SessionCache，则需要鉴权
                        let doc_auth = has_receiver || method_has_session_cache;

                        let param_names: Vec<_> = other_params
                            .iter()
                            .filter_map(|pat_type| {
                                if let syn::Pat::Ident(pat_ident) = &*pat_type.pat {
                                    Some(pat_ident.ident.clone())
                                } else {
                                    None
                                }
                            })
                            .collect();

                        // 生成方法调用
                        let method_call = if has_receiver {
                            // 有 receiver，需要实例化 controller
                            // 使用结构体生成的 __potato_create_controller 函数
                            // 返回 Box<Self>

                            if param_names.is_empty() {
                                if is_async {
                                    quote! {
                                        {
                                            let mut controller = match #self_type_name::__potato_create_controller(req).await {
                                                Ok(boxed) => boxed,
                                                Err(resp) => return resp,
                                            };
                                            controller.#fn_name().await
                                        }
                                    }
                                } else {
                                    quote! {
                                        {
                                            let mut controller = match #self_type_name::__potato_create_controller(req).await {
                                                Ok(boxed) => boxed,
                                                Err(resp) => return resp,
                                            };
                                            controller.#fn_name()
                                        }
                                    }
                                }
                            } else {
                                if is_async {
                                    quote! {
                                        {
                                            let mut controller = match #self_type_name::__potato_create_controller(req).await {
                                                Ok(boxed) => boxed,
                                                Err(resp) => return resp,
                                            };
                                            controller.#fn_name(#(#param_names),*).await
                                        }
                                    }
                                } else {
                                    quote! {
                                        {
                                            let mut controller = match #self_type_name::__potato_create_controller(req).await {
                                                Ok(boxed) => boxed,
                                                Err(resp) => return resp,
                                            };
                                            controller.#fn_name(#(#param_names),*)
                                        }
                                    }
                                }
                            }
                        } else {
                            // 没有 receiver，直接调用关联函数
                            // 但仍需要处理参数（如 SessionCache）

                            if param_names.is_empty() {
                                if is_async {
                                    quote! { #self_type_name::#fn_name().await }
                                } else {
                                    quote! { #self_type_name::#fn_name() }
                                }
                            } else {
                                // 有参数，需要根据参数类型生成绑定代码
                                let mut param_bindings = Vec::new();
                                for (i, param) in other_params.iter().enumerate() {
                                    let param_type_str =
                                        param.ty.to_token_stream().to_string().type_simplify();
                                    let param_name = &param_names[i];

                                    match &param_type_str[..] {
                                        "& mut OnceCache" => {
                                            param_bindings.push(quote! {
                                                let #param_name = &mut __potato_once_cache;
                                            });
                                        }
                                        "& mut SessionCache" => {
                                            param_bindings.push(quote! {
                                                let #param_name = &mut __potato_session_cache;
                                            });
                                        }
                                        _ => {
                                            // 其他参数类型暂不支持
                                        }
                                    }
                                }

                                // 生成 SessionCache 加载逻辑（从 Authorization header）
                                let needs_session_cache = other_params.iter().any(|p| {
                                    p.ty.to_token_stream().to_string().type_simplify()
                                        == "& mut SessionCache"
                                });

                                let session_cache_init = if needs_session_cache {
                                    quote! {
                                        {
                                            // 从 Authorization header 中提取 Bearer token 并加载 session
                                            if let Some(h) = req.headers.get(&potato::utils::refstr::HeaderOrHipStr::from_str("Authorization")) {
                                                let header_value = h.as_str();
                                                if let Some(token) = header_value.strip_prefix("Bearer ") {
                                                    potato::SessionCache::from_token(token).await.ok()
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            }
                                        }
                                    }
                                } else {
                                    quote! { None }
                                };
                                let session_cache_binding = if needs_session_cache {
                                    quote! {
                                        let mut __potato_session_cache =
                                            #session_cache_init.unwrap_or_else(|| potato::SessionCache::new());
                                    }
                                } else {
                                    quote! {}
                                };

                                if is_async {
                                    quote! {
                                        {
                                            let mut __potato_once_cache = potato::OnceCache::new();
                                            #session_cache_binding
                                            #(#param_bindings)*
                                            #self_type_name::#fn_name(#(#param_names),*).await
                                        }
                                    }
                                } else {
                                    quote! {
                                        {
                                            let mut __potato_once_cache = potato::OnceCache::new();
                                            #session_cache_binding
                                            #(#param_bindings)*
                                            #self_type_name::#fn_name(#(#param_names),*)
                                        }
                                    }
                                }
                            }
                        };

                        let ret_type_str = method
                            .sig
                            .output
                            .to_token_stream()
                            .to_string()
                            .type_simplify();

                        // 使用统一的返回值处理函数（method_call 已经包含了 .await，所以传入 false）
                        let resp_handler =
                            generate_response_handler(method_call.clone(), &ret_type_str, false, None);

                        // 生成包装函数
                        let wrapper_fn = quote! {
                            #[doc(hidden)]
                            fn #wrapper_fn_name(req: &mut potato::HttpRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::HttpResponse> + Send + '_>> {
                                Box::pin(async move {
                                    match #resp_handler {
                                        Ok(resp) => resp,
                                        // 错误链可能包含内部路径/上游信息：详情只进日志，对外返回通用文案
                                        Err(err) => {
                                            eprintln!("[potato] handler error: {err}");
                                            potato::HttpResponse::error("Internal Server Error")
                                        }
                                    }
                                })
                            }
                        };

                        generated_code.push(wrapper_fn);

                        // 生成路由注册
                        let http_method_ident = quote::format_ident!("{}", http_method);

                        let route_register = quote! {
                                potato::inventory::submit! {
                                    potato::RequestHandlerFlag::new(
                                        potato::HttpMethod::#http_method_ident,
                                        #final_path_lit,
                                        potato::HttpHandler::Async(#wrapper_fn_name),
                                        potato::RequestHandlerFlagDoc::new(true, #doc_auth, "", "", "", #self_type_tag),
                                        #route_domain_lit,
                                        module_path!()
                                        )
                                    }
                        };

                        generated_code.push(route_register);
                    }
                }
            } else {
                // 没有 http_* 标注，保留原方法
                cleaned_items.push(item.clone());
            }
        } else {
            // 非方法项，直接保留
            cleaned_items.push(item.clone());
        }
    }

    // 生成清理后的 impl 块
    let mut cleaned_impl = item_impl.clone();
    cleaned_impl.items = cleaned_items;

    // 生成最终代码：清理后的 impl 块 + 生成的独立函数和路由注册
    let output = quote! {
        #cleaned_impl

        #(#generated_code)*
    };

    output.into()
}

#[proc_macro_attribute]
pub fn preprocess(attr: TokenStream, input: TokenStream) -> TokenStream {
    preprocess_macro(attr, input)
}

#[proc_macro_attribute]
pub fn postprocess(attr: TokenStream, input: TokenStream) -> TokenStream {
    postprocess_macro(attr, input)
}

/// handle_error 属性宏 - 定义全局错误处理函数
///
/// # 签名要求
/// - 参数1: `req: &mut HttpRequest`
/// - 参数2: `err: anyhow::Error`
/// - 返回: `HttpResponse`
/// - 支持 async fn 和普通 fn
///
/// # 示例
/// ```rust,ignore
/// #[potato::handle_error]
/// async fn handle_error(req: &mut HttpRequest, err: anyhow::Error) -> HttpResponse {
///     HttpResponse::json(serde_json::json!({
///         "error": format!("{}", err)
///     }))
/// }
/// ```
fn handle_error_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    if !attr.is_empty() {
        return input;
    }

    let root_fn = syn::parse_macro_input!(input as syn::ItemFn);
    let fn_name = root_fn.sig.ident.clone();
    let is_async = root_fn.sig.asyncness.is_some();

    // 验证函数签名
    if root_fn.sig.inputs.len() != 2 {
        panic!("`handle_error` function must accept exactly two arguments");
    }

    let mut arg_types = vec![];
    for arg in root_fn.sig.inputs.iter() {
        match arg {
            syn::FnArg::Typed(arg) => {
                arg_types.push(arg.ty.to_token_stream().to_string().type_simplify())
            }
            _ => panic!("`handle_error` function does not support receiver argument"),
        }
    }

    if arg_types[0] != "& mut HttpRequest" {
        panic!(
            "`handle_error` first argument must be `&mut potato::HttpRequest`, got `{}`",
            arg_types[0]
        );
    }
    if arg_types[1] != "anyhow::Error" {
        panic!(
            "`handle_error` second argument must be `anyhow::Error`, got `{}`",
            arg_types[1]
        );
    }

    let ret_type = root_fn
        .sig
        .output
        .to_token_stream()
        .to_string()
        .type_simplify();
    if ret_type != "HttpResponse" {
        panic!(
            "`handle_error` return type must be `potato::HttpResponse`, got `{}`",
            ret_type
        );
    }

    // 生成适配器函数
    let wrap_name = format_ident!("__potato_error_handler_adapter_{}", fn_name);
    let wrap_name_inner = format_ident!("__potato_error_handler_adapter_inner_{}", fn_name);

    // 生成内部函数
    let call_body = if is_async {
        quote! { #fn_name(req, err).await }
    } else {
        quote! { #fn_name(req, err) }
    };

    quote! {
        #root_fn

        #[doc(hidden)]
        async fn #wrap_name_inner(
            req: &mut potato::HttpRequest,
            err: anyhow::Error,
        ) -> potato::HttpResponse {
            #call_body
        }

        #[doc(hidden)]
        pub fn #wrap_name(
            req: &mut potato::HttpRequest,
            err: anyhow::Error,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = potato::HttpResponse> + Send + '_>> {
            Box::pin(#wrap_name_inner(req, err))
        }

        potato::inventory::submit! {
            potato::ErrorHandlerFlag::new(
                potato::ErrorHandler::Async(#wrap_name)
            )
        }
    }
    .into()
}

#[proc_macro_attribute]
pub fn handle_error(attr: TokenStream, input: TokenStream) -> TokenStream {
    handle_error_macro(attr, input)
}

/// limit_size 属性宏 - 为 handler 设置独立的请求体大小限制
///
/// **语义说明**：该检查在 handler 执行前、但请求体已被连接层完整读入内存
/// 之后执行（事后检查）。header 限制按解析后的头表键值字节数合计，
/// 与连接层按原始头块字节数的口径略有差异。若需要读取期限制
/// （超限即断，不缓冲），请使用 `PipeContext::use_limit_size`。
///
/// # 参数
/// * 单个值: `#[potato::limit_size(1024 * 1024 * 1024)]` - 仅限制 body 为 1GB
/// * 命名参数: `#[potato::limit_size(header = 2 * 1024 * 1024, body = 500 * 1024 * 1024)]`
///
/// # 示例
/// ```rust,ignore
/// // 限制 body 为 1GB
/// #[potato::http_post("/upload")]
/// #[potato::limit_size(1024 * 1024 * 1024)]
/// async fn large_upload(req: &mut potato::HttpRequest) -> potato::HttpResponse {
///     todo!()
/// }
///
/// // 分别限制 header 和 body
/// #[potato::http_post("/upload")]
/// #[potato::limit_size(header = 2 * 1024 * 1024, body = 500 * 1024 * 1024)]
/// async fn medium_upload(req: &mut potato::HttpRequest) -> potato::HttpResponse {
///     todo!()
/// }
/// ```
#[proc_macro_attribute]
pub fn limit_size(attr: TokenStream, input: TokenStream) -> TokenStream {
    limit_size_macro(attr, input)
}

fn limit_size_macro(attr: TokenStream, input: TokenStream) -> TokenStream {
    // 解析参数
    let (max_header, max_body) = {
        let attr_tokens: proc_macro2::TokenStream = attr.clone().into();
        if attr_tokens.is_empty() {
            // 默认值: 不限制 header，使用全局 body 限制
            (None, None)
        } else {
            // 尝试解析为命名参数或单值
            let result = syn::parse::Parser::parse2(
                |input: syn::parse::ParseStream| -> syn::Result<(Option<syn::Expr>, Option<syn::Expr>)> {
                    let mut header_expr = None;
                    let mut body_expr = None;

                    // 尝试解析命名参数
                    while !input.is_empty() {
                        let ident: Ident = input.parse()?;
                        input.parse::<Token![=]>()?;
                        let value: syn::Expr = input.parse()?;

                        match ident.to_string().as_str() {
                            "header" => header_expr = Some(value),
                            "body" => body_expr = Some(value),
                            _ => return Err(syn::Error::new(ident.span(), "expected 'header' or 'body'")),
                        }

                        // 可选的逗号
                        if input.peek(Token![,]) {
                            input.parse::<Token![,]>()?;
                        }
                    }

                    Ok((header_expr, body_expr))
                },
                attr_tokens.clone(),
            );

            match result {
                Ok((h, b)) => (h, b),
                Err(_) => {
                    // 解析失败，尝试作为单值（body 限制）
                    if let Ok(expr) = syn::parse2::<syn::Expr>(attr_tokens) {
                        (None, Some(expr))
                    } else {
                        (None, None)
                    }
                }
            }
        }
    };

    let root_fn = syn::parse_macro_input!(input as syn::ItemFn);

    // 生成 header 检查代码（按解析后的头表键值字节数合计；与连接层
    // use_limit_size 的原始头块字节数口径略有差异，属 handler 级双重保险）
    let header_check = if let Some(header_expr) = max_header {
        quote! {
            // 检查 header 大小
            let header_len: usize = req
                .headers
                .iter()
                .map(|(k, v)| k.to_str().len() + v.as_str().len())
                .sum();
            if header_len > #header_expr {
                let mut res = potato::HttpResponse::text(format!(
                    "Payload Too Large: header size {} bytes exceeds limit {} bytes",
                    header_len, #header_expr
                ));
                res.http_code = 413;
                return res;
            }
        }
    } else {
        quote! {}
    };

    // 生成检查代码
    let body_check = if let Some(body_expr) = max_body {
        quote! {
            // 检查 body 大小
            let body_len = req.body.len();
            if body_len > #body_expr {
                let mut res = potato::HttpResponse::text(format!(
                    "Payload Too Large: body size {} bytes exceeds limit {} bytes",
                    body_len, #body_expr
                ));
                res.http_code = 413;
                return res;
            }
        }
    } else {
        quote! {}
    };

    // 克隆整个函数，然后修改 block
    let mut wrapped_fn = root_fn.clone();
    let original_block = root_fn.block.as_ref();
    let new_block: syn::Block = syn::parse_quote!({
        #header_check
        #body_check
        #original_block
    });
    *wrapped_fn.block = new_block;

    quote! {
        #wrapped_fn
    }
    .into()
}

/// header 属性宏 - 这是一个占位宏，实际解析在 http_handler_macro 中完成
/// 这个宏的存在使得 #[potato::header(...)] 语法能够被编译器识别
#[proc_macro_attribute]
pub fn header(_attr: TokenStream, input: TokenStream) -> TokenStream {
    // 直接返回原始函数，不做任何修改
    // 实际的 header 解析和处理在 http_get/http_post 等宏中完成
    input
}

/// cors 属性宏 - 这是一个占位宏，实际解析在 http_handler_macro 中完成
/// 这个宏的存在使得 #[potato::cors(...)] 语法能够被编译器识别
#[proc_macro_attribute]
pub fn cors(_attr: TokenStream, input: TokenStream) -> TokenStream {
    // 直接返回原始函数，不做任何修改
    // 实际的 cors 解析和处理在 http_handler_macro 中完成
    input
}

#[proc_macro]
pub fn embed_dir(input: TokenStream) -> TokenStream {
    let path = syn::parse_macro_input!(input as syn::LitStr).value();
    quote! {{
        #[derive(potato::rust_embed::Embed)]
        #[folder = #path]
        struct Asset;

        potato::load_embed::<Asset>()
    }}
    .into()
}

/// zstd 内嵌目录宏（需 potato `embed-zstd` feature，其转发本 crate 的
/// `zstd-embed` feature 才会导出）：构建期把目录递归逐文件 zstd 压缩为
/// 静态字节表，运行时请求首次命中才解压（potato 侧 OnceLock 缓存），
/// 二进制与内存均以压缩形态持有前端资源。
///
/// debug 构建（debug_assertions）展开为运行时目录直读
/// （`potato::load_embed_zstd_fs`），保留 rust-embed 式「改完即生效」的
/// 开发体验；release 构建才真正压缩内嵌。
#[cfg(feature = "zstd-embed")]
#[proc_macro]
pub fn embed_dir_zstd(input: TokenStream) -> TokenStream {
    let path = syn::parse_macro_input!(input as syn::LitStr).value();
    // 宏展开期 cwd 与 rust-embed 同机制：CARGO_MANIFEST_DIR 指向消费方
    // crate 目录，相对路径据此解析。
    let manifest_dir = match std::env::var("CARGO_MANIFEST_DIR") {
        Ok(v) => v,
        Err(_) => panic!("embed_dir_zstd!: CARGO_MANIFEST_DIR 不可用"),
    };
    let root = std::path::Path::new(&manifest_dir).join(&path);
    if !root.is_dir() {
        panic!("embed_dir_zstd!: 目录不存在：{}", root.display());
    }

    // 递归收集常规文件；相对路径统一 '/'；排序保证展开确定性（增量重建
    // 与 ETag 稳定的前提）。
    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("embed_dir_zstd!: 读目录失败 {}：{e}", dir.display()));
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(&root)
                    .unwrap_or(p.as_path())
                    .to_str()
                    .expect("embed_dir_zstd!: 路径含非 UTF-8 字符")
                    .replace('\\', "/");
                files.push((rel, p));
            }
        }
    }
    files.sort();

    let mut items = Vec::with_capacity(files.len());
    for (rel, abs) in &files {
        let data = std::fs::read(abs)
            .unwrap_or_else(|e| panic!("embed_dir_zstd!: 读文件失败 {}：{e}", abs.display()));
        let origin_len = data.len() as u64;
        // level 19：前端文本类资产压缩比接近上限；构建期一次付出，
        // 3-4MB 量级目录实测亚秒。
        let compressed = zstd::stream::encode_all(&data[..], 19)
            .unwrap_or_else(|e| panic!("embed_dir_zstd!: 压缩失败 {}：{e}", abs.display()));
        let literal = proc_macro2::Literal::byte_string(&compressed);
        items.push(quote! { (#rel, #literal, #origin_len) });
    }

    let files_table = quote! { &[#(#items),*] };
    quote! {{
        // debug 直读也经 CARGO_MANIFEST_DIR 钉绝对路径（与 rust-embed 动态
        // 模式同机制），不受运行进程 cwd 影响。
        #[cfg(debug_assertions)]
        let inner = potato::load_embed_zstd_fs(concat!(env!("CARGO_MANIFEST_DIR"), "/", #path));
        #[cfg(not(debug_assertions))]
        let inner = {
            static POTATO_EMBED_ZSTD_FILES: &[(&str, &[u8], u64)] = #files_table;
            potato::load_embed_zstd(POTATO_EMBED_ZSTD_FILES)
        };
        inner
    }}
    .into()
}

#[proc_macro_derive(StandardHeader)]
pub fn standard_header_derive(input: TokenStream) -> TokenStream {
    let root_enum = syn::parse_macro_input!(input as syn::ItemEnum);
    let enum_name = root_enum.ident;
    let mut try_from_str_dispatch_items = Vec::new();
    let mut to_str_items = vec![];
    let mut headers_items = vec![];
    let mut headers_apply_items = vec![];
    for root_field in root_enum.variants.iter() {
        let name = root_field.ident.clone();
        if root_field.fields.iter().next().is_some() {
            panic!("unsupported enum type");
        }
        let str_name = name.to_string().replace("_", "-");
        let len = str_name.len();
        let first_char = str_name.chars().next().unwrap().to_ascii_lowercase();
        try_from_str_dispatch_items.push((
            first_char,
            len,
            quote! { if value.eq_ignore_ascii_case(#str_name) => Some(Self::#name), },
        ));
        to_str_items.push(quote! { Self::#name => #str_name, });
        headers_items.push(quote! { #name(String), });
        headers_apply_items
            .push(quote! { Headers::#name(s) => self.set_header(HeaderItem::#name.to_str(), s), });
    }
    let try_from_str_dispatch_items = try_from_str_dispatch_items
        .into_iter()
        .map(|(first, len, item)| quote! { (#first, #len) #item });
    let r = quote! {
            impl #enum_name {
                pub fn try_from_str(value: &str) -> Option<Self> {
                    let bytes = value.as_bytes();
                    if bytes.is_empty() {
                        return None;
                    }
                    let first = bytes[0].to_ascii_lowercase() as char;
                    match (first, bytes.len()) {
                        #( #try_from_str_dispatch_items )*
                        _ => None,
                    }
                }

            pub fn to_str(&self) -> &'static str {
                match self {
                    #( #to_str_items )*
                }
            }
        }

        #[derive(Clone)]
        pub enum Headers {
            #( #headers_items )*
            Custom((String, String)),
        }

        impl HttpRequest {
            pub fn apply_header(&mut self, header: Headers) {
                match header {
                    #( #headers_apply_items )*
                    Headers::Custom((k, v)) => self.set_header(&k[..], v),
                }
            }
        }
    };
    r.into()
}

/// 编程式推流入进程媒体总线的宏标注形态：`push!(path, key = value, …)`
/// 内部构造 `MediaRequest::publish(path, MediaProtocol::Rtmp)` 并按参数
/// 标注填充，块尾表达式为 `potato::push(&req)` future（调用方 `.await?`
/// 得 `Publisher`）。等价的程序化形态是直接收 `MediaRequest` 的
/// `potato::push(&req)` 函数（需指明协议时用它）。
///
/// 参数（全部可选，缺省走总线内部默认）——值形态对齐 http 头标注的
/// `Key = "value"`：字符串值走 `parse`（`"true"` / 毫秒数字符串），闭包
/// 值直接表达式；非字面量数值/布尔表达式按 `as` 转换：
///
/// - `gop_cache = "true"`：单流 GOP cache（缺省开，上限 2500 帧）
/// - `continue_push_ms = "3000"`：断连续推窗口（流级）
/// - `on_publish_webhook = "http://…"`：on_publish 外呼（流级）
/// - `publish_auth = |req| async move { Ok(()) }`：推流放行钩子（流级）
/// - `play_auth = |req| async move { Ok(()) }`：观看放行钩子（流级）
///
/// ```ignore
/// let publisher = potato::push!("app1/s1", gop_cache = "true").await?;
/// ```
#[proc_macro]
pub fn push(input: TokenStream) -> TokenStream {
    push_impl(input.into()).into()
}

/// [`push`] 实现：`(path_expr, key = value, …)` → 构造请求 + 参数赋值 +
/// 尾表达式 `potato::push(&req)`
fn push_impl(input: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    use syn::parse::Parser;

    let parser = |input: syn::parse::ParseStream| {
        // path 表达式（字符串字面量为主，凡 Into<String> 皆可）
        let path: syn::Expr = input.parse()?;
        let mut params: Vec<(Ident, syn::Expr)> = Vec::new();
        while !input.is_empty() {
            let _: Token![,] = input.parse()?;
            if input.is_empty() {
                break;
            }
            let key: Ident = input.parse()?;
            let _: Token![=] = input.parse()?;
            let value: syn::Expr = input.parse()?;
            params.push((key, value));
        }
        Ok((path, params))
    };
    let parsed = parser.parse2(input);
    let (path, params) = match parsed {
        Ok(pair) => pair,
        Err(e) => return e.to_compile_error(),
    };

    let mut assigns: Vec<proc_macro2::TokenStream> = Vec::with_capacity(params.len());
    for (key, value) in params {
        let assign = match key.to_string().as_str() {
            "gop_cache" => match &value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(lit),
                    ..
                }) => quote::quote! {
                    __potato_push_req.gop_cache = Some(#lit
                        .parse::<bool>()
                        .expect("push! gop_cache expects \"true\"/\"false\""));
                },
                _ => quote::quote! {
                    __potato_push_req.gop_cache = Some((#value) as bool);
                },
            },
            "continue_push_ms" => match &value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(lit),
                    ..
                }) => quote::quote! {
                    __potato_push_req.continue_push_ms = Some(#lit
                        .parse::<u64>()
                        .expect("push! continue_push_ms expects u64 string"));
                },
                _ => quote::quote! {
                    __potato_push_req.continue_push_ms = Some((#value) as u64);
                },
            },
            "on_publish_webhook" => quote::quote! {
                __potato_push_req.on_publish_webhook = Some((#value).to_string());
            },
            "publish_auth" => quote::quote! {
                __potato_push_req.publish_auth =
                    Some(potato::media::auth_hook(#value));
            },
            "play_auth" => quote::quote! {
                __potato_push_req.play_auth =
                    Some(potato::media::auth_hook(#value));
            },
            other => {
                return syn::Error::new_spanned(
                    &key,
                    format!(
                        "unknown push! parameter `{other}`: expected \
                         gop_cache / continue_push_ms / on_publish_webhook / \
                         publish_auth / play_auth"
                    ),
                )
                .to_compile_error();
            }
        };
        assigns.push(assign);
    }

    quote::quote! {
        {
            let mut __potato_push_req = potato::media::MediaRequest::publish(
                #path,
                potato::media::MediaProtocol::Rtmp,
            );
            #( #assigns )*
            // req 所有权移入 future：调用方拿到的是自持请求的 future，
            // .await 时临时局部量已随块结束消失不再借用
            async move { potato::push(&__potato_push_req).await }
        }
    }
}

#[cfg(test)]
mod postprocess_signature_tests {
    use super::*;

    fn validate_signature(source: &str) -> (String, bool, bool) {
        validate_postprocess_signature(&syn::parse_str(source).unwrap())
    }

    #[test]
    fn accepts_two_to_four_arguments() {
        validate_signature(
            "async fn post(_req: &mut potato::HttpRequest, _res: &mut potato::HttpResponse) {}",
        );
        validate_signature(
            "async fn post(_req: &mut potato::HttpRequest, _res: &mut potato::HttpResponse, _cache: &mut potato::OnceCache) {}",
        );
        validate_signature(
            "async fn post(_req: &mut potato::HttpRequest, _res: &mut potato::HttpResponse, _once: &mut potato::OnceCache, _session: &mut potato::SessionCache) {}",
        );
    }

    #[test]
    #[should_panic(expected = "`postprocess` function must accept two to four arguments")]
    fn rejects_zero_arguments() {
        validate_signature("async fn post() {}");
    }

    #[test]
    #[should_panic(expected = "`postprocess` function must accept two to four arguments")]
    fn rejects_one_argument() {
        validate_signature("async fn post(_req: &mut potato::HttpRequest) {}");
    }

    #[test]
    #[should_panic(expected = "`postprocess` function must accept two to four arguments")]
    fn rejects_five_arguments() {
        validate_signature(
            "async fn post(_req: &mut potato::HttpRequest, _res: &mut potato::HttpResponse, _once: &mut potato::OnceCache, _session: &mut potato::SessionCache, _extra: ()) {}",
        );
    }
}

