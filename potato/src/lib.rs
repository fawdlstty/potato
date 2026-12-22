#![cfg_attr(not(feature = "std"), no_std)]

// 加密后端互斥守门（2026-12-04 拍板）：aws-lc 与 ring 二选一。
#[cfg(all(feature = "aws-lc", feature = "ring"))]
compile_error!("features `aws-lc` and `ring` are mutually exclusive");
// 后端可用性（2026-12-14 拍板）：std 树允许无加密后端编译——SSL/TLS
// 能力整体缺席（禁用而非报错）；依赖 SSL 的 feature 在两后端均未启用
// 时显式报错引导选后端（下面 10 条，每个 feature 一条）；非 SSL 原语
// （sha1/sha256/hmac-sha256）由 crypto.rs 内 RustCrypto 纯 Rust 实现
// 兜底，websocket 握手 / jwt / 媒体鉴权 / token 哈希继续可用。
#[cfg(all(feature = "tls", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `tls` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "http2", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `http2` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "grpc", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `grpc` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "http3", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `http3` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "webtransport", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `webtransport` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "masque", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `masque` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "dns", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `dns` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "doq", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `doq` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "acme", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `acme` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "webrtc", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `webrtc` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");
#[cfg(all(feature = "oidc", not(any(feature = "aws-lc", feature = "ring"))))]
compile_error!("feature `oidc` 依赖加密后端：请启用 `aws-lc`（默认）或 `ring` 之一");

extern crate alloc;

// crate 内使用生成的 gRPC 代码（full/grpc/health.rs include OUT_DIR 产物）
// 与 potato-macro 属性宏时，生成物/宏展开物里的 `::potato::` 绝对路径
// 需要本 crate 能以 potato 名字解析——extern crate self 是标准解法。
// 下游用户 crate 不受影响（其 ::potato 指向真正的依赖 crate）。
#[cfg(feature = "grpc")]
extern crate self as potato;

#[cfg(feature = "std")]
mod full;

#[cfg(feature = "std")]
pub use full::*;

#[cfg(feature = "metrics")]
pub mod metrics;

#[cfg(feature = "jsonrpc")]
pub mod jsonrpc;

/// GraphQL 端点运行时（feature = "graphql"）：自研解析器/执行器/
/// introspection/graphql-transport-ws 订阅；`#[graphql]` 属性宏生成
/// Field 包装 + Builder 宏 + schema 描述四件套
#[cfg(feature = "graphql")]
pub mod graphql;

#[cfg(feature = "webfinger")]
pub mod webfinger;

/// DNS 查询统一模块（feature = "dns"）：服务端 `#[potato::dns_query]`
/// DoH 端点宏 + 客户端 `dns_query!`（`dns://` 标准 DNS 与 `http(s)://`
/// DoH 同入口）
#[cfg(feature = "dns")]
pub mod dns;

/// AI 基础协议层（feature = "ai"）：四种直连 LLM 协议客户端、服务端
/// SSE/NDJSON 流发射器与 Chat Completions 透传中继
#[cfg(feature = "ai")]
pub mod ai;

/// 隧道（Responses over WebSocket 反向代理，feature = "tunnel"）：本地
/// 无公网服务经云端 Hub 反向导出；agent 端 ws:// 地址分流零新增 API，
/// Hub 端 `use_tunnel` 唯一挂载
#[cfg(feature = "tunnel")]
pub mod tunnel;

#[cfg(feature = "mcp")]
pub mod mcp;

#[cfg(feature = "a2a")]
pub mod a2a;

#[cfg(feature = "mercure")]
pub mod mercure;

/// Git smart HTTP 服务端面（feature = "git"）：`#[git_clone]` /
/// `#[git_push]` 宏（宏名即操作语义，handler 返回 `GitRepo`）+ v0 协议
/// 引擎（info/refs 广告 + upload-pack 打包流式响应），gitoxide 底层
/// 积木承担对象库与 pack 生成
#[cfg(feature = "git")]
pub mod git;

#[cfg(feature = "tus")]
pub mod tus;

/// OAuth 2.0 / OIDC（feature = "oidc"）：`OidcProvider` 发行侧（authorize/
/// token/jwks/userinfo/discovery 端点族）与 `OidcClient` 接入侧成对；
/// id_token 签发复用自研 `potato::jwt`（ES256/RS256 + kid）
#[cfg(feature = "oidc")]
pub mod oidc;

#[cfg(feature = "signatures")]
pub mod signatures;

#[cfg(feature = "media")]
pub mod media;

// lite 在 std 下也参与编译：其 websocket 子模块（泛型 WebsocketIo 客户端）
// 与 block_on 执行器对单线程泵模型同样有用；lite 顶层的 HttpMethod/HttpRequest
// 等与 full 同名，仅在 no_std 下 glob 导出。
#[allow(dead_code, unused_imports)]
mod lite;

/// 轻量泛型 WebSocket 客户端（no_std 同源实现）：任何实现
/// [`wslite::WebsocketIo`] 的 socket（含同步 socket 包一层即时完成的
/// future）即可驱动，read/write/掩码/Ping 应答/分片重组全部内置。
#[cfg(feature = "websocket")]
pub mod wslite {
    pub use crate::lite::websocket::*;
}

#[cfg(feature = "std")]
pub use lite::block_on;

#[cfg(not(feature = "std"))]
pub use lite::*;

#[cfg(not(feature = "std"))]
pub use potato_macro::{
    http_delete, http_get, http_head, http_options, http_patch, http_post, http_put,
};
