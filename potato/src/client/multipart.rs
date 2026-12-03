//! multipart/form-data 表单构造器（客户端发送侧，RFC 7578）。
//!
//! 字段 + 文件部件拼装（随机 boundary、Content-Disposition/Content-Type
//! 生成），与 [`crate::client::Session::post_multipart`] 直发配套。语义与
//! 服务端解析器（full 侧 multipart 解析）对齐：重复部件合法、name/filename
//! 经 HTML 规范转义（引号/CR/LF）。

const BOUNDARY_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// multipart/form-data 表单构造器
#[derive(Debug, Clone)]
pub struct MultipartForm {
    boundary: String,
    body: Vec<u8>,
}

/// name/filename 值转义（HTML 规范 §4.10.21.6：引号/CR/LF 以 %xx 形态内嵌）
fn escape_disposition_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("%22"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            _ => out.push(ch),
        }
    }
    out
}

impl Default for MultipartForm {
    fn default() -> Self {
        Self::new()
    }
}

impl MultipartForm {
    /// 新建表单（随机 24 字符 boundary）
    pub fn new() -> Self {
        let len = BOUNDARY_CHARS.len();
        let boundary: String = (0..24)
            .map(|_| BOUNDARY_CHARS[rand::random::<u32>() as usize % len] as char)
            .collect();
        Self::with_boundary(boundary)
    }

    /// 指定 boundary 构造（调用方保证不与部件内容冲突）
    pub fn with_boundary(boundary: impl Into<String>) -> Self {
        Self {
            boundary: boundary.into(),
            body: Vec::new(),
        }
    }

    /// 追加文本字段
    pub fn text(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                self.boundary,
                escape_disposition_value(name.as_ref()),
                value.as_ref()
            )
            .as_bytes(),
        );
        self
    }

    /// 追加文件部件
    pub fn file(
        mut self,
        name: impl AsRef<str>,
        filename: impl AsRef<str>,
        content_type: impl AsRef<str>,
        data: impl Into<Vec<u8>>,
    ) -> Self {
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                self.boundary,
                escape_disposition_value(name.as_ref()),
                escape_disposition_value(filename.as_ref()),
                content_type.as_ref()
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(&data.into());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// 追加任意部件（自定义头区 + 体）：如需特殊 Content-Type/头组合时用
    pub fn part(mut self, part_headers: impl AsRef<str>, data: impl AsRef<[u8]>) -> Self {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
        let headers = part_headers.as_ref();
        self.body.extend_from_slice(headers.as_bytes());
        if !headers.ends_with("\r\n\r\n") {
            if headers.ends_with("\r\n") {
                self.body.extend_from_slice(b"\r\n");
            } else {
                self.body.extend_from_slice(b"\r\n\r\n");
            }
        }
        self.body.extend_from_slice(data.as_ref());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// Content-Type 请求头值：`multipart/form-data; boundary=...`
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    /// 表单完整字节（含终结 boundary）
    pub fn as_bytes(&self) -> &[u8] {
        &self.body
    }

    /// 消费为完整请求体字节（追加终结 boundary）
    pub fn into_body(mut self) -> Vec<u8> {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        self.body
    }

    /// 是否未追加任何部件
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_text_and_file_parts() {
        let form = MultipartForm::with_boundary("BOUND")
            .text("field", "value")
            .file("f", "a.txt", "text/plain", b"hello".to_vec());
        let body = form.into_body();
        let text = String::from_utf8(body.clone()).unwrap();
        assert!(text.contains("--BOUND\r\n"));
        assert!(text.contains("Content-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n"));
        assert!(text.contains("name=\"f\"; filename=\"a.txt\""));
        assert!(text.contains("Content-Type: text/plain"));
        assert!(text.contains("hello"));
        assert!(text.ends_with("--BOUND--\r\n"));
    }

    #[test]
    fn escapes_disposition_quotes() {
        let form = MultipartForm::with_boundary("B").text("na\"me", "v");
        let text = String::from_utf8(form.as_bytes().to_vec()).unwrap();
        assert!(text.contains("name=\"na%22me\""));
    }

    #[test]
    fn random_boundary_unique_enough() {
        let a = MultipartForm::new();
        let b = MultipartForm::new();
        assert_ne!(a.content_type(), b.content_type());
        assert!(a.content_type().starts_with("multipart/form-data; boundary="));
    }
}
