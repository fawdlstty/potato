//! MASQUE CONNECT-UDP 客户端（RFC 9298）。
//!
//! h3 形态：`:protocol = connect-udp` 扩展 CONNECT（目标经 well-known 模板
//! `/.well-known/masque/udp/{target_host}/{target_port}/` 携带，IPv6 字面量
//! 的冒号转义为 `%3A`），UDP 载荷以 QUIC DATAGRAM 帧承载（HTTP 数据报 =
//! Quarter Stream ID + Context ID + 载荷，RFC 9297 §2.1 / RFC 9298 §5）。
//!
//! 与服务端 [`crate::server::masque::ConnectUdpSession`] 对称的低阶收发面
//! （`send_datagram` / `recv_datagram`）与高阶泵（`pump_to_udp`：自建 UDP
//! socket 直连目标端点双向搬运）。h2 形态受 h2 crate 客户端 API 阻塞
//! （无 `enable_connect_protocol`），h1 形态后续按需补（h3 形态为主用面）。

use anyhow::anyhow;
use h3_quinn::quinn;
use std::time::Duration;

use super::h3_connect::{self, H3Target};
use super::ClientTlsConfig;

/// RFC 9298 §3.4 目标模板前缀
const WELL_KNOWN_PREFIX: &str = "/.well-known/masque/udp/";

/// CONNECT-UDP 代理会话（h3 承载）
///
/// CONNECT 流（`connect_stream`）与会话存续绑定：流关闭即会话结束，由本
/// 结构持有直至 drop。
pub struct ConnectUdpClient {
    conn: quinn::Connection,
    /// CONNECT 流（仅持有保活：drop/finish 即会话结束，无读取面）
    _connect_stream: h3_connect::H3ConnectStream,
    /// h3 请求句柄保活：h3 driver 在最后一个 SendRequest 被 drop 后会
    /// 优雅关停连接（H3_NO_ERROR "Connection closed by client"），会话
    /// 期间必须持有
    _send_request: h3_connect::H3SendRequest,
    /// h3 driver 保活：代理端 h3 层全程看守 h3 控制流（任意一侧关键流
    /// 关闭即 H3_CLOSED_CRITICAL_STREAM 连级关停），driver 必须存续；
    /// drop 时 abort 释放任务
    driver_handle: h3_connect::H3DriverHandle,
    quarter_stream_id: u64,
    target_host: String,
    target_port: u16,
}

impl Drop for ConnectUdpClient {
    fn drop(&mut self) {
        self.driver_handle.abort();
    }
}

impl ConnectUdpClient {
    /// 经代理建立 CONNECT-UDP 会话（`proxy_url` 为代理的 h3 地址；
    /// https:// 常规 TLS，http:// 无加密形态仅限 loopback）
    pub async fn connect(
        proxy_url: &str,
        target_host: &str,
        target_port: u16,
    ) -> anyhow::Result<Self> {
        Self::connect_opts(proxy_url, target_host, target_port, None, None).await
    }

    /// 以自定义 TLS 配置建会话（自签名/内网 CA 场景）
    pub async fn connect_with_tls(
        proxy_url: &str,
        target_host: &str,
        target_port: u16,
        tls: ClientTlsConfig,
    ) -> anyhow::Result<Self> {
        Self::connect_opts(proxy_url, target_host, target_port, Some(tls), None).await
    }

    /// 完整建连入口（TLS 配置与建连超时可选）
    pub async fn connect_opts(
        proxy_url: &str,
        target_host: &str,
        target_port: u16,
        tls: Option<ClientTlsConfig>,
        connect_timeout: Option<Duration>,
    ) -> anyhow::Result<Self> {
        if target_port == 0 {
            anyhow::bail!("target port must be 1-65535");
        }
        let mut target: H3Target = h3_connect::parse_ext_connect_url(proxy_url)?;
        target.path = format!("{WELL_KNOWN_PREFIX}{}/{}{query}", escape_host(target_host), target_port, query = query_suffix(&target.path));

        let (conn, mut send_request, driver_handle) =
            h3_connect::connect_h3_extended(&target, tls.as_ref(), connect_timeout).await?;
        let (connect_stream, response) = h3_connect::send_extended_connect(
            &mut send_request,
            &target,
            h3::ext::Protocol::CONNECT_UDP,
        )
        .await?;
        if !response.status().is_success() {
            return Err(anyhow!(
                "CONNECT-UDP proxy rejected with status {}",
                response.status()
            ));
        }
        // RFC 9298 §3.5：成功响应须带 capsule-protocol: ?1
        let capsule_flag = response
            .headers()
            .get("capsule-protocol")
            .and_then(|v| v.to_str().ok());
        if capsule_flag != Some("?1") {
            return Err(anyhow!(
                "CONNECT-UDP response missing capsule-protocol: ?1 header"
            ));
        }
        // CONNECT 流是本连接首个客户端双向流（控制/qpack 流均为单向），
        // Quarter Stream ID = 流 ID / 4（RFC 9297 §2.1）
        let quarter_stream_id = connect_stream.id().index();
        Ok(Self {
            conn,
            _connect_stream: connect_stream,
            _send_request: send_request,
            driver_handle,
            quarter_stream_id,
            target_host: target_host.to_string(),
            target_port,
        })
    }

    /// 会话目标端点
    pub fn target(&self) -> (&str, u16) {
        (&self.target_host, self.target_port)
    }

    /// 关联 CONNECT 流的 Quarter Stream ID
    pub fn quarter_stream_id(&self) -> u64 {
        self.quarter_stream_id
    }

    /// 代理远端地址
    pub fn proxy_addr(&self) -> std::net::SocketAddr {
        self.conn.remote_address()
    }

    /// 应用层关闭会话
    pub fn close(&self, error_code: u32, reason: &str) {
        self.conn
            .close(quinn::VarInt::from_u32(error_code), reason.as_bytes());
    }

    /// drain：等待连接关闭
    pub async fn drain(&self) -> quinn::ConnectionError {
        self.conn.closed().await
    }

    /// 发送一个 UDP 数据报（Quarter Stream ID + Context ID 0 封装，
    /// RFC 9297 §2.1）；载荷允许为空
    pub fn send_datagram(&self, udp_payload: &[u8]) -> anyhow::Result<()> {
        let frame = crate::utils::capsule::encode_h3_datagram(self.quarter_stream_id, udp_payload)
            .ok_or_else(|| anyhow!("quarter stream id out of range"))?;
        self.conn
            .send_datagram(frame.into())
            .map_err(|e| anyhow!("failed to send datagram: {e}"))
    }

    /// 接收一个 UDP 数据报。非本会话 Quarter Stream ID 与未知 Context ID
    /// 的数据报按 RFC 9297 §2.1 / RFC 9298 §5 静默丢弃后继续等待。
    pub async fn recv_datagram(&self) -> anyhow::Result<Vec<u8>> {
        loop {
            let data = match self.conn.read_datagram().await {
                Ok(data) => data,
                Err(quinn::ConnectionError::ApplicationClosed(e)) => {
                    return Err(anyhow!("CONNECT-UDP session closed by application: {e}"))
                }
                Err(quinn::ConnectionError::ConnectionClosed(e)) => {
                    return Err(anyhow!("connection closed: {e}"))
                }
                Err(e) => return Err(anyhow!("failed to read datagram: {e}")),
            };
            match crate::utils::capsule::decode_h3_datagram(&data, self.quarter_stream_id) {
                Ok(Some(payload)) => return Ok(payload.to_vec()),
                Ok(None) => continue,
                Err(_) => return Err(anyhow!("malformed HTTP/3 datagram")),
            }
        }
    }

    /// 高阶便捷通道：自建 UDP socket 连接目标端点，隧道与 socket 双向搬运
    /// 直到任一侧结束（连接关闭 / UDP 出错）
    pub async fn pump_to_udp(&self) -> anyhow::Result<()> {
        // 目标为 IPv6 时本机需绑 v6 出口，否则 connect 无从路由
        let bind_addr = match self.target_host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(_)) => "[::]:0",
            _ => "0.0.0.0:0",
        };
        let udp = tokio::net::UdpSocket::bind(bind_addr).await?;
        udp.connect((self.target_host.as_str(), self.target_port))
            .await?;

        // quinn 连接级 datagram 队列由独立任务串行消费（select 取消重建
        // future 可能吞掉已出队的 QUIC 数据报），经 channel 交还本循环
        let (datagram_tx, mut datagram_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let conn = self.conn.clone();
        let quarter = self.quarter_stream_id;
        tokio::spawn(async move {
            loop {
                match conn.read_datagram().await {
                    Ok(data) => {
                        match crate::utils::capsule::decode_h3_datagram(&data, quarter) {
                            Ok(Some(payload)) => {
                                if datagram_tx.send(payload.to_vec()).await.is_err() {
                                    break;
                                }
                            }
                            // 非本会话数据报 / 未知 Context ID：静默丢弃
                            Ok(None) => continue,
                            Err(_) => break,
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let mut buf = vec![0u8; 65535];
        loop {
            tokio::select! {
                r = udp.recv(&mut buf) => match r {
                    Ok(n) => self.send_datagram(&buf[..n])?,
                    Err(e) => return Err(anyhow!("UDP recv failed: {e}")),
                },
                r = datagram_rx.recv() => match r {
                    Some(payload) => {
                        if udp.send(&payload).await.is_err() {
                            return Err(anyhow!("UDP send failed"));
                        }
                    }
                    // 读任务结束：会话通道断开
                    None => return Err(anyhow!("CONNECT-UDP session closed")),
                },
            }
        }
    }
}

/// 目标 host 进模板段：IPv6 字面量的冒号转义为 %3A（RFC 9298 §3.4）
fn escape_host(host: &str) -> String {
    if host.parse::<std::net::IpAddr>().is_ok() {
        host.replace(':', "%3A")
    } else {
        host.to_string()
    }
}

/// 保留代理 URL 的 query（若有），path 段替换为模板
fn query_suffix(path: &str) -> String {
    match path.split_once('?') {
        Some((_, q)) => format!("?{q}"),
        None => String::new(),
    }
}

#[cfg(all(test, feature = "masque"))]
mod tests {
    use super::*;

    /// 目标模板拼装：IPv6 冒号转义 + query 保留
    #[test]
    fn target_template_escaping() {
        assert_eq!(escape_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(escape_host("::1"), "%3A%3A1");
        // 非 IP 字面量（DNS 名）原样携带
        assert_eq!(escape_host("example.com"), "example.com");
        assert_eq!(query_suffix("/x"), "");
        assert_eq!(query_suffix("/x?a=b"), "?a=b");
    }

    /// 会话路径拼装整形态
    #[test]
    fn connect_path_template() {
        let host = escape_host("::1");
        let path = format!("{WELL_KNOWN_PREFIX}{host}/5353/");
        assert_eq!(path, "/.well-known/masque/udp/%3A%3A1/5353/");
    }
}
