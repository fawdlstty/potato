//! Connect RPC 协议支持（Buf Connect，feature = "grpc"）。
//!
//! 与原生 gRPC / gRPC-Web 共用同一注册表与生成编解码（[`GrpcDispatch`] 按
//! [`MessageCodec`] 吃打散前消息字节、吐已编码载荷），差异只在 HTTP 形态：
//!
//! - unary（`application/proto` / `application/json`）：请求 body 即打散前
//!   消息的编码字节（无 envelope），响应 body 即响应消息编码字节，HTTP 200；
//!   错误经 HTTP 状态码 + Connect error JSON `{"code":..,"message":..}`
//!   表达（proto 与 json 均为 JSON 错误体）。
//! - streaming（`application/connect+proto` / `application/connect+json`）：
//!   请求 body 为恰好一条 5 字节 envelope（1B flags + 4B BE 长度，bit0 =
//!   gzip）包裹的消息；响应恒 HTTP 200，body 为 envelope 序列 + 末帧
//!   EndStreamResponse（flag bit1、恒 JSON：成功 `{}`，失败
//!   `{"error":{"code":..,"message":..}}`）。
//!
//! 简化边界：connect-text（base64 帧形态）不实现；`grpc-` 头族与
//! `connect-timeout-ms` 在 Connect 请求上忽略（metadata 走标准 HTTP 头直
//! 通）；GET unary 不实现，只认 POST；响应侧压缩恒关闭（identity），请求
//! 侧按 flags bit0 支持 gzip 解压。
//!
//! 分发条件：POST + 四种 content-type 之一 + 路径在 gRPC 注册表内，三者
//! 同时成立才接管；任一不成立一律回落普通 HTTP 管线（application/grpc
//! 家族仍由原生 gRPC 拦截优先处理，本模块不抢）。

use super::compress::gzip_decompress;
use super::context::{GrpcContext, Transport};
use super::registry::{grpc_enabled, lookup_dispatch, GrpcDispatchRef, GrpcResponse, MessageCodec};
use super::server_common::{run_dispatch, snapshot_headers};
use super::status::{Result, Status};
use super::streaming::Streaming;
use super::wire;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use bytes::Bytes;
use std::net::SocketAddr;

/// Connect streaming 末帧标志（bit1 = EndStreamResponse；bit0 = 压缩标记
/// 仅用于消息帧，末帧恒不压缩）
const FLAG_END_STREAM: u8 = 0x02;

/// 一次 Connect 请求识别出的形态。
#[derive(Debug, Clone)]
struct ConnectInfo {
    /// unary（application/proto|json）或 streaming（application/connect+*）
    protocol: ConnectProtocol,
    codec: MessageCodec,
    /// 响应 content-type（回显请求主值，小写规范化，去参数段）
    response_content_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectProtocol {
    Unary,
    Streaming,
}

/// 解析 Connect 四种 content-type；非 Connect 家族返回 None。
fn parse_connect_content_type(content_type: &str) -> Option<ConnectInfo> {
    let base = content_type.split(';').next().unwrap_or("").trim();
    let lower = base.to_ascii_lowercase();
    let (protocol, codec) = match lower.as_str() {
        "application/proto" => (ConnectProtocol::Unary, MessageCodec::Proto),
        "application/json" => (ConnectProtocol::Unary, MessageCodec::Json),
        "application/connect+proto" => (ConnectProtocol::Streaming, MessageCodec::Proto),
        "application/connect+json" => (ConnectProtocol::Streaming, MessageCodec::Json),
        _ => return None,
    };
    Some(ConnectInfo { protocol, codec, response_content_type: lower })
}

/// 是否为 Connect 家族 content-type（h2 拦截点门判定用）。
pub(crate) fn is_connect_content_type(content_type: &str) -> bool {
    parse_connect_content_type(content_type).is_some()
}

/// Connect 请求识别 + 注册表查找：POST、四种 content-type、路径命中三条件
/// 同时成立才接管；任一不成立返回 None（调用方回落普通 HTTP 管线）。
fn route_connect(req: &HttpRequest) -> Option<(ConnectInfo, GrpcDispatchRef)> {
    if !grpc_enabled() || req.method != HttpMethod::POST {
        return None;
    }
    let info = parse_connect_content_type(req.get_header("content-type")?)?;
    let dispatch = lookup_dispatch(&req.url_path)?;
    Some((info, dispatch))
}

/// gRPC 状态码 → Connect 规范 snake_case 错误码名（EndStreamResponse 与
/// unary 错误体共用；未知码回落 unknown）。pub(crate)：转码 REST 错误体
/// 复用同一码名表。
pub(crate) fn connect_code_name(code: u32) -> &'static str {
    match code {
        Status::OK => "ok",
        Status::CANCELLED => "canceled",
        Status::UNKNOWN => "unknown",
        Status::INVALID_ARGUMENT => "invalid_argument",
        Status::DEADLINE_EXCEEDED => "deadline_exceeded",
        Status::NOT_FOUND => "not_found",
        Status::ALREADY_EXISTS => "already_exists",
        Status::PERMISSION_DENIED => "permission_denied",
        Status::RESOURCE_EXHAUSTED => "resource_exhausted",
        Status::FAILED_PRECONDITION => "failed_precondition",
        Status::ABORTED => "aborted",
        Status::OUT_OF_RANGE => "out_of_range",
        Status::UNIMPLEMENTED => "unimplemented",
        Status::INTERNAL => "internal",
        Status::UNAVAILABLE => "unavailable",
        Status::DATA_LOSS => "data_loss",
        Status::UNAUTHENTICATED => "unauthenticated",
        _ => "unknown",
    }
}

/// Connect snake_case 错误码名 → gRPC 状态码（客户端错误映射，
/// [`connect_code_name`] 的逆表；未知码名回落 UNKNOWN）。
fn connect_code_from_name(name: &str) -> u32 {
    match name {
        "canceled" => Status::CANCELLED,
        "invalid_argument" => Status::INVALID_ARGUMENT,
        "deadline_exceeded" => Status::DEADLINE_EXCEEDED,
        "not_found" => Status::NOT_FOUND,
        "already_exists" => Status::ALREADY_EXISTS,
        "permission_denied" => Status::PERMISSION_DENIED,
        "resource_exhausted" => Status::RESOURCE_EXHAUSTED,
        "failed_precondition" => Status::FAILED_PRECONDITION,
        "aborted" => Status::ABORTED,
        "out_of_range" => Status::OUT_OF_RANGE,
        "unimplemented" => Status::UNIMPLEMENTED,
        "internal" => Status::INTERNAL,
        "unavailable" => Status::UNAVAILABLE,
        "data_loss" => Status::DATA_LOSS,
        "unauthenticated" => Status::UNAUTHENTICATED,
        // "ok" 不应出现在错误体里；其余未知名一律 UNKNOWN
        _ => Status::UNKNOWN,
    }
}

/// Connect HTTP 状态码 → gRPC 状态码回落表（错误体畸形/缺失 code 时按
/// [`connect_http_status`] 的映射关系反推；未知状态码回落 INTERNAL）。
fn connect_grpc_code_from_http_status(http_status: u16) -> u32 {
    match http_status {
        400 => Status::INVALID_ARGUMENT,
        401 => Status::UNAUTHENTICATED,
        403 => Status::PERMISSION_DENIED,
        404 => Status::NOT_FOUND,
        409 => Status::ALREADY_EXISTS,
        412 => Status::FAILED_PRECONDITION,
        429 => Status::RESOURCE_EXHAUSTED,
        501 => Status::UNIMPLEMENTED,
        503 => Status::UNAVAILABLE,
        _ => Status::INTERNAL,
    }
}

/// Connect 错误码 → HTTP 状态码映射表；未列出的码默认 500。
fn connect_http_status(code: u32) -> u16 {
    match code {
        Status::OK => 200,
        Status::UNAVAILABLE => 503,
        Status::NOT_FOUND => 404,
        Status::INVALID_ARGUMENT | Status::OUT_OF_RANGE => 400,
        Status::UNAUTHENTICATED => 401,
        Status::PERMISSION_DENIED => 403,
        Status::UNIMPLEMENTED => 501,
        Status::RESOURCE_EXHAUSTED => 429,
        Status::ALREADY_EXISTS | Status::ABORTED => 409,
        Status::FAILED_PRECONDITION => 412,
        _ => 500,
    }
}

/// unary 错误体：Connect error JSON（proto 与 json 错误响应统一 JSON）。
fn connect_error_json(status: &Status) -> Vec<u8> {
    serde_json::json!({
        "code": connect_code_name(status.code),
        "message": status.message,
    })
    .to_string()
    .into_bytes()
}

/// 传输层无关的 Connect HTTP 响应（h1/h2 各自落成自身形态）。
struct ConnectHttpResponse {
    status: u16,
    content_type: String,
    body: ConnectHttpBody,
}

enum ConnectHttpBody {
    /// 全量 body（unary 响应 / 错误体 / 全量缓冲的流式响应）
    Data(Vec<u8>),
    /// 分块流（streaming 响应：envelope 序列 + EndStreamResponse 收尾）
    Chunked(tokio::sync::mpsc::Receiver<Vec<u8>>),
}

/// 统一分发：unary 直通消息字节给注册表编解码；streaming 先提取唯一
/// envelope 再直通。proto/json 编解码完全复用生成代码的 `MessageCodec`
/// 路径（`__grpc_decode_*` / `__grpc_finish_*` 对两种 codec 对称处理）。
async fn dispatch_connect(
    dispatch: GrpcDispatchRef,
    path: &str,
    info: &ConnectInfo,
    body: Vec<u8>,
    ctx: GrpcContext,
) -> ConnectHttpResponse {
    match info.protocol {
        ConnectProtocol::Unary => {
            let response = run_dispatch(dispatch, path, ctx, info.codec, body).await;
            unary_http(info, response)
        }
        ConnectProtocol::Streaming => {
            // 协议层错误（envelope 残缺/多条/解压失败）不走 EndStreamResponse：
            // 按 Connect 规范以 HTTP 状态码 + JSON 错误体回答
            let payload = match extract_stream_request(&body) {
                Ok(payload) => payload,
                Err(status) => return unary_http(info, GrpcResponse::Error(status)),
            };
            let response = run_dispatch(dispatch, path, ctx, info.codec, payload).await;
            streaming_http(info, response)
        }
    }
}

/// unary 形态落成 HTTP：成功 200 + 消息字节（content-type 回显）；错误 =
/// 映射状态码 + application/json 错误体。
fn unary_http(info: &ConnectInfo, response: GrpcResponse) -> ConnectHttpResponse {
    match response {
        GrpcResponse::Message(payload) => ConnectHttpResponse {
            status: 200,
            content_type: info.response_content_type.clone(),
            body: ConnectHttpBody::Data(payload),
        },
        GrpcResponse::Error(status) => ConnectHttpResponse {
            status: connect_http_status(status.code),
            content_type: "application/json".to_string(),
            body: ConnectHttpBody::Data(connect_error_json(&status)),
        },
        GrpcResponse::Stream(_) => {
            // streaming 方法被 unary content-type 调用：Connect 无对应形态，
            // 按 internal 错误回答（流发送端随 drop 关闭）
            let status = Status::internal(
                "server-streaming method invoked with unary connect content-type",
            );
            unary_http(info, GrpcResponse::Error(status))
        }
    }
}

/// streaming 形态落成 HTTP：恒 200，错误经 EndStreamResponse 表达。
fn streaming_http(info: &ConnectInfo, response: GrpcResponse) -> ConnectHttpResponse {
    let content_type = info.response_content_type.clone();
    match response {
        GrpcResponse::Message(payload) => {
            // unary 方法被 streaming content-type 调用：降级为单消息流 + 正常收尾
            let mut body = encode_message_envelope(&payload);
            body.extend_from_slice(&end_stream_frame(None));
            ConnectHttpResponse { status: 200, content_type, body: ConnectHttpBody::Data(body) }
        }
        GrpcResponse::Error(status) => ConnectHttpResponse {
            status: 200,
            content_type,
            body: ConnectHttpBody::Data(end_stream_frame(Some(&status))),
        },
        GrpcResponse::Stream(mut messages) => {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(async move {
                loop {
                    match messages.recv().await {
                        Some(Ok(payload)) => {
                            if tx.send(encode_message_envelope(&payload)).await.is_err() {
                                return;
                            }
                        }
                        Some(Err(status)) => {
                            let _ = tx.send(end_stream_frame(Some(&status))).await;
                            return;
                        }
                        None => {
                            let _ = tx.send(end_stream_frame(None)).await;
                            return;
                        }
                    }
                }
            });
            ConnectHttpResponse {
                status: 200,
                content_type,
                body: ConnectHttpBody::Chunked(rx),
            }
        }
    }
}

/// 消息 → 线上 envelope（响应恒不压缩，flag 0）
fn encode_message_envelope(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(wire::frame_len(payload.len()));
    wire::write_frame(&mut buf, wire::FLAG_DATA, payload);
    buf
}

/// EndStreamResponse 帧（恒 JSON、恒不压缩）：None = `{}`；Some = 错误 JSON
/// （details 字段省略）。
fn end_stream_frame(status: Option<&Status>) -> Vec<u8> {
    let payload = match status {
        None => b"{}".to_vec(),
        Some(status) => serde_json::json!({
            "error": {
                "code": connect_code_name(status.code),
                "message": status.message,
            }
        })
        .to_string()
        .into_bytes(),
    };
    let mut buf = Vec::with_capacity(wire::frame_len(payload.len()));
    wire::write_frame(&mut buf, FLAG_END_STREAM, &payload);
    buf
}

/// 提取 streaming 请求的恰好一条消息载荷（flags bit0 = gzip 先解压）。
/// envelope 残缺 / 多条 / 缺失即协议层错误（调用方以 HTTP 状态码回答）。
fn extract_stream_request(body: &[u8]) -> std::result::Result<Vec<u8>, Status> {
    let frames = wire::parse_frames(body)
        .map_err(|e| Status::invalid_argument(format!("malformed connect envelope: {e}")))?;
    let mut payload: Option<Vec<u8>> = None;
    for frame in frames {
        if frame.flag & FLAG_END_STREAM != 0 {
            return Err(Status::invalid_argument(
                "unexpected end-of-stream envelope in connect request",
            ));
        }
        let data = if frame.flag & wire::FLAG_COMPRESSED != 0 {
            gzip_decompress(frame.payload)
                .map_err(|e| Status::invalid_argument(format!("invalid gzip envelope: {e}")))?
        } else {
            frame.payload.to_vec()
        };
        if payload.replace(data).is_some() {
            return Err(Status::invalid_argument(
                "connect request must carry exactly one message envelope",
            ));
        }
    }
    payload
        .ok_or_else(|| Status::invalid_argument("connect request is missing its message envelope"))
}

// ===== h1 传输 =====

/// h1 请求拦截入口（gRPC-Web 判定之前调用）：Connect 三条件命中才接管
/// （unary 直答 / streaming chunked），否则 None 交还 gRPC-Web 与普通管线。
pub(crate) async fn try_handle_h1(
    pipe_ctx: &crate::server::PipeContext,
    req: &mut HttpRequest,
) -> Option<HttpResponse> {
    let (info, dispatch) = route_connect(req)?;
    let ctx = GrpcContext::new(req.client_addr, snapshot_headers(req), Transport::GrpcWebH1);
    let out =
        dispatch_connect(dispatch, &req.url_path, &info, req.body.as_slice().to_vec(), ctx).await;
    let mut res = to_http_response(out);
    // 与 gRPC-Web h1 一致：浏览器 Connect 接入补 CORS 头
    pipe_ctx.apply_cors_headers(&mut res, req);
    Some(res)
}

fn to_http_response(out: ConnectHttpResponse) -> HttpResponse {
    let mut res = HttpResponse::new();
    res.version = std::borrow::Cow::Borrowed("HTTP/1.1");
    res.http_code = out.status;
    res.add_header("Content-Type".into(), out.content_type.into());
    res.body = match out.body {
        ConnectHttpBody::Data(data) => HttpResponseBody::Data(data),
        ConnectHttpBody::Chunked(rx) => HttpResponseBody::Stream(rx),
    };
    res
}

// ===== h2 传输 =====

/// h2 请求拦截入口（server_h2 原生 gRPC 分支之前调用）：Connect 三条件命中
/// 才接管并完整写出响应（Some）；否则 None 交还原生 gRPC / gRPC-Web 流程。
pub(crate) async fn try_handle_h2(
    req_head: &mut http::Request<h2::RecvStream>,
    respond: &mut h2::server::SendResponse<Bytes>,
    req: &HttpRequest,
    client_addr: SocketAddr,
) -> Option<anyhow::Result<()>> {
    let (info, dispatch) = route_connect(req)?;
    let ctx = GrpcContext::new(Some(client_addr), snapshot_headers(req), Transport::H2);

    // 请求体读取（沿用 h2 路径的 body 上限与请求超时约束）
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    let request_timeout = crate::global_config::ServerConfig::get_request_timeout().await;
    let read_body = async {
        let mut body = Vec::new();
        while let Some(chunk) = req_head.body_mut().data().await {
            let chunk =
                chunk.map_err(|_| Status::internal("h2 connect request body read failed"))?;
            let _ = req_head.body_mut().flow_control().release_capacity(chunk.len());
            if body.len() + chunk.len() > max_body_bytes {
                return Err(Status::resource_exhausted("request body too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok::<Vec<u8>, Status>(body)
    };
    let body = match tokio::time::timeout(request_timeout, read_body).await {
        Ok(Ok(body)) => body,
        Ok(Err(status)) => {
            return Some(write_h2_response(respond, unary_http(&info, GrpcResponse::Error(status)))
                .await);
        }
        Err(_elapsed) => {
            let status = Status::deadline_exceeded("connect request body read timeout");
            return Some(write_h2_response(respond, unary_http(&info, GrpcResponse::Error(status)))
                .await);
        }
    };

    let out = dispatch_connect(dispatch, &req.url_path, &info, body, ctx).await;
    Some(write_h2_response(respond, out).await)
}

async fn write_h2_response(
    respond: &mut h2::server::SendResponse<Bytes>,
    out: ConnectHttpResponse,
) -> anyhow::Result<()> {
    let response = http::Response::builder()
        .status(out.status)
        .header("content-type", out.content_type.as_str())
        .body(())
        .map_err(|e| anyhow::anyhow!("failed to build connect response: {e}"))?;
    match out.body {
        ConnectHttpBody::Data(data) => {
            // 对端已关闭时 send_response 返回 None：静默收尾
            let Some(mut stream) = respond.send_response(response, false).ok() else {
                return Ok(());
            };
            let _ = stream.send_data(Bytes::from(data), true);
            Ok(())
        }
        ConnectHttpBody::Chunked(mut chunks) => {
            let Some(mut stream) = respond.send_response(response, false).ok() else {
                return Ok(());
            };
            while let Some(chunk) = chunks.recv().await {
                if super::server_h2::send_data_all(&mut stream, Bytes::from(chunk))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            let _ = stream.send_data(Bytes::new(), true);
            Ok(())
        }
    }
}

// ===== 客户端 =====

/// Connect RPC 客户端：unary 与 server-streaming 调用（proto/json 双编码）。
///
/// 复用 [`GrpcChannel`](crate::grpc::GrpcChannel) 的 h2 连接、metadata 与
/// 断线重连；载荷为消息的编码字节——proto 二进制或 canonical JSON 文本
/// （由调用方按生成代码的 `encode`/`to_json` 产出、`decode`/`from_json`
/// 消费）。错误按 Connect 规范映射回 [`Status`](super::status::Status)：
/// unary 走 HTTP 状态码 + error JSON，streaming 走 EndStreamResponse。
///
/// 简化边界与服务端一致：connect-text（base64 帧形态）不发，请求压缩恒
/// 关（identity），只支持 POST。
#[derive(Clone, Debug)]
pub struct ConnectClient {
    chan: crate::grpc::GrpcChannel,
}

impl ConnectClient {
    /// 连接 `http://host:port`（h2c）或 `https://host:port`（TLS）；惰性
    /// 建连，本调用只校验 URL。
    pub fn connect(url: &str) -> Result<Self> {
        Ok(Self {
            chan: crate::grpc::GrpcChannel::connect(url)?,
        })
    }

    /// 调用级附加 metadata（覆盖同名默认值；返回轻量句柄，共享底层连接）。
    pub fn with_metadata(&self, kv: &[(&str, &str)]) -> Self {
        Self {
            chan: self.chan.with_metadata(kv),
        }
    }

    fn unary_content_type(codec: MessageCodec) -> &'static str {
        match codec {
            MessageCodec::Proto => "application/proto",
            MessageCodec::Json => "application/json",
        }
    }

    fn streaming_content_type(codec: MessageCodec) -> &'static str {
        match codec {
            MessageCodec::Proto => "application/connect+proto",
            MessageCodec::Json => "application/connect+json",
        }
    }

    /// unary 调用：payload 即请求消息编码字节（无 envelope），成功返回
    /// 响应消息编码字节（HTTP 200 body）。
    pub async fn unary(
        &self,
        path: &str,
        payload: Vec<u8>,
        codec: MessageCodec,
    ) -> Result<Vec<u8>> {
        let response = self
            .chan
            .send_custom(
                path,
                Self::unary_content_type(codec),
                &[("connect-protocol-version", "1")],
                Bytes::from(payload),
            )
            .await?;
        read_connect_unary_response(response).await
    }

    /// server-streaming 调用：请求消息以单 envelope 封装发送，响应
    /// envelope 序列泵为逐消息字节流；EndStreamResponse 携带错误时该
    /// Status 作为流内末项产出（与服务端流式语义对齐）。
    pub async fn server_streaming(
        &self,
        path: &str,
        payload: Vec<u8>,
        codec: MessageCodec,
    ) -> Result<Streaming<Vec<u8>>> {
        let mut body = Vec::with_capacity(wire::frame_len(payload.len()));
        wire::write_frame(&mut body, wire::FLAG_DATA, &payload);
        let response = self
            .chan
            .send_custom(
                path,
                Self::streaming_content_type(codec),
                &[
                    ("connect-protocol-version", "1"),
                    ("connect-accept-encoding", "identity"),
                ],
                Bytes::from(body),
            )
            .await?;
        spawn_connect_response_stream(response).await
    }
}

/// unary 响应收口：HTTP 状态码判定 + 全量 body 读取；非 2xx 按错误体
/// JSON 映射回 Status。
async fn read_connect_unary_response(response: http::Response<h2::RecvStream>) -> Result<Vec<u8>> {
    let http_status = response.status().as_u16();
    let mut body = response.into_body();
    let mut buf = Vec::new();
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| Status::unavailable(format!("connect body read failed: {e}")))?;
        let _ = body.flow_control().release_capacity(chunk.len());
        buf.extend_from_slice(&chunk);
        if buf.len() > max_body_bytes {
            return Err(Status::resource_exhausted("connect response body too large"));
        }
    }
    if !response_status_is_success(http_status) {
        return Err(connect_error_from_body(&buf, http_status));
    }
    Ok(buf)
}

fn response_status_is_success(http_status: u16) -> bool {
    (200..300).contains(&http_status)
}

/// 错误体 → Status：解析 Connect error JSON（`{"code","message"}`）；
/// code 缺失/畸形按 HTTP 状态码回落表映射。
fn connect_error_from_body(body: &[u8], http_status: u16) -> Status {
    let parsed: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(|c| c.as_str())
        .map(connect_code_from_name)
        .unwrap_or_else(|| connect_grpc_code_from_http_status(http_status));
    let message = parsed
        .as_ref()
        .and_then(|v| v.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    Status::new(code, message)
}

/// EndStreamResponse 载荷解析：`{}` = 正常收尾（None）；`{"error":..}` =
/// 流内 Status；非法 JSON = 协议错误。
fn parse_end_stream(payload: &[u8]) -> std::result::Result<Option<Status>, String> {
    let value: serde_json::Value = serde_json::from_slice(payload)
        .map_err(|e| format!("invalid EndStreamResponse JSON: {e}"))?;
    match value.get("error") {
        Some(err) => {
            let code = err
                .get("code")
                .and_then(|c| c.as_str())
                .map(connect_code_from_name)
                .unwrap_or(Status::UNKNOWN);
            let message = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .to_string();
            Ok(Some(Status::new(code, message)))
        }
        None => Ok(None),
    }
}

/// server-streaming 响应泵：envelope 序列解析（bit1 = EndStreamResponse
/// 收尾），逐消息字节入通道。
async fn spawn_connect_response_stream(
    response: http::Response<h2::RecvStream>,
) -> Result<Streaming<Vec<u8>>> {
    let http_status = response.status().as_u16();
    if !response_status_is_success(http_status) {
        let mut body = response.into_body();
        let mut buf = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk =
                chunk.map_err(|e| Status::unavailable(format!("connect body read failed: {e}")))?;
            let _ = body.flow_control().release_capacity(chunk.len());
            buf.extend_from_slice(&chunk);
            if buf.len() > crate::global_config::ServerConfig::get_max_body_bytes() {
                return Err(Status::resource_exhausted("connect response body too large"));
            }
        }
        return Err(connect_error_from_body(&buf, http_status));
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>>>(16);
    let mut body = response.into_body();
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
        let mut failed: Option<Status> = None;
        loop {
            // 先取走缓冲内已完整的 envelope
            while let Some((flag, total)) = wire::peek_frame_header(&buf) {
                if buf.len() < total {
                    break;
                }
                let payload = buf[wire::FRAME_HEADER_LEN..total].to_vec();
                buf.drain(..total);
                if flag & FLAG_END_STREAM != 0 {
                    match parse_end_stream(&payload) {
                        Ok(None) => {}
                        Ok(Some(status)) => {
                            let _ = tx.send(Err(status)).await;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(Status::internal(e))).await;
                        }
                    }
                    return;
                }
                let message = if flag & wire::FLAG_COMPRESSED != 0 {
                    match gzip_decompress(&payload) {
                        Ok(p) => p,
                        Err(status) => {
                            let _ = tx.send(Err(status)).await;
                            return;
                        }
                    }
                } else {
                    payload
                };
                if tx.send(Ok(message)).await.is_err() {
                    return;
                }
            }
            let chunk = match body.data().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(e)) => {
                    failed = Some(Status::unavailable(format!("connect stream read failed: {e}")));
                    break;
                }
                None => break,
            };
            let _ = body.flow_control().release_capacity(chunk.len());
            buf.extend_from_slice(&chunk);
            if buf.len() > max_body_bytes {
                failed = Some(Status::resource_exhausted("connect response stream too large"));
                break;
            }
        }
        if let Some(status) = failed {
            let _ = tx.send(Err(status)).await;
        }
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_content_type_parsing() {
        let unary_proto = parse_connect_content_type("application/proto").unwrap();
        assert_eq!(unary_proto.protocol, ConnectProtocol::Unary);
        assert_eq!(unary_proto.codec, MessageCodec::Proto);
        assert_eq!(unary_proto.response_content_type, "application/proto");

        // 参数段剥离 + 大小写规范化
        let unary_json = parse_connect_content_type("Application/JSON; charset=utf-8").unwrap();
        assert_eq!(unary_json.codec, MessageCodec::Json);
        assert_eq!(unary_json.response_content_type, "application/json");

        let stream_proto = parse_connect_content_type("application/connect+proto").unwrap();
        assert_eq!(stream_proto.protocol, ConnectProtocol::Streaming);
        let stream_json = parse_connect_content_type("application/connect+json").unwrap();
        assert_eq!(stream_json.protocol, ConnectProtocol::Streaming);
        assert_eq!(stream_json.codec, MessageCodec::Json);

        // 非 Connect 家族（application/grpc 家族归原生 gRPC 拦截，不归 Connect）
        assert!(parse_connect_content_type("application/grpc").is_none());
        assert!(parse_connect_content_type("application/grpc-web+proto").is_none());
        assert!(parse_connect_content_type("text/plain").is_none());
        assert!(is_connect_content_type("application/connect+proto"));
        assert!(!is_connect_content_type("application/grpc"));
    }

    #[test]
    fn error_mapping_table() {
        // 任务映射表逐项核对
        assert_eq!(connect_http_status(Status::UNAVAILABLE), 503);
        assert_eq!(connect_http_status(Status::NOT_FOUND), 404);
        assert_eq!(connect_http_status(Status::INVALID_ARGUMENT), 400);
        assert_eq!(connect_http_status(Status::OUT_OF_RANGE), 400);
        assert_eq!(connect_http_status(Status::INTERNAL), 500);
        assert_eq!(connect_http_status(Status::UNAUTHENTICATED), 401);
        assert_eq!(connect_http_status(Status::PERMISSION_DENIED), 403);
        assert_eq!(connect_http_status(Status::UNIMPLEMENTED), 501);
        assert_eq!(connect_http_status(Status::RESOURCE_EXHAUSTED), 429);
        assert_eq!(connect_http_status(Status::ALREADY_EXISTS), 409);
        assert_eq!(connect_http_status(Status::ABORTED), 409);
        assert_eq!(connect_http_status(Status::FAILED_PRECONDITION), 412);
        assert_eq!(connect_http_status(Status::DATA_LOSS), 500);
        assert_eq!(connect_http_status(Status::UNKNOWN), 500);
        assert_eq!(connect_http_status(Status::CANCELLED), 500);
        assert_eq!(connect_http_status(Status::DEADLINE_EXCEEDED), 500);
        assert_eq!(connect_http_status(Status::OK), 200);

        assert_eq!(connect_code_name(Status::NOT_FOUND), "not_found");
        assert_eq!(connect_code_name(Status::RESOURCE_EXHAUSTED), "resource_exhausted");
        assert_eq!(connect_code_name(Status::CANCELLED), "canceled");
        assert_eq!(connect_code_name(99), "unknown");
    }

    #[test]
    fn error_bodies() {
        let st = Status::not_found("no such thing");
        let v: serde_json::Value =
            serde_json::from_slice(&connect_error_json(&st)).unwrap();
        assert_eq!(v["code"], "not_found");
        assert_eq!(v["message"], "no such thing");

        let end_ok = end_stream_frame(None);
        let frames = wire::parse_frames(&end_ok).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].flag, FLAG_END_STREAM);
        assert_eq!(frames[0].payload, b"{}");

        let end_err = end_stream_frame(Some(&st));
        let frames = wire::parse_frames(&end_err).unwrap();
        assert_eq!(frames[0].flag, FLAG_END_STREAM);
        let v: serde_json::Value = serde_json::from_slice(frames[0].payload).unwrap();
        assert_eq!(v["error"]["code"], "not_found");
        assert_eq!(v["error"]["message"], "no such thing");
    }

    #[test]
    fn stream_request_extraction() {
        // 恰好一条 envelope
        let mut body = Vec::new();
        wire::write_frame(&mut body, wire::FLAG_DATA, b"hello");
        assert_eq!(extract_stream_request(&body).unwrap(), b"hello");

        // gzip envelope（bit0）
        let compressed = super::super::compress::gzip_compress(b"abcabcabc").unwrap();
        let mut body = Vec::new();
        wire::write_frame(&mut body, wire::FLAG_COMPRESSED, &compressed);
        assert_eq!(extract_stream_request(&body).unwrap(), b"abcabcabc");

        // 空消息 envelope 合法
        let mut body = Vec::new();
        wire::write_frame(&mut body, wire::FLAG_DATA, b"");
        assert!(extract_stream_request(&body).unwrap().is_empty());

        // 多条 / 缺失 / 末帧混入 = 协议层错误
        let mut body = Vec::new();
        wire::write_frame(&mut body, wire::FLAG_DATA, b"a");
        wire::write_frame(&mut body, wire::FLAG_DATA, b"b");
        assert!(extract_stream_request(&body).is_err());
        assert!(extract_stream_request(&[]).is_err());
        let mut body = Vec::new();
        wire::write_frame(&mut body, FLAG_END_STREAM, b"{}");
        assert!(extract_stream_request(&body).is_err());
        // 残缺 envelope
        assert!(extract_stream_request(&[0, 0, 0]).is_err());
    }
}
