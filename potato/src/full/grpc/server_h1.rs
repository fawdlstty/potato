//! gRPC-Web 的 HTTP/1.1 传输层处理（h1 拦截点）。
//!
//! 请求体已由 h1 管线完整读入 `req.body`；响应一律 HTTP 200 + gRPC-Web
//! 帧 body。unary 全量缓冲（可参与批合并）；服务端流走 chunked 流式，
//! 末尾以 0x80 flag 尾帧携带 grpc-status（h1 形态规范）。原生 gRPC
//! content-type（application/grpc）在 h1 上不是合法 gRPC 请求，回落
//! 普通 HTTP 管线。

use super::compress::{accepts_gzip, parse_request_encoding, RequestCompression};
use super::context::GrpcContext;
use super::registry::GrpcResponse;
use super::server_common::{
    decode_stream_frame, dispatch_request, encode_frame_raw, encode_message_frame, route_request,
    run_dispatch_streaming, snapshot_headers, status_fields, GrpcRequestInfo,
};
use super::status::{Result, Status};
use super::wire;
use crate::{HttpRequest, HttpResponse, HttpResponseBody};

/// h1 请求拦截入口：None = 不是可接管的 gRPC-Web 请求（回落普通管线）。
pub(crate) async fn try_handle_h1(
    pipe_ctx: &crate::server::PipeContext,
    req: &mut HttpRequest,
) -> Option<HttpResponse> {
    // gRPC-JSON 转码拦截（最前置）：google.api.http 模板命中即接管（任意
    // HTTP 方法 / content-type）；未命中交还 gRPC-Web / Connect / 普通管线
    if let Some(res) = super::transcode::try_handle_h1(pipe_ctx, req).await {
        return Some(res);
    }
    // Connect RPC 拦截（gRPC-Web 判定之前）：Connect 家族 content-type 且
    // 路径命中注册表才接管；application/grpc 家族不归 Connect，继续走下方
    // gRPC-Web / 回落流程
    if let Some(res) = super::connect::try_handle_h1(pipe_ctx, req).await {
        return Some(res);
    }
    let (info, dispatch) = route_request(req, false)?;

    if info.unsupported_suffix {
        return Some(build_response(
            &info,
            GrpcResponse::Error(Status::internal("unsupported grpc content-type suffix")),
            false,
        ));
    }

    let request_encoding = parse_request_encoding(req.get_header("grpc-encoding"));
    let ctx = GrpcContext::new(
        req.client_addr,
        snapshot_headers(req),
        super::context::Transport::GrpcWebH1,
    );

    // text 模式请求体归一为原始帧字节（整帧序列编码主形态 + 逐帧载荷编码
    // 兼容形态，见 normalize_text_body）；归一失败 = 协议层畸形，回 INTERNAL
    // 而非回落普通管线（路径已命中注册表，回落只会变成莫名 404）
    let decoded_body: Vec<u8>;
    let frames_body: &[u8] = if info.text {
        match super::server_common::normalize_text_body(req.body.as_slice()) {
            Some(decoded) => {
                decoded_body = decoded;
                &decoded_body
            }
            None => {
                return Some(build_response(
                    &info,
                    GrpcResponse::Error(Status::internal(
                        "malformed grpc-web-text body: not valid base64 frames",
                    )),
                    false,
                ));
            }
        }
    } else {
        req.body.as_slice()
    };

    // client-streaming 方法（h1 请求体已全量缓冲）：全部请求帧一次性
    // 馈送通道，dispatch_streaming 与馈送任务并发；响应写出共用 build_response；
    // 判定按 dotted 规范形态（dispatch 实现统一口径，与 run_dispatch 归一一致）
    if dispatch.is_client_streaming(&super::registry::normalize_dispatch_path(&req.url_path)) {
        if let RequestCompression::Unsupported(name) = request_encoding {
            return Some(build_response(
                &info,
                GrpcResponse::Error(Status::internal(format!(
                    "unsupported grpc-encoding: {name}"
                ))),
                false,
            ));
        }
        let header_gzip = matches!(request_encoding, RequestCompression::Gzip);
        let payloads: Vec<Result<Vec<u8>>> = match wire::parse_frames(frames_body) {
            Ok(frames) => frames
                .iter()
                .filter(|f| f.flag & wire::FLAG_TRAILERS == 0)
                .map(|f| decode_stream_frame(f.flag, f.payload, header_gzip))
                .collect(),
            Err(e) => {
                return Some(build_response(
                    &info,
                    GrpcResponse::Error(Status::internal(format!(
                        "malformed grpc frames: {e}"
                    ))),
                    false,
                ));
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            for item in payloads {
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        });
        let response =
            run_dispatch_streaming(dispatch, &req.url_path, ctx, info.codec, rx).await;
        let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
        let mut res = build_response(&info, response, compress);
        pipe_ctx.apply_cors_headers(&mut res, req);
        return Some(res);
    }

    let response =
        dispatch_request(dispatch, &req.url_path, &info, frames_body, request_encoding, ctx, |_| None)
            .await;

    // 压缩协商仅对全量缓冲响应启用（流式 chunked 响应保持 identity，
    // 浏览器端 grpc-web 默认按帧协商，不承诺压缩）
    let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
    let mut res = build_response(&info, response, compress);
    // gRPC-Web 浏览器接入：复用现有 use_cors（OPTIONS 预检走普通管线，
    // 实际 POST 响应在这里补 CORS 头）
    pipe_ctx.apply_cors_headers(&mut res, req);
    Some(res)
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

/// h1 状态尾帧原始字节（gRPC-Web 客户端请求侧复用同一构造规则）
pub(crate) fn trailer_frame_raw(status: &Status) -> Vec<u8> {
    let (code, message) = status_fields(status);
    let mut payload = format!("grpc-status: {code}\r\n").into_bytes();
    if let Some(message) = message {
        payload.extend_from_slice(format!("grpc-message: {message}\r\n").as_bytes());
    }
    let mut frame = Vec::with_capacity(wire::frame_len(payload.len()));
    wire::write_frame(&mut frame, wire::FLAG_TRAILERS, &payload);
    frame
}

/// HTTP 200 + 响应 content-type 的基础响应（三个分支共用）
fn base_response(info: &GrpcRequestInfo) -> HttpResponse {
    let mut res = HttpResponse::new();
    res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
    res.http_code = 200;
    res.add_header("Content-Type".into(), info.response_content_type.clone().into());
    res
}

fn build_response(info: &GrpcRequestInfo, response: GrpcResponse, compress: bool) -> HttpResponse {
    match response {
        GrpcResponse::Error(status) => {
            let mut res = base_response(info);
            res.body = HttpResponseBody::Data(trailer_frame(&status, info.text));
            res
        }
        GrpcResponse::Message(payload) => {
            let mut res = base_response(info);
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
        GrpcResponse::Stream(mut stream_of) => {
            let mut res = base_response(info);
            let text = info.text;
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            tokio::spawn(async move {
                let mut final_status = Status::ok_message();
                loop {
                    match stream_of.recv().await {
                        Some(Ok(payload)) => {
                            if tx
                                .send(encode_message_frame(text, payload, compress))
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
