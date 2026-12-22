//! WebDAV 客户端（RFC 4918 方法族 + 207 Multi-Status 解析）。
//!
//! 服务端对等面：potato 自带 WebDAV（`use_webdav_localfs` / `use_webdav_memfs`，
//! dav-server 承载）。客户端经 h1 [`Session`] 发送 DAV 动词
//! （PROPFIND / PROPPATCH / MKCOL / COPY / MOVE / LOCK / UNLOCK 及常规
//! GET / PUT / DELETE），Depth 头、Destination/Overwrite 头、Lock-Token
//! 头按规范拼装。CalDAV/CardDAV（`caldav`/`carddav` feature）追加
//! MKCALENDAR / MKADDRESSBOOK / REPORT。
//!
//! 207 Multi-Status 的 XML 解析为轻量内置扫描器（不引 XML 依赖）：单遍
//! 线性扫描按标签局部名（剥命名空间前缀）导航 response / propstat / prop
//! 结构，提取 href、status 与属性；仅处理机器生成的规则 XML（无注释/
//! CDATA/处理指令、属性值不含 '>'），实体解码覆盖五个预定义实体与数字
//! 字符引用。LOCK 响应的 locktoken 同用该扫描器提取。

use anyhow::anyhow;

/// 公共 TLS 面：webdav feature 不蕴含 tls，ClientTlsConfig 仅在 tls
/// 构建形态存在（真身为 `super::ClientTlsConfig` 公开定义，非 tls 形态
/// 是 super 内部 pub(crate) 占位、不得进入公共接口）
#[cfg(feature = "tls")]
use super::ClientTlsConfig;
use super::Session;
use crate::{HttpMethod, Headers, HttpResponse, HttpResponseBody};

/// PROPFIND 的 Depth 语义
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DavDepth {
    /// 仅资源本体
    Zero,
    /// 资源本体 + 一层子节点（集合内直接成员）
    One,
    /// 无限递归（多数服务端按规范拒绝）
    Infinity,
}

impl DavDepth {
    fn as_str(self) -> &'static str {
        match self {
            DavDepth::Zero => "0",
            DavDepth::One => "1",
            DavDepth::Infinity => "infinity",
        }
    }
}

/// 207 响应中的一个资源条目
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DavItem {
    /// `<href>` 文本（资源 URI）
    pub href: String,
    /// `<status>` 行的状态码（response 级直挂 status 的形态，如 404）
    pub status: Option<u16>,
    /// propstat 聚合的属性（名 = 标签局部名，值 = 内文本；空值死属性/
    /// 结构属性照常入表）
    pub props: Vec<(String, String)>,
    /// `resourcetype` 含 `collection` 子标签（即集合资源）
    pub is_collection: bool,
}

impl DavItem {
    /// 取属性值（局部名匹配，大小写不敏感）
    pub fn prop(&self, name: &str) -> Option<&str> {
        self.props
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 207 Multi-Status 解析结果
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MultiStatus {
    pub items: Vec<DavItem>,
}

/// LOCK 成功响应提取的锁信息
#[derive(Debug, Clone, PartialEq)]
pub struct DavLock {
    /// 锁令牌（`opaquelocktoken:...`，UNLOCK 的 Lock-Token 头用）
    pub token: String,
    /// 响应 lockdepth 局部名文本（服务端未给时为空串）
    pub depth: String,
    /// 响应 Timeout: Second-N 秒数（服务端未给时为 None）
    pub timeout_secs: Option<u64>,
}

/// WebDAV 客户端（h1 会话承载，操作间复用同一 Session）
pub struct DavClient {
    sess: Session,
    base_url: String,
    /// 附加公共头（Authorization 等）
    headers: Vec<(String, String)>,
}

impl DavClient {
    /// 以集合根 URL 构造（如 `http://127.0.0.1:8080/dav/`）
    pub fn new(base_url: impl Into<String>) -> anyhow::Result<Self> {
        let base_url = base_url.into();
        let uri: http::Uri = base_url
            .parse()
            .map_err(|e| anyhow!("invalid base url '{base_url}': {e}"))?;
        if uri.scheme_str().is_none() || uri.host().is_none() {
            anyhow::bail!("base url must be absolute (scheme://host/path)");
        }
        Ok(Self {
            sess: Session::new(),
            base_url,
            headers: Vec::new(),
        })
    }

    /// 配置客户端 TLS（https 目标的自签名/内网 CA 场景）
    #[cfg(feature = "tls")]
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.sess = self.sess.with_tls_config(config);
        self
    }

    /// 附加公共请求头（每次操作携带；典型为 Authorization）
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Basic 认证便利入口
    pub fn with_basic_auth(self, user: &str, password: &str) -> Self {
        use base64::Engine;
        let cred = format!("{user}:{password}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(cred.as_bytes());
        self.with_header("Authorization", format!("Basic {encoded}"))
    }

    /// 集合根 URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// OPTIONS：服务端 DAV 能力（`DAV` 头逗号分词，如 "1, 2"）
    pub async fn options(&mut self) -> anyhow::Result<Vec<String>> {
        let url = self.base_url.clone();
        let res = self.send(HttpMethod::OPTIONS, &url, Vec::new(), Vec::new()).await?;
        Ok(res
            .get_header("DAV")
            .map(|v| {
                v.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// MKCOL：创建集合。成功 201；集合已存在 405
    pub async fn mkcol(&mut self, path: &str) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let res = self.send(HttpMethod::MKCOL, &url, Vec::new(), Vec::new()).await?;
        Ok(res.http_code)
    }

    /// PUT：写入资源内容（201 新建 / 204 覆盖）
    pub async fn put(&mut self, path: &str, body: &[u8]) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let headers = vec![Headers::Content_Type("application/octet-stream".into())];
        let res = self.send(HttpMethod::PUT, &url, headers, body.to_vec()).await?;
        Ok(res.http_code)
    }

    /// GET：读取资源内容，返回 (状态码, body)。非 2xx 时 body 为空
    pub async fn get(&mut self, path: &str) -> anyhow::Result<(u16, Vec<u8>)> {
        let url = self.join(path)?;
        let res = self.send(HttpMethod::GET, &url, Vec::new(), Vec::new()).await?;
        let code = res.http_code;
        let body = match res.body {
            HttpResponseBody::Data(data) => data.to_vec(),
            HttpResponseBody::Static { data, .. } => data.to_vec(),
            HttpResponseBody::Stream(_) => Vec::new(),
        };
        Ok((code, body))
    }

    /// DELETE：删除资源/集合（成功 204）
    pub async fn delete(&mut self, path: &str) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let res = self.send(HttpMethod::DELETE, &url, Vec::new(), Vec::new()).await?;
        Ok(res.http_code)
    }

    /// COPY：复制（Destination = 同集合内 to；overwrite=false 时目标已存在
    /// 回 412）
    pub async fn copy(&mut self, from: &str, to: &str, overwrite: bool) -> anyhow::Result<u16> {
        self.two_target(HttpMethod::COPY, from, to, overwrite).await
    }

    /// MOVE：移动（语义同 COPY；新建目标成功回 201）
    pub async fn move_resource(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> anyhow::Result<u16> {
        self.two_target(HttpMethod::MOVE, from, to, overwrite).await
    }

    /// PROPFIND：检索属性。`body` 为请求 XML（None = allprop 语义的空体），
    /// 成功回 207 并解析 Multi-Status；非 207 报错（错误信息带状态码与原文）
    pub async fn propfind(
        &mut self,
        path: &str,
        depth: DavDepth,
        body: Option<&str>,
    ) -> anyhow::Result<MultiStatus> {
        let url = self.join(path)?;
        let headers = vec![
            Headers::Custom(("Depth".to_string(), depth.as_str().into())),
            Headers::Content_Type("application/xml".into()),
        ];
        let body_bytes = body.unwrap_or("").as_bytes().to_vec();
        let res = self
            .send(HttpMethod::PROPFIND, &url, headers, body_bytes)
            .await?;
        let xml = response_text(&res);
        if res.http_code != 207 {
            anyhow::bail!("PROPFIND returned {} (expected 207): {}", res.http_code, xml);
        }
        Ok(parse_multistatus(&xml))
    }

    /// PROPPATCH：写入/删除属性（body = propertyupdate XML），成功回
    /// 207（每属性带 200 status）
    pub async fn proppatch(&mut self, path: &str, body: &str) -> anyhow::Result<MultiStatus> {
        let url = self.join(path)?;
        let headers = vec![Headers::Content_Type("application/xml".into())];
        let res = self
            .send(HttpMethod::PROPPATCH, &url, headers, body.as_bytes().to_vec())
            .await?;
        let xml = response_text(&res);
        if res.http_code != 207 {
            anyhow::bail!(
                "PROPPATCH returned {} (expected 207): {}",
                res.http_code,
                xml
            );
        }
        Ok(parse_multistatus(&xml))
    }

    /// LOCK：加独占写锁（`owner` 为 owner 文本，XML 转义后入 lockinfo），
    /// 成功回 200 并解析 lockdiscovery 提取锁令牌
    pub async fn lock(
        &mut self,
        path: &str,
        depth: DavDepth,
        timeout_secs: u64,
        owner: &str,
    ) -> anyhow::Result<DavLock> {
        let url = self.join(path)?;
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
             <D:lockinfo xmlns:D=\"DAV:\">\n  \
             <D:locktype><D:write/></D:locktype>\n  \
             <D:lockscope><D:exclusive/></D:lockscope>\n  \
             <D:owner>{}</D:owner>\n</D:lockinfo>",
            xml_escape(owner),
        );
        let headers = vec![
            Headers::Custom(("Depth".to_string(), depth.as_str().into())),
            Headers::Content_Type("application/xml".into()),
            Headers::Custom(("Timeout".to_string(), format!("Second-{timeout_secs}"))),
        ];
        let res = self
            .send(HttpMethod::LOCK, &url, headers, body.into_bytes())
            .await?;
        let xml = response_text(&res);
        if res.http_code != 200 {
            anyhow::bail!("LOCK returned {} (expected 200): {}", res.http_code, xml);
        }
        let token = scan_text_within(&xml, "locktoken", "href").ok_or_else(|| {
            anyhow!("LOCK response missing locktoken/href, body: {xml}")
        })?;
        let depth = scan_text_within(&xml, "activelock", "lockdepth").unwrap_or_default();
        let timeout = res.get_header("Timeout").and_then(|v| {
            v.split(',')
                .find_map(|seg| {
                    seg.trim()
                        .strip_prefix("Second-")
                        .and_then(|n| n.parse::<u64>().ok())
                })
        });
        Ok(DavLock {
            token,
            depth,
            timeout_secs: timeout,
        })
    }

    /// UNLOCK：按令牌解锁，成功回 204
    pub async fn unlock(&mut self, path: &str, token: &str) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let headers = vec![Headers::Custom((
            "Lock-Token".to_string(),
            format!("<{token}>"),
        ))];
        let res = self.send(HttpMethod::UNLOCK, &url, headers, Vec::new()).await?;
        Ok(res.http_code)
    }

    // ---------- CalDAV / CardDAV（caldav / carddav feature，RFC 4791 / 6352） ----------

    /// MKCALENDAR：创建日历集合（CalDAV，RFC 4791）。成功 201；集合已存在
    /// 405。`path` 通常位于服务端日历根（`/calendars/`）之下
    pub async fn mkcalendar(&mut self, path: &str) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let res = self
            .send(HttpMethod::MKCALENDAR, &url, Vec::new(), Vec::new())
            .await?;
        Ok(res.http_code)
    }

    /// MKADDRESSBOOK：创建通讯录集合（CardDAV，RFC 6352）。成功 201；
    /// 集合已存在 405。`path` 通常位于服务端通讯录根（`/addressbooks/`）之下
    pub async fn mkaddressbook(&mut self, path: &str) -> anyhow::Result<u16> {
        let url = self.join(path)?;
        let res = self
            .send(HttpMethod::MKADDRESSBOOK, &url, Vec::new(), Vec::new())
            .await?;
        Ok(res.http_code)
    }

    /// REPORT：Dav 报告请求（calendar-query / calendar-multiget /
    /// addressbook-query / addressbook-multiget 等），`body` 为请求 XML。
    /// 成功回 207 并解析 Multi-Status（calendar-data / address-data
    /// 属性值即 iCalendar / vCard 原文）；非 207 报错（错误信息带状态码
    /// 与原文）
    pub async fn report(
        &mut self,
        path: &str,
        depth: DavDepth,
        body: &str,
    ) -> anyhow::Result<MultiStatus> {
        let url = self.join(path)?;
        let headers = vec![
            Headers::Custom(("Depth".to_string(), depth.as_str().into())),
            Headers::Content_Type("application/xml".into()),
        ];
        let res = self
            .send(HttpMethod::REPORT, &url, headers, body.as_bytes().to_vec())
            .await?;
        let xml = response_text(&res);
        if res.http_code != 207 {
            anyhow::bail!("REPORT returned {} (expected 207): {}", res.http_code, xml);
        }
        Ok(parse_multistatus(&xml))
    }

    // ---------- 内部 ----------

    /// 双目标操作（COPY/MOVE）：Destination + Overwrite 头拼装
    async fn two_target(
        &mut self,
        method: HttpMethod,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> anyhow::Result<u16> {
        let url = self.join(from)?;
        let dest = self.join(to)?;
        let headers = vec![
            Headers::Custom(("Destination".to_string(), dest)),
            Headers::Custom((
                "Overwrite".to_string(),
                if overwrite { "T".into() } else { "F".into() },
            )),
        ];
        let res = self.send(method, &url, headers, Vec::new()).await?;
        Ok(res.http_code)
    }

    /// 相对路径拼绝对 URL（绝对形态原样透传）
    fn join(&self, path: &str) -> anyhow::Result<String> {
        if path.contains("://") {
            return Ok(path.to_string());
        }
        let mut url = self.base_url.trim_end_matches('/').to_string();
        url.push('/');
        url.push_str(path.trim_start_matches('/'));
        Ok(url)
    }

    /// 发送请求（公共头挂载 + 请求体）
    async fn send(
        &mut self,
        method: HttpMethod,
        url: &str,
        headers: Vec<Headers>,
        body: Vec<u8>,
    ) -> anyhow::Result<HttpResponse> {
        let mut req = self.sess.new_request(method, url).await?;
        req.body = body.into();
        for (name, value) in &self.headers {
            req.apply_header(Headers::Custom((name.clone(), value.clone())));
        }
        for header in headers {
            req.apply_header(header);
        }
        self.sess.do_request(req).await
    }
}

/// 响应体取文本（仅 Data 形态；Stream 形态视为空）
fn response_text(res: &HttpResponse) -> String {
    match &res.body {
        HttpResponseBody::Data(data) => String::from_utf8_lossy(data).to_string(),
        HttpResponseBody::Static { data, .. } => String::from_utf8_lossy(data).to_string(),
        HttpResponseBody::Stream(_) => String::new(),
    }
}

/// XML 文本转义（owner 等注入文本）
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 文本收集目标
#[derive(Clone, Copy)]
enum Pending {
    Href,
    Status,
    Prop,
}

/// 剥命名空间前缀：`DAV:` / `d:` / 任意 `prefix:`
fn local_name(raw: &str) -> &str {
    match raw.rsplit_once(':') {
        Some((_, local)) if !local.is_empty() => local,
        _ => raw,
    }
}

/// 207 Multi-Status 解析（轻量单遍扫描器，见模块文档的适用边界）
pub fn parse_multistatus(xml: &str) -> MultiStatus {
    let mut items = Vec::new();
    let mut current: Option<DavItem> = None;
    let mut in_response = false;
    let mut in_propstat = false;
    let mut in_prop = false;
    let mut pending: Option<Pending> = None;
    let mut pending_prop = String::new();

    let mut rest = xml;
    while !rest.is_empty() {
        let Some(lt_rel) = rest.find('<') else { break };
        // 标签前的文本：归属当前未闭合的收集目标（href/status/prop）
        if let Some(target) = pending.take() {
            let text = xml_decode(rest[..lt_rel].trim());
            match target {
                Pending::Href => {
                    if let Some(item) = current.as_mut() {
                        item.href = text;
                    }
                }
                Pending::Status => {
                    if let Some(item) = current.as_mut() {
                        item.status = parse_status_code(&text);
                    }
                }
                Pending::Prop => {
                    if let Some(item) = current.as_mut() {
                        item.props.push((std::mem::take(&mut pending_prop), text));
                    }
                }
            }
        }
        rest = &rest[lt_rel..];
        // 标签本体
        let Some(gt_rel) = rest.find('>') else { break };
        let gt = gt_rel + 1;
        let inner = &rest[1..gt - 1];
        let is_close = inner.starts_with('/');
        let self_close = !is_close && inner.ends_with('/');
        let raw = inner.trim_start_matches('/').trim_end_matches('/').trim();
        let tag = raw.split_whitespace().next().unwrap_or(raw);
        let local = local_name(tag);
        if is_close {
            match local {
                "prop" => in_prop = false,
                "propstat" => {
                    in_propstat = false;
                    in_prop = false;
                }
                "response" => {
                    in_response = false;
                    in_propstat = false;
                    in_prop = false;
                    if let Some(item) = current.take() {
                        items.push(item);
                    }
                }
                _ => {}
            }
        } else {
            match local {
                "response" if !self_close => {
                    in_response = true;
                    in_propstat = false;
                    in_prop = false;
                    current = Some(DavItem::default());
                }
                "href" if !self_close && in_response => pending = Some(Pending::Href),
                // 仅 response 级直挂 status 记条目状态；propstat 内 status
                // 属于属性集合（不覆盖条目状态）
                "status" if !self_close && in_response && !in_propstat => {
                    pending = Some(Pending::Status)
                }
                "propstat" if !self_close => {
                    in_propstat = true;
                    in_prop = false;
                }
                "prop" if !self_close => in_prop = true,
                "collection" => {
                    if let Some(item) = current.as_mut() {
                        item.is_collection = true;
                    }
                }
                // prop 内普通属性：开标签收文本，自闭合记空值
                _ if in_prop && self_close => {
                    if let Some(item) = current.as_mut() {
                        item.props.push((local.to_string(), String::new()));
                    }
                }
                _ if in_prop => {
                    pending = Some(Pending::Prop);
                    pending_prop = local.to_string();
                }
                _ => {}
            }
        }
        rest = &rest[gt..];
    }
    MultiStatus { items }
}

/// `HTTP/1.1 200 OK` → 200（找 3 位数字 token）
fn parse_status_code(line: &str) -> Option<u16> {
    line.split_whitespace()
        .find(|tok| tok.len() == 3 && tok.chars().all(|c| c.is_ascii_digit()))
        .and_then(|tok| tok.parse().ok())
}

/// 预定义实体 + 数字字符引用解码（未知实体原样保留）
fn xml_decode(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        match tail.find(';') {
            None => {
                out.push('&');
                rest = &tail[1..];
                continue;
            }
            Some(semi) => {
                let entity = &tail[1..semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => {
                        let code = if let Some(hex) = entity
                            .strip_prefix("#x")
                            .or_else(|| entity.strip_prefix("#X"))
                        {
                            u32::from_str_radix(hex, 16).ok()
                        } else {
                            entity
                                .strip_prefix('#')
                                .and_then(|d| d.parse::<u32>().ok())
                        };
                        code.and_then(char::from_u32)
                    }
                };
                match decoded {
                    Some(c) => out.push(c),
                    None => out.push_str(&tail[..=semi]),
                }
                rest = &tail[semi + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// 在 `parent` 元素块内找首个 `child` 元素的文本（LOCK locktoken/href 用；
/// 按局部名导航，命名空间前缀不影响；同名嵌套按深度配对）
fn scan_text_within(xml: &str, parent: &str, child: &str) -> Option<String> {
    let open = find_open_tag(xml, parent)?;
    let after = &xml[open.end..];
    // parent 块边界：首个局部名匹配 parent 的关闭标签（深度配对同名嵌套）；
    // offset 记录 rest 相对 after 的绝对偏移，保证 block 切片坐标一致
    // （单行紧凑 XML 中跳过的兄弟标签会使相对偏移与 after 坐标错位）
    let mut rest = after;
    let mut offset = 0usize;
    let mut depth = 1usize;
    let mut block_end = None;
    while !rest.is_empty() {
        let lt = rest.find('<')?;
        let gt = rest[lt..].find('>')? + lt;
        let inner = &rest[lt + 1..gt];
        let is_close = inner.starts_with('/');
        let self_close = !is_close && inner.ends_with('/');
        let raw = inner.trim_start_matches('/').trim_end_matches('/').trim();
        let name = raw.split_whitespace().next().unwrap_or(raw);
        if local_name(name).eq_ignore_ascii_case(parent) && !self_close {
            if is_close {
                depth -= 1;
                if depth == 0 {
                    block_end = Some(offset + lt);
                    break;
                }
            } else {
                depth += 1;
            }
        }
        let consumed = gt + 1;
        rest = &rest[consumed..];
        offset += consumed;
    }
    let block = &after[..block_end?];
    let child_open = find_open_tag(block, child)?;
    let child_rest = &block[child_open.end..];
    let child_close_rel = child_rest.find('<')?;
    Some(xml_decode(child_rest[..child_close_rel].trim()))
}

/// 开标签整体结束位置（不含 '<'，含 '>'）
struct TagSpan {
    end: usize,
}

/// 找 `<(prefix:)name` 首个开标签（跳过关闭/自闭合/注释/处理指令形态）
fn find_open_tag(xml: &str, name: &str) -> Option<TagSpan> {
    let mut from = 0usize;
    while from < xml.len() {
        let lt_rel = xml[from..].find('<')?;
        let lt = from + lt_rel;
        let after = &xml[lt + 1..];
        if after.starts_with('/') || after.starts_with('!') || after.starts_with('?') {
            from = lt + 1;
            continue;
        }
        let gt_rel = xml[lt..].find('>')?;
        let inner = &xml[lt + 1..lt + gt_rel];
        if inner.ends_with('/') {
            // 自闭合：无子文本，跳过
            from = lt + gt_rel + 1;
            continue;
        }
        let raw = inner.trim().trim_end_matches('/').trim();
        let tag_name = raw.split_whitespace().next().unwrap_or(raw);
        if local_name(tag_name).eq_ignore_ascii_case(name) {
            return Some(TagSpan {
                end: lt + gt_rel + 1,
            });
        }
        from = lt + gt_rel + 1;
    }
    None
}

#[cfg(all(test, feature = "webdav"))]
mod tests {
    use super::*;

    /// 标准 dav-server 形态的 multistatus：集合 + 文件 + 404 属性 propstat
    #[test]
    fn parse_multistatus_typical() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/></D:resourcetype>
        <D:getetag>&quot;abc-1&quot;</D:getetag>
        <D:displayname>dav</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/hello.txt</D:href>
    <D:propstat>
      <D:prop>
        <D:getlastmodified>Mon, 01 Dec 2026 00:00:00 GMT</D:getlastmodified>
        <D:getcontentlength>5</D:getcontentlength>
        <D:resourcetype/>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><D:quota-used-bytes/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;

        let ms = parse_multistatus(xml);
        assert_eq!(ms.items.len(), 2);

        let collection = &ms.items[0];
        assert_eq!(collection.href, "/dav/");
        assert!(collection.is_collection);
        assert_eq!(collection.prop("displayname"), Some("dav"));
        assert_eq!(collection.prop("getetag"), Some("\"abc-1\""));
        assert_eq!(collection.prop("resourcetype"), Some(""));

        let file = &ms.items[1];
        assert_eq!(file.href, "/dav/hello.txt");
        assert!(!file.is_collection);
        assert_eq!(file.prop("getcontentlength"), Some("5"));
        // 自闭合空属性也入表（404 propstat 的死属性）
        assert_eq!(file.prop("quota-used-bytes"), Some(""));
    }

    /// 响应级 status（404 条目形态）与状态行解析
    #[test]
    fn parse_status_direct() {
        assert_eq!(parse_status_code("HTTP/1.1 207 Multi-Status"), Some(207));
        assert_eq!(parse_status_code("HTTP/1.1 404 Not Found"), Some(404));
        assert_eq!(parse_status_code("garbage"), None);

        let xml = "<D:multistatus xmlns:D=\"DAV:\"><D:response>\
                   <D:href>/x</D:href><D:status>HTTP/1.1 404 Not Found</D:status>\
                   </D:response></D:multistatus>";
        let ms = parse_multistatus(xml);
        assert_eq!(ms.items.len(), 1);
        assert_eq!(ms.items[0].status, Some(404));
        assert_eq!(ms.items[0].href, "/x");
    }

    /// LOCK 响应的 locktoken 提取（lockroot href 先于 locktoken href 出现
    /// 也不误取）
    #[test]
    fn lock_token_extraction() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:prop xmlns:D="DAV:"><D:lockdiscovery>
<D:activelock>
<D:locktype><D:write/></D:locktype>
<D:lockscope><D:exclusive/></D:lockscope>
<D:depth>0</D:depth>
<D:owner>potato-test</D:owner>
<D:lockroot><D:href>/dav/f.txt</D:href></D:lockroot>
<D:locktoken><D:href>opaquelocktoken:1234-5678</D:href></D:locktoken>
<D:timeout>Second-60</D:timeout>
</D:activelock>
</D:lockdiscovery></D:prop>"#;

        let token = scan_text_within(xml, "locktoken", "href").expect("token");
        assert_eq!(token, "opaquelocktoken:1234-5678");
        let depth = scan_text_within(xml, "activelock", "depth").expect("depth");
        assert_eq!(depth, "0");
    }

    /// dav-server（xmltree）实际输出的紧凑单行形态：兄弟标签密集跳过后
    /// block 切片坐标必须仍正确（回归：相对偏移误当绝对偏移切空 block）
    #[test]
    fn lock_token_extraction_compact_single_line() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth><D:owner>potato-dav-test</D:owner><D:lockroot><D:href>/dav/lock.txt</D:href></D:lockroot><D:locktoken><D:href>opaquetoken:39841d5c-9c87-4fec-ba20-f0f8a1ea5d42/0/E</D:href></D:locktoken><D:timeout>Second-60</D:timeout></D:activelock></D:lockdiscovery></D:prop>"#;

        let token = scan_text_within(xml, "locktoken", "href").expect("token");
        assert_eq!(
            token,
            "opaquetoken:39841d5c-9c87-4fec-ba20-f0f8a1ea5d42/0/E"
        );
        let timeout = scan_text_within(xml, "activelock", "timeout").expect("timeout");
        assert_eq!(timeout, "Second-60");
    }

    /// 实体解码覆盖预定义实体与数字引用
    #[test]
    fn xml_entity_decode() {
        assert_eq!(xml_decode("a&amp;b&lt;c&gt;"), "a&b<c>");
        assert_eq!(xml_decode("&#65;&#x42;"), "AB");
        assert_eq!(xml_decode("plain"), "plain");
        assert_eq!(xml_decode("&weird;"), "&weird;");
        assert_eq!(xml_decode("trail&"), "trail&");
    }
}
