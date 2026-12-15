# OAuth 2.0 / OIDC 专项方案（todo_oauth.md）

来源：todo.md 第 16 条（OIDC Provider 发行侧）+ 第 3 条（OAuth2/OIDC 客户端）成对展开。
惯例：落实后正本回写 design.md、todo.md 对应条目移除，本文件删除。（AI 演绎，待主人拍板）

## 一、调查结论

### 依托设施现状（2026-12-15 源码盘点）

| 设施 | 现状 | 对 OAuth 的意义 |
|---|---|---|
| JWT | 自研 `potato::jwt`（HS256：encode_hs256/decode_hs256 + JwtValidation，exp/leeway 60） | HS256 场景直接用；id_token 主流是 RS256/ES256，需扩签名面 |
| 签名原语 | signatures 仅 Ed25519/P-256/ML-DSA；P-256 验签已有（crypto.rs） | **ES256 可复用**；**RS256（RSA）原语未暴露**——crypto.rs 的 RSA 仅作 TLS 证书链内部验签，无独立 API |
| HTTP 客户端 | `client::Session` + `ClientTlsConfig`（do_request/宏族方法、follow_redirects） | discovery 拉取、token 端点交互直接用 |
| 服务端挂载 | `configure(|ctx|)` + `use_mercure(path, Arc<Hub>)` / `use_tus` 前缀接管形态；`#[http_get]/#[http_post]` 宏 | Provider 端点族照此挂载 |
| 密钥管理 | signatures SigningKey、ACME x509-parser 经验 | 签名密钥生成/PEM 导入有先例 |

### 生态核实（crates.io API 实查，2026-12-15）

- **openidconnect 4.1.0**（2026-10-31 更新，2037w 下载）：直接依赖 base64/chrono/oauth2 5.0/p256/p384/rsa 0.9/ed25519-dalek/sha2/url 等——**纯 RustCrypto，无 openssl**；HTTP 客户端走 oauth2 5.0.0，其 reqwest/curl/ureq **全部 optional**（trait 自适配）——可写适配器接 `client::Session`，零新增 HTTP 栈。注意默认 feature 会拉 reqwest，须 `default-features = false`。
- **oauth2 5.0.0**：仅 client（授权码+PKCE/token 交换/刷新），无 server。
- **server 发行侧生态空白**（todo.md 2026-12-10 已核实：oauth2/openidconnect 均只 client，oxide-auth 0.6.1 半停滞且无 OIDC）——Provider 只能手写。

### 共同前置缺口

1. **RSA RS256 签名/验签原语**：aws-lc 与 ring 双后端都有 RSASSA-PKCS1-v1_5-SHA256 能力（TLS 内部已在用），补独立 API 即可；JWK 的 n/e 导入是 base64url 无 padding 字节转大端。
2. **JWKS 端点**：本质就是一个 JSON（公钥集 + kid），配合密钥导出。
3. **PKCE（RFC 7636）**：verifier（43~128 随机字符）→ challenge = S256(verifier)，`sha256` 已有，纯拼装。

## 二、方案一：OIDC Provider 发行侧（规模中，建议高）

### 需求场景

自建 SSO：自家多个小服务共用一套账号登录；第三方应用接入自家用户体系。用户在登录页登录后，各应用经授权码流拿 code 换 token，id_token 里就是用户身份——应用自己不再管密码。

### API 形态

挂载型，参照 MercureHub/use_mercure 形态（不是监听器，`::new` 合规）：

```rust
use potato::oidc::{OidcProvider, OidcProviderConfig, ClientReg};
use potato::signatures::SigningKey;

let provider = OidcProvider::new(OidcProviderConfig {
    issuer: "https://sso.example.com".into(),        // 对外可见的根地址
    mount: "/oidc".into(),
    signing_key: SigningKey::generate_p256(),        // ES256 起步（P-256 已有）；RS256 随 RSA 原语补齐
    clients: vec![ClientReg {
        client_id: "web-app".into(),
        redirect_uris: vec!["https://app.example.com/callback".into()],
        secret: Some("client-secret".into()),        // 机密客户端才填
    }],
});
```

### 服务器用法

```rust
HttpServer::new("0.0.0.0:8080")?
    .configure(|ctx| ctx.use_oidc("/oidc", Arc::new(provider)))?
    .serve().await?;
```

业务 handler 里发起登录与处理回调（示例为形态示意，落实到管线 API 时微调）：

```rust
#[potato::http_get("/login")]
fn login(ctx: &PipeContext) -> HttpResponse {
    let (url, state, nonce) = ctx.oidc_authorize("web-app", "openid profile email");
    // state/nonce 存进用户会话，302 到 url
}

#[potato::http_get("/callback")]
async fn callback(req: HttpRequest) -> HttpResponse {
    // provider.exchange_code(code, &verifier).await? → tokens
    // tokens.id_token_claims()? 已验签并校验 iss/aud/exp/nonce，直接取用户身份
}
```

自动装配的端点族（第一期最小闭环）：

| 端点 | 作用 |
|---|---|
| `GET /oidc/authorize` | 授权入口（校验 client/redirect_uri，发授权码 302 回调；PKCE S256） |
| `POST /oidc/token` | code 换 token（id_token + access_token + refresh_token）；refresh_token 续期 |
| `GET /oidc/jwks.json` | 公钥集 JSON（kid + ES256/RS256 公钥） |
| `GET /oidc/userinfo` | access_token 换用户信息 |
| `GET /oidc/.well-known/openid-configuration` | 发现文档（issuer/端点表/alg 列表） |

余量（第一期不做，端点骨架留位）：revoke、introspection、设备码流、WebAuthn 成对（todo.md 第 17 条）。

### 请求形态

```
GET /oidc/authorize?response_type=code&client_id=web-app&redirect_uri=https%3A%2F%2Fapp.example.com%2Fcallback
    &scope=openid+profile+email&state=xyz&nonce=n-123&code_challenge=HASH&code_challenge_method=S256
→ 302 Location: https://app.example.com/callback?code=AUTH_CODE&state=xyz

POST /oidc/token   (form: grant_type=authorization_code & code=AUTH_CODE & redirect_uri=...
                    & client_id=web-app & code_verifier=PLAINTEXT_VERIFIER)
→ {"access_token":"...","token_type":"Bearer","expires_in":3600,
   "refresh_token":"...","id_token":"eyJhbGciOiJFUzI1NiJ9..."}

GET /oidc/.well-known/openid-configuration
→ {"issuer":"https://sso.example.com/oidc","authorization_endpoint":".../authorize",
   "token_endpoint":".../token","jwks_uri":".../jwks.json",
   "id_token_signing_alg_values_supported":["ES256","RS256"]}
```

### 实现要点

- id_token 签发扩展 `potato::jwt`：现有 HS256 之外补 ES256（复用 P-256）与 RS256（RSA 原语补齐后），header 带 kid。
- 密钥轮换：JWKS 多 key 并存，旧 key 保留一个验证窗口后下线。
- 授权码/state 短期存储：框架给 trait（参照 `TusStorage` 形态），内存实现默认自带，生产可换自家存储。
- 登录页/同意页本身不属于协议面：`authorize` 未登录时 302 到哪由使用者配回调，框架不管页面。

## 三、方案二：OAuth2/OIDC 客户端接入侧（规模小-中，建议中）

### 路线 B1：依赖 openidconnect + 自写 HTTP 适配器

需求场景：应用作为 client 接外部 IdP（Google/GitHub/企业 Keycloak 等），要全流程现成、长尾兼容上游养。

```rust
// Cargo.toml: openidconnect = { version = "4", default-features = false }
struct PotatoHttp(potato::client::Session);   // 实现 oauth2 的 AsyncHttpClient trait，
                                              // 把请求转到 client::Session（TLS 走 ClientTlsConfig）

let meta = discover_metadata(&PotatoHttp(sess), "https://accounts.google.com").await?;
let core = CoreClient::from_provider_metadata(meta, client_id, Some(client_secret))?;
let (url, csrf, nonce) = core.authorize_url(...).add_scope(...).set_pkce_challenge(...).url();
// 302 登录 → 回调 code
let token = core.exchange_code(code)?.set_pkce_verifier(verifier)
    .request_async(&PotatoHttp(sess)).await?;
let claims = token.extra_fields() / token.id_token()?.claims(&core.id_token_verifier(), &nonce)?;
```

- 优点：discovery/PKCE/刷新/id_token 验证全流程现成，上游活跃。
- 代价：依赖树新增 rsa 0.9/p384/serde-value 等纯 RustCrypto 面（**偏离 potato「crypto 走 aws-lc/ring 后端」方针**，但无 openssl）；API 泛型面厚；适配层要实现 oauth2 的 trait（约百行级）。

### 路线 B2：薄手写 `OidcClient`（推荐与 Provider 成对走这条）

需求场景：同上，但要控依赖、或主场景是接自家 Provider（先自举）。

```rust
let mut oidc = OidcClient::new("https://sso.example.com", "web-app", Some("client-secret"))?;
oidc.discover().await?;   // 拉 openid-configuration + jwks.json 缓存

let (url, state, verifier) = oidc.authorize_url("openid profile email", "https://app.example.com/callback");
// 302 用户去登录，回调带回 code + state（先对上 state 防重放）

let tokens = oidc.exchange(code, &verifier).await?;      // 内部走 client::Session
let claims: OidcClaims = tokens.id_token_claims()?;      // 已验签（JWKS 按 kid 选 key）
                                                         // + iss/aud/exp/nonce 校验

let fresh = oidc.refresh(&tokens.refresh_token).await?;  // 过期续期
```

- 优点：零新增依赖；crypto 全走自家后端原语；与 Provider 共享 JWKS/RS256 原语——**Provider 落地即客户端的天然测试对端**（自举闭环）；API 与 potato 口味一致（`client::Session` 直连）。
- 代价：规范边角（混合 flow、非常见算法）自己扛——但授权码+PKCE+refresh+RS256/ES256 验签这个最小闭环就是绝大多数 IdP 的实际交集。

### 对比

| 维度 | B1 openidconnect | B2 薄手写 |
|---|---|---|
| 依赖树 | 新增 20+ 纯 Rust 面且偏离后端统一方针 | 零新增 |
| 流程覆盖 | 全流程现成、长尾兼容 | 最小闭环按需自养 |
| 与 Provider 成对 | 无共享 | 共享 RS256/JWKS 原语，自举互测 |
| HTTP 栈 | 适配层接 Session（默认 reqwest 须关） | 直接 Session |
| 规模 | 小-中 | 中 |

## 四、实施顺序建议

1. **RSA RS256 原语**（signatures/crypto 补签名+验签，aws-lc/ring 双后端）——两侧共同前置。
2. **方案一 Provider**（建议高：potato 做应用框架的自然延伸；ES256 起步可先行，RS256 原语到位后加进 alg 列表）。
3. **方案二 B2 客户端**——拿自家 Provider 当测试对端自举闭环，再接外部 IdP 验证。
4. B1 视外部 IdP 多家接入/长尾需求再立项。

## 五、坑与注意点

- openidconnect 必须 `default-features = false`（默认拉 reqwest 0.12，与 Session 重复栈）。
- RS256 的 JWKS n/e 是 base64url **无 padding**（与自家 jwt 的 URL_SAFE_NO_PAD 同形）。
- id_token 验签顺序：kid 选 key → 验签 → iss/aud/exp/nonce → （可选）at_hash。
- PKCE：verifier 43~128 字符、challenge=S256(verifier)——sha256 已有，纯拼装。
- state/nonce 的会话存储归 handler（框架只给积木）；授权码短期存储走 trait（TusStorage 形态）。
- redirect_uri 精确匹配（不做前缀匹配，防开放重定向）。
- lite/no_std 面：整个家族 feature 门控（建议 `oidc = ["std"]`），lite 不适用。
- 测试端口沿用 <32768 惯例；Provider 端到端测试用 B2 客户端互为对端。
