//! `#[graphql]` 属性宏：`Item::Struct` 生成 Field 包装 + Builder 宏 +
//! schema 描述四件套；`Item::Enum` 生成 union 描述 + 变体分派 resolve；
//! `Item::Fn` 做签名翻译（返回类型 → `Graphql<T>` 家族，函数体零改写地包
//! 进 async 块尾接 `Into::into`/`map`）。
//!
//! 与运行时（potato/src/graphql/）的对接点：
//! - resolve 逐槽装配：`FieldSlot::finish/ready/pending` + `assemble`；
//! - 叶子/对象发射：`(&Wrap(&v)).gql_emit(..)`（autoref 双探测）；
//! - 闭包返回值：`OutWrap(v).into_field_result()`（Result 优先、裸值兜底）。

use proc_macro::TokenStream;
use quote::{format_ident, quote, ToTokens};

use crate::utils::StringExt as _;

pub fn graphql(attr: TokenStream, input: TokenStream) -> TokenStream {
    // args 仅允许空 | mutation（mutation 仅属于 impl 块，见 design mutation 节）
    let is_mutation_block = match attr.to_string().replace(' ', "").as_str() {
        "" => false,
        "mutation" => true,
        _ => panic!("#[graphql(..)] attribute argument must be `mutation`"),
    };
    let cloned = input.clone();
    if let Ok(item) = syn::parse::<syn::ItemFn>(cloned.clone()) {
        if is_mutation_block {
            panic!("#[graphql(mutation)] is only valid on impl blocks (mutation methods live in impl)");
        }
        return graphql_fn(item).into();
    }
    if let Ok(item) = syn::parse::<syn::ItemStruct>(cloned.clone()) {
        if is_mutation_block {
            panic!("#[graphql(mutation)] is only valid on impl blocks (mutation fields no longer live on structs)");
        }
        return graphql_struct(item).into();
    }
    if let Ok(item) = syn::parse::<syn::ItemEnum>(cloned.clone()) {
        if is_mutation_block {
            panic!("#[graphql(mutation)] is only valid on impl blocks");
        }
        return graphql_enum(item).into();
    }
    if let Ok(item) = syn::parse::<syn::ItemImpl>(cloned) {
        return graphql_impl(item, is_mutation_block).into();
    }
    panic!("#[graphql] only supports struct / enum / fn / impl items");
}

// ---------- impl 侧（mutation 方法表） ----------

/// `#[potato::graphql]` / `#[potato::graphql(mutation)]` 标注 impl 块：
/// 剥除方法级 `#[mutation]` 标记（非注册宏的裸属性，块级宏扫描 token 剥除），
/// 按 args 收集方法表，生成 `impl GraphqlMutations for Type`。
/// 块级 (mutation) → 全部方法；裸块级 → 仅带标记方法。
fn graphql_impl(item: syn::ItemImpl, all_mutations: bool) -> proc_macro2::TokenStream {
    if !item.generics.params.is_empty() {
        panic!("#[graphql] does not support generic impls");
    }
    // 目标类型：impl Type（含泛型参数的类型不支持，见上）
    let ty = &item.self_ty;

    let mut method_names: Vec<String> = Vec::new();
    let mut method_metas: Vec<MutationMethodMeta> = Vec::new();
    for item_impl in item.items.iter() {
        let syn::ImplItem::Fn(m) = item_impl else {
            continue;
        };
        // 方法级 #[mutation] 标记收集 + 剥除（精确单 ident 匹配，#[mutation_x] 不误伤）
        let mut marked = false;
        let mut kept_attrs: Vec<syn::Attribute> = Vec::new();
        for a in &m.attrs {
            let is_mutation_mark = a.path().segments.len() == 1 && a.path().segments[0].ident == "mutation";
            if is_mutation_mark {
                // 块级 (mutation) 全量块内出现 #[mutation]：冗余容忍剥除
                if !all_mutations {
                    marked = true;
                }
            } else {
                kept_attrs.push(a.clone());
            }
        }
        if m.sig.inputs.iter().any(|i| matches!(i, syn::FnArg::Receiver(_))) {
            panic!(
                "mutation method `{}` must be an associated function without self: mutation requests skip the handler and root object; data arrives via parameters",
                m.sig.ident
            );
        }
        if marked || all_mutations {
            let ret = match &m.sig.output {
                syn::ReturnType::Type(_, t) => {
                    let t = (**t).clone();
                    let is_result = is_result_ty(&t);
                    Some((t, is_result))
                }
                syn::ReturnType::Default => None,
            };
            let args: Vec<(String, syn::Type, bool)> = m
                .sig
                .inputs
                .iter()
                .filter_map(|i| match i {
                    syn::FnArg::Typed(pat) => {
                        let name = match &*pat.pat {
                            syn::Pat::Ident(pi) => pi.ident.to_string(),
                            _ => panic!("mutation method arguments must be simple idents"),
                        };
                        // 前导下划线是 Rust 惯例（未使用形参），不进 GraphQL
                        // 暴露名——表名/提取名一律用剥除后的名字
                        let name = name.trim_start_matches('_').to_string();
                        let ty = (*pat.ty).clone();
                        let required = !analyze_is_option(&ty);
                        Some((name, ty, required))
                    }
                    _ => None,
                })
                .collect();
            let (ret, is_result) = ret.map_or((None, false), |(t, r)| (Some(t), r));
            method_names.push(m.sig.ident.to_string());
            method_metas.push(MutationMethodMeta {
                ident: m.sig.ident.clone(),
                ret,
                is_async: m.sig.asyncness.is_some(),
                is_result,
                args,
            });
        }
    }

    let desc_static = gen_mutation_desc(&method_metas);
    let exec_arms = gen_mutation_exec_arms(ty, &method_metas);
    let mutation_client_macros = gen_mutation_client_macros(ty, &method_metas);

    let mut out_item = item.clone();
    // 剥除已收集的方法级 #[mutation] 标记（原 impl 块干净透传）
    for (orig, out) in item.items.iter().zip(out_item.items.iter_mut()) {
        let (syn::ImplItem::Fn(a), syn::ImplItem::Fn(b)) = (orig, out) else {
            continue;
        };
        b.attrs.retain(|at| {
            !(at.path().segments.len() == 1 && at.path().segments[0].ident == "mutation")
        });
        let _ = a;
    }

    for m in &method_metas {
        if let Some(t) = &m.ret {
            let text = quote::ToTokens::to_token_stream(t).to_string().replace(' ', "");
            if text.contains("Stream") {
                panic!(
                    "mutation method `{}` must not return a Stream (streams are subscription-only)",
                    m.ident
                );
            }
        }
    }

    quote! {
        #out_item

        #[automatically_derived]
        impl potato::graphql::GraphqlMutations for #ty {
            const GQL_MUTATIONS: &'static [potato::graphql::GqlMutationDesc] = #desc_static;

            fn mutation_exec<'a>(
                name: &'a str,
                args: &'a potato::serde_json::Map<std::string::String, potato::serde_json::Value>,
                ctx: &'a potato::graphql::GraphqlContext,
                sel: &'a potato::graphql::GraphqlSelection,
            ) -> std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = (
                std::result::Result<potato::serde_json::Value, potato::graphql::GraphqlError>,
                std::vec::Vec<potato::graphql::GraphqlError>,
            )> + std::marker::Send + 'a>> {
                std::boxed::Box::pin(async move {
                    use potato::graphql::Emit as _;
                    match name {
                        #(#exec_arms)*
                        __other => potato::graphql::FieldSlot::finish_tuple(
                            std::result::Result::Err(potato::graphql::GraphqlError::new(format!(
                                "unknown mutation field `{__other}`",
                            ))),
                            std::vec::Vec::new(),
                            std::vec::Vec::new(),
                            true,
                        ),
                    }
                })
            }
        }

        #mutation_client_macros
    }
}

struct MutationMethodMeta {
    ident: syn::Ident,
    ret: Option<syn::Type>,
    is_async: bool,
    is_result: bool,
    args: Vec<(String, syn::Type, bool)>,
}

fn is_result_ty(ty: &syn::Type) -> bool {
    if let syn::Type::Path(p) = ty {
        if let Some(seg) = p.path.segments.last() {
            return seg.ident == "Result";
        }
    }
    false
}

fn analyze_is_option(ty: &syn::Type) -> bool {
    option_inner(ty).is_some()
}

/// 剥 mutation 方法返回类型的 Result 外壳（`Result<T, E>` /
/// `anyhow::Result<T>` → `T`；Err 走 per-field 错误通道）。
fn strip_result(ty: &syn::Type) -> syn::Type {
    if let syn::Type::Path(p) = ty {
        if let Some(seg) = p.path.segments.last() {
            if seg.ident == "Result" {
                if let syn::PathArguments::AngleBracketed(a) = &seg.arguments {
                    if let Some(syn::GenericArgument::Type(inner)) = a.args.first() {
                        return inner.clone();
                    }
                }
            }
        }
    }
    ty.clone()
}

/// 方法表静态描述（关联常量 const 上下文：标量直引 GQL_SCALAR_* 常量）。
fn gen_mutation_desc(metas: &[MutationMethodMeta]) -> proc_macro2::TokenStream {
    let items = metas.iter().map(|m| {
        let name = m.ident.to_string();
        let arg_items = m.args.iter().filter_map(|(arg_name, arg_ty, required)| {
            // &GraphqlContext 注入形参不进方法表
            let text = arg_ty.to_token_stream().to_string().replace(' ', "");
            if text.contains("GraphqlContext") {
                return None;
            }
            let n = arg_name.clone();
            let req = *required;
            let tyref = analyze_ty(arg_ty).tyref_expr();
            Some(quote! {
                potato::graphql::GqlArgDesc {
                    name: #n,
                    ty: #tyref,
                    required: #req,
                    description: "",
                }
            })
        });
        let tyref = match &m.ret {
            Some(t) => analyze_ty(&strip_result(t)).tyref_expr(),
            None => quote! { &(potato::graphql::GqlTypeRef::Nullable(&potato::graphql::GqlTypeRef::Named(potato::graphql::GQL_SCALAR_STRING))) },
        };
        quote! {
            potato::graphql::GqlMutationDesc {
                name: #name,
                args: &[#(#arg_items,)*],
                ty: #tyref,
                description: "",
            }
        }
    });
    quote! { &[#(#items,)*] }
}

/// exec 逐方法臂：参数提取（调用点参数优先、ctx（variables）兜底；
/// &GraphqlContext 注入）→ 调关联函数 → OutWrap 收敛 → Emit 发射 →
/// finish_tuple（可空收口）。
fn gen_mutation_exec_arms(
    ty: &syn::Type,
    metas: &[MutationMethodMeta],
) -> Vec<proc_macro2::TokenStream> {
    metas
        .iter()
        .map(|m| {
            let name = m.ident.to_string();
            let method_ident = m.ident.clone();
            let mut arg_exprs = Vec::new();
            let mut arg_lets = Vec::new();
            for (i, (arg_name, arg_ty, _required)) in m.args.iter().enumerate() {
                let ident = syn::Ident::new(&format!("__arg{i}"), proc_macro2::Span::call_site());
                // &GraphqlContext 注入：按路径末段精确判定（子串 contains 会
                // 误伤任何名字里带 GraphqlContext 的类型）
                let is_gql_ctx = matches!(
                    arg_ty,
                    syn::Type::Reference(r)
                        if matches!(
                            &*r.elem,
                            syn::Type::Path(p)
                                if p.path.segments.last().is_some_and(|s| s.ident == "GraphqlContext")
                        )
                );
                if is_gql_ctx {
                    arg_exprs.push(quote! { ctx });
                    continue;
                }
                let n = arg_name.clone();
                // Option<T> 参数：缺省 None（标准可空参数；不报 missing）。
                // syn 解析判定（此前裸串 strip_prefix，限定路径
                // std::option::Option<T> 会漏判落进必填臂）
                if let Some(inner) = option_inner(arg_ty) {
                    let inner_ty: proc_macro2::TokenStream = quote! { #inner };
                    arg_lets.push(quote! {
                        let #ident: #arg_ty = match args
                            .get(#n)
                            .or_else(|| ctx.get(#n))
                        {
                            std::option::Option::Some(__potato_v) => {
                                match <#inner_ty as potato::graphql::VarValue>::from_var(__potato_v) {
                                    std::result::Result::Ok(__potato_x) => {
                                        std::option::Option::Some(__potato_x)
                                    }
                                    std::result::Result::Err(__potato_e) => {
                                        return potato::graphql::FieldSlot::finish_tuple(
                                            std::result::Result::Err(__potato_e),
                                            std::vec::Vec::new(),
                                            __bp.clone(),
                                            true,
                                        );
                                    }
                                }
                            }
                            std::option::Option::None => std::option::Option::None,
                        };
                    });
                    arg_exprs.push(quote! { #ident });
                    continue;
                }
                // 元组 Output 的 async 块内无 FromResidual：? 展开为显式 match
                arg_lets.push(quote! {
                    let #ident: #arg_ty = match args
                        .get(#n)
                        .or_else(|| ctx.get(#n))
                        .map(potato::graphql::VarValue::from_var)
                    {
                        std::option::Option::Some(std::result::Result::Ok(v)) => v,
                        std::option::Option::Some(std::result::Result::Err(e)) => {
                            return potato::graphql::FieldSlot::finish_tuple(
                                std::result::Result::Err(e),
                                std::vec::Vec::new(),
                                __bp.clone(),
                                true,
                            );
                        }
                        std::option::Option::None => {
                            return potato::graphql::FieldSlot::finish_tuple(
                                std::result::Result::Err(potato::graphql::GraphqlError::new(
                                    format!("missing argument `{}` on mutation `{}`", #n, #name),
                                )),
                                std::vec::Vec::new(),
                                __bp.clone(),
                                true,
                            );
                        }
                    };
                });
                arg_exprs.push(quote! { #ident });
            }
            let nullable = match &m.ret {
                Some(t) => analyze_ty(&strip_result(t)).nullable(),
                None => true,
            };
            let is_async = match m.is_async {
                true => quote! { .await },
                false => quote! {},
            };
            // Result 返回 → OutWrap 直装（by-value Result impl 吃 T/E 双参）；
            // 裸值 → Ok::<_, GraphqlError> 包装命中同一 impl
            let call_wrap = match m.is_result {
                true => quote! {},
                false => quote! { std::result::Result::Ok::<_, potato::graphql::GraphqlError> },
            };
            quote! {
                #name => {
                    // 参数级错误的 path 基座（此前一概空路径，errors 无定位）
                    let __bp: std::vec::Vec<potato::graphql::PathSeg> =
                        std::vec![potato::graphql::PathSeg::Field(std::string::String::from(#name))];
                    #(#arg_lets)*
                    let mut __le = std::vec::Vec::new();
                    let mut __p = __bp.clone();
                    let __call = #ty :: #method_ident(#(#arg_exprs,)*)#is_async;
                    let __r = match potato::graphql::FieldOut::into_field_result(
                        potato::graphql::OutWrap(#call_wrap(__call)),
                    ) {
                        std::result::Result::Ok(__v) => {
                            let __sel: &potato::graphql::GraphqlSelection = sel;
                            (&potato::graphql::Wrap(&__v)).gql_emit(__sel, ctx, &mut __p, &mut __le).await
                        }
                        std::result::Result::Err(__e) => std::result::Result::Err(__e),
                    };
                    potato::graphql::FieldSlot::finish_tuple(__r, __le, __p, #nullable)
                }
            }
        })
        .collect()
}

// ---------- 字段类型分析 ----------

#[derive(Clone, Copy, PartialEq)]
enum Wrap {
    Nullable,
    List,
}

#[derive(Clone)]
enum Leaf {
    /// 内置标量名（String/Int/Float/Boolean）。
    Scalar(&'static str),
    /// 对象类型路径（必须自身标了 #[graphql]）。
    Object(proc_macro2::TokenStream),
}

/// 字段类型分析结果：包装层（外→内）+ 具名叶子。
struct FieldTy {
    wraps: Vec<Wrap>,
    leaf: Leaf,
}

impl FieldTy {
    /// 最外层是否可空（Option 直接包裹）。
    fn nullable(&self) -> bool {
        self.wraps.first() == Some(&Wrap::Nullable)
    }

    /// schema 静态类型引用表达式（产出 `&'static GqlTypeRef`）。
    fn tyref_expr(&self) -> proc_macro2::TokenStream {
        let mut cur = match &self.leaf {
            Leaf::Scalar(name) => {
                // GQL_DESC 是 const 关联常量：const 上下文直引静态标量常量
                //（scalar_desc 非 const fn，str 匹配 const 化未稳定）
                let const_ident = match *name {
                    "String" => quote! { potato::graphql::GQL_SCALAR_STRING },
                    "Float" => quote! { potato::graphql::GQL_SCALAR_FLOAT },
                    "Boolean" => quote! { potato::graphql::GQL_SCALAR_BOOLEAN },
                    "ID" => quote! { potato::graphql::GQL_SCALAR_ID },
                    _ => quote! { potato::graphql::GQL_SCALAR_INT },
                };
                quote! { potato::graphql::GqlTypeRef::Named(#const_ident) }
            }
            Leaf::Object(path) => {
                quote! { potato::graphql::GqlTypeRef::Named(<#path as potato::graphql::GraphqlObject>::GQL_DESC) }
            }
        };
        for w in self.wraps.iter().rev() {
            cur = match w {
                Wrap::Nullable => quote! { potato::graphql::GqlTypeRef::Nullable(&(#cur)) },
                Wrap::List => quote! { potato::graphql::GqlTypeRef::List(&(#cur)) },
            };
        }
        quote! { &(potato::graphql::GqlTypeRef::NonNull(&(#cur))) }
    }
}

fn option_inner(ty: &syn::Type) -> Option<&syn::Type> {
    let path = match ty {
        syn::Type::Path(p) => p,
        _ => return None,
    };
    let seg = path.path.segments.last()?;
    if seg.ident != "Option" {
        return None;
    }
    match &seg.arguments {
        syn::PathArguments::AngleBracketed(args) => match args.args.first()? {
            syn::GenericArgument::Type(t) => Some(t),
            _ => None,
        },
        _ => None,
    }
}

fn vec_inner(ty: &syn::Type) -> Option<&syn::Type> {
    let path = match ty {
        syn::Type::Path(p) => p,
        _ => return None,
    };
    let seg = path.path.segments.last()?;
    if seg.ident != "Vec" {
        return None;
    }
    match &seg.arguments {
        syn::PathArguments::AngleBracketed(args) => match args.args.first()? {
            syn::GenericArgument::Type(t) => Some(t),
            _ => None,
        },
        _ => None,
    }
}

fn analyze_ty(ty: &syn::Type) -> FieldTy {
    if let Some(inner) = option_inner(ty) {
        let mut f = analyze_ty(inner);
        f.wraps.insert(0, Wrap::Nullable);
        f
    } else if let Some(inner) = vec_inner(ty) {
        let mut f = analyze_ty(inner);
        f.wraps.insert(0, Wrap::List);
        f
    } else {
        FieldTy {
            wraps: Vec::new(),
            leaf: leaf_of(ty),
        }
    }
}

fn leaf_of(ty: &syn::Type) -> Leaf {
    let type_str = ty.to_token_stream().to_string().type_simplify();
    if let Some(name) = potato_scalar(&type_str) {
        return Leaf::Scalar(name);
    }
    match ty {
        syn::Type::Path(p) if p.qself.is_none() => {
            // 带泛型实参的非 Option/Vec 类型不支持
            let has_generics = p
                .path
                .segments
                .iter()
                .any(|s| !matches!(s.arguments, syn::PathArguments::None));
            if has_generics {
                panic!(
                    "#[graphql] unsupported field type `{type_str}`: generic types other than Option/Vec are not supported"
                );
            }
            Leaf::Object(quote! { #p })
        }
        _ => panic!("#[graphql] unsupported field type `{type_str}`"),
    }
}

/// 宏侧内置标量映射（与 potato::graphql::scalar_desc 同表）。
fn potato_scalar(type_str: &str) -> Option<&'static str> {
    match type_str {
        "String" => Some("String"),
        "str" => Some("String"),
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
            Some("Int")
        }
        "f32" | "f64" => Some("Float"),
        "bool" => Some("Boolean"),
        _ => None,
    }
}

// ---------- 字段子属性 ----------

fn parse_field_graphql_attrs(attrs: &[syn::Attribute]) -> (bool, Vec<syn::Attribute>) {
    let mut subscription_only = false;
    let mut kept = Vec::new();
    for attr in attrs {
        let is_graphql = attr
            .path()
            .segments
            .last()
            .map(|s| s.ident == "graphql")
            .unwrap_or(false);
        if !is_graphql {
            kept.push(attr.clone());
            continue;
        }
        let tokens = match &attr.meta {
            syn::Meta::List(list) => list.tokens.clone(),
            _ => panic!("#[graphql(subscription)] expected on fields"),
        };
        let text = tokens.to_string();
        if text.contains("mutation") {
            // mutation 已迁 impl 块方法表（不在 struct 字段上标注，见 design mutation 节）
            panic!(
                "#[graphql(mutation)] on struct fields is no longer supported: mutation methods live in `#[potato::graphql] impl` blocks"
            );
        }
        if text.contains("subscription") {
            subscription_only = true;
        } else {
            panic!("unknown field sub-attribute in #[graphql(..)]: expected `subscription`");
        }
    }
    (subscription_only, kept)
}

struct FieldMeta {
    ident: syn::Ident,
    name: String,
    ty: syn::Type,
    fty: FieldTy,
    subscription_only: bool,
}

// ---------- struct 侧 ----------

fn graphql_struct(item: syn::ItemStruct) -> proc_macro2::TokenStream {
    if !item.generics.params.is_empty() {
        panic!("#[graphql] does not support generic structs");
    }
    let struct_name = &item.ident;
    let struct_name_str = struct_name.to_string();

    let syn::Fields::Named(fields_named) = &item.fields else {
        panic!("#[graphql] struct must have named fields");
    };

    let mut metas: Vec<FieldMeta> = Vec::new();
    let mut new_fields = proc_macro2::TokenStream::new();
    for field in &fields_named.named {
        let ident = field.ident.clone().expect("named field ident");
        let ty = field.ty.clone();
        let vis = &field.vis;
        let (subscription_only, kept_attrs) = parse_field_graphql_attrs(&field.attrs);
        let fty = analyze_ty(&ty);
        let attrs = &kept_attrs;
        quote! {
            #(#attrs)*
            #vis #ident: potato::graphql::Field<#ty>,
        }
        .to_tokens(&mut new_fields);
        metas.push(FieldMeta {
            name: ident.to_string(),
            ident,
            ty,
            fty,
            subscription_only,
        });
    }

    // 字段 schema 静态描述
    let field_descs = metas.iter().map(|f| {
        let name = &f.name;
        let tyref = f.fty.tyref_expr();
        let subscription_only = f.subscription_only;
        quote! {
            potato::graphql::GqlFieldDesc {
                name: #name,
                ty: #tyref,
                subscription_only: #subscription_only,
                description: "",
            }
        }
    });

    // resolve 逐字段臂
    let arms = metas.iter().map(gen_field_arm);
    // 订阅源臂
    let stream_arms = metas.iter().map(gen_stream_arm);

    let builder = gen_builder_macro(struct_name, &metas);
    let client_query_macro = gen_client_query_macro(struct_name, &struct_name_str);

    // 字段同名只读访问器（方法与字段分属不同 namespace 可共存）：客户端
    // 反序列化产物字段恒为 Value 态，直读内值；服务端惰性态误读 panic。
    let accessors = metas.iter().map(|f| {
        let ident = &f.ident;
        let ty = &f.ty;
        let name = &f.name;
        let doc = format!(
            "字段 `{name}` 已物化值的只读访问（客户端反序列化产物直读；服务端惰性态 panic）。"
        );
        let lazy_panic = format!(
            "field `{name}` read on a non-materialized (server-side lazy) value"
        );
        quote! {
            #[doc = #doc]
            pub fn #ident(&self) -> &#ty {
                match &self.#ident {
                    potato::graphql::Field::Value(__v) => __v,
                    _ => panic!(#lazy_panic),
                }
            }
        }
    });

    let struct_attrs = &item.attrs;
    let struct_vis = &item.vis;

    quote! {
        #(#struct_attrs)*
        #struct_vis struct #struct_name {
            #new_fields
        }

        #[automatically_derived]
        impl potato::graphql::GraphqlObject for #struct_name {
            const GQL_DESC: &'static potato::graphql::GqlTypeDesc = &potato::graphql::GqlTypeDesc {
                name: #struct_name_str,
                kind: potato::graphql::GqlKind::Object,
                description: "",
                fields: &[#(#field_descs,)*],
                members: &[],
            };

            fn resolve<'a>(
                &'a self,
                sel: &'a potato::graphql::GraphqlSelection,
                ctx: &'a potato::graphql::GraphqlContext,
                path: &'a mut std::vec::Vec<potato::graphql::PathSeg>,
                errors: &'a mut std::vec::Vec<potato::graphql::GraphqlError>,
            ) -> std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = std::result::Result<potato::serde_json::Value, potato::graphql::GraphqlError>> + Send + 'a>> {
                std::boxed::Box::pin(async move {
                    use potato::graphql::Emit as _;
                    let mut __slots = std::vec::Vec::new();
                    for __entry in sel.iter() {
                        let __k = __entry.output_key().to_owned();
                        let __slot = match __entry.name.as_str() {
                            #(#arms)*
                            "__typename" => potato::graphql::FieldSlot::ready(
                                __k,
                                std::result::Result::Ok(potato::serde_json::Value::from(
                                    <Self as potato::graphql::GraphqlObject>::GQL_DESC.name,
                                )),
                                std::vec::Vec::new(),
                            ),
                            "__schema" => {
                                use potato::graphql::MutationTableProbe as _;
                                let __sub = __entry.sub_sel();
                                let __root = <Self as potato::graphql::GraphqlObject>::gql_root_ref();
                                potato::graphql::FieldSlot::ready(
                                    __k,
                                    std::result::Result::Ok(potato::graphql::schema::introspect_schema(
                                        &__root,
                                        __sub,
                                        (&&potato::graphql::MutationProbe::<Self>::new())
                                            .gql_mutation_table(),
                                    )),
                                    std::vec::Vec::new(),
                                )
                            }
                            "__type" => {
                                let __nm = __entry
                                    .args
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                let __sub = __entry.sub_sel();
                                let __root = <Self as potato::graphql::GraphqlObject>::gql_root_ref();
                                potato::graphql::FieldSlot::ready(
                                    __k,
                                    std::result::Result::Ok(potato::graphql::schema::introspect_type(&__nm, &__root, __sub)),
                                    std::vec::Vec::new(),
                                )
                            }
                            __other => potato::graphql::FieldSlot::ready(
                                __k,
                                std::result::Result::Err(potato::graphql::GraphqlError::new(format!(
                                    "unknown field `{__other}` on type `{}`",
                                    <Self as potato::graphql::GraphqlObject>::GQL_DESC.name,
                                ))),
                                std::vec::Vec::new(),
                            ),
                        };
                        __slots.push(__slot);
                    }
                    match potato::graphql::assemble(__slots).await {
                        std::result::Result::Ok(__v) => std::result::Result::Ok(__v),
                        std::result::Result::Err(__out) => {
                            errors.extend(__out.errors);
                            std::result::Result::Err(
                                __out.trigger.expect("assemble outcome carries trigger"),
                            )
                        }
                    }
                })
            }

            fn subscription_stream(
                &self,
                __name: &str,
                __entry: &potato::graphql::SelectionEntry,
                __gctx: &potato::graphql::GraphqlContext,
            ) -> Option<std::pin::Pin<std::boxed::Box<dyn potato::graphql::GraphqlStream<Item = std::result::Result<(potato::serde_json::Value, std::vec::Vec<potato::graphql::GraphqlError>), potato::graphql::GraphqlError>> + Send>>> {
                match __name {
                    #(#stream_arms)*
                    _ => None,
                }
            }
        }

        #builder

        impl #struct_name {
            #(#accessors)*
        }

        #client_query_macro
    }
}

/// 客户端查询 DSL 宏生成：`XxxQuery!`（结构名 + Query，与 XxxBuilder!
/// 同构词法）。宏体在调用点展开——非 metavariable 的结构名按调用点作用
/// 域解析，跨模块使用需 `use 模块::{Xxx, XxxQuery};` 双导入。四臂语法
/// （端点路径由 `GraphqlClient` 方法首参携带，宏产物不带路径；mutation
/// 由 impl 展开生成的每方法宏承担，见 `gen_mutation_client_macros`）：
///
/// - `XxxQuery!()`                        → query（全字段选择集）
/// - `XxxQuery!(id: 1, role: role)`       → query + variables
/// - `XxxQuery!(tick)`                    → subscription（Stream 字段）
/// - `XxxQuery!(tick, limit: 5)`          → subscription + variables
fn gen_client_query_macro(
    struct_name: &syn::Ident,
    struct_name_str: &str,
) -> proc_macro2::TokenStream {
    let macro_name = syn::Ident::new(&format!("{struct_name_str}Query"), struct_name.span());
    let macro_mod = format_ident!(
        "__{}_potato_query_macro",
        struct_name.to_string().to_lowercase()
    );
    let doc = format!(
        "客户端查询 DSL 宏（与 `{struct_name_str}` 共生，`#[potato::graphql]` 顺带生成）：\
         参数值直接内联，返回 `GqlCall` 供 `GraphqlClient::query/subscribe` 使用\
         （端点路径为方法首参）。\
         注意：宏体内结构名按调用点作用域解析，跨模块需 `use 模块::{{ {struct_name_str}, {macro_name} }};` 双导入。"
    );
    quote! {
        #[doc = #doc]
        #[allow(unused_macros)]
        mod #macro_mod {
            // 与 XxxBuilder! 同款私有子模块舞步：宏与同名 type 分属不同 ns，
            // 但裸名 pub use 先解析到 type ns 撞 E0255；子模块内转让每步
            // use 均为路径解析（子模块内无同名 type），跨模块双导入全通。
            macro_rules! #macro_name {
                // query 无参：根对象全字段选择集
                () => {
                    potato::graphql::client::compose_query(
                        &<#struct_name as potato::graphql::GraphqlObject>::GQL_DESC,
                        ::std::vec::Vec::new(),
                    )
                };
                // query 带参（值直接内联 → variables 信封）
                ($($n:ident : $v:expr),* $(,)?) => {
                    potato::graphql::client::compose_query(
                        &<#struct_name as potato::graphql::GraphqlObject>::GQL_DESC,
                        ::std::vec![
                            $((::std::stringify!($n), potato::graphql::client::__inline(&$v))),*
                        ],
                    )
                };
                // subscription 无参（Stream 字段即订阅源）
                ($f:ident) => {
                    potato::graphql::client::compose_sub(
                        &<#struct_name as potato::graphql::GraphqlObject>::GQL_DESC,
                        ::std::stringify!($f),
                        ::std::vec::Vec::new(),
                    )
                };
                // subscription 带参
                ($f:ident, $($n:ident : $v:expr),* $(,)?) => {
                    potato::graphql::client::compose_sub(
                        &<#struct_name as potato::graphql::GraphqlObject>::GQL_DESC,
                        ::std::stringify!($f),
                        ::std::vec![
                            $((::std::stringify!($n), potato::graphql::client::__inline(&$v))),*
                        ],
                    )
                };
            }

            pub(crate) use #macro_name as #macro_name;
        }

        #[allow(unused_imports)]
        pub(crate) use #macro_mod::#macro_name;
    }
}

/// 每方法 mutation 宏生成：`#[potato::graphql(mutation)]` impl 展开时按
/// 方法表逐方法产出 `XxxRename!` 系宏（结构名 + 方法名首字母大写，与
/// `XxxQuery!` 同构词法）。返回类型在展开期经 `analyze_ty(&strip_result(..))
/// .tyref_expr()` 烘焙为 `&'static GqlTypeRef`——宏体不再跑 MutationProbe
/// 探测与方法表查找，方法存在性检查随宏存在性升为编译期。宏体同样在调用
/// 点展开，返回类型涉及的对象路径按调用点作用域解析（跨模块需导入宏名与
/// 相关类型）。
fn gen_mutation_client_macros(
    ty: &syn::Type,
    metas: &[MutationMethodMeta],
) -> proc_macro2::TokenStream {
    let struct_ident = match ty {
        syn::Type::Path(p) if p.qself.is_none() => {
            &p.path.segments.last().expect("non-empty path").ident
        }
        _ => panic!("#[graphql] mutation impl target must be a plain path type"),
    };
    let macros = metas.iter().map(|m| {
        let method_name = capitalize_first(&m.ident.to_string());
        let macro_name_str = format!("{}{}", struct_ident, method_name);
        let macro_name = syn::Ident::new(&macro_name_str, struct_ident.span());
        let macro_mod = format_ident!("__{}_potato_query_macro", macro_name_str.to_lowercase());
        let field = m.ident.to_string();
        let tyref = match &m.ret {
            Some(t) => analyze_ty(&strip_result(t)).tyref_expr(),
            None => {
                quote! { &(potato::graphql::GqlTypeRef::Nullable(&potato::graphql::GqlTypeRef::Named(potato::graphql::GQL_SCALAR_STRING))) }
            }
        };
        let doc = format!(
            "mutation 调用宏（与 `{struct_ident}::{field}` 共生，`#[potato::graphql(mutation)]` \
             impl 顺带生成）：参数值直接内联渲染为根字段调用文本，返回 \
             `GqlCall` 供 `GraphqlClient::mutate` 使用（端点路径为方法首参）。\
             注意：宏体内类型按调用点作用域解析。"
        );
        quote! {
            #[doc = #doc]
            #[allow(unused_macros)]
            mod #macro_mod {
                // 与 XxxQuery! 同款私有子模块舞步（跨模块双导入全通）
                macro_rules! #macro_name {
                    ($($n:ident : $v:expr),* $(,)?) => {
                        potato::graphql::client::compose_mutation_typed(
                            #tyref,
                            #field,
                            ::std::vec![
                                $((::std::stringify!($n), potato::graphql::client::__inline(&$v))),*
                            ],
                        )
                    };
                }

                pub(crate) use #macro_name as #macro_name;
            }

            #[allow(unused_imports)]
            pub(crate) use #macro_mod::#macro_name;
        }
    });
    quote! { #(#macros)* }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn base_path_expr() -> proc_macro2::TokenStream {
    quote! {
        let __bp: std::vec::Vec<potato::graphql::PathSeg> = {
            path.push(potato::graphql::PathSeg::Field(__entry.output_key().to_owned()));
            let __p = path.clone();
            path.pop();
            __p
        };
    }
}

fn gen_field_arm(f: &FieldMeta) -> proc_macro2::TokenStream {
    let name = &f.name;
    let ident = &f.ident;
    let nullable = f.fty.nullable();
    let bp = base_path_expr();
    quote! {
        #name => {
            #bp
            {
                match &self.#ident {
                    potato::graphql::Field::Value(__v) => {
                        let __c = ctx.child(__entry);
                        let __s = __entry.sub_sel();
                        let mut __le = std::vec::Vec::new();
                        let __r = (&potato::graphql::Wrap(__v)).gql_emit(__s, &__c, path, &mut __le).await;
                        potato::graphql::FieldSlot::finish(__k, __r, __le, __bp, #nullable)
                    }
                    potato::graphql::Field::Sync(__f) => {
                        let __c = ctx.child(__entry);
                        match __f(&__c) {
                            std::result::Result::Ok(__v) => {
                                let __s = __entry.sub_sel();
                                let mut __le = std::vec::Vec::new();
                                let __r = (&potato::graphql::Wrap(&__v)).gql_emit(__s, &__c, path, &mut __le).await;
                                potato::graphql::FieldSlot::finish(__k, __r, __le, __bp, #nullable)
                            }
                            std::result::Result::Err(__e) => potato::graphql::FieldSlot::finish(
                                __k,
                                std::result::Result::Err(__e),
                                std::vec::Vec::new(),
                                __bp,
                                #nullable,
                            ),
                        }
                    }
                    potato::graphql::Field::Async(__f) => {
                        let __c = ctx.child(__entry);
                        let __fut = __f(&__c);
                        let __sub2 = __entry.sub.clone().unwrap_or_else(|| {
                            std::sync::Arc::new(potato::graphql::GraphqlSelection::empty())
                        });
                        let __bp2 = __bp.clone();
                        potato::graphql::FieldSlot::pending(__k, std::boxed::Box::pin(async move {
                            let __sel: &potato::graphql::GraphqlSelection = &__sub2;
                            let mut __le = std::vec::Vec::new();
                            let mut __p2 = __bp2.clone();
                            let __r = match __fut.await {
                                std::result::Result::Ok(__v) => {
                                    (&potato::graphql::Wrap(&__v)).gql_emit(__sel, &__c, &mut __p2, &mut __le).await
                                }
                                std::result::Result::Err(__e) => std::result::Result::Err(__e),
                            };
                            potato::graphql::FieldSlot::finish_tuple(__r, __le, __p2, #nullable)
                        }))
                    }
                    potato::graphql::Field::Stream(_) => potato::graphql::FieldSlot::ready(
                        __k,
                        std::result::Result::Err(potato::graphql::GraphqlError::new(
                            "stream fields are only executable in subscription operations",
                        ).with_path(__bp.clone())),
                        std::vec::Vec::new(),
                    ),
                }
            }
        }
    }
}

fn gen_stream_arm(f: &FieldMeta) -> proc_macro2::TokenStream {
    let name = &f.name;
    let ident = &f.ident;
    quote! {
        #name => match &self.#ident {
            potato::graphql::Field::Stream(__f) => {
                let __c = __gctx.child(__entry);
                let __sub2 = __entry.sub.clone().unwrap_or_else(|| {
                    std::sync::Arc::new(potato::graphql::GraphqlSelection::empty())
                });
                let __key = __entry.output_key().to_owned();
                let __inner = __f(&__c);
                Some(potato::graphql::map_stream(__inner, move |__item| {
                    let __c = __c.clone();
                    let __sub3 = __sub2.clone();
                    let __key = __key.clone();
                    std::boxed::Box::pin(async move {
                        use potato::graphql::Emit as _;
                        match __item {
                            std::result::Result::Ok(__v) => {
                                let __sel: &potato::graphql::GraphqlSelection = &__sub3;
                                let mut __le = std::vec::Vec::new();
                                let mut __p = std::vec::Vec::new();
                                __p.push(potato::graphql::PathSeg::Field(__key));
                                let __r = (&potato::graphql::Wrap(&__v))
                                    .gql_emit(__sel, &__c, &mut __p, &mut __le)
                                    .await;
                                match __r {
                                    std::result::Result::Ok(__val) => {
                                        std::result::Result::Ok((__val, __le))
                                    }
                                    std::result::Result::Err(__e) => std::result::Result::Err(__e),
                                }
                            }
                            std::result::Result::Err(__e) => std::result::Result::Err(__e),
                        }
                    })
                }))
            }
            _ => None,
        }
    }
}

// ---------- enum 侧（union） ----------

fn graphql_enum(item: syn::ItemEnum) -> proc_macro2::TokenStream {
    if !item.generics.params.is_empty() {
        panic!("#[graphql] does not support generic enums");
    }
    let enum_name = &item.ident;
    let enum_name_str = enum_name.to_string();

    let mut variant_arms = Vec::new();
    let mut member_descs = Vec::new();
    for variant in &item.variants {
        let vname = &variant.ident;
        let vname_str = vname.to_string();
        let vfields = match &variant.fields {
            syn::Fields::Named(named) => {
                let mut out = Vec::new();
                for f in &named.named {
                    let ident = f.ident.clone().expect("named variant field ident");
                    let ty = f.ty.clone();
                    let fty = analyze_ty(&ty);
                    out.push(FieldMeta {
                        name: ident.to_string(),
                        ident,
                        ty,
                        fty,
                        subscription_only: false,
                    });
                }
                out
            }
            syn::Fields::Unit => Vec::new(),
            syn::Fields::Unnamed(_) => panic!(
                "#[graphql] union enum variant `{vname_str}` uses unnamed fields; use named fields or a unit variant"
            ),
        };
        // 成员类型描述
        let vfield_descs = vfields.iter().map(|f| {
            let name = &f.name;
            let tyref = f.fty.tyref_expr();
            quote! {
                potato::graphql::GqlFieldDesc {
                    name: #name,
                    ty: #tyref,
                    subscription_only: false,
                    description: "",
                }
            }
        });
        member_descs.push(quote! {
            (#vname_str, &potato::graphql::GqlTypeDesc {
                name: #vname_str,
                kind: potato::graphql::GqlKind::Object,
                description: "",
                fields: &[#(#vfield_descs,)*],
                members: &[],
            })
        });

        // 变体分派臂
        let vfids: Vec<_> = vfields.iter().map(|f| f.ident.clone()).collect();
        let vfield_arms = vfields.iter().map(|f| {
            let name = &f.name;
            let ident = &f.ident;
            let nullable = f.fty.nullable();
            let bp = base_path_expr();
            quote! {
                #name => {
                    #bp
                    let __c = ctx.child(__entry);
                    let __s = __entry.sub_sel();
                    let mut __le = std::vec::Vec::new();
                    // match 自 ergonomics 下 #ident 已是 &T，直接包一层即与
                    // struct 侧 Wrap<&T> 同形（多一层 & 退化到 Serialize 叶子
                    // 路径，对象型变体字段选择集必报错）
                    let __r = (&potato::graphql::Wrap(#ident)).gql_emit(__s, &__c, path, &mut __le).await;
                    potato::graphql::FieldSlot::finish(__k, __r, __le, __bp, #nullable)
                }
            }
        });
        variant_arms.push(quote! {
            Self::#vname { #(#vfids),* } => {
                for __entry in sel.iter() {
                    // union 语义：inline fragment 条件不匹配当前变体的字段
                    // 整体跳过（规范：非匹配 fragment 不产出也不报错）；
                    // __typename 在任意 fragment 下都合法
                    if let Some(__cond) = &__entry.cond {
                        if __cond != #vname_str && __entry.name != "__typename" {
                            continue;
                        }
                    }
                    let __k = __entry.output_key().to_owned();
                    let __slot = match __entry.name.as_str() {
                        #(#vfield_arms)*
                        "__typename" => potato::graphql::FieldSlot::ready(
                            __k,
                            std::result::Result::Ok(potato::serde_json::Value::from(#vname_str)),
                            std::vec::Vec::new(),
                        ),
                        "__schema" | "__type" => potato::graphql::FieldSlot::ready(
                            __k,
                            std::result::Result::Err(potato::graphql::GraphqlError::new(
                                "introspection is served on object root types, not union members",
                            )),
                            std::vec::Vec::new(),
                        ),
                        __other => potato::graphql::FieldSlot::ready(
                            __k,
                            std::result::Result::Err(potato::graphql::GraphqlError::new(format!(
                                "unknown field `{__other}` on union member `{}`",
                                #vname_str,
                            ))),
                            std::vec::Vec::new(),
                        ),
                    };
                    __slots.push(__slot);
                }
            }
        });
    }

    let enum_attrs = &item.attrs;
    let enum_vis = &item.vis;
    let variants = &item.variants;

    quote! {
        #(#enum_attrs)*
        #enum_vis enum #enum_name {
            #variants
        }

        #[automatically_derived]
        impl potato::graphql::GraphqlObject for #enum_name {
            const GQL_DESC: &'static potato::graphql::GqlTypeDesc = &potato::graphql::GqlTypeDesc {
                name: #enum_name_str,
                kind: potato::graphql::GqlKind::Union,
                description: "",
                fields: &[],
                members: &[#(#member_descs,)*],
            };

            fn resolve<'a>(
                &'a self,
                sel: &'a potato::graphql::GraphqlSelection,
                ctx: &'a potato::graphql::GraphqlContext,
                path: &'a mut std::vec::Vec<potato::graphql::PathSeg>,
                errors: &'a mut std::vec::Vec<potato::graphql::GraphqlError>,
            ) -> std::pin::Pin<std::boxed::Box<dyn std::future::Future<Output = std::result::Result<potato::serde_json::Value, potato::graphql::GraphqlError>> + Send + 'a>> {
                std::boxed::Box::pin(async move {
                    use potato::graphql::Emit as _;
                    let mut __slots = std::vec::Vec::new();
                    match self {
                        #(#variant_arms)*
                    }
                    match potato::graphql::assemble(__slots).await {
                        std::result::Result::Ok(__v) => std::result::Result::Ok(__v),
                        std::result::Result::Err(__out) => {
                            errors.extend(__out.errors);
                            std::result::Result::Err(
                                __out.trigger.expect("assemble outcome carries trigger"),
                            )
                        }
                    }
                })
            }
        }
    }
}

// ---------- Builder 宏 + 中间类型 ----------

fn gen_builder_macro(struct_name: &syn::Ident, metas: &[FieldMeta]) -> proc_macro2::TokenStream {
    let builder_name = format_ident!("{}Builder", struct_name);
    let macro_mod = format_ident!("__{}_potato_builder_macro", struct_name.to_string().to_lowercase());
    let builder_name_str = builder_name.to_string();

    // 中间类型定义（字段 = Field<T>）
    let builder_fields = metas.iter().map(|f| {
        let ident = &f.ident;
        let ty = &f.ty;
        quote! { pub #ident: potato::graphql::Field<#ty>, }
    });
    let build_fields = metas.iter().map(|f| {
        let ident = &f.ident;
        quote! { #ident: self.#ident, }
    });

    quote! {
        #[doc = concat!("`#[graphql]` 生成的中间类型：带参闭包形态经 `", #builder_name_str, "! { .. }.build(g)` 完成交接")]
        #[doc(hidden)]
        #[allow(missing_docs)]
        pub struct #builder_name {
            #(#builder_fields)*
        }

        impl #builder_name {
            /// 一次性交接：把本层 [`potato::graphql::GraphqlContext`] 绑定进
            /// [`potato::graphql::Graphql`]（cheap-clone 共享；缺此调用返回
            /// 类型不匹配编译失败）。
            pub fn build(
                self,
                g: &potato::graphql::GraphqlContext,
            ) -> potato::graphql::Graphql<#struct_name> {
                potato::graphql::Graphql::with_ctx(
                    #struct_name {
                        #(#build_fields)*
                    },
                    g.clone(),
                )
            }
        }

        /// 构造宏：与结构体字面量同形、仅多一个 `!`。按值的字面语法分派：
        /// 带参闭包 → 整体展开为 [`#builder_name`]（需续接 `.build(g)`）；
        /// 全零参闭包/普通表达式 → 直出 [`#struct_name`] 字面量。
        #[allow(unused_macros)]
        mod #macro_mod {
            // macro_rules 与同名 struct 分属 macro/type 两 ns，但裸名 `pub use`
            // 先解析到 type ns 的 struct 自导入撞 E0255；私有子模块中转让每步
            // use 均为路径解析（子模块内无同名 type），同名共存 + 跨模块双导入全通。
            #[allow(unused_macros)]
            macro_rules! #builder_name {
            // —— 带参闭包 + async（move / 非 move）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : |$c:ident| async move $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Async(
                    std::boxed::Box::new(move |$c: &potato::graphql::GraphqlContext| {
                        // boxed future 是 + 'static：形参先 cheap-clone 成
                        // owned 绑定再 move 进 async 块，future 不借调用期 ctx
                        let $c = $c.clone();
                        std::boxed::Box::pin(async move {
                            potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                        })
                    })
                ),] [p = true] $($($rest)*)?)
            };
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : |$c:ident| async $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Async(
                    std::boxed::Box::new(move |$c: &potato::graphql::GraphqlContext| {
                        // boxed future 是 + 'static：形参先 cheap-clone 成
                        // owned 绑定再 move 进 async 块，future 不借调用期 ctx
                        let $c = $c.clone();
                        std::boxed::Box::pin(async move {
                            potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                        })
                    })
                ),] [p = true] $($($rest)*)?)
            };
            // —— 裸 async 块（零参形态）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : async move $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Async(
                    std::boxed::Box::new(move |__pgc: &potato::graphql::GraphqlContext| {
                        let _ = __pgc;
                        std::boxed::Box::pin(async move {
                            potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                        })
                    })
                ),] [p = $p] $($($rest)*)?)
            };
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : async $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Async(
                    std::boxed::Box::new(move |__pgc: &potato::graphql::GraphqlContext| {
                        let _ = __pgc;
                        std::boxed::Box::pin(async move {
                            potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                        })
                    })
                ),] [p = $p] $($($rest)*)?)
            };
            // —— 带参同步闭包（macro 匹配器禁止闭包头后紧跟 expr 片段，
            //    体统一 block 形态；裸表达式闭包走 Field::sync 逃生门）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : | $c:ident | $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Sync(
                    std::boxed::Box::new(move |$c: &potato::graphql::GraphqlContext| {
                        let _ = &$c;
                        potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                    })
                ),] [p = true] $($($rest)*)?)
            };
            // —— 零参闭包（自动补 move + 忽略 ctx 适配；`||` 是单个 joint
            //    token，模式里必须写 `||` 而非 `| |`）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : || $b:block
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Sync(
                    std::boxed::Box::new(move |__pgc: &potato::graphql::GraphqlContext| {
                        let _ = __pgc;
                        potato::graphql::FieldOut::into_field_result(potato::graphql::OutWrap(
                                std::result::Result::Ok::<_, potato::graphql::GraphqlError>($b)
                            ))
                    })
                ),] [p = $p] $($($rest)*)?)
            };
            // —— 字段简写（`$f,` 同形于结构体字面量；此前无此臂，简写
            //    落入 tt 兜底臂无限自递归直至 recursion limit）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Value($f),] [p = $p]
                    $($($rest)*)?)
            };
            // —— 普通表达式兜底（Value，已物化）
            (@f [$($a:tt)*] [p = $p:tt] $f:ident : $e:expr
                $(, $($rest:tt)*)?) => {
                #builder_name!(@f [$($a)* $f: potato::graphql::Field::Value($e),] [p = $p]
                    $($($rest)*)?)
            };
            // —— 收束：出现带参闭包 → 中间类型（需 .build(g)）；否则直出结构体
            (@f [$($a:tt)*] [p = true]) => {
                #builder_name { $($a)* }
            };
            (@f [$($a:tt)*] [p = false]) => {
                #struct_name { $($a)* }
            };
            ($($body:tt)*) => {
                #builder_name!(@f [] [p = false] $($body)*)
            };
            }

            pub(crate) use #builder_name as #builder_name;
        }

        #[allow(unused_imports)]
        pub(crate) use #macro_mod::#builder_name;
    }
}

// ---------- fn 侧（签名翻译） ----------

fn graphql_fn(mut item: syn::ItemFn) -> proc_macro2::TokenStream {
    if item.sig.variadic.is_some() || !item.sig.generics.params.is_empty() {
        panic!("#[graphql] does not support generic / variadic handlers");
    }
    let is_async = item.sig.asyncness.is_some();
    let original_block = item.block.clone();
    let resultful = match &mut item.sig.output {
        syn::ReturnType::Default => {
            panic!("#[graphql] handler must return a value (T or Result<T>)");
        }
        syn::ReturnType::Type(_, ty) => translate_ret(ty),
    };
    // 函数体零改写地包进 async 块/值块，尾接 Into 转换（return/? 语义保持）
    item.block = if is_async {
        match resultful {
            RetShape::Plain => syn::parse_quote! {{
                let __potato_gql_val = (async move #original_block).await;
                std::convert::Into::into(__potato_gql_val)
            }},
            RetShape::Resultful => syn::parse_quote! {{
                let __potato_gql_val = (async move #original_block).await;
                __potato_gql_val.map(|__potato_gql_inner| std::convert::Into::into(__potato_gql_inner))
            }},
        }
    } else {
        match resultful {
            RetShape::Plain => syn::parse_quote! {{
                let __potato_gql_val = #original_block;
                std::convert::Into::into(__potato_gql_val)
            }},
            RetShape::Resultful => syn::parse_quote! {{
                let __potato_gql_val = #original_block;
                __potato_gql_val.map(|__potato_gql_inner| std::convert::Into::into(__potato_gql_inner))
            }},
        }
    };
    quote! { #item }
}

enum RetShape {
    Plain,
    Resultful,
}

/// 返回类型翻译：`T` → `Graphql<T>`；`Result<T>` / `Result<T, E>` /
/// `anyhow::Result<T>` → `Result<Graphql<T>, E|anyhow::Error>`。
fn translate_ret(ty: &mut syn::Type) -> RetShape {
    if let syn::Type::Path(p) = ty {
        if let Some(seg) = p.path.segments.last() {
            if seg.ident == "Result" {
                let args = match &seg.arguments {
                    syn::PathArguments::AngleBracketed(args) => args.clone(),
                    _ => panic!("#[graphql] handler Result must be parameterized"),
                };
                let mut iter = args.args.iter();
                let inner = match iter.next() {
                    Some(syn::GenericArgument::Type(t)) => t.clone(),
                    _ => panic!("#[graphql] handler Result requires a value type"),
                };
                let err = match iter.next() {
                    Some(syn::GenericArgument::Type(t)) => t.clone(),
                    None => syn::parse_quote!(anyhow::Error),
                    Some(_) => panic!("#[graphql] handler Result takes at most two parameters"),
                };
                *ty = syn::parse_quote!(std::result::Result<potato::graphql::Graphql<#inner>, #err>);
                return RetShape::Resultful;
            }
        }
    }
    let inner = ty.clone();
    *ty = syn::parse_quote!(potato::graphql::Graphql<#inner>);
    RetShape::Plain
}
