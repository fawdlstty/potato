#![cfg(all(feature = "std", feature = "git"))]
//! git smart HTTP 端到端测试（todo_git.md 方案 A P1+P2+P3）：HTTP 层手写请求
//! 断言（TcpStream 直连，参考 test_tus 模式）。覆盖：宏路由分发（含
//! `{reponame}.git` 字面后缀匹配、未挂载 op 403）、401/404 拒绝映射、
//! info/refs 广告 pkt-line 格式（upload 与 receive 两面）、upload-pack
//! 全量 clone（NAK + pack，`git index-pack --strict` 校验）、side-band-64k
//! 帧结构与 band 3 错误路径、include-tag 可达 tag 补送、want 校验（未知/
//! 不可达对象拒、可达对象放行）、shallow/deepen 浅克隆（深度截断、
//! deepen-relative、deepen-since/-not、unshallow、服务端 graft）与 filter
//! 部分克隆全规格（blob:none/limit、tree:0、object:type、combine、非法
//! spec ERR）、receive-pack push 引擎（建/更/删 ref、CAS、连通性检查、
//! atomic、pre/post-receive 钩子、push-options、side-band 报告分帧、浅
//! 客户端 push 放行）与真 git e2e（无 git 可执行的环境自动跳过）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use potato::{GitRepo, HttpServer, HttpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(23200);
static FIXTURE: OnceLock<PathBuf> = OnceLock::new();
static SERVER_ADDR: OnceLock<String> = OnceLock::new();
/// push 钩子观测台：pre/post-receive 收到的 push-options 逐次记录
///（格式 `pre a,b` / `post a,b`），用例以自有 option 串断言包含关系。
static PUSH_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

const READ_TIMEOUT: Duration = Duration::from_secs(10);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// fixture 仓库：worktree 两提交 + annotated tag → bare 克隆
// ---------------------------------------------------------------------------

fn run_git(cwd: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git command must be available for this test");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 真 git e2e 的环境守卫：无 git 可执行的环境（部分 CI/Windows 裸机）
/// 跳过而非挂掉（测试通过但打印跳过原因）。须在 `server_addr()`（构建
/// fixture）之前调用。
fn real_git_available() -> bool {
    matches!(
        std::process::Command::new("git").arg("--version").output(),
        Ok(out) if out.status.success()
    )
}

fn build_fixture() -> PathBuf {
    // 隔离本机 git 全局/系统配置：Windows 常见默认 core.autocrlf=true 会把
    // clone checkout 出的 LF 文本转成 CRLF，破坏逐字节内容断言；测试全部
    // 用 -c 自配身份（不依赖全局配置），替换为空受控配置零损失。
    std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    let base = std::env::temp_dir().join(format!("potato_git_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let work = base.join("work");
    let bare = base.join("demo.git");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(base.join("gitconfig"), "[core]\n\tautocrlf = false\n").unwrap();
    std::env::set_var("GIT_CONFIG_GLOBAL", base.join("gitconfig"));
    // fixture 根目录自身初始化为仓库：pack 校验辅助在 check_dir（即 base）
    // 里跑 git index-pack，部分 Windows git 版本在仓库外独立运行该子命令
    // 会崩溃（段错误且无 stderr），仓库内运行则正常。
    run_git(&base, &["init", "-q", "."]);
    run_git(&base, &["init", "-b", "main", work.to_str().unwrap()]);
    std::fs::write(work.join("hello.txt"), b"hello potato git\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "first"],
    );
    std::fs::write(work.join("second.txt"), b"second file\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "second"],
    );
    // annotated tag 的 tagger 身份用 -c 自配，不依赖全局 git 配置
    run_git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "tag",
            "-a",
            "v1.0",
            "-m",
            "release",
        ],
    );
    run_git(
        &base,
        &[
            "clone",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    // 空裸仓（零 ref）：receive/upload 两面空仓广告形态测试用。
    run_git(
        &base,
        &["init", "--bare", "-b", "main", base.join("empty.git").to_str().unwrap()],
    );
    bare
}

// ---------------------------------------------------------------------------
// 宏标注 handler：鉴权（alice/secret）+ 按仓参数开裸仓；push 面带
// pre/post-receive 钩子（blocked 分支拒绝 + push-options 观测台）
// ---------------------------------------------------------------------------

/// handler 的仓目录解析：fixture base 下的 `<repo>.git`（demo.git 即
/// 基准裸仓，其余为各用例自建仓）。
fn fixture_repo_dir(repo: &str) -> PathBuf {
    FIXTURE
        .get()
        .expect("fixture ready")
        .parent()
        .unwrap()
        .join(format!("{repo}.git"))
}

fn guard_repo_name(repo: &str) -> anyhow::Result<()> {
    if repo.is_empty() || repo.contains('/') || repo.contains("..") {
        anyhow::bail!("unknown repo {repo}");
    }
    Ok(())
}

fn check_auth(req: &HttpRequest, scope: &str) -> anyhow::Result<()> {
    let Some((name, pass)) = req.basic_auth_credentials() else {
        anyhow::bail!("no credentials");
    };
    if name != "alice" || pass != "secret" {
        anyhow::bail!("bad credentials for {scope}");
    }
    Ok(())
}

#[potato::git_clone("/{user}/{repo}.git")]
async fn clone_handler(req: &mut HttpRequest, user: String, repo: String) -> anyhow::Result<GitRepo> {
    check_auth(req, &format!("{user}/{repo}"))?;
    guard_repo_name(&repo)?;
    GitRepo::open(fixture_repo_dir(&repo))
}

/// 单段模板 clone-only 面（无 `#[git_push]` 挂载）：钉死「只挂 clone 未挂
/// push 时 receive-pack 请求 403」的分发语义。
#[potato::git_clone("/{solo}.git")]
async fn clone_only_handler(req: &mut HttpRequest, solo: String) -> anyhow::Result<GitRepo> {
    check_auth(req, &solo)?;
    GitRepo::open(FIXTURE.get().expect("fixture ready"))
}

#[potato::git_push("/{user}/{repo}.git")]
async fn push_handler(req: &mut HttpRequest, user: String, repo: String) -> anyhow::Result<GitRepo> {
    check_auth(req, &format!("{user}/{repo}"))?;
    guard_repo_name(&repo)?;
    let repo = GitRepo::open(fixture_repo_dir(&repo))?;
    Ok(repo
        .pre_receive(|_repo, cmds, opts| {
            PUSH_LOG
                .lock()
                .unwrap()
                .push(format!("pre {}", opts.join(",")));
            if cmds.iter().any(|c| c.refname.ends_with("/blocked")) {
                anyhow::bail!("blocked branch policy");
            }
            Ok(())
        })
        .post_receive(|_repo, cmds, opts| {
            // post 只收实际落盘成功的命令子集；refs 另记一行，供「成功子集」
            // 断言使用（与 options 行解耦，refname 各用例互不冲突）
            let refs = cmds
                .iter()
                .map(|c| c.refname.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let mut log = PUSH_LOG.lock().unwrap();
            log.push(format!("post {}", opts.join(",")));
            log.push(format!("post-refs {refs}"));
            Ok(())
        }))
}

async fn server_addr() -> String {
    // get_or_init 互斥保证 fixture 构建 + 服务启动只发生一次。服务挂在
    // 独立线程 + 独立 runtime 上：#[tokio::test] 各测试的 runtime 随
    // 测试结束销毁，spawn 进其中的 server 会一并死亡（曾致后续测试
    // 全部 Connection refused）
    let addr = SERVER_ADDR
        .get_or_init(|| {
            FIXTURE.set(build_fixture()).ok();
            let addr = format!("127.0.0.1:{}", get_test_port());
            let bind_addr = addr.clone();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async move {
                    let mut server = HttpServer::new(&bind_addr);
                    let _ = server.configure(|ctx| {
                        ctx.use_handlers();
                    });
                    let _ = server.serve_http().await;
                });
            });
            addr
        })
        .clone();
    sleep(Duration::from_millis(300)).await;
    addr
}

// ---------------------------------------------------------------------------
// HTTP 工具：单发一收（Connection: close 保证 EOF 终止）+ chunked 解码
// ---------------------------------------------------------------------------

struct RawResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn http_request(addr: &str, request: impl AsRef<[u8]>) -> anyhow::Result<RawResponse> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request.as_ref()).await?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = timeout(READ_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let pos = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no response head"))?;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let mut lines = head.lines();
    let status_line = lines.next().ok_or_else(|| anyhow::anyhow!("empty head"))?;
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("bad status line {status_line}"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(RawResponse {
        status,
        headers,
        body: buf[pos + 4..].to_vec(),
    })
}

fn decode_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(line_rel) = body[pos..].windows(2).position(|w| w == b"\r\n") {
        let size_line = String::from_utf8_lossy(&body[pos..pos + line_rel]).trim().to_string();
        let size = usize::from_str_radix(&size_line, 16)
            .unwrap_or_else(|_| panic!("bad chunk size `{size_line}`"));
        pos += line_rel + 2;
        if size == 0 {
            break;
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size + 2;
    }
    out
}

// ---------------------------------------------------------------------------
// pkt-line 工具
// ---------------------------------------------------------------------------

fn pkt_lines(body: &[u8]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let len_str = std::str::from_utf8(&body[pos..pos + 4]).expect("pkt len ascii");
        let len = usize::from_str_radix(len_str, 16).expect("pkt len hex");
        if len == 0 {
            out.push(None);
            pos += 4;
            continue;
        }
        assert!(len >= 4 && pos + len <= body.len(), "pkt bounds");
        let content = String::from_utf8_lossy(&body[pos + 4..pos + len]).into_owned();
        // pkt-line 文本行约定带尾 \n,剥掉便于按 refname 断言
        out.push(Some(content.trim_end_matches('\n').to_string()));
        pos += len;
    }
    out
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

/// 无凭据 → 401 + WWW-Authenticate: Basic；错凭据（带 Authorization）→ 404。
#[tokio::test]
async fn auth_reject_mapping() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 401, "no credentials must 401");
    let www = res
        .headers
        .get("www-authenticate")
        .expect("WWW-Authenticate header");
    assert!(
        www.to_ascii_lowercase().starts_with("basic"),
        "must challenge basic auth, got {www}"
    );

    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic aW52YWxpZDppbnZhbGlk\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 404, "wrong credentials must 404 (same as missing repo)");
}

/// 广告格式：# service 头、flush、HEAD 首条挂 caps、refs 排序、tag peel
/// 条目、结尾 flush、Content-Type 精确、no-cache 头。
#[tokio::test]
async fn refs_advertisement_format() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-advertisement")
    );
    assert_eq!(
        res.headers.get("cache-control").map(String::as_str),
        Some("no-cache")
    );
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines.first().unwrap().as_deref(),
        Some("# service=git-upload-pack"),
        "first pkt-line must be service header"
    );
    assert!(matches!(lines.get(1), Some(None)), "second must be flush");
    let refs: Vec<&String> = lines[2..]
        .iter()
        .filter_map(|l| l.as_ref())
        .take_while(|l| l.len() > 4 && l.as_bytes()[40] == b' ')
        .collect();
    assert!(!refs.is_empty(), "must advertise refs");
    // HEAD 首条，能力声明挂 NUL 之后
    let head_line = refs[0];
    let head_oid = &head_line[..40];
    let after_oid = &head_line[41..]; // 跳过 40 hex 与空格
    let (refname, caps) = after_oid
        .split_once('\x00')
        .unwrap_or((after_oid, ""));
    assert_eq!(refname, "HEAD", "first ref must be HEAD: {head_line}");
    assert!(
        caps.contains("ofs-delta")
            && caps.contains("no-progress")
            && caps.contains("include-tag")
            && caps.contains("side-band-64k"),
        "caps must ride first ref after NUL: {head_line}"
    );
    for cap in [
        "shallow",
        "filter",
        "deepen-since",
        "deepen-not",
        "deepen-relative",
        "allow-reachable-sha1-in-want",
    ] {
        assert!(
            caps.split(' ').any(|c| c == cap),
            "P2b caps must advertise {cap}: {caps}"
        );
    }
    // agent 能力（协议惯例版本串）与 symref=HEAD（HEAD 为符号引用且目标
    // 存在时挂首条 ref 行 caps，值为完整 refname）。
    assert!(
        caps.split(' ').any(|c| c.starts_with("agent=potato/")),
        "agent capability must be advertised: {caps}"
    );
    assert!(
        caps.contains("symref=HEAD:refs/heads/main"),
        "symref=HEAD must ride the HEAD line caps: {caps}"
    );
    assert!(!head_oid.is_empty());
    // tag 条目与 peel 条目相邻
    let tag_idx = refs.iter().position(|l| l.ends_with(" refs/tags/v1.0")).expect("tag advertised");
    assert!(
        refs[tag_idx + 1].ends_with(" refs/tags/v1.0^{}"),
        "peeled entry must follow annotated tag: {:?}",
        &refs[tag_idx..tag_idx + 2]
    );
    // 结尾 flush
    assert!(matches!(lines.last(), Some(None)), "must end with flush");
}

/// upload-pack 全量 clone：want HEAD → 200 chunked，NAK 行 + pack，
/// `git index-pack --strict` 校验 pack 完整性。
#[tokio::test]
async fn upload_pack_full_clone() {
    let addr = server_addr().await;
    // 从广告取 HEAD oid
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let lines = pkt_lines(&res.body);
    let head_line = lines
        .iter()
        .flatten()
        .find(|l| l.len() > 41 && l[41..].split('\x00').next() == Some("HEAD"))
        .expect("HEAD advertised")
        .clone();
    let head_oid: String = head_line[..40].to_string();

    // POST git-upload-pack：want HEAD（带 caps）+ flush + done
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head_oid} ofs-delta no-progress\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(b"done"));
    let req = format!(
        "POST /alice/demo.git/git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(&body);
    let res = http_request(&addr, raw).await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-result")
    );
    let payload = decode_chunked(&res.body);
    assert!(payload.starts_with(b"0008NAK\n"), "must open with NAK pkt-line");
    let pack = &payload[8..]; // `0008` + `NAK\n` 共 8 字节
    assert_eq!(&pack[..4], b"PACK", "pack magic");
    assert_eq!(&pack[4..8], &[0, 0, 0, 2], "pack version 2");
    let num_objects = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]);
    assert!(num_objects >= 4, "two commits + two blobs + tree + tree + tag");

    // git index-pack --strict 校验
    let check_dir = FIXTURE.get().unwrap().parent().unwrap();
    let pack_file = check_dir.join("verify.pack");
    std::fs::write(&pack_file, pack).unwrap();
    let out = std::process::Command::new("git")
        .args(["index-pack", "--strict", pack_file.to_str().unwrap()])
        .current_dir(check_dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&pack_file);
    assert!(
        out.status.success(),
        "index-pack --strict must accept our pack: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 未知 want（服务端不存在的对象）→ ERR pkt-line。git v0 对「不存在」
/// 与「不可达」的 want 同文案（not our ref）。
#[tokio::test]
async fn unknown_want_err() {
    let addr = server_addr().await;
    let bad = "0".repeat(40);
    let body = upload_request(&bad, "", &[]);
    let res = post_upload(&addr, "demo", &body).await;
    assert_eq!(res.status, 200, "ERR rides a 200 protocol response");
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err_line.contains(&format!("not our ref {bad}")), "{err_line}");
}

// ---------------------------------------------------------------------------
// P2b upload-pack：shallow/deepen 浅克隆与 filter 部分克隆
// ---------------------------------------------------------------------------

/// 运行 git 命令并取 stdout（trim 后）。
fn git_out(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn fixture_head_oid() -> String {
    git_out(FIXTURE.get().unwrap(), &["rev-parse", "HEAD"])
}

/// fixture base（各用例自建裸仓 / pack 校验目录的公共父目录）。
fn fixture_base() -> PathBuf {
    FIXTURE.get().unwrap().parent().unwrap().to_path_buf()
}

/// upload-pack GET info/refs 广告。
async fn upload_refs(addr: &str, repo: &str) -> RawResponse {
    let req = format!(
        "GET /alice/{repo}.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
    );
    http_request(addr, req).await.unwrap()
}

/// 组装 upload-pack 请求体：want 行（首条挂 caps）+ 任意请求行 + flush。
/// want 行（首行挂能力集）+ 附加行（shallow/deepen/filter）+ flush +
/// `done`。真 git 客户端 stateless 回合恒以 done 收束（非 deepen 单回合；
/// deepen 首回合无 done 由 no_done_round_trips 单测覆盖），服务端只在
/// done 回合启 pack 管线。
fn upload_request(want: &str, caps: &str, extra: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {want}{caps}\n").as_bytes()));
    for line in extra {
        body.extend(pkt_line(format!("{line}\n").as_bytes()));
    }
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(b"done"));
    body
}

async fn post_upload(addr: &str, repo: &str, body: &[u8]) -> RawResponse {
    let req = format!(
        "POST /alice/{repo}.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(body);
    http_request(addr, raw).await.unwrap()
}

/// 剥浅克隆应答：shallow-update 段（`shallow`/`unshallow` 行）→ flush →
/// 裸 NAK → pack。返回（shallow 行, unshallow 行, pack 字节）。
fn shallow_response_of(res: &RawResponse) -> (Vec<String>, Vec<String>, Vec<u8>) {
    let payload = decode_chunked(&res.body);
    let mut shallow = Vec::new();
    let mut unshallow = Vec::new();
    let mut pos = 0;
    loop {
        assert!(pos + 4 <= payload.len(), "truncated shallow-update section");
        let len = usize::from_str_radix(
            std::str::from_utf8(&payload[pos..pos + 4]).expect("pkt len ascii"),
            16,
        )
        .expect("pkt len hex");
        if len == 0 {
            pos += 4;
            break;
        }
        let text = String::from_utf8_lossy(&payload[pos + 4..pos + len])
            .trim_end()
            .to_string();
        if let Some(oid) = text.strip_prefix("shallow ") {
            shallow.push(oid.to_string());
        } else if let Some(oid) = text.strip_prefix("unshallow ") {
            unshallow.push(oid.to_string());
        } else {
            panic!("unexpected pkt in shallow-update section: {text}");
        }
        pos += len;
    }
    assert_eq!(
        &payload[pos..pos + 8],
        b"0008NAK\n",
        "shallow-update must be followed by a bare NAK pkt-line"
    );
    (shallow, unshallow, payload[pos + 8..].to_vec())
}

/// index-pack（不带 --strict）建索引后 verify-pack -v 枚举对象行。浅克隆
/// /过滤 pack 按设计链接不完整（父链/树/blob 缺位），--strict 会拒绝——
/// 真 git 客户端对 shallow/filtered pack 同样不走 --strict。
fn pack_object_lines_lenient(check_dir: &Path, pack: &[u8], name: &str) -> Vec<String> {
    let pack_file = check_dir.join(format!("{name}.pack"));
    std::fs::write(&pack_file, pack).unwrap();
    let out = std::process::Command::new("git")
        .args(["index-pack", pack_file.to_str().unwrap()])
        .current_dir(check_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "index-pack must accept the pack: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let verify = std::process::Command::new("git")
        .args(["verify-pack", "-v", pack_file.to_str().unwrap()])
        .current_dir(check_dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&pack_file);
    let _ = std::fs::remove_file(check_dir.join(format!("{name}.idx")));
    assert!(
        verify.status.success(),
        "verify-pack must succeed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    String::from_utf8_lossy(&verify.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// 从 demo 克隆源仓：main 追加一提交并建 topic 分支（指向 main~），
/// 导出裸仓到 fixture base。返回（裸仓路径, main tip, topic tip）。
fn build_branchy_repo(name: &str) -> (PathBuf, String, String) {
    let base = fixture_base();
    let src = make_source_repo(&format!("{name}_src"));
    std::fs::write(src.join("third.txt"), b"third file\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "third"],
    );
    run_git(&src, &["branch", "topic", "main~"]);
    let main = git_rev_parse(&src, "refs/heads/main").unwrap();
    let topic = git_rev_parse(&src, "refs/heads/topic").unwrap();
    let bare = base.join(format!("{name}.git"));
    let _ = std::fs::remove_dir_all(&bare);
    run_git(
        &base,
        &[
            "clone",
            "--bare",
            "--quiet",
            src.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    (bare, main, topic)
}

/// 源仓追加 4KB 大 blob 提交并导出裸仓（blob:limit 边界测试用）。
/// 返回（裸仓路径, 大 blob oid, 小 blob oid）。
fn build_big_blob_repo(name: &str) -> (PathBuf, String, String) {
    let base = fixture_base();
    let src = make_source_repo(&format!("{name}_src"));
    std::fs::write(src.join("big.bin"), vec![0xAB_u8; 4096]).unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "big blob",
        ],
    );
    let big = git_out(&src, &["rev-parse", "HEAD:big.bin"]);
    let small = git_out(&src, &["rev-parse", "HEAD:hello.txt"]);
    let bare = base.join(format!("{name}.git"));
    let _ = std::fs::remove_dir_all(&bare);
    run_git(
        &base,
        &[
            "clone",
            "--bare",
            "--quiet",
            src.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    (bare, big, small)
}

/// want 存在但从广告 refs 不可达（hash-object 直写的孤儿对象）→ ERR
/// 「not our ref」。want 校验放宽口径：可达对象放行（部分克隆补拉），
/// 孤儿对象仍拒——对齐 git check_non_tip。
#[tokio::test]
async fn unreachable_want_not_our_ref() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("want_orphan");
    let tmp = bare.join("orphan.tmp");
    std::fs::write(&tmp, b"orphan blob referenced by nothing\n").unwrap();
    let orphan = git_out(&bare, &["hash-object", "-w", tmp.to_str().unwrap()]);
    let _ = std::fs::remove_file(&tmp);
    let body = upload_request(&orphan, "", &[]);
    let res = post_upload(&addr, "want_orphan", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err_line.contains(&format!("not our ref {orphan}")), "{err_line}");
}

/// deepen 1：首请求（客户端无浅边界）——shallow-update 恰一行
/// `shallow <tip>`，pack 只含 tip 提交（连同其树/blob），父链截断。
#[tokio::test]
async fn deepen_depth_one() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("deepen1");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();
    let body = upload_request(&head, " ofs-delta no-progress shallow", &["deepen 1"]);
    let res = post_upload(&addr, "deepen1", &body).await;
    assert_eq!(res.status, 200);
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![head.clone()], "tip commit is the only boundary");
    assert!(unshallow.is_empty(), "nothing to unshallow on first deepen");
    assert_eq!(&pack[..4], b"PACK");
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_deepen1");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        1,
        "exactly the tip commit packed: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with(&parent)),
        "boundary parent must not be packed: {lines:?}"
    );
    let tree = git_rev_parse(&bare, "HEAD^{tree}").unwrap();
    assert!(lines.iter().any(|l| l.starts_with(&tree)), "tip tree packed");
}

/// peek-EOF 回合表（git upload-pack：peek != EOF 才进 get_common_commits +
/// create_pack_file；对齐真 git stateless 实测——deepen 首回合应答只含
/// shallow-update 段，段后多出任何 NAK/pack 字节都会漏进客户端下一回合流，
/// 触发 "expected shallow list"）：
/// - 无 done 无 have：仅 shallow-update 段（无 deepen 时为空体）；
/// - 无 done 带 have：段 + 单 ack 模式裸 ACK 行（have 为公共点时；
///   无公共点则裸 NAK），无 pack；
/// - 带 done：段 + ACK/NAK + pack（其余 deepen 测试覆盖）。
#[tokio::test]
async fn no_done_round_trips() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("nodone");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();

    // deepen 首回合：want + deepen + flush（无 done）→ 仅 shallow 段。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head} side-band-64k\n").as_bytes()));
    body.extend(pkt_line(b"deepen 1"));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "nodone", &body).await;
    assert_eq!(res.status, 200);
    let payload = decode_chunked(&res.body);
    let mut expected = pkt_line(format!("shallow {head}\n").as_bytes());
    expected.extend_from_slice(b"0000");
    assert_eq!(
        payload, expected,
        "no-done deepen reply is the shallow section only"
    );

    // 协商回合：want + deepen + flush + have + flush（无 done）→ 段 + 裸
    // ACK（单 ack 模式：have 是服务端对象库已有的公共点，首个即回）。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head} side-band-64k\n").as_bytes()));
    body.extend(pkt_line(b"deepen 1"));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "nodone", &body).await;
    assert_eq!(res.status, 200);
    let payload = decode_chunked(&res.body);
    let mut expected = pkt_line(format!("shallow {head}\n").as_bytes());
    expected.extend_from_slice(b"0000");
    expected.extend(pkt_line(format!("ACK {parent}\n").as_bytes()));
    assert_eq!(payload, expected, "negotiation round: section + ACK, no pack");

    // 非 deepen 协商回合：want + flush + have + flush（无 done）→ 仅裸 ACK。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "nodone", &body).await;
    assert_eq!(res.status, 200);
    let payload = decode_chunked(&res.body);
    let expected = pkt_line(format!("ACK {parent}\n").as_bytes());
    assert_eq!(
        payload, expected,
        "non-deepen negotiation round: bare ACK only"
    );

    // 无 deepen 无 have 无 done（真客户端不会发）：空体不炸。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "nodone", &body).await;
    assert_eq!(res.status, 200);
    assert!(decode_chunked(&res.body).is_empty(), "empty reply for wantless deepen round");
}

/// deepen 2：边界下移一层——shallow 行变为 HEAD~，pack 恰含两提交。
#[tokio::test]
async fn deepen_two_includes_parent() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("deepen2");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();
    let body = upload_request(&head, " ofs-delta no-progress shallow", &["deepen 2"]);
    let res = post_upload(&addr, "deepen2", &body).await;
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![parent.clone()]);
    assert!(unshallow.is_empty());
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_deepen2");
    let commits = lines.iter().filter(|l| l.contains(" commit ")).count();
    assert_eq!(commits, 2, "tip and its parent packed: {lines:?}");
    assert!(lines.iter().any(|l| l.starts_with(&head)));
    assert!(lines.iter().any(|l| l.starts_with(&parent)));
}

/// unshallow 流：客户端以最老提交为浅边界请求 deepen 2147483647（真 git
/// fetch --unshallow 的请求形态）→ unshallow 行、无 shallow 行、pack 覆盖
/// 全历史。
#[tokio::test]
async fn deepen_unshallow_flow() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("deepen_unsh");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let root = git_out(&bare, &["rev-list", "--max-parents=0", "HEAD"]);
    let total: usize = git_out(&bare, &["rev-list", "--count", "HEAD"])
        .parse()
        .unwrap();
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow",
        &[&format!("shallow {root}"), "deepen 2147483647"],
    );
    let res = post_upload(&addr, "deepen_unsh", &body).await;
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(unshallow, vec![root.clone()], "old boundary becomes interior");
    assert!(shallow.is_empty(), "no new boundary: full history delivered");
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_unsh");
    let commits = lines.iter().filter(|l| l.contains(" commit ")).count();
    assert_eq!(commits, total, "full history packed after unshallow");
}

/// deepen-relative：客户端浅边界在 HEAD，deepen 1 + deepen-relative（真
/// git fetch --deepen=1 的请求形态）→ 边界下移一层且旧边界 unshallow。
#[tokio::test]
async fn deepen_relative_extends_boundary() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("deepen_rel");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow deepen-relative",
        &[format!("shallow {head}").as_str(), "deepen 1"],
    );
    let res = post_upload(&addr, "deepen_rel", &body).await;
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![parent.clone()], "boundary moves down one commit");
    assert_eq!(unshallow, vec![head.clone()], "old boundary is now interior");
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_rel");
    let commits = lines.iter().filter(|l| l.contains(" commit ")).count();
    assert_eq!(commits, 2, "both the old boundary and its parent packed");
}

/// deepen-not：want main 而 deepen-not 排除 topic 分支闭包（含祖先）→
/// included 只剩 main 独有提交，边界 = main tip。
#[tokio::test]
async fn deepen_not_excludes_closure() {
    let addr = server_addr().await;
    let (_bare, main, topic) = build_branchy_repo("deepen_not");
    let body = upload_request(
        &main,
        " ofs-delta no-progress shallow deepen-not",
        &["deepen-not refs/heads/topic"],
    );
    let res = post_upload(&addr, "deepen_not", &body).await;
    assert_eq!(res.status, 200);
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![main.clone()], "main tip is the boundary");
    assert!(unshallow.is_empty());
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_not");
    let commits = lines.iter().filter(|l| l.contains(" commit ")).count();
    assert_eq!(commits, 1, "topic closure excluded: {lines:?}");
    assert!(
        !lines.iter().any(|l| l.starts_with(&topic)),
        "excluded tip not packed: {lines:?}"
    );
}

/// deepen-since：远未来时间戳 → 无提交入选 → ERR（git 同款 die 文案）；
/// since=1 → 全历史入选、无新边界（根提交无父不成边界）、旧客户端边界
/// 转 interior（unshallow）。
#[tokio::test]
async fn deepen_since_selection() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("deepen_since");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let root = git_out(&bare, &["rev-list", "--max-parents=0", "HEAD"]);

    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow deepen-since",
        &["deepen-since 9999999999"],
    );
    let res = post_upload(&addr, "deepen_since", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err_line.contains("no commits selected"), "{err_line}");

    let total: usize = git_out(&bare, &["rev-list", "--count", "HEAD"])
        .parse()
        .unwrap();
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow deepen-since",
        &[format!("shallow {root}").as_str(), "deepen-since 1"],
    );
    let res = post_upload(&addr, "deepen_since", &body).await;
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert!(shallow.is_empty(), "all commits selected: no new boundary");
    assert_eq!(unshallow, vec![root.clone()]);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_since");
    let commits = lines.iter().filter(|l| l.contains(" commit ")).count();
    assert_eq!(commits, total);
}

/// deepen 与 deepen-since 同时出现 → 协议 ERR（git 同款 die）。
#[tokio::test]
async fn deepen_conflict_err() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow deepen-since",
        &["deepen 1", "deepen-since 100"],
    );
    let res = post_upload(&addr, "demo", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err_line.contains("cannot be used together"), "{err_line}");
}

/// shallow 行校验：指向非 commit 对象 → ERR（git process_shallow 同款
/// die）；指向未知对象静默忽略（等同无 shallow 行）。
#[tokio::test]
async fn shallow_line_validation() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("shallow_line");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let blob = git_rev_parse(&bare, "HEAD:hello.txt").unwrap();
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow",
        &[format!("shallow {blob}").as_str(), "deepen 1"],
    );
    let res = post_upload(&addr, "shallow_line", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(
        err_line.contains(&format!("invalid shallow object {blob}")),
        "{err_line}"
    );

    let unknown = "1".repeat(40);
    let body = upload_request(
        &head,
        " ofs-delta no-progress shallow",
        &[format!("shallow {unknown}").as_str(), "deepen 1"],
    );
    let res = post_upload(&addr, "shallow_line", &body).await;
    let (shallow, unshallow, _) = shallow_response_of(&res);
    assert_eq!(shallow, vec![head.clone()]);
    assert!(unshallow.is_empty());
}

/// 服务端自身浅边界（`.git/shallow` 只读 graft）：广告尾（refs 之后、
/// 收尾 flush 之前）带 shallow 行；深度遍历在该边界截断（即使 depth 未
/// 到）；打包在其下截断。
#[tokio::test]
async fn server_shallow_graft_semantics() {
    let addr = server_addr().await;
    let (bare, main, mid) = build_branchy_repo("srv_shallow");
    let root = git_out(&bare, &["rev-list", "--max-parents=0", "refs/heads/main"]);
    // 服务端浅边界设在中间提交（main~）：main: first←mid←main。
    std::fs::write(bare.join("shallow"), format!("{mid}\n")).unwrap();

    let res = upload_refs(&addr, "srv_shallow").await;
    let lines = pkt_lines(&res.body);
    let shallow_pos = lines
        .iter()
        .position(|l| l.as_deref() == Some(format!("shallow {mid}").as_str()))
        .expect("advertisement must carry server shallow grafts");
    assert!(shallow_pos + 2 == lines.len(), "shallow line rides before final flush");

    // deepen 3：深度规则（dist+1 >= 3）未触及 mid（第 2 层），服务端 graft
    // 先截断 → shallow 行是 mid；pack 含 main+mid、不含 root。
    let body = upload_request(&main, " ofs-delta no-progress shallow", &["deepen 3"]);
    let res = post_upload(&addr, "srv_shallow", &body).await;
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![mid.clone()]);
    assert!(unshallow.is_empty());
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_srvsh");
    assert!(lines.iter().any(|l| l.starts_with(&main)));
    assert!(lines.iter().any(|l| l.starts_with(&mid)));
    assert!(
        !lines.iter().any(|l| l.starts_with(&root)),
        "server graft cuts the pack below the boundary: {lines:?}"
    );
}

/// filter blob:none：pack 无 blob，树与 commit 完整。
#[tokio::test]
async fn filter_blob_none() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("filter_blobnone");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let body = upload_request(&head, " ofs-delta no-progress filter", &["filter blob:none"]);
    let res = post_upload(&addr, "filter_blobnone", &body).await;
    assert_eq!(res.status, 200);
    let pack = bare_pack_of(&res);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_fbn");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" blob ")).count(),
        0,
        "no blobs in filtered pack: {lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains(" commit ")));
    assert!(lines.iter().any(|l| l.contains(" tree ")));
}

/// filter blob:limit=1k：体积 ≥ 上限的大 blob 剔除（odb 对象头口径，
/// k 后缀走 git_parse_ulong 同款解析），小 blob 保留。
#[tokio::test]
async fn filter_blob_limit() {
    let addr = server_addr().await;
    let (bare, big, small) = build_big_blob_repo("filter_bloblimit");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let body = upload_request(&head, " ofs-delta no-progress filter", &["filter blob:limit=1k"]);
    let res = post_upload(&addr, "filter_bloblimit", &body).await;
    let pack = bare_pack_of(&res);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_fbl");
    assert!(
        !lines.iter().any(|l| l.starts_with(&big)),
        "blob at/above limit excluded: {lines:?}"
    );
    assert!(lines.iter().any(|l| l.starts_with(&small)), "small blob included");
}

/// filter tree:0：只送 commit（根树与子树、blob 一律不送）。
#[tokio::test]
async fn filter_tree_zero() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("filter_tree0");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let body = upload_request(&head, " ofs-delta no-progress filter", &["filter tree:0"]);
    let res = post_upload(&addr, "filter_tree0", &body).await;
    let pack = bare_pack_of(&res);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_ft0");
    assert!(
        !lines.iter().any(|l| l.contains(" tree ") || l.contains(" blob ")),
        "tree:0 strips trees and blobs: {lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        2,
        "commits survive"
    );
}

/// filter object:type：commit → 只送全部祖先 commit；blob → 显式 want
/// 提交 + 全部 blob（祖先 commit 与树不入包，LOFS_COMMIT 无 DO_SHOW）；
/// tag + include-tag → tag 链入包。
#[tokio::test]
async fn filter_object_type() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("filter_objtype");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let tag = git_rev_parse(&bare, "refs/tags/v1.0").unwrap();

    let body = upload_request(
        &head,
        " ofs-delta no-progress filter",
        &["filter object:type=commit"],
    );
    let res = post_upload(&addr, "filter_objtype", &body).await;
    let lines = pack_object_lines_lenient(&fixture_base(), &bare_pack_of(&res), "verify_otc");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        2,
        "all ancestor commits shown: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains(" tree ") || l.contains(" blob ")),
        "commit-wanted trees skipped entirely: {lines:?}"
    );

    let body = upload_request(
        &head,
        " ofs-delta no-progress filter",
        &["filter object:type=blob"],
    );
    let res = post_upload(&addr, "filter_objtype", &body).await;
    let lines = pack_object_lines_lenient(&fixture_base(), &bare_pack_of(&res), "verify_otb");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" blob ")).count(),
        2,
        "tip tree blobs packed: {lines:?}"
    );
    assert!(!lines.iter().any(|l| l.contains(" tree ")));
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        1,
        "only the explicit want commit (ancestors not shown)"
    );

    let body = upload_request(
        &head,
        " ofs-delta no-progress filter include-tag",
        &["filter object:type=tag"],
    );
    let res = post_upload(&addr, "filter_objtype", &body).await;
    let lines = pack_object_lines_lenient(&fixture_base(), &bare_pack_of(&res), "verify_ott");
    assert!(
        lines.iter().any(|l| l.starts_with(&tag) && l.contains(" tag ")),
        "reachable tag packed: {lines:?}"
    );
    assert_eq!(lines.iter().filter(|l| l.contains(" commit ")).count(), 1);
    assert!(
        !lines.iter().any(|l| l.contains(" tree ") || l.contains(" blob ")),
        "{lines:?}"
    );
}

/// filter combine：子规格 AND（combine:blob:none+tree:0 → 只剩 commit）；
/// 百分号编码子规格（%3A）等价解码。
#[tokio::test]
async fn filter_combine() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("filter_combine");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    for spec in ["combine:blob:none+tree:0", "combine:blob%3Anone+tree%3A0"] {
        let body = upload_request(
            &head,
            " ofs-delta no-progress filter",
            &[format!("filter {spec}").as_str()],
        );
        let res = post_upload(&addr, "filter_combine", &body).await;
        assert_eq!(res.status, 200, "spec {spec}");
        let pack = bare_pack_of(&res);
        let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_combine");
        assert!(
            lines.iter().any(|l| l.contains(" commit "))
                && !lines.iter().any(|l| l.contains(" tree ") || l.contains(" blob ")),
            "combine {spec} must intersect both subs: {lines:?}"
        );
        assert_eq!(lines.iter().filter(|l| l.contains(" commit ")).count(), 2);
    }
}

/// 非法 filter spec → ERR pkt-line，文案逐字对齐 git。
#[tokio::test]
async fn filter_invalid_spec_err() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    for (spec, needle) in [
        ("bogus", "invalid filter-spec 'bogus'"),
        ("tree:x", "expected 'tree:<depth>'"),
        (
            "object:type=weird",
            "'weird' for 'object:type=<type>' is not a valid object type",
        ),
        ("blob:limit=x", "invalid filter-spec 'blob:limit=x'"),
    ] {
        let body = upload_request(
            &head,
            " ofs-delta no-progress filter",
            &[format!("filter {spec}").as_str()],
        );
        let res = post_upload(&addr, "demo", &body).await;
        assert_eq!(res.status, 200, "spec {spec}");
        let lines = pkt_lines(&res.body);
        let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
        assert!(err_line.contains(needle), "spec {spec}: {err_line}");
    }
}

/// sparse:path 按 git 语义拒绝（支持已移除）；sparse:oid 本服务端不支持
/// （需 gitignore/wildmatch 引擎，零新增依赖约束下明确 ERR 而非打折实现）。
#[tokio::test]
async fn filter_sparse_rejected() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let body = upload_request(
        &head,
        " ofs-delta no-progress filter",
        &["filter sparse:path=x"],
    );
    let res = post_upload(&addr, "demo", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(
        err_line.contains("sparse:path filters support has been dropped"),
        "{err_line}"
    );

    let body = upload_request(
        &head,
        " ofs-delta no-progress filter",
        &["filter sparse:oid=HEAD"],
    );
    let res = post_upload(&addr, "demo", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err_line.contains("sparse:oid"), "{err_line}");
}

/// filter 行未协商 filter 能力 → ERR（git 同款）。
#[tokio::test]
async fn filter_without_capability_err() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let body = upload_request(&head, " ofs-delta no-progress", &["filter blob:none"]);
    let res = post_upload(&addr, "demo", &body).await;
    let lines = pkt_lines(&res.body);
    let err_line = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(
        err_line.contains("filtering capability not negotiated"),
        "{err_line}"
    );
}

/// 显式 want 直指 blob 绕过 filter（git NOT_USER_GIVEN 语义）：blob:none
/// 下直拉单个可达 blob 仍入包——部分克隆 lazy fetch 的核心路径。
#[tokio::test]
async fn filter_explicit_want_bypasses() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("filter_bypass");
    let blob = git_rev_parse(&bare, "HEAD:hello.txt").unwrap();
    let body = upload_request(&blob, " ofs-delta no-progress filter", &["filter blob:none"]);
    let res = post_upload(&addr, "filter_bypass", &body).await;
    assert_eq!(res.status, 200);
    let pack = bare_pack_of(&res);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_bypass");
    assert!(
        lines.iter().any(|l| l.starts_with(&blob)),
        "explicitly wanted blob must be packed: {lines:?}"
    );
}

// ---------------------------------------------------------------------------
// P2 upload-pack：side-band-64k 分帧与 include-tag
// ---------------------------------------------------------------------------

/// 单条 want + 能力集的 upload-pack POST（裸字节流或 side-band 由 caps 决定）。
async fn upload_pack(addr: &str, repo: &str, want: &str, caps: &str) -> RawResponse {
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {want}{caps}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(b"done"));
    let req = format!(
        "POST /alice/{repo}.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(&body);
    http_request(addr, raw).await.unwrap()
}

/// 裸路径应答剥壳：NAK 之后的 pack 字节。
fn bare_pack_of(res: &RawResponse) -> Vec<u8> {
    let payload = decode_chunked(&res.body);
    assert!(payload.starts_with(b"0008NAK\n"), "bare path opens with NAK");
    payload[8..].to_vec()
}

/// pack 头中的对象数（12 字节头：magic + version + num_objects）。
fn pack_num_objects(pack: &[u8]) -> u32 {
    u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]])
}

/// 逐 pkt 切原始字节（pkt_lines 的 lossy 字符串化会毁掉 band 1 的 pack
/// 字节，side-band 帧解析须走本函数）；flush 记为 None。
fn raw_pkts(body: &[u8]) -> anyhow::Result<Vec<Option<&[u8]>>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let len_str = std::str::from_utf8(&body[pos..pos + 4])
            .map_err(|_| anyhow::anyhow!("non-ascii pkt len"))?;
        let len = usize::from_str_radix(len_str, 16)
            .map_err(|_| anyhow::anyhow!("bad pkt len hex"))?;
        if len == 0 {
            out.push(None);
            pos += 4;
            continue;
        }
        assert!(len >= 4 && pos + len <= body.len(), "pkt bounds");
        out.push(Some(&body[pos + 4..pos + len]));
        pos += len;
    }
    Ok(out)
}

/// index-pack --strict 建索引后 verify-pack -v 枚举对象行（`<sha> <type>
/// <size> <size-in-pack> <offset>`；失败即断言炸出 stderr）。
fn pack_object_lines(check_dir: &Path, pack: &[u8], name: &str) -> Vec<String> {
    let pack_file = check_dir.join(format!("{name}.pack"));
    std::fs::write(&pack_file, pack).unwrap();
    let out = std::process::Command::new("git")
        .args(["index-pack", "--strict", pack_file.to_str().unwrap()])
        .current_dir(check_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "index-pack --strict must accept the pack: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let verify = std::process::Command::new("git")
        .args(["verify-pack", "-v", pack_file.to_str().unwrap()])
        .current_dir(check_dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&pack_file);
    let _ = std::fs::remove_file(check_dir.join(format!("{name}.idx")));
    assert!(
        verify.status.success(),
        "verify-pack must succeed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    String::from_utf8_lossy(&verify.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// side-band-64k 应答帧结构：裸 NAK 首行（git fetch-pack get_ack 按裸
/// pkt 解析，NAK 不进 band）+ 纯 band 1 帧（重组结果与不协商 side-band
/// 的裸 pack 字节逐字节等价）+ 收尾 flush pkt；重组包过 index-pack
/// --strict。
#[tokio::test]
async fn upload_pack_sideband_frames() {
    let addr = server_addr().await;
    let head = fixture_head_oid();

    // 对照组：不协商 side-band 的裸字节流。
    let bare = upload_pack(&addr, "demo", &head, " ofs-delta no-progress").await;
    assert_eq!(bare.status, 200);
    let bare_pack = bare_pack_of(&bare);

    // side-band 组。
    let res = upload_pack(&addr, "demo", &head, " ofs-delta no-progress side-band-64k").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-result")
    );
    let payload = decode_chunked(&res.body);
    let pkts = raw_pkts(&payload).unwrap();
    let first = pkts.first().copied().flatten().expect("at least one pkt");
    assert_eq!(first, b"NAK\n".as_slice(), "NAK must be a bare pkt-line");
    let mut pack = Vec::new();
    for frame in pkts[1..].iter().flatten() {
        assert_eq!(frame[0], 1, "only band 1 frames expected (no progress band)");
        assert!(
            frame.len() <= 65516,
            "band-1 frame payload within 64k limit: {}",
            frame.len() - 1
        );
        pack.extend_from_slice(&frame[1..]);
    }
    assert!(matches!(pkts.last(), Some(None)), "must end with flush pkt");
    assert_eq!(&pack[..4], b"PACK", "reassembled band-1 payload is a pack");
    assert_eq!(
        pack, bare_pack,
        "side-band reassembly must equal bare-path pack bytes"
    );

    // 重组结果过 git index-pack --strict。
    let check_dir = FIXTURE.get().unwrap().parent().unwrap();
    let lines_reassembled = pack_object_lines(check_dir, &pack, "verify_sideband");
    assert!(
        lines_reassembled.iter().any(|l| l.contains(" commit ")),
        "pack must carry objects: {lines_reassembled:?}"
    );
}

/// band 3 错误路径：破坏 loose blob 正文 → count 阶段读对象头即炸
/// （NAK 已先行发出、流中断），band 3 帧携带错误文本且无收尾 flush
///（git 出错即终止流）。
#[tokio::test]
async fn upload_pack_sideband_band3_error() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("sideband_err");
    let blob = git_rev_parse(&bare, "HEAD:hello.txt").expect("blob oid");
    let obj_path = bare.join("objects").join(&blob[..2]).join(&blob[2..]);
    assert!(obj_path.is_file(), "blob must be loose for corruption injection");
    // 对象文件只读（git 对象常规权限）且可能是本地 clone 的硬链接：先摘
    // 链接再写，避免污染共享 inode。
    std::fs::remove_file(&obj_path).unwrap();
    std::fs::write(&obj_path, b"corrupted zlib stream").unwrap();

    let head = fixture_head_oid();
    let res = upload_pack(
        &addr,
        "sideband_err",
        &head,
        " ofs-delta no-progress side-band-64k",
    )
    .await;
    assert_eq!(res.status, 200);
    let payload = decode_chunked(&res.body);
    let pkts = raw_pkts(&payload).unwrap();
    let first = pkts.first().copied().flatten().expect("NAK first");
    assert_eq!(first, b"NAK\n".as_slice());
    let mut band3 = None;
    for frame in pkts[1..].iter().flatten() {
        match frame[0] {
            1 => {}
            3 => band3 = Some(frame[1..].to_vec()),
            other => panic!("unexpected band {other}"),
        }
    }
    let band3 = band3.expect("band 3 error frame must be present");
    let msg = String::from_utf8_lossy(&band3);
    assert!(
        msg.contains("count failed"),
        "error text must surface to the client: {msg}"
    );
    assert!(
        !matches!(pkts.last(), Some(None)),
        "no trailing flush after band 3 abort"
    );
}

/// include-tag：want tag 指向的 commit + include-tag → annotated tag 对象
/// 随包补送；对照请求（不带能力）恰好少一个对象。
#[tokio::test]
async fn include_tag_adds_reachable_tag() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let check_dir = FIXTURE.get().unwrap().parent().unwrap();
    let tag = git_rev_parse(FIXTURE.get().unwrap(), "refs/tags/v1.0").unwrap();

    let plain = upload_pack(&addr, "demo", &head, " ofs-delta no-progress").await;
    let tagful = upload_pack(&addr, "demo", &head, " ofs-delta no-progress include-tag").await;
    assert_eq!(tagful.status, 200);
    let plain_pack = bare_pack_of(&plain);
    let tagful_pack = bare_pack_of(&tagful);
    assert_eq!(
        pack_num_objects(&tagful_pack),
        pack_num_objects(&plain_pack) + 1,
        "exactly the annotated tag added to the pack"
    );
    let lines = pack_object_lines(check_dir, &tagful_pack, "verify_inc_tag");
    assert!(
        lines.iter().any(|l| l.starts_with(&tag) && l.contains(" tag ")),
        "tag object must be in the pack: {lines:?}"
    );
}

/// include-tag 反例：want 首提交（tag 指向第二提交，peel 目标不在本次
/// 打包集合）→ 不补送 tag，避免悬挂 tag 对象（index-pack --strict 会因
/// 缺对象拒绝）。
#[tokio::test]
async fn include_tag_skips_unreachable_tag() {
    let addr = server_addr().await;
    let first = git_rev_parse(FIXTURE.get().unwrap(), "HEAD~").unwrap();
    let check_dir = FIXTURE.get().unwrap().parent().unwrap();
    let tag = git_rev_parse(FIXTURE.get().unwrap(), "refs/tags/v1.0").unwrap();

    let plain = upload_pack(&addr, "demo", &first, " ofs-delta no-progress").await;
    let tagful = upload_pack(&addr, "demo", &first, " ofs-delta no-progress include-tag").await;
    assert_eq!(tagful.status, 200);
    let plain_pack = bare_pack_of(&plain);
    let tagful_pack = bare_pack_of(&tagful);
    assert_eq!(
        pack_num_objects(&tagful_pack),
        pack_num_objects(&plain_pack),
        "tag outside closure must not be packed"
    );
    let lines = pack_object_lines(check_dir, &tagful_pack, "verify_inc_skip");
    assert!(
        !lines.iter().any(|l| l.starts_with(&tag)),
        "tag must not appear in the pack: {lines:?}"
    );
}

/// push 未挂载面（单段模板 `/{solo}.git` 只挂 clone）：receive-pack 请求
/// 403（GET 广告与 POST 收包两形态，对齐 design.md「未挂载 op 一律 403」）；
/// 同路径 upload-pack 200 证明 403 来自 op 未挂载而非路由不识别；两宏都
/// 挂载的 `/alice/demo.git` push 可用（广告 200）。
#[tokio::test]
async fn receive_pack_not_enabled_403() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /solo.git/info/refs?service=git-receive-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 403, "unmounted push advertisement must 403");

    let res = http_request(
        &addr,
        "POST /solo.git/git-receive-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 403, "unmounted push pack upload must 403");

    let res = http_request(
        &addr,
        "GET /solo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200, "clone on the same clone-only path works");

    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-receive-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200, "push on the dual-mounted path is enabled");
}

/// 缺失 / 未知 service → 403（dumb 协议不做回退）。
#[tokio::test]
async fn missing_or_unknown_service_403() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 403, "missing service must 403");

    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-imposter-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 403, "unknown service must 403");
}

/// `{reponame}.git` 字面后缀匹配：参数注入值剥后缀；不带后缀的路径不
/// 命中 git 模板（回落管线 → 404）。
#[tokio::test]
async fn template_suffix_matching() {
    let addr = server_addr().await;
    // repo 参数剥后缀后为 "demo"（handler 校验），通过
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200);

    // 非 demo 仓 → handler bail → 404（有凭据）
    let res = http_request(
        &addr,
        "GET /alice/other.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 404);

    // 不带 .git 后缀 → 模板不匹配 → 404
    let res = http_request(
        &addr,
        "GET /alice/demo/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nAuthorization: Basic YWxpY2U6c2VjcmV0\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(res.status, 404, "suffix-less path must not match git template");
}

// ---------------------------------------------------------------------------
// P3 receive-pack 引擎
// ---------------------------------------------------------------------------

const AUTH_OK: &str = "Authorization: Basic YWxpY2U6c2VjcmV0";
const ZERO: &str = "0000000000000000000000000000000000000000";

/// 以 demo.git 为底克隆独立裸仓（每用例自有仓，并行互不踩）。--no-hardlinks：
/// 并行用例对同一批 demo.git 源对象同时建硬链接时，部分 Windows git 版本
/// 的 TOCTOU 校验会误报 "hardlink different from source"，对象拷贝绕开。
fn make_bare_repo_from_demo(name: &str) -> PathBuf {
    let base = FIXTURE.get().unwrap().parent().unwrap().to_path_buf();
    let dir = base.join(format!("{name}.git"));
    let _ = std::fs::remove_dir_all(&dir);
    run_git(
        &base,
        &[
            "clone",
            "--bare",
            "--quiet",
            "--no-hardlinks",
            base.join("demo.git").to_str().unwrap(),
            dir.to_str().unwrap(),
        ],
    );
    dir
}

/// 克隆 demo 出带工作树的源仓（用例自造提交用）。--no-hardlinks 理由同上。
fn make_source_repo(name: &str) -> PathBuf {
    let base = FIXTURE.get().unwrap().parent().unwrap().to_path_buf();
    let dir = base.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    run_git(
        &base,
        &[
            "clone",
            "--quiet",
            "--no-hardlinks",
            base.join("demo.git").to_str().unwrap(),
            dir.to_str().unwrap(),
        ],
    );
    dir
}

fn git_rev_parse(cwd: &Path, spec: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", cwd.to_str().unwrap(), "rev-parse", spec])
        .output()
        .unwrap();
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn git_fsck(cwd: &Path) {
    let out = std::process::Command::new("git")
        .args(["-C", cwd.to_str().unwrap(), "fsck"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git fsck must pass: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `git pack-objects --stdout` 打包对象列表；空列表 = 空包（create 指向
/// 服务端已有对象时协议要求的合法形态）。
fn pack_objects(cwd: &Path, objs: &[String]) -> Vec<u8> {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = std::process::Command::new("git")
        .args(["pack-objects", "--stdout"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("git pack-objects must be available");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(objs.join("\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "pack-objects failed");
    out.stdout
}

/// 新提交增量包：`rev-list --objects <new> ^<old>` | pack-objects。
fn pack_delta(cwd: &Path, new: &str, old: &str) -> Vec<u8> {
    let revs = std::process::Command::new("git")
        .args([
            "-C",
            cwd.to_str().unwrap(),
            "rev-list",
            "--objects",
            new,
            &format!("^{old}"),
        ])
        .output()
        .unwrap();
    assert!(revs.status.success(), "rev-list failed");
    let objs: Vec<String> = String::from_utf8_lossy(&revs.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split(' ').next().unwrap().to_string())
        .collect();
    pack_objects(cwd, &objs)
}

/// 组装 receive-pack POST 请求体：命令行（首条挂 caps）+ flush
/// [+ push-options + flush] [+ pack 裸流]。
fn push_body(cmds: &[(&str, &str, &str)], caps: &[&str], options: &[&str], pack: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    for (i, (old, new, refname)) in cmds.iter().enumerate() {
        let mut line = format!("{old} {new} {refname}");
        if i == 0 && !caps.is_empty() {
            line.push('\0');
            line.push_str(&caps.join(" "));
        }
        line.push('\n');
        body.extend(pkt_line(line.as_bytes()));
    }
    body.extend_from_slice(b"0000");
    for opt in options {
        body.extend(pkt_line(format!("{opt}\n").as_bytes()));
    }
    if !options.is_empty() {
        body.extend_from_slice(b"0000");
    }
    body.extend_from_slice(pack);
    body
}

async fn do_push(addr: &str, repo: &str, body: &[u8]) -> RawResponse {
    let req = format!(
        "POST /alice/{repo}.git/git-receive-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: application/x-git-receive-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(body);
    http_request(addr, raw).await.unwrap()
}

/// 解析状态报告：unpack 状态行 + 每条 ok/ng 行（非 sideband 应答）。
fn parse_report(payload: &[u8]) -> (Option<String>, Vec<String>) {
    let mut unpack = None;
    let mut results = Vec::new();
    for line in pkt_lines(payload).into_iter().flatten() {
        if let Some(rest) = line.strip_prefix("unpack ") {
            unpack = Some(rest.to_string());
        } else if line.starts_with("ok ") || line.starts_with("ng ") {
            results.push(line);
        }
    }
    (unpack, results)
}

/// receive-pack 广告格式：# service 头、flush、首条 ref 挂能力集、无 HEAD、
/// 无 `^{}` peel 条目（receive 面与 fetch 广告的结构差异）、结尾 flush。
#[tokio::test]
async fn receive_pack_advertisement_format() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /alice/demo.git/info/refs?service=git-receive-pack HTTP/1.1\r\nHost: t\r\nAUTH_OK\r\nConnection: close\r\n\r\n".replace("AUTH_OK", AUTH_OK).as_str(),
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-receive-pack-advertisement")
    );
    assert_eq!(
        res.headers.get("cache-control").map(String::as_str),
        Some("no-cache")
    );
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines.first().unwrap().as_deref(),
        Some("# service=git-receive-pack"),
        "first pkt-line must be service header"
    );
    assert!(matches!(lines.get(1), Some(None)), "second must be flush");
    let refs: Vec<&String> = lines[2..]
        .iter()
        .filter_map(|l| l.as_ref())
        .take_while(|l| l.len() > 4 && l.as_bytes()[40] == b' ')
        .collect();
    assert!(!refs.is_empty(), "must advertise refs");
    assert!(
        refs.iter().all(|l| l[41..].starts_with("refs/")),
        "receive advertisement must not include HEAD: {refs:?}"
    );
    assert!(
        refs.iter().all(|l| !l.contains("^{{}}")),
        "receive advertisement must not include peel entries: {refs:?}"
    );
    let first = refs[0];
    let (_, caps) = first.split_once('\x00').expect("caps ride first ref");
    for cap in [
        "report-status",
        "delete-refs",
        "ofs-delta",
        "side-band-64k",
        "no-thin",
        "atomic",
        "push-options",
        "quiet",
    ] {
        assert!(
            caps.split(' ').any(|c| c == cap),
            "caps must advertise {cap}: {caps}"
        );
    }
    assert!(
        caps.split(' ').any(|c| c.starts_with("agent=potato/")),
        "caps must advertise agent: {caps}"
    );
    assert!(matches!(lines.last(), Some(None)), "must end with flush");
}

/// 空仓 receive-pack 广告：zero-id + `capabilities^{}` 单行挂能力集。
#[tokio::test]
async fn receive_pack_empty_repo_advertisement() {
    let addr = server_addr().await;
    let res = http_request(
        &addr,
        "GET /alice/empty.git/info/refs?service=git-receive-pack HTTP/1.1\r\nHost: t\r\nAUTH_OK\r\nConnection: close\r\n\r\n".replace("AUTH_OK", AUTH_OK).as_str(),
    )
    .await
    .unwrap();
    assert_eq!(res.status, 200);
    let lines = pkt_lines(&res.body);
    let zero_line = lines
        .iter()
        .flatten()
        .find(|l| l.starts_with(ZERO))
        .expect("empty repo must advertise zero-id capabilities line");
    let (_, rest) = zero_line.split_once(' ').unwrap();
    let (name, caps) = rest.split_once('\x00').expect("caps after NUL");
    assert_eq!(name, "capabilities^{}");
    assert!(caps.contains("report-status"));
}

/// 建 ref push：create 指向服务端已有对象（空包，协议规定的合法形态），
/// loose ref 落盘。
#[tokio::test]
async fn receive_pack_create_ref() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_create");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let body = push_body(
        &[(ZERO, main.as_str(), "refs/heads/created")],
        &["report-status", "ofs-delta"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_create", &body).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-receive-pack-result")
    );
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"), "empty pack must unpack ok");
    assert_eq!(results, vec!["ok refs/heads/created".to_string()]);
    assert_eq!(git_rev_parse(&bare, "refs/heads/created").unwrap(), main);
    assert!(bare.join("refs/heads/created").is_file(), "loose ref written");
    git_fsck(&bare);
}

/// 更新 ref push：真增量包（commit+tree+blob），ref 前移且 fsck 健康。
#[tokio::test]
async fn receive_pack_update_ref() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_update");
    let src = make_source_repo("push_update_src");
    std::fs::write(src.join("new.txt"), b"update via receive-pack\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "p3 update"],
    );
    let old = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let new = git_rev_parse(&src, "HEAD").unwrap();
    assert_ne!(old, new);
    let pack = pack_delta(&src, &new, &old);
    assert!(!pack.is_empty(), "delta pack must carry the new objects");
    let body = push_body(
        &[(old.as_str(), new.as_str(), "refs/heads/main")],
        &["report-status"],
        &[],
        &pack,
    );
    let res = do_push(&addr, "push_update", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(results, vec!["ok refs/heads/main".to_string()]);
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), new);
    git_fsck(&bare);
}

/// 删 ref push：先建 loose ref 再删（delete-only 不随包），loose 文件移除。
#[tokio::test]
async fn receive_pack_delete_ref() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_delete");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    // 建 loose ref
    let body = push_body(
        &[(ZERO, main.as_str(), "refs/heads/todelete")],
        &["report-status"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_delete", &body).await;
    assert_eq!(parse_report(&res.body).1, vec!["ok refs/heads/todelete"]);
    // delete-only：命令行 + flush，无 pack 段
    let body = push_body(
        &[(main.as_str(), ZERO, "refs/heads/todelete")],
        &["report-status"],
        &[],
        &[],
    );
    let res = do_push(&addr, "push_delete", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(results, vec!["ok refs/heads/todelete".to_string()]);
    assert!(
        git_rev_parse(&bare, "refs/heads/todelete").is_none(),
        "ref must be gone"
    );
    assert!(!bare.join("refs/heads/todelete").exists(), "loose file removed");
}

/// 删 packed-only ref：`pack-refs --all` 后 loose 不存在，删除走
/// packed-refs 重写路径。
#[tokio::test]
async fn receive_pack_delete_packed_ref() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_del_packed");
    run_git(&bare, &["pack-refs", "--all"]);
    assert!(!bare.join("refs/heads/main").exists(), "main now packed-only");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let body = push_body(
        &[(main.as_str(), ZERO, "refs/heads/main")],
        &["report-status"],
        &[],
        &[],
    );
    let res = do_push(&addr, "push_del_packed", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(results, vec!["ok refs/heads/main".to_string()]);
    assert!(git_rev_parse(&bare, "refs/heads/main").is_none());
    let packed = std::fs::read_to_string(bare.join("packed-refs")).unwrap();
    assert!(
        !packed.lines().any(|l| l.ends_with(" refs/heads/main")),
        "packed-refs entry must be rewritten out"
    );
}

/// CAS 校验：old 与当前值不一致 → `ng fetch first`，ref 不动。
#[tokio::test]
async fn receive_pack_cas_mismatch() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_cas");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let tag = git_rev_parse(&bare, "refs/tags/v1.0").unwrap();
    let body = push_body(
        &[(tag.as_str(), main.as_str(), "refs/heads/main")],
        &["report-status"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_cas", &body).await;
    assert_eq!(res.status, 200, "CAS failure rides a 200 protocol report");
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"), "empty pack unpacks fine");
    assert_eq!(
        results,
        vec!["ng refs/heads/main fetch first".to_string()],
        "stale old-oid must ng with git's fetch-first semantics"
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), main);
}

/// 连通性检查：只含 commit 对象（缺 tree）的包 → unpack ok 但
/// `ng missing necessary objects`，ref 不创建。
#[tokio::test]
async fn receive_pack_connectivity_broken() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_broken");
    let src = make_source_repo("push_broken_src");
    std::fs::write(src.join("broken.txt"), b"broken push\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "broken"],
    );
    let new = git_rev_parse(&src, "HEAD").unwrap();
    // 只打包 commit 对象本身：unpack 可索引，闭包缺 tree/blob
    let pack = pack_objects(&src, std::slice::from_ref(&new));
    let body = push_body(
        &[(ZERO, new.as_str(), "refs/heads/broken")],
        &["report-status"],
        &[],
        &pack,
    );
    let res = do_push(&addr, "push_broken", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"), "pack itself indexes fine");
    assert_eq!(
        results,
        vec!["ng refs/heads/broken missing necessary objects".to_string()]
    );
    assert!(git_rev_parse(&bare, "refs/heads/broken").is_none());
}

/// atomic 语义：任一命令预检失败 → 其余命令一并 `atomic push failure`
/// 且全部不动；全合法则全部生效。
#[tokio::test]
async fn receive_pack_atomic() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_atomic");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    // 场景 1：合法 create + create 撞已有 ref → 全拒
    let body = push_body(
        &[
            (ZERO, main.as_str(), "refs/heads/atomic_ok"),
            (ZERO, main.as_str(), "refs/heads/main"),
        ],
        &["report-status", "atomic"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_atomic", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(results.len(), 2);
    assert!(
        results.iter().any(|r| r == "ng refs/heads/main already exists"),
        "colliding create keeps its own reason: {results:?}"
    );
    assert!(
        results.iter().any(|r| r == "ng refs/heads/atomic_ok atomic push failure"),
        "atomic must reject the sibling too: {results:?}"
    );
    assert!(
        git_rev_parse(&bare, "refs/heads/atomic_ok").is_none(),
        "atomic failure must not create any ref"
    );
    // 场景 2：全合法 → 全生效
    let body = push_body(
        &[
            (ZERO, main.as_str(), "refs/heads/atomic_a"),
            (ZERO, main.as_str(), "refs/heads/atomic_b"),
        ],
        &["report-status", "atomic"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_atomic", &body).await;
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(
        results,
        vec![
            "ok refs/heads/atomic_a".to_string(),
            "ok refs/heads/atomic_b".to_string()
        ]
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/atomic_a").unwrap(), main);
    assert_eq!(git_rev_parse(&bare, "refs/heads/atomic_b").unwrap(), main);
}

/// pre-receive 拒绝传导：钩子 Err → 整批拒绝
///（`pre-receive hook declined`），选择范围之外的 ref 不受影响。
#[tokio::test]
async fn receive_pack_pre_receive_reject() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_hook");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let body = push_body(
        &[(ZERO, main.as_str(), "refs/heads/blocked")],
        &["report-status"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_hook", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(
        results,
        vec!["ng refs/heads/blocked pre-receive hook declined".to_string()]
    );
    assert!(git_rev_parse(&bare, "refs/heads/blocked").is_none());
    // 非 blocked ref 放行（钩子按 refname 选择性拒绝）
    let body = push_body(
        &[(ZERO, main.as_str(), "refs/heads/allowed")],
        &["report-status"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_hook", &body).await;
    let (_, results) = parse_report(&res.body);
    assert_eq!(results, vec!["ok refs/heads/allowed".to_string()]);
}

/// push-options：请求 push-options 能力时选项段进钩子
///（pre/post-receive 均收到，delete-only 请求免 pack 段）。
#[tokio::test]
async fn receive_pack_push_options() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_opts");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    run_git(&bare, &["update-ref", "refs/heads/opt-target", &main]);
    let body = push_body(
        &[(main.as_str(), ZERO, "refs/heads/opt-target")],
        &["report-status", "push-options"],
        &["notify=alice", "ci=skip"],
        &[],
    );
    let res = do_push(&addr, "push_opts", &body).await;
    assert_eq!(res.status, 200);
    let (unpack, results) = parse_report(&res.body);
    assert_eq!(unpack.as_deref(), Some("ok"));
    assert_eq!(results, vec!["ok refs/heads/opt-target".to_string()]);
    let log = PUSH_LOG.lock().unwrap();
    assert!(
        log.iter().any(|l| l == "pre notify=alice,ci=skip"),
        "pre-receive must receive push options: {:?}",
        log
    );
    assert!(
        log.iter().any(|l| l == "post notify=alice,ci=skip"),
        "post-receive must receive push options: {:?}",
        log
    );
}

/// side-band-64k：整份报告按 band 1 分帧（内嵌报告 pkt-lines + flush）+
/// 外层收尾 flush（对齐 git receive-pack report() 的 send_sideband 形态）。
#[tokio::test]
async fn receive_pack_sideband() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("push_sideband");
    let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
    let body = push_body(
        &[(ZERO, main.as_str(), "refs/heads/sideb")],
        &["report-status", "side-band-64k"],
        &[],
        &pack_objects(&bare, &[]),
    );
    let res = do_push(&addr, "push_sideband", &body).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-receive-pack-result")
    );
    let payload = res.body;
    let lines = pkt_lines(&payload);
    // 恰一帧 band-1（报告小于 65519 字节）+ 外层 flush
    let band_lines: Vec<&String> = lines
        .iter()
        .filter_map(|l| l.as_ref())
        .collect();
    assert_eq!(band_lines.len(), 1, "one band-1 frame expected: {lines:?}");
    assert_eq!(band_lines[0].as_bytes()[0], 1u8, "band code must be 1");
    let inner = &band_lines[0][1..];
    assert!(inner.contains("unpack ok"), "band payload carries report: {inner}");
    assert!(
        inner.contains("ok refs/heads/sideb"),
        "band payload carries command status: {inner}"
    );
    assert!(
        inner.contains("0000"),
        "report buffer must embed its flush before framing: {inner}"
    );
    assert!(matches!(lines.last(), Some(None)), "outer flush terminates");
}

/// 真 git 客户端 push 端到端——空仓 clone → 提交 → push（create+全量包）
/// → 重 clone 内容一致 → 增量 update → atomic 双分支 → push-options →
/// force 覆盖 → 钩子拒绝 → 删分支；各阶段 `git fsck` 校验仓健康。无 git
/// 可执行的环境打印提示后跳过。
#[tokio::test]
async fn git_real_push_roundtrip() {
    if !real_git_available() {
        eprintln!("git not found, skipping real-git e2e");
        return;
    }
    let addr = server_addr().await;
    let base = FIXTURE.get().unwrap().parent().unwrap().to_path_buf();
    let bare = base.join("push_e2e.git");
    let _ = std::fs::remove_dir_all(&bare);
    run_git(&base, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let url = format!("http://alice:secret@{addr}/alice/push_e2e.git");

    // 1) clone 空仓 → 提交 → push（create + 全量 pack）。v0 空仓广告带不了
    //    unborn HEAD 名，本地分支名回落 init.defaultBranch，显式钉 main。
    let src = base.join("push_e2e_src");
    let _ = std::fs::remove_dir_all(&src);
    let out = std::process::Command::new("git")
        .args(["-c", "init.defaultBranch=main", "clone", &url, src.to_str().unwrap()])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clone empty repo must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::write(src.join("readme.md"), b"push e2e roundtrip\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "c1"],
    );
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "origin", "main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "first push (create) must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let c1 = git_rev_parse(&src, "HEAD").unwrap();
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), c1);
    git_fsck(&bare);

    // 2) 重 clone 验证内容一致
    let src2 = base.join("push_e2e_src2");
    let _ = std::fs::remove_dir_all(&src2);
    let out = std::process::Command::new("git")
        .args(["clone", &url, src2.to_str().unwrap()])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "re-clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(src2.join("readme.md")).unwrap(),
        b"push e2e roundtrip\n",
        "re-cloned content must match"
    );

    // 3) 增量 update push（客户端 ofs-delta pack）
    std::fs::write(src.join("readme.md"), b"push e2e roundtrip v2\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "c2"],
    );
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "origin", "main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "update push must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let c2 = git_rev_parse(&src, "HEAD").unwrap();
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), c2);
    git_fsck(&bare);

    // 4) atomic 双分支一次推
    run_git(&src, &["branch", "b1"]);
    run_git(&src, &["branch", "b2"]);
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "--atomic", "origin", "b1", "b2"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "atomic push must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/b1").unwrap(), c2);
    assert_eq!(git_rev_parse(&bare, "refs/heads/b2").unwrap(), c2);

    // 5) push-options（客户端请求 push-options 能力）
    let push = std::process::Command::new("git")
        .args([
            "-C",
            src.to_str().unwrap(),
            "push",
            "-o",
            "notify=alice",
            "origin",
            "main:withopts",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "push with options must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/withopts").unwrap(), c2);
    {
        let log = PUSH_LOG.lock().unwrap();
        assert!(
            log.iter().any(|l| l == "post notify=alice"),
            "hook must see the option: {:?}",
            log
        );
    }

    // 6) force push（服务端默认放行 non-ff）。amend 的 committer 身份用
    //    -c 自配，不依赖全局 git 配置。
    run_git(
        &src,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "--amend",
            "-m",
            "c1-forced",
        ],
    );
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "--force", "origin", "main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "force push must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let forced = git_rev_parse(&src, "HEAD").unwrap();
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), forced);
    git_fsck(&bare);

    // 7) 旧基克隆 force push 覆盖远端：real git 每次推送都做新鲜 ref
    //    discovery，old-oid 恒等于推送时刻远端现值，CAS 拒绝只在两客户端
    //    并发竞态下出现（原始请求层的 CAS 语义由 receive_pack_cas_mismatch
    //    钉死），此处验证服务端放行 non-ff 的 --force 覆盖。
    std::fs::write(src2.join("stale.txt"), b"stale base\n").unwrap();
    run_git(&src2, &["add", "."]);
    run_git(
        &src2,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "stale"],
    );
    let push = std::process::Command::new("git")
        .args(["-C", src2.to_str().unwrap(), "push", "--force", "origin", "main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "forced overwrite from stale clone must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let stale_head = git_rev_parse(&src2, "HEAD").unwrap();
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), stale_head);
    git_fsck(&bare);

    // 8) 钩子拒绝：blocked 分支 → pre-receive hook declined
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "origin", "main:blocked"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(!push.status.success(), "blocked branch must be rejected");
    let stderr = String::from_utf8_lossy(&push.stderr);
    assert!(
        stderr.contains("pre-receive hook declined"),
        "hook decline must surface: {stderr}"
    );

    // 9) 协议 v2 形态 push（服务端 v0 广告自动降级）
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "-c", "protocol.version=2", "push", "origin", "main:side"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "push under protocol v2 must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/side").unwrap(), forced);

    // 10) 删分支（delete-only 无包）+ 终检
    let push = std::process::Command::new("git")
        .args(["-C", src.to_str().unwrap(), "push", "origin", ":withopts"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        push.status.success(),
        "branch delete must succeed: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert!(git_rev_parse(&bare, "refs/heads/withopts").is_none());
    git_fsck(&bare);
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn pkt_line(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    out.extend_from_slice(format!("{:04x}", data.len() + 4).as_bytes());
    out.extend_from_slice(data);
    out
}

/// 真实 git 客户端端到端——clone（协议 v0 与 v2 各一遍，v2 验证服务端
/// v0 广告自动降级）→ fsck → 推进新提交 → fetch 增量 → 对齐断言。全程
/// 用自有裸仓 + 自有 worktree（不写共享 demo.git / work fixture，并行
/// 下与钉死 demo 内容的用例互不踩）。无 git 可执行的环境打印提示后跳过。
#[tokio::test]
async fn git_real_clone_and_fetch() {
    if !real_git_available() {
        eprintln!("git not found, skipping real-git e2e");
        return;
    }
    let addr = server_addr().await;
    let base = fixture_base();
    let bare = make_bare_repo_from_demo("fetch_e2e");
    let work = make_source_repo("fetch_e2e_work");
    let url = format!("http://alice:secret@{addr}/alice/fetch_e2e.git");

    for (label, extra) in [
        ("v0", vec!["-c", "protocol.version=0"]),
        ("v2", vec!["-c", "protocol.version=2"]),
    ] {
        let dir = base.join(format!("client_{label}"));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cmd = std::process::Command::new("git");
        cmd.args(&extra)
            .args(["clone", &url, dir.to_str().unwrap()])
            .env("GIT_TERMINAL_PROMPT", "0");
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "real git clone ({label}) must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let fsck = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "fsck"])
            .output()
            .unwrap();
        assert!(
            fsck.status.success(),
            "fsck after clone ({label}) must pass: {}",
            String::from_utf8_lossy(&fsck.stderr)
        );
        // P2 能力面：现代 git clone 默认带 include-tag 与 side-band-64k
        // 请求，clone 成功即两路径真客户端互通，annotated tag 必须到位。
        let tag = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", "refs/tags/v1.0"])
            .output()
            .unwrap();
        assert!(
            tag.status.success(),
            "annotated tag must arrive with clone ({label})"
        );

        // fetch 增量：自有 worktree 加第三提交推回自有 bare（本地推送，
        // 不走 HTTP），客户端 fetch 后 origin/main 必须对齐
        if label == "v0" {
            std::fs::write(work.join("third.txt"), b"third commit\n").unwrap();
            run_git(&work, &["add", "."]);
            run_git(
                &work,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t.t",
                    "commit",
                    "-m",
                    "third",
                ],
            );
            run_git(&work, &["push", bare.to_str().unwrap(), "main"]);
        }

        let fetch = std::process::Command::new("git")
            .args(&extra)
            .args(["-C", dir.to_str().unwrap(), "fetch", "origin"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            fetch.status.success(),
            "real git fetch ({label}) must succeed: {}",
            String::from_utf8_lossy(&fetch.stderr)
        );
        if label == "v0" {
            let got = std::process::Command::new("git")
                .args(["-C", dir.to_str().unwrap(), "rev-parse", "origin/main"])
                .output()
                .unwrap();
            let expect = git_out(&work, &["rev-parse", "main"]);
            assert_eq!(
                String::from_utf8_lossy(&got.stdout).trim(),
                expect,
                "fetch must advance origin/main to the worktree HEAD"
            );
        }
        let fsck2 = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "fsck"])
            .output()
            .unwrap();
        assert!(
            fsck2.status.success(),
            "fsck after fetch ({label}) must pass: {}",
            String::from_utf8_lossy(&fsck2.stderr)
        );
    }

    // include-tag e2e（真 git v0 fetch）：第四提交 + 指向它的 annotated
    // tag v2.0。fetch 分支更新时客户端只 want 新 commit（fetch 默认带
    // include-tag 能力），tag 由服务端按 include-tag 语义随包补送、
    // 客户端 auto-follow 落 refs。
    std::fs::write(work.join("fourth.txt"), b"fourth commit\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "fourth",
        ],
    );
    run_git(
        &work,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "tag",
            "-a",
            "v2.0",
            "-m",
            "second tag",
        ],
    );
    run_git(
        &work,
        &[
            "push",
            bare.to_str().unwrap(),
            "main",
            "v2.0",
        ],
    );
    let expected_tag = git_rev_parse(&work, "refs/tags/v2.0").unwrap();
    let v0dir = base.join("client_v0");
    let fetch = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "-C",
            v0dir.to_str().unwrap(),
            "fetch",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        fetch.status.success(),
        "include-tag fetch must succeed: {}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    assert_eq!(
        git_rev_parse(&v0dir, "refs/tags/v2.0").unwrap(),
        expected_tag,
        "tag whose target was fetched must arrive via include-tag"
    );
    let fsck3 = std::process::Command::new("git")
        .args(["-C", v0dir.to_str().unwrap(), "fsck"])
        .output()
        .unwrap();
    assert!(
        fsck3.status.success(),
        "fsck after include-tag fetch must pass: {}",
        String::from_utf8_lossy(&fsck3.stderr)
    );
}

/// 真 git 客户端浅克隆 + 部分克隆端到端：自有裸仓 + HTTP push 全链路
/// （不与 git_real_clone_and_fetch 共享 demo 推送，两 e2e 并行互不踩）。
/// clone --depth=1 → fetch --deepen=1 → 浅客户端 push 新提交 →
/// 普通 fetch → fetch --unshallow；clone --filter=blob:none（checkout 触发
/// lazy fetch 回路）→ --filter=blob:limit=1k → --filter=tree:0；各阶段断言
/// shallow 文件、文件内容与仓健康（全程协议 v0 钉死服务端真实协议）。
/// 无 git 可执行的环境打印提示后跳过。
#[tokio::test]
async fn git_real_shallow_and_partial_clone() {
    if !real_git_available() {
        eprintln!("git not found, skipping real-git e2e");
        return;
    }
    let addr = server_addr().await;
    let base = fixture_base();

    // 自有裸仓：从 demo 本地克隆（--no-hardlinks 理由见 make_bare_repo_from_demo）。
    let bare = base.join("shallow_e2e.git");
    let _ = std::fs::remove_dir_all(&bare);
    run_git(
        &base,
        &[
            "clone",
            "--bare",
            "--quiet",
            "--no-hardlinks",
            FIXTURE.get().unwrap().to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let url = format!("http://alice:secret@{addr}/alice/shallow_e2e.git");

    // 1) clone --depth=1：shallow 文件恰一行 = tip；fsck。
    let c1 = base.join("shallow_c1");
    let _ = std::fs::remove_dir_all(&c1);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "clone",
            "--depth=1",
            &url,
            c1.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "shallow clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tip = git_rev_parse(&c1, "HEAD").unwrap();
    assert_eq!(
        std::fs::read_to_string(c1.join(".git/shallow"))
            .unwrap()
            .trim(),
        tip,
        "depth-1 boundary is the tip"
    );
    git_fsck(&c1);

    // 2) fetch --deepen=1：deepen-relative 边界下移一层。
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "-C",
            c1.to_str().unwrap(),
            "fetch",
            "--deepen=1",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fetch --deepen=1 must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parent = git_rev_parse(&c1, "HEAD~").unwrap();
    assert_eq!(
        std::fs::read_to_string(c1.join(".git/shallow"))
            .unwrap()
            .trim(),
        parent,
        "deepen=1 moves the boundary down one commit"
    );
    git_fsck(&c1);

    // 3) 浅客户端 push 新提交（receive-pack 带 shallow 行，git 默认配置
    //    放行）→ 普通 fetch。
    std::fs::write(c1.join("new.txt"), b"shallow e2e new commit\n").unwrap();
    run_git(&c1, &["add", "."]);
    run_git(
        &c1,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "shallow e2e",
        ],
    );
    let new_tip = git_rev_parse(&c1, "HEAD").unwrap();
    let out = std::process::Command::new("git")
        .args(["-C", c1.to_str().unwrap(), "push", "origin", "HEAD:main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "push from shallow clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), new_tip);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "-C",
            c1.to_str().unwrap(),
            "fetch",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "plain fetch on shallow repo must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git_rev_parse(&c1, "origin/main").unwrap(), new_tip);
    assert_eq!(
        std::fs::read_to_string(c1.join(".git/shallow"))
            .unwrap()
            .trim(),
        parent,
        "boundary unchanged by plain fetch"
    );
    git_fsck(&c1);

    // 4) fetch --unshallow：全历史，shallow 文件移除。
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "-C",
            c1.to_str().unwrap(),
            "fetch",
            "--unshallow",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fetch --unshallow must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !c1.join(".git/shallow").exists(),
        "shallow file removed after unshallow"
    );
    let total: usize = git_out(&bare, &["rev-list", "--count", "refs/heads/main"])
        .parse()
        .unwrap();
    let got: usize = git_out(&c1, &["rev-list", "--count", "refs/heads/main"])
        .parse()
        .unwrap();
    assert_eq!(got, total, "full history after unshallow");
    git_fsck(&c1);

    // 5) 加 4KB 大 blob 并推送：为部分克隆的 lazy fetch 提供超限对象。
    std::fs::write(c1.join("big.bin"), vec![0xCD_u8; 4096]).unwrap();
    run_git(&c1, &["add", "."]);
    run_git(
        &c1,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "big blob e2e",
        ],
    );
    let out = std::process::Command::new("git")
        .args(["-C", c1.to_str().unwrap(), "push", "origin", "HEAD:main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "big-blob push must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 6) clone --filter=blob:none：checkout 触发 lazy fetch（显式 want
    //    blob 绕过过滤的补拉回路），文件内容逐字节对齐。
    let c2 = base.join("partial_c2");
    let _ = std::fs::remove_dir_all(&c2);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "clone",
            "--filter=blob:none",
            &url,
            c2.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "partial clone blob:none must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(c2.join("hello.txt")).unwrap(),
        b"hello potato git\n",
        "lazy fetch must deliver blob content at checkout"
    );
    git_fsck(&c2);

    // 7) --filter=blob:limit=1k：4KB 大 blob 不随包（裁剪语义由
    //    filter_blob_limit 单测钉死），checkout lazy fetch 补齐后可用。
    let c3 = base.join("partial_c3");
    let _ = std::fs::remove_dir_all(&c3);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "clone",
            "--filter=blob:limit=1k",
            &url,
            c3.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "partial clone blob:limit=1k must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(c3.join("big.bin")).unwrap(),
        vec![0xCD_u8; 4096].as_slice(),
        "over-limit blob lazily fetched at checkout"
    );
    git_fsck(&c3);

    // 8) --filter=tree:0：只随包 commit，checkout 全靠 lazy fetch
    //    （allow-reachable-sha1-in-want 令 v0 客户端放行非 tip want）。
    let c4 = base.join("partial_c4");
    let _ = std::fs::remove_dir_all(&c4);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "clone",
            "--filter=tree:0",
            &url,
            c4.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "partial clone tree:0 must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(c4.join("second.txt")).unwrap(),
        b"second file\n",
        "tree:0 checkout materializes via lazy fetch"
    );
    git_fsck(&c4);
}

// ---------------------------------------------------------------------------
// 协议 v2（upload-pack 面）：能力广告 / ls-refs / fetch
// 依据 gitprotocol-v2（git 2.43 man）+ upload-pack.c upload_pack_v2 /
// serve.c process_request / ls-refs.c / remote-curl.c check_smart_http。
// ---------------------------------------------------------------------------

const HDR_GIT_V2: &str = "Git-Protocol: version=2";

/// v2 形态 GET info/refs（带 Git-Protocol: version=2 头）。
async fn v2_refs(addr: &str, repo: &str) -> RawResponse {
    let req = format!(
        "GET /alice/{repo}.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\n{HDR_GIT_V2}\r\nConnection: close\r\n\r\n"
    );
    http_request(addr, req).await.unwrap()
}

/// 组装 v2 命令请求体：command pkt + 能力行 + [delim + 参数行] + flush
///（gitprotocol-v2 command-request 文法）。
fn v2_command_body(command: &str, caps: &[&str], args: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(pkt_line(format!("command={command}\n").as_bytes()));
    for cap in caps {
        body.extend(pkt_line(format!("{cap}\n").as_bytes()));
    }
    if !args.is_empty() {
        body.extend_from_slice(b"0001");
    }
    for arg in args {
        body.extend(pkt_line(format!("{arg}\n").as_bytes()));
    }
    body.extend_from_slice(b"0000");
    body
}

/// v2 命令 POST（Git-Protocol 头随请求上行）。
async fn post_v2_command(addr: &str, repo: &str, body: &[u8]) -> RawResponse {
    let req = format!(
        "POST /alice/{repo}.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\n{HDR_GIT_V2}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(body);
    http_request(addr, raw).await.unwrap()
}

/// v2 感知 pkt 切分：flush → None、delim（0001）→ Some(空切片)、数据行
/// → Some(数据)。raw_pkts 对 0001 会当非法长度炸掉，v2 分节断言走本函数。
fn v2_raw_pkts(body: &[u8]) -> Vec<Option<&[u8]>> {
    let mut out: Vec<Option<&[u8]>> = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let len_str = std::str::from_utf8(&body[pos..pos + 4]).expect("pkt len ascii");
        let len = usize::from_str_radix(len_str, 16).expect("pkt len hex");
        match len {
            0 => {
                out.push(None);
                pos += 4;
            }
            1 => {
                out.push(Some(&[]));
                pos += 4;
            }
            _ => {
                assert!(len >= 4 && pos + len <= body.len(), "pkt bounds");
                out.push(Some(&body[pos + 4..pos + len]));
                pos += len;
            }
        }
    }
    out
}

fn assert_delim(pkt: &Option<&[u8]>) {
    assert!(
        matches!(pkt, Some(s) if s.is_empty()),
        "expected delim pkt (0001), got {pkt:?}"
    );
}

/// 第 i 个 pkt 的数据切片（None=flush、Some(空)=delim）。
fn v2_pkt<'a>(pkts: &[Option<&'a [u8]>], i: usize) -> Option<&'a [u8]> {
    pkts.get(i).copied().flatten()
}

/// 应答体中的 ERR 行（v2 服务端错误以 ERR pkt-line 落地，git 同款）。
fn err_line(res: &RawResponse) -> String {
    for line in pkt_lines(&res.body).into_iter().flatten() {
        if line.starts_with("ERR ") {
            return line;
        }
    }
    panic!("expected an ERR pkt in the response, status={}", res.status);
}

/// v2 done 回合应答剥壳：定位 `packfile\n` 节头，重组其后的 band 1 帧
///（band 2/3 帧即断言失败），并断言以 flush 收尾。
fn v2_pack_of(payload: &[u8]) -> Vec<u8> {
    let pkts = v2_raw_pkts(payload);
    let packfile_pos = pkts
        .iter()
        .position(|p| matches!(p, Some(s) if *s == b"packfile\n".as_slice()))
        .expect("packfile section header");
    let mut pack = Vec::new();
    for pkt in &pkts[packfile_pos + 1..] {
        match pkt {
            None => {}
            Some([]) => panic!("unexpected delim after packfile header"),
            Some(s) => {
                assert_eq!(s[0], 1, "band 1 only (no progress band): {s:?}");
                pack.extend_from_slice(&s[1..]);
            }
        }
    }
    assert!(matches!(pkts.last(), Some(None)), "must end with flush pkt");
    pack
}

/// v2 广告格式：首 pkt = `version 2`（remote-curl check_smart_http 按首 pkt
/// 分流——无 `# service` 行）、能力行集（agent/ls-refs=unborn/fetch=shallow
/// filter/object-format=sha1）、结尾 flush；Content-Type 与 v0 广告同款。
#[tokio::test]
async fn v2_advertisement_format() {
    let addr = server_addr().await;
    let res = v2_refs(&addr, "demo").await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-advertisement")
    );
    assert_eq!(
        res.headers.get("cache-control").map(String::as_str),
        Some("no-cache")
    );
    let mut lines = pkt_lines(&res.body);
    assert!(
        matches!(lines.pop(), Some(None)),
        "advertisement must end with flush"
    );
    assert_eq!(
        lines.first().unwrap().as_deref(),
        Some("version 2"),
        "first pkt must be the version line, no # service line"
    );
    let caps: Vec<&String> = lines[1..].iter().flatten().collect();
    assert_eq!(
        caps.len(),
        4,
        "exact capability set advertised: {caps:?}"
    );
    assert!(
        caps.iter().any(|c| c.starts_with("agent=potato/")),
        "agent advertised: {caps:?}"
    );
    for cap in ["ls-refs=unborn", "fetch=shallow filter", "object-format=sha1"] {
        assert!(
            caps.iter().any(|c| c.as_str() == cap),
            "capability {cap} must be advertised: {caps:?}"
        );
    }
    assert!(
        caps.iter().all(|c| !c.starts_with("# service=")),
        "v2 advertisement must not carry a service line"
    );
}

/// 版本头分流：`version=1` / 无头维持 v0 广告（首行 # service）；冒号分隔
/// 串里的 `version=2` 依旧识别为 v2（GIT_PROTOCOL 等价语义）。
#[tokio::test]
async fn protocol_version_header_dispatch() {
    let addr = server_addr().await;
    let request = |header: &str| {
        format!(
            "GET /alice/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\n{header}\r\nConnection: close\r\n\r\n"
        )
    };
    let res = http_request(&addr, request("Git-Protocol: version=1")).await.unwrap();
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines.first().unwrap().as_deref(),
        Some("# service=git-upload-pack"),
        "version=1 keeps the v0 advertisement"
    );

    let res = http_request(&addr, request("Git-Protocol: version=2:agent=x")).await.unwrap();
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines.first().unwrap().as_deref(),
        Some("version 2"),
        "colon-separated version=2 still negotiates v2"
    );
}

/// ls-refs 基础形态：HEAD 首条、refs 排序、无参数不带属性；peel/symrefs
/// 属性；ref-prefix 过滤（HEAD 同受过滤、多前缀任一命中）；未知参数 ERR。
#[tokio::test]
async fn v2_ls_refs_basic() {
    let addr = server_addr().await;
    // 无参数：HEAD + 全部 refs，无属性。
    let res = post_v2_command(&addr, "demo", &v2_command_body("ls-refs", &[], &[])).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-result")
    );
    let mut lines = pkt_lines(&res.body);
    assert!(matches!(lines.pop(), Some(None)), "ends with flush");
    let refs: Vec<&String> = lines.iter().flatten().collect();
    assert_eq!(refs[0].split(' ').nth(1), Some("HEAD"), "HEAD first");
    assert!(refs[1..].iter().any(|l| l.ends_with(" refs/heads/main")));
    assert!(refs[1..].iter().any(|l| l.ends_with(" refs/tags/v1.0")));
    assert!(
        refs.iter().all(|l| !l.contains("symref-target") && !l.contains("peeled")),
        "no attributes without args: {refs:?}"
    );
    let head_oid = refs[0][..40].to_string();
    assert_eq!(head_oid, fixture_head_oid(), "HEAD advertises the tip");

    // peel + symrefs：HEAD 带 symref-target、annotated tag 带 peeled。
    let peeled = git_out(FIXTURE.get().unwrap(), &["rev-parse", "refs/tags/v1.0^{}"]);
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("ls-refs", &[], &["peel", "symrefs"]),
    )
    .await;
    let lines: Vec<String> = pkt_lines(&res.body).into_iter().flatten().collect();
    let head = lines.iter().find(|l| l.split(' ').nth(1) == Some("HEAD")).unwrap();
    assert!(
        head.contains(" symref-target:refs/heads/main"),
        "HEAD symref target exposed under symrefs: {head}"
    );
    let tag = lines.iter().find(|l| l.split(' ').nth(1) == Some("refs/tags/v1.0")).unwrap();
    assert!(
        tag.contains(&format!(" peeled:{peeled}")),
        "annotated tag peeled under peel: {tag}"
    );

    // ref-prefix：仅匹配前缀的 refs（HEAD 不匹配 refs/ 前缀 → 不发）。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("ls-refs", &[], &["ref-prefix refs/heads/"]),
    )
    .await;
    let lines: Vec<String> = pkt_lines(&res.body).into_iter().flatten().collect();
    assert!(
        lines.iter().all(|l| l.ends_with(" refs/heads/main")),
        "prefix filters out HEAD and tags: {lines:?}"
    );

    // 多前缀任一命中：heads + tags 全量。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body(
            "ls-refs",
            &[],
            &["ref-prefix refs/heads/", "ref-prefix refs/tags/"],
        ),
    )
    .await;
    let lines: Vec<String> = pkt_lines(&res.body).into_iter().flatten().collect();
    assert!(lines.iter().any(|l| l.ends_with(" refs/heads/main")));
    assert!(lines.iter().any(|l| l.ends_with(" refs/tags/v1.0")));
    assert!(!lines.iter().any(|l| l.split(' ').nth(1) == Some("HEAD")));

    // 未知参数：ERR（git ls-refs.c die 文案）。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("ls-refs", &[], &["bogus"]),
    )
    .await;
    let lines = pkt_lines(&res.body);
    let err = lines.iter().flatten().find(|l| l.starts_with("ERR ")).expect("ERR line");
    assert!(err.contains("unexpected line: 'bogus'"), "{err}");
}

/// ls-refs unborn：空仓 HEAD（ref: refs/heads/main 且目标不存在）在
/// unborn + symrefs 双参数下回 `unborn HEAD symref-target:...`；缺任一
/// 参数则不发 HEAD 行（git send_possibly_unborn_head 同款门槛）。
#[tokio::test]
async fn v2_ls_refs_unborn() {
    let addr = server_addr().await;
    let res = post_v2_command(
        &addr,
        "empty",
        &v2_command_body("ls-refs", &[], &["unborn", "symrefs"]),
    )
    .await;
    let mut lines = pkt_lines(&res.body);
    assert!(matches!(lines.pop(), Some(None)));
    assert_eq!(
        lines,
        vec![Some("unborn HEAD symref-target:refs/heads/main".to_string())],
        "unborn HEAD line only with unborn+symrefs"
    );

    let res = post_v2_command(&addr, "empty", &v2_command_body("ls-refs", &[], &["unborn"])).await;
    let mut lines = pkt_lines(&res.body);
    assert!(matches!(lines.pop(), Some(None)));
    assert!(lines.iter().all(|l| l.is_none()), "no HEAD line without symrefs");

    let res = post_v2_command(&addr, "empty", &v2_command_body("ls-refs", &[], &["symrefs"])).await;
    let mut lines = pkt_lines(&res.body);
    assert!(matches!(lines.pop(), Some(None)));
    assert!(lines.iter().all(|l| l.is_none()), "no HEAD line without unborn arg");
}

/// fetch done 回合：acknowledgments 节强制省略（文法）、`packfile\n` 节头
/// + 恒 side-band band 1 分帧 + 收尾 flush；重组 pack 过 index-pack --strict；
/// done 回合带 have 也不出 acknowledgments 节。
#[tokio::test]
async fn v2_fetch_done_round() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body(
            "fetch",
            &["agent=git/2.43.0", "object-format=sha1"],
            &[&format!("want {head}"), "include-tag", "done"],
        ),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("application/x-git-upload-pack-result")
    );
    let payload = decode_chunked(&res.body);
    let pkts = v2_raw_pkts(&payload);
    // 无 shallow 参数 → 无 shallow-info 节，首 pkt 即 packfile 节头。
    assert_eq!(
        pkts.first().copied().flatten(),
        Some(b"packfile\n".as_slice()),
        "packfile section header first: {pkts:?}"
    );
    let pack = v2_pack_of(&payload);
    assert_eq!(&pack[..4], b"PACK");
    let lines = pack_object_lines(&fixture_base(), &pack, "verify_v2_fetch");
    assert!(lines.iter().any(|l| l.contains(" commit ")));
    assert!(lines.iter().any(|l| l.contains(" tag ")), "include-tag via v2 packs the tag");

    // done + have：无 acknowledgments 节（man 文法强制省略）。
    let parent = git_rev_parse(FIXTURE.get().unwrap(), "HEAD~").unwrap();
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body(
            "fetch",
            &[],
            &[&format!("want {head}"), &format!("have {parent}"), "done"],
        ),
    )
    .await;
    let payload = decode_chunked(&res.body);
    let pkts = v2_raw_pkts(&payload);
    assert_eq!(
        pkts.first().copied().flatten(),
        Some(b"packfile\n".as_slice()),
        "done round never emits acknowledgments: {pkts:?}"
    );
}

/// fetch done 回合 shallow-info 节：deepen 请求 → 节头 + shallow 行 +
/// delim + packfile 节；客户端 shallow 行无 deepen（浅客户端普通 fetch
/// 形态）且服务端非浅仓 → 空节（节头 + delim）；pack 深度语义与 v0 等价。
#[tokio::test]
async fn v2_fetch_shallow_info_section() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("v2_shallow");
    let head = git_rev_parse(&bare, "HEAD").unwrap();

    let res = post_v2_command(
        &addr,
        "v2_shallow",
        &v2_command_body("fetch", &[], &[&format!("want {head}"), "deepen 1", "done"]),
    )
    .await;
    let payload = decode_chunked(&res.body);
    let pkts = v2_raw_pkts(&payload);
    assert_eq!(v2_pkt(&pkts, 0), Some(b"shallow-info\n".as_slice()));
    let want = format!("shallow {head}\n");
    assert_eq!(
        v2_pkt(&pkts, 1),
        Some(want.as_bytes()),
        "depth-1 boundary is the tip"
    );
    assert_delim(&pkts[2]);
    assert_eq!(v2_pkt(&pkts, 3), Some(b"packfile\n".as_slice()));
    let pack = v2_pack_of(&payload);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_v2_deepen");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        1,
        "v2 deepen packs exactly the tip commit: {lines:?}"
    );

    // 客户端 shallow 行、无 deepen：空 shallow-info 节（服务端非浅仓），
    // pack 恰含边界提交（tip）本身。
    let res = post_v2_command(
        &addr,
        "v2_shallow",
        &v2_command_body(
            "fetch",
            &[],
            &[&format!("want {head}"), &format!("shallow {head}"), "done"],
        ),
    )
    .await;
    let payload = decode_chunked(&res.body);
    let pkts = v2_raw_pkts(&payload);
    assert_eq!(v2_pkt(&pkts, 0), Some(b"shallow-info\n".as_slice()));
    assert_delim(&pkts[1]);
    assert_eq!(v2_pkt(&pkts, 2), Some(b"packfile\n".as_slice()));
    let pack = v2_pack_of(&payload);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_v2_shallow_line");
    assert_eq!(
        lines.iter().filter(|l| l.contains(" commit ")).count(),
        1,
        "client shallow boundary cuts the pack at the tip"
    );
    assert!(
        lines.iter().any(|l| l.starts_with(&head)),
        "tip commit is packed: {lines:?}"
    );
}

/// v2 fetch 服务端浅边界（无 deepen 参数）：shallow-info 节列出可达的
/// 服务端 graft（INFINITE_DEPTH 语义），pack 在边界截断。
#[tokio::test]
async fn v2_fetch_server_shallow_graft() {
    let addr = server_addr().await;
    let (bare, main, mid) = build_branchy_repo("v2_srv_shallow");
    let root = git_out(&bare, &["rev-list", "--max-parents=0", "refs/heads/main"]);
    std::fs::write(bare.join("shallow"), format!("{mid}\n")).unwrap();

    let res = post_v2_command(
        &addr,
        "v2_srv_shallow",
        &v2_command_body("fetch", &[], &[&format!("want {main}"), "done"]),
    )
    .await;
    let payload = decode_chunked(&res.body);
    let pkts = v2_raw_pkts(&payload);
    assert_eq!(v2_pkt(&pkts, 0), Some(b"shallow-info\n".as_slice()));
    let want = format!("shallow {mid}\n");
    assert_eq!(
        v2_pkt(&pkts, 1),
        Some(want.as_bytes()),
        "reachable server graft becomes the shallow line"
    );
    assert_delim(&pkts[2]);
    let pack = v2_pack_of(&payload);
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_v2_graft");
    assert!(lines.iter().any(|l| l.starts_with(&main)));
    assert!(lines.iter().any(|l| l.starts_with(&mid)));
    assert!(
        !lines.iter().any(|l| l.starts_with(&root)),
        "graft cuts the pack below the boundary: {lines:?}"
    );
}

/// 协商回合（无 done）acknowledgments 节：have 服务端存在 → ACK 行（按
/// have 顺序）；全无公共对象 → NAK；无 ready、以 flush 收束、不得再跟
/// 其他节（fetch-pack.c process_ack 的 no-ready 分支强制）。
#[tokio::test]
async fn v2_fetch_acknowledgments() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("v2_ack");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();

    // 已知 have → ACK。
    let res = post_v2_command(
        &addr,
        "v2_ack",
        &v2_command_body("fetch", &[], &[&format!("want {head}"), &format!("have {parent}")]),
    )
    .await;
    assert_eq!(res.status, 200);
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines,
        vec![
            Some("acknowledgments".to_string()),
            Some(format!("ACK {parent}")),
            None,
        ],
        "known have ACKs, section ends with flush"
    );

    // 全未知 have → NAK。
    let unknown = "1".repeat(40);
    let res = post_v2_command(
        &addr,
        "v2_ack",
        &v2_command_body("fetch", &[], &[&format!("want {head}"), &format!("have {unknown}")]),
    )
    .await;
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines,
        vec![Some("acknowledgments".to_string()), Some("NAK".to_string()), None],
        "no common objects → NAK"
    );

    // 无 have 无 done → acknowledgments + NAK（peek-EOF 同构出口）。
    let res = post_v2_command(
        &addr,
        "v2_ack",
        &v2_command_body("fetch", &[], &[&format!("want {head}")]),
    )
    .await;
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines,
        vec![Some("acknowledgments".to_string()), Some("NAK".to_string()), None],
        "wants without done: acknowledgments round only, no packfile"
    );

    // 混合已知/未知 have：只 ACK 存在的。
    let res = post_v2_command(
        &addr,
        "v2_ack",
        &v2_command_body(
            "fetch",
            &[],
            &[&format!("want {head}"), &format!("have {unknown}"), &format!("have {head}")],
        ),
    )
    .await;
    let lines = pkt_lines(&res.body);
    assert_eq!(
        lines,
        vec![
            Some("acknowledgments".to_string()),
            Some(format!("ACK {head}")),
            None,
        ],
        "only existing haves ACK, in have order"
    );
}

/// v2 命令分发与参数错误形态（serve.c process_request / process_args 的
/// die 文案，经 ERR pkt-line 落地）：缺 command、未知 command、未知能力、
/// 未知/未广告参数、v2 want 行挂能力集、空请求。
#[tokio::test]
async fn v2_command_and_param_errors() {
    let addr = server_addr().await;
    let head = fixture_head_oid();

    // 缺 command（只有能力行）。
    let mut body = pkt_line(b"agent=git/2.43.0\n");
    body.extend_from_slice(b"0000");
    let res = post_v2_command(&addr, "demo", &body).await;
    let err = err_line(&res);
    assert!(err.contains("no command requested"), "{err}");

    // 未知 command（未广告即 invalid）。
    let res = post_v2_command(&addr, "demo", &v2_command_body("bogus", &[], &[])).await;
    let err = err_line(&res);
    assert!(err.contains("invalid command 'bogus'"), "{err}");

    // 未知能力键。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("fetch", &["server-option=foo"], &[]),
    )
    .await;
    let err = err_line(&res);
    assert!(err.contains("unknown capability 'server-option=foo'"), "{err}");

    // 未知 fetch 参数（含未广告的 sideband-all）。
    for arg in ["bogus-arg", "sideband-all"] {
        let res = post_v2_command(
            &addr,
            "demo",
            &v2_command_body("fetch", &[], &[&format!("want {head}"), arg]),
        )
        .await;
        let err = err_line(&res);
        assert!(err.contains(&format!("unexpected line: '{arg}'")), "{err}");
    }

    // v2 want 行必须裸 oid（挂能力集按 protocol error 拒绝）。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("fetch", &[], &[&format!("want {head} ofs-delta"), "done"]),
    )
    .await;
    let err = err_line(&res);
    assert!(
        err.contains("protocol error, expected to get oid"),
        "{err}"
    );

    // want 指向不存在对象 → not our ref（git parse_want 同文案）。
    let zero = "0".repeat(40);
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("fetch", &[], &[&format!("want {zero}"), "done"]),
    )
    .await;
    let err = err_line(&res);
    assert!(err.contains(&format!("upload-pack: not our ref {zero}")), "{err}");

    // 空请求（仅 flush）→ 空应答体（客户端终止连接语义）。
    let res = post_v2_command(&addr, "demo", b"0000").await;
    assert_eq!(res.status, 200);
    assert!(decode_chunked(&res.body).is_empty(), "empty request → empty reply");

    // object-format 不匹配。
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("fetch", &["object-format=sha256"], &[]),
    )
    .await;
    let err = err_line(&res);
    assert!(err.contains("mismatched object format: server sha1"), "{err}");
}

/// v2 与 v0 引擎等价性：filter/deepen 参数经 v2 产出与 v0 相同的对象集；
/// v2 want 不限广告对象（孤儿 blob 直取——existence-only 校验，v0 会拒）。
#[tokio::test]
async fn v2_fetch_engine_equivalence() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("v2_equiv");

    // pack 对象集（`<sha> <type>` 两列，排序后比对——pack 内部布局/delta
    // 形态允许差异，对象集合必须一致）。
    let object_set = |lines: &[String]| -> Vec<String> {
        // 只认 `<40hex> <type>` 对象行（verify-pack -v 首行是 .pack 路径、
        // 尾行是 delta 汇总，均不以此开头）。
        let mut out: Vec<String> = lines
            .iter()
            .filter(|l| {
                let first = l.split(' ').next().unwrap_or("");
                first.len() == 40 && first.chars().all(|c| c.is_ascii_hexdigit())
            })
            .map(|l| {
                l.split(' ')
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        out.sort();
        out.dedup();
        out
    };

    // filter blob:none：v0 与 v2 对象集一致（无 blob）。
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let v0res = post_upload(
        &addr,
        "v2_equiv",
        &upload_request(&head, " ofs-delta no-progress filter", &["filter blob:none"]),
    )
    .await;
    let v2res = post_v2_command(
        &addr,
        "v2_equiv",
        &v2_command_body(
            "fetch",
            &[],
            &[&format!("want {head}"), "filter blob:none", "done"],
        ),
    )
    .await;
    let v0_lines = pack_object_lines_lenient(&fixture_base(), &bare_pack_of(&v0res), "verify_eq_v0");
    let v2_lines = pack_object_lines_lenient(&fixture_base(), &v2_pack_of(&decode_chunked(&v2res.body)), "verify_eq_v2");
    let v0_set = object_set(&v0_lines);
    let v2_set = object_set(&v2_lines);
    assert_eq!(v0_set, v2_set, "filter blob:none object sets must match across protocols");
    assert!(!v0_set.iter().any(|l| l.contains(" blob ")), "no blobs under blob:none: {v0_set:?}");

    // deepen 2：v0 与 v2 对象集一致（恰两提交）；v0 应答含 shallow-update
    // 段（浅响应剥壳），v2 对应 shallow-info 节。
    let v0res = post_upload(
        &addr,
        "v2_equiv",
        &upload_request(&head, " ofs-delta no-progress shallow", &["deepen 2"]),
    )
    .await;
    let v2res = post_v2_command(
        &addr,
        "v2_equiv",
        &v2_command_body("fetch", &[], &[&format!("want {head}"), "deepen 2", "done"]),
    )
    .await;
    let (v0_shallow, _, v0_pack) = shallow_response_of(&v0res);
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();
    assert_eq!(
        v0_shallow,
        vec![parent],
        "v0 deepen-2 boundary is HEAD~ (its parent is not sent)"
    );
    let v0_lines = pack_object_lines_lenient(&fixture_base(), &v0_pack, "verify_eq_d0");
    let v2_lines = pack_object_lines_lenient(&fixture_base(), &v2_pack_of(&decode_chunked(&v2res.body)), "verify_eq_d2");
    assert_eq!(object_set(&v0_lines), object_set(&v2_lines), "deepen 2 object sets must match");
    assert_eq!(
        v2_lines.iter().filter(|l| l.contains(" commit ")).count(),
        2,
        "v2 deepen 2 packs two commits"
    );

    // v2 want 不限广告对象：直取可达集之外的孤儿 blob（v0 报 not our ref）。
    let tmp = bare.join("orphan.tmp");
    std::fs::write(&tmp, b"v2 orphan blob\n").unwrap();
    let orphan = git_out(&bare, &["hash-object", "-w", tmp.to_str().unwrap()]);
    let _ = std::fs::remove_file(&tmp);
    let v0res = post_upload(&addr, "v2_equiv", &upload_request(&orphan, "", &[])).await;
    assert!(
        pkt_lines(&v0res.body)
            .iter()
            .flatten()
            .any(|l| l.starts_with("ERR ")),
        "v0 still rejects non-reachable wants"
    );
    let v2res = post_v2_command(
        &addr,
        "v2_equiv",
        &v2_command_body("fetch", &[], &[&format!("want {orphan}"), "done"]),
    )
    .await;
    let pack = v2_pack_of(&decode_chunked(&v2res.body));
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_eq_orphan");
    assert!(
        lines.iter().any(|l| l.starts_with(&orphan)),
        "v2 existence-only want validation packs the orphan blob: {lines:?}"
    );
}

/// 真实 git 客户端端到端·协议 v2 面——v2 clone（ls-refs + fetch 全链路）
/// → v0 对照 → v2 浅克隆（clone --depth=1 / fetch --deepen=1）→ v2 部分
/// 克隆（--filter=blob:none + checkout 触发 lazy fetch 补拉）→ push
/// （push 面无 v2 形态，恒走 v0）→ v0 克隆的 v2 增量 fetch 对齐。无 git
/// 可执行的环境打印提示后跳过。
#[tokio::test]
async fn git_real_v2_clone_fetch_push() {
    if !real_git_available() {
        eprintln!("git not found, skipping real-git e2e");
        return;
    }
    let addr = server_addr().await;
    let base = fixture_base();
    let bare = make_bare_repo_from_demo("v2_e2e");
    let url = format!("http://alice:secret@{addr}/alice/v2_e2e.git");

    // 1) protocol.version=2 clone：ls-refs（ref-prefix 含 HEAD）+ fetch
    //    done 回合全链路；fsck；annotated tag 随 include-tag 到位。
    let c1 = base.join("v2_c1");
    let _ = std::fs::remove_dir_all(&c1);
    let out = std::process::Command::new("git")
        .args(["-c", "protocol.version=2", "clone", &url, c1.to_str().unwrap()])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2 clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        git_rev_parse(&c1, "refs/tags/v1.0").unwrap(),
        git_rev_parse(&bare, "refs/tags/v1.0").unwrap(),
        "annotated tag arrives under v2 clone"
    );
    git_fsck(&c1);

    // 2) v0 对照：两客户端 HEAD 与工作区内容一致（v2/v0 引擎等价）。
    let c0 = base.join("v2_c0");
    let _ = std::fs::remove_dir_all(&c0);
    let out = std::process::Command::new("git")
        .args(["-c", "protocol.version=0", "clone", &url, c0.to_str().unwrap()])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v0 control clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        git_out(&c1, &["rev-parse", "HEAD"]),
        git_out(&c0, &["rev-parse", "HEAD"]),
        "v2 and v0 clones land on the same HEAD"
    );
    assert_eq!(
        std::fs::read(c1.join("hello.txt")).unwrap(),
        b"hello potato git\n",
        "v2 clone checkout content matches the fixture"
    );
    git_fsck(&c0);

    // 3) v2 浅链路：clone --depth=1 → 边界=tip；fetch --deepen=1 →
    //    边界=HEAD~（相对 deepen 自既有边界下移一层）。
    let c2 = base.join("v2_c2");
    let _ = std::fs::remove_dir_all(&c2);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "clone",
            "--depth=1",
            &url,
            c2.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2 shallow clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tip = git_rev_parse(&c2, "HEAD").unwrap();
    assert_eq!(
        std::fs::read_to_string(c2.join(".git/shallow"))
            .unwrap()
            .trim(),
        tip,
        "v2 depth-1 boundary is the tip"
    );
    git_fsck(&c2);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "-C",
            c2.to_str().unwrap(),
            "fetch",
            "--deepen=1",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2 fetch --deepen=1 must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parent = git_rev_parse(&c2, "HEAD~").unwrap();
    assert_eq!(
        std::fs::read_to_string(c2.join(".git/shallow"))
            .unwrap()
            .trim(),
        parent,
        "v2 deepen=1 moves the boundary down one commit"
    );
    git_fsck(&c2);

    // 4) v2 部分克隆：clone --filter=blob:none → checkout 触发 lazy
    //    fetch 补拉回路（显式 want blob 绕过过滤），内容逐字节对齐。
    let c3 = base.join("v2_c3");
    let _ = std::fs::remove_dir_all(&c3);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "clone",
            "--filter=blob:none",
            &url,
            c3.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2 partial clone must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(c3.join("hello.txt")).unwrap(),
        b"hello potato git\n",
        "lazy fetch materializes the blob on checkout"
    );
    git_fsck(&c3);

    // 5) push：push 面无协议 v2 形态（git 客户端对 receive-pack 恒走
    //    v0），带 protocol.version=2 推送即 v0 回退——main 更新 + 新分支。
    std::fs::write(c1.join("v2push.txt"), b"v2 e2e new commit\n").unwrap();
    run_git(&c1, &["add", "."]);
    run_git(
        &c1,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "v2 e2e",
        ],
    );
    let new_tip = git_rev_parse(&c1, "HEAD").unwrap();
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "-C",
            c1.to_str().unwrap(),
            "push",
            "origin",
            "main",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2-flagged push must succeed (v0 fallback): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), new_tip);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "-C",
            c1.to_str().unwrap(),
            "push",
            "origin",
            "main:refs/heads/v2push",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2-flagged new-branch push must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        git_rev_parse(&bare, "refs/heads/v2push").unwrap(),
        new_tip
    );
    git_fsck(&bare);

    // 6) v0 克隆的 v2 增量 fetch：origin/main 对齐推送后的 tip。
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=2",
            "-C",
            c0.to_str().unwrap(),
            "fetch",
            "origin",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "v2 incremental fetch must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        git_rev_parse(&c0, "origin/main").unwrap(),
        new_tip,
        "v2 fetch advances origin/main to the pushed tip"
    );
    git_fsck(&c0);
}

// ---------------------------------------------------------------------------
// 路由/HTTP 面回归：参数穿越守卫、service 参数畸形输入、HTTP/1.0 降级、
// pkt-line 边界、dumb 形态落点
// ---------------------------------------------------------------------------

/// H1 回归：git 路由参数解码后穿越守卫——先按原始路径匹配模板、handler
/// 取参时才做 %XX 解码，解码后含分隔符/父目录/隐藏前缀/控制字符的参数
/// 一律 400，不得 panic 也不得落进 handler；合法仓库名（含点、连字符）
/// 不受影响。
#[tokio::test]
async fn route_param_traversal_rejected() {
    let addr = server_addr().await;
    // (请求路径, 说明)：GET info/refs 面与 POST upload-pack 面同守卫。
    // 断言 400 = 守卫层拒绝；handler 层的仓缺失 404、鉴权 401 都不是 400，
    // 不会误伤。
    let get_paths = [
        ("/alice/x%2f..%2fetc.git/info/refs", "decoded '/' escapes the segment"),
        ("/alice/%2e%2e%2fetc.git/info/refs", "decoded '..' prefix"),
        ("/x%2f..%2fetc.git/info/refs", "single-segment {solo}.git template, decoded '/'"),
        ("/%2e%2e%2fetc.git/info/refs", "single-segment template, decoded '..'"),
        ("/alice/a%5cb.git/info/refs", "decoded backslash"),
        ("/alice/.hidden.git/info/refs", "hidden-dot prefix"),
        ("/alice/de%2fmo.git/info/refs", "decoded '/' mid-name"),
    ];
    for (path, why) in get_paths {
        let req = format!(
            "GET {path}?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
        );
        let res = http_request(&addr, req).await.unwrap();
        assert_eq!(
            res.status, 400,
            "traversal form must 400 ({why}): {path} -> {}",
            res.status
        );
    }
    // POST 面同守卫（守卫在协议解析之前，空 body 即可触达）。
    let req = format!(
        "POST /alice/x%2f..%2fetc.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let res = http_request(&addr, req).await.unwrap();
    assert_eq!(res.status, 400, "POST face must be guarded the same");

    // 合法形态不受影响：user 参数含点/连字符照常进 handler（真实仓 → 200）；
    // repo 参数含点进 handler（仓不存在 → 404，证明未在守卫层 400）。
    let req = format!(
        "GET /al-ice.1/demo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
    );
    let res = http_request(&addr, req).await.unwrap();
    assert_eq!(
        res.status, 200,
        "dots/hyphens in params must pass the guard"
    );
    let req = format!(
        "GET /alice/de.mo.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
    );
    let res = http_request(&addr, req).await.unwrap();
    assert_eq!(
        res.status, 404,
        "dotted repo name reaches the handler (missing repo 404), not the guard"
    );
}

/// H2 回归：service 参数畸形输入钉死——多个 service 参数 400（语义歧义，
/// 不得静默末值胜出）；大小写混淆按精确白名单 403；缺失/空值 403；
/// 未知值 403。全部不 panic、不误入协议引擎。
#[tokio::test]
async fn service_param_malformed_pinned() {
    let addr = server_addr().await;
    let cases: &[(&str, u16)] = &[
        (
            "/alice/demo.git/info/refs?service=git-upload-pack&service=git-receive-pack",
            400,
        ),
        (
            "/alice/demo.git/info/refs?service=git-receive-pack&service=git-upload-pack",
            400,
        ),
        ("/alice/demo.git/info/refs?service=Git-Upload-Pack", 403),
        ("/alice/demo.git/info/refs?service=", 403),
        ("/alice/demo.git/info/refs", 403),
        ("/alice/demo.git/info/refs?service=git-impack", 403),
    ];
    for (target, expect) in cases {
        let req = format!(
            "GET {target} HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
        );
        let res = http_request(&addr, req).await.unwrap();
        assert_eq!(res.status, *expect, "malformed service form {target}");
    }
}

/// H3 回归：HTTP/1.0 客户端的流式（chunked）响应降级——不发
/// Transfer-Encoding（1.0 禁 TE），改整段缓冲 + Content-Length 完整可读
/// （NAK + pack 头完好）；HTTP/1.1 对照仍走 chunked。
#[tokio::test]
async fn http10_stream_downgrade() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head} ofs-delta no-progress\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(b"done"));

    // HTTP/1.0：无 TE 头、有 CL 且与 body 等长、体首 NAK pkt + pack。
    let req = format!(
        "POST /alice/demo.git/git-upload-pack HTTP/1.0\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(&body);
    let res = http_request(&addr, raw).await.unwrap();
    assert_eq!(res.status, 200, "http/1.0 upload-pack must succeed");
    assert!(
        !res.headers.contains_key("transfer-encoding"),
        "http/1.0 response must not carry Transfer-Encoding: {:?}",
        res.headers
    );
    assert_eq!(
        res.headers.get("content-length").map(String::as_str),
        Some(res.body.len().to_string()).as_deref(),
        "buffered downgrade must declare the exact length"
    );
    assert!(
        res.body.starts_with(b"0008NAK\n"),
        "downgraded body must be the complete pkt stream"
    );
    assert_eq!(&res.body[8..12], b"PACK", "pack magic intact after downgrade");
    assert_eq!(
        res.headers.get("connection").map(String::as_str),
        Some("close"),
        "http/1.0 without keep-alive must close the connection"
    );

    // HTTP/1.1 对照：同一请求仍走 chunked（TE 头在，体为 chunk 帧）。
    let req = format!(
        "POST /alice/demo.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: application/x-git-upload-pack-request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(&body);
    let res = http_request(&addr, raw).await.unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers.get("transfer-encoding").map(String::as_str),
        Some("chunked"),
        "http/1.1 must keep chunked streaming"
    );
    assert!(
        decode_chunked(&res.body).starts_with(b"0008NAK\n"),
        "chunked body decodes to the same NAK-first stream"
    );
}

/// H5 回归：pkt-line 上限边界——want 行整条贴 git LARGE_PACKET_MAX
/// （65520 含长度前缀）与 u16 表达上限（0xffff），超长尾部挂未知能力
/// （v0 未知能力忽略，请求仍合法），两形态都正常处理不 panic。
#[tokio::test]
async fn pkt_line_near_max_boundary() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    for total in [65520usize, 0xffff] {
        let data_len = total - 4;
        let fixed = format!("want {head} ");
        let line = format!("{fixed}{}\n", "x".repeat(data_len - fixed.len() - 1));
        assert_eq!(line.len() + 4, total, "pkt must span exactly {total}");
        let mut body = Vec::with_capacity(total + 16);
        body.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
        body.extend_from_slice(line.as_bytes());
        body.extend_from_slice(b"0000");
        body.extend(pkt_line(b"done"));
        let res = post_upload(&addr, "demo", &body).await;
        assert_eq!(res.status, 200, "boundary pkt (total {total}) must be accepted");
        let payload = decode_chunked(&res.body);
        assert!(
            payload.starts_with(b"0008NAK\n"),
            "boundary want (total {total}) must be answered with NAK + pack"
        );
        assert_eq!(&payload[8..12], b"PACK", "pack magic at boundary (total {total})");
    }
}

/// H5 回归：dumb 形态落点钉死——`GET /repo.git/HEAD` 不命中 git 端点
/// 形态，回落通用管线 404；`GET /repo.git/info/refs` 无 service 参数按
/// 「不支持 dumb 协议」403。
#[tokio::test]
async fn dumb_forms_pinned() {
    let addr = server_addr().await;
    let req = format!(
        "GET /alice/demo.git/HEAD HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
    );
    let res = http_request(&addr, req).await.unwrap();
    assert_eq!(res.status, 404, "dumb HEAD fetch must fall through to 404");
    let req = format!(
        "GET /alice/demo.git/info/refs HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nConnection: close\r\n\r\n"
    );
    let res = http_request(&addr, req).await.unwrap();
    assert_eq!(res.status, 403, "dumb info/refs (no service) must 403");
}

// ---------------------------------------------------------------------------
// push/写入面审查修复配套测试（S1 并发串行化 / S2 post 成功子集 / S3
// refname 规则 / S4 检出分支保护 / S5 重复 refname / S7 unpacker error
// 全拒 / S8 per-ref ng / S9 删除顺序 / S10 浅仓 graft / S11 隔离区 /
// S15 Content-Type）。放尾部独立 mod，与既有用例零交集。
// ---------------------------------------------------------------------------

mod push_face_fixes {
    use super::*;

    fn count_pack_files(repo: &Path) -> usize {
        std::fs::read_dir(repo.join("objects").join("pack"))
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
                    .count()
            })
            .unwrap_or(0)
    }

    fn quarantine_dirs(repo: &Path) -> Vec<String> {
        std::fs::read_dir(repo.join("objects"))
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().starts_with("tmp-potato-quarantine-"))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// S1：并发 push 同一 ref（各自带正确 old）必须恰一胜一败——per-repo
    /// 写锁消除「读现值 → 落盘」TOCTOU，最终 ref 值与胜者一致且 fsck 干净。
    #[tokio::test]
    async fn receive_pack_concurrent_update_serialized() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_concurrent");
        let src = make_source_repo("push_concurrent_src");
        let c2 = git_rev_parse(&bare, "refs/heads/main").unwrap();
        // 先正常推 c3 进 bare（种子对象），race ref 起点为 c3
        std::fs::write(src.join("race.txt"), b"race\n").unwrap();
        run_git(&src, &["add", "."]);
        run_git(&src, &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "c3"]);
        let c3 = git_rev_parse(&src, "HEAD").unwrap();
        let body = push_body(
            &[(c2.as_str(), c3.as_str(), "refs/heads/main")],
            &["report-status"],
            &[],
            &pack_delta(&src, &c3, &c2),
        );
        let res = do_push(&addr, "push_concurrent", &body).await;
        assert_eq!(parse_report(&res.body).1, vec!["ok refs/heads/main".to_string()]);
        let c1 = git_rev_parse(&bare, "refs/heads/main~2").unwrap();
        run_git(&bare, &["update-ref", "refs/heads/race", &c3]);
        let pack = pack_objects(&bare, &[]);
        // 两个不同 new（均为 commit，fsck 安全）竞写同一 ref：后到者 old 失效
        let body_a = push_body(
            &[(c3.as_str(), c2.as_str(), "refs/heads/race")],
            &["report-status"],
            &[],
            &pack,
        );
        let body_b = push_body(
            &[(c3.as_str(), c1.as_str(), "refs/heads/race")],
            &["report-status"],
            &[],
            &pack,
        );
        let (ra, rb) = tokio::join!(
            do_push(&addr, "push_concurrent", &body_a),
            do_push(&addr, "push_concurrent", &body_b)
        );
        assert_eq!(ra.status, 200);
        assert_eq!(rb.status, 200);
        let (unpack_a, res_a) = parse_report(&ra.body);
        let (unpack_b, res_b) = parse_report(&rb.body);
        assert_eq!(unpack_a.as_deref(), Some("ok"));
        assert_eq!(unpack_b.as_deref(), Some("ok"));
        assert_eq!(res_a.len(), 1);
        assert_eq!(res_b.len(), 1);
        // 恰一 ok 一 ng fetch first（胜者不定，串行化语义下必有一败）
        let pair = [
            (c2.clone(), res_a[0].clone()),
            (c1.clone(), res_b[0].clone()),
        ];
        let wins = pair.iter().filter(|(_, r)| r == "ok refs/heads/race").count();
        let fetch_first =
            pair.iter().filter(|(_, r)| r == "ng refs/heads/race fetch first").count();
        assert_eq!(wins, 1, "exactly one winner: {pair:?}");
        assert_eq!(fetch_first, 1, "exactly one loser with fetch first: {pair:?}");
        let winner = pair.iter().find(|(_, r)| r.starts_with("ok ")).unwrap().0.clone();
        assert_eq!(git_rev_parse(&bare, "refs/heads/race").unwrap(), winner);
        git_fsck(&bare);
    }

    /// S1：并发删除两条不同 packed-only ref——packed-refs 唯一临时名原子
    /// 重写互不覆盖，两条删除都成功、无复活条目、其余条目保留。
    #[tokio::test]
    async fn receive_pack_concurrent_packed_delete() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_conc_del");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        run_git(&bare, &["update-ref", "refs/heads/conc_a", &main]);
        run_git(&bare, &["update-ref", "refs/heads/conc_b", &main]);
        run_git(&bare, &["pack-refs", "--all"]);
        assert!(!bare.join("refs/heads/conc_a").exists(), "conc_a packed-only");
        let body_a = push_body(
            &[(main.as_str(), ZERO, "refs/heads/conc_a")],
            &["report-status"],
            &[],
            &[],
        );
        let body_b = push_body(
            &[(main.as_str(), ZERO, "refs/heads/conc_b")],
            &["report-status"],
            &[],
            &[],
        );
        let (ra, rb) = tokio::join!(
            do_push(&addr, "push_conc_del", &body_a),
            do_push(&addr, "push_conc_del", &body_b)
        );
        assert_eq!(ra.status, 200);
        assert_eq!(rb.status, 200);
        let (unpack_a, res_a) = parse_report(&ra.body);
        let (unpack_b, res_b) = parse_report(&rb.body);
        assert_eq!(unpack_a.as_deref(), Some("ok"));
        assert_eq!(unpack_b.as_deref(), Some("ok"));
        assert_eq!(res_a, vec!["ok refs/heads/conc_a".to_string()]);
        assert_eq!(res_b, vec!["ok refs/heads/conc_b".to_string()]);
        assert!(git_rev_parse(&bare, "refs/heads/conc_a").is_none());
        assert!(git_rev_parse(&bare, "refs/heads/conc_b").is_none());
        let packed = std::fs::read_to_string(bare.join("packed-refs")).unwrap();
        assert!(
            !packed.lines().any(|l| l.ends_with(" refs/heads/conc_a")
                || l.ends_with(" refs/heads/conc_b")),
            "deleted entries must not resurrect: {packed}"
        );
        assert!(
            packed.lines().any(|l| l.ends_with(" refs/heads/main")),
            "sibling entries must survive the concurrent rewrites"
        );
        git_fsck(&bare);
    }

    /// S2：post-receive 只对实际落盘成功的命令触发且只收成功子集；
    /// pre-receive 整批拒绝时 post 不触发。
    #[tokio::test]
    async fn receive_pack_post_receive_success_subset() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_postsubset");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        let tag = git_rev_parse(&bare, "refs/tags/v1.0").unwrap();
        // 部分成功：post_ok 建立；post_stale old 不存在 → fetch first
        let body = push_body(
            &[
                (ZERO, main.as_str(), "refs/heads/post_ok"),
                (tag.as_str(), main.as_str(), "refs/heads/post_stale"),
            ],
            &["report-status", "push-options"],
            &["s2subset"],
            &pack_objects(&bare, &[]),
        );
        let res = do_push(&addr, "push_postsubset", &body).await;
        assert_eq!(res.status, 200);
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec![
                "ok refs/heads/post_ok".to_string(),
                "ng refs/heads/post_stale fetch first".to_string()
            ]
        );
        {
            let log = PUSH_LOG.lock().unwrap();
            assert!(
                log.iter().any(|l| l == "post-refs refs/heads/post_ok"),
                "post must receive exactly the applied subset: {:?}",
                log
            );
            assert!(
                !log.iter().any(|l| l.contains("refs/heads/post_stale")),
                "rejected command must not reach post-receive: {:?}",
                log
            );
        }
        // 整批拒绝：post 不触发（「更新落盘后才调用」契约）
        let body = push_body(
            &[(ZERO, main.as_str(), "refs/heads/s2declined/blocked")],
            &["report-status", "push-options"],
            &["s2declined"],
            &pack_objects(&bare, &[]),
        );
        let res = do_push(&addr, "push_postsubset", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec!["ng refs/heads/s2declined/blocked pre-receive hook declined".to_string()]
        );
        {
            let log = PUSH_LOG.lock().unwrap();
            assert!(
                log.iter().any(|l| l == "pre s2declined"),
                "pre-receive must have seen the push: {:?}",
                log
            );
            assert!(
                !log.iter().any(|l| l.contains("refs/heads/s2declined")),
                "declined push must not trigger post-receive: {:?}",
                log
            );
        }
    }

    /// S3：refname 组件规则——组件不得以 `.` 结尾、全名不得含 `@{`；
    /// `foo.bar` 与 `@x` 等合法形态放行。
    #[tokio::test]
    async fn receive_pack_refname_component_rules() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_refname");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        for bad in ["refs/heads/foo.", "refs/heads/@{x}"] {
            let body = push_body(
                &[(ZERO, main.as_str(), bad)],
                &["report-status"],
                &[],
                &pack_objects(&bare, &[]),
            );
            let res = do_push(&addr, "push_refname", &body).await;
            let (_, results) = parse_report(&res.body);
            assert_eq!(results, vec![format!("ng {bad} funny refname")], "{bad}");
            assert!(git_rev_parse(&bare, bad).is_none());
        }
        for good in ["refs/heads/foo.bar", "refs/heads/@x"] {
            let body = push_body(
                &[(ZERO, main.as_str(), good)],
                &["report-status"],
                &[],
                &pack_objects(&bare, &[]),
            );
            let res = do_push(&addr, "push_refname", &body).await;
            let (_, results) = parse_report(&res.body);
            assert_eq!(results, vec![format!("ok {good}")], "{good}");
            assert_eq!(git_rev_parse(&bare, good).unwrap(), main);
        }
    }

    /// S4：non-bare 仓检出分支保护——更新/删 HEAD 指向的分支被拒
    /// （denyCurrentBranch / denyDeleteCurrent 文案对齐 git），其他分支不受限。
    #[tokio::test]
    async fn receive_pack_deny_current_branch() {
        let addr = server_addr().await;
        let base = FIXTURE.get().unwrap().parent().unwrap().to_path_buf();
        let wt = base.join("push_nonbare_wt");
        let dir = base.join("push_nonbare.git");
        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&dir);
        // non-bare 工作树形态：先正常 init + 提交（core.bare=false，HEAD
        // symref → refs/heads/main），再把 .git 上移为 push_nonbare.git
        //（git-dir 形态，handler 经 <name>.git 寻址）
        run_git(&base, &["init", "-b", "main", wt.to_str().unwrap()]);
        std::fs::write(wt.join("seed.txt"), b"seed\n").unwrap();
        run_git(&wt, &["add", "."]);
        run_git(
            &wt,
            &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "seed"],
        );
        std::fs::rename(wt.join(".git"), &dir).unwrap();
        let _ = std::fs::remove_dir_all(&wt);
        let main = git_rev_parse(&dir, "refs/heads/main").unwrap();
        // 更新检出分支 → 拒
        let body = push_body(
            &[(main.as_str(), main.as_str(), "refs/heads/main")],
            &["report-status"],
            &[],
            &pack_objects(&dir, &[]),
        );
        let res = do_push(&addr, "push_nonbare", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec!["ng refs/heads/main branch is currently checked out".to_string()]
        );
        // 删检出分支 → 拒
        let body = push_body(
            &[(main.as_str(), ZERO, "refs/heads/main")],
            &["report-status"],
            &[],
            &[],
        );
        let res = do_push(&addr, "push_nonbare", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec!["ng refs/heads/main deletion of the current branch prohibited".to_string()]
        );
        assert_eq!(git_rev_parse(&dir, "refs/heads/main").unwrap(), main);
        // 其他分支不受限
        let body = push_body(
            &[(ZERO, main.as_str(), "refs/heads/side")],
            &["report-status"],
            &[],
            &pack_objects(&dir, &[]),
        );
        let res = do_push(&addr, "push_nonbare", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(results, vec!["ok refs/heads/side".to_string()]);
        let body = push_body(
            &[(main.as_str(), ZERO, "refs/heads/side")],
            &["report-status"],
            &[],
            &[],
        );
        let res = do_push(&addr, "push_nonbare", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(results, vec!["ok refs/heads/side".to_string()]);
        assert!(git_rev_parse(&dir, "refs/heads/side").is_none());
    }

    /// S5：同一 push 内重复 refname → 重复者全部 `ng multiple updates for
    /// ref`，其余命令正常。
    #[tokio::test]
    async fn receive_pack_duplicate_refname() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_dupref");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        let body = push_body(
            &[
                (ZERO, main.as_str(), "refs/heads/dup"),
                (main.as_str(), ZERO, "refs/heads/dup"),
                (ZERO, main.as_str(), "refs/heads/dupmate"),
            ],
            &["report-status"],
            &[],
            &pack_objects(&bare, &[]),
        );
        let res = do_push(&addr, "push_dupref", &body).await;
        assert_eq!(res.status, 200);
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec![
                "ng refs/heads/dup multiple updates for ref".to_string(),
                "ng refs/heads/dup multiple updates for ref".to_string(),
                "ok refs/heads/dupmate".to_string()
            ]
        );
        assert!(git_rev_parse(&bare, "refs/heads/dup").is_none());
        assert_eq!(git_rev_parse(&bare, "refs/heads/dupmate").unwrap(), main);
    }

    /// S7：unpack 失败 → 全部命令（含 delete）`ng unpacker error`，
    /// 不执行任何 apply。
    #[tokio::test]
    async fn receive_pack_unpack_error_rejects_delete() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_unpackerr");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        run_git(&bare, &["update-ref", "refs/heads/todelete", &main]);
        let mut garbage = b"PACK".to_vec();
        garbage.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 9]);
        garbage.extend(std::iter::repeat_n(0xAAu8, 120));
        let body = push_body(
            &[
                (ZERO, main.as_str(), "refs/heads/unpackme"),
                (main.as_str(), ZERO, "refs/heads/todelete"),
            ],
            &["report-status"],
            &[],
            &garbage,
        );
        let res = do_push(&addr, "push_unpackerr", &body).await;
        assert_eq!(res.status, 200, "unpack failure rides a 200 protocol report");
        let (unpack, results) = parse_report(&res.body);
        assert_ne!(unpack.as_deref(), Some("ok"), "unpack line must carry the error");
        assert_eq!(results.len(), 2);
        assert!(
            results.iter().all(|r| r.ends_with(" unpacker error")),
            "every command (delete included) must be unpacker error: {results:?}"
        );
        // delete 未被执行
        assert_eq!(git_rev_parse(&bare, "refs/heads/todelete").unwrap(), main);
        assert!(git_rev_parse(&bare, "refs/heads/unpackme").is_none());
    }

    /// S8a：闭包检查对象内容畸形（可索引但不可解码）→ 该命令
    /// `ng missing necessary objects`，不是整批 500。
    #[tokio::test]
    async fn receive_pack_corrupt_object_ng() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_corrupt_obj");
        let src = make_source_repo("push_corrupt_src");
        std::fs::write(src.join("garbage.txt"), b"this is not a valid commit body\n").unwrap();
        let oid = git_out(&src, &["hash-object", "-t", "commit", "--literally", "-w", "garbage.txt"]);
        let pack = pack_objects(&src, std::slice::from_ref(&oid));
        let body = push_body(
            &[(ZERO, oid.as_str(), "refs/heads/corrupt")],
            &["report-status"],
            &[],
            &pack,
        );
        let res = do_push(&addr, "push_corrupt_obj", &body).await;
        assert_eq!(res.status, 200, "decode failure must not become a 500");
        let (unpack, results) = parse_report(&res.body);
        assert_eq!(unpack.as_deref(), Some("ok"), "pack itself indexes fine");
        assert_eq!(results, vec!["ng refs/heads/corrupt missing necessary objects".to_string()]);
        assert!(git_rev_parse(&bare, "refs/heads/corrupt").is_none());
    }

    /// S8b：CAS 读 ref 遇损坏 loose 文件 → 该命令 `ng failed to read ref`，
    /// 同批其余命令正常。
    #[tokio::test]
    async fn receive_pack_corrupt_ref_read_ng() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_corrupt_ref");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        std::fs::create_dir_all(bare.join("refs/heads")).unwrap();
        std::fs::write(bare.join("refs/heads/badref"), b"zzzz-not-hex\n").unwrap();
        let body = push_body(
            &[
                (main.as_str(), main.as_str(), "refs/heads/badref"),
                (ZERO, main.as_str(), "refs/heads/freshref"),
            ],
            &["report-status"],
            &[],
            &pack_objects(&bare, &[]),
        );
        let res = do_push(&addr, "push_corrupt_ref", &body).await;
        assert_eq!(res.status, 200, "corrupt ref must not become a 500");
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec![
                "ng refs/heads/badref failed to read ref".to_string(),
                "ok refs/heads/freshref".to_string()
            ]
        );
        assert_eq!(git_rev_parse(&bare, "refs/heads/freshref").unwrap(), main);
    }

    /// S9：删除顺序——packed-refs 重写失败时 loose ref 必须原样存活
    ///（先 packed 后 loose，影子形态下 ref 值不被「失败」的删除改变）。
    #[tokio::test]
    async fn receive_pack_delete_order_packed_rewrite_first() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_del_order");
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        run_git(&bare, &["update-ref", "refs/heads/todel", &main]);
        // 注入失败：packed-refs 换成目录（read_to_string EISDIR，root 也绕不过）
        let packed_path = bare.join("packed-refs");
        let saved = std::fs::read_to_string(&packed_path).ok();
        std::fs::remove_file(&packed_path).ok();
        std::fs::create_dir(&packed_path).unwrap();
        let body = push_body(
            &[(main.as_str(), ZERO, "refs/heads/todel")],
            &["report-status"],
            &[],
            &[],
        );
        let res = do_push(&addr, "push_del_order", &body).await;
        assert_eq!(res.status, 200);
        let (_, results) = parse_report(&res.body);
        assert_eq!(results, vec!["ng refs/heads/todel failed to delete".to_string()]);
        // 核心断言：loose ref 未被「失败」的删除移除（packed-refs 此时是
        // 目录，git rev-parse 不可用，直读文件内容断言）
        assert!(bare.join("refs/heads/todel").is_file(), "loose ref must survive");
        assert_eq!(
            std::fs::read_to_string(bare.join("refs/heads/todel")).unwrap().trim(),
            main
        );
        // 还原盘面
        std::fs::remove_dir(&packed_path).unwrap();
        if let Some(text) = saved {
            std::fs::write(&packed_path, text).unwrap();
        }
        git_fsck(&bare);
    }

    /// S11：隔离区——被拒 push（连通性缺对象）的孤儿包不入 objects/pack、
    /// 隔离目录无残留；成功 push 的 pack 正常迁入（计数 +1）。
    #[tokio::test]
    async fn receive_pack_quarantine_no_orphan_pack() {
        let addr = server_addr().await;
        let bare = make_bare_repo_from_demo("push_quarantine");
        let src = make_source_repo("push_quarantine_src");
        std::fs::write(src.join("quarantine.txt"), b"quarantine me\n").unwrap();
        run_git(&src, &["add", "."]);
        run_git(
            &src,
            &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "quarantine"],
        );
        let new = git_rev_parse(&src, "HEAD").unwrap();
        // 只打包 commit 对象（缺 tree/blob）→ 连通性失败
        let pack = pack_objects(&src, std::slice::from_ref(&new));
        let before = count_pack_files(&bare);
        let body = push_body(
            &[(ZERO, new.as_str(), "refs/heads/quarantined")],
            &["report-status"],
            &[],
            &pack,
        );
        let res = do_push(&addr, "push_quarantine", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(results, vec!["ng refs/heads/quarantined missing necessary objects".to_string()]);
        assert_eq!(
            count_pack_files(&bare),
            before,
            "rejected push must leave no orphan pack in objects/pack"
        );
        assert!(
            quarantine_dirs(&bare).is_empty(),
            "quarantine dir must be cleaned up: {:?}",
            quarantine_dirs(&bare)
        );
        assert!(git_rev_parse(&bare, "refs/heads/quarantined").is_none());
        // 成功路径：非空增量包索引后迁入主 pack 目录（空包 gix 不落文件，
        // 计数不变，证明不了迁移）
        let main = git_rev_parse(&bare, "refs/heads/main").unwrap();
        let okpack = pack_delta(&src, &new, &main);
        assert!(!okpack.is_empty());
        let body = push_body(
            &[(ZERO, new.as_str(), "refs/heads/migrated")],
            &["report-status"],
            &[],
            &okpack,
        );
        let res = do_push(&addr, "push_quarantine", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(results, vec!["ok refs/heads/migrated".to_string()]);
        assert_eq!(git_rev_parse(&bare, "refs/heads/migrated").unwrap(), new);
        assert_eq!(
            count_pack_files(&bare),
            before + 1,
            "accepted pack must migrate into objects/pack"
        );
        assert!(quarantine_dirs(&bare).is_empty());
        git_fsck(&bare);
    }

    /// S10：服务端浅仓 graft——push 基于 shallow 边界的后续历史放行
    ///（边界 commit 不再要求父对象）；非边界的缺失祖先仍被强制要求
    ///（graft 只切声明的边界）。
    #[tokio::test]
    async fn receive_pack_shallow_graft_push_on_top() {
        let addr = server_addr().await;
        let base = FIXTURE.get().unwrap().parent().unwrap().to_path_buf();
        let src = make_source_repo("push_shallow_src");
        let c2 = git_rev_parse(&src, "HEAD").unwrap();
        // 服务端裸仓只含 c2 一代（此刻 src 的 tip 就是 c2）：depth-1 fetch
        // 写 shallow 边界
        let bare = base.join("push_shallow.git");
        let _ = std::fs::remove_dir_all(&bare);
        run_git(&base, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
        run_git(
            &bare,
            &["fetch", "--depth=1", src.to_str().unwrap(), "main"],
        );
        run_git(&bare, &["update-ref", "refs/heads/main", &c2]);
        let shallow_text = std::fs::read_to_string(bare.join("shallow")).unwrap();
        assert!(
            shallow_text.lines().any(|l| l.trim() == c2),
            "shallow boundary must be c2: {shallow_text}"
        );
        // c3（基于 c2，在 fetch 之后创建）
        std::fs::write(src.join("third.txt"), b"third file\n").unwrap();
        run_git(&src, &["add", "."]);
        run_git(&src, &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "c3"]);
        let c3 = git_rev_parse(&src, "HEAD").unwrap();
        // push c3：边界截断父链 → ok（修复点：旧行为会走 c2 的父对象 → 误拒）
        let pack = pack_delta(&src, &c3, &c2);
        assert!(!pack.is_empty());
        let body = push_body(
            &[(c2.as_str(), c3.as_str(), "refs/heads/main")],
            &["report-status"],
            &[],
            &pack,
        );
        let res = do_push(&addr, "push_shallow", &body).await;
        let (unpack, results) = parse_report(&res.body);
        assert_eq!(unpack.as_deref(), Some("ok"));
        assert_eq!(results, vec!["ok refs/heads/main".to_string()]);
        assert_eq!(git_rev_parse(&bare, "refs/heads/main").unwrap(), c3);
        git_fsck(&bare);
        // 反向：基于缺失祖先（c1，未声明为边界）的新提交必须被拒——
        // graft 只切 shallow 声明的边界，不豁免其他缺失对象
        run_git(&src, &["checkout", "--detach", "HEAD~2"]);
        std::fs::write(src.join("deep.txt"), b"deep history\n").unwrap();
        run_git(&src, &["add", "."]);
        run_git(&src, &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "c5-on-c1"]);
        let c5 = git_rev_parse(&src, "HEAD").unwrap();
        let pack = pack_objects(&src, std::slice::from_ref(&c5));
        let body = push_body(
            &[(ZERO, c5.as_str(), "refs/heads/deep")],
            &["report-status"],
            &[],
            &pack,
        );
        let res = do_push(&addr, "push_shallow", &body).await;
        let (_, results) = parse_report(&res.body);
        assert_eq!(
            results,
            vec!["ng refs/heads/deep missing necessary objects".to_string()],
            "missing non-boundary ancestor must stay rejected"
        );
        assert!(git_rev_parse(&bare, "refs/heads/deep").is_none());
        git_fsck(&bare);
    }

    /// S15：receive-pack POST 的 Content-Type 必须精确为
    /// application/x-git-receive-pack-request，否则 403。
    #[tokio::test]
    async fn receive_pack_bad_content_type_403() {
        let addr = server_addr().await;
        let raw = format!(
            "POST /alice/demo.git/git-receive-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let res = http_request(&addr, raw).await.unwrap();
        assert_eq!(res.status, 403, "non-protocol content-type must be rejected");
        // 正确 Content-Type 不受影响（协议应答而非 403）
        let body = push_body(
            &[(ZERO, ZERO, "refs/heads/ct_probe")],
            &[],
            &[],
            &[],
        );
        let res = do_push(&addr, "demo", &body).await;
        assert_eq!(res.status, 200);
    }
}

// ---------------------------------------------------------------------------
// fetch 面修复配套测试（upload-pack 侧 F1-F15）
// ---------------------------------------------------------------------------

/// F2 fixture：真浅裸仓——init --bare + `fetch --depth=2 file://…`（file://
/// 强制走 pack 协议，本地路径 clone 会忽略 --depth）→ 服务端 shallow 文件
/// 真实存在、边界 commit 的父对象真缺位。返回（裸仓, main tip, 边界 mid,
/// 缺位的根提交 oid）。
fn build_real_shallow_repo(name: &str) -> (PathBuf, String, String, String) {
    let base = fixture_base();
    let src = make_source_repo(&format!("{name}_src"));
    std::fs::write(src.join("third.txt"), b"third file\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-m", "third"],
    );
    let main = git_rev_parse(&src, "refs/heads/main").unwrap();
    let mid = git_rev_parse(&src, "refs/heads/main~").unwrap();
    let root = git_rev_parse(&src, "refs/heads/main~~").unwrap();
    let bare = base.join(format!("{name}.git"));
    let _ = std::fs::remove_dir_all(&bare);
    run_git(&base, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    run_git(
        &bare,
        &[
            "fetch",
            "--depth=2",
            "--quiet",
            &format!("file://{}", src.display()),
            "+refs/heads/main:refs/heads/main",
        ],
    );
    assert!(
        bare.join("shallow").is_file(),
        "fetch --depth must materialize the server-side shallow graft"
    );
    (bare, main, mid, root)
}

/// F2：服务端浅仓 + deepen-since——wants 收敛 BFS 在浅边界（父对象缺位的
/// graft commit）必须截断、不展开缺失父链（修复前 odb.find 父对象失败
/// 500），出包成功且浅边界恰为 graft commit。
#[tokio::test]
async fn deepen_since_on_server_shallow() {
    let addr = server_addr().await;
    let (_bare, main, mid, root) = build_real_shallow_repo("realsh_since");
    let body = upload_request(
        &main,
        " ofs-delta no-progress shallow deepen-since",
        &["deepen-since 1"],
    );
    let res = post_upload(&addr, "realsh_since", &body).await;
    assert_eq!(res.status, 200, "server shallow boundary must not 500");
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![mid.clone()], "grafted boundary is the shallow line");
    assert!(unshallow.is_empty());
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_realsh_since");
    assert!(lines.iter().any(|l| l.starts_with(&main)));
    assert!(lines.iter().any(|l| l.starts_with(&mid)));
    assert!(
        !lines.iter().any(|l| l.starts_with(&root)),
        "graft cuts the pack below the boundary: {lines:?}"
    );
}

/// F2：服务端浅仓 + deepen-not——排除闭包 BFS 在浅边界截断（修复前展开
/// 缺失父链 500）；wants 侧边界 = main tip（其父是被排除的 graft）。
#[tokio::test]
async fn deepen_not_on_server_shallow() {
    let addr = server_addr().await;
    let (bare, main, mid, root) = build_real_shallow_repo("realsh_not");
    // topic 指向浅边界：deepen-not 排除闭包在 graft 截断。
    run_git(&bare, &["update-ref", "refs/heads/topic", mid.as_str()]);
    let body = upload_request(
        &main,
        " ofs-delta no-progress shallow deepen-not",
        &["deepen-not refs/heads/topic"],
    );
    let res = post_upload(&addr, "realsh_not", &body).await;
    assert_eq!(res.status, 200, "server shallow boundary must not 500");
    let (shallow, unshallow, pack) = shallow_response_of(&res);
    assert_eq!(shallow, vec![main.clone()], "main tip becomes the boundary");
    assert!(unshallow.is_empty());
    let lines = pack_object_lines_lenient(&fixture_base(), &pack, "verify_realsh_not");
    assert!(lines.iter().any(|l| l.starts_with(&main)));
    assert!(
        !lines.iter().any(|l| l.starts_with(&mid)),
        "excluded graft commit not packed: {lines:?}"
    );
    assert!(!lines.iter().any(|l| l.starts_with(&root)));
}

/// F3：v0 单 ack 协商语义（stateless 多回合，每回合独立判定）：
/// 无效 have 回合 → 裸 NAK；公共 have 回合 → 裸 ACK 行；done 回合 →
/// ACK 前缀（本轮公共点）+ pack。
#[tokio::test]
async fn single_ack_negotiation_rounds() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("single_ack");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();
    let unknown = "2".repeat(40);

    // 回合 1：have 是服务端没有的对象 → 裸 NAK。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {unknown}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "single_ack", &body).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        decode_chunked(&res.body),
        b"0008NAK\n".to_vec(),
        "no common point in the round: NAK"
    );

    // 回合 2：公共 have（服务端已有的历史提交）→ 裸 ACK 行。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "single_ack", &body).await;
    let expected = pkt_line(format!("ACK {parent}\n").as_bytes());
    assert_eq!(
        decode_chunked(&res.body),
        expected,
        "common have ACKs as a bare line"
    );

    // done 回合：单 ack 模式不发任何 ACK/NAK 前缀——plain-ACK 后客户端
    // flushes=multi_ack=0，ack 循环整体跳过、应答直入 sideband demux，
    // 应答首字节必须就是 pack（对齐真 git：done + 公共点 + 单 ack 档不回
    // ACK 行；前缀行会被当 band 码炸成 "bad band"）。
    let mut body = Vec::new();
    body.extend(pkt_line(format!("want {head}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend(pkt_line(b"done"));
    let res = post_upload(&addr, "single_ack", &body).await;
    let payload = decode_chunked(&res.body);
    assert!(
        payload.starts_with(b"PACK"),
        "done round in single-ack mode streams the pack with no ack prefix"
    );
}

/// F3：multi_ack_detailed 协商档——真 git 服务端恒广告 `multi_ack_detailed
/// multi_ack`，客户端因此走详尽协商路径：回合内每个公共点回 `ACK <oid>
/// common`、收尾恒 NAK；done 回合回裸 `ACK <oid>`（由客户端
/// `while (flushes || multi_ack)` 循环消费），pack 随后直入 sideband
/// demux。这条路径是真客户端增量 fetch 的实际通路。
#[tokio::test]
async fn multi_ack_detailed_negotiation_rounds() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("multi_ack");
    let head = git_rev_parse(&bare, "HEAD").unwrap();
    let parent = git_rev_parse(&bare, "HEAD~").unwrap();

    // 回合 1：两个公共 have → 两条 ACK common + 收尾 NAK（multi_ack 模式
    // 收尾恒 NAK，对齐 `have_obj.nr == 0 || multi_ack` 口径）。
    let mut body = Vec::new();
    body.extend(pkt_line(
        format!("want {head} multi_ack_detailed multi_ack\n").as_bytes(),
    ));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {head}\n").as_bytes()));
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend_from_slice(b"0000");
    let res = post_upload(&addr, "multi_ack", &body).await;
    assert_eq!(res.status, 200);
    let mut expected = pkt_line(format!("ACK {head} common\n").as_bytes());
    expected.extend(pkt_line(format!("ACK {parent} common\n").as_bytes()));
    expected.extend_from_slice(b"0008NAK\n");
    assert_eq!(
        decode_chunked(&res.body),
        expected,
        "detailed round ACKs every common point then NAKs"
    );

    // done 回合：裸 ACK 前缀（协商循环消费）+ pack。
    let mut body = Vec::new();
    body.extend(pkt_line(
        format!("want {head} multi_ack_detailed multi_ack\n").as_bytes(),
    ));
    body.extend_from_slice(b"0000");
    body.extend(pkt_line(format!("have {parent}\n").as_bytes()));
    body.extend(pkt_line(b"done"));
    let res = post_upload(&addr, "multi_ack", &body).await;
    let payload = decode_chunked(&res.body);
    let expected = pkt_line(format!("ACK {parent}\n").as_bytes());
    assert!(
        payload.starts_with(&expected),
        "done round ACKs the round's last common point"
    );
    assert_eq!(
        &payload[expected.len()..expected.len() + 4],
        b"PACK",
        "pack follows the ACK"
    );
}

/// F13：v2 超长参数行回显截断——ERR pkt 恒在单帧上限内，截断处以 ...
/// 收尾（修复前 65531 字节参数行的回显产出 5 位 hex 畸形帧）。
#[tokio::test]
async fn v2_unexpected_line_echo_truncated() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let long_arg = format!("bogus-{}", "x".repeat(4096));
    let res = post_v2_command(
        &addr,
        "demo",
        &v2_command_body("fetch", &[], &[&format!("want {head}"), &long_arg]),
    )
    .await;
    let err = err_line(&res);
    assert!(
        err.starts_with("ERR unexpected line: 'bogus-"),
        "echo preserved at the head: {err}"
    );
    assert!(err.ends_with("..."), "truncation marked with ellipsis: {err}");
    assert!(err.len() < 200, "echo truncated to a safe length: {}", err.len());
}

/// F5：want 直指 tree → 整棵子树 + blob 展开（对齐 git rev-list --objects
/// 的 tree 语义）：子树内嵌套 tree 与 blob 全部入包，子树外对象与根树
/// 不入包。
#[tokio::test]
async fn want_tree_expands_subtree() {
    let addr = server_addr().await;
    let base = fixture_base();
    let src = make_source_repo("want_tree_src");
    std::fs::create_dir_all(src.join("sub/deep")).unwrap();
    std::fs::write(src.join("sub/a.txt"), b"sub a\n").unwrap();
    std::fs::write(src.join("sub/deep/b.txt"), b"deep b\n").unwrap();
    std::fs::write(src.join("top.txt"), b"top\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-q", "-m", "subtree"],
    );
    let subtree = git_rev_parse(&src, "HEAD:sub").unwrap();
    let deep_tree = git_rev_parse(&src, "HEAD:sub/deep").unwrap();
    let blob_a = git_rev_parse(&src, "HEAD:sub/a.txt").unwrap();
    let blob_b = git_rev_parse(&src, "HEAD:sub/deep/b.txt").unwrap();
    let top_blob = git_rev_parse(&src, "HEAD:top.txt").unwrap();
    let root_tree = git_rev_parse(&src, "HEAD^{tree}").unwrap();
    let bare = base.join("want_tree.git");
    let _ = std::fs::remove_dir_all(&bare);
    run_git(
        &base,
        &["clone", "--bare", "--quiet", src.to_str().unwrap(), bare.to_str().unwrap()],
    );

    let body = upload_request(&subtree, " ofs-delta no-progress", &[]);
    let res = post_upload(&addr, "want_tree", &body).await;
    assert_eq!(res.status, 200);
    let pack = bare_pack_of(&res);
    let lines = pack_object_lines(&fixture_base(), &pack, "verify_want_tree");
    for oid in [&subtree, &deep_tree, &blob_a, &blob_b] {
        assert!(
            lines.iter().any(|l| l.starts_with(oid)),
            "subtree member {oid} must be packed: {lines:?}"
        );
    }
    assert!(
        !lines.iter().any(|l| l.starts_with(&top_blob)),
        "blob outside the wanted subtree excluded: {lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with(&root_tree)),
        "root tree excluded: {lines:?}"
    );
    assert_eq!(
        pack_num_objects(&pack),
        4,
        "exactly subtree + deep tree + 2 blobs: {lines:?}"
    );
}

/// F6：客户端请求 side-band（1000 字节小帧档，服务端未广告但请求被尊重
/// 而非静默丢弃裸流）：band 1 帧数据 ≤1000 字节，重组结果与裸路径逐字节
/// 等价。
#[tokio::test]
async fn upload_pack_sideband_small_frames() {
    let addr = server_addr().await;
    let (bare, _big, _small) = build_big_blob_repo("sideband_small");
    let head = git_rev_parse(&bare, "HEAD").unwrap();

    // 对照组：裸流。
    let plain = upload_pack(&addr, "sideband_small", &head, " ofs-delta no-progress").await;
    let bare_pack = bare_pack_of(&plain);

    // 小帧档组：4KB blob 迫使多帧，帧数据恒 ≤1000 字节。
    let res = upload_pack(
        &addr,
        "sideband_small",
        &head,
        " ofs-delta no-progress side-band",
    )
    .await;
    assert_eq!(res.status, 200);
    let payload = decode_chunked(&res.body);
    let pkts = raw_pkts(&payload).unwrap();
    let first = pkts.first().copied().flatten().expect("NAK first");
    assert_eq!(first, b"NAK\n".as_slice());
    let mut pack = Vec::new();
    let mut frames = 0usize;
    for frame in pkts[1..].iter().flatten() {
        assert_eq!(frame[0], 1, "band 1 only");
        assert!(
            frame.len() <= 1001,
            "side-band (1000B tier) frame data bound: {}",
            frame.len() - 1
        );
        pack.extend_from_slice(&frame[1..]);
        frames += 1;
    }
    assert!(matches!(pkts.last(), Some(None)), "must end with flush pkt");
    assert!(frames > 1, "4KB blob must force multiple small frames: {frames}");
    assert_eq!(pack, bare_pack, "reassembly equals the bare-path pack");
}

/// F7：deepen-not 候选集含非相邻重复 oid（refs/topic 与 refs/tags/topic
/// 同指 mid、中间夹 refs/heads/topic=main）——全量去重后剩两个不同 oid，
/// 仍按歧义拒绝。
#[tokio::test]
async fn deepen_not_non_adjacent_duplicates() {
    let addr = server_addr().await;
    let (bare, main, mid) = build_branchy_repo("deepen_not_dup");
    run_git(&bare, &["update-ref", "refs/topic", mid.as_str()]);
    run_git(&bare, &["update-ref", "refs/heads/topic", main.as_str()]);
    run_git(&bare, &["update-ref", "refs/tags/topic", mid.as_str()]);
    let body = upload_request(
        &main,
        " ofs-delta no-progress shallow deepen-not",
        &["deepen-not topic"],
    );
    let res = post_upload(&addr, "deepen_not_dup", &body).await;
    let err = err_line(&res);
    assert!(err.contains("ambiguous deepen-not: topic"), "{err}");
}

/// F8：悬挂 annotated tag（目标 commit 不存在）→ peel 失败降级：广告
/// 200、该 ref 照常通告且无 ^{} 条目、其余 ref 完整；v2 ls-refs peel 同
/// 面降级（修复前任一 ref peel 失败整体 500）。
#[tokio::test]
async fn dangling_tag_peel_degrades() {
    let addr = server_addr().await;
    let bare = make_bare_repo_from_demo("dangling_tag");
    let tag_file = bare.join("vbad.tag");
    std::fs::write(
        &tag_file,
        "object 1111111111111111111111111111111111111111\ntype commit\ntag vbad\ntagger t <t@t.t> 1700000000 +0000\n\ndangling target\n",
    )
    .unwrap();
    let tag_oid = git_out(&bare, &["hash-object", "-w", "-t", "tag", tag_file.to_str().unwrap()]);
    let _ = std::fs::remove_file(&tag_file);
    run_git(&bare, &["update-ref", "refs/tags/vbad", tag_oid.as_str()]);

    let res = upload_refs(&addr, "dangling_tag").await;
    assert_eq!(res.status, 200, "peel failure must not fail the advertisement");
    let lines = pkt_lines(&res.body);
    assert!(lines.iter().flatten().any(|l| l.ends_with(" refs/tags/vbad")));
    assert!(
        !lines.iter().flatten().any(|l| l.ends_with(" refs/tags/vbad^{}")),
        "dangling tag must not produce a peel entry"
    );
    assert!(
        lines.iter().flatten().any(|l| l.ends_with(" refs/tags/v1.0^{}")),
        "healthy annotated tag keeps its peel entry"
    );

    let res = post_v2_command(
        &addr,
        "dangling_tag",
        &v2_command_body("ls-refs", &[], &["peel"]),
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(
        pkt_lines(&res.body).iter().flatten().any(|l| l.ends_with(" refs/tags/vbad")),
        "dangling tag still advertised via ls-refs"
    );
}

/// F1+F14：upload-pack POST 入口——Content-Type 严格校验（缺失/不匹配
/// 403，GET 广告不受影响）；gzip 请求体解码（压缩合法请求正常出包、
/// identity 原样、压缩炸弹 400）。
async fn post_upload_ct(
    addr: &str,
    repo: &str,
    body: &[u8],
    ct: Option<&str>,
    enc: Option<&str>,
) -> RawResponse {
    let ct_line = ct.map(|c| format!("Content-Type: {c}\r\n")).unwrap_or_default();
    let enc_line = enc.map(|c| format!("Content-Encoding: {c}\r\n")).unwrap_or_default();
    let req = format!(
        "POST /alice/{repo}.git/git-upload-pack HTTP/1.1\r\nHost: t\r\n{AUTH_OK}\r\n{ct_line}{enc_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = req.into_bytes();
    raw.extend_from_slice(body);
    http_request(addr, raw).await.unwrap()
}

fn gzip_compress(data: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write as _;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[tokio::test]
async fn upload_pack_gzip_request_body() {
    let addr = server_addr().await;
    let head = fixture_head_oid();
    let body = upload_request(&head, "", &[]);

    // F14：Content-Type 缺失 / 不匹配 → 403。
    let res = post_upload_ct(&addr, "demo", &body, None, None).await;
    assert_eq!(res.status, 403, "missing Content-Type must 403");
    let res = post_upload_ct(&addr, "demo", &body, Some("text/plain"), None).await;
    assert_eq!(res.status, 403, "wrong Content-Type must 403");

    // F1 happy：gzip 压缩合法请求体 → 正常 NAK + pack。
    let gz = gzip_compress(&body);
    let res = post_upload_ct(
        &addr,
        "demo",
        &gz,
        Some("application/x-git-upload-pack-request"),
        Some("gzip"),
    )
    .await;
    assert_eq!(res.status, 200, "gzip body must decode: {}", res.status);
    let payload = decode_chunked(&res.body);
    assert!(payload.starts_with(b"0008NAK\n"), "gzip round-trip opens with NAK");
    assert_eq!(&payload[8..12], b"PACK", "gzip round-trip yields a pack");

    // identity：不解码原样。
    let res = post_upload_ct(
        &addr,
        "demo",
        &body,
        Some("application/x-git-upload-pack-request"),
        Some("identity"),
    )
    .await;
    assert_eq!(res.status, 200, "identity body passes through");
    assert!(decode_chunked(&res.body).starts_with(b"0008NAK\n"));

    // 压缩炸弹：解压产物超上限 → 400（不无限解压）。
    let bomb = gzip_compress(&vec![0u8; 101 * 1024 * 1024]);
    let res = post_upload_ct(
        &addr,
        "demo",
        &bomb,
        Some("application/x-git-upload-pack-request"),
        Some("gzip"),
    )
    .await;
    assert_eq!(res.status, 400, "decompression bomb must 400");
}

/// F15：真 git 增量 fetch 触发 gzip 请求路径（默认测试集）：24 分支多提
/// 交仓使克隆与增量协商的 want/have 体超过 1024 字节（真 git 客户端对
/// 超过 1024 字节的 body 恒发 Content-Encoding: gzip），v0 与 v2 各 fetch
/// 一轮断言成功 + origin/main 对齐 + fsck 干净。git 不可用时跳过。
#[tokio::test]
async fn git_real_incremental_fetch_gzip() {
    if std::process::Command::new("git").arg("--version").output().is_err() {
        eprintln!("git binary unavailable; skipping incremental gzip fetch e2e");
        return;
    }
    let addr = server_addr().await;
    let base = fixture_base();
    let src = make_source_repo("gzip_fetch_src");
    for b in 0..24 {
        let branch = format!("b{b}");
        run_git(&src, &["checkout", "-q", "-b", &branch, "main"]);
        std::fs::write(src.join(format!("f_{branch}.txt")), format!("{branch}\n")).unwrap();
        run_git(&src, &["add", "."]);
        run_git(
            &src,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.t",
                "commit",
                "-q",
                "-m",
                &branch,
            ],
        );
        run_git(&src, &["checkout", "-q", "main"]);
    }
    let bare = base.join("gzip_fetch.git");
    let _ = std::fs::remove_dir_all(&bare);
    run_git(
        &base,
        &["clone", "--bare", "--quiet", src.to_str().unwrap(), bare.to_str().unwrap()],
    );

    let url = format!("http://alice:secret@{addr}/alice/gzip_fetch.git");
    let client = base.join("gzip_fetch_client");
    let _ = std::fs::remove_dir_all(&client);
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "protocol.version=0",
            "clone",
            "--quiet",
            &url,
            client.to_str().unwrap(),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "multi-branch clone (gzip request path) must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 服务端推进 main（本地推送）→ 客户端增量 fetch：v0 与 v2 各一轮。
    std::fs::write(src.join("advance.txt"), b"advance\n").unwrap();
    run_git(&src, &["add", "."]);
    run_git(
        &src,
        &["-c", "user.name=t", "-c", "user.email=t@t.t", "commit", "-q", "-m", "advance"],
    );
    run_git(&src, &["push", "--quiet", bare.to_str().unwrap(), "main"]);
    let expected_main = git_rev_parse(&src, "refs/heads/main").unwrap();

    for proto in ["0", "2"] {
        let version = format!("protocol.version={proto}");
        let out = std::process::Command::new("git")
            .args([
                "-c",
                &version,
                "-C",
                client.to_str().unwrap(),
                "fetch",
                "--quiet",
                "origin",
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "incremental fetch (v{proto}, gzip negotiation) must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        git_rev_parse(&client, "origin/main").unwrap(),
        expected_main,
        "fetch must advance origin/main to the pushed tip"
    );
    git_fsck(&client);
}
