//! 轻量内存 Cookie jar（RFC 6265 简化子集，客户端挂载于 Session 自动收发）。
//!
//! 覆盖：name=value 解析、Domain/Path/Expires/Max-Age/Secure 属性、请求侧
//! domain+path+secure 匹配与 Cookie 头拼装。简化语义：不做 public-suffix
//! 校验（Domain 属性仅要求为请求 host 的后缀）；过期清理采取惰性策略
//! （匹配时剔除）；HttpOnly 与 SameSite 为服务端语义，客户端侧不参与判定。

use std::collections::HashMap;

/// 单条 Cookie 存储项
#[derive(Debug, Clone)]
struct Entry {
    value: String,
    /// 归属域（小写；未指定 Domain 时为请求 host 本身，仅精确匹配）
    domain: String,
    /// 归属路径前缀
    path: String,
    /// 仅经安全连接（https/wss）发送
    secure: bool,
    /// 过期 Unix 秒；None = 会话 Cookie（随 jar 存活）
    expires_secs: Option<i64>,
}

/// 内存 Cookie jar：(domain, path, name) → 存储项
#[derive(Debug, Default)]
pub struct CookieJar {
    entries: HashMap<(String, String, String), Entry>,
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// HTTP-date（IMF-fixdate）解析为 Unix 秒；解析失败返回 None（按会话
/// Cookie 处理）
fn parse_http_date(value: &str) -> Option<i64> {
    let s = value.trim();
    // 只支持 IMF-fixdate（`Sun, 06 Nov 1994 08:49:37 GMT`），其余 obsolete
    // 形态按会话 Cookie 降级
    let rest = s.split_once(' ')?.1.trim();
    let mut parts = rest.split(' ');
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()?.trim_end_matches(',') {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let m: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + sec)
}

/// days_from_civil（Howard Hinnant 算法）：公历日期 → 自 1970-01-01 天数
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp as i64 + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从响应捕获 Set-Cookie（含重复头）
    pub fn capture(
        &mut self,
        host: &str,
        _secure_conn: bool,
        request_path: &str,
        res: &crate::HttpResponse,
    ) {
        let mut cookies: Vec<String> = Vec::new();
        if let Some(v) = res.get_header("Set-Cookie") {
            cookies.push(v.to_string());
        }
        for (k, v) in &res.multi_headers {
            if k.as_ref().eq_ignore_ascii_case("set-cookie") {
                cookies.push(v.to_string());
            }
        }
        let now = now_unix_secs();
        for raw in cookies {
            let name = entry_name(&raw).to_string();
            if let Some(entry) = parse_set_cookie(&raw, host, request_path) {
                let key = (entry.domain.clone(), entry.path.clone(), name);
                if entry.expires_secs.is_some_and(|exp| exp <= now) {
                    // 已过期：删除既有条目（RFC 6265 §4.1.2 删除语义）
                    self.entries.remove(&key);
                } else {
                    self.entries.insert(key, entry);
                }
            }
        }
    }

    /// 拼装请求 Cookie 头值（无匹配时返回 None）
    pub fn cookie_header_for(&self, host: &str, path: &str, secure: bool) -> Option<String> {
        let host_lower = host.to_ascii_lowercase();
        let now = now_unix_secs();
        let mut pairs: Vec<(usize, String, String)> = Vec::new();
        for ((domain, cookie_path, name), entry) in &self.entries {
            if entry.expires_secs.is_some_and(|exp| exp <= now) {
                continue;
            }
            if entry.secure && !secure {
                continue;
            }
            // 域匹配：精确（host-only）或后缀（Domain 属性授予）
            if host_lower != *domain && !host_lower.ends_with(&format!(".{domain}")) {
                continue;
            }
            // 路径匹配：相等或为前缀且以 '/' 分界
            let path_ok = path == cookie_path
                || (path.starts_with(cookie_path.as_str())
                    && (cookie_path.ends_with('/')
                        || path.as_bytes().get(cookie_path.len()) == Some(&b'/')));
            if !path_ok {
                continue;
            }
            pairs.push((cookie_path.len(), name.clone(), entry.value.clone()));
        }
        if pairs.is_empty() {
            return None;
        }
        // RFC 6265 §5.4：长路径优先
        pairs.sort_by_key(|(len, _, _)| std::cmp::Reverse(*len));
        Some(
            pairs
                .into_iter()
                .map(|(_, n, v)| format!("{n}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// 清空 jar
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 当前条目数
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 取 Set-Cookie 首段的 cookie 名
fn entry_name(raw: &str) -> &str {
    raw.split(';')
        .next()
        .and_then(|seg| seg.split_once('='))
        .map(|(n, _)| n.trim())
        .unwrap_or("")
}

/// 解析单条 Set-Cookie（RFC 6265 §5.2 简化）：首段 name=value，其余为属性
fn parse_set_cookie(raw: &str, request_host: &str, request_path: &str) -> Option<Entry> {
    let mut segments = raw.split(';');
    let first = segments.next()?;
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut entry = Entry {
        value: value.trim().to_string(),
        domain: request_host.to_ascii_lowercase(),
        path: default_cookie_path(request_path),
        secure: false,
        expires_secs: None,
    };
    let mut max_age: Option<i64> = None;
    let mut expires: Option<i64> = None;
    for attr in segments {
        let attr = attr.trim();
        let (key, val) = match attr.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim().to_string()),
            None => (attr.to_ascii_lowercase(), String::new()),
        };
        match key.as_str() {
            "expires" => expires = parse_http_date(&val),
            "max-age" => max_age = val.parse::<i64>().ok(),
            "domain" => {
                let d = val.trim_start_matches('.').to_ascii_lowercase();
                if d.is_empty() {
                    continue;
                }
                // Domain 属性必须为请求 host 的后缀，否则按规范拒绝该 Cookie
                let host_lower = request_host.to_ascii_lowercase();
                if host_lower == d || host_lower.ends_with(&format!(".{d}")) {
                    entry.domain = d;
                } else {
                    return None;
                }
            }
            "path" => {
                if val.starts_with('/') {
                    entry.path = val;
                }
            }
            "secure" => entry.secure = true,
            // httponly / samesite / 未知属性：客户端侧不参与判定
            _ => {}
        }
    }
    if let Some(ma) = max_age {
        // Max-Age 优先于 Expires（含非正数 = 立即过期，交由 capture 删除）
        entry.expires_secs = Some(now_unix_secs() + ma);
    } else {
        entry.expires_secs = expires;
    }
    Some(entry)
}

/// 缺省路径 = 请求路径目录部分（RFC 6265 §5.1.4 简化：去掉末段）
fn default_cookie_path(request_path: &str) -> String {
    let path = if request_path.starts_with('/') {
        request_path
    } else {
        "/"
    };
    match path.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => format!("{dir}/"),
        // 根路径或无目录段
        _ => "/".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_res(set_cookie: &str) -> crate::HttpResponse {
        let mut res = crate::HttpResponse::new();
        res.append_header("Set-Cookie".into(), set_cookie.to_owned().into());
        res
    }

    #[test]
    fn basic_roundtrip() {
        let mut jar = CookieJar::new();
        jar.capture("example.com", false, "/a/b", &make_res("k=v; Path=/a"));
        let header = jar.cookie_header_for("example.com", "/a/c", false).unwrap();
        assert_eq!(header, "k=v");
        // 路径不匹配
        assert!(jar.cookie_header_for("example.com", "/b/c", false).is_none());
    }

    #[test]
    fn domain_attr_suffix_rules() {
        let mut jar = CookieJar::new();
        // 合法后缀授予
        jar.capture("a.example.com", false, "/", &make_res("k=v; Domain=example.com"));
        assert!(jar.cookie_header_for("b.example.com", "/", false).is_some());
        // 非后缀域拒绝
        let mut jar2 = CookieJar::new();
        jar2.capture("example.com", false, "/", &make_res("k=v; Domain=other.com"));
        assert!(jar2.cookie_header_for("example.com", "/", false).is_none());
    }

    #[test]
    fn max_age_and_expires() {
        let mut jar = CookieJar::new();
        jar.capture("example.com", false, "/", &make_res("k=v; Max-Age=3600"));
        assert!(jar.cookie_header_for("example.com", "/", false).is_some());
        // Max-Age=0 即删
        jar.capture("example.com", false, "/", &make_res("k=v; Max-Age=0"));
        assert!(jar.cookie_header_for("example.com", "/", false).is_none());
        // 非法日期降级为会话 Cookie
        let mut jar3 = CookieJar::new();
        jar3.capture("example.com", false, "/", &make_res("k=v; Expires=nonsense"));
        assert!(jar3.cookie_header_for("example.com", "/", false).is_some());
    }

    #[test]
    fn secure_flag_gates_plain_conn() {
        let mut jar = CookieJar::new();
        jar.capture("example.com", true, "/", &make_res("k=v; Secure"));
        assert!(jar.cookie_header_for("example.com", "/", false).is_none());
        assert!(jar.cookie_header_for("example.com", "/", true).is_some());
    }

    #[test]
    fn http_date_parse() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784111777)
        );
        assert_eq!(parse_http_date("nonsense"), None);
    }

    #[test]
    fn default_path_is_request_dir() {
        assert_eq!(default_cookie_path("/a/b/c"), "/a/b/");
        assert_eq!(default_cookie_path("/x"), "/");
        assert_eq!(default_cookie_path("relative"), "/");
    }
}
