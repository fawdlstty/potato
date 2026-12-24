# potato 设计说明

高性能、简洁的 HTTP 框架，支持 HTTP/1.1、HTTP/2、HTTP/3，同时提供客户端与服务端能力。（用户要求，见 README）

## 模块与 feature

- `potato/`：框架主体 crate。服务端（HttpServer：h1 keep-alive + 流水线、h2、h3）、客户端（get! 等宏）、WebSocket、TLS、OpenAPI、WebDAV、SSH 跳板反向代理、ACME、WebRTC/WebTransport、会话缓存、限流限速、流媒体、gRPC、GraphQL、Git、DNS、AI、OAuth/OIDC 等能力，经 feature 开关裁剪：default = std/aws-lc/websocket/openapi/tls/embed-zstd，full 全开。（AI 演绎，依据 Cargo.toml features 与 examples）
- `potato-macro/`：过程宏 crate——路由宏族 `#[http_get]` 等、`#[domain]`、`#[controller]`、`#[grpc]`、`#[graphql]`、`#[dns_query]`、`#[git_clone]`/`#[git_push]`、`#[http_live]`、`push!`、`embed_dir!`/`embed_dir_zstd!`。（AI 演绎）
- `potato-build/`：零依赖编译期 crate，proto3 自研解析器 + gRPC 代码生成，build.rs 调用。（AI 演绎）
- `examples/`：按编号排列的服务端/客户端示例集；`docs/`：VuePress 2 文档站（potato.fawdlstty.com）；`scripts/patch-vuepress-ssr-externals.cjs`：docs 构建补丁（SSR externals 扩为 `@vue/*`，修 navbar SSR 丢失，postinstall 自动重放）。（AI 演绎）
- `benchmark/`：`qps_test/` 压测实验台、`techempower/`、`web-frameworks/` 榜单参赛目录（见「基准与压测」节）。（AI 演绎）
- `fuzz/`：cargo-fuzz crate，覆盖 HTTP/1.1 自研分帧状态机（头解析/chunked body/响应解析），断言内存安全与走私防御语义（TE+CL 并存、重复/冲突 CL、1.1 多 Host 一律拒绝，对齐 hyper；flush 探测与真解析一致性）；零运行时代价。（用户要求 + AI 演绎）
- no_std lite：`default-features = false` 裁到 lite 形态——无 std/TLS/加密后端/域名能力，仅 h1 基础路由 + 泛型 WebSocket 客户端（`wslite`）+ `block_on`；协议 feature 各自声明 std 依赖。（AI 演绎）

## 接口统一总则

- **规则一（HTTP 承载协议）**：凡承载在 HTTP 之上的协议一律不新建监听类型，统一 `HttpServer::new(addr)` + `server.configure(|ctx| ctx.use_xxx(...))` + `serve_*()` 三段（configure 收 Fn 可重复调用）。（用户要求）
- **规则二（独立传输协议）**：凡自带独立监听的协议统一与 HttpServer 同构三件套 `XxxServer::new(addr)` + `configure(callback)` + `serve(...)`，标配 `shutdown_signal()`/`set_shutdown_grace()`；已落地 RTMP/RTSP/DNS/DoT/DoQ。（用户要求 + AI 演绎）
- **豁免口径**：gRPC/GraphQL（宏 + inventory 自动注册）、WebSocket（handler 内升级）、ACME（serve_acme 传输层入口）是协议形态决定 API 形状，不算破坏统一。（AI 演绎）
- **挂载路径约定**：端点家族一律 path 首参挂载（mcp/a2a/mercure/tus/jsonrpc 统一 `use_x(path, server)`）；协议强制路径（gRPC 注册表/ACME 挑战/webfinger/.well-known）保留为「协议常量 + 可覆盖」；媒体容器（WS-FLV/HTTP-FLV/HLS）按请求形态自动分流，客户端 `pull(url)` 按 scheme 同口径分流，不做多套独立挂载。（用户要求）
- **媒体总线**：StreamHub 为进程级单例，挂载家族、独立监听三件套、客户端桥接器统一经总线衔接（详见流媒体节）。（用户要求）

## 服务端

### HttpServer 与协议入口

- 三段式：`HttpServer::new(addr)` + `configure(|ctx| ...)` + `serve_*()`。（用户要求）
- serve 入口族：`serve_http()` 明文 h1 / `serve_https(cert, key)` / `serve_http2(cert, key)` TLS h2 / `serve_http2_without_encrypt()` 明文 h2c / `serve_http3(_without_encrypt)(cert, key)` / `serve_acme(domain, email)[_with_opts]`（自动 80 口 HTTP-01 签发+续期）/ `serve_tunnel()`（ws 地址显式隧道）。（AI 演绎）
- `serve([Proto::Http1/Https1/Http2/Https2/Http3])` 统一入口：枚举直写协议清单、任意组合；TCP 同端口按连接首字节嗅探分流（`0x16`→TLS 握手按 ALPN 分派，明文首行匹配 h2c preface→h2c，其余 h1，已读字节回放不丢）；Http3 同端口 UDP 并跑（证书表选证，无证书 rcgen 自签兜底）；单协议清单直派快路径。启动校验：空清单报错、TLS 而无证书报错、全明文而有证书 warn、路由域名集与证书表一致性 warn。（用户要求 + AI 演绎）
- 证书：`cert(hosts, cert_path, key_path)` PEM 登记 / `cert_bytes(hosts, cert_pem, key_pem)` 内存注入（同域换新）/ `cert_acme(domains, email)` ACME 组（serve 内自动首签+续期+表替换；仅 HTTP-01，通配域名报错走手动通道）。hosts = 单域名 / 数组一张多 SAN / `*.x` 通配 / `"*"` 默认证书（至多一次）；IP 字面量启动报错（IP 直连不发 SNI，走 `"*"`，IP SAN 用户自备）。SNI 选证：精确（大小写不敏感）→ `*.x` 单层 → 默认 → 表内第一张；`watch_certs(bool)` mtime 热重载（整表替换，在途连接不受影响）。（用户要求 + AI 演绎）
- 停机与运维：`shutdown_signal()` 触发后按 `set_shutdown_grace(dur)` 排空在途连接；连接任务/配额按 server 实例隔离，同进程多 server 停机互不影响；`set_reuseport(bool)` SO_REUSEPORT（仅 Unix）；`alt_svc(value)` 全局 Alt-Svc 广告头。（AI 演绎）
- 每核拓扑（release 默认启用，debug 默认共享；`POTATO_PER_CORE` env 显式覆盖）：N 个 current-thread worker、连接终身单线程亲和；默认「单 listener + 专用 accept 线程 round-robin 均衡分发」（`POTATO_PER_CORE_BALANCED=0` 退回 SO_REUSEPORT 内核哈希，`POTATO_PER_CORE_THREADS` 定 worker 数，`POTATO_PER_CORE_PIN=1` 绑核实验）；TLS 握手落 worker 本地后台任务；h3/ACME 仍共享拓扑；闭环压测定案：吞吐上限在每请求唤醒延迟链，分发形态 d1 显著优于共监听，为正解默认形态（Linux/Windows 统一实现）。（AI 演绎）

### 路由与域名

- 宏路由：`#[http_get("/user/{id}")]` 等 8 方法宏 + `#[controller("base")]` struct 分组（方法路由路径自动拼接）；模板 `{name}` 按 handler 同名参数类型自动解析（String/bool/全部数值类型），参数须占满整段，编译期校验模板合法性，类型不匹配 400。（用户要求 + AI 演绎）
- 匹配算法：静态精确表 + 动态模板按段数分桶（固定段 `==` + 参数段非空捕获，严禁正则），固定段精确命中优先于参数段；HEAD 回退 GET、OPTIONS Allow 聚合；h1/h2/h3 共用同一分发；参数以原始路径字节零拷贝捕获（%2F 不切分段），`req.path_param(name)` 手动取值（无宏路由/controller 亦可用）。（AI 演绎，对标 actix/axum）
- 路由宏伴随属性：`#[cors(...)]`、`#[header(Key = "value")]`（固定响应头）、`#[max_concurrency(N)]`（路由并发上限）、`#[limit_size(header=, body=)]`（handler 级体积上限）、`#[doc(hidden)]`/`#[doc = "..."]`（OpenAPI）。handler 参数按类型注入（路径参数/查询/表单/body/`&mut HttpRequest`/OnceCache/SessionCache，顺序无关），返回 HttpResponse/字符串/JSON/Result 均可；`#[derive(StandardHeader)]` 枚举↔标准头名互转。（AI 演绎）
- 域名站点：`#[potato::domain("example.com")] mod site;` 标 mod 声明即采纳（rustc 原生 mod 机制，`foo.rs`/`foo/mod.rs` 自动兼容）；`#[domain(ip)]` 归类 IP 站点（Host 剥端口后为合法 IP 字面量即命中，不写死 IP；多个 ip 站收集期 panic）。域内路由零标注自动归属（注册物模块路径前缀匹配，子文件天然命中）；显式路由宏 `domain = "..."` 参数优先于模块归属（支持 `*.x` 单层通配），冲突 warn 以显式为准；不声明 domain = 全域共享。（用户要求）
- 分发分层：Host 剥端口 + 大小写不敏感 → 域精确表 → 域通配表 → IP 站点表 → 全局共享表；每层内完成完整方法语义（精确/动态/HEAD 回退/OPTIONS）未命中才落下一层；域表空短路直达全局表（无域名项目行为与开销不变）；域内可见「本域 + 共享」路由；h2/h3 `:authority` 归一进 Host，无 Host 请求视为未命中；`req.domain()` 返回去端口归一化匹配键。带 domain 路由不参与静态模板登记；lite 无域名能力（宏参数吞掉）。（AI 演绎）

### 请求与响应

- `HttpRequest` 公开字段：method/url_path/url_query/url_query_raw/url_path_params/headers/trailers/body/body_pairs（表单）/body_files（multipart 文件）/body_dup_files/body_unselected_files/body_malformed_multipart/client_addr/exts。方法：`path_param`/`raw_query`（原始查询串）/`set_header`/`get_header`/`domain()`/`basic_auth_credentials()`/`bearer_token()`/`check_precondition_headers()`（If-Match 系→304/412）。（AI 演绎）
- multipart 请求体解析以 Content-Type boundary 为门：boundary 按 RFC 2046 §5.1.1 校验（至多 70 字节、bcharsnospace 字符集、末字符非空格，引号包裹同规则），非法 boundary 一律不按 multipart 解析（body_files 留空，由上层判 415/400）。（AI 演绎）
- `HttpResponse`：内容构造器 html/css/csv/js/text/json/xml/png；状态构造器 not_found/bad_request/error/unauthorized_basic(realm)/too_many_requests/service_unavailable/precondition_required 等；`add_header`/`append_header`（多值）/`retry_after_secs`/`rate_limit(limit, remaining, reset)`/`server_timing`；`add_trailer`（chunked trailer，禁帧控/hop-by-hop 字段）；体 `Data(Vec<u8>) | Stream(rx)`。（AI 演绎）
- 流式构造器：`chunked(rx)` 通用分块流 / `sse(rx)` text/event-stream / `mjpeg(rx)` + `mjpeg_frame(jpeg)`（multipart/x-mixed-replace 摄像头流）。（AI 演绎）
- 文件与 Range：`from_file(path, download, meta)`/`from_mem_file` 自动 ETag/Last-Modified/Range；`partial_content`（206 单区间）/`multipart_byteranges`（多区间）；`utils::range` 解析器公开（bytes 单位、多区间排序合并、语法非法整头忽略回 200、全越界 416 + `bytes */{size}`、16 条上限防放大）。（用户要求 + AI 演绎）
- 压缩：响应按 Accept-Encoding 协商 gzip；`ctx.set_disable_compress(true)` 关闭协商（响应恒不压缩）。（AI 演绎）

### Cookie 与会话

- `CookieBuilder`：name/value + path/domain/expires/max_age/secure/http_only/same_site 链式，生成 Set-Cookie / 删除 Cookie 串。（AI 演绎）
- `SessionCache`：请求级类型化缓存 + Cookie 读写（`get/set_cookie`、`apply_cookies` 注入响应）；JWT 侧 `generate_token(user_id, ttl)`/`parse_token`/`from_token`（token 哈希为键的进程级会话缓存，过期自动清理）/`invalidate`（登出仅删服务端缓存，JWT 本体仍有效至 exp，硬吊销需短 TTL + 刷新流或 jti 黑名单）。（AI 演绎）
- `OnceCache`：单请求内前处理/handler 间类型化传参（`get<T>/set/remove`）；controller 字段声明即自动注入。（AI 演绎）
- `ServerAuth::jwt_issue/jwt_check`：进程级 JWT 签发/校验（sub+exp）。（AI 演绎）

### 管线与挂载

- 管线：`configure(|ctx: &mut PipeContext| ...)` 装配；`use_custom[_sync](fn)` 中间件（返回 Some 短路应答）；`use_preprocess`/`use_postprocess` 全局前后钩子（宏 `#[preprocess]`/`#[postprocess]` 标注函数自动注册）；`#[handle_error]` 全局错误处理器（`(&mut HttpRequest, anyhow::Error) -> HttpResponse`，支持 async）。（AI 演绎）
- 限流限面：`use_limit_size(header, body)` 请求体积上限 / `use_transfer_limit(in_bps, out_bps)` 连接级限速（失败 panic，`try_` 版返回 Result）/ `set_max_connections` 全局并发连接上限（超限拒绝）。（AI 演绎）
- `use_vhost(pattern, configure)`：Host 精确或 `*.x` 单层通配命中即整条改由内层管线处理（防环只递归一层；宏路由是进程级全局表不做 vhost 隔离）。（用户要求 + AI 演绎）
- `use_reverse_proxy(url_path, proxy_url, modify_content)` 前缀反向代理（连接池/流式/hop-by-hop 剥离，可改写内容）；`use_connect_tunnel(callback)` CONNECT 隧道钩子 + `req.connect_tunnel_to(authority)`（200 + 连目标 + 双向泵）或 `req.upgrade_tunnel()` 自管泵流，拒绝回落 501；泵读写半所有权分离，EOF 半关闭传播。（用户要求 + AI 演绎）
- `use_early_hints(&[...])` 静态 103 Early Hints（h1 GET/HEAD 最终响应前直写）；`use_jemalloc(url_path)` 堆 profile 端点（jemalloc feature，非 Windows）。（AI 演绎）

### 全局配置

- `ServerConfig` 进程级配置（serve 前设置）：set_jwt_secret / set_ws_ping_duration / set_max_header_count·bytes / set_max_body_bytes / set_max_connections / set_ws_max_frame_size·message_size / set_ws_permessage_deflate / set_request_timeout / set_tls_handshake_timeout / set_ultraspeed / set_alt_svc，各有对应 getter。（AI 演绎）

### 静态资源

- `use_location_route(url_path, dir, allow_symlink_escape)` 磁盘目录映射（路径穿越防护）；`use_embedded_route(url_path, embed_dir!(...))` rust-embed 内嵌原始字节；`use_embedded_route_zstd(url_path, embed_dir_zstd!(...))` 构建期 zstd-19 压缩内嵌（命中才解压 + OnceLock 缓存，ETag 按压缩字节算 304 全程不解压；debug 构建展开为运行时目录直读保留热改；musl release 实测 3.8MB 资产再省 2.83MB）。（用户要求 + AI 演绎）
- 目录索引：目录路径（末段无扩展名）探测 index.html/index.htm 直接命中（磁盘与内嵌同口径，命中键兼作 MIME 判定）。（用户要求 + AI 演绎）
- 静态模板快路径：`potato::register_static_template(path, method, body)` 登记后，命中门控（GET/keep-alive/无压缩协商/无请求体/默认管线形态——带 CORS 等管线项的实例不命中）跳过管线直写预构造字节（Date 按秒刷新，未登记零开销）；`#[http_get]` 修饰的零参同步 `-> &'static str` 单字面量（含 const/static 别名）handler 宏展开期自动登记，用户零配置。（用户要求 + AI 演绎）

### WebSocket

- 服务端：`req.is_websocket()` / `req.upgrade_websocket()` 101 升级；帧 `WsFrame::Text/Binary/Close`，`recv()` 自动应答 Ping、空闲探活（连续 3 次失败断连）、帧长上限防护、RFC 6455 掩码方向校验；`fork()` 共享底层流的只写句柄（订阅泵/隧道出向泵用，帧级原子写无交错）；50ms 短持有读窗口防 fork 泵饿死。（AI 演绎）
- 客户端：`Websocket::connect(url, headers)` / `connect_with_options(url, headers, WebsocketOptions)`（子协议候选校验/TLS/代理/连接超时/压缩协商；wss 归一化；101 同段捎带首帧字节回填防错位）；无会话宏 `websocket!(url, Header = value)`。（AI 演绎）
- permessage-deflate（RFC 7692）：全局 `set_ws_permessage_deflate`（默认关）握手协商，RSV1 全链路校验、整消息压缩、解压截断防炸弹；RFC 8441 WebSocket over HTTP/2（扩展 CONNECT）服务端已支持且 deflate 语义自动继承——客户端侧受 h2 crate 上游阻塞未做。（用户要求 + AI 演绎）
- no_std 泛型客户端 `wslite`：任何实现 `WebsocketIo` 的 socket 可驱动（read/write/掩码/Ping 应答/分片重组内置）。（AI 演绎）

### OpenAPI

- `ctx.use_openapi(url_path)` 同路径挂 OpenAPI JSON + Swagger UI；文档自路由宏 inventory 自动生成：`#[doc="..."]`→summary、`#[doc(hidden)]`→隐藏、SessionCache/limit_size→auth 标记、controller→tag 分组（无则按路径段推导）；路径/查询/请求体 schema 与 contact（CARGO_PKG_AUTHORS）自动推导；文档暴露全部路由，生产建议 use_preprocess 加鉴权。（AI 演绎）

## gRPC / gRPC-Web（`grpc` feature）

- 定位：服务端 + 客户端，同端口与普通 HTTP 路由共存（注册路径表精确匹配，非 grpc content-type 或未注册路径回落普通管线）。（用户要求）
- 与 tonic 四差异：well-known types 一概映射原生 Rust 类型（Timestamp→SystemTime、StringValue→Option、Empty→()、Struct→serde_json 等）；非流式参数全打散（顶层字段逐个成参数，返回值不打散）；生成 Controller 风格 trait（服务端 struct 实现，客户端 `XxxClient` 实现同一 trait 可 mock）；实现内 `self.grpc_ctx()` 取客户端 IP/metadata/grpc-timeout/传输形态（task-local 注入）。（用户要求）
- 组件：`potato_build::Builder::new().add_proto(..).compile()` 写 `$OUT_DIR/potato_grpc.rs` 经 include!（每 service 生成服务 trait + `PATH_*`/`GRPC_PATHS`/`GRPC_TRANSCODING` 常量 + 客户端 `XxxClient` + 消息 struct；proto2/editions/group 拒绝）；运行时并入 `potato::grpc`（Status 16 标准码/帧/Streaming/GrpcContext/注册表）；`#[potato::grpc(构造表达式)]` 标 impl 块展开挂载 + inventory 注册。（用户拍板 + AI 演绎）
- 打散细节：一层打散不递归；消息字段统一 Option presence；serde rename = proto 原始字段名；嵌套 message 嵌套 mod；server-streaming 返回 `Streaming<T>`（tokio mpsc Receiver 别名）；client-streaming/bidi 双侧已落地，flow control/字节上限/超时与 unary 同构。（用户要求 + AI 演绎）
- 传输：5 字节前缀帧（flag bit0=压缩，逐消息 gzip、空消息不压缩）；h2 trailers + gRPC-Web h1 `0x80` trailer 帧；gRPC-Web text（base64）请求统一归一（整帧序列主形态 + 逐帧兼容形态），失败=畸形回 INTERNAL 不回落；`+json` codec 全形态 codec 感知。CORS：h1 预检与响应头沿用普通管线，h2 浏览器跨域按 Origin+use_cors 注入（`origin="*"`+credentials 镜像请求 Origin；headers/expose_headers 配 `"*"` 即 Any）。（AI 演绎）
- 转码（`google.api.http` 注解）：rpc 加 option 即自动暴露 REST+JSON——模板 `{var}`/`{var=*}`/`{var=**}`/点分段嵌套/末段 `:verb`，变量值 percent-decode；body 选择器 `""`=全 query / `"*"`=整包 JSON / 字段路径；query 参数按字段类型化（i64/u64 canonical 字符串、bool、repeated 同名聚合、未知参数严格拒绝）；响应 unary=200 canonical JSON、server-streaming=换行分隔 JSON、错误=Google 风格 JSON + HTTP 状态映射（NOT_FOUND→404 等，Connect 同表）、路径命中方法不符 405、client-streaming 方法带注解构建期报错；与已注册 HTTP 精确路由同名启动期 panic；h3 无 gRPC 承载不覆盖。（用户要求 + AI 演绎）
- Health/Reflection 零配置内置：`grpc.health.v1` Check/Watch 随 feature 自动注册（`health::set_serving/set_not_serving/set_status/clear` 维护，未登记 Check 回 NOT_FOUND）；`grpc.reflection.v1alpha/v1` 双路径（描述符「目标+传递依赖」闭包下发、list_services、扩展查询 UNIMPLEMENTED）。（用户要求 + AI 演绎）
- 客户端：`XxxClient::connect(url)`（http://=h2c、https://=TLS+ALPN，惰性建连）/`new(channel)` + `with_metadata`/`with_timeout`/`set_default_metadata`；四形态 rpc 同名方法；发射为标准 gRPC wire 路径与 tonic 互通（服务端注册键 dotted，lookup 标准→dotted 回落衔接，dotted 直连原语义不变）；`GrpcChannel` 四类 invoke 入口（unary/server/client/bidi streaming）；`GrpcWebClient`（h1/h2 浏览器形态、text 帧开关）、`ConnectClient`（application/(connect+)proto|json，MessageCodec Proto/Json）；Health/Reflection 客户端公开化。（用户要求 + AI 演绎）
- 示例与回归：`examples/grpc_demo/` 最小工程、`grpc_fields_demo/` 全字段 conformance（15 标量/oneof/嵌套/well-known/边界值）；tests：runtime/conformance/transcoding/generated_client/streaming_client 五套 + fuzz `grpc_frame_decode`。（用户要求补测 + AI 演绎）
- 余量：+json 编码客户端与 OpenAPI 集成评估留待立项。（AI 演绎）

## GraphQL（`graphql` feature）

- 用户视角：`#[potato::graphql]` 标 struct=查询对象 / enum=union / handler=端点（必须写在 `#[http_*]` 上面——属性宏自上而下展开）；返回 `User`/`Result<User>`/`Vec<User>`/`Result<Vec<User>>` 零改写译成 `Graphql<T>` 家族，可选注入 `&GraphqlContext` 形参。端点即普通 `#[http_get]`/`#[http_post]`：POST body `{"query","variables","operationName"}`、GET url query 同名参数、GET+`Accept: text/html` 回内嵌 GraphiQL；同路径多通道（如 POST+WS）写两个变体 fn。（用户要求 + AI 演绎）
- struct 展开四件套：字段 `Field<T>` 四态包装（Value/Sync/Async/Stream，Stream 仅订阅）+ `impl GraphqlObject`（GQL_DESC schema 描述）+ `UserBuilder!` 构造宏 + 同名中间类型（宏/类型分属不同 namespace）；schema 沿字段引用闭包遍历，无全局注册表。（AI 演绎）
- Builder 分派按字面语法：值→Value、`||{}`/`|ctx|{}`→Sync、`async move{}`→Async；出现带参闭包整体展开为中间类型，**续接 `.build(g)` 交接**（缺 build 编译失败）；逃生门 `Field::sync/async_/stream` 显式构造。（用户拍板 + AI 演绎）
- 字段类型判定：`Option<T>` nullable、`Vec<T>` 数组递归、叶子 serde 直出、`#[graphql]` 对象按子选择集递归 resolve（autoref 特化：对象优先、Serialize 兜底）；非 Option = NonNull 是 per-field null 传播的基础。（AI 演绎）
- 解析器（零新依赖自研）：多 operation、别名、参数（字面量与 `$var`）、named/inline fragment、`@skip`/`@include`、语法错误带位置；自定义 directive 遇之报错；`__schema`/`__type`/`__typename` introspection 标准输出（数据源 = GQL_DESC 闭包 + 标量静态描述）。（AI 演绎）
- 执行器：选择集折叠（fragment 展开+指令裁剪）先于 handler 调用并构建为 GraphqlContext——未选中字段完全跳过（Sync 不调用、Async 不创建）；同层异步字段并行（query），mutation operation 串行；错误 per-field（本字段 null + errors），NonNull 字段错误沿父链上溯至最近 Option 边界或根。（用户拍板）
- 响应信封：状态码一律 200；执行已发生→`{"data":...}`（字段错误附 errors）；handler Err→`{"data":null,"errors":[...]}`；请求级错误→仅 `{"errors":[...]}`；字段名严格同名逐字匹配（无 camelCase 宽容，自定义用别名）。（用户拍板）
- `GraphqlContext` 三步全显式：①注入（wrapper 类型特判注入形参）→②判断（`get` 字段参数遮蔽 variables、`contains`/`field`/`selection` 本层选择集）→③交接 `.build(g)`；graphql 通道具名参数从 variables 按名提取（var_get 类型转换）。（用户要求 + AI 演绎）
- mutation：`impl User {}` 关联函数（无 self，输入全来自参数——参数字段级优先 variables 兜底、Option 缺省 None、`&GraphqlContext` 注入方法层；带 self/返回 Stream 定向报错）；块级 `#[potato::graphql(mutation)]` 全量或裸锚点+方法级 `#[mutation]` 逐个（孤立 `#[mutation]` rustc 原生硬报错）；宏在展开处（具体类型语境）按 op_kind 分流 `mutate::<T>`，方法调用即触发、handler 副作用零发生；探测机制要求 `&&Probe` 双引用 autoref 且仅具体类型语境（泛型体内恒退化）。（用户拍板 + AI 演绎）
- 订阅：同路径 WebSocket 升级走 graphql-transport-ws 闭环（connection_init/ack、subscribe→next/error/complete）；Stream 字段即订阅源，非 Stream 字段走单结果执行；mutation 在 WS 通道请求级拒绝（主通道 HTTP POST）。（AI 演绎）
- 客户端（`GraphqlClient` + 宏，端点路径统一方法首参）：`query/mutate/subscribe/query_raw(path, call)`；结构定义两端共用——`#[graphql]` struct 顺带生成 `UserQuery!`（四臂：`()` 全字段选择集 / `(id: 1, ..)` 带参进 variables / `(tick, ..)` subscription WS 客户端 / mutation 每方法 `UserRename!` 宏），值内联 DSL（禁字符串与 `$var`）；选择集按 GQL_DESC 自动渲染（union 内联片段+`__typename`），mutation/订阅 data 剥根字段反序列化；错误 `Result<T, Vec<GraphqlError>>` 信封原样；`query_raw` 手写完整 query 逃生门；`Field<T>` 补 Deserialize/Debug/value_of + 字段只读访问器。（用户拍板 DSL 值内联 + AI 演绎）
- 回归：test_graphql_mini/mutation/scratch/client 四套（方法表/双向隔离/跳过 handler 铁证/客户端宏四臂/订阅全生命周期）；验收四命令全绿。（AI 演绎）

## Git smart HTTP（`git` feature）

- 用户视角：`#[potato::git_clone("/{user}/{repo}.git")]` / `#[potato::git_push(...)]` 标 async handler 即托管端点（宏名即读写语义）；handler 自理鉴权与选仓，返回 `anyhow::Result<GitRepo>`：Ok 放行（框架接管协议面）、Err 拒绝（无 `Authorization`→401+WWW-Authenticate 弹凭据，带凭据拒绝→404 不暴露仓存在性）；`{reponame}.git` 参数带字面后缀为 git 家族专属形态；路径参数过安全守卫（禁 `/` `\` `..` 穿越违规 400）；随 `use_handlers()` 收编，未知 service 一律 403（不做 dumb 回退）。（用户要求 + AI 演绎）
- upload-pack（clone/fetch，v0/v2 同引擎）：v0——info/refs pkt-line 广告（能力声明/symref/peel/空仓 zero-id）+ POST 打包流式响应（gzip 请求体流式解码上限 100MB；`multi_ack_detailed`/`multi_ack`/单 ack 分档协商，公共点=odb.contains）；能力全量（include-tag/side-band-64k 与 side-band/shallow 全族/filter blob:none|limit|type|combine/want 可达校验，树深上限 2048 防栈溢出）；v2——`Git-Protocol: version=2` 分流 ls-refs + fetch 分节（stateless 零会话状态）；push 面恒 v0。（AI 演绎）
- receive-pack（push）：Content-Type 严校验 403 → gix 收包进隔离区 → 全对象连通性检查（失败整批 ng 丢弃不污染主库）→ migrate → `pre_receive` 钩子（Err 整批拒）→ CAS（不一致 `fetch first`）→ ref 原子更新（唯一临时名+fsync+rename，packed-refs 组级重写）；atomic 预检失败全不动+apply 失败快照回滚；进程级 per-repo 写锁串行化；non-bare 拒更新检出分支；钩子 `pre_receive`/`post_receive` builder 式闭包（push-options 传入，post 仅成功集触发）。真 git 2.43 实测 clone/fetch --deepen/--unshallow/filter/增量协商/push 全链（force/atomic/钩子拒绝/并发）+ v2 + fsck 全通。（AI 演绎）
- 对象引擎：gix 底层积木三步管线（count→iter→bytes 写任意 Write），pack 泵 spawn_blocking + mpsc 批量泵进 chunked 响应；refs 广告与 pkt-line 手写；坑：odb handle 并发 find 必须 `prevent_pack_unload()`。（AI 演绎）
- 已知限制：multi_ack ready 早停未实现；v0 ofs-delta 协商不读；refname 需 UTF-8；请求体先读后鉴权；git 家族模板不支持字面路径段。`GitRepo::open(path)` 打开裸仓或 `.git` 目录。（AI 演绎）
- 回归：test_git.rs 86 例 + 真 git e2e 进默认集（git 缺失自动跳过）。（AI 演绎）

## DNS 查询统一（DoH/DoT/DoQ，`dns`/`doq` feature）

- 服务端：`#[potato::dns_query("/dns-query")]` 属性宏标注即注册（GET `?dns=` / POST wire / Google·Cloudflare 风格 GET `?name=&type=` JSON API 三形态；wire 编解码/ID 回显/NXDOMAIN/Cache-Control 全库内）；handler 参数按类型注入（`&str`=域名统一小写、`RecordType`），返回 `Option<&'static str>`/`String`/`IpAddr`/`Vec<DohRecord>` 及 Result 包装（None=NXDOMAIN、Some(vec![])=NODATA、Err=SERVFAIL）。（用户要求 + AI 演绎）
- 三件套（规则二）：`DnsServer::new(addr)` UDP+TCP 同端口（serve() 无参经 inventory 自动复用 handler）/ `DotServer`（DoT，TLS 853）/ `DoqServer`（DoQ，QUIC 853，每查询一个双向 stream 事务；serve(cert_file, key_file)）；configure/shutdown_signal/set_shutdown_grace 标配；DNS 家族四承载共用一套 wire 与 handler（feature：dns=["std","tls"]、doq=["dns","quinn"]）。（用户要求 + AI 演绎）
- 客户端：`dns_query(url, host)` / `dns_query_records(url, host, rtype)` 按 scheme 分流——`dns://` 标准 DNS（UDP 缺省 53、TC 截断转 TCP）/ `tls://` DoT / `quic://` DoQ / `http(s)://` DoH（GET base64url 可缓存形态）；宽形态 `*_with_tls` 携带 ClientTlsConfig（自签/私有解析器）。（用户要求 + AI 演绎）
- 类型：RecordType/DohRecord（`.a/.aaaa/.txt/.cname/...` 构造族 + `.ttl`）/DohRData 轻量自建（Cow 字段零分配）。（AI 演绎）

## AI 模型协议层（`ai` feature）

- 五种直连协议客户端统一形态 `XxxClient::new(base_url, api_key)`：OpenAI Chat Completions / OpenAI Responses / Anthropic Messages / Ollama / Gemini；`chat`/`chat_stream` 多轮会话、`list_models` 校验（失败跳过的宽松语义）、推理强度 ReasoningEffort、会话状态 serialize/deserialize（跨版本稳定）；Chat Completions 与 Gemini 具备工具调用聚合与 `complete()` 代理循环（Gemini 走原生 generateContent/streamGenerateContent，function 名关联无 tool call id，thinkingConfig 经 effort 映射）。（用户要求 + AI 演绎）
- 服务端流发射器：`OpenAISender`（SSE）/`AnthropicSender`（SSE 事件序列）/`OllamaSender`（NDJSON）产出 `HttpResponse::sse` 流；帧按字节攒齐后整帧解码（多字节字符跨 chunk 安全）；消息日志随流更新。（AI 演绎）
- 透传中继：`forward_chat_completions(base_url, api_key, model, body)` 任意请求体原样转发（仅允许 model 替换与 include_usage 注入），非流式回完整 JSON、流式回逐事件原始 SSE 帧。（AI 演绎）
- 错误模型 `ai::Error`（Transport/InvalidConfig/ProtocolError/ProviderRejected/UnsupportedCapability/Closed）。（AI 演绎）

## 应用协议挂载

- **MCP Streamable HTTP**（`mcp` feature）：`McpServer::new(mount, name, version)` + `.tool/.resource/.prompt/.instructions`，`ctx.use_mcp(path, Arc)` 挂载；JSON-RPC 2.0、Mcp-Session-Id 会话、POST 单帧 SSE/json 双形态、GET 保活长连、DELETE 终止，协议版本 2025-06-18/2025-03-26 协商。客户端 `McpClient`（initialize/list_tools/call_tool/read_resource/get_prompt/事件流/终止）。（用户要求 + AI 演绎）
- **A2A**（`a2a` feature）：`A2aServer::new(mount, name, description, version)` + `.skill/.skill_examples/.on_message`，`ctx.use_a2a` 挂载；Agent Card 发现（agent-card.json/agent.json 双路径）、message/send（即刻终态 Task）、message/stream（SSE 两帧）、tasks/get/cancel。客户端 `A2aClient`（fetch_agent_card/message_send/message_stream/tasks_*）。（用户要求 + AI 演绎）
- **JSON-RPC 2.0**（`jsonrpc` feature）：通用信封（错误码常量、`parse_body` -32700/-32600 分诊、success/error_response）+ `JsonRpcServer` 方法注册表（`ctx.use_jsonrpc` 挂载，通知 202、未知方法 -32601）；mcp/a2a 信封同源复用。客户端信封 client_request/client_notification/parse_response。（用户要求 + AI 演绎）
- **WebFinger**（RFC 7033，`webfinger` feature）：`WebfingerServer::new()` 固定挂载 `/.well-known/webfinger` + `on_resource` 异步 resolver；JRD 响应 + CORS `*`、`rel` 过滤、缺失 400/未知 404/非 GET 405；ResourceDescriptor/LinkDescriptor 链式构造；`ctx.use_webfinger(Arc)` 挂载。（用户要求 + AI 演绎）
- **Mercure**（`mercure` feature）：`MercureHub::new(mount, jwt_secret)` + 进程内 `publish/publish_private` 直推，`ctx.use_mercure` 挂载；SSE 订阅（topic 必填、`*` 与 `path/*` 通配、Last-Event-ID 头/参数双形态回放）、POST 表单发布（选择器未命中 401）、JWT HS256 鉴权（anonymous 可开，subscribe/publish claim 分离）。客户端 `MercurePublisher`/`MercureSubscriber`（本地签发 JWT、Last-Event-ID 断点自动重连）。（用户要求 + AI 演绎）
- **tus 1.0.0**（`tus` feature）：`TusServer::new(mount, storage)` + `TusStorage` trait（内置 `LocalFsStorage`）+ `ctx.use_tus` 挂载；OPTIONS 发现/POST 创建（Upload-Length 与 Defer-Length 互斥）/HEAD 查偏移/PATCH 断点续传（offset 不等 409）/DELETE；id 白名单防穿越，版本不符 412。客户端 `TusClient`（发现/创建/分块上传断点续传/删除）。（用户要求 + AI 演绎）
- **metrics**（`metrics` feature）：零依赖 Prometheus 文本 0.0.4 Registry（counter/gauge/histogram，同 name+label 共享句柄；`Registry::global()` 进程单例），`ctx.use_metrics(path, registry)` 挂载端点。（用户要求 + AI 演绎）
- **HTTP Message Signatures**（RFC 9421，`signatures` feature）：`sign_request`/`verify_request` 对称 API；RFC 8941 手写 parser 子集（签名基逐行重建防篡改）、Ed25519/P-256/ML-DSA 三族算法、`content-digest`（RFC 9530）覆盖 body、created/expires 窗口校验。（用户要求 + AI 演绎）
- **反向隧道**（`tunnel` feature）：本地无公网服务经云端反向导出。agent 端 `HttpServer::tunnel("ws(s)://cloud/ws?token=...")` 零监听外连（构造器命名红线：`new`=真监听、`tunnel`=隧道），路由与挂载写法与本地完全一致；hub 端 `ctx.use_tunnel("/ws", |t| t.route(token, prefix))` 按 token 导出前缀，外部请求 `<hub><prefix>/<path>` 原样转发（前缀已声明 agent 离线 502、未声明不接管）；Responses 透传由既有 `use_reverse_proxy` 覆盖。帧协议：控制帧 Text JSON + 数据帧 Binary `[stream_id][flag]`（OPEN/DATA/END/CANCEL），一条 WS 复用任意条 h1 流，15s 心跳；单会话并发流上限 64 超限 503；与 `use_transfer_limit` 互斥（注册期 panic）；无限重连指数退避（token 错误不重试）。配套运行体独立为 localserve 项目（agent + hub 双 bin）。（用户要求 + AI 演绎）
- **MASQUE**（`masque` feature）：CONNECT-UDP（RFC 9298）三传输统一 ConnectUdpSession（h3=扩展 CONNECT+QUIC 数据报 / h1=GET+Upgrade 握手 / h2=扩展 CONNECT+DATAGRAM capsule）；CONNECT-IP（RFC 9486）capsule 承载 + ADDRESS_ASSIGN 等控制 capsule 分流（`use_connect_udp`/`use_connect_ip` 挂载，TUN 对接由 handler 承担）；`utils/capsule.rs` RFC 9297 capsule 帧编解码。h3 `:protocol` 受 h3 0.0.8 白名单限制（WS over h3、CONNECT-IP over h3 留库升级后接入）。客户端 `ConnectUdpClient`（h3 + `pump_to_udp` 一行接 UDP 代理）。（用户要求 + AI 演绎）
- **OAuth 2.0 / OIDC**（`oidc` feature）：自建 SSO 两端成对。发行侧 `OidcProvider::new(mount, issuer, SigningKey::generate_p256())` + `.client(id, redirect_uris, secret)` 注册客户端 + `ctx.use_oidc(path, Arc)` 挂载，authorize/token/jwks/userinfo/discovery 端点族：授权码 + PKCE S256、refresh 轮换（旧码即废）、redirect_uri 精确匹配（校验失败 400 不重定向，防开放重定向）、`CodeStorage` trait 照 TusStorage 形态（默认 `MemoryCodeStorage`，授权码 10 分钟/refresh 30 天）、`login` 回调挂登录页去向（未配置默认单用户 `Authenticated("user")` 自举闭环）、`profile` 回调扩 userinfo claims；id_token/access_token 复用自研 jwt（ES256/RS256 + kid，`add_signing_key` 多 key 并存支持轮换，JWKS 全发布、签发用 keys[0]），discovery 另挂根别名 `/.well-known/openid-configuration`（协议常量路径，多 provider 先注册先得）。接入侧 `OidcClient::new(issuer, client_id, secret)` + discover/authorize_url（返回 url/state/verifier 三元组，PKCE + state + nonce 自动生成）/exchange/refresh 四方法 + `TokenSet::id_token_claims()`（kid 选 JWKS key 验签 → iss（以 discovery 文档 issuer 为权威）/aud/exp/nonce 校验，at_hash 不校验），签名/验签全走自家 crypto 后端零新增依赖。（用户要求 API 形状 + AI 演绎行为契约）

## WebDAV 家族（`webdav`/`caldav`/`carddav` feature）

- 服务端：dav-server 承载，`ctx.use_webdav_localfs(mount, dir)` / `use_webdav_memfs(mount)` 挂载；REPORT/MKCALENDAR/MKADDRESSBOOK 方法全代解析，挂载前缀与 Destination 头同步剥除（COPY/MOVE 不因前缀失配 409）；`caldav`/`carddav` 开集合语义（`/calendars/`、`/addressbooks/` 下建集合、PUT 存 iCalendar/vCard、REPORT calendar-query 等过滤取回）；principal 自动发现需自定义 DavFileSystem 后端标注，内置后端未做。（用户要求 + AI 演绎）
- 客户端：`DavClient`——OPTIONS/MKCOL/COPY/MOVE/PROPFIND/PROPPATCH/LOCK/UNLOCK（caldav/carddav 追加 MKCALENDAR/MKADDRESSBOOK/REPORT），Multi-Status 207 零依赖 XML 扫描，calendar-data/address-data 即 iCalendar/vCard 原文。（AI 演绎）

## 流媒体（StreamHub：推流 / 拉流分发 / 点播）

- 定位与红线：推流、拉流分发、点播、鉴权多协议，全部挂非默认 feature（media 底座 + flv/hls/vod/rtmp/rtsp-pull/rtsp-server/moq，随 full 开启）；红线一透传不转码（协议转换只 demux/remux + 参数集透传，ffmpeg/gstreamer 等 C 绑定永不进依赖树）；红线二媒体端点路径在挂载接口处指定，不强制默认路径。（用户要求 + AI 演绎）
- 进程一总线：StreamHub 进程级 OnceLock 单例（`media/hub.rs::bus()`），MediaHub 不公开构造，门面自由函数 `push`/`media::subscribe`/`streams`/`kick_publisher`/`kick_viewers`/`path_exists`；path（`{app}/{stream}`）为键的流表，发布/观看与协议解耦，协议转换 = 解封装→MediaPacket→再封装；统一消息 `MediaPacket{track_id, timestamp_ms, keyframe, payload}`（视频 Annex B、AAC/Opus 裸帧，hub 内毫秒单时间戳）；GOP cache 保证新订阅者可解码起点（可按流关闭）；发布者断开保留缓冲窗口允许断连续推。（用户要求 + AI 演绎）
- 协议矩阵：推流 = RTMP（自研 sans-io 核 + Enhanced-RTMP FourCC）/ WHIP / RTSP ingest / RTSP 拉流代理；拉流 = HTTP-FLV / WS-FLV / HLS（fMP4 切片 + LL-HLS）/ WHEP / RTMP 播放 / RTSP playback；点播 = HTTP MP4 Range + DVR 录制回放 + HLS-VOD playlist；DASH 不做。（用户要求 + AI 演绎）
- 依赖拍板：mp4（alfg）/ m3u8-rs / rml_amf0 三组 + fMP4 mux、FLV mux/demux、TS mux（PAT/PMT/PES+ADTS）自研零新依赖；WebRTC 沿用 webrtc-rs；「AAC→Opus 不转码」WHEP 约束为产品口径（纯 AAC 音轨流 WHEP 返回不支持，提示改走 FLV/HLS）；MoQ 为实验 feature 不进生产路径，SRT 不排期。（用户要求）
- 统一直播挂载：`#[potato::http_live("/live", Ts, auth = token_check, fragment = .., ..)]` 一个标注挂载（编译期 inventory 自动装配，configure 零手挂），容器 ident `Fmp4`（默认）/`Ts`；`auth = <fn>` 挂载级钩子（`async fn(MediaRequest) -> Result<(), AuthReject>`）对该挂载三拉流形态统一生效且先于流存在性判定（未授权一律 403），过后照旧走 hub 流级钩子两层叠加；HLS 旋钮命名参数 `fragment/window/llhls/part_target/key_uri/playlist_type` 逐字对应 HlsConfig；函数体为每帧加工钩子（`&mut MediaPacket -> ()` 四签名形态，Err=报错中止推流），加工一次扇出、不逐观众重复算；Ts 容器只直通 H264/AAC（无 init 段，playlist 版本 3），`Ts`+`llhls` 组合编译期报错；播放器路由与流键剥挂载口径；挂载前缀为前缀匹配，嵌套子挂载被外层吞（并存用兄弟前缀）。（用户要求三轮拍板）
- 参数化推流（无全局设置）：`potato::push!(path, key = "value", ..)` 宏或程序化 `potato::push(&MediaRequest)` 双形态入总线（`MediaRequest::publish/play(path, protocol)` 构造；编程面 `Publisher::add_track/send/finish`、`Subscriber::recv/tracks/wait_tracks`）；五件套参数随调用 header 式标注——`gop_cache`/`continue_push_ms`（断连窗口毫秒）/`on_publish_webhook`/`publish_auth`/`play_auth`，全部缺省走内部默认；钩子与 webhook 随流存续（断连窗口内重推自动沿用）；同 path 已有活跃发布者 Err 403。（用户要求）
- 鉴权三件套：进程内钩子（publish_auth/play_auth 随推流/观看标注，拒绝即断开：RTMP 回错、WHIP/WHEP 403/410、HTTP-FLV/HLS 403）+ URL 签名（`sign_url`/`verify_url`，nginx secure_link 语义 HMAC-SHA256 base64url，无效 403 过期 410，支持绑客户端 IP）+ on_publish webhook（SRS 语义：POST JSON 2xx 且 code=0 放行，响应可带 kick_at 到期断流）；HLS 只做 playlist 级会话 + 短时效签名（segment 级独立鉴权不做，key_uri 挂钩位原样透出）；WHIP/WHEP 走流级钩子鉴权。（AI 演绎）
- 管理 API：`ctx.use_media_api(path)` 流列表（path/发布者/观看数/码率）与踢流（GET list / POST kick），数据取进程总线单例；控制 API 鉴权复用 use_preprocess。（AI 演绎）
- RTMP 三件套（规则二）：`potato::RtmpServer::new(addr)` + `configure`（RtmpConfig：read_timeout_secs/max_connections/max_chunk_size/max_message_size + `require_publish_auth`/`auth_secret` 便捷开关——URL 签名先行、hub 钩子后裁决，开关开而 secret 缺失启动报错）+ `shutdown_signal`/`set_shutdown_grace`/`serve()`（无参取进程总线）；旧自由函数 serve 为 deprecated 薄别名。（用户要求 + AI 演绎）
- RTSP 三件套（规则二）：`potato::RtspServer::new(addr)` 同款五件套（RtspConfig 同款鉴权开关）。RTSP 1.0 双端点：ingest = ANNOUNCE（SDP→avcC）+ SETUP（TCP interleaved）+ RECORD；playback = DESCRIBE+SETUP+PLAY（RFC 6184 单 NAL/FU-A + keyframe 前注入 SPS/PPS、RFC 3640 AAC-hbr，毫秒×90 换 RTP）；UDP 协商不做（461）、RTSP 2.0 不做；不存在流 DESCRIBE 404。（用户要求 + AI 演绎）
- 拉流代理：`RtspPuller::start(url, path, auth_params)` rtsp:// 相机外源拉进进程总线（H264→Annex B，同总线观看者零接线共享）；`RtmpPuller::start` 同构桥接 rtmp:// 外源。（AI 演绎）
- DVR 与点播：Recorder 双计划型（Session 断流收尾单文件 / Segment 按时长+关键帧切），RecordJob `on_record` 钩子、`finish()`→RecordingMeta（`hls_playlist()` 生成 HLS-VOD）；`VodSource::local_fs(dir)` 录像目录源；`ctx.use_vod(path, source)`（list/get/hls 路由）/`use_vod_with_auth`（403/410）。（AI 演绎）
- 媒体客户端：`RtmpPushClient`（connect→publish→send_media FLV 转推 / send_mp4·send_mp4_realtime MP4 文件转推全速/实时节流，H264+AAC 直通、双轨按毫秒合流）→finish；`RtmpPullClient`（connect→play→recv MediaPacket，序列头注册轨）；`HlsClient`（master/media playlist、VOD 顺序 + LIVE 滚动跟随、BYTERANGE）；通用拉流 `potato::client::pull(url)` 按 scheme 分流四承载（rtmp:// / rtsp:// 桥进总线共享 / *.flv / ws(s)://）统一 `PullStream`（recv None=结束、tracks 随序列头增长；.m3u8 提示走 HlsClient）。（用户要求 + AI 演绎）
- MP4 解封装（media/mp4_demux，feature hls/vod 任一）：avcC/ASC 参数集重建、长度前缀→Annex B、composition time 不拆分（B 帧按 DTS 间隔）。（AI 演绎）

## 实时通信（WebRTC / WebTransport / MoQ）

- WebRTC SFU（`webrtc` feature）：进程级 SFU（create_room/handle_offer/subscribe/forward_track）+ WS 信令 `ctx.use_webrtc()` builder（JSON-RPC 2.0 信令 join_room/publish/subscribe 等，默认 `/ws` 可覆盖，max_peers/ice_servers 可配）；RtpInbound/RtpOutbound 桥接媒体总线（RTP↔MediaPacket）。客户端 `WebRTCClient`（enter_room/publish/subscribe→订阅流/DataChannel chat）。（AI 演绎）
- WHIP/WHEP（`webrtc` feature）：`ctx.use_whip(path)`/`use_whep(path)` 总线形态推/拉端点（POST SDP→201 answer、DELETE 撤会话）；`use_whip_room`/`use_whep_room` 房间 legacy 形态（与 hub 形态互斥）；ICE 仅 host 候选无外部依赖。客户端 `WhipClient.publish`/`WhepClient.subscribe`（answer_sdp/resource_url/ice_servers/terminate）。（用户要求 + AI 演绎）
- WebTransport（`webtransport` feature）：`ctx.use_webtransport(path, handler)` 会话挂载——运行时仅 h3 承载，非 h3 入口启动即 eprintln 告警；裸 quinn 实验入口 `potato::WebTransport` 已 `#[deprecated]` 引导迁移客户端形态。客户端 `WebTransportClient`（扩展 CONNECT + 会话生命周期 + 双向/单向流/数据报；h3 0.0.8 无公开 WT 会话 API，规范服务端发起的流不可收，模块文档标注互通限制）。（用户要求 + AI 演绎）
- MoQ（`moq` feature，实验）：`ctx.use_moq(path)` 会话端点（SETUP/ANNOUNCE=总线 push / SUBSCRIBE=subscribe）；协议未定稿不进生产路径。（用户要求）

## HTTP 客户端

- 便捷入口：无会话自由函数族 `get/post/post_json/put_json/delete/head/options/connect/patch/trace`（每次一次性 Session）；bang 宏 `get!(url, Header = value, ..)` 等 9 个，url 经 `http11(url)/http2(url)/http3(url)` 包装选协议（裸 url 默认 h1.1）。（AI 演绎）
- `Session`：`new_request`+`do_request`（请求级超时 + 重定向循环 + 连接复用）、`do_request_isolated` 一概不复用；便捷方法族与 `*_isolated` 全套；h2/h3 各有 `H2Session`/`H3Session`（同款配置面）。（AI 演绎）
- TLS 与代理：`ClientTlsConfig`（追加自签根证书/客户端证书双向认证/跳过校验/ALPN 覆盖）全入口（h1/h2/h3/WS）共用；`ProxyConfig`（URL/环境变量解析，Basic 认证）——https 目标 CONNECT 隧道叠加 TLS、http 目标绝对 URL；仅 h1/h2 支持代理（QUIC 无法经 HTTP 代理）。（AI 演绎）
- 生命周期：连接超时/请求超时全覆盖；重定向跟随（301/302/303 转 GET 清体、307/308 保方法保体、循环检测返回末响应、跨 host 剥凭据、相对 Location 按 RFC 3986 重建）；h1 连接池（Connection:close/异常自动重拨）；`SharedH2Client`/`SharedH3Client` 单连接多请求并发句柄（探活失败自动重建）。（AI 演绎）
- 响应消费：gzip 自动解压默认开（总量上限防压缩炸弹，`without_auto_decompress` 关）；`get_streaming` 任意 chunked 接管为 Stream；trailers 三协议齐收；103 Early Hints 收入 `early_hints`；SSE Content-Type 自动转流；Range 消费侧 `parse_content_range`/`parse_multipart_byteranges`（HLS/S3 类客户端地基）。（AI 演绎）
- SSE：`SseStream`（W3C 全规则解析）+ `SseSubscriber`（断线重连带 Last-Event-ID；传输层失败重试，HTTP 层拒绝立即报错不重试）。（AI 演绎）
- 上传与 Cookie：`post_stream`/`send_request_streaming`（AsyncRead chunked 逐块直写）；`MultipartForm`/`post_multipart`（RFC 7578，text/file/part 三形态）；`CookieJar`（域/路径/secure/过期语义，会话自动注入与捕获，`with_cookie_jar` 挂载）。（AI 演绎）
- 代理转发会话 `TransferSession`：`from_forward_proxy`/`from_reverse_proxy(req_path_prefix, dest_url)`（连接复用转发、WS 升级、hop-by-hop 剥离）+ `with_ssh_jumpbox`（`ssh` feature：反向代理改经 SSH 跳板机建连转发）。（AI 演绎）
- 未做：RFC 8441 WebSocket-over-h2 客户端侧（h2 crate 客户端无扩展能力，上游阻塞；服务端侧已支持）。（AI 演绎）

## 加密后端（aws-lc 默认 / ring 可选，互斥 feature）

- 互斥双后端 `aws-lc`（默认）与 `ring`：同开编译期拒绝；下游选 ring 或双后端均不启用需 `default-features = false`；九个三方加密依赖基础声明不带后端 feature，由二 feature 分别 forwarding；ML 后量子 ring 模式经纯 Rust ml-kem/ml-dsa 引入（ML 不裁剪）。（用户要求 + AI 演绎）
- 无后端 std-only 可编译：TLS 能力整体缺席（`use_ssl` 请求运行时报未启用，tls 关闭时公共 TLS API 随 cfg 剔除）；sha1/sha256/hmac_sha256 回落 RustCrypto 纯 Rust（websocket 握手/jwt/media 鉴权可用）；依赖 SSL 的 feature（tls/http2/grpc/http3/webtransport/masque/dns/doq/acme/webrtc）无后端时 compile_error 引导。（用户要求 + AI 演绎）
- `potato::crypto`：摘要/MAC（sha1/sha1_parts/sha256/hmac_sha256）双后端直通、无后端走 RustCrypto 兜底；Ed25519/P-256 验证原语；ML-KEM（FIPS 203，512/768/1024 封装）与 ML-DSA（FIPS 204，44/65/87 签名、seed/PKCS#8）双实现同签名 API（字节形态 FIPS 标准天然一致）；TLS provider `crypto_provider()`——aws-lc 版默认 ML-KEM 混合 kx 组 + ML-DSA 验签表，ring 版经典组（需要 TLS PQC 必须用 aws-lc）；`install_default_crypto_provider()` 幂等安装。（AI 演绎）
- JWT：`jsonwebtoken` 依赖移除，HS256 自研 `potato::jwt`（`encode_hs256`/`decode_hs256`/`JwtValidation`：exp + leeway 60、常数时间签名比对），经 `crypto::hmac_sha256` 双后端通用。（用户要求 + AI 演绎）
- no_std lite 无加密后端（两后端均不支持 no_std）：lite 的 WS 握手摘要 std 下走 crypto、no_std 下退化内联 SHA-1（仅 RFC 6455 魔数场景）。（AI 演绎）

## 性能

- 目标与授权：追平 actix/ntex（depth=1 无流水线热路径），授权必要的 API break。（用户要求）
- 热路径机制（全部零语义变更）：头表平铺插入序向量 + 10 标准头位掩码槽位；头值 Arc 后端化（HttpRequest 自动 Send+Sync）；特判头（CL/TE/Host/Expect/Accept-Encoding/Connection）解析期判别值分派+缓存；读路径零拷贝直读连接缓冲（空缓冲跳过解析）；响应序列化常量直写（as_bytes_into）+ 单连续批缓冲每批一次 write_all；Date 秒戳全局缓存（250ms 刷新）；httparse 头数组连接级复用；游标化消费缓冲（残留 memmove 消失）；先解析后 flush（冲刷点内嵌读阶段）；模板 pieces 无锁快照直查；响应 get_header 零分配；keep-alive 读超时懒重臂（SLACK 窗口）。（AI 演绎）
- 请求头 memo 复用（按请求字节快照重放静态响应旁路解析/分发全链）方案 2026-12-22 已实现并实测 +20~26% 后被主人否决，严格禁止此类旁路 handler 的语义捷径；优化一律走压缩全链本身每请求 CPU 的正道；唯一例外见下条常函数路由。（用户要求）
- `const fn` 路由快扫：handler 以语言级 `const fn` 标识担保输出恒定，宏自动登记进静态模板表并开放请求行快扫：请求头完整可见且请求行精确命中登记表、头安全巡视通过（Expect/Transfer-Encoding/CL>0/Connection≠keep-alive/AE≠identity/Host 缺失重复非法一律失配回落）时直出预构建字节，旁路解析/头表/分发/构造全链；miss 一律回落全量链（响应字节与全链逐字节一致）。带参/带 receiver/带 domain/泛型/返回类型非 `HttpResponse`（须 const 构造器族构造）展开期定向报错；非 const handler 照常走全链。输出恒定担保双保险：宏展开期生成 const item 强制编译期求值 handler（`mem::forget` 消费回避含 Drop 字段的 E0493；运行期可变 static 内容读取等恒定性破坏形态直接编译报错，`&'static` 引用穿透无害放行），serve 前 prepare 再对每条目双调自检（状态码/头数/体字节比对，不恒定条目剔除快扫保守回落全量链，零 panic）——unsafe 改写 `&'static` 体内容是唯一残余缝隙。const 构造器族与普通构造器逐一对应（`const_html`/`const_css`/`const_csv`/`const_js`/`const_text`/`const_json`/`const_xml`/`const_png` + `const_empty`/`const_static`/`const_with_status`，Content-Type 取值同款；普通构造器带 Date 缓存/池化/ultraspeed 分支不可 const 求值，const 形态统一为裸头表 + Static 体零堆分配——堆分配构造器在 const fn 体内不可调用，E0015 语言级限制；故 const 构造响应无 Date/Server/Connection/Pragma/Cache-Control 默认头家族，亦无法 add_header，跨形态迁移时响应头集会变化）；静态体经 `HttpResponseBody::Static` 变体零拷贝直写。模板 pieces 的 Date 劈分只在头区按行首锚定搜 `Date: `（body 含字样不误劈、`X-Date:` 尾部不误命中），值非 29 字节 RFC1123+`\r\n` 标准形态一律整段冻结。守卫同模板：默认管线形态 + 无 Early Hints；`POTATO_CONST_SCAN=0` 显式关闭。（用户要求 + AI 演绎）
- 空闲 keep-alive 断连静默化：请求首字节前 EOF 不记日志不回 400（The Benchmarker 规范要求测量期禁日志），半截请求仍按错误处理。（用户要求 + AI 演绎）
- `ultraspeed(bool)`/全局 `set_ultraspeed(bool)`：响应默认头一律不发（Date/Server/Connection/Content-Type/Pragma/Cache-Control 全不发；Connection: close 由连接循环在非持久连接补写），线上形态收敛为「状态行 + Content-Length + body」；handler 显式 add/append_header 不受影响；须在 serve 前设置（响应与静态模板按首次构建时刻固化字节形态）。（用户要求 + AI 演绎）
- PGO 构建实测 hello 型负载无实信号（分支全可预测），不采纳为默认，保留为官方榜单构建选项。（AI 演绎）
- 量测纪律：绝对 QPS 跨会话漂移大（桌面噪声分钟级断崖），新旧对比必须同会话双二进制 ABBA、跨环境只有同窗配对比率可信（榜单机器 RTT 抬升 + 核形态单项可致同对二进制摆动 18pp）；release 构建用 plain profile（LTO=fat 属系统性负优化，已弃用）；跑分前清场（孤儿进程/load/编译风暴检查）。（AI 演绎实测）

## 基准与压测

- `benchmark/qps_test/` 实验台（独立 workspace，`cargo build --release` plain profile）：`serve2 <potato|raw> <端口>` 双变体（raw 为零解析零分配参考锚；potato 变体跑分口径固定 ultraspeed），`serve_{ntex,hyper,axum,actix,may}` 五对手方 + apex（C 外部进程 roster）+ base 快照（新旧二进制同窗裁决专用）；`bench2 [端口] [连接数] [秒数] [depth] [路径]`（Content-Length 精确分帧校验，`BENCH_BIND_IP` 指定目标，/pipe = 普通管线通道）；`run_bench2.sh` 微 ABBA 配对、`run_ab2.sh`/`run_ab_bin.sh` 新旧二进制对比、`run_roster.sh`/`run_tls_roster.sh` 横向采集（TLS 支路 serve2 potato-tls + 各对手方 tls 入口）；`POTATO_ALLOC_LOG=1/2/3` 分配计数/尺寸直方图/采样回溯；服务端 taskset 0-11、客户端 12-19；正本采集环境为原生 Linux 127/8 环回（WSL2 mirrored 劫持环回不可比，走 docker0）。（AI 演绎）
- TechEmpower（`benchmark/techempower/`）：TFB 标准规格 /json + /plaintext 两测试（响应体精确匹配、keep-alive/流水线/高并发），本地 `cargo run --release` + curl 验证；TFB 官方已于 2026-03 停运归档（Round 23 为最后一轮），自托管工具链仍可自测。（用户要求 + AI 演绎）
- The Benchmarker（`benchmark/web-frameworks/`）：上游榜单仓库克隆 + 新增 `rust/potato/` 参赛目录（config.yaml/Cargo.toml/src，监听 3000，二进制必须命名 `server`）；v2 契约六路由（静态/动态/方法分发/JSON 序列化/multipart 上传，seed/ID 按原始查询串校验、媒体类型白名单外 415）；恒定输出路由（GET /、POST /user）以 `const fn` + `const_empty` 构造走快扫；官方 cucumber 套件验收（386 场景全过；autocrlf 会破坏 deserialization.json 定长断言需恢复 LF）；参赛依赖 `raw_query()`/multipart 元数据/`set_disable_compress`，依赖声明 `version = "0.5.8"`（crates.io 最新稳定）；修复 boundary 校验后验证期以 `[patch.crates-io]` 指向本地工作区，发新版后移除 patch；上游改动不提交，待主人确认后 commit/push 至 fawdlstty/web-frameworks 并向 develop 分支发 PR。（用户要求 + AI 演绎）

## 工程约定（已知事实）

- CI 端口段：ubuntu-latest 临时端口 32768-60999 与集成测试固定端口撞车时 bind 报 Address already in use（Windows 本地测不出）——固定端口一律选 1024-32767 空隙段，`test_port_range_guard.rs` 扫描强制；server 启动探测须 fail-fast 不静默吞 bind 失败。（AI 演绎）
- WSL2 mirrored 对未绑定端口 SYN 静默丢弃（~130s 才报错）：就绪探测每抡 connect 须套 ~200ms 短超时重试；断言「连接报错」的用例以 `timeout(5s)` 包裹视为通过。（AI 演绎）
- 验收口径：改动代码后 `cargo test --features full` 与 `cargo +nightly clippy --features full --all-targets -- -D warnings` 必须全过；涉及 server/测试/features 时另跑 CI 等价命令（`cargo test` 默认 features + `cargo check -p potato --lib --no-default-features`）。（用户要求，见 AGENTS.md）
