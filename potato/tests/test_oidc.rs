#![cfg(all(feature = "std", feature = "oidc"))]
//! OIDC Provider 发行侧端到端测试：起真实 HttpServer（每次测试向系统
//! 申请 :0 空闲端口，**不用固定基址**），经 potato HTTP 客户端（Session）
//! 走完整授权码流。覆盖：discovery 形态与 URL、jwks.json 单 EC key 带
//! kid、authorize 302 全流程（code+state）、未注册 client/redirect_uri
//! 400（不重定向）、response_type 错误重定向带 error、Basic 鉴权 token
//! 交换全套、id_token 三段且 header 带 kid + JWKS 验签闭环、code 重放
//! 400、PKCE 错 verifier 400（对 verifier 200）、userinfo Bearer 取
//! {sub:"user"} + profile 合并、refresh 轮换（旧失效新可用）、login 回调
//! Redirect 分支、public client 免密换 token、挂载外路径透传。

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};

use potato::client::Session;
use potato::jwt::{decode as jwt_decode, JwtValidation};
use potato::oidc::{
    jwk_to_verify_key, pkce_s256_challenge, LoginDecision, OidcProvider, SigningKey,
};
use potato::utils::string::StringExt;
use potato::{Headers, HttpMethod, HttpServer};
use tokio::time::sleep;

/// 测试服务器夹具：基地址 + 签发密钥 kid。
struct Fixture {
    base: String,
    kid: String,
}

/// 自定义 login 回调形态（显式 HRTB 别名，绕开 async fn 形参上
/// impl Fn(&T) 的高阶生命周期推断限制）。
type LoginBox = Box<dyn Fn(&potato::oidc::AuthorizeParams) -> LoginDecision + Send + Sync>;

impl Fixture {
    fn authorize_url(&self, query: &str) -> String {
        format!("{}/oidc/authorize?{}", self.base, query)
    }
}

/// 向系统申请 :0 空闲端口（申请后即释放，HttpServer 随后绑定该端口；
/// 不与既有测试的固定端口段竞争）。
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

/// 启动挂载 OIDC provider 的测试服务器（默认 login 单用户闭环 +
/// profile 回调 + web-app / public-app 两个客户端）。
async fn start_server() -> Fixture {
    start_server_with_login(None).await
}

/// 可注入自定义 login 回调的启动器。
async fn start_server_with_login(login: Option<LoginBox>) -> Fixture {
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let key = SigningKey::generate_p256();
    let kid = key.kid().to_string();
    let mut builder =
        OidcProvider::new("/oidc", base.clone(), key)
            .client("web-app", [format!("{base}/cb")], Some("client-secret"))
            .client("public-app", [format!("{base}/cb-public")], None::<String>)
            .profile(|sub| json!({ "name": format!("User {sub}") }));
    if let Some(login) = login {
        builder = builder.login(move |params| login(params));
    }
    let provider = Arc::new(builder);
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    let mounted = provider.clone();
    server
        .configure(move |ctx| ctx.use_oidc("/oidc", mounted.clone()))
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Fixture { base, kid }
}

/// 发 GET（Session 默认不跟随重定向，302 原样返回）。
async fn http_get(url: &str) -> anyhow::Result<potato::HttpResponse> {
    let mut session = Session::new();
    session.get(url, vec![]).await
}

/// 发 POST form（自动带 form Content-Type；extra_headers 追加认证头）。
async fn http_post_form(
    url: &str,
    form: &str,
    extra_headers: Vec<Headers>,
) -> anyhow::Result<potato::HttpResponse> {
    let mut session = Session::new();
    let mut headers = vec![Headers::Content_Type(
        "application/x-www-form-urlencoded".into(),
    )];
    headers.extend(extra_headers);
    session.post(url, form.as_bytes().to_vec(), headers).await
}

/// Basic 鉴权头（标准 base64 的 `id:secret`）。
fn basic_auth(id: &str, secret: &str) -> Headers {
    Headers::Authorization(format!("Basic {}", STANDARD.encode(format!("{id}:{secret}"))))
}

/// Bearer 鉴权头。
fn bearer_auth(token: &str) -> Headers {
    Headers::Authorization(format!("Bearer {token}"))
}

/// 解析 query 串为键值对（%XX/+ 解码）。
fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.url_decode(), v.url_decode())
        })
        .collect()
}

/// 从 302 的 Location 提取 query 键值对。
fn location_query(location: &str) -> Vec<(String, String)> {
    let query = location.split_once('?').map(|(_, q)| q).unwrap_or("");
    parse_query(query)
}

/// 读取响应体为 JSON。
async fn body_json(res: &mut potato::HttpResponse) -> Value {
    serde_json::from_slice(res.body.data().await).expect("json body")
}

/// 走完 authorize 拿 code（默认 login 单用户闭环）。
async fn obtain_code(fx: &Fixture, scope: &str, state: &str) -> anyhow::Result<String> {
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}&scope={}&state={}",
        format!("{}/cb", fx.base).url_encode(),
        scope.url_encode(),
        state.url_encode(),
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302, "authorize must redirect");
    let location = res.get_header("Location").expect("Location header").to_string();
    assert!(location.starts_with(&format!("{}/cb?", fx.base)), "callback url: {location}");
    let pairs = location_query(&location);
    let code = pairs
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code in callback");
    let got_state = pairs
        .iter()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.clone())
        .expect("state in callback");
    assert_eq!(got_state, state);
    Ok(code)
}

/// Basic 鉴权 code 换 token。
async fn exchange_code(fx: &Fixture, code: &str) -> anyhow::Result<(u16, Value)> {
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    let status = res.http_code;
    let body = body_json(&mut res).await;
    Ok((status, body))
}

// ===== discovery =====

#[tokio::test]
async fn discovery_shape_and_urls() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut res = http_get(&format!("{}/oidc/.well-known/openid-configuration", fx.base)).await?;
    assert_eq!(res.http_code, 200);
    // 跨域可达
    assert_eq!(res.get_header("Access-Control-Allow-Origin"), Some("*"));
    let meta = body_json(&mut res).await;
    assert_eq!(meta["issuer"], fx.base);
    assert_eq!(meta["authorization_endpoint"], format!("{}/oidc/authorize", fx.base));
    assert_eq!(meta["token_endpoint"], format!("{}/oidc/token", fx.base));
    assert_eq!(meta["jwks_uri"], format!("{}/oidc/jwks.json", fx.base));
    assert_eq!(meta["userinfo_endpoint"], format!("{}/oidc/userinfo", fx.base));
    assert_eq!(meta["response_types_supported"], json!(["code"]));
    assert_eq!(
        meta["grant_types_supported"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(meta["subject_types_supported"], json!(["public"]));
    assert_eq!(meta["id_token_signing_alg_values_supported"], json!(["ES256"]));
    assert_eq!(
        meta["scopes_supported"],
        json!(["openid", "profile", "email", "offline_access"])
    );
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        meta["token_endpoint_auth_methods_supported"],
        json!(["client_secret_basic", "client_secret_post"])
    );
    Ok(())
}

// ===== jwks =====

#[tokio::test]
async fn jwks_single_ec_key_with_kid() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut res = http_get(&format!("{}/oidc/jwks.json", fx.base)).await?;
    assert_eq!(res.http_code, 200);
    let jwks = body_json(&mut res).await;
    let keys = jwks["keys"].as_array().expect("keys array");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["kty"], "EC");
    assert_eq!(keys[0]["crv"], "P-256");
    assert_eq!(keys[0]["alg"], "ES256");
    assert_eq!(keys[0]["use"], "sig");
    assert_eq!(keys[0]["kid"], fx.kid);
    // x/y 定宽 32 字节 b64url
    assert_eq!(URL_SAFE_NO_PAD.decode(keys[0]["x"].as_str().unwrap())?.len(), 32);
    assert_eq!(URL_SAFE_NO_PAD.decode(keys[0]["y"].as_str().unwrap())?.len(), 32);
    Ok(())
}

// ===== authorize =====

#[tokio::test]
async fn authorize_full_flow_redirects_with_code_and_state() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid profile", "st-123").await?;
    assert!(!code.is_empty());
    // 授权码形态：32 字节 b64url
    assert_eq!(URL_SAFE_NO_PAD.decode(&code)?.len(), 32);
    Ok(())
}

#[tokio::test]
async fn authorize_unregistered_redirect_uri_and_unknown_client_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    // 未注册 redirect_uri：400 JSON（绝不允许 302，防开放重定向）
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}",
        "https://evil.example.com/cb".url_encode()
    );
    let mut res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 400);
    assert_eq!(res.get_header("Location"), None, "must not redirect");
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_request");
    // 未知 client：400 JSON
    let query = format!(
        "response_type=code&client_id=nope&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    let mut res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 400);
    assert_eq!(res.get_header("Location"), None);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_request");
    // 缺 redirect_uri：400 JSON
    let res = http_get(&fx.authorize_url("response_type=code&client_id=web-app")).await?;
    assert_eq!(res.http_code, 400);
    Ok(())
}

#[tokio::test]
async fn authorize_wrong_response_type_redirects_with_error() -> anyhow::Result<()> {
    let fx = start_server().await;
    let query = format!(
        "response_type=token&client_id=web-app&redirect_uri={}&state=xyz",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302);
    let location = res.get_header("Location").expect("Location header").to_string();
    assert!(location.starts_with(&format!("{}/cb?", fx.base)));
    let pairs = location_query(&location);
    let get = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(get("error"), Some("unsupported_response_type"));
    assert!(get("error_description").is_some());
    assert_eq!(get("state"), Some("xyz"));
    assert_eq!(get("code"), None);
    Ok(())
}

#[tokio::test]
async fn authorize_pkce_plain_method_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    // 有 challenge 但 method 非 S256（含缺省 plain 语义）：302 带 error
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}&code_challenge=abc&code_challenge_method=plain",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302);
    let pairs = location_query(res.get_header("Location").expect("Location"));
    let error = pairs.iter().find(|(k, _)| k == "error").map(|(_, v)| v.as_str());
    assert_eq!(error, Some("invalid_request"));
    Ok(())
}

#[tokio::test]
async fn authorize_login_redirect_callback_branch() -> anyhow::Result<()> {
    let fx = start_server_with_login(Some(Box::new(|_params: &potato::oidc::AuthorizeParams| {
        LoginDecision::Redirect("https://sso.example.com/login?next=oidc".into())
    })))
    .await;
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302);
    let location = res.get_header("Location").expect("Location header");
    assert_eq!(location, "https://sso.example.com/login?next=oidc");
    Ok(())
}

// ===== token 交换 =====

#[tokio::test]
async fn token_exchange_with_basic_auth_full_set_and_id_token_shape() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid profile", "st-tok").await?;
    let (status, body) = exchange_code(&fx, &code).await?;
    assert_eq!(status, 200);
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 3600);
    assert_eq!(body["scope"], "openid profile");
    // 三件套形态齐全
    let access = body["access_token"].as_str().expect("access_token");
    let id_token = body["id_token"].as_str().expect("id_token");
    let refresh = body["refresh_token"].as_str().expect("refresh_token");
    assert_eq!(access.split('.').count(), 3);
    assert_eq!(id_token.split('.').count(), 3);
    assert_eq!(URL_SAFE_NO_PAD.decode(refresh)?.len(), 48);
    // access header 带 kid（ES256）
    let header_b64 = access.split('.').next().unwrap();
    let header: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header_b64)?)?;
    assert_eq!(header["alg"], "ES256");
    assert_eq!(header["typ"], "JWT");
    assert_eq!(header["kid"], fx.kid);
    // id_token claims：iss/sub/aud + nonce 缺省不带（authorize 未带 nonce）
    let payload_b64 = id_token.split('.').nth(1).unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64)?)?;
    assert_eq!(claims["iss"], fx.base);
    assert_eq!(claims["sub"], "user");
    assert_eq!(claims["aud"], "web-app");
    assert!(claims.get("exp").is_some());
    assert!(claims.get("nonce").is_none());
    Ok(())
}

#[tokio::test]
async fn token_replay_of_code_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid", "st-replay").await?;
    let (status1, _) = exchange_code(&fx, &code).await?;
    assert_eq!(status1, 200);
    // 授权码一次性消费：重放 400 invalid_grant
    let (status2, body) = exchange_code(&fx, &code).await?;
    assert_eq!(status2, 400);
    assert_eq!(body["error"], "invalid_grant");
    Ok(())
}

#[tokio::test]
async fn token_wrong_client_credentials_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid", "st-badsecret").await?;
    // 错 secret：400 invalid_client
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "wrong-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_client");
    // 无任何鉴权头：400 invalid_client
    let mut res = http_post_form(&format!("{}/oidc/token", fx.base), &form, vec![]).await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_client");
    Ok(())
}

#[tokio::test]
async fn token_unknown_grant_type_and_missing_code_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    // 未知 grant_type
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        "grant_type=password&username=u&password=p",
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "unsupported_grant_type");
    // 缺 code
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        "grant_type=authorization_code",
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_request");
    Ok(())
}

#[tokio::test]
async fn token_public_client_no_secret_exchanges() -> anyhow::Result<()> {
    let fx = start_server().await;
    // public client（无 secret）authorize
    let query = format!(
        "response_type=code&client_id=public-app&redirect_uri={}",
        format!("{}/cb-public", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302);
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");
    // form 形态客户端鉴权（client_id 无 secret 字段）即可换 token
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}&client_id=public-app",
        format!("{}/cb-public", fx.base).url_encode()
    );
    let mut res = http_post_form(&format!("{}/oidc/token", fx.base), &form, vec![]).await?;
    assert_eq!(res.http_code, 200);
    let body = body_json(&mut res).await;
    assert!(body["access_token"].is_string());
    Ok(())
}

// ===== PKCE =====

#[tokio::test]
async fn token_pkce_wrong_verifier_rejected_right_verifier_passes() -> anyhow::Result<()> {
    let fx = start_server().await;
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = pkce_s256_challenge(verifier);
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}&code_challenge={}&code_challenge_method=S256",
        format!("{}/cb", fx.base).url_encode(),
        challenge.url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    assert_eq!(res.http_code, 302);
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");

    // 错 verifier：400 invalid_grant
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}&code_verifier=wrong-verifier-wrong-verifier-wrong",
        format!("{}/cb", fx.base).url_encode()
    );
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_grant");

    // 错 verifier 已消费掉授权码（一次性），重新走一遍 authorize
    let res = http_get(&fx.authorize_url(&query)).await?;
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");
    // 缺 verifier：400（签发时带了 challenge）
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);

    // 对 verifier：200
    let res = http_get(&fx.authorize_url(&query)).await?;
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}&code_verifier={}",
        format!("{}/cb", fx.base).url_encode(),
        verifier.url_encode()
    );
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 200);
    let body = body_json(&mut res).await;
    assert!(body["access_token"].is_string());
    Ok(())
}

// ===== nonce 透传 =====

#[tokio::test]
async fn token_nonce_lands_in_id_token() -> anyhow::Result<()> {
    let fx = start_server().await;
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}&nonce=n-abc-123",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");
    let (status, body) = exchange_code(&fx, &code).await?;
    assert_eq!(status, 200);
    let id_token = body["id_token"].as_str().unwrap();
    let payload_b64 = id_token.split('.').nth(1).unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64)?)?;
    assert_eq!(claims["nonce"], "n-abc-123");
    Ok(())
}

// ===== userinfo =====

#[tokio::test]
async fn userinfo_bearer_returns_sub_and_profile_merge() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid profile", "st-ui").await?;
    let (_, body) = exchange_code(&fx, &code).await?;
    let access = body["access_token"].as_str().unwrap();
    let mut res = http_get_with_headers(
        &format!("{}/oidc/userinfo", fx.base),
        vec![bearer_auth(access)],
    )
    .await?;
    assert_eq!(res.http_code, 200);
    let userinfo = body_json(&mut res).await;
    assert_eq!(userinfo["sub"], "user");
    // profile 回调扩展 claims 合并
    assert_eq!(userinfo["name"], "User user");
    // 无 token：401
    let res = http_get(&format!("{}/oidc/userinfo", fx.base)).await?;
    assert_eq!(res.http_code, 401);
    // 垃圾 token：401
    let res = http_get_with_headers(
        &format!("{}/oidc/userinfo", fx.base),
        vec![bearer_auth("garbage.token.value")],
    )
    .await?;
    assert_eq!(res.http_code, 401);
    Ok(())
}

/// 发 GET 带自定义头。
async fn http_get_with_headers(
    url: &str,
    headers: Vec<Headers>,
) -> anyhow::Result<potato::HttpResponse> {
    let mut session = Session::new();
    session.get(url, headers).await
}

// ===== refresh 轮换 =====

#[tokio::test]
async fn refresh_rotation_invalidates_old_and_issues_new_tokens() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid offline_access", "st-rot").await?;
    let (_, body) = exchange_code(&fx, &code).await?;
    let old_refresh = body["refresh_token"].as_str().unwrap().to_string();
    let old_access = body["access_token"].as_str().unwrap().to_string();

    // 旧 access_token 在 userinfo 仍可用
    let res = http_get_with_headers(
        &format!("{}/oidc/userinfo", fx.base),
        vec![bearer_auth(&old_access)],
    )
    .await?;
    assert_eq!(res.http_code, 200);

    // refresh 轮换
    let form = format!("grant_type=refresh_token&refresh_token={old_refresh}");
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 200);
    let rotated = body_json(&mut res).await;
    let new_refresh = rotated["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(new_refresh, old_refresh, "rotation must issue a fresh token");
    assert!(rotated["access_token"].is_string());
    assert!(rotated["id_token"].is_string());
    // 轮换签发的 id_token 不带 nonce（本流无 nonce，等价形态）
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(
        rotated["id_token"].as_str().unwrap().split('.').nth(1).unwrap(),
    )?)?;
    assert_eq!(claims["sub"], "user");

    // 旧 refresh 已失效：重放 400
    let form = format!("grant_type=refresh_token&refresh_token={old_refresh}");
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 400);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "invalid_grant");

    // 新 refresh 可继续轮换（链接式续期）
    let form = format!("grant_type=refresh_token&refresh_token={new_refresh}");
    let mut res = http_post_form(
        &format!("{}/oidc/token", fx.base),
        &form,
        vec![basic_auth("web-app", "client-secret")],
    )
    .await?;
    assert_eq!(res.http_code, 200);
    let body = body_json(&mut res).await;
    assert_ne!(body["refresh_token"].as_str().unwrap(), new_refresh);
    Ok(())
}

// ===== 发行侧自证闭环：JWKS → 验证密钥 → id_token 验签 =====

#[tokio::test]
async fn id_token_verifies_via_published_jwks() -> anyhow::Result<()> {
    let fx = start_server().await;
    let query = format!(
        "response_type=code&client_id=web-app&redirect_uri={}&scope=openid&nonce=n-verify",
        format!("{}/cb", fx.base).url_encode()
    );
    let res = http_get(&fx.authorize_url(&query)).await?;
    let code = location_query(res.get_header("Location").expect("Location"))
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.clone())
        .expect("code");
    let (_, body) = exchange_code(&fx, &code).await?;
    let id_token = body["id_token"].as_str().unwrap().to_string();

    // 客户端侧路径：拉 jwks.json → 按 kid 选 key → jwk_to_verify_key → 验签
    let mut res = http_get(&format!("{}/oidc/jwks.json", fx.base)).await?;
    let jwks = body_json(&mut res).await;
    let jwk = jwks["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["kid"] == fx.kid)
        .expect("kid match")
        .clone();
    let verify_key = jwk_to_verify_key(&jwk).expect("to verify key");
    let claims: Value = jwt_decode(&verify_key, &id_token, &JwtValidation::new())
        .expect("id_token must verify");
    assert_eq!(claims["iss"], fx.base);
    assert_eq!(claims["sub"], "user");
    assert_eq!(claims["aud"], "web-app");
    assert_eq!(claims["nonce"], "n-verify");
    // access_token 同样可验签
    let access = body["access_token"].as_str().unwrap();
    let access_claims: Value =
        jwt_decode(&verify_key, access, &JwtValidation::new()).expect("access must verify");
    assert_eq!(access_claims["scope"], "openid");
    Ok(())
}

// ===== 挂载边界 =====

#[tokio::test]
async fn mount_prefix_boundaries() -> anyhow::Result<()> {
    let fx = start_server().await;
    // 挂载根：404 JSON（已知端点之外的子路径）
    let mut res = http_get(&format!("{}/oidc", fx.base)).await?;
    assert_eq!(res.http_code, 404);
    let body = body_json(&mut res).await;
    assert_eq!(body["error"], "not_found");
    // 未知子路径：404 JSON
    let res = http_get(&format!("{}/oidc/whatever", fx.base)).await?;
    assert_eq!(res.http_code, 404);
    // 挂载外路径：不接管（此处回落到无路由的默认响应，绝不落到 oidc 处理）
    let res = http_get(&format!("{}/other", fx.base)).await?;
    assert_ne!(res.http_code, 302);
    // 已知子路径错误方法：405 JSON
    let res = http_post_form(&format!("{}/oidc/authorize", fx.base), "a=b", vec![]).await?;
    assert_eq!(res.http_code, 405);
    Ok(())
}

// ===== 表单原始解析兜底（form 体非框架解析路径） =====

#[tokio::test]
async fn token_accepts_urlencoded_body_direct() -> anyhow::Result<()> {
    let fx = start_server().await;
    let code = obtain_code(&fx, "openid", "st-form").await?;
    // 用 new_request 手工构造：不带 form Content-Type 时 provider 仍按
    // 原始体解析（客户端鉴权走 Basic 头）
    let mut session = Session::new();
    let mut req = session
        .new_request(HttpMethod::POST, &format!("{}/oidc/token", fx.base))
        .await?;
    let form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={}",
        format!("{}/cb", fx.base).url_encode()
    );
    req.body = form.into_bytes().into();
    req.apply_header(Headers::Authorization(format!(
        "Basic {}",
        STANDARD.encode("web-app:client-secret")
    )));
    let mut res = session.do_request(req).await?;
    assert_eq!(res.http_code, 200);
    let body = body_json(&mut res).await;
    assert!(body["access_token"].is_string());
    Ok(())
}

// ===== discovery 根别名 =====

#[tokio::test]
async fn discovery_root_alias_serves_same_document() -> anyhow::Result<()> {
    let fx = start_server().await;
    // 根别名：接入侧只持 issuer 根，按规范拼 `{issuer}/.well-known/
    // openid-configuration` 拉取，200 且 issuer 字段正确
    let mut res = http_get(&format!("{}/.well-known/openid-configuration", fx.base)).await?;
    assert_eq!(res.http_code, 200);
    let root_meta = body_json(&mut res).await;
    assert_eq!(root_meta["issuer"], fx.base);
    assert_eq!(
        root_meta["authorization_endpoint"],
        format!("{}/oidc/authorize", fx.base)
    );
    assert_eq!(root_meta["token_endpoint"], format!("{}/oidc/token", fx.base));
    // 挂载路径下端点照常，且与根别名返回完全一致的文档
    let mut res = http_get(&format!("{}/oidc/.well-known/openid-configuration", fx.base)).await?;
    assert_eq!(res.http_code, 200);
    let mounted_meta = body_json(&mut res).await;
    assert_eq!(mounted_meta, root_meta);
    Ok(())
}
