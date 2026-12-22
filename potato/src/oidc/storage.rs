//! OIDC 授权码与 refresh token 存储抽象（feature = "oidc"）。
//!
//! [`CodeStorage`] 为存储后端 trait（RPITIT 形态，与 tus 的
//! `TusStorage` 同款，不用 async_trait）；[`OidcProvider`](super::provider::OidcProvider)
//! 经它做授权码的一次性消费与 refresh token 轮换。默认自带
//! [`MemoryCodeStorage`]（进程内 HashMap + 惰性过期清理），需要跨进程/
//! 持久化时经 `OidcProvider::with_storage` 换实现。
//!
//! 过期语义：条目自带 `expires_at`（UNIX 秒），读取侧与过期时间比对，
//! 过期条目视为不存在（取回 `None`）并顺带清理。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 当前 UNIX 秒（时钟早于 epoch 时归 0）。
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 授权码存储条目：authorize 端点签发、token 端点一次性消费。
#[derive(Debug, Clone)]
pub struct StoredCode {
    /// 授权码本体（b64url 随机串，Map 键同值）。
    pub code: String,
    /// 签发目标客户端 id。
    pub client_id: String,
    /// 签发时的 redirect_uri（token 交换必须精确回带）。
    pub redirect_uri: String,
    /// 授权 scope 原文（空格分隔）。
    pub scope: String,
    /// authorize 请求的 nonce（有则回填 id_token）。
    pub nonce: Option<String>,
    /// PKCE code_challenge（S256；有则 token 交换必须验 verifier）。
    pub code_challenge: Option<String>,
    /// 登录主体（login 回调判定的用户标识）。
    pub sub: String,
    /// 过期时刻（UNIX 秒；默认 10 分钟）。
    pub expires_at: u64,
}

/// refresh token 存储条目：token 端点签发、轮换时一次性消费。
#[derive(Debug, Clone)]
pub struct StoredRefresh {
    /// refresh token 本体（opaque b64url 随机串，Map 键同值）。
    pub token: String,
    /// 签发目标客户端 id（续期请求客户端必须匹配）。
    pub client_id: String,
    /// 授权 scope 原文（空格分隔）。
    pub scope: String,
    /// 登录主体。
    pub sub: String,
    /// 过期时刻（UNIX 秒；默认 30 天）。
    pub expires_at: u64,
}

/// 授权码 / refresh token 存储后端抽象：`take_*` 为一次性消费（取出即删），
/// 天然防授权码重放；实现要求 `Send + Sync + 'static`（Arc 跨管线共享）。
pub trait CodeStorage: Send + Sync + 'static {
    /// 保存授权码（code 重复时覆盖）。
    fn save_code(&self, code: StoredCode) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
    /// 一次性取出授权码（取出即删；不存在或已过期返回 `None`）。
    fn take_code(&self, code: &str)
        -> impl std::future::Future<Output = anyhow::Result<Option<StoredCode>>> + Send;
    /// 保存 refresh token（token 重复时覆盖）。
    fn save_refresh(&self, token: StoredRefresh) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
    /// 一次性取出 refresh token（取出即删，轮换由调用方补存新条目；
    /// 不存在或已过期返回 `None`）。
    fn take_refresh(&self, token: &str)
        -> impl std::future::Future<Output = anyhow::Result<Option<StoredRefresh>>> + Send;
    /// 显式删除 refresh token（轮换保存失败等清理场景）。
    fn remove_refresh(&self, token: &str) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
}

/// 内部 dyn 适配层：RPITIT trait（当前 stable）不能构造 trait object，
/// provider 需以 `Arc<dyn ..>` 持有任意存储实现——经本 trait + 全量
/// blanket impl 桥接（[`CodeStorage`] 实现方仍写自然 `async fn`，装箱
/// 成本只在 provider 侧）。查找键取 `String` 所有权避免双生命周期标注；
/// 只桥接 provider 实际调用的方法（`remove_refresh` 留在
/// [`CodeStorage`] 公共面，revoke 类端点落地时再进适配层）。
pub(crate) trait DynCodeStorage: Send + Sync + 'static {
    fn save_code(
        &self,
        code: StoredCode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>>;
    fn take_code(
        &self,
        code: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Option<StoredCode>>> + Send + '_>,
    >;
    fn save_refresh(
        &self,
        token: StoredRefresh,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>>;
    fn take_refresh(
        &self,
        token: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Option<StoredRefresh>>> + Send + '_>,
    >;
}

impl<T: CodeStorage + ?Sized> DynCodeStorage for T {
    fn save_code(
        &self,
        code: StoredCode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async move { CodeStorage::save_code(self, code).await })
    }

    fn take_code(
        &self,
        code: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Option<StoredCode>>> + Send + '_>,
    > {
        Box::pin(async move { CodeStorage::take_code(self, &code).await })
    }

    fn save_refresh(
        &self,
        token: StoredRefresh,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async move { CodeStorage::save_refresh(self, token).await })
    }

    fn take_refresh(
        &self,
        token: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<Option<StoredRefresh>>> + Send + '_>,
    > {
        Box::pin(async move { CodeStorage::take_refresh(self, &token).await })
    }
}

/// 进程内内存存储（默认实现）：两张 `Mutex<HashMap>`，命中读取时惰性
/// 清理全部过期条目。
#[derive(Default)]
pub struct MemoryCodeStorage {
    codes: Mutex<HashMap<String, StoredCode>>,
    refreshes: Mutex<HashMap<String, StoredRefresh>>,
}

impl MemoryCodeStorage {
    /// 创建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清理过期条目并返回键对应条目（存在且未过期才命中）。
    fn take_locked<T>(map: &mut HashMap<String, T>, key: &str, expired: impl Fn(&T) -> bool) -> Option<T> {
        map.retain(|_, v| !expired(v));
        map.remove(key)
    }
}

impl CodeStorage for MemoryCodeStorage {
    async fn save_code(&self, code: StoredCode) -> anyhow::Result<()> {
        self.codes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(code.code.clone(), code);
        Ok(())
    }

    async fn take_code(&self, code: &str) -> anyhow::Result<Option<StoredCode>> {
        let now = unix_now();
        let mut codes = self.codes.lock().unwrap_or_else(|p| p.into_inner());
        Ok(Self::take_locked(&mut codes, code, |v| v.expires_at <= now))
    }

    async fn save_refresh(&self, token: StoredRefresh) -> anyhow::Result<()> {
        self.refreshes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(token.token.clone(), token);
        Ok(())
    }

    async fn take_refresh(&self, token: &str) -> anyhow::Result<Option<StoredRefresh>> {
        let now = unix_now();
        let mut refreshes = self.refreshes.lock().unwrap_or_else(|p| p.into_inner());
        Ok(Self::take_locked(&mut refreshes, token, |v| v.expires_at <= now))
    }

    async fn remove_refresh(&self, token: &str) -> anyhow::Result<()> {
        self.refreshes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(token);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_code(code: &str, ttl: u64) -> StoredCode {
        StoredCode {
            code: code.to_string(),
            client_id: "web-app".into(),
            redirect_uri: "https://app.example.com/callback".into(),
            scope: "openid".into(),
            nonce: None,
            code_challenge: None,
            sub: "user".into(),
            expires_at: unix_now() + ttl,
        }
    }

    fn stored_refresh(token: &str, ttl: u64) -> StoredRefresh {
        StoredRefresh {
            token: token.to_string(),
            client_id: "web-app".into(),
            scope: "openid".into(),
            sub: "user".into(),
            expires_at: unix_now() + ttl,
        }
    }

    // 测试统一走 UFCS（`CodeStorage::` 前缀）：模块内 CodeStorage 与
    // DynCodeStorage 两个 trait 同在作用域，方法名同名会歧义
    #[tokio::test]
    async fn code_single_consumption() {
        let storage = MemoryCodeStorage::new();
        CodeStorage::save_code(&storage, stored_code("abc", 600)).await.unwrap();
        let taken = CodeStorage::take_code(&storage, "abc").await.unwrap();
        assert!(taken.is_some());
        // 一次性消费：第二次取不到（防授权码重放）
        assert!(CodeStorage::take_code(&storage, "abc").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn expired_code_and_refresh_invisible() {
        let storage = MemoryCodeStorage::new();
        CodeStorage::save_code(&storage, stored_code("old", 0)).await.unwrap();
        CodeStorage::save_refresh(&storage, stored_refresh("r-old", 0)).await.unwrap();
        // 过期（expires_at <= now）即视为不存在
        assert!(CodeStorage::take_code(&storage, "old").await.unwrap().is_none());
        assert!(CodeStorage::take_refresh(&storage, "r-old").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn refresh_take_remove_roundtrip() {
        let storage = MemoryCodeStorage::new();
        CodeStorage::save_refresh(&storage, stored_refresh("r1", 600)).await.unwrap();
        let taken = CodeStorage::take_refresh(&storage, "r1").await.unwrap().expect("take");
        assert_eq!(taken.client_id, "web-app");
        // take 即删
        assert!(CodeStorage::take_refresh(&storage, "r1").await.unwrap().is_none());
        // 显式 remove：不存在也是 Ok
        CodeStorage::remove_refresh(&storage, "r1").await.unwrap();
    }

    #[tokio::test]
    async fn dyn_adapter_roundtrip() {
        // DynCodeStorage 适配层（provider 实际调用面）与 RPITIT 面行为一致
        let storage: std::sync::Arc<dyn DynCodeStorage> =
            std::sync::Arc::new(MemoryCodeStorage::new());
        DynCodeStorage::save_code(&*storage, stored_code("dyncode", 600))
            .await
            .unwrap();
        assert!(DynCodeStorage::take_code(&*storage, "dyncode".into()).await.unwrap().is_some());
        assert!(
            DynCodeStorage::take_code(&*storage, "dyncode".into())
                .await
                .unwrap()
                .is_none()
        );
        DynCodeStorage::save_refresh(&*storage, stored_refresh("dynr", 600))
            .await
            .unwrap();
        assert!(
            DynCodeStorage::take_refresh(&*storage, "dynr".into())
                .await
                .unwrap()
                .is_some()
        );
    }
}
