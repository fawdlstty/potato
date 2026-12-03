# GraphQL Over HTTP

> 来源：https://graphql.github.io/graphql-over-http/draft/ （重定向自 http-spec.graphql.org/draft/）
> 抓取日期：2026-12-03。Stage 2: Draft（非正式标准，已成型草案）。

## 1 GraphQL over HTTP

本规范详述 GraphQL 应如何经 HTTP 提供与消费，以最大化客户端、服务器与工具间的互操作性。本规范不覆盖或取代 GraphQL 规范；它将其扩展到经 HTTP 提供 GraphQL 服务的主题。若本文档中任何陈述或算法与 GraphQL 规范冲突，应使用 GraphQL 规范中详述的行为（并提交 issue）。

GraphQL 规范刻意不指定传输层；然而 HTTP 是向远程客户端提供 GraphQL 服务时最常见的选择。

本文档中，术语 server 指 GraphQL over HTTP 规范兼容的 HTTP 服务器，除非上下文另有说明。server 的角色是让客户端经 HTTP 访问一个或多个 GraphQL 服务。server 不是 GraphQL 服务；它是 GraphQL 服务宿主。

术语 client 指 GraphQL over HTTP 规范兼容的 HTTP 客户端。client 的角色是发起 HTTP 请求以与 GraphQL 服务交互。

注：GraphQL 订阅目前超出本规范范围。

## 2 Overview

GraphQL 规范与传输无关，本 GraphQL over HTTP 规范旨在将 GraphQL 的语义映射到其 HTTP 等价物上。

## 3 URL

- 服务器 MUST 使 GraphQL 请求能到达一个或多个 GraphQL 服务（schema）。
- 每个服务 MUST 经一个或多个 URL 提供。
- 单一 URL 提供的服务 MAY 因客户端不同而不同（如 alpha 测试者或已认证用户可访问带额外字段的 schema）。
- 服务器 MAY 出于任何原因禁止客户端的个别请求（如要求认证或付费）；此时 SHOULD 使用相关 `4xx` 或 `5xx` 状态码。该决定 SHOULD NOT 基于格式良好的 GraphQL-over-HTTP 请求的内容。
  - 注：服务器不应基于 GraphQL 请求的任何部分做授权决策；这些决策应由 GraphQL 服务在 GraphQL 的 ExecuteRequest() 期间做出，允许生成部分响应。
- 建议 URL 路径组件以 `/graphql` 结尾（如 `http://example.com/product/graphql`）。

## 4 Serialization Format

- GraphQL 规范允许多种序列化格式。服务器与客户端 MUST 支持 JSON，MAY 支持其他格式。
- 注：允许其他媒体类型（尤其请求方向）可能不安全。

### 4.1 Media Types

官方认可的 GraphQL 媒体类型：

| 名称 | 描述 |
| --- | --- |
| `application/json` | GraphQL JSON 请求的媒体类型 |
| `application/graphql-response+json` | GraphQL JSON 响应的媒体类型 |

若 `Content-Type` 或 `Accept` 头中的媒体类型不含编码信息且匹配官方认可类型，则 MUST 假定为 `utf-8`。

（注：历史上流行的 `application/graphql` POST 约定——裸查询文本作请求体——不属于官方认可媒体类型，属旧版 express-graphql 等实现的事实约定；本规范版本未收录，服务器可自行选择支持。）

## 5 Request

- 服务器 MUST 接受 POST 请求，MAY 接受其他 HTTP 方法（如 GET）。

### 5.1 Request Parameters

GraphQL-over-HTTP 请求是按本规范所述方式之一编码以下参数的 HTTP 请求：

- **query** -（必填，string）：GraphQL 规范语言节定义的 Document 源文本的字符串表示。
- **operationName** -（可选，string）：Document 中要执行的 Operation 名。
- **variables** -（可选，map）：Operation 定义的任何变量的值。
- **extensions** -（可选，map）：保留给实现者按其意愿扩展协议。

注：`query` 是误导性参数名（其值是描述一个或多个 operation 的字符串，每个可为 query 或 mutation；更好的名字是 `document`，但 `query` 已成惯例）。

注：不同序列化格式下参数值编码方式可不同，但名称与语义必须一致。

注：参数名同名但类型错误、或缺必填参数的 HTTP 请求，不是格式良好的 GraphQL-over-HTTP 请求。

注：只要是字符串，query 不必能解析或通过校验也算格式良好的 GraphQL-over-HTTP 请求的一部分。

### 5.2 Accept

- 客户端 MUST 用 `Accept` 头指示其支持的响应媒体类型。
- 客户端 MUST 在 `Accept` 头中包含 `application/graphql-response+json`。
- 不支持 `application/graphql-response+json` 的客户端是 legacy client（不合本规范）。
- 若不知服务器是否支持 `application/graphql-response+json`，建议客户端设 `Accept: application/graphql-response+json, application/json;q=0.9`。
- 注：客户端不提供 `Accept` 头时，服务器可报错或以其选择的任何内容类型响应。

### 5.3 GET

- GET 请求的参数 MUST 位于 URL 的 query 组件，按 WHATWG URLSearchParams 类指定的 `application/x-www-form-urlencoded` 格式编码。
- query 参数 MUST 是 Document 源文本的字符串表示。
- operationName 参数若存在必须是字符串；若存在且非空字符串，表示 query 内要执行的 operation 名。
- **variables 与 extensions 参数若存在且非空字符串，MUST 编码为 JSON 字符串**（即先 JSON.stringify，再做 URL 编码）。
- 可选参数指定空字符串等价于不指定。
- 注：`operationName=null` 表示名为 `"null"` 的 operation（如 `query null { __typename }`）；若要字面 null，省略 operationName 或设空字符串。
- GET 请求 MUST NOT 用于执行 mutation。若 query 与 operationName 的值表明要执行 mutation，服务器 MUST 以适当 `4xx` 状态码响应并中止执行；**建议用 `405`**（Method Not Allowed）。此限制符合 HTTP 安全方法语义。
  - 注：若用 405，MUST 包含 `Allow` 头。

#### 5.3.1 Example

执行 `query($id: ID!){user(id:$id){name}}`，变量 `{"id":"QVBJcy5ndXJ1"}`：

```
http://example.com/graphql?query=query(%24id%3A%20ID!)%7Buser(id%3A%24id)%7Bname%7D%7D&variables=%7B%22id%22%3A%22QVBJcy5ndXJ1%22%7D
```

### 5.4 POST

- POST 请求指示服务器执行 query 或 mutation operation。请求 MUST 有 body，含按官方认可 GraphQL 媒体类型（或服务器支持的其他媒体类型）编码的请求参数值。
- 客户端 MUST 用 `Content-Type` 头指示请求体媒体类型。
- 服务器 MUST 支持 `Content-Type: application/json`、UTF-8 编码的 POST 请求。
- 使用官方认可 GraphQL Content-Type 但未指示编码的 POST 请求，服务器 MUST 假定 utf-8。
- 客户端 POST 未提供 `Content-Type` 头时，服务器 SHOULD 以适当 `4xx` 拒绝。
- 服务器 MAY 支持其他媒体类型/编码的 POST。
- 客户端不知服务器支持什么时，SHOULD 用 JSON 编码请求体（`Content-Type: application/json`）。

#### 5.4.1 JSON Encoding

JSON 编码时，GraphQL-over-HTTP 请求编码为 JSON 对象（map），属性为：

- **query** - Document 源文本的字符串表示（string）
- **operationName** - 可选 string
- **variables** - 可选 object（map），键为变量名，值为变量值
- **extensions** - 可选 object（map）

其他属性名保留供未来扩展。实现者需附加信息时 MUST 通过其他手段；推荐做法是向 extensions 对象添加实现者作用域条目。

服务器收到带额外属性的请求 MUST 忽略其不理解的属性。

可选参数指定 `null` 等价于不指定。

#### 5.4.2 Example

```
Content-Type: application/json
Accept: application/graphql-response+json
```

body：

```json
{
  "query": "query ($id: ID!) {\n  user(id: $id) {\n    name\n  }\n}",
  "variables": { "id": "QVBJcy5ndXJ1" }
}
```

## 6 Response

服务器收到格式良好的 GraphQL-over-HTTP 请求时，必须返回格式良好的 GraphQL 响应。

### 6.1 Body

- 响应体 MUST 遵循 GraphQL 响应的要求，直接以所选媒体类型编码。
- 服务器 MUST 用 `Content-Type` 头指示媒体类型，SHOULD 指示编码（如 `application/graphql-response+json; charset=utf-8`）。
- 服务器 MUST 支持以 `application/graphql-response+json` 媒体类型响应。
- 若请求带 `Accept` 头，服务器 MUST 尊重并尝试以其中服务器支持的最高优先级媒体类型编码响应。
- 请求带 `Accept` 头但无可接受媒体类型时，服务器 MUST 二选一：
  1. 以 `406 Not Acceptable` 响应并停止处理；或
  2. 无视 `Accept` 头，以服务器选择的媒体类型响应。
- legacy client（Accept 只含 `application/json`）时，建议按本规范执行请求，但任何 `2xx` 状态码响应应将 `Content-Type` 替换为 `application/json`。
- `Accept` 头既不含服务器支持类型也不含 `application/json` 时，建议响应 `406`。

### 6.2 Validation

- SHOULD 应用 GraphQL 规范规定的全部校验规则。服务器 MAY 追加自定义校验（深度限制、复杂度限制等）。

### 6.3 Execution

- 按 GraphQL 的 ExecuteRequest() 算法执行。
- 注：通常未过校验的请求不应执行；但特定场景（如此前已知有效的持久化操作）服务器可尝试执行。

### 6.4 Status Codes

- 客户端处理 `application/graphql-response+json` 媒体类型的响应时，应将其视为格式良好的 GraphQL 响应，**独立于 HTTP 状态码**。
  - 注：客户端从响应体判断详细状态；服务器可采用更合适的状态码而不影响客户端行为。中间件可仅用状态码判断（日志、观测、网关等）。
- **完全阻止生成格式良好的 GraphQL 响应的错误**：服务器 SHOULD 按具体错误条件以适当 `4xx`/`5xx` 响应，且 MUST NOT 使用 `application/graphql-response+json` 媒体类型。
- **GraphQL 响应含 data 条目且非 null**：服务器 MUST 以 `2xx` 响应。
- **含 data 且不含 errors**：SHOULD 以 `200` 响应。
  - 注：GraphQL 规范绝不允许 data 为 null 而 errors 不存在。
- **同时含 data（即使 null）与 errors**：SHOULD 以 `294` 响应。
  - 注：部分成功；4xx/5xx 不合适。294 为本规范自定义"Partial Success"代码，建议仅与 `application/graphql-response+json` 配用。
- **响应不含 data 条目**：MUST 以适当 `4xx`/`5xx` 响应。请求自身问题用 `4xx`：
  - GET 执行 mutation → `405`（推荐）
  - 不支持的 HTTP 方法 → `405`
  - Content-Type 不支持 → `415`
  - Accept 全不支持且不含 application/json → `406`
  - 客户端超时 → `408`
  - URI 过大 → `414`（客户端应改用 POST）
  - 请求头过大 → `431`
  - POST body 过大 → `413`
  - JSON body 无法解析 → `400`
  - 非格式良好的 GraphQL-over-HTTP 请求 → `422`
  - GraphQL document 无法解析 → `400`
  - 未过 GraphQL 校验 → `422`
  - 无法无歧义确定要执行的 operation → `422`
  - 变量值无法按变量定义强转 → `422`
  - 客户端无权限 → `401`/`403` 或类似
  - 服务器故障 → `5xx`（如维护/限流 `503`）

#### 6.4.1 Examples

- **JSON 解析失败**（如 body 为 `NONSENSE` 或 `{"query":`）→ `400`。
- **参数无效**（如 `{"qeury": "{__typename}"}` 拼写错误，或 variables 形状错误为 `[7]`）→ 建议 `422`。
- **Document 解析失败**（如 `{"query": "{"}`）→ 建议 `400`。
- **Document 校验失败** → 建议 `422`，不执行。
- **无法确定 operation**（GetOperation() 报错）→ 不执行，建议 `422`。
- **变量强转失败** → 不执行，建议 `422`。
- **执行期字段错误**（已执行且无 GraphQL 请求错误）→ 即使 ExecuteQuery/ExecuteMutation 期间发生字段错误，仍 SHOULD `200`。

## 7 Non-normative notes（非规范性）

### 7.1 Partial success

- 执行结果可同时含部分数据与错误。执行期错误通常进入结果（只要还能产出格式良好的响应）。
- data 存在且非 null 时用 4xx/5xx 不合适。
- 目前无官方"部分成功"状态码；候选（203/206/207）均不合适，故推荐自定义代码 `294 Partial Success`。仅在 `application/graphql-response+json` 媒体类型下建议使用（该媒体类型已明确含义）。
- 注：此状态码非为客户端（客户端收到该媒体类型时应忽略状态码），而是让未实现本规范的中间件仍能追踪未完全成功的请求（可观测性）。

### 7.2 Security

- HTTP 安全（HTTPS、限长、限速、认证鉴权、CSRF 等）与 GraphQL 安全（文档大小/token 数限制、深度/复杂度限制、错误数量与信息泄露限制、超时、分页限制等）由实现者负责。
- 非官方认可媒体类型（如 `multipart/form-data`、`application/x-www-form-urlencoded`）可能使浏览器视为"简单请求"绕过预检，引发 CSRF/XSRF。推荐的 `application/json` 跨域需预检。
- 社区缓解 CSRF 的做法：要求自定义头（如 `GraphQL-Require-Preflight`）强制预检。
- `multipart/form-data` 可能让大值被多次引用，放大服务端处理量。

### 7.3 Future compatibility

- 支持本规范未描述的格式可能与未来版本冲突；建议遵循官方认可格式。

（正文完。§Index：client / GraphQL-over-HTTP request / legacy client / legacy server / server。）
