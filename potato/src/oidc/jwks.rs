//! JWK / JWKS 双向工具（feature = "oidc"）：发行侧出公钥集
//! （[`public_jwks`]），接入侧把 JWK 转回验证密钥（[`jwk_to_verify_key`]）
//! ——OidcClient 拉取 `jwks.json` 后按 kid 选 key 验签复用同组函数。
//!
//! 覆盖 ES256（EC P-256，x/y 为 32 字节定宽大端 b64url）与 RS256
//! （RSA，n/e 为无前导零大端 b64url）；未知 `kty` / 缺分量一律报错，
//! 不做静默降级。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};

use crate::crypto::{P256PublicKey, RsaPublicKey};
use crate::jwt::JwtVerifyKey;

use super::provider::SigningKey;

/// b64url 解码字段为字节（缺字段 / 非法编码报错）。
fn b64_decode(value: &Value, field: &str) -> anyhow::Result<Vec<u8>> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("jwk missing '{field}' field"))?;
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|e| anyhow::anyhow!("jwk '{field}' is not valid base64url: {e}"))
}

/// 最小 DER 读取器：只支持 tag 单字节 + 长度（短形态 / 0x80|字节数长
/// 形态），返回内容切片。
struct DerReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    fn tlv(&mut self) -> anyhow::Result<(u8, &'a [u8])> {
        let tag = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| anyhow::anyhow!("rsa public key der truncated"))?;
        self.pos += 1;
        let first = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| anyhow::anyhow!("rsa public key der truncated"))?;
        self.pos += 1;
        let len = if first & 0x80 == 0 {
            first as usize
        } else {
            let n = (first & 0x7f) as usize;
            if n == 0 || n > 8 {
                anyhow::bail!("rsa public key der: unsupported length form");
            }
            if self.buf.len() < self.pos + n {
                anyhow::bail!("rsa public key der truncated");
            }
            let mut len = 0usize;
            for _ in 0..n {
                len = (len << 8) | self.buf[self.pos] as usize;
                self.pos += 1;
            }
            len
        };
        let content = self
            .buf
            .get(self.pos..self.pos + len)
            .ok_or_else(|| anyhow::anyhow!("rsa public key der truncated"))?;
        self.pos += len;
        Ok((tag, content))
    }
}

/// 大端字节去前导零（全零归一为单个 0x00；RSA 分量恒非零，防御性兜底）。
fn strip_leading_zeros(bytes: &[u8]) -> Vec<u8> {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    if first == bytes.len() {
        vec![0]
    } else {
        bytes[first..].to_vec()
    }
}

/// 解析 DER `RSAPublicKey ::= SEQUENCE { INTEGER n, INTEGER e }`，返回
/// 无前导零的大端 (n, e) 裸字节（JWK n/e 形态）。只认本结构，形态不符
/// 一律报错。`RsaSigningKey::public_key_der()` 与
/// `RsaPublicKey::as_der()` 输出均为此结构。
pub fn rsa_der_to_n_e(der: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut outer = DerReader { buf: der, pos: 0 };
    let (tag, content) = outer.tlv()?;
    if tag != 0x30 {
        anyhow::bail!("rsa public key der: expected SEQUENCE, got tag {tag:#04x}");
    }
    let mut inner = DerReader { buf: content, pos: 0 };
    let (tag, n) = inner.tlv()?;
    if tag != 0x02 {
        anyhow::bail!("rsa public key der: expected INTEGER n, got tag {tag:#04x}");
    }
    let (tag, e) = inner.tlv()?;
    if tag != 0x02 {
        anyhow::bail!("rsa public key der: expected INTEGER e, got tag {tag:#04x}");
    }
    Ok((strip_leading_zeros(n), strip_leading_zeros(e)))
}

/// 签名密钥集 → JWKS 文档 `{"keys":[...]}`（密钥轮换场景全部在列，
/// 发行侧 jwks.json 端点与客户端侧缓存同用）。
pub fn public_jwks(keys: &[SigningKey]) -> Value {
    json!({ "keys": keys.iter().map(SigningKey::public_jwk).collect::<Vec<Value>>() })
}

/// JWK → 验证密钥：按 `kty` 分流——EC 要求 P-256 且 x/y 各 32 字节定宽
/// （JWK 约定）；RSA 走 n/e 大端字节构造。未知 `kty` / 缺分量 / 长度
/// 不符一律报错。
pub fn jwk_to_verify_key(jwk: &Value) -> anyhow::Result<JwtVerifyKey> {
    let kty = jwk
        .get("kty")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("jwk missing 'kty' field"))?;
    match kty {
        "EC" => {
            let crv = jwk
                .get("crv")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("ec jwk missing 'crv' field"))?;
            if crv != "P-256" {
                anyhow::bail!("unsupported ec curve '{crv}': only P-256 is supported");
            }
            let x = b64_decode(jwk, "x")?;
            let y = b64_decode(jwk, "y")?;
            if x.len() != 32 || y.len() != 32 {
                anyhow::bail!(
                    "p256 jwk x/y must be exactly 32 bytes, got {}/{}",
                    x.len(),
                    y.len()
                );
            }
            let pk = P256PublicKey::from_bytes(&[x, y].concat())?;
            Ok(JwtVerifyKey::Es256(pk))
        }
        "RSA" => {
            let n = b64_decode(jwk, "n")?;
            let e = b64_decode(jwk, "e")?;
            let pk = RsaPublicKey::from_n_e(&n, &e)?;
            Ok(JwtVerifyKey::Rs256(pk))
        }
        other => anyhow::bail!("unsupported jwk kty '{other}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::{encode, JwtValidation, JwtSignKey};
    use serde_json::json;

    /// 十六进制字符串 → 字节（测试向量载体形态；输入恒为偶数长度）。
    fn hex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).expect("utf8"), 16).expect("hex"))
            .collect()
    }

    // RFC 7515 A.3（ES256）官方向量：x/y 公钥分量 + 完整 JWS。
    const EC_X: &str = "7fcdce2770f6c45d4183cbee6fdb4b7b580733357be9ef13bacf6e3c7bd15445";
    const EC_Y: &str = "c7f144cd1bbd9b7e872cdfedb9eeb9f4b3695d6ea90b24ad8a4623288588e5ad";
    const EC_TOKEN: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";

    // openssl 一次性生成的 P-256 固定向量 PKCS#8（与 crypto.rs 测试同源）。
    const EC_PKCS8: &str = "308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b02010104204a54456804dc18b47ea7bdbf2e3bdc1397ee059ee6b137f0704ff4458bc79be2a144034200047b178277569af30d3f0ff1008e5cd90e9b9cbe7bf5d63e465b717fca60a8614f1f7c6fcf0c9dc804d150e865c659e9dc3c89456e78a29a25db89b36a3a26fd85";
    const EC_PKCS8_PUB_SEC1: &str = "047b178277569af30d3f0ff1008e5cd90e9b9cbe7bf5d63e465b717fca60a8614f1f7c6fcf0c9dc804d150e865c659e9dc3c89456e78a29a25db89b36a3a26fd85";

    // RFC 7520 §4.1（RS256）官方 JWK 私钥全分量（n/e/d/p/q/dp/dq/qi，与
    // crypto.rs 测试同源；n 首位 0x9f 覆盖 DER INTEGER 补 0x00 路径）。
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

    /// RFC 7520 §4.1 JWK 私钥分量 → PKCS#8 v1 DER（结构与 crypto.rs
    /// 测试同款：`SEQUENCE { 0, rsaEncryption OID + NULL, OCTET STRING
    /// { RSAPrivateKey } }`）。
    fn rs_pkcs8_from_rfc7520_components() -> Vec<u8> {
        const RSA_ALG_ID: &[u8] = &[
            0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
            0x00,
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

    #[test]
    fn ec_from_pkcs8_jwk_roundtrip() {
        // 固定 EC PKCS#8 向量 → SigningKey → JWK 分量与官方公钥一致 →
        // 转回验证密钥 → 签发/验签闭环
        let signing = SigningKey::from_pkcs8_p256(&hex(EC_PKCS8), "ec-1").expect("from_pkcs8");
        let jwk = signing.public_jwk();
        assert_eq!(jwk["kty"], "EC");
        assert_eq!(jwk["crv"], "P-256");
        assert_eq!(jwk["alg"], "ES256");
        assert_eq!(jwk["use"], "sig");
        assert_eq!(jwk["kid"], "ec-1");
        let sec1 = hex(EC_PKCS8_PUB_SEC1);
        assert_eq!(URL_SAFE_NO_PAD.decode(jwk["x"].as_str().unwrap()).unwrap(), &sec1[1..33]);
        assert_eq!(URL_SAFE_NO_PAD.decode(jwk["y"].as_str().unwrap()).unwrap(), &sec1[33..65]);
        let vk = jwk_to_verify_key(&jwk).expect("to verify key");
        let claims = json!({ "sub": "u1", "exp": 4_102_444_800u64 });
        let token = encode(signing.jwt_sign_key(), Some("ec-1"), &claims).expect("encode");
        let decoded: Value =
            crate::jwt::decode(&vk, &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded["sub"], "u1");
    }

    #[test]
    fn ec_generated_kid_auto_and_roundtrip() {
        let signing = SigningKey::generate_p256();
        // kid 自动生成非空且两次生成互不相同（随机/thumbprint 均满足互异）
        assert!(!signing.kid().is_empty());
        assert_ne!(signing.kid(), SigningKey::generate_p256().kid());
        let jwk = signing.public_jwk();
        let vk = jwk_to_verify_key(&jwk).expect("to verify key");
        let claims = json!({ "sub": "u1", "exp": 4_102_444_800u64 });
        let token = encode(signing.jwt_sign_key(), Some(signing.kid()), &claims).expect("encode");
        // header 带 kid
        let header_b64 = token.split('.').next().expect("header");
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header_b64).unwrap()).unwrap();
        assert_eq!(header["kid"], signing.kid());
        let decoded: Value =
            crate::jwt::decode(&vk, &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded["sub"], "u1");
    }

    /// RFC 7515 A.3 官方 EC 公钥 JWK（hex 分量转 b64url 形态）。
    fn ec_official_jwk() -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(hex(EC_X)),
            "y": URL_SAFE_NO_PAD.encode(hex(EC_Y)),
        })
    }

    #[test]
    fn ec_official_vector_via_jwk() {
        // RFC 7515 A.3 官方 x/y JWK → 验证密钥 → 官方完整 JWS 可解
        //（exp 早已过期，关 exp 校验取 claims）
        let jwk = ec_official_jwk();
        let vk = jwk_to_verify_key(&jwk).expect("to verify key");
        let relaxed = JwtValidation {
            validate_exp: false,
            required_spec_claims: vec![],
            ..Default::default()
        };
        let claims: Value = crate::jwt::decode(&vk, EC_TOKEN, &relaxed).expect("decode");
        assert_eq!(claims["iss"], "joe");
    }

    #[test]
    fn rsa_pkcs8_jwk_roundtrip_and_der_parse() {
        // RFC 7520 §4.1 私钥分量拼 PKCS#8 → SigningKey → JWK n/e 与官方
        // 向量一致；导出公钥 DER 经 rsa_der_to_n_e 解出同组分；
        // JWK 转回验证密钥后官方签名输入可被签发-验签闭环
        let signing =
            SigningKey::from_pkcs8_rs256(&rs_pkcs8_from_rfc7520_components(), "rs-1")
                .expect("from_pkcs8");
        let jwk = signing.public_jwk();
        assert_eq!(jwk["kty"], "RSA");
        assert_eq!(jwk["alg"], "RS256");
        assert_eq!(jwk["use"], "sig");
        assert_eq!(jwk["kid"], "rs-1");
        assert_eq!(
            URL_SAFE_NO_PAD.decode(jwk["n"].as_str().unwrap()).unwrap(),
            hex(RS_N)
        );
        assert_eq!(
            URL_SAFE_NO_PAD.decode(jwk["e"].as_str().unwrap()).unwrap(),
            hex(RS_E)
        );
        let crate::jwt::JwtSignKey::Rs256(sk) = signing.jwt_sign_key() else {
            panic!("expected Rs256 signing key");
        };
        let (n, e) = rsa_der_to_n_e(&sk.public_key_der()).expect("parse der");
        assert_eq!(n, hex(RS_N));
        assert_eq!(e, hex(RS_E));
        let vk = jwk_to_verify_key(&jwk).expect("to verify key");
        let claims = json!({ "sub": "u1", "exp": 4_102_444_800u64 });
        let token =
            encode(&JwtSignKey::Rs256(sk.clone()), Some("rs-1"), &claims).expect("encode");
        let decoded: Value =
            crate::jwt::decode(&vk, &token, &JwtValidation::new()).expect("decode");
        assert_eq!(decoded["sub"], "u1");
    }

    /// 测试侧 DER RSAPublicKey 拼装（SEQUENCE { INTEGER n, INTEGER e }）。
    fn der_rsa_public_key(n: &[u8], e: &[u8]) -> Vec<u8> {
        der_sequence(&[&der_integer(n), &der_integer(e)])
    }

    #[test]
    fn rsa_der_to_n_e_small_and_rejections() {
        // 小分量手工 DER：n=0xAC、e=3
        let der = der_rsa_public_key(&[0xac], &[0x03]);
        let (n, e) = rsa_der_to_n_e(&der).expect("parse");
        assert_eq!(n, vec![0xac]);
        assert_eq!(e, vec![0x03]);
        // 首位 ≥0x80 的 n（补 0x00 前导语义）解析后去前导零
        let der = der_rsa_public_key(&[0x00, 0x9f, 0x81], &[0x01, 0x00, 0x01]);
        let (n, e) = rsa_der_to_n_e(&der).expect("parse");
        assert_eq!(n, vec![0x9f, 0x81]);
        assert_eq!(e, vec![0x01, 0x00, 0x01]);
        // 全零 n 防御性归一为单 0x00
        let der = der_rsa_public_key(&[0x00, 0x00], &[0x03]);
        let (n, _) = rsa_der_to_n_e(&der).expect("parse");
        assert_eq!(n, vec![0]);
        // 非 SEQUENCE / 缺 INTEGER / 截断均拒绝
        assert!(rsa_der_to_n_e(&[0x02, 0x01, 0x00]).is_err());
        let bad = der_sequence(&[&der_integer(&[0xac])]);
        assert!(rsa_der_to_n_e(&bad).is_err());
        assert!(rsa_der_to_n_e(&der[..der.len() - 1]).is_err());
        assert!(rsa_der_to_n_e(&[]).is_err());
    }

    #[test]
    fn unsupported_and_malformed_jwk_rejected() {
        // 未知 kty / 缺 kty
        assert!(jwk_to_verify_key(&json!({ "kty": "oct", "k": "abc" })).is_err());
        assert!(jwk_to_verify_key(&json!({ "x": "aa" })).is_err());
        // EC 缺 crv / 缺 y / y 长度不符 / 错曲线
        assert!(jwk_to_verify_key(&json!({ "kty": "EC", "x": EC_X })).is_err());
        assert!(jwk_to_verify_key(&json!({ "kty": "EC", "crv": "P-256", "x": EC_X })).is_err());
        assert!(jwk_to_verify_key(&json!({
            "kty": "EC", "crv": "P-256", "x": EC_X, "y": "aa"
        }))
        .is_err());
        let mut wrong_crv = ec_official_jwk();
        wrong_crv["crv"] = json!("P-384");
        assert!(jwk_to_verify_key(&wrong_crv).is_err());
        // RSA 缺分量 / 非法 b64url
        assert!(jwk_to_verify_key(&json!({ "kty": "RSA" })).is_err());
        assert!(jwk_to_verify_key(&json!({ "kty": "RSA", "n": "!!", "e": "AQAB" })).is_err());
        // 官方 EC 向量可构造（x/y 为 b64url 形态）
        assert!(jwk_to_verify_key(&ec_official_jwk()).is_ok());
    }

    #[test]
    fn public_jwks_shape() {
        let k1 = SigningKey::generate_p256();
        let k2 = SigningKey::generate_p256();
        let jwks = public_jwks(&[k1.clone(), k2.clone()]);
        let keys = jwks["keys"].as_array().expect("keys array");
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0]["kid"], k1.kid());
        assert_eq!(keys[1]["kid"], k2.kid());
        // 空 key 集也是合法 JWKS 形态
        assert_eq!(public_jwks(&[])["keys"].as_array().expect("keys").len(), 0);
    }
}
