//! WHIP / WHEP 客户端（WebRTC-HTTP Ingestion / Egress Protocol 侧封装）。
//!
//! 与服务端 [`super::whip_whep::WhipWhepHandler`] 对称的 HTTP 信令客户端：
//! - **WHIP**（推流）：`POST {endpoint}` 携带 `application/sdp` offer →
//!   `201` + answer SDP + `Location` 资源 → `DELETE` 拆除（draft-ietf-wish-whip
//!   生命周期管理）；
//! - **WHEP**（拉流）：同款 POST/answer 交换 + `Link: <...>; rel="ice-server"`
//!   头的 ICE 服务器列表解析（draft-ietf-wish-whep §4.2）。
//!
//! SDP 生成/协商本体由调用方经 webrtc crate 完成（[`WebRTCClient`] 走 WS
//! 信令房间，与本模块的 HTTP 端点形态互不相通）；本模块只承担 HTTP 交换
//! 与资源生命周期，Authorization 等自定义头经 builder 透传。

use anyhow::anyhow;

use crate::client::{ClientTlsConfig, Session};
use crate::{Headers, HttpResponse};

/// WHIP 推流客户端
#[derive(Clone, Default)]
pub struct WhipClient {
    inner: SignalingClient,
}

/// WHEP 拉流客户端
#[derive(Clone, Default)]
pub struct WhepClient {
    inner: SignalingClient,
}

/// WHIP/WHEP 共用的 HTTP 交换底座
#[derive(Clone, Default)]
struct SignalingClient {
    tls: Option<ClientTlsConfig>,
    headers: Vec<(String, String)>,
    request_timeout: Option<std::time::Duration>,
}

/// WHIP 发布会话（201 响应的 Location 资源句柄）
#[derive(Clone)]
pub struct WhipSession {
    inner: SessionHandle,
}

/// WHEP 订阅会话
#[derive(Clone)]
pub struct WhepSession {
    inner: SessionHandle,
    ice_servers: Vec<IceServer>,
}

/// 会话资源句柄（answer + Location URL + 删除所需配置）
#[derive(Clone)]
struct SessionHandle {
    answer_sdp: String,
    resource_url: String,
    tls: Option<ClientTlsConfig>,
    headers: Vec<(String, String)>,
    request_timeout: Option<std::time::Duration>,
}

/// WHEP `Link: rel="ice-server"` 解析出的 ICE 服务器
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceServer {
    /// schema URL（stun:/turn:/turns: 等）
    pub url: String,
    pub username: Option<String>,
    pub credential: Option<String>,
}

impl WhipClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// 配置客户端 TLS（https 端点的自签名/内网 CA 场景）
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.inner.tls = Some(config);
        self
    }

    /// 配置请求级超时
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.inner.request_timeout = Some(timeout);
        self
    }

    /// 附加公共请求头（每次请求携带；典型为 Authorization Bearer）
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner.headers.push((name.into(), value.into()));
        self
    }

    /// 发布：POST SDP offer → answer SDP + Location 资源
    pub async fn publish(&self, endpoint_url: &str, sdp_offer: &str) -> anyhow::Result<WhipSession> {
        let (handle, _link_values) = self
            .inner
            .exchange(endpoint_url, sdp_offer, "WHIP publish")
            .await?;
        Ok(WhipSession { inner: handle })
    }
}

impl WhepClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// 配置客户端 TLS
    pub fn with_tls_config(mut self, config: ClientTlsConfig) -> Self {
        self.inner.tls = Some(config);
        self
    }

    /// 配置请求级超时
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.inner.request_timeout = Some(timeout);
        self
    }

    /// 附加公共请求头
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner.headers.push((name.into(), value.into()));
        self
    }

    /// 订阅：POST SDP offer → answer SDP + ICE 服务器列表 + Location 资源
    pub async fn subscribe(
        &self,
        endpoint_url: &str,
        sdp_offer: &str,
    ) -> anyhow::Result<WhepSession> {
        let (handle, link_values) = self
            .inner
            .exchange(endpoint_url, sdp_offer, "WHEP subscribe")
            .await?;
        Ok(WhepSession {
            inner: handle,
            ice_servers: parse_ice_link_headers(&link_values),
        })
    }
}

impl WhepSession {
    /// answer SDP
    pub fn answer_sdp(&self) -> &str {
        &self.inner.answer_sdp
    }

    /// Location 资源 URL
    pub fn resource_url(&self) -> &str {
        &self.inner.resource_url
    }

    /// 服务端经 `Link: rel="ice-server"` 头宣告的 ICE 服务器列表
    pub fn ice_servers(&self) -> &[IceServer] {
        &self.ice_servers
    }

    /// 拆除会话（DELETE 资源；非 2xx 报错）
    pub async fn terminate(self) -> anyhow::Result<()> {
        self.inner.terminate("WHEP terminate").await
    }
}

impl WhipSession {
    /// answer SDP
    pub fn answer_sdp(&self) -> &str {
        &self.inner.answer_sdp
    }

    /// Location 资源 URL
    pub fn resource_url(&self) -> &str {
        &self.inner.resource_url
    }

    /// 拆除会话（DELETE 资源；非 2xx 报错）
    pub async fn terminate(self) -> anyhow::Result<()> {
        self.inner.terminate("WHIP terminate").await
    }
}

impl SignalingClient {
    /// POST SDP offer → 2xx 校验 + answer/Location 提取；同时返回响应的
    /// 全部 Link 头值（WHEP 的 ICE 服务器列表来源）
    async fn exchange(
        &self,
        endpoint_url: &str,
        sdp_offer: &str,
        what: &str,
    ) -> anyhow::Result<(SessionHandle, Vec<String>)> {
        let mut sess = Session::new();
        if let Some(tls) = &self.tls {
            sess.set_tls_config(tls.clone());
        }
        if let Some(d) = self.request_timeout {
            sess.set_request_timeout(d);
        }
        let mut headers = vec![
            Headers::Content_Type("application/sdp".into()),
            Headers::Accept("application/sdp".into()),
        ];
        for (name, value) in &self.headers {
            headers.push(Headers::Custom((name.clone(), value.clone())));
        }
        let res = sess
            .post(endpoint_url, sdp_offer.as_bytes().to_vec(), headers)
            .await?;
        if res.http_code != 201 && !(200..300).contains(&res.http_code) {
            anyhow::bail!("{what}: server returned {}", res.http_code);
        }
        let resource_location = res
            .get_header("Location")
            .map(str::to_string)
            .or_else(|| res.get_header("Content-Location").map(str::to_string))
            .ok_or_else(|| anyhow!("{what}: 2xx response missing Location header"))?;
        // Location 允许相对路径（RFC 9297/WHIP 服务器常回 /path 形态），
        // 统一按端点解析为绝对 URL 供后续 DELETE
        let resource_url = resolve_resource_url(endpoint_url, &resource_location);
        let answer_sdp = match &res.body {
            crate::HttpResponseBody::Data(data) => String::from_utf8_lossy(data).to_string(),
            crate::HttpResponseBody::Static { data, .. } => {
                String::from_utf8_lossy(data).to_string()
            }
            crate::HttpResponseBody::Stream(_) => {
                anyhow::bail!("{what}: answer body arrived as stream (not supported)")
            }
        };
        if answer_sdp.is_empty() {
            anyhow::bail!("{what}: empty answer SDP");
        }
        Ok((
            SessionHandle {
                resource_url,
                tls: self.tls.clone(),
                headers: self.headers.clone(),
                request_timeout: self.request_timeout,
                answer_sdp,
            },
            header_values(&res, "Link"),
        ))
    }
}

/// 相对 Location 解析为绝对 URL：绝对形态原样返回；`/` 开头补端点的
/// scheme://authority；其余按端点目录拼接
fn resolve_resource_url(endpoint_url: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_string();
    }
    let (scheme_part, rest) = match endpoint_url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => return location.to_string(),
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some(stripped) = location.strip_prefix('/') {
        format!("{scheme_part}{authority}/{stripped}")
    } else {
        format!("{scheme_part}{authority}/{location}")
    }
}

impl SessionHandle {
    /// DELETE 资源
    async fn terminate(&self, what: &str) -> anyhow::Result<()> {
        let mut sess = Session::new();
        if let Some(tls) = &self.tls {
            sess.set_tls_config(tls.clone());
        }
        if let Some(d) = self.request_timeout {
            sess.set_request_timeout(d);
        }
        let mut headers = Vec::new();
        for (name, value) in &self.headers {
            headers.push(Headers::Custom((name.clone(), value.clone())));
        }
        let res = sess.delete(&self.resource_url, headers).await?;
        if !(200..300).contains(&res.http_code) {
            anyhow::bail!("{what}: DELETE returned {}", res.http_code);
        }
        Ok(())
    }
}

/// 取某名字段的全部值（headers 首值 + multi_headers 后续值；客户端重复
/// 响应头按此拆分存储）
fn header_values(res: &HttpResponse, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in res.headers.iter() {
        if k.as_ref().eq_ignore_ascii_case(name) {
            out.push(v.to_string());
        }
    }
    for (k, v) in &res.multi_headers {
        if k.as_ref().eq_ignore_ascii_case(name) {
            out.push(v.to_string());
        }
    }
    out
}

/// 解析 `Link` 头值集合（可多次出现、单头内逗号分多链接）为 ICE 服务器
/// 列表：`<url>; rel="ice-server"; username="u"; credential="p"` 语义
/// （draft-ietf-wish-whep §4.2），非 ice-server 的 rel 与畸形项跳过。
pub fn parse_ice_link_headers(values: &[String]) -> Vec<IceServer> {
    let mut servers = Vec::new();
    for value in values {
        for link in split_links(value) {
            let Some(url) = extract_link_target(&link) else {
                continue;
            };
            let mut username = None;
            let mut credential = None;
            let mut is_ice_server = false;
            for (k, v) in link_params(&link) {
                match k.as_str() {
                    "rel" => is_ice_server = v == "ice-server",
                    "username" => username = Some(v),
                    "credential" => credential = Some(v),
                    _ => {}
                }
            }
            if is_ice_server && is_ice_url(&url) {
                servers.push(IceServer {
                    url,
                    username,
                    credential,
                });
            }
        }
    }
    servers
}

/// 按逗号分链接项（`<...>` 内的逗号不分）
fn split_links(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut cur = String::new();
    for ch in value.chars() {
        match ch {
            '<' => {
                depth += 1;
                cur.push(ch);
            }
            '>' => {
                depth = depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// 提取 `<url>` 目标
fn extract_link_target(link: &str) -> Option<String> {
    let start = link.find('<')? + 1;
    let end = link[start..].find('>')? + start;
    let url = link[start..end].trim().to_string();
    if url.is_empty() {
        None
    } else {
        Some(url)
    }
}

/// 链接参数键值对（`k=v` / 裸 `k`，引号剥离，大小写不敏感的键）
fn link_params(link: &str) -> Vec<(String, String)> {
    let target_end = link.find('>').map(|p| p + 1).unwrap_or(0);
    link[target_end..]
        .split(';')
        .filter_map(|seg| {
            let seg = seg.trim();
            if seg.is_empty() {
                return None;
            }
            Some(match seg.split_once('=') {
                Some((k, v)) => (
                    k.trim().to_ascii_lowercase(),
                    strip_quotes(v.trim()).to_string(),
                ),
                None => (seg.to_ascii_lowercase(), String::new()),
            })
        })
        .collect()
}

fn strip_quotes(v: &str) -> &str {
    v.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(v)
}

/// ICE 服务器 URL 校验：仅接受 `stun:`/`turn:`/`turns:` 纲要
/// （RFC 9297/8489 语义；`/path`、`http:` 等非 ICE URI 跳过）
fn is_ice_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["stun:", "turn:", "turns:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Link 头 ICE 服务器解析：多链接单头、引号参数、非 ice-server 跳过
    #[test]
    fn ice_link_parsing() {
        let values = vec![
            r#"<stun:stun.example.net:3478>; rel="ice-server""#.to_string(),
            r#"<turn:turn.example.net:3478?transport=udp>; rel="ice-server"; username="user1"; credential="pass1"; credential-type="password""#.to_string(),
            r#"</other-resource>; rel="preload""#.to_string(),
            r#"<turns:turn.example.com:5349>; rel="ice-server"; username="u2"; credential="p2""#.to_string(),
        ];
        let servers = parse_ice_link_headers(&values);
        assert_eq!(servers.len(), 3);
        assert_eq!(servers[0].url, "stun:stun.example.net:3478");
        assert_eq!(servers[0].username, None);
        assert_eq!(servers[1].url, "turn:turn.example.net:3478?transport=udp");
        assert_eq!(servers[1].username.as_deref(), Some("user1"));
        assert_eq!(servers[1].credential.as_deref(), Some("pass1"));
        assert_eq!(servers[2].url, "turns:turn.example.com:5349");
        assert_eq!(servers[2].credential.as_deref(), Some("p2"));
    }

    /// 单头多链接（逗号分隔，<> 内逗号不分）与畸形项跳过
    #[test]
    fn ice_link_multi_and_malformed() {
        let values = vec![r#"<turn:a:3478?transport=udp,x=b>; rel="ice-server", </bad>; rel="ice-server", ; rel="ice-server""#.to_string()];
        let servers = parse_ice_link_headers(&values);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].url, "turn:a:3478?transport=udp,x=b");
    }
}
