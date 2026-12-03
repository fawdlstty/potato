//! WebFinger（RFC 7033）身份发现模块（feature = "webfinger"）。
//!
//! `GET /.well-known/webfinger?resource=<uri>` 查询实体的 JRD（JSON
//! Resource Descriptor）描述：subject 精确回显、aliases 别名、properties
//! 属性、links 关系链接（`rel` 查询参数过滤）。资源语义（acct: 邮箱形态、
//! https URL 等）由应用经 [`WebfingerServer::on_resource`] 注册的 resolver
//! 决定。响应固定 `application/jrd+json` 并带 `Access-Control-Allow-Origin: *`
//! （规范 §4.4/§5 要求跨域可达）。resource 参数缺失或空值回 400、解析不
//! 到资源回 404、非 GET 回 405；路径不匹配返回 None 回落普通管线（挂载
//! 范式与 mcp/a2a 同款，经 `ctx.use_webfinger(server)` 接入）。
//!
//! 典型场景：ActivityPub/Mastodon 账户发现、OIDC issuer 探测的前置钥匙。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::utils::string::StringExt;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// RFC 7033 固定发现路径。
const WELL_KNOWN_PATH: &str = "/.well-known/webfinger";

// ---------- JRD 描述类型 ----------

/// JRD link 对象（RFC 7033 §4.4.4）：rel 必填，type/href/titles/properties
/// 可选。字段可直接赋值，`href` 等快捷构造函数链式补齐。
#[derive(Clone, Debug, Default)]
pub struct LinkDescriptor {
    /// 关系类型（URI 或注册 rel 短名，如
    /// `http://webfinger.net/rel/profile-page`）。
    pub rel: String,
    /// 目标资源媒体类型提示（如 `text/html`）。
    pub r#type: Option<String>,
    /// 目标资源 URI。
    pub href: Option<String>,
    /// 目标标题（键为语言码或 `default`）。
    pub titles: Map<String, Value>,
    /// 链接级属性（键为 URI）。
    pub properties: Map<String, Value>,
}

impl LinkDescriptor {
    pub fn new(rel: impl Into<String>) -> Self {
        Self {
            rel: rel.into(),
            ..Default::default()
        }
    }

    /// 设置目标资源 URI（链式）。
    pub fn href(mut self, href: impl Into<String>) -> Self {
        self.href = Some(href.into());
        self
    }

    /// 设置目标资源媒体类型提示（链式）。
    pub fn type_(mut self, type_: impl Into<String>) -> Self {
        self.r#type = Some(type_.into());
        self
    }

    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("rel".into(), json!(self.rel));
        if let Some(type_) = &self.r#type {
            obj.insert("type".into(), json!(type_));
        }
        if let Some(href) = &self.href {
            obj.insert("href".into(), json!(href));
        }
        if !self.titles.is_empty() {
            obj.insert("titles".into(), Value::Object(self.titles.clone()));
        }
        if !self.properties.is_empty() {
            obj.insert("properties".into(), Value::Object(self.properties.clone()));
        }
        Value::Object(obj)
    }
}

/// JRD 资源描述（RFC 7033 §4.4）：subject 必填，aliases/properties/links
/// 为空时按规范省略字段。链式构造。
#[derive(Clone, Debug, Default)]
pub struct ResourceDescriptor {
    /// 查询 resource URI 的精确回显（服务端在空值时自动回填查询原文）。
    pub subject: String,
    /// 同一实体的其他 URI。
    pub aliases: Vec<String>,
    /// 顶层属性（键为 URI）。
    pub properties: Map<String, Value>,
    /// 关系链接（`rel` 参数过滤在本模块完成）。
    pub links: Vec<LinkDescriptor>,
}

impl ResourceDescriptor {
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            ..Default::default()
        }
    }

    /// 追加别名 URI（链式）。
    pub fn alias(mut self, uri: impl Into<String>) -> Self {
        self.aliases.push(uri.into());
        self
    }

    /// 设置顶层属性（链式）。
    pub fn property(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.properties.insert(key.into(), value.into());
        self
    }

    /// 追加关系链接（链式）。
    pub fn link(mut self, link: LinkDescriptor) -> Self {
        self.links.push(link);
        self
    }

    /// 序列化为 JRD JSON 对象；`rels` 非 None 时仅保留命中的 rel 链接。
    fn to_jrd(&self, rels: Option<&[String]>) -> Value {
        let mut obj = Map::new();
        obj.insert("subject".into(), json!(self.subject));
        if !self.aliases.is_empty() {
            obj.insert("aliases".into(), json!(self.aliases));
        }
        if !self.properties.is_empty() {
            obj.insert("properties".into(), Value::Object(self.properties.clone()));
        }
        let links: Vec<Value> = self
            .links
            .iter()
            .filter(|link| {
                rels.is_none_or(|rels| rels.contains(&link.rel))
            })
            .map(LinkDescriptor::to_json)
            .collect();
        if !links.is_empty() {
            obj.insert("links".into(), Value::Array(links));
        }
        Value::Object(obj)
    }
}

// ---------- 服务端 ----------

/// 资源解析器：入参为查询串 `resource` 参数（%XX 解码后原文）；None =
/// 资源不存在（404）。
pub type ResourceResolver = Arc<
    dyn Fn(&str) -> Pin<Box<dyn Future<Output = Option<ResourceDescriptor>> + Send>> + Send + Sync,
>;

/// 同步函数便捷构造 [`ResourceResolver`]：闭包返回值包进即时完成的 future。
pub fn resolver_sync<F>(f: F) -> ResourceResolver
where
    F: Fn(&str) -> Option<ResourceDescriptor> + Send + Sync + 'static,
{
    Arc::new(move |resource| Box::pin(std::future::ready(f(resource))))
}

/// WebFinger 服务端：注册资源解析器，经 [`WebfingerServer::handle_request`]
/// 挂入 potato 管线（如 `ctx.use_webfinger(server)`）。
///
/// 请求路径不等于发现路径时返回 None，回落普通路由；匹配则完整处理并
/// 返回 Some(response)。
pub struct WebfingerServer {
    mount_path: String,
    resolver: Option<ResourceResolver>,
}

impl Default for WebfingerServer {
    fn default() -> Self {
        Self::new()
    }
}

impl WebfingerServer {
    /// 创建挂载在 RFC 7033 固定路径 `/.well-known/webfinger` 的服务端。
    pub fn new() -> Self {
        Self {
            mount_path: WELL_KNOWN_PATH.to_owned(),
            resolver: None,
        }
    }

    /// 改挂载路径（仅反向代理路径改写场景需要，规范路径为固定值）。
    pub fn mount_path(&mut self, path: impl Into<String>) -> &mut Self {
        let mut path = path.into();
        if !path.starts_with('/') {
            path.insert(0, '/');
        }
        self.mount_path = path;
        self
    }

    /// 注册资源解析器（后注册覆盖先注册）。
    pub fn on_resource(&mut self, resolver: ResourceResolver) -> &mut Self {
        self.resolver = Some(resolver);
        self
    }

    /// 管线入口：路径不匹配发现路径返回 None（回落普通路由），匹配则
    /// 完整处理并返回 Some(response)。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        if req.url_path.as_str() != self.mount_path {
            return None;
        }
        if req.method != HttpMethod::GET {
            return Some(HttpResponse::text("method not allowed").with_status(405));
        }
        Some(self.handle_get(req).await)
    }

    async fn handle_get(&self, req: &HttpRequest) -> HttpResponse {
        // resource 必填（重复出现取首个）；%XX/+ 解码后交 resolver
        let pairs = parse_urlencoded_pairs(req.raw_query().unwrap_or(""));
        let resource = match pairs.iter().find(|(k, _)| k == "resource") {
            Some((_, v)) if !v.is_empty() => v.clone(),
            _ => return text_400("missing resource parameter"),
        };
        // rel 参数可重复出现，仅保留命中的 links
        let rels: Vec<String> = pairs
            .iter()
            .filter(|(k, _)| k == "rel")
            .map(|(_, v)| v.clone())
            .collect();

        let descriptor = match &self.resolver {
            Some(resolver) => resolver(&resource).await,
            None => None,
        };
        let Some(mut descriptor) = descriptor else {
            return HttpResponse::text("resource not found").with_status(404);
        };
        // subject 空值时回填查询原文（RFC：subject 精确回显查询 resource）
        if descriptor.subject.is_empty() {
            descriptor.subject = resource;
        }
        let rels = (!rels.is_empty()).then_some(rels);
        let mut res = HttpResponse::json(descriptor.to_jrd(rels.as_deref()).to_string());
        res.add_header("Content-Type".into(), "application/jrd+json".into());
        res.add_header("Access-Control-Allow-Origin".into(), "*".into());
        res
    }
}

fn text_400(message: &str) -> HttpResponse {
    HttpResponse::text(message.to_owned()).with_status(400)
}

/// urlencoded 解析（查询串与 form 体同构）：按 `&`/`=` 切分后 %XX/+ 解码。
fn parse_urlencoded_pairs(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (k.url_decode(), v.url_decode())
        })
        .collect()
}
