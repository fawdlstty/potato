//! 内部 JWT（RFC 7519）实现：`jsonwebtoken` 依赖的替代品（该 crate 10+ 无
//! ring 后端、11 硬编码 aws-lc-rs + RustCrypto 双栈——依赖树重复版本的唯一
//! 根因；2026-12-04 拍板自研移除）。
//!
//! - base64url 无 padding；header 键序固定 `alg`、`typ`、`kid`（可选，
//!   serde_json `preserve_order` 保证）；
//! - HS256 无 kid 时 header 保持字节级固定形态 [`HEADER_B64`]（既有
//!   ai/media 令牌兼容）；
//! - HS256 签名经 [`crate::crypto::hmac_sha256`]（aws-lc / ring 后端或
//!   RustCrypto 兜底实现，输出一致），验签为常数时间比对（防时序侧信道）；
//! - ES256 / RS256 非对称变体随后端 feature 存在（无加密后端构建仅
//!   HS256 可用），decode 按密钥变体钉死 alg（header alg 与密钥不一致即拒，
//!   防 alg 混淆攻击）；
//! - 语义对齐 `jsonwebtoken::Validation::default()`：`exp`（NumericDate
//!   秒）默认必填且校验、leeway 60 秒、`iat`/`nbf` 不校验（与使用面一致）。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// b64url(header) 的固定形态：`{"alg":"HS256","typ":"JWT"}`。
const HEADER_B64: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";

/// JWT 签发密钥（算法由变体决定；非对称变体随后端 feature 存在，无加密
/// 后端构建仅 HS256 可用）。
#[derive(Clone)]
pub enum JwtSignKey {
    /// HS256 对称密钥（任意长度字节串）。
    Hs256(Vec<u8>),
    /// ES256 P-256 ECDSA 私钥（固定宽 r||s 签名）。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    Es256(crate::crypto::P256SigningKey),
    /// RS256 RSA RSASSA-PKCS1-v1_5-SHA256 私钥。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    Rs256(crate::crypto::RsaSigningKey),
}

impl std::fmt::Debug for JwtSignKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 密钥材料不落 Debug 输出
        match self {
            Self::Hs256(_) => f.write_str("JwtSignKey::Hs256(<secret>)"),
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Es256(key) => f.debug_tuple("JwtSignKey::Es256").field(key).finish(),
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Rs256(key) => f.debug_tuple("JwtSignKey::Rs256").field(key).finish(),
        }
    }
}

impl JwtSignKey {
    /// JWT `alg` 头取值（`"HS256"` / `"ES256"` / `"RS256"`）。
    pub fn alg_str(&self) -> &'static str {
        match self {
            Self::Hs256(_) => "HS256",
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Es256(_) => "ES256",
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Rs256(_) => "RS256",
        }
    }
}

/// JWT 验证密钥（与 [`JwtSignKey`] 变体一一对应）。
#[derive(Clone)]
pub enum JwtVerifyKey {
    /// HS256 对称密钥。
    Hs256(Vec<u8>),
    /// ES256 P-256 验证公钥。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    Es256(crate::crypto::P256PublicKey),
    /// RS256 RSA 验证公钥。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    Rs256(crate::crypto::RsaPublicKey),
}

impl std::fmt::Debug for JwtVerifyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 对称密钥材料不落 Debug 输出
        match self {
            Self::Hs256(_) => f.write_str("JwtVerifyKey::Hs256(<secret>)"),
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Es256(key) => f.debug_tuple("JwtVerifyKey::Es256").field(key).finish(),
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Rs256(key) => f.debug_tuple("JwtVerifyKey::Rs256").field(key).finish(),
        }
    }
}

impl JwtVerifyKey {
    /// JWT `alg` 头取值（`"HS256"` / `"ES256"` / `"RS256"`）。
    pub fn alg_str(&self) -> &'static str {
        match self {
            Self::Hs256(_) => "HS256",
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Es256(_) => "ES256",
            #[cfg(any(feature = "aws-lc", feature = "ring"))]
            Self::Rs256(_) => "RS256",
        }
    }
}

/// 验证选项（对齐 `jsonwebtoken::Validation` 使用面语义）。
#[derive(Debug, Clone)]
pub struct JwtValidation {
    /// 是否校验 `exp`（若 claims 含该字段）。
    pub validate_exp: bool,
    /// 时钟偏移容忍（秒）。
    pub leeway_secs: u64,
    /// 强制存在的 spec claim 名单（如 `["exp"]`；空 = 不强制）。
    pub required_spec_claims: Vec<String>,
}

impl Default for JwtValidation {
    fn default() -> Self {
        Self {
            validate_exp: true,
            leeway_secs: 60,
            required_spec_claims: vec!["exp".to_string()],
        }
    }
}

impl JwtValidation {
    /// HS256 验证（`exp` 默认必填且校验，leeway 60 秒）。
    pub fn new() -> Self {
        Self::default()
    }
}

/// 通用签发：header = `{"alg":<密钥变体>,"typ":"JWT"[,"kid":<kid>]}`（键序
/// 固定 alg,typ,kid），claims 序列化为 JSON payload，返回 compact JWS
/// `header.payload.signature`。HS256 无 kid 时 header 直接复用固定
/// [`HEADER_B64`]，保证既有令牌字节级兼容。
pub fn encode<T: Serialize>(key: &JwtSignKey, kid: Option<&str>, claims: &T) -> anyhow::Result<String> {
    let payload = serde_json::to_string(claims)?;
    let header_b64 = match (key, kid) {
        // 字节级兼容特判：HS256 无 kid 维持既有固定 header
        (JwtSignKey::Hs256(_), None) => HEADER_B64.to_string(),
        _ => {
            let mut header = serde_json::Map::new();
            header.insert("alg".into(), serde_json::Value::from(key.alg_str()));
            header.insert("typ".into(), serde_json::Value::from("JWT"));
            if let Some(kid) = kid {
                header.insert("kid".into(), serde_json::Value::from(kid));
            }
            URL_SAFE_NO_PAD.encode(serde_json::Value::Object(header).to_string().as_bytes())
        }
    };
    let signing_input = format!("{header_b64}.{}", URL_SAFE_NO_PAD.encode(payload.as_bytes()));
    let signature = match key {
        JwtSignKey::Hs256(secret) => {
            crate::crypto::hmac_sha256(secret, signing_input.as_bytes()).to_vec()
        }
        #[cfg(any(feature = "aws-lc", feature = "ring"))]
        JwtSignKey::Es256(sk) => sk.sign(signing_input.as_bytes())?.to_vec(),
        #[cfg(any(feature = "aws-lc", feature = "ring"))]
        JwtSignKey::Rs256(sk) => sk.sign(signing_input.as_bytes())?,
    };
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// 通用解析并验签：三段形态 → 解 header 取 `alg`（与密钥变体必须一致，
/// 防 alg 混淆攻击）→ 按变体验签（HS256 常数时间比对；ES256 要求 64 字节
/// 固定宽 r||s；RS256 走 RSA PKCS#1 v1.5 验证）→ spec claim 完整性 →
/// `exp` → claims 反序列化。
pub fn decode<T: DeserializeOwned>(
    key: &JwtVerifyKey,
    token: &str,
    validation: &JwtValidation,
) -> anyhow::Result<T> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("invalid token: expected 3 segments");
    };
    // header 必须是含 alg 字段的 JSON 对象，且 alg 与密钥变体钉死一致
    //（密钥变体即信任根，header 声明不得扩权）
    let header_bytes = URL_SAFE_NO_PAD.decode(header_b64)?;
    let header: serde_json::Value = serde_json::from_slice(&header_bytes)?;
    let header_alg = header
        .get("alg")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("invalid token header: missing alg"))?;
    if header_alg != key.alg_str() {
        anyhow::bail!(
            "token alg '{header_alg}' does not match key alg '{}'",
            key.alg_str()
        );
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64)?;
    let sig = URL_SAFE_NO_PAD.decode(sig_b64)?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    match key {
        JwtVerifyKey::Hs256(secret) => {
            // 常数时间签名比对（HMAC 先于任何 claims 处理，防时序侧信道）
            let expected = crate::crypto::hmac_sha256(secret, signing_input.as_bytes());
            let ok = sig.len() == expected.len()
                && sig.iter().zip(expected.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
            if !ok {
                anyhow::bail!("invalid signature");
            }
        }
        #[cfg(any(feature = "aws-lc", feature = "ring"))]
        JwtVerifyKey::Es256(pk) => {
            // ES256 JWS 签名为固定宽 r||s 64 字节（DER 形态直接拒绝）
            if sig.len() != 64 {
                anyhow::bail!("invalid es256 signature: expected exactly 64 bytes");
            }
            pk.verify(signing_input.as_bytes(), &sig)?;
        }
        #[cfg(any(feature = "aws-lc", feature = "ring"))]
        JwtVerifyKey::Rs256(pk) => {
            pk.verify(signing_input.as_bytes(), &sig)?;
        }
    }
    let value = validate_claims(&payload_bytes, validation)?;
    Ok(serde_json::from_value(value)?)
}

/// spec claims 校验（required 名单 + `exp`；exp 独立于 claims T，按原始
/// JSON 提取），返回完整 JSON 值供 claims 反序列化。
fn validate_claims(payload_bytes: &[u8], validation: &JwtValidation) -> anyhow::Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_slice(payload_bytes)?;
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("claims must be a JSON object"))?;
    for name in &validation.required_spec_claims {
        if !obj.contains_key(name.as_str()) {
            anyhow::bail!("missing required claim '{name}'");
        }
    }
    if validation.validate_exp {
        // exp 存在时必须可解析（u64 或数字字符串）；非数值 exp 此前静默
        // 跳过校验，等于永久有效令牌。对齐 jsonwebtoken：解析失败即拒绝。
        let exp = match obj.get("exp") {
            None => None,
            Some(serde_json::Value::Number(n)) => {
                Some(n.as_u64().ok_or_else(|| {
                    anyhow::anyhow!("invalid exp claim: not a valid unsigned integer")
                })?)
            }
            Some(serde_json::Value::String(s)) => Some(s.parse::<u64>().map_err(|_| {
                anyhow::anyhow!("invalid exp claim: not a valid unsigned integer")
            })?),
            Some(_) => {
                anyhow::bail!("invalid exp claim: not a number");
            }
        };
        if let Some(exp) = exp {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if now.saturating_sub(exp) > validation.leeway_secs {
                anyhow::bail!("token expired");
            }
        }
    }
    Ok(value)
}

/// HS256 签发：claims 序列化为 JSON payload，返回 compact JWS 序列化
/// `header.payload.signature`（等价 [`encode`](&JwtSignKey::Hs256, None, ..)，
/// header 为固定 [`HEADER_B64`] 形态）。
pub fn encode_hs256<T: Serialize>(secret: &[u8], claims: &T) -> anyhow::Result<String> {
    encode(&JwtSignKey::Hs256(secret.to_vec()), None, claims)
}

/// HS256 解析并校验：签名常数时间比对 → spec claim 完整性 → `exp`
/// （NumericDate 秒，超过 `now + leeway` 判过期）→ claims 反序列化
///（等价 [`decode`](&JwtVerifyKey::Hs256, ..)）。
pub fn decode_hs256<T: DeserializeOwned>(
    secret: &[u8],
    token: &str,
    validation: &JwtValidation,
) -> anyhow::Result<T> {
    decode(&JwtVerifyKey::Hs256(secret.to_vec()), token, validation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Claims {
        sub: String,
        exp: u64,
    }

    fn exp_in(secs: i64) -> u64 {
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_secs() as i64
            + secs) as u64
    }

    #[test]
    fn roundtrip_and_known_vector() {
        // RFC 7515 A.1 HMAC-SHA-256 已知向量（header+payload 与我们的固定
        // 布局一致）：claims 为 `{"typ":"JWT"}` 变体不在本实现范围，此处
        // 验证三段形态 + 签名可复算
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let token = encode_hs256(b"k", &claims).expect("encode");
        assert_eq!(token.split('.').count(), 3);
        assert!(token.starts_with(HEADER_B64));
        let decoded: Claims = decode_hs256(b"k", &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded, claims);
    }

    #[test]
    fn rfc7520_43_hmac_vector() {
        // RFC 7520 §4.3（HMAC-SHA-256 签名示例）：固定 key + RFC 7515 A.1
        // 形态的 `header.payload` → 官方期望签名（python hmac 独立复算一致）
        let input = "eyJ0eXAiOiJKV1QiLA0KICJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        let sig = crate::crypto::hmac_sha256(
            &[
                0x6c, 0x02, 0x74, 0x0e, 0xf0, 0xb4, 0x49, 0x92, 0xdf, 0xc8, 0x04, 0x5d, 0x3f,
                0x6a, 0x8c, 0xc4, 0x02, 0x4d, 0xb4, 0x21, 0x6a, 0x6b, 0x08, 0x27, 0x37, 0xa1,
                0x33, 0x8c, 0xe6, 0x74, 0xbe, 0x44,
            ],
            input.as_bytes(),
        );
        assert_eq!(
            URL_SAFE_NO_PAD.encode(sig),
            "NzDKPOXVY3JhXi_GU83zfSYXNYxJaJVk6kG8exKkxso"
        );
    }

    #[test]
    fn wrong_secret_rejected() {
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let token = encode_hs256(b"k", &claims).expect("encode");
        assert!(decode_hs256::<Claims>(b"other", &token, &JwtValidation::new()).is_err());
    }

    #[test]
    fn expired_rejected_and_leeway() {
        let claims = Claims { sub: "u1".into(), exp: exp_in(-3600) };
        let token = encode_hs256(b"k", &claims).expect("encode");
        assert!(decode_hs256::<Claims>(b"k", &token, &JwtValidation::new()).is_err());
        // validate_exp=false 时放行（对齐 jsonwebtoken Validation 行为）
        let relaxed = JwtValidation { validate_exp: false, required_spec_claims: vec![], ..Default::default() };
        assert!(decode_hs256::<Claims>(b"k", &token, &relaxed).is_ok());
    }

    #[test]
    fn missing_required_claim_rejected() {
        let value = serde_json::json!({ "sub": "u1" });
        let token = encode_hs256(b"k", &value).expect("encode");
        let err = decode_hs256::<serde_json::Value>(b"k", &token, &JwtValidation::new());
        assert!(err.is_err());
        let relaxed = JwtValidation { required_spec_claims: vec![], ..Default::default() };
        assert!(decode_hs256::<serde_json::Value>(b"k", &token, &relaxed).is_ok());
    }

    #[test]
    fn malformed_exp_rejected_not_skipped() {
        // exp 存在但不可解析：必须拒绝，不得静默跳过校验（等于永久令牌）
        let validation = JwtValidation { required_spec_claims: vec![], ..Default::default() };
        for exp in [
            serde_json::json!("not-a-number"),
            serde_json::json!(1.5),
            serde_json::json!(-1),
            serde_json::json!(true),
            serde_json::json!({"t": 1}),
        ] {
            let value = serde_json::json!({ "sub": "u1", "exp": exp });
            let token = encode_hs256(b"k", &value).expect("encode");
            assert!(
                decode_hs256::<serde_json::Value>(b"k", &token, &validation).is_err(),
                "should reject exp = {exp}"
            );
        }
        // 数字字符串形态合法（兼容部分签发方）
        let value = serde_json::json!({ "sub": "u1", "exp": exp_in(3600).to_string() });
        let token = encode_hs256(b"k", &value).expect("encode");
        assert!(decode_hs256::<serde_json::Value>(b"k", &token, &validation).is_ok());
    }

    #[test]
    fn malformed_tokens_rejected() {
        for bad in ["", "a.b", "a.b.c.d", "!!!.!!!.!!!"] {
            assert!(
                decode_hs256::<Claims>(b"k", bad, &JwtValidation::new()).is_err(),
                "should reject: {bad:?}"
            );
        }
    }

    // === 通用 encode/decode：HS256 兼容性（不依赖加密后端） ===

    /// 十六进制字符串 → 字节（测试向量载体形态；输入恒为偶数长度）。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    fn hex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).expect("utf8"), 16).expect("hex"))
            .collect()
    }

    #[test]
    fn generic_hs256_matches_legacy_bytes() {
        // 通用 encode(Hs256, None) 与 encode_hs256 字节级一致，header 仍是
        // 固定 HEADER_B64（ai/media 既有令牌兼容）；通用 decode 可解
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let legacy = encode_hs256(b"k", &claims).expect("encode_hs256");
        let generic = encode(&JwtSignKey::Hs256(b"k".to_vec()), None, &claims).expect("encode");
        assert_eq!(legacy, generic);
        assert!(legacy.starts_with(HEADER_B64));
        let decoded: Claims =
            decode(&JwtVerifyKey::Hs256(b"k".to_vec()), &legacy, &JwtValidation::new())
                .expect("decode");
        assert_eq!(decoded, claims);
    }

    #[test]
    fn hs256_kid_header_roundtrip() {
        // HS256 + kid：header 键序固定 alg,typ,kid（serde_json preserve_order），
        // 签发/验证闭环
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let token = encode(&JwtSignKey::Hs256(b"k".to_vec()), Some("key-1"), &claims)
            .expect("encode");
        let header = token.split('.').next().expect("header segment");
        let header_json = URL_SAFE_NO_PAD.decode(header).expect("b64");
        assert_eq!(
            std::str::from_utf8(&header_json).expect("utf8"),
            "{\"alg\":\"HS256\",\"typ\":\"JWT\",\"kid\":\"key-1\"}"
        );
        let decoded: Claims =
            decode(&JwtVerifyKey::Hs256(b"k".to_vec()), &token, &JwtValidation::new())
                .expect("decode");
        assert_eq!(decoded, claims);
    }

    #[test]
    fn hs256_wrong_kid_key_rejected() {
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let token = encode(&JwtSignKey::Hs256(b"k".to_vec()), Some("key-1"), &claims)
            .expect("encode");
        assert!(
            decode::<Claims>(&JwtVerifyKey::Hs256(b"other".to_vec()), &token, &JwtValidation::new())
                .is_err()
        );
    }

    // === 非对称变体（依赖加密后端） ===

    /// RFC 7515 A.3（ES256）完整官方向量常量（与 crypto::tests 同源）。
    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    mod es_vec {
        pub const SIGNING_INPUT: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
        pub const X: &str = "7fcdce2770f6c45d4183cbee6fdb4b7b580733357be9ef13bacf6e3c7bd15445";
        pub const Y: &str = "c7f144cd1bbd9b7e872cdfedb9eeb9f4b3695d6ea90b24ad8a4623288588e5ad";
        pub const TOKEN: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";
    }

    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    #[test]
    fn rfc7515_a3_es256_jwt_decode() {
        // RFC 7515 A.3 完整 JWS（header 仅 alg 无 typ）：官方公钥 + 官方
        // 签名可经通用 decode 验证；payload exp=1300819380 早已过期，关闭
        // exp 校验后取回 claims
        let pk = crate::crypto::P256PublicKey::from_bytes(&[
            hex(es_vec::X),
            hex(es_vec::Y),
        ]
        .concat())
        .expect("public key");
        let relaxed = JwtValidation { validate_exp: false, required_spec_claims: vec![], ..Default::default() };
        let claims: serde_json::Value =
            decode(&JwtVerifyKey::Es256(pk), es_vec::TOKEN, &relaxed).expect("decode");
        assert_eq!(claims["iss"], "joe");
        assert_eq!(claims["exp"], 1_300_819_380u64);
        // 默认校验（exp 必填且过期）必须拒绝
        assert!(
            decode::<serde_json::Value>(
                &JwtVerifyKey::Es256(
                    crate::crypto::P256PublicKey::from_bytes(
                        &[hex(es_vec::X), hex(es_vec::Y)].concat()
                    )
                    .expect("public key")
                ),
                es_vec::TOKEN,
                &JwtValidation::new()
            )
            .is_err()
        );
        // 标志性签名输入形（防止常量错位）：SIGNING_INPUT 与 TOKEN 前两段一致
        assert!(es_vec::TOKEN.starts_with(es_vec::SIGNING_INPUT));
    }

    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    #[test]
    fn es256_kid_roundtrip_and_rejections() {
        let sk = crate::crypto::P256SigningKey::generate().expect("generate");
        let pk = sk.public_key();
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let token = encode(&JwtSignKey::Es256(sk), Some("es-key"), &claims).expect("encode");

        // kid 进出 header roundtrip
        let header = token.split('.').next().expect("header segment");
        let hv: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).expect("b64")).expect("json");
        assert_eq!(hv["alg"], "ES256");
        assert_eq!(hv["typ"], "JWT");
        assert_eq!(hv["kid"], "es-key");
        let decoded: Claims =
            decode(&JwtVerifyKey::Es256(pk.clone()), &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded, claims);

        // 错误公钥拒绝
        let other = crate::crypto::P256SigningKey::generate().expect("generate").public_key();
        assert!(
            decode::<Claims>(&JwtVerifyKey::Es256(other), &token, &JwtValidation::new()).is_err()
        );

        // 篡改 payload 拒绝（首字符翻转，保持合法 base64url）
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let flipped = if parts[1].starts_with('e') { "X" } else { "e" };
        parts[1].replace_range(0..1, flipped);
        let tampered = parts.join(".");
        assert!(
            decode::<Claims>(&JwtVerifyKey::Es256(pk.clone()), &tampered, &JwtValidation::new())
                .is_err()
        );

        // ES256 签名长度不是 64 字节（DER 形态）直接拒绝：截断签名段
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        parts[2] = parts[2].chars().take(40).collect();
        let short_sig = parts.join(".");
        assert!(
            decode::<Claims>(&JwtVerifyKey::Es256(pk), &short_sig, &JwtValidation::new()).is_err()
        );
    }

    #[cfg(any(feature = "aws-lc", feature = "ring"))]
    #[test]
    fn alg_confusion_rejected() {
        // header alg 与密钥变体不一致必须拒绝（防 alg 混淆攻击）
        let claims = Claims { sub: "u1".into(), exp: exp_in(3600) };
        let sk = crate::crypto::P256SigningKey::generate().expect("generate");
        let es_token = encode(&JwtSignKey::Es256(sk), None, &claims).expect("encode");
        // ES256 令牌配 HS256 密钥
        assert!(
            decode::<Claims>(&JwtVerifyKey::Hs256(b"k".to_vec()), &es_token, &JwtValidation::new())
                .is_err()
        );
        // HS256 令牌配 ES256 公钥
        let hs_token = encode_hs256(b"k", &claims).expect("encode");
        let pk = crate::crypto::P256SigningKey::generate().expect("generate").public_key();
        assert!(decode::<Claims>(&JwtVerifyKey::Es256(pk), &hs_token, &JwtValidation::new()).is_err());
        // header 缺 alg 字段拒绝（header 为 {"typ":"JWT"} 的 b64url）
        let no_alg = format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT"}"#),
            "eyJzdWIiOiJ1MSJ9",
            "c2ln"
        );
        assert!(
            decode::<Claims>(&JwtVerifyKey::Hs256(b"k".to_vec()), &no_alg, &JwtValidation::new())
                .is_err()
        );
    }

    #[cfg(feature = "aws-lc")]
    #[test]
    fn rs256_kid_roundtrip_and_rejections() {
        // ring 无 RSA keygen：RS256 生成侧闭环在 aws-lc 后端验证
        //（ring 后端 RS256 验签面已由 crypto::tests RFC 7520 KAT 覆盖）
        let sk = crate::crypto::RsaSigningKey::generate(2048).expect("generate");
        let pk = crate::crypto::RsaPublicKey::from_der(&sk.public_key_der()).expect("from_der");
        let claims = serde_json::json!({ "sub": "u1", "exp": exp_in(3600) });
        let token = encode(&JwtSignKey::Rs256(sk), Some("rs-key"), &claims).expect("encode");

        let header = token.split('.').next().expect("header segment");
        let hv: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).expect("b64")).expect("json");
        assert_eq!(hv["alg"], "RS256");
        assert_eq!(hv["kid"], "rs-key");
        let decoded: serde_json::Value =
            decode(&JwtVerifyKey::Rs256(pk.clone()), &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded, claims);

        // 错误公钥拒绝（另一把 RSA 公钥）
        let other_sk = crate::crypto::RsaSigningKey::generate(2048).expect("generate");
        let other_pk =
            crate::crypto::RsaPublicKey::from_der(&other_sk.public_key_der()).expect("from_der");
        assert!(
            decode::<serde_json::Value>(
                &JwtVerifyKey::Rs256(other_pk),
                &token,
                &JwtValidation::new()
            )
            .is_err()
        );

        // RS256 令牌配 ES256 公钥：alg 不一致拒绝
        let epk = crate::crypto::P256SigningKey::generate().expect("generate").public_key();
        assert!(decode::<serde_json::Value>(&JwtVerifyKey::Es256(epk), &token, &JwtValidation::new()).is_err());
    }
}
