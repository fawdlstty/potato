//! 原生 gRPC 与 gRPC-Web 的 HTTP/2 传输层处理。
//!
//! 拦截点在 `handle_h2_request` 入口（`serve_http2` 与 `serve_http2_without_encrypt` 共用）：
//! content-type 是 grpc 家族且路径在注册表内才接管，否则原样回落普通
//! HTTP 管线。响应形态按规范：原生 gRPC 用 h2 trailers 携带 grpc-status；
//! gRPC-Web 在 h2 上同样用 h2 trailers（h1 才用 0x80 尾帧）。

use super::compress::{accepts_gzip, parse_request_encoding};
use super::context::GrpcContext;
use super::registry::GrpcResponse;
use super::server_common::{
    dispatch_request, encode_message_frame, route_request, snapshot_headers, status_fields,
    GrpcKind, GrpcRequestInfo,
};
use super::status::Status;
use crate::HttpRequest;
use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::server::PipeContext;

/// h2 拦截结果：接管完成，或不是可接管的 gRPC 请求（把请求交还调用方
/// 回落普通 HTTP 管线）。
pub(crate) enum H2GrpcOutcome {
    Handled,
    Fallback(Box<(http::Request<h2::RecvStream>, h2::server::SendResponse<Bytes>)>),
}

/// h2 请求拦截入口。返回 `Handled` 表示已按 gRPC 处理（含错误响应）；
/// `Fallback` 携还原请求头与响应句柄（未消费任何 body 数据）。
pub(crate) async fn try_handle_h2(
    mut req_head: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    req: &mut HttpRequest,
    pipe_ctx: Arc<PipeContext>,
    client_addr: SocketAddr,
) -> anyhow::Result<H2GrpcOutcome> {
    let _ = &pipe_ctx; // CORS 不适用于 h2 gRPC 响应；参数保留对齐拦截点签名
    // Connect RPC 拦截（原生 gRPC 分支之前）：Connect 家族 content-type 且
    // 路径命中注册表才接管；None = 非 Connect 请求，继续下方原生 gRPC /
    // gRPC-Web 流程
    if let Some(outcome) =
        super::connect::try_handle_h2(&mut req_head, &mut respond, req, client_addr).await
    {
        return outcome.map(|()| H2GrpcOutcome::Handled);
    }
    let Some((info, dispatch)) = route_request(req, true) else {
        return Ok(H2GrpcOutcome::Fallback(Box::new((req_head, respond))));
    };

    // 路径命中但 content-type 后缀不受支持 → INTERNAL
    if info.unsupported_suffix {
        send_trailers_only(&mut respond, &info, &Status::internal("unsupported grpc content-type suffix"))?;
        return Ok(H2GrpcOutcome::Handled);
    }

    // 请求体读取（沿用 h2 路径的 body 上限与请求超时约束）
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
    let read_body = async {
        let mut body = Vec::new();
        while let Some(chunk) = req_head.body_mut().data().await {
            let chunk = chunk?;
            let _ = req_head.body_mut().flow_control().release_capacity(chunk.len());
            if body.len() + chunk.len() > max_body_bytes {
                return Err(anyhow::anyhow!("request body too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok::<Vec<u8>, anyhow::Error>(body)
    };
    let body = match tokio::time::timeout(request_timeout, read_body).await {
        Ok(Ok(body)) => body,
        Ok(Err(_too_large)) => {
            send_trailers_only(&mut respond, &info, &Status::resource_exhausted("request body too large"))?;
            return Ok(H2GrpcOutcome::Handled);
        }
        Err(_elapsed) => {
            send_trailers_only(&mut respond, &info, &Status::deadline_exceeded("request body read timeout"))?;
            return Ok(H2GrpcOutcome::Handled);
        }
    };

    let request_encoding = parse_request_encoding(req.get_header("grpc-encoding"));
    let transport = if info.kind == GrpcKind::Web {
        super::context::Transport::GrpcWebH2
    } else {
        super::context::Transport::H2
    };
    let ctx = GrpcContext::new(Some(client_addr), snapshot_headers(req), transport);

    let decode_b64 = |payload: &[u8]| -> Option<Vec<u8>> {
        crate::full::grpc::base64_decode(std::str::from_utf8(payload).ok()?)
    };

    let response =
        dispatch_request(dispatch, &req.url_path, &info, &body, request_encoding, ctx, decode_b64).await;

    let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
    write_response(&mut respond, &info, response, compress).await?;
    Ok(H2GrpcOutcome::Handled)
}

fn send_trailers_only(
    respond: &mut h2::server::SendResponse<Bytes>,
    info: &GrpcRequestInfo,
    status: &Status,
) -> anyhow::Result<()> {
    let (code, message) = status_fields(status);
    let mut builder = http::Response::builder().status(200).header("content-type", info.response_content_type.as_str());
    builder = builder.header("grpc-status", code);
    if let Some(message) = message {
        builder = builder.header("grpc-message", message);
    }
    let response = builder
        .body(())
        .map_err(|e| anyhow::anyhow!("failed to build grpc response: {e}"))?;
    let _ = respond.send_response(response, true);
    Ok(())
}

/// 带容量等待的数据发送（h2 流控窗口耗尽时等待 WINDOW_UPDATE）；
/// pub(crate) 供 Connect streaming 响应（connect.rs）复用
pub(crate) async fn send_data_all(
    stream: &mut h2::SendStream<Bytes>,
    mut data: Bytes,
) -> Result<(), h2::Error> {
    while !data.is_empty() {
        if stream.capacity() == 0 {
            stream.reserve_capacity(data.len());
            loop {
                match std::future::poll_fn(|cx| stream.poll_capacity(cx)).await {
                    Some(Ok(n)) if n > 0 => break,
                    Some(Ok(_)) => continue,
                    // 流已不存在：静默收尾
                    Some(Err(_)) | None => return Ok(()),
                }
            }
        }
        let cap = stream.capacity().max(1);
        let chunk = data.split_to(cap.min(data.len()));
        stream.send_data(chunk, false)?;
    }
    Ok(())
}

/// 构建并发送响应头（Unary 与 Streaming 共用；compress 时声明
/// grpc-encoding）。对端已关闭时返回 None（静默收尾）。
fn send_response_head(
    respond: &mut h2::server::SendResponse<Bytes>,
    info: &GrpcRequestInfo,
    compress: bool,
) -> anyhow::Result<Option<h2::SendStream<Bytes>>> {
    let mut builder = http::Response::builder().status(200).header("content-type", info.response_content_type.as_str());
    if compress {
        builder = builder.header("grpc-encoding", "gzip");
    }
    let response = builder
        .body(())
        .map_err(|e| anyhow::anyhow!("failed to build grpc response: {e}"))?;
    Ok(respond.send_response(response, false).ok())
}

async fn write_response(
    respond: &mut h2::server::SendResponse<Bytes>,
    info: &GrpcRequestInfo,
    response: GrpcResponse,
    compress: bool,
) -> anyhow::Result<()> {
    match response {
        GrpcResponse::Error(status) => send_trailers_only(respond, info, &status),
        GrpcResponse::Message(payload) => {
            let frame = encode_message_frame(info.text, payload, compress);
            let Some(mut stream) = send_response_head(respond, info, compress)? else {
                return Ok(());
            };
            if send_data_all(&mut stream, Bytes::from(frame)).await.is_err() {
                return Ok(());
            }
            let _ = send_status_trailers(&mut stream, &Status::ok_message());
            Ok(())
        }
        GrpcResponse::Stream(mut stream_of) => {
            let Some(mut stream) = send_response_head(respond, info, compress)? else {
                return Ok(());
            };
            let mut final_status = Status::ok_message();
            loop {
                match stream_of.recv().await {
                    Some(Ok(payload)) => {
                        let frame = encode_message_frame(info.text, payload, compress);
                        if send_data_all(&mut stream, Bytes::from(frame)).await.is_err() {
                            return Ok(());
                        }
                    }
                    Some(Err(status)) => {
                        final_status = status;
                        break;
                    }
                    None => break,
                }
            }
            let _ = send_status_trailers(&mut stream, &final_status);
            Ok(())
        }
    }
}

fn send_status_trailers(
    stream: &mut h2::SendStream<Bytes>,
    status: &Status,
) -> Result<(), h2::Error> {
    let (code, message) = status_fields(status);
    let mut trailers = http::HeaderMap::new();
    if let Ok(v) = http::HeaderValue::from_str(&code) {
        trailers.insert("grpc-status", v);
    }
    if let Some(message) = message {
        if let Ok(v) = http::HeaderValue::from_str(&message) {
            trailers.insert("grpc-message", v);
        }
    }
    if trailers.is_empty() {
        stream.send_data(Bytes::new(), true)
    } else {
        stream.send_trailers(trailers)
    }
}
