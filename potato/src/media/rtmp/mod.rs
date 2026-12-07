//! RTMP 1.0 协议核（sans-io）与独立 TCP 服务器（serve_rtmp 挂载点）。
//!
//! 模块分层：
//! - [`handshake`]：握手字节级状态机（spec §5，simple / complex 双形态
//!   一律接受、一律回 simple 响应——SRS 兼容取舍）；
//! - [`chunk`]：消息分块层双向编解码（spec §6，fmt0-3 全形态、csid 三种
//!   编码、扩展时间戳、SetChunkSize 双向生效、读字节 Ack 计数）；
//! - [`amf0`]：AMF0 命令/数据消息薄封装（基于 rml_amf0）；
//! - [`session`]：连接级协议核（「同步协议核 + 显式事件队列」：网络字节
//!   进 → [`session::SessionEvent`] 出，async 业务效果由调用方执行后经
//!   respond_* / publish_tag / play_packet 回喂）；
//! - [`server`]：独立 TCP 监听 + 每连接 tokio 任务（类型化三件套
//!   [`server::RtmpServer`]：configure / shutdown_signal /
//!   set_shutdown_grace / serve，退出时连接排空；旧 serve 自由函数为
//!   deprecated 薄别名）。
//!
//! 媒体面与 [`crate::media::flv`] 完全对齐：RTMP 音/视频消息体 = FLV tag
//! body，发布侧经 `flv_tag_to_packet` 入 hub（序列头由本模块按 flv.rs
//! 同款偏移提取 codec 配置供 add_track），播放侧经 `packet_to_flv_tag` /
//! `subscriber_tags` 出（H265/AV1/Opus 自动走 Enhanced-RTMP FourCC 形态）。

pub mod amf0;
pub mod chunk;
pub mod handshake;
pub mod server;
pub mod session;

pub use amf0::*;
pub use chunk::*;
pub use handshake::*;
pub use server::*;
pub use session::*;
