//! RTMP 独立 TCP 监听（非 HTTP path 体系，端口即挂载点）。
//!
//! 形态：`TcpListener::bind` + accept 循环 + 每连接一个 tokio 任务，永不
//! 返回（bind 失败除外）；`HttpServer::serve_rtmp` 由主会话以 [`serve`]
//! 自由函数接线。连接内部分工：
//! - 读循环：带 read timeout 地读字节 → [`RtmpSession::handle_bytes`]
//!   （协议核，含握手）→ 事件驱动 hub publish/subscribe 等 async 裁决 →
//!   `take_output` 写出；
//! - 写任务：独占写半部，从 mpsc 通道排空响应字节（订阅泵与主循环共用
//!   该通道，避免双任务直写 socket）；
//! - 播放泵：play 获准后 spawn，`wait_tracks` → 循环 `recv` →
//!   `play_packet` 编码（每轨首包前自动带序列头）→ 出流通道；发布者下线
//!   时发 StreamEof user control 后结束。
//!
//! 限制：max_connections 用 AtomicUsize 守护（超限直接断）；解析错误
//! 一律 Err 断连；读超时（默认 30s 无数据）断开。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::session::{PublishOutcome, RtmpSession, SessionEvent};
use crate::media::{
    CodecConfig, MediaHub, MediaProtocol, MediaRequest, Publisher, Subscriber, TrackInfo,
    TrackKind,
};

/// 每连接出流通道容量（响应字节块；慢对端灌满即背压主循环）
const OUT_CHANNEL_CAPACITY: usize = 64;
/// 读缓冲大小（单次 read；大消息经多轮读取在协议核内重组）
const READ_BUFFER_SIZE: usize = 16 * 1024;
/// 播放泵起流前轨道表就绪等待（发布早期 add_track 未完成时兜底）
const TRACKS_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// RTMP 服务器配置
#[derive(Clone, Debug)]
pub struct RtmpServerConfig {
    /// 读超时（秒；无数据超时断开）
    pub read_timeout_secs: u64,
    /// 最大并发连接数（超限直接断）
    pub max_connections: usize,
    /// 允许对端宣告的 chunk size 上限（同时也是会话协议核默认上限）
    pub max_chunk_size: u32,
    /// 单条消息长度上限（超限断连）
    pub max_message_size: usize,
}

impl Default for RtmpServerConfig {
    fn default() -> Self {
        Self {
            read_timeout_secs: 30,
            max_connections: 1024,
            max_chunk_size: 4096,
            max_message_size: 16 * 1024 * 1024,
        }
    }
}

/// 连接计数守护（任务结束自动减一）
struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 事件处理控制流：Continue = 继续；Close = 发完待写响应后断连
enum Control {
    Continue,
    Close,
}

/// 每连接业务状态（协议核之外的 async 侧持有物）
struct ConnState {
    hub: MediaHub,
    /// 发布句柄（Drop 自动流下线；publish 获准后置位）
    publisher: Option<Publisher>,
    /// 本连接已注册轨道（publish_tag 的快照入参）
    tracks: Vec<TrackInfo>,
    /// 播放泵任务句柄（DeleteStream / 连接结束时 abort）
    pump: Option<JoinHandle<()>>,
    /// 出流通道（与主循环共用同一 socket 写任务）
    out_tx: mpsc::Sender<Vec<u8>>,
    /// 对端地址（hub 鉴权上下文用）
    remote: SocketAddr,
}

/// RTMP 独立 TCP 监听（默认配置：读超时 30s / 最大连接 1024 / chunk 上限
/// 4096 / 消息上限 16MB）。bind 失败返回 Err；其余情况永不返回。
pub async fn serve(addr: &str, hub: MediaHub) -> anyhow::Result<()> {
    serve_with_config(addr, hub, RtmpServerConfig::default()).await
}

/// 带配置形态的 RTMP 独立 TCP 监听
pub async fn serve_with_config(
    addr: &str,
    hub: MediaHub,
    config: RtmpServerConfig,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let conns = Arc::new(AtomicUsize::new(0));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        if conns.load(Ordering::Relaxed) >= config.max_connections {
            // 超限直接断（不读不写，对端表现为连接立即关闭）
            drop(stream);
            continue;
        }
        conns.fetch_add(1, Ordering::Relaxed);
        let hub = hub.clone();
        let conns = conns.clone();
        let config = config.clone();
        tokio::spawn(async move {
            let _guard = ConnGuard(conns);
            handle_connection(stream, peer, hub, config).await;
        });
    }
}

/// 锁毒化时取回内部数据继续工作（临界区内只有无 panic 风险的编解码）
fn lock_session(session: &Mutex<RtmpSession>) -> MutexGuard<'_, RtmpSession> {
    session.lock().unwrap_or_else(|p| p.into_inner())
}

/// 单连接处理：读循环 + 事件泵 + 清理
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    hub: MediaHub,
    config: RtmpServerConfig,
) {
    stream.set_nodelay(true).ok();
    let session = Arc::new(Mutex::new(RtmpSession::with_limits(
        Some(peer),
        hub.clone(),
        config.max_chunk_size,
        config.max_message_size,
    )));
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_CHANNEL_CAPACITY);
    let (mut rd, mut wr) = tokio::io::split(stream);
    // 写任务：排空出流通道（主循环与播放泵共用）
    let writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut state = ConnState {
        hub,
        publisher: None,
        tracks: Vec::new(),
        pump: None,
        out_tx: out_tx.clone(),
        remote: peer,
    };
    let read_timeout = Duration::from_secs(config.read_timeout_secs.max(1));
    let mut buf = vec![0u8; READ_BUFFER_SIZE];
    loop {
        let n = match tokio::time::timeout(read_timeout, rd.read(&mut buf)).await {
            // 对端关闭 / IO 错误 / 读超时 → 断开
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => n,
        };
        let events = {
            let mut s = lock_session(&session);
            match s.handle_bytes(&buf[..n]) {
                Ok(events) => events,
                Err(_err) => {
                    // 解析错误一律断连（网络输入路径不做流内恢复）
                    break;
                }
            }
        };
        let mut close = false;
        for ev in events {
            match process_event(&mut state, &session, ev).await {
                Control::Continue => {}
                Control::Close => {
                    close = true;
                    break;
                }
            }
        }
        // 事件处理的响应字节统一在此写出（含拒绝 onStatus 后再断连）
        let out = lock_session(&session).take_output();
        if !out.is_empty() && out_tx.send(out).await.is_err() {
            break;
        }
        if close {
            break;
        }
    }
    // 清理：断播放泵；发布句柄 Drop（流下线）；sender 全关后写任务退出。
    // state 必须显式 drop——其中还持有克隆的 out_tx，不先关掉它，
    // 写任务的 recv() 永远见不到通道关闭，writer.await 即死锁。
    if let Some(pump) = state.pump.take() {
        pump.abort();
    }
    drop(state);
    drop(out_tx);
    let _ = writer.await;
}

/// 事件处理：协议核事件 → async 业务裁决（hub publish/subscribe 等）
async fn process_event(
    state: &mut ConnState,
    session: &Arc<Mutex<RtmpSession>>,
    ev: SessionEvent,
) -> Control {
    match ev {
        SessionEvent::HandshakeDone => {
            // 握手响应与参数宣告已由协议核自动编码，无需处理
            Control::Continue
        }
        SessionEvent::Connect { transaction_id, .. } => {
            lock_session(session).respond_connect_result(transaction_id, true);
            Control::Continue
        }
        SessionEvent::CreateStream {
            transaction_id,
            stream_id,
        } => {
            lock_session(session).respond_create_stream_result(transaction_id, stream_id);
            Control::Continue
        }
        SessionEvent::Publish {
            path,
            url_params,
            transaction_id,
            stream_id,
            ..
        } => {
            let mut req = MediaRequest::publish(path, MediaProtocol::Rtmp);
            req.url_params = url_params;
            req.remote_addr = Some(state.remote);
            match state.hub.publish(&req).await {
                Ok(publisher) => {
                    {
                        let mut s = lock_session(session);
                        s.bind_stream(stream_id);
                        s.respond_publish_status(transaction_id, "NetStream.Publish.Start", "");
                    }
                    state.publisher = Some(publisher);
                    Control::Continue
                }
                Err(rej) => {
                    {
                        let mut s = lock_session(session);
                        s.respond_publish_status(
                            transaction_id,
                            "NetStream.Publish.Rejected",
                            &rej.reason,
                        );
                        s.close(&format!("publish rejected: {rej}"));
                    }
                    Control::Close
                }
            }
        }
        SessionEvent::Play {
            path,
            url_params,
            transaction_id,
            stream_id,
            ..
        } => {
            let mut req = MediaRequest::play(path, MediaProtocol::Rtmp);
            req.url_params = url_params;
            req.remote_addr = Some(state.remote);
            match state.hub.subscribe(&req).await {
                Ok(sub) => {
                    {
                        let mut s = lock_session(session);
                        s.bind_stream(stream_id);
                        s.respond_play_status(transaction_id, "NetStream.Play.Reset", "");
                        s.respond_play_status(transaction_id, "NetStream.Play.Start", "");
                        s.send_rtmp_sample_access();
                    }
                    state.pump =
                        Some(spawn_play_pump(sub, Arc::clone(session), state.out_tx.clone()));
                    Control::Continue
                }
                Err(rej) => {
                    {
                        let mut s = lock_session(session);
                        s.respond_play_status(transaction_id, "NetStream.Play.Rejected", &rej.reason);
                        s.close(&format!("play rejected: {rej}"));
                    }
                    Control::Close
                }
            }
        }
        SessionEvent::MediaData { tag } => {
            // 锁 guard 必须先出作用域再处理 Err——match scrutinee 的临时
            // guard 活到 match 结束，Err 分支内二次 lock_session 即 std
            // Mutex 非重入死锁（占死线程，runtime 全停）
            let outcome = {
                let mut s = lock_session(session);
                s.publish_tag(&tag, &state.tracks)
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    // 媒体载荷违例（帧先于序列头 / 未知 codec）→ 断连
                    let mut s = lock_session(session);
                    s.close(&format!("media demux failed: {err}"));
                    return Control::Close;
                }
            };
            match outcome {
                PublishOutcome::VideoSequenceHeader(config, codec) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        let track_id = publisher
                            .add_track(CodecConfig {
                                kind: TrackKind::Video,
                                codec,
                                config: config.clone(),
                            })
                            .await;
                        state.tracks.push(TrackInfo {
                            track_id,
                            kind: TrackKind::Video,
                            codec,
                            config,
                        });
                    }
                }
                PublishOutcome::AudioSequenceHeader(config, codec) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        let track_id = publisher
                            .add_track(CodecConfig {
                                kind: TrackKind::Audio,
                                codec,
                                config: config.clone(),
                            })
                            .await;
                        state.tracks.push(TrackInfo {
                            track_id,
                            kind: TrackKind::Audio,
                            codec,
                            config,
                        });
                    }
                }
                PublishOutcome::Packet(packet) => {
                    if let Some(publisher) = state.publisher.as_ref() {
                        publisher.send(packet).await;
                    }
                }
                PublishOutcome::Ignored => {}
            }
            Control::Continue
        }
        SessionEvent::DeleteStream { .. } => {
            // 下线发布者（Drop 记入断连窗口）+ 断播放泵 + 清轨道快照
            if let Some(pump) = state.pump.take() {
                pump.abort();
            }
            state.tracks.clear();
            state.publisher.take();
            Control::Continue
        }
        SessionEvent::PeerBytesRead { .. } => {
            // 对端读计数观测点（发送侧流控 TODO，暂不处理）
            Control::Continue
        }
        SessionEvent::CloseConnection(reason) => {
            let mut s = lock_session(session);
            s.close(&reason);
            Control::Close
        }
    }
}

/// 播放泵：wait_tracks → 循环 recv → play_packet（每轨首包前自动带序列
/// 头）→ 出流通道。发布者下线 / 被踢（recv None）时发 StreamEof user
/// control 后结束；连接结束时由主循环 abort。
fn spawn_play_pump(
    mut sub: Subscriber,
    session: Arc<Mutex<RtmpSession>>,
    out_tx: mpsc::Sender<Vec<u8>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !sub.wait_tracks(TRACKS_READY_TIMEOUT).await {
            // 轨道表超时（发布者一直未注册轨道）：直接结束流
            let bytes = {
                let mut s = lock_session(&session);
                s.send_stream_eof();
                s.take_output()
            };
            let _ = out_tx.send(bytes).await;
            return;
        }
        let tracks = sub.tracks();
        loop {
            match sub.recv().await {
                Some(packet) => {
                    let bytes = {
                        let mut s = lock_session(&session);
                        if s.play_packet(&packet, &tracks).is_err() {
                            break;
                        }
                        s.take_output()
                    };
                    if !bytes.is_empty() && out_tx.send(bytes).await.is_err() {
                        break;
                    }
                }
                None => {
                    // 发布者下线 / 被踢 / 通道断开：StreamEof 后结束
                    let bytes = {
                        let mut s = lock_session(&session);
                        s.send_stream_eof();
                        s.take_output()
                    };
                    let _ = out_tx.send(bytes).await;
                    break;
                }
            }
        }
    })
}
