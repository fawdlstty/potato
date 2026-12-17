//! 域名路由测试的域站点声明（tests/domains/ 集中形态）：每站点一行原生
//! mod 声明，`#[potato::domain]` 只做域名采纳，文件加载完全是 rustc 原生
//! mod 机制（单文件 foo.rs 与目录 foo/mod.rs 两形态自动兼容）。

// 单文件形态：rustc 原生解析 domains/example1_com.rs
#[potato::domain("example1.com")]
mod example1_com;

// 目录形态：rustc 原生解析 domains/api_example1_com/mod.rs
#[potato::domain("api.example1.com")]
mod api_example1_com;

// 通配域名站点（*.tenant.example1.com，模块归属形态）
#[potato::domain("*.tenant.example1.com")]
mod tenant;

// IP 站点：Host 剥端口后为任意合法 IP 字面量即命中，不写死具体 IP
#[potato::domain(ip)]
mod intranet;
