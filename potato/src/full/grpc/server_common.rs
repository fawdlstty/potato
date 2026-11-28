//! gRPC 服务端公共部分：content-type 解析、分发执行（解压/超时/编解码
//! 协商）。传输层（h2 / h1）负责各自的帧写出与 trailers 形态。

use super::compress::{gzip_decompress, RequestCompression};
use super::context::GrpcContext;
use super::registry::{grpc_enabled, lookup_dispatch, GrpcDispatchRef, MessageCodec, GrpcResponse};
use super::status::Status;
use super::wire;
use crate::HttpRequest;
use std::pin::Pin;

/// 一次请求识别出的 gRPC 形态
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrpcRequestInfo {
    /// 原生 gRPC（仅 h2）或 gRPC-Web
    pub kind: GrpcKind,
    pub codec: MessageCodec,
    /// gRPC-Web `+text`：帧 payload 整体 base64
    pub text: bool,
    /// 响应 content-type（镜像请求，去掉参数段）
    pub response_content_type: String,
    /// 后缀不被支持（+proto/+json 之外）——路径命中后回 INTERNAL
    pub unsupported_suffix: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrpcKind {
    Native,
    Web,
}

/// 解析请求 content-type；非 `application/grpc*` 家族返回 None。
/// 识别规则（剥离 `application/grpc` 前缀后的后缀段）：
/// - ``（裸）/`+proto` → 原生 gRPC proto（仅 h2）
/// - `+json` → JSON 编解码
/// - `-web` / `-web+proto` / `-web+json` → gRPC-Web
/// - `-text` / `-text+proto` / `-text+json` / `-web-text...` → gRPC-Web
///   +text（帧整体 base64）
/// - 其余 `-foo` → 非 gRPC 家族（None）；其余 `+foo` → grpc 家族但
///   后缀不支持（路径命中后回 INTERNAL）
pub(crate) fn parse_grpc_content_type(content_type: &str) -> Option<GrpcRequestInfo> {
    let base = content_type.split(';').next().unwrap_or("").trim();
    let mut rest = base.strip_prefix("application/grpc")?;
    let mut kind = GrpcKind::Native;
    let mut text = false;
    // `-web` / `-text` 修饰段（grpc-web-text 实际形态为 `-web-text`）
    loop {
        if let Some(r) = rest.strip_prefix("-web") {
            kind = GrpcKind::Web;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("-text") {
            kind = GrpcKind::Web;
            text = true;
            rest = r;
        } else {
            break;
        }
    }
    let (codec, unsupported_suffix) = if rest.is_empty() {
        (MessageCodec::Proto, false)
    } else {
        match rest.strip_prefix('+')? {
            "proto" => (MessageCodec::Proto, false),
            "json" => (MessageCodec::Json, false),
            _ => (MessageCodec::Proto, true),
        }
    };
    Some(GrpcRequestInfo {
        kind,
        codec,
        text,
        response_content_type: base.to_string(),
        unsupported_suffix,
    })
}

/// 是否为 gRPC 家族 content-type（拦截点的前缀判定）
pub(crate) fn is_grpc_content_type(content_type: &str) -> bool {
    parse_grpc_content_type(content_type).is_some()
}

/// 请求识别 + 路径表查找；未命中返回 None（调用方回落普通 HTTP 管线）。
/// `allow_native`：h2 传输传 true（原生 gRPC 与 gRPC-Web 都接受）；
/// h1 传输传 false（原生 gRPC 仅限 h2，content-type application/grpc
/// 在 h1 上不算 gRPC 请求，回落普通管线）。
pub(crate) fn route_request(
    req: &HttpRequest,
    allow_native: bool,
) -> Option<(GrpcRequestInfo, GrpcDispatchRef)> {
    if !grpc_enabled() {
        return None;
    }
    let content_type = req.get_header("content-type")?;
    let info = parse_grpc_content_type(content_type)?;
    if info.kind == GrpcKind::Native && !allow_native {
        return None;
    }
    let dispatch = lookup_dispatch(&req.url_path)?;
    Some((info, dispatch))
}

/// 从消息帧集合提取请求载荷：首个 data 帧，按需 base64/gzip 解码；
/// 压缩判定以帧标志位（FLAG_COMPRESSED）优先，其次请求头 grpc-encoding 声明。
pub(crate) fn extract_request_payload<'a>(
    frames: &'a [wire::FrameView<'a>],
    info: &GrpcRequestInfo,
    request_encoding: RequestCompression,
    base64_decode: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, Status> {
    let frame = frames
        .iter()
        .find(|f| f.flag & wire::FLAG_TRAILERS == 0);
    let Some(frame) = frame else {
        return Err(Status::internal("missing request message frame"));
    };
    let mut payload: Vec<u8>;
    if info.text {
        // text 分帧形态（调用方未整体解码时）由 base64_decode 闭包解；
        // 整体解码形态（h1）调用方传恒 None 闭包，此处直取已解码载荷
        payload = base64_decode(frame.payload).unwrap_or_else(|| frame.payload.to_vec());
    } else {
        payload = frame.payload.to_vec();
    }
    if let RequestCompression::Unsupported(name) = request_encoding {
        return Err(Status::internal(format!(
            "unsupported grpc-encoding: {name}"
        )));
    }
    let header_gzip = matches!(request_encoding, RequestCompression::Gzip);
    if frame.flag & wire::FLAG_COMPRESSED != 0 || header_gzip {
        payload = gzip_decompress(&payload)?;
    }
    Ok(payload)
}

/// 传输层通用：把 [`GrpcResponse`] 统一成「逐消息 Result 流 + 最终
/// 状态」便于两侧共享写出循环。
pub(crate) enum ResponseFlow {
    /// 已编码的单消息（unary 成功）
    Unary(Vec<u8>),
    /// 服务端流
    Streaming(Pin<Box<dyn futures_core::Stream<Item = Result<Vec<u8>, Status>> + Send>>),
    /// 直接错误（无消息）
    Failed(Status),
}

pub(crate) fn response_flow(response: GrpcResponse) -> ResponseFlow {
    match response {
        GrpcResponse::Message(payload) => ResponseFlow::Unary(payload),
        GrpcResponse::Stream(stream) => ResponseFlow::Streaming(stream),
        GrpcResponse::Error(status) => ResponseFlow::Failed(status),
    }
}

/// 执行分发：注入 GrpcContext（task-local）、按 grpc-timeout 限时。
pub(crate) async fn run_dispatch(
    dispatch: GrpcDispatchRef,
    path: &str,
    ctx: GrpcContext,
    codec: MessageCodec,
    payload: Vec<u8>,
) -> GrpcResponse {
    let timeout = ctx.grpc_timeout();
    let future = dispatch.dispatch(path, ctx.clone(), codec, payload);
    let scoped = super::context::run_with_context(ctx, future);
    match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, scoped).await {
            Ok(response) => response,
            Err(_elapsed) => GrpcResponse::Error(Status::deadline_exceeded(
                "grpc-timeout exceeded before response completed",
            )),
        },
        None => scoped.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_parsing() {
        let native_proto = parse_grpc_content_type("application/grpc").unwrap();
        assert_eq!(native_proto.kind, GrpcKind::Native);
        assert_eq!(native_proto.codec, MessageCodec::Proto);
        assert!(!native_proto.text);

        let native_json = parse_grpc_content_type("application/grpc+json; charset=utf-8").unwrap();
        assert_eq!(native_json.kind, GrpcKind::Native);
        assert_eq!(native_json.codec, MessageCodec::Json);

        let web_proto = parse_grpc_content_type("application/grpc-web+proto").unwrap();
        assert_eq!(web_proto.kind, GrpcKind::Web);
        assert_eq!(web_proto.codec, MessageCodec::Proto);

        let web_bare = parse_grpc_content_type("application/grpc-web").unwrap();
        assert_eq!(web_bare.kind, GrpcKind::Web);

        let web_text = parse_grpc_content_type("application/grpc-web-text").unwrap();
        assert_eq!(web_text.kind, GrpcKind::Web);
        assert!(web_text.text);
        assert_eq!(web_text.codec, MessageCodec::Proto);

        let web_text_json = parse_grpc_content_type("application/grpc-web-text+json").unwrap();
        assert!(web_text_json.text);
        assert_eq!(web_text_json.codec, MessageCodec::Json);

        // 不支持的后缀：仍是 grpc 家族（路径命中后 INTERNAL）
        let weird = parse_grpc_content_type("application/grpc+thrift").unwrap();
        assert!(weird.unsupported_suffix);
        let weird_web = parse_grpc_content_type("application/grpc-web+msgpack").unwrap();
        assert!(weird_web.unsupported_suffix);

        // 非 gRPC 家族
        assert!(parse_grpc_content_type("application/json").is_none());
        assert!(parse_grpc_content_type("application/grpc-other").is_none());
        assert!(parse_grpc_content_type("application/grpcfake").is_none());
        assert!(parse_grpc_content_type("text/plain").is_none());

        assert!(is_grpc_content_type("application/grpc-web+proto"));
        assert!(!is_grpc_content_type("application/json"));
    }

    #[test]
    fn extract_request_payload_forms() {
        use wire::{parse_frames, write_frame, FLAG_DATA};
        let mut body = Vec::new();
        write_frame(&mut body, FLAG_DATA, b"payload");
        let frames = parse_frames(&body).unwrap();
        let info = parse_grpc_content_type("application/grpc").unwrap();
        let payload = extract_request_payload(&frames, &info, RequestCompression::Identity, |_| None).unwrap();
        assert_eq!(payload, b"payload");

        // gzip 请求载荷
        let compressed = super::super::compress::gzip_compress(b"abcabcabc").unwrap();
        let mut body = Vec::new();
        write_frame(&mut body, FLAG_DATA, &compressed);
        let frames = parse_frames(&body).unwrap();
        let payload = extract_request_payload(&frames, &info, RequestCompression::Gzip, |_| None).unwrap();
        assert_eq!(payload, b"abcabcabc");

        // 不支持的编码
        assert!(extract_request_payload(
            &frames,
            &info,
            RequestCompression::Unsupported("snappy".into()),
            |_| None
        )
        .is_err());

        // 缺消息帧
        let empty = parse_frames(&[]).unwrap();
        assert!(extract_request_payload(&empty, &info, RequestCompression::Identity, |_| None).is_err());
    }
}
