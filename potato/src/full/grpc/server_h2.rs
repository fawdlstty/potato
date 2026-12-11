//! 原生 gRPC 与 gRPC-Web 的 HTTP/2 传输层处理。
//!
//! 拦截点在 `handle_h2_request` 入口（`serve_http2` 与 `serve_http2_without_encrypt` 共用）：
//! content-type 是 grpc 家族且路径在注册表内才接管，否则原样回落普通
//! HTTP 管线。响应形态按规范：原生 gRPC 用 h2 trailers 携带 grpc-status；
//! gRPC-Web 在 h2 上同样用 h2 trailers（h1 才用 0x80 尾帧）。

use super::compress::{accepts_gzip, parse_request_encoding, RequestCompression};
use super::context::GrpcContext;
use super::registry::{GrpcDispatchRef, GrpcResponse};
use super::server_common::{
    decode_stream_frame, dispatch_request, encode_message_frame, route_request,
    run_dispatch_streaming, snapshot_headers, status_fields, GrpcKind, GrpcRequestInfo,
};
use super::status::Status;
use super::wire;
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
    // Connect RPC 拦截（原生 gRPC 分支之前）：Connect 家族 content-type 且
    // 路径命中注册表才接管；None = 非 Connect 请求，继续下方原生 gRPC /
    // gRPC-Web 流程
    if let Some(outcome) =
        super::connect::try_handle_h2(&mut req_head, &mut respond, req, client_addr).await
    {
        return outcome.map(|()| H2GrpcOutcome::Handled);
    }
    // gRPC-JSON 转码拦截（POST-only 的 grpc/connect 判定之前；转码可承载
    // 任意方法，路径模板命中即接管，未命中交还下方 gRPC / 普通管线）
    if super::transcode::try_handle_h2(&mut req_head, &mut respond, req, &pipe_ctx, client_addr)
        .await?
    {
        return Ok(H2GrpcOutcome::Handled);
    }
    let Some((info, dispatch)) = route_request(req, true) else {
        return Ok(H2GrpcOutcome::Fallback(Box::new((req_head, respond))));
    };

    // gRPC-Web over h2 的浏览器跨域支持：请求带 Origin 且服务端配置了
    // CORS 时，响应头注入对应头对（原生 gRPC 无 CORS 概念，不注入）。
    // OPTIONS 预检不进本拦截（无 grpc content-type 回落普通管线，由
    // dispatch_once 的 cors_preflight 处理），这里只管实际 POST 响应。
    let cors_headers: Vec<(String, String)> = if info.kind == GrpcKind::Web {
        pipe_ctx.grpc_web_cors_header_pairs(req)
    } else {
        Vec::new()
    };

    // 路径命中但 content-type 后缀不受支持 → INTERNAL
    if info.unsupported_suffix {
        send_trailers_only(
            &mut respond,
            &info,
            &Status::internal("unsupported grpc content-type suffix"),
            &cors_headers,
        )?;
        return Ok(H2GrpcOutcome::Handled);
    }

    // client-streaming 方法：请求体逐帧泵入通道，分发走 dispatch_streaming
    //（响应侧 unary / server-streaming / 错误形态与普通方法完全一致）；
    // 判定按 dotted 规范形态（dispatch 实现统一口径，与 run_dispatch 归一一致）
    if dispatch.is_client_streaming(&super::registry::normalize_dispatch_path(&req.url_path)) {
        let transport = if info.kind == GrpcKind::Web {
            super::context::Transport::GrpcWebH2
        } else {
            super::context::Transport::H2
        };
        let ctx = GrpcContext::new(Some(client_addr), snapshot_headers(req), transport);
        handle_client_streaming_h2(req_head, &mut respond, req, dispatch, info, ctx, &cors_headers)
            .await?;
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
            send_trailers_only(
                &mut respond,
                &info,
                &Status::resource_exhausted("request body too large"),
                &cors_headers,
            )?;
            return Ok(H2GrpcOutcome::Handled);
        }
        Err(_elapsed) => {
            send_trailers_only(
                &mut respond,
                &info,
                &Status::deadline_exceeded("request body read timeout"),
                &cors_headers,
            )?;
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

    // gRPC-Web text 请求体归一为原始帧字节（整帧序列编码主形态 + 逐帧载荷
    // 编码兼容形态，见 normalize_text_body）；归一失败 = 协议层畸形，回
    // trailers-only INTERNAL（此前直接在 base64 文本上按帧解析，规范主形态
    // 必然 malformed）。归一后载荷已是原始字节，二级逐帧解码传 None（与 h1
    // 同构，避免把恰好是合法 base64 的载荷二次解码）。
    let frames_body: Vec<u8>;
    let body_ref: &[u8] = if info.text {
        match super::server_common::normalize_text_body(&body) {
            Some(decoded) => {
                frames_body = decoded;
                &frames_body
            }
            None => {
                send_trailers_only(
                    &mut respond,
                    &info,
                    &Status::internal("malformed grpc-web-text body: not valid base64 frames"),
                    &cors_headers,
                )?;
                return Ok(H2GrpcOutcome::Handled);
            }
        }
    } else {
        &body
    };

    let response =
        dispatch_request(dispatch, &req.url_path, &info, body_ref, request_encoding, ctx, |_| None).await;

    let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
    write_response(&mut respond, &info, response, compress, &cors_headers).await?;
    Ok(H2GrpcOutcome::Handled)
}

fn send_trailers_only(
    respond: &mut h2::server::SendResponse<Bytes>,
    info: &GrpcRequestInfo,
    status: &Status,
    cors_headers: &[(String, String)],
) -> anyhow::Result<()> {
    let (code, message) = status_fields(status);
    let mut builder = http::Response::builder().status(200).header("content-type", info.response_content_type.as_str());
    for (name, value) in cors_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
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

/// client-streaming 请求处理：请求 DATA 帧增量解析、逐帧解码进通道，
/// 后台泵与 dispatch_streaming 并发运行（处理端边收边处理）；响应写出
/// 与 unary / server-streaming 共用 write_response。
///
/// 读取节奏约束：泵任务从启动起的 request_timeout 窗口内读完全部请求
/// 帧（与 unary 全量读路径的 request_timeout 语义一致）；grpc-timeout
/// 在 run_dispatch_streaming 内另行限时。
async fn handle_client_streaming_h2(
    req_head: http::Request<h2::RecvStream>,
    respond: &mut h2::server::SendResponse<Bytes>,
    req: &HttpRequest,
    dispatch: GrpcDispatchRef,
    info: GrpcRequestInfo,
    ctx: GrpcContext,
    cors_headers: &[(String, String)],
) -> anyhow::Result<()> {
    // 不支持的请求压缩声明：直接 trailers-only 错误（与 unary 的
    // extract_request_payload 拒绝行为对齐）
    let request_encoding = parse_request_encoding(req.get_header("grpc-encoding"));
    if let RequestCompression::Unsupported(name) = request_encoding {
        return send_trailers_only(
            respond,
            &info,
            &Status::internal(format!("unsupported grpc-encoding: {name}")),
            cors_headers,
        );
    }
    let header_gzip = matches!(request_encoding, RequestCompression::Gzip);
    let codec = info.codec;
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
    let (tx, rx) = tokio::sync::mpsc::channel::<super::status::Result<Vec<u8>>>(16);

    if info.text {
        // gRPC-Web text：请求体归一为原始帧字节后整批馈送（整帧序列编码
        // 主形态 + 逐帧载荷编码兼容形态，与 unary/h1 同一套 normalize 语义）
        let mut body = req_head.into_body();
        let read_all = async {
            let mut buf = Vec::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.map_err(|_| Status::unavailable("h2 request body read failed"))?;
                let _ = body.flow_control().release_capacity(chunk.len());
                if buf.len() + chunk.len() > max_body_bytes {
                    return Err(Status::resource_exhausted("request body too large"));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok::<Vec<u8>, Status>(buf)
        };
        let raw = match tokio::time::timeout(request_timeout, read_all).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(status)) => {
                return send_trailers_only(respond, &info, &status, cors_headers);
            }
            Err(_elapsed) => {
                return send_trailers_only(
                    respond,
                    &info,
                    &Status::deadline_exceeded("request body read timeout"),
                    cors_headers,
                );
            }
        };
        let decoded = match super::server_common::normalize_text_body(&raw) {
            Some(decoded) => decoded,
            None => {
                return send_trailers_only(
                    respond,
                    &info,
                    &Status::internal("malformed grpc-web-text body: not valid base64 frames"),
                    cors_headers,
                );
            }
        };
        let frames = match wire::parse_frames(&decoded) {
            Ok(frames) => frames,
            Err(e) => {
                return send_trailers_only(
                    respond,
                    &info,
                    &Status::internal(format!("malformed grpc frames: {e}")),
                    cors_headers,
                );
            }
        };
        let payloads: Vec<super::status::Result<Vec<u8>>> = frames
            .iter()
            .filter(|f| f.flag & wire::FLAG_TRAILERS == 0)
            .map(|f| decode_stream_frame(f.flag, f.payload, header_gzip))
            .collect();
        tokio::spawn(async move {
            for item in payloads {
                if tx.send(item).await.is_err() {
                    return;
                }
            }
        });
    } else {
        // 增量泵：DATA 帧按 5B 前缀边界识别，逐帧解码入通道；后台任务
        // 持有请求体（dispatch 侧边收边消费，不阻塞帧到达）
        let deadline = tokio::time::Instant::now() + request_timeout;
        tokio::spawn(async move {
            let mut body = req_head.into_body();
            let mut buf: Vec<u8> = Vec::new();
            let mut total = 0usize;
            let mut failed: Option<Status> = None;
            'read: loop {
                // 先取走缓冲内已完整的帧
                while let Some((flag, frame_total)) = wire::peek_frame_header(&buf) {
                    if buf.len() < frame_total {
                        break;
                    }
                    let payload = buf[wire::FRAME_HEADER_LEN..frame_total].to_vec();
                    buf.drain(..frame_total);
                    // 请求方向不携带状态尾帧（客户端 END_STREAM 即收尾）：
                    // 如出现按规范忽略
                    if flag & wire::FLAG_TRAILERS != 0 {
                        continue;
                    }
                    total += payload.len();
                    if total > max_body_bytes {
                        failed = Some(Status::resource_exhausted("request body too large"));
                        break 'read;
                    }
                    match decode_stream_frame(flag, &payload, header_gzip) {
                        Ok(item) => {
                            if tx.send(Ok(item)).await.is_err() {
                                return;
                            }
                        }
                        Err(status) => {
                            let _ = tx.send(Err(status)).await;
                            return;
                        }
                    }
                }
                let chunk = match tokio::time::timeout_at(deadline, body.data()).await {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(_))) => {
                        failed = Some(Status::unavailable("h2 request stream read failed"));
                        break;
                    }
                    Ok(None) => break,
                    Err(_elapsed) => {
                        failed = Some(Status::deadline_exceeded("request body read timeout"));
                        break;
                    }
                };
                let _ = body.flow_control().release_capacity(chunk.len());
                buf.extend_from_slice(&chunk);
                // 半帧缓冲同样受总量上限约束（恶意巨帧头不进内存放大）
                if buf.len() > max_body_bytes {
                    failed = Some(Status::resource_exhausted("request body too large"));
                    break;
                }
            }
            if let Some(status) = failed {
                let _ = tx.send(Err(status)).await;
            }
        });
    }

    let response = run_dispatch_streaming(dispatch, &req.url_path, ctx, codec, rx).await;
    let compress = accepts_gzip(req.get_header("grpc-accept-encoding"));
    write_response(respond, &info, response, compress, cors_headers).await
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
/// grpc-encoding；cors_headers 为 gRPC-Web over h2 的浏览器跨域头对，
/// 非空时注入）。对端已关闭时返回 None（静默收尾）。
fn send_response_head(
    respond: &mut h2::server::SendResponse<Bytes>,
    info: &GrpcRequestInfo,
    compress: bool,
    cors_headers: &[(String, String)],
) -> anyhow::Result<Option<h2::SendStream<Bytes>>> {
    let mut builder = http::Response::builder().status(200).header("content-type", info.response_content_type.as_str());
    for (name, value) in cors_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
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
    cors_headers: &[(String, String)],
) -> anyhow::Result<()> {
    match response {
        GrpcResponse::Error(status) => send_trailers_only(respond, info, &status, cors_headers),
        GrpcResponse::Message(payload) => {
            let frame = encode_message_frame(info.text, payload, compress);
            let Some(mut stream) = send_response_head(respond, info, compress, cors_headers)? else {
                return Ok(());
            };
            if send_data_all(&mut stream, Bytes::from(frame)).await.is_err() {
                return Ok(());
            }
            let _ = send_status_trailers(&mut stream, &Status::ok_message());
            Ok(())
        }
        GrpcResponse::Stream(mut stream_of) => {
            let Some(mut stream) = send_response_head(respond, info, compress, cors_headers)? else {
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
