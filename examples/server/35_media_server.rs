//! 流媒体最小闭环示例（进程媒体总线）：RTMP 推流进入，`#[http_live]`
//! 声明式挂载三分流播出（WS-FLV / HTTP-FLV / HLS，标注即挂载，configure
//! 零手挂），另挂一路 TS 容器 HLS 供机顶盒/老安卓播放器。
//!
//! 进程一总线：RtmpServer 推流与 http_live 拉流自动同总线互通（零接线，
//! 不经任何 hub 参数），透传不转码。
//!
//! 验证（需 ffmpeg 与一个含 H264+AAC 的输入文件）：
//! ```text
//! ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie
//! # WS-FLV（ws 直连）：    ws://127.0.0.1:8080/live/live/movie
//! # HTTP-FLV（flv.js 直连）：http://127.0.0.1:8080/live/live/movie.flv
//! # HLS fMP4（hls.js 直连）：http://127.0.0.1:8080/live/live/movie.m3u8
//! # HLS TS（机顶盒/老安卓）： http://127.0.0.1:8080/tv/live/movie.m3u8
//! ```
//!
//! 需 `rtmp` + `flv` 或 `hls` feature（`--features full` 全含）。

#[potato::http_get("/")]
async fn index() -> potato::HttpResponse {
    potato::HttpResponse::html(
        r#"<!DOCTYPE html><html>
        <head><title>StreamHub Test</title></head>
        <body>
            <h1>StreamHub Test</h1>
            <p>推流：ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie</p>
            <p>HTTP-FLV: <a href="/live/live/movie.flv">/live/live/movie.flv</a></p>
            <p>HLS fMP4: <a href="/live/live/movie.m3u8">/live/live/movie.m3u8</a></p>
            <p>HLS TS:   <a href="/tv/live/movie.m3u8">/tv/live/movie.m3u8</a></p>
        </body>
    </html>"#,
    )
}

/// fMP4 默认挂载：最精简透传（引用形态空函数体即透传，返回即下发）
#[potato::http_live("/live")]
async fn live(frame: &mut potato::media::MediaPacket) {
    let _ = frame;
}

/// TS 容器挂载（机顶盒/老安卓播放器；H264/AAC 直通补 PAT/PMT/PES，
/// playlist 版本 3、段名 seg{N}.ts；与 /live 兄弟挂载并存——挂载前缀
/// 是前缀匹配，嵌套子挂载会被外层吞掉）
#[potato::http_live("/tv", Ts)]
async fn live_ts(frame: &mut potato::media::MediaPacket) {
    let _ = frame;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:8080");
    // #[http_live] 标注即挂载：编译期 inventory 登记，serve() 自动装配，
    // configure 零手挂（这里只剩静态页）

    // RTMP 独立 TCP 监听（1935），推流入进程总线；app/stream 即总线 path
    tokio::spawn(async {
        let mut rtmp = potato::RtmpServer::new("0.0.0.0:1935");
        if let Err(e) = rtmp.serve().await {
            eprintln!("rtmp server error: {e}");
        }
    });

    println!("推流: ffmpeg -re -i input.mp4 -c copy -f flv rtmp://127.0.0.1:1935/live/movie");
    println!("WS-FLV:   ws://127.0.0.1:8080/live/live/movie");
    println!("HTTP-FLV: http://127.0.0.1:8080/live/live/movie.flv");
    println!("HLS fMP4: http://127.0.0.1:8080/live/live/movie.m3u8");
    println!("HLS TS:   http://127.0.0.1:8080/tv/live/movie.m3u8");
    server.serve_http().await
}
