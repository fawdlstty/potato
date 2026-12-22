#![cfg(all(feature = "std", feature = "oidc"))]
//! OIDC 接入侧（OidcClient）↔ Provider 发行侧端到端测试：起真实
//! HttpServer（每次测试向系统申请 :0 空闲端口，**不用固定基址**），跑
//! `potato::oidc::OidcClient` 完整授权码流。覆盖：全闭环（discover 命中
//! 发行侧 discovery 根别名 → authorize_url PKCE/state/nonce → Session 关
//! 重定向 GET authorize → 302 解 code+state 先比对 → exchange →
//! id_token_claims 验签 + iss/sub/aud/nonce → refresh 轮换续期 → 旧
//! refresh 重放失败）、RS256 变体（RFC 7520 §4.1 固定 PKCS#8）、public
//! client 免密换 token、反例（篡改 id_token payload 验签拒绝、aud 数组
//! 形态放行、iss 换别家拒绝、错 verifier 时 Provider 400 映射 anyhow 错）。
//!
//! fixture 用固定签名密钥（openssl 一次性生成 / RFC 7520 官方向量，与
//! crypto.rs / jwks.rs 测试同源，**不运行时生成**），反例测试据此重签
//! 篡改令牌（同 kid 同密钥，精准命中 iss / 验签单一校验点）。

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};

use potato::client::Session;
use potato::crypto::P256SigningKey;
use potato::jwt::{encode as jwt_encode, JwtSignKey};
use potato::oidc::{OidcClient, OidcProvider, SigningKey};
use potato::utils::string::StringExt;
use potato::HttpServer;
use tokio::time::sleep;

// ===== 固定测试向量（与 crypto.rs / jwks.rs 测试同源，勿运行时生成） =====

/// 十六进制字符串 → 字节（测试向量载体形态；输入恒为偶数长度）。
fn hex(s: &str) -> Vec<u8> {
    s.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).expect("utf8"), 16).expect("hex"))
        .collect()
}

/// openssl 一次性生成的 P-256 固定向量 PKCS#8。
const EC_PKCS8: &str = "308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b02010104204a54456804dc18b47ea7bdbf2e3bdc1397ee059ee6b137f0704ff4458bc79be2a144034200047b178277569af30d3f0ff1008e5cd90e9b9cbe7bf5d63e465b717fca60a8614f1f7c6fcf0c9dc804d150e865c659e9dc3c89456e78a29a25db89b36a3a26fd85";

// RFC 7520 §4.1（RS256）官方 JWK 私钥全分量（n/e/d/p/q/dp/dq/qi）。
const RS_N: &str = "9f810fb4038273d02591e4073f31d2b6001b82cedb4d92f050165d47cfcab8a3c41cb778ac7553793f8ef975768d1a2374d8712564c3bcd77b9ea434544899407cff0099920a931a24c4414852ab29bdb0a95c0653f36c60e60bf90b6258dda56f37047ba5c2d1d029af9c9d40bac7aa41c78a0dd1068add699e808fea011ea1441d8a4f7bb4e97be39f55f1ddd44e9c4ba335159703d4d34b603e65147a4f23d6d3c0996c75edee846a82d190ae10783c961cf0387aed2106d2d0555b6fd937fad5535387e0ff72ffbe78941402b0b822ea2a74b6058c1dabf9b34a76cb63b87faa2c6847b8e2837fff91186e6b1c14911cf989a89092a81ce601ddacd3f9cf";
const RS_E: &str = "010001";
const RS_D: &str = "6d6502f41f84151228f24a467e1d19bb218fbcc34abd858db41fe29221fd936d1e4fe3b5abf23bf1e8999295f15d0d144c4b362ec3514bef2e25bbd0f80d62ae4c0c48c90ad49dd74c681dae10a4bbd81195d63bb0d03f00a64687e43aeb5ff8dab20d2d109ef16fa7677e2e8bfa8e7e42e72bd4160c3aa9688b00f9b33059648316ed8c5016309074cc1332d81aa39ed389e8a9eab5844c414c704e05d90c5e2b85854ab5054ea5f83a84896c6a83cdac5edda1f8b3274f7d38e80398268462a33ef9b525107c60ac8564c19cfe6e0e3775f242a1cafd3b9617d225dacf74ce4f972976d61b057f82ff9870aea056aeee076c3df1cfc718d539c3a906b433c1";
const RS_P: &str = "dd297183f0f04d725c6fad3de51a17ca0402019e519c0bd9967a35ca11ed9d47b1fdfa7b019ffd9d168eec75fff9215f1907aeb5aa364c38c301653856ea64f2bc3d251d00cd9d0dd9fbee2009abfd60ac986a5e36a4277afd53ec8c84b2787c50cb7e9f909a7e1922933844b2b9a7747e8bc4eaef44996c3e9e99bfc6d4ab49";
const RS_Q: &str = "b8a136761f9c4dfe84445e24e1efe3cbbf067cf61421a532a12489b81ce9dc2b9b937382aacea0ad3f1b47f72ed039b5319c169ad76a0f223de47ad47aadcc3f5e6f30c38df251d3799bb69662afc2a5bb6a757953384cd6267bcf8c8c92e530156a01bf263cf7c117bd10fe85da91c47952a80675f76cc1de9545274b3ba457";
const RS_DP: &str = "07c3d5bd792f26b8f62fe19843bbf7cbdafa2b0e60f526a15c1c2c594ce9d7d4d596023e615f39ab53486f5af142d0fe22c5d7477f936a77afb913d1b7938139d88c190a7ca5bb76ea096361f294fc4f719fe4542c7cf4f9e77d13d8172ca0f85469e0a73f8f7d0feadbda64e71587a09a74d3d41fd47bc2862c515f9f5e8629";
const RS_DQ: &str = "08b0e60c676e87295cf68eebf38ac45159fba7343a3c5f3763e881671e4d4fe4e99ce64a175a44ac031578acc5125e350e51c7aaa04b48cd16d6c3856f04f16166439bab08ea88398936f0406202de09c929b8bfee4fef260187c07c603da5f63e7bcffb3c84903111b9ffabcb873f675d42abd02a0b6c9e2fa91d293d5c605f";
const RS_QI: &str = "dcf8aabd740dd33c0c784fac06f6608b6f3d5cff57090177556a8fccc2a7220429eff4ee828ebe35904a090b0c7f71da1060634d526cfe370af3e4d15ef68a7beed931a423f157c175892cb1bbb434a0c386327e1ad8ac79a0d55adedd707d1c7f0c601541e9421ec5a02ae3149ea1e99129305eb19ae8ece2a3293f3f1a688e";

/// DER 长度八位组（测试侧拼 PKCS#8 用）。
fn der_len_octets(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else {
        let be = (len as u64).to_be_bytes();
        let first = be.iter().position(|&b| b != 0).expect("len > 0");
        let mut out = Vec::with_capacity(1 + (8 - first));
        out.push(0x80 | (8 - first) as u8);
        out.extend_from_slice(&be[first..]);
        out
    }
}

/// DER SEQUENCE（测试侧拼 PKCS#8 用）。
fn der_sequence(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut out = vec![0x30u8];
    out.extend_from_slice(&der_len_octets(total));
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

/// DER INTEGER（测试侧拼 PKCS#8 用；首位 ≥0x80 补 0x00 前导）。
fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let stripped = &bytes[first..];
    if stripped.is_empty() {
        return vec![0x02, 0x01, 0x00];
    }
    let mut out = vec![0x02u8];
    let content_len = stripped.len() + usize::from(stripped[0] & 0x80 != 0);
    out.extend_from_slice(&der_len_octets(content_len));
    if stripped[0] & 0x80 != 0 {
        out.push(0x00);
    }
    out.extend_from_slice(stripped);
    out
}

/// RFC 7520 §4.1 JWK 私钥分量 → PKCS#8 v1 DER（`SEQUENCE { 0,
/// rsaEncryption OID + NULL, OCTET STRING { RSAPrivateKey } }`）。
fn rs_pkcs8_from_rfc7520_components() -> Vec<u8> {
    const RSA_ALG_ID: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let rsa_private_key = der_sequence(&[
        &der_integer(&[0]),
        &der_integer(&hex(RS_N)),
        &der_integer(&hex(RS_E)),
        &der_integer(&hex(RS_D)),
        &der_integer(&hex(RS_P)),
        &der_integer(&hex(RS_Q)),
        &der_integer(&hex(RS_DP)),
        &der_integer(&hex(RS_DQ)),
        &der_integer(&hex(RS_QI)),
    ]);
    let mut fields = der_integer(&[0]);
    fields.extend_from_slice(RSA_ALG_ID);
    let mut octets = vec![0x04u8];
    octets.extend_from_slice(&der_len_octets(rsa_private_key.len()));
    octets.extend_from_slice(&rsa_private_key);
    der_sequence(&[&fields, &octets])
}

// ===== 服务器夹具 =====

struct Fixture {
    base: String,
}

/// 向系统申请 :0 空闲端口（申请后即释放，HttpServer 随后绑定该端口）。
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

/// 启动挂载 OIDC provider 的测试服务器（固定 EC 密钥 kid=`ec-fixed-1`，
/// 默认 login 单用户闭环 + profile 回调 + web-app / public-app 两个客户端）。
async fn start_server() -> Fixture {
    let key = SigningKey::from_pkcs8_p256(&hex(EC_PKCS8), "ec-fixed-1").expect("ec signing key");
    start_server_with_key(key).await
}

/// RS256 变体启动器（RFC 7520 §4.1 固定私钥，kid=`rs-fixed-1`）。
async fn start_server_rs256() -> Fixture {
    let key =
        SigningKey::from_pkcs8_rs256(&rs_pkcs8_from_rfc7520_components(), "rs-fixed-1")
            .expect("rsa signing key");
    start_server_with_key(key).await
}

async fn start_server_with_key(key: SigningKey) -> Fixture {
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let provider = Arc::new(
        OidcProvider::new("/oidc", base.clone(), key)
            .client("web-app", [format!("{base}/cb")], Some("client-secret"))
            .client("public-app", [format!("{base}/cb-public")], None::<String>)
            .profile(|sub| json!({ "name": format!("User {sub}") })),
    );
    let mut server = HttpServer::new(format!("127.0.0.1:{port}"));
    let mounted = provider.clone();
    server
        .configure(move |ctx| ctx.use_oidc("/oidc", mounted.clone()))
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    sleep(Duration::from_millis(300)).await;
    Fixture { base }
}

// ===== 授权码提取助手 =====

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

/// 用独立 Session（默认不跟随重定向）GET authorize URL，302 Location 解出
/// code；**先断言回调带回的 state 与 authorize_url 返回值一致**（防 CSRF）。
async fn authorize_and_extract_code(url: &str, expected_state: &str) -> anyhow::Result<String> {
    let mut session = Session::new();
    let res = session.get(url, vec![]).await?;
    assert_eq!(res.http_code, 302, "authorize must redirect");
    let location = res.get_header("Location").expect("Location header").to_string();
    let pairs = location_query(&location);
    let find = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        find("state").as_deref(),
        Some(expected_state),
        "callback state must match authorize_url return value"
    );
    Ok(find("code").expect("code in callback"))
}

/// 一步到位：discover → authorize_url → 302 解 code（全流程公共前缀）。
async fn discover_authorize_and_extract_code(
    oidc: &mut OidcClient,
    client_redirect: &str,
    scope: &str,
) -> anyhow::Result<(String, String)> {
    oidc.discover().await?;
    let (url, state, verifier) = oidc.authorize_url(scope, client_redirect);
    let code = authorize_and_extract_code(&url, &state).await?;
    Ok((code, verifier))
}

// ===== 全闭环（ES256 + secret client） =====

#[tokio::test]
async fn full_authorization_code_flow_with_pkce_refresh_and_rotation() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut oidc = OidcClient::new(&fx.base, "web-app", Some("client-secret"))?;
    // discover 命中发行侧根别名（OidcClient 拼 `{issuer}/.well-known/...`，
    // provider 挂载在 /oidc 下），顺带验证根别名补丁
    let redirect = format!("{}/cb", fx.base);
    let (code, verifier) =
        discover_authorize_and_extract_code(&mut oidc, &redirect, "openid profile email")
            .await?;

    // exchange：code 换 token（Basic 鉴权）
    let tokens = oidc.exchange(&code, &verifier).await?;
    assert_eq!(tokens.token_type, "Bearer");
    assert_eq!(tokens.expires_in, 3600);
    assert_eq!(tokens.scope, "openid profile email");
    assert!(!tokens.access_token.is_empty());
    assert!(!tokens.refresh_token.is_empty());
    assert!(tokens.id_token.is_some());

    // id_token_claims：JWKS 按 kid 选 key 验签 + iss/sub/aud/nonce 全过
    let claims = tokens.id_token_claims()?;
    assert_eq!(claims["iss"], fx.base, "iss must be the discovery issuer");
    assert_eq!(claims["sub"], "user");
    assert_eq!(claims["aud"], "web-app");
    // nonce 存在且与 authorize 阶段绑定（client 内部生成的 nonce 校验通过
    // 即绑定成立：换 nonce 的令牌在反例测试覆盖）
    assert!(claims.get("nonce").is_some());

    // pending 已消费：同一事务不可重复 exchange
    let second = oidc.exchange(&code, &verifier).await;
    assert!(second.is_err());

    // refresh 续期（轮换语义）→ 新 token 的 id_token_claims 再验（刷新响应
    // 不回 nonce，不校验）
    let fresh = oidc.refresh(&tokens.refresh_token).await?;
    let claims2 = fresh.id_token_claims()?;
    assert_eq!(claims2["iss"], fx.base);
    assert_eq!(claims2["sub"], "user");
    assert_eq!(claims2["aud"], "web-app");
    assert_ne!(
        fresh.access_token, tokens.access_token,
        "rotation must issue fresh tokens"
    );

    // 旧 refresh 重放必须失败（轮换失效）：Provider 400 invalid_grant
    let replay = oidc.refresh(&tokens.refresh_token).await;
    let msg = replay.expect_err("replayed refresh token must be rejected").to_string();
    assert!(msg.contains("invalid_grant"), "unexpected error: {msg}");
    Ok(())
}

// ===== RS256 变体 =====

#[tokio::test]
async fn rs256_full_flow() -> anyhow::Result<()> {
    let fx = start_server_rs256().await;
    let mut oidc = OidcClient::new(&fx.base, "web-app", Some("client-secret"))?;
    let redirect = format!("{}/cb", fx.base);
    let (code, verifier) =
        discover_authorize_and_extract_code(&mut oidc, &redirect, "openid").await?;
    let tokens = oidc.exchange(&code, &verifier).await?;
    // id_token header：RS256 + 固定 kid，JWKS 按 kid 选 RSA 公钥验签
    let id_token = tokens.id_token.as_deref().expect("id_token");
    let header_b64 = id_token.split('.').next().expect("header segment");
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header_b64)?)?;
    assert_eq!(header["alg"], "RS256");
    assert_eq!(header["kid"], "rs-fixed-1");
    let claims = tokens.id_token_claims()?;
    assert_eq!(claims["iss"], fx.base);
    assert_eq!(claims["sub"], "user");
    assert_eq!(claims["aud"], "web-app");
    Ok(())
}

// ===== public client（无 secret） =====

#[tokio::test]
async fn public_client_flow_without_secret() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut oidc = OidcClient::new(&fx.base, "public-app", None)?;
    let redirect = format!("{}/cb-public", fx.base);
    let (code, verifier) =
        discover_authorize_and_extract_code(&mut oidc, &redirect, "openid").await?;
    // 不带 Basic 头也能换到 token
    let tokens = oidc.exchange(&code, &verifier).await?;
    let claims = tokens.id_token_claims()?;
    assert_eq!(claims["sub"], "user");
    assert_eq!(claims["aud"], "public-app");
    assert_eq!(claims["iss"], fx.base);
    Ok(())
}

// ===== 反例 =====

/// 走到 exchange 成功为止的公共前缀（反例测试用）。
async fn tokens_until_exchange(
    base: &str,
    client_id: &str,
    secret: Option<&str>,
    redirect: &str,
) -> anyhow::Result<potato::oidc::TokenSet> {
    let mut oidc = OidcClient::new(base, client_id, secret)?;
    let (code, verifier) =
        discover_authorize_and_extract_code(&mut oidc, redirect, "openid").await?;
    oidc.exchange(&code, &verifier).await
}

#[tokio::test]
async fn tampered_id_token_payload_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    let redirect = format!("{}/cb", fx.base);
    let mut tokens = tokens_until_exchange(&fx.base, "web-app", Some("client-secret"), &redirect)
        .await?;
    // 篡改 payload 首字符（保持 b64url 合法）：claims 变化 → 验签拒绝
    let mut parts: Vec<String> = tokens
        .id_token
        .as_deref()
        .expect("id_token")
        .split('.')
        .map(str::to_string)
        .collect();
    let flipped = if parts[1].starts_with('e') { "X" } else { "e" };
    parts[1].replace_range(0..1, flipped);
    tokens.id_token = Some(parts.join("."));
    let err = tokens.id_token_claims();
    assert!(err.is_err(), "tampered id_token must be rejected");
    Ok(())
}

#[tokio::test]
async fn aud_array_form_accepted_and_foreign_issuer_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    let redirect = format!("{}/cb", fx.base);
    let mut tokens = tokens_until_exchange(&fx.base, "web-app", Some("client-secret"), &redirect)
        .await?;

    // 取真 token 的 claims（无验签解 payload），同密钥同 kid 重签篡改版：
    // 签名 / kid / exp / nonce 校验全过，精准命中 iss 或 aud 单一校验点
    let real = tokens.id_token.as_deref().expect("id_token");
    let payload_b64 = real.split('.').nth(1).expect("payload segment");
    let mut claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload_b64)?)?;

    // aud 数组形态（含 client_id）+ 正确 iss：aud 数组分支放行
    claims["iss"] = json!(fx.base);
    claims["aud"] = json!(["web-app", "another-party"]);
    let sk = P256SigningKey::from_pkcs8(&hex(EC_PKCS8)).expect("ec signing key");
    let key = JwtSignKey::Es256(sk);
    let array_aud = jwt_encode(&key, Some("ec-fixed-1"), &claims)?;
    tokens.id_token = Some(array_aud);
    let ok_claims = tokens.id_token_claims().expect("aud array containing client_id must pass");
    assert_eq!(ok_claims["aud"], json!(["web-app", "another-party"]));

    // 拿别家 issuer 当权威（iss 换成外部 IdP）：其余全过，唯独 iss 与
    // discovery 文档 issuer 逐字不符 → 拒绝
    claims["iss"] = json!("https://other-idp.example.com");
    let evil = jwt_encode(&key, Some("ec-fixed-1"), &claims)?;
    tokens.id_token = Some(evil);
    let err = tokens
        .id_token_claims()
        .expect_err("foreign issuer must be rejected");
    assert!(err.to_string().contains("issuer"), "unexpected error: {err}");
    Ok(())
}

#[tokio::test]
async fn wrong_verifier_maps_provider_400_to_anyhow_error() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut oidc = OidcClient::new(&fx.base, "web-app", Some("client-secret"))?;
    let redirect = format!("{}/cb", fx.base);
    let (code, _verifier) =
        discover_authorize_and_extract_code(&mut oidc, &redirect, "openid").await?;
    // 错 verifier：Provider PKCE 校验 400 invalid_grant → anyhow 错误
    let err = oidc
        .exchange(&code, "wrong-verifier-wrong-verifier-wrong-verifier-xx")
        .await;
    let msg = err.expect_err("wrong verifier must fail").to_string();
    assert!(msg.contains("invalid_grant"), "unexpected error: {msg}");
    Ok(())
}

#[tokio::test]
async fn exchange_before_authorize_url_rejected() -> anyhow::Result<()> {
    let fx = start_server().await;
    let mut oidc = OidcClient::new(&fx.base, "web-app", Some("client-secret"))?;
    // discover 过但没 authorize_url：无 pending → 客户端侧即拒
    oidc.discover().await?;
    let err = oidc.exchange("some-code", "some-verifier").await;
    let msg = err.expect_err("no pending authorization").to_string();
    assert!(msg.contains("pending"), "unexpected error: {msg}");
    Ok(())
}
