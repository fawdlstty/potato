//! 通用拉流客户端：一个入口四种承载——`pull(url)` 按 scheme 自动分流
//! （rtmp / rtsp / http(s) http-flv / ws(s) ws-flv），统一收 MediaPacket
//! （视频 Annex B / AAC 裸帧，毫秒时间戳）与轨表。
//!
//! 运行：先起 35_media_server（或任意流媒体服务器），再跑本示例。
//! 依赖：potato（feature "flv" / "rtmp" / "rtsp-pull"）、tokio、anyhow。
//!
//! 断流语义：对端断链 / chunked 终结 / WS Close → `recv()` 返回
//! `Ok(None)`（流结束）；协议/网络错误 → `Err`。`.m3u8` 结尾的 URL 不在
//! 通用拉流面（HLS 走 `client::hls` HlsClient）。

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 推流进进程媒体总线：potato::push! 宏，参数像 http 头那样标注
    // （全部可选，缺省走内部默认：GOP cache 开、断连窗口 0、无鉴权钩子）
    let publisher = potato::push!("demo/stream",
        gop_cache = "true",                         // 单流 GOP cache
        continue_push_ms = "3000",                  // 断连续推窗口（流级）
        // publish_auth = |req| async move { Ok(()) },  // 推流放行钩子
        // play_auth = |req| async move { Ok(()) },     // 观看放行钩子
        // on_publish_webhook = "http://127.0.0.1:8080/on_publish",
    )
    .await
    .map_err(|e| anyhow::anyhow!("push rejected: {e}"))?;
    let video = publisher
        .add_track(potato::media::CodecConfig {
            kind: potato::media::TrackKind::Video,
            codec: potato::media::Codec::H264,
            config: potato::media::build_avcc(
                &[0x67, 0x64, 0x00, 0x1F, 0xAC],   // SPS 样例
                &[0x68, 0xEB, 0xEC, 0xB2, 0x2C],   // PPS 样例
            ),
        })
        .await;
    let audio = publisher
        .add_track(potato::media::CodecConfig {
            kind: potato::media::TrackKind::Audio,
            codec: potato::media::Codec::Aac,
            config: vec![0x12, 0x10],              // ASC 样例
        })
        .await;

    // 拉流：四个承载同一入口（本地 35_media_server 的端口按需改）
    for url in [
        "rtmp://127.0.0.1:1935/live/demo/stream",       // RTMP play
        "http://127.0.0.1:8080/live/demo/stream.flv",   // HTTP-FLV chunked
        "ws://127.0.0.1:8080/live/demo/stream",         // WS-FLV binary 帧
        "rtsp://127.0.0.1:8554/live/demo/stream",       // RTSP interleaved
    ] {
        // 后台喂几帧再拉（真实场景推流来自 OBS / RTMP 客户端）
        publisher.send(potato::media::MediaPacket {
            track_id: video,
            timestamp_ms: 0,
            keyframe: true,
            payload: b"\x00\x00\x00\x01\x67\x64\x00\x1f".to_vec(), // Annex B 关键帧
        })
        .await;
        publisher.send(potato::media::MediaPacket {
            track_id: audio,
            timestamp_ms: 0,
            keyframe: false,
            payload: vec![0xAA, 0xBB],
        })
        .await;

        let mut pull = potato::client::pull(url).await?;
        println!("{url} tracks = {:?}", pull.tracks());
        // 断链 / 服务端断发布者 → Ok(None) 流结束
        while let Some(pkt) = pull.recv().await? {
            println!("  {:?} pkt: track={} ts={} key={}", url.split(':').next().unwrap_or("?"),
                pkt.track_id, pkt.timestamp_ms, pkt.keyframe);
            break; // 示例只收一帧
        }
    }

    // 程序化形态：potato::push(req) 收完整 MediaRequest（需指明协议/
    // 容器、携带 query 鉴权参数时用）
    let mut req = potato::media::MediaRequest::publish(
        "demo/manual",
        potato::media::MediaProtocol::Rtmp,
    );
    req.gop_cache = Some(false);
    let _manual = potato::push(&req)
        .await
        .map_err(|e| anyhow::anyhow!("push rejected: {e}"))?;

    // rtsp:// 拉流的副作用：该流同进程媒体总线可见——进程内其他观看者
    // （如 35_media_server 的 #[http_live] 挂载）可零接线共享，级联桥接免费成立。
    // drop(publisher) 断推：默认窗口 0 即下线；本例标注了 3s 窗口，
    // 窗口内重推（重复调用 potato::push! 同 path）订阅者不断。
    drop(publisher);
    Ok(())
}
