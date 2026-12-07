# potato 协议扩充调研（protocol.md）

调研日期：2026-12-02；最近核对 2026-12-07（已实现条目随落实移除，正本口径见 design.md 对应节——已移除：JSON-RPC/WebFinger/HLS 及 0.5.2 的 GraphQL、`ai` feature 的 OpenAI 兼容协议层）。（AI 演绎，待主人检查）

每条字段：**是什么** → **实现方式**（依赖库 / 手写要点，含服务端/客户端侧向）→ **依托设施**（potato 现有哪块能力）→ **规模与建议**（小/中/大 = 工程量；高/中/低 = 优先级建议）。crate 名称/版本/活跃度均经 crates.io 实地核实（2026-12-02 / 新增条目 2026-12-07）。

## 一、地基类（HTTP 核心能力补全，多项协议的前置条件）

### 2. WebSocket over HTTP/3（RFC 9220）
- 是什么：h3 扩展 CONNECT 承载 WebSocket，补齐 h1/h2/h3 三代传输的最后一块。
- 实现：手写。design.md 已记录：受 h3 crate 0.0.8 库层 `:protocol` 白名单限制暂不可达（CONNECT-IP over h3 同受此限，分发臂已就位待上游），库升级后接入既有 WS 会话循环。
- 规模：小（库解锁后）。建议：中——被动等待上游。

## 二、RPC / 数据交换类

### 6. XML-RPC
- 是什么：XML 信封的 RPC 前辈（WordPress pingback、部分遗留系统仍在用）。
- 实现：手写（XML 序列化用 quick-xml 轻依赖或手写转义）。
- 规模：小-中。建议：低（遗留场景）。

### 7. SOAP 1.1/1.2 over HTTP
- 是什么：企业遗留 Web 服务信封 + WSDL 契约。
- 实现：手写最小信封可行；完整 WSDL 生成/解析工程量大。无成熟可嵌入 crate。
- 规模：大。建议：低（除非主人有企业对接需求）。

### 8. gRPC-JSON Transcoding（google.api.http）
- 是什么：proto 加注解后同一 gRPC 服务自动暴露 REST+JSON 接口（Cloud API 生态惯例）。
- 实现：potato-build 已有自研 proto 解析器，补 `google.api.http` 注解读取 + JSON 映射即可。
- 依托：potato-build、grpc feature。
- 规模：中。建议：中。

### 9. OData v4
- 是什么：企业数据查询约定（$filter/$expand 体系）。
- 实现：手写量大，无合适 crate。
- 规模：大。建议：低。

### 10. xDS（Envoy 发现 API）
- 是什么：istio/envoy 控制面的 gRPC 发现 API 族（ADS/CDS/EDS/LDS/RDS）。
- 实现：依赖 prost（xDS proto 巨大），potato gRPC 承载。做控制面受众极窄。
- 规模：大。建议：低。

## 三、RFC 标准类

### 11. DoH（DNS over HTTPS，RFC 8484 + JSON API）——wire/DoH/标准 DNS 已落实（2026-12-07，见 design.md「DNS 查询统一」节），余项：Google/Cloudflare 风格 JSON 端点
- 是什么：DNS 查询走 HTTPS（`application/dns-message` wire 格式 POST/GET + Google/Cloudflare 风格 JSON 端点）。
- 已落实：`dns` feature 自研 wire 编解码（未引 hickory-proto，覆盖 A/AAAA/CNAME/NS/PTR/TXT/MX/SRV/Raw）；`#[potato::dns_query]` 宏标注端点 + `potato::dns_query`/`dns_query_records` 客户端（dns:// 与 http(s):// 同入口）+ `DnsServer` 三件套（UDP+TCP 标准监听），三形态共用同一 handler。
- 余项：DoH JSON API（`application/dns-json`，无现成嵌入库，手写极简）。
- 依托：普通路由、TLS。
- 规模：小-中。建议：高——隐私 DNS 需求大，实现面窄。

### 13. WebPush（RFC 8030 + RFC 8291 加密 + RFC 8292 VAPID）
- 是什么：浏览器推送三角色中的应用服务器→推送服务发送端（也有推送服务端点实现面）。
- 实现：依赖 `web-push-native`（0.5.0，2026-07 更新，纯 Rust http-ece/VAPID，传输层可替换，适合嵌入）——老牌 `web-push`（0.11.0）内置 reqwest 偏封闭且有 CVE-2025-53604 历史（>=0.10.3 已修）；server 侧=实现推送服务本身受众小。
- 依托：HTTP signatures 经验（签名体系同源）。
- 规模：中。建议：中——以 client 侧发送端为主。

### 14. WebSub（W3C Recommendation）
- 是什么：订阅源更新通知 hub（原 PubSubHubbub）：subscriber 订阅验证 + hub 回调推送。
- 实现：手写（订阅验证 + 内容分发回调），与 Mercure 呼应（Mercure 是其现代化替代，已有）。
- 规模：小。建议：中。

### 15. OHTTP（Oblivious HTTP，RFC 9458）
- 是什么：三边隐私转发协议（client→relay→gateway），HPKE 加密包裹，Firefox DoH relay/Apple 私有转发在用。
- 实现：依赖 `ohttp`（0.8.0，维护者即 RFC 9458 编辑，权威）；API 纯字节级（RFC 9292 二进制 HTTP 封装拆装），零内置传输，是最适合嵌入的形态；relay/gateway 两侧路由手写。相关：ODoH（RFC 9230）有同风格传输无关的 `odoh-rs` 可一并顺带。
- 依托：普通路由；h3 支持（RFC 9458 亦定义 h3 形态）。
- 规模：中。建议：低-中（小众但源头权威，可捎带 ODoH）。

### 16. OCSP Responder（RFC 6960 over HTTP）
- 是什么：证书状态查询端点（POST/GET + ASN.1DER），potato 有 ACME 的 PKI 亲和。
- 实现：依赖 ASN.1 层（x509-parser 已在 acme feature / 或 rasn）；响应签发需 CA 私钥场景明确。
- 规模：中。建议：低-中。

### 17. EST（Enrollment over Secure Transport，RFC 7030）
- 是什么：企业 PKI 证书注册协议（HTTPS + CMS 信封），IoT/工业设备入网常用。
- 实现：CMS/PKCS#7 编解码依赖重，无理想 crate。
- 规模：大。建议：低。

## 四、WebDAV 家族扩展

### 18. CalDAV（RFC 4791）
- 是什么：日历同步（DAV 之上的 calendar-collection + REPORT 查询 + iCalendar 载荷），Radicale/Baïkal 所代表的自托管日历。
- 实现：**好消息——dav-server 0.12.0（potato webdav feature 现用依赖，2026-11 活跃）自 v0.9.0 起已内置 CalDAV（REPORT/calendar-query/calendar-collection）、v0.10.0 加 CardDAV、v0.12.0 补 principal（RFC 5397/3744），经 `caldav`/`carddav`/`calcard` feature 开关启用**。potato 只需为 webdav feature 加开对应 feature + 实现 `DavFileSystem` 后端的日历语义 + `icalendar`（0.17.17，成熟）解析。
- 依托：webdav feature（dav-server 同源升级）。
- 规模：中（比预想小得多）。建议：中-高。

### 19. CardDAV（RFC 6352）
- 是什么：通讯录同步（vCard 载荷），与 CalDAV 同构。
- 实现：同第 18 项（dav-server 已内置支持），解析配 `vcard`（0.6.0，RFC 6350/9554）或 `calcard`/`calcard-next`（iCal+vCard 合一族）。
- 规模：中。建议：中-高（与 CalDAV 一并做）。

### 20. JMAP（RFC 8620 + RFC 8621 Mail）
- 是什么：JSON 化的邮件/日历/通讯录同步协议（IMAP 现代替代），全量类型系统+推送（EventSource）。
- 实现：新秀 `jmap-server` 家族（0.6.2，MarkAtwood crate-jmap，后端无关框架层含解析/Dispatcher trait）方向正确但 2026-05 才建、下载量极小无生产验证；参考实现 Stalwart 是完整产品非库。基本等于手写，工程量巨大。
- 规模：大。建议：低（除非定位自托管邮件套件）。

## 五、实时 / 推送 / 社交类

### 21. Socket.IO
- 是什么：JS 生态事实标准（带房间/确认/降级轮询的自有帧协议，over WS 或 long-polling）。
- 实现：服务端有成熟库 `socketioxide`（0.18.9，2026-11 非常活跃）——Tower Service 形态，只要框架提供 WS/SSE upgrade 即可接入，potato 补一层升级胶水即可（rust_socketio 仅 client 且趋停滞，不相关）。
- 依托：WebSocket、SSE。
- 规模：中。建议：中——打通最大 JS 客户端生态。

### 22. STOMP over WebSocket
- 是什么：帧文本协议（SEND/SUBSCRIBE/ACK），Spring 生态与 RabbitMQ WS 接入常用。
- 实现：手写，简单。
- 依托：WebSocket。
- 规模：小-中。建议：中。

### 23. MQTT over WebSocket
- 是什么：MQTT 3.1.1/5 借 WS 穿越浏览器/防火墙。
- 实现：`rumqttd`（0.20.0，可嵌入 broker 库）默认带 websocket feature，但 broker 自持监听。两路——a) 内嵌 rumqttd 独占一个 WS 端口（与 HTTP 路由分开）；b) 半嵌入：potato WS upgrade 内用其 `protocol::v4/v5` 包编解码 + `local::LinkBuilder` 直连 router，胶水自写。非"必须整 broker 引入"，但要写胶水。
- 依托：WebSocket。
- 规模：中-大（半嵌入路径）。建议：低。

### 24. SignalR（Microsoft）
- 是什么：ASP.NET 实时框架协议（negotiate 端点 + WS/SSE/长轮询三传输 + JSON/MessagePack hub 帧）。
- 实现：手写（协议文档公开；Rust 侧只有不成熟 client crate）。
- 依托：WebSocket、SSE、长轮询（potato 全有）。
- 规模：中-大。建议：低（.NET 世界受众，Rust 服务端场景少）。

### 25. Nostr（NIP-01 relay / NIP-96 HTTP 文件存储 / NIP-05 身份）
- 是什么：去中心化社交协议——WS relay（JSON 事件流）、HTTP 文件上传、WebFinger 式身份发现。
- 实现：事件编解码/Schnorr 签名依赖 `nostr`/`nostr-sdk`（0.45.7，2026-11 活跃）；relay server 构建库已并入 nostr-sdk（独立 nostr-relay-builder 已 RUSTSEC-2026-0237 停维），WS relay 端点挂 potato 自己写；**NIP-96（HTTP 文件存储）在 nostr crate 的 NIP 模块中不存在，服务端需完全手写**（nip94 仅有元数据形态）。
- 依托：WebSocket（relay）、tus/Range（NIP-96 上传可借用）、WebFinger（NIP-05，已落实，potato `webfinger` feature）。
- 规模：中。建议：中。

### 26. AT Protocol（Bluesky）
- 是什么：联邦式社交协议（XRPC over HTTP + WebSocket firehose 订阅 + CAR 数据同步）。
- 实现：`atproto` crate 是 2023 年 stub 不可用；主力为 `atrium-api`（0.26.0，2026-10 更新，Lexicon 类型 + XRPC client，client 侧一般成熟）；server 侧（PDS/relay）无成熟库，类型层可用、服务端手写。核心 XRPC 是薄 REST 约定，firehose 走 WS。
- 依托：WebSocket、JSON-RPC 经验。
- 规模：中。建议：中-低（生态快速变化，投入需谨慎）。

### 27. ActivityPub（W3C）
- 是什么：联邦宇宙（Mastodon/PeerTube 等）核心协议——C2S 与 S2S 双 API，inbox/outbox 收发件箱模型。
- 实现：依赖 `activitypub-federation`（0.6.6 stable，LemmyNet 维护，核心框架无关——对象解析/HTTP 签名/收发队列，官方 axum/actix 集成是薄适配可参考）+ WebFinger（已落实，potato `webfinger` feature）。**许可证警示：AGPL-3.0，对 MIT 的 potato 有传染性，只能以可选 feature 分离或征得主人许可后再引入**。另注意：联邦宇宙现行的是 Cavage 草案版 HTTP Signatures，与 potato 已有的 RFC 9421 不同源，需补旧草案签名（手写不难）。老 `activitypub` crate 2020 年已死勿用。
- 规模：中-大。建议：中（联邦宇宙活跃，但许可证问题需主人先定夺）。

### 28. Matrix AppService（桥接器）
- 是什么：Matrix 桥接 bot/bridge 的 HTTP API 契约（房间事件推送 + 事务去重），接入 Matrix 生态的低成本入口；完整 homeserver（synapse 级）不在范围。
- 实现：官方 `matrix-sdk-appservice` 仅为 2022 年 0.0.1 占位殭尸，第三方实现已死；现实路径是 `ruma`（0.18.0，2026-11 活跃，纯协议类型库，含 server/appservice API 类型）+ 手写 HTTP 端点。matrix-sdk（0.20.0，Element 官方）是 client 侧成熟库可作参考。
- 规模：中。建议：中-低。

### 29. Micropub（W3C）
- 是什么：IndieWeb 博客发文协议（form/JSON POST 到端点 + MF2 JSON 载荷）。
- 实现：手写，极简。
- 规模：小。建议：低。

### 43. Webmention（W3C）
- 是什么：IndieWeb 互聊协议（A 页面提及 B → POST 通知 B 端点，B 异步校验 source 页面确有链接后处理），与 Micropub/WebSub 同族。
- 实现：手写，极薄（接收端点 POST source/target + 源页面抓取校验 + 处理队列；发送端 = 通知对方 endpoint 发现）。
- 依托：普通路由、客户端抓取（页面校验用）。
- 规模：小。建议：低-中。

### 30. CloudEvents（CNCF）HTTP Binding
- 是什么：事件信封标准（binary/content-mode 两种 HTTP 绑定），跨系统事件互操作。
- 实现：`cloudevents-sdk`（0.9.0，官方 SDK，发版慢但可用）核心含 Event 类型 + HTTP Protocol Binding + JSON 格式，框架集成全走 feature 与框架解耦良好，自定义框架直接用核心 HTTP binding 手动桥接；或纯手写（一组约定头 + JSON 载荷）。
- 规模：小。建议：中。

## 六、运维 / 基础设施类

### 32. OTLP over HTTP（OpenTelemetry）
- 是什么：观测三大件（trace/metric/log）的 OTel 标准导出协议（HTTP/protobuf 或 HTTP/JSON）。
- 实现：依赖 `opentelemetry-proto`（0.33.1，官方 SDK 一部分，2026-10 活跃，近 90 天下载 7300 万级）——prost 生成类型 + serde JSON 支持，`ExportTraceServiceRequest` 等类型直接解码，类型层零耦合；接收端点（server 侧 collector 形态）或导出端（client 侧）手写。
- 依托：metrics feature（可互通）。
- 规模：中。建议：高——观测体系补全。

### 33. Prometheus Remote Write/Read
- 是什么：Prometheus 时序拉远存储的推送协议（protobuf + snappy POST）。
- 实现：**无现成编解码 crate**（生态全是 client：prometheus-reqwest-remote-write/promwrite 等）——用 prost 对 prometheus 官方 `prompb/remote.proto` 自行 codegen + `snap` raw block 格式压缩（注意不是 framed 格式），RW 1.0 编解码简单可控。
- 依托：metrics feature。
- 规模：中。建议：中-高。

### 34. OCI Distribution Spec（自建容器镜像仓库）
- 是什么：docker/k8s 拉取镜像的 registry HTTP API v2（manifest/blob/分块上传），docker/k3s/kind 可直连。
- 实现：类型层用 `oci-spec`（0.10.0，youki-dev 维护，活跃，含 image/runtime/distribution 三模块，成熟）；server 侧路由/registry 实现库不存在，端点按 spec 手写，blob 存储参照已落地的 tus `TusStorage` trait 形态。
- 依托：tus 的存储抽象经验、Range（blob 分块）、ETag。
- 规模：中-大。建议：中-高——自托管基础设施刚需。

### 35. S3 兼容 API
- 是什么：AWS S3 REST API（SigV4 验签 + 对象/桶操作 + 分块上传），rclone/minio/boto/所有云工具的通用方言。
- 实现：关键发现——`s3s`（0.17.0，2026-09 活跃，近 90 天下载 110 万级）是 hyper service 形态的 S3 兼容 server 框架（操作路由 + smithy 生成类型 + `s3s-sigv4`/`s3s-sigv2` 验签 + `s3s-fs` 参考实现），嵌入只需适配层；`aws-sigv4`（1.6.6，可独立于全 SDK）仅有签名 API 无服务端验签，只适合做备选。前置全部满足：Range/ETag/multipart/tus 断点续传已入基线，media 的 URL 签名（HMAC secure_link 语义）可作 SigV4 验签参照。
- 依托：Range（地基）、ETag、multipart、signatures 经验。
- 规模：中-大（有 s3s 兜底）。建议：高（价值最大）——主人定优先级。

### 36. IPP（Internet Printing Protocol，RFC 8011）
- 是什么：打印任务/队列管理协议（HTTP POST + MIME/ATTR 编码），CUPS 原生支持。
- 实现：`ipp`（8.0.0，2026-10 活跃，单人维护）client 侧成熟且协议编解码/属性模型完整（RFC 8010/8011），类型层可直接复用于自建 server；路由/打印队列语义手写。
- 规模：中。建议：低-中（打印场景）。

### 37. SCIM 2.0（RFC 7644）
- 是什么：跨域身份开通 REST 标准（Okto/Okta/AzureAD 自动同步用户组）。
- 实现：类型层用 `scim_proto`（1.12.2，Kanidm 维护，2026-11 活跃）；REST 端点 + 过滤器表达式子集手写。
- 依托：serde_json、路由。
- 规模：中。建议：中。

### 38. OIDC Provider 端点族（OAuth 2.0 / OpenID Connect 发行侧）
- 是什么：自建 SSO 的发行端点（authorize/token/jwks/userinfo/revoke/introspection/discovery）。
- 实现：**server 侧生态基本空白**（核实：`oauth2` 5.0.0/`openidconnect` 4.1.0 均只有 client；`oxide-auth` 0.6.1 是半停滞的 OAuth2 server 框架且无 OIDC）——手写发行端点，JWT 已在（自研 `potato::jwt`，见 design.md 加密后端节）、JWKS 即 JSON；PKCE/client 凭据流简单，完整规范面较大。
- 依托：JWT、signatures、ACME 的密钥管理经验。
- 规模：中。建议：高——potato 做应用框架的自然延伸。

### 39. WebAuthn 依赖方（FIDO2 server）
- 是什么：无密码登录的服务端验证（attestation/assertion 校验）。
- 实现：依赖 `webauthn-rs`（0.6.2，Kanidm 维护，2026-10 活跃，事实标准）——纯 server 侧 RP 验证框架，含注册/认证流程与凭证生命周期，框架无关嵌入无障碍；端点手写。
- 依托：OIDC Provider（第 38 项）成对出现。
- 规模：中。建议：中。

### 40. WOPI（Web Application Open Platform Interface）
- 是什么：Office 文档在线编辑集成协议（Collabora/OnlyOffice/微软后端对接约定：CheckFileInfo/文件内容/锁）。
- 实现：手写（REST 约定 + 锁语义）。
- 规模：小-中。建议：中-低（自托管办公套件场景实用）。

### 44. SAML 2.0 Web Browser SSO（IdP/SP 两侧 binding）
- 是什么：企业 SSO 另一支柱（与第 38 项 OIDC 同场景成对，Okta/Auth0/AzureAD 均双支持）——HTTP-Redirect binding（deflate+base64 URL 参数）与 HTTP-POST binding（XML 信封 + XMLSig 签名）+ metadata 交换；教育机构老牌 CAS（ticket 校验，纯 HTTP 极薄）属同场景轻量替代。
- 实现：手写为主。Rust 生态 `samael`（0.0.22，2026-07 更新，下载百万级）是唯一可用库但 0.0.x API 不稳且**依赖 openssl C 绑定**（XMLSig 走 openssl，与 potato aws-lc/ring 纯 Rust 线冲突）；纯 Rust XMLSig 生态薄（`bergshamra-core`/`bergshamra-xml` 新库 2026-12 活跃可观察）。Redirect binding 手写极薄（deflate+base64），POST binding 的签名验证是主要工程量。
- 依托：ACME 的 XML 经验（x509-parser）、signatures feature 签名体系经验、路由。
- 规模：中-大（POST binding 全量）。建议：中-低（企业对接需求出现时再做）。

### 45. 包管理 registry API（Cargo sparse index / PyPI PEP 503 / npm / Helm ChartMuseum）
- 是什么：语言包管理器 registry 的 HTTP 形态（自托管镜像仓/私有源刚需）——Cargo sparse index（静态 JSON 文件 + 特定 Content-Type/头约定）、PEP 503 simple（静态 HTML 锚点页）、npm registry（REST + tarball 发布语义）、Helm ChartMuseum（REST + tgz）。
- 实现：手写。Cargo sparse 与 PEP 503 本质是静态文件服务+约定头，极薄（potato 自身就是 Cargo 用户可直接自举）；npm/Helm 语义较厚（上传/认证/迭代版本元数据）。
- 依托：静态路由、Range（tarball 下载）、tus（大包上传可借用）、signatures（认证）。
- 规模：小-中。建议：中。

## 七、媒体类

### 42. Icecast Source 协议
- 是什么：网络电台源站推流协议（HTTP/1.x 特殊方法 SOURCE/PUT + ice-* 头 + 元数据更新）。
- 实现：手写，简单（分帧层加方法识别）。
- 依托：chunked/长连接。
- 规模：小-中。建议：低（网络电台小众）。

## 八、简注：评估过但不列为目标的

- **RTSP/RTP 服务器侧**：类 HTTP 语法但传输语义不同，非 HTTP 协议；RTSP 拉流代理（相机转投）已随 media feature 落地（design.md 流媒体节），面向相机推流的 RTSP listener 未做，有需求再议。
- **SRT**：UDP 流媒体传输协议（非 HTTP），srt-rs 约六年零维护，已拍板不排期、保持观察（design.md 流媒体节）。
- **原生 MQTT / AMQP / CoAP**：非 HTTP 传输（MQTT-over-WS 已单独列出）。
- **Chromecast CASTV2**：自定义 TLS 帧协议，仅握手沾 HTTP。
- **UPnP/DLNA、AirPlay/RAOP**：SOAP 型控制面 + vendor/逆向协议，工程量与受众不匹配，NAS 场景有需求再议。
- **Slack/Discord/Telegram/微信 Bot API**：厂商私有 REST，非开放协议。
- **XMPP BOSH**：已消亡（XMPP over WebSocket RFC 7395 属 XMPP 生态自建，受众极窄）。
- **SockJS**：WebSocket 普及后已无增量价值。
- **RSS/Atom/JSON Feed**：内容格式而非协议，静态服务即可承载。
- **NTP-HTTP / Roughtime**：无主流标准形态。

## 九、优先级速览（建议，待主人定夺）

| 优先级 | 协议 |
|---|---|
| 高 | DoH（11）、OTLP（32）、OIDC Provider（38）、CalDAV/CardDAV（18/19，dav-server 已内置支持） |
| 中 | WebPush（13）、WebSub（14）、Socket.IO（21）、STOMP（22）、Nostr（25）、AT Protocol（26）、ActivityPub（27，AGPL 许可证需先定夺）、CloudEvents（30）、Prometheus Remote Write（33）、OCI Distribution（34）、SCIM（37）、WebAuthn（39）、gRPC-JSON transcoding（8）、包管理 registry（45） |
| 低 | XML-RPC（6）、SOAP（7）、OData（9）、xDS（10）、OHTTP（15）、OCSP（16）、EST（17）、JMAP（20）、MQTT over WS（23）、SignalR（24）、Matrix AppService（28）、Micropub（29）、Webmention（43）、SAML 2.0（44）、IPP（36）、WOPI（40）、Icecast（42）、RFC 9220（2，待上游） |
