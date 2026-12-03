//! gRPC Server Reflection（v1alpha + v1 双服务名，feature `grpc`）。
//!
//! 双版本服务名注册的原因：grpcurl 等存量客户端默认请求 v1alpha，较新
//! 客户端走 v1——两版消息 wire 形态完全一致，同一 dispatch 注册两条路径
//! 即一套实现通吃。
//!
//! 手工 dispatch 不走 `#[potato::grpc]` 宏的原因：宏要求 impl 代码生成
//! 的 service trait，而 ServerReflectionInfo 是 bidi streaming（codegen
//! 暂不支持，`proto/reflection.proto` 只放 message）；其实际语义是
//! 「一请求消息 -> 一响应消息」，unary 分发形态即可承载（grpcurl 的实际
//! 用法即单请求帧 + 读响应流）。载荷若为整段多帧粘包则按帧逐个应答。
//!
//! 描述符来源：`potato-build` 在代码生成期把每个 proto 文件映射成
//! FileDescriptorProto 字节写进 `potato_grpc.rs` 的静态表（含依赖边与
//! 符号归属），本模块按需拼装「目标 + 传递依赖」闭包下发；描述符语义
//! 纯只读，查询失败一律回 `error_response`（gRPC 调用本身保持成功），
//! 与官方实现行为一致。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use tokio::sync::mpsc;

use super::context::GrpcContext;
use super::registry::{BoxGrpcFuture, GrpcDispatch, GrpcResponse, MessageCodec};
use super::status::{Result, Status};
use super::wire;

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

use pb::grpc::reflection::v1alpha::{
    ErrorResponse, FileDescriptorResponse, ListServiceResponse, MessageRequest, MessageResponse,
    ServerReflectionRequest, ServerReflectionResponse, ServiceResponse,
};

/// v1alpha / v1 两个服务全名（v1 消息形态与 v1alpha 一致，共用生成物）。
const SERVICE_V1ALPHA: &str = "grpc.reflection.v1alpha.ServerReflection";
const SERVICE_V1: &str = "grpc.reflection.v1.ServerReflection";

/// 注册路径表（potato gRPC 路径约定：`/.package.Service/Method`）。
static REFLECTION_PATHS: [&str; 2] = [
    "/.grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
    "/.grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
];

/// 客户端发射路径（标准 gRPC wire 形态，无前导点）：与 tonic 等标准服务端
/// 路由互通；对 potato 服务端经 lookup 的标准→dotted 回落命中。
static REFLECTION_CLIENT_PATHS: [&str; 2] = [
    "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
    "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
];

/// 文件名 -> FileDescriptorProto 序列化字节。
static FILE_DESCRIPTORS: LazyLock<HashMap<&'static str, &'static [u8]>> =
    LazyLock::new(|| pb::POTATO_FILE_DESCRIPTORS.iter().map(|(n, b)| (*n, *b)).collect());

/// 文件名 -> 非 well-known import 依赖列表（闭包计算的边）。
static FILE_DEPENDENCIES: LazyLock<HashMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| pb::POTATO_FILE_DEPENDENCIES.iter().map(|(n, d)| (*n, *d)).collect());

/// 符号全名 -> 所属文件名（file_containing_symbol 精确路由）。
static SYMBOL_FILES: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| pb::POTATO_SYMBOL_FILES.iter().map(|(s, f)| (*s, *f)).collect());

// ---------- 分发 ----------

/// 内置 reflection 服务（inventory 自动注册，grpc feature 即启用）。
struct ReflectionDispatch;

impl GrpcDispatch for ReflectionDispatch {
    fn paths(&self) -> &'static [&'static str] {
        &REFLECTION_PATHS
    }

    fn dispatch(
        &self,
        _path: &str,
        _ctx: GrpcContext,
        codec: MessageCodec,
        payload: Vec<u8>,
    ) -> BoxGrpcFuture<'_> {
        Box::pin(async move { handle_payload(payload, codec) })
    }
}

static REFLECTION_DISPATCH: LazyLock<Arc<dyn GrpcDispatch>> =
    LazyLock::new(|| Arc::new(ReflectionDispatch) as Arc<dyn GrpcDispatch>);

crate::inventory::submit! {
    crate::grpc::GrpcServiceFlag::new(&REFLECTION_PATHS, &REFLECTION_DISPATCH)
}

/// 载荷形态判定与分发：裸单消息走同步单应答；整段多帧粘包逐帧应答
/// （流式下发，一帧一响应消息）。
///
/// 帧形态判定不会误伤合法 protobuf 消息：帧 flag 只允许 0x00/0x01，而
/// 任何合法消息的首字节（字段 tag）必然 >= 0x08（field 0 非法）。
fn handle_payload(payload: Vec<u8>, codec: MessageCodec) -> GrpcResponse {
    // 帧形态成立才走多帧分支（帧载荷转拥有所有权供后台任务使用）
    let owned: Option<Vec<Vec<u8>>> = match wire::parse_frames(&payload) {
        Ok(frames)
            if !frames.is_empty()
                && frames.iter().all(|f| f.flag & !wire::FLAG_COMPRESSED == wire::FLAG_DATA) =>
        {
            Some(
                frames
                    .iter()
                    .map(|f| {
                        if f.flag & wire::FLAG_COMPRESSED != 0 {
                            crate::grpc::decompress_message(f.payload).unwrap_or_default()
                        } else {
                            f.payload.to_vec()
                        }
                    })
                    .collect(),
            )
        }
        _ => None,
    };
    let Some(frames) = owned else {
        return single_response(&payload, codec).into();
    };
    let (tx, rx) = mpsc::channel(frames.len());
    tokio::spawn(async move {
        for frame in frames {
            if tx.send(single_response(&frame, codec)).await.is_err() {
                return;
            }
        }
    });
    GrpcResponse::Stream(rx)
}

/// 单请求消息 -> 单响应消息（编解码失败以 gRPC Status 出错）。
fn single_response(payload: &[u8], codec: MessageCodec) -> Result<Vec<u8>> {
    let req = decode_request(payload, codec)?;
    let resp = build_response(req);
    encode_response(&resp, codec)
}

fn decode_request(payload: &[u8], codec: MessageCodec) -> Result<ServerReflectionRequest> {
    match codec {
        MessageCodec::Proto => ServerReflectionRequest::decode(payload).map_err(|e| {
            Status::invalid_argument(format!("malformed ServerReflectionRequest: {e}"))
        }),
        MessageCodec::Json => {
            let v: crate::serde_json::Value = crate::serde_json::from_slice(payload)
                .map_err(|e| Status::invalid_argument(format!("malformed reflection request: {e}")))?;
            ServerReflectionRequest::from_json(&v)
                .map_err(|e| Status::invalid_argument(format!("malformed ServerReflectionRequest: {e}")))
        }
    }
}

fn encode_response(resp: &ServerReflectionResponse, codec: MessageCodec) -> Result<Vec<u8>> {
    match codec {
        MessageCodec::Proto => {
            let mut buf = Vec::with_capacity(resp.encoded_len());
            resp.encode(&mut buf);
            Ok(buf)
        }
        MessageCodec::Json => crate::serde_json::to_vec(&resp.to_json())
            .map_err(|e| Status::internal(format!("encode reflection response failed: {e}"))),
    }
}

impl From<Result<Vec<u8>>> for GrpcResponse {
    fn from(res: Result<Vec<u8>>) -> Self {
        match res {
            Ok(bytes) => GrpcResponse::Message(bytes),
            Err(status) => GrpcResponse::Error(status),
        }
    }
}

// ---------- 响应语义 ----------

fn build_response(mut req: ServerReflectionRequest) -> ServerReflectionResponse {
    // oneof 先 take 出来（避免从 req 里部分 move），host/原始请求要回显
    let message_response = match req.message_request.take() {
        // host 字段为保留兼容位（值恒空串），语义上忽略
        Some(MessageRequest::ListServices(_)) => {
            Some(MessageResponse::ListServicesResponse(Box::new(list_services())))
        }
        Some(MessageRequest::FileByFilename(name)) => Some(file_by_filename(&name)),
        Some(MessageRequest::FileContainingSymbol(sym)) => Some(file_containing_symbol(&sym)),
        // 扩展查询：proto3 场景无扩展，明确回 UNIMPLEMENTED
        Some(MessageRequest::FileContainingExtension(_))
        | Some(MessageRequest::AllExtensionNumbersOfType(_)) => {
            Some(MessageResponse::ErrorResponse(Box::new(ErrorResponse {
                error_code: Some(Status::UNIMPLEMENTED as i32),
                error_message: Some("extension queries are not supported".to_string()),
            })))
        }
        // 未携带任何查询（如仅 host）按规范回 INVALID_ARGUMENT
        None => Some(MessageResponse::ErrorResponse(Box::new(ErrorResponse {
            error_code: Some(Status::INVALID_ARGUMENT as i32),
            error_message: Some("no request message set".to_string()),
        }))),
    };
    ServerReflectionResponse {
        valid_host: req.host.clone(),
        original_request_info: Some(req),
        message_response,
    }
}

/// 全部注册服务名（inventory 路径表反解 + reflection 自身），去重排序
/// 保证输出稳定。
fn list_services() -> ListServiceResponse {
    let mut names: Vec<String> = crate::inventory::iter::<crate::grpc::GrpcServiceFlag>()
        .flat_map(|flag| flag.paths.iter())
        .filter_map(|p| service_name_of_path(p))
        .collect();
    names.push(SERVICE_V1ALPHA.to_string());
    names.push(SERVICE_V1.to_string());
    names.sort();
    names.dedup();
    ListServiceResponse {
        service: names
            .into_iter()
            .map(|name| ServiceResponse { name: Some(name) })
            .collect(),
    }
}

/// gRPC 路径 -> 服务全名（兼容 `/.pkg.Svc/M` 与 `/pkg.Svc/M` 两种形态）。
fn service_name_of_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let (svc, _method) = rest.rsplit_once('/')?;
    let svc = svc.strip_prefix('.').unwrap_or(svc);
    (!svc.is_empty()).then(|| svc.to_string())
}

fn file_by_filename(name: &str) -> MessageResponse {
    match descriptor_closure(name) {
        Some(bytes) => {
            MessageResponse::FileDescriptorResponse(Box::new(FileDescriptorResponse {
                file_descriptor_proto: bytes,
            }))
        }
        None => not_found(&format!("file not found: {name}")),
    }
}

fn file_containing_symbol(sym: &str) -> MessageResponse {
    // reflection 服务本体不在任何描述符文件里（reflection.proto 只放
    // message），归属到该文件让客户端顺藤摸到请求/响应消息定义
    let file = SYMBOL_FILES
        .get(sym)
        .copied()
        .or_else(|| (sym == SERVICE_V1ALPHA || sym == SERVICE_V1).then_some("reflection.proto"));
    match file.and_then(descriptor_closure) {
        Some(bytes) => {
            MessageResponse::FileDescriptorResponse(Box::new(FileDescriptorResponse {
                file_descriptor_proto: bytes,
            }))
        }
        None => not_found(&format!("symbol not found: {sym}")),
    }
}

fn not_found(message: &str) -> MessageResponse {
    MessageResponse::ErrorResponse(Box::new(ErrorResponse {
        error_code: Some(Status::NOT_FOUND as i32),
        error_message: Some(message.to_string()),
    }))
}

/// 目标文件 + 全部传递依赖文件的描述符字节（依赖在前，DFS 后序，去重）。
/// 目标或任一传递依赖缺失（未编译进本二进制）返回 None。
fn descriptor_closure(name: &str) -> Option<Vec<Vec<u8>>> {
    let mut order: Vec<String> = Vec::new();
    let mut visited = HashSet::new();
    if !visit_deps(name, &mut order, &mut visited) {
        return None;
    }
    order
        .iter()
        .map(|n| FILE_DESCRIPTORS.get(n.as_str()).map(|b| b.to_vec()))
        .collect()
}

fn visit_deps(name: &str, order: &mut Vec<String>, visited: &mut HashSet<String>) -> bool {
    if !visited.insert(name.to_string()) {
        return true;
    }
    if !FILE_DESCRIPTORS.contains_key(name) {
        return false;
    }
    if let Some(deps) = FILE_DEPENDENCIES.get(name) {
        for d in deps.iter() {
            if !visit_deps(d, order, visited) {
                return false;
            }
        }
    }
    order.push(name.to_string());
    true
}

// ---------- 客户端 ----------

/// Server Reflection 查询客户端：`list_services` / `file_by_filename` /
/// `file_containing_symbol` 三个查询的便捷封装（单请求消息 -> 单响应
/// 消息，经 [`GrpcChannel`](crate::grpc::GrpcChannel) unary invoke 收发；
/// 默认请求 v1alpha 路径，v1 服务器 wire 形态一致、同形应答）。查询未
/// 命中回 NOT_FOUND Status（服务端 ErrorResponse 的映射）。
pub struct ReflectionClient {
    channel: crate::grpc::GrpcChannel,
}

impl ReflectionClient {
    /// 基于既有通道构造（共享连接与默认 metadata）。
    pub fn new(channel: crate::grpc::GrpcChannel) -> Self {
        Self { channel }
    }

    /// 从 URL 构造（`http://host:port` h2c / `https://host:port` TLS）。
    pub fn connect(url: &str) -> Result<Self> {
        Ok(Self {
            channel: crate::grpc::GrpcChannel::connect(url)?,
        })
    }

    /// 列出服务器全部 gRPC 服务名（服务端已排序去重）。
    pub async fn list_services(&self) -> Result<Vec<String>> {
        let resp = self
            .call(MessageRequest::ListServices(String::new()))
            .await?;
        match resp.message_response {
            Some(MessageResponse::ListServicesResponse(services)) => Ok(services
                .service
                .into_iter()
                .filter_map(|s| s.name)
                .collect()),
            Some(MessageResponse::ErrorResponse(err)) => Err(error_response_status(&err)),
            _ => Err(Status::internal("reflection: missing message_response")),
        }
    }

    /// 按文件名查询描述符：返回目标文件 + 全部传递依赖的
    /// FileDescriptorProto 字节（依赖序）。
    pub async fn file_by_filename(&self, filename: &str) -> Result<Vec<Vec<u8>>> {
        let resp = self
            .call(MessageRequest::FileByFilename(filename.to_string()))
            .await?;
        match resp.message_response {
            Some(MessageResponse::FileDescriptorResponse(fdr)) => {
                Ok(fdr.file_descriptor_proto.into_iter().collect())
            }
            Some(MessageResponse::ErrorResponse(err)) => Err(error_response_status(&err)),
            _ => Err(Status::internal("reflection: missing message_response")),
        }
    }

    /// 按符号全名（message/enum/service）查询所属文件描述符闭包。
    pub async fn file_containing_symbol(&self, symbol: &str) -> Result<Vec<Vec<u8>>> {
        let resp = self
            .call(MessageRequest::FileContainingSymbol(symbol.to_string()))
            .await?;
        match resp.message_response {
            Some(MessageResponse::FileDescriptorResponse(fdr)) => {
                Ok(fdr.file_descriptor_proto.into_iter().collect())
            }
            Some(MessageResponse::ErrorResponse(err)) => Err(error_response_status(&err)),
            _ => Err(Status::internal("reflection: missing message_response")),
        }
    }

    async fn call(&self, message_request: MessageRequest) -> Result<ServerReflectionResponse> {
        let request = ServerReflectionRequest {
            host: Some(String::new()),
            message_request: Some(message_request),
        };
        let mut buf = Vec::with_capacity(request.encoded_len());
        request.encode(&mut buf);
        let payload = self
            .channel
            .invoke_unary(REFLECTION_CLIENT_PATHS[0], buf)
            .await?;
        ServerReflectionResponse::decode(&payload)
            .map_err(|e| Status::internal(format!("decode reflection response failed: {e}")))
    }
}

/// ErrorResponse -> Status（error_code 缺失按 UNKNOWN）。
fn error_response_status(err: &ErrorResponse) -> Status {
    Status::new(
        err.error_code.unwrap_or(Status::UNKNOWN as i32) as u32,
        err.error_message.clone().unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LEN 型顶层字段遍历（测试自用）：响应按字段号序编码，
    /// oneof 不一定在首字段，需要按字段号定位。
    fn len_fields(buf: &[u8]) -> Vec<(u32, &[u8])> {
        let mut out = Vec::new();
        let mut rest = buf;
        while !rest.is_empty() {
            let Ok((field, w)) = wire::get_tag(&mut rest) else { break };
            if w != wire::WIRE_LEN {
                break;
            }
            let Ok(payload) = wire::take_ld_bytes(&mut rest) else { break };
            out.push((field, payload));
        }
        out
    }

    /// 多帧粘包：逐帧应答，一帧一响应消息（流式）。
    #[tokio::test]
    async fn framed_payload_answered_per_frame() {
        let mut payload = Vec::new();
        // 帧 1：list_services（field 7 空串）
        wire::write_frame(&mut payload, wire::FLAG_DATA, &[0x3A, 0x00]);
        // 帧 2：file_containing_symbol = "no.such.Symbol"（未知符号）
        let mut req = Vec::new();
        wire::put_tag(&mut req, 4, wire::WIRE_LEN);
        wire::put_ld_bytes(&mut req, b"no.such.Symbol");
        wire::write_frame(&mut payload, wire::FLAG_DATA, &req);

        let GrpcResponse::Stream(mut rx) = handle_payload(payload, MessageCodec::Proto) else {
            panic!("multi-frame payload must be answered as a stream");
        };
        let first = rx.recv().await.expect("first frame response").expect("ok frame");
        // oneof = list_services_response（field 6），且非空（服务表恒非空）
        let (_, list_payload) = len_fields(&first)
            .into_iter()
            .find(|(f, _)| *f == 6)
            .expect("frame 1 must contain list_services_response");
        assert!(!list_payload.is_empty(), "service list must not be empty");
        let second = rx.recv().await.expect("second frame response").expect("ok frame");
        // oneof = error_response（field 7），内含 error_code = 5
        let (_, err_payload) = len_fields(&second)
            .into_iter()
            .find(|(f, _)| *f == 7)
            .expect("frame 2 must contain error_response");
        assert!(err_payload.windows(2).any(|w| w[0] == 0x08 && w[1] == 0x05), "error code must be NOT_FOUND(5)");
        assert!(rx.recv().await.is_none(), "stream must end after all frames");
    }

    /// 裸单消息（合法 protobuf 首字节 >= 0x08）不误判为帧形态。
    #[tokio::test]
    async fn raw_single_message_answered_as_message() {
        // file_by_filename = "health.proto"
        let mut req = Vec::new();
        wire::put_tag(&mut req, 3, wire::WIRE_LEN);
        wire::put_ld_bytes(&mut req, b"health.proto");
        let resp = handle_payload(req, MessageCodec::Proto);
        let GrpcResponse::Message(bytes) = resp else {
            panic!("raw single message must be answered as a single message");
        };
        assert!(bytes.windows(12).any(|w| w == b"health.proto"), "descriptor bytes must contain file name");
    }
}
