//! 流媒体最小闭环示例（StreamHub）：RTMP 推流进入，HTTP-FLV / HLS 拉流播出。
//!
//! 三条协议共用同一个 `MediaHub`：RTMP 发布端解封装为 MediaPacket 注入，
//! FLV/HLS 端点再各自封装播出，透传不转码。
//!
//! 验证（需 ffmpeg 与一个含 H264+AAC 的输入文件）：
//! ```text
//! ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie
//! # HTTP-FLV（flv.js 直连）：http://127.0.0.1:8080/flv/live/movie.flv
//! # HLS（hls.js 直连）：     http://127.0.0.1:8080/hls/live/movie.m3u8
//! ```
//!
//! 需 `media` + `flv` + `hls` + `rtmp` feature（`--features full` 全含）。

#[potato::http_get("/")]
async fn index() -> potato::HttpResponse {
    potato::HttpResponse::html(
        r#"<!DOCTYPE html><html>
        <head><title>StreamHub Test</title></head>
        <body>
            <h1>StreamHub Test</h1>
            <p>推流：ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie</p>
            <p>HTTP-FLV: <a href="/flv/live/movie.flv">/flv/live/movie.flv</a></p>
            <p>HLS: <a href="/hls/live/movie.m3u8">/hls/live/movie.m3u8</a></p>
        </body>
    </html>"#,
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let hub = potato::media::MediaHub::new();

    let mut server = potato::HttpServer::new("0.0.0.0:8080");
    server.configure(|ctx| {
        // configure 收 Fn 而非 FnOnce：hub 在闭包体内 clone 后交出
        ctx.use_http_flv("/flv", hub.clone());
        ctx.use_hls(
            "/hls",
            hub.clone(),
            potato::media::hls::HlsConfig {
                fragment_secs: 2.0,
                ..Default::default()
            },
        );
    })?;

    // RTMP 独立 TCP 监听（1935），与 HTTP 端口无关；app/stream 即 hub path
    tokio::spawn(async move {
        let mut rtmp = potato::RtmpServer::new("0.0.0.0:1935");
        if let Err(e) = rtmp.serve(hub).await {
            eprintln!("rtmp server error: {e}");
        }
    });

    println!("推流: ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie");
    println!("HTTP-FLV: http://127.0.0.1:8080/flv/live/movie.flv");
    println!("HLS:      http://127.0.0.1:8080/hls/live/movie.m3u8");
    server.serve_http().await
}
