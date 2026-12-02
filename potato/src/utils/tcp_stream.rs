#![allow(async_fn_in_trait)]
use async_trait::async_trait;
use std::io::IoSlice;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
#[cfg(feature = "tls")]
use tokio_rustls::client::TlsStream as ClientTlsStream;
#[cfg(feature = "tls")]
use tokio_rustls::server::TlsStream as ServerTlsStream;

pub enum HttpStream {
    Tcp(TcpStream),
    #[cfg(feature = "tls")]
    ServerTls(ServerTlsStream<TcpStream>),
    #[cfg(feature = "tls")]
    ClientTls(ClientTlsStream<TcpStream>),
    DuplexStream(tokio::io::DuplexStream),
    /// 带预读取缓冲区的流，用于ACME挑战检测后继续处理HTTP请求
    WithPreRead {
        stream: Box<HttpStream>,
        pre_read_data: Vec<u8>,
    },
    /// 速率限制的流
    RateLimited(RateLimitedStream),
    /// HTTP/2 单流（RFC 8441 WebSocket over HTTP/2 专用）：包 h2 流的
    /// 收发半部，WebSocket 会话经字节流语义驱动 h2 DATA 帧
    #[cfg(feature = "http2")]
    H2(H2Stream),
}

impl HttpStream {
    pub fn from_tcp(s: TcpStream) -> Self {
        Self::Tcp(s)
    }

    #[cfg(feature = "tls")]
    pub fn from_server_tls(s: ServerTlsStream<TcpStream>) -> Self {
        Self::ServerTls(s)
    }

    #[cfg(feature = "tls")]
    pub fn from_client_tls(s: ClientTlsStream<TcpStream>) -> Self {
        Self::ClientTls(s)
    }

    pub fn from_duplex_stream(stream: tokio::io::DuplexStream) -> Self {
        HttpStream::DuplexStream(stream)
    }

    /// 包 h2 流收发半部（RFC 8441 WebSocket over HTTP/2 握手点使用）
    #[cfg(feature = "http2")]
    pub fn from_h2_stream(
        recv: h2::RecvStream,
        send: h2::SendStream<bytes::Bytes>,
    ) -> Self {
        Self::H2(H2Stream::new(recv, send))
    }

    /// 创建一个带预读取缓冲区的HttpStream
    pub fn with_pre_read(stream: HttpStream, pre_read_data: Vec<u8>) -> Self {
        HttpStream::WithPreRead {
            stream: Box::new(stream),
            pre_read_data,
        }
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
        Ok(match self {
            HttpStream::Tcp(s) => s.read(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => s.read(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => s.read(buf).await?,
            HttpStream::DuplexStream(s) => s.read(buf).await?,
            HttpStream::WithPreRead {
                stream,
                pre_read_data,
            } => {
                if !pre_read_data.is_empty() {
                    let len = std::cmp::min(pre_read_data.len(), buf.len());
                    buf[..len].copy_from_slice(&pre_read_data[..len]);
                    pre_read_data.drain(..len);
                    len
                } else {
                    // 使用内部match避免递归调用
                    match stream.as_mut() {
                        HttpStream::Tcp(s) => s.read(buf).await?,
                        #[cfg(feature = "tls")]
                        HttpStream::ServerTls(s) => s.read(buf).await?,
                        #[cfg(feature = "tls")]
                        HttpStream::ClientTls(s) => s.read(buf).await?,
                        HttpStream::DuplexStream(s) => s.read(buf).await?,
                        HttpStream::WithPreRead { .. } => {
                            // 不应该发生，WithPreRead不应该嵌套；
                            // 返回错误避免被当作 EOF 静默丢数据
                            return Err(anyhow::Error::msg(
                                "nested WithPreRead stream is not supported",
                            ));
                        }
                        HttpStream::RateLimited(s) => Box::pin(s.read(buf)).await?,
                        #[cfg(feature = "http2")]
                        HttpStream::H2(s) => s.read(buf).await?,
                    }
                }
            }
            HttpStream::RateLimited(s) => Box::pin(s.read(buf)).await?,
            // h2 流走 AsyncRead trait 形态（io::Result 由 anyhow ? 收编）
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => s.read(buf).await?,
        })
    }

    /// 直读进 Vec 备用容量（零拷贝零清零读路径）：`Vec` 的备用容量按未
    /// 初始化内存直写，省掉「栈缓冲 read + extend 中转拷贝」的每请求
    /// 一次 4KB 栈清零与一次 body 级 memcpy。WithPreRead 预读数据优先
    /// 吐出（一次性整段入 buf，长度不受调用方缓冲限制）；RateLimited
    /// 冷路径走节奏化 read（栈缓冲中转，限速流读侧本就带 pacing 成本）。
    pub async fn read_into_vec(&mut self, buf: &mut Vec<u8>) -> anyhow::Result<usize> {
        use tokio::io::AsyncReadExt as _;
        Ok(match self {
            HttpStream::Tcp(s) => s.read_buf(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => s.read_buf(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => s.read_buf(buf).await?,
            HttpStream::DuplexStream(s) => s.read_buf(buf).await?,
            HttpStream::WithPreRead {
                stream,
                pre_read_data,
            } => {
                if !pre_read_data.is_empty() {
                    let len = pre_read_data.len();
                    buf.extend_from_slice(pre_read_data);
                    pre_read_data.drain(..len);
                    len
                } else {
                    Box::pin(stream.read_into_vec(buf)).await?
                }
            }
            HttpStream::RateLimited(s) => {
                let mut tmp = [0u8; 4096];
                let n = Box::pin(s.read(&mut tmp)).await?;
                buf.extend_from_slice(&tmp[..n]);
                n
            }
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => s.read_buf(buf).await?,
        })
    }

    pub async fn write_all(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        match self {
            HttpStream::Tcp(s) => s.write_all(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => s.write_all(buf).await?,
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => s.write_all(buf).await?,
            HttpStream::DuplexStream(s) => s.write_all(buf).await?,
            HttpStream::WithPreRead { stream, .. } => match stream.as_mut() {
                HttpStream::Tcp(s) => s.write_all(buf).await?,
                #[cfg(feature = "tls")]
                HttpStream::ServerTls(s) => s.write_all(buf).await?,
                #[cfg(feature = "tls")]
                HttpStream::ClientTls(s) => s.write_all(buf).await?,
                HttpStream::DuplexStream(s) => s.write_all(buf).await?,
                HttpStream::WithPreRead { .. } => return Err(anyhow::Error::msg("nested WithPreRead stream is not supported")),
                HttpStream::RateLimited(s) => Box::pin(s.write_all(buf)).await?,
                #[cfg(feature = "http2")]
                HttpStream::H2(s) => s.write_all(buf).await?,
            },
            HttpStream::RateLimited(s) => Box::pin(s.write_all(buf)).await?,
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => s.write_all(buf).await?,
        }
        Ok(())
    }

    /// flush 必须在 `write_all` 之后由调用方显式执行：tokio-rustls 的
    /// AsyncWrite 允许 `write_all` 返回时仍有密文滞留内部缓冲（socket 发送
    /// 缓冲写满后不再前进），尾部数据若不 flush 永不出网——服务端按
    /// Content-Length 等不到完整请求体，部分上游服务对 >~64KiB 的请求
    /// 长挂 120s 后回 502。
    pub async fn flush(&mut self) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        match self {
            HttpStream::Tcp(s) => s.flush().await?,
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => s.flush().await?,
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => s.flush().await?,
            HttpStream::DuplexStream(s) => s.flush().await?,
            // WithPreRead / RateLimited 只出现在服务端 / ACME 路径，客户端
            // 请求发送不经过它们；h2 帧由连接任务驱动外发，无独立冲刷点
            HttpStream::WithPreRead { .. } | HttpStream::RateLimited(_) => {}
            #[cfg(feature = "http2")]
            HttpStream::H2(_) => {}
        }
        Ok(())
    }

    /// 隧道语义下的读写半部拆分：`tokio::io::split` 的薄封装（内部锁只在
    /// 单次 poll 内持有，读挂起即释放，双向并发不互饿）。依赖下方的
    /// AsyncRead/AsyncWrite trait 实现；RateLimited 变体读侧按 Unsupported
    /// 拒绝——限速连接升级为隧道等于绕过限速，按语义不支持。
    pub fn into_tunnel_halves(
        self,
    ) -> (
        tokio::io::ReadHalf<Self>,
        tokio::io::WriteHalf<Self>,
    ) {
        tokio::io::split(self)
    }

    pub async fn write_all_vectored2(&mut self, a: &[u8], b: &[u8]) -> anyhow::Result<()> {
        match self {
            HttpStream::Tcp(s) => write_all_vectored2_inner(s, a, b).await?,
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => write_all_vectored2_inner(s, a, b).await?,
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => write_all_vectored2_inner(s, a, b).await?,
            HttpStream::DuplexStream(s) => write_all_vectored2_inner(s, a, b).await?,
            HttpStream::WithPreRead { stream, .. } => match stream.as_mut() {
                HttpStream::Tcp(s) => write_all_vectored2_inner(s, a, b).await?,
                #[cfg(feature = "tls")]
                HttpStream::ServerTls(s) => write_all_vectored2_inner(s, a, b).await?,
                #[cfg(feature = "tls")]
                HttpStream::ClientTls(s) => write_all_vectored2_inner(s, a, b).await?,
                HttpStream::DuplexStream(s) => write_all_vectored2_inner(s, a, b).await?,
                HttpStream::WithPreRead { .. } => return Err(anyhow::Error::msg("nested WithPreRead stream is not supported")),
                HttpStream::RateLimited(s) => {
                    s.write_all(a).await?;
                    s.write_all(b).await?;
                }
                #[cfg(feature = "http2")]
                HttpStream::H2(s) => {
                    s.write_all(a).await?;
                    s.write_all(b).await?;
                }
            },
            HttpStream::RateLimited(s) => {
                s.write_all(a).await?;
                s.write_all(b).await?;
            }
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => {
                s.write_all(a).await?;
                s.write_all(b).await?;
            }
        }
        Ok(())
    }
}

async fn write_all_vectored2_inner<W: AsyncWrite + Unpin>(
    writer: &mut W,
    a: &[u8],
    b: &[u8],
) -> anyhow::Result<()> {
    let mut a_off = 0usize;
    let mut b_off = 0usize;
    loop {
        if a_off >= a.len() && b_off >= b.len() {
            return Ok(());
        }
        let n = if a_off < a.len() && b_off < b.len() {
            let bufs = [IoSlice::new(&a[a_off..]), IoSlice::new(&b[b_off..])];
            writer.write_vectored(&bufs).await?
        } else if a_off < a.len() {
            writer.write(&a[a_off..]).await?
        } else {
            writer.write(&b[b_off..]).await?
        };
        if n == 0 {
            return Err(anyhow::Error::msg("connection closed while writing"));
        }

        if a_off < a.len() {
            let a_rem = a.len() - a_off;
            if n < a_rem {
                a_off += n;
                continue;
            }
            a_off = a.len();
            b_off += n - a_rem;
        } else {
            b_off += n;
        }
    }
}

// ===== 标准 trait 形态（CONNECT 隧道读写半部拆分依赖）=====
//
// 委托各变体的 tokio poll 实现；WithPreRead 先吐预读缓冲再落到内层流。
// RateLimited 变体不支持 trait 形态：其节奏化读写在 poll 形态下无法
// 落地（需跨 await 的 sleep），且限速连接本就不该升级为隧道绕过限速。

impl tokio::io::AsyncRead for HttpStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // 全部变体无内部 Pin 投影需求（字段级 Unpin），get_mut 安全
        let this = self.get_mut();
        match this {
            HttpStream::Tcp(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            HttpStream::DuplexStream(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            HttpStream::WithPreRead {
                stream,
                pre_read_data,
            } => {
                if !pre_read_data.is_empty() {
                    let len = pre_read_data.len().min(buf.remaining());
                    buf.put_slice(&pre_read_data[..len]);
                    pre_read_data.drain(..len);
                    std::task::Poll::Ready(Ok(()))
                } else {
                    std::pin::Pin::new(&mut **stream).poll_read(cx, buf)
                }
            }
            HttpStream::RateLimited(_) => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "rate-limited stream does not support tunnel relay",
            ))),
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for HttpStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match this {
            HttpStream::Tcp(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            HttpStream::DuplexStream(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            HttpStream::WithPreRead { stream, .. } => {
                std::pin::Pin::new(&mut **stream).poll_write(cx, buf)
            }
            HttpStream::RateLimited(_) => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "rate-limited stream does not support tunnel relay",
            ))),
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            HttpStream::Tcp(s) => std::pin::Pin::new(s).poll_flush(cx),
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => std::pin::Pin::new(s).poll_flush(cx),
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => std::pin::Pin::new(s).poll_flush(cx),
            HttpStream::DuplexStream(s) => std::pin::Pin::new(s).poll_flush(cx),
            HttpStream::WithPreRead { stream, .. } => {
                std::pin::Pin::new(&mut **stream).poll_flush(cx)
            }
            HttpStream::RateLimited(_) => std::task::Poll::Ready(Ok(())),
            #[cfg(feature = "http2")]
            HttpStream::H2(_) => std::task::Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            HttpStream::Tcp(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            #[cfg(feature = "tls")]
            HttpStream::ServerTls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            #[cfg(feature = "tls")]
            HttpStream::ClientTls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            HttpStream::DuplexStream(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            HttpStream::WithPreRead { stream, .. } => {
                std::pin::Pin::new(&mut **stream).poll_shutdown(cx)
            }
            HttpStream::RateLimited(_) => std::task::Poll::Ready(Ok(())),
            #[cfg(feature = "http2")]
            HttpStream::H2(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

// ===== HTTP/2 单流适配器（RFC 8441 WebSocket over HTTP/2）=====
//
// 把 h2 流的接收半部（RecvStream）与发送半部（SendStream）包成
// AsyncRead/AsyncWrite 字节流语义，经 HttpStream::H2 变体接入后，
// WebSocket 会话（full::Websocket）与 h1 升级形态共用同一套帧层逻辑。
//
// - 读：poll_data 取 DATA 帧（取出即释放接收窗口，防客户端等
//   WINDOW_UPDATE 死锁），超出本次缓冲装不下的残余挂 pending 下次先吐；
//   流终结（END_STREAM 或连接关闭）返回 0 字节读出（EOF 语义）。
// - 写：reserve_capacity 登记本次写量 → poll_capacity 等发送窗口 →
//   send_data 按窗口量发送（流量控制感知，不做无界缓冲）。
// - 关：poll_shutdown / Drop 发空 DATA 帧 + END_STREAM 半关闭发送侧
//   （SendStream 被 drop 而未置 eos 会触发 RST，Drop 兜底保证正常收尾
//   的 WebSocket 连接以 eos 而非 RST 收束）。
#[cfg(feature = "http2")]
pub struct H2Stream {
    recv: h2::RecvStream,
    send: h2::SendStream<bytes::Bytes>,
    /// poll_data 取到但本次调用缓冲装不下的残余（AsyncRead 单次只读出
    /// buf 剩余量的字节）
    pending: Option<bytes::Bytes>,
}

#[cfg(feature = "http2")]
impl H2Stream {
    pub fn new(recv: h2::RecvStream, send: h2::SendStream<bytes::Bytes>) -> Self {
        Self {
            recv,
            send,
            pending: None,
        }
    }
}

#[cfg(feature = "http2")]
impl Drop for H2Stream {
    fn drop(&mut self) {
        // 正常收尾兜底：空 DATA + END_STREAM 半关闭发送侧。流已被 RST /
        // 连接已关 / 已置 eos 时该调用失败，静默吞掉（Drop 不得 panic）
        let _ = self.send.send_data(bytes::Bytes::new(), true);
    }
}

#[cfg(feature = "http2")]
impl tokio::io::AsyncRead for H2Stream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        // 上次残余优先吐出
        if let Some(chunk) = this.pending.as_mut() {
            let n = chunk.len().min(buf.remaining());
            let front = chunk.split_to(n);
            buf.put_slice(&front);
            if chunk.is_empty() {
                this.pending = None;
            }
            return std::task::Poll::Ready(Ok(()));
        }
        match this.recv.poll_data(cx) {
            std::task::Poll::Ready(Some(Ok(mut chunk))) => {
                if chunk.is_empty() {
                    // 空 DATA 帧不过账：消费掉继续等下一帧（立即重排本任务，
                    // 队列有限必收敛到非空帧或流终结）
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                }
                // 取出即释放接收窗口，否则客户端发满默认窗口（64KB）后
                // 等 WINDOW_UPDATE 形成死锁
                let _ = this.recv.flow_control().release_capacity(chunk.len());
                let n = chunk.len().min(buf.remaining());
                let front = chunk.split_to(n);
                buf.put_slice(&front);
                if !chunk.is_empty() {
                    this.pending = Some(chunk);
                }
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Err(std::io::Error::other(e))),
            // 流终结（END_STREAM 或连接关闭）：0 字节读出 = EOF
            std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

#[cfg(feature = "http2")]
impl tokio::io::AsyncWrite for H2Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            // 空写无语义（WS 帧头恒非空，不会走到这里）
            return std::task::Poll::Ready(Ok(0));
        }
        // 登记本次写量后等发送窗口：无窗口即挂起（h2 已登记 WINDOW_UPDATE
        // 唤醒）。poll_capacity 返回当前已分配的总窗口量，恒大于零
        this.send.reserve_capacity(buf.len());
        match this.send.poll_capacity(cx) {
            std::task::Poll::Ready(Some(Ok(cap))) => {
                let n = cap.min(buf.len());
                if n == 0 {
                    return std::task::Poll::Pending;
                }
                this.send
                    .send_data(bytes::Bytes::copy_from_slice(&buf[..n]), false)
                    .map_err(std::io::Error::other)?;
                std::task::Poll::Ready(Ok(n))
            }
            // 窗口通道终结（流被 RST / 连接关闭）
            std::task::Poll::Ready(_) => std::task::Poll::Ready(Err(
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "h2 send capacity closed"),
            )),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // h2 帧由连接任务驱动外发，无独立冲刷点
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        // 空 DATA + END_STREAM 半关闭发送侧；已 eos / 已被 RST 的重复调用
        // 失败按 Ok 收尾（幂等语义）
        let _ = this.send.send_data(bytes::Bytes::new(), true);
        std::task::Poll::Ready(Ok(()))
    }
}

#[async_trait]
pub trait VecU8Ext {
    async fn extend_by_streams(&mut self, stream: &mut HttpStream) -> anyhow::Result<usize>;
}

#[async_trait]
impl VecU8Ext for Vec<u8> {
    async fn extend_by_streams(&mut self, stream: &mut HttpStream) -> anyhow::Result<usize> {
        let mut tmp_buf = [0u8; 1024];
        let n = stream.read(&mut tmp_buf).await?;
        if n == 0 {
            return Err(anyhow::Error::msg("connection closed"));
        }
        self.extend(&tmp_buf[0..n]);
        Ok(n)
    }
}

/// 速率限制器 - 使用令牌桶算法
pub struct RateLimiter {
    /// 最大速率 (bits/sec)
    max_rate_bits_per_sec: u64,
    /// 当前令牌数 (bits)
    tokens: f64,
    /// 上次更新时间
    last_update: Instant,
}

impl RateLimiter {
    pub fn new(max_rate_bits_per_sec: u64) -> Self {
        Self {
            max_rate_bits_per_sec,
            tokens: (max_rate_bits_per_sec as f64) / 10.0, // 初始令牌：1/10秒的量
            last_update: Instant::now(),
        }
    }

    /// 预先扣减可用令牌，返回实际允许传输的位数
    pub fn reserve(&mut self, max_bits: u64) -> u64 {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_update);
        self.last_update = now;
        self.tokens = (self.tokens + self.max_rate_bits_per_sec as f64 * elapsed.as_secs_f64())
            .min(self.max_rate_bits_per_sec as f64);

        let available = self.tokens.floor().max(0.0) as u64;
        let bits = if max_bits >= 8 && available < 8 {
            0
        } else {
            max_bits.min(available)
        };
        self.tokens -= bits as f64;
        bits
    }

    /// 获取下一个可传输字节就绪的等待时间
    pub fn wait_time_for_token(&self) -> Duration {
        let deficit = if self.tokens >= 8.0 {
            0.0
        } else {
            8.0 - self.tokens
        };
        Duration::from_secs_f64(deficit / self.max_rate_bits_per_sec as f64)
    }
}

/// 速率限制的 HttpStream 包装器
pub struct RateLimitedStream {
    stream: Box<HttpStream>,
    inbound_limiter: Arc<Mutex<RateLimiter>>,
    outbound_limiter: Arc<Mutex<RateLimiter>>,
}

impl RateLimitedStream {
    pub fn new(
        stream: HttpStream,
        inbound_rate_bits_per_sec: u64,
        outbound_rate_bits_per_sec: u64,
    ) -> Self {
        Self {
            stream: Box::new(stream),
            inbound_limiter: Arc::new(Mutex::new(RateLimiter::new(inbound_rate_bits_per_sec))),
            outbound_limiter: Arc::new(Mutex::new(RateLimiter::new(outbound_rate_bits_per_sec))),
        }
    }

    pub fn into_inner(self) -> HttpStream {
        *self.stream
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
        let admitted_bits = loop {
            let mut limiter = self.inbound_limiter.lock().await;
            let bits = limiter.reserve((buf.len() * 8) as u64);
            if bits >= 8 {
                break bits;
            }
            let wait_time = limiter.wait_time_for_token();
            drop(limiter);
            tokio::time::sleep(wait_time).await;
        };

        let admitted_bytes = (admitted_bits / 8) as usize;

        // UFCS 显式走固有 read：Box<HttpStream> 接收器在 HttpStream 实现
        // AsyncRead 后会被 AsyncReadExt::read（io::Result）抢解析
        HttpStream::read(self.stream.as_mut(), &mut buf[..admitted_bytes]).await
    }

    pub async fn write_all(&mut self, buf: &[u8]) -> anyhow::Result<()> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let admitted_bits = loop {
                let mut limiter = self.outbound_limiter.lock().await;
                let bits = limiter.reserve(((buf.len() - offset) * 8) as u64);
                if bits >= 8 {
                    break bits;
                }
                let wait_time = limiter.wait_time_for_token();
                drop(limiter);
                tokio::time::sleep(wait_time).await;
            };

            let admitted_bytes = (admitted_bits / 8) as usize;
            self.stream
                .write_all(&buf[offset..offset + admitted_bytes])
                .await?;
            offset += admitted_bytes;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::RateLimiter;
    use std::time::Duration;

    #[test]
    fn reserve_truncates_to_available_tokens() {
        let mut limiter = RateLimiter::new(8_000);
        assert_eq!(limiter.reserve(1_600), 800);
        // 8 kb/s 下相邻语句间的调度间隔就可能补入令牌（1 bit 仅需 0.125ms），
        // 断言"再次整笔请求只会拿到远小于请求量的截断值"并预留约 100ms 的
        // 调度容差，而不是要求恰好为 0。
        assert!(limiter.reserve(8_000) < 800);
    }

    #[tokio::test]
    async fn reserve_refills_without_bulk_admission() {
        let mut limiter = RateLimiter::new(8_000);
        assert_eq!(limiter.reserve(800), 800);

        // 同上：排空初始令牌后不允许立即再次整笔放行；按 8 kb/s 计算，仅在
        // 相邻语句间出现 100ms 以上的调度停顿才会误报，容差约为此前的 800 倍。
        assert!(limiter.reserve(8_000) < 800);

        tokio::time::sleep(Duration::from_millis(125)).await;
        assert_eq!(limiter.reserve(800), 800);
    }
}

