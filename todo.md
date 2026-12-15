# potato 缺漏调研与待办（todo.md）

基线：2026-12-10 全量重写（主人指派：重新分析缺漏，重点「领域拼图刚好差一块」——各主域
服务端/客户端/编码容器成对盘点）。已实现正本 = design.md 对应节；条目随落实移除并回写
design.md，本文件只保留未做。（AI 演绎，待主人检查）

crate 名称/版本经 crates.io REST API 逐条实地核实（2026-12-10；首批核实 2026-12-02/07）。
每条字段：**是什么** → **实现方式**（依赖库/手写要点，含服务端/客户端侧向）→ **依托设施**
→ **规模与建议**（规模：小/中/大 = 工程量；建议：高/中/低 = 优先级，主人定夺）。

## 一、领域拼图缺块（2026-12-10 重写重点）

各主域「服务端已有、客户端缺位」或「一族协议缺收口」的清单。

### 1. ONVIF Profile S（相机管理面）
- 是什么：网络相机行业标准管理协议（SOAP over HTTP：设备发现/媒体配置/PTZ；
  Profile S = 流媒体配置与取流地址）——rtsp-pull 已覆盖「取流」，缺「发现/配置/控制」。
- 实现方式：手写（无成熟 Rust crate）；WS-Discovery（UDP 组播 SOAP）+ Profile S 核心
  action（GetProfiles/GetStreamUri/GetSnapshotUri 子集）；XML 编解码参照 DavClient
  的零依赖 XML 扫描经验。
- 依托设施：rtsp-pull（取流落地端）、DavClient 零依赖 XML 扫描器、普通路由。
- 规模：中-大（SOAP 子集）。建议：低-中（相机域另一半，有对接需求再立项）。

### 2. GB28181（国产监控信令）
- 是什么：中国国标监控体系（SIP 信令 + RTP/PS 流），国内相机平台对接事实标准（与
  ONVIF 平行；海思/大华/宇视全系支持）。
- 实现方式：SIP 信令用 sipper（0.2.1，2026-09 活跃，下载 20w+）或手写
  REGISTER/Catalog/INVITE 子集；媒体面 PS 流（MPEG-PS，ISO 13818-1）demux 自研——
  H264/H265/AAC 从 PES 解出注 hub（H265 需新增 Depay 与 Codec 枚举扩展）。
- 依托设施：MediaHub、rtsp_pull 的 RTP 重组经验、DnsServer 的 UDP 服务经验。
- 规模：大。建议：低（无对接需求不立项；立项先拍板覆盖 2016/2022 哪版）。

### 3. OAuth 2.0 / OIDC 客户端（与 OIDC Provider 成对）
- 是什么：作为 client 接入外部 IdP：授权码+PKCE、token 刷新、discovery、id_token
  校验。服务端发行侧见第 16 条，客户端接入侧本条成对。
- 实现方式：依赖 `openidconnect`（4.1.0，2026-10 活跃，client 全流程成熟：discovery/
  PKCE/id_token 验证）或薄手写（token 端点 + JWKS 校验，RSA 验签经 aws-lc 后端）。
- 依托设施：ClientTlsConfig、JWT 经验、HTTP 客户端。
- 规模：小-中（用库）/ 中（手写）。建议：中。

### 5. Icecast source 协议（音频流杂项）
- 是什么：网络电台源站推流协议（HTTP/1.x 特殊方法 SOURCE/PUT + ice-* 头 + 元数据
  更新）。
- 实现方式：手写，简单（分帧层加方法识别，音频轨直通 hub）。
- 依托设施：chunked/长连接、hub 音频轨。
- 规模：小-中。建议：低（网络电台小众）。

## 二、地基类（HTTP 核心能力补全）

### 6. WebSocket over HTTP/3（RFC 9220）
- 是什么：h3 扩展 CONNECT 承载 WebSocket，补齐 h1/h2/h3 三代传输最后一块。
- 实现：手写。h3 crate 0.0.8（2026-12-10 复核仍为最新）库层 `:protocol` 白名单限制
  暂不可达（CONNECT-IP over h3 同受此限，分发臂已就位待上游），库升级后接入既有 WS
  会话循环。
- 规模：小（库解锁后）。建议：中——被动等待上游。

## 三、RPC / 数据交换类

### 7. XML-RPC
- 是什么：XML 信封的 RPC 前辈（WordPress pingback、遗留系统）。
- 实现：手写（quick-xml 轻依赖或手写转义）。
- 规模：小-中。建议：低（遗留场景）。

### 8. SOAP 1.1/1.2 over HTTP
- 是什么：企业遗留 Web 服务信封 + WSDL 契约。
- 实现：手写最小信封可行；完整 WSDL 生成/解析工程量大，无成熟可嵌入 crate。
- 规模：大。建议：低（除非有企业对接需求）。

### 9. OData v4
- 是什么：企业数据查询约定（$filter/$expand 体系）。
- 实现：手写量大，无合适 crate。
- 规模：大。建议：低。

### 10. xDS（Envoy 发现 API）
- 是什么：istio/envoy 控制面的 gRPC 发现 API 族（ADS/CDS/EDS/LDS/RDS）。
- 实现：依赖 prost（xDS proto 巨大），potato gRPC 承载；控制面受众极窄。
- 规模：大。建议：低。

## 四、RFC 标准类

### 11. WebPush（RFC 8030 + RFC 8291 加密 + RFC 8292 VAPID）
- 是什么：浏览器推送三角色中的应用服务器→推送服务发送端。
- 实现：依赖 `web-push-native`（0.6.0，2026-12 更新，纯 Rust http-ece/VAPID，传输层
  可替换）——老牌 `web-push`（0.11.0）内置 reqwest 偏封闭且有 CVE-2025-53604 历史
  （>=0.10.3 已修）；server 侧（实现推送服务本身）受众小。
- 依托：signatures 签名体系经验。
- 规模：中。建议：中——以 client 侧发送端为主。

### 12. WebSub（W3C Recommendation）
- 是什么：订阅源更新通知 hub（原 PubSubHubbub）：subscriber 订阅验证 + hub 回调推送。
- 实现：手写（订阅验证 + 内容分发回调），与 Mercure 呼应。
- 规模：小。建议：中。

### 13. OHTTP（Oblivious HTTP，RFC 9458）
- 是什么：三边隐私转发协议（client→relay→gateway），HPKE 加密包裹，Firefox DoH
  relay/Apple 私有转发在用。
- 实现：依赖 `ohttp`（0.8.0，维护者即 RFC 9458 编辑，权威；API 纯字节级 RFC 9292
  二进制 HTTP 封装拆装，零内置传输，最适合嵌入）；relay/gateway 两侧路由手写。
  相关：ODoH（RFC 9230）有同风格 `odoh-rs` 可捎带。
- 规模：中。建议：低-中（小众但源头权威）。

### 14. OCSP Responder（RFC 6960 over HTTP）
- 是什么：证书状态查询端点（POST/GET + ASN.1 DER），potato 有 ACME 的 PKI 亲和。
- 实现：依赖 ASN.1 层（x509-parser 已在 acme feature / 或 rasn）；响应签发需 CA 私钥
  场景明确。
- 规模：中。建议：低-中。

### 15. EST（Enrollment over Secure Transport，RFC 7030）
- 是什么：企业 PKI 证书注册协议（HTTPS + CMS 信封），IoT/工业设备入网常用。
- 实现：CMS/PKCS#7 编解码依赖重，无理想 crate。
- 规模：大。建议：低。

## 五、认证 / 身份类（服务端发行侧）

### 16. OIDC Provider 端点族（OAuth 2.0 / OpenID Connect 发行侧）
- 是什么：自建 SSO 发行端点（authorize/token/jwks/userinfo/revoke/introspection/
  discovery）；客户端接入侧见第 3 条。
- 实现：server 侧生态基本空白（核实：`oauth2` 5.0.0/`openidconnect` 4.1.0 均只有
  client；`oxide-auth` 0.6.1 半停滞且无 OIDC）——手写发行端点；JWT 已在（自研
  `potato::jwt`）、JWKS 即 JSON；PKCE/client 凭据流简单，完整规范面较大。
- 依托：JWT、signatures、ACME 密钥管理经验。
- 规模：中。建议：高——potato 做应用框架的自然延伸。

### 17. WebAuthn 依赖方（FIDO2 server）
- 是什么：无密码登录的服务端验证（attestation/assertion 校验）。
- 实现：依赖 `webauthn-rs`（0.6.3，Kanidm 维护，2026-12-10 仍在更新，事实标准）——
  纯 server 侧 RP 验证框架，框架无关嵌入无障碍；端点手写。
- 依托：OIDC Provider（第 16 条）成对出现。
- 规模：中。建议：中。

### 18. SCIM 2.0（RFC 7644）
- 是什么：跨域身份开通 REST 标准（Okta/AzureAD 自动同步用户组）。
- 实现：类型层用 `scim_proto`（1.12.2，Kanidm 维护，2026-11 活跃）；REST 端点 +
  过滤器表达式子集手写。
- 依托：serde_json、路由。
- 规模：中。建议：中。

### 19. SAML 2.0 Web Browser SSO（IdP/SP 两侧 binding）
- 是什么：企业 SSO 另一支柱（与 OIDC 同场景成对）——HTTP-Redirect binding（deflate+
  base64）与 HTTP-POST binding（XML 信封 + XMLSig）+ metadata；教育机构老牌 CAS
  （ticket 校验，纯 HTTP 极薄）属同场景轻量替代。
- 实现：手写为主。Rust 生态 `samael`（0.0.22，下载百万级）唯一可用但 0.0.x API 不稳
  且**依赖 openssl C 绑定**（与 potato aws-lc/ring 纯 Rust 线冲突）；纯 Rust XMLSig
  生态薄。Redirect binding 手写极薄，POST binding 签名验证是主要工程量。
- 依托：ACME 的 x509-parser XML 经验、signatures 经验、路由。
- 规模：中-大（POST binding 全量）。建议：中-低（企业对接需求出现时再做）。

## 六、存储 / 基础设施类

### 20. S3 兼容 API
- 是什么：AWS S3 REST API（SigV4 验签 + 对象/桶操作 + 分块上传），rclone/minio/
  boto/所有云工具的通用方言。
- 实现：`s3s`（0.17.0，2026-09 活跃）是 hyper service 形态的 S3 兼容 server 框架
  （操作路由 + smithy 生成类型 + SigV4 验签 + s3s-fs 参考实现），嵌入只需适配层；
  `aws-sigv4`（可独立于全 SDK）仅有签名 API 无服务端验签，只适合备选。前置全部满足：
  Range/ETag/multipart/tus 断点续传已入基线，media URL 签名（HMAC secure_link 语义）
  可作 SigV4 验签参照。配套客户端（SigV4 签名 put/get）可在服务端落地后跟进。
- 依托：Range（地基）、ETag、multipart、signatures 经验。
- 规模：中-大（有 s3s 兜底）。建议：高（价值最大）——主人定优先级。

### 21. OCI Distribution Spec（自建容器镜像仓库）
- 是什么：docker/k8s 拉取镜像的 registry HTTP API v2（manifest/blob/分块上传），
  docker/k3s/kind 可直连。
- 实现：类型层用 `oci-spec`（0.10.0，youki-dev 维护，活跃，含 image/runtime/
  distribution 三模块）；server 侧端点按 spec 手写，blob 存储参照 tus `TusStorage`
  trait 形态。
- 依托：tus 存储抽象、Range（blob 分块）、ETag。
- 规模：中-大。建议：中-高——自托管基础设施刚需。

### 22. 包管理 registry API（Cargo sparse index / PyPI PEP 503 / npm / Helm ChartMuseum）
- 是什么：语言包管理器 registry 的 HTTP 形态（自托管镜像仓/私有源刚需）——Cargo
  sparse index（静态 JSON + 特定头约定）、PEP 503 simple（静态 HTML 锚点页）、npm
  registry（REST + tarball 发布）、Helm ChartMuseum（REST + tgz）。
- 实现：手写。Cargo sparse 与 PEP 503 本质是静态文件服务+约定头，极薄（potato 自身
  就是 Cargo 用户可直接自举）；npm/Helm 语义较厚（上传/认证/版本元数据迭代）。
- 依托：静态路由、Range（tarball 下载）、tus（大包上传）、signatures（认证）。
- 规模：小-中。建议：中。

### 23. WOPI
- 是什么：Office 文档在线编辑集成协议（Collabora/OnlyOffice/微软后端对接约定：
  CheckFileInfo/文件内容/锁）。
- 实现：手写（REST 约定 + 锁语义）。
- 规模：小-中。建议：中-低（自托管办公套件场景实用）。

### 24. IPP（Internet Printing Protocol，RFC 8011）
- 是什么：打印任务/队列管理协议（HTTP POST + MIME/ATTR 编码），CUPS 原生支持。
- 实现：`ipp`（8.0.0，2026-10 活跃，单人维护）client 侧成熟且协议编解码/属性模型
  完整（RFC 8010/8011），类型层可直接复用于自建 server；路由/打印队列语义手写。
- 规模：中。建议：低-中（打印场景）。

## 七、观测类

### 25. OTLP over HTTP（OpenTelemetry）
- 是什么：观测三大件（trace/metric/log）的 OTel 标准导出协议（HTTP/protobuf 或
  HTTP/JSON）。
- 实现：依赖 `opentelemetry-proto`（0.33.1，官方 SDK 一部分，2026-10 活跃，下载量
  千万级）——prost 生成类型 + serde JSON 支持，`ExportTraceServiceRequest` 等类型
  直接解码；接收端点（collector 形态）或导出端（client 侧）手写。
- 依托：metrics feature（可互通）。
- 规模：中。建议：高——观测体系补全。

### 26. Prometheus Remote Write/Read
- 是什么：Prometheus 时序拉远存储的推送协议（protobuf + snappy POST）。
- 实现：**无现成编解码 crate**（生态全是 client）——用 prost 对 prometheus 官方
  `prompb/remote.proto` 自行 codegen + `snap` raw block 格式压缩（注意不是 framed
  格式），RW 1.0 编解码简单可控。
- 依托：metrics feature。
- 规模：中。建议：中-高。

## 八、实时 / 推送 / 社交类

### 27. Socket.IO
- 是什么：JS 生态事实标准（带房间/确认/降级轮询的自有帧协议，over WS 或
  long-polling）。
- 实现：服务端有成熟库 `socketioxide`（0.19.1，2026-11 活跃）——Tower Service 形态，
  框架只要提供 WS/SSE upgrade 即可接入，potato 补一层升级胶水（rust_socketio 仅
  client 且趋停滞，不相关）。
- 依托：WebSocket、SSE。
- 规模：中。建议：中——打通最大 JS 客户端生态。

### 28. STOMP over WebSocket
- 是什么：帧文本协议（SEND/SUBSCRIBE/ACK），Spring 生态与 RabbitMQ WS 接入常用。
- 实现：手写，简单。
- 依托：WebSocket。
- 规模：小-中。建议：中。

### 29. MQTT（native broker + over WebSocket 双形态）
- 是什么：IoT 消息事实标准；native（自有 TCP 端口）与 over WS（穿越浏览器/防火墙）
  两种承载。接口统一总则落地后，规则二三件套形态（独立监听）已具备结构基础。
- 实现：`rumqttd`（0.20.0，2025-09 后未发版但库形态稳定，可嵌入 broker）两路——
  a) 整嵌入独占端口（与 HTTP 路由分开）；b) 半嵌入：WS upgrade 或独立端口内用其
  `protocol::v4/v5` 包编解码 + `local::LinkBuilder` 直连 router，胶水自写。
- 依托：WebSocket（WS 形态）、规则二三件套（native 形态）。
- 规模：中-大。建议：低。

### 30. SignalR（Microsoft）
- 是什么：ASP.NET 实时框架协议（negotiate 端点 + WS/SSE/长轮询三传输 + JSON/
  MessagePack hub 帧）。
- 实现：手写（协议文档公开；Rust 侧只有不成熟 client crate）。
- 依托：WebSocket、SSE、长轮询（potato 全有）。
- 规模：中-大。建议：低（.NET 世界受众，Rust 服务端场景少）。

### 31. Nostr（NIP-01 relay / NIP-96 HTTP 文件存储 / NIP-05 身份）
- 是什么：去中心化社交协议——WS relay（JSON 事件流）、HTTP 文件上传、WebFinger 式
  身份发现。
- 实现：事件编解码/Schnorr 签名依赖 `nostr`/`nostr-sdk`（0.45.10，2026-12 活跃）；
  relay server 构建库已并入 nostr-sdk（独立 nostr-relay-builder 已 RUSTSEC-2026-0237
  停维），WS relay 端点挂 potato 自己写；**NIP-96（HTTP 文件存储）在 nostr crate 的
  NIP 模块中不存在，服务端需完全手写**（nip94 仅有元数据形态）。
- 依托：WebSocket（relay）、tus/Range（NIP-96 上传可借用）、WebFinger（NIP-05，已落实）。
- 规模：中。建议：中。

### 32. AT Protocol（Bluesky）
- 是什么：联邦式社交协议（XRPC over HTTP + WebSocket firehose 订阅 + CAR 数据同步）。
- 实现：`atproto` crate 是 2023 年 stub 不可用；主力为 `atrium-api`（0.26.0，
  2026-10 更新，Lexicon 类型 + XRPC client）——client 侧一般成熟，server 侧（PDS/
  relay）无成熟库，类型层可用、服务端手写。核心 XRPC 是薄 REST 约定，firehose 走 WS。
- 依托：WebSocket、JSON-RPC 经验。
- 规模：中。建议：中-低（生态快速变化，投入需谨慎）。

### 33. ActivityPub（W3C）
- 是什么：联邦宇宙（Mastodon/PeerTube 等）核心协议——C2S 与 S2S 双 API，inbox/outbox
  收发件箱模型。
- 实现：依赖 `activitypub-federation`（0.6.6 stable，LemmyNet 维护，核心框架无关——
  对象解析/HTTP 签名/收发队列，官方 axum/actix 集成是薄适配可参考）+ WebFinger
  （已落实）。**许可证警示：AGPL-3.0，对 MIT 的 potato 有传染性，只能以可选 feature
  分离或征得主人许可后再引入**。联邦宇宙现行的是 Cavage 草案版 HTTP Signatures，
  与 potato 已有的 RFC 9421 不同源，需补旧草案签名（手写不难）。老 `activitypub`
  crate 已死勿用。
- 规模：中-大。建议：中（联邦宇宙活跃，但许可证问题需主人先定夺）。

### 34. Matrix AppService（桥接器）
- 是什么：Matrix 桥接 bot/bridge 的 HTTP API 契约（房间事件推送 + 事务去重），接入
  Matrix 生态的低成本入口；完整 homeserver（synapse 级）不在范围。
- 实现：官方 `matrix-sdk-appservice` 仅为 2022 年占位殭尸，第三方实现已死；现实路径
  是 `ruma`（0.18.0，2026-11 活跃，纯协议类型库，含 server/appservice API 类型）+
  手写 HTTP 端点。matrix-sdk（Element 官方）是 client 侧成熟库可作参考。
- 规模：中。建议：中-低。

### 35. Micropub（W3C）
- 是什么：IndieWeb 博客发文协议（form/JSON POST 到端点 + MF2 JSON 载荷）。
- 实现：手写，极简。
- 规模：小。建议：低。

### 36. Webmention（W3C）
- 是什么：IndieWeb 互聊协议（A 页面提及 B → POST 通知 B 端点，B 异步校验 source
  页面确有链接后处理），与 Micropub/WebSub 同族。
- 实现：手写，极薄（接收端点 + 源页面抓取校验 + 处理队列；发送端 = endpoint 发现）。
- 依托：普通路由、客户端抓取（页面校验用）。
- 规模：小。建议：低-中。

### 37. CloudEvents（CNCF）HTTP Binding
- 是什么：事件信封标准（binary/content-mode 两种 HTTP 绑定），跨系统事件互操作。
- 实现：`cloudevents-sdk`（0.9.0，官方 SDK，发版慢但可用）核心含 Event 类型 +
  HTTP Protocol Binding + JSON 格式，自定义框架用核心 HTTP binding 手动桥接；或
  纯手写（一组约定头 + JSON 载荷）。
- 规模：小。建议：中。

## 九、WebDAV 家族扩展

### 38. JMAP（RFC 8620 + RFC 8621 Mail）
- 是什么：JSON 化的邮件/日历/通讯录同步协议（IMAP 现代替代），全量类型系统+推送
  （EventSource）。
- 实现：新秀 `jmap-server` 家族（MarkAtwood crate-jmap，方向正确但较新、无生产验证）；
  参考实现 Stalwart 是完整产品非库。基本等于手写，工程量巨大。
- 规模：大。建议：低（除非定位自托管邮件套件）。

## 十、design.md 悬置待拍板项（顺手盘点）

- **RTMP token 形态便捷校验**：RtmpServer 鉴权开关已有 URL 签名/钩子/webhook 三路，
  token 形态便捷校验未做（design.md RTMP 三件套节标注待拍板）。
- **gRPC +json 编码客户端与 OpenAPI 集成评估**：design.md gRPC 第三期余量，留需要时
  立项。
- **RFC 9220 / CONNECT-IP over h3**：上游 h3 0.0.8 `:protocol` 白名单阻塞（条目 6），
  分发臂已就位，库升级后接入。
- **WebTransportClient 服务端发起流不可收**：h3 0.0.8 无公开 WT 会话 API（模块文档
  已标注互通性限制），上游解锁后跟进。
- **ActivityPub AGPL 许可证**（条目 33）：主人先定夺。
- **flate2→gzip 依赖收窄**：feature 裁剪会话遗留拍板项（设计见 design.md 依赖面）。

## 十一、简注：评估过但不列为目标的

- **SRT**：UDP 流媒体传输协议，srt-rs 约六年零维护，已拍板不排期、保持观察
  （design.md 流媒体节）。
- **DASH**：已拍板不做（HLS 覆盖面足够）。
- **AMQP / CoAP**：非 HTTP 传输且无自然挂点；MQTT native 已并入条目 29。
- **FTP**：`libunftp`（0.26，2026-12-08 活跃）可嵌入 server 框架，但 FTP 受众持续
  萎缩，无需求不立项。
- **SMTP/IMAP/POP3 传统邮件**：非 HTTP 且生态自有成熟栈（lettre/async-imap），
  HTTP 侧替代 = JMAP（条目 38）。
- **Chromecast CASTV2**：自定义 TLS 帧协议，仅握手沾 HTTP。
- **UPnP/DLNA、AirPlay/RAOP**：SOAP 型控制面 + vendor/逆向协议，工程量与受众不匹配。
- **Slack/Discord/Telegram/微信 Bot API**：厂商私有 REST，非开放协议。
- **XMPP BOSH**：已消亡（XMPP over WebSocket RFC 7395 受众极窄）。
- **SockJS**：WebSocket 普及后已无增量价值。
- **RSS/Atom/JSON Feed**：内容格式而非协议，静态服务即可承载。
- **NTP-HTTP / Roughtime**：无主流标准形态。

## 十二、优先级速览（建议，待主人定夺）

| 优先级 | 条目 |
|---|---|
| 高 | S3（20）、OIDC Provider（16）、OTLP（25） |
| 中 | OAuth2/OIDC 客户端（3）、WebPush（11）、WebSub（12）、Socket.IO（27）、STOMP（28）、Nostr（31）、AT Protocol（32）、ActivityPub（33，AGPL 先决）、CloudEvents（37）、Prometheus Remote Write（26）、OCI Distribution（21）、SCIM（18）、WebAuthn（17）、包管理 registry（22） |
| 低 | HLS 兼容杂项 Icecast（5）、RFC 9220（6，待上游）、XML-RPC（7）、SOAP（8）、OData（9）、xDS（10）、OHTTP（13）、OCSP（14）、EST（15）、SAML（19）、MQTT（29）、SignalR（30）、Matrix AppService（34）、Micropub（35）、Webmention（36）、JMAP（38）、WOPI（23）、IPP（24）、ONVIF（1）、GB28181（2） |
