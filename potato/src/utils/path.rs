/// 归一化挂载路径（挂载点即路径真源）：trim 首尾空白，空串归 "/"，
/// 补前导 '/'，去除多余尾随 '/'（根 "/" 保持不变）。
///
/// webrtc WS 信令 / whip_whep / jsonrpc / mcp / a2a / mercure / tus 七处
/// 挂载统一引用本函数（历史上各有本地实现，trim 与尾斜杠处理细节不一），
/// 语义以 webrtc/whip_whep 版为准。这些消费方全部在各自 feature 门控内，
/// 缩窄 feature 面（如 grpc/tls 等服务器端形态）构建时本函数不进面，
/// allow 防误报。
#[allow(dead_code)]
pub(crate) fn normalize_mount(mount: &str) -> String {
    let mut path = mount.trim().to_string();
    if path.is_empty() {
        return "/".to_string();
    }
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

pub(crate) fn strip_path_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() || prefix == "/" {
        return Some(path);
    }

    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return Some(path);
    }

    match path.strip_prefix(prefix) {
        Some("") => Some("/"),
        Some(suffix) if suffix.starts_with('/') => Some(suffix),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_mount, strip_path_prefix};

    #[test]
    fn normalize_mount_leading_trailing_slashes() {
        assert_eq!(normalize_mount("/rpc"), "/rpc");
        assert_eq!(normalize_mount("rpc"), "/rpc");
        assert_eq!(normalize_mount("/rpc/"), "/rpc");
        assert_eq!(normalize_mount("/rpc///"), "/rpc");
        assert_eq!(normalize_mount(" /rpc "), "/rpc");
        assert_eq!(normalize_mount(""), "/");
        assert_eq!(normalize_mount("  "), "/");
        assert_eq!(normalize_mount("/"), "/");
    }

    #[test]
    fn strips_only_complete_path_segments() {
        assert_eq!(strip_path_prefix("/api/user", "/api"), Some("/user"));
        assert_eq!(strip_path_prefix("/api", "/api"), Some("/"));
        assert_eq!(strip_path_prefix("/api/", "/api"), Some("/"));
        assert_eq!(strip_path_prefix("/api-v1/user", "/api"), None);
        assert_eq!(strip_path_prefix("/apifoo", "/api"), None);
    }

    #[test]
    fn handles_trailing_slash_and_root_prefixes() {
        assert_eq!(strip_path_prefix("/api/user", "/api/"), Some("/user"));
        assert_eq!(strip_path_prefix("/api", "/api/"), Some("/"));
        assert_eq!(strip_path_prefix("/api-v1", "/api/"), None);
        assert_eq!(strip_path_prefix("/api/user", "/"), Some("/api/user"));
        assert_eq!(strip_path_prefix("/", "/"), Some("/"));
        assert_eq!(strip_path_prefix("/api/user", ""), Some("/api/user"));
    }
}
