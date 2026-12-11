//! gRPC-JSON Transcoding（`google.api.http` 注解 → REST+JSON 接口）。
//!
//! potato-build 解析方法级 `option (google.api.http) = { ... };` 注解，为
//! 每个 HTTP 绑定生成一条静态 [`TranscodingRule`]（含请求消息的字段类型
//! 描述符表）；运行时按 (HTTP 方法, URI 模板) 匹配路由，把路径变量 /
//! query 参数 / 请求体组装成请求消息的 canonical proto JSON，走既有
//! `MessageCodec::Json` 分发路径执行同一 gRPC handler，响应 JSON 直接作为
//! HTTP body（错误按 gRPC 状态码映射 HTTP 状态 + Google 风格 JSON 错误体）。
//!
//! 映射口径（Google API 设计惯例）：
//! - 消息 JSON = 生成代码的 canonical proto JSON（字段名 = proto 原名、
//!   64 位整数为字符串），与 gRPC `+json` 编解码完全同源；
//! - 路径变量/query 参数按字段类型转成 JSON 值（int64→字符串、bool→布
//!   尔、枚举→名字字符串等），支持点分段嵌套（`{book.name}`、
//!   `?user.age=3`）与 repeated 字段（同名 query 参数多次出现）；
//! - `body: "*"` 时整包 JSON 即请求消息，其余字段不得再走 query（出现即
//!   INVALID_ARGUMENT）；`body: "<field>"` 时 body 为该字段的 JSON 值，
//!   其余未绑定字段可走 query；未注解 body 的方法（GET/DELETE 惯例）全部
//!   字段来自路径 + query；
//! - 未知 query 参数一律 INVALID_ARGUMENT（严格口径，避免拼错参数名被静
//!   默丢弃）；
//! - server-streaming 方法转码为换行分隔 JSON 流（每条消息一行）；中途
//!   错误以一行错误 JSON 收尾；client-streaming/bidi 方法不支持转码
//!   （注解出现即 potato-build 构建期报错）。
//!
//! 钩子位置与 gRPC-Web/Connect 同层（h1/h2 拦截点，先于普通 HTTP 管线）；
//! 命中转码路由的请求不再进入普通路由表，模板与普通 HTTP 路由的精确同名
//! 冲突在注册表惰性初始化时 panic（动态模板的撞名以转码优先，见
//! design.md「gRPC-JSON Transcoding」节）。

use super::context::GrpcContext;
use super::registry::{GrpcDispatchRef, GrpcResponse, MessageCodec};
use super::server_common::{run_dispatch, snapshot_headers};
use super::status::Status;
use crate::{HttpRequest, HttpResponse, HttpResponseBody, HttpMethod};
use std::net::SocketAddr;

// ===== 静态规则与字段描述符（potato-build 生成，'static 数据） =====

/// 字段类型分类（转码期路径变量 / query 参数 → JSON 值的转换依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// string / 枚举外的文本字段
    String,
    /// bytes（JSON 形态为 base64 字符串，URL 值原样传入）
    Bytes,
    Bool,
    /// 32 位整数族（int32/sint32/sfixed32）
    I32,
    /// 64 位整数族（int64/sint64/sfixed64；JSON 形态为字符串）
    I64,
    /// 32 位无符号族（uint32/fixed32）
    U32,
    /// 64 位无符号族（uint64/fixed64；JSON 形态为字符串）
    U64,
    /// float/double
    F64,
    /// 枚举（JSON 形态为值名字符串）
    Enum,
    /// Timestamp/Duration/FieldMask/wrapper：JSON 形态为字符串，URL 值原样
    /// 传入由消息 JSON 编解码器校验
    JsonString,
    /// 嵌套消息（可继续下钻；叶子绑定非法）
    Message,
    /// map / Any / Struct / Value / ListValue：不可经路径/query 绑定
    Opaque,
}

/// 字段描述（转码期类型感知的最小 schema 树）。
#[derive(Debug)]
pub struct FieldDesc {
    /// proto 字段名（JSON 键名口径）
    pub name: &'static str,
    pub kind: FieldKind,
    /// repeated 字段（query 绑定时同名参数多次出现聚合为数组）
    pub repeated: bool,
    /// Message 类型字段的孩子表；非 Message 恒 `&[]`
    pub children: &'static [FieldDesc],
}

/// 请求消息描述（生成代码静态下发）。
#[derive(Debug)]
pub struct MessageDesc {
    pub fields: &'static [FieldDesc],
}

impl MessageDesc {
    /// 按点分段路径查找字段（如 `book.name`）。
    fn resolve(&self, path: &str) -> Option<&FieldDesc> {
        let mut fields = self.fields;
        for (i, seg) in path.split('.').enumerate() {
            let f = fields.iter().find(|f| f.name == seg)?;
            fields = if i + 1 < path.split('.').count() {
                if f.kind != FieldKind::Message {
                    return None;
                }
                f.children
            } else {
                return Some(f);
            };
        }
        None
    }
}

/// 一条 REST 绑定规则（`google.api.http` 主选择器或 additional_binding）。
#[derive(Debug)]
pub struct TranscodingRule {
    /// HTTP 动词（"GET"/"POST"/"PUT"/"PATCH"/"DELETE"）
    pub http_method: &'static str,
    /// URI 模板（`/v1/users/{user_id}` 形态）
    pub template: &'static str,
    /// 目标 gRPC 方法（dotted 注册键 `/pkg.Svc/Method`，与 trait `PATH_*`
    /// 常量同形）
    pub grpc_path: &'static str,
    /// 请求体映射：`""`（无）/ `"*"`（整消息）/ 字段路径
    pub body: &'static str,
    /// 请求消息描述符
    pub request: &'static MessageDesc,
}

// ===== URI 模板解析与匹配 =====

/// 模板段（解析产物，路由表持有）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TemplateSeg {
    Literal(String),
    /// `{name}` / `{name=*}` / `{name}:verb`：单段；verb=Some 时段须以
    /// `:verb` 结尾，捕获值取其前缀
    Var(String, Option<String>),
    /// `{name=**}` / `**` / `{name=**}:verb`：贪一或多段（`{name=**}` 捕获；
    /// 裸 `**` 不捕获）；verb 同 Var，只作用于最后一段
    MultiVar(Option<String>, Option<String>),
}

/// 解析 URI 模板；`:verb` 后缀（含变量段形态 `{var}:verb`）并入所在段，
/// 匹配要求路径段以该后缀结尾、捕获值取其前缀。verb 段只能是模板末段
///（Google 自定义方法动词惯例）。
pub(crate) fn parse_template(template: &str) -> std::result::Result<Vec<TemplateSeg>, Status> {
    let segs = parse_template_inner(template).map_err(Status::internal)?;
    // verb 段只能是末段
    if segs
        .iter()
        .rev()
        .skip(1)
        .any(|s| matches!(s, TemplateSeg::Var(_, Some(_)) | TemplateSeg::MultiVar(_, Some(_))))
    {
        return Err(Status::internal(format!(
            "transcoding template ':verb' suffix is only allowed on the last segment: {template}"
        )));
    }
    Ok(segs)
}

fn parse_template_inner(template: &str) -> std::result::Result<Vec<TemplateSeg>, String> {
    let body = template
        .strip_prefix('/')
        .ok_or_else(|| format!("transcoding template must start with '/': {template}"))?;
    let mut segs = Vec::new();
    for raw in body.split('/') {
        if raw.is_empty() {
            continue; // 容忍双斜杠；严格形态由注册校验兜底
        }
        if let Some(open) = raw.find('{') {
            let close = raw
                .rfind('}')
                .filter(|c| *c > open)
                .ok_or_else(|| format!("transcoding template braces unbalanced: {template}"))?;
            let prefix = &raw[..open];
            if !prefix.is_empty() {
                segs.push(TemplateSeg::Literal(prefix.to_string()));
            }
            let inner = &raw[open + 1..close];
            let suffix = &raw[close + 1..];
            let verb = if suffix.is_empty() {
                None
            } else if let Some(v) = suffix.strip_prefix(':') {
                if v.is_empty() {
                    return Err(format!(
                        "transcoding template empty ':verb' suffix: {template}"
                    ));
                }
                Some(v.to_string())
            } else {
                return Err(format!(
                    "transcoding template segment suffix `{suffix}` not supported \
                     (only ':verb' is allowed): {template}"
                ));
            };
            let (name, pattern) = match inner.split_once('=') {
                Some((n, p)) => (n.trim(), p.trim()),
                None => (inner.trim(), "*"),
            };
            if name.is_empty()
                || name.contains('{')
                || name.contains('}')
                || name.contains(':')
            {
                return Err(format!(
                    "transcoding template invalid variable name: {template}"
                ));
            }
            match pattern {
                "*" => segs.push(TemplateSeg::Var(name.to_string(), verb)),
                "**" => segs.push(TemplateSeg::MultiVar(Some(name.to_string()), verb)),
                other => {
                    return Err(format!(
                        "transcoding template variable pattern '{other}' not supported (only '*' / '**')"
                    ));
                }
            }
        } else if raw == "**" {
            segs.push(TemplateSeg::MultiVar(None, None));
        } else if raw.contains('{') || raw.contains('}') {
            return Err(format!(
                "transcoding template braces unbalanced: {template}"
            ));
        } else {
            segs.push(TemplateSeg::Literal(raw.to_string()));
        }
    }
    Ok(segs)
}

/// 模板匹配（带回溯处理 `**` 多段通配），命中返回变量集（按模板出现序，
/// 值为 percent-decode 后的原始字符串）。
fn match_template(segs: &[TemplateSeg], path: &str) -> Option<Vec<(String, String)>> {
    let path_segs: Vec<&str> = path
        .strip_prefix('/')?
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut vars = Vec::new();
    if match_segs(segs, &path_segs, &mut vars) {
        // 值做 percent-decode（路径段按 RFC 3986 解码）
        Some(
            vars.into_iter()
                .map(|(k, v)| (k, super::client::percent_decode(&v)))
                .collect(),
        )
    } else {
        None
    }
}

/// 廉价预判：路径是否命中模板（不取变量，供 h2 拦截门放行判定）。
pub(crate) fn path_may_match(segs: &[TemplateSeg], path: &str) -> bool {
    match_template(segs, path).is_some()
}

fn match_segs(segs: &[TemplateSeg], path: &[&str], vars: &mut Vec<(String, String)>) -> bool {
    match segs.first() {
        None => path.is_empty(),
        Some(TemplateSeg::Literal(lit)) => {
            !path.is_empty() && path[0] == lit.as_str() && match_segs(&segs[1..], &path[1..], vars)
        }
        Some(TemplateSeg::Var(name, verb)) => {
            !path.is_empty()
                && {
                    // verb 段：路径段须以 `:verb` 结尾，捕获值取其前缀
                    let value = match verb {
                        Some(v) => match path[0].strip_suffix(&format!(":{v}")) {
                            Some(stripped) => stripped.to_string(),
                            None => return false,
                        },
                        None => path[0].to_string(),
                    };
                    vars.push((name.clone(), value));
                    let ok = match_segs(&segs[1..], &path[1..], vars);
                    if !ok {
                        vars.pop();
                    }
                    ok
                }
        }
        Some(TemplateSeg::MultiVar(capture, verb)) => {
            // 贪婪：先尽量多吃，失败回吐（`**` 语义 = 一段或多段）；
            // verb 段要求最后一段以 `:verb` 结尾，捕获值剥掉后缀
            let verb_suffix = verb.as_ref().map(|v| format!(":{v}"));
            for take in (1..=path.len()).rev() {
                if let Some(name) = capture {
                    let joined = path[..take].join("/");
                    let value = if let Some(sfx) = &verb_suffix {
                        match joined.strip_suffix(sfx.as_str()) {
                            Some(stripped) => stripped.to_string(),
                            None => continue,
                        }
                    } else {
                        joined
                    };
                    vars.push((name.clone(), value));
                }
                if match_segs(&segs[1..], &path[take..], vars) {
                    return true;
                }
                if capture.is_some() {
                    vars.pop();
                }
            }
            false
        }
    }
}

// ===== 请求 JSON 组装 =====

/// URL 原始值 → canonical proto JSON 值。
fn typed_value(kind: FieldKind, raw: &str) -> std::result::Result<serde_json::Value, Status> {
    let invalid = |what: &str, raw: &str| {
        Status::invalid_argument(format!("invalid {what} value {raw:?}"))
    };
    Ok(match kind {
        FieldKind::String | FieldKind::Bytes | FieldKind::Enum | FieldKind::JsonString => {
            serde_json::Value::String(raw.to_string())
        }
        FieldKind::Bool => match raw {
            "true" | "True" | "1" => serde_json::Value::Bool(true),
            "false" | "False" | "0" => serde_json::Value::Bool(false),
            other => return Err(invalid("bool", other)),
        },
        FieldKind::I32 => serde_json::Value::from(
            raw.parse::<i32>().map_err(|_| invalid("int32", raw))?,
        ),
        FieldKind::I64 => serde_json::Value::String(
            // canonical：int64 为字符串形态
            raw.parse::<i64>().map_err(|_| invalid("int64", raw))?.to_string(),
        ),
        FieldKind::U32 => serde_json::Value::from(
            raw.parse::<u32>().map_err(|_| invalid("uint32", raw))?,
        ),
        FieldKind::U64 => serde_json::Value::String(
            raw.parse::<u64>().map_err(|_| invalid("uint64", raw))?.to_string(),
        ),
        FieldKind::F64 => serde_json::Value::from(
            raw.parse::<f64>().map_err(|_| invalid("float", raw))?,
        ),
        FieldKind::Message | FieldKind::Opaque => {
            return Err(Status::invalid_argument(format!(
                "field kind {kind:?} cannot be bound from path/query parameters"
            )));
        }
    })
}

/// 把值写入对象树的字段路径（点分段）；中间层缺失时自动建对象，类型不
/// 匹配（中间层已存在但非对象）回 INVALID_ARGUMENT。
fn set_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    desc: &MessageDesc,
    path: &str,
    value: serde_json::Value,
) -> std::result::Result<(), Status> {
    let segs: Vec<&str> = path.split('.').collect();
    let mut fields = desc.fields;
    let mut cursor = obj;
    for (i, seg) in segs.iter().enumerate() {
        let Some(field) = fields.iter().find(|f| f.name == *seg) else {
            return Err(Status::invalid_argument(format!(
                "unknown request field path {path:?}"
            )));
        };
        let last = i + 1 == segs.len();
        if last {
            cursor.insert((*seg).to_string(), value);
            return Ok(());
        }
        if field.kind != FieldKind::Message {
            return Err(Status::invalid_argument(format!(
                "field path {path:?} traverses a non-message field"
            )));
        }
        let entry = cursor
            .entry((*seg).to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let Some(nested) = entry.as_object_mut() else {
            return Err(Status::invalid_argument(format!(
                "field path {path:?} conflicts with an existing non-object value"
            )));
        };
        fields = field.children;
        cursor = nested;
    }
    Ok(())
}

/// query 参数键排序去歧义：嵌套路径先建父对象再插叶子（BTreeMap 按字典
/// 序处理天然满足「父先于子」？否——"zz.a" < "aa" 字典序会反）。
/// 逐参数独立处理 set_field（or_insert 建对象）即可，无序要求。
struct TranscodeRequest<'a> {
    rule: &'a TranscodingRule,
    vars: Vec<(String, String)>,
    query: Vec<(String, String)>,
}

impl<'a> TranscodeRequest<'a> {
    /// 组装请求消息 JSON（canonical 形态）；失败 = INVALID_ARGUMENT。
    fn build_json(&self, body_bytes: &[u8]) -> std::result::Result<Vec<u8>, Status> {
        let desc = self.rule.request;
        let mut obj = serde_json::Map::new();

        // 1) 请求体
        match self.rule.body {
            "" => {}
            "*" => {
                if !body_bytes.is_empty() {
                    let v: serde_json::Value = serde_json::from_slice(body_bytes)
                        .map_err(|e| Status::invalid_argument(format!("request body is not valid JSON: {e}")))?;
                    let Some(bobj) = v.as_object() else {
                        return Err(Status::invalid_argument(
                            "request body must be a JSON object when body is \"*\"",
                        ));
                    };
                    obj = bobj.clone();
                }
            }
            field_path => {
                if !body_bytes.is_empty() {
                    let v: serde_json::Value = serde_json::from_slice(body_bytes)
                        .map_err(|e| Status::invalid_argument(format!("request body is not valid JSON: {e}")))?;
                    let field = desc.resolve(field_path).ok_or_else(|| {
                        Status::internal(format!("body field {field_path:?} not found in request message"))
                    })?;
                    if field.kind == FieldKind::Opaque {
                        return Err(Status::invalid_argument(format!(
                            "body field {field_path:?} cannot carry a JSON body"
                        )));
                    }
                    set_field(&mut obj, desc, field_path, v)?;
                }
            }
        }

        // 2) 路径变量
        let var_names: Vec<&str> = self.vars.iter().map(|(k, _)| k.as_str()).collect();
        for (name, raw) in &self.vars {
            let field = desc.resolve(name).ok_or_else(|| {
                Status::internal(format!("path variable {name:?} not found in request message"))
            })?;
            if field.kind == FieldKind::Message || field.kind == FieldKind::Opaque {
                return Err(Status::internal(format!(
                    "path variable {name:?} binds a non-leaf field"
                )));
            }
            let value = if field.repeated {
                serde_json::Value::Array(vec![typed_value(field.kind, raw)?])
            } else {
                typed_value(field.kind, raw)?
            };
            set_field(&mut obj, desc, name, value)?;
        }

        // 3) query 参数（body="*" 时禁止；未绑定字段才允许）
        for (key, raw) in &self.query {
            if var_names.contains(&key.as_str()) {
                continue;
            }
            if self.rule.body == "*" {
                return Err(Status::invalid_argument(format!(
                    "query parameter {key:?} is not allowed when body is \"*\""
                )));
            }
            let Some(field) = desc.resolve(key) else {
                return Err(Status::invalid_argument(format!(
                    "unknown query parameter {key:?}"
                )));
            };
            if field.kind == FieldKind::Message || field.kind == FieldKind::Opaque {
                return Err(Status::invalid_argument(format!(
                    "query parameter {key:?} binds a non-leaf field"
                )));
            }
            let value = typed_value(field.kind, raw)?;
            if field.repeated {
                // 同名多次出现聚合为数组；单次出现也是数组（repeated 语义）
                let entry = obj
                    .entry((*key).to_string())
                    .or_insert_with(|| serde_json::Value::Array(Vec::new()));
                let Some(arr) = entry.as_array_mut() else {
                    return Err(Status::invalid_argument(format!(
                        "query parameter {key:?} conflicts with a non-array value"
                    )));
                };
                arr.push(value);
            } else {
                if obj.contains_key(key.as_str()) {
                    return Err(Status::invalid_argument(format!(
                        "query parameter {key:?} provided more than once for a singular field"
                    )));
                }
                set_field(&mut obj, desc, key, value)?;
            }
        }

        serde_json::to_vec(&serde_json::Value::Object(obj))
            .map_err(|e| Status::internal(format!("serialize transcode request failed: {e}")))
    }
}

/// 请求 query 参数收集：优先原始 query 串（h1 `url_query_raw` / h2
/// `uri.query()`，保留同名多值），缺失时回落已解析的 `url_query` 映射
/// （同名多值已合并，repeated 语义退化为单值）。
fn collect_query(req: &HttpRequest, raw_query: Option<&str>) -> Vec<(String, String)> {
    let raw = raw_query.or_else(|| req.url_query_raw.as_ref().map(|s| s.as_str()));
    if let Some(raw) = raw {
        if raw.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for pair in raw.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            // + 号按空格还原（application/x-www-form-urlencoded 惯例）
            let k = super::client::percent_decode(&k.replace('+', " "));
            let v = super::client::percent_decode(&v.replace('+', " "));
            out.push((k, v));
        }
        return out;
    }
    req.url_query
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.as_str().to_string()))
        .collect()
}

// ===== 注册表路由匹配 =====

/// 转码路由查找结果：`Ok(Some(..))` = 完整命中；`Ok(None)` = 路径未命中
/// （交还管线）；`Err(())` = 路径命中但 HTTP 方法不符（上层回 405）。
pub(crate) fn lookup_transcode(
    method: &str,
    path: &str,
) -> std::result::Result<Option<(TranscodeMatch, GrpcDispatchRef)>, ()> {
    let Some(routes) = super::registry::transcoding_routes() else {
        return Ok(None);
    };
    let mut method_conflict = false;
    for entry in routes {
        let Some(vars) = match_template(&entry.segs, path) else {
            continue;
        };
        if entry.rule.http_method == method {
            let dispatch = super::registry::lookup_dispatch_for_flag(entry.flag);
            return Ok(Some((
                TranscodeMatch { rule: entry.rule, vars },
                dispatch,
            )));
        }
        method_conflict = true;
    }
    if method_conflict {
        return Err(());
    }
    Ok(None)
}

/// 一次命中的转码路由：规则 + 已解出的路径变量。
pub struct TranscodeMatch {
    pub rule: &'static TranscodingRule,
    pub vars: Vec<(String, String)>,
}

// ===== 响应落成 =====

/// gRPC 状态码 → HTTP 状态码（与 Connect 同表；CANCELLED 特例 408）。
pub(crate) fn transcode_http_status(code: u32) -> u16 {
    match code {
        super::status::Status::OK => 200,
        super::status::Status::CANCELLED => 408,
        super::status::Status::UNAVAILABLE => 503,
        super::status::Status::NOT_FOUND => 404,
        super::status::Status::INVALID_ARGUMENT | super::status::Status::OUT_OF_RANGE => 400,
        super::status::Status::UNAUTHENTICATED => 401,
        super::status::Status::PERMISSION_DENIED => 403,
        super::status::Status::UNIMPLEMENTED => 501,
        super::status::Status::RESOURCE_EXHAUSTED => 429,
        super::status::Status::ALREADY_EXISTS | super::status::Status::ABORTED => 409,
        super::status::Status::FAILED_PRECONDITION => 412,
        super::status::Status::DEADLINE_EXCEEDED => 504,
        _ => 500,
    }
}

/// Google 风格 JSON 错误体（`code` = gRPC 数字码，`status` = 大写错误码名）。
fn error_json(status: &Status) -> Vec<u8> {
    // Google 风格大写码名（connect 名为小写且 CANCELLED 拼写少一个 L，此处归一）
    let name = match super::connect::connect_code_name(status.code) {
        "canceled" => "CANCELLED".to_string(),
        other => other.to_uppercase(),
    };
    serde_json::json!({
        "code": status.code,
        "message": status.message,
        "status": name,
    })
    .to_string()
    .into_bytes()
}

fn base_json_response(http_code: u16) -> HttpResponse {
    let mut res = HttpResponse::new();
    res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
    res.http_code = http_code;
    res.add_header("Content-Type".into(), "application/json".into());
    res
}

/// 转码响应落成 h1 HttpResponse：unary = 200 + JSON；server-streaming =
/// 200 chunked 换行分隔 JSON；错误 = 状态映射 + JSON 错误体。
fn transcode_response(response: GrpcResponse) -> HttpResponse {
    match response {
        GrpcResponse::Message(payload) => {
            let mut res = base_json_response(200);
            res.body = HttpResponseBody::Data(payload);
            res
        }
        GrpcResponse::Stream(mut messages) => {
            let mut res = base_json_response(200);
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            tokio::spawn(async move {
                loop {
                    match messages.recv().await {
                        Some(Ok(mut payload)) => {
                            payload.push(b'\n');
                            if tx.send(payload).await.is_err() {
                                return;
                            }
                        }
                        Some(Err(status)) => {
                            let mut line = error_json(&status);
                            line.push(b'\n');
                            let _ = tx.send(line).await;
                            return;
                        }
                        None => {
                            return;
                        }
                    }
                }
            });
            res.body = HttpResponseBody::Stream(rx);
            res
        }
        GrpcResponse::Error(status) => {
            let mut res = base_json_response(transcode_http_status(status.code));
            res.body = HttpResponseBody::Data(error_json(&status));
            res
        }
    }
}

// ===== h1 / h2 拦截入口 =====

/// h1 转码拦截：命中返回完整响应；未命中返回 None（交还 gRPC-Web /
/// Connect / 普通管线）。
pub(crate) async fn try_handle_h1(
    pipe_ctx: &crate::server::PipeContext,
    req: &mut HttpRequest,
) -> Option<HttpResponse> {
    let method = method_str(req.method)?;
    let match_result = match lookup_transcode(method, &req.url_path) {
        Ok(v) => v,
        Err(()) => {
            return Some(method_not_allowed_h1());
        }
    };
    let (match_info, dispatch) = match_result?;
    let ctx = GrpcContext::new(req.client_addr, snapshot_headers(req), super::context::Transport::Rest);
    let tr = TranscodeRequest {
        rule: match_info.rule,
        vars: match_info.vars,
        query: collect_query(req, None),
    };
    let payload = match tr.build_json(req.body.as_slice()) {
        Ok(payload) => payload,
        Err(status) => {
            let mut res = base_json_response(transcode_http_status(status.code));
            res.body = HttpResponseBody::Data(error_json(&status));
            pipe_ctx.apply_cors_headers(&mut res, req);
            return Some(res);
        }
    };
    let response = run_dispatch(dispatch, match_info.rule.grpc_path, ctx, MessageCodec::Json, payload).await;
    let mut res = transcode_response(response);
    pipe_ctx.apply_cors_headers(&mut res, req);
    Some(res)
}

fn method_not_allowed_h1() -> HttpResponse {
    let mut res = base_json_response(405);
    res.body = HttpResponseBody::Data(error_json(&Status::new(
        Status::CANCELLED,
        "method not allowed for this transcoding route",
    )));
    res
}

/// h2 转码拦截（请求体从 h2 流读取，约束与 unary 同构）。`Ok(true)` =
/// 已接管；`Ok(false)` = 路径未命中（交还普通管线）。
pub(crate) async fn try_handle_h2(
    req_head: &mut http::Request<h2::RecvStream>,
    respond: &mut h2::server::SendResponse<bytes::Bytes>,
    req: &HttpRequest,
    pipe_ctx: &crate::server::PipeContext,
    client_addr: SocketAddr,
) -> anyhow::Result<bool> {
    let Some(method) = method_str(req.method) else {
        return Ok(false);
    };
    // 原始 query 串在 body 借用前捕获（h2 侧 url_query_raw 未填充）
    let raw_query = req_head.uri().query().map(|s| s.to_string());
    let match_result = match lookup_transcode(method, &req.url_path) {
        Ok(v) => v,
        Err(()) => {
            let res = build_h2_head(405, &[]);
            send_h2_error_body(respond, res, error_json(&Status::new(
                Status::CANCELLED,
                "method not allowed for this transcoding route",
            ))).await?;
            return Ok(true);
        }
    };
    let Some((match_info, dispatch)) = match_result else {
        return Ok(false);
    };
    let cors_headers = pipe_ctx.grpc_web_cors_header_pairs(req);

    // 请求体全量读取（max_body / request_timeout 与 unary 同构）
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
    let body = req_head.body_mut();
    let read_body = async {
        let mut buf = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            if buf.len() + chunk.len() > max_body_bytes {
                return Err(anyhow::anyhow!("request body too large"));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok::<Vec<u8>, anyhow::Error>(buf)
    };
    let body_bytes = match tokio::time::timeout(request_timeout, read_body).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_too_large)) => {
            let status = Status::resource_exhausted("request body too large");
            let res = build_h2_head(transcode_http_status(status.code), &cors_headers);
            send_h2_error_body(respond, res, error_json(&status)).await?;
            return Ok(true);
        }
        Err(_elapsed) => {
            let status = Status::deadline_exceeded("request body read timeout");
            let res = build_h2_head(transcode_http_status(status.code), &cors_headers);
            send_h2_error_body(respond, res, error_json(&status)).await?;
            return Ok(true);
        }
    };

    let ctx = GrpcContext::new(Some(client_addr), snapshot_headers(req), super::context::Transport::Rest);
    let tr = TranscodeRequest {
        rule: match_info.rule,
        vars: match_info.vars,
        query: collect_query(req, raw_query.as_deref()),
    };
    let payload = match tr.build_json(&body_bytes) {
        Ok(payload) => payload,
        Err(status) => {
            let res = build_h2_head(transcode_http_status(status.code), &cors_headers);
            send_h2_error_body(respond, res, error_json(&status)).await?;
            return Ok(true);
        }
    };
    let response =
        run_dispatch(dispatch, match_info.rule.grpc_path, ctx, MessageCodec::Json, payload).await;

    match response {
        GrpcResponse::Message(payload) => {
            let mut head = build_h2_head(200, &cors_headers);
            head = head.header("content-length", payload.len().to_string());
            let Some(mut stream) = send_h2_head(respond, head)? else {
                return Ok(true);
            };
            let _ = super::server_h2::send_data_all(&mut stream, bytes::Bytes::from(payload)).await;
            let _ = stream.send_data(bytes::Bytes::new(), true);
        }
        GrpcResponse::Stream(mut messages) => {
            let head = build_h2_head(200, &cors_headers);
            let Some(mut stream) = send_h2_head(respond, head)? else {
                return Ok(true);
            };
            loop {
                match messages.recv().await {
                    Some(Ok(mut payload)) => {
                        payload.push(b'\n');
                        if super::server_h2::send_data_all(&mut stream, bytes::Bytes::from(payload))
                            .await
                            .is_err()
                        {
                            return Ok(true);
                        }
                    }
                    Some(Err(status)) => {
                        let mut line = error_json(&status);
                        line.push(b'\n');
                        let _ = super::server_h2::send_data_all(&mut stream, bytes::Bytes::from(line)).await;
                        break;
                    }
                    None => break,
                }
            }
            let _ = stream.send_data(bytes::Bytes::new(), true);
        }
        GrpcResponse::Error(status) => {
            let body = error_json(&status);
            let res = build_h2_head(transcode_http_status(status.code), &cors_headers)
                .header("content-length", body.len().to_string());
            send_h2_error_body(respond, res, body).await?;
        }
    }
    Ok(true)
}

// ===== 小工具 =====

/// 可转码方法名（拦截门预判用；不可转码方法返回 None）。
pub(crate) fn method_name(m: HttpMethod) -> Option<&'static str> {
    method_str(m)
}

fn method_str(m: HttpMethod) -> Option<&'static str> {
    Some(match m {
        HttpMethod::GET => "GET",
        HttpMethod::POST => "POST",
        HttpMethod::PUT => "PUT",
        HttpMethod::PATCH => "PATCH",
        HttpMethod::DELETE => "DELETE",
        _ => return None,
    })
}

fn build_h2_head(
    status: u16,
    cors_headers: &[(String, String)],
) -> http::response::Builder {
    let mut builder = http::Response::builder()
        .status(status)
        .header("content-type", "application/json");
    for (name, value) in cors_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
}

fn send_h2_head(
    respond: &mut h2::server::SendResponse<bytes::Bytes>,
    builder: http::response::Builder,
) -> anyhow::Result<Option<h2::SendStream<bytes::Bytes>>> {
    let response = builder
        .body(())
        .map_err(|e| anyhow::anyhow!("failed to build transcode response: {e}"))?;
    Ok(respond.send_response(response, false).ok())
}

/// 错误响应（带 body、单帧收尾）
async fn send_h2_error_body(
    respond: &mut h2::server::SendResponse<bytes::Bytes>,
    builder: http::response::Builder,
    body: Vec<u8>,
) -> anyhow::Result<()> {
    let builder = builder.header("content-length", body.len().to_string());
    let Some(mut stream) = send_h2_head(respond, builder)? else {
        return Ok(());
    };
    let _ = super::server_h2::send_data_all(&mut stream, bytes::Bytes::from(body)).await;
    let _ = stream.send_data(bytes::Bytes::new(), true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static NESTED: [FieldDesc; 1] = [FieldDesc {
        name: "name",
        kind: FieldKind::String,
        repeated: false,
        children: &[],
    }];
    static DESC: [FieldDesc; 6] = [
        FieldDesc { name: "user_id", kind: FieldKind::I64, repeated: false, children: &[] },
        FieldDesc { name: "verbose", kind: FieldKind::Bool, repeated: false, children: &[] },
        FieldDesc { name: "tag", kind: FieldKind::String, repeated: true, children: &[] },
        FieldDesc { name: "book", kind: FieldKind::Message, repeated: false, children: &NESTED },
        FieldDesc { name: "page", kind: FieldKind::U32, repeated: false, children: &[] },
        FieldDesc { name: "note", kind: FieldKind::Opaque, repeated: false, children: &[] },
    ];
    static DESC_MSG: MessageDesc = MessageDesc { fields: &DESC };

    fn rule(template: &'static str, body: &'static str) -> TranscodingRule {
        TranscodingRule {
            http_method: "GET",
            template,
            grpc_path: "/.t.S/Get",
            body,
            request: &DESC_MSG,
        }
    }

    #[test]
    fn template_parse_and_match() {
        let segs = parse_template("/v1/users/{user_id}/posts/{post_id}").unwrap();
        let vars = match_template(&segs, "/v1/users/42/posts/hello%20world").unwrap();
        assert_eq!(vars, vec![("user_id".into(), "42".into()), ("post_id".into(), "hello world".into())]);
        // 不匹配：段数不同
        assert!(match_template(&segs, "/v1/users/42/posts").is_none());
        // 字面量不同
        assert!(match_template(&segs, "/v2/users/42/posts/x").is_none());
    }

    #[test]
    fn template_multi_wildcard() {
        let segs = parse_template("/files/{path=**}").unwrap();
        let vars = match_template(&segs, "/files/a/b/c.txt").unwrap();
        assert_eq!(vars, vec![("path".into(), "a/b/c.txt".into())]);
        // ** 需至少一段
        assert!(match_template(&segs, "/files").is_none());

        let bare = parse_template("/a/**/b").unwrap();
        assert!(match_template(&bare, "/a/x/y/b").is_some());
        assert!(match_template(&bare, "/a/b").is_none());
    }

    #[test]
    fn template_verb_suffix() {
        let segs = parse_template("/v1/upload:publish").unwrap();
        assert!(match_template(&segs, "/v1/upload:publish").is_some());
        assert!(match_template(&segs, "/v1/upload").is_none());

        // `{var}:verb`：捕获值取 verb 前缀
        let segs = parse_template("/v1/users/{user_id}:rename").unwrap();
        let vars = match_template(&segs, "/v1/users/42:rename").unwrap();
        assert_eq!(vars, vec![("user_id".into(), "42".into())]);
        assert!(match_template(&segs, "/v1/users/42").is_none());
        assert!(match_template(&segs, "/v1/users/42:other").is_none());

        // `{var=**}:verb`：剥后缀后按多段捕获
        let segs = parse_template("/files/{path=**}:restore").unwrap();
        let vars = match_template(&segs, "/files/a/b.txt:restore").unwrap();
        assert_eq!(vars, vec![("path".into(), "a/b.txt".into())]);
        assert!(match_template(&segs, "/files/a/b.txt").is_none());

        // verb 段只能是末段；变量名不可含 ':'
        assert!(parse_template("/v1/{a}:x/rest").is_err());
        assert!(parse_template("/v1/{a:x}/rest").is_err());
    }

    #[test]
    fn build_json_all_sources() {
        let r = rule("/v1/users/{user_id}/books/{book.name}", "");
        let tr = TranscodeRequest {
            rule: &r,
            vars: vec![
                ("user_id".into(), "42".into()),
                ("book.name".into(), "moby dick".into()),
            ],
            query: vec![
                ("verbose".into(), "true".into()),
                ("tag".into(), "a".into()),
                ("tag".into(), "b".into()),
                ("page".into(), "3".into()),
            ],
        };
        let json = tr.build_json(b"").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(v["user_id"], serde_json::json!("42"));
        assert_eq!(v["book"]["name"], "moby dick");
        assert_eq!(v["verbose"], serde_json::json!(true));
        assert_eq!(v["tag"], serde_json::json!(["a", "b"]));
        assert_eq!(v["page"], serde_json::json!(3));
    }

    #[test]
    fn build_json_body_star_and_reject_query() {
        let r = rule("/v1/users", "*");
        let tr = TranscodeRequest {
            rule: &r,
            vars: vec![],
            query: vec![("verbose".into(), "true".into())],
        };
        assert!(tr.build_json(br#"{"user_id":"9"}"#).is_err());

        let tr2 = TranscodeRequest { rule: &r, vars: vec![], query: vec![] };
        let json = tr2.build_json(br#"{"user_id":"9"}"#).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(v["user_id"], serde_json::json!("9"));
    }

    #[test]
    fn build_json_unknown_query_rejected() {
        let r = rule("/v1/users/{user_id}", "");
        let tr = TranscodeRequest {
            rule: &r,
            vars: vec![("user_id".into(), "1".into())],
            query: vec![("nonsense".into(), "1".into())],
        };
        let err = tr.build_json(b"").unwrap_err();
        assert_eq!(err.code, Status::INVALID_ARGUMENT);
    }

    #[test]
    fn build_json_opaque_leaf_rejected() {
        let r = rule("/v1/users/{user_id}", "");
        let tr = TranscodeRequest {
            rule: &r,
            vars: vec![("user_id".into(), "1".into())],
            query: vec![("note".into(), "x".into())],
        };
        assert_eq!(tr.build_json(b"").unwrap_err().code, Status::INVALID_ARGUMENT);
    }

    #[test]
    fn bad_typed_values_rejected() {
        let r = rule("/v1/users/{user_id}", "");
        let tr = TranscodeRequest {
            rule: &r,
            vars: vec![("user_id".into(), "not-a-number".into())],
            query: vec![],
        };
        assert_eq!(tr.build_json(b"").unwrap_err().code, Status::INVALID_ARGUMENT);
    }

    #[test]
    fn http_status_mapping() {
        assert_eq!(transcode_http_status(Status::OK), 200);
        assert_eq!(transcode_http_status(Status::NOT_FOUND), 404);
        assert_eq!(transcode_http_status(Status::INVALID_ARGUMENT), 400);
        assert_eq!(transcode_http_status(Status::DEADLINE_EXCEEDED), 504);
        assert_eq!(transcode_http_status(Status::CANCELLED), 408);
        assert_eq!(transcode_http_status(999), 500);
    }
}
