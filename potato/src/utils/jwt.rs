//! 内部 JWT（RFC 7519）HS256 实现：`jsonwebtoken` 依赖的替代品（该 crate
//! 10+ 无 ring 后端、11 硬编码 aws-lc-rs + RustCrypto 双栈——依赖树重复
//! 版本的唯一根因；2026-12-04 拍板自研移除）。
//!
//! - 固定 header `{"alg":"HS256","typ":"JWT"}`；base64url 无 padding；
//! - 签名经 [`crate::crypto::hmac_sha256`]（aws-lc / ring 后端或
//!   RustCrypto 兜底实现，输出一致）；
//! - 验签为常数时间比对（防时序侧信道）；
//! - 语义对齐 `jsonwebtoken::Validation::default()`：`exp`（NumericDate
//!   秒）默认必填且校验、leeway 60 秒、`iat`/`nbf` 不校验（与使用面一致）。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// b64url(header) 的固定形态：`{"alg":"HS256","typ":"JWT"}`。
const HEADER_B64: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";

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

/// HS256 签发：claims 序列化为 JSON payload，返回 compact JWS 序列化
/// `header.payload.signature`。
pub fn encode_hs256<T: Serialize>(secret: &[u8], claims: &T) -> anyhow::Result<String> {
    let payload = serde_json::to_string(claims)?;
    let signing_input = format!("{HEADER_B64}.{}", URL_SAFE_NO_PAD.encode(payload.as_bytes()));
    let sig = crate::crypto::hmac_sha256(secret, signing_input.as_bytes());
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// HS256 解析并校验：签名常数时间比对 → spec claim 完整性 → `exp`
/// （NumericDate 秒，超过 `now + leeway` 判过期）→ claims 反序列化。
pub fn decode_hs256<T: DeserializeOwned>(
    secret: &[u8],
    token: &str,
    validation: &JwtValidation,
) -> anyhow::Result<T> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        anyhow::bail!("invalid token: expected 3 segments");
    };
    if header != HEADER_B64 {
        anyhow::bail!("invalid token header");
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64)?;
    let sig = URL_SAFE_NO_PAD.decode(sig_b64)?;

    // 常数时间签名比对（HMAC 先于任何 claims 处理，防时序侧信道）
    let expected = crate::crypto::hmac_sha256(
        secret,
        format!("{header}.{payload_b64}").as_bytes(),
    );
    let ok = sig.len() == expected.len()
        && sig.iter().zip(expected.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if !ok {
        anyhow::bail!("invalid signature");
    }

    // spec claims 校验（exp 独立于 claims T，按原始 JSON 提取）
    let value: serde_json::Value = serde_json::from_slice(&payload_bytes)?;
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
    Ok(serde_json::from_value(value)?)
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
}
