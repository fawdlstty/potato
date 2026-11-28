//! gRPC-Web 的 HTTP/1.1 传输层处理（h1 拦截点）。
//!
//! 请求体已由 h1 管线完整读入 `req.body`；响应一律 HTTP 200 + gRPC-Web
//! 帧 body。unary 全量缓冲（可参与批合并）；服务端流走 chunked 流式，
//! 末尾以 0x80 flag 尾帧携带 grpc-status（h1 形态规范）。原生 gRPC
//! content-type（application/grpc）在 h1 上不是合法 gRPC 请求，回落
//! 普通 HTTP 管线。

use super::compress::{
    accepts_gzip, gzip_compress, parse_request_encoding, percent_encode_message,
};
use super::context::GrpcContext;
use super::registry::GrpcResponse;
use super::server_common::{
    extract_request_payload, response_flow, route_request, run_dispatch, GrpcRequestInfo,
    ResponseFlow,
};
use super::status::Status;
use super::wire;
use crate::{HttpRequest, HttpResponse, HttpResponseBody};

/// h1 请求拦截入口：None = 不是可接管的 gRPC-Web 请求（回落普通管线）。
pub(crate) async fn try_handle_h1(
    pipe_ctx: &crate::server::PipeContext,
    req: &mut HttpRequest,
) -> Option<HttpResponse> {
    let (info, dispatch) = route_request(req, false)?;

    if info.unsupported_suffix {
        return Some(build_response(
            &info,
            ResponseFlow::Failed(Status::internal("unsupported grpc content-type suffix")),
            false,
        ));
    }

    let request_encoding = parse_request_encoding(req.get_header("grpc-encoding"));
    let headers_snapshot: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|(k, v)| (k.to_str().to_string(), v.as_str().to_string()))
        .collect();
    let ctx = GrpcContext::new(
        req.client_addr,
        headers_snapshot,
        super::context::Transport::GrpcWebH1,
    );

    // text 模式请求体为 base64（整帧编码）：先整体解码再按帧解析；
    // 二级 frame.payload 解码仅在 text 分帧形态下需要，这里已整体解码故传 None
    let decoded_body: Vec<u8>;
    let frames_body: &[u8] = if info.text {
        decoded_body =
            crate::full::grpc::base64_decode(std::str::from_utf8(req.body.as_slice()).ok()?)
                .unwrap_or_default();
        &decoded_body
    } else {
        req.body.as_slice()
    };
    let response = match wire::parse_frames(frames_body) {
        Ok(frames) => match extract_request_payload(&frames, &info, request_encoding, |_| None) {
            Ok(payload) => run_dispatch(dispatch, &req.url_path, ctx, info.codec, payload).await,
            Err(status) => GrpcResponse::Error(status),
        },
        Err(e) => GrpcResponse::Error(Status::internal(format!("malformed grpc frames: {e}"))),
    };

    // 压缩协商仅对全量缓冲响应启用（流式 chunked 响应保持 identity，
    // 浏览器端 grpc-web 默认按帧协商，不承诺压缩）
    let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
    let mut res = build_response(&info, response_flow(response), compress);
    // gRPC-Web 浏览器接入：复用现有 use_cors（OPTIONS 预检走普通管线，
    // 实际 POST 响应在这里补 CORS 头）
    pipe_ctx.apply_cors_headers(&mut res, req);
    Some(res)
}

/// 单条消息 -> 线上数据帧字节（压缩 -> 加帧 -> 可选 base64）；
/// 压缩与否以帧标志位（FLAG_COMPRESSED）标记，空消息不压缩
fn encode_message_frame_owned(text: bool, payload: Vec<u8>, compress: bool) -> Vec<u8> {
    let frame = encode_frame_raw(payload, compress);
    if text {
        crate::full::grpc::base64_encode(&frame).into_bytes()
    } else {
        frame
    }
}

/// 帧原始字节（压缩标记 + 加帧，不编码）
fn encode_frame_raw(payload: Vec<u8>, compress: bool) -> Vec<u8> {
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

/// h1 尾帧（0x80 flag + `grpc-status: ...\r\n` 文本载荷）
fn trailer_frame(status: &Status, text: bool) -> Vec<u8> {
    let frame = trailer_frame_raw(status);
    if text {
        crate::full::grpc::base64_encode(&frame).into_bytes()
    } else {
        frame
    }
}

fn trailer_frame_raw(status: &Status) -> Vec<u8> {
    let mut payload = format!("grpc-status: {}\r\n", status.code).into_bytes();
    if !status.message.is_empty() {
        payload.extend_from_slice(
            format!("grpc-message: {}\r\n", percent_encode_message(&status.message)).as_bytes(),
        );
    }
    let mut frame = Vec::with_capacity(wire::frame_len(payload.len()));
    wire::write_frame(&mut frame, wire::FLAG_TRAILERS, &payload);
    frame
}

fn build_response(info: &GrpcRequestInfo, flow: ResponseFlow, compress: bool) -> HttpResponse {
    match flow {
        ResponseFlow::Failed(status) => {
            let mut res = HttpResponse::new();
            res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
            res.http_code = 200;
            res.add_header("Content-Type".into(), info.response_content_type.clone().into());
            res.body = HttpResponseBody::Data(trailer_frame(&status, info.text));
            res
        }
        ResponseFlow::Unary(payload) => {
            let mut res = HttpResponse::new();
            res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
            res.http_code = 200;
            res.add_header("Content-Type".into(), info.response_content_type.clone().into());
            // text 模式：data+trailer 整帧序列整体 base64 一次（帧间 padding
            // 会破坏整体解码），与请求侧整体解码对称；流式分支保持逐帧编码
            let mut body = encode_frame_raw(payload, compress);
            body.extend_from_slice(&trailer_frame_raw(&Status::ok_message()));
            res.body = if info.text {
                HttpResponseBody::Data(crate::full::grpc::base64_encode(&body).into_bytes())
            } else {
                HttpResponseBody::Data(body)
            };
            res
        }
        ResponseFlow::Streaming(mut stream_of) => {
            let mut res = HttpResponse::new();
            res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
            res.http_code = 200;
            res.add_header("Content-Type".into(), info.response_content_type.clone().into());
            let text = info.text;
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            tokio::spawn(async move {
                let mut final_status = Status::ok_message();
                loop {
                    match super::streaming::next_item(stream_of.as_mut()).await {
                        Some(Ok(payload)) => {
                            if tx
                                .send(encode_message_frame_owned(text, payload, compress))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Some(Err(status)) => {
                            final_status = status;
                            break;
                        }
                        None => break,
                    }
                }
                let _ = tx.send(trailer_frame(&final_status, text)).await;
            });
            res.body = HttpResponseBody::Stream(rx);
            res
        }
    }
}
