//! gRPC 服务端公共部分：content-type 解析、分发执行（解压/超时/编解码
//! 协商）。传输层（h2 / h1）负责各自的帧写出与 trailers 形态。

use super::compress::{gzip_compress, gzip_decompress, percent_encode_message, RequestCompression};
use super::context::GrpcContext;
use super::registry::{grpc_enabled, lookup_dispatch, GrpcDispatchRef, MessageCodec, GrpcResponse};
use super::status::{Result, Status};
use super::wire;
use crate::HttpRequest;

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
) -> Result<Vec<u8>> {
    let frame = frames
        .iter()
        .find(|f| f.flag & wire::FLAG_TRAILERS == 0);
    let Some(frame) = frame else {
        return Err(Status::internal("missing request message frame"));
    };
    if let RequestCompression::Unsupported(name) = request_encoding {
        return Err(Status::internal(format!(
            "unsupported grpc-encoding: {name}"
        )));
    }
    // text 分帧形态（调用方未整体解码时）先整体 base64 解码；整体解码形态
    // （h1）调用方传恒 None 闭包，此处直取已解码载荷
    let owned;
    let raw: &[u8] = if info.text {
        owned = base64_decode(frame.payload).unwrap_or_else(|| frame.payload.to_vec());
        &owned
    } else {
        frame.payload
    };
    // 压缩载荷直接从切片解压，避免中间整拷；未压缩才需要拥有所有权
    let header_gzip = matches!(request_encoding, RequestCompression::Gzip);
    if frame.flag & wire::FLAG_COMPRESSED != 0 || header_gzip {
        gzip_decompress(raw)
    } else {
        Ok(raw.to_vec())
    }
}

/// 全量请求头快照（GrpcContext metadata 形态，保持原始大小写）。
pub(crate) fn snapshot_headers(req: &HttpRequest) -> Vec<(String, String)> {
    req.headers
        .iter()
        .map(|(k, v)| (k.to_str().to_string(), v.as_str().to_string()))
        .collect()
}

/// 解帧后的统一分发：解析消息帧、提取载荷（含压缩/base64）、注入上下文
/// 执行。h1/h2 传输层拿到请求体后一行调用；h1 整体解码形态传恒 None 闭包。
pub(crate) async fn dispatch_request(
    dispatch: GrpcDispatchRef,
    path: &str,
    info: &GrpcRequestInfo,
    body: &[u8],
    request_encoding: RequestCompression,
    ctx: GrpcContext,
    base64_decode_frame: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> GrpcResponse {
    match wire::parse_frames(body) {
        Ok(frames) => {
            match extract_request_payload(&frames, info, request_encoding, base64_decode_frame) {
                Ok(payload) => run_dispatch(dispatch, path, ctx, info.codec, payload).await,
                Err(status) => GrpcResponse::Error(status),
            }
        }
        Err(e) => GrpcResponse::Error(Status::internal(format!("malformed grpc frames: {e}"))),
    }
}

/// grpc-status / grpc-message 状态字段对（h1 尾帧文本与 h2 trailers /
/// trailers-only 共用同一构造规则；message 为空省略）。
pub(crate) fn status_fields(status: &Status) -> (String, Option<String>) {
    (
        status.code.to_string(),
        (!status.message.is_empty()).then(|| percent_encode_message(&status.message)),
    )
}

/// 帧原始字节（压缩标记 + 加帧，不编码；压缩失败回落未压缩）
pub(crate) fn encode_frame_raw(payload: Vec<u8>, compress: bool) -> Vec<u8> {
    let (flag, payload) = if compress && !payload.is_empty() {
        match gzip_compress(&payload) {
            Ok(p) => (wire::FLAG_DATA | wire::FLAG_COMPRESSED, p),
            Err(_) => (wire::FLAG_DATA, payload),
        }
    } else {
        (wire::FLAG_DATA, payload)
    };
    let mut framed = Vec::with_capacity(wire::frame_len(payload.len()));
    wire::write_frame(&mut framed, flag, &payload);
    framed
}

/// 单条消息 -> 线上数据帧字节（压缩 -> 加帧 -> 可选 base64）；
/// 压缩与否以帧标志位（FLAG_COMPRESSED）标记，空消息不压缩
pub(crate) fn encode_message_frame(text: bool, payload: Vec<u8>, compress: bool) -> Vec<u8> {
    let frame = encode_frame_raw(payload, compress);
    if text {
        crate::full::grpc::base64_encode(&frame).into_bytes()
    } else {
        frame
    }
}

/// 执行分发：注入 GrpcContext（task-local）、按 grpc-timeout 限时；
/// path 先归一为 dotted 注册键规范形态（分发实现统一口径）。
pub(crate) async fn run_dispatch(
    dispatch: GrpcDispatchRef,
    path: &str,
    ctx: GrpcContext,
    codec: MessageCodec,
    payload: Vec<u8>,
) -> GrpcResponse {
    let timeout = ctx.grpc_timeout();
    let path = super::registry::normalize_dispatch_path(path);
    let future = dispatch.dispatch(&path, ctx.clone(), codec, payload);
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

/// client-streaming 分发：与 run_dispatch 同一套上下文注入与限时语义，
/// 入参换成原始帧载荷的逐消息通道；path 同样归一为 dotted 规范形态。
pub(crate) async fn run_dispatch_streaming(
    dispatch: GrpcDispatchRef,
    path: &str,
    ctx: GrpcContext,
    codec: MessageCodec,
    requests: tokio::sync::mpsc::Receiver<Result<Vec<u8>>>,
) -> GrpcResponse {
    let timeout = ctx.grpc_timeout();
    let path = super::registry::normalize_dispatch_path(path);
    let future = dispatch.dispatch_streaming(&path, ctx.clone(), codec, requests);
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

/// client-streaming 单帧载荷解码：压缩以帧标志位优先，请求头
/// grpc-encoding: gzip 声明作双保险（与 unary extract 行为一致）。
pub(crate) fn decode_stream_frame(
    flag: u8,
    payload: &[u8],
    header_gzip: bool,
) -> Result<Vec<u8>> {
    if flag & wire::FLAG_COMPRESSED != 0 || header_gzip {
        gzip_decompress(payload)
    } else {
        Ok(payload.to_vec())
    }
}

/// gRPC-Web text（base64）请求体归一为原始帧字节。
///
/// 线上 text 形态存在两种写法（规范主形态在前）：
/// 1. 整帧序列编码（grpc-web-js/浏览器主流）：body 整体 base64，帧边界在
///    解码后才可识别；
/// 2. 逐帧载荷编码（个别代理实现）：帧头是原始字节、各数据帧 payload 单独
///    base64。
///
/// 归一策略：先试整体解码（命中即规范主形态，载荷保持原始字节，不做逐帧
/// 二次解码——避免把「恰好是合法 base64 的载荷」（如 string 字段内容）破坏
/// 掉）；失败则按帧解析、逐帧解码数据帧载荷并重建帧字节（尾帧载荷原样
/// 保留）。两种形态都不成立时返回 None（调用方按 malformed 处理）。
pub(crate) fn normalize_text_body(body: &[u8]) -> Option<Vec<u8>> {
    if let Some(decoded) =
        crate::full::grpc::base64_decode(std::str::from_utf8(body).ok()?)
    {
        return Some(decoded);
    }
    // 逐帧载荷编码形态：按帧解析后重建（解析失败即两种形态都不成立）
    let frames = wire::parse_frames(body).ok()?;
    let mut out = Vec::with_capacity(body.len());
    for frame in frames {
        if frame.flag & wire::FLAG_TRAILERS == 0 {
            let decoded = crate::full::grpc::base64_decode(
                std::str::from_utf8(frame.payload).ok()?,
            )?;
            wire::write_frame(&mut out, frame.flag, &decoded);
        } else {
            // 尾帧（请求方向按规范忽略）原样搬运
            wire::write_frame(&mut out, frame.flag, frame.payload);
        }
    }
    Some(out)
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
