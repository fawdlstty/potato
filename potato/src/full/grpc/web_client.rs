//! gRPC-Web 客户端（h1 传输，feature `grpc`）。
//!
//! 以 gRPC-Web 线上形态访问任意 gRPC-Web 服务端（potato 自产自销或浏览器
//! 网关形态的后端）：POST `application/grpc-web+proto`（binary）或
//! `application/grpc-web-text+proto`（帧序列整体 base64，与 potato 服务端
//! h1 整体解码形态对齐），请求 body = 消息帧 + `grpc-status: 0` 状态尾帧；
//! 响应按 content-type 回落 binary/text 解码，逐消息帧取载荷、尾帧判状态。
//!
//! 传输走 h1 [`Session`](crate::client::Session)（gRPC-Web 的主流承载）；
//! server-streaming 经响应全量缓冲后逐帧产出（h1 客户端对非 SSE 响应无
//! 增量消费入口，无限流不适用——与浏览器端 XHR 消费形态同构）。

use super::compress::gzip_decompress;
use super::status::{status_from_http_code, Result, Status};
use super::streaming::Streaming;
use super::wire;
use crate::client::Session;
use crate::utils::refstr::Headers;
use tokio::sync::mpsc;

/// gRPC-Web 客户端（h1 Session 单连接顺序复用；`with_*` 返回轻量句柄，
/// 各句柄独立建连）。
pub struct GrpcWebClient {
    session: tokio::sync::Mutex<Session>,
    base_url: String,
    metadata: Vec<(String, String)>,
    /// 请求侧 text（base64 帧序列）形态
    frame_text: bool,
}

impl std::fmt::Debug for GrpcWebClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcWebClient")
            .field("base_url", &self.base_url)
            .field("metadata", &self.metadata)
            .finish()
    }
}

impl GrpcWebClient {
    /// 连接 gRPC-Web 服务端基址（`http://host:port`，h1 keep-alive）。
    /// 仅校验 URL，真实建连发生在首次请求。
    pub fn connect(url: &str) -> Result<Self> {
        let uri: http::Uri = url
            .parse()
            .map_err(|_| Status::invalid_argument(format!("invalid grpc-web url: {url}")))?;
        match uri.scheme_str() {
            Some("http") => {}
            Some("https") => {
                return Err(Status::invalid_argument(
                    "grpc-web client requires plain http (TLS h1 not supported)",
                ))
            }
            _ => {
                return Err(Status::invalid_argument(
                    "grpc-web url scheme must be http",
                ))
            }
        }
        let host = uri
            .host()
            .ok_or_else(|| Status::invalid_argument("grpc-web url missing host"))?;
        let port = uri.port_u16().unwrap_or(80);
        Ok(Self {
            session: tokio::sync::Mutex::new(Session::new()),
            base_url: format!("http://{host}:{port}"),
            metadata: Vec::new(),
            frame_text: false,
        })
    }

    /// 调用级附加 metadata（gRPC-Web metadata = 标准 HTTP 头；覆盖同名
    /// 默认值；返回轻量句柄）。
    pub fn with_metadata(&self, kv: &[(&str, &str)]) -> GrpcWebClient {
        let mut cloned = self.clone_handle();
        cloned.append_metadata(kv);
        cloned
    }

    /// 调用级 `grpc-timeout`（gRPC-Web 按标准头直通；服务端超时回
    /// DEADLINE_EXCEEDED）。
    pub fn with_grpc_timeout(&self, timeout: std::time::Duration) -> GrpcWebClient {
        let mut cloned = self.clone_handle();
        let header = super::client::grpc_timeout_header(timeout);
        cloned.append_metadata(&[("grpc-timeout", header.as_str())]);
        cloned
    }

    /// 切换 text（base64 帧序列）请求形态：请求 content-type
    /// `application/grpc-web-text+proto`、body 整体 base64（与服务端 h1
    /// 整体解码形态对齐）；响应侧按 content-type 自动识别，无需再设。
    pub fn with_text_frame(&self, text: bool) -> GrpcWebClient {
        let mut cloned = self.clone_handle();
        cloned.frame_text = text;
        cloned
    }

    fn clone_handle(&self) -> GrpcWebClient {
        GrpcWebClient {
            session: tokio::sync::Mutex::new(Session::new()),
            base_url: self.base_url.clone(),
            metadata: self.metadata.clone(),
            frame_text: self.frame_text,
        }
    }

    fn append_metadata(&mut self, kv: &[(&str, &str)]) {
        for (k, v) in kv {
            let name = k.trim().to_ascii_lowercase();
            if name.is_empty() || name == "content-type" || name == "content-length" {
                continue;
            }
            self.metadata.retain(|(existing, _)| *existing != name);
            self.metadata.push((name, v.trim().to_string()));
        }
    }

    /// unary 调用：取首个响应消息帧，状态尾帧判定成败。
    pub async fn invoke_unary(&self, path: &str, payload: Vec<u8>) -> Result<Vec<u8>> {
        let response = self.execute(path, &payload).await?;
        let (messages, status) = parse_web_response(response).await?;
        if !status.is_ok() {
            return Err(status);
        }
        messages
            .into_iter()
            .next()
            .ok_or_else(|| Status::internal("missing grpc-web response message frame"))
    }

    /// server-streaming 调用：响应全量缓冲后逐帧产出消息字节流；尾帧
    /// 错误状态作为流内末项产出。
    pub async fn invoke_server_streaming(
        &self,
        path: &str,
        payload: Vec<u8>,
    ) -> Result<Streaming<Vec<u8>>> {
        let response = self.execute(path, &payload).await?;
        let (messages, status) = parse_web_response(response).await?;
        let (tx, rx) = mpsc::channel(messages.len().max(1) + 1);
        tokio::spawn(async move {
            for message in messages {
                if tx.send(Ok(message)).await.is_err() {
                    return;
                }
            }
            if !status.is_ok() {
                let _ = tx.send(Err(status)).await;
            }
        });
        Ok(rx)
    }

    /// 发送请求并等待完整响应（binary / text 双形态按 frame_text 设定；
    /// 响应形态按响应 content-type 自动识别——potato 服务端镜像请求
    /// content-type）。经 Session::post（自动建连 + keep-alive 复用）。
    async fn execute(&self, path: &str, payload: &[u8]) -> Result<crate::HttpResponse> {
        let url = format!("{}{}", self.base_url, path);
        let content_type = if self.frame_text {
            "application/grpc-web-text+proto"
        } else {
            "application/grpc-web+proto"
        };
        let mut headers = vec![Headers::Content_Type(content_type.into())];
        for (k, v) in &self.metadata {
            headers.push(Headers::Custom((k.clone(), v.clone())));
        }
        // 请求 body = 消息帧 + `grpc-status: 0` 状态尾帧（规范形态）；
        // text 形态为帧序列整体 base64（帧间 padding 会破坏整体解码）
        let mut body = Vec::with_capacity(wire::frame_len(payload.len()) + 32);
        wire::write_frame(&mut body, wire::FLAG_DATA, payload);
        body.extend_from_slice(&super::server_h1::trailer_frame_raw(&Status::ok_message()));
        let body = if self.frame_text {
            crate::full::grpc::base64_encode(&body).into_bytes()
        } else {
            body
        };

        let mut session = self.session.lock().await;
        session
            .post(&url, body, headers)
            .await
            .map_err(|e| Status::unavailable(format!("grpc-web request failed: {e}")))
    }
}

/// 响应收口：HTTP 状态判定 + 全量 body 读取 + 按 content-type 识别
/// binary/text（text = 帧序列整体 base64，与 potato 服务端 h1 编码形态
/// 对齐）+ 帧拆解（数据帧解压取载荷、尾帧文本判状态）。
async fn parse_web_response(mut response: crate::HttpResponse) -> Result<(Vec<Vec<u8>>, Status)> {
    if !(200..300).contains(&response.http_code) {
        return Err(Status::new(
            status_from_http_code(response.http_code),
            format!("http status {}", response.http_code),
        ));
    }
    let text = response
        .headers
        .iter()
        .find(|(name, _)| name.as_ref().eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_ref().to_ascii_lowercase().contains("-text"))
        .unwrap_or(false);
    let raw = response.body.data().await.to_vec();
    let frames_bytes = if text {
        crate::full::grpc::base64_decode(std::str::from_utf8(&raw).map_err(|_| {
            Status::internal("grpc-web text response is not valid utf-8 base64")
        })?)
        .ok_or_else(|| Status::internal("grpc-web text response is not valid base64"))?
    } else {
        raw
    };
    let frames = wire::parse_frames(&frames_bytes)
        .map_err(|e| Status::internal(format!("malformed grpc-web response frames: {e}")))?;
    let mut messages = Vec::new();
    let mut status = Status::ok_message();
    for frame in frames {
        if frame.flag & wire::FLAG_TRAILERS != 0 {
            status = parse_trailer_text(frame.payload);
        } else {
            let payload = if frame.flag & wire::FLAG_COMPRESSED != 0 {
                gzip_decompress(frame.payload)?
            } else {
                frame.payload.to_vec()
            };
            messages.push(payload);
        }
    }
    Ok((messages, status))
}

/// gRPC-Web 尾帧文本解析：`grpc-status: N` / `grpc-message: ...` 行集
/// （grpc-message 按 gRPC 规范 percent-encoding 解码）。
fn parse_trailer_text(payload: &[u8]) -> Status {
    let text = String::from_utf8_lossy(payload);
    let mut code: Option<u32> = None;
    let mut message = String::new();
    for line in text.split(['\r', '\n']) {
        if let Some(value) = line.strip_prefix("grpc-status:") {
            code = value.trim().parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("grpc-message:") {
            message = super::client::percent_decode(value.trim());
        }
    }
    Status::new(code.unwrap_or(Status::UNKNOWN), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailer_text_parsing() {
        let st = parse_trailer_text(b"grpc-status: 0\r\n");
        assert!(st.is_ok());
        let st = parse_trailer_text(b"grpc-status: 5\r\ngrpc-message: no%20such\r\n");
        assert_eq!(st.code, Status::NOT_FOUND);
        assert_eq!(st.message, "no such");
        // 缺 grpc-status 行 = 未知状态
        let st = parse_trailer_text(b"something: else\r\n");
        assert_eq!(st.code, Status::UNKNOWN);
    }

    #[test]
    fn grpc_web_client_url_validation() {
        assert!(GrpcWebClient::connect("http://127.0.0.1:37001").is_ok());
        assert!(GrpcWebClient::connect("https://127.0.0.1:37001").is_err());
        assert!(GrpcWebClient::connect("ftp://x").is_err());
        assert!(GrpcWebClient::connect("not a url").is_err());
    }
}
