//! OAuth 2.0 / OIDC 接入侧（Relying Party，feature = "oidc"）。
//!
//! [`OidcClient`] 面向自建 [`super::provider::OidcProvider`]（也兼容任意
//! 标准 OIDC Provider）走完整授权码流：
//! - [`OidcClient::discover`]：拉 `{issuer}/.well-known/openid-configuration`
//!   （Provider 发行侧带根别名，issuer 根直连可达）+ `jwks_uri`，缓存
//!   discovery 元数据与验证密钥集（[`jwk_to_verify_key`](super::jwks::jwk_to_verify_key)
//!   逐 key 转换）；
//! - [`OidcClient::authorize_url`]：生成 state / nonce（防 CSRF / 重放绑定）
//!   与 PKCE code_verifier（RFC 7636 S256），拼授权端点 URL；
//! - [`OidcClient::exchange`]：code 换 token（客户端鉴权 `Authorization:
//!   Basic`，对齐 Provider 侧口径）；
//! - [`OidcClient::refresh`]：refresh_token 续期（轮换语义，旧 token 即废）；
//! - [`TokenSet::id_token_claims`]：id_token 验签（JWKS 按 kid 选 key）+
//!   iss / aud / nonce 校验。验证上下文（JWKS 快照 + 权威 iss + nonce）在
//!   exchange / refresh 时收进 [`TokenSet`] 内部（`Arc` 包私有 ctx），故
//!   该方法不借用 client，TokenSet 可独立携带与验证。

use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::Value;

use crate::client::Session;
use crate::jwt::{decode as jwt_decode, JwtValidation, JwtVerifyKey};
use crate::utils::string::StringExt;
use crate::{Headers, HttpResponse};

use super::jwks::jwk_to_verify_key;
use super::provider::pkce_s256_challenge;

/// OIDC 接入侧客户端：构造时给 issuer 根（如 `https://sso.example.com`）
/// 与 client 注册信息，[`OidcClient::discover`] 后进入授权码流。
///
/// ```rust,no_run
/// use potato::oidc::OidcClient;
///
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// let mut oidc = OidcClient::new("https://sso.example.com", "web-app", Some("client-secret"))?;
/// oidc.discover().await?; // 拉 openid-configuration + jwks.json 缓存
///
/// let (url, state, verifier) =
///     oidc.authorize_url("openid profile email", "https://app.example.com/callback");
/// // state/verifier 存会话，302 到 url；用户登录后回调带回 code + state（先比对 state）
/// let code = "code-from-callback";
///
/// let tokens = oidc.exchange(code, &verifier).await?;
/// let claims = tokens.id_token_claims()?; // 已验签（JWKS 按 kid 选 key）+ iss/aud/exp/nonce 校验
/// let fresh = oidc.refresh(&tokens.refresh_token).await?; // 过期续期
/// # let _ = (url, state, claims, fresh);
/// # Ok(())
/// # }
/// ```
pub struct OidcClient {
    /// 配置的 issuer 根（discovery URL 以此拼装；去尾 '/'）
    issuer: String,
    /// OAuth 客户端 id
    client_id: String,
    /// 客户端密钥（`None` = public client，token 请求不带 Basic 头）
    client_secret: Option<String>,
    /// 内部 HTTP 会话（https 走 Session 默认 TLS 根，本地 http:// 照通）
    session: Session,
    /// discovery 文档 issuer（权威 iss，id_token 验签以此逐字比对而非
    /// 本地配置值；discover 后为 `Some`）
    authoritative_issuer: Option<String>,
    /// discovery：授权端点绝对 URL
    authorization_endpoint: Option<String>,
    /// discovery：token 端点绝对 URL
    token_endpoint: Option<String>,
    /// JWKS 缓存：`(kid, 验证密钥)` 集合（kid 缺失记 `None`；轮换场景
    /// 多 key 并存）
    keys: Vec<(Option<String>, JwtVerifyKey)>,
    /// `authorize_url` 生成的待消费授权上下文（redirect_uri + nonce），
    /// exchange 时一次性取走；后一次 `authorize_url` 覆盖前一次
    pending: Option<PendingAuthorization>,
}

/// 待消费授权上下文：exchange 必须原样回带签发时的 redirect_uri（RFC
/// 6749 §4.1.3 精确比对）并校验 id_token nonce。
struct PendingAuthorization {
    redirect_uri: String,
    nonce: String,
}

impl OidcClient {
    /// 创建接入侧客户端：`issuer` 为 Provider 对外根地址（必须 http(s)://
    /// 开头，去尾 '/'），`client_secret` 为 `None` 时按 public client
    /// 处理（token 端点纯 form 鉴权，不带 Basic 头）。
    pub fn new(issuer: &str, client_id: &str, client_secret: Option<&str>) -> anyhow::Result<Self> {
        let issuer = issuer.trim_end_matches('/');
        if !issuer.starts_with("http://") && !issuer.starts_with("https://") {
            anyhow::bail!("issuer must be an http(s) URL, got '{issuer}'");
        }
        if client_id.is_empty() {
            anyhow::bail!("client_id must not be empty");
        }
        Ok(Self {
            issuer: issuer.to_string(),
            client_id: client_id.to_string(),
            client_secret: client_secret.map(str::to_string),
            session: Session::new(),
            authoritative_issuer: None,
            authorization_endpoint: None,
            token_endpoint: None,
            keys: Vec::new(),
            pending: None,
        })
    }

    /// 拉取 discovery 元数据与 JWKS：GET `{issuer}/.well-known/
    /// openid-configuration` 解析必填项（`issuer` / `authorization_endpoint`
    /// / `token_endpoint` / `jwks_uri`，缺任一报错），再 GET `jwks_uri`
    /// 逐 key 转验证密钥缓存。文档 `issuer` 收为权威 iss，后续 id_token
    /// 验签以此为准（不信任本地配置值）。
    pub async fn discover(&mut self) -> anyhow::Result<()> {
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let mut res = self.session.get(&url, vec![]).await?;
        let meta = response_json(&mut res).await?;
        let authoritative_issuer = required_string(&meta, "issuer")?.to_string();
        let authorization_endpoint = required_string(&meta, "authorization_endpoint")?.to_string();
        let token_endpoint = required_string(&meta, "token_endpoint")?.to_string();
        let jwks_uri = required_string(&meta, "jwks_uri")?.to_string();

        let mut res = self.session.get(&jwks_uri, vec![]).await?;
        let jwks = response_json(&mut res).await?;
        let keys = jwks
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("jwks document missing 'keys' array"))?
            .iter()
            .map(|jwk| {
                // 未知 kty / 缺分量在 jwk_to_verify_key 内一律报错，不做静默降级
                let kid = jwk.get("kid").and_then(Value::as_str).map(str::to_string);
                Ok((kid, jwk_to_verify_key(jwk)?))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        self.authoritative_issuer = Some(authoritative_issuer);
        self.authorization_endpoint = Some(authorization_endpoint);
        self.token_endpoint = Some(token_endpoint);
        self.keys = keys;
        Ok(())
    }

    /// 生成授权端点 URL：返回 `(url, state, verifier)`。state / nonce 为
    /// rand 32 字节 b64url，verifier 为 rand 64 字节 b64url（RFC 7636 的
    /// 43~128 字符区间内），challenge 复用 [`pkce_s256_challenge`]；
    /// redirect_uri + nonce 存入 pending（后一次调用覆盖前一次），exchange
    /// 时消费。调用前必须 [`OidcClient::discover`]。
    pub fn authorize_url(&mut self, scope: &str, redirect_uri: &str) -> (String, String, String) {
        let authorization_endpoint = self.authorization_endpoint.clone().expect(
            "authorize_url called before discover(): call discover() first",
        );
        let state = b64url_random(32);
        let nonce = b64url_random(32);
        let verifier = b64url_random(64);
        let code_challenge = pkce_s256_challenge(&verifier);
        // state/nonce/challenge 本身是 b64url 字符（url_encode 安全集），
        // 与 redirect_uri/scope 一并过编码保持拼装口径统一
        let url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            authorization_endpoint,
            self.client_id.url_encode(),
            redirect_uri.url_encode(),
            scope.url_encode(),
            state.url_encode(),
            nonce.url_encode(),
            code_challenge.url_encode(),
        );
        self.pending = Some(PendingAuthorization {
            redirect_uri: redirect_uri.to_string(),
            nonce,
        });
        (url, state, verifier)
    }

    /// 授权码换 token：POST token 端点（application/x-www-form-urlencoded）
    /// `grant_type=authorization_code&code=..&redirect_uri=<pending 的>
    /// &code_verifier=..&client_id=..`；有 secret 时走 `Authorization: Basic`
    /// （对齐 Provider 侧口径），无 secret 纯 form。非 2xx 解 RFC 6749
    /// 错误 JSON 报 anyhow 错。pending 一次性消费（授权事务单次语义：
    /// 即使 token 请求失败也不可重试同一事务，code 已在 Provider 侧
    /// 一次性消费）；成功时 nonce 收进 [`TokenSet`] 验证上下文。
    pub async fn exchange(&mut self, code: &str, code_verifier: &str) -> anyhow::Result<TokenSet> {
        let pending = self
            .pending
            .take()
            .ok_or_else(|| anyhow::anyhow!("no pending authorization: call authorize_url first"))?;
        let token_endpoint = self.require_token_endpoint()?;
        let form = form_urlencoded(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &pending.redirect_uri),
            ("code_verifier", code_verifier),
            ("client_id", &self.client_id),
        ]);
        let body = self.post_token(&token_endpoint, form).await?;
        self.finish_token_set(body, Some(pending.nonce))
    }

    /// refresh_token 续期：POST token 端点 `grant_type=refresh_token&
    /// refresh_token=..&client_id=..`（同款客户端鉴权）。Provider 侧轮换
    /// 语义（旧 token 取出即删），旧 refresh_token 用后即废。刷新响应的
    /// id_token 按 OIDC 规范不回 nonce → [`TokenSet`] 上下文 nonce 置
    /// `None`（不校验）。
    pub async fn refresh(&mut self, refresh_token: &str) -> anyhow::Result<TokenSet> {
        let token_endpoint = self.require_token_endpoint()?;
        let form = form_urlencoded(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &self.client_id),
        ]);
        let body = self.post_token(&token_endpoint, form).await?;
        self.finish_token_set(body, None)
    }

    /// 已发现元素检查：未 discover 即调 exchange/refresh 属调用方错误。
    fn require_token_endpoint(&self) -> anyhow::Result<String> {
        self.token_endpoint
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not discovered: call discover() first"))
    }

    /// 组装 TokenSet：响应必带 `access_token`（缺则报错），其余字段缺省
    /// 兜底（`refresh_token` 缺失置空串 = 不可续期；`expires_in` 缺失记 0
    /// = 未知有效期）；验证上下文（JWKS 快照 + 权威 iss + client_id +
    /// nonce）以 `Arc` 收进 TokenSet，使 [`TokenSet::id_token_claims`]
    /// 不借用 client。
    fn finish_token_set(&self, body: Value, nonce: Option<String>) -> anyhow::Result<TokenSet> {
        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("token response missing 'access_token'"))?
            .to_string();
        let issuer = self
            .authoritative_issuer
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not discovered: call discover() first"))?;
        Ok(TokenSet {
            access_token,
            token_type: body
                .get("token_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            expires_in: body.get("expires_in").and_then(Value::as_u64).unwrap_or(0),
            refresh_token: body
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            id_token: body.get("id_token").and_then(Value::as_str).map(str::to_string),
            scope: body
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            ctx: Arc::new(TokenContext {
                keys: self.keys.clone(),
                issuer,
                client_id: self.client_id.clone(),
                nonce,
            }),
        })
    }

    /// POST token 端点并解响应：form 体 + 可选 Basic 头；非 2xx 解
    /// RFC 6749 §5.2 错误 JSON（error + error_description）报 anyhow 错。
    async fn post_token(&mut self, token_endpoint: &str, form: String) -> anyhow::Result<Value> {
        let mut headers = vec![Headers::Content_Type("application/x-www-form-urlencoded".into())];
        if let Some(secret) = &self.client_secret {
            // HTTP Basic 用标准 base64（带 padding），与 JWK/JWT 的 b64url
            // 不同，分引擎编码；id:secret 原文语义（对齐 Provider 侧解码口径）
            headers.push(Headers::Authorization(format!(
                "Basic {}",
                STANDARD.encode(format!("{}:{secret}", self.client_id))
            )));
        }
        let mut res = self
            .session
            .post(token_endpoint, form.into_bytes(), headers)
            .await?;
        let status = res.http_code;
        let bytes = res.body.data().await.to_vec();
        if !(200..300).contains(&status) {
            let error_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let error = error_body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            let description = error_body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("no description");
            anyhow::bail!("token endpoint error (HTTP {status}): {error} - {description}");
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// token 响应集合（RFC 6749 §5.1）。`refresh_token` 为 `String`：响应未带
/// 时置空串（表示不可续期），调用方 `&tokens.refresh_token` 直传无需
/// `Option` 拆包。
#[derive(Clone)]
pub struct TokenSet {
    /// 访问令牌。
    pub access_token: String,
    /// 令牌类型（如 `Bearer`）。
    pub token_type: String,
    /// 访问令牌有效期（秒；响应未带记 0 = 未知）。
    pub expires_in: u64,
    /// 刷新令牌（响应未带为空串）。
    pub refresh_token: String,
    /// OIDC id_token（未请求 openid scope 等场景可能缺席）。
    pub id_token: Option<String>,
    /// 授权 scope 原文（空格分隔）。
    pub scope: String,
    /// 验证上下文（私有：exchange/refresh 时从 client 快照收进）。
    ctx: Arc<TokenContext>,
}

/// [`TokenSet`] 内部验证上下文：JWKS 快照 + 权威 iss + client_id + nonce。
#[derive(Clone)]
struct TokenContext {
    /// exchange/refresh 时刻的 JWKS 缓存快照（`(kid, 验证密钥)`）。
    keys: Vec<(Option<String>, JwtVerifyKey)>,
    /// discovery 文档 issuer（权威 iss）。
    issuer: String,
    /// 本客户端 id（aud 校验用）。
    client_id: String,
    /// authorize 阶段的 nonce（refresh 续期为 `None`，不校验）。
    nonce: Option<String>,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 令牌材料不落 Debug 输出
        f.debug_struct("TokenSet")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .field("has_access_token", &!self.access_token.is_empty())
            .field("has_refresh_token", &!self.refresh_token.is_empty())
            .field("has_id_token", &self.id_token.is_some())
            .finish()
    }
}

impl TokenSet {
    /// 解析并校验 id_token，返回完整 claims。校验顺序（与 OIDC Core 备查
    /// 口径一致）：id_token 缺失 → 三段形态 → header 解 kid → kid 选 key →
    /// `jwt::decode` 验签 + exp（[`JwtValidation`] 默认，leeway 60 秒）→
    /// iss 与 discovery 文档 issuer 逐字比对 → aud 含 client_id（string /
    /// array 形态都处理）→ nonce（上下文携带时必须逐字相等）。at_hash 不
    /// 校验：可选 claim（绑定 access_token 形态），本实现的 access_token
    /// 自身也是可验签 JWT，绑定价值有限。
    pub fn id_token_claims(&self) -> anyhow::Result<Value> {
        let id_token = self
            .id_token
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("token response contained no id_token"))?;
        let mut parts = id_token.split('.');
        let (Some(header_b64), Some(_), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            anyhow::bail!("id_token is not a 3-segment JWT");
        };
        // header 不验签（验签在 jwt::decode），仅解 kid 用于选 key
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header_b64)?)?;
        let kid = header.get("kid").and_then(Value::as_str).map(str::to_string);
        let key = match &kid {
            // kid 有值但 JWKS 快照无此 kid = 拒绝（不静默回落，防密钥混淆）
            Some(kid) => self
                .ctx
                .keys
                .iter()
                .find(|(k, _)| k.as_deref() == Some(kid.as_str()))
                .map(|(_, key)| key)
                .ok_or_else(|| {
                    anyhow::anyhow!("id_token kid '{kid}' not present in cached JWKS")
                })?,
            // 无 kid：缓存恰 1 key 用之，0 / 多 key 拒绝
            None => {
                if self.ctx.keys.len() == 1 {
                    &self.ctx.keys[0].1
                } else {
                    anyhow::bail!(
                        "id_token has no kid and JWKS cache holds {} keys: refusing to guess",
                        self.ctx.keys.len()
                    );
                }
            }
        };
        let claims: Value = jwt_decode(key, id_token, &JwtValidation::new())?;
        // iss 与 discovery 文档 issuer 逐字比对（权威 iss 而非本地配置值）
        if claims.get("iss").and_then(Value::as_str) != Some(self.ctx.issuer.as_str()) {
            anyhow::bail!(
                "id_token issuer mismatch: expected '{}', got {:?}",
                self.ctx.issuer,
                claims.get("iss")
            );
        }
        // aud 含 client_id（string 或 array 形态都处理）
        let aud_matches = match claims.get("aud") {
            Some(Value::String(aud)) => aud == &self.ctx.client_id,
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str() == Some(self.ctx.client_id.as_str())),
            _ => false,
        };
        if !aud_matches {
            anyhow::bail!(
                "id_token audience does not include client_id '{}'",
                self.ctx.client_id
            );
        }
        // nonce：authorize 阶段生成过 nonce 时必须逐字相等（防重放绑定）
        if let Some(expected) = &self.ctx.nonce {
            if claims.get("nonce").and_then(Value::as_str) != Some(expected.as_str()) {
                anyhow::bail!("id_token nonce mismatch");
            }
        }
        Ok(claims)
    }
}

/// 密码学随机字节的 b64url 形态（state / nonce / verifier 载体；与
/// Provider 侧 random_bytes 同构：u64 逐段拼接截断到目标长度）。
fn b64url_random(n_bytes: usize) -> String {
    let mut bytes = Vec::with_capacity(n_bytes);
    while bytes.len() < n_bytes {
        bytes.extend_from_slice(&rand::random::<u64>().to_be_bytes());
    }
    bytes.truncate(n_bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// application/x-www-form-urlencoded 表单编码（`k=v&..`；空格转 `'+'`，
/// 与 Provider 侧 `parse_urlencoded_pairs` 的解码对称；编码复用 crate 内
/// [`StringExt::url_encode`]，不重复造轮子）。
fn form_urlencoded(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", k.url_encode(), v.url_encode()))
        .collect::<Vec<_>>()
        .join("&")
}

/// 读响应体并解析 JSON：2xx 之外直接报错（带状态码）。
async fn response_json(res: &mut HttpResponse) -> anyhow::Result<Value> {
    let status = res.http_code;
    let bytes = res.body.data().await.to_vec();
    if !(200..300).contains(&status) {
        anyhow::bail!("http request failed with status {status}");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// discovery 文档必填字符串字段（缺字段 / 非字符串一律报错）。
fn required_string<'a>(doc: &'a Value, field: &str) -> anyhow::Result<&'a str> {
    doc.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("discovery document missing '{field}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_rejects_non_http_issuer() {
        assert!(OidcClient::new("ftp://sso.example.com", "web-app", None).is_err());
        assert!(OidcClient::new("sso.example.com", "web-app", None).is_err());
        assert!(OidcClient::new("", "web-app", None).is_err());
        assert!(OidcClient::new("http://", "web-app", None).is_err());
        // 合法形态（含尾斜杠去除）
        let client = OidcClient::new("https://sso.example.com/", "web-app", Some("secret"))
            .expect("valid issuer");
        assert_eq!(client.issuer, "https://sso.example.com");
        assert_eq!(client.client_id, "web-app");
        assert_eq!(client.client_secret.as_deref(), Some("secret"));
    }

    #[test]
    fn new_rejects_empty_client_id() {
        assert!(OidcClient::new("https://sso.example.com", "", None).is_err());
    }

    #[test]
    fn form_urlencoded_matches_form_semantics() {
        // 空格转 '+'、保留 b64url 安全字符，与 Provider 侧解码对称
        assert_eq!(form_urlencoded(&[("a", "x y"), ("b", "A-b_C.d~e")]), "a=x+y&b=A-b_C.d~e");
        assert_eq!(form_urlencoded(&[]), "");
        assert_eq!(
            form_urlencoded(&[("u", "https://app.example.com/callback")]),
            "u=https%3A%2F%2Fapp.example.com%2Fcallback"
        );
    }

    #[test]
    fn b64url_random_lengths_rfc7636_range() {
        // verifier 64 字节 → 86 字符（RFC 7636 43~128 区间内）；state/nonce
        // 32 字节 → 43 字符；两次生成都不同
        let verifier = b64url_random(64);
        assert_eq!(verifier.len(), 86);
        assert!((43..=128).contains(&verifier.len()));
        assert_eq!(b64url_random(32).len(), 43);
        assert_ne!(b64url_random(32), b64url_random(32));
    }

    #[test]
    fn authorize_url_before_discover_panics() {
        let mut client =
            OidcClient::new("https://sso.example.com", "web-app", None).expect("new");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = client.authorize_url("openid", "https://app.example.com/cb");
        }));
        assert!(result.is_err(), "must panic: authorize_url before discover");
    }
}
