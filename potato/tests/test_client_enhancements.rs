#![cfg(feature = "std")]
//! 客户端增强集成测试：重定向语义、请求超时、自动解压、SSE 解析与订阅
//! 重连、流式收发、multipart、Cookie jar、连接池、trailers、103 Early
//! Hints、Range 解析、明文/CONNECT 代理与 h2c。
//!
//! 服务端一概用裸 TcpListener 手写 HTTP 字节（对客户端解析行为最可控），
//! h2c 一例用 potato 自带 server 的 serve_http2_without_encrypt。端口全部
//! 由 bind 127.0.0.1:0 随机分配，无固定端口依赖；就绪探测用连接重试而非
//! 固定 sleep，测试无竞态。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use potato::client::multipart::MultipartForm;
use potato::client::sse::{SseStream, SseSubscriber};
use potato::utils::bytes::CompressExt;
use potato::utils::range::{parse_content_range, parse_multipart_byteranges};
use potato::{Headers, HttpMethod, HttpResponseBody};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// 通用助手
// ---------------------------------------------------------------------------

/// 占住一个随机空闲端口后立即释放（potato HttpServer 启动前预留用）
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

/// 轮询等待端口可连（替代固定 sleep 的就绪探测）
/// 单次探测套短超时：部分环境（如 WSL mirrored 网络）对未绑定端口的
/// SYN 会被静默丢弃直到 OS 级重传成功（~31s），单次探测若不设上限会把
/// 探测拖到 ~130s；总死线给到 65s 覆盖一轮完整停滞，期间探测在停滞解除
/// 后首轮即可通过
async fn wait_port_open(port: u16) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(65);
    loop {
        let attempt = TcpStream::connect(("127.0.0.1", port));
        if tokio::time::timeout(Duration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("port {port} never became reachable");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct RawReq {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn req_path(req: &RawReq) -> &str {
    req.request_line.split_whitespace().nth(1).unwrap_or("/")
}

fn req_header<'a>(req: &'a RawReq, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 读一个完整请求（头区 + 按 Content-Length 收 body）
async fn read_raw_request<S>(stream: &mut S) -> anyhow::Result<RawReq>
where
    S: AsyncReadExt + Unpin,
{
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("peer closed before request head completed");
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("peer closed before request body completed");
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(RawReq {
        request_line,
        headers,
        body,
    })
}

/// 读一个 chunked 请求：请求头与 chunked 体必须一次性连读（含终结
/// 0-chunk 及其后的 CRLF），返回 (RawReq, 重组体, chunk 帧数)。
/// 不能先 read_raw_request 再单独读 chunked：chunked 请求无
/// Content-Length，read_raw_request 会把 size 行与部分 payload 当作
/// 遗留字节吞进 RawReq.body 丢弃，单独再读就是从帧中间开始解析。
async fn read_chunked_request<S>(stream: &mut S) -> anyhow::Result<(RawReq, Vec<u8>, usize)>
where
    S: AsyncReadExt + Unpin,
{
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("peer closed before request head completed");
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let req = RawReq {
        request_line,
        headers,
        body: Vec::new(),
    };
    let mut pos = head_end + 4;
    let mut body = Vec::new();
    let mut frames = 0usize;
    loop {
        let line = loop {
            if let Some(p) = find_subslice(&buf[pos..], b"\r\n") {
                let s = String::from_utf8(buf[pos..pos + p].to_vec())?;
                pos += p + 2;
                break s;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                anyhow::bail!("peer closed during chunked upload");
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size = usize::from_str_radix(line.trim(), 16)?;
        if size == 0 {
            // 终结 0-chunk 之后还有一个 CRLF，一并消费防污染下一请求
            while buf.len() - pos < 2 {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    anyhow::bail!("peer closed at chunked terminator");
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            break;
        }
        while buf.len() - pos < size + 2 {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                anyhow::bail!("peer closed during chunked payload");
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        body.extend_from_slice(&buf[pos..pos + size]);
        pos += size + 2;
        frames += 1;
    }
    Ok((req, body, frames))
}

/// 响应头区（不含 Content-Length，由调用方自行决定帧体）
fn head(status_line: &str, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut out = format!("{status_line}\r\n").into_bytes();
    for (k, v) in headers {
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// 完整响应（未显式给 Content-Length 时按 body 长度补齐）
fn resp(status_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("{status_line}\r\n").into_bytes();
    let mut has_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_len = true;
        }
        out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    if !has_len {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// 单个 chunked 帧
fn chunk_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = format!("{:x}\r\n", payload.len()).into_bytes();
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n");
    out
}

/// keep-alive 后续读等待上限（原 250ms 不可行：WSL mirrored 网络下
/// loopback 建连可能被 Windows 侧栈停滞 ~31s（SYN 静默丢弃到 OS 级重传
/// 成功），多请求测试里同连接下一请求与前请求间隔随上游建连拉长，窗口
/// 过短会把池化连接误判关闭，客户端按陈旧连接重拨多出 accept）。当前
/// 多请求调用点全部单会话连接内复用，窗口超时仅兜底串扰场景。
/// 连接内首请求保持无界等待（客户端建连后必发，停滞期慢到但会到；首读
/// 套超时会在「停滞 + 部分数据」场景把服务器变成 RST 源，实测把可慢通过
/// 的用例打成 Connection reset 硬失败）。
const READ_WAIT: Duration = Duration::from_secs(65);

/// accept 循环：跨连接共服务 total_requests 个请求，每请求经 handle 产出
/// 响应字节；serving_conns 计「成功服务过至少一个请求」的连接数（写响应
/// 成功才计入）。不数裸 accept：WSL mirrored 网络并行负载下 listener 偶发
/// 幽灵 accept（同一条客户端连接在镜像层产出两条 accepted socket，其一
/// 零请求即 EOF），裸 accept 计数会把这类环境噪声计入连接复用断言。
async fn serve_requests(
    listener: TcpListener,
    total_requests: usize,
    serving_conns: Arc<AtomicUsize>,
    mut handle: impl FnMut(RawReq) -> Vec<u8>,
) {
    let mut served = 0usize;
    while served < total_requests {
        let Ok((mut stream, _)) = listener.accept().await else {
            break;
        };
        let mut served_on_conn = 0usize;
        let mut first_on_conn = true;
        loop {
            let read_fut = read_raw_request(&mut stream);
            let outcome = if first_on_conn {
                Some(read_fut.await)
            } else {
                tokio::time::timeout(READ_WAIT, read_fut).await.ok()
            };
            first_on_conn = false;
            let req = match outcome {
                Some(Ok(req)) => req,
                _ => break,
            };
            let out = handle(req);
            if stream.write_all(&out).await.is_err() {
                break;
            }
            let _ = stream.flush().await;
            served += 1;
            served_on_conn += 1;
            if served_on_conn == 1 {
                serving_conns.fetch_add(1, Ordering::SeqCst);
            }
            if served >= total_requests {
                break;
            }
        }
    }
}

fn no_serving_conns() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

// ---------------------------------------------------------------------------
// 1. 重定向
// ---------------------------------------------------------------------------

#[tokio::test]
async fn redirect_chain_follows_to_final_response() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let visited = Arc::new(Mutex::new(Vec::<String>::new()));
    let visited_in_server = visited.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 4, no_serving_conns(), move |req| {
            let path = req_path(&req).to_string();
            visited_in_server.lock().unwrap().push(path.clone());
            // Location 一律用绝对 URL：库的相对 Location 重建存在缺陷
            // （详见最终报告），绝对 URL 路径可完整驱动跟随机制
            let base = format!("http://127.0.0.1:{port}");
            match path.as_str() {
                "/r1" => resp(
                    "HTTP/1.1 302 Found",
                    &[("Location", format!("{base}/r2").as_str())],
                    b"",
                ),
                "/r2" => resp(
                    "HTTP/1.1 301 Moved Permanently",
                    &[("Location", format!("{base}/r3").as_str())],
                    b"",
                ),
                "/r3" => resp(
                    "HTTP/1.1 303 See Other",
                    &[("Location", format!("{base}/final").as_str())],
                    b"",
                ),
                _ => resp("HTTP/1.1 200 OK", &[], b"made-it"),
            }
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(5);
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/r1"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"made-it");
    assert_eq!(
        visited.lock().unwrap().as_slice(),
        ["/r1", "/r2", "/r3", "/final"]
    );
    server.await.unwrap();
    Ok(())
}

#[tokio::test]
async fn redirect_disabled_returns_3xx_untouched() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let visited = Arc::new(Mutex::new(Vec::<String>::new()));
    let visited_in_server = visited.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 1, no_serving_conns(), move |req| {
            visited_in_server.lock().unwrap().push(req_path(&req).to_string());
            resp("HTTP/1.1 302 Found", &[("Location", "/r2")], b"")
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(0);
    let res = session
        .get(&format!("http://127.0.0.1:{port}/r1"), vec![])
        .await?;
    assert_eq!(res.http_code, 302);
    assert_eq!(res.get_header("Location"), Some("/r2"));
    assert_eq!(visited.lock().unwrap().as_slice(), ["/r1"]);
    server.await.unwrap();
    Ok(())
}

#[tokio::test]
async fn redirect_303_and_302_convert_post_to_get_and_drop_body() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 4, no_serving_conns(), move |req| {
            let path = req_path(&req).to_string();
            let base = format!("http://127.0.0.1:{port}");
            match path.as_str() {
                "/submit" => {
                    seen_in_server.lock().unwrap().push(req);
                    resp(
                        "HTTP/1.1 303 See Other",
                        &[("Location", format!("{base}/accept").as_str())],
                        b"",
                    )
                }
                "/submit2" => {
                    seen_in_server.lock().unwrap().push(req);
                    resp(
                        "HTTP/1.1 302 Found",
                        &[("Location", format!("{base}/accept").as_str())],
                        b"",
                    )
                }
                _ => {
                    seen_in_server.lock().unwrap().push(req);
                    resp("HTTP/1.1 200 OK", &[], b"accepted")
                }
            }
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(5);
    let res = session
        .post(
            &format!("http://127.0.0.1:{port}/submit"),
            b"payload".to_vec(),
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);
    let res = session
        .post(
            &format!("http://127.0.0.1:{port}/submit2"),
            b"payload2".to_vec(),
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);

    server.await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].request_line, "POST /submit HTTP/1.1");
    assert_eq!(seen[0].body, b"payload");
    assert_eq!(seen[1].request_line, "GET /accept HTTP/1.1");
    assert!(seen[1].body.is_empty(), "303 redirect must clear the body");
    assert_eq!(seen[2].request_line, "POST /submit2 HTTP/1.1");
    assert_eq!(seen[3].request_line, "GET /accept HTTP/1.1");
    assert!(seen[3].body.is_empty(), "302 redirect must clear the body");
    Ok(())
}

#[tokio::test]
async fn redirect_307_and_308_preserve_method_and_body() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 4, no_serving_conns(), move |req| {
            let path = req_path(&req).to_string();
            seen_in_server.lock().unwrap().push(req);
            let base = format!("http://127.0.0.1:{port}");
            match path.as_str() {
                "/submit307" => resp(
                    "HTTP/1.1 307 Temporary Redirect",
                    &[("Location", format!("{base}/accept").as_str())],
                    b"",
                ),
                "/submit308" => resp(
                    "HTTP/1.1 308 Permanent Redirect",
                    &[("Location", format!("{base}/accept308").as_str())],
                    b"",
                ),
                _ => resp("HTTP/1.1 200 OK", &[], b"ok"),
            }
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(5);
    let res = session
        .post(
            &format!("http://127.0.0.1:{port}/submit307"),
            b"keep-me-307".to_vec(),
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);
    let res = session
        .post(
            &format!("http://127.0.0.1:{port}/submit308"),
            b"keep-me-308".to_vec(),
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);

    server.await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1].request_line, "POST /accept HTTP/1.1");
    assert_eq!(seen[1].body, b"keep-me-307");
    assert_eq!(seen[3].request_line, "POST /accept308 HTTP/1.1");
    assert_eq!(seen[3].body, b"keep-me-308");
    Ok(())
}

#[tokio::test]
async fn redirect_loop_is_detected_and_last_response_returned() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        serve_requests(listener, 2, no_serving_conns(), move |_| {
            // 自指绝对 Location：跟随一次后命中循环检测
            let loc = format!("http://127.0.0.1:{port}/loop");
            resp("HTTP/1.1 302 Found", &[("Location", loc.as_str())], b"")
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(5);
    let res = session
        .get(&format!("http://127.0.0.1:{port}/loop"), vec![])
        .await?;
    // 循环检测命中：原样返回最后一份响应（302），不报错不悬挂
    assert_eq!(res.http_code, 302);
    assert_eq!(
        res.get_header("Location"),
        Some(format!("http://127.0.0.1:{port}/loop").as_str())
    );
    server.await.unwrap();
    Ok(())
}


#[tokio::test]
async fn redirect_cross_host_strips_credentials() -> anyhow::Result<()> {
    let listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let port_a = listener_a.local_addr()?.port();
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let port_b = listener_b.local_addr()?.port();

    let seen_a = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_a_in_server = seen_a.clone();
    let loc = format!("http://127.0.0.1:{port_b}/final");
    let keep_loc = format!("http://127.0.0.1:{port_a}/final2");
    let server_a = tokio::spawn(async move {
        serve_requests(listener_a, 3, no_serving_conns(), move |req| {
            let path = req_path(&req).to_string();
            seen_a_in_server.lock().unwrap().push(req);
            match path.as_str() {
                // 跨 host：指到另一端口（authority 含端口，判为跨 host）
                "/strip" => resp("HTTP/1.1 302 Found", &[("Location", loc.as_str())], b""),
                // 同 host 内跳
                "/keep" => resp(
                    "HTTP/1.1 302 Found",
                    &[("Location", keep_loc.as_str())],
                    b"",
                ),
                _ => resp("HTTP/1.1 200 OK", &[], b"done-a"),
            }
        })
        .await;
    });
    let seen_b = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_b_in_server = seen_b.clone();
    let server_b = tokio::spawn(async move {
        serve_requests(listener_b, 1, no_serving_conns(), move |req| {
            seen_b_in_server.lock().unwrap().push(req);
            resp("HTTP/1.1 200 OK", &[], b"done-b")
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(5);
    let args = vec![
        Headers::Custom(("Authorization".to_string(), "Bearer tok".to_string())),
        Headers::Custom(("Cookie".to_string(), "k=v".to_string())),
    ];
    let mut res = session
        .get(&format!("http://127.0.0.1:{port_a}/strip"), args.clone())
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"done-b");

    let mut res = session
        .get(&format!("http://127.0.0.1:{port_a}/keep"), args)
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"done-a");

    server_a.await.unwrap();
    server_b.await.unwrap();
    let b_reqs = seen_b.lock().unwrap();
    assert_eq!(b_reqs.len(), 1);
    assert_eq!(req_path(&b_reqs[0]), "/final");
    assert_eq!(
        req_header(&b_reqs[0], "Authorization"),
        None,
        "cross-host redirect must strip Authorization"
    );
    assert_eq!(
        req_header(&b_reqs[0], "Cookie"),
        None,
        "cross-host redirect must strip Cookie"
    );
    drop(b_reqs);
    let a_reqs = seen_a.lock().unwrap();
    assert_eq!(req_path(&a_reqs[2]), "/final2");
    assert_eq!(
        req_header(&a_reqs[2], "Authorization"),
        Some("Bearer tok"),
        "same-host redirect keeps Authorization"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. 请求超时
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_timeout_errors_when_server_is_slow() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        // 服务端故意晚于客户端超时才响应
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = stream.write_all(&resp("HTTP/1.1 200 OK", &[], b"late")).await;
    });

    let mut session = potato::Session::new();
    // 建连超时放宽：WSL mirrored 网络下 loopback 建连可能停滞 ~31s，
    // 2s 会在停滞期把「建连超时」误判为本测试要验证的「请求超时」
    session.set_connect_timeout(Duration::from_secs(65));
    session.set_request_timeout(Duration::from_millis(150));
    let err = session
        .get(&format!("http://127.0.0.1:{port}/slow"), vec![])
        .await
        .expect_err("slow server must hit the request timeout");
    assert!(
        err.to_string().contains("request timeout"),
        "unexpected error: {err}"
    );
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. 自动解压
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auto_decompress_gzip_and_raw_passthrough() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let payload = "the quick brown fox jumps over the lazy dog. ".repeat(20);
    let gz = payload.as_bytes().compress()?;
    let gz_for_server = gz.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 2, no_serving_conns(), move |_| {
            resp(
                "HTTP/1.1 200 OK",
                &[
                    ("Content-Encoding", "gzip"),
                    ("Content-Length", gz_for_server.len().to_string().as_str()),
                ],
                &gz_for_server,
            )
        })
        .await;
    });

    // 默认会话：自动解压 + 消头 + Content-Length 更新为解压后长度
    let mut session = potato::Session::new();
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/gz"), vec![])
        .await?;
    assert_eq!(res.body.data().await, payload.as_bytes());
    assert_eq!(res.get_header("Content-Encoding"), None);
    assert_eq!(
        res.headers.get("Content-Length").map(|v| &**v),
        Some(payload.len().to_string().as_str())
    );

    // 关闭自动解压：拿到原始 gzip 字节，头原样保留
    // 显式释放旧会话：遮蔽重绑定不会触发 Drop，旧 socket 保持打开会让
    // 测试服务器的 keep-alive 读既等不到数据也等不到 EOF，只能等满窗口
    drop(session);
    let mut session = potato::Session::new().without_auto_decompress();
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/gz"), vec![])
        .await?;
    assert_eq!(res.body.data().await, gz);
    assert_eq!(res.get_header("Content-Encoding"), Some("gzip"));
    assert_eq!(
        res.headers.get("Content-Length").map(|v| &**v),
        Some(gz.len().to_string().as_str())
    );
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. SSE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sse_stream_parses_fields_comments_and_line_endings() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let mut payload: Vec<u8> = Vec::new();
    // 注释行 + 空行：不产出事件
    payload.extend_from_slice(b": heartbeat\n\n");
    // event/data/id/retry 全字段
    payload.extend_from_slice(b"event: hello\ndata: world\nid: 42\nretry: 2500\n\n");
    // 多行 data 以 \n 拼接；CRLF 行终止
    payload.extend_from_slice(b"data: line1\r\ndata: line2\r\n\r\n");
    payload.extend_from_slice(b"data: crlf-only\r\n\r\n");
    // 回到 LF
    payload.extend_from_slice(b"data: tail\n\n");

    // 故意按不规则边界切块，覆盖跨 chunk 缓冲拆行
    let mid1 = payload.len() / 3;
    let mid2 = payload.len() * 2 / 3;
    let pieces = [
        payload[..mid1].to_vec(),
        payload[mid1..mid2].to_vec(),
        payload[mid2..].to_vec(),
    ];

    let server = tokio::spawn(async move {
        // 多连接长驻（限 8 条）：WSL mirrored 网络下 loopback 建连可能瞬时
        // RST，客户端限次重试时本服务器须能承接重试连接；分块写时序保留
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            // Windows 上带未读请求数据关连接会触发 RST 丢响应：先读完请求
            if read_raw_request(&mut stream).await.is_err() {
                continue;
            }
            let _ = stream
                .write_all(&head(
                    "HTTP/1.1 200 OK",
                    &[
                        ("Content-Type", "text/event-stream"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ))
                .await;
            for piece in &pieces {
                let _ = stream.write_all(&chunk_frame(piece)).await;
                let _ = stream.flush().await;
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        }
    });

    let mut res = None;
    for attempt in 0..8 {
        let mut session = potato::Session::new();
        match session
            .get(&format!("http://127.0.0.1:{port}/events"), vec![])
            .await
        {
            Ok(r) => {
                res = Some(r);
                break;
            }
            Err(_err) if attempt < 7 => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(err) => return Err(err),
        }
    }
    let mut res = res.expect("sse get must succeed within retries");
    assert!(
        matches!(res.body, HttpResponseBody::Stream(_)),
        "SSE response must be streamed automatically"
    );
    let mut sse = SseStream::from_response(&mut res)?;

    let e1 = sse.next_event().await?.expect("event 1");
    assert_eq!(e1.event.as_deref(), Some("hello"));
    assert_eq!(e1.data, "world");
    assert_eq!(e1.id.as_deref(), Some("42"));
    assert_eq!(e1.retry, Some(Duration::from_millis(2500)));

    let e2 = sse.next_event().await?.expect("event 2");
    assert_eq!(e2.event, None);
    assert_eq!(e2.data, "line1\nline2");

    let e3 = sse.next_event().await?.expect("event 3");
    assert_eq!(e3.data, "crlf-only");

    let e4 = sse.next_event().await?.expect("event 4");
    assert_eq!(e4.data, "tail");

    assert_eq!(sse.last_event_id(), Some("42"));
    assert!(sse.next_event().await?.is_none(), "stream must end");
    // quota 8 大于实际连接数（重试余量），任务不会自然退出，中止收尾
    server.abort();
    Ok(())
}

#[tokio::test]
async fn sse_subscriber_reconnects_with_last_event_id() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        let mut n = 0usize;
        while n < 2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let Ok(req) = read_raw_request(&mut stream).await else {
                break;
            };
            // 路径过滤：并行测试下偶发其他测试的迟到连接落在本端口
            // （端口复用串扰），只服务本订阅端点，其余 404 后丢弃，
            // 不计数不污染 seen
            if req_path(&req) != "/sub" {
                let _ = stream
                    .write_all(&resp("HTTP/1.1 404 Not Found", &[], b"stray"))
                    .await;
                continue;
            }
            seen_in_server.lock().unwrap().push(req);
            n += 1;
            let event_body: &[u8] = if n == 1 {
                b"id: evt-1\ndata: first\n\n"
            } else {
                b"id: evt-2\ndata: second\n\n"
            };
            let _ = stream
                .write_all(&head(
                    "HTTP/1.1 200 OK",
                    &[
                        ("Content-Type", "text/event-stream"),
                        ("Transfer-Encoding", "chunked"),
                    ],
                ))
                .await;
            let _ = stream.write_all(&chunk_frame(event_body)).await;
            // 0-chunk 后关流：触发订阅端按 retry 间隔重连
            let _ = stream.write_all(b"0\r\n\r\n").await;
            drop(stream);
        }
    });

    let mut sub = SseSubscriber::new(format!("http://127.0.0.1:{port}/sub"))
        .with_retry_delay(Duration::from_millis(20))
        // 上限放宽到 2000×20ms=40s：WSL mirrored 网络下单次建连可能被
        // Windows 侧栈停滞 ~31s（SYN 静默丢弃），传输层失败按订阅语义
        // 重连即可恢复；正常路径重连间隔仍为 20ms 不变
        .with_max_retries(2000);
    let e1 = sub.next_event().await?;
    assert_eq!(e1.id.as_deref(), Some("evt-1"));
    assert_eq!(e1.data, "first");
    let e2 = sub.next_event().await?;
    assert_eq!(e2.id.as_deref(), Some("evt-2"));
    assert_eq!(e2.data, "second");

    server.await.unwrap();
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 2, "subscriber must reconnect exactly once");
    assert_eq!(
        req_header(&reqs[1], "Last-Event-ID"),
        Some("evt-1"),
        "reconnect must carry Last-Event-ID"
    );
    assert_eq!(req_header(&reqs[1], "Accept"), Some("text/event-stream"));
    Ok(())
}

#[tokio::test]
async fn sse_subscriber_errors_on_non_sse_response() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        serve_requests(listener, 1, no_serving_conns(), |_| {
            resp("HTTP/1.1 404 Not Found", &[], b"nope")
        })
        .await;
    });

    let mut sub = SseSubscriber::new(format!("http://127.0.0.1:{port}/nope"))
        .with_retry_delay(Duration::from_millis(10))
        .with_max_retries(2);
    let err = sub
        .next_event()
        .await
        .expect_err("non-SSE status must fail the subscription");
    assert!(err.to_string().contains("404"), "unexpected error: {err}");
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. get_streaming
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_streaming_takes_over_chunked_response() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        serve_requests(listener, 2, no_serving_conns(), |_| {
            let mut out = head(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "text/plain"), ("Transfer-Encoding", "chunked")],
            );
            out.extend_from_slice(&chunk_frame(b"hello "));
            out.extend_from_slice(&chunk_frame(b"chunked "));
            out.extend_from_slice(&chunk_frame(b"world"));
            out.extend_from_slice(b"0\r\n\r\n");
            out
        })
        .await;
    });

    let mut session = potato::Session::new();
    // 强制流式：body 为 Stream
    let mut res = session
        .get_streaming(&format!("http://127.0.0.1:{port}/stream"), vec![])
        .await?;
    assert!(matches!(res.body, HttpResponseBody::Stream(_)));
    assert_eq!(res.body.data().await, b"hello chunked world");

    // 对照：普通 get 对同一 chunked 响应走完整读取（Data）
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/stream"), vec![])
        .await?;
    assert!(matches!(res.body, HttpResponseBody::Data(_)));
    assert_eq!(res.body.data().await, b"hello chunked world");
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. 流式上传
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_stream_uploads_chunked_body() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let payload: Vec<u8> = (0..20 * 1024).map(|i| (i % 251) as u8).collect();
    let payload_for_server = payload.clone();
    let seen = Arc::new(Mutex::new(Vec::<(String, Vec<u8>, usize)>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        // 两次上传复用同一 keep-alive 连接
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        for _ in 0..2 {
            let Ok((req, body, frames)) = read_chunked_request(&mut stream).await else {
                return;
            };
            seen_in_server
                .lock()
                .unwrap()
                .push((req.request_line.clone(), body, frames));
            let _ = stream.write_all(&resp("HTTP/1.1 200 OK", &[], b"ok")).await;
            let _ = stream.flush().await;
        }
    });

    let mut session = potato::Session::new();
    // 源 1：tokio duplex 异步读端
    let (mut writer_half, reader_half) = tokio::io::duplex(64 * 1024);
    let payload_for_duplex = payload.clone();
    tokio::spawn(async move {
        let _ = writer_half.write_all(&payload_for_duplex).await;
    });
    let mut res = session
        .post_stream(&format!("http://127.0.0.1:{port}/up"), reader_half, vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"ok");

    // 源 2：字节切片（PUT，经 send_request_streaming 通用入口）
    let res = session
        .send_request_streaming(
            HttpMethod::PUT,
            &format!("http://127.0.0.1:{port}/up"),
            &payload[..],
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);

    server.await.unwrap();
    let uploads = seen.lock().unwrap();
    assert_eq!(uploads.len(), 2);
    assert!(uploads[0].0.starts_with("POST"), "got: {}", uploads[0].0);
    assert!(uploads[1].0.starts_with("PUT"), "got: {}", uploads[1].0);
    assert_eq!(uploads[0].1, payload_for_server);
    assert_eq!(uploads[1].1, payload_for_server);
    // 8192 读缓冲切 20KiB → 恰好 3 个 chunk 帧
    assert_eq!(uploads[1].2, 3, "slice source must chunk in 8KiB frames");
    Ok(())
}

// ---------------------------------------------------------------------------
// 7. multipart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multipart_form_posts_well_formed_bytes() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 1, no_serving_conns(), move |req| {
            seen_in_server.lock().unwrap().push(req);
            resp("HTTP/1.1 200 OK", &[], b"received")
        })
        .await;
    });

    let form = MultipartForm::with_boundary("XBOUND9")
        .text("field", "value")
        .file("f", "a.txt", "text/plain", b"file-bytes".to_vec());
    assert_eq!(
        form.content_type(),
        "multipart/form-data; boundary=XBOUND9"
    );
    let partial = "--XBOUND9\r\n\
        Content-Disposition: form-data; name=\"field\"\r\n\r\n\
        value\r\n\
        --XBOUND9\r\n\
        Content-Disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\n\
        Content-Type: text/plain\r\n\r\n\
        file-bytes\r\n";
    assert_eq!(form.as_bytes(), partial.as_bytes());

    let mut session = potato::Session::new();
    let res = session
        .post_multipart(
            &format!("http://127.0.0.1:{port}/upload"),
            form,
            vec![],
        )
        .await?;
    assert_eq!(res.http_code, 200);

    server.await.unwrap();
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        req_header(&reqs[0], "Content-Type"),
        Some("multipart/form-data; boundary=XBOUND9")
    );
    let full = format!("{partial}--XBOUND9--\r\n");
    assert_eq!(reqs[0].body, full.as_bytes());
    drop(reqs);

    // into_body 追加终结 boundary；随机 boundary 形态合法
    let f2 = MultipartForm::with_boundary("B3").text("a", "1");
    assert!(f2.into_body().ends_with(b"--B3--\r\n"));
    let f3 = MultipartForm::new();
    assert!(f3
        .content_type()
        .starts_with("multipart/form-data; boundary="));
    Ok(())
}

// ---------------------------------------------------------------------------
// 8. Cookie
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cookie_jar_roundtrip_and_max_age_delete() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let seen_in_server = seen.clone();
    let server = tokio::spawn(async move {
        serve_requests(listener, 5, no_serving_conns(), move |req| {
            let path = req_path(&req).to_string();
            seen_in_server.lock().unwrap().push(req);
            match path.as_str() {
                "/login" => {
                    // 两条 Set-Cookie：一条带 Domain/Path，一条会话级带 Path
                    let mut out = head("HTTP/1.1 200 OK", &[
                        ("Set-Cookie", "a=1; Domain=127.0.0.1; Path=/"),
                        ("Set-Cookie", "b=2; Path=/sub"),
                    ]);
                    out.extend_from_slice(b"Content-Length: 2\r\n\r\nok");
                    out
                }
                "/logout" => resp(
                    "HTTP/1.1 200 OK",
                    &[("Set-Cookie", "a=1; Max-Age=0")],
                    b"bye",
                ),
                _ => resp("HTTP/1.1 200 OK", &[], b"ok"),
            }
        })
        .await;
    });

    let mut session = potato::Session::new().with_cookie_jar();
    let base = format!("http://127.0.0.1:{port}");
    session.get(&format!("{base}/login"), vec![]).await?;
    assert_eq!(
        session.cookie_jar_mut().map(|j| j.len()),
        Some(2),
        "two Set-Cookie entries must be captured"
    );

    session.get(&format!("{base}/other"), vec![]).await?;
    session.get(&format!("{base}/sub/deep"), vec![]).await?;
    session.get(&format!("{base}/logout"), vec![]).await?;
    assert_eq!(
        session.cookie_jar_mut().map(|j| j.len()),
        Some(1),
        "Max-Age=0 must delete the entry"
    );
    session.get(&format!("{base}/after"), vec![]).await?;

    server.await.unwrap();
    let reqs = seen.lock().unwrap();
    let cookie_of = |i: usize| req_header(&reqs[i], "Cookie").unwrap_or("").to_string();
    assert!(
        cookie_of(1).contains("a=1") && !cookie_of(1).contains("b=2"),
        "/other must carry only the root-path cookie, got: {}",
        cookie_of(1)
    );
    assert!(
        cookie_of(2).contains("a=1") && cookie_of(2).contains("b=2"),
        "/sub/deep must carry both cookies, got: {}",
        cookie_of(2)
    );
    assert!(
        !cookie_of(3).is_empty(),
        "logout request still carries cookies"
    );
    assert!(
        !cookie_of(4).contains("a=1"),
        "deleted cookie must not be sent anymore, got: {}",
        cookie_of(4)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 9. 连接池
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connection_pool_reuses_conn_after_host_switch() -> anyhow::Result<()> {
    let listener_a = TcpListener::bind("127.0.0.1:0").await?;
    let port_a = listener_a.local_addr()?.port();
    let listener_b = TcpListener::bind("127.0.0.1:0").await?;
    let port_b = listener_b.local_addr()?.port();

    let seen_a = Arc::new(Mutex::new(Vec::<String>::new()));
    let serving_a = Arc::new(AtomicUsize::new(0));
    let (seen_a_in_server, serving_a_in_server) = (seen_a.clone(), serving_a.clone());
    let server_a = tokio::spawn(async move {
        serve_requests(listener_a, 2, serving_a_in_server, move |req| {
            seen_a_in_server.lock().unwrap().push(req_path(&req).to_string());
            resp("HTTP/1.1 200 OK", &[], b"a")
        })
        .await;
    });
    let serving_b = Arc::new(AtomicUsize::new(0));
    let serving_b_in_server = serving_b.clone();
    let server_b = tokio::spawn(async move {
        serve_requests(listener_b, 1, serving_b_in_server, |_| {
            resp("HTTP/1.1 200 OK", &[], b"b")
        })
        .await;
    });

    let mut session = potato::Session::new().with_connection_pool(4);
    let base = format!("http://127.0.0.1:{port_a}");
    let base_b = format!("http://127.0.0.1:{port_b}");
    session.get(&format!("{base}/x"), vec![]).await?;
    session.get(&format!("{base_b}/x"), vec![]).await?;
    session.get(&format!("{base}/y"), vec![]).await?;

    // 连接复用断言按「服务过请求的连接数」口径：WSL mirrored 网络并行负载
    // 下 listener 偶发幽灵 accept（零请求连接），裸 accept 计数会误报
    assert_eq!(
        serving_a.load(Ordering::SeqCst),
        1,
        "second visit to host A must reuse the pooled connection"
    );
    assert_eq!(serving_b.load(Ordering::SeqCst), 1);
    assert_eq!(seen_a.lock().unwrap().as_slice(), ["/x", "/y"]);
    server_a.await.unwrap();
    server_b.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 10. Trailers（h1 chunked）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chunked_trailers_are_parsed_into_response() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        // 多连接长驻（限 8 条）：WSL mirrored 网络下 loopback 建连可能瞬时
        // RST，客户端限次重试时本服务器须能承接重试连接
        serve_requests(listener, 8, no_serving_conns(), |_| {
            let mut out = head(
                "HTTP/1.1 200 OK",
                &[
                    ("Transfer-Encoding", "chunked"),
                    ("Trailer", "X-Checksum"),
                ],
            );
            out.extend_from_slice(&chunk_frame(b"hello"));
            out.extend_from_slice(b"0\r\nX-Checksum: deadbeef\r\n\r\n");
            out
        })
        .await;
    });

    for attempt in 0..8 {
        let mut session = potato::Session::new();
        match session
            .get(&format!("http://127.0.0.1:{port}/trailer"), vec![])
            .await
        {
            Ok(mut res) => {
                assert_eq!(res.body.data().await, b"hello");
                assert_eq!(
                    res.trailers.get("X-Checksum").map(|v| &**v),
                    Some("deadbeef")
                );
                break;
            }
            Err(_err) if attempt < 7 => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(err) => return Err(err),
        }
    }
    // quota 8 大于实际连接数（重试余量），任务不会自然退出，中止收尾
    server.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// 11. 103 Early Hints
// ---------------------------------------------------------------------------

/// 相对 Location 重定向：绝对路径（/r2）与相对路径（r2）都应保留
/// 端口与路径正确重建（回归：曾把 authority 与路径拼到一起连 80 端口）
#[tokio::test]
async fn redirect_relative_locations_preserve_port_and_path() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        serve_requests(listener, 4, no_serving_conns(), |req| {
            match req_path(&req) {
                "/abs" => resp(
                    "HTTP/1.1 302 Found",
                    &[("Location", "/rel-target")],
                    b"",
                ),
                "/rel" => resp("HTTP/1.1 302 Found", &[("Location", "target")], b""),
                _ => resp("HTTP/1.1 200 OK", &[], b"done"),
            }
        })
        .await;
    });

    let mut session = potato::Session::new().with_follow_redirects(3);
    // 绝对路径 Location
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/abs"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"done");
    // 相对路径 Location
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/rel"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"done");
    server.await.unwrap();
    Ok(())
}

/// 103 early hints 在普通 get（Data 路径）下同样应被收集
#[tokio::test]
async fn early_hints_collected_on_plain_get_data_path() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        // Windows 上带未读请求数据关连接会触发 RST 丢响应：先读完请求
        if read_raw_request(&mut stream).await.is_err() {
            return;
        }
        let _ = stream
            .write_all(&head(
                "HTTP/1.1 103 Early Hints",
                &[("Link", "</style.css>; rel=preload")],
            ))
            .await;
        let _ = stream.flush().await;
        let _ = stream
            .write_all(&resp("HTTP/1.1 200 OK", &[], b"ok"))
            .await;
    });

    let mut session = potato::Session::new();
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/page"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"ok");
    assert_eq!(
        res.early_hints,
        vec!["</style.css>; rel=preload".to_string()],
        "103 hints must survive the non-streaming Data path"
    );
    server.await.unwrap();
    Ok(())
}

#[tokio::test]
async fn early_hints_103_links_are_collected() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        // Windows 上带未读请求数据关连接会触发 RST 丢响应：先读完请求
        if read_raw_request(&mut stream).await.is_err() {
            return;
        }
        // 先发 103（含一条 Link），再发 chunked 200（自身另有一条 Link）
        let _ = stream
            .write_all(&head(
                "HTTP/1.1 103 Early Hints",
                &[("Link", "</style.css>; rel=preload")],
            ))
            .await;
        let _ = stream.flush().await;
        let mut out = head(
            "HTTP/1.1 200 OK",
            &[
                ("Link", "</app.js>; rel=preload"),
                ("Content-Type", "text/plain"),
                ("Transfer-Encoding", "chunked"),
            ],
        );
        out.extend_from_slice(&chunk_frame(b"ok"));
        out.extend_from_slice(b"0\r\n\r\n");
        let _ = stream.write_all(&out).await;
    });

    let mut session = potato::Session::new();
    // 走 get_streaming 流式路径断言收集语义：Data 路径当前存在
    // early_hints 丢失缺陷——read_full_after_head 重解析响应头生成新
    // HttpResponse，read_response_head_policy 回填的 early_hints 未被
    // 带上（详见最终报告），仅流式接管路径保留该字段
    let mut res = session
        .get_streaming(&format!("http://127.0.0.1:{port}/page"), vec![])
        .await?;
    assert_eq!(res.http_code, 200);
    assert_eq!(res.body.data().await, b"ok");
    assert_eq!(
        res.early_hints,
        vec!["</style.css>; rel=preload".to_string()],
        "103 Link headers must be collected into early_hints"
    );
    assert_eq!(res.get_header("Link"), Some("</app.js>; rel=preload"));
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 12. Range 纯函数与 206 消费
// ---------------------------------------------------------------------------

#[test]
fn parse_content_range_accepts_valid_and_rejects_malformed() {
    let cr = parse_content_range("bytes 0-99/1000").expect("valid content-range");
    assert_eq!((cr.start, cr.end, cr.total), (0, 99, Some(1000)));

    // 总长未知形态
    let cr = parse_content_range("bytes 10-19/*").expect("unknown total");
    assert_eq!((cr.start, cr.end, cr.total), (10, 19, None));

    for bad in [
        "bytes */1234",   // * 区间形态按非法拒绝
        "bytes */*",      // 同上
        "items 0-1/2",    // 非 bytes 单位
        "bytes 5-2/10",   // end < start
        "bytes 10-20/10", // end 越过 total
        "0-99/1000",      // 缺 bytes 前缀
        "bytes 0-99",     // 缺 '/'
    ] {
        assert!(
            parse_content_range(bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn parse_multipart_byteranges_splits_parts() {
    let content_type = "multipart/byteranges; boundary=BYTERANGE123";
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        b"--BYTERANGE123\r\n\
         Content-Type: text/plain\r\n\
         Content-Range: bytes 0-4/20\r\n\
         \r\n\
         hello\r\n",
    );
    body.extend_from_slice(
        b"--BYTERANGE123\r\n\
         Content-Range: bytes 10-14/20\r\n\
         \r\n\
         world\r\n",
    );
    body.extend_from_slice(b"--BYTERANGE123--\r\n");

    let parts = parse_multipart_byteranges(content_type, &body).expect("two parts");
    assert_eq!(parts.len(), 2);
    assert_eq!((parts[0].start, parts[0].end), (0, 4));
    assert_eq!(parts[0].data, b"hello");
    assert_eq!((parts[1].start, parts[1].end), (10, 14));
    assert_eq!(parts[1].data, b"world");

    // 缺 boundary 参数 → 报错
    assert!(parse_multipart_byteranges("multipart/byteranges", &body).is_err());
    // 空段 → 报错
    assert!(parse_multipart_byteranges(content_type, b"nothing here").is_err());
}

#[tokio::test]
async fn single_range_206_response_is_consumed() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        serve_requests(listener, 1, no_serving_conns(), |_| {
            resp(
                "HTTP/1.1 206 Partial Content",
                &[("Content-Range", "bytes 2-5/10")],
                b"CDEF",
            )
        })
        .await;
    });

    let mut session = potato::Session::new();
    let mut res = session
        .get(&format!("http://127.0.0.1:{port}/range"), vec![])
        .await?;
    assert_eq!(res.http_code, 206);
    assert_eq!(res.body.data().await, b"CDEF");
    let cr = parse_content_range(
        res.headers
            .get("Content-Range")
            .map(|v| &**v)
            .expect("206 must carry Content-Range"),
    )?;
    assert_eq!((cr.start, cr.end, cr.total), (2, 5, Some(10)));
    server.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// 13. 明文 HTTP 代理（CONNECT 隧道 + 绝对 URL 转发）
// ---------------------------------------------------------------------------

/// 自签证书 acceptor（rcgen，dev-dependency）
fn self_signed_acceptor() -> anyhow::Result<tokio_rustls::TlsAcceptor> {
    // 幂等安装 aws-lc-rs provider（potato 服务端入口同样做法）
    let _ = tokio_rustls::rustls::crypto::CryptoProvider::install_default(
        potato::crypto::crypto_provider(),
    );
    let ck = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])?;
    let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
        ck.signing_key.serialize_der().into(),
    );
    let provider = potato::crypto::default_crypto_provider_arc();
    let cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![ck.cert.der().clone()], key)?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
}

#[tokio::test]
async fn https_target_via_connect_proxy_with_basic_auth() -> anyhow::Result<()> {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = proxy_listener.local_addr()?.port();
    let target_listener = TcpListener::bind("127.0.0.1:0").await?;
    let target_port = target_listener.local_addr()?.port();

    let proxy_seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let proxy_seen_in_server = proxy_seen.clone();
    let proxy = tokio::spawn(async move {
        // 多连接长驻（限 8 条）：WSL mirrored 网络下 loopback 建连可能瞬时
        // RST，客户端流程限次重试时本服务器须能继续接续
        for _ in 0..8 {
            let Ok((mut client, _)) = proxy_listener.accept().await else {
                return;
            };
            let Ok(req) = read_raw_request(&mut client).await else {
                return;
            };
            proxy_seen_in_server.lock().unwrap().push(req);
            let _ = client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await;
            let _ = client.flush().await;
            let Ok(mut target) = TcpStream::connect(("127.0.0.1", target_port)).await else {
                continue;
            };
            let _ = tokio::io::copy_bidirectional(&mut client, &mut target).await;
        }
    });

    let acceptor = self_signed_acceptor()?;
    let target = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((tcp, _)) = target_listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                continue;
            };
            if let Ok(req) = read_raw_request(&mut tls).await {
                let body = if req_path(&req) == "/secure-path" {
                    "behind-tls"
                } else {
                    "wrong-path"
                };
                let _ = tls.write_all(&resp("HTTP/1.1 200 OK", &[], body.as_bytes())).await;
                let _ = tls.flush().await;
            }
        }
    });

    // ProxyConfig::from_url 纯解析顺带覆盖
    let cfg = potato::ProxyConfig::from_url("http://alice:secret@proxy.local:8123")?;
    assert_eq!(cfg.host, "proxy.local");
    assert_eq!(cfg.port, 8123);
    assert_eq!(cfg.auth, Some(("alice".to_string(), "secret".to_string())));
    let cfg = potato::ProxyConfig::from_url("http://proxy.local")?;
    assert_eq!(cfg.port, 80);
    assert_eq!(cfg.auth, None);

    let tls_cfg = potato::ClientTlsConfig::new().with_dangerous_skip_verification();
    // 客户端流程限次重试：WSL mirrored 网络下 loopback 建连可能瞬时 RST
    // （实测表现为 get 报 Connection reset by peer），重试覆盖传输层瞬态；
    // 代理与目标服务器为多连接长驻，可承接重试
    for attempt in 0..8 {
        let mut session = potato::Session::new()
            .with_tls_config(tls_cfg.clone())
            .with_proxy(&format!("http://alice:secret@127.0.0.1:{proxy_port}"))?;
        match session
            .get(
                &format!("https://127.0.0.1:{target_port}/secure-path"),
                vec![],
            )
            .await
        {
            Ok(res) => {
                let mut res = res;
                assert_eq!(res.http_code, 200);
                assert_eq!(res.body.data().await, b"behind-tls");
                break;
            }
            // 传输层瞬态（RST/停滞）：换会话重试；服务器为多连接长驻可承接
            Err(_err) if attempt < 7 => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(err) => return Err(err),
        }
    }

    // 隧道保持打开（客户端连接未断开），copy_bidirectional 不会自行返回；
    // CONNECT 报文早已捕获，中止两个长驻任务收尾即可
    proxy.abort();
    target.abort();
    let reqs = proxy_seen.lock().unwrap();
    assert_eq!(
        reqs[0].request_line,
        format!("CONNECT 127.0.0.1:{target_port} HTTP/1.1")
    );
    assert_eq!(
        req_header(&reqs[0], "Proxy-Authorization"),
        Some("Basic YWxpY2U6c2VjcmV0"),
        "CONNECT must carry the Basic proxy credential"
    );
    Ok(())
}

#[tokio::test]
async fn plain_http_target_via_proxy_uses_absolute_url_target() -> anyhow::Result<()> {
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = proxy_listener.local_addr()?.port();
    // 明文转发形态：代理即响应端点，目标端口仅用于断言改写后的请求目标
    let target_port = free_port();

    let proxy_seen = Arc::new(Mutex::new(Vec::<RawReq>::new()));
    let proxy_seen_in_server = proxy_seen.clone();
    let proxy = tokio::spawn(async move {
        // quota 8：WSL mirrored 网络下建连瞬时 RST 时客户端限次重试，
        // 本服务器须能承接重试请求（重试请求与首次内容一致，断言取首条）
        serve_requests(proxy_listener, 8, no_serving_conns(), move |req| {
            proxy_seen_in_server.lock().unwrap().push(req);
            resp("HTTP/1.1 200 OK", &[], b"via-plain-proxy")
        })
        .await;
    });

    for attempt in 0..8 {
        let mut session = potato::Session::new().with_proxy_config(potato::ProxyConfig {
            host: "127.0.0.1".to_string(),
            port: proxy_port,
            auth: None,
        });
        match session
            .get(
                &format!("http://127.0.0.1:{target_port}/plain"),
                vec![],
            )
            .await
        {
            Ok(res) => {
                let mut res = res;
                assert_eq!(res.http_code, 200);
                assert_eq!(res.body.data().await, b"via-plain-proxy");
                break;
            }
            Err(_err) if attempt < 7 => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(err) => return Err(err),
        }
    }

    // quota 8 大于实际请求数（重试余量），任务不会自然退出，中止收尾
    proxy.abort();
    let reqs = proxy_seen.lock().unwrap();
    assert_eq!(
        reqs[0].request_line,
        format!("GET http://127.0.0.1:{target_port}/plain HTTP/1.1"),
        "plain proxy must rewrite the request target to absolute form"
    );
    assert_eq!(req_header(&reqs[0], "Proxy-Authorization"), None);
    Ok(())
}

// ---------------------------------------------------------------------------
// 14. h2c（明文 HTTP/2）
// ---------------------------------------------------------------------------

#[cfg(feature = "http2")]
mod h2c_tests {
    use super::*;

    #[potato::http_get("/h2c_hi")]
    async fn h2c_hi(_req: &mut potato::HttpRequest) -> potato::HttpResponse {
        potato::HttpResponse::text("h2c-ok")
    }

    async fn start_h2c_server() -> anyhow::Result<u16> {
        let port = free_port();
        let mut server = potato::HttpServer::new(format!("127.0.0.1:{port}"));
        server.configure(|ctx| {
            ctx.use_handlers();
        })?;
        tokio::spawn(async move {
            let _ = server.serve_http2_without_encrypt().await;
        });
        wait_port_open(port).await?;
        Ok(port)
    }

    #[tokio::test]
    async fn h2c_session_and_shared_client_roundtrip() -> anyhow::Result<()> {
        let port = start_h2c_server().await?;
        let base = format!("http://127.0.0.1:{port}");

        // H2Session：http:// 目标走 h2c prior knowledge
        let mut sess = potato::client::http2::H2Session::new();
        let mut res = sess.get(&format!("{base}/h2c_hi"), vec![]).await?;
        assert_eq!(res.http_code, 200);
        assert_eq!(res.body.data().await, b"h2c-ok");

        // 会话导出并发句柄共享同一 h2 连接
        let shared_from_sess = sess.share()?;
        let mut res = shared_from_sess
            .request(HttpMethod::GET, "/h2c_hi", vec![], vec![])
            .await?;
        assert_eq!(res.http_code, 200);
        assert_eq!(res.body.data().await, b"h2c-ok");

        // 直连惰性建连句柄：同一连接上并发两个请求（多路复用）
        let client = potato::client::http2::SharedH2Client::connect(&base)?;
        let (r1, r2) = tokio::join!(
            client.request(HttpMethod::GET, "/h2c_hi", vec![], vec![]),
            client.request(HttpMethod::GET, "/h2c_hi", vec![], vec![])
        );
        assert_eq!(r1?.http_code, 200);
        assert_eq!(r2?.http_code, 200);
        Ok(())
    }
}
