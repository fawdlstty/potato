#![allow(non_camel_case_types)]
#![cfg(feature = "http2")]

use super::SERVER_STR;
use super::{build_response, content_type_is_event_stream, define_client_method};
use super::{define_session_method, http_method_of};
use crate::utils::refstr::Headers;
use crate::{HttpMethod, HttpRequest, HttpResponse, HttpResponseBody};
use anyhow::anyhow;
use bytes::Bytes;
use std::str::FromStr;
use tokio::sync::mpsc;

type H2Sender = h2::client::SendRequest<Bytes>;

pub struct H2SessionImpl {
    pub unique_host: (String, u16),
    pub sender: H2Sender,
    pub conn_handle: tokio::task::JoinHandle<()>,
}

impl H2SessionImpl {
    /// TLS + ALPN h2 会话（既有语义，get!/post! 等 h2 客户端入口使用）
    pub async fn new(host: String, port: u16) -> anyhow::Result<Self> {
        let tls_stream = super::connect_host_tls(&host, port, &[b"h2"]).await?;

        // 执行 HTTP/2 握手
        let (sender, connection) = h2::client::handshake(tls_stream).await?;

        // 启动连接驱动任务
        let conn_handle = tokio::spawn(async move {
            let _ = connection.await;
        });

        Ok(H2SessionImpl {
            unique_host: (host, port),
            sender,
            conn_handle,
        })
    }

    /// 明文 h2c prior knowledge 会话（gRPC h2c 等内网明文 h2 场景）
    pub async fn new_plaintext(host: String, port: u16) -> anyhow::Result<Self> {
        use tokio::net::TcpStream;

        let tcp_stream = TcpStream::connect((host.as_str(), port)).await?;
        let _ = tcp_stream.set_nodelay(true);

        let (sender, connection) = h2::client::handshake(tcp_stream).await?;

        let conn_handle = tokio::spawn(async move {
            let _ = connection.await;
        });

        Ok(H2SessionImpl {
            unique_host: (host, port),
            sender,
            conn_handle,
        })
    }
}

pub struct H2Session {
    pub sess_impl: Option<H2SessionImpl>,
}

impl Default for H2Session {
    fn default() -> Self {
        Self::new()
    }
}

impl H2Session {
    pub fn new() -> Self {
        Self { sess_impl: None }
    }

    async fn new_request(
        &mut self,
        method: HttpMethod,
        url: &str,
    ) -> anyhow::Result<(HttpRequest, &mut H2SessionImpl)> {
        let (mut req, use_ssl, port) = HttpRequest::from_url(url, method)?;
        if !use_ssl {
            return Err(anyhow!("HTTP/2 requires TLS connection"));
        }

        let host = url
            .parse::<http::Uri>()?
            .host()
            .unwrap_or("127.0.0.1")
            .to_string();

        let mut is_same_host = false;
        if let Some(sess_impl) = &mut self.sess_impl {
            let (host1, port1) = &sess_impl.unique_host;
            if (host1, port1) == (&host, &port) {
                is_same_host = true;
            }
        }

        if !is_same_host {
            // 如果已有连接，先关闭
            if let Some(old_impl) = self.sess_impl.take() {
                old_impl.conn_handle.abort();
            }
            self.sess_impl = Some(H2SessionImpl::new(host, port).await?);
        }

        req.apply_header(Headers::User_Agent(SERVER_STR.clone()));
        req.version = 20; // HTTP/2 version

        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;

        Ok((req, sess_impl))
    }

    async fn do_request(&mut self, req: HttpRequest) -> anyhow::Result<HttpResponse> {
        let sess_impl = self
            .sess_impl
            .as_mut()
            .ok_or_else(|| anyhow!("session implementation not initialized"))?;

        // 构建 HTTP/2 请求
        let uri_str = format!("https://{}{}", sess_impl.unique_host.0, req.url_path);
        let uri: http::Uri = if !req.url_query.is_empty() {
            format!("{uri_str}{}", req.query_string()).parse()?
        } else {
            uri_str.parse()?
        };

        let method_str = http_method_of(&req.method);

        let mut builder = http::Request::builder().method(method_str).uri(uri);

        // 添加请求头
        for (key, value) in req.headers.iter() {
            if let (Ok(name), Ok(val)) = (
                http::header::HeaderName::from_str(key.to_str()),
                http::HeaderValue::from_str(value.as_ref()),
            ) {
                builder = builder.header(name, val);
            }
        }

        let has_body = !req.body.is_empty();
        let request = builder.body(())?;

        // 发送请求
        let (response_future, stream) = sess_impl.sender.send_request(request, !has_body)?;

        // 如果有请求体，发送数据
        if has_body {
            let mut send_stream = stream;
            send_stream
                .send_data(Bytes::from(req.body.to_vec()), true)
                .map_err(|e| anyhow!("Failed to send request body: {e}"))?;
        }

        // 等待响应
        let response = response_future.await?;
        let status = response.status().as_u16();
        let response_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let name_str = name.to_string();
                let value_str = value.to_str().ok()?.to_string();
                Some((name_str, value_str))
            })
            .collect();

        // 检查是否是 SSE 响应
        let is_sse = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| content_type_is_event_stream(value))
            .unwrap_or(false);

        if is_sse {
            // 处理 SSE 流式响应
            let (tx, rx) = mpsc::channel(64);
            let mut body = response.into_body();

            tokio::spawn(async move {
                while let Some(chunk_result) = body.data().await {
                    match chunk_result {
                        Ok(chunk) => {
                            if tx.send(chunk.to_vec()).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });

            Ok(build_response(
                status,
                &response_headers,
                HttpResponseBody::Stream(rx),
            ))
        } else {
            // 处理普通响应
            let max_body_bytes = crate::global_config::ServerConfig::get_max_body_bytes();
            let mut body = response.into_body();
            let mut body_data = Vec::new();
            while let Some(chunk_result) = body.data().await {
                let chunk = chunk_result?;
                body_data.extend_from_slice(&chunk);
                if body_data.len() > max_body_bytes {
                    return Err(anyhow!(
                        "response body too large: exceeds {max_body_bytes} bytes"
                    ));
                }
            }

            Ok(build_response(
                status,
                &response_headers,
                HttpResponseBody::Data(body_data),
            ))
        }
    }

    define_session_method!(do_request, new_request, get, GET);
    define_session_method!(do_request, new_request, post, post_json, post_json_str, POST);
    define_session_method!(do_request, new_request, put, put_json, put_json_str, PUT);
    define_session_method!(do_request, new_request, delete, DELETE);
    define_session_method!(do_request, new_request, head, HEAD);
    define_session_method!(do_request, new_request, options, OPTIONS);
    define_session_method!(do_request, new_request, patch, PATCH);
    define_session_method!(do_request, new_request, connect, CONNECT);
    define_session_method!(do_request, new_request, trace, TRACE);
}

define_client_method!(H2Session, get);
define_client_method!(H2Session, post, post_json, post_json_str);
define_client_method!(H2Session, put, put_json, put_json_str);
define_client_method!(H2Session, delete);
define_client_method!(H2Session, head);
define_client_method!(H2Session, options);
define_client_method!(H2Session, patch);
define_client_method!(H2Session, connect);
define_client_method!(H2Session, trace);
