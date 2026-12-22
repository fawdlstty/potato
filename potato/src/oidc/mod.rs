//! OAuth 2.0 / OIDC 模块（feature = "oidc"）。
//!
//! 自建 SSO 两端成对：
//! - **发行侧**：[`OidcProvider`] 挂载 authorize / token / jwks /
//!   userinfo / discovery 端点族，签发授权码与 ES256/RS256 id_token
//!   （复用自研 [`potato::jwt`]，header 带 kid），经
//!   `ctx.use_oidc(path, Arc::new(provider))` 接入管线；
//! - **接入侧**：[`OidcClient`]（client.rs）拉 discovery + JWKS 走
//!   授权码流换 token（PKCE S256 + state/nonce），[`TokenSet`] 携带
//!   验证上下文独立验签；JWK 双向工具（[`public_jwks`] /
//!   [`jwk_to_verify_key`]）两端共用。

mod client;
mod jwks;
mod provider;
mod storage;

pub use client::{OidcClient, TokenSet};
pub use jwks::{jwk_to_verify_key, public_jwks, rsa_der_to_n_e};
pub use provider::{
    pkce_s256_challenge, AuthorizeParams, LoginDecision, OidcProvider, SigningKey,
    ACCESS_TOKEN_TTL_SECS, CODE_TTL_SECS, REFRESH_TTL_SECS,
};
pub use storage::{CodeStorage, MemoryCodeStorage, StoredCode, StoredRefresh};
