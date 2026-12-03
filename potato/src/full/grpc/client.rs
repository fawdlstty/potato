//! gRPC 客户端传输：h2c（明文 prior knowledge）与 TLS（ALPN h2）双形态。
//!
//! [`GrpcChannel`] 管理到目标的 h2 连接（断线重连一次）与默认 metadata；
//! 生成的 `XxxClient` 把打散参数重组进消息 struct、帧封装后经本通道
//! 收发，trailers 里的 `grpc-status` 判定成败。unary、server-streaming、
//! client-streaming 与 bidi 四形态；Connect RPC 客户端（connect.rs）与
//! gRPC-Web 客户端（web_client.rs）复用本模块的连接与会话管理。

use super::compress::gzip_decompress;
use super::status::{status_from_http_code, Result, Status};
use super::streaming::Streaming;
use super::wire;
use tokio::sync::mpsc;
use crate::client::http2::H2SessionImpl;
use bytes::Bytes;
use std::sync::{Arc, Mutex, MutexGuard};

/// gRPC 客户端连接通道（廉价克隆：Arc + metadata Vec）。
///
/// `connect("http://host:port")` → 明文 h2c；`https://` → TLS + ALPN h2。
/// 连接惰性建立；调用失败时丢弃旧会话重连一次。
#[derive(Clone)]
pub struct GrpcChannel {
    inner: Arc<ChannelShared>,
    metadata: Vec<(String, String)>,
}

struct ChannelShared {
    host: String,
    port: u16,
    tls: bool,
    session: Mutex<Option<H2SessionImpl>>,
}

impl std::fmt::Debug for GrpcChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcChannel")
            .field("url", &self.inner.url_form())
            .field("metadata", &self.metadata)
            .finish()
    }
}

impl ChannelShared {
    fn url_form(&self) -> String {
        format!(
            "{}://{}:{}",
            if self.tls { "https" } else { "http" },
            self.host,
            self.port
        )
    }

    async fn connect_session(&self) -> Result<H2SessionImpl> {
        let session = if self.tls {
            H2SessionImpl::new(self.host.clone(), self.port).await
        } else {
            H2SessionImpl::new_plaintext(self.host.clone(), self.port).await
        };
        session.map_err(|e| Status::unavailable(format!("grpc connect failed: {e}")))
    }
}

impl GrpcChannel {
    /// 连接目标：`http://host:port`（h2c）/ `https://host:port`（TLS）。
    /// 连接本身惰性建立，本函数只校验 URL。
    pub fn connect(url: &str) -> Result<GrpcChannel> {
        let uri: http::Uri = url
            .parse()
            .map_err(|_| Status::invalid_argument(format!("invalid grpc url: {url}")))?;
        let tls = match uri.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => {
                return Err(Status::invalid_argument(
                    "grpc url scheme must be http (h2c) or https (TLS)",
                ))
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| Status::invalid_argument("grpc url missing host"))?
            .to_string();
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Ok(GrpcChannel {
            inner: Arc::new(ChannelShared {
                host,
                port,
                tls,
                session: Mutex::new(None),
            }),
            metadata: Vec::new(),
        })
    }

    fn lock_session(&self) -> MutexGuard<'_, Option<H2SessionImpl>> {
        self.inner.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 取可用的 h2 sender：优先复用现有会话；失效则重连一次。
    /// sender 被 clone 出锁外再 ready，锁不跨 await。
    async fn ready_sender(&self) -> Result<h2::client::SendRequest<Bytes>> {
        let mut retried = false;
        loop {
            let sender = self.lock_session().as_ref().map(|s| s.sender.clone());
            if let Some(sender) = sender {
                match sender.ready().await {
                    Ok(ready) => return Ok(ready),
                    // 会话已死：丢弃后走重连
                    Err(_) => {
                        self.lock_session().take();
                    }
                }
            }
            if retried {
                return Err(Status::unavailable("grpc connection unavailable"));
            }
            retried = true;
            let session = self.inner.connect_session().await?;
            *self.lock_session() = Some(session);
        }
    }

    fn framed_request(&self, path: &str, payload: &[u8]) -> (http::Request<()>, Bytes) {
        let mut body = Vec::with_capacity(wire::frame_len(payload.len()));
        wire::write_frame(&mut body, wire::FLAG_DATA, payload);
        (self.request_head(path, "application/grpc+proto", &[]), Bytes::from(body))
    }

    /// 请求头构建（POST + content-type + te + 内置/用户 metadata + 附加头）。
    /// Connect 客户端经 content_type / extra_headers 走同一条会话。
    pub(crate) fn request_head(
        &self,
        path: &str,
        content_type: &str,
        extra_headers: &[(&str, &str)],
    ) -> http::Request<()> {
        let scheme = if self.inner.tls { "https" } else { "http" };
        let uri = format!("{}://{}:{}{}", scheme, self.inner.host, self.inner.port, path);
        let mut builder = http::Request::builder()
            .method(http::Method::POST)
            .uri(uri)
            .header("content-type", content_type)
            .header("te", "trailers")
            .header("grpc-accept-encoding", "gzip, identity");
        for (k, v) in &self.metadata {
            builder = builder.header(k.as_str(), v.as_str());
        }
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        builder.body(()).expect("valid grpc request")
    }

    /// 打开一条不带请求体的流（client-streaming / bidi：请求消息由
    /// 后台泵逐帧发送）。
    async fn open_stream(
        &self,
        path: &str,
    ) -> Result<(h2::client::ResponseFuture, h2::SendStream<Bytes>)> {
        let mut sender = self.ready_sender().await?;
        let request = self.request_head(path, "application/grpc+proto", &[]);
        let (response_future, stream) = sender
            .send_request(request, false)
            .map_err(|e| Status::unavailable(format!("grpc send failed: {e}")))?;
        Ok((response_future, stream))
    }

    /// 发送请求（含一次断线重连重试），返回响应 future。
    async fn send(
        &self,
        path: &str,
        payload: &[u8],
    ) -> Result<http::Response<h2::RecvStream>> {
        let mut attempt = 0;
        loop {
            let mut sender = self.ready_sender().await?;
            let (request, body) = self.framed_request(path, payload);
            match sender.send_request(request, false) {
                Ok((response_future, mut stream)) => {
                    if stream.send_data(body, true).is_err() {
                        return Err(Status::unavailable("grpc stream closed before send"));
                    }
                    return response_future
                        .await
                        .map_err(|e| Status::unavailable(format!("grpc response failed: {e}")));
                }
                Err(_) if attempt == 0 => {
                    // 会话僵死（ready 未感知）：丢弃重连一次
                    self.lock_session().take();
                    attempt += 1;
                }
                Err(e) => return Err(Status::unavailable(format!("grpc send failed: {e}"))),
            }
        }
    }

    /// unary 调用：请求单帧进，取首个响应消息帧，trailers 判定成败。
    pub async fn invoke_unary(&self, path: &str, payload: Vec<u8>) -> Result<Vec<u8>> {
        let response = self.send(path, &payload).await?;
        finish_unary_response(response).await
    }

    /// 自定义 content-type 的单发请求（Connect RPC 客户端复用本通道的
    /// 连接管理与重试语义；body 原样为请求体，无 gRPC 帧）。
    pub(crate) async fn send_custom(
        &self,
        path: &str,
        content_type: &str,
        extra_headers: &[(&str, &str)],
        body: Bytes,
    ) -> Result<http::Response<h2::RecvStream>> {
        let mut attempt = 0;
        loop {
            let mut sender = self.ready_sender().await?;
            let request = self.request_head(path, content_type, extra_headers);
            match sender.send_request(request, false) {
                Ok((response_future, mut stream)) => {
                    if stream.send_data(body.clone(), true).is_err() {
                        return Err(Status::unavailable("stream closed before send"));
                    }
                    return response_future
                        .await
                        .map_err(|e| Status::unavailable(format!("response failed: {e}")));
                }
                Err(_) if attempt == 0 => {
                    // 会话僵死（ready 未感知）：丢弃重连一次
                    self.lock_session().take();
                    attempt += 1;
                }
                Err(e) => return Err(Status::unavailable(format!("send failed: {e}"))),
            }
        }
    }

    /// server-streaming 调用：返回逐消息字节流（生成客户端再解码）。
    pub async fn invoke_server_streaming(
        &self,
        path: &str,
        payload: Vec<u8>,
    ) -> Result<Streaming<Vec<u8>>> {
        let response = self.send(path, &payload).await?;
        spawn_response_stream(response).await
    }

    /// client-streaming 调用：请求消息流逐帧发送（每个消息一帧），请求侧
    /// 以 END_STREAM 收尾后取首个响应消息帧。请求流中的 `Err` 项语义为
    /// 「以该 Status 中止本 RPC」：请求侧干净半关闭后直接返回该错误。
    pub async fn invoke_client_streaming(
        &self,
        path: &str,
        requests: Streaming<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let (response_future, stream) = self.open_stream(path).await?;
        let abort_status = spawn_request_pump(stream, requests).await
            .map_err(|e| Status::unavailable(format!("grpc request pump failed: {e}")))?;
        if let Some(status) = abort_status {
            return Err(status);
        }
        let response = response_future
            .await
            .map_err(|e| Status::unavailable(format!("grpc response failed: {e}")))?;
        finish_unary_response(response).await
    }

    /// bidi-streaming 调用：请求流后台逐帧发送，响应逐消息字节流并发返回。
    /// 请求流中的 `Err` 项 = 请求侧干净半关闭（响应侧交由服务端收尾裁决）。
    pub async fn invoke_bidi_streaming(
        &self,
        path: &str,
        requests: Streaming<Vec<u8>>,
    ) -> Result<Streaming<Vec<u8>>> {
        let (response_future, stream) = self.open_stream(path).await?;
        tokio::spawn(async move {
            spawn_request_pump_inner(stream, requests).await;
        });
        let response = response_future
            .await
            .map_err(|e| Status::unavailable(format!("grpc response failed: {e}")))?;
        spawn_response_stream(response).await
    }

    /// 调用级附加 metadata（覆盖同名默认值）；返回携带覆盖头的轻量
    /// 客户端句柄（共享底层连接）。
    pub fn with_metadata(&self, kv: &[(&str, &str)]) -> GrpcChannel {
        let mut cloned = self.clone();
        cloned.append_metadata(kv);
        cloned
    }

    /// 调用级 `grpc-timeout`（gRPC 规范头；服务端超时回
    /// DEADLINE_EXCEEDED）。
    pub fn with_grpc_timeout(&self, timeout: std::time::Duration) -> GrpcChannel {
        let mut cloned = self.clone();
        let header = grpc_timeout_header(timeout);
        cloned.append_metadata(&[("grpc-timeout", header.as_str())]);
        cloned
    }

    /// 设置客户端级默认 metadata（覆盖同名内置头）。
    pub fn set_default_metadata(&mut self, kv: &[(&str, &str)]) {
        self.append_metadata(kv);
    }

    fn append_metadata(&mut self, kv: &[(&str, &str)]) {
        for (k, v) in kv {
            let name = k.trim().to_ascii_lowercase();
            if name.is_empty() || name == "te" || name == "content-type" {
                continue;
            }
            // 同名覆盖：先移除旧值
            self.metadata.retain(|(existing, _)| *existing != name);
            self.metadata.push((name, v.trim().to_string()));
        }
    }
}

/// 响应前导检查（unary 与 server-streaming 共用）：HTTP 状态行映射 +
/// trailers-only 形态的错误状态判定。
fn check_response_head(response: &http::Response<h2::RecvStream>) -> Result<()> {
    if !response.status().is_success() {
        return Err(Status::new(
            status_from_http_code(response.status().as_u16()),
            format!("http status {}", response.status().as_u16()),
        ));
    }
    if let Some(status) = status_from_headers(response.headers()) {
        if !status.is_ok() {
            return Err(status);
        }
    }
    Ok(())
}

/// 读取响应：状态行判定 + 消息帧提取 + trailers 状态判定（unary 收口）。
async fn finish_unary_response(
    response: http::Response<h2::RecvStream>,
) -> Result<Vec<u8>> {
    check_response_head(&response)?;
    // trailers-only 形态：headers 直接带 grpc-status（错误已由前导检查
    // 排除，成功的 trailers-only = 空消息）
    if status_from_headers(response.headers()).is_some() {
        return Ok(Vec::new());
    }
    let mut body = response.into_body();
    let mut buf: Vec<u8> = Vec::new();
    let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| Status::unavailable(format!("grpc body read failed: {e}")))?;
        let _ = body.flow_control().release_capacity(chunk.len());
        buf.extend_from_slice(&chunk);
        if buf.len() > max_body_bytes {
            return Err(Status::resource_exhausted("grpc response body too large"));
        }
    }
    // trailers（错误状态在这里）
    if let Some(trailers) = body.trailers().await.ok().flatten() {
        if let Some(status) = status_from_headers(&trailers) {
            if !status.is_ok() {
                return Err(status);
            }
        }
    }
    let frames = wire::parse_frames(&buf)
        .map_err(|e| Status::internal(format!("malformed grpc response frames: {e}")))?;
    let frame = frames
        .iter()
        .find(|f| f.flag & wire::FLAG_TRAILERS == 0)
        .ok_or_else(|| Status::internal("missing response message frame"))?;
    // 压缩以帧标志位为准（gRPC 规范 compressed-flag）；空消息不压缩不带标志
    let mut payload = frame.payload.to_vec();
    if frame.flag & wire::FLAG_COMPRESSED != 0 {
        payload = gzip_decompress(&payload)?;
    }
    Ok(payload)
}

/// server-streaming：后台任务泵帧 -> 消息字节流。
async fn spawn_response_stream(
    response: http::Response<h2::RecvStream>,
) -> Result<Streaming<Vec<u8>>> {
    check_response_head(&response)?;
    // 压缩以帧标志位为准（gRPC 规范 compressed-flag）；响应头 grpc-encoding 仅作协商记录
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>>>(16);
    let mut body = response.into_body();
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
        let mut failed: Option<Status> = None;
        'read: loop {
            let chunk = match body.data().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(e)) => {
                    failed = Some(Status::unavailable(format!("grpc stream read failed: {e}")));
                    break;
                }
                None => break,
            };
            let _ = body.flow_control().release_capacity(chunk.len());
            buf.extend_from_slice(&chunk);
            if buf.len() > max_body_bytes {
                failed = Some(Status::resource_exhausted("grpc response stream too large"));
                break;
            }
            while let Some((flag, payload)) = take_frame(&mut buf) {
                if flag == wire::FLAG_DATA || flag == (wire::FLAG_DATA | wire::FLAG_COMPRESSED) {
                    let mut message = payload;
                    if flag & wire::FLAG_COMPRESSED != 0 {
                        match gzip_decompress(&message) {
                            Ok(p) => message = p,
                            Err(status) => {
                                failed = Some(status);
                                break 'read;
                            }
                        }
                    }
                    if tx.send(Ok(message)).await.is_err() {
                        return;
                    }
                }
            }
        }
        // trailers 判定最终状态
        let mut status = failed.unwrap_or_else(Status::ok_message);
        if let Some(trailers) = body.trailers().await.ok().flatten() {
            if let Some(trailer_status) = status_from_headers(&trailers) {
                if !trailer_status.is_ok() {
                    status = trailer_status;
                }
            }
        }
        if !status.is_ok() {
            let _ = tx.send(Err(status)).await;
        }
    });
    Ok(rx)
}

/// 从累积缓冲头部取一帧（完整则取出并前移，不足返回 None）
#[inline]
fn take_frame(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    let (flag, total) = wire::peek_frame_header(buf)?;
    if buf.len() < total {
        return None;
    }
    let payload = buf[wire::FRAME_HEADER_LEN..total].to_vec();
    buf.drain(..total);
    Some((flag, payload))
}

/// 请求侧后台泵：请求流逐消息加帧发送（h2 流控感知），流结束后以空
/// DATA + END_STREAM 半关闭。请求流中的 `Err` 项 = 以该 Status 中止：
/// 停止发送、半关闭并把状态带回调用方。返回 `Some(Status)` = 中止状态。
fn spawn_request_pump(
    stream: h2::SendStream<Bytes>,
    requests: Streaming<Vec<u8>>,
) -> tokio::task::JoinHandle<Option<Status>> {
    tokio::spawn(spawn_request_pump_inner(stream, requests))
}

async fn spawn_request_pump_inner(mut stream: h2::SendStream<Bytes>, mut requests: Streaming<Vec<u8>>) -> Option<Status> {
    let mut abort: Option<Status> = None;
    while let Some(item) = requests.recv().await {
        match item {
            Ok(payload) => {
                let mut frame = Vec::with_capacity(wire::frame_len(payload.len()));
                wire::write_frame(&mut frame, wire::FLAG_DATA, &payload);
                if super::server_h2::send_data_all(&mut stream, Bytes::from(frame))
                    .await
                    .is_err()
                {
                    // 对端已收尾/连接失效：静默结束（响应侧裁决最终状态）
                    return abort;
                }
            }
            Err(status) => {
                abort = Some(status);
                break;
            }
        }
    }
    // 半关闭请求侧（gRPC 客户端不发请求 trailers；空 DATA + END_STREAM
    // 即规范允许的请求结束形态）
    let _ = stream.send_data(Bytes::new(), true);
    abort
}

/// Duration -> `grpc-timeout` 头值（≤8 位数字 + 单位 H/M/S/m/u/n，规范
/// 上限 8 位数；按能容纳的最大单位取整，超长钳到 99999999H）。
pub(crate) fn grpc_timeout_header(d: std::time::Duration) -> String {
    const MAX: u128 = 99_999_999;
    if d.is_zero() {
        return "0n".to_string();
    }
    let nanos = d.as_nanos();
    const UNITS: [(&str, u128); 6] = [
        ("H", 3_600_000_000_000),
        ("M", 60_000_000_000),
        ("S", 1_000_000_000),
        ("m", 1_000_000),
        ("u", 1_000),
        ("n", 1),
    ];
    for (suffix, unit_nanos) in UNITS {
        let value = nanos / unit_nanos;
        if (1..=MAX).contains(&value) {
            return format!("{value}{suffix}");
        }
    }
    "99999999H".to_string()
}

fn status_from_headers(headers: &http::HeaderMap) -> Option<Status> {
    let code = headers
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u32>().ok())?;
    let message = headers
        .get("grpc-message")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode)
        .unwrap_or_default();
    Some(Status::new(code, message))
}

/// grpc-message 的最小 percent-decode（与编码侧对应）
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
