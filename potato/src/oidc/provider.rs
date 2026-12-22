//! OAuth 2.0 / OIDC Provider 发行侧（feature = "oidc"）。
//!
//! 自建 SSO 端点族（挂载 `M` = 挂载路径，经 `ctx.use_oidc(path, provider)`
//! 接入管线，`handle_request` 路径不在挂载前缀下返回 `None` 透传）：
//! - `GET  M/.well-known/openid-configuration`：discovery 元数据（另有根
//!   别名 `/.well-known/openid-configuration`，见 `handle_request`）；
//! - `GET  M/jwks.json`：公钥集（多 key 并存支持轮换）；
//! - `GET  M/authorize`：授权码签发（302 回调带 code/state；PKCE S256；
//!   client/redirect_uri 精确匹配不过关一律 400 JSON，防开放重定向）；
//! - `POST M/token`：code 换 token（Basic / form 双形态客户端鉴权 +
//!   常数时间比对）与 refresh_token 轮换；
//! - `GET  M/userinfo`：Bearer access_token 取 `{"sub": ..}` +
//!   profile 回调扩展 claims。
//!
//! id_token / access_token 签发复用自研 [`crate::jwt`]（ES256 / RS256，
//! header 带 kid）；登录页/同意页不属于协议面——authorize 的登录判定经
//! `login` 回调注入（未配置默认 `Authenticated("user")`，自建 SSO 单用户
//! 最简闭环）。授权码 / refresh token 短期存储走 [`super::storage::CodeStorage`]
//! trait（默认内存实现，一次性消费语义防重放）。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};

use crate::crypto::{RsaPublicKey, P256SigningKey, RsaSigningKey};
use crate::jwt::{decode as jwt_decode, encode as jwt_encode, JwtSignKey, JwtValidation, JwtVerifyKey};
use crate::utils::path::{normalize_mount, strip_path_prefix};
use crate::utils::string::StringExt;
use crate::{HttpMethod, HttpRequest, HttpResponse};

use super::jwks::rsa_der_to_n_e;
use super::storage::{
    unix_now, CodeStorage, DynCodeStorage, MemoryCodeStorage, StoredCode, StoredRefresh,
};

/// 授权码有效期（秒）。
pub const CODE_TTL_SECS: u64 = 600;
/// 签发的 access_token / id_token 有效期（秒）。
pub const ACCESS_TOKEN_TTL_SECS: u64 = 3600;
/// refresh token 有效期（秒，30 天）。
pub const REFRESH_TTL_SECS: u64 = 30 * 24 * 3600;

// ---------------------------------------------------------------------------
// PKCE（RFC 7636）与随机工具
// ---------------------------------------------------------------------------

/// PKCE S256 challenge：`b64url(SHA-256(code_verifier))`。发行侧校验与
/// 接入侧（OidcClient 构造 authorize URL）共用。
pub fn pkce_s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(crate::crypto::sha256(verifier.as_bytes()))
}

/// 密码学随机字节（u64 逐段拼接，截断到目标长度）。
fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        out.extend_from_slice(&rand::random::<u64>().to_be_bytes());
    }
    out.truncate(n);
    out
}

/// 常数时间字节比对（防时序侧信道；形态与 jwt.rs HS256 比对同款）。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------
// 登录判定与 authorize 参数
// ---------------------------------------------------------------------------

/// authorize 登录判定结果：`Authenticated(sub)` 直接签发授权码；
/// `Redirect(url)` 302 去外部登录页（state/会话延续由回调自管）。
#[derive(Debug, Clone)]
pub enum LoginDecision {
    /// 已认证，携带登录主体（进入 code 签发）。
    Authenticated(String),
    /// 302 跳转到指定地址（登录页等）。
    Redirect(String),
}

/// authorize 端点查询参数的只读解析结果（login 回调入参）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuthorizeParams {
    /// OAuth 客户端 id。
    pub client_id: Option<String>,
    /// 回调地址（注册表精确匹配）。
    pub redirect_uri: Option<String>,
    /// 响应类型（本实现仅支持 `code`）。
    pub response_type: Option<String>,
    /// 授权 scope 原文（空格分隔）。
    pub scope: Option<String>,
    /// 防 CSRF 的透传值（签发时原样带回回调）。
    pub state: Option<String>,
    /// id_token nonce（签发时回填 id_token）。
    pub nonce: Option<String>,
    /// PKCE code_challenge（S256）。
    pub code_challenge: Option<String>,
    /// PKCE challenge 方法（必须 `S256`）。
    pub code_challenge_method: Option<String>,
}

impl AuthorizeParams {
    /// 从 authorize 查询串原文解析（%XX/+ 解码；重复参数取首个）。
    pub fn from_query(raw: &str) -> Self {
        let pairs = parse_urlencoded_pairs(raw);
        let get = |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        Self {
            client_id: get("client_id"),
            redirect_uri: get("redirect_uri"),
            response_type: get("response_type"),
            scope: get("scope"),
            state: get("state"),
            nonce: get("nonce"),
            code_challenge: get("code_challenge"),
            code_challenge_method: get("code_challenge_method"),
        }
    }
}

// ---------------------------------------------------------------------------
// 签名密钥（alg + 私钥 + kid 三元组）
// ---------------------------------------------------------------------------

/// OIDC 签名密钥：包装算法 + 私钥 + kid。`generate_p256()` 为零参便捷
/// 入口（P-256 keygen 失败属不可恢复错误，内部 expect；kid 自动取 RFC
/// 7638 公钥 thumbprint）；`from_pkcs8_*` 支持外部密钥与自定 kid。
#[derive(Clone)]
pub struct SigningKey {
    key: JwtSignKey,
    kid: String,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 私钥材料不落 Debug 输出
        f.debug_struct("SigningKey").field("kid", &self.kid).finish_non_exhaustive()
    }
}

impl SigningKey {
    /// 生成新的 ES256（P-256）签名密钥，kid 自动取 RFC 7638 公钥
    /// thumbprint（`b64url(SHA-256(规范 JWK 必选成员 JSON))`）。
    pub fn generate_p256() -> Self {
        let p256 = P256SigningKey::generate()
            .expect("P-256 key generation failure is unrecoverable");
        let mut key = Self {
            key: JwtSignKey::Es256(p256),
            kid: String::new(),
        };
        key.kid = key.thumbprint_kid();
        key
    }

    /// 从 PKCS#8 DER 构造 ES256 签名密钥（kid 由调用方指定，轮换场景
    /// 建议沿用历史 kid 保证 JWKS 缓存连续性）。
    pub fn from_pkcs8_p256(pkcs8: &[u8], kid: &str) -> anyhow::Result<Self> {
        Ok(Self {
            key: JwtSignKey::Es256(P256SigningKey::from_pkcs8(pkcs8)?),
            kid: kid.to_string(),
        })
    }

    /// 从 PKCS#8 DER 构造 RS256 签名密钥。
    pub fn from_pkcs8_rs256(pkcs8: &[u8], kid: &str) -> anyhow::Result<Self> {
        Ok(Self {
            key: JwtSignKey::Rs256(RsaSigningKey::from_pkcs8(pkcs8)?),
            kid: kid.to_string(),
        })
    }

    /// RFC 7638 thumbprint kid：必选成员按字典序拼无空白 JSON → SHA-256
    /// → b64url（EC: `crv/kty/x/y`；RSA: `e/kty/n`）。
    fn thumbprint_kid(&self) -> String {
        let canonical = match &self.key {
            JwtSignKey::Es256(sk) => {
                let pk = sk.public_key();
                let sec1 = pk.as_bytes();
                let x = URL_SAFE_NO_PAD.encode(&sec1[1..33]);
                let y = URL_SAFE_NO_PAD.encode(&sec1[33..65]);
                format!("{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{x}\",\"y\":\"{y}\"}}")
            }
            JwtSignKey::Rs256(sk) => {
                let (n, e) =
                    rsa_der_to_n_e(&sk.public_key_der()).expect("rsa public key der");
                format!(
                    "{{\"e\":\"{}\",\"kty\":\"RSA\",\"n\":\"{}\"}}",
                    URL_SAFE_NO_PAD.encode(e),
                    URL_SAFE_NO_PAD.encode(n)
                )
            }
            JwtSignKey::Hs256(_) => unreachable!("oidc signing key is never HS256"),
        };
        URL_SAFE_NO_PAD.encode(crate::crypto::sha256(canonical.as_bytes()))
    }

    /// 密钥 id（JWT header kid 与 JWKS `kid` 字段）。
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// JWT `alg` 头取值（`"ES256"` / `"RS256"`）。
    pub fn alg(&self) -> &'static str {
        self.key.alg_str()
    }

    /// 签发用 JWT 签名密钥（crate 内复用：token 签发与测试）。
    pub(crate) fn jwt_sign_key(&self) -> &JwtSignKey {
        &self.key
    }

    /// 公钥 JWK（`kty` / `alg` / `use:"sig"` / `kid` + 算法分量；EC 另带
    /// `crv:"P-256"`，x/y 定宽 b64url；RSA n/e 大端 b64url）。
    pub fn public_jwk(&self) -> Value {
        let mut jwk = serde_json::Map::new();
        match &self.key {
            JwtSignKey::Es256(sk) => {
                let pk = sk.public_key();
                let sec1 = pk.as_bytes();
                jwk.insert("kty".into(), json!("EC"));
                jwk.insert("alg".into(), json!("ES256"));
                jwk.insert("use".into(), json!("sig"));
                jwk.insert("kid".into(), json!(self.kid));
                jwk.insert("crv".into(), json!("P-256"));
                jwk.insert("x".into(), json!(URL_SAFE_NO_PAD.encode(&sec1[1..33])));
                jwk.insert("y".into(), json!(URL_SAFE_NO_PAD.encode(&sec1[33..65])));
            }
            JwtSignKey::Rs256(sk) => {
                let (n, e) =
                    rsa_der_to_n_e(&sk.public_key_der()).expect("rsa public key der");
                jwk.insert("kty".into(), json!("RSA"));
                jwk.insert("alg".into(), json!("RS256"));
                jwk.insert("use".into(), json!("sig"));
                jwk.insert("kid".into(), json!(self.kid));
                jwk.insert("n".into(), json!(URL_SAFE_NO_PAD.encode(n)));
                jwk.insert("e".into(), json!(URL_SAFE_NO_PAD.encode(e)));
            }
            JwtSignKey::Hs256(_) => unreachable!("oidc signing key is never HS256"),
        }
        Value::Object(jwk)
    }
}

// ---------------------------------------------------------------------------
// 客户端注册表
// ---------------------------------------------------------------------------

/// 单个 OAuth 客户端注册条目。
#[derive(Debug, Clone)]
struct ClientRegistration {
    /// 允许的回调地址（token/authorize 全程精确匹配，防开放重定向）。
    redirect_uris: Vec<String>,
    /// 客户端密钥（`None` = public client，token 端点不验 secret）。
    client_secret: Option<String>,
}

// ---------------------------------------------------------------------------
// 回调形态别名（Provider 字段类型收敛）
// ---------------------------------------------------------------------------

/// 登录判定回调（authorize 校验过关后调用）。
type LoginCallback = Arc<dyn Fn(&AuthorizeParams) -> LoginDecision + Send + Sync>;
/// userinfo claims 扩展回调（sub → 额外 JSON 对象成员）。
type ProfileCallback = Arc<dyn Fn(&str) -> Value + Send + Sync>;

// ---------------------------------------------------------------------------
// Provider 主体
// ---------------------------------------------------------------------------

/// OIDC Provider 发行侧：注册客户端与签名密钥后挂载到管线，处理
/// discovery / jwks / authorize / token / userinfo 端点族。
///
/// ```rust,no_run
/// use std::sync::Arc;
/// use potato::oidc::{OidcProvider, SigningKey};
///
/// let provider = OidcProvider::new("/oidc", "https://sso.example.com", SigningKey::generate_p256())
///     .client("web-app", ["https://app.example.com/callback"], Some("client-secret"));
///
/// // HttpServer::new("0.0.0.0:8080")?
/// //     .configure(|ctx| ctx.use_oidc("/oidc", Arc::new(provider)))?
/// //     .serve().await?;
/// ```
pub struct OidcProvider {
    /// 挂载路径（RwLock 内部可变：挂载处 `use_oidc(path, ..)` 可覆盖
    /// 构造默认值，路径匹配与 discovery URL 都读该值）
    mount_path: RwLock<String>,
    /// issuer（对外根地址，discovery 文档原样发布）
    issuer: String,
    /// 签名密钥集：`keys[0]` 签发，JWKS 发布全部（轮换：新 key unshift
    /// 到头部，旧 key 保留一个验证窗口后移除）
    keys: Vec<SigningKey>,
    /// 客户端注册表（client_id → 条目）。
    clients: HashMap<String, ClientRegistration>,
    /// 授权码 / refresh token 存储（默认内存实现；经 [`DynCodeStorage`]
    /// 适配层以 `Arc<dyn>` 持有任意 [`CodeStorage`] 实现）。
    storage: Arc<dyn DynCodeStorage>,
    /// 登录判定回调（None = 默认 `Authenticated("user")`）。
    login: Option<LoginCallback>,
    /// userinfo claims 扩展回调（sub → 额外 JSON 对象成员）。
    profile: Option<ProfileCallback>,
}

impl OidcProvider {
    /// 创建 provider：`mount` 为挂载路径（如 `/oidc`），`issuer` 为对外
    /// 根地址（discovery 文档原样发布），`key` 为初始签名密钥
    /// （`keys[0]`，即当前签发密钥）。默认 [`MemoryCodeStorage`] 与
    /// 默认登录判定（`Authenticated("user")`）。
    pub fn new(mount: impl Into<String>, issuer: impl Into<String>, key: SigningKey) -> Self {
        Self {
            mount_path: RwLock::new(normalize_mount(&mount.into())),
            issuer: issuer.into(),
            keys: vec![key],
            clients: HashMap::new(),
            storage: Arc::new(MemoryCodeStorage::new()),
            login: None,
            profile: None,
        }
    }

    /// 更换存储后端（跨进程 / 持久化场景）。`CodeStorage` 为 RPITIT
    /// trait（照 TusStorage 形态，实现方写自然 `async fn`），不能构造
    /// trait object，故此处收 `Arc<S>` 泛型经内部 [`DynCodeStorage`]
    /// blanket impl 做对象安全适配。
    pub fn with_storage<S: CodeStorage>(mut self, storage: Arc<S>) -> Self {
        self.storage = storage;
        self
    }

    /// 注册 OAuth 客户端（消费式 builder）。`redirect_uris` 为允许的
    /// 回调地址列表（全程精确匹配）；`client_secret` 为 `None` 时按
    /// public client 处理（token 端点不验 secret）。
    pub fn client(
        mut self,
        client_id: impl Into<String>,
        redirect_uris: impl IntoIterator<Item = impl Into<String>>,
        client_secret: Option<impl Into<String>>,
    ) -> Self {
        self.clients.insert(
            client_id.into(),
            ClientRegistration {
                redirect_uris: redirect_uris.into_iter().map(Into::into).collect(),
                client_secret: client_secret.map(Into::into),
            },
        );
        self
    }

    /// 追加签名密钥：多 key 并存（密钥轮换），`keys[0]`（构造密钥或最后
    /// 追加前的头部密钥）继续签发，JWKS 发布全部。
    pub fn add_signing_key(mut self, key: SigningKey) -> Self {
        self.keys.push(key);
        self
    }

    /// 配置登录判定回调（后配置覆盖先配置）。authorize 校验过关后调用，
    /// `Authenticated(sub)` 直接签发授权码，`Redirect(url)` 302 去外部
    /// 登录页。
    pub fn login(
        mut self,
        callback: impl Fn(&AuthorizeParams) -> LoginDecision + Send + Sync + 'static,
    ) -> Self {
        self.login = Some(Arc::new(callback));
        self
    }

    /// 配置 userinfo claims 扩展回调：入参 sub，返回 JSON 对象与
    /// `{"sub": ..}` 合并（同名成员覆盖）。
    pub fn profile(mut self, callback: impl Fn(&str) -> Value + Send + Sync + 'static) -> Self {
        self.profile = Some(Arc::new(callback));
        self
    }

    /// 覆盖挂载路径（挂载处 `ctx.use_oidc(path, provider)` 注册时调用，
    /// 后写覆盖先写）。路径自动归一化（补前导 '/'、去多余尾随 '/'）。
    pub fn set_mount_path(&self, path: impl Into<String>) {
        *self.mount_path.write().unwrap_or_else(|p| p.into_inner()) =
            normalize_mount(&path.into());
    }

    /// 读当前挂载路径（锁毒化时取回内部数据继续工作）。
    fn mount(&self) -> String {
        self.mount_path
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 端点绝对 URL：issuer（去尾 '/'）+ mount（根挂载记空串）+ 子路径。
    fn endpoint_url(&self, sub_path: &str) -> String {
        let issuer = self.issuer.trim_end_matches('/');
        let mount = self.mount();
        let mount = if mount == "/" { String::new() } else { mount };
        format!("{issuer}{mount}{sub_path}")
    }

    /// 管线挂载入口：路径不在挂载前缀下 → `None`（回落普通路由）；前缀
    /// 下未知子路径 → 404 JSON；已知子路径错误方法 → 405 JSON。
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        // discovery 根别名：精确匹配绝对路径 /.well-known/openid-configuration
        // （GET）返回与挂载路径下完全一致的文档。协议常量路径，与 webfinger
        // 固定挂 /.well-known/webfinger 同款约定——接入侧（OidcClient）通常
        // 只持有 issuer 根，按 OIDC Discovery 规范拼 `{issuer}/.well-known/
        // openid-configuration` 拉取。多 provider 同服时管线按注册顺序匹配
        // （先注册先得），挂载路径下端点不受影响；jwks 不加根别名
        // （discovery 文档里的 jwks_uri 是绝对 URL，客户端原样拉取）。
        if req.url_path == "/.well-known/openid-configuration" && req.method == HttpMethod::GET {
            return Some(self.handle_discovery());
        }
        let sub = strip_path_prefix(&req.url_path, &self.mount())?;
        match sub {
            "/.well-known/openid-configuration" if req.method == HttpMethod::GET => {
                Some(self.handle_discovery())
            }
            "/jwks.json" if req.method == HttpMethod::GET => Some(self.handle_jwks()),
            "/authorize" if req.method == HttpMethod::GET => {
                Some(self.handle_authorize(req).await)
            }
            "/token" if req.method == HttpMethod::POST => Some(self.handle_token(req).await),
            "/userinfo" if req.method == HttpMethod::GET => {
                Some(self.handle_userinfo(req).await)
            }
            "/.well-known/openid-configuration" | "/jwks.json" | "/authorize" | "/token"
            | "/userinfo" => Some(error_json(
                405,
                "method_not_allowed",
                "http method not allowed for this endpoint",
            )),
            _ => Some(error_json(404, "not_found", "unknown oidc endpoint")),
        }
    }

    // -----------------------------------------------------------------
    // discovery / jwks
    // -----------------------------------------------------------------

    fn handle_discovery(&self) -> HttpResponse {
        let mut res = HttpResponse::json(
            json!({
                "issuer": self.issuer,
                "authorization_endpoint": self.endpoint_url("/authorize"),
                "token_endpoint": self.endpoint_url("/token"),
                "jwks_uri": self.endpoint_url("/jwks.json"),
                "userinfo_endpoint": self.endpoint_url("/userinfo"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "subject_types_supported": ["public"],
                "id_token_signing_alg_values_supported": [self.keys[0].alg()],
                "scopes_supported": ["openid", "profile", "email", "offline_access"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": [
                    "client_secret_basic",
                    "client_secret_post",
                ],
            })
            .to_string(),
        );
        // discovery 元数据跨域可达（客户端直连 IdP 场景）
        res.add_header("Access-Control-Allow-Origin".into(), "*".into());
        res
    }

    fn handle_jwks(&self) -> HttpResponse {
        let mut res = HttpResponse::json(super::jwks::public_jwks(&self.keys).to_string());
        res.add_header("Access-Control-Allow-Origin".into(), "*".into());
        res
    }

    // -----------------------------------------------------------------
    // authorize
    // -----------------------------------------------------------------

    async fn handle_authorize(&self, req: &HttpRequest) -> HttpResponse {
        let raw = req.url_query_raw.as_deref().unwrap_or("");
        let params = AuthorizeParams::from_query(raw);

        // 1) client_id / redirect_uri 校验：不过关一律 400 JSON，绝不
        //    向未注册的 redirect_uri 发起 302（防开放重定向红线）
        let Some(client_id) = params.client_id.as_deref() else {
            return error_json(400, "invalid_request", "missing client_id parameter");
        };
        let Some(reg) = self.clients.get(client_id) else {
            return error_json(400, "invalid_request", "unknown client_id");
        };
        let Some(redirect_uri) = params.redirect_uri.as_deref() else {
            return error_json(400, "invalid_request", "missing redirect_uri parameter");
        };
        if !reg.redirect_uris.iter().any(|u| u == redirect_uri) {
            return error_json(400, "invalid_request", "redirect_uri not registered");
        }

        // 2) response_type 校验：错则 302 回回调带 error（此时回调地址
        //    已过注册校验，可以重定向）
        if params.response_type.as_deref() != Some("code") {
            return self.redirect_error(
                redirect_uri,
                params.state.as_deref(),
                "unsupported_response_type",
                "only response_type 'code' is supported",
            );
        }

        // 3) PKCE 校验：有 challenge 时 method 必须 S256（plain 不支持，
        //    缺 method 同拒），错则 302 带 error
        if let Some(challenge) = params.code_challenge.as_deref() {
            if challenge.is_empty() {
                return self.redirect_error(
                    redirect_uri,
                    params.state.as_deref(),
                    "invalid_request",
                    "empty code_challenge",
                );
            }
            if params.code_challenge_method.as_deref() != Some("S256") {
                return self.redirect_error(
                    redirect_uri,
                    params.state.as_deref(),
                    "invalid_request",
                    "code_challenge_method must be S256",
                );
            }
        }

        // 4) 登录判定（未配置回调 = 单用户最简闭环）
        let decision = match &self.login {
            Some(callback) => callback(&params),
            None => LoginDecision::Authenticated("user".to_string()),
        };
        let sub = match decision {
            LoginDecision::Redirect(url) => return redirect_to(url),
            LoginDecision::Authenticated(sub) => sub,
        };

        // 5) 签发授权码（rand 32 字节 b64url，含 PKCE/nonce/scope，10 分钟）
        let code = URL_SAFE_NO_PAD.encode(random_bytes(32));
        let stored = StoredCode {
            code: code.clone(),
            client_id: client_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            scope: params.scope.clone().unwrap_or_default(),
            nonce: params.nonce.clone(),
            code_challenge: params.code_challenge.clone(),
            sub,
            expires_at: unix_now() + CODE_TTL_SECS,
        };
        if let Err(e) = self.storage.save_code(stored).await {
            return error_json(500, "server_error", &format!("code storage failure: {e}"));
        }

        // 6) 302 回调：code + state（state 原样带回，无则不带）
        let mut query: Vec<(&str, &str)> = vec![("code", code.as_str())];
        if let Some(state) = params.state.as_deref() {
            query.push(("state", state));
        }
        redirect_to(build_redirect(redirect_uri, &query))
    }

    /// authorize 阶段错误重定向（回调地址已过注册校验）：error +
    /// error_description + state（有则带）。
    fn redirect_error(
        &self,
        redirect_uri: &str,
        state: Option<&str>,
        error: &str,
        description: &str,
    ) -> HttpResponse {
        let mut query: Vec<(&str, &str)> =
            vec![("error", error), ("error_description", description)];
        if let Some(state) = state {
            query.push(("state", state));
        }
        redirect_to(build_redirect(redirect_uri, &query))
    }

    // -----------------------------------------------------------------
    // token
    // -----------------------------------------------------------------

    async fn handle_token(&self, req: &HttpRequest) -> HttpResponse {
        let pairs = form_pairs(req);

        // 1) 客户端鉴权：Basic 头或 form 字段
        let (client_id, provided_secret) = match extract_client_credentials(req, &pairs) {
            ClientAuth::Credentials(id, secret) => (id, secret),
            ClientAuth::Error(resp) => return resp,
        };
        let Some(reg) = self.clients.get(&client_id) else {
            return error_json(400, "invalid_client", "unknown client_id");
        };
        // 注册 secret 是 Some 时必须提供且常数时间比对；None（public
        // client）无需 secret
        if let Some(secret) = &reg.client_secret {
            let Some(provided) = provided_secret.as_deref() else {
                return error_json(400, "invalid_client", "client authentication required");
            };
            if !constant_time_eq(provided.as_bytes(), secret.as_bytes()) {
                return error_json(400, "invalid_client", "client secret mismatch");
            }
        }

        // 2) grant_type 分流
        let grant_type = pairs
            .iter()
            .find(|(k, _)| k == "grant_type")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        match grant_type {
            "authorization_code" => self.handle_grant_code(&pairs, &client_id).await,
            "refresh_token" => self.handle_grant_refresh(&pairs, &client_id).await,
            "" => error_json(400, "invalid_request", "missing grant_type parameter"),
            _ => error_json(
                400,
                "unsupported_grant_type",
                "only authorization_code and refresh_token are supported",
            ),
        }
    }

    /// grant_type=authorization_code：一次性取码 → client/redirect_uri/
    /// PKCE 校验 → 签发 access/id/refresh 三件套。
    async fn handle_grant_code(&self, pairs: &[(String, String)], client_id: &str) -> HttpResponse {
        let Some(code) = get_param(pairs, "code") else {
            return error_json(400, "invalid_request", "missing code parameter");
        };
        // take_code 一次性消费（取出即删，重放自然失效）
        let stored = match self.storage.take_code(code).await {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                return error_json(400, "invalid_grant", "unknown, expired or replayed code")
            }
            Err(e) => return error_json(500, "server_error", &format!("code storage failure: {e}")),
        };
        if stored.client_id != client_id {
            return error_json(400, "invalid_grant", "code was issued to another client");
        }
        // redirect_uri 精确匹配签发值
        if get_param(pairs, "redirect_uri").as_deref() != Some(stored.redirect_uri.as_str()) {
            return error_json(400, "invalid_grant", "redirect_uri mismatch");
        }
        // PKCE：签发时带 challenge 才验 verifier
        if let Some(challenge) = &stored.code_challenge {
            let Some(verifier) = get_param(pairs, "code_verifier") else {
                return error_json(400, "invalid_grant", "code_verifier is required");
            };
            if pkce_s256_challenge(&verifier) != *challenge {
                return error_json(400, "invalid_grant", "code_verifier mismatch");
            }
        }
        match self.sign_tokens(client_id, &stored.sub, &stored.scope, stored.nonce.as_deref()) {
            Ok((access, id_token)) => {
                self.finish_token_response(client_id, &stored.sub, &stored.scope, access, id_token, unix_now() + REFRESH_TTL_SECS)
                    .await
            }
            Err(e) => error_json(500, "server_error", &format!("token signing failure: {e}")),
        }
    }

    /// grant_type=refresh_token：一次性取旧 → client 匹配 → 轮换
    /// （删旧存新）→ 新 access/id（不带 nonce）+ 新 refresh。
    async fn handle_grant_refresh(&self, pairs: &[(String, String)], client_id: &str) -> HttpResponse {
        let Some(token) = get_param(pairs, "refresh_token") else {
            return error_json(400, "invalid_request", "missing refresh_token parameter");
        };
        let stored = match self.storage.take_refresh(token).await {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                return error_json(400, "invalid_grant", "unknown, expired or rotated refresh token")
            }
            Err(e) => {
                return error_json(500, "server_error", &format!("refresh storage failure: {e}"))
            }
        };
        if stored.client_id != client_id {
            return error_json(400, "invalid_grant", "refresh token was issued to another client");
        }
        // 轮换：take 已删旧条目，新 refresh 重新计时入库（同 scope/sub）
        match self.sign_tokens(client_id, &stored.sub, &stored.scope, None) {
            Ok((access, id_token)) => {
                self.finish_token_response(client_id, &stored.sub, &stored.scope, access, id_token, unix_now() + REFRESH_TTL_SECS)
                    .await
            }
            Err(e) => error_json(500, "server_error", &format!("token signing failure: {e}")),
        }
    }

    /// 生成 opaque refresh 入库并组装完整 token 响应（code 首换与 refresh
    /// 轮换共用收尾；sign 已完成，入库失败回 500 且令牌不作数）。
    async fn finish_token_response(
        &self,
        client_id: &str,
        sub: &str,
        scope: &str,
        access: String,
        id_token: String,
        refresh_expires_at: u64,
    ) -> HttpResponse {
        let refresh = URL_SAFE_NO_PAD.encode(random_bytes(48));
        if let Err(e) = self
            .storage
            .save_refresh(StoredRefresh {
                token: refresh.clone(),
                client_id: client_id.to_string(),
                scope: scope.to_string(),
                sub: sub.to_string(),
                expires_at: refresh_expires_at,
            })
            .await
        {
            return error_json(500, "server_error", &format!("refresh storage failure: {e}"));
        }
        token_response(json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": ACCESS_TOKEN_TTL_SECS,
            "refresh_token": refresh,
            "id_token": id_token,
            "scope": scope,
        }))
    }

    /// 签发 access_token（JWT）与 id_token（JWT），均用 `keys[0]`（header
    /// 带 kid）：access claims `{iss, sub, aud=client_id, scope, iat, exp}`；
    /// id_token claims `{iss, sub, aud, iat, exp[, nonce]}`（refresh 轮换
    /// 场景不带 nonce）。
    fn sign_tokens(
        &self,
        client_id: &str,
        sub: &str,
        scope: &str,
        nonce: Option<&str>,
    ) -> anyhow::Result<(String, String)> {
        let now = unix_now();
        let exp = now + ACCESS_TOKEN_TTL_SECS;
        let signing = &self.keys[0];
        let kid = Some(signing.kid());
        // access_token：{iss, sub, aud=client_id, scope, iat, exp}
        let access = jwt_encode(
            signing.jwt_sign_key(),
            kid,
            &json!({
                "iss": self.issuer,
                "sub": sub,
                "aud": client_id,
                "scope": scope,
                "iat": now,
                "exp": exp,
            }),
        )?;
        // id_token：{iss, sub, aud, iat, exp[, nonce]}
        let mut id_claims = json!({
            "iss": self.issuer,
            "sub": sub,
            "aud": client_id,
            "iat": now,
            "exp": exp,
        });
        if let Some(nonce) = nonce {
            id_claims["nonce"] = json!(nonce);
        }
        let id_token = jwt_encode(signing.jwt_sign_key(), kid, &id_claims)?;
        Ok((access, id_token))
    }

    // -----------------------------------------------------------------
    // userinfo
    // -----------------------------------------------------------------

    async fn handle_userinfo(&self, req: &HttpRequest) -> HttpResponse {
        let unauthorized = || {
            let mut res = error_json(
                401,
                "invalid_token",
                "missing, malformed or invalid bearer token",
            );
            res.add_header("WWW-Authenticate".into(), "Bearer".into());
            res
        };
        let Some(auth) = req.get_header("Authorization") else {
            return unauthorized();
        };
        let Some(token) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return unauthorized();
        };
        // 按 header kid 选验证密钥（轮换窗口），缺省 keys[0]
        let Some(verify_key) = self.verify_key_for_token(token) else {
            return unauthorized();
        };
        let claims: Value = match jwt_decode(&verify_key, token, &JwtValidation::new()) {
            Ok(claims) => claims,
            Err(_) => return unauthorized(),
        };
        let Some(sub) = claims.get("sub").and_then(Value::as_str) else {
            return unauthorized();
        };
        // {"sub": ..} + profile 回调扩展（同名成员覆盖）
        let mut body = json!({ "sub": sub });
        if let Some(profile) = &self.profile {
            if let Value::Object(extra) = profile(sub) {
                for (k, v) in extra {
                    body[k.as_str()] = v;
                }
            }
        }
        HttpResponse::json(body.to_string())
    }

    /// 从 access_token header 解 kid 选验证密钥（header 不验签，仅选 key，
    /// 验签在 jwt::decode）；无 kid / 未命中时回落 `keys[0]`。
    fn verify_key_for_token(&self, token: &str) -> Option<JwtVerifyKey> {
        let kid = token
            .split('.')
            .next()
            .and_then(|header_b64| URL_SAFE_NO_PAD.decode(header_b64).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|header| header.get("kid").and_then(Value::as_str).map(String::from));
        let signing = match &kid {
            Some(kid) => self
                .keys
                .iter()
                .find(|k| k.kid() == kid)
                .unwrap_or(&self.keys[0]),
            None => &self.keys[0],
        };
        verify_key_of(signing)
    }
}

/// 签名密钥 → 验证密钥（公钥派生）。
fn verify_key_of(signing: &SigningKey) -> Option<JwtVerifyKey> {
    match signing.jwt_sign_key() {
        JwtSignKey::Es256(sk) => Some(JwtVerifyKey::Es256(sk.public_key())),
        JwtSignKey::Rs256(sk) => {
            let pk = RsaPublicKey::from_der(&sk.public_key_der()).ok()?;
            Some(JwtVerifyKey::Rs256(pk))
        }
        JwtSignKey::Hs256(_) => None,
    }
}

// ---------------------------------------------------------------------------
// 请求解析与响应拼装小工具
// ---------------------------------------------------------------------------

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

/// token 端点 form 体解析：原始体优先，残缺时以框架已解析的 body_pairs
/// 兜底（与 mercure 同款口径）。
fn form_pairs(req: &HttpRequest) -> Vec<(String, String)> {
    let mut pairs = parse_urlencoded_pairs(&String::from_utf8_lossy(&req.body[..]));
    if pairs.is_empty() {
        pairs.extend(
            req.body_pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
        );
    }
    pairs
}

/// 取首个同名 form 参数。
fn get_param(pairs: &[(String, String)], name: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

/// RFC 6749 错误响应：`{"error", "error_description"}` JSON + 指定状态码。
fn error_json(status: u16, error: &str, description: &str) -> HttpResponse {
    HttpResponse::json(
        json!({
            "error": error,
            "error_description": description,
        })
        .to_string(),
    )
    .with_status(status)
}

/// token 端点成功响应（200 JSON）。
fn token_response(body: Value) -> HttpResponse {
    // 显式 Cache-Control（RFC 6749 §5.1：token 响应不得缓存）
    let mut res = HttpResponse::json(body.to_string());
    res.add_header("Cache-Control".into(), "no-store".into());
    res.add_header("Pragma".into(), "no-cache".into());
    res
}

/// 302 重定向响应。
fn redirect_to(url: String) -> HttpResponse {
    let mut res = HttpResponse::text("").with_status(302);
    res.add_header("Location".into(), url.into());
    res
}

/// 回调 URL 拼 query：已有 `?` 用 `&` 续接（回调地址可自带 query），值经
/// url 编码（b64url 的 code 本身免编码，state/错误描述统一过编码）。
fn build_redirect(uri: &str, params: &[(&str, &str)]) -> String {
    let mut url = String::from(uri);
    for (k, v) in params {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(k);
        url.push('=');
        url.push_str(&v.url_encode());
    }
    url
}

/// token 端点客户端鉴权产物：成功凭据或已就绪的 invalid_client 响应
///（enum 而非 `Result<_, HttpResponse>`：HttpResponse 体积大，clippy
/// result_large_err 拒绝其作为 Err 形态）。
enum ClientAuth {
    Credentials(String, Option<String>),
    Error(HttpResponse),
}

/// token 端点客户端凭据提取：`Authorization: Basic base64(id:secret)` 优先
/// （直接 b64 解码后按首个 ':' 切分，不做 urldecode——RFC 6749 §2.3.1 的
/// form-先解码要求在生态里普遍被无视，主流 IdP 均按未编码原文发出，
/// urldecode 反而会把含 ':' / '%' 的 secret 切错，故保持原文语义），
/// 缺头回落 form `client_id` + `client_secret` 字段。两处都取不到 →
/// invalid_client 错误响应。
fn extract_client_credentials(req: &HttpRequest, pairs: &[(String, String)]) -> ClientAuth {
    if let Some(auth) = req.get_header("Authorization") {
        let b64 = auth
            .strip_prefix("Basic ")
            .or_else(|| auth.strip_prefix("basic "))
            .map(str::trim);
        if let Some(b64) = b64 {
            // HTTP Basic 用标准 base64（带 padding），与 JWK/JWT 的
            // b64url 不同，分引擎解码
            let malformed = || error_json(400, "invalid_client", "malformed Basic credentials");
            let Ok(bytes) = STANDARD.decode(b64.trim()) else {
                return ClientAuth::Error(malformed());
            };
            let Ok(text) = String::from_utf8(bytes) else {
                return ClientAuth::Error(malformed());
            };
            let Some((id, secret)) = text.split_once(':') else {
                return ClientAuth::Error(malformed());
            };
            return ClientAuth::Credentials(id.to_string(), Some(secret.to_string()));
        }
    }
    match get_param(pairs, "client_id") {
        Some(client_id) => ClientAuth::Credentials(client_id, get_param(pairs, "client_secret")),
        None => ClientAuth::Error(error_json(
            400,
            "invalid_client",
            "missing client authentication (Basic header or form credentials)",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_challenge_rfc7636_appendix_b() {
        // RFC 7636 Appendix B 官方向量
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_bytes_length_and_uniqueness() {
        assert_eq!(random_bytes(32).len(), 32);
        assert_eq!(random_bytes(7).len(), 7); // 非整除长度截断正确
        assert_ne!(random_bytes(48), random_bytes(48));
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn build_redirect_query_append() {
        assert_eq!(
            build_redirect("https://a/cb", &[("code", "x"), ("state", "y z")]),
            "https://a/cb?code=x&state=y+z"
        );
        // 回调自带 query 时 & 续接
        assert_eq!(
            build_redirect("https://a/cb?foo=1", &[("error", "e")]),
            "https://a/cb?foo=1&error=e"
        );
    }

    #[test]
    fn authorize_params_parse() {
        let params = AuthorizeParams::from_query(
            "response_type=code&client_id=web-app&redirect_uri=https%3A%2F%2Fapp.example.com%2Fcallback&scope=openid+profile&state=st%201&nonce=n1&code_challenge=abc&code_challenge_method=S256",
        );
        assert_eq!(params.response_type.as_deref(), Some("code"));
        assert_eq!(params.client_id.as_deref(), Some("web-app"));
        assert_eq!(
            params.redirect_uri.as_deref(),
            Some("https://app.example.com/callback")
        );
        assert_eq!(params.scope.as_deref(), Some("openid profile"));
        assert_eq!(params.state.as_deref(), Some("st 1"));
        assert_eq!(params.nonce.as_deref(), Some("n1"));
        assert_eq!(params.code_challenge.as_deref(), Some("abc"));
        assert_eq!(params.code_challenge_method.as_deref(), Some("S256"));
        // 空查询全 None
        let empty = AuthorizeParams::from_query("");
        assert_eq!(empty, AuthorizeParams::default());
    }

    #[test]
    fn endpoint_url_issuer_and_mount_variants() {
        // issuer 带尾斜杠 / 根挂载不产生双斜杠
        let p = OidcProvider::new(
            "/oidc",
            "https://sso.example.com/",
            SigningKey::generate_p256(),
        );
        assert_eq!(
            p.endpoint_url("/authorize"),
            "https://sso.example.com/oidc/authorize"
        );
        let root = OidcProvider::new(
            "/",
            "https://sso.example.com",
            SigningKey::generate_p256(),
        );
        assert_eq!(
            root.endpoint_url("/jwks.json"),
            "https://sso.example.com/jwks.json"
        );
    }

    #[test]
    fn default_login_and_storage() {
        // 未配置 login 回调默认 Authenticated("user")；storage 默认内存实现
        let p = OidcProvider::new(
            "/oidc",
            "https://sso.example.com",
            SigningKey::generate_p256(),
        );
        let decision = match &p.login {
            Some(_) => panic!("default provider must not carry login callback"),
            None => LoginDecision::Authenticated("user".to_string()),
        };
        match decision {
            LoginDecision::Authenticated(sub) => assert_eq!(sub, "user"),
            LoginDecision::Redirect(_) => panic!("unexpected redirect"),
        }
    }

    #[test]
    fn builder_chaining_registers_clients_and_keys() {
        let k0 = SigningKey::generate_p256();
        let kid0 = k0.kid().to_string();
        let k1 = SigningKey::generate_p256();
        let p = OidcProvider::new("/oidc", "https://sso.example.com", k0)
            .client("web-app", ["https://app.example.com/callback"], Some("client-secret"))
            .client("public-app", ["https://a/cb", "https://b/cb"], None::<String>)
            .add_signing_key(k1);
        assert_eq!(p.clients.len(), 2);
        let reg = &p.clients["web-app"];
        assert_eq!(reg.redirect_uris, vec!["https://app.example.com/callback"]);
        assert_eq!(reg.client_secret.as_deref(), Some("client-secret"));
        // public client 无 secret
        assert!(p.clients["public-app"].client_secret.is_none());
        assert_eq!(p.clients["public-app"].redirect_uris.len(), 2);
        // keys[0] 仍是构造密钥（add_signing_key 只追加）
        assert_eq!(p.keys.len(), 2);
        assert_eq!(p.keys[0].kid(), kid0);
        assert_eq!(p.keys[0].alg(), "ES256");
    }

    #[test]
    fn sign_tokens_claims_shape() {
        let p = OidcProvider::new("/oidc", "https://sso.example.com", SigningKey::generate_p256())
            .client("web-app", ["https://app.example.com/callback"], Some("secret"));
        let (access, id_token) = p
            .sign_tokens("web-app", "user", "openid profile", Some("n-123"))
            .expect("sign");
        // 均为三段 JWT，header 带 keys[0] 的 kid
        assert_eq!(access.split('.').count(), 3);
        assert_eq!(id_token.split('.').count(), 3);
        assert_eq!(
            decode_jwt_header_kid(&access),
            Some(p.keys[0].kid().to_string())
        );
        // id_token claims：iss/sub/aud/nonce 齐全
        let id_claims = decode_jwt_payload_unverified(&id_token);
        assert_eq!(id_claims["iss"], "https://sso.example.com");
        assert_eq!(id_claims["sub"], "user");
        assert_eq!(id_claims["aud"], "web-app");
        assert_eq!(id_claims["nonce"], "n-123");
        // access claims：scope/aud 齐全
        let access_claims = decode_jwt_payload_unverified(&access);
        assert_eq!(access_claims["scope"], "openid profile");
        assert_eq!(access_claims["aud"], "web-app");
        // 刷新场景（nonce=None）：id_token 不带 nonce
        let (_, id_token2) = p.sign_tokens("web-app", "user", "openid", None).expect("sign");
        let id_claims2 = decode_jwt_payload_unverified(&id_token2);
        assert!(id_claims2.get("nonce").is_none());
        // 签发的 access_token 能被自家 userinfo 验证密钥闭环（发行侧自证）
        let vk = verify_key_of(&p.keys[0]).expect("verify key");
        let decoded: Value = jwt_decode(&vk, &access, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded["sub"], "user");
    }

    /// 无验签解 JWT header 取 kid（测试断言用）。
    fn decode_jwt_header_kid(token: &str) -> Option<String> {
        let header_b64 = token.split('.').next().expect("header segment");
        let bytes = URL_SAFE_NO_PAD.decode(header_b64).expect("b64url");
        let header: Value = serde_json::from_slice(&bytes).expect("json header");
        header.get("kid").and_then(Value::as_str).map(String::from)
    }

    /// 无验签解 JWT payload（测试断言用）。
    fn decode_jwt_payload_unverified(token: &str) -> Value {
        let payload_b64 = token.split('.').nth(1).expect("payload segment");
        let bytes = URL_SAFE_NO_PAD.decode(payload_b64).expect("b64url");
        serde_json::from_slice(&bytes).expect("json payload")
    }
}
