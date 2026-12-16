//! Git smart HTTP 服务端面（feature = "git"，todo_git.md 方案 A）。
//!
//! `#[git_clone]` / `#[git_push]` 宏标注（宏名即操作语义，handler 返回
//! `anyhow::Result<GitRepo>`——Ok 放行 / Err 拒绝）+ 协议引擎：
//! info/refs pkt-line 广告、upload-pack 打包流式响应（clone/fetch，含
//! include-tag / side-band-64k / shallow 浅克隆 / filter 部分克隆）与
//! receive-pack push 引擎（收包落盘 + 校验链 + ref 更新 + 状态报告，
//! pre/post-receive 以闭包形式挂在 GitRepo 上）。
//!
//! upload-pack 面支持协议 v0 与 v2（按 `Git-Protocol` 头分流）：v0 为
//! want/have/done 单轮协商 + refs 广告；v2 为命令式（能力广告 + ls-refs +
//! fetch 子命令，分节应答、packfile 节恒 side-band 分帧）。receive-pack
//! （push）在 git 2.43 时代无 v2 形态，恒走 v0——v2 头的 push 客户端见
//! v0 广告自动回退。
//!
//! 对象库与 pack 生成/索引用 gitoxide 底层积木（gix-odb / gix-object /
//! gix-pack count→entry→bytes 三步管线与 Bundle::write_to_directory）；
//! pkt-line 广告层、refs 读取与闭包遍历手写（协议面薄，且闭包终止条件
//! 需要自控）。
//!
//! 协议依据：gitprotocol-http / gitprotocol-pack / gitprotocol-v2 /
//! gitprotocol-capabilities（git 2.43 man 文档）+ git 2.43 upload-pack.c /
//! serve.c / ls-refs.c / shallow.c / list-objects-filter*.c 源码语义。
//! v2 广告与分节形态对齐 remote-curl.c check_smart_http 的分流要求
//! （首 pkt 必须是 `version 2`，无 `# service` 行）。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use gix_hash::ObjectId;
use gix_pack::{Find as _, FindExt as _};
use tokio::sync::mpsc;

use crate::{HttpRequest, HttpResponse, HttpResponseBody, HttpMethod};

/// 服务端能力集（广告即承诺）：`include-tag`（peel 目标被打包的 annotated
/// tag 整链随包补送）、`side-band-64k`（upload-pack 应答按 band 分帧，见
/// [`PackSink`]）、`shallow`/`deepen-since`/`deepen-not`/`deepen-relative`
/// （浅克隆，见 P2b 遍历与 shallow-update 段）、`filter`（部分克隆，见
/// [`FilterExec`]）、`allow-reachable-sha1-in-want`（非 tip want 校验放宽
/// 到「存在且从广告 refs 可达」——部分克隆 checkout 的 lazy fetch 依赖它：
/// v0 客户端默认拒绝非 tip want，见到此能力才放行请求）、`agent`
/// （协议惯例的服务端版本串）、`multi_ack_detailed`/`multi_ack`（详尽/
/// 遗留协商档：真 git 服务端恒广告二者，客户端由此走 multi_ack 路径——
/// done 回合的 ACK 由客户端 `while (flushes || multi_ack)` 循环消费；若
/// 不广告，客户端被迫单 ack 模式，plain-ACK 后其 ack 循环整体跳过、应答
/// 直入 sideband demux，done 回合的 NAK 前缀会被当 band 码炸成
/// "bad band"——分档应答语义见 [`serve_upload_pack`]）；不广告
/// `side-band`（1000 字节小帧档，违约客户端请求仍按其请求档分帧应答，
/// 见 [`PackSink`]）。
/// v0 形态（receive-pack 广告与 v2 头之外的 upload-pack 请求）沿用：v2 头
/// 的 push 客户端见 v0 广告自动回退。
const SERVER_CAPS: &str = concat!(
    "multi_ack_detailed multi_ack ofs-delta no-progress include-tag side-band-64k allow-reachable-sha1-in-want shallow filter deepen-since deepen-not deepen-relative agent=potato/",
    env!("CARGO_PKG_VERSION")
);

/// side-band-64k 单帧数据上限。git 的 `LARGE_PACKET_MAX = 65520` 是整条
/// pkt-line 含 4 字节长度前缀的上限，扣掉前缀与 1 字节 band 码即 65515
/// （对齐 git `send_sideband` 的 `packet_max - 5` 切片；能力文档"65519
/// 字节数据"的表述未计前缀，按前者执行才不超真 git 客户端的读包上限）。
const SIDEBAND_CHUNK: usize = 65515;

/// side-band（1000 字节小帧档）单帧数据上限（git 小帧档协议口径：每帧
/// 数据 ≤ 1000 字节）。未广告但客户端请求时按此档分帧应答（见
/// [`PackSink`]），不主动广告。
const SIDEBAND_CHUNK_SMALL: usize = 1000;

/// 广告 / 应答通用头：git 客户端强制 `Cache-Control: no-cache`，
/// `Expires`/`Pragma` 与官方 http-backend 同款（防中间缓存）。
fn add_git_cache_headers(res: &mut HttpResponse) {
    res.add_header("Cache-Control".into(), "no-cache".into());
    res.add_header(
        "Expires".into(),
        "Fri, 01 Jan 1980 00:00:00 GMT".into(),
    );
    res.add_header("Pragma".into(), "no-cache".into());
}

// ---------------------------------------------------------------------------
// GitRepo：handler 返回的仓库句柄
// ---------------------------------------------------------------------------

/// git 仓库句柄（`#[git_clone]` / `#[git_push]` handler 返回值）。
///
/// `GitRepo::open(path)` 打开裸仓目录（或工作树 `.git` 目录）的 loose+pack
/// 对象库；打不开当场报错（`?` 上抛即按拒绝处理）。它只是已鉴权的仓句柄，
/// 不含协议状态——clone 与 push 返回同一类型，读/写授权差异完全由各自
/// handler 决定。
pub struct GitRepo {
    odb: gix_odb::Handle,
    git_dir: PathBuf,
    pre_receive: Option<PreReceiveHook>,
    post_receive: Option<PostReceiveHook>,
}

/// 一条 ref 更新命令（receive-pack 请求体解析产物，钩子闭包的入参）。
#[derive(Clone, Debug)]
pub struct PushCommand {
    /// 客户端认为的当前值（zero-id = 建 ref）。
    pub old_oid: ObjectId,
    /// 更新目标值（zero-id = 删 ref）。
    pub new_oid: ObjectId,
    pub refname: String,
}

impl PushCommand {
    /// 建 ref（old 为 zero-id）。
    pub fn is_create(&self) -> bool {
        self.old_oid.is_null()
    }

    /// 删 ref（new 为 zero-id）。
    pub fn is_delete(&self) -> bool {
        self.new_oid.is_null()
    }
}

/// pre-receive 钩子：push 全批预检，一次收到仓库句柄、全部 ref 命令与
/// push-options；返回 Err 即整批拒绝（对齐 git pre-receive 非零退出）。
pub type PreReceiveHook =
    Box<dyn Fn(&GitRepo, &[PushCommand], &[String]) -> anyhow::Result<()> + Send + Sync>;

/// post-receive 钩子：refs 更新落盘后调用；返回 Err 只记日志、不影响
/// 已生效的更新（对齐 git post-receive 退出码被忽略）。
pub type PostReceiveHook =
    Box<dyn Fn(&GitRepo, &[PushCommand], &[String]) -> anyhow::Result<()> + Send + Sync>;

impl GitRepo {
    /// 打开仓库目录（裸仓根或工作树下的 `.git`）。目录须含 `objects/`
    /// 子目录，否则报错。
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let git_dir = path.into();
        if !git_dir.is_dir() {
            anyhow::bail!("git repository directory not found: {}", git_dir.display());
        }
        // pack 管线在 spawn_blocking 线程池并发 find，必须防止运行中
        // pack 被卸载（gix-odb handle 纪律，否则 find 直接 panic）
        let mut odb = gix_odb::at(git_dir.join("objects"), gix_hash::Kind::Sha1)?;
        odb.prevent_pack_unload();
        Ok(Self {
            odb,
            git_dir,
            pre_receive: None,
            post_receive: None,
        })
    }

    /// 挂 pre-receive 钩子（builder 式：handler 返回 GitRepo 前挂上，
    /// clone 侧不消费钩子字段）。
    pub fn pre_receive(
        mut self,
        hook: impl Fn(&GitRepo, &[PushCommand], &[String]) -> anyhow::Result<()>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.pre_receive = Some(Box::new(hook));
        self
    }

    /// 挂 post-receive 钩子。
    pub fn post_receive(
        mut self,
        hook: impl Fn(&GitRepo, &[PushCommand], &[String]) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.post_receive = Some(Box::new(hook));
        self
    }
}

// ---------------------------------------------------------------------------
// 写面互斥与临时文件命名（receive-pack ref 写入的并发安全基建）
// ---------------------------------------------------------------------------

/// per-repo 写锁表：key 为 git_dir 的 canonical 形态（失败回落原路径），
/// value 为该仓的互斥锁。push 的「pre-receive → CAS → apply → 回滚」整段
/// 持锁，消除「读 ref 现值 → 落盘」窗口的 TOCTOU（并发 push 同 ref 由
/// 串行化保证恰一胜一败）；读路径（广告 refs）不加锁，靠原子写保证读者
/// 只见新旧之一。
static REPO_WRITE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn repo_write_lock(git_dir: &Path) -> Arc<Mutex<()>> {
    let key = git_dir.canonicalize().unwrap_or_else(|_| git_dir.to_path_buf());
    let mut map = REPO_WRITE_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(key).or_default().clone()
}

/// 临时文件唯一后缀：进程内原子计数 + pid，防同进程并发互相踩名与
/// 崩溃残留同名文件（write_loose_ref / rewrite_packed_refs / 隔离区共用）。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_suffix() -> String {
    format!(
        "potato-tmp-{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

// ---------------------------------------------------------------------------
// refs 读取（loose + packed-refs + HEAD，手写——避免再拉 gix-ref）
// ---------------------------------------------------------------------------

/// 一条引用的广告条目：refname、指向 oid、annotated tag 的 peel 对象
/// （`<ref>^{}` 行，仅 annotated tag 时 Some）。
struct RefAdvert {
    name: String,
    oid: ObjectId,
    peeled: Option<ObjectId>,
}

struct RefsSnapshot {
    head: Option<ObjectId>,
    refs: Vec<RefAdvert>,
}

/// 读取 loose + packed-refs 合并后的 ref 表（loose 同名覆盖 packed；
/// 不含 HEAD）。upload/receive 两个广告面与 CAS 校验共用。
fn read_ref_map(git_dir: &Path) -> anyhow::Result<HashMap<String, ObjectId>> {
    let mut map: HashMap<String, ObjectId> = HashMap::new();
    // packed-refs 先入（loose refs 同名覆盖）。格式：`<sha> <refname>`，
    // `^<sha>` 为上一条的 peeled 行（此处跳过，peel 统一由对象库解），
    // `#` 注释跳过。
    match std::fs::read_to_string(git_dir.join("packed-refs")) {
        Ok(text) => {
            for line in text.lines() {
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if let Ok(id) = ObjectId::from_hex(sha.as_bytes()) {
                        map.insert(name.to_string(), id);
                    }
                }
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("read packed-refs failed: {e}"),
    }
    // loose refs：refs/ 目录递归，文件相对路径即 refname，内容为 40 hex。
    collect_loose_refs(&git_dir.join("refs"), "refs", &mut map)?;
    Ok(map)
}

/// 读单条 ref 当前值：loose 优先，回落 packed-refs。不存在返回 None。
fn read_single_ref(git_dir: &Path, refname: &str) -> anyhow::Result<Option<ObjectId>> {
    match std::fs::read_to_string(git_dir.join(refname)) {
        Ok(text) => ObjectId::from_hex(text.trim().as_bytes())
            .map(Some)
            .map_err(|_| anyhow::anyhow!("corrupt loose ref {refname}")),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(read_ref_map(git_dir)?.get(refname).copied())
        }
        Err(e) => anyhow::bail!("read ref {refname} failed: {e}"),
    }
}

fn read_refs(git_dir: &Path) -> anyhow::Result<RefsSnapshot> {
    let map = read_ref_map(git_dir)?;
    let mut refs: Vec<RefAdvert> = map
        .into_iter()
        .map(|(name, oid)| RefAdvert {
            name,
            oid,
            peeled: None,
        })
        .collect();
    // C locale 字节序排序（协议要求按 refname 排序）。
    refs.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    // annotated tag peel：`<ref>^{}` 条目紧跟其 tag 条目。
    let odb = {
        // peel 需要对象库；借一次独立 open（refs 读取不走 GitRepo 句柄，
        // 广告构建时 GitRepo 已在手，这里从 git_dir 重建成本可忽略——
        // 仅在每次广告构建时执行一次）。
        gix_odb::at(git_dir.join("objects"), gix_hash::Kind::Sha1)?
    };
    let mut buf = Vec::new();
    for advert in refs.iter_mut() {
        // git 语义：peel 失败（悬挂 tag 目标、>16 层 tag 链等）只丢
        // `^{}`/`peeled:` 属性，ref 本身照常通告——降级为 peeled: None
        // 并告警，不炸整个广告（v0/v2/ls-refs 三面共用本读取面）。
        match peel_to_non_tag(&odb, advert.oid, &mut buf) {
            Ok(peeled) if peeled != advert.oid => advert.peeled = Some(peeled),
            Ok(_) => {}
            Err(e) => {
                eprintln!(
                    "[potato git] peel {} ({}) failed, advertising without peel: {e:#}",
                    advert.name, advert.oid
                );
            }
        }
        buf.clear();
    }

    // HEAD：`ref: <refname>` 形态 resolve 到该 ref 当前 oid；40 hex 为
    // detached HEAD；均不可得（含指向不存在 ref 的空仓）→ None。
    let head = match std::fs::read_to_string(git_dir.join("HEAD")) {
        Ok(text) => {
            let t = text.trim();
            if let Some(refname) = t.strip_prefix("ref: ") {
                refs.iter()
                    .find(|r| r.name == refname.trim())
                    .map(|r| r.oid)
            } else {
                ObjectId::from_hex(t.as_bytes()).ok()
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => anyhow::bail!("read HEAD failed: {e}"),
    };
    Ok(RefsSnapshot { head, refs })
}

fn collect_loose_refs(
    dir: &Path,
    rel: &str,
    map: &mut HashMap<String, ObjectId>,
) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => anyhow::bail!("read refs dir {rel} failed: {e}"),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        // 原子写残留的临时文件（崩溃窗口）不是 ref，跳过
        if entry.file_name().to_string_lossy().contains(".potato-tmp-") {
            continue;
        }
        let child_rel = format!("{rel}/{}", entry.file_name().to_string_lossy());
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_loose_refs(&path, &child_rel, map)?;
        } else if file_type.is_file() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let sha = text.trim();
                if let Ok(id) = ObjectId::from_hex(sha.as_bytes()) {
                    map.insert(child_rel, id);
                }
            }
        }
    }
    Ok(())
}

/// 服务端自身浅边界：`<git_dir>/shallow` 每行一条 commit oid。git 把浅仓
/// 边界作为 graft（该 commit 无父）参与一切遍历；本服务端只读不写
/// （stateless 语义，客户端边界由请求携带、新边界仅写入响应）。
fn read_shallow_file(git_dir: &Path) -> anyhow::Result<Vec<ObjectId>> {
    match std::fs::read_to_string(git_dir.join("shallow")) {
        Ok(text) => {
            let mut oids: Vec<ObjectId> = text
                .lines()
                .filter_map(|line| ObjectId::from_hex(line.trim().as_bytes()).ok())
                .collect();
            oids.sort();
            oids.dedup();
            Ok(oids)
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => anyhow::bail!("read shallow file failed: {e}"),
    }
}

/// 沿 annotated tag 链 peel 到非 tag 对象（tag→tag→commit）。
fn peel_to_non_tag(
    odb: &gix_odb::Handle,
    mut id: ObjectId,
    buf: &mut Vec<u8>,
) -> anyhow::Result<ObjectId> {
    for _ in 0..16 {
        // 深度上限防循环引用
        let (data, _) = odb
            .find(&id, buf)
            .map_err(|e| anyhow::anyhow!("object {id} lookup failed: {e}"))?;
        if data.kind != gix_object::Kind::Tag {
            return Ok(id);
        }
        id = gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
            .target_id()
            .map_err(|e| anyhow::anyhow!("tag {id} decode failed: {e}"))?;
    }
    anyhow::bail!("tag peel chain too deep")
}

// ---------------------------------------------------------------------------
// pkt-line 编解码（手写——4 hex 长度前缀，协议面极薄）
// ---------------------------------------------------------------------------

/// 一条 pkt-line（4 hex 长度前缀 + 数据）。
fn pkt_line(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    out.extend_from_slice(format!("{:04x}", data.len() + 4).as_bytes());
    out.extend_from_slice(data);
    out
}

const PKT_FLUSH: &[u8] = b"0000";

/// v2 分节分隔 pkt（delim-pkt，gitprotocol-v2：分节头之间的分隔符）。
const PKT_DELIM: &[u8] = b"0001";

/// 从 `pos` 起切一条 pkt-line：返回 Ok(None) = flush（`0000`）；数据切片
/// 不含长度前缀；非法长度/截断 bail；命中即推进 `pos`。
fn next_pkt_line<'a>(body: &'a [u8], pos: &mut usize) -> anyhow::Result<Option<&'a [u8]>> {
    if *pos + 4 > body.len() {
        anyhow::bail!("truncated pkt-line length prefix");
    }
    let len = parse_hex4(&body[*pos..*pos + 4])?;
    if len == 0 {
        *pos += 4;
        return Ok(None);
    }
    let len = len as usize;
    if len < 4 || *pos + len > body.len() {
        anyhow::bail!("invalid pkt-line length {len}");
    }
    let out = &body[*pos + 4..*pos + len];
    *pos += len;
    Ok(Some(out))
}

/// pkt-line 流式切分迭代器：逐条产出数据切片（不含长度前缀），flush 记
/// None，长度前缀非法或截断产出 Err 后终止。流式逐条消费避免把整份请求
/// 体物化为条目表（64MB flush 填充体曾放大到 ~256MB 的 Option<&[u8]> 向量）。
struct PktLineIter<'a> {
    body: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for PktLineIter<'a> {
    type Item = anyhow::Result<Option<&'a [u8]>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.body.len() {
            return None;
        }
        Some(next_pkt_line(self.body, &mut self.pos))
    }
}

/// 按 pkt-line 流式逐条迭代请求体（消费方见 [`parse_fetch_arg_lines`]）。
fn iter_pkt_lines(body: &[u8]) -> PktLineIter<'_> {
    PktLineIter { body, pos: 0 }
}

fn parse_hex4(bytes: &[u8]) -> anyhow::Result<u16> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("non-ascii pkt-line length prefix"))?;
    u16::from_str_radix(text, 16).map_err(|_| anyhow::anyhow!("invalid pkt-line length prefix"))
}

// ---------------------------------------------------------------------------
// info/refs 广告
// ---------------------------------------------------------------------------

/// 构建 `GET <repo>/info/refs?service=<service>` 的 pkt-line 广告流。
fn build_advertisement(repo: &GitRepo, service: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(512);
    out.extend(pkt_line(format!("# service={service}\n").as_bytes()));
    out.extend_from_slice(PKT_FLUSH);

    let snap = read_refs(&repo.git_dir)?;
    // symref=HEAD 能力：HEAD 为符号引用且目标存在时挂在首条（HEAD）ref
    // 行的 NUL 后 caps 里（git 同款，值为完整 refname）；detached / unborn
    // HEAD 不加。
    let symref_cap = match resolve_head(&repo.git_dir)? {
        Some(HeadInfo::Symref {
            target,
            oid: Some(_),
        }) => format!(" symref=HEAD:{target}"),
        _ => String::new(),
    };
    // 广告条目：HEAD 首条（能力声明挂第一条 ref 的 NUL 之后），其余按
    // refname 排序，annotated tag 的 peel 条目 `^{}` 紧跟其后。
    let mut entries: Vec<(String, ObjectId)> = Vec::with_capacity(snap.refs.len() + 1);
    if let Some(head) = snap.head {
        entries.push(("HEAD".to_string(), head));
    }
    for advert in &snap.refs {
        entries.push((advert.name.clone(), advert.oid));
        if let Some(peeled) = advert.peeled {
            entries.push((format!("{}^{{}}", advert.name), peeled));
        }
    }
    if entries.is_empty() {
        // 空仓：zero-id + `capabilities^{}` 单行（HEAD unborn，无 symref）。
        let line = format!(
            "{} capabilities^{{}}\x00{}\n",
            "0".repeat(40),
            SERVER_CAPS
        );
        out.extend(pkt_line(line.as_bytes()));
            } else {
                for (i, (name, oid)) in entries.iter().enumerate() {
                    if i == 0 {
                        out.extend(pkt_line(
                            format!("{oid} {name}\x00{SERVER_CAPS}{symref_cap}\n").as_bytes(),
                        ));
                    } else {
                        out.extend(pkt_line(format!("{oid} {name}\n").as_bytes()));
                    }
                }
            }
            // 服务端自身浅边界：refs 之后、收尾 flush 之前补 shallow 行
            //（对齐 git upload-pack 广告尾的 advertise_shallow_grafts，
            // gitprotocol-pack 广告文法 `*shallow flush-pkt`）。
            for oid in read_shallow_file(&repo.git_dir)? {
                out.extend(pkt_line(format!("shallow {oid}\n").as_bytes()));
            }
            out.extend_from_slice(PKT_FLUSH);
            Ok(out)
        }

fn advertisement_response(content_type: &'static str, body: Vec<u8>) -> HttpResponse {
    let mut res = HttpResponse::text("");
    res.body = HttpResponseBody::Data(body);
    res.add_header("Content-Type".into(), content_type.into());
    add_git_cache_headers(&mut res);
    res
}

/// receive-pack 广告：与 upload-pack 同形（`# service` 头 + flush + refs +
/// flush），差异仅在无 HEAD 条目、无 `<ref>^{}` peel 条目且能力集不同
/// （gitprotocol-pack：reference discovery 与 fetch 的差异仅在能力集）。
/// 能力声明挂第一条 ref 的 NUL 后；空仓回 zero-id `capabilities^{}` 单行。
fn build_receive_advertisement(repo: &GitRepo) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(512);
    out.extend(pkt_line(b"# service=git-receive-pack\n"));
    out.extend_from_slice(PKT_FLUSH);

    let map = read_ref_map(&repo.git_dir)?;
    let mut names: Vec<&String> = map.keys().collect();
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    if names.is_empty() {
        out.extend(
            pkt_line(
                format!(
                    "{} capabilities^{{}}\x00{RECEIVE_CAPS}\n",
                    "0".repeat(40)
                )
                .as_bytes(),
            ),
        );
            } else {
                for (i, name) in names.iter().enumerate() {
                    if i == 0 {
                        out.extend(pkt_line(
                            format!("{} {name}\x00{RECEIVE_CAPS}\n", map[*name]).as_bytes(),
                        ));
                    } else {
                        out.extend(pkt_line(format!("{} {name}\n", map[*name]).as_bytes()));
                    }
                }
            }
            // 浅仓广告同样补 shallow 行（git receive-pack 广告同款）。
            for oid in read_shallow_file(&repo.git_dir)? {
                out.extend(pkt_line(format!("shallow {oid}\n").as_bytes()));
            }
            out.extend_from_slice(PKT_FLUSH);
            Ok(out)
        }

// ---------------------------------------------------------------------------
// upload-pack 请求解析
// ---------------------------------------------------------------------------

/// upload-pack fetch 参数解析结果（v0 请求体与 v2 fetch 参数共用一份语法
/// 树；v2 形态差异以 [`Self::v2`] 标记）。
struct UploadPackRequest {
    wants: Vec<ObjectId>,
    haves: Vec<ObjectId>,
    done: bool,
    /// 协议形态：v0 请求体解析（false）或 v2 fetch 命令参数（true）。
    /// v2 差异：want 校验只查对象存在（want 不限广告对象）、filter 无需
    /// want 行能力协商（`fetch=filter` 已广告）、未知参数行报协议错误。
    v2: bool,
    /// 客户端请求 `side-band-64k`（首条 want 行能力集）。
    side_band_64k: bool,
    /// 客户端请求未广告的 `side-band`（1000 字节档）：仅用于 MUST 诊断。
    side_band: bool,
    /// 客户端请求 `multi_ack_detailed`（详尽协商档，want 行能力集）。
    multi_ack_detailed: bool,
    /// 客户端请求 `multi_ack`（遗留协商档；详尽档通常同时请求二者）。
    multi_ack: bool,
    /// 客户端请求 `include-tag`（v0 want 行能力集 / v2 独立参数行）。
    include_tag: bool,
    /// 客户端请求 `filter` 能力（v0：`filter` 行出现的前提；v2 恒真）。
    filter_requested: bool,
    /// 客户端请求 `deepen-relative`（deepen 深度从客户端浅边界起算）。
    deepen_relative: bool,
    /// v2 `wait-for-done` 参数（未广告，按 git 同款静默接受；本服务端恒
    /// 不发 ready，此标记仅影响「无 want 回合是否静默收束」的判定）。
    wait_for_done: bool,
    /// 客户端 `shallow` 行（去重；未知对象在闭包阶段静默忽略）。
    shallow: HashSet<ObjectId>,
    /// `deepen <N>` 深度（None = 未请求；与 [`Self::rev_list`] 互斥）。
    depth: Option<u64>,
    /// `deepen-since` / `deepen-not`：committer 时间下限 + 排除 ref 名。
    rev_list: Option<(Option<i64>, Vec<String>)>,
    /// `filter <spec>` 解析结果。
    filter: Option<FilterSpec>,
}

enum ParseReject {
    /// 协议层违规：对齐 git die 前的 packet_writer_error，以 ERR pkt-line
    /// 应答（git 客户端取错误文本终止 fetch）。
    Protocol(String),
    /// 请求体畸形。
    Malformed,
}

/// `filter <spec>` 语法树（parse 阶段产物，执行器见 [`FilterExec`]）。
enum FilterSpec {
    BlobNone,
    BlobLimit(u64),
    TreeDepth(u64),
    ObjectType(gix_object::Kind),
    Combine(Vec<FilterSpec>),
}

/// git_parse_ulong：十进制整数 + 可选 k/m/g 后缀（大小写不敏感）。
fn parse_git_ulong(value: &str) -> Option<u64> {
    let (digits, mult) = match value.as_bytes().last()? {
        b'k' | b'K' => (&value[..value.len() - 1], 1024u64),
        b'm' | b'M' => (&value[..value.len() - 1], 1024 * 1024),
        b'g' | b'G' => (&value[..value.len() - 1], 1024 * 1024 * 1024),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

/// combine 子规格的保留字符（git RESERVED_NON_WS 与一切 ≤ 空格的字节；
/// 命中必须以百分号编码转义后才能进子规格）。
const RESERVED_NON_WS: &[u8] = b"~`!@#$^&*()[]{}\\;'\",<>?";

fn first_reserved_char(piece: &str) -> Option<u8> {
    piece.bytes().find(|&b| b <= b' ' || RESERVED_NON_WS.contains(&b))
}

/// url_percent_decode：%XX 还原；非法序列报错。
fn percent_decode(piece: &str) -> Result<String, ()> {
    let bytes = piece.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3).ok_or(())?;
            let hex = std::str::from_utf8(hex).map_err(|_| ())?;
            let byte = u8::from_str_radix(hex, 16).map_err(|_| ())?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

/// `combine:<f1>+<f2>` 解析（对齐 parse_combine_filter）：按字面 `+` 切分，
/// 非末段剥掉一个尾部 `+`；各段先做保留字符检查再百分号解码，随后按完整
/// filter 语法递归解析（子规格可再嵌 combine）。
fn parse_combine_filter(arg: &str) -> Result<FilterSpec, String> {
    if arg.is_empty() {
        return Err("expected something after combine:".into());
    }
    let mut pieces: Vec<&str> = Vec::new();
    let mut start = 0;
    for (i, b) in arg.bytes().enumerate() {
        if b == b'+' {
            pieces.push(&arg[start..=i]);
            start = i + 1;
        }
    }
    if start < arg.len() {
        pieces.push(&arg[start..]);
    }
    let mut subs = Vec::with_capacity(pieces.len());
    for (idx, piece) in pieces.iter().enumerate() {
        // strbuf_split_str 语义：非末段以 `+` 结尾，剥掉该分隔符。
        let piece = if idx + 1 < pieces.len() {
            &piece[..piece.len() - 1]
        } else {
            piece
        };
        if let Some(c) = first_reserved_char(piece) {
            return Err(format!("must escape char in sub-filter-spec: '{}'", c as char));
        }
        let decoded =
            percent_decode(piece).map_err(|_| format!("invalid filter-spec 'combine:{arg}'"))?;
        subs.push(parse_filter_spec(&decoded)?);
    }
    Ok(FilterSpec::Combine(subs))
}

/// filter spec 解析（对齐 gently_parse_list_objects_filter 的分支与错误串）。
fn parse_filter_spec(arg: &str) -> Result<FilterSpec, String> {
    if arg == "blob:none" {
        Ok(FilterSpec::BlobNone)
    } else if let Some(v) = arg.strip_prefix("blob:limit=") {
        // 解析失败按 git 落到总错误行。
        parse_git_ulong(v).map(FilterSpec::BlobLimit).ok_or_else(|| format!("invalid filter-spec '{arg}'"))
    } else if let Some(v) = arg.strip_prefix("tree:") {
        parse_git_ulong(v)
            .map(FilterSpec::TreeDepth)
            .ok_or_else(|| "expected 'tree:<depth>'".to_string())
    } else if let Some(_v) = arg.strip_prefix("sparse:oid=") {
        // 需完整 gitignore/wildmatch 模式引擎（gix 家族现有成员不含），
        // 明确拒绝而非打折实现错误语义（见任务说明允许项）。
        Err("sparse:oid filter not supported by this server".into())
    } else if arg.starts_with("sparse:path=") {
        Err("sparse:path filters support has been dropped".into())
    } else if let Some(v) = arg.strip_prefix("object:type=") {
        match v {
            "commit" => Ok(FilterSpec::ObjectType(gix_object::Kind::Commit)),
            "tree" => Ok(FilterSpec::ObjectType(gix_object::Kind::Tree)),
            "blob" => Ok(FilterSpec::ObjectType(gix_object::Kind::Blob)),
            "tag" => Ok(FilterSpec::ObjectType(gix_object::Kind::Tag)),
            _ => Err(format!(
                "'{v}' for 'object:type=<type>' is not a valid object type"
            )),
        }
    } else if let Some(v) = arg.strip_prefix("combine:") {
        parse_combine_filter(v)
    } else {
        Err(format!("invalid filter-spec '{arg}'"))
    }
}

fn parse_upload_pack_request(body: &[u8]) -> Result<UploadPackRequest, ParseReject> {
    parse_fetch_arg_lines(iter_pkt_lines(body), false)
}

/// fetch 参数行共享解析器：v0 请求体行与 v2 fetch 命令参数行同语法
/// （want/have/done/shallow/deepen*/filter），v0/v2 形态差异按 [`UploadPackRequest::v2`]
/// 区分——v0 首条 want 行可挂能力集、未知行忽略；v2 want 行必须裸 oid、
/// 独立参数行（thin-pack/ofs-delta/no-progress/include-tag/wait-for-done/
/// packfile-uris）按 git process_args 接受、其余未知行报协议错误。
/// 输入为 pkt-line 流（flush 记 None 当区段分隔跳过：want 列表尾 / have
/// 批尾，继续扫描兼容 stateless 客户端把 have 批也接在同一 body 里的形态）；
/// pkt 结构错误按 Malformed 拒绝。
fn parse_fetch_arg_lines<'a>(
    lines: impl Iterator<Item = anyhow::Result<Option<&'a [u8]>>>,
    v2: bool,
) -> Result<UploadPackRequest, ParseReject> {
    let mut req = UploadPackRequest {
        wants: Vec::new(),
        haves: Vec::new(),
        done: false,
        v2,
        side_band_64k: false,
        side_band: false,
        multi_ack_detailed: false,
        multi_ack: false,
        include_tag: false,
        filter_requested: v2,
        deepen_relative: false,
        wait_for_done: false,
        shallow: HashSet::new(),
        depth: None,
        rev_list: None,
        filter: None,
    };
    for line in lines {
        let line = match line {
            Ok(Some(line)) => line,
            Ok(None) => continue, // flush：区段分隔
            Err(_) => return Err(ParseReject::Malformed),
        };
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let text = std::str::from_utf8(line).map_err(|_| ParseReject::Malformed)?;
        if let Some(rest) = text.strip_prefix("want ") {
            // v0：首条 want 行尾挂客户端能力集（`want <sha> <cap-list>`，
            // 空格分隔），其后 want 行裸 sha；split(' ') 首段即 sha。
            // v2：整段必须裸 oid（git parse_want 的 get_oid_hex 直查）。
            let id = if v2 {
                ObjectId::from_hex(rest.as_bytes()).map_err(|_| {
                    ParseReject::Protocol(format!(
                        "git upload-pack: protocol error, expected to get oid, not '{text}'"
                    ))
                })?
            } else {
                let mut parts = rest.split(' ');
                let sha = parts.next().unwrap_or("");
                ObjectId::from_hex(sha.as_bytes()).map_err(|_| ParseReject::Malformed)?
            };
            if !v2 && req.wants.is_empty() {
                for cap in rest.split(' ').skip(1) {
                    match cap {
                        "side-band-64k" => req.side_band_64k = true,
                        "side-band" => req.side_band = true,
                        "multi_ack_detailed" => req.multi_ack_detailed = true,
                        "multi_ack" => req.multi_ack = true,
                        "include-tag" => req.include_tag = true,
                        "filter" => req.filter_requested = true,
                        "deepen-relative" => req.deepen_relative = true,
                        _ => {}
                    }
                }
            }
            req.wants.push(id);
        } else if let Some(rest) = text.strip_prefix("have ") {
            let sha = if v2 {
                rest
            } else {
                rest.split(' ').next().unwrap_or("")
            };
            let id = ObjectId::from_hex(sha.as_bytes()).map_err(|_| {
                if v2 {
                    ParseReject::Protocol(format!(
                        "git upload-pack: expected SHA1 object, got '{sha}'"
                    ))
                } else {
                    ParseReject::Malformed
                }
            })?;
            req.haves.push(id);
        } else if text == "done" {
            req.done = true;
            break;
        } else if let Some(rest) = text.strip_prefix("shallow ") {
            let id = ObjectId::from_hex(rest.as_bytes())
                .map_err(|_| ParseReject::Protocol(format!("invalid shallow line: {text}")))?;
            req.shallow.insert(id);
        } else if let Some(rest) = text.strip_prefix("deepen ") {
            // git：strtol 后 `*depth <= 0` 即 Invalid deepen；上限取 int。
            let n = rest
                .parse::<u64>()
                .map_err(|_| ParseReject::Protocol(format!("Invalid deepen: {text}")))?;
            if n == 0 || n > 2147483647 {
                return Err(ParseReject::Protocol(format!("Invalid deepen: {text}")));
            }
            req.depth = Some(n);
        } else if let Some(rest) = text.strip_prefix("deepen-since ") {
            // git：parse_timestamp 后 -1（revisions max_age 哨兵）即 Invalid。
            let ts = rest
                .parse::<i64>()
                .map_err(|_| ParseReject::Protocol(format!("Invalid deepen-since: {text}")))?;
            if ts < 0 {
                return Err(ParseReject::Protocol(format!("Invalid deepen-since: {text}")));
            }
            match &mut req.rev_list {
                Some((since, _)) => *since = Some(ts),
                None => req.rev_list = Some((Some(ts), Vec::new())),
            }
        } else if let Some(rest) = text.strip_prefix("deepen-not ") {
            match &mut req.rev_list {
                Some((_, nots)) => nots.push(rest.to_string()),
                None => req.rev_list = Some((None, vec![rest.to_string()])),
            }
        } else if let Some(rest) = text.strip_prefix("filter ") {
            if req.filter.is_some() {
                return Err(ParseReject::Protocol(
                    "multiple filter-specs cannot be combined".into(),
                ));
            }
            req.filter =
                Some(parse_filter_spec(rest).map_err(ParseReject::Protocol)?);
        } else if v2 && matches!(text, "thin-pack" | "ofs-delta" | "no-progress") {
            // 独立参数行（v2）：接受（本服务端 pack 形态恒定，无行为差异）。
        } else if v2 && text == "deepen-relative" {
            // 相对 deepen 旗标：--deepen=N 同时发 `deepen N` + 本行
            //（fetch-pack.c add_shallow_requests），engine 侧由
            // deepen_relative 分支自客户端浅边界起算。
            req.deepen_relative = true;
        } else if v2 && text == "include-tag" {
            req.include_tag = true;
        } else if v2 && text == "wait-for-done" {
            req.wait_for_done = true;
        } else if v2 && text.starts_with("packfile-uris ") {
            // git 接受但要求 sideband-all 配合（未广告即清空），无副作用。
        } else if v2 {
            // git process_args 兜底（含未广告的 sideband-all）。
            return Err(ParseReject::Protocol(format!("unexpected line: '{text}'")));
        }
        // v0 其余行（未来扩展）忽略
    }
    if req.depth.is_some() && req.rev_list.is_some() {
        return Err(ParseReject::Protocol(
            "deepen and deepen-since (or deepen-not) cannot be used together".into(),
        ));
    }
    if req.filter.is_some() && !req.filter_requested {
        return Err(ParseReject::Protocol(
            "git upload-pack: filtering capability not negotiated".into(),
        ));
    }
    Ok(req)
}

// ---------------------------------------------------------------------------
// P2b fetch 计划：want 校验放宽 + shallow/deepen 边界 + filter 对象裁剪。
// 产出显式打包对象列表喂 count 管线（ObjectExpansion::AsIs——展开语义
// 已在此处自控，不再依赖 TreeContents）。
// ---------------------------------------------------------------------------

enum FetchError {
    /// want 指向服务端不存在的对象：ERR pkt-line（对齐 git die）。
    UnknownObject(ObjectId),
    /// want 对象存在但从广告 refs 不可达（部分克隆补拉的前提校验，
    /// 对齐 git check_non_tip 的 "not our ref"）。
    NotOurRef(ObjectId),
    /// 协议层违规（ERR pkt-line，对齐 git packet_writer_error + die）。
    Protocol(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for FetchError {
    fn from(e: anyhow::Error) -> Self {
        FetchError::Internal(e)
    }
}

/// commit 解析：父链 + committer 时间戳（deepen-since 判定用）。
fn commit_info(
    repo: &GitRepo,
    id: ObjectId,
    buf: &mut Vec<u8>,
) -> anyhow::Result<(Vec<ObjectId>, i64)> {
    let (data, _) = repo
        .odb
        .find(&id, buf)
        .map_err(|e| anyhow::anyhow!("commit {id}: {e}"))?;
    let commit = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash);
    let timestamp = commit
        .committer()
        .map_err(|e| anyhow::anyhow!("commit {id} decode failed: {e}"))?
        .seconds();
    let parents: Vec<ObjectId> = commit.parent_ids().collect();
    Ok((parents, timestamp))
}

/// 从一组 commit 种子出发做全对象可达闭包（commit 父链 + tree 递归 +
/// tag 目标链），返回命中的 targets。供 want 校验（部分克隆补拉对象
/// 必须从广告 refs 可达）使用。
fn reachable_from_refs(
    repo: &GitRepo,
    targets: &[ObjectId],
    roots: &[ObjectId],
    buf: &mut Vec<u8>,
) -> anyhow::Result<HashSet<ObjectId>> {
    let mut remaining: HashSet<ObjectId> = targets.iter().copied().collect();
    let mut found = HashSet::new();
    let mut visited: HashSet<ObjectId> = roots.iter().copied().collect();
    let mut queue: VecDeque<ObjectId> = roots.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        if remaining.remove(&id) {
            found.insert(id);
            if remaining.is_empty() {
                return Ok(found);
            }
        }
        let Ok((data, _)) = repo.odb.find(&id, buf) else {
            continue; // 浅边界悬挂引用：git 遍历同样容忍缺失 graft 目标
        };
        match data.kind {
            gix_object::Kind::Commit => {
                let mut commit = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash);
                let tree = commit
                    .tree_id()
                    .map_err(|e| anyhow::anyhow!("commit {id} decode failed: {e}"))?;
                if visited.insert(tree) {
                    queue.push_back(tree);
                }
                for parent in commit.parent_ids() {
                    if visited.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
            gix_object::Kind::Tree => {
                for entry in gix_object::TreeRefIter::from_bytes(data.data, data.object_hash) {
                    let entry =
                        entry.map_err(|e| anyhow::anyhow!("tree {id} decode failed: {e}"))?;
                    if entry.mode.is_commit() {
                        continue; // gitlink
                    }
                    let id = entry.oid.to_owned();
                    if visited.insert(id) {
                        queue.push_back(id);
                    }
                }
            }
            gix_object::Kind::Tag => {
                let target = gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
                    .target_id()
                    .map_err(|e| anyhow::anyhow!("tag {id} decode failed: {e}"))?;
                if visited.insert(target) {
                    queue.push_back(target);
                }
            }
            gix_object::Kind::Blob => {}
        }
        buf.clear();
    }
    Ok(found)
}

/// deepen-not ref 名解析（对齐 git expand_ref 候选集）：全名 + 常用命名
/// 空间前缀 + HEAD；命中 0 或多于 1 条即协议 ERR（"ambiguous deepen-not"）。
fn expand_deepen_not(
    repo: &GitRepo,
    arg: &str,
    head: Option<ObjectId>,
) -> Result<ObjectId, FetchError> {
    let map =
        read_ref_map(&repo.git_dir).map_err(FetchError::Internal)?;
    let candidates: Vec<String> = vec![
        arg.to_string(),
        format!("refs/{arg}"),
        format!("refs/heads/{arg}"),
        format!("refs/tags/{arg}"),
        format!("refs/remotes/{arg}"),
        format!("refs/remotes/{arg}/HEAD"),
    ];
    let mut hits: Vec<(String, ObjectId)> = Vec::new();
    for name in &candidates {
        if let Some(oid) = map.get(name) {
            hits.push((name.clone(), *oid));
        }
    }
    if arg == "HEAD" {
        if let Some(oid) = head {
            hits.push(("HEAD".to_string(), oid));
        }
    }
    // 去掉指向同一对象的重复条目（HashSet 全量去重——dedup_by 只合并
    // 相邻等值，非相邻重复 oid 会漏并）后按 refname 唯一性判定。
    let mut seen_oids = HashSet::new();
    hits.retain(|(_, oid)| seen_oids.insert(*oid));
    match hits.len() {
        1 => Ok(hits.remove(0).1),
        _ => Err(FetchError::Protocol(format!(
            "git upload-pack: ambiguous deepen-not: {arg}"
        ))),
    }
}

/// 有界深度遍历结果：边界 commit（回 shallow 行、父链截断）与新纳入
/// 历史（NOT_SHALLOW，unshallow 判定用）。
struct BoundaryResult {
    boundaries: Vec<ObjectId>,
    interior: HashSet<ObjectId>,
}

/// 深度截断遍历（对齐 git shallow.c get_shallow_commits）：从 roots 按层
/// BFS，commit 层数（1 基，种子为第 1 层）达到 depth 即为边界；服务端浅
/// 边界（graft 无父）同样成边界。同 commit 多父归并取最小层数（BFS 层序
/// 保证首见即最小）。
fn depth_boundaries(
    repo: &GitRepo,
    roots: &[ObjectId],
    depth: u64,
    server_shallow: &HashSet<ObjectId>,
    buf: &mut Vec<u8>,
) -> anyhow::Result<BoundaryResult> {
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut queue: VecDeque<(ObjectId, u64)> = VecDeque::new();
    for &root in roots {
        if seen.insert(root) {
            queue.push_back((root, 0));
        }
    }
    let mut boundaries = Vec::new();
    let mut interior = HashSet::new();
    while let Some((id, dist)) = queue.pop_front() {
        if (dist + 1 >= depth) || server_shallow.contains(&id) {
            boundaries.push(id);
            continue;
        }
        interior.insert(id);
        let (parents, _) = commit_info(repo, id, buf)?;
        for parent in parents {
            if seen.insert(parent) {
                queue.push_back((parent, dist + 1));
            }
        }
        buf.clear();
    }
    boundaries.sort();
    Ok(BoundaryResult { boundaries, interior })
}

/// deepen-since / deepen-not 截断遍历（对齐 get_shallow_commits_by_rev_list）：
/// included = wants 闭包 − deepen-not 闭包 − committer 时间早于 since 的
/// commit（UNINTERESTING 传导：早于 since 的 commit 不再展开祖先）；
/// 边界 = included 中存在父不在 included 的 commit（服务端浅边界同样算
/// 边界）。included 为空 → 协议 ERR（git 同款 die）。
fn revlist_boundaries(
    repo: &GitRepo,
    roots: &[ObjectId],
    since: Option<i64>,
    not_oids: &[ObjectId],
    server_shallow: &HashSet<ObjectId>,
    buf: &mut Vec<u8>,
) -> Result<BoundaryResult, FetchError> {
    // deepen-not 排除闭包（祖先全量传导）：服务端浅边界当 graft 终止
    // 节点——边界 commit 自身入排除集，但父链视为空不再展开（父对象在
    // 浅仓缺位，展开即 odb.find 失败 500）。
    let mut excluded: HashSet<ObjectId> = not_oids.iter().copied().collect();
    let mut queue: VecDeque<ObjectId> = not_oids.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        if server_shallow.contains(&id) {
            continue;
        }
        let (parents, _) = commit_info(repo, id, buf)?;
        for parent in parents {
            if excluded.insert(parent) {
                queue.push_back(parent);
            }
        }
        buf.clear();
    }
    // wants 闭包按条件收敛：服务端浅边界同样成边界——收进 kept（第三轮
    // 判边界）但父链不展开。
    let mut enqueued: HashSet<ObjectId> = HashSet::new();
    let mut kept: Vec<ObjectId> = Vec::new();
    for &root in roots {
        if enqueued.insert(root) {
            queue.push_back(root);
        }
    }
    while let Some(id) = queue.pop_front() {
        if excluded.contains(&id) {
            continue;
        }
        if server_shallow.contains(&id) {
            kept.push(id);
            continue;
        }
        let (parents, timestamp) = commit_info(repo, id, buf)?;
        buf.clear();
        if let Some(s) = since {
            if timestamp < s {
                continue; // 早于 since：不收也不展开（对齐 --max-age 传导）
            }
        }
        kept.push(id);
        for parent in parents {
            if enqueued.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    if kept.is_empty() {
        return Err(FetchError::Protocol(
            "no commits selected for shallow requests".into(),
        ));
    }
    let kept_set: HashSet<ObjectId> = kept.iter().copied().collect();
    let mut boundaries = Vec::new();
    for &id in &kept {
        if server_shallow.contains(&id) {
            boundaries.push(id);
            continue;
        }
        let (parents, _) = commit_info(repo, id, buf)?;
        buf.clear();
        if parents.iter().any(|p| !kept_set.contains(p)) {
            boundaries.push(id);
        }
    }
    boundaries.sort();
    let interior: HashSet<ObjectId> = kept_set
        .difference(&boundaries.iter().copied().collect::<HashSet<_>>())
        .copied()
        .collect();
    Ok(BoundaryResult { boundaries, interior })
}

/// v2 shallow-info 的 INFINITE_DEPTH 边界（无 deepen 参数、服务端为浅仓）：
/// 从 want commits 出发遍历，客户端浅边界（git 先行 register_shallow 的
/// graft）与服务端浅边界同为父链截断点；返回可达的服务端浅边界。
fn server_shallow_reachable(
    repo: &GitRepo,
    want_commits: &[ObjectId],
    client_shallow: &HashSet<ObjectId>,
    server_shallow: &HashSet<ObjectId>,
    buf: &mut Vec<u8>,
) -> anyhow::Result<Vec<ObjectId>> {
    let mut boundaries = Vec::new();
    let mut visited: HashSet<ObjectId> = HashSet::new();
    let mut queue: VecDeque<ObjectId> = VecDeque::new();
    for &id in want_commits {
        if visited.insert(id) {
            queue.push_back(id);
        }
    }
    while let Some(id) = queue.pop_front() {
        if server_shallow.contains(&id) {
            if !client_shallow.contains(&id) {
                boundaries.push(id);
            }
            continue; // graft：父链截断
        }
        if client_shallow.contains(&id) {
            continue; // 客户端浅边界 graft：父链截断、不发 shallow 行
        }
        let (parents, _) = commit_info(repo, id, buf)?;
        for parent in parents {
            if visited.insert(parent) {
                queue.push_back(parent);
            }
        }
        buf.clear();
    }
    boundaries.sort();
    Ok(boundaries)
}

/// 广告 refs 可达的客户端浅边界（对齐 git deepen_relative 分支的
/// get_reachable_list）：相对 deepen 的种子 = 客户端边界 ∩ 服务端 refs
/// 闭包（服务端浅边界同样截断——graft 语义）。
fn reachable_client_shallows(
    repo: &GitRepo,
    roots: &[ObjectId],
    client_shallow: &HashSet<ObjectId>,
    server_shallow: &HashSet<ObjectId>,
    buf: &mut Vec<u8>,
) -> anyhow::Result<Vec<ObjectId>> {
    let mut visited: HashSet<ObjectId> = roots.iter().copied().collect();
    let mut queue: VecDeque<ObjectId> = roots.iter().copied().collect();
    let mut seeds = Vec::new();
    while let Some(id) = queue.pop_front() {
        if client_shallow.contains(&id) {
            seeds.push(id);
        }
        if server_shallow.contains(&id) {
            continue; // graft 边界：不展开父链
        }
        let Ok((data, _)) = repo.odb.find(&id, buf) else {
            continue;
        };
        match data.kind {
            gix_object::Kind::Commit => {
                let commit = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash);
                for parent in commit.parent_ids() {
                    if visited.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
            gix_object::Kind::Tag => {
                let target = gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
                    .target_id()
                    .map_err(|e| anyhow::anyhow!("tag {id} decode failed: {e}"))?;
                if visited.insert(target) {
                    queue.push_back(target);
                }
            }
            _ => {}
        }
        buf.clear();
    }
    seeds.sort();
    Ok(seeds)
}

// ---------------------------------------------------------------------------
// filter 执行器：对象事件判定（对齐 git list-objects-filter.c 各 filter
// 的事件语义）。tree 事件三种结果：入包并下钻 / 不入包但下钻 / 连同子树
// 整体跳过（LOFR_SKIP_TREE）。
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeDecision {
    /// 入包并下钻（LOFR_DO_SHOW）。
    Show,
    /// 不入包但下钻（LOFR_ZERO）。
    OmitDescend,
    /// 连子树一并跳过（LOFR_SKIP_TREE）。
    Skip,
}

/// want 直指对象（含 peel 链 tag）绕过过滤——git 的 NOT_USER_GIVEN 语义：
/// 显式请求的对象恒入包，除非对象根本不存在。
enum FilterExec {
    BlobNone,
    BlobLimit { max_bytes: u64 },
    TreeDepth { exclude: u64, min_depth: HashMap<ObjectId, usize> },
    ObjectType(gix_object::Kind),
    Combine {
        subs: Vec<FilterExec>,
        /// 各子过滤器 SKIP_TREE 中的子树根：Some = 该子过滤器对本子树弃权。
        skipping: Vec<Option<ObjectId>>,
        /// 各子过滤器已判定对象（MARK_SEEN），重复事件弃权（对齐 sub.seen）。
        seen: Vec<HashSet<ObjectId>>,
    },
}

impl FilterExec {
    fn new(spec: &FilterSpec) -> Self {
        match spec {
            FilterSpec::BlobNone => Self::BlobNone,
            FilterSpec::BlobLimit(n) => Self::BlobLimit { max_bytes: *n },
            FilterSpec::TreeDepth(d) => {
                Self::TreeDepth { exclude: *d, min_depth: HashMap::new() }
            }
            FilterSpec::ObjectType(k) => Self::ObjectType(*k),
            FilterSpec::Combine(subs) => Self::Combine {
                subs: subs.iter().map(FilterExec::new).collect(),
                skipping: vec![None; subs.len()],
                seen: subs.iter().map(|_| HashSet::new()).collect(),
            },
        }
    }

    fn begin_tree(&mut self, oid: ObjectId, depth: usize) -> TreeDecision {
        match self {
            Self::BlobNone | Self::BlobLimit { .. } => TreeDecision::Show,
            Self::TreeDepth { exclude, min_depth } => {
                match min_depth.get(&oid) {
                    // 已在 ≤ 当前深度处理过 → 整体跳过；更浅重访则更新记录
                    //（git seen_at_depth 规则）。
                    Some(&d) if depth >= d => TreeDecision::Skip,
                    _ => {
                        min_depth.insert(oid, depth);
                        if (depth as u64) < *exclude {
                            TreeDecision::Show
                        } else {
                            TreeDecision::Skip
                        }
                    }
                }
            }
            Self::ObjectType(kind) => match kind {
                gix_object::Kind::Commit | gix_object::Kind::Tag => TreeDecision::Skip,
                gix_object::Kind::Tree => TreeDecision::Show,
                gix_object::Kind::Blob => TreeDecision::OmitDescend,
            },
            Self::Combine { subs, skipping, seen } => {
                let mut show = true;
                let mut all_skipping = true;
                for (i, sub) in subs.iter_mut().enumerate() {
                    if skipping[i].is_some() || seen[i].contains(&oid) {
                        // 弃权（LOFR_ZERO）：不 show、不参与 skip 判定。
                        all_skipping = false;
                        show = false;
                        continue;
                    }
                    match sub.begin_tree(oid, depth) {
                        TreeDecision::Show => {
                            seen[i].insert(oid);
                            all_skipping = false;
                        }
                        TreeDecision::OmitDescend => {
                            seen[i].insert(oid);
                            show = false;
                            all_skipping = false;
                        }
                        TreeDecision::Skip => {
                            skipping[i] = Some(oid);
                            show = false;
                        }
                    }
                }
                if all_skipping {
                    TreeDecision::Skip
                } else if show {
                    TreeDecision::Show
                } else {
                    TreeDecision::OmitDescend
                }
            }
        }
    }

    fn blob_includes(
        &mut self,
        repo: &GitRepo,
        oid: ObjectId,
        depth: usize,
    ) -> anyhow::Result<bool> {
        match self {
            Self::BlobNone => Ok(false),
            Self::BlobLimit { max_bytes } => {
                // git filter_blobs_limit：object_length < max_bytes 才收
                //（体积 ≥ 上限剔除）。odb 对象头查询只取 (kind, size)，
                // 不读全量数据（大 blob 免整份解压）。
                use gix_odb::Header as _;
                let header = repo
                    .odb
                    .try_header(&oid)
                    .map_err(|e| anyhow::anyhow!("blob {oid}: {e}"))?
                    .ok_or_else(|| anyhow::anyhow!("blob {oid} not found"))?;
                Ok(header.size() < *max_bytes)
            }
            Self::TreeDepth { exclude, .. } => Ok((depth as u64) < *exclude),
            Self::ObjectType(kind) => Ok(*kind == gix_object::Kind::Blob),
            Self::Combine { subs, skipping, seen } => {
                let mut include = true;
                for (i, sub) in subs.iter_mut().enumerate() {
                    if skipping[i].is_some() || seen[i].contains(&oid) {
                        include = false;
                        continue;
                    }
                    if sub.blob_includes(repo, oid, depth)? {
                        seen[i].insert(oid);
                    } else {
                        include = false;
                    }
                }
                Ok(include)
            }
        }
    }

    fn end_tree(&mut self, oid: ObjectId) {
        if let Self::Combine { subs, skipping, .. } = self {
            for (i, sub) in subs.iter_mut().enumerate() {
                if skipping[i] == Some(oid) {
                    skipping[i] = None;
                }
                sub.end_tree(oid);
            }
        }
    }
}

/// 过滤树遍历：以 tree 为根递归下钻，产出（过滤后）tree/blob 对象列表。
/// tree 以「最小已走深度」去重：同 tree 在更浅深度重现时重走（深路径上
/// 被跳过的对象在浅路径补收），更深或同级重现跳过。递归深度上限
/// [`WALK_TREE_MAX_DEPTH`]：对抗性深树（树内树内树…）无界递归会栈溢出，
/// 超限按内部错误拒绝。
#[allow(clippy::too_many_arguments)]
fn walk_filtered_tree(
    repo: &GitRepo,
    tree_oid: ObjectId,
    depth: usize,
    mut filter: Option<&mut FilterExec>,
    tree_walked: &mut HashMap<ObjectId, usize>,
    queued: &mut HashSet<ObjectId>,
    input: &mut Vec<ObjectId>,
    buf: &mut Vec<u8>,
) -> anyhow::Result<()> {
    const WALK_TREE_MAX_DEPTH: usize = 2048;
    if depth > WALK_TREE_MAX_DEPTH {
        anyhow::bail!(
            "tree traversal exceeded maximum depth {WALK_TREE_MAX_DEPTH} at {tree_oid} \
             (possible adversarially nested tree)"
        );
    }
    if let Some(&d) = tree_walked.get(&tree_oid) {
        if depth >= d {
            return Ok(());
        }
    }
    tree_walked.insert(tree_oid, depth);
    let decision = match filter.as_deref_mut() {
        Some(f) => f.begin_tree(tree_oid, depth),
        None => TreeDecision::Show,
    };
    if decision == TreeDecision::Skip {
        return Ok(());
    }
    if decision == TreeDecision::Show && queued.insert(tree_oid) {
        input.push(tree_oid);
    }
    // 先取快照再递归：odb.find 借用的缓冲不能跨越递归。
    let children: Vec<(ObjectId, bool, bool)> = {
        let (data, _) = repo
            .odb
            .find(&tree_oid, buf)
            .map_err(|e| anyhow::anyhow!("tree {tree_oid}: {e}"))?;
        let mut out = Vec::new();
        for entry in gix_object::TreeRefIter::from_bytes(data.data, data.object_hash) {
            let entry =
                entry.map_err(|e| anyhow::anyhow!("tree {tree_oid} decode failed: {e}"))?;
            if entry.mode.is_commit() {
                continue; // gitlink（子模块 commit，不入闭包）
            }
            out.push((entry.oid.to_owned(), entry.mode.is_tree(), entry.mode.is_blob_or_symlink()));
        }
        out
    };
    for (oid, is_tree, is_blob) in children {
        if is_tree {
            walk_filtered_tree(
                repo,
                oid,
                depth + 1,
                filter.as_deref_mut(),
                tree_walked,
                queued,
                input,
                buf,
            )?;
        } else if is_blob {
            let include = match filter.as_deref_mut() {
                Some(f) => f.blob_includes(repo, oid, depth + 1)?,
                None => true,
            };
            if include && queued.insert(oid) {
                input.push(oid);
            }
        }
    }
    if let Some(f) = filter {
        f.end_tree(tree_oid);
    }
    Ok(())
}

/// fetch 计划：显式打包对象列表 + shallow-update 响应段（pkt 编码完）。
struct FetchPlan {
    pack_input: Vec<ObjectId>,
    shallow_update: Vec<u8>,
}

/// 组装 fetch 计划（对齐 git upload-pack：want 校验 → shallow 边界 →
/// 打包闭包）。
fn build_fetch_plan(repo: &GitRepo, req: &UploadPackRequest) -> Result<FetchPlan, FetchError> {
    let mut buf = Vec::new();
    let server_shallow: HashSet<ObjectId> = read_shallow_file(&repo.git_dir)
        .map_err(FetchError::Internal)?
        .into_iter()
        .collect();

    // 客户端 shallow 行：未知对象静默忽略、非 commit 协议 ERR（git
    // process_shallow 同款）。
    let mut client_shallow: HashSet<ObjectId> = HashSet::new();
    for &oid in &req.shallow {
        match repo.odb.find(&oid, &mut buf) {
            Ok((data, _)) if data.kind == gix_object::Kind::Commit => {
                client_shallow.insert(oid);
            }
            Ok(_) => {
                return Err(FetchError::Protocol(format!("invalid shallow object {oid}")));
            }
            Err(_) => {}
        }
        buf.clear();
    }

    // want 校验：v0 放宽口径 = 对象存在 + 在广告集内或从广告 refs 可达
    // （对齐 git stateless RPC 的 check_non_tip：非广告 tip 的 want 必须
    // 是广告 refs 的祖先，否则 "not our ref"；部分克隆补拉 blob/tree 由
    // 此放行）。v2 无可达性校验（gitprotocol-v2：want 不限广告对象，
    // upload-pack.c v2 parse_want 仅查 parse_object 成功）。
    let snap = read_refs(&repo.git_dir).map_err(FetchError::Internal)?;
    let mut advertised: HashSet<ObjectId> = HashSet::new();
    if let Some(head) = snap.head {
        advertised.insert(head);
    }
    for advert in &snap.refs {
        advertised.insert(advert.oid);
        if let Some(peeled) = advert.peeled {
            advertised.insert(peeled);
        }
    }
    let mut missing: Vec<ObjectId> = Vec::new();
    for &w in &req.wants {
        if !repo.odb.contains(&w) {
            return Err(FetchError::UnknownObject(w));
        }
        if !req.v2 && !advertised.contains(&w) {
            missing.push(w);
        }
    }
    if !missing.is_empty() {
        let roots: Vec<ObjectId> = advertised.iter().copied().collect();
        let found = reachable_from_refs(repo, &missing, &roots, &mut buf)
            .map_err(FetchError::Internal)?;
        if let Some(&bad) = missing.iter().find(|w| !found.contains(*w)) {
            return Err(FetchError::NotOurRef(bad));
        }
    }

    // wants peel 链预扫：tag 对象与直指 tree/blob 记入打包集（绕过
    // filter），commit 收敛为 deepen/闭包种子。tree_walked 与后续 commit
    // 树展开共用（同 tree 深度去重）。
    let mut queued: HashSet<ObjectId> = HashSet::new();
    let mut tree_walked: HashMap<ObjectId, usize> = HashMap::new();
    let mut direct_input: Vec<ObjectId> = Vec::new();
    let mut want_commits: Vec<ObjectId> = Vec::new();
    for &want in &req.wants {
        let mut id = want;
        loop {
            if !queued.insert(id) {
                break;
            }
            let (data, _) = repo
                .odb
                .find(&id, &mut buf)
                .map_err(|e| FetchError::Internal(anyhow::anyhow!("object {id}: {e}")))?;
            match data.kind {
                gix_object::Kind::Tag => {
                    direct_input.push(id);
                    id = gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
                        .target_id()
                        .map_err(|e| {
                            FetchError::Internal(anyhow::anyhow!("tag {id} decode: {e}"))
                        })?;
                }
                gix_object::Kind::Commit => {
                    want_commits.push(id);
                    break;
                }
                gix_object::Kind::Tree => {
                    // want 直指 tree：整棵子树 + blob 全展开（对齐 git
                    // rev-list --objects 的 tree 语义）；user-given want
                    // 绕过 filter（NOT_USER_GIVEN，同 blob want）；gitlink
                    // 子模块不展开（walk_filtered_tree 内置豁免）。
                    direct_input.push(id);
                    walk_filtered_tree(
                        repo,
                        id,
                        0,
                        None,
                        &mut tree_walked,
                        &mut queued,
                        &mut direct_input,
                        &mut buf,
                    )
                    .map_err(FetchError::Internal)?;
                    break;
                }
                gix_object::Kind::Blob => {
                    direct_input.push(id);
                    break;
                }
            }
        }
        buf.clear();
    }

    // deepen 边界计算（解析层已保证 depth 与 rev_list 互斥）。
    let mut boundaries: Vec<ObjectId> = Vec::new();
    let mut interior: HashSet<ObjectId> = HashSet::new();
    match (&req.depth, &req.rev_list) {
        (Some(depth), None) if req.deepen_relative => {
            // 深度从客户端浅边界起算（gitprotocol-capabilities
            // DEEPEN-RELATIVE）：种子 = 广告 refs 可达的客户端边界，
            // depth+1 层计界（种子为第 1 层，边界 = 种子下方第 depth 层）。
            let roots: Vec<ObjectId> = advertised.iter().copied().collect();
            let seeds = reachable_client_shallows(
                repo,
                &roots,
                &client_shallow,
                &server_shallow,
                &mut buf,
            )
            .map_err(FetchError::Internal)?;
            let res = depth_boundaries(repo, &seeds, depth + 1, &server_shallow, &mut buf)
                .map_err(FetchError::Internal)?;
            boundaries = res.boundaries;
            interior = res.interior;
        }
        (Some(depth), None) => {
            let res = depth_boundaries(repo, &want_commits, *depth, &server_shallow, &mut buf)
                .map_err(FetchError::Internal)?;
            boundaries = res.boundaries;
            interior = res.interior;
        }
        (None, Some((since, nots))) => {
            let mut not_oids = Vec::with_capacity(nots.len());
            for arg in nots {
                not_oids.push(expand_deepen_not(repo, arg, snap.head)?);
            }
            let res = revlist_boundaries(
                repo,
                &want_commits,
                *since,
                &not_oids,
                &server_shallow,
                &mut buf,
            )?;
            boundaries = res.boundaries;
            interior = res.interior;
        }
        (Some(_), Some(_)) => unreachable!("parser rejects deepen + deepen-since/deepen-not"),
        (None, None) if req.v2 && !server_shallow.is_empty() => {
            // v2 shallow-info 的 INFINITE_DEPTH 分支（git send_shallow_info：
            // 无 deepen 参数但服务端为浅仓时 deepen(INFINITE_DEPTH)）：遍历
            // 从 want commits 出发，客户端浅边界（已注册 graft）与服务端浅
            // 边界同为截断点；可达的服务端浅边界即 shallow 行来源。客户端
            // 浅边界不发 shallow 行（send_shallow 的 CLIENT_SHALLOW 跳过）
            // 也不发 unshallow（本分支无 deepen，无 NOT_SHALLOW 收敛）。
            boundaries = server_shallow_reachable(
                repo,
                &want_commits,
                &client_shallow,
                &server_shallow,
                &mut buf,
            )
            .map_err(FetchError::Internal)?;
        }
        (None, None) => {}
    }

    // unshallow = 客户端边界中本次已被纳入历史的（NOT_SHALLOW）。
    let mut unshallow: Vec<ObjectId> = client_shallow.intersection(&interior).copied().collect();
    unshallow.sort();

    // shallow-update / shallow-info 段：新边界（客户端已知的跳行，git
    // send_shallow 的 CLIENT_SHALLOW 跳过规则）+ unshallow 行。v0 仅 deepen
    // 请求产段、以 flush 收尾（无 deepen 时客户端/服务端浅边界仅作打包
    // 截断点）；v2（shallow-info 节）条件放宽到浅边界任一参与（git
    // send_shallow_info 四条件：depth / deepen_rev_list / shallows.nr /
    // is_repository_shallow）、节头 `shallow-info` pkt、以 delim-pkt 收尾
    //（gitprotocol-v2 分节文法）。
    let mut shallow_update = Vec::new();
    let v2_shallow_info = req.v2
        && (req.depth.is_some()
            || req.rev_list.is_some()
            || !req.shallow.is_empty()
            || !server_shallow.is_empty());
    if req.depth.is_some() || req.rev_list.is_some() || v2_shallow_info {
        if req.v2 {
            shallow_update.extend(pkt_line(b"shallow-info\n"));
        }
        for &oid in &boundaries {
            if !client_shallow.contains(&oid) {
                shallow_update.extend(pkt_line(format!("shallow {oid}\n").as_bytes()));
            }
        }
        for oid in &unshallow {
            shallow_update.extend(pkt_line(format!("unshallow {oid}\n").as_bytes()));
        }
        shallow_update.extend_from_slice(if req.v2 { PKT_DELIM } else { PKT_FLUSH });
    }

    // 打包闭包：从 wants（+ unshallow 边界的父链，git send_unshallow 把
    // 父链补进 want_obj）BFS，截断点 = 仍为浅边界的客户端边界 ∪ 服务端
    // 浅边界 ∪ 新边界（三类都等价 graft：commit 自身入包、父链截断）。
    // 本次已 unshallow 的客户端边界不再截断——git 对它 unregister 后把父
    // 链改走显式 want，遍历继续向下取全历史。have 命中即停（不进包、
    // 不展开）。
    let haves: HashSet<ObjectId> = req.haves.iter().copied().collect();
    let mut cuts: HashSet<ObjectId> = HashSet::new();
    for oid in &client_shallow {
        if !unshallow.contains(oid) {
            cuts.insert(*oid);
        }
    }
    cuts.extend(server_shallow.iter().copied());
    cuts.extend(boundaries.iter().copied());

    // object:type 祖先收敛（git list-objects-filter 的 LOFS_COMMIT 事件）：
    // 仅 object:type=commit 展示祖先 commit；blob/tree/tag 目标类型下祖先
    // commit 只 MARK_SEEN 不入包——want 自身与 unshallow 父链作为显式
    // 对象恒入包。
    let ancestors_shown = match &req.filter {
        Some(FilterSpec::ObjectType(kind)) => *kind == gix_object::Kind::Commit,
        _ => true,
    };

    let mut input: Vec<ObjectId> = direct_input;
    let mut commit_seen: HashSet<ObjectId> = HashSet::new();
    let mut queue: VecDeque<ObjectId> = VecDeque::new();
    for &seed in &want_commits {
        if !haves.contains(&seed) && commit_seen.insert(seed) {
            queue.push_back(seed);
        }
    }
    for &u in &unshallow {
        let (parents, _) = commit_info(repo, u, &mut buf).map_err(FetchError::Internal)?;
        buf.clear();
        for parent in parents {
            if !haves.contains(&parent) && commit_seen.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    let mut commits: Vec<ObjectId> = Vec::new();
    while let Some(id) = queue.pop_front() {
        commits.push(id);
        if cuts.contains(&id) {
            continue; // 边界：自身（连同 tree）入包，父链截断
        }
        if !ancestors_shown {
            continue; // object:type 非 commit 目标：祖先不入包（LOFS_COMMIT 无 DO_SHOW）
        }
        let (parents, _) = commit_info(repo, id, &mut buf).map_err(FetchError::Internal)?;
        buf.clear();
        for parent in parents {
            if commit_seen.insert(parent) && !haves.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    // 各 commit 的 tree 递归展开（filter 在此落点；tree_walked 复用
    // wants 预扫的同名去重表）。
    let mut filter_exec = req.filter.as_ref().map(FilterExec::new);
    for &commit in &commits {
        let (data, _) = repo
            .odb
            .find(&commit, &mut buf)
            .map_err(|e| FetchError::Internal(anyhow::anyhow!("commit {commit}: {e}")))?;
        let tree = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash)
            .tree_id()
            .map_err(|e| FetchError::Internal(anyhow::anyhow!("commit {commit} decode: {e}")))?;
        buf.clear();
        walk_filtered_tree(
            repo,
            tree,
            0,
            filter_exec.as_mut(),
            &mut tree_walked,
            &mut queued,
            &mut input,
            &mut buf,
        )
        .map_err(FetchError::Internal)?;
    }
    input.extend(commits);

    Ok(FetchPlan { pack_input: input, shallow_update })
}

// ---------------------------------------------------------------------------
// pack 生成：count → entry → bytes 三步管线，流式泵进响应 channel
// ---------------------------------------------------------------------------

/// pack 字节泵：`FromEntriesIter` 的 `std::io::Write` 落点，攒批经
/// mpsc channel 送响应流（blocking 线程内 `blocking_send`）。协商了
/// `side-band-64k` 时按 band 1 帧（≤[`SIDEBAND_CHUNK`] 数据/帧）分帧；
/// 未协商保持 P1 裸字节流，逐字节不变。
struct PackSink {
    tx: mpsc::Sender<Vec<u8>>,
    buf: Vec<u8>,
    side_band: bool,
    /// band 1 帧数据上限：`side-band-64k` = [`SIDEBAND_CHUNK`]、`side-band`
    /// = [`SIDEBAND_CHUNK_SMALL`]（客户端请求哪档按哪档切帧）。
    chunk: usize,
}

impl PackSink {
    const FLUSH_THRESHOLD: usize = 64 * 1024;

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.buf);
        self.tx
            .blocking_send(chunk)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "response closed"))
    }
}

impl Write for PackSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.side_band {
            for data in buf.chunks(self.chunk) {
                let mut frame = Vec::with_capacity(data.len() + 1);
                frame.push(1); // band 1 = pack data
                frame.extend_from_slice(data);
                self.buf.extend(pkt_line(&frame));
            }
        } else {
            self.buf.extend_from_slice(buf);
        }
        if self.buf.len() >= Self::FLUSH_THRESHOLD {
            self.flush_buf()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_buf()
    }
}

/// include-tag 补送：遍历 refs/tags 中带 peel 的 annotated tag，peel 目标
/// 已被 count 管线收入（即确定会打包）时，把整条 tag 链追加进 counts。
/// 对齐 git `pack-objects --include-tag`（gitprotocol-capabilities：tag 的
/// 指向对象被打包则 tag 必须随包）；目标未打包的不送——客户端 MUST 容忍
/// 缺 tag（协议允许服务端忽略 include-tag），宁缺勿滥避免悬挂 tag。
fn augment_counts_with_reachable_tags(
    repo: &GitRepo,
    mut counts: Vec<gix_pack::data::output::Count>,
) -> anyhow::Result<Vec<gix_pack::data::output::Count>> {
    let snap = read_refs(&repo.git_dir)?;
    let packed: HashSet<ObjectId> = counts.iter().map(|c| c.id).collect();
    let mut added = HashSet::new();
    let mut buf = Vec::new();
    for advert in &snap.refs {
        if !advert.name.starts_with("refs/tags/") {
            continue;
        }
        let Some(peeled) = advert.peeled else {
            continue;
        };
        if !packed.contains(&peeled) {
            continue;
        }
        // 沿 tag 链收集对象（tag→tag→…→非 tag 止）；客户端可能已直接
        // want 过链上某 tag，去重避免同一对象重复入包。
        let mut id = advert.oid;
        for _ in 0..16 {
            let (data, _) = repo
                .odb
                .find(&id, &mut buf)
                .map_err(|e| anyhow::anyhow!("object {id}: {e}"))?;
            if data.kind != gix_object::Kind::Tag {
                break;
            }
            if !packed.contains(&id) && added.insert(id) {
                counts.push(gix_pack::data::output::Count {
                    id,
                    entry_pack_location: gix_pack::data::output::count::PackLocation::NotLookedUp,
                });
            }
            id = gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
                .target_id()
                .map_err(|e| anyhow::anyhow!("tag {id} decode: {e}"))?;
        }
    }
    Ok(counts)
}

/// spawn_blocking 内执行：前置 pkt 字节（v0 = shallow-update 段 + ACK/NAK
/// 裸行 / v2 = shallow-info 节 + `packfile` 节头）+ pack 全量流写进
/// channel。前缀恒为裸 pkt-line（不进 band），协商 side-band-64k 时 pack
/// 按 band 1 分帧（帧数据上限 [`SIDEBAND_CHUNK`]）并以 flush pkt 收尾
///（对齐 git upload-pack：ACK/NAK 与节头均为裸行，band 只覆盖 packfile
/// 数据流）；失败走 band 3 发错误行后终止，让客户端拿到明确错误而非静默
/// 断流。未协商保持裸字节流。
fn pump_pack(
    repo: GitRepo,
    input: Vec<ObjectId>,
    tx: mpsc::Sender<Vec<u8>>,
    side_band: bool,
    side_band_chunk: usize,
    include_tag: bool,
    prefix: Vec<u8>,
) {
    let result = (|| -> anyhow::Result<()> {
        // 0) 前缀先发——git upload-pack 在 spawn pack-objects 之前写
        //    shallow-update/ACK/NAK（v0）或节头（v2），pack 管线中途失败经
        //    band 3 报错，客户端看到的是「前缀已发、流中断」。
        let mut sink = PackSink {
            tx: tx.clone(),
            buf: Vec::with_capacity(PackSink::FLUSH_THRESHOLD + 1024),
            side_band,
            chunk: side_band_chunk,
        };
        sink.buf.extend_from_slice(&prefix);
        sink.flush_buf()?;
        let interrupt = AtomicBool::new(false);
        // 1) 数对象：输入已是显式闭包（shallow 截断 + filter 裁剪在
        //    build_fetch_plan 完成），AsIs 逐对象转 count（count 读对象头，
        //    损坏对象在此即炸）。
        let (counts, _outcome) = gix_pack::data::output::count::objects_unthreaded(
            &repo.odb,
            &mut input.into_iter().map(Ok),
            &gix_utils::progress::Discard,
            &interrupt,
            gix_pack::data::output::count::objects::ObjectExpansion::AsIs,
        )
        .map_err(|e| anyhow::anyhow!("pack count failed: {e}"))?;
        // include-tag：以 count 产出的实际打包集合为准补送可达 tag 链
        //（tag 对象不受 filter 影响，git pack-objects --include-tag 同款）。
        let counts = if include_tag {
            augment_counts_with_reachable_tags(&repo, counts)?
        } else {
            counts
        };
        let num_entries = counts.len() as u32;
        // 2) 由 counts 生成 entry 流（PackCopyAndBaseObjects：已有 pack
        //    的对象整段拷贝，loose 对象现压）；thread_limit=1 保证产出
        //    有序。
        let entries = gix_pack::data::output::entry::iter_from_counts(
            counts,
            repo.odb.clone(),
            Box::new(gix_utils::progress::Discard),
            gix_pack::data::output::entry::iter_from_counts::Options {
                thread_limit: Some(1),
                mode: gix_pack::data::output::entry::iter_from_counts::Mode::PackCopyAndBaseObjects,
                allow_thin_pack: false,
                chunk_size: 10,
                version: gix_pack::data::Version::V2,
                compression: Default::default(),
            },
        )
        .map_err(|e| anyhow::anyhow!("pack entries failed: {e}"))?;
        // 3) entry 流写进响应 channel：side-band 路径 pack 字节经 sink 按
        //    band 1 分帧并以 flush 收尾；尾部 20 字节 SHA-1 校验由管线自动
        //    补。
        let entry_chunks = entries.map(|item| item.map(|(_seq, out)| out));
        let pack = gix_pack::data::output::bytes::FromEntriesIter::new(
            entry_chunks,
            sink,
            num_entries,
            gix_pack::data::Version::V2,
            gix_hash::Kind::Sha1,
        );
        for item in pack {
            item.map_err(|e| anyhow::anyhow!("pack write failed: {e}"))?;
        }
        // 迭代到 None 即写完 trailer（含尾部 20 字节 SHA-1 并 flush sink
        // 缓冲）；side-band 路径按 git upload-pack 同款补收尾 flush pkt。
        if side_band {
            tx.blocking_send(PKT_FLUSH.to_vec())
                .map_err(|_| anyhow::anyhow!("response closed before final flush"))?;
        }
        // channel 在 tx drop 后关闭。
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("[potato git] pack generation aborted: {e:#}");
        if side_band {
            // band 3 = 致命错误行（git 同款：出错即发 band 3 后终止流）。
            let mut frame = Vec::with_capacity(e.to_string().len() + 2);
            frame.push(3);
            frame.extend_from_slice(format!("{e}\n").as_bytes());
            let _ = tx.blocking_send(pkt_line(&frame));
        }
        // tx 在此函数返回后 drop，rx 流自然收尾。
    }
}

// ---------------------------------------------------------------------------
// 协议入口（宏 wrapper 调用）
// ---------------------------------------------------------------------------

/// pkt-line ERR 行形态响应（未知 want / 浅克隆不支持等协议层拒绝）。
fn pkt_error_response(message: &str) -> HttpResponse {
    // pkt-line 长度前缀恒 4 hex（单帧数据上限 65515）：客户端参数行原文
    // 进错误串（如 v2 `unexpected line: '<原文>'`）可达 65531+ 字节，
    // `{:04x}` 溢出产出 5 位 hex 畸形帧——回显截断到安全长度并加省略号。
    const MAX_ECHO_BYTES: usize = 128;
    let (message, ellipsis) = if message.len() <= MAX_ECHO_BYTES {
        (message, "")
    } else {
        let mut end = MAX_ECHO_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        (&message[..end], "...")
    };
    let mut body = Vec::with_capacity(message.len() + 16);
    body.extend(pkt_line(format!("ERR {message}{ellipsis}\n").as_bytes()));
    body.extend_from_slice(PKT_FLUSH);
    let mut res = HttpResponse::text("");
    res.body = HttpResponseBody::Data(body);
    res.add_header(
        "Content-Type".into(),
        "application/x-git-upload-pack-result".into(),
    );
    add_git_cache_headers(&mut res);
    res
}

/// handler 拒绝（Err）的状态码映射：无 Authorization 头 → 401 + Basic
/// 挑战（git 客户端弹凭据重试）；带了凭据（哪怕错的）仍拒绝 → 404（与
/// 不存在同形，不暴露仓存在性，避免 401→重试→401 死循环弹窗）。
pub fn auth_reject_response(req: &HttpRequest, err: anyhow::Error) -> HttpResponse {
    eprintln!("[potato git] handler rejected: {err:#}");
    if req.get_header("Authorization").is_none() {
        HttpResponse::unauthorized_basic("git")
    } else {
        HttpResponse::error("Not Found").with_status(404)
    }
}

/// upload-pack POST 请求体 gzip 解压上限（解压产物字节数）：防解压炸弹
///（小体积 gzip 撑出超大明文）。
const GZIP_BODY_MAX: usize = 100 * 1024 * 1024;

/// upload-pack POST 请求体按 `Content-Encoding` 解码：真 git 客户端对
/// 超过 1024 字节的 body 恒发 gzip（remote-curl.c gzip_request，chunked
/// 大请求路径除外），不解压则 git fetch 的日常增量协商必 400。gzip 走
/// MultiGzDecoder 流式解压（超过 [`GZIP_BODY_MAX`] / 解压失败即 Err，入口
/// 回 400）；identity 或无头原样；未知编码无法解读按 Err。
fn decode_upload_body(req: &HttpRequest) -> Result<std::borrow::Cow<'_, [u8]>, ()> {
    let raw: &[u8] = &req.body;
    let Some(enc) = req.get_header("Content-Encoding") else {
        return Ok(std::borrow::Cow::Borrowed(raw));
    };
    let enc = enc.trim();
    if enc.eq_ignore_ascii_case("identity") {
        return Ok(std::borrow::Cow::Borrowed(raw));
    }
    if !enc.eq_ignore_ascii_case("gzip") {
        return Err(());
    }
    use flate2::read::MultiGzDecoder;
    use std::io::Read as _;
    let mut out = Vec::new();
    let mut decoder = MultiGzDecoder::new(raw);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = decoder.read(&mut chunk).map_err(|_| ())?;
        if n == 0 {
            break;
        }
        if out.len() + n > GZIP_BODY_MAX {
            return Err(());
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(std::borrow::Cow::Owned(out))
}

/// v0 单 ack 模式的公共点判定（git upload-pack got_oid 的 has_object 口径
/// ——客户端 have 只会发它从本服务端取得过的历史，服务端对象库存在该
/// 对象即双方共有；对齐本文件 v2 acknowledgments 分支的 odb.contains 判
/// 定）。注意不做 refs 可达性收窄：协商锚点的方向是「have 在服务端历史
/// 之内」，增量 fetch 的 have（旧 tip）是当前 refs 的祖先，按 refs 锚点
/// 沿父链上溯判不到——odb 命中才是 git 语义。
fn is_common(repo: &GitRepo, oid: ObjectId) -> anyhow::Result<bool> {
    Ok(repo.odb.contains(&oid))
}

/// upload-pack 协议引擎（`#[git_clone]` handler 放行后接管）：
/// GET info/refs → pkt-line 广告（v2 头 = 能力广告，否则 v0 refs 广告）；
/// POST git-upload-pack → v2 头走命令分发（ls-refs/fetch），否则 v0
/// want/have/done 解析 → 闭包计算 → pack 流式响应。
pub async fn serve_upload_pack(req: &mut HttpRequest, repo: GitRepo) -> HttpResponse {
    if req.method != HttpMethod::GET && req.method != HttpMethod::POST {
        return HttpResponse::error("Not Found").with_status(404);
    }
    if req.method == HttpMethod::POST
        && !req
            .get_header("Content-Type")
            .is_some_and(|t| t.trim() == "application/x-git-upload-pack-request")
    {
        // git http-backend 的严格 Content-Type 校验（v0/v2 POST 同检；
        // GET 广告分支不校验）。
        return HttpResponse::error("not a git-upload-pack request").with_status(403);
    }
    if client_protocol_version(req) >= 2 {
        return serve_upload_pack_v2(req, repo).await;
    }
    if req.method == HttpMethod::GET {
        // info/refs 广告（service=git-upload-pack 已由分发器判定）。
        return match build_advertisement(&repo, "git-upload-pack") {
            Ok(body) => advertisement_response(
                "application/x-git-upload-pack-advertisement",
                body,
            ),
            Err(e) => {
                eprintln!("[potato git] advertisement failed: {e:#}");
                HttpResponse::error("internal error").with_status(500)
            }
        };
    }
    // POST git-upload-pack。
    let body = match decode_upload_body(req) {
        Ok(body) => body,
        Err(()) => {
            eprintln!("[potato git] request body decode failed (bad/oversized gzip)");
            return HttpResponse::error("bad upload-pack request").with_status(400);
        }
    };
    let parsed = match parse_upload_pack_request(&body) {
        Ok(parsed) => parsed,
        Err(ParseReject::Protocol(msg)) => return pkt_error_response(&msg),
        Err(ParseReject::Malformed) => {
            return HttpResponse::error("bad upload-pack request").with_status(400);
        }
    };
    if parsed.wants.is_empty() {
        return pkt_error_response("no wants in upload-pack request");
    }
    if parsed.side_band && parsed.side_band_64k {
        // gitprotocol-capabilities：客户端 MUST 只发二者之一，服务端 MUST
        // 诊断同求两个 side-band 档为错误。
        return pkt_error_response("multiple side-band capabilities requested");
    }
    // 客户端请求的 side-band 帧档（二者只居其一，上方已互斥诊断）。
    let side_band = parsed.side_band_64k || parsed.side_band;
    let side_band_chunk = if parsed.side_band {
        SIDEBAND_CHUNK_SMALL
    } else {
        SIDEBAND_CHUNK
    };
    // deepen/rev-list 回合即便无 done 也要回 shallow-update 段（git deepen
    // 首回合的 peek-EOF 出口），计划必须先算；纯协商回合（无 deepen）不构
    // 打包闭包——单 ack 应答只依赖公共点判定，全量闭包在此是纯浪费。
    let deepen_round = parsed.depth.is_some() || parsed.rev_list.is_some();
    let plan = if parsed.done || deepen_round {
        match build_fetch_plan(&repo, &parsed) {
            Ok(plan) => Some(plan),
            // git v0 对「对象不存在」与「存在但不可达」同文案（receive_needs 的
            // parse_object 失败与 check_non_tip 均报 not our ref）。
            Err(FetchError::UnknownObject(id) | FetchError::NotOurRef(id)) => {
                return pkt_error_response(&format!("upload-pack: not our ref {id}"));
            }
            Err(FetchError::Protocol(msg)) => return pkt_error_response(&msg),
            Err(FetchError::Internal(e)) => {
                eprintln!("[potato git] closure failed: {e:#}");
                return HttpResponse::error("internal error").with_status(500);
            }
        }
    } else {
        None
    };
    let (tx, rx) = mpsc::channel(4);
    let include_tag = parsed.include_tag;
    if parsed.done {
        let plan = plan.expect("done round always builds a fetch plan");
        // done 回合前缀语义（git get_common_commits done 分支逐行对齐）：
        // 本轮 haves 有公共点时——multi_ack 模式回裸 ACK 行（客户端
        // fetch-pack `while (flushes || multi_ack)` 循环消费），单 ack 模式
        // 不发任何前缀行（plain-ACK 后客户端 flushes=multi_ack=0，ack 循环
        // 整体跳过、应答直入 sideband demux，任何前缀行都会被当 band 码
        // 炸成 "bad band"——真 git 因恒广告 multi_ack 该路径不可达，本服务
        // 端两种模式都保真）；无公共点无条件回裸 NAK（客户端 give-up/空仓
        // 路径 flushes=1 恰好消费一条）。公共点取本轮 haves 按序最后命中者
        // （对齐 last_hex），前缀先于 pack 管线。
        let mut last_common = None;
        for h in &parsed.haves {
            if is_common(&repo, *h).unwrap_or(false) {
                last_common = Some(*h);
            }
        }
        let mut prefix = plan.shallow_update;
        match last_common {
            Some(oid) if parsed.multi_ack_detailed || parsed.multi_ack => {
                prefix.extend(pkt_line(format!("ACK {oid}\n").as_bytes()));
            }
            Some(_) => {}
            None => prefix.extend_from_slice(b"0008NAK\n"),
        }
        tokio::task::spawn_blocking(move || {
            pump_pack(
                repo,
                plan.pack_input,
                tx,
                side_band,
                side_band_chunk,
                include_tag,
                prefix,
            )
        });
    } else {
        // git upload-pack 的 peek-EOF 出口（want_obj 非空且 peek != EOF 才进
        // get_common_commits + create_pack_file）：stateless 无 done 的回合
        // 不启 pack 管线——deepen 首回合只回 shallow-update 段（客户端浅环
        // 读段至 flush 即止，段后任何 NAK/pack 字节都会漏进下一回合流）；
        // 带 have 的协商回合按请求档回 ACK：详尽档每公共点 `ACK <oid>
        // common`、遗留档 `ACK <oid> continue`、单 ack 档仅首个公共点裸 ACK
        // 行；收尾无公共点或 multi_ack 模式恒回裸 NAK（对齐
        // `have_obj.nr == 0 || multi_ack` 口径）。真服务端的 ready 早停
        // （ok_to_give_up）未实现——缺它只多协商几回合，客户端按
        // MAX_IN_VAIN 上限自收束，不影响正确性。
        let mut head = match plan {
            Some(plan) => plan.shallow_update,
            None => Vec::new(),
        };
        let haves = parsed.haves;
        let multi_ack = parsed.multi_ack_detailed || parsed.multi_ack;
        let multi_ack_detailed = parsed.multi_ack_detailed;
        tokio::task::spawn_blocking(move || {
            let mut commons = 0usize;
            for h in &haves {
                if !is_common(&repo, *h).unwrap_or(false) {
                    continue;
                }
                commons += 1;
                if multi_ack_detailed {
                    head.extend(pkt_line(format!("ACK {h} common\n").as_bytes()));
                } else if multi_ack {
                    head.extend(pkt_line(format!("ACK {h} continue\n").as_bytes()));
                } else if commons == 1 {
                    head.extend(pkt_line(format!("ACK {h}\n").as_bytes()));
                }
            }
            // deepen 首回合（无 have）不进 get_common_commits：不发 NAK，
            // 仅 shallow 段收束（客户端按「读到 flush 即段尽」消费）。
            if !haves.is_empty() && (commons == 0 || multi_ack) {
                head.extend_from_slice(b"0008NAK\n");
            }
            if !head.is_empty() {
                let _ = tx.blocking_send(head);
            }
        });
    }
    let mut res = HttpResponse::chunked(rx);
    res.add_header(
        "Content-Type".into(),
        "application/x-git-upload-pack-result".into(),
    );
    add_git_cache_headers(&mut res);
    res
}

// ---------------------------------------------------------------------------
// 协议 v2（upload-pack 面）：能力广告 + ls-refs + fetch 命令
//
// 依据 gitprotocol-v2（git 2.43）与 upload-pack.c / serve.c / ls-refs.c /
// fetch-pack.c / remote-curl.c 源码语义。命令式无状态：每回合自包含
// （wants 每回合重发），服务端零会话状态。
// ---------------------------------------------------------------------------

/// 服务端 agent 串（与 receive-pack 广告同源）。
fn agent_string() -> String {
    format!("potato/{}", env!("CARGO_PKG_VERSION"))
}

/// 客户端请求的协议版本：`Git-Protocol` 头（HTTP 侧 GIT_PROTOCOL 等价物）
/// 内容为冒号分隔的 key=value 串，解析 `version=` 键取最大已识别版本
///（对齐 git determine_protocol_version_server / parse_protocol_version：
/// 仅 "1"/"2" 可识别，其余值按 v0 计）。
fn client_protocol_version(req: &HttpRequest) -> u8 {
    let Some(raw) = req.get_header("Git-Protocol") else {
        return 0;
    };
    let mut version = 0u8;
    for item in raw.trim().split(':') {
        match item.strip_prefix("version=") {
            Some("1") => version = version.max(1),
            Some("2") => version = version.max(2),
            _ => {}
        }
    }
    version
}

/// v2 能力广告：`version 2` pkt + 能力行 + flush。无 `# service` 行
///（git http-backend 仅非 v2 才写 service 行；remote-curl check_smart_http
/// 按首 pkt 分流——首 pkt `version 2` 走 v2，`# service=` 走 v0）。能力集 =
/// agent（与 receive-pack 同串）+ ls-refs=unborn（HEAD 未出生形态可查）+
/// fetch=shallow filter（只广告真支持的；sideband-all / packfile-uris /
/// wait-for-done / ref-in-want 不广告）+ object-format=sha1。
fn build_v2_advertisement() -> Vec<u8> {
    let mut out = Vec::with_capacity(192);
    out.extend(pkt_line(b"version 2\n"));
    out.extend(pkt_line(format!("agent={}\n", agent_string()).as_bytes()));
    out.extend(pkt_line(b"ls-refs=unborn\n"));
    out.extend(pkt_line(b"fetch=shallow filter\n"));
    out.extend(pkt_line(b"object-format=sha1\n"));
    out.extend_from_slice(PKT_FLUSH);
    out
}

/// v2 POST 应答通用形态（Content-Type 与 v0 命令应答同款）。
fn pkt_data_response(body: Vec<u8>) -> HttpResponse {
    let mut res = HttpResponse::text("");
    res.body = HttpResponseBody::Data(body);
    res.add_header(
        "Content-Type".into(),
        "application/x-git-upload-pack-result".into(),
    );
    add_git_cache_headers(&mut res);
    res
}

/// v2 命令请求解析结果：`command=` 键指向的命令 + delim 之后的参数 pkt
///（均按 pkt-line 文本、去尾换行）。
struct V2CommandRequest {
    command: V2Command,
    args: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum V2Command {
    LsRefs,
    Fetch,
}

/// v2 命令请求解析（对齐 serve.c process_request）：命令段 pkt 行
///（command=X + 能力行：agent= 接受忽略、object-format=sha1 校验，其余
/// 未广告键报协议错误）+ delim + 参数段 + flush 收尾。仅 flush 的空请求
/// 按「客户端终止连接」返回 None（git 同款：无应答）。
fn parse_v2_command_request(body: &[u8]) -> Result<Option<V2CommandRequest>, V2Reject> {
    let mut command: Option<V2Command> = None;
    let mut seen_keys = false;
    let mut args: Vec<String> = Vec::new();
    let mut in_args = false;
    let mut saw_flush = false;
    for pkt in iter_v2_pkts(body) {
        let pkt = pkt.map_err(|_| V2Reject::Malformed)?;
        match pkt {
            V2Pkt::Flush => {
                saw_flush = true;
                break;
            }
            V2Pkt::Delim if in_args => {
                // 参数段中再遇 delim：非 flush 终止（git die 同款文案）。
                return Err(V2Reject::Protocol(expected_flush_msg(command)));
            }
            V2Pkt::Delim => in_args = true,
            V2Pkt::Line(line) => {
                let raw = std::str::from_utf8(line).map_err(|_| V2Reject::Malformed)?;
                let text = raw.strip_suffix('\n').unwrap_or(raw);
                if in_args {
                    args.push(text.to_string());
                    continue;
                }
                seen_keys = true;
                if let Some(name) = text.strip_prefix("command=") {
                    if let Some(prev) = command {
                        return Err(V2Reject::Protocol(format!(
                            "command '{name}' requested after already requesting command '{}'",
                            v2_command_name(prev)
                        )));
                    }
                    command = Some(match name {
                        "ls-refs" => V2Command::LsRefs,
                        "fetch" => V2Command::Fetch,
                        _ => return Err(V2Reject::Protocol(format!("invalid command '{name}'"))),
                    });
                } else if text.starts_with("agent=") {
                    // 已广告能力：信息性，接受忽略。
                } else if let Some(fmt) = text.strip_prefix("object-format=") {
                    match fmt {
                        "sha1" => {}
                        "sha256" => {
                            return Err(V2Reject::Protocol(
                                "mismatched object format: server sha1; client sha256".into(),
                            ))
                        }
                        _ => {
                            return Err(V2Reject::Protocol(format!(
                                "unknown object format '{fmt}'"
                            )))
                        }
                    }
                } else {
                    return Err(V2Reject::Protocol(format!("unknown capability '{text}'")));
                }
            }
        }
    }
    if !seen_keys && !in_args {
        // 空请求（仅 flush 或空体）：客户端终止连接，无应答。
        return Ok(None);
    }
    let Some(command) = command else {
        return Err(V2Reject::Protocol("no command requested".into()));
    };
    if !in_args {
        // 命令段以 flush 结束：无参数形态（git：命令从 reader 读到同一
        // flush，等效空参数）。
        return Ok(Some(V2CommandRequest { command, args }));
    }
    if !saw_flush {
        // 参数段须以 flush 收尾（git：expected flush after <command> arguments）。
        return Err(V2Reject::Protocol(expected_flush_msg(Some(command))));
    }
    Ok(Some(V2CommandRequest { command, args }))
}

fn v2_command_name(command: V2Command) -> &'static str {
    match command {
        V2Command::LsRefs => "ls-refs",
        V2Command::Fetch => "fetch",
    }
}

fn expected_flush_msg(command: Option<V2Command>) -> String {
    match command {
        Some(V2Command::LsRefs) => "expected flush after ls-refs arguments".into(),
        Some(V2Command::Fetch) => "expected flush after fetch arguments".into(),
        None => "expected flush after command arguments".into(),
    }
}

/// v2 pkt 分类：0000 flush / 0001 delim / 其余数据行（gitprotocol-v2 特殊
/// pkt 语义；0001 在 v0 解析器里是非法长度，故 v2 走独立切分器）。
enum V2Pkt<'a> {
    Line(&'a [u8]),
    Flush,
    Delim,
}

/// 从 `pos` 起切一条 v2 pkt（0000 flush / 0001 delim / 其余数据行）；
/// 非法长度/截断 bail；命中即推进 `pos`。
fn next_v2_pkt<'a>(body: &'a [u8], pos: &mut usize) -> anyhow::Result<V2Pkt<'a>> {
    if *pos + 4 > body.len() {
        anyhow::bail!("truncated pkt-line length prefix");
    }
    let len = parse_hex4(&body[*pos..*pos + 4])?;
    match len {
        0 => {
            *pos += 4;
            Ok(V2Pkt::Flush)
        }
        1 => {
            *pos += 4;
            Ok(V2Pkt::Delim)
        }
        _ => {
            let len = len as usize;
            if len < 4 || *pos + len > body.len() {
                anyhow::bail!("invalid pkt-line length {len}");
            }
            let out = &body[*pos + 4..*pos + len];
            *pos += len;
            Ok(V2Pkt::Line(out))
        }
    }
}

/// v2 pkt 流式切分迭代器（同 [`PktLineIter`] 的内存口径：逐条产出，不
/// 物化整份请求体的条目表）。
struct V2PktIter<'a> {
    body: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for V2PktIter<'a> {
    type Item = anyhow::Result<V2Pkt<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.body.len() {
            return None;
        }
        Some(next_v2_pkt(self.body, &mut self.pos))
    }
}

fn iter_v2_pkts(body: &[u8]) -> V2PktIter<'_> {
    V2PktIter { body, pos: 0 }
}

/// v2 协议层拒绝形态（ERR pkt-line / HTTP 400 / 内部 500）。
enum V2Reject {
    /// 协议层违规：以 ERR pkt-line 应答（git 服务端 die 前
    /// packet_writer_error 同通道；客户端按 ERR pkt 终止命令）。
    Protocol(String),
    /// 请求体 pkt 结构畸形。
    Malformed,
    /// 服务端内部错误（refs 读取等 IO）。
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for V2Reject {
    fn from(e: anyhow::Error) -> Self {
        V2Reject::Internal(e)
    }
}

/// v2 upload-pack 面：GET info/refs = 能力广告；POST = 命令分发。
/// receive-pack 无论头如何恒走 v0（git 2.43 时代 push 无 v2 形态）。
async fn serve_upload_pack_v2(req: &mut HttpRequest, repo: GitRepo) -> HttpResponse {
    if req.method == HttpMethod::GET {
        return advertisement_response(
            "application/x-git-upload-pack-advertisement",
            build_v2_advertisement(),
        );
    }
    // POST 命令请求体同样按 Content-Encoding 解码（真 git 客户端 v2 fetch
    // 的协商体 >1024 字节同样 gzip）；Content-Type 校验已由 v0 入口先行
    //（本函数仅从 serve_upload_pack 分流进入）。
    let body = match decode_upload_body(req) {
        Ok(body) => body,
        Err(()) => {
            eprintln!("[potato git] request body decode failed (bad/oversized gzip)");
            return HttpResponse::error("bad upload-pack request").with_status(400);
        }
    };
    let parsed = match parse_v2_command_request(&body) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            // 空请求（仅 flush）：客户端终止连接，无应答体（git 同款）。
            return pkt_data_response(Vec::new());
        }
        Err(V2Reject::Protocol(msg)) => return pkt_error_response(&msg),
        Err(V2Reject::Malformed) => {
            return HttpResponse::error("bad upload-pack request").with_status(400);
        }
        Err(V2Reject::Internal(e)) => {
            eprintln!("[potato git] v2 command parse failed: {e:#}");
            return HttpResponse::error("internal error").with_status(500);
        }
    };
    match parsed.command {
        V2Command::LsRefs => match ls_refs_body(&repo, &parsed.args) {
            Ok(body) => pkt_data_response(body),
            Err(V2Reject::Protocol(msg)) => pkt_error_response(&msg),
            Err(V2Reject::Malformed) => {
                HttpResponse::error("bad ls-refs request").with_status(400)
            }
            Err(V2Reject::Internal(e)) => {
                eprintln!("[potato git] ls-refs failed: {e:#}");
                HttpResponse::error("internal error").with_status(500)
            }
        },
        V2Command::Fetch => v2_fetch_response(repo, &parsed.args).await,
    }
}

// ---------------------------------------------------------------------------
// v2 ls-refs 命令（对齐 ls-refs.c）
// ---------------------------------------------------------------------------

/// HEAD 形态：detached（40 hex）或符号引用（`ref: <target>`，oid 为 None
/// 即 unborn——目标 ref 不存在）。
enum HeadInfo {
    Detached(ObjectId),
    Symref { target: String, oid: Option<ObjectId> },
}

fn resolve_head(git_dir: &Path) -> anyhow::Result<Option<HeadInfo>> {
    match std::fs::read_to_string(git_dir.join("HEAD")) {
        Ok(text) => {
            let t = text.trim();
            if let Some(target) = t.strip_prefix("ref: ") {
                let target = target.trim();
                Ok(Some(HeadInfo::Symref {
                    target: target.to_string(),
                    oid: read_single_ref(git_dir, target)?,
                }))
            } else {
                Ok(ObjectId::from_hex(t.as_bytes())
                    .ok()
                    .map(HeadInfo::Detached))
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("read HEAD failed: {e}")),
    }
}

/// ls-refs 参数集（`peel` / `symrefs` / `ref-prefix <prefix>` × N /
/// `unborn`；未知参数按 git die 文案拒绝）。
struct LsRefsParams {
    peel: bool,
    symrefs: bool,
    unborn: bool,
    prefixes: Vec<String>,
}

impl LsRefsParams {
    /// ref_match（ls-refs.c）：无前缀 = 全放行；有前缀 = starts_with 任一
    /// 命中。HEAD 同受过滤（git send_ref 的 ref_match 对 HEAD 生效）。
    fn matches(&self, refname: &str) -> bool {
        self.prefixes.is_empty() || self.prefixes.iter().any(|p| refname.starts_with(p.as_str()))
    }
}

fn parse_ls_refs_args(args: &[String]) -> Result<LsRefsParams, V2Reject> {
    let mut params = LsRefsParams {
        peel: false,
        symrefs: false,
        unborn: false,
        prefixes: Vec::new(),
    };
    for arg in args {
        match arg.as_str() {
            "peel" => params.peel = true,
            "symrefs" => params.symrefs = true,
            "unborn" => params.unborn = true,
            _ => match arg.strip_prefix("ref-prefix ") {
                Some(prefix) => params.prefixes.push(prefix.to_string()),
                None => return Err(V2Reject::Protocol(format!("unexpected line: '{arg}'"))),
            },
        }
    }
    Ok(params)
}

/// ls-refs 应答体：HEAD 首条（send_possibly_unborn_head）+ 前缀过滤后的
/// refs（C locale 序，read_refs 已排）+ flush。属性：`symref-target:<t>`
/// （symrefs 参数 + 符号引用）、`peeled:<oid>`（peel 参数 + annotated tag）、
/// unborn HEAD 形态 `unborn HEAD symref-target:<t>`（unborn + symrefs 双参
/// 数且目标 ref 不存在；其余形态不发 HEAD 行）。refs 读取面不展开符号引用
///（loose/packed 均为直指 oid），symref-target 仅 HEAD 可能出现。
fn ls_refs_body(repo: &GitRepo, args: &[String]) -> Result<Vec<u8>, V2Reject> {
    let params = parse_ls_refs_args(args)?;
    let snap = read_refs(&repo.git_dir).map_err(V2Reject::Internal)?;
    let odb = {
        // peel HEAD 需要 odb（refs peel 已由 read_refs 完成）。
        gix_odb::at(repo.git_dir.join("objects"), gix_hash::Kind::Sha1).map_err(|e| {
            V2Reject::Internal(anyhow::anyhow!("open odb failed: {e}"))
        })?
    };
    let mut out = Vec::with_capacity(256);
    let mut buf = Vec::new();
    let head = resolve_head(&repo.git_dir).map_err(V2Reject::Internal)?;
    if let Some(head) = head {
        match head {
            HeadInfo::Detached(oid) if !oid.is_null() && params.matches("HEAD") => {
                let mut line = format!("{oid} HEAD");
                if let Some(peeled) = peel_attr(&odb, params.peel, oid, &mut buf) {
                    line.push_str(&format!(" peeled:{peeled}"));
                }
                line.push('\n');
                out.extend(pkt_line(line.as_bytes()));
            }
            HeadInfo::Symref { target, oid } => match oid {
                Some(oid) if params.matches("HEAD") => {
                    let mut line = format!("{oid} HEAD");
                    if params.symrefs {
                        line.push_str(&format!(" symref-target:{target}"));
                    }
                    if let Some(peeled) = peel_attr(&odb, params.peel, oid, &mut buf) {
                        line.push_str(&format!(" peeled:{peeled}"));
                    }
                    line.push('\n');
                    out.extend(pkt_line(line.as_bytes()));
                }
                // unborn（HEAD 指向不存在的分支）：unborn + symrefs 双参数
                // 才发（ls-refs.c send_possibly_unborn_head 的 is_null_oid
                // 分支要求 data->unborn && data->symrefs && REF_ISSYMREF）。
                None if params.unborn && params.symrefs && params.matches("HEAD") => {
                    out.extend(
                        pkt_line(format!("unborn HEAD symref-target:{target}\n").as_bytes()),
                    );
                }
                _ => {}
            },
            _ => {}
        }
        buf.clear();
    }
    for advert in &snap.refs {
        if !params.matches(&advert.name) {
            continue;
        }
        let mut line = format!("{} {}", advert.oid, advert.name);
        if params.peel {
            if let Some(peeled) = advert.peeled {
                line.push_str(&format!(" peeled:{peeled}"));
            }
        }
        line.push('\n');
        out.extend(pkt_line(line.as_bytes()));
    }
    out.extend_from_slice(PKT_FLUSH);
    Ok(out)
}

/// peel 属性（peel 参数开启且对象为 annotated tag 时返回 peel 目标）。
fn peel_attr(
    odb: &gix_odb::Handle,
    enabled: bool,
    oid: ObjectId,
    buf: &mut Vec<u8>,
) -> Option<ObjectId> {
    if !enabled {
        return None;
    }
    let peeled = peel_to_non_tag(odb, oid, buf).ok()?;
    (peeled != oid).then_some(peeled)
}

// ---------------------------------------------------------------------------
// v2 fetch 命令（对齐 upload-pack.c upload_pack_v2 状态机）
// ---------------------------------------------------------------------------

/// v2 fetch 应答（upload_pack_v2 状态机的 stateless 单回合形态）：
///
/// - 无 want（且无 wait-for-done）→ 空应答体（git：FETCH_DONE 无输出）。
/// - 未发 done 的协商回合 → `acknowledgments` 节：发前先按参数期校验 want
///   存在性（git process_args 的 parse_object 时点），随后对每条 have 中
///   服务端存在的对象回 `ACK <oid>`（process_haves：仅查对象存在），全无
///   公共对象回 `NAK`；无 ready（git 的 ok_to_give_up 优化，服务端 MAY
///   不发——客户端继续补 have 或改发 done），按文法以 flush 收束、不得再
///   跟其他节（fetch-pack.c process_ack 的 no-ready 分支强制）。
/// - 发 done 的回合（acknowledgments 节按文法强制省略）→ `shallow-info`
///   节（shallow 边界任一参与时；内容复用 v0 引擎的边界计算）+
///   `packfile` 节（节头裸 pkt + pack 恒 side-band-64k 分帧 + 收尾 flush，
///   gitprotocol-v2：packfile 数据恒按 side-band 复用）。
///
/// include-tag / ofs-delta / filter / deepen 各参数语义与 v0 引擎等价
///（build_fetch_plan 复用），stateless 每回合自包含。
async fn v2_fetch_response(repo: GitRepo, args: &[String]) -> HttpResponse {
    // v2 参数行无 flush 形态（delim/flush 已在命令分发层消费），包装成
    // 全 Some 行喂共享解析器。
    let arg_lines = args
        .iter()
        .map(|s| Ok::<_, anyhow::Error>(Some(s.as_bytes())));
    let fargs = match parse_fetch_arg_lines(arg_lines, true) {
        Ok(req) => req,
        Err(ParseReject::Protocol(msg)) => return pkt_error_response(&msg),
        Err(ParseReject::Malformed) => {
            return HttpResponse::error("bad fetch request").with_status(400);
        }
    };
    if fargs.wants.is_empty() && !fargs.wait_for_done {
        // 对齐 git：无 want 且无 wait-for-done 即 FETCH_DONE，无响应体。
        return pkt_data_response(Vec::new());
    }
    if !fargs.done {
        // 协商回合：acknowledgments 节（want 存在性为参数期校验，git 同款
        // 时点；ERR 即终止）。
        for &w in &fargs.wants {
            if !repo.odb.contains(&w) {
                return pkt_error_response(&format!("upload-pack: not our ref {w}"));
            }
        }
        let mut body = Vec::new();
        body.extend(pkt_line(b"acknowledgments\n"));
        let mut common = 0usize;
        for h in &fargs.haves {
            if repo.odb.contains(h) {
                common += 1;
                body.extend(pkt_line(format!("ACK {h}\n").as_bytes()));
            }
        }
        if common == 0 {
            body.extend(pkt_line(b"NAK\n"));
        }
        body.extend_from_slice(PKT_FLUSH);
        return pkt_data_response(body);
    }
    // done 回合：want 存在性 + 闭包 + 浅边界（v2 形态差异在
    // build_fetch_plan 内按 req.v2 分流）。
    let plan = match build_fetch_plan(&repo, &fargs) {
        Ok(plan) => plan,
        // v2 与 v0 同文案（git parse_want 的 packet_writer_error）。
        Err(FetchError::UnknownObject(id) | FetchError::NotOurRef(id)) => {
            return pkt_error_response(&format!("upload-pack: not our ref {id}"));
        }
        Err(FetchError::Protocol(msg)) => return pkt_error_response(&msg),
        Err(FetchError::Internal(e)) => {
            eprintln!("[potato git] closure failed: {e:#}");
            return HttpResponse::error("internal error").with_status(500);
        }
    };
    let (tx, rx) = mpsc::channel(4);
    // packfile 节：节头裸 pkt + pack side-band-64k 分帧（v2 强制）+ 收尾
    // flush（pump_pack 的 side_band 分帧路径）。done 回合无 ACK/NAK。
    let mut prefix = plan.shallow_update;
    prefix.extend(pkt_line(b"packfile\n"));
    tokio::task::spawn_blocking(move || {
        pump_pack(
            repo,
            plan.pack_input,
            tx,
            true,
            SIDEBAND_CHUNK,
            fargs.include_tag,
            prefix,
        )
    });
    let mut res = HttpResponse::chunked(rx);
    res.add_header(
        "Content-Type".into(),
        "application/x-git-upload-pack-result".into(),
    );
    add_git_cache_headers(&mut res);
    res
}

// ---------------------------------------------------------------------------
// receive-pack：push 引擎（P3）
// ---------------------------------------------------------------------------

/// receive-pack 服务端能力集（广告即承诺，全部实现）：report-status（v1
/// 状态报告）、delete-refs、ofs-delta（收包索引原生支持）、side-band-64k
/// （报告按 band 1 分帧）、no-thin（协议要求：receive-pack 默认被假定
/// 支持 thin 包，不接收必须广告此能力令客户端禁发，见
/// gitprotocol-capabilities）、atomic、push-options、quiet（本引擎恒无
/// 进度输出，广告即天然满足）。agent 串与 upload-pack 侧同源（两面广告
/// 均按协议惯例附版本串）。
const RECEIVE_CAPS: &str = concat!(
    "report-status delete-refs ofs-delta side-band-64k no-thin atomic push-options quiet agent=potato/",
    env!("CARGO_PKG_VERSION")
);

/// receive-pack POST 请求体解析结果（`pack` 为命令段（及可选 push-options
/// 段）之后的裸 packfile 字节；delete-only 请求按协议不发 pack → None）。
struct ReceiveRequest {
    commands: Vec<PushCommand>,
    caps: Vec<String>,
    /// 客户端请求 atomic 语义。
    atomic: bool,
    push_options: Vec<String>,
    pack: Option<Vec<u8>>,
}

/// 解析一条命令行（定长切分：`<40hex> SP <40hex> SP <refname>`，refname
/// 允许含空格——与 git 同为位置切分，不用空格 split）。
fn parse_command_line(line: &[u8]) -> anyhow::Result<PushCommand> {
    if line.len() < 82 || line[40] != b' ' || line[81] != b' ' {
        anyhow::bail!("malformed command line");
    }
    Ok(PushCommand {
        old_oid: ObjectId::from_hex(&line[..40]).map_err(|_| anyhow::anyhow!("bad old oid"))?,
        new_oid: ObjectId::from_hex(&line[41..81])
            .map_err(|_| anyhow::anyhow!("bad new oid"))?,
        refname: String::from_utf8(line[82..].to_vec())
            .map_err(|_| anyhow::anyhow!("non-utf8 refname"))?,
    })
}

/// 从请求体解析 receive-pack 请求：命令列表（首条 NUL 后挂客户端能力集）
/// 以 flush 收尾，广告了 push-options 且客户端请求时再接 push-options 段
/// 与裸 packfile。`shallow` 行（浅客户端的 graft 边界声明）按协议出现在
/// 命令列表前，跳过不拒绝；push-cert 为未广告能力（客户端违约）视为畸形。
fn parse_receive_request(body: &[u8]) -> anyhow::Result<ReceiveRequest> {
    let mut commands = Vec::new();
    let mut caps = Vec::new();
    let mut pos = 0;
    let mut first = true;
    // 命令列表：flush 结束。
    loop {
        if pos + 4 > body.len() {
            anyhow::bail!("truncated pkt-line length prefix");
        }
        let len = parse_hex4(&body[pos..pos + 4])? as usize;
        if len == 0 {
            pos += 4;
            break;
        }
        if len < 4 || pos + len > body.len() {
            anyhow::bail!("invalid pkt-line length {len}");
        }
        let line = &body[pos + 4..pos + len];
        pos += len;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        // 首条命令 NUL 后挂客户端能力集；shallow 行在命令列表前（先于命令
        // 出现，不占 `first`——真 git read_head_info 对 shallow 行 continue
        // 后继续等首条命令）。
        let (cmd_line, caps_part) = match line.iter().position(|&b| b == 0) {
            Some(i) => (&line[..i], Some(&line[i + 1..])),
            None => (line, None),
        };
        if cmd_line.starts_with(b"shallow ") {
            // 浅客户端的 graft 边界声明：git 默认配置（receive.shallowUpdate
            // =false）不据此拒绝推送——推送闭包完整性由服务端连通性检查
            // 把关（客户端边界之下的历史由服务端已有对象补齐）。
            continue;
        }
        if first {
            first = false;
            if let Some(caps_bytes) = caps_part {
                // cap_list 允许前导空格（gitprotocol-http 语法）。
                let text = std::str::from_utf8(caps_bytes)
                    .map_err(|_| anyhow::anyhow!("non-ascii caps"))?;
                caps = text.split(' ').filter(|s| !s.is_empty()).map(str::to_string).collect();
            }
        }
        if cmd_line.starts_with(b"push-cert") {
            anyhow::bail!("push-cert not advertised");
        }
        commands.push(parse_command_line(cmd_line)?);
    }
    // push-options 段：客户端请求了能力才解析（主体为 flush 终止的
    // pkt-line 序列，可为空）。
    let mut push_options = Vec::new();
    if caps.iter().any(|c| c == "push-options") {
        while pos < body.len() {
            if pos + 4 > body.len() {
                anyhow::bail!("truncated pkt-line length prefix in push-options");
            }
            let len = parse_hex4(&body[pos..pos + 4])? as usize;
            if len == 0 {
                pos += 4;
                break;
            }
            if len < 4 || pos + len > body.len() {
                anyhow::bail!("invalid pkt-line length {len} in push-options");
            }
            let line = &body[pos + 4..pos + len];
            pos += len;
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            push_options.push(
                String::from_utf8(line.to_vec())
                    .map_err(|_| anyhow::anyhow!("non-utf8 push option"))?,
            );
        }
    }
    let pack = if pos < body.len() { Some(body[pos..].to_vec()) } else { None };
    let atomic = caps.iter().any(|c| c == "atomic");
    Ok(ReceiveRequest {
        commands,
        caps,
        atomic,
        push_options,
        pack,
    })
}

/// refname 合法性（git check_refname_format 子集）：须 `refs/` 前缀——
/// 推送 HEAD 同样落此拒绝，对齐 git 的 "funny refname"；组件非空、不以
/// `.` 开头、不以 `.` 或 `.lock` 结尾，全名不含 `..` 与 `@{`，无 ASCII
/// 控制字符/空格/DEL/`~^:?*[\`，UTF-8 多字节允许（对齐 git 的非 ASCII
/// 分支名）。
fn valid_refname(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("refs/") else {
        return false;
    };
    if rest.is_empty() || name.contains("..") || name.contains("@{") {
        return false;
    }
    name.split('/').all(|component| {
        !component.is_empty()
            && !component.starts_with('.')
            && !component.ends_with(".lock")
            && !component.ends_with('.')
            && component.bytes().all(|b| {
                b >= 0x80 || ((0x21..=0x7e).contains(&b) && !matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'))
            })
    })
}

/// 单对象子引用展开（闭包遍历共用）：commit → tree + 父链（浅边界 commit
/// 按 git graft 语义视为无父）、tree → 条目（gitlink/子模块 commit 对象
/// 不入闭包——git 同样不要求子模块对象在服务端存在）、tag → 目标链、
/// blob → 空。解码失败报 Err（调用侧决定按拒绝处理还是种子遍历静默跳过）。
fn object_child_ids(
    kind: gix_object::Kind,
    data: &[u8],
    object_hash: gix_hash::Kind,
    id: ObjectId,
    shallow: &[ObjectId],
) -> anyhow::Result<Vec<ObjectId>> {
    let mut out = Vec::new();
    match kind {
        gix_object::Kind::Commit => {
            let mut commit = gix_object::CommitRefIter::from_bytes(data, object_hash);
            let tree = commit
                .tree_id()
                .map_err(|e| anyhow::anyhow!("commit {id} decode failed: {e}"))?;
            out.push(tree);
            if !shallow.contains(&id) {
                out.extend(commit.parent_ids());
            }
        }
        gix_object::Kind::Tree => {
            for entry in gix_object::TreeRefIter::from_bytes(data, object_hash) {
                let entry =
                    entry.map_err(|e| anyhow::anyhow!("tree {id} decode failed: {e}"))?;
                if entry.mode.is_commit() {
                    continue; // gitlink
                }
                out.push(entry.oid.to_owned());
            }
        }
        gix_object::Kind::Tag => {
            let target = gix_object::TagRefIter::from_bytes(data, object_hash)
                .target_id()
                .map_err(|e| anyhow::anyhow!("tag {id} decode failed: {e}"))?;
            out.push(target);
        }
        gix_object::Kind::Blob => {}
    }
    Ok(out)
}

/// 现有 refs 可达对象集（连通性检查的 seen 种子）：从全部 ref tip 出发
/// 沿父链/tree 展开，浅仓按服务端 shallow 边界截断父链。新 push 的闭包
/// 遍历遇种子即截断——对齐 git check_connected 的「已有历史不重走」，
/// 深仓 push 的遍历复杂度从 O(全仓历史) 降到 O(推送新增闭包)。
/// 不引入缓存（每次 push 现算，语义与 git 的临时批内标记一致）。
fn collect_existing_objects(
    odb: &gix_odb::Handle,
    git_dir: &Path,
) -> anyhow::Result<HashSet<ObjectId>> {
    let shallow = read_shallow_file(git_dir)?;
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    // 种子是性能与浅仓截断层面的优化：读不出（如 packed-refs 损坏）时退化
    // 为全量闭包校验（更严格），不因此上抛 500——CAS 面以 per-ref ng 兜底。
    let seed_tips: Vec<ObjectId> = match read_ref_map(git_dir) {
        Ok(map) => map.into_values().collect(),
        Err(e) => {
            eprintln!("[potato git] seed refs unavailable, full closure check: {e:#}");
            Vec::new()
        }
    };
    for id in seed_tips {
        if visited.insert(id) {
            queue.push_back(id);
        }
    }
    let mut buf = Vec::new();
    while let Some(id) = queue.pop_front() {
        // ref tip 缺失/损坏属仓的既有状态：该子树本就不可用，跳过不阻断
        // push（不作为本次推送连通性的失败依据）。
        let children = match odb.find(&id, &mut buf) {
            Ok((data, _)) => object_child_ids(data.kind, data.data, data.object_hash, id, &shallow)
                .inspect_err(|e| eprintln!("[potato git] existing-ref walk {id} skipped: {e:#}"))
                .unwrap_or_default(),
            Err(_) => {
                buf.clear();
                continue;
            }
        };
        buf.clear();
        for child in children {
            if visited.insert(child) {
                queue.push_back(child);
            }
        }
    }
    Ok(visited)
}

/// 全对象连通性检查：从 new-oid 出发遍历可达闭包（commit 父链与 tree、
/// tree 的 tree/blob 条目、tag 目标链），任一对象缺失即 false。`existing`
/// 为现有 refs 可达对象集（种子），遍历遇之即截断（不重走已有历史）；
/// 浅仓按服务端 shallow 边界做 graft（边界 commit 无父，向浅仓 push 基于
/// 边界的后续历史不再被误拒）。对象内容畸形（解码失败）报 Err。
fn object_closure_present(
    odb: &gix_odb::Handle,
    root: ObjectId,
    existing: &HashSet<ObjectId>,
    shallow: &[ObjectId],
) -> anyhow::Result<bool> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut buf = Vec::new();
    visited.insert(root);
    queue.push_back(root);
    while let Some(id) = queue.pop_front() {
        // seen 截断：现有历史视为完整（git check_connected 的批内可达标记）
        if existing.contains(&id) {
            continue;
        }
        let Ok((data, _)) = odb.find(&id, &mut buf) else {
            return Ok(false);
        };
        let children = object_child_ids(data.kind, data.data, data.object_hash, id, shallow)?;
        buf.clear();
        for child in children {
            if visited.insert(child) {
                queue.push_back(child);
            }
        }
    }
    Ok(true)
}

/// 收包隔离区（对齐 git quarantine 的核心收益）：pack 先索引进
/// `<git_dir>/objects/tmp-potato-quarantine-<唯一后缀>/`，该目录自带
/// `info/alternates` 指回主对象库——以隔离目录为根打开的 odb 句柄既见
/// 新包对象也见主库已有对象（连通性检查用）；检查全过才把 pack/idx
/// rename 进 `objects/pack`（migrate），被拒 push 的孤儿对象随目录删除，
/// 不在主 odb 堆积。
struct PackQuarantine {
    /// 隔离目录（objects 的临时子目录，与主 objects 同文件系统，rename 迁移）。
    dir: PathBuf,
    data_path: Option<PathBuf>,
    index_path: Option<PathBuf>,
}

impl PackQuarantine {
    fn setup(git_dir: &Path) -> anyhow::Result<Self> {
        let objects = git_dir.join("objects");
        let dir = objects.join(format!("tmp-potato-quarantine-{}", tmp_suffix()));
        std::fs::create_dir_all(dir.join("pack"))?;
        std::fs::create_dir_all(dir.join("info"))?;
        // alternates 指回主对象库（绝对形态，规避隔离目录生命周期内的
        // 相对路径歧义）；alternates 侧只读，写路径仍只落主库。
        let main = objects.canonicalize().unwrap_or(objects);
        std::fs::write(dir.join("info").join("alternates"), format!("{}\n", main.display()))?;
        Ok(Self {
            dir,
            data_path: None,
            index_path: None,
        })
    }

    /// combined odb：隔离目录为根（新 pack 在此）+ alternates 指主库
    /// （已有对象），连通性检查专用。
    fn combined_odb(&self) -> anyhow::Result<gix_odb::Handle> {
        let mut odb = gix_odb::at(self.dir.clone(), gix_hash::Kind::Sha1)?;
        odb.prevent_pack_unload();
        Ok(odb)
    }

    /// 迁移：pack/idx rename 进主 `objects/pack`，隔离目录整体清除
    /// （.keep 不随迁 = 放行 gc 收编孤儿包，对象是否被引用由 ref 写入定）。
    fn migrate(self) -> anyhow::Result<()> {
        let dest = self.dir.parent().unwrap().join("pack");
        let files: Vec<&PathBuf> = [self.index_path.as_ref(), self.data_path.as_ref()]
            .into_iter()
            .flatten()
            .collect();
        for src in files {
            let Some(name) = src.file_name() else {
                continue;
            };
            let target = dest.join(name);
            // pack-<sha> 名字取自内容：目标已存在即同内容已在库（重复
            // push 同一 pack），源留隔离目录随清理消失即可（Windows rename
            // 不覆盖已存在目标，必须显式让路）。
            if target.exists() {
                continue;
            }
            std::fs::rename(src, &target)
                .map_err(|e| anyhow::anyhow!("migrate {} failed: {e}", src.display()))?;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }

    /// 丢弃隔离区（连通性检查未过/迁移失败）：孤儿对象随目录一起消失，
    /// 主 odb 不留痕。
    fn discard(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 收包落盘：pack 索引进隔离区（见 [`PackQuarantine`]，Verify 模式自带
/// CRC32 校验）。thin 基查找源在解包现场重开主库句柄——请求开始时的
/// 句柄对并发新落盘的 pack 不可见，现场重开即见最新盘面。解包失败时
/// 隔离区已随 discard 清理。
fn index_pack_into_quarantine(repo: &GitRepo, pack: &[u8]) -> anyhow::Result<PackQuarantine> {
    let mut q = PackQuarantine::setup(&repo.git_dir)?;
    let res = (|| -> anyhow::Result<()> {
        let mut reader = std::io::Cursor::new(pack);
        let interrupt = AtomicBool::new(false);
        let mut progress = gix_utils::progress::Discard;
        let mut thin_base = gix_odb::at(repo.git_dir.join("objects"), gix_hash::Kind::Sha1)?;
        thin_base.prevent_pack_unload();
        let outcome = gix_pack::Bundle::write_to_directory(
            &mut reader,
            Some(&q.dir.join("pack")),
            &mut progress,
            &interrupt,
            Some(thin_base),
            gix_hash::Kind::Sha1,
            gix_pack::bundle::write::Options::default(),
        )
        .map_err(|e| anyhow::anyhow!("index-pack failed: {e}"))?;
        q.index_path = outcome.index_path;
        q.data_path = outcome.data_path;
        Ok(())
    })();
    match res {
        Ok(()) => Ok(q),
        Err(e) => {
            q.discard();
            Err(e)
        }
    }
}

/// 临时文件原子落盘：写 `<目标>.<唯一后缀>` → fsync 文件 → rename 到目标
/// （对齐 git 的关键 ref 数据落盘纪律：rename 前内容必须已在盘上，崩溃
/// 不留半截值，读者只见旧值或新值之一）；失败清理临时文件。唯一后缀
/// （原子计数 + pid）保证同进程并发互不踩名。
fn atomic_write(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut tmp_os = target.as_os_str().to_owned();
    tmp_os.push(format!(".{}", tmp_suffix()));
    let tmp = PathBuf::from(tmp_os);
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        std::fs::rename(&tmp, target)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 写 loose ref（建/更新）：经 [`atomic_write`] 原子落盘。loose 文件对
/// 同名 packed-refs 条目天然覆盖（读取面 loose 优先）。
fn write_loose_ref(git_dir: &Path, refname: &str, oid: &ObjectId) -> std::io::Result<()> {
    let path = git_dir.join(refname);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(&path, format!("{oid}\n").as_bytes())
}

/// 重写 packed-refs：剔除谓词命中的 ref 组（ref 行 + 其 `^`peel 续行，
/// 注释头保留）。无文件时不动作；有剔除时经临时文件原子换名。
/// 返回是否发生剔除。
fn rewrite_packed_refs(git_dir: &Path, drop: &dyn Fn(&str) -> bool) -> anyhow::Result<bool> {
    let path = git_dir.join("packed-refs");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => anyhow::bail!("read packed-refs failed: {e}"),
    };
    let mut out = String::with_capacity(text.len());
    let mut dropping = false;
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        if bare.starts_with('#') || bare.starts_with('^') {
            // peel 续行跟随其 ref 行去留；注释头恒保留。
            if dropping && bare.starts_with('^') {
                continue;
            }
            out.push_str(line);
            continue;
        }
        if let Some((_, name)) = bare.split_once(' ') {
            if drop(name) {
                dropping = true;
                changed = true;
                continue;
            }
        }
        dropping = false;
        out.push_str(line);
    }
    if changed {
        // 唯一临时名 + fsync + rename（atomic_write）：并发删除互不覆盖，
        // 读者不见撕裂文件。
        atomic_write(&path, out.as_bytes())?;
    }
    Ok(changed)
}

/// 删 ref：先重写 packed-refs（失败即整体未动、无损——loose 影子形态下
/// ref 值不会被「失败」的删除改变），成功后再删 loose（含空目录修剪；
/// 此步失败则 ref 仍以 loose 值存活，ng 与实际一致）。两者都清——只删
/// loose 会让 packed 旧值复活。
fn delete_ref(git_dir: &Path, refname: &str) -> anyhow::Result<()> {
    rewrite_packed_refs(git_dir, &|name| name == refname)?;
    let path = git_dir.join(refname);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            // 修剪删空后的父目录（截至 refs/ 根，静默失败无碍）。
            let refs_root = git_dir.join("refs");
            let mut parent = path.parent();
            while parent.is_some_and(|p| p.starts_with(&refs_root) && p != refs_root) {
                if std::fs::remove_dir(parent.unwrap()).is_err() {
                    break;
                }
                parent = parent.unwrap().parent();
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => anyhow::bail!("delete loose ref {refname} failed: {e}"),
    }
    Ok(())
}

fn apply_command(git_dir: &Path, cmd: &PushCommand) -> anyhow::Result<()> {
    if cmd.is_delete() {
        delete_ref(git_dir, &cmd.refname)
    } else {
        write_loose_ref(git_dir, &cmd.refname, &cmd.new_oid)
            .map_err(|e| anyhow::anyhow!("write ref {} failed: {e}", cmd.refname))
    }
}

/// atomic apply 的回滚快照：涉及 ref 的旧 loose 内容 + packed-refs 原文。
struct ApplyRollback {
    packed_refs: Option<String>,
    loose: Vec<(String, Option<Vec<u8>>)>,
}

fn capture_rollback(git_dir: &Path, refnames: &[String]) -> anyhow::Result<ApplyRollback> {
    let packed_refs = std::fs::read_to_string(git_dir.join("packed-refs")).ok();
    let loose = refnames
        .iter()
        .map(|name| (name.clone(), std::fs::read(git_dir.join(name)).ok()))
        .collect();
    Ok(ApplyRollback { packed_refs, loose })
}

/// 回滚快照还原：逐项失败均记日志（refname + 错误，静默吞错会让「声称
/// 已回滚」与盘面脱节），失败项数汇总一行。
fn restore_rollback(git_dir: &Path, snap: &ApplyRollback) {
    let mut failed = 0usize;
    for (name, content) in &snap.loose {
        let path = git_dir.join(name);
        let res = match content {
            Some(bytes) => {
                if let Some(parent) = path.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        eprintln!("[potato git] rollback {name}: mkdir parent failed: {e}");
                        failed += 1;
                        continue;
                    }
                }
                std::fs::write(&path, bytes)
            }
            None => match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        };
        if let Err(e) = res {
            eprintln!("[potato git] rollback ref {name} restore failed: {e}");
            failed += 1;
        }
    }
    let res = match &snap.packed_refs {
        Some(text) => std::fs::write(git_dir.join("packed-refs"), text),
        None => match std::fs::remove_file(git_dir.join("packed-refs")) {
            Ok(()) => Ok(()),
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
    };
    if let Err(e) = res {
        eprintln!("[potato git] rollback packed-refs restore failed: {e}");
        failed += 1;
    }
    if failed > 0 {
        eprintln!(
            "[potato git] atomic rollback finished with {failed} restore error(s); refs may deviate from the pre-push snapshot"
        );
    }
}

/// push 处理结果：unpack 状态（None = ok）+ 与命令顺序对齐的每条受理
/// 结果（None = ok，Some = ng 原因）。
struct PushOutcome {
    unpack_status: Option<String>,
    commands: Vec<PushCommand>,
    results: Vec<Option<String>>,
}

/// `<git_dir>/config` 的 `[core] bare` 极简读取（git bool 字面量全集）；
/// 文件缺失/未设/不可解析 → None。
fn read_core_bare(git_dir: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_core = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_core = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .eq_ignore_ascii_case("core");
            continue;
        }
        if !in_core {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("bare") {
                return match value.trim().to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" | "1" => Some(true),
                    "false" | "no" | "off" | "0" | "" => Some(false),
                    _ => None,
                };
            }
        }
    }
    None
}

/// 是否裸仓：config `[core] bare` 优先（git init/clone 都显式写入），
/// 未设时按 git_dir 目录名推断——工作树 `.git` 形态为 non-bare，其余按
/// 裸仓处理。
fn is_bare_repo(git_dir: &Path) -> bool {
    match read_core_bare(git_dir) {
        Some(bare) => bare,
        None => git_dir.file_name().map(|n| n != ".git").unwrap_or(true),
    }
}

/// 检出分支保护（receive.denyCurrentBranch 默认 refuse 语义）：non-bare
/// 仓且 HEAD symref 指向 refs/heads/X 时，更新 X → "branch is currently
/// checked out"、删 X → "deletion of the current branch prohibited"
/// （文案对齐 git）。HEAD 为 detached（40 hex）或指向别处 → 不限制。
fn deny_current_branch_reason(git_dir: &Path, cmd: &PushCommand) -> Option<String> {
    if is_bare_repo(git_dir) {
        return None;
    }
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let target = head.trim().strip_prefix("ref: ")?.trim();
    if target != cmd.refname {
        return None;
    }
    Some(if cmd.is_delete() {
        "deletion of the current branch prohibited".into()
    } else {
        "branch is currently checked out".into()
    })
}

/// push 引擎主流程（spawn_blocking 内执行），检查链对齐 git receive-pack
/// 顺序：重复 refname → refname → unpack（隔离区）→ 连通性 → migrate →
/// pre-receive → CAS → 检出分支保护 → apply（atomic 全有全无）→
/// post-receive。错误串对齐 git 语义（浅客户端的 shallow 行不拒绝，
/// 闭包完整性由连通性检查把关）。pre-receive 起全程持 per-repo 写锁
/// （std Mutex 短临界区，本函数整体跑在 spawn_blocking 不跨 await），
/// CAS 读值与 apply 落盘之间的 TOCTOU 由锁消除。
fn process_push(repo: &GitRepo, parsed: ReceiveRequest) -> anyhow::Result<PushOutcome> {
    let mut outcome = PushOutcome {
        unpack_status: None,
        commands: parsed.commands,
        results: Vec::new(),
    };
    let cmds = &outcome.commands;
    outcome.results = vec![None; cmds.len()];

    // 0) 同一 push 内重复 refname：对齐 git receive 阶段的
    //    "multiple updates for ref"（重复者标 ng，其余命令不受影响）。
    {
        let mut seen = HashSet::new();
        let mut duplicated: HashSet<&str> = HashSet::new();
        for cmd in cmds {
            if !seen.insert(cmd.refname.as_str()) {
                duplicated.insert(cmd.refname.as_str());
            }
        }
        for (cmd, status) in cmds.iter().zip(outcome.results.iter_mut()) {
            if duplicated.contains(cmd.refname.as_str()) {
                *status = Some("multiple updates for ref".into());
            }
        }
    }
    // 1) refname 合法性（含 HEAD → funny refname）。
    for (cmd, status) in cmds.iter().zip(outcome.results.iter_mut()) {
        if !valid_refname(&cmd.refname) {
            *status = Some("funny refname".into());
        }
    }
    // 2) unpack：协议规定含 create/update 命令必须随包（服务端已有全部
    //    对象时空包合法），delete-only 不发包。pack 先索引进隔离区——
    //    连通性检查过才迁入主对象库，被拒 push 不在主 odb 留孤儿对象。
    let need_pack = cmds.iter().any(|c| !c.is_delete());
    let mut odb_opt = None;
    let mut quarantine: Option<PackQuarantine> = None;
    let mut unpacked = match parsed.pack {
        Some(pack) if need_pack || !pack.is_empty() => {
            match index_pack_into_quarantine(repo, &pack) {
                Ok(q) => match q.combined_odb() {
                    // combined odb：隔离区新 pack 对象 + 主库已有对象均可见
                    Ok(odb) => {
                        odb_opt = Some(odb);
                        quarantine = Some(q);
                        true
                    }
                    Err(e) => {
                        q.discard();
                        eprintln!("[potato git] quarantine odb open failed: {e:#}");
                        outcome.unpack_status = Some("failed to open quarantine objects".into());
                        false
                    }
                },
                Err(e) => {
                    outcome.unpack_status = Some(
                        format!("{e:#}")
                            .lines()
                            .next()
                            .unwrap_or("unpack failed")
                            .to_string(),
                    );
                    false
                }
            }
        }
        None if need_pack => {
            outcome.unpack_status = Some("pack missing".into());
            false
        }
        _ => true,
    };
    if !unpacked {
        // unpack 失败对齐 git：全部命令（含 delete）置 unpacker error，
        // 不执行任何 apply。
        for status in outcome.results.iter_mut() {
            if status.is_none() {
                *status = Some("unpacker error".into());
            }
        }
    }
    // 3) 连通性检查（仅 unpack 成功时有 combined odb 可查）：seen 种子
    //    （现有 refs 可达对象，遇之截断）+ 服务端 shallow graft。对齐 git
    //    check_connected 的批级语义：任一命令闭包不完整（含对象内容畸形的
    //    内部错误，记日志不上抛 500）→ 全部命令（含 delete）
    //    "missing necessary objects"，隔离区整体丢弃，短路到报告。
    if let Some(odb) = &odb_opt {
        let existing = collect_existing_objects(odb, &repo.git_dir)?;
        let shallow = read_shallow_file(&repo.git_dir)?;
        let mut closure_ok = true;
        for (i, cmd) in cmds.iter().enumerate() {
            if outcome.results[i].is_some() {
                continue;
            }
            if cmd.is_delete() {
                continue;
            }
            match object_closure_present(odb, cmd.new_oid, &existing, &shallow) {
                Ok(true) => {}
                Ok(false) => closure_ok = false,
                Err(e) => {
                    eprintln!("[potato git] connectivity check of {} failed: {e:#}", cmd.new_oid);
                    closure_ok = false;
                }
            }
        }
        if !closure_ok {
            for status in outcome.results.iter_mut() {
                if status.is_none() {
                    *status = Some("missing necessary objects".into());
                }
            }
            if let Some(q) = quarantine.take() {
                q.discard();
            }
            unpacked = false;
        }
    }
    // 3.5) migrate：连通性全过 → pack/idx rename 进主 objects/pack（此后
    //      钩子与主库均可见新对象；CAS 失败/apply 失败时对象留库——与 git
    //      quarantine 行为一致）。迁移失败极罕见（同 fs rename），按
    //      unpacker error 全拒处理。
    if let Some(q) = quarantine.take() {
        if let Err(e) = q.migrate() {
            eprintln!("[potato git] quarantine migrate failed: {e:#}");
            outcome.unpack_status = Some("failed to store pack".into());
            for status in outcome.results.iter_mut() {
                if status.is_none() {
                    *status = Some("unpacker error".into());
                }
            }
            unpacked = false;
        }
    }
    // per-repo 写锁：保护「pre-receive → CAS → apply → 回滚」整段，写路径
    // 串行化（读路径广告面不加锁）。
    let write_lock = repo_write_lock(&repo.git_dir);
    let _write_guard = write_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // 4) pre-receive 钩子（unpack 失败时对齐 git 短路整链，不进钩子）：
    //    Err 即整批拒绝。
    if unpacked {
        if let Some(hook) = &repo.pre_receive {
            if let Err(e) = hook(repo, cmds, &parsed.push_options) {
                eprintln!("[potato git] pre-receive declined: {e:#}");
                for status in outcome.results.iter_mut() {
                    if status.is_none() {
                        *status = Some("pre-receive hook declined".into());
                    }
                }
            }
        }
    }
    // 5) CAS：old 必须与当前 ref 实际值一致——建 ref 要求不存在（对齐
    //    git "already exists"），更新/删 ref 要求存在且一致（对齐 git
    //    "fetch first"）。读 ref 失败（corrupt/IO，外部损坏仍可能）→ 该
    //    命令 ng，不上抛 500。
    for (i, cmd) in cmds.iter().enumerate() {
        if outcome.results[i].is_some() {
            continue;
        }
        let current = match read_single_ref(&repo.git_dir, &cmd.refname) {
            Ok(current) => current,
            Err(e) => {
                eprintln!("[potato git] read ref {} failed: {e:#}", cmd.refname);
                outcome.results[i] = Some("failed to read ref".into());
                continue;
            }
        };
        let ok = if cmd.is_create() {
            current.is_none()
        } else {
            matches!(current, Some(cur) if cur == cmd.old_oid)
        };
        if !ok {
            outcome.results[i] = Some(if cmd.is_create() {
                "already exists".into()
            } else {
                "fetch first".into()
            });
        }
    }
    // 5.5) 检出分支保护（receive.denyCurrentBranch 默认 refuse 语义）：
    //      non-bare 仓 HEAD symref 指向 refs/heads/X 时更新/删 X 拒绝；
    //      bare 仓不受限（git 同款）。
    for (cmd, status) in cmds.iter().zip(outcome.results.iter_mut()) {
        if status.is_some() {
            continue;
        }
        if let Some(reason) = deny_current_branch_reason(&repo.git_dir, cmd) {
            *status = Some(reason);
        }
    }
    // 6) apply。atomic：任一命令预检失败 → 其余命令一并 "atomic push
    //    failure" 且全部不动；全部通过后 apply 阶段 I/O 失败即快照回滚。
    let mut alive: Vec<usize> =
        (0..cmds.len()).filter(|&i| outcome.results[i].is_none()).collect();
    if parsed.atomic && alive.len() < cmds.len() {
        for status in outcome.results.iter_mut() {
            if status.is_none() {
                *status = Some("atomic push failure".into());
            }
        }
        alive.clear();
    }
    if !alive.is_empty() {
        if parsed.atomic {
            let refnames: Vec<String> =
                alive.iter().map(|&i| cmds[i].refname.clone()).collect();
            let snap = capture_rollback(&repo.git_dir, &refnames)?;
            let mut apply_err = None;
            for &i in &alive {
                if let Err(e) = apply_command(&repo.git_dir, &cmds[i]) {
                    apply_err = Some(e);
                    break;
                }
            }
            if let Some(e) = apply_err {
                restore_rollback(&repo.git_dir, &snap);
                eprintln!("[potato git] atomic apply failed, rolled back: {e:#}");
                for &i in &alive {
                    outcome.results[i] = Some("atomic transaction failed".into());
                }
            }
        } else {
            for &i in &alive {
                if let Err(e) = apply_command(&repo.git_dir, &cmds[i]) {
                    outcome.results[i] = Some(if cmds[i].is_delete() {
                        "failed to delete".into()
                    } else {
                        "failed to update ref".into()
                    });
                    eprintln!("[potato git] ref update failed: {e:#}");
                }
            }
        }
    }
    // 7) post-receive 钩子：仅对实际落盘成功（report ok）的命令触发且只
    //    收成功子集（「更新落盘后才调用」契约——pre-receive 整批拒绝、
    //    CAS 全败、unpack 失败时成功集为空，钩子不触发）。Err 只记日志
    //    不影响已生效更新（对齐 git post-receive 退出码被忽略）。
    let applied: Vec<PushCommand> = cmds
        .iter()
        .zip(&outcome.results)
        .filter(|(_, status)| status.is_none())
        .map(|(cmd, _)| cmd.clone())
        .collect();
    if !applied.is_empty() {
        if let Some(hook) = &repo.post_receive {
            if let Err(e) = hook(repo, &applied, &parsed.push_options) {
                eprintln!("[potato git] post-receive hook error: {e:#}");
            }
        }
    }
    Ok(outcome)
}

/// 错误串安全截断（256 字节 + "..."）：pkt-line 无超长防护，ng 原因与
/// unpack 错误（index-pack 错误透传，长度不受控）在入口截断防畸形 pkt
/// （超长数据的分帧由 wrap_sideband 的 65515 切片管，这里只管单串长度）。
fn truncate_reason(err: &str) -> String {
    const MAX: usize = 256;
    if err.len() <= MAX {
        return err.to_string();
    }
    let mut end = MAX;
    while !err.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &err[..end])
}

/// 状态报告 pkt-line 串：`unpack ok|<原因>` 一行 + 每条命令
/// `ok|ng <ref> <原因>` 一行 + 内嵌 flush（对齐 git report() 的
/// packet_buf_flush 先于 send_sideband）。错误串入口截断到安全长度。
fn build_report_lines(
    unpack_status: Option<&str>,
    commands: &[PushCommand],
    results: &[Option<String>],
) -> Vec<u8> {
    let mut buf = Vec::new();
    let unpack_line = match unpack_status {
        None => b"unpack ok\n".to_vec(),
        Some(e) => format!("unpack {}\n", truncate_reason(e)).into_bytes(),
    };
    buf.extend(pkt_line(&unpack_line));
    for (cmd, status) in commands.iter().zip(results) {
        match status {
            None => buf.extend(pkt_line(format!("ok {}\n", cmd.refname).as_bytes())),
            Some(err) => buf.extend(pkt_line(
                format!("ng {} {}\n", cmd.refname, truncate_reason(err)).as_bytes(),
            )),
        }
    }
    buf.extend_from_slice(PKT_FLUSH);
    buf
}

/// 整份报告按 band 1 分帧（对齐 git send_sideband 的 `packet_max - 5`
/// 切片，同 [`SIDEBAND_CHUNK`]），对齐 gitprotocol-pack side-band 规则。
fn wrap_sideband(report: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in report.chunks(SIDEBAND_CHUNK) {
        let mut payload = Vec::with_capacity(chunk.len() + 1);
        payload.push(1);
        payload.extend_from_slice(chunk);
        out.extend(pkt_line(&payload));
    }
    out
}

/// receive-pack 协议引擎（`#[git_push]` handler 放行后接管）：GET info/refs
/// → pkt-line 广告（无 HEAD、无 peel 条目，能力集挂第一条 ref NUL 后）；
/// POST git-receive-pack → 解析命令/push-options/packfile → 收包落盘 →
/// 校验链 → ref 更新 → 状态报告（客户端请求 side-band-64k 时 band 1 分帧）。
pub async fn serve_receive_pack(req: &mut HttpRequest, repo: GitRepo) -> HttpResponse {
    if req.method != HttpMethod::GET && req.method != HttpMethod::POST {
        return HttpResponse::error("Not Found").with_status(404);
    }
    if req.method == HttpMethod::GET {
        return match build_receive_advertisement(&repo) {
            Ok(body) => {
                advertisement_response("application/x-git-receive-pack-advertisement", body)
            }
            Err(e) => {
                eprintln!("[potato git] receive advertisement failed: {e:#}");
                HttpResponse::error("internal error").with_status(500)
            }
        };
    }
    // POST git-receive-pack：Content-Type 必须精确为
    // application/x-git-receive-pack-request（gitprotocol-http 硬性要求，
    // 防非协议请求体误入收包引擎；GET 广告面不受此限）。
    if req.get_header("Content-Type") != Some("application/x-git-receive-pack-request") {
        eprintln!("[potato git] receive-pack rejected non-protocol content-type");
        return HttpResponse::error("Forbidden").with_status(403);
    }
    let parsed = match parse_receive_request(&req.body) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("[potato git] malformed receive-pack request: {e:#}");
            return HttpResponse::error("bad receive-pack request").with_status(400);
        }
    };
    let report_status = parsed.caps.iter().any(|c| c == "report-status");
    let sideband = parsed.caps.iter().any(|c| c == "side-band-64k");
    let outcome = match tokio::task::spawn_blocking(move || process_push(&repo, parsed)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => {
            eprintln!("[potato git] push processing failed: {e:#}");
            return HttpResponse::error("internal error").with_status(500);
        }
        Err(e) => {
            eprintln!("[potato git] push task failed: {e}");
            return HttpResponse::error("internal error").with_status(500);
        }
    };
    let mut body = Vec::new();
    if report_status {
        let report = build_report_lines(
            outcome.unpack_status.as_deref(),
            &outcome.commands,
            &outcome.results,
        );
        if sideband {
            body.extend_from_slice(&wrap_sideband(&report));
        } else {
            body = report;
        }
    }
    if sideband {
        // 外层收尾 flush：对齐 git cmd_receive_pack 的无条件 packet_flush
        // （report 未请求时 sideband 应答为单个 flush pkt）。
        body.extend_from_slice(PKT_FLUSH);
    }
    let mut res = HttpResponse::text("");
    res.body = HttpResponseBody::Data(body);
    res.add_header(
        "Content-Type".into(),
        "application/x-git-receive-pack-result".into(),
    );
    add_git_cache_headers(&mut res);
    res
}

// ---------------------------------------------------------------------------
// 宏路由分发：GitRouteFlag（inventory）→ 请求形态匹配 → wrapper 调用
// ---------------------------------------------------------------------------

/// 操作语义（宏名即操作）：clone = 读面（upload-pack），push = 写面
/// （receive-pack）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GitOp {
    Clone,
    Push,
}

type GitRouteHandler =
    fn(&mut HttpRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = HttpResponse> + Send + '_>>;

/// `#[git_clone]` / `#[git_push]` 的编译期注册条目（inventory 收集）：
/// 路径模板（末段允许 `{name}` + 字面后缀形态，如 `{reponame}.git`）、
/// 操作语义与 wrapper 函数指针。模板匹配与 service 分发由
/// [`dispatch_git`] 在通用路由表未命中后接管。
pub struct GitRouteFlag {
    pub path: &'static str,
    pub op: GitOp,
    pub handler: GitRouteHandler,
}

inventory::collect!(GitRouteFlag);

/// 模板段：参数段（`{name}`）或参数+字面后缀段（`{name}.git`）。
/// 该特例只在 git 家族宏内部处理，通用路由的「参数占满整段」规则不变。
enum GitSeg {
    Param(&'static str),
    /// (参数名, 字面后缀)。请求段必须以后缀结尾且参数部分非空。
    ParamSuffix(&'static str, &'static str),
}

struct GitRouteEntry {
    op: GitOp,
    handler: GitRouteHandler,
    segments: Vec<GitSeg>,
}

static GIT_ROUTES: LazyLock<Vec<GitRouteEntry>> = LazyLock::new(|| {
    inventory::iter::<GitRouteFlag>()
        .filter_map(|flag| {
            Some(GitRouteEntry {
                op: flag.op,
                handler: flag.handler,
                segments: parse_git_template(flag.path)?,
            })
        })
        .collect()
});

/// 解析模板为段列表；非法段返回 None（宏编译期已拦，运行时兜底忽略）。
fn parse_git_template(path: &'static str) -> Option<Vec<GitSeg>> {
    let mut segments = Vec::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let Some(inner) = seg.strip_prefix('{') else {
            // 纯字面段：git 家族模板只允许参数段（含可选字面后缀），
            // 其余字面段交通用路由宏，这里拒绝。
            return None;
        };
        let (name, suffix) = inner.split_once('}')?;
        if name.is_empty() || name.contains('{') {
            return None;
        }
        if suffix.is_empty() {
            segments.push(GitSeg::Param(name));
        } else {
            segments.push(GitSeg::ParamSuffix(name, suffix));
        }
    }
    Some(segments)
}

/// 请求路径拆段并记录字节区间（供 `path_param` 解码）。
fn split_path_offsets(path: &str) -> Vec<(&str, usize, usize)> {
    let bytes = path.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b'/' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'/' {
            i += 1;
        }
        out.push((&path[start..i], start, i));
    }
    out
}

/// 请求形态（git smart HTTP 端点两族）。
enum RequestForm {
    /// `GET <repo>/info/refs?service=<service>`：op 由 service 参数决定。
    Refs,
    /// `POST <repo>/git-upload-pack`（clone）。
    PackUpload,
    /// `POST <repo>/git-receive-pack`（push）。
    PackReceive,
}

/// git 模板命中结果：路由项 + 每个参数段的（参数名, 区间起, 区间止）。
type GitRouteMatch<'a> = (&'a GitRouteEntry, Vec<(&'static str, u32, u32)>);

/// git smart HTTP 分发：通用路由表未命中后调用。命中 git 端点形态时
/// 填充路径参数并调用对应宏 wrapper；未命中返回 None 继续管线。
pub(crate) async fn dispatch_git(req: &mut HttpRequest) -> Option<HttpResponse> {
    let path: &str = &req.url_path[..];
    let segments = split_path_offsets(path);
    let (form, tail_len) = match req.method {
        HttpMethod::GET if segments.len() >= 2 && path.ends_with("/info/refs") => {
            (RequestForm::Refs, 2)
        }
        HttpMethod::POST if !segments.is_empty() && path.ends_with("/git-upload-pack") => {
            (RequestForm::PackUpload, 1)
        }
        HttpMethod::POST if !segments.is_empty() && path.ends_with("/git-receive-pack") => {
            (RequestForm::PackReceive, 1)
        }
        _ => return None,
    };

    // op 判定（service 分发在 handler 之前——分发只决定走哪个协议引擎，
    // handler 不感知；未知/缺失 service 按协议 403，不做 dumb 回退）。
    let op = match form {
        RequestForm::Refs => {
            // 多个 service 参数：值语义歧义（query map 对重复键末值静默
            // 胜出），一律 400 拒绝，杜绝「声明面与实际面不一致」的误入；
            // 大小写混淆等未知值由下方精确白名单 403 兜底。
            if service_param_count(req) > 1 {
                return Some(
                    HttpResponse::error("multiple service parameters").with_status(400),
                );
            }
            let service = req
                .url_query
                .get(&crate::hipstr::HipStr::from("service"))
                .map(|v| &v[..]);
            match service {
                Some("git-upload-pack") => GitOp::Clone,
                Some("git-receive-pack") => GitOp::Push,
                _ => {
                    return Some(
                        HttpResponse::error("dumb http protocol not supported").with_status(403),
                    )
                }
            }
        }
        RequestForm::PackUpload => GitOp::Clone,
        RequestForm::PackReceive => GitOp::Push,
    };

    // 前缀段与模板匹配（末段形态由 tail 承载，前缀即模板段序列）。
    let prefix = &segments[..segments.len() - tail_len];
    let mut matched: Option<GitRouteMatch> = None;
    let mut rejected: bool = false;
    for entry in GIT_ROUTES.iter() {
        if entry.segments.len() != prefix.len() {
            continue;
        }
        let mut params = Vec::with_capacity(prefix.len());
        let mut ok = true;
        for (seg, (text, start, end)) in entry.segments.iter().zip(prefix.iter()) {
            match seg {
                GitSeg::Param(name) => {
                    params.push((*name, *start as u32, *end as u32));
                }
                GitSeg::ParamSuffix(name, suffix) => {
                    let Some(value) = text.strip_suffix(suffix) else {
                        ok = false;
                        break;
                    };
                    if value.is_empty() {
                        ok = false;
                        break;
                    }
                    let value_end = end - suffix.len();
                    params.push((*name, *start as u32, value_end as u32));
                }
            }
        }
        if !ok {
            continue;
        }
        if entry.op == op {
            matched = Some((entry, params));
            break;
        }
        // 模板命中但 op 未挂载：按协议 403（未挂载一侧的请求）。
        rejected = true;
    }
    let (entry, params) = match matched {
        Some(found) => found,
        None => {
            if rejected {
                // 模板命中但 op 未挂载：一律 403，不回落通用路由。
                return Some(
                    HttpResponse::error("git op not enabled on this endpoint").with_status(403),
                );
            }
            return None;
        }
    };
    // 参数穿越守卫：模板按原始路径匹配，参数值可携带 %XX 转义（`%2f`
    // → `/`、`%2e` → `.`）直通 handler；解码后出现分隔符 / 父目录 / 隐藏
    // 前缀 / 控制字符即路径穿越形态，400 拒绝（对齐 git http-backend 的
    // 仓库名校验防线），eprintln 留审计痕迹。合法仓库名（含点、连字符、
    // 非 ASCII）不受影响。
    for (name, start, end) in &params {
        let decoded = decode_git_param(&path[*start as usize..*end as usize]);
        if !git_param_is_safe(&decoded) {
            eprintln!("[potato git] rejected unsafe path param `{name}` for `{path}`");
            return Some(HttpResponse::error("invalid path parameter").with_status(400));
        }
    }
    req.url_path_params = params;
    let mut res = (entry.handler)(req).await;
    // HTTP/1.0 客户端禁 chunked（RFC 9112：Transfer-Encoding 仅 1.1+ 可
    // 用）：流式响应整段缓冲转 Data 体，写路径自动补 Content-Length；
    // 连接收束由连接循环按请求版本接管（1.0 缺省 close）。
    if req.version < 11 {
        downgrade_stream_for_http10(&mut res).await;
    }
    Some(res)
}

/// git 路由参数解码：仅 %XX 转义，语义与 full.rs 的
/// `HttpRequest::decode_path_segment` 逐字一致（非法转义原样保留、非法
/// UTF-8 有损替换）——保证守卫校验的值与 handler 经 path_param 实际取到
/// 的值同源。
fn decode_git_param(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4 | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// git 路由参数安全形态：单段安全名。git 家族模板参数按构造都是单段
/// （`{name}` / `{name}+字面后缀`，无多段/catch-all 语法），解码后出现
/// 分隔符属框架未定义形态；仓库/用户名类值再禁父目录、隐藏前缀与控制
/// 字符（含 NUL），空值拒绝。
fn git_param_is_safe(decoded: &str) -> bool {
    !decoded.is_empty()
        && !decoded.starts_with('.')
        && !decoded.contains("..")
        && !decoded.contains(['/', '\\'])
        && !decoded.bytes().any(|b| b < 0x20)
}

/// raw query 中 `service` 键的出现次数：url_query 的 map 对重复键末值
/// 胜出，重复检测必须走原始串（key 按原文精确比较）。
fn service_param_count(req: &HttpRequest) -> usize {
    req.raw_query().map_or(0, |q| {
        q.split('&')
            .filter(|kv| kv.split_once('=').unwrap_or((kv, "")).0 == "service")
            .count()
    })
}

/// HTTP/1.0 的流式响应降级：抽干 Stream 通道转 Data 体并摘除预置的
/// `Transfer-Encoding` / `Connection` 头（来自 `HttpResponse::chunked`；
/// Data 写路径自动补 Content-Length），响应版本降为 1.0。缓冲上限即
/// pack 体积——生产者是本仓 git 引擎、受仓库内容约束，非客户端可控
/// 增长；HTTP/1.0 是兼容边路，整段缓冲可接受。
async fn downgrade_stream_for_http10(res: &mut HttpResponse) {
    let HttpResponseBody::Stream(rx) = &mut res.body else {
        return;
    };
    let mut buf = Vec::new();
    while let Some(chunk) = rx.recv().await {
        if chunk.is_empty() {
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    res.headers.retain(|k, _| {
        !k.eq_ignore_ascii_case("transfer-encoding") && !k.eq_ignore_ascii_case("connection")
    });
    res.version = Cow::Borrowed("HTTP/1.0");
    res.body = HttpResponseBody::Data(buf);
}
