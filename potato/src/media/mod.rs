//! 流媒体（StreamHub）公共底座模块。
//!
//! 定位：多协议流媒体端点（FLV/HLS/RTMP/WHIP/WHEP/RTSP/MoQ 等）的公共
//! 总线——path（`"app/stream"`）为键的流表，发布/观看与协议解耦；协议
//! 转换由「解封装 → [`MediaPacket`] → 再封装」自动完成，红线为透传不转码。
//!
//! 约定：
//! - payload 形态：视频 = Annex B（`00 00 00 01` 起始码分隔 NAL 流），
//!   AAC = 裸 AAC 帧（无 ADTS），Opus = 裸 Opus 包；
//! - 时间戳口径：hub 内统一毫秒（发布侧保证单调）；出 RTP/HLS 端点时
//!   由端点 ×90 换算 90kHz；
//! - 解码配置随 [`CodecConfig`] / [`TrackInfo`] 携带（H264 = avcC box
//!   body、H265 = hvcC box body、Aac = AudioSpecificConfig、Opus =
//!   OpusHead），供 FLV sequence header / fMP4 init / RTMP config 复用；
//! - 红线一：透传不转码——参数集只重打包，不做音视频转码。
//!
//! 鉴权三件套（见 [`auth`]）：进程内钩子（[`MediaHub::publish_auth`] /
//! [`MediaHub::play_auth`]）、URL 签名（[`sign_url`] / [`verify_url`]，
//! nginx secure_link 语义）、on_publish 外呼 webhook（SRS 语义）。
//! 管理 API 端点见 [`api`]。

pub mod api;
pub mod auth;
pub mod gop;
pub mod hub;
pub mod packet;
pub mod track;

pub use api::*;
pub use auth::*;
pub use gop::*;
pub use hub::*;
pub use packet::*;
pub use track::*;

pub mod flv;

#[cfg(any(feature = "hls", feature = "vod"))]
pub mod fmp4;

#[cfg(any(feature = "hls", feature = "vod"))]
pub mod mp4_demux;

#[cfg(feature = "hls")]
pub mod hls;

#[cfg(feature = "rtmp")]
pub mod rtmp;

#[cfg(feature = "vod")]
pub mod vod;

#[cfg(feature = "rtsp-pull")]
pub mod rtsp_pull;

#[cfg(feature = "rtsp-server")]
pub mod rtsp_server;

#[cfg(feature = "moq")]
pub mod moq;
