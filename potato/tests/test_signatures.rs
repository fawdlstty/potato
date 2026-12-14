#![cfg(all(feature = "signatures", any(feature = "aws-lc", feature = "ring")))]
//! HTTP Message Signatures（RFC 9421）回归测试：Ed25519 / P-256 签名
//! roundtrip、篡改检测、时间窗口、RFC 8941 畸形输入健壮性。纯单测，
//! 不起 HTTP 服务。

use base64::Engine;
use potato::signatures::{
    sign_request, verify_request, SignatureParams, SigningKey, VerifyingKey,
};
use potato::{HttpMethod, HttpRequest};

const MAX_AGE: u64 = 300;

/// 构造一个带常见头的请求（POST /orders?q=1，Host + Content-Type + body）。
fn sample_request() -> HttpRequest {
    let mut req = HttpRequest::new();
    req.method = HttpMethod::POST;
    req.url_path = "/orders".into();
    req.body = "hello-signature".as_bytes().into();
    req.set_header("Host", "api.example.com");
    req.set_header("Content-Type", "application/json");
    req.set_header("X-Request-Id", "req-42");
    req
}

/// 手工设置原始查询串（HttpRequest::new 无解析管线，raw_query 由字段承载）。
fn with_query(mut req: HttpRequest, raw: &str) -> HttpRequest {
    req.url_query_raw = Some(raw.into());
    req
}

fn now_plus(delta: i64) -> u64 {
    (chrono::Utc::now().timestamp() + delta).max(0) as u64
}

fn ed25519_pair() -> (SigningKey, VerifyingKey) {
    let sk = SigningKey::generate_ed25519();
    let vk = VerifyingKey::from_ed25519_public_base64(&sk.public_key_base64()).unwrap();
    (sk, vk)
}

fn p256_pair() -> (SigningKey, VerifyingKey) {
    // 固定 32 字节测试标量（非生产密钥，仅用于本测试）
    let sk = SigningKey::from_p256_secret_hex(
        "0123456789abcdeffedcba98765432100123456789abcdeffedcba9876543210",
    )
    .unwrap();
    let vk = VerifyingKey::from_p256_public_base64(&sk.public_key_base64()).unwrap();
    (sk, vk)
}

fn params(components: &[&str]) -> SignatureParams {
    SignatureParams {
        components: components.iter().map(|c| c.to_string()).collect(),
        keyid: "key-1".to_string(),
        alg: String::new(),
        created: now_plus(0),
        expires: None,
        nonce: Some("n0nce".to_string()),
    }
}

#[test]
fn roundtrip_ed25519() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method", "@path", "@authority", "content-type"]))
        .unwrap();

    // 头形态自检：Signature-Input 为 dictionary 内列表，参数在闭括号后
    let input = req.get_header("Signature-Input").unwrap();
    assert!(
        input.starts_with("key-1=(\"@method\" \"@path\" \"@authority\" \"content-type\");created="),
        "unexpected Signature-Input: {input}"
    );
    // 参数顺序固定：created, expires, nonce, alg, keyid
    assert!(input.contains(";nonce=\"n0nce\";alg=\"ed25519\";keyid=\"key-1\""));
    let sig = req.get_header("Signature").unwrap();
    assert!(sig.starts_with("key-1=:"), "unexpected Signature: {sig}");
    assert!(sig.ends_with(':'));
    // 未压缩头形态中不含裸换行
    assert!(!input.contains('\n'));

    let (keyid, components) = verify_request(&req, &vk, MAX_AGE).unwrap();
    assert_eq!(keyid, "key-1");
    assert_eq!(
        components,
        vec![
            "@method".to_string(),
            "@path".to_string(),
            "@authority".to_string(),
            "content-type".to_string()
        ]
    );
}

#[test]
fn roundtrip_p256() {
    let (sk, vk) = p256_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method", "@path", "x-request-id"])).unwrap();
    let (keyid, components) = verify_request(&req, &vk, MAX_AGE).unwrap();
    assert_eq!(keyid, "key-1");
    assert_eq!(components, vec!["@method", "@path", "x-request-id"]);
}

#[test]
fn roundtrip_p256_raw_x_y_public_key() {
    // 裸 X||Y（64 字节）形态的公钥也可构造验证密钥
    let sk = SigningKey::from_p256_secret_hex(
        "0123456789abcdeffedcba98765432100123456789abcdeffedcba9876543210",
    )
    .unwrap();
    // 从未压缩 SEC1（65B）剥掉 0x04 前缀得裸 X||Y
    let sec1_b64 = sk.public_key_base64();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(&sec1_b64)
        .unwrap();
    assert_eq!(raw[0], 0x04);
    assert_eq!(raw.len(), 65);
    let raw_b64 = base64::engine::general_purpose::STANDARD.encode(&raw[1..]);
    let vk = VerifyingKey::from_p256_public_base64(&raw_b64).unwrap();

    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method"])).unwrap();
    verify_request(&req, &vk, MAX_AGE).unwrap();
}

#[test]
fn roundtrip_with_query_components() {
    let (sk, vk) = ed25519_pair();
    // 有查询串：@query 带原文、@target-uri 为 path?query
    let mut req = with_query(sample_request(), "q=1&lang=%E4%B8%AD");
    sign_request(&mut req, &sk, &params(&["@target-uri", "@query"])).unwrap();
    verify_request(&req, &vk, MAX_AGE).unwrap();

    // 无查询串：@query 为 "?"、@target-uri 为纯路径
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@target-uri", "@query"])).unwrap();
    verify_request(&req, &vk, MAX_AGE).unwrap();
}

#[test]
fn content_digest_protects_body() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method", "content-digest"])).unwrap();

    // 签名端自动写入 RFC 9530 形态头
    let cd = req.get_header("Content-Digest").unwrap();
    assert!(
        cd.starts_with("sha-256=:") && cd.ends_with(':'),
        "unexpected Content-Digest: {cd}"
    );
    verify_request(&req, &vk, MAX_AGE).unwrap();

    // 篡改 body → digest 比对失败（头原样、body 换掉）
    let mut tampered = HttpRequest::new();
    tampered.method = req.method;
    tampered.url_path = req.url_path.clone();
    tampered.body = "tampered-body!".as_bytes().into();
    tampered.set_header("Content-Digest", req.get_header("Content-Digest").unwrap());
    tampered.set_header("Signature-Input", req.get_header("Signature-Input").unwrap());
    tampered.set_header("Signature", req.get_header("Signature").unwrap());
    assert!(verify_request(&tampered, &vk, MAX_AGE).is_err());
}

#[test]
fn tampered_header_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method", "content-type"])).unwrap();

    // 篡改被覆盖的头值
    req.set_header("Content-Type", "text/plain");
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn tampered_signature_input_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method", "@path"])).unwrap();

    // 改动 nonce（@signature-params 基线变化）
    let original = req.get_header("Signature-Input").unwrap().to_string();
    let forged = original.replace("nonce=\"n0nce\"", "nonce=\"evil\"");
    req.set_header("Signature-Input", forged);
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());

    // 增补 covered component（组件清单在签名基内，同样被保护）
    req.set_header(
        "Signature-Input",
        original.replace("\"@path\"", "\"@path\" \"x-request-id\""),
    );
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn covered_component_mismatch_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method"])).unwrap();

    // 组件名单整体换成 content-type（签名是对 @method 基线做的）→ 验签失败
    let original = req.get_header("Signature-Input").unwrap().to_string();
    let forged = format!(
        "key-1=(\"content-type\"){}",
        original
            .split_once(");")
            .map(|(_, rest)| format!(");{rest}"))
            .unwrap_or_default()
    );
    req.set_header("Signature-Input", forged);
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn stale_created_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    let mut p = params(&["@method"]);
    p.created = now_plus(-(MAX_AGE as i64) - 10);
    sign_request(&mut req, &sk, &p).unwrap();
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
    // 窗口放大后可通过
    verify_request(&req, &vk, MAX_AGE * 100).unwrap();
}

#[test]
fn future_created_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    let mut p = params(&["@method"]);
    p.created = now_plus(3600);
    sign_request(&mut req, &sk, &p).unwrap();
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn expired_fails() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    let mut p = params(&["@method"]);
    p.created = now_plus(-60);
    p.expires = Some(now_plus(-30));
    sign_request(&mut req, &sk, &p).unwrap();
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn missing_headers_fail() {
    let (_, vk) = ed25519_pair();
    let req = sample_request();
    // 两头全缺
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());

    // Signature 条目标签与 Signature-Input 不匹配
    let (sk, _) = ed25519_pair();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@method"])).unwrap();
    req.set_header("Signature", "other-label=:AAAA:");
    assert!(verify_request(&req, &vk, MAX_AGE).is_err());
}

#[test]
fn alg_key_type_mismatch_fails() {
    let (sk, _) = ed25519_pair();
    let vk_p256 = VerifyingKey::from_p256_public_base64(
        &SigningKey::from_p256_secret_hex(
            "0123456789abcdeffedcba98765432100123456789abcdeffedcba9876543210",
        )
        .unwrap()
        .public_key_base64(),
    )
    .unwrap();
    let mut req = sample_request();
    let mut p = params(&["@method"]);
    p.alg = "ed25519".to_string();
    sign_request(&mut req, &sk, &p).unwrap();
    // ed25519 声明 + p256 密钥 → alg 不符
    assert!(verify_request(&req, &vk_p256, MAX_AGE).is_err());

    // alg 显式与密钥类型不符 → 签名端即报错
    let mut p2 = params(&["@method"]);
    p2.alg = "p256".to_string();
    let mut req2 = sample_request();
    assert!(sign_request(&mut req2, &sk, &p2).is_err());
}

#[test]
fn malformed_signature_input_errs_not_panics() {
    let (sk, vk) = ed25519_pair();
    let cases = [
        "key-1=(\"@method",                     // 内列表未闭合
        "key-1=(\"@method\"",                   // 缺闭括号
        "key-1=",                               // 缺值
        "key-1",                                // 缺等号
        "key-1=(\"@method\");created=abc",      // created 非整数
        "key-1=(\"@method\");created=",         // created 空值
        "key-1=(\"@method\");created=-5",       // created 负数
        "key-1=(\"@nosuch@component\");created=1", // 未知 derived component
        "key-1=(42);created=1",                 // 组件名非字符串
        "key-1=();created=1",                   // 空组件名单
        "key-1=(\"@method\");created=1;alg=\"p256\";keyid=\"k\"", // alg 与密钥不符
        "sig1=(\"@method\");created=1",         // 标签与 Signature 不匹配
        "key-1=(\"@method\");created=99999999999999999999999", // created 溢出
        "key-1=(\"@method\");created=1;",       // 悬空分号参数
        "key-1=:not-a-signature:",              // Signature-Input 值不是内列表
    ];
    for input_value in cases {
        let mut req = sample_request();
        sign_request(&mut req, &sk, &params(&["@method"])).unwrap();
        req.set_header("Signature-Input", input_value);
        // 组件名与当前请求不匹配的用例（@nosuch 等）落在 resolve 错误；
        // 其余落在解析/窗口/标签错误——一律要求 Err 而非 panic
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            verify_request(&req, &vk, MAX_AGE)
        }));
        let result = match result {
            Ok(r) => r,
            Err(e) => panic!("verify_request panicked on input {input_value:?}: {e:?}"),
        };
        assert!(
            result.is_err(),
            "input {input_value:?} should fail verification"
        );
    }
}

#[test]
fn malformed_signature_header_errs_not_panics() {
    let (sk, vk) = ed25519_pair();
    let cases = [
        "key-1=",           // 缺值
        "key-1=:",          // 空 byte seq
        "key-1=:!!:",       // 非法 base64
        "key-1=:AAAA:",     // 截断的签名字节
        "key-1=\"text\"",   // 值不是 byte sequence
        "other=:AAAA:",     // 标签不匹配
    ];
    for sig_value in cases {
        let mut req = sample_request();
        sign_request(&mut req, &sk, &params(&["@method"])).unwrap();
        req.set_header("Signature", sig_value);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            verify_request(&req, &vk, MAX_AGE)
        }));
        let result = match result {
            Ok(r) => r,
            Err(e) => panic!("verify_request panicked on Signature {sig_value:?}: {e:?}"),
        };
        assert!(result.is_err(), "Signature {sig_value:?} should fail");
    }
}

#[test]
fn missing_covered_header_fails() {
    let (sk, vk) = ed25519_pair();
    // 签名端：covered 头缺失直接报错
    let mut req = sample_request();
    req.headers.clear();
    assert!(
        sign_request(&mut req, &sk, &params(&["@method", "content-type"])).is_err(),
        "missing covered header must fail signing"
    );
    // 验证端：@authority 需要的 Host 缺失 → 失败（签名头原样搬运）
    let mut signed = sample_request();
    sign_request(&mut signed, &sk, &params(&["@method", "@authority"])).unwrap();
    let mut bare = HttpRequest::new();
    bare.method = HttpMethod::GET;
    bare.url_path = "/orders".into();
    bare.set_header("Signature-Input", signed.get_header("Signature-Input").unwrap());
    bare.set_header("Signature", signed.get_header("Signature").unwrap());
    assert!(verify_request(&bare, &vk, MAX_AGE).is_err());
}

#[test]
fn derived_components_values() {
    // @method 大写、@authority 取 Host、@query 含 ? 前缀
    let (sk, _) = ed25519_pair();
    let req = with_query(sample_request(), "a=1");
    let mut req = req;
    let p = params(&["@method", "@authority", "@query", "@path", "@target-uri"]);
    assert!(sign_request(&mut req, &sk, &p).is_ok());

    // 多余空白头值按 trim 后参与签名
    let mut req = sample_request();
    req.set_header("X-Space", "  padded  ");
    sign_request(&mut req, &sk, &params(&["x-space"])).unwrap();
}

#[test]
fn key_uri_form_uses_fallback_label() {
    let (sk, vk) = ed25519_pair();
    let mut req = sample_request();
    let mut p = params(&["@method"]);
    p.keyid = "https://example.com/keys/1".to_string();
    sign_request(&mut req, &sk, &p).unwrap();
    // 标签回退 sig1，keyid 参数仍为 URI 形态
    let input = req.get_header("Signature-Input").unwrap();
    assert!(input.starts_with("sig1=("), "unexpected label: {input}");
    assert!(input.contains("keyid=\"https://example.com/keys/1\""));
    let (keyid, _) = verify_request(&req, &vk, MAX_AGE).unwrap();
    assert_eq!(keyid, "https://example.com/keys/1");
}

#[test]
fn ed25519_seed_and_public_key_roundtrip() {
    let seed: [u8; 32] = rand::random();
    let sk = SigningKey::from_ed25519_seed(&seed).unwrap();
    let vk = VerifyingKey::from_ed25519_public_base64(&sk.public_key_base64()).unwrap();
    let mut req = sample_request();
    sign_request(&mut req, &sk, &params(&["@path"])).unwrap();
    verify_request(&req, &vk, MAX_AGE).unwrap();

    // 非法公钥形态报错不 panic
    assert!(VerifyingKey::from_ed25519_public_base64("!!!").is_err());
    assert!(VerifyingKey::from_ed25519_public_base64(
        &base64::engine::general_purpose::STANDARD.encode([0u8; 31])
    )
    .is_err());
    assert!(SigningKey::from_p256_secret_hex("zz").is_err());
    assert!(SigningKey::from_p256_secret_hex("abc").is_err()); // 奇数长度
}
