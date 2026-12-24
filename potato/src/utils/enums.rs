use hipstr::HipStr;

#[derive(Clone, Debug, PartialEq)]
pub enum HttpConnection {
    KeepAlive,
    Close,
    Upgrade,
}

impl HttpConnection {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(val: &str) -> Option<Self> {
        // 单 token 快路径：无逗号时免 split 迭代器与多段扫描，逐个
        // len 优先的 eq_ignore_ascii_case 直判。语义与下方多 token 循环
        // 完全一致：单 token 下 Upgrade/Close/Keep-Alive 的优先级规则
        // 退化为逐个判别，结果相同；全空白 token 同样返回 None。
        if !val.contains(',') {
            let token = val.trim();
            return if token.eq_ignore_ascii_case("Upgrade") {
                Some(Self::Upgrade)
            } else if token.eq_ignore_ascii_case("Close") {
                Some(Self::Close)
            } else if token.eq_ignore_ascii_case("Keep-Alive") {
                Some(Self::KeepAlive)
            } else {
                None
            };
        }
        // 优先级：Upgrade > Close > Keep-Alive。
        // 升级期间连接必须保持（Upgrade 压过 Close）；只要出现 close
        // 该连接最终就会关闭（Close 压过 keep-alive）。
        let mut saw_close = false;
        let mut saw_keep_alive = false;
        for token in val
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if token.eq_ignore_ascii_case("Upgrade") {
                return Some(Self::Upgrade);
            }
            if token.eq_ignore_ascii_case("Close") {
                saw_close = true;
            }
            if token.eq_ignore_ascii_case("Keep-Alive") {
                saw_keep_alive = true;
            }
        }
        if saw_close {
            return Some(Self::Close);
        }
        if saw_keep_alive {
            return Some(Self::KeepAlive);
        }
        None
    }
}

#[derive(PartialEq, Debug)]
pub enum HttpContentType<'a> {
    ApplicationJson,
    ApplicationXWwwFormUrlencoded,
    MultipartFormData(HipStr<'a>),
}

impl<'a> HttpContentType<'a> {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(val: &str) -> Option<Self> {
        // 取 media type 本体（忽略 ;charset=utf-8 等参数）再匹配
        let media_type = val.split(';').next()?.trim();
        match media_type.len() {
            16 if media_type.eq_ignore_ascii_case("application/json") => {
                Some(Self::ApplicationJson)
            }
            19 if media_type.starts_with("multipart/form-data") => {
                let boundary = val.split_once("boundary=")?.1;
                let boundary = boundary.split(';').next()?.trim();
                // boundary 允许带引号（boundary="abc"），剥掉；空 boundary
                // 会退化成按 "--" 乱切，直接拒绝
                let boundary = boundary
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                    .unwrap_or(boundary);
                // RFC 2046 §5.1.1：boundary 至多 70 字节，字符集限定
                // bcharsnospace（字母数字与 ' ( ) + _ , - . / : = ?），中段
                // 可穿插空格但末字符不可为空格；非法形态（如含 @）拒绝解析
                if boundary.is_empty()
                    || boundary.len() > 70
                    || boundary.ends_with(' ')
                    || !boundary.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || matches!(
                                b,
                                b'\'' | b'(' | b')' | b'+' | b'_' | b',' | b'-' | b'.' | b'/'
                                    | b':' | b'=' | b'?' | b' '
                            )
                    })
                {
                    return None;
                }
                Some(Self::MultipartFormData(HipStr::from(boundary)))
            }
            33 if media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") => {
                Some(Self::ApplicationXWwwFormUrlencoded)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_boundary_char_validation() {
        // 合法：字母数字与 RFC 允许符号、带引号形态
        let cases_ok = [
            "x",
            "another-boundary",
            "quoted:boundary",
            "benchmark-boundary",
            "'()+_,-./=? mixed",
            "a b c",
            "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJ",
        ];
        for boundary in cases_ok {
            assert!(
                matches!(
                    HttpContentType::from_str(&format!(
                        "multipart/form-data; boundary={boundary}"
                    )),
                    Some(HttpContentType::MultipartFormData(_))
                ),
                "boundary {boundary:?} should parse"
            );
        }

        // 非法：RFC 2046 之外的字符（@）、引号残留、引号内末尾空格、超长、空
        let cases_reject = [
            "a@b",
            "\"a@b\"",
            "\"a",
            "\"ends-with-space \"",
            &"x".repeat(71),
            "",
        ];
        for boundary in cases_reject {
            let raw = format!("multipart/form-data; boundary={boundary}");
            assert_eq!(
                HttpContentType::from_str(&raw),
                None,
                "boundary {boundary:?} should be rejected"
            );
        }

        // 非 multipart 媒体类型不受影响
        assert_eq!(
            HttpContentType::from_str("application/json"),
            Some(HttpContentType::ApplicationJson)
        );
        assert_eq!(HttpContentType::from_str("text/plain"), None);
    }
}
