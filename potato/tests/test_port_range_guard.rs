#![cfg(feature = "std")]
/// CI 端口段守卫：集成测试的固定端口必须避开 Linux 临时端口范围。
///
/// CI（ubuntu-latest）默认 net.ipv4.ip_local_port_range = 32768-60999，
/// 并行测试的出站连接由内核在该范围内随机分配临时端口；测试固定端口一旦
/// 落入该范围，bind 报 Address already in use。本地 Windows 的临时端口
/// 范围（49152 起）与之不重叠，本地 cargo test 测不出——曾导致 CI 偶发
/// 失败而本地全绿。新增测试端口时选 1024-32767 之间的空隙段。
use std::path::PathBuf;

const LINUX_EPHEMERAL_MIN: u16 = 32_768;
const LINUX_EPHEMERAL_MAX: u16 = 60_999;

/// 从数字开头处读取 4-5 位端口字面量
fn read_port(s: &str) -> Option<u16> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 || digits.len() > 5 {
        return None;
    }
    digits.parse().ok()
}

/// 提取测试源码中的端口字面量：地址字符串、端口计数器起点、port 赋值
fn extract_ports(src: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    // 模式 1："127.0.0.1:NNNN"（const 地址、URL 内嵌端口）
    let mut rest = src;
    while let Some(pos) = rest.find("127.0.0.1:") {
        let after = &rest[pos + "127.0.0.1:".len()..];
        if let Some(p) = read_port(after) {
            ports.push(p);
        }
        rest = &rest[pos + "127.0.0.1:".len()..];
    }
    // 模式 2：AtomicU16::new(NNNN)（端口计数器起点）
    let mut rest = src;
    while let Some(pos) = rest.find("AtomicU16::new(") {
        let after = &rest[pos + "AtomicU16::new(".len()..];
        if let Some(p) = read_port(after) {
            ports.push(p);
        }
        rest = after;
    }
    // 模式 3：port/PORT 独立词后跟 ": NNNN" 或 "= NNNN"
    let bytes = src.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = src[search_from..].find(['p', 'P']) {
        let pos = search_from + rel;
        search_from = pos + 1;
        let word = if src[pos..].starts_with("port") {
            "port"
        } else if src[pos..].starts_with("PORT") {
            "PORT"
        } else {
            continue;
        };
        // 独立词：前一个字符不能是标识符字符
        if pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
            continue;
        }
        let after_word = &src[pos + word.len()..];
        let trimmed = after_word.trim_start();
        // 单 '=' 或 ':'（跳过 '==' 比较）
        let op_ch = trimmed.chars().next();
        let is_assign = op_ch == Some(':')
            || (op_ch == Some('=') && !trimmed[1..].starts_with('='));
        if is_assign {
            if let Some(p) = read_port(trimmed[1..].trim_start()) {
                ports.push(p);
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

#[test]
fn test_fixed_ports_outside_linux_ephemeral_range() {
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut violations: Vec<String> = Vec::new();
    let mut entries = std::fs::read_dir(&tests_dir).expect("read tests dir");
    while let Some(Ok(entry)) = entries.next() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read test source");
        for port in extract_ports(&src) {
            if (LINUX_EPHEMERAL_MIN..=LINUX_EPHEMERAL_MAX).contains(&port) {
                violations.push(format!(
                    "{} uses port {} inside Linux ephemeral range; pick a port below {}",
                    path.display(),
                    port,
                    LINUX_EPHEMERAL_MIN
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "test ports collide with Linux ephemeral ports (CI-only failure):\n{}",
        violations.join("\n")
    );
}
