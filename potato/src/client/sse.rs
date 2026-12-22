//! SSE 事件解析器（客户端消费侧基础件，W3C event-stream 语义）。
//!
//! 服务端三处 SSE 产出（Mercure / MCP / A2A stream）的对等消费面：
//! [`SseStream`] 把流式响应字节流拆为事件结构（event/data/id/retry 字段、
//! 多行 data 拼接、注释行跳过）；[`SseSubscriber`] 在其上叠加自动重连与
//! Last-Event-ID 回传。

use std::time::Duration;

use tokio::sync::mpsc;

use crate::{HttpResponse, HttpResponseBody};

/// 单个 SSE 事件
#[derive(Debug, Clone, Default)]
pub struct SseEvent {
    /// `event:` 字段（缺省 None，消费方按 "message" 语义处理）
    pub event: Option<String>,
    /// `data:` 字段（多行按出现顺序以 \n 拼接；无 data 字段的事件为空串）
    pub data: String,
    /// `id:` 字段（写入后持续有效，直至被下一条 id 覆盖）
    pub id: Option<String>,
    /// `retry:` 字段（重连等待毫秒数）
    pub retry: Option<Duration>,
}

/// 事件装配中间态（跨字节块持续）
#[derive(Default)]
struct PendingEvent {
    event: Option<String>,
    data_lines: Vec<String>,
    id: Option<String>,
    retry_ms: Option<u64>,
}

impl PendingEvent {
    fn take(&mut self) -> Option<SseEvent> {
        if self.data_lines.is_empty()
            && self.event.is_none()
            && self.id.is_none()
            && self.retry_ms.is_none()
        {
            return None;
        }
        let event = SseEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data_lines).join("\n"),
            id: self.id.clone(),
            retry: self.retry_ms.take().map(Duration::from_millis),
        };
        Some(event)
    }
}

/// SSE 事件流：流式响应字节流 → 事件结构迭代（跨块缓冲，字段解析按
/// W3C event-stream 规范：`field: value`、值前单空格剥离、冒号开头注释
/// 行跳过、空行派发事件）
pub struct SseStream {
    rx: mpsc::Receiver<Vec<u8>>,
    /// 字节缓冲（拆行后剩余部分留存）
    buf: Vec<u8>,
    /// 字节流是否已结束（rx 关闭且缓冲耗尽）
    done: bool,
    pending: PendingEvent,
    /// 最近一次事件的 id（Last-Event-ID 回传依据）
    last_id: Option<String>,
}

impl SseStream {
    pub fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            done: false,
            pending: PendingEvent::default(),
            last_id: None,
        }
    }

    /// 从流式响应取事件流（body 非 Stream 时报错：SSE 消费要求流式响应，
    /// 客户端对 event-stream 响应自动流转 Stream）
    pub fn from_response(res: &mut HttpResponse) -> anyhow::Result<Self> {
        match std::mem::replace(&mut res.body, HttpResponseBody::Data(Vec::new())) {
            HttpResponseBody::Stream(rx) => Ok(Self::new(rx)),
            HttpResponseBody::Data(_) | HttpResponseBody::Static { .. } => Err(anyhow::anyhow!(
                "response body is not a stream; SSE consumption requires a streamed response"
            )),
        }
    }

    /// 最近一次事件的 id（重连时作 Last-Event-ID 回传）
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_id.as_deref()
    }

    /// 取下一个事件；流结束返回 None
    pub async fn next_event(&mut self) -> anyhow::Result<Option<SseEvent>> {
        loop {
            // 缓冲内先尽量拆行派发
            if let Some(event) = self.drain_lines()? {
                return Ok(Some(event));
            }
            if self.done {
                // 流结束：残余 pending 无终止空行则按规范丢弃
                return Ok(None);
            }
            match self.rx.recv().await {
                Some(chunk) => self.buf.extend_from_slice(&chunk),
                None => self.done = true,
            }
        }
    }

    /// 从缓冲逐行解析；派发出事件时返回（缓冲剩余字节留存）
    fn drain_lines(&mut self) -> anyhow::Result<Option<SseEvent>> {
        while let Some(pos) = find_line_end(&self.buf) {
            // 行内容（不含行终止符）；剥离终止符
            let line_end = pos.0;
            let skip = pos.1;
            let line = String::from_utf8_lossy(&self.buf[..line_end]).into_owned();
            self.buf.drain(..line_end + skip);
            // UTF-8 BOM 仅允许流首行首
            let line = line.strip_prefix('\u{feff}').unwrap_or(&line);
            if line.is_empty() {
                // 空行 = 派发事件
                if let Some(event) = self.pending.take() {
                    if let Some(id) = &event.id {
                        self.last_id = Some(id.clone());
                    }
                    return Ok(Some(event));
                }
                continue;
            }
            if let Some(comment) = line.strip_prefix(':') {
                // 注释行（含心跳 keepalive）：忽略
                let _ = comment;
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line, ""),
            };
            match field {
                "event" => self.pending.event = Some(value.to_string()),
                "data" => self.pending.data_lines.push(value.to_string()),
                "id" => {
                    // id 含 NUL 按规范忽略
                    if !value.contains('\0') {
                        self.pending.id = Some(value.to_string());
                    }
                }
                "retry" => {
                    if let Ok(ms) = value.parse::<u64>() {
                        self.pending.retry_ms = Some(ms);
                    }
                }
                // 未知字段按规范忽略
                _ => {}
            }
        }
        Ok(None)
    }
}

/// 找下一个行终止符：返回 (行内容结束位, 终止符长度)。规范允许 CRLF / LF / CR
fn find_line_end(buf: &[u8]) -> Option<(usize, usize)> {
    for (i, b) in buf.iter().enumerate() {
        match b {
            b'\n' => return Some((i, 1)),
            b'\r' => {
                // CRLF 视为一个终止符；独立 CR 亦合法
                if buf.get(i + 1) == Some(&b'\n') {
                    return Some((i, 2));
                }
                return Some((i, 1));
            }
            _ => {}
        }
    }
    None
}

/// SSE 建连结果：区分传输层故障与 HTTP 层拒绝。传输层故障（TCP/TLS/请求
/// 超时等 IO 失败）是订阅场景的常态瞬态（弱网/代理重置/负载下端口抖动），
/// 按 retry 间隔自动重连；HTTP 层拒绝（非 2xx、非 event-stream 响应）是
/// 服务端明确表态，重连也不会更好，立即报错。
enum ConnectOutcome {
    Stream(SseStream),
    Transport(anyhow::Error),
    Rejected(anyhow::Error),
}

/// SSE 订阅会话：自动重连 + Last-Event-ID 回传（Mercure/MCP/A2A 等订阅
/// 场景的通用入口）。流断开（EOF/错误）及建连传输层失败后按 retry 间隔
/// 自动重连，重连请求自动携带 `Last-Event-ID` 头；`retry:` 字段更新等待
/// 间隔。HTTP 层拒绝（非 2xx / 非 event-stream）立即报错不重试。
pub struct SseSubscriber {
    url: String,
    headers: Vec<crate::Headers>,
    /// 断线重连等待（初始值，retry: 字段可覆盖）
    retry_delay: Duration,
    /// 当前活跃流
    stream: Option<SseStream>,
    /// 最近事件 id（断线重连回传 Last-Event-ID；id 字段按规范持续有效）
    last_event_id: Option<String>,
    /// 断线重连上限（0 = 无限重试；上限内重试失败即报错退出）
    max_retries: u32,
    retries_done: u32,
}

impl SseSubscriber {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
            retry_delay: Duration::from_secs(1),
            stream: None,
            last_event_id: None,
            max_retries: 0,
            retries_done: 0,
        }
    }

    /// 附加请求头（鉴权等；Last-Event-ID 由订阅器自动管理，勿重复设置）
    pub fn with_headers(mut self, headers: Vec<crate::Headers>) -> Self {
        self.headers = headers;
        self
    }

    /// 设置初始重连等待间隔
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// 设置断线重连上限（默认无限重试）
    pub fn with_max_retries(mut self, max: u32) -> Self {
        self.max_retries = max;
        self
    }

    /// 设置初始 Last-Event-ID（应用侧持久化的断点恢复：首连请求即携带该头，
    /// 服务端从该 id 之后续传）
    pub fn with_last_event_id(mut self, id: impl Into<String>) -> Self {
        self.last_event_id = Some(id.into());
        self
    }

    /// 当前最近事件的 id（应用侧持久化断点用；断线重连时自动回传该头）
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_event_id.as_deref()
    }

    /// 取下一个事件；断线与建连传输层失败自动重连（携带 Last-Event-ID），
    /// 超过重连上限或服务端 HTTP 层拒绝（非 2xx / 非 event-stream）时报错
    pub async fn next_event(&mut self) -> anyhow::Result<SseEvent> {
        loop {
            if self.stream.is_none() {
                match self.connect().await {
                    ConnectOutcome::Stream(stream) => self.stream = Some(stream),
                    ConnectOutcome::Transport(err) => {
                        self.stream = None;
                        self.backoff().await.map_err(|e| {
                            anyhow::anyhow!("sse connect failed: {err}; retry failed: {e}")
                        })?;
                    }
                    ConnectOutcome::Rejected(err) => return Err(err),
                }
            }
            let stream = self.stream.as_mut().expect("stream connected");
            match stream.next_event().await {
                Ok(Some(event)) => {
                    self.retries_done = 0;
                    if let Some(retry) = event.retry {
                        self.retry_delay = retry;
                    }
                    if event.id.is_some() {
                        self.last_event_id = event.id.clone();
                    }
                    return Ok(event);
                }
                Ok(None) => {
                    // 服务端关流：按重连策略续订
                    self.stream = None;
                    self.backoff().await?;
                }
                Err(err) => {
                    self.stream = None;
                    self.backoff()
                        .await
                        .map_err(|e| anyhow::anyhow!("sse stream error: {err}; retry failed: {e}"))?;
                }
            }
        }
    }

    async fn connect(&mut self) -> ConnectOutcome {
        let mut headers = self.headers.clone();
        if let Some(id) = &self.last_event_id {
            headers.push(crate::Headers::Custom((
                "Last-Event-ID".to_string(),
                id.clone(),
            )));
        }
        headers.push(crate::Headers::Custom((
            "Accept".to_string(),
            "text/event-stream".to_string(),
        )));
        let mut sess = crate::client::Session::new();
        let mut res = match sess.get(&self.url, headers).await {
            Ok(res) => res,
            // TCP/TLS/请求超时等传输层故障：按重连策略恢复
            Err(err) => return ConnectOutcome::Transport(err),
        };
        if res.http_code >= 300 {
            return ConnectOutcome::Rejected(anyhow::anyhow!(
                "sse subscribe failed with status {}",
                res.http_code
            ));
        }
        let content_type = res.get_header("Content-Type").unwrap_or("").to_string();
        if !content_type
            .split(';')
            .next()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return ConnectOutcome::Rejected(anyhow::anyhow!(
                "sse subscribe got non-event-stream content-type: {content_type}"
            ));
        }
        match SseStream::from_response(&mut res) {
            Ok(stream) => ConnectOutcome::Stream(stream),
            Err(err) => ConnectOutcome::Rejected(err),
        }
    }

    async fn backoff(&mut self) -> anyhow::Result<()> {
        if self.max_retries > 0 && self.retries_done >= self.max_retries {
            anyhow::bail!("sse retry limit reached ({} retries)", self.retries_done);
        }
        self.retries_done += 1;
        tokio::time::sleep(self.retry_delay).await;
        Ok(())
    }
}
