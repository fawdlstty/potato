//! gRPC 响应流形态：直接复用 tokio 标准 `mpsc` 通道，零自定义类型。
//!
//! [`Streaming<T>`] 只是 [`tokio::sync::mpsc::Receiver`] 的类型别名（元素
//! 为 [`Result<T>`]）；服务端经 [`tokio::sync::mpsc::channel`] 构造并推送
//! 消息，客户端由传输层泵入解码后的消息。需要 `Stream` trait 的生态接口
//! 用 `tokio_stream::wrappers::ReceiverStream` 包一层即可。

use super::Result;
use tokio::sync::mpsc;

/// server-streaming 响应流：tokio 标准 mpsc 接收端（元素 `Result<T>`，
/// `Err` 即流内 Status；发送端全部 drop 后流结束）。生成 service trait 的
/// streaming 方法签名 `Result<Streaming<T>>` 即本类型。
pub type Streaming<T> = mpsc::Receiver<Result<T>>;

/// 逐项映射原始字节流（生成客户端把 `Streaming<Vec<u8>>` 解码为
/// `Streaming<Resp>`、服务端 finish 把 `Streaming<Msg>` 编码为
/// `Streaming<Vec<u8>>` 的内部通道）。映射失败即产生 `Err` 项。
pub fn map_decode<T, U, F>(mut rx: Streaming<T>, f: F) -> Streaming<U>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(T) -> Result<U> + Send + 'static,
{
    let (tx, new_rx) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let mapped = match item {
                Ok(v) => f(v),
                Err(status) => Err(status),
            };
            if tx.send(mapped).await.is_err() {
                break;
            }
        }
    });
    new_rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Status;

    #[tokio::test]
    async fn channel_and_recv() {
        let (tx, mut rx): (_, Streaming<u32>) = mpsc::channel(4);
        tx.send(Ok(1)).await.unwrap();
        tx.send(Err(Status::internal("x"))).await.unwrap();
        drop(tx);
        assert_eq!(rx.recv().await, Some(Ok(1)));
        assert_eq!(rx.recv().await, Some(Err(Status::internal("x"))));
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn try_recv_nonblocking() {
        let (tx, mut rx): (_, Streaming<u32>) = mpsc::channel(4);
        assert!(rx.try_recv().is_err());
        tx.send(Ok(3)).await.unwrap();
        assert_eq!(rx.try_recv(), Ok(Ok(3)));
    }

    #[tokio::test]
    async fn map_decode_forwards_and_maps() {
        let (tx, rx): (_, Streaming<u32>) = mpsc::channel(4);
        let mut mapped = map_decode(rx, |v| Ok(v * 2));
        tx.send(Ok(1)).await.unwrap();
        tx.send(Err(Status::internal("y"))).await.unwrap();
        drop(tx);
        assert_eq!(mapped.recv().await, Some(Ok(2)));
        assert_eq!(mapped.recv().await, Some(Err(Status::internal("y"))));
        assert_eq!(mapped.recv().await, None);
    }
}
