//! [`Streaming<T>`]：grpc 模块统一的响应流形态。
//!
//! 服务端经 [`Streaming::channel`] 构造并推送消息；客户端由传输层泵入
//! 解码后的消息。同时实现 `futures_core::Stream`（生态兼容）与原生
//! `recv()`（免 futures-util 依赖）。

use super::Status;
use futures_core::Stream;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// `Stream::poll_next` 的 await 包装（不引入 futures-util 的内部辅助）。
pub(crate) struct NextItem<'a, S: ?Sized> {
    stream: Pin<&'a mut S>,
}

impl<S: ?Sized + Stream> Future for NextItem<'_, S> {
    type Output = Option<S::Item>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        S::poll_next(self.stream.as_mut(), cx)
    }
}

pub(crate) fn next_item<S: ?Sized + Stream>(stream: Pin<&mut S>) -> NextItem<'_, S> {
    NextItem { stream }
}

/// `Stream<Item = Result<T, Status>>` 实现：服务端推送响应流、客户端消费
/// 服务端流。`recv()` 提供免 Stream trait 的拉取入口；流结束（对端关闭）
/// 返回 `None`。
pub struct Streaming<T> {
    rx: mpsc::Receiver<Result<T, Status>>,
}

impl<T> Streaming<T> {
    /// 构造一对（发送端, 响应流）。`buffer` 为通道缓冲大小。
    pub fn channel(buffer: usize) -> (mpsc::Sender<Result<T, Status>>, Streaming<T>) {
        let (tx, rx) = mpsc::channel(buffer.max(1));
        (tx, Streaming { rx })
    }

    pub(crate) fn from_receiver(rx: mpsc::Receiver<Result<T, Status>>) -> Self {
        Streaming { rx }
    }

    /// 拉取下一条消息；流结束返回 `None`。
    pub async fn recv(&mut self) -> Option<Result<T, Status>> {
        self.rx.recv().await
    }

    /// 非阻塞拉取。
    pub fn try_recv(&mut self) -> Option<Result<T, Status>> {
        self.rx.try_recv().ok()
    }

    /// 把原始字节流逐项映射成 `U`（生成客户端把 `Streaming<Vec<u8>>`
    /// 解码为 `Streaming<Resp>` 的内部通道）。映射失败即产生 `Err` 项。
    pub fn map_decode<U, F>(self, f: F) -> Streaming<U>
    where
        T: Send + 'static,
        U: Send + 'static,
        F: Fn(T) -> Result<U, Status> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(16);
        let mut inner = self.rx;
        tokio::spawn(async move {
            while let Some(item) = inner.recv().await {
                let mapped = match item {
                    Ok(v) => f(v),
                    Err(status) => Err(status),
                };
                if tx.send(mapped).await.is_err() {
                    break;
                }
            }
        });
        Streaming { rx }
    }
}

impl<T> Stream for Streaming<T> {
    type Item = Result<T, Status>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx).poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn channel_and_recv() {
        let (tx, mut s): (_, Streaming<u32>) = Streaming::channel(4);
        tx.send(Ok(1)).await.unwrap();
        tx.send(Err(Status::internal("x"))).await.unwrap();
        drop(tx);
        assert_eq!(s.recv().await, Some(Ok(1)));
        assert_eq!(s.recv().await, Some(Err(Status::internal("x"))));
        assert_eq!(s.recv().await, None);
    }

    #[tokio::test]
    async fn stream_trait_polling() {
        use std::task::{Poll, Waker};
        let (tx, s): (_, Streaming<u32>) = Streaming::channel(4);
        let mut pinned = std::pin::pin!(s);
        tx.send(Ok(7)).await.unwrap();
        drop(tx);
        // poll 到全部项并收尾
        let mut got = Vec::new();
        loop {
            match Pin::new(&mut *pinned).poll_next(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(Some(Ok(v))) => got.push(v),
                Poll::Ready(None) => break,
                Poll::Ready(Some(Err(e))) => panic!("unexpected: {e}"),
                Poll::Pending => std::thread::yield_now(),
            }
        }
        assert_eq!(got, vec![7]);
    }

    #[tokio::test]
    async fn try_recv_nonblocking() {
        let (tx, mut s): (_, Streaming<u32>) = Streaming::channel(4);
        assert_eq!(s.try_recv(), None);
        tx.send(Ok(3)).await.unwrap();
        assert_eq!(s.try_recv(), Some(Ok(3)));
    }
}
