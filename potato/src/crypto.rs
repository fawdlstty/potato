//! 统一加密原语与后量子算法（ML-KEM / ML-DSA）模块。
//!
//! 加密后端经 feature 二选一（互斥守门见 lib.rs；2026-12-04 拍板）：
//! - **`aws-lc`**（默认）：底层 `aws-lc-rs`；TLS/QUIC 层含后量子能力
//!   （ML-KEM kx 组 + ML-DSA 证书链验签）。
//! - **`ring`**：底层 `ring` + RustCrypto `ml-kem` / `ml-dsa`（ML 能力
//!   不裁剪，API 同名同签名）；TLS/QUIC 层为 ring provider 经典组
//!   （rustls ring provider 无 PQC kx 与 ML-DSA 验签，需 TLS 层 PQC 必须
//!   用 aws-lc 后端）。
//!
//! 无加密后端模式（2026-12-14 拍板）：std 树在 `aws-lc` 与 `ring` 均未
//! 启用时必须编译通过——通用原语四函数（`sha1` / `sha1_parts` /
//! `sha256` / `hmac_sha256`）回落 RustCrypto 纯 Rust 实现（sha1 / sha2 /
//! hmac 三 crate，输出字节与后端实现一致）；TLS provider、ML-KEM /
//! ML-DSA 与非对称签名随后端整体缺席（禁用而非报错），依赖 SSL 的
//! feature 由 lib.rs 的 compile_error 引导选后端。
//!
//! 公共 API 双后端同名同签名。原语层（digest/hmac/signature）两库为 API
//! fork、同名同形直通；ML 段字节形态（dk expanded / ek 与公钥原始字节 /
//! seed→密钥派生 / 签名与密文互通）由跨后端静态向量测试钉死
//! （`tests/test_ml_crypto.rs`）。
//!
//! 能力涵盖三层：
//! 1. **通用摘要与 MAC**：SHA-1（RFC 6455 WebSocket 握手兼容）、SHA-256、
//!    HMAC-SHA256；
//! 2. **FIPS 203 ML-KEM 密钥封装（加密）与 FIPS 204 ML-DSA 数字签名/验证**；
//! 3. **TLS/QUIC 统一 `CryptoProvider`**（`tls` feature）：aws-lc 后端在
//!    默认 provider 基础上优先启用后量子混合/纯 ML-KEM 密钥交换
//!    （`X25519MLKEM768`、`SECP256R1MLKEM768`、`MLKEM768`、`MLKEM1024`）
//!    并补齐 `ML-DSA-44/65/87` 证书私钥加载、TLS 1.3 握手签名与证书链
//!    验签；ring 后端原样返回 `crypto::ring::default_provider()`。

// 后端别名：原语层与下游（signatures.rs 等）统一经 `backend` 直通两库的
// fork 同形 API（digest/hmac/signature/rand 模块名与签名一致）。
#[cfg(feature = "aws-lc")]
pub use aws_lc_rs as backend;
#[cfg(feature = "ring")]
pub use ring as backend;

/// 加密后端再导出：测试/下游直接用底层原语（不经本模块包装层）时用。
/// 公共 API 随后端切换（aws-lc 模式 = `aws_lc_rs`，ring 模式 = `ring`）。
#[cfg(feature = "aws-lc")]
pub use aws_lc_rs;
#[cfg(feature = "ring")]
pub use ring;

// ---------------------------------------------------------------------------
// 通用原语（SHA-1 / SHA-256 / HMAC-SHA256）双路径实现：后端在（aws-lc /
// ring）经 `backend` fork 同形 API；后端不在回落 RustCrypto 纯 Rust 实现
// （sha1 / sha2 / hmac，no_std 兼容）。两路径输出字节一致，公共函数
// 签名不变。
// ---------------------------------------------------------------------------

#[cfg(any(feature = "aws-lc", feature = "ring"))]
mod primitives {
    use super::backend;

    pub(super) fn sha1(data: &[u8]) -> [u8; 20] {
        let d = backend::digest::digest(&backend::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
        let mut out = [0u8; 20];
        out.copy_from_slice(d.as_ref());
        out
    }

    pub(super) fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
        let mut ctx = backend::digest::Context::new(&backend::digest::SHA1_FOR_LEGACY_USE_ONLY);
        for p in parts {
            ctx.update(p);
        }
        let d = ctx.finish();
        let mut out = [0u8; 20];
        out.copy_from_slice(d.as_ref());
        out
    }

    pub(super) fn sha256(data: &[u8]) -> [u8; 32] {
        let d = backend::digest::digest(&backend::digest::SHA256, data);
        let mut out = [0u8; 32];
        out.copy_from_slice(d.as_ref());
        out
    }

    pub(super) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
        let hmac_key = backend::hmac::Key::new(backend::hmac::HMAC_SHA256, key);
        let tag = backend::hmac::sign(&hmac_key, message);
        let mut out = [0u8; 32];
        out.copy_from_slice(tag.as_ref());
        out
    }
}

#[cfg(not(any(feature = "aws-lc", feature = "ring")))]
mod primitives {
    use hmac::{Hmac, KeyInit as _, Mac as _};
    // sha1/sha2 0.11 共享同一 digest::Digest trait，一处导入即可
    use sha1::Digest as _;

    pub(super) fn sha1(data: &[u8]) -> [u8; 20] {
        let mut h = sha1::Sha1::new();
        h.update(data);
        let d = h.finalize();
        let mut out = [0u8; 20];
        out.copy_from_slice(d.as_slice());
        out
    }

    pub(super) fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
        let mut h = sha1::Sha1::new();
        for p in parts {
            h.update(p);
        }
        let d = h.finalize();
        let mut out = [0u8; 20];
        out.copy_from_slice(d.as_slice());
        out
    }

    pub(super) fn sha256(data: &[u8]) -> [u8; 32] {
        let mut h = sha2::Sha256::new();
        h.update(data);
        let d = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(d.as_slice());
        out
    }

    pub(super) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
        type HmacSha256 = Hmac<sha2::Sha256>;
        let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
        mac.update(message);
        let tag = mac.finalize().into_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(tag.as_slice());
        out
    }
}

/// 计算 SHA-1 摘要（20 字节；仅用于 WebSocket RFC 6455 等协议强制要求场景）。
pub fn sha1(data: &[u8]) -> [u8; 20] {
    primitives::sha1(data)
}

/// 分段计算 SHA-1 摘要（20 字节）。
pub fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
    primitives::sha1_parts(parts)
}

/// 计算 SHA-256 摘要（32 字节）。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    primitives::sha256(data)
}

/// 计算 HMAC-SHA256（32 字节）。
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    primitives::hmac_sha256(key, message)
}

// ---------------------------------------------------------------------------
// Ed25519 / ECDSA P-256 验证公钥（经典算法，与 ML-DSA 验证面同构）：
// 仅加密后端可用（2026-12-14 拍板）——非对称签名/验证属后端独占能力，
// 无后端构建随 signatures 非对称签名面整体缺席（禁用而非报错）
// ---------------------------------------------------------------------------

/// Ed25519 验证公钥（32 字节原始形态）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone, Debug)]
pub struct Ed25519PublicKey {
    bytes: [u8; 32],
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl Ed25519PublicKey {
    /// 从 32 字节原始公钥构造。
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
            anyhow::anyhow!("ed25519 public key must be exactly 32 bytes, got {}", bytes.len())
        })?;
        Ok(Self { bytes: arr })
    }

    /// 原始公钥字节。
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// 验证消息与签名（64 字节 Ed25519 原生形态）。
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> anyhow::Result<()> {
        backend::signature::UnparsedPublicKey::new(&backend::signature::ED25519, &self.bytes)
            .verify(message, sig)
            .map_err(|_| anyhow::anyhow!("ed25519 signature verification failed"))
    }
}

/// P-256 验证公钥（SEC1 点形态：未压缩 65 / 压缩 33 字节；64 字节裸 X||Y
/// 构造时自动补 `0x04` 前缀归一为未压缩形态）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone, Debug)]
pub struct P256PublicKey {
    sec1: Vec<u8>,
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl P256PublicKey {
    /// 从 SEC1（65/33 字节）或裸 X||Y（64 字节）公钥字节构造。
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        let sec1: Vec<u8> = match bytes.len() {
            65 | 33 => bytes.to_vec(),
            64 => {
                let mut v = Vec::with_capacity(65);
                v.push(0x04);
                v.extend_from_slice(bytes);
                v
            }
            n => anyhow::bail!("p256 public key must be 33/64/65 bytes, got {n}"),
        };
        Ok(Self { sec1 })
    }

    /// SEC1 点字节（未压缩或压缩形态）。
    pub fn as_bytes(&self) -> &[u8] {
        &self.sec1
    }

    /// 验证消息与签名（fixed 64 字节 r||s 形态）。
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> anyhow::Result<()> {
        backend::signature::UnparsedPublicKey::new(
            &backend::signature::ECDSA_P256_SHA256_FIXED,
            &self.sec1,
        )
        .verify(message, sig)
        .map_err(|_| anyhow::anyhow!("p256 signature verification failed"))
    }
}

// ---------------------------------------------------------------------------
// 非对称签名私钥（ES256 / RS256 签发面）与 RS256 验证公钥：与验证公钥同属
// 后端独占能力（无后端构建整体缺席，2026-12-14 拍板）。两后端签名 API 已
// 收敛为同形：ECDSA `sign(rng, msg) -> Signature`（FIXED 算法输出即固定宽
// r||s）；RSA `from_pkcs8(pkcs8)` 不再绑定编码、编码在 `sign` 时传入。差异
// 点按后端 cfg 分支：ECDSA keygen（aws-lc 直接 generate，ring 经
// generate_pkcs8 回灌）、RSA keygen（仅 aws-lc 提供）与签名缓冲长度取法。
// ---------------------------------------------------------------------------

/// ES256 签名私钥（P-256 ECDSA，`ECDSA_P256_SHA256_FIXED_SIGNING`），
/// 签名输出为固定宽 r||s 64 字节形态（与 JWS/ES256 约定一致）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone)]
pub struct P256SigningKey {
    inner: std::sync::Arc<backend::signature::EcdsaKeyPair>,
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl std::fmt::Debug for P256SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 私钥材料不落 Debug 输出
        f.debug_struct("P256SigningKey").finish_non_exhaustive()
    }
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl P256SigningKey {
    /// 生成新的 P-256 密钥对。
    #[cfg(feature = "aws-lc")]
    pub fn generate() -> anyhow::Result<Self> {
        let inner = backend::signature::EcdsaKeyPair::generate(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        )
        .map_err(|_| anyhow::anyhow!("failed to generate p256 key pair"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// 生成新的 P-256 密钥对（ring 无直接 keygen：`generate_pkcs8` 产出
    /// 含公钥的 PKCS#8 v1 文档后回灌 `from_pkcs8` 构造）。
    #[cfg(feature = "ring")]
    pub fn generate() -> anyhow::Result<Self> {
        let doc = backend::signature::EcdsaKeyPair::generate_pkcs8(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &backend::rand::SystemRandom::new(),
        )
        .map_err(|_| anyhow::anyhow!("failed to generate p256 key pair"))?;
        Self::from_pkcs8(doc.as_ref())
    }

    /// 从 PKCS#8 v1 DER 字节构造。
    ///
    /// 注意：ring 后端要求 `ECPrivateKey` 内含公钥字段（构造时校验公私钥
    /// 一致）；openssl 等常规工具导出的 EC PKCS#8 均含该字段。
    #[cfg(feature = "aws-lc")]
    pub fn from_pkcs8(pkcs8_der: &[u8]) -> anyhow::Result<Self> {
        let inner = backend::signature::EcdsaKeyPair::from_pkcs8(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8_der,
        )
        .map_err(|e| anyhow::anyhow!("invalid p256 PKCS#8 private key: {e}"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// 从 PKCS#8 v1 DER 字节构造（ring 版本附带系统随机源供 nonce 密钥派生）。
    #[cfg(feature = "ring")]
    pub fn from_pkcs8(pkcs8_der: &[u8]) -> anyhow::Result<Self> {
        let inner = backend::signature::EcdsaKeyPair::from_pkcs8(
            &backend::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8_der,
            &backend::rand::SystemRandom::new(),
        )
        .map_err(|e| anyhow::anyhow!("invalid p256 PKCS#8 private key: {e}"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// 派生对应的验证公钥（SEC1 未压缩点形态）。
    pub fn public_key(&self) -> P256PublicKey {
        use backend::signature::KeyPair as _;
        // 后端 ECDSA 公钥恒为合法 SEC1 未压缩点，同模块直构
        P256PublicKey {
            sec1: self.inner.public_key().as_ref().to_vec(),
        }
    }

    /// 对消息签名，返回固定宽 r||s 64 字节签名（ECDSA 随机 nonce，
    /// 同消息两次签名结果不同）。
    pub fn sign(&self, message: &[u8]) -> anyhow::Result<[u8; 64]> {
        let sig = self
            .inner
            .sign(&backend::rand::SystemRandom::new(), message)
            .map_err(|_| anyhow::anyhow!("p256 signing failed"))?;
        let bytes = sig.as_ref();
        let out: [u8; 64] = bytes.try_into().map_err(|_| {
            anyhow::anyhow!("p256 signature must be exactly 64 bytes, got {}", bytes.len())
        })?;
        Ok(out)
    }
}

/// RS256 签名私钥（RSASSA-PKCS1-v1_5 + SHA-256；签名确定性输出，
/// 签名长度 = 模长字节数）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone)]
pub struct RsaSigningKey {
    inner: std::sync::Arc<backend::signature::RsaKeyPair>,
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl std::fmt::Debug for RsaSigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 私钥材料不落 Debug 输出
        f.debug_struct("RsaSigningKey").finish_non_exhaustive()
    }
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl RsaSigningKey {
    /// 从 PKCS#8 v1 DER 字节构造（两后端 API 同形：不绑定签名编码，
    /// 编码在 `sign` 时以 `RSA_PKCS1_SHA256` 传入）。
    pub fn from_pkcs8(pkcs8_der: &[u8]) -> anyhow::Result<Self> {
        let inner = backend::signature::RsaKeyPair::from_pkcs8(pkcs8_der)
            .map_err(|e| anyhow::anyhow!("invalid RSA PKCS#8 private key: {e}"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// 生成新的 RSA 密钥对（ring 后端无 RSA keygen，仅 aws-lc 提供；
    /// `bits` 支持 2048/3072/4096/8192）。
    #[cfg(feature = "aws-lc")]
    pub fn generate(bits: usize) -> anyhow::Result<Self> {
        use backend::rsa::KeySize;
        let size = match bits {
            2048 => KeySize::Rsa2048,
            3072 => KeySize::Rsa3072,
            4096 => KeySize::Rsa4096,
            8192 => KeySize::Rsa8192,
            _ => anyhow::bail!("unsupported RSA key size {bits}: expected 2048/3072/4096/8192"),
        };
        let inner = backend::signature::RsaKeyPair::generate(size)
            .map_err(|_| anyhow::anyhow!("failed to generate RSA-{bits} key pair"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// 对消息签名（RSASSA-PKCS1-v1_5 确定性输出，同消息两次签名逐字节一致）。
    pub fn sign(&self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
        // 签名缓冲长度 = 模长：ring 走 `PublicKey::modulus_len()`（trait
        // `signature::KeyPair` 派生公钥）；aws-lc 走固有的
        // `KeyPair::public_modulus_len()`（其 `PublicKey::modulus_len` 需
        // ring-io feature，不依赖传递默认 feature）
        #[cfg(feature = "ring")]
        let sig_len = {
            use backend::signature::KeyPair as _;
            self.inner.public_key().modulus_len()
        };
        #[cfg(feature = "aws-lc")]
        let sig_len = self.inner.public_modulus_len();
        let mut sig = vec![0u8; sig_len];
        self.inner
            .sign(
                &backend::signature::RSA_PKCS1_SHA256,
                &backend::rand::SystemRandom::new(),
                message,
                &mut sig,
            )
            .map_err(|_| anyhow::anyhow!("rs256 signing failed"))?;
        Ok(sig)
    }

    /// 导出 DER RSAPublicKey（RFC 8017）形态公钥字节。
    pub fn public_key_der(&self) -> Vec<u8> {
        use backend::signature::KeyPair as _;
        self.inner.public_key().as_ref().to_vec()
    }
}

/// RS256 验证公钥（内部存 DER RSAPublicKey（RFC 8017）形态）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
#[derive(Clone, Debug)]
pub struct RsaPublicKey {
    der: Vec<u8>,
}

#[cfg(any(feature = "aws-lc", feature = "ring"))]
impl RsaPublicKey {
    /// 从 DER RSAPublicKey 字节构造（不做结构预解析，形态错误在 verify 时报错）。
    pub fn from_der(der: &[u8]) -> anyhow::Result<Self> {
        if der.is_empty() {
            anyhow::bail!("rsa public key must not be empty");
        }
        Ok(Self { der: der.to_vec() })
    }

    /// 从大端模数 n 与指数 e 构造（JWK 路径：base64url 解出的裸大端字节，
    /// 手工拼装 DER `RSAPublicKey ::= SEQUENCE { INTEGER n, INTEGER e }`；
    /// n 剥离前导零、剥离后首位 ≥0x80 时补 0x00 前导保持正整数语义）。
    pub fn from_n_e(n: &[u8], e: &[u8]) -> anyhow::Result<Self> {
        if n.is_empty() {
            anyhow::bail!("rsa modulus must not be empty");
        }
        if e.is_empty() {
            anyhow::bail!("rsa exponent must not be empty");
        }
        let der = der_sequence(&[&der_integer(n), &der_integer(e)]);
        Ok(Self { der })
    }

    /// DER RSAPublicKey 字节。
    pub fn as_der(&self) -> &[u8] {
        &self.der
    }

    /// 验证消息与签名（RSASSA-PKCS1-v1_5 + SHA-256，2048~8192 位密钥）。
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> anyhow::Result<()> {
        backend::signature::UnparsedPublicKey::new(
            &backend::signature::RSA_PKCS1_2048_8192_SHA256,
            &self.der,
        )
        .verify(message, sig)
        .map_err(|_| anyhow::anyhow!("rs256 signature verification failed"))
    }
}

// DER 编码基元（`from_n_e` 拼装 RSAPublicKey 用；测试复用同组函数拼 PKCS#8）：

/// DER 长度八位组（<0x80 短形态，否则 0x80|字节数 + 大端长度）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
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

/// DER UNSIGNED INTEGER（剥离前导零；全零归一为 `02 01 00`；剥离后首位
/// ≥0x80 补 0x00 前导避免负数语义）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let stripped = &bytes[first..];
    if stripped.is_empty() {
        // 零值：内容为单个 0x00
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

/// DER SEQUENCE（依次拼接各成员并前置总长）。
#[cfg(any(feature = "aws-lc", feature = "ring"))]
fn der_sequence(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut out = vec![0x30u8];
    out.extend_from_slice(&der_len_octets(total));
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

// ---------------------------------------------------------------------------
// FIPS 203 ML-KEM（密钥封装 / 后量子加密协商）与 FIPS 204 ML-DSA（后量子
// 数字签名与验证）：公共枚举双后端共用，密钥类型随后端各一份实现
// ---------------------------------------------------------------------------

/// ML-KEM 参数集（FIPS 203）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MlKemAlgorithm {
    /// ML-KEM-512（NIST 1 级安全）
    MlKem512,
    /// ML-KEM-768（NIST 3 级安全）
    MlKem768,
    /// ML-KEM-1024（NIST 5 级安全）
    MlKem1024,
}

/// ML-DSA 参数集（FIPS 204）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MlDsaAlgorithm {
    /// ML-DSA-44（NIST 2 级安全）
    MlDsa44,
    /// ML-DSA-65（NIST 3 级安全）
    MlDsa65,
    /// ML-DSA-87（NIST 5 级安全）
    MlDsa87,
}

// ---------------------------------------------------------------------------
// aws-lc 后端实现（默认）
// ---------------------------------------------------------------------------

#[cfg(feature = "aws-lc")]
mod ml_aws {
    use aws_lc_rs::{kem, signature};
    pub use super::{MlDsaAlgorithm, MlKemAlgorithm};

    impl MlKemAlgorithm {
        fn as_aws_alg(self) -> &'static kem::Algorithm<kem::AlgorithmId> {
            match self {
                Self::MlKem512 => &kem::ML_KEM_512,
                Self::MlKem768 => &kem::ML_KEM_768,
                Self::MlKem1024 => &kem::ML_KEM_1024,
            }
        }

        /// 标准算法名（`"ML-KEM-512"` / `"ML-KEM-768"` / `"ML-KEM-1024"`）。
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::MlKem512 => "ML-KEM-512",
                Self::MlKem768 => "ML-KEM-768",
                Self::MlKem1024 => "ML-KEM-1024",
            }
        }
    }

    impl MlDsaAlgorithm {
        pub(crate) fn as_signing_alg(self) -> &'static signature::PqdsaSigningAlgorithm {
            match self {
                Self::MlDsa44 => &signature::ML_DSA_44_SIGNING,
                Self::MlDsa65 => &signature::ML_DSA_65_SIGNING,
                Self::MlDsa87 => &signature::ML_DSA_87_SIGNING,
            }
        }

        pub(crate) fn as_verify_alg(self) -> &'static signature::PqdsaVerificationAlgorithm {
            match self {
                Self::MlDsa44 => &signature::ML_DSA_44,
                Self::MlDsa65 => &signature::ML_DSA_65,
                Self::MlDsa87 => &signature::ML_DSA_87,
            }
        }

        /// 标准算法名（`"ML-DSA-44"` / `"ML-DSA-65"` / `"ML-DSA-87"`）。
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::MlDsa44 => "ML-DSA-44",
                Self::MlDsa65 => "ML-DSA-65",
                Self::MlDsa87 => "ML-DSA-87",
            }
        }

        /// RFC 9421 / 小写算法名（`"ml-dsa-44"` / `"ml-dsa-65"` / `"ml-dsa-87"`）。
        pub const fn as_rfc9421_name(self) -> &'static str {
            match self {
                Self::MlDsa44 => "ml-dsa-44",
                Self::MlDsa65 => "ml-dsa-65",
                Self::MlDsa87 => "ml-dsa-87",
            }
        }
    }

    /// ML-KEM 解封装私钥（接收方持有）。
    pub struct MlKemDecapsulationKey {
        alg: MlKemAlgorithm,
        inner: kem::DecapsulationKey<kem::AlgorithmId>,
    }

    impl std::fmt::Debug for MlKemDecapsulationKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlKemDecapsulationKey")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlKemDecapsulationKey {
        /// 生成新的 ML-KEM 密钥对。
        pub fn generate(alg: MlKemAlgorithm) -> anyhow::Result<Self> {
            let inner = kem::DecapsulationKey::generate(alg.as_aws_alg())
                .map_err(|_| anyhow::anyhow!("failed to generate {} key", alg.as_str()))?;
            Ok(Self { alg, inner })
        }

        /// 从原始解封装私钥字节构造（FIPS 203 expanded 形态：
        /// 512=1632 / 768=2400 / 1024=3168 字节）。
        ///
        /// 注意：由此构造的密钥无法派生封装公钥（`encapsulation_key()`
        /// 返回错误）；需要公钥请单独持久化 `to_bytes()` 于封装公钥。
        pub fn from_bytes(alg: MlKemAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let inner = kem::DecapsulationKey::new(alg.as_aws_alg(), bytes)
                .map_err(|_| anyhow::anyhow!("invalid {} decapsulation key", alg.as_str()))?;
            Ok(Self { alg, inner })
        }

        /// 导出原始解封装私钥字节（FIPS 203 expanded 形态）。
        pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
            let bytes = self
                .inner
                .key_bytes()
                .map_err(|_| {
                    anyhow::anyhow!("failed to export {} decapsulation key", self.alg.as_str())
                })?;
            Ok(bytes.as_ref().to_vec())
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlKemAlgorithm {
            self.alg
        }

        /// 派生对应的封装公钥（`from_bytes` 构造的密钥返回错误）。
        pub fn encapsulation_key(&self) -> anyhow::Result<MlKemEncapsulationKey> {
            let inner = self
                .inner
                .encapsulation_key()
                .map_err(|_| {
                    anyhow::anyhow!("failed to derive {} encapsulation key", self.alg.as_str())
                })?;
            Ok(MlKemEncapsulationKey {
                alg: self.alg,
                inner,
            })
        }

        /// 使用私钥对密文解封装，恢复 32 字节共享密钥。
        pub fn decapsulate(&self, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
            let ss = self
                .inner
                .decapsulate(kem::Ciphertext::from(ciphertext))
                .map_err(|_| anyhow::anyhow!("{} decapsulation failed", self.alg.as_str()))?;
            Ok(ss.as_ref().to_vec())
        }
    }

    /// ML-KEM 封装公钥（发送方持有）。
    pub struct MlKemEncapsulationKey {
        alg: MlKemAlgorithm,
        inner: kem::EncapsulationKey<kem::AlgorithmId>,
    }

    impl std::fmt::Debug for MlKemEncapsulationKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlKemEncapsulationKey")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlKemEncapsulationKey {
        /// 从原始封装公钥字节构造（512=800 / 768=1184 / 1024=1568 字节）。
        pub fn from_bytes(alg: MlKemAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let inner = kem::EncapsulationKey::new(alg.as_aws_alg(), bytes)
                .map_err(|_| anyhow::anyhow!("invalid {} encapsulation key", alg.as_str()))?;
            Ok(Self { alg, inner })
        }

        /// 导出原始封装公钥字节。
        pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
            let bytes = self
                .inner
                .key_bytes()
                .map_err(|_| {
                    anyhow::anyhow!("failed to export {} encapsulation key", self.alg.as_str())
                })?;
            Ok(bytes.as_ref().to_vec())
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlKemAlgorithm {
            self.alg
        }

        /// 封装生成 `(ciphertext, shared_secret)`。
        pub fn encapsulate(&self) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
            let (ct, ss) = self
                .inner
                .encapsulate()
                .map_err(|_| anyhow::anyhow!("{} encapsulation failed", self.alg.as_str()))?;
            Ok((ct.as_ref().to_vec(), ss.as_ref().to_vec()))
        }
    }

    /// ML-DSA 签名密钥对。
    #[derive(Clone)]
    pub struct MlDsaKeyPair {
        alg: MlDsaAlgorithm,
        inner: std::sync::Arc<signature::PqdsaKeyPair>,
    }

    impl std::fmt::Debug for MlDsaKeyPair {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaKeyPair")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlDsaKeyPair {
        /// 生成新的 ML-DSA 密钥对。
        pub fn generate(alg: MlDsaAlgorithm) -> anyhow::Result<Self> {
            let inner = signature::PqdsaKeyPair::generate(alg.as_signing_alg())
                .map_err(|_| anyhow::anyhow!("failed to generate {} key pair", alg.as_str()))?;
            Ok(Self {
                alg,
                inner: std::sync::Arc::new(inner),
            })
        }

        /// 从 32 字节种子确定性构造 ML-DSA 密钥对。
        pub fn from_seed(alg: MlDsaAlgorithm, seed: &[u8; 32]) -> anyhow::Result<Self> {
            let inner = signature::PqdsaKeyPair::from_seed(alg.as_signing_alg(), seed)
                .map_err(|_| anyhow::anyhow!("invalid {} seed", alg.as_str()))?;
            Ok(Self {
                alg,
                inner: std::sync::Arc::new(inner),
            })
        }

        /// 从 PKCS#8 DER 字节构造 ML-DSA 密钥对。
        pub fn from_pkcs8(alg: MlDsaAlgorithm, pkcs8: &[u8]) -> anyhow::Result<Self> {
            let inner = signature::PqdsaKeyPair::from_pkcs8(alg.as_signing_alg(), pkcs8)
                .map_err(|_| anyhow::anyhow!("invalid {} PKCS#8 private key", alg.as_str()))?;
            Ok(Self {
                alg,
                inner: std::sync::Arc::new(inner),
            })
        }

        /// 导出 PKCS#8 v1 DER 编码私钥。
        pub fn to_pkcs8(&self) -> anyhow::Result<Vec<u8>> {
            let doc = self
                .inner
                .to_pkcs8v1()
                .map_err(|_| {
                    anyhow::anyhow!("failed to encode {} key to PKCS#8", self.alg.as_str())
                })?;
            Ok(doc.as_ref().to_vec())
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlDsaAlgorithm {
            self.alg
        }

        /// 返回原始公钥字节。
        pub fn public_key_bytes(&self) -> &[u8] {
            use signature::KeyPair as _;
            self.inner.public_key().as_ref()
        }

        /// 返回对应的验证公钥。
        pub fn public_key(&self) -> MlDsaPublicKey {
            MlDsaPublicKey {
                alg: self.alg,
                bytes: self.public_key_bytes().to_vec(),
            }
        }

        /// 对消息签名，返回原始 ML-DSA 签名字节。
        pub fn sign(&self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
            let mut sig = vec![0u8; self.alg.as_signing_alg().signature_len()];
            let len = self
                .inner
                .sign(message, &mut sig)
                .map_err(|_| anyhow::anyhow!("{} signing failed", self.alg.as_str()))?;
            sig.truncate(len);
            Ok(sig)
        }
    }

    /// ML-DSA 验证公钥。
    #[derive(Clone)]
    pub struct MlDsaPublicKey {
        alg: MlDsaAlgorithm,
        bytes: Vec<u8>,
    }

    impl std::fmt::Debug for MlDsaPublicKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaPublicKey")
                .field("alg", &self.alg)
                .field("len", &self.bytes.len())
                .finish()
        }
    }

    impl MlDsaPublicKey {
        /// 从原始公钥字节构造并校验长度。
        pub fn from_bytes(alg: MlDsaAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let expected = alg.as_signing_alg().public_key_len();
            if bytes.len() != expected {
                anyhow::bail!(
                    "{} public key must be exactly {} bytes, got {}",
                    alg.as_str(),
                    expected,
                    bytes.len()
                );
            }
            Ok(Self {
                alg,
                bytes: bytes.to_vec(),
            })
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlDsaAlgorithm {
            self.alg
        }

        /// 返回原始公钥字节。
        pub fn as_bytes(&self) -> &[u8] {
            &self.bytes
        }

        /// 验证消息与签名。
        pub fn verify(&self, message: &[u8], sig: &[u8]) -> anyhow::Result<()> {
            let pk = signature::UnparsedPublicKey::new(self.alg.as_verify_alg(), &self.bytes);
            pk.verify(message, sig)
                .map_err(|_| anyhow::anyhow!("{} signature verification failed", self.alg.as_str()))
        }
    }
}

// ---------------------------------------------------------------------------
// ring 后端实现：通用 ML 经 RustCrypto ml-kem 0.3 / ml-dsa 0.1（类型级
// 参数 + enum dispatch），API 与 aws-lc 版同名同签名。dk 字节统一为
// FIPS 203 expanded 形态（与 aws-lc 一致，经 from/to_expanded_bytes 换算）。
// ---------------------------------------------------------------------------

#[cfg(feature = "ring")]
// expanded 编码 API 被 ml-kem 标记 deprecated，但 aws-lc `key_bytes()` 即
// expanded 形态，双后端互通必须走它（macro dk_from_expanded / to_bytes）
#[allow(deprecated)]
mod ml_ring {
    use ml_dsa::{MlDsa44, MlDsa65, MlDsa87};
    use ml_kem::{MlKem512, MlKem768, MlKem1024};
    pub use super::{MlDsaAlgorithm, MlKemAlgorithm};

    // ml-kem / ml-dsa 的能力全部挂 trait：显式引入（ExpandedKeyEncoding 为
    // deprecated API——aws-lc key_bytes() 即 expanded 形态，互通必须保留）
    use ml_kem::{
        Decapsulate as _, Encapsulate as _, ExpandedKeyEncoding as _, KeyExport as _,
        Kem as _,
    };
    use ml_dsa::{Generate as _, signature::Keypair as _, signature::Verifier as _};

    impl MlKemAlgorithm {
        /// 标准算法名（`"ML-KEM-512"` / `"ML-KEM-768"` / `"ML-KEM-1024"`）。
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::MlKem512 => "ML-KEM-512",
                Self::MlKem768 => "ML-KEM-768",
                Self::MlKem1024 => "ML-KEM-1024",
            }
        }
    }

    impl MlDsaAlgorithm {
        /// 标准算法名（`"ML-DSA-44"` / `"ML-DSA-65"` / `"ML-DSA-87"`）。
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::MlDsa44 => "ML-DSA-44",
                Self::MlDsa65 => "ML-DSA-65",
                Self::MlDsa87 => "ML-DSA-87",
            }
        }

        /// RFC 9421 / 小写算法名（`"ml-dsa-44"` / `"ml-dsa-65"` / `"ml-dsa-87"`）。
        pub const fn as_rfc9421_name(self) -> &'static str {
            match self {
                Self::MlDsa44 => "ml-dsa-44",
                Self::MlDsa65 => "ml-dsa-65",
                Self::MlDsa87 => "ml-dsa-87",
            }
        }
    }

    // ------------------------- ML-KEM -------------------------

    /// 解封装私钥 expanded 字节 → 私钥（FIPS 203 expanded 编码换算，
    /// 与 aws-lc `key_bytes()` 字节互通的桥；长度由定长 Array 校验）。
    macro_rules! dk_from_expanded {
        ($p:ty, $bytes:expr) => {{
            let enc: ml_kem::ExpandedDecapsulationKey<$p> =
                ::core::convert::TryFrom::try_from($bytes)
                    .map_err(|_| anyhow::anyhow!("invalid decapsulation key length"))?;
            ml_kem::DecapsulationKey::<$p>::from_expanded_bytes(&enc)
                .map_err(|_| anyhow::anyhow!("invalid decapsulation key"))
        }};
    }

    /// ML-KEM 解封装私钥（接收方持有）。
    pub struct MlKemDecapsulationKey {
        alg: MlKemAlgorithm,
        inner: MlKemDkInner,
    }

    enum MlKemDkInner {
        MlKem512(ml_kem::DecapsulationKey<MlKem512>),
        MlKem768(ml_kem::DecapsulationKey<MlKem768>),
        MlKem1024(ml_kem::DecapsulationKey<MlKem1024>),
    }

    impl std::fmt::Debug for MlKemDecapsulationKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlKemDecapsulationKey")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlKemDecapsulationKey {
        /// 生成新的 ML-KEM 密钥对。
        pub fn generate(alg: MlKemAlgorithm) -> anyhow::Result<Self> {
            let inner = match alg {
                MlKemAlgorithm::MlKem512 => {
                    let (dk, _) = MlKem512::generate_keypair_from_rng(&mut rand::rng());
                    MlKemDkInner::MlKem512(dk)
                }
                MlKemAlgorithm::MlKem768 => {
                    let (dk, _) = MlKem768::generate_keypair_from_rng(&mut rand::rng());
                    MlKemDkInner::MlKem768(dk)
                }
                MlKemAlgorithm::MlKem1024 => {
                    let (dk, _) = MlKem1024::generate_keypair_from_rng(&mut rand::rng());
                    MlKemDkInner::MlKem1024(dk)
                }
            };
            Ok(Self { alg, inner })
        }

        /// 从原始解封装私钥字节构造（FIPS 203 expanded 形态：
        /// 512=1632 / 768=2400 / 1024=3168 字节；与 aws-lc 后端字节互通）。
        ///
        /// 注意：expanded 形态不含 seed（`d`），与 aws-lc 一致，由此构造的
        /// 密钥不影响解封装；封装公钥请单独持久化。
        pub fn from_bytes(alg: MlKemAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let inner = match alg {
                MlKemAlgorithm::MlKem512 => MlKemDkInner::MlKem512(dk_from_expanded!(MlKem512, bytes)?),
                MlKemAlgorithm::MlKem768 => MlKemDkInner::MlKem768(dk_from_expanded!(MlKem768, bytes)?),
                MlKemAlgorithm::MlKem1024 => {
                    MlKemDkInner::MlKem1024(dk_from_expanded!(MlKem1024, bytes)?)
                }
            };
            Ok(Self { alg, inner })
        }

        /// 导出原始解封装私钥字节（FIPS 203 expanded 形态，双后端一致）。
        pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
            Ok(match &self.inner {
                MlKemDkInner::MlKem512(dk) => dk.to_expanded_bytes().as_slice().to_vec(),
                MlKemDkInner::MlKem768(dk) => dk.to_expanded_bytes().as_slice().to_vec(),
                MlKemDkInner::MlKem1024(dk) => dk.to_expanded_bytes().as_slice().to_vec(),
            })
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlKemAlgorithm {
            self.alg
        }

        /// 派生对应的封装公钥。
        pub fn encapsulation_key(&self) -> anyhow::Result<MlKemEncapsulationKey> {
            let inner = match &self.inner {
                MlKemDkInner::MlKem512(dk) => {
                    MlKemEkInner::MlKem512(dk.encapsulation_key().clone())
                }
                MlKemDkInner::MlKem768(dk) => {
                    MlKemEkInner::MlKem768(dk.encapsulation_key().clone())
                }
                MlKemDkInner::MlKem1024(dk) => {
                    MlKemEkInner::MlKem1024(dk.encapsulation_key().clone())
                }
            };
            Ok(MlKemEncapsulationKey {
                alg: self.alg,
                inner,
            })
        }

        /// 使用私钥对密文解封装，恢复 32 字节共享密钥。
        pub fn decapsulate(&self, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
            let ss = match &self.inner {
                MlKemDkInner::MlKem512(dk) => dk
                    .decapsulate_slice(ciphertext)
                    .map_err(|_| anyhow::anyhow!("{} decapsulation failed", self.alg.as_str()))?,
                MlKemDkInner::MlKem768(dk) => dk
                    .decapsulate_slice(ciphertext)
                    .map_err(|_| anyhow::anyhow!("{} decapsulation failed", self.alg.as_str()))?,
                MlKemDkInner::MlKem1024(dk) => dk
                    .decapsulate_slice(ciphertext)
                    .map_err(|_| anyhow::anyhow!("{} decapsulation failed", self.alg.as_str()))?,
            };
            Ok(ss.as_slice().to_vec())
        }
    }

    /// ML-KEM 封装公钥（发送方持有）。
    pub struct MlKemEncapsulationKey {
        alg: MlKemAlgorithm,
        inner: MlKemEkInner,
    }

    enum MlKemEkInner {
        MlKem512(ml_kem::EncapsulationKey<MlKem512>),
        MlKem768(ml_kem::EncapsulationKey<MlKem768>),
        MlKem1024(ml_kem::EncapsulationKey<MlKem1024>),
    }

    impl std::fmt::Debug for MlKemEncapsulationKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlKemEncapsulationKey")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlKemEncapsulationKey {
        /// 从原始封装公钥字节构造（512=800 / 768=1184 / 1024=1568 字节）。
        pub fn from_bytes(alg: MlKemAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let inner = match alg {
                MlKemAlgorithm::MlKem512 => {
                    let key: ml_kem::Key<ml_kem::EncapsulationKey<MlKem512>> =
                        ::core::convert::TryFrom::try_from(bytes)
                            .map_err(|_| anyhow::anyhow!("invalid encapsulation key length"))?;
                    let ek = ml_kem::EncapsulationKey::<MlKem512>::new(&key)
                        .map_err(|_| anyhow::anyhow!("invalid encapsulation key"))?;
                    MlKemEkInner::MlKem512(ek)
                }
                MlKemAlgorithm::MlKem768 => {
                    let key: ml_kem::Key<ml_kem::EncapsulationKey<MlKem768>> =
                        ::core::convert::TryFrom::try_from(bytes)
                            .map_err(|_| anyhow::anyhow!("invalid encapsulation key length"))?;
                    let ek = ml_kem::EncapsulationKey::<MlKem768>::new(&key)
                        .map_err(|_| anyhow::anyhow!("invalid encapsulation key"))?;
                    MlKemEkInner::MlKem768(ek)
                }
                MlKemAlgorithm::MlKem1024 => {
                    let key: ml_kem::Key<ml_kem::EncapsulationKey<MlKem1024>> =
                        ::core::convert::TryFrom::try_from(bytes)
                            .map_err(|_| anyhow::anyhow!("invalid encapsulation key length"))?;
                    let ek = ml_kem::EncapsulationKey::<MlKem1024>::new(&key)
                        .map_err(|_| anyhow::anyhow!("invalid encapsulation key"))?;
                    MlKemEkInner::MlKem1024(ek)
                }
            };
            Ok(Self { alg, inner })
        }

        /// 导出原始封装公钥字节。
        pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
            Ok(match &self.inner {
                MlKemEkInner::MlKem512(ek) => ek.to_bytes().as_slice().to_vec(),
                MlKemEkInner::MlKem768(ek) => ek.to_bytes().as_slice().to_vec(),
                MlKemEkInner::MlKem1024(ek) => ek.to_bytes().as_slice().to_vec(),
            })
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlKemAlgorithm {
            self.alg
        }

        /// 封装生成 `(ciphertext, shared_secret)`。
        pub fn encapsulate(&self) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
            Ok(match &self.inner {
                MlKemEkInner::MlKem512(ek) => {
                    let (ct, ss) = ek.encapsulate_with_rng(&mut rand::rng());
                    (ct.as_slice().to_vec(), ss.as_slice().to_vec())
                }
                MlKemEkInner::MlKem768(ek) => {
                    let (ct, ss) = ek.encapsulate_with_rng(&mut rand::rng());
                    (ct.as_slice().to_vec(), ss.as_slice().to_vec())
                }
                MlKemEkInner::MlKem1024(ek) => {
                    let (ct, ss) = ek.encapsulate_with_rng(&mut rand::rng());
                    (ct.as_slice().to_vec(), ss.as_slice().to_vec())
                }
            })
        }
    }

    // ------------------------- ML-DSA -------------------------

    /// ML-DSA 签名密钥对。
    #[derive(Clone)]
    pub struct MlDsaKeyPair {
        alg: MlDsaAlgorithm,
        inner: MlDsaSkInner,
        /// 构造时编码一次的原始公钥字节（`public_key_bytes()` 借用返回，
        /// 与 aws-lc 版同签名）。
        pub_key: Vec<u8>,
    }

    #[derive(Clone)]
    enum MlDsaSkInner {
        MlDsa44(ml_dsa::SigningKey<MlDsa44>),
        MlDsa65(ml_dsa::SigningKey<MlDsa65>),
        MlDsa87(ml_dsa::SigningKey<MlDsa87>),
    }

    impl std::fmt::Debug for MlDsaKeyPair {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaKeyPair")
                .field("alg", &self.alg)
                .finish_non_exhaustive()
        }
    }

    impl MlDsaKeyPair {
        fn from_inner(alg: MlDsaAlgorithm, inner: MlDsaSkInner) -> Self {
            let pub_key = match &inner {
                MlDsaSkInner::MlDsa44(sk) => sk.verifying_key().encode().as_slice().to_vec(),
                MlDsaSkInner::MlDsa65(sk) => sk.verifying_key().encode().as_slice().to_vec(),
                MlDsaSkInner::MlDsa87(sk) => sk.verifying_key().encode().as_slice().to_vec(),
            };
            Self { alg, inner, pub_key }
        }

        /// 生成新的 ML-DSA 密钥对。
        pub fn generate(alg: MlDsaAlgorithm) -> anyhow::Result<Self> {
            let inner = match alg {
                MlDsaAlgorithm::MlDsa44 => MlDsaSkInner::MlDsa44(
                    ml_dsa::SigningKey::<MlDsa44>::generate_from_rng(&mut rand::rng()),
                ),
                MlDsaAlgorithm::MlDsa65 => MlDsaSkInner::MlDsa65(
                    ml_dsa::SigningKey::<MlDsa65>::generate_from_rng(&mut rand::rng()),
                ),
                MlDsaAlgorithm::MlDsa87 => MlDsaSkInner::MlDsa87(
                    ml_dsa::SigningKey::<MlDsa87>::generate_from_rng(&mut rand::rng()),
                ),
            };
            Ok(Self::from_inner(alg, inner))
        }

        /// 从 32 字节种子确定性构造 ML-DSA 密钥对。
        pub fn from_seed(alg: MlDsaAlgorithm, seed: &[u8; 32]) -> anyhow::Result<Self> {
            let s: ml_dsa::Seed = ::core::convert::TryFrom::try_from(seed.as_slice())
                .map_err(|_| anyhow::anyhow!("invalid {} seed", alg.as_str()))?;
            let inner = match alg {
                MlDsaAlgorithm::MlDsa44 => {
                    MlDsaSkInner::MlDsa44(ml_dsa::SigningKey::<MlDsa44>::from_seed(&s))
                }
                MlDsaAlgorithm::MlDsa65 => {
                    MlDsaSkInner::MlDsa65(ml_dsa::SigningKey::<MlDsa65>::from_seed(&s))
                }
                MlDsaAlgorithm::MlDsa87 => {
                    MlDsaSkInner::MlDsa87(ml_dsa::SigningKey::<MlDsa87>::from_seed(&s))
                }
            };
            Ok(Self::from_inner(alg, inner))
        }

        /// 从 PKCS#8 DER 字节构造 ML-DSA 密钥对。
        pub fn from_pkcs8(alg: MlDsaAlgorithm, pkcs8: &[u8]) -> anyhow::Result<Self> {
            use ml_dsa::pkcs8::DecodePrivateKey;
            let inner = match alg {
                MlDsaAlgorithm::MlDsa44 => MlDsaSkInner::MlDsa44(
                    ml_dsa::SigningKey::<MlDsa44>::from_pkcs8_der(pkcs8).map_err(|_| {
                        anyhow::anyhow!("invalid {} PKCS#8 private key", alg.as_str())
                    })?,
                ),
                MlDsaAlgorithm::MlDsa65 => MlDsaSkInner::MlDsa65(
                    ml_dsa::SigningKey::<MlDsa65>::from_pkcs8_der(pkcs8).map_err(|_| {
                        anyhow::anyhow!("invalid {} PKCS#8 private key", alg.as_str())
                    })?,
                ),
                MlDsaAlgorithm::MlDsa87 => MlDsaSkInner::MlDsa87(
                    ml_dsa::SigningKey::<MlDsa87>::from_pkcs8_der(pkcs8).map_err(|_| {
                        anyhow::anyhow!("invalid {} PKCS#8 private key", alg.as_str())
                    })?,
                ),
            };
            Ok(Self::from_inner(alg, inner))
        }

        /// 导出 PKCS#8 v1 DER 编码私钥（seed 形态）。
        pub fn to_pkcs8(&self) -> anyhow::Result<Vec<u8>> {
            use ml_dsa::pkcs8::EncodePrivateKey;
            let doc = match &self.inner {
                MlDsaSkInner::MlDsa44(sk) => sk.to_pkcs8_der(),
                MlDsaSkInner::MlDsa65(sk) => sk.to_pkcs8_der(),
                MlDsaSkInner::MlDsa87(sk) => sk.to_pkcs8_der(),
            }
            .map_err(|_| {
                anyhow::anyhow!("failed to encode {} key to PKCS#8", self.alg.as_str())
            })?;
            Ok(doc.as_bytes().to_vec())
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlDsaAlgorithm {
            self.alg
        }

        /// 返回原始公钥字节。
        pub fn public_key_bytes(&self) -> &[u8] {
            &self.pub_key
        }

        /// 返回对应的验证公钥。
        pub fn public_key(&self) -> MlDsaPublicKey {
            MlDsaPublicKey {
                alg: self.alg,
                bytes: self.public_key_bytes().to_vec(),
            }
        }

        /// 对消息签名，返回原始 ML-DSA 签名字节（hedged 随机 nonce，
        /// 与 aws-lc 行为对齐）。
        pub fn sign(&self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
            let sig = match &self.inner {
                MlDsaSkInner::MlDsa44(sk) => {
                    let s = sk.expanded_key().sign_randomized(message, &[], &mut rand::rng())?;
                    s.encode().as_slice().to_vec()
                }
                MlDsaSkInner::MlDsa65(sk) => {
                    let s = sk.expanded_key().sign_randomized(message, &[], &mut rand::rng())?;
                    s.encode().as_slice().to_vec()
                }
                MlDsaSkInner::MlDsa87(sk) => {
                    let s = sk.expanded_key().sign_randomized(message, &[], &mut rand::rng())?;
                    s.encode().as_slice().to_vec()
                }
            };
            Ok(sig)
        }
    }

    /// ML-DSA 验证公钥。
    #[derive(Clone)]
    pub struct MlDsaPublicKey {
        alg: MlDsaAlgorithm,
        bytes: Vec<u8>,
    }

    impl std::fmt::Debug for MlDsaPublicKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaPublicKey")
                .field("alg", &self.alg)
                .field("len", &self.bytes.len())
                .finish()
        }
    }

    impl MlDsaPublicKey {
        /// 从原始公钥字节构造并校验长度。
        pub fn from_bytes(alg: MlDsaAlgorithm, bytes: &[u8]) -> anyhow::Result<Self> {
            let expected = match alg {
                MlDsaAlgorithm::MlDsa44 => 1312,
                MlDsaAlgorithm::MlDsa65 => 1952,
                MlDsaAlgorithm::MlDsa87 => 2592,
            };
            if bytes.len() != expected {
                anyhow::bail!(
                    "{} public key must be exactly {} bytes, got {}",
                    alg.as_str(),
                    expected,
                    bytes.len()
                );
            }
            Ok(Self {
                alg,
                bytes: bytes.to_vec(),
            })
        }

        /// 返回参数集。
        pub fn algorithm(&self) -> MlDsaAlgorithm {
            self.alg
        }

        /// 返回原始公钥字节。
        pub fn as_bytes(&self) -> &[u8] {
            &self.bytes
        }

        /// 验证消息与签名。
        pub fn verify(&self, message: &[u8], sig: &[u8]) -> anyhow::Result<()> {
            let ok = match self.alg {
                MlDsaAlgorithm::MlDsa44 => verify_impl::<MlDsa44>(&self.bytes, message, sig),
                MlDsaAlgorithm::MlDsa65 => verify_impl::<MlDsa65>(&self.bytes, message, sig),
                MlDsaAlgorithm::MlDsa87 => verify_impl::<MlDsa87>(&self.bytes, message, sig),
            };
            if ok {
                Ok(())
            } else {
                anyhow::bail!("{} signature verification failed", self.alg.as_str())
            }
        }
    }

    fn verify_impl<P>(pk_bytes: &[u8], message: &[u8], sig: &[u8]) -> bool
    where
        P: ml_dsa::MlDsaParams,
    {
        let Ok(enc) = <ml_dsa::EncodedVerifyingKey<P>>::try_from(pk_bytes) else {
            return false;
        };
        let vk = ml_dsa::VerifyingKey::<P>::decode(&enc);
        let Ok(sig) = ml_dsa::Signature::<P>::try_from(sig) else {
            return false;
        };
        vk.verify(message, &sig).is_ok()
    }
}

#[cfg(feature = "aws-lc")]
pub use ml_aws::*;
#[cfg(feature = "ring")]
pub use ml_ring::*;

// ---------------------------------------------------------------------------
// TLS / QUIC 统一 CryptoProvider
// ---------------------------------------------------------------------------

#[cfg(all(feature = "tls", feature = "aws-lc"))]
mod tls_provider {
    use std::sync::Arc;

    use aws_lc_rs::signature::{
        self, KeyPair as _, PqdsaKeyPair, ML_DSA_44_SIGNING, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING,
    };
    use rustls_pki_types::{alg_id, PrivateKeyDer, SubjectPublicKeyInfoDer};
    // rustls-webpki 的 lib 名为 webpki（历史兼容命名）
    use webpki::aws_lc_rs as webpki_algs;
    use tokio_rustls::rustls::crypto::aws_lc_rs as rustls_aws_lc;
    use tokio_rustls::rustls::crypto::{
        CryptoProvider, KeyProvider, SupportedKxGroup, WebPkiSupportedAlgorithms,
    };
    use tokio_rustls::rustls::sign::{public_key_to_spki, Signer, SigningKey};
    use tokio_rustls::rustls::{Error, SignatureAlgorithm, SignatureScheme};

    /// 后量子优先的密钥交换组列表：优先混合 ML-KEM（`X25519MLKEM768`、
    /// `SECP256R1MLKEM768`），并支持纯 `MLKEM768` / `MLKEM1024` 与经典组回落。
    static ML_KX_GROUPS: &[&dyn SupportedKxGroup] = &[
        rustls_aws_lc::kx_group::X25519MLKEM768,
        rustls_aws_lc::kx_group::SECP256R1MLKEM768,
        rustls_aws_lc::kx_group::MLKEM768,
        rustls_aws_lc::kx_group::MLKEM1024,
        rustls_aws_lc::kx_group::X25519,
        rustls_aws_lc::kx_group::SECP256R1,
        rustls_aws_lc::kx_group::SECP384R1,
    ];

    /// 完整签名验证算法表：包含 `aws-lc-rs` 全部经典算法 + `ML-DSA-44/65/87`。
    static ML_SUPPORTED_SIG_ALGS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
        all: &[
            webpki_algs::ML_DSA_44,
            webpki_algs::ML_DSA_65,
            webpki_algs::ML_DSA_87,
            webpki_algs::ECDSA_P256_SHA256,
            webpki_algs::ECDSA_P256_SHA384,
            webpki_algs::ECDSA_P256_SHA512,
            webpki_algs::ECDSA_P384_SHA256,
            webpki_algs::ECDSA_P384_SHA384,
            webpki_algs::ECDSA_P384_SHA512,
            webpki_algs::ECDSA_P521_SHA256,
            webpki_algs::ECDSA_P521_SHA384,
            webpki_algs::ECDSA_P521_SHA512,
            webpki_algs::ED25519,
            webpki_algs::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
            webpki_algs::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
            webpki_algs::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
            webpki_algs::RSA_PKCS1_2048_8192_SHA256,
            webpki_algs::RSA_PKCS1_2048_8192_SHA384,
            webpki_algs::RSA_PKCS1_2048_8192_SHA512,
            webpki_algs::RSA_PKCS1_2048_8192_SHA256_ABSENT_PARAMS,
            webpki_algs::RSA_PKCS1_2048_8192_SHA384_ABSENT_PARAMS,
            webpki_algs::RSA_PKCS1_2048_8192_SHA512_ABSENT_PARAMS,
        ],
        mapping: &[
            (SignatureScheme::ML_DSA_44, &[webpki_algs::ML_DSA_44]),
            (SignatureScheme::ML_DSA_65, &[webpki_algs::ML_DSA_65]),
            (SignatureScheme::ML_DSA_87, &[webpki_algs::ML_DSA_87]),
            (
                SignatureScheme::ECDSA_NISTP384_SHA384,
                &[
                    webpki_algs::ECDSA_P384_SHA384,
                    webpki_algs::ECDSA_P256_SHA384,
                    webpki_algs::ECDSA_P521_SHA384,
                ],
            ),
            (
                SignatureScheme::ECDSA_NISTP256_SHA256,
                &[
                    webpki_algs::ECDSA_P256_SHA256,
                    webpki_algs::ECDSA_P384_SHA256,
                    webpki_algs::ECDSA_P521_SHA256,
                ],
            ),
            (
                SignatureScheme::ECDSA_NISTP521_SHA512,
                &[
                    webpki_algs::ECDSA_P521_SHA512,
                    webpki_algs::ECDSA_P384_SHA512,
                    webpki_algs::ECDSA_P256_SHA512,
                ],
            ),
            (SignatureScheme::ED25519, &[webpki_algs::ED25519]),
            (
                SignatureScheme::RSA_PSS_SHA512,
                &[webpki_algs::RSA_PSS_2048_8192_SHA512_LEGACY_KEY],
            ),
            (
                SignatureScheme::RSA_PSS_SHA384,
                &[webpki_algs::RSA_PSS_2048_8192_SHA384_LEGACY_KEY],
            ),
            (
                SignatureScheme::RSA_PSS_SHA256,
                &[webpki_algs::RSA_PSS_2048_8192_SHA256_LEGACY_KEY],
            ),
            (
                SignatureScheme::RSA_PKCS1_SHA512,
                &[webpki_algs::RSA_PKCS1_2048_8192_SHA512],
            ),
            (
                SignatureScheme::RSA_PKCS1_SHA384,
                &[webpki_algs::RSA_PKCS1_2048_8192_SHA384],
            ),
            (
                SignatureScheme::RSA_PKCS1_SHA256,
                &[webpki_algs::RSA_PKCS1_2048_8192_SHA256],
            ),
        ],
    };

    #[derive(Debug)]
    struct AwsLcMlKeyProvider;

    impl KeyProvider for AwsLcMlKeyProvider {
        fn load_private_key(
            &self,
            key_der: PrivateKeyDer<'static>,
        ) -> Result<Arc<dyn SigningKey>, Error> {
            if let Ok(key) = rustls_aws_lc::sign::any_supported_type(&key_der) {
                return Ok(key);
            }
            if let PrivateKeyDer::Pkcs8(pkcs8) = &key_der {
                if let Ok(key) = MlDsaSigningKey::from_pkcs8(pkcs8.secret_pkcs8_der()) {
                    return Ok(Arc::new(key));
                }
            }
            Err(Error::General(
                "failed to parse private key as RSA, ECDSA, EdDSA, or ML-DSA".into(),
            ))
        }
    }

    struct MlDsaSigningKey {
        key: Arc<PqdsaKeyPair>,
        scheme: SignatureScheme,
        alg_id: &'static rustls_pki_types::AlgorithmIdentifier,
    }

    impl std::fmt::Debug for MlDsaSigningKey {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaSigningKey")
                .field("scheme", &self.scheme)
                .finish_non_exhaustive()
        }
    }

    impl MlDsaSigningKey {
        fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, Error> {
            let candidates: [(
                &'static signature::PqdsaSigningAlgorithm,
                SignatureScheme,
                &'static rustls_pki_types::AlgorithmIdentifier,
            ); 3] = [
                (&ML_DSA_44_SIGNING, SignatureScheme::ML_DSA_44, &alg_id::ML_DSA_44),
                (&ML_DSA_65_SIGNING, SignatureScheme::ML_DSA_65, &alg_id::ML_DSA_65),
                (&ML_DSA_87_SIGNING, SignatureScheme::ML_DSA_87, &alg_id::ML_DSA_87),
            ];
            for (alg, scheme, oid) in candidates {
                if let Ok(kp) = PqdsaKeyPair::from_pkcs8(alg, pkcs8) {
                    return Ok(Self {
                        key: Arc::new(kp),
                        scheme,
                        alg_id: oid,
                    });
                }
            }
            Err(Error::General("failed to parse ML-DSA PKCS#8 private key".into()))
        }
    }

    impl SigningKey for MlDsaSigningKey {
        fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
            if offered.contains(&self.scheme) {
                Some(Box::new(MlDsaSigner {
                    key: Arc::clone(&self.key),
                    scheme: self.scheme,
                }))
            } else {
                None
            }
        }

        fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
            Some(public_key_to_spki(self.alg_id, self.key.public_key().as_ref()))
        }

        fn algorithm(&self) -> SignatureAlgorithm {
            // ML-DSA 仅用于 TLS 1.3；rustls 对 TLS 1.3 套件不限制 SignatureAlgorithm
            SignatureAlgorithm::Unknown(0)
        }
    }

    struct MlDsaSigner {
        key: Arc<PqdsaKeyPair>,
        scheme: SignatureScheme,
    }

    impl std::fmt::Debug for MlDsaSigner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MlDsaSigner")
                .field("scheme", &self.scheme)
                .finish_non_exhaustive()
        }
    }

    impl Signer for MlDsaSigner {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
            let mut sig = vec![0u8; self.key.algorithm().signature_len()];
            let len = self
                .key
                .sign(message, &mut sig)
                .map_err(|_| Error::General("ML-DSA signing failed".into()))?;
            sig.truncate(len);
            Ok(sig)
        }

        fn scheme(&self) -> SignatureScheme {
            self.scheme
        }
    }

    /// 构造支持 `aws-lc-rs` + 后量子 ML-KEM / ML-DSA 的 rustls `CryptoProvider`。
    pub fn crypto_provider() -> CryptoProvider {
        let mut provider = rustls_aws_lc::default_provider();
        provider.kx_groups = ML_KX_GROUPS.to_vec();
        provider.signature_verification_algorithms = ML_SUPPORTED_SIG_ALGS;
        provider.key_provider = &AwsLcMlKeyProvider;
        provider
    }

    /// 幂等安装 potato 默认的 `aws-lc-rs`（含 ML-KEM / ML-DSA）`CryptoProvider`。
    pub fn install_default_crypto_provider() {
        let _ = CryptoProvider::install_default(crypto_provider());
    }

    /// 取 rustls 进程默认 `CryptoProvider`（未安装时回落 potato 默认）：
    /// 选择逻辑与已废弃的 `builder()` 一致，供 `builder_with_provider()`
    /// 显式注入使用（rustls 0.23.49 起全量废弃 `builder()` 系列构造）。
    pub fn default_crypto_provider_arc() -> std::sync::Arc<CryptoProvider> {
        CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| std::sync::Arc::new(crypto_provider()))
    }
}

/// ring 后端 TLS provider：rustls ring provider 默认能力（经典 kx 组 /
/// 经典验签表 / ring key provider），无 PQC 扩展（rustls ring provider 无
/// ML 算法，TLS 层 PQC 为 aws-lc 独有，见模块文档）。
#[cfg(all(feature = "tls", feature = "ring"))]
mod tls_provider {
    use tokio_rustls::rustls::crypto::ring as rustls_ring;
    use tokio_rustls::rustls::crypto::CryptoProvider;

    /// 构造 rustls ring `CryptoProvider`（经典组；无 ML-KEM kx / ML-DSA 验签）。
    // rustls 0.23.48 起 ring default_provider 标 deprecated（缺 PQC 提示）：
    // ring 模式本就回落经典组，属预期行为，见上方函数文档。
    #[allow(deprecated)]
    pub fn crypto_provider() -> CryptoProvider {
        rustls_ring::default_provider()
    }

    /// 幂等安装 potato 默认的 ring `CryptoProvider`。
    pub fn install_default_crypto_provider() {
        let _ = CryptoProvider::install_default(crypto_provider());
    }

    /// 取 rustls 进程默认 `CryptoProvider`（未安装时回落 potato 默认）：
    /// 选择逻辑与已废弃的 `builder()` 一致，供 `builder_with_provider()`
    /// 显式注入使用（rustls 0.23.49 起全量废弃 `builder()` 系列构造）。
    pub fn default_crypto_provider_arc() -> std::sync::Arc<CryptoProvider> {
        CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| std::sync::Arc::new(crypto_provider()))
    }
}

#[cfg(all(feature = "tls", any(feature = "aws-lc", feature = "ring")))]
pub use tls_provider::{
    crypto_provider, default_crypto_provider_arc, install_default_crypto_provider,
};

// 无后端占位（tls 开、aws-lc/ring 均未启用）：仅为保持符号可解析，让
// lib.rs 的 compile_error 门成为唯一错误；provider 构造实际不可达。
#[cfg(all(feature = "tls", not(any(feature = "aws-lc", feature = "ring"))))]
mod tls_provider {
    use tokio_rustls::rustls::crypto::CryptoProvider;

    pub fn crypto_provider() -> CryptoProvider {
        unreachable!("TLS feature requires a crypto backend (aws-lc or ring)")
    }

    pub fn install_default_crypto_provider() {
        unreachable!("TLS feature requires a crypto backend (aws-lc or ring)")
    }

    pub fn default_crypto_provider_arc() -> std::sync::Arc<CryptoProvider> {
        unreachable!("TLS feature requires a crypto backend (aws-lc or ring)")
    }
}

#[cfg(all(feature = "tls", not(any(feature = "aws-lc", feature = "ring"))))]
pub use tls_provider::{
    crypto_provider, default_crypto_provider_arc, install_default_crypto_provider,
};

// ---------------------------------------------------------------------------
// 非对称签名测试：ES256 用 RFC 7515 A.3 官方向量 + openssl 生成的固定密钥
// 向量；RS256 用 RFC 7520 §4.1 官方向量（JWK 全分量 + 完整 JWS，签名确定性
// 可做逐字节 KAT）。双后端（aws-lc / ring）共用同一组向量（跨后端互通）。
// ---------------------------------------------------------------------------
#[cfg(all(test, any(feature = "aws-lc", feature = "ring")))]
mod tests {
    use super::*;

    /// 十六进制字符串 → 字节（测试向量载体形态；输入恒为偶数长度）。
    fn hex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).expect("utf8"), 16).expect("hex"))
            .collect()
    }

    // RFC 7515 A.3（ES256，P-256 ECDSA）官方向量：JWK x/y、签名输入、
    // 固定宽 r||s 签名（base64url 解码后的十六进制形态）。
    const ES256_A3_SIGNING_INPUT: &str = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ";
    const ES256_A3_X: &str = "7fcdce2770f6c45d4183cbee6fdb4b7b580733357be9ef13bacf6e3c7bd15445";
    const ES256_A3_Y: &str = "c7f144cd1bbd9b7e872cdfedb9eeb9f4b3695d6ea90b24ad8a4623288588e5ad";
    const ES256_A3_SIG: &str = "0ed1215379636c483c2f7f155807d402a3b228033af97c7e17819ac3169ea665c50a07d38c3c70e5d8f12daf084a5480a66590c5f293509a8f3f7f8a83a354d5";

    // openssl 一次性生成的 P-256 固定向量（生成命令）：
    //   openssl ecparam -name prime256v1 -genkey -noout -out es_key.pem
    //   openssl pkcs8 -topk8 -nocrypt -outform DER -in es_key.pem -out es_key.pk8
    //   printf 'potato es256 sample message' > es_msg.bin
    //   openssl dgst -sha256 -sign es_key.pem -out es_sig.der es_msg.bin
    // DER 签名经 `openssl asn1parse` 提取 r/s，各左补零至 32 字节拼成
    // 固定宽 r||s（64 字节）。
    const ES256_OPENSSL_PKCS8: &str = "308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b02010104204a54456804dc18b47ea7bdbf2e3bdc1397ee059ee6b137f0704ff4458bc79be2a144034200047b178277569af30d3f0ff1008e5cd90e9b9cbe7bf5d63e465b717fca60a8614f1f7c6fcf0c9dc804d150e865c659e9dc3c89456e78a29a25db89b36a3a26fd85";
    const ES256_OPENSSL_PUB_SEC1: &str = "047b178277569af30d3f0ff1008e5cd90e9b9cbe7bf5d63e465b717fca60a8614f1f7c6fcf0c9dc804d150e865c659e9dc3c89456e78a29a25db89b36a3a26fd85";
    const ES256_OPENSSL_MSG: &str = "706f7461746f2065733235362073616d706c65206d657373616765";
    const ES256_OPENSSL_SIG: &str = "9187f85c8ae0dee7dc884d9f4737e28879ca21713b30a480deb1720733d46ea24f2f0189e5bf9ce7d1f1961d364be310dc2a37bd39b2f5b40ce7ed19a0d1f9bd";

    // RFC 7520 §4.1（RS256，RSASSA-PKCS1-v1_5 + SHA-256）官方向量：2048 位
    // RSA 私钥 JWK 全分量（n/e/d/p/q/dp/dq/qi）、签名输入与签名
    //（base64url 解码后的十六进制形态；n 首位 0x9f 恰好覆盖 DER INTEGER
    // 补 0x00 前导路径）。
    const RS256_41_SIGNING_INPUT: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImJpbGJvLmJhZ2dpbnNAaG9iYml0b24uZXhhbXBsZSJ9.SXTigJlzIGEgZGFuZ2Vyb3VzIGJ1c2luZXNzLCBGcm9kbywgZ29pbmcgb3V0IHlvdXIgZG9vci4gWW91IHN0ZXAgb250byB0aGUgcm9hZCwgYW5kIGlmIHlvdSBkb24ndCBrZWVwIHlvdXIgZmVldCwgdGhlcmXigJlzIG5vIGtub3dpbmcgd2hlcmUgeW91IG1pZ2h0IGJlIHN3ZXB0IG9mZiB0by4";
    const RS256_41_N: &str = "9f810fb4038273d02591e4073f31d2b6001b82cedb4d92f050165d47cfcab8a3c41cb778ac7553793f8ef975768d1a2374d8712564c3bcd77b9ea434544899407cff0099920a931a24c4414852ab29bdb0a95c0653f36c60e60bf90b6258dda56f37047ba5c2d1d029af9c9d40bac7aa41c78a0dd1068add699e808fea011ea1441d8a4f7bb4e97be39f55f1ddd44e9c4ba335159703d4d34b603e65147a4f23d6d3c0996c75edee846a82d190ae10783c961cf0387aed2106d2d0555b6fd937fad5535387e0ff72ffbe78941402b0b822ea2a74b6058c1dabf9b34a76cb63b87faa2c6847b8e2837fff91186e6b1c14911cf989a89092a81ce601ddacd3f9cf";
    const RS256_41_E: &str = "010001";
    const RS256_41_D: &str = "6d6502f41f84151228f24a467e1d19bb218fbcc34abd858db41fe29221fd936d1e4fe3b5abf23bf1e8999295f15d0d144c4b362ec3514bef2e25bbd0f80d62ae4c0c48c90ad49dd74c681dae10a4bbd81195d63bb0d03f00a64687e43aeb5ff8dab20d2d109ef16fa7677e2e8bfa8e7e42e72bd4160c3aa9688b00f9b33059648316ed8c5016309074cc1332d81aa39ed389e8a9eab5844c414c704e05d90c5e2b85854ab5054ea5f83a84896c6a83cdac5edda1f8b3274f7d38e80398268462a33ef9b525107c60ac8564c19cfe6e0e3775f242a1cafd3b9617d225dacf74ce4f972976d61b057f82ff9870aea056aeee076c3df1cfc718d539c3a906b433c1";
    const RS256_41_P: &str = "dd297183f0f04d725c6fad3de51a17ca0402019e519c0bd9967a35ca11ed9d47b1fdfa7b019ffd9d168eec75fff9215f1907aeb5aa364c38c301653856ea64f2bc3d251d00cd9d0dd9fbee2009abfd60ac986a5e36a4277afd53ec8c84b2787c50cb7e9f909a7e1922933844b2b9a7747e8bc4eaef44996c3e9e99bfc6d4ab49";
    const RS256_41_Q: &str = "b8a136761f9c4dfe84445e24e1efe3cbbf067cf61421a532a12489b81ce9dc2b9b937382aacea0ad3f1b47f72ed039b5319c169ad76a0f223de47ad47aadcc3f5e6f30c38df251d3799bb69662afc2a5bb6a757953384cd6267bcf8c8c92e530156a01bf263cf7c117bd10fe85da91c47952a80675f76cc1de9545274b3ba457";
    const RS256_41_DP: &str = "07c3d5bd792f26b8f62fe19843bbf7cbdafa2b0e60f526a15c1c2c594ce9d7d4d596023e615f39ab53486f5af142d0fe22c5d7477f936a77afb913d1b7938139d88c190a7ca5bb76ea096361f294fc4f719fe4542c7cf4f9e77d13d8172ca0f85469e0a73f8f7d0feadbda64e71587a09a74d3d41fd47bc2862c515f9f5e8629";
    const RS256_41_DQ: &str = "08b0e60c676e87295cf68eebf38ac45159fba7343a3c5f3763e881671e4d4fe4e99ce64a175a44ac031578acc5125e350e51c7aaa04b48cd16d6c3856f04f16166439bab08ea88398936f0406202de09c929b8bfee4fef260187c07c603da5f63e7bcffb3c84903111b9ffabcb873f675d42abd02a0b6c9e2fa91d293d5c605f";
    const RS256_41_QI: &str = "dcf8aabd740dd33c0c784fac06f6608b6f3d5cff57090177556a8fccc2a7220429eff4ee828ebe35904a090b0c7f71da1060634d526cfe370af3e4d15ef68a7beed931a423f157c175892cb1bbb434a0c386327e1ad8ac79a0d55adedd707d1c7f0c601541e9421ec5a02ae3149ea1e99129305eb19ae8ece2a3293f3f1a688e";
    const RS256_41_SIG: &str = "3118dd925cbbffea133d34b70173f8d6240818a6bcd00d19993b95e4c11a1e8c675b67b9099e4d94ab5a8a7a0598a668a5d1ccd4ed94e26c3325d431f7dea2be9f37c6e825208ecf3438bce309c1f810e4a01c00efcd7ce615fe12ce092309832c92b795f5916be5ed2f446796db98bfbe3a8984e1fea1d10faf0136dd6e48d0ab5024c90ede5a004eb1f305b52adf5e468e103e871269d9c75c5c67b7c22cf54ce911157478f3d074bb96dc84bf75edf1c88ac368b19d8e5b8fc540216fa2f669789cd54d76a6874653428b510484fe823e66798a277178b8e6439dde9065626eb21678d40c5ffdf7087bcbbd8a91fce28828ade7bbbe36d4e72d7c903aae0e";

    /// DER OCTET STRING（测试侧拼 PKCS#8 用）。
    fn der_octet_string(content: &[u8]) -> Vec<u8> {
        let mut out = vec![0x04u8];
        out.extend_from_slice(&der_len_octets(content.len()));
        out.extend_from_slice(content);
        out
    }

    /// RFC 7520 §4.1 JWK 私钥分量 → PKCS#8 v1 DER：
    /// `SEQUENCE { version=0, rsaEncryption OID + NULL, OCTET STRING
    /// { RSAPrivateKey ::= SEQUENCE { 0, n, e, d, p, q, dP, dQ, qInv } } }`。
    fn rsa_pkcs8_from_rfc7520_components() -> Vec<u8> {
        // rsaEncryption (1.2.840.113549.1.1.1) 算法标识（含外层 SEQUENCE 与 NULL）
        const RSA_ALG_ID: &[u8] = &[
            0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
            0x00,
        ];
        let rsa_private_key = der_sequence(&[
            &der_integer(&[0]),
            &der_integer(&hex(RS256_41_N)),
            &der_integer(&hex(RS256_41_E)),
            &der_integer(&hex(RS256_41_D)),
            &der_integer(&hex(RS256_41_P)),
            &der_integer(&hex(RS256_41_Q)),
            &der_integer(&hex(RS256_41_DP)),
            &der_integer(&hex(RS256_41_DQ)),
            &der_integer(&hex(RS256_41_QI)),
        ]);
        let mut fields = der_integer(&[0]);
        fields.extend_from_slice(RSA_ALG_ID);
        let octets = der_octet_string(&rsa_private_key);
        der_sequence(&[&fields, &octets])
    }

    #[test]
    fn es256_rfc7515_a3_verify_kat() {
        // RFC 7515 A.3：官方公钥（x||y）+ 官方固定宽签名验证通过
        let pk = P256PublicKey::from_bytes(&[hex(ES256_A3_X), hex(ES256_A3_Y)].concat())
            .expect("public key");
        let sig = hex(ES256_A3_SIG);
        assert_eq!(sig.len(), 64);
        pk.verify(ES256_A3_SIGNING_INPUT.as_bytes(), &sig)
            .expect("official signature must verify");
        // 篡改签名任一位即失败
        let mut bad = sig;
        bad[0] ^= 0x01;
        assert!(pk.verify(ES256_A3_SIGNING_INPUT.as_bytes(), &bad).is_err());
    }

    #[test]
    fn es256_openssl_pkcs8_sign_verify() {
        let sk = P256SigningKey::from_pkcs8(&hex(ES256_OPENSSL_PKCS8)).expect("from_pkcs8");
        // 两后端从同一 PKCS#8 派生出同一公钥点（SEC1 未压缩形态）
        assert_eq!(sk.public_key().as_bytes(), &hex(ES256_OPENSSL_PUB_SEC1)[..]);
        let msg = hex(ES256_OPENSSL_MSG);
        let pk = sk.public_key();
        // openssl 固定向量（r||s）可被本实现公钥验证
        pk.verify(&msg, &hex(ES256_OPENSSL_SIG)).expect("openssl vector must verify");
        // 本实现签名（随机 nonce，不与向量逐字节比）64 字节且可自验
        let sig = sk.sign(&msg).expect("sign");
        assert_eq!(sig.len(), 64);
        pk.verify(&msg, &sig).expect("self signature must verify");
        assert!(pk.verify(b"other", &sig).is_err());
    }

    #[test]
    fn es256_generate_roundtrip() {
        let sk = P256SigningKey::generate().expect("generate");
        let pk = sk.public_key();
        let sig = sk.sign(b"roundtrip message").expect("sign");
        assert_eq!(sig.len(), 64);
        pk.verify(b"roundtrip message", &sig).expect("verify");
        assert!(pk.verify(b"other message", &sig).is_err());
    }

    #[test]
    fn rs256_rfc7520_41_sign_kat() {
        // RFC 7520 §4.1 官方私钥 + 官方签名：RSASSA-PKCS1-v1_5 确定性签名，
        // 本实现输出必须与 RFC 原文逐字节一致（encode 侧 KAT）
        let sk = RsaSigningKey::from_pkcs8(&rsa_pkcs8_from_rfc7520_components())
            .expect("from_pkcs8");
        let sig = sk.sign(RS256_41_SIGNING_INPUT.as_bytes()).expect("sign");
        assert_eq!(sig, hex(RS256_41_SIG));
    }

    #[test]
    fn rs256_rfc7520_41_verify_kat() {
        // from_n_e（JWK 路径；n 首位 0x9f 走补 0x00 前导分支）验证官方签名
        let pk = RsaPublicKey::from_n_e(&hex(RS256_41_N), &hex(RS256_41_E)).expect("from_n_e");
        pk.verify(RS256_41_SIGNING_INPUT.as_bytes(), &hex(RS256_41_SIG))
            .expect("official signature must verify");
        // 篡改签名位与替换消息都必须失败
        let mut bad_sig = hex(RS256_41_SIG);
        bad_sig[10] ^= 0x40;
        assert!(pk.verify(RS256_41_SIGNING_INPUT.as_bytes(), &bad_sig).is_err());
        assert!(pk.verify(b"other message", &hex(RS256_41_SIG)).is_err());
        // JWK n 带前导零时剥离后等价（同一 DER）
        let mut padded = vec![0u8, 0u8];
        padded.extend_from_slice(&hex(RS256_41_N));
        let pk2 = RsaPublicKey::from_n_e(&padded, &hex(RS256_41_E)).expect("from_n_e padded");
        assert_eq!(pk.as_der(), pk2.as_der());
        assert!(pk2.verify(RS256_41_SIGNING_INPUT.as_bytes(), &hex(RS256_41_SIG)).is_ok());
    }

    #[test]
    fn rs256_public_key_der_roundtrip() {
        // 私钥导出公钥 DER → from_der → 验证私钥签名
        let sk = RsaSigningKey::from_pkcs8(&rsa_pkcs8_from_rfc7520_components())
            .expect("from_pkcs8");
        let pk = RsaPublicKey::from_der(&sk.public_key_der()).expect("from_der");
        // 导出形态与 from_n_e 手工拼装等价（同一 DER）
        assert_eq!(pk.as_der(), RsaPublicKey::from_n_e(&hex(RS256_41_N), &hex(RS256_41_E)).expect("from_n_e").as_der());
        let sig = sk.sign(b"der roundtrip").expect("sign");
        pk.verify(b"der roundtrip", &sig).expect("verify");
        assert!(pk.verify(b"tampered", &sig).is_err());
    }

    #[test]
    fn rsa_key_type_mismatch_rejected() {
        // EC PKCS#8 不能当 RSA 私钥导入
        assert!(RsaSigningKey::from_pkcs8(&hex(ES256_OPENSSL_PKCS8)).is_err());
        // 空 n / 空 e / 空 DER 均拒绝
        assert!(RsaSigningKey::from_pkcs8(&[]).is_err());
        assert!(RsaPublicKey::from_der(&[]).is_err());
        assert!(RsaPublicKey::from_n_e(&[], &hex(RS256_41_E)).is_err());
        assert!(RsaPublicKey::from_n_e(&hex(RS256_41_N), &[]).is_err());
    }

    #[test]
    #[cfg(feature = "aws-lc")]
    fn rs256_generate_roundtrip_aws_lc() {
        // ring 无 RSA keygen，keygen 仅 aws-lc 提供
        let sk = RsaSigningKey::generate(2048).expect("generate");
        let pk = RsaPublicKey::from_der(&sk.public_key_der()).expect("from_der");
        let sig = sk.sign(b"generated key").expect("sign");
        pk.verify(b"generated key", &sig).expect("verify");
        // 非支持位数拒绝（aws-lc KeySize 仅 2048/3072/4096/8192）
        assert!(RsaSigningKey::generate(1024).is_err());
        assert!(RsaSigningKey::generate(0).is_err());
    }
}
