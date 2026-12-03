//! 流媒体管理 API 端点：流列表与踢流，挂载 path 由接入方指定。

use std::sync::Arc;

use super::hub::{MediaHub, StreamInfo};
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// 管理 API 端点（挂载 path 由 use_media_api 指定，本模块只提供处理器）
pub struct MediaApiHandler {
    hub: MediaHub,
    mount: String,
}

impl MediaApiHandler {
    /// 构造（mount 归一化：补前导 '/'、去尾 '/'，空归 "/"）
    pub fn new(hub: MediaHub, mount: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            mount: normalize_mount(&mount.into()),
        })
    }

    /// 管线挂载入口：路径不匹配挂载前缀返回 `None`（回落管线），匹配则
    /// 完整处理并返回 `Some(res)`。
    ///
    /// - `GET {mount}/list` → JSON `Vec<StreamInfo>`
    /// - `POST {mount}/kick` → body JSON `{"path":"...","scope":"publisher"|"viewers"}`
    ///   → `200 {"kicked":true|n}`；path 不存在 404 文本
    /// - 其余 405 / 404
    pub async fn handle_request(&self, req: &mut HttpRequest) -> Option<HttpResponse> {
        let rest = req.url_path.as_str().strip_prefix(self.mount.as_str())?;
        // "/media" 挂载不得吃掉 "/mediaabc" 这类前缀相似路径
        let rest = match rest {
            "" => return Some(not_found()),
            r if r.starts_with('/') => r,
            _ => return None,
        };
        let response = match (req.method, rest) {
            (HttpMethod::GET, "/list") => self.handle_list().await,
            (HttpMethod::POST, "/kick") => self.handle_kick(req),
            (HttpMethod::GET, "/kick") | (HttpMethod::POST, "/list") => {
                HttpResponse::text("method not allowed").with_status(405)
            }
            _ => not_found(),
        };
        Some(response)
    }

    /// GET {mount}/list：流列表 JSON
    async fn handle_list(&self) -> HttpResponse {
        let streams: Vec<StreamInfo> = self.hub.streams().await;
        let body = serde_json::to_string(&streams).unwrap_or_else(|_| "[]".to_string());
        let mut res = HttpResponse::text(body).with_status(200);
        res.add_header("Content-Type".into(), "application/json".into());
        res
    }

    /// POST {mount}/kick：按 scope 踢发布者 / 观看者
    fn handle_kick(&self, req: &HttpRequest) -> HttpResponse {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&req.body[..]) else {
            return HttpResponse::text("body must be json {\"path\",\"scope\"}").with_status(400);
        };
        let Some(path) = value.get("path").and_then(serde_json::Value::as_str) else {
            return HttpResponse::text("missing \"path\" field").with_status(400);
        };
        let scope = value
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("publisher");
        if !self.hub.path_exists(path) {
            return HttpResponse::text("stream not found").with_status(404);
        }
        let body = match scope {
            "publisher" => format!(
                "{{\"kicked\":{}}}",
                self.hub.kick_publisher(path)
            ),
            "viewers" => format!("{{\"kicked\":{}}}", self.hub.kick_viewers(path)),
            other => {
                return HttpResponse::text(format!("unknown scope: {other}")).with_status(400);
            }
        };
        let mut res = HttpResponse::text(body).with_status(200);
        res.add_header("Content-Type".into(), "application/json".into());
        res
    }
}

/// 404 文本响应
fn not_found() -> HttpResponse {
    HttpResponse::text("not found").with_status(404)
}

/// 挂载 path 归一化：补前导 '/'、去尾 '/'，空归 "/"
fn normalize_mount(mount: &str) -> String {
    let trimmed = mount.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_normalization() {
        assert_eq!(normalize_mount("/media"), "/media");
        assert_eq!(normalize_mount("/media/"), "/media");
        assert_eq!(normalize_mount("media"), "/media");
        assert_eq!(normalize_mount(""), "/");
        assert_eq!(normalize_mount("/"), "/");
        assert_eq!(normalize_mount("///"), "/");
    }

    #[test]
    fn kick_body_shape_reference() {
        // kick 请求体的解析口径参考（handle_kick 内联实现）
        let value: serde_json::Value =
            serde_json::from_str(r#"{"path":"live/a","scope":"viewers"}"#).unwrap();
        assert_eq!(value.get("path").and_then(|v| v.as_str()), Some("live/a"));
        assert_eq!(
            value.get("scope").and_then(|v| v.as_str()),
            Some("viewers")
        );
        // scope 缺省 = publisher
        let value: serde_json::Value = serde_json::from_str(r#"{"path":"live/a"}"#).unwrap();
        assert_eq!(
            value
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("publisher"),
            "publisher"
        );
    }
}
