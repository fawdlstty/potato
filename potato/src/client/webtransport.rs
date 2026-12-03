//! WebTransport 客户端（draft-02 会话语义补全）。
//!
//! 与既有实验性实现（[`super::http3`] 的 `WebTransport`，裸 quinn 直通）
//! 的差异：
//! - **标准会话建立**：扩展 CONNECT（`:protocol = webtransport`）经
//!   `h3::ext::Protocol` extensions 通道携带，且 h3 客户端开启
//!   `enable_datagram` + `enable_extended_connect` 协商（旧实现两者皆缺）；
//! - **会话 ID 与封装**：会话 ID = CONNECT 流的 QUIC Stream ID
//!   （draft-02 §2）。封装 API 的流首字节携带会话 ID varint（STREAM 头
//!   封装），数据报以会话 ID varint 为前缀；
//! - **会话生命周期**：`close`（应用层关闭）与 `drain`（等待连接关闭）。
//!
//! 兼容形态：potato 自带 h3 服务端的 WebTransport 处理为裸 quinn 直通
//! （无封装），与该形态互通使用 `*_raw` 系列方法（透传不加解封装）。
//! 封装 API 与 raw API 可并存使用，互不影响。
//!
//! 互通性限制（h3 0.0.8 上游能力缺口，待其公开 WebTransport 会话 API
//! 后收敛）：建会话后客户端 h3 driver 即退役（其 poll 会吞掉服务端发
//! 起流的接受队列并对服务端 bidi 判连接级错误），会话流面全走裸
//! quinn——对规范实现（wtransport/Chrome 等）客户端发起的流与数据报
//! 可互通，服务端发起的流无法接收。

use anyhow::anyhow;
use h3_quinn::quinn;
use std::time::Duration;

use super::h3_connect::{self, H3Target};
use super::ClientTlsConfig;

/// WebTransport 客户端会话
///
/// CONNECT 流（`connect_stream`）与会话存续绑定：流关闭即会话结束，
/// 故由本结构持有直至 drop。
pub struct WebTransportClient {
    conn: quinn::Connection,
    /// CONNECT 流（仅持有保活：drop/finish 即会话结束，无读取面）
    _connect_stream: h3_connect::H3ConnectStream,
    /// h3 请求句柄保活：h3 driver 在最后一个 SendRequest 被 drop 后会
    /// 优雅关停连接（H3_NO_ERROR "Connection closed by client"），会话
    /// 期间必须持有
    _send_request: h3_connect::H3SendRequest,
    session_id: u64,
}

impl WebTransportClient {
    /// 连接 WebTransport 服务器（https:// 常规 TLS；http:// 为无加密形态，
    /// 仅限 loopback，跳过证书校验）
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        Self::connect_opts(url, None, None).await
    }

    /// 以自定义 TLS 配置连接（自签名/内网 CA 场景：传
    /// `ClientTlsConfig::new().with_dangerous_skip_verification()` 等）
    pub async fn connect_with_tls(
        url: &str,
        tls: ClientTlsConfig,
    ) -> anyhow::Result<Self> {
        Self::connect_opts(url, Some(tls), None).await
    }

    /// 完整建连入口（TLS 配置与建连超时可选）
    pub async fn connect_opts(
        url: &str,
        tls: Option<ClientTlsConfig>,
        connect_timeout: Option<Duration>,
    ) -> anyhow::Result<Self> {
        let target: H3Target = h3_connect::parse_ext_connect_url(url)?;
        let (conn, mut send_request, driver_handle) =
            h3_connect::connect_h3_extended(&target, tls.as_ref(), connect_timeout).await?;
        let (connect_stream, response) = h3_connect::send_extended_connect(
            &mut send_request,
            &target,
            h3::ext::Protocol::WEB_TRANSPORT,
        )
        .await?;
        if !response.status().is_success() {
            return Err(anyhow!(
                "WebTransport session rejected with status {}",
                response.status()
            ));
        }
        // 会话 ID = CONNECT 流的 QUIC Stream ID（draft-02 §2）
        let session_id = connect_stream.id().into_inner();
        // h3 driver 立即退役（仅限裸 quinn 直通形态，potato 服务端在 WT
        // 分发后即冻结自身 h3 层、不再看守控制流）：其 poll 会吞掉服务端
        // 发起流的接受队列（未知 uni 类型一律 stop_sending 丢弃）、把
        // 服务端 bidi 判为连接级错误（H3_STREAM_CREATION_ERROR），会话
        // 后续流面全部走 raw quinn。SendRequest 句柄仍须持有：末个句柄
        // drop 会触发 h3 层关连接（对标准 h3 对端不得 abort，见模块文档
        // 互通性限制）
        driver_handle.abort();
        Ok(Self {
            conn,
            _connect_stream: connect_stream,
            _send_request: send_request,
            session_id,
        })
    }

    /// 会话 ID（CONNECT 流的 QUIC Stream ID，draft-02 §2）
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// 远端传输地址
    pub fn remote_addr(&self) -> std::net::SocketAddr {
        self.conn.remote_address()
    }

    /// 应用层关闭会话（关闭底层 QUIC 连接；reason 为 UTF-8 说明）
    pub fn close(&self, error_code: u32, reason: &str) {
        self.conn
            .close(quinn::VarInt::from_u32(error_code), reason.as_bytes());
    }

    /// drain：等待连接关闭（对端 close 或本端 close 后的关闭传播）
    pub async fn drain(&self) -> quinn::ConnectionError {
        self.conn.closed().await
    }

    // ---------- 封装流（draft-02：流首字节携带会话 ID varint） ----------

    /// 打开双向流（首字节自动携带会话 ID STREAM 头封装），返回
    /// (发送半部, 接收半部)，两侧均为纯载荷
    pub async fn open_bi(
        &self,
    ) -> anyhow::Result<(quinn::SendStream, quinn::RecvStream)> {
        let (mut send, recv) = self.conn.open_bi().await?;
        let mut header = Vec::with_capacity(8);
        h3_connect::push_varint(self.session_id, &mut header);
        send.write_all(&header)
            .await
            .map_err(|e| anyhow!("write session header failed: {e}"))?;
        Ok((send, recv))
    }

    /// 打开单向流（首字节自动携带会话 ID STREAM 头封装），返回发送半部
    pub async fn open_uni(&self) -> anyhow::Result<quinn::SendStream> {
        let mut send = self.conn.open_uni().await?;
        let mut header = Vec::with_capacity(8);
        h3_connect::push_varint(self.session_id, &mut header);
        send.write_all(&header)
            .await
            .map_err(|e| anyhow!("write session header failed: {e}"))?;
        Ok(send)
    }

    /// 接受服务端发起的双向流（读取并校验会话 ID STREAM 头后返回纯载荷
    /// 半部）；连接关闭返回 None
    pub async fn accept_bi(
        &self,
    ) -> anyhow::Result<Option<(quinn::SendStream, quinn::RecvStream)>> {
        match self.conn.accept_bi().await {
            Ok((send, mut recv)) => {
                let sid = h3_connect::read_varint_from(&mut recv).await?;
                if sid != self.session_id {
                    return Err(anyhow!(
                        "stream session id mismatch: got {sid}, expected {}",
                        self.session_id
                    ));
                }
                Ok(Some((send, recv)))
            }
            Err(quinn::ConnectionError::ApplicationClosed(_))
            | Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow!("failed to accept bidirectional stream: {e}")),
        }
    }

    /// 接受服务端发起的单向流（读取并校验会话 ID STREAM 头后返回接收半部）；
    /// 连接关闭返回 None
    pub async fn accept_uni(&self) -> anyhow::Result<Option<quinn::RecvStream>> {
        match self.conn.accept_uni().await {
            Ok(mut recv) => {
                let sid = h3_connect::read_varint_from(&mut recv).await?;
                if sid != self.session_id {
                    return Err(anyhow!(
                        "stream session id mismatch: got {sid}, expected {}",
                        self.session_id
                    ));
                }
                Ok(Some(recv))
            }
            Err(quinn::ConnectionError::ApplicationClosed(_))
            | Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow!("failed to accept unidirectional stream: {e}")),
        }
    }

    // ---------- 封装数据报（draft-02：载荷前缀会话 ID varint） ----------

    /// 发送数据报（前缀会话 ID varint 封装）
    pub fn send_datagram(&self, payload: &[u8]) -> anyhow::Result<()> {
        let mut frame = Vec::with_capacity(8 + payload.len());
        h3_connect::push_varint(self.session_id, &mut frame);
        frame.extend_from_slice(payload);
        self.conn
            .send_datagram(frame.into())
            .map_err(|e| anyhow!("failed to send datagram: {e}"))
    }

    /// 接收数据报（剥离会话 ID 前缀；非本会话前缀的数据报静默丢弃）。
    /// 连接关闭返回 Err。
    pub async fn recv_datagram(&self) -> anyhow::Result<Vec<u8>> {
        loop {
            let data = self.read_raw_datagram().await?;
            let Some(payload) = strip_session_prefix(&data, self.session_id) else {
                continue;
            };
            return Ok(payload.to_vec());
        }
    }

    // ---------- raw 直通形态（对无封装服务端，如 potato 自带 h3 服务端） ----------

    /// 打开双向流（裸 quinn 直通，无 STREAM 头封装）
    pub async fn open_bi_raw(&self) -> anyhow::Result<(quinn::SendStream, quinn::RecvStream)> {
        Ok(self.conn.open_bi().await?)
    }

    /// 打开单向流（裸 quinn 直通，无 STREAM 头封装）
    pub async fn open_uni_raw(&self) -> anyhow::Result<quinn::SendStream> {
        Ok(self.conn.open_uni().await?)
    }

    /// 接受服务端发起的双向流（裸直通；连接关闭返回 None）
    pub async fn accept_bi_raw(
        &self,
    ) -> anyhow::Result<Option<(quinn::SendStream, quinn::RecvStream)>> {
        match self.conn.accept_bi().await {
            Ok(pair) => Ok(Some(pair)),
            Err(quinn::ConnectionError::ApplicationClosed(_))
            | Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow!("failed to accept bidirectional stream: {e}")),
        }
    }

    /// 接受服务端发起的单向流（裸直通；连接关闭返回 None）
    pub async fn accept_uni_raw(&self) -> anyhow::Result<Option<quinn::RecvStream>> {
        match self.conn.accept_uni().await {
            Ok(recv) => Ok(Some(recv)),
            Err(quinn::ConnectionError::ApplicationClosed(_))
            | Err(quinn::ConnectionError::ConnectionClosed(_)) => Ok(None),
            Err(e) => Err(anyhow!("failed to accept unidirectional stream: {e}")),
        }
    }

    /// 发送数据报（裸直通，无前缀封装）
    pub fn send_datagram_raw(&self, payload: &[u8]) -> anyhow::Result<()> {
        self.conn
            .send_datagram(payload.to_vec().into())
            .map_err(|e| anyhow!("failed to send datagram: {e}"))
    }

    /// 接收数据报（裸直通；连接关闭返回 Err）
    pub async fn recv_datagram_raw(&self) -> anyhow::Result<Vec<u8>> {
        self.read_raw_datagram().await
    }

    async fn read_raw_datagram(&self) -> anyhow::Result<Vec<u8>> {
        let data = match self.conn.read_datagram().await {
            Ok(data) => data,
            Err(quinn::ConnectionError::ApplicationClosed(e)) => {
                return Err(anyhow!("session closed by application: {e}"))
            }
            Err(quinn::ConnectionError::ConnectionClosed(e)) => {
                return Err(anyhow!("connection closed: {e}"))
            }
            Err(e) => return Err(anyhow!("failed to read datagram: {e}")),
        };
        Ok(data.to_vec())
    }
}

/// 剥离数据报的会话 ID 前缀：前缀与会话匹配返回载荷，不匹配（其他会话的
/// 数据报）或格式畸形返回 None（调用方静默丢弃）
fn strip_session_prefix(data: &[u8], session_id: u64) -> Option<&[u8]> {
    let (sid, consumed) =
        crate::utils::capsule::decode_varint(data).ok()??;
    if sid != session_id {
        return None;
    }
    data.get(consumed..)
}

#[cfg(all(test, feature = "webtransport"))]
mod tests {
    use super::*;

    /// 会话 ID varint 封装：单字节（<64）与多字节形态的编解码往返
    #[test]
    fn session_prefix_roundtrip() {
        for sid in [0u64, 3, 63, 64, 300, 70_000, (1u64 << 30) + 7] {
            let mut frame = Vec::new();
            h3_connect::push_varint(sid, &mut frame);
            frame.extend_from_slice(b"payload");
            let stripped = strip_session_prefix(&frame, sid)
                .unwrap_or_else(|| panic!("prefix of session {sid} must strip"));
            assert_eq!(stripped, b"payload");
            // 其他会话的报文必须被丢弃（None）
            assert!(strip_session_prefix(&frame, sid + 1).is_none());
        }
    }

    /// 畸形/空数据报不 panic，一律丢弃
    #[test]
    fn session_prefix_malformed_discarded() {
        assert!(strip_session_prefix(&[], 1).is_none());
        // 截断的 varint（首字节声明 8 字节但只有 2 字节）
        let truncated = vec![0xC0u8, 0x01];
        assert!(strip_session_prefix(&truncated, 1).is_none());
    }
}
