//! HTTP Message Signatures（RFC 9421）模块（feature = "signatures"）。
//!
//! 提供请求级签名生成与验证：按 RFC 8941（Structured Fields）序列化
//! `Signature-Input` / `Signature` 头，对"签名基"（signature base）做
//! Ed25519、ECDSA P-256 或后量子 ML-DSA（FIPS 204）签名。算法标识遵循
//! RFC 9421 注册名：`alg = "ed25519" | "p256" | "ml-dsa-44" | "ml-dsa-65"
//! | "ml-dsa-87"`（ML-DSA 为 IANA 注册中的后量子扩展）。
//!
//! 头形态（RFC 8941 Dictionary，签名参数挂在内列表闭括号之后）：
//!
//! ```text
//! Signature-Input: sig1=("@method" "@path" "content-type");created=1700000000;alg="ed25519";keyid="k1"
//! Signature: sig1=:<标准 base64 签名>:
//! ```
//!
//! 签名基构造（RFC 9421 §2.5）：按 covered components 顺序逐行
//! `"组件名": 值`（`\n` 连接，末行不带换行），并以
//! `"@signature-params": ("组件" ...);created=...;...` 收尾——值为
//! `Signature-Input` 中该条目的完整内列表序列化（含组件清单与参数），
//! 把 created/keyid/alg/nonce 与组件清单一并纳入签名保护。验证端从
//! `Signature-Input` 头原文提取该序列化产物重建基线，任何对头的篡改
//! （含参数顺序、组件增删）都会导致验签失败。
//!
//! 支持的 derived components：
//! - `@method`：HTTP 方法（大写）
//! - `@target-uri`：简化形态 = `req.url_path` + `?raw_query`。注意：与
//!   RFC 9421 的绝对 URI 形态不同，本实现以相对形态参与签名——收发双方
//!   使用同库即可闭环；跨实现互通时需在对端完成相应适配。
//! - `@authority`：Host 头值
//! - `@path`：`req.url_path`
//! - `@query`：含 `?` 前缀；无查询串时为 `?`
//!
//! 普通头组件：头名一律小写化后查找（查头本身大小写不敏感）；缺失头
//! 直接报错，不静默跳过。现 API 头为单值，多值头逗号合并语义不适用
//! （与 RFC 9421 的 `, ` 折叠规则差异见各自实现的 doc）。内列表成员
//! 不支持逐项参数（RFC 9421 的 `;key=`/`;trailer` 等字段标志），
//! 出现即报错。
//!
//! body 完整性：covered components 含 `content-digest` 时，签名端自动按
//! RFC 9530 形态计算并写入 `Content-Digest: sha-256=:<base64>:`，验证端
//! 重算比对——篡改 body 会导致验签失败。仅支持 `sha-256` 算法标识；
//! 其他 digest 算法条目忽略、缺失报错。
//!
//! 时间窗口：`created` 晚于当前时间或早于 `now - max_age_secs` 判失败；
//! `expires`（如有）早于当前时间判失败。时钟正向偏移容忍为 0。
//!
//! 解析健壮性：RFC 8941 parser 为手写字节级子集实现（dictionary /
//! inner list / 参数 / 字符串转义 / 整数 / token / byte sequence），全程
//! 无 unwrap、无越界索引，畸形输入一律返回错误。
//!
//! 后端可用性（2026-12-14 拍板）：非对称签名/验签面（`SigningKey` /
//! `VerifyingKey` / `sign_request` / `verify_request`）属后端独占能力，
//! 仅 `aws-lc` 或 `ring` 启用时编译，无加密后端构建整体缺席（禁用而非
//! 报错）；RFC 8941 解析/序列化与 Content-Digest 的 sha-256 计算不依赖
//! 后端（sha-256 由 RustCrypto 纯 Rust 实现兜底），保留编译。

use base64::engine::general_purpose::{STANDARD, STANDARD_PAD_INDIFFERENT};
use base64::Engine;

#[cfg(any(feature = "aws-lc", feature = "ring"))]
use std::sync::Arc;

// 加密后端库别名（aws-lc / ring 双后端同形 API，见 crate::crypto 模块文档）
#[cfg(any(feature = "aws-lc", feature = "ring"))]
use crate::crypto::backend;

/// 签名密钥（Ed25519、ECDSA P-256 或 ML-DSA-44/65/87）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone)]
pub enum SigningKey {
    Ed25519(Arc<backend::signature::Ed25519KeyPair>),
    P256(Arc<backend::signature::EcdsaKeyPair>),
    MlDsa(crate::crypto::MlDsaKeyPair),
}

/// 验证密钥（与 [`SigningKey`] 同构）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone)]
pub enum VerifyingKey {
    Ed25519(crate::crypto::Ed25519PublicKey),
    P256(crate::crypto::P256PublicKey),
    MlDsa(crate::crypto::MlDsaPublicKey),
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl VerifyingKey {
    /// 从标准 base64（含 padding）编码的 32 字节 Ed25519 公钥构造。
    pub fn from_ed25519_public_base64(s: &str) -> anyhow::Result<Self> {
        let bytes = b64_decode_std(s)?;
        Ok(Self::Ed25519(crate::crypto::Ed25519PublicKey::from_bytes(
            &bytes,
        )?))
    }

    /// 从标准 base64 编码的 P-256 公钥构造。接受未压缩 SEC1（65 字节，
    /// `public_key_base64` 的输出形态）、压缩 SEC1（33 字节）与裸 X||Y
    /// （64 字节）三种形态。
    pub fn from_p256_public_base64(s: &str) -> anyhow::Result<Self> {
        let bytes = b64_decode_std(s)?;
        Ok(Self::P256(crate::crypto::P256PublicKey::from_bytes(
            &bytes,
        )?))
    }

    /// 从标准 base64 编码的 ML-DSA 公钥构造（原始公钥字节：44=1312 /
    /// 65=1952 / 87=2592 字节）。
    pub fn from_mldsa_public_base64(
        alg: crate::crypto::MlDsaAlgorithm,
        s: &str,
    ) -> anyhow::Result<Self> {
        let bytes = b64_decode_std(s)?;
        Ok(Self::MlDsa(crate::crypto::MlDsaPublicKey::from_bytes(
            alg, &bytes,
        )?))
    }

    /// 密钥类型对应的 RFC 9421 alg 标识（"ed25519" / "p256" /
    /// "ml-dsa-44" / "ml-dsa-65" / "ml-dsa-87"）。
    fn alg_name(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => "ed25519",
            Self::P256(_) => "p256",
            Self::MlDsa(key) => key.algorithm().as_rfc9421_name(),
        }
    }

    /// 对消息验签（fixed 64 字节 r||s / Ed25519 原生形态 / ML-DSA 原生形态）。
    fn verify_msg(&self, msg: &[u8], sig_bytes: &[u8]) -> anyhow::Result<()> {
        match self {
            Self::Ed25519(key) => key.verify(msg, sig_bytes),
            Self::P256(key) => key.verify(msg, sig_bytes),
            Self::MlDsa(key) => key.verify(msg, sig_bytes),
        }
    }
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl SigningKey {
    /// 从 32 字节种子构造 Ed25519 密钥。
    pub fn from_ed25519_seed(seed: &[u8; 32]) -> anyhow::Result<Self> {
        let key = backend::signature::Ed25519KeyPair::from_seed_unchecked(seed)
            .map_err(|_| anyhow::anyhow!("invalid ed25519 seed"))?;
        Ok(Self::Ed25519(Arc::new(key)))
    }

    /// 从 hex（大小写均可、偶数长度、32 字节明文标量）构造 P-256 密钥。
    pub fn from_p256_secret_hex(hex: &str) -> anyhow::Result<Self> {
        let scalar = decode_hex(hex)?;
        if scalar.len() != 32 {
            anyhow::bail!("p256 secret must be exactly 32 bytes");
        }
        // 裸 32 字节标量包成 PKCS#8 PrivateKeyInfo DER（双后端统一入口，
        // ring 无 RFC 5915 形态构造）：version=0、AlgorithmIdentifier
        // （ecPublicKey + prime256v1）、privateKey OCTET STRING 内嵌
        // RFC 5915 ECPrivateKey（version=1、标量、[0] namedCurve 参数）。
        // ring 的 from_pkcs8 还强制要求 [1] publicKey 字段：公钥经 p256
        // 点乘推导后拼入（aws-lc 不要求，跳过推导省一次点乘）。
        #[cfg(feature = "ring")]
        let pubkey = {
            use p256::elliptic_curve::sec1::ToSec1Point as _;
            let sk = p256::SecretKey::from_slice(&scalar)
                .map_err(|_| anyhow::anyhow!("invalid p256 secret scalar"))?;
            sk.public_key().to_uncompressed_point().as_slice().to_vec()
        };

        // 头部（79 字节）+ 标量 + [0] parameters（aws）；ring 侧加长以
        // 容纳 [1] publicKey BIT STRING
        #[cfg(not(feature = "ring"))]
        let pkcs8 = {
            let mut v = Vec::with_capacity(79);
            v.extend_from_slice(&[
                0x30, 0x4d, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
                0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
                0x04, 0x33, 0x30, 0x31, 0x02, 0x01, 0x01, 0x04, 0x20,
            ]);
            v.extend_from_slice(&scalar);
            v.extend_from_slice(&[
                0xa0, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
            ]);
            v
        };
        // ring 形态：ECPrivateKey 带 [1] publicKey（RFC 5915 完整形态）。
        // 公钥恒为未压缩 SEC1 65 字节，各段长度全部定值：
        // [1] = a1 44 03 42 00 || 65B；ECPrivateKey SEQUENCE 内容
        // 3+34+12+70 = 119（30 77）；OCTET STRING 内容 = 2+119 = 121
        // （04 79）；外层 SEQUENCE 内容 = 3+21+123 = 147 > 127 → 长度
        // 长格式 81 93，总长 150。
        #[cfg(feature = "ring")]
        let pkcs8 = {
            let mut v = Vec::with_capacity(150);
            v.extend_from_slice(&[
                0x30, 0x81, 0x93, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48,
                0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01,
                0x07, 0x04, 0x79, 0x30, 0x77, 0x02, 0x01, 0x01, 0x04, 0x20,
            ]);
            v.extend_from_slice(&scalar);
            v.extend_from_slice(&[
                0xa0, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
            ]);
            v.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00]);
            v.extend_from_slice(&pubkey);
            debug_assert_eq!(v.len(), 150);
            v
        };
        // 两库 from_pkcs8 签名有差：aws-lc 2 参（fork 后去掉 rng），
        // ring 3 参（RFC 6979 之外的构造熵，P-256 构造实际不用）
        #[cfg(feature = "aws-lc")]
        let key = backend::signature::EcdsaKeyPair::from_pkcs8(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &pkcs8,
        )
        .map_err(|_| anyhow::anyhow!("invalid p256 secret scalar"))?;
        #[cfg(feature = "ring")]
        let key = backend::signature::EcdsaKeyPair::from_pkcs8(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &pkcs8,
            &backend::rand::SystemRandom::new(),
        )
        .map_err(|_| anyhow::anyhow!("invalid p256 secret scalar"))?;
        Ok(Self::P256(Arc::new(key)))
    }

    /// 从 32 字节种子确定性构造 ML-DSA 密钥。
    pub fn from_mldsa_seed(
        alg: crate::crypto::MlDsaAlgorithm,
        seed: &[u8; 32],
    ) -> anyhow::Result<Self> {
        Ok(Self::MlDsa(crate::crypto::MlDsaKeyPair::from_seed(
            alg, seed,
        )?))
    }

    /// 随机生成 Ed25519 密钥（测试/引导用）。
    pub fn generate_ed25519() -> Self {
        let seed: [u8; 32] = rand::random();
        Self::Ed25519(Arc::new(
            backend::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
                .expect("random 32-byte seed is always a valid ed25519 seed"),
        ))
    }

    /// 公钥的标准 base64（STANDARD 字母表、带 padding）形态，供对端
    /// 构造验证密钥：Ed25519 为 32 字节公钥；P-256 为未压缩 SEC1 点
    /// （65 字节）；ML-DSA 为原始公钥字节（44/65/87 = 1312/1952/2592）。
    pub fn public_key_base64(&self) -> String {
        use backend::signature::KeyPair as _;
        match self {
            Self::Ed25519(key) => STANDARD.encode(key.public_key().as_ref()),
            Self::P256(key) => STANDARD.encode(p256_public_sec1(key)),
            Self::MlDsa(key) => STANDARD.encode(key.public_key_bytes()),
        }
    }

    /// 密钥类型对应的 RFC 9421 alg 标识（"ed25519" / "p256" /
    /// "ml-dsa-44" / "ml-dsa-65" / "ml-dsa-87"）。
    fn alg_name(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => "ed25519",
            Self::P256(_) => "p256",
            Self::MlDsa(key) => key.algorithm().as_rfc9421_name(),
        }
    }

    /// 对消息签名，输出 fixed 64 字节 r||s（P-256，RFC 6979 确定性
    /// nonce）、64 字节原生形态（Ed25519）或 ML-DSA 原生形态。
    fn sign_msg(&self, msg: &[u8]) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Ed25519(key) => Ok(key.sign(msg).as_ref().to_vec()),
            Self::P256(key) => {
                let sig = key
                    .sign(&backend::rand::SystemRandom::new(), msg)
                    .map_err(|_| anyhow::anyhow!("p256 signing failed"))?;
                Ok(sig.as_ref().to_vec())
            }
            Self::MlDsa(key) => key.sign(msg),
        }
    }
}

/// P-256 公钥导出为未压缩 SEC1 点（65 字节，0x04 前缀）。
/// ring 的 `public_key()` 直接返回该形态；aws-lc 经 AsBigEndian 间接取。
#[cfg(feature = "aws-lc")]
fn p256_public_sec1(key: &backend::signature::EcdsaKeyPair) -> Vec<u8> {
    use backend::encoding::{AsBigEndian as _, EcPublicKeyUncompressedBin};
    use backend::signature::KeyPair as _;
    let uncompressed: EcPublicKeyUncompressedBin = key
        .public_key()
        .as_be_bytes()
        .expect("P-256 public key always exports uncompressed form");
    uncompressed.as_ref().to_vec()
}

#[cfg(feature = "ring")]
fn p256_public_sec1(key: &backend::signature::EcdsaKeyPair) -> Vec<u8> {
    use backend::signature::KeyPair as _;
    key.public_key().as_ref().to_vec()
}

/// RFC 9421 签名参数。
#[derive(Clone, Debug)]
pub struct SignatureParams {
    /// covered components 名单（"@method" 等 derived 与普通头名）。
    pub components: Vec<String>,
    pub keyid: String,
    /// `"ed25519" | "p256"`（RFC 9421 注册名；空串按密钥类型自动补全）。
    pub alg: String,
    /// unix 秒。
    pub created: u64,
    pub expires: Option<u64>,
    pub nonce: Option<String>,
}

impl SignatureParams {
    /// sign_request 使用的条目标签：keyid 小写化后若恰为合法 SF key 字符
    /// 集则直接用作标签，否则（含 URI 形态 keyid、空串）回退 "sig1"。
    /// 标签只用于两头条目配对，与 keyid 参数本身独立；本模块每请求生成
    /// 一组签名头，同名标签不会互相覆盖。
    fn label(&self) -> String {
        let lc = self.keyid.trim().to_ascii_lowercase();
        if !lc.is_empty() && validate_sf_key(&lc).is_ok() {
            lc
        } else {
            "sig1".to_string()
        }
    }
}

/// Signature-Input 头名。
const HEADER_INPUT: &str = "Signature-Input";
/// Signature 头名。
const HEADER_SIG: &str = "Signature";

/// 对请求生成 `Signature-Input` / `Signature` 头（写回 req）。
///
/// 行为约定：
/// - covered components 一律小写化后参与签名；
/// - 组件解析（含缺失头）失败即返回错误；
/// - covered components 含 `content-digest` 时自动重算并覆盖该头
///   （sha-256，RFC 9530 形态）；
/// - `params.alg` 为空串时按密钥类型自动补全；与密钥类型不符时报错。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
pub fn sign_request(
    req: &mut crate::HttpRequest,
    key: &SigningKey,
    params: &SignatureParams,
) -> anyhow::Result<()> {
    let alg = if params.alg.is_empty() {
        key.alg_name()
    } else {
        params.alg.as_str()
    };
    if alg != key.alg_name() {
        anyhow::bail!(
            "alg '{}' does not match key type '{}'",
            alg,
            key.alg_name()
        );
    }
    if params.components.is_empty() {
        anyhow::bail!("covered components must not be empty");
    }
    let label = params.label();
    let components: Vec<String> = params
        .components
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .collect();

    // content-digest：签名前重算写入（body 完整性保护）
    if components.iter().any(|c| c == "content-digest") {
        let digest = sha256_b64(&req.body);
        req.set_header("Content-Digest", format!("sha-256=:{digest}:"));
    }

    // 逐组件解析值（缺失头报错），构建签名基
    let mut base = String::new();
    for comp in &components {
        let value = resolve_component(req, comp)?;
        if !base.is_empty() {
            base.push('\n');
        }
        base.push_str(&sf_serialize_string(comp));
        base.push_str(": ");
        base.push_str(&value);
    }
    // @signature-params 基线值 = 内列表完整序列化（含参数），与
    // Signature-Input 中 `label=` 之后的字节一致
    let sig_params = build_sf_params(params, alg);
    let inner_list =
        sf_serialize_inner_list(&components, &sig_params);
    base.push_str("\n\"@signature-params\": ");
    base.push_str(&inner_list);

    // Signature-Input: label=(...)；params... / Signature: label=:b64:
    let input_value = format!("{label}={inner_list}");
    let sig_b64 = STANDARD.encode(key.sign_msg(base.as_bytes())?);
    let sig_value = format!("{label}=:{sig_b64}:");
    req.set_header(HEADER_INPUT, input_value);
    req.set_header(HEADER_SIG, sig_value);
    Ok(())
}

/// 验证请求上的 `Signature-Input` / `Signature` 头。
///
/// 校验顺序：头齐全 → RFC 8941 解析 → 取两头的同名条目（多条目时取
/// 第一个匹配标签）→ created/expires 时间窗口 → alg 与密钥类型一致性 →
/// covered components 可解析 → content-digest（如覆盖）与 body 比对 →
/// 重算签名基验签。成功返回 `(keyid, covered components)`（均已小写化）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
pub fn verify_request(
    req: &crate::HttpRequest,
    key: &VerifyingKey,
    max_age_secs: u64,
) -> anyhow::Result<(String, Vec<String>)> {
    let input_value = req
        .get_header(HEADER_INPUT)
        .ok_or_else(|| anyhow::anyhow!("missing {HEADER_INPUT} header"))?;
    let sig_value = req
        .get_header(HEADER_SIG)
        .ok_or_else(|| anyhow::anyhow!("missing {HEADER_SIG} header"))?;
    let inputs = parse_dictionary(input_value)?;
    let sigs = parse_dictionary(sig_value)?;

    let (label, inner, sig_entry) = inputs
        .iter()
        .find_map(|(k, v)| {
            let inner = v.as_inner_list()?;
            let sig = sigs
                .iter()
                .find(|(sk, _)| sk.as_str() == k)
                .map(|(_, sv)| sv)?;
            Some((k.clone(), inner, sig))
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no matching signature label between {HEADER_INPUT} and {HEADER_SIG}"
            )
        })?;

    // 时间窗口
    let now = chrono::Utc::now().timestamp().max(0) as u64;
    let created = param_u64(&inner.params, "created")?
        .ok_or_else(|| anyhow::anyhow!("signature parameter 'created' is required"))?;
    if created > now {
        anyhow::bail!("signature 'created' is in the future");
    }
    if now - created > max_age_secs {
        anyhow::bail!("signature 'created' is outside the accepted window");
    }
    if let Some(expires) = param_u64(&inner.params, "expires")? {
        if expires < now {
            anyhow::bail!("signature has expired");
        }
    }

    // alg 与密钥类型一致性（声明了才校验；未声明由验签本身兜底）
    if let Some(alg) = param_string(&inner.params, "alg")? {
        if !alg.is_empty() && alg != key.alg_name() {
            anyhow::bail!(
                "signature alg '{}' does not match verifying key type '{}'",
                alg,
                key.alg_name()
            );
        }
    }
    let keyid = param_string(&inner.params, "keyid")?.unwrap_or_default();

    // covered components：全部必须是字符串（或 token）形态且可解析
    let mut components = Vec::with_capacity(inner.items.len());
    for item in &inner.items {
        let name = match item {
            SfItem::String(s) | SfItem::Token(s) => s.to_ascii_lowercase(),
            _ => anyhow::bail!("covered component identifier must be a string"),
        };
        resolve_component(req, &name)
            .map_err(|e| anyhow::anyhow!("covered component '{name}' cannot be resolved: {e}"))?;
        components.push(name);
    }

    // content-digest 与 body 比对（如覆盖）
    if components.iter().any(|c| c == "content-digest") {
        verify_content_digest(req)?;
    }

    // 重算签名基并验签（@signature-params 基线值取头原文序列化产物）
    let mut base = String::new();
    for name in &components {
        let value = resolve_component(req, name)?;
        if !base.is_empty() {
            base.push('\n');
        }
        base.push_str(&sf_serialize_string(name));
        base.push_str(": ");
        base.push_str(&value);
    }
    base.push_str("\n\"@signature-params\": ");
    base.push_str(&inner.params_raw);

    let sig_bytes = sig_entry
        .as_byte_seq()
        .ok_or_else(|| {
            anyhow::anyhow!("{HEADER_SIG} entry '{label}' is not a byte sequence")
        })?;
    key.verify_msg(base.as_bytes(), sig_bytes)?;
    Ok((keyid, components))
}

// ---------- 组件解析与签名基 ----------

/// 解析单个 covered component 的值（组件名已小写化）。
fn resolve_component(req: &crate::HttpRequest, name: &str) -> anyhow::Result<String> {
    match name {
        "@method" => Ok(req.method.to_string()),
        "@target-uri" => Ok(match req.raw_query() {
            Some(q) => format!("{}?{}", req.url_path, q),
            None => req.url_path.to_string(),
        }),
        "@authority" => req
            .get_header_host()
            .map(|v| v.trim().to_string())
            .ok_or_else(|| anyhow::anyhow!("missing Host header for @authority")),
        "@path" => Ok(req.url_path.to_string()),
        "@query" => Ok(match req.raw_query() {
            Some(q) => format!("?{q}"),
            None => "?".to_string(),
        }),
        n if n.starts_with('@') => anyhow::bail!("unknown derived component '{n}'"),
        n => req
            .get_header(n)
            .map(|v| v.trim().to_string())
            .ok_or_else(|| anyhow::anyhow!("missing header '{n}'")),
    }
}

/// 签名参数 → RFC 8941 参数列表（固定顺序：created, expires, nonce, alg, keyid）。
fn build_sf_params(params: &SignatureParams, alg: &str) -> Vec<SfParam> {
    let mut out = vec![SfParam {
        name: "created".to_string(),
        value: SfItem::Integer(params.created as i64),
    }];
    if let Some(expires) = params.expires {
        out.push(SfParam {
            name: "expires".to_string(),
            value: SfItem::Integer(expires as i64),
        });
    }
    if let Some(nonce) = &params.nonce {
        out.push(SfParam {
            name: "nonce".to_string(),
            value: SfItem::String(nonce.clone()),
        });
    }
    out.push(SfParam {
        name: "alg".to_string(),
        value: SfItem::String(alg.to_string()),
    });
    out.push(SfParam {
        name: "keyid".to_string(),
        value: SfItem::String(params.keyid.clone()),
    });
    out
}

// ---------- content-digest（sha-256，RFC 9530 形态） ----------

fn sha256_b64(data: &[u8]) -> String {
    STANDARD.encode(crate::crypto::sha256(data))
}

/// 校验 Content-Digest 头与请求 body 一致（仅识别 sha-256 条目，
/// 其他算法条目忽略；头缺失或无 sha-256 条目报错）。
fn verify_content_digest(req: &crate::HttpRequest) -> anyhow::Result<()> {
    let value = req
        .get_header("content-digest")
        .ok_or_else(|| anyhow::anyhow!("missing Content-Digest header"))?;
    let expected = crate::crypto::sha256(&req.body);
    let mut found = false;
    for entry in value.split(',') {
        let entry = entry.trim();
        let Some((name, val)) = entry.split_once('=') else {
            anyhow::bail!("malformed Content-Digest entry '{entry}'");
        };
        if !name.trim().eq_ignore_ascii_case("sha-256") {
            continue;
        }
        let val = val.trim();
        let Some(encoded) = val.strip_prefix(':').and_then(|v| v.strip_suffix(':')) else {
            anyhow::bail!("malformed Content-Digest sha-256 entry (expect ':base64:')");
        };
        let got = b64_decode_std(encoded)?;
        if got.as_slice() != expected {
            anyhow::bail!("content-digest mismatch: request body was modified");
        }
        found = true;
    }
    if !found {
        anyhow::bail!("Content-Digest has no sha-256 entry");
    }
    Ok(())
}

// ---------- 编解码小工具 ----------

fn b64_decode_std(s: &str) -> anyhow::Result<Vec<u8>> {
    STANDARD_PAD_INDIFFERENT
        .decode(s.trim())
        .map_err(|e| anyhow::anyhow!("invalid base64: {e}"))
}

fn decode_hex(s: &str) -> anyhow::Result<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        anyhow::bail!("hex string must have even length");
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = hex_val(bytes[i]).ok_or_else(|| anyhow::anyhow!("invalid hex digit"))?;
        let lo = hex_val(bytes[i + 1]).ok_or_else(|| anyhow::anyhow!("invalid hex digit"))?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

// ---------- RFC 8941 Structured Fields（解析子集） ----------

/// Structured Fields 值类型（解析所需子集）。
#[derive(Clone, Debug, PartialEq)]
enum SfItem {
    Integer(i64),
    String(String),
    Token(String),
    ByteSeq(Vec<u8>),
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq)]
struct SfParam {
    name: String,
    value: SfItem,
}

/// 内列表：Signature-Input 条目值。`params_raw` 为该条目值的完整原文
/// （从 '(' 起、含内列表与闭括号后的参数，到最后一个参数结束），
/// 即 `@signature-params` 基线行的值。
#[derive(Clone, Debug)]
struct SfInnerList {
    items: Vec<SfItem>,
    params: Vec<SfParam>,
    params_raw: String,
}

/// 字典成员值：内列表或裸项。
#[derive(Clone, Debug)]
enum SfDictValue {
    InnerList(SfInnerList),
    /// 裸项（Signature 头的 byte sequence 等；裸项自身的参数解析后忽略）
    Item(SfItem),
}

impl SfDictValue {
    fn as_inner_list(&self) -> Option<&SfInnerList> {
        match self {
            Self::InnerList(l) => Some(l),
            _ => None,
        }
    }

    fn as_byte_seq(&self) -> Option<&[u8]> {
        match self {
            Self::Item(SfItem::ByteSeq(b)) => Some(b),
            _ => None,
        }
    }
}

/// 解析 RFC 8941 Dictionary（子集）：返回 (key, value) 序列，key 已小写化。
/// 畸形输入返回错误，不 panic。
fn parse_dictionary(input: &str) -> anyhow::Result<Vec<(String, SfDictValue)>> {
    let mut p = Parser::new(input.as_bytes());
    let mut out = Vec::new();
    loop {
        p.skip_ows();
        let key = p.parse_key()?;
        p.skip_ows();
        if p.peek() != Some(b'=') {
            anyhow::bail!("dictionary member '{}' missing '='", key);
        }
        p.bump();
        p.skip_ows();
        let value = p.parse_member_value()?;
        out.push((key, value));
        p.skip_ows();
        match p.peek() {
            None => break,
            Some(b',') => {
                p.bump();
                if p.peek().is_none() {
                    anyhow::bail!("dictionary has trailing comma");
                }
            }
            Some(_) => anyhow::bail!("unexpected character after dictionary member"),
        }
    }
    Ok(out)
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a [u8]) -> Self {
        Self { s, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn skip_ows(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn skip_sp(&mut self) {
        while self.peek() == Some(b' ') {
            self.pos += 1;
        }
    }

    /// 解析字典键（首字符字母或 '_'，其余字母数字 _-.；宽限大写并小写化）。
    fn parse_key(&mut self) -> anyhow::Result<String> {
        let start = self.pos;
        match self.peek() {
            Some(c) if c.is_ascii_alphabetic() || c == b'_' => self.pos += 1,
            _ => anyhow::bail!("invalid dictionary key at offset {}", self.pos),
        }
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let key = std::str::from_utf8(&self.s[start..self.pos])
            .map_err(|_| anyhow::anyhow!("dictionary key is not valid UTF-8"))?
            .to_ascii_lowercase();
        Ok(key)
    }

    /// 字典成员值：'(' 开头为内列表（参数在闭括号后），否则裸项。
    fn parse_member_value(&mut self) -> anyhow::Result<SfDictValue> {
        if self.peek() == Some(b'(') {
            let raw_start = self.pos;
            let items = self.parse_inner_list()?;
            let params = self.parse_params()?;
            let raw_end = self.pos;
            let params_raw = std::str::from_utf8(&self.s[raw_start..raw_end])
                .map_err(|_| anyhow::anyhow!("inner list is not valid UTF-8"))?
                .to_string();
            Ok(SfDictValue::InnerList(SfInnerList {
                items,
                params,
                params_raw,
            }))
        } else {
            let item = self.parse_item()?;
            // 裸项参数（如 `:b64:;x=1`）解析后忽略：Signature 条目不使用参数
            if self.peek() == Some(b';') {
                let _params = self.parse_params()?;
            }
            Ok(SfDictValue::Item(item))
        }
    }

    /// 内列表成员序列：`("a" "b")`。闭括号后的列表参数由调用方解析。
    /// 成员级逐项参数不支持（本子集的限制），出现即报错。
    fn parse_inner_list(&mut self) -> anyhow::Result<Vec<SfItem>> {
        self.bump(); // '('
        let mut items = Vec::new();
        loop {
            self.skip_sp();
            match self.peek() {
                Some(b')') => {
                    self.pos += 1;
                    return Ok(items);
                }
                None => anyhow::bail!("unterminated inner list"),
                _ => {}
            }
            items.push(self.parse_item()?);
            if self.peek() == Some(b';') {
                anyhow::bail!("parameters on inner list members are not supported");
            }
            // 分隔空格交由循环头跳过；此处只接受下一成员起始或闭括号
            match self.peek() {
                Some(b' ') | Some(b')') => {}
                _ => anyhow::bail!(
                    "expected ' ' or ')' after inner list member at offset {}",
                    self.pos
                ),
            }
        }
    }

    /// 参数序列：`;name=value;name2=...`（缺 '=' 视为布尔 true）。
    /// 参数间宽容空格（规范化序列化不产生）；尾随空格经前瞻回退、
    /// 不计入成员值原文。
    fn parse_params(&mut self) -> anyhow::Result<Vec<SfParam>> {
        let mut out = Vec::new();
        loop {
            let save = self.pos;
            self.skip_ows();
            if self.peek() != Some(b';') {
                self.pos = save; // 尾随空格属于字典分隔区，不算成员值
                break;
            }
            self.bump();
            self.skip_sp();
            let name = self.parse_key()?;
            let save_after_name = self.pos;
            self.skip_sp();
            let value = if self.peek() == Some(b'=') {
                self.bump();
                self.skip_sp();
                self.parse_item()?
            } else {
                // 裸布尔参数；名称后的空格回退（不属于成员值原文）
                self.pos = save_after_name;
                SfItem::Boolean(true)
            };
            validate_sf_key(&name)?;
            out.push(SfParam { name, value });
        }
        Ok(out)
    }

    /// 单个裸项（不含参数）。
    fn parse_item(&mut self) -> anyhow::Result<SfItem> {
        match self.peek() {
            Some(b'"') => self.parse_string(),
            Some(b':') => self.parse_byte_seq(),
            Some(b'?') => self.parse_boolean(),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_integer(),
            Some(c) if c.is_ascii_alphabetic() || c == b'*' => self.parse_token(),
            _ => anyhow::bail!("invalid structured field item at offset {}", self.pos),
        }
    }

    /// 字符串：支持 `\"` 与 `\\` 转义，禁止控制字符。
    fn parse_string(&mut self) -> anyhow::Result<SfItem> {
        self.bump(); // '"'
        let mut out = Vec::new();
        loop {
            match self.bump() {
                None => anyhow::bail!("unterminated string"),
                Some(b'"') => break,
                Some(b'\\') => match self.bump() {
                    Some(b'"') => out.push(b'"'),
                    Some(b'\\') => out.push(b'\\'),
                    _ => anyhow::bail!("invalid string escape"),
                },
                Some(c) => {
                    if c < 0x20 || c == 0x7f {
                        anyhow::bail!("control character in string");
                    }
                    out.push(c);
                }
            }
        }
        let s = String::from_utf8(out).map_err(|_| anyhow::anyhow!("string is not valid UTF-8"))?;
        Ok(SfItem::String(s))
    }

    /// byte sequence：`:base64:`（宽容 padding；仅标准字母表）。
    fn parse_byte_seq(&mut self) -> anyhow::Result<SfItem> {
        self.bump(); // ':'
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c == b':' {
                break;
            }
            if !(c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=') {
                anyhow::bail!("invalid character in byte sequence");
            }
            self.pos += 1;
        }
        if self.peek() != Some(b':') {
            anyhow::bail!("unterminated byte sequence");
        }
        let raw = std::str::from_utf8(&self.s[start..self.pos])
            .map_err(|_| anyhow::anyhow!("byte sequence is not valid UTF-8"))?;
        let bytes = b64_decode_std(raw)?;
        self.pos += 1;
        Ok(SfItem::ByteSeq(bytes))
    }

    /// 布尔：`?0` / `?1`。
    fn parse_boolean(&mut self) -> anyhow::Result<SfItem> {
        self.bump(); // '?'
        match self.bump() {
            Some(b'0') => Ok(SfItem::Boolean(false)),
            Some(b'1') => Ok(SfItem::Boolean(true)),
            _ => anyhow::bail!("invalid boolean"),
        }
    }

    /// 整数：可选 '-' + 数字（≤15 位，i64 范围）；小数不支持。
    fn parse_integer(&mut self) -> anyhow::Result<SfItem> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let mut digits = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.pos += 1;
                digits += 1;
                if digits > 15 {
                    anyhow::bail!("integer too long");
                }
            } else {
                break;
            }
        }
        if digits == 0 {
            anyhow::bail!("invalid integer");
        }
        if self.peek() == Some(b'.') {
            anyhow::bail!("decimal numbers are not supported");
        }
        let raw = std::str::from_utf8(&self.s[start..self.pos])
            .map_err(|_| anyhow::anyhow!("integer is not valid UTF-8"))?;
        let v: i64 = raw
            .parse()
            .map_err(|_| anyhow::anyhow!("integer out of range"))?;
        Ok(SfItem::Integer(v))
    }

    /// token：首字符字母或 '*'，其余为 RFC 8941 token 字符集。
    fn parse_token(&mut self) -> anyhow::Result<SfItem> {
        let start = self.pos;
        self.pos += 1; // 首字符已判定合法
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'/'
                        | b':'
                )
            {
                self.pos += 1;
            } else {
                break;
            }
        }
        let t = std::str::from_utf8(&self.s[start..self.pos])
            .map_err(|_| anyhow::anyhow!("token is not valid UTF-8"))?;
        Ok(SfItem::Token(t.to_string()))
    }
}

/// SF key 字符集校验（首字符字母/下划线，其余字母数字及 _-.）。
fn validate_sf_key(s: &str) -> anyhow::Result<()> {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => anyhow::bail!("invalid key: bad first character"),
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
            anyhow::bail!("invalid key character '{c}'");
        }
    }
    Ok(())
}

// ---------- RFC 8941 序列化（sign 端） ----------

/// SF 字符串序列化（转义 `\` 与 `"`）。
fn sf_serialize_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// 内列表完整序列化：`("a" "b");p=1;q="x"`（参数挂闭括号之后，
/// RFC 8941 §4.3 形态；无参数时无分号段）。同时用作
/// `@signature-params` 基线行值。
fn sf_serialize_inner_list(items: &[String], params: &[SfParam]) -> String {
    let mut out = String::from("(");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&sf_serialize_string(item));
    }
    out.push(')');
    out.push_str(&sf_serialize_params(params));
    out
}

/// 参数序列化：`;created=1700000000;keyid="k"`（不带括号）。
fn sf_serialize_params(params: &[SfParam]) -> String {
    let mut out = String::new();
    for p in params {
        out.push(';');
        out.push_str(&p.name);
        match &p.value {
            SfItem::Boolean(true) => {}
            SfItem::Boolean(false) => out.push_str("=?0"),
            SfItem::Integer(v) => out.push_str(&format!("={v}")),
            SfItem::String(s) => {
                out.push('=');
                out.push_str(&sf_serialize_string(s));
            }
            SfItem::Token(t) => {
                out.push('=');
                out.push_str(t);
            }
            SfItem::ByteSeq(b) => {
                out.push_str("=:");
                out.push_str(&STANDARD.encode(b));
                out.push(':');
            }
        }
    }
    out
}

// ---------- 参数提取 ----------

fn param_u64(params: &[SfParam], name: &str) -> anyhow::Result<Option<u64>> {
    params
        .iter()
        .find(|p| p.name == name)
        .map(|p| match &p.value {
            SfItem::Integer(v) if *v >= 0 => Ok(*v as u64),
            SfItem::Integer(v) => {
                anyhow::bail!("parameter '{name}' must be non-negative, got {v}")
            }
            _ => anyhow::bail!("parameter '{name}' must be an integer"),
        })
        .transpose()
}

fn param_string(params: &[SfParam], name: &str) -> anyhow::Result<Option<String>> {
    params
        .iter()
        .find(|p| p.name == name)
        .map(|p| match &p.value {
            SfItem::String(s) | SfItem::Token(s) => Ok(s.clone()),
            _ => anyhow::bail!("parameter '{name}' must be a string"),
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_multi_entries_with_params() {
        let input =
            r#"sig1=("@method" "@path");created=1700000000;keyid="k\"1", sig2=:aGVsbG8=:"#;
        let out = parse_dictionary(input).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "sig1");
        let inner = out[0].1.as_inner_list().unwrap();
        assert_eq!(inner.items.len(), 2);
        assert_eq!(inner.items[0], SfItem::String("@method".to_string()));
        assert_eq!(inner.params.len(), 2);
        assert_eq!(
            inner.params_raw,
            r#"("@method" "@path");created=1700000000;keyid="k\"1""#
        );
        assert_eq!(out[1].0, "sig2");
        assert_eq!(out[1].1.as_byte_seq().unwrap(), b"hello");
    }

    #[test]
    fn parser_escapes_and_spaces() {
        let input = "  a = ( \"x\\\\y\" ) ; p = 42 ; q  ";
        let out = parse_dictionary(input).unwrap();
        assert_eq!(out.len(), 1);
        let inner = out[0].1.as_inner_list().unwrap();
        assert_eq!(inner.items[0], SfItem::String("x\\y".to_string()));
        assert_eq!(inner.params[0].value, SfItem::Integer(42));
        assert_eq!(inner.params[1].value, SfItem::Boolean(true));
        // 参数原文保留头内实际字节（含空格）
        assert_eq!(inner.params_raw, "( \"x\\\\y\" ) ; p = 42 ; q");
    }

    #[test]
    fn inner_list_without_params() {
        let out = parse_dictionary(r#"sig1=("a" "b")"#).unwrap();
        let inner = out[0].1.as_inner_list().unwrap();
        assert_eq!(inner.items.len(), 2);
        assert!(inner.params.is_empty());
        assert_eq!(inner.params_raw, "(\"a\" \"b\")");
    }

    #[test]
    fn parser_malformed_inputs_err() {
        for bad in [
            "sig1=(\"@method",    // 未闭合
            "sig1=(\"@method\"",  // 缺 ')'
            "sig1",               // 缺 '='
            "sig1=\"unterminated", // 未闭合字符串
            "sig1=(\"a\\x\")",    // 非法转义
            "sig1=:!!!:",         // 非法 base64
            "sig1=(1.5)",         // 小数不支持
            "=(",                 // 缺键
            "sig1=(),",           // 尾逗号
            "sig1=:aGVi",         // 未闭合 byte seq
            "si g=(\"a\")",       // 键内空格 → 成员后多余字符
            "sig1=(\"a\";p=1)",   // 成员级逐项参数不支持
            "sig1=()x",           // 成员后垃圾字符
        ] {
            assert!(parse_dictionary(bad).is_err(), "should reject: {bad:?}");
        }
    }

    #[test]
    fn serialize_params_roundtrip() {
        let params = vec![
            SfParam { name: "created".to_string(), value: SfItem::Integer(1700000000) },
            SfParam { name: "nonce".to_string(), value: SfItem::String("a\"b".to_string()) },
        ];
        let s = sf_serialize_params(&params);
        assert_eq!(s, ";created=1700000000;nonce=\"a\\\"b\"");
        // 内列表序列化产物再经解析器复解析，参数值与原文保持一致
        let whole = sf_serialize_inner_list(&["@method".to_string()], &params);
        let out = parse_dictionary(&format!("k={whole}")).unwrap();
        let inner = out[0].1.as_inner_list().unwrap();
        assert_eq!(inner.items.len(), 1);
        assert_eq!(inner.params, params);
        assert_eq!(inner.params_raw, whole);
    }

    #[test]
    fn base64_padding_indifferent() {
        // "hello" → aGVsbG8=（padded）/ aGVsbG8（unpadded）均可解码
        assert_eq!(b64_decode_std("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64_decode_std("aGVsbG8").unwrap(), b"hello");
        assert!(b64_decode_std("!!!").is_err());
    }

    #[test]
    fn hex_decode() {
        assert_eq!(decode_hex("00ff0A").unwrap(), vec![0x00, 0xff, 0x0a]);
        assert!(decode_hex("0f0").is_err());
        assert!(decode_hex("zz").is_err());
    }

    #[test]
    fn label_fallback() {
        let mut p = SignatureParams {
            components: vec!["@method".to_string()],
            keyid: String::new(),
            alg: String::new(),
            created: 0,
            expires: None,
            nonce: None,
        };
        assert_eq!(p.label(), "sig1");
        p.keyid = "https://example.com/keys/1".to_string(); // URI 形态回退
        assert_eq!(p.label(), "sig1");
        p.keyid = "Key-1".to_string(); // 合法 SF key 小写化
        assert_eq!(p.label(), "key-1");
    }
}

