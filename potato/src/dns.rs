//! DNS 查询统一模块（feature = "dns"）。
//!
//! 同一套 DNS wire 编解码支撑两个方向：
//! - 服务端：`#[potato::dns_query("/dns-query")]` 属性宏挂 DoH 端点
//!   （RFC 8484，GET `?dns=`/POST 双形态自动分流，标注即注册进路由表），
//!   handler 按参数声明驱动——声明 `&str` 注入查询域名（统一小写），再
//!   声明 [`RecordType`] 注入查询类型；返回 `Option<&'static str>`（文本
//!   IP，零分配）/`Option<String>`/`Option<IpAddr>`/`Option<Vec<DohRecord>>`
//!   任意一种，`None` = NXDOMAIN，wire 编解码、ID 回显、NXDOMAIN、
//!   Cache-Control 全部库内处理；
//! - 客户端：`dns_query` 函数一个入口按 scheme 分流——`dns://host[:port]`
//!   走标准 DNS（UDP 53 缺省，TC 截断自动转 TCP），`tls://`（RFC 7858）
//!   走 DoT、`quic://`（RFC 9250，`doq` feature）走 DoQ（均 853 缺省），
//!   `http(s)://` 走 DoH；自签/私有解析器场景经
//!   `dns_query_with_tls`/`dns_query_records_with_tls` 宽形态携带
//!   [`crate::client::ClientTlsConfig`]。
//!
//! 服务端家族：DoH 端点之外另有 [`DnsServer`]（标准 DNS，UDP+TCP 同端口）、
//! [`DotServer`]（DoT，TLS over TCP）与 [`DoqServer`]（DoQ，QUIC）三件套，
//! 四者复用同一 handler（`#[dns_query]` 标注即注册，`serve()` 无参自动
//! 取用；DoT/DoQ 的 serve 需传证书文件路径）。
//!
//! 同一端点额外兼容 Google/Cloudflare 风格 JSON API：GET 带 `name`（及
//! 可选 `type`）参数即返回 `application/dns-json` 应答（RFC 8484 wire 的
//! `?dns=`/POST 双形态不受影响），无需额外标注。
//!
//! RCODE 语义（客户端）：NXDOMAIN → `Ok(None)`，NODATA（NOERROR 零应答）
//! → `Ok(Some(vec![]))`，其余非零 RCODE → Err。
//!
//! 典型用法见 examples/server/36_doh_server.rs 与 examples/client/09_doh_client.rs。

use std::borrow::Cow;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use base64::Engine;

use crate::utils::string::StringExt;
use crate::{HttpMethod, HttpRequest, HttpResponse};

/// 缺省 DNS 端口（RFC 1035）。
const DEFAULT_DNS_PORT: u16 = 53;
/// DoT（RFC 7858）与 DoQ（RFC 9250）约定端口。
const DEFAULT_SECURE_DNS_PORT: u16 = 853;
/// UDP 应答缓冲（EDNS0 常见 4096 上限足够覆盖非扩展查询）。
const UDP_RECV_BUF: usize = 4096;
/// DoT/DoQ 应答读取上限（DNS 报文承载上限 64KiB，UDP 载荷口径）。
const SECURE_DNS_MAX_RESPONSE: usize = 65535;
/// 单次查询超时（UDP、TCP、TLS 与 QUIC 各自独立计时）。
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// 记录缺省 TTL。
const DEFAULT_TTL: u32 = 60;

// ---------- 记录类型 ----------

/// DNS 记录类型（RR TYPE）子集 + [`RecordType::Raw`] 兜底任意类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordType {
    /// IPv4 主机地址（1）。
    A,
    /// 权威名称服务器（2）。
    Ns,
    /// 规范名称（5）。
    Cname,
    /// 反向指针（12）。
    Ptr,
    /// 邮件交换（15）。
    Mx,
    /// 文本（16）。
    Txt,
    /// IPv6 主机地址（28）。
    Aaaa,
    /// 服务定位（33）。
    Srv,
    /// 通配查询（255，QTYPE 专用）。
    Any,
    /// 其他类型（原值直通）。
    Raw(u16),
}

impl RecordType {
    /// wire 数值 → 记录类型。
    pub fn from_u16(v: u16) -> Self {
        match v {
            1 => RecordType::A,
            2 => RecordType::Ns,
            5 => RecordType::Cname,
            12 => RecordType::Ptr,
            15 => RecordType::Mx,
            16 => RecordType::Txt,
            28 => RecordType::Aaaa,
            33 => RecordType::Srv,
            255 => RecordType::Any,
            other => RecordType::Raw(other),
        }
    }

    /// 记录类型 → wire 数值。
    pub fn to_u16(self) -> u16 {
        match self {
            RecordType::A => 1,
            RecordType::Ns => 2,
            RecordType::Cname => 5,
            RecordType::Ptr => 12,
            RecordType::Mx => 15,
            RecordType::Txt => 16,
            RecordType::Aaaa => 28,
            RecordType::Srv => 33,
            RecordType::Any => 255,
            RecordType::Raw(v) => v,
        }
    }
}

impl fmt::Display for RecordType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordType::Raw(v) => write!(f, "TYPE{}", v),
            other => write!(f, "{other:?}"),
        }
    }
}

// ---------- 记录 ----------

/// DNS 记录 RDATA。域名字段用 `Cow<'static, str>`：字面量构造零分配，
/// 解析/动态构造走 Owned。
#[derive(Clone, Debug, PartialEq)]
pub enum DohRData {
    /// IPv4 地址。
    A(Ipv4Addr),
    /// IPv6 地址。
    Aaaa(Ipv6Addr),
    /// 规范名称。
    Cname(Cow<'static, str>),
    /// 权威名称服务器。
    Ns(Cow<'static, str>),
    /// 反向指针。
    Ptr(Cow<'static, str>),
    /// 文本（每段 ≤255 字节，超长段编码时自动切分）。
    Txt(Vec<Cow<'static, str>>),
    /// 邮件交换：优先级 + 交换域名。
    Mx {
        preference: u16,
        exchange: Cow<'static, str>,
    },
    /// 服务定位：优先级 + 权重 + 端口 + 目标域名。
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: Cow<'static, str>,
    },
    /// 未识别类型原样字节。
    Raw { rtype: u16, data: Vec<u8> },
}

impl DohRData {
    /// 对应的 wire 记录类型。
    fn wire_type(&self) -> u16 {
        match self {
            DohRData::A(_) => 1,
            DohRData::Aaaa(_) => 28,
            DohRData::Cname(_) => 5,
            DohRData::Ns(_) => 2,
            DohRData::Ptr(_) => 12,
            DohRData::Txt(_) => 16,
            DohRData::Mx { .. } => 15,
            DohRData::Srv { .. } => 33,
            DohRData::Raw { rtype, .. } => *rtype,
        }
    }

    /// 编码进 `out`（不含 RDLENGTH）。
    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            DohRData::A(ip) => out.extend_from_slice(&ip.octets()),
            DohRData::Aaaa(ip) => out.extend_from_slice(&ip.octets()),
            DohRData::Cname(name) | DohRData::Ns(name) | DohRData::Ptr(name) => {
                write_name(out, name)
            }
            DohRData::Txt(segments) => {
                for seg in segments {
                    for chunk in seg.as_bytes().chunks(255) {
                        out.push(chunk.len() as u8);
                        out.extend_from_slice(chunk);
                    }
                }
                if segments.is_empty() {
                    out.push(0);
                }
            }
            DohRData::Mx {
                preference,
                exchange,
            } => {
                out.extend_from_slice(&preference.to_be_bytes());
                write_name(out, exchange);
            }
            DohRData::Srv {
                priority,
                weight,
                port,
                target,
            } => {
                out.extend_from_slice(&priority.to_be_bytes());
                out.extend_from_slice(&weight.to_be_bytes());
                out.extend_from_slice(&port.to_be_bytes());
                write_name(out, target);
            }
            DohRData::Raw { data, .. } => out.extend_from_slice(data),
        }
    }
}

/// 单条 DNS 应答记录：TTL + [`DohRData`]。
#[derive(Clone, Debug, PartialEq)]
pub struct DohRecord {
    /// 缓存秒数，构造器缺省 60。
    pub ttl: u32,
    /// 记录数据。
    pub rdata: DohRData,
}

impl DohRecord {
    /// IPv4 地址记录。
    pub fn a(ip: Ipv4Addr) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::A(ip),
        }
    }

    /// IPv6 地址记录。
    pub fn aaaa(ip: Ipv6Addr) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Aaaa(ip),
        }
    }

    /// 文本记录（多段合一）。
    pub fn txt<S: Into<Cow<'static, str>>>(segments: impl IntoIterator<Item = S>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Txt(segments.into_iter().map(Into::into).collect()),
        }
    }

    /// 规范名称记录。
    pub fn cname(name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Cname(name.into()),
        }
    }

    /// 权威名称服务器记录。
    pub fn ns(name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Ns(name.into()),
        }
    }

    /// 反向指针记录。
    pub fn ptr(name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Ptr(name.into()),
        }
    }

    /// 邮件交换记录。
    pub fn mx(preference: u16, exchange: impl Into<Cow<'static, str>>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Mx {
                preference,
                exchange: exchange.into(),
            },
        }
    }

    /// 服务定位记录。
    pub fn srv(
        priority: u16,
        weight: u16,
        port: u16,
        target: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Srv {
                priority,
                weight,
                port,
                target: target.into(),
            },
        }
    }

    /// 任意类型原样记录。
    pub fn raw(rtype: u16, data: Vec<u8>) -> Self {
        Self {
            ttl: DEFAULT_TTL,
            rdata: DohRData::Raw { rtype, data },
        }
    }

    /// 覆盖 TTL（链式）。
    pub fn ttl(mut self, ttl: u32) -> Self {
        self.ttl = ttl;
        self
    }
}

/// 文本形态记录构造：`"192.0.2.10".into()` / `"2001:db8::1".into()`，
/// parse 自动判别 IPv4/IPv6；解析失败 panic（写错 IP 文本应立即暴露）。
impl From<&'static str> for DohRecord {
    fn from(s: &'static str) -> Self {
        text_to_record(s).expect("invalid IP text for DohRecord")
    }
}

/// 文本形态记录构造（动态字符串；解析失败 panic）。
impl From<String> for DohRecord {
    fn from(s: String) -> Self {
        text_to_record(&s).expect("invalid IP text for DohRecord")
    }
}

impl From<IpAddr> for DohRecord {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(ip) => DohRecord::a(ip),
            IpAddr::V6(ip) => DohRecord::aaaa(ip),
        }
    }
}

impl From<Ipv4Addr> for DohRecord {
    fn from(ip: Ipv4Addr) -> Self {
        DohRecord::a(ip)
    }
}

impl From<Ipv6Addr> for DohRecord {
    fn from(ip: Ipv6Addr) -> Self {
        DohRecord::aaaa(ip)
    }
}

/// IP 文本 → [`DohRecord`]（自动判别 v4/v6）；非法文本返回 None。
fn text_to_record(s: &str) -> Option<DohRecord> {
    if let Ok(ip) = s.parse::<Ipv4Addr>() {
        return Some(DohRecord::a(ip));
    }
    s.parse::<Ipv6Addr>().ok().map(DohRecord::aaaa)
}

// ---------- 服务端应答语义 ----------

/// handler 返回值统一应答：`None`（窄形态）→ NXDOMAIN；`Some(vec![])` →
/// NODATA（NOERROR 零应答）；`Err`（Result 包装形态）→ SERVFAIL。
#[derive(Clone, Debug)]
pub enum DohAnswer {
    /// NOERROR + 记录列表（空列表 = NODATA）。
    Records(Vec<DohRecord>),
    /// RCODE 3。
    NxDomain,
    /// RCODE 2。
    ServFail,
}

/// 宏适配：`Option<&str>`（文本 IP）→ [`DohAnswer`]；非法文本按
/// NXDOMAIN 处理（宽松容错，DoH 应答层无逐记录错误通道）。
pub fn answer_from_ip_text(v: Option<&str>) -> DohAnswer {
    match v.map(text_to_record) {
        None | Some(None) => DohAnswer::NxDomain,
        Some(Some(rec)) => DohAnswer::Records(vec![rec]),
    }
}

/// 宏适配：`Option<String>`（动态文本 IP）→ [`DohAnswer`]。
pub fn answer_from_ip_string(v: Option<String>) -> DohAnswer {
    answer_from_ip_text(v.as_deref())
}

/// 宏适配：`Option<IpAddr>` → [`DohAnswer`]。
pub fn answer_from_ip_addr(v: Option<IpAddr>) -> DohAnswer {
    match v {
        None => DohAnswer::NxDomain,
        Some(ip) => DohAnswer::Records(vec![DohRecord::from(ip)]),
    }
}

/// 宏适配：`Option<Vec<DohRecord>>`（标准协议形态）→ [`DohAnswer`]。
pub fn answer_from_records(v: Option<Vec<DohRecord>>) -> DohAnswer {
    match v {
        None => DohAnswer::NxDomain,
        Some(records) => DohAnswer::Records(records),
    }
}

// ---------- wire 编解码 ----------

/// 读（可能压缩的）域名：全局视图解析压缩指针（上限 32 标签防循环），
/// 返回（点分小写域名，消耗后偏移）。
fn read_name(msg: &[u8], mut p: usize) -> Result<(String, usize), &'static str> {
    let mut labels: Vec<&[u8]> = Vec::new();
    let mut jumps = 0usize;
    let mut end = None; // 首次命中压缩指针时的真正消耗终点
    loop {
        let Some(&len) = msg.get(p) else {
            return Err("truncated name");
        };
        match len & 0xC0 {
            0 => {
                if len == 0 {
                    let end = end.unwrap_or(p + 1);
                    let name = labels
                        .iter()
                        .map(|l| String::from_utf8_lossy(l).to_ascii_lowercase())
                        .collect::<Vec<_>>()
                        .join(".");
                    return Ok((name, end));
                }
                let Some(seg) = msg.get(p + 1..p + 1 + len as usize) else {
                    return Err("truncated label");
                };
                labels.push(seg);
                p += 1 + len as usize;
                if labels.len() > 32 {
                    return Err("name too deep");
                }
            }
            0xC0 => {
                let Some(&lo) = msg.get(p + 1) else {
                    return Err("truncated pointer");
                };
                if end.is_none() {
                    end = Some(p + 2);
                }
                p = (((len & 0x3F) as usize) << 8) | lo as usize;
                jumps += 1;
                if jumps > 64 {
                    return Err("pointer loop");
                }
            }
            _ => return Err("unsupported label type"),
        }
    }
}

/// 写域名标签序列（不压缩；根域名写单字节 0）。
fn write_name(out: &mut Vec<u8>, name: &str) {
    for label in name.split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        out.push(bytes.len().min(63) as u8);
        out.extend_from_slice(&bytes[..bytes.len().min(63)]);
    }
    out.push(0);
}

/// 解析后的 DNS 查询。
pub struct DohQuery {
    /// 报文 ID（GET 形态按 RFC 8484 建议通常为 0）。
    pub id: u16,
    /// 请求 RD 位（应答原样回显）。
    pub rd: bool,
    /// 查询域名（统一小写）。
    pub name: String,
    /// 查询记录类型。
    pub rtype: RecordType,
    /// wire 报文原文（`question` 区间供应答原样回放）。
    pub wire: Vec<u8>,
    /// question 段在 wire 中的字节区间 `[start, end)`。
    pub question: (usize, usize),
    /// GET（可缓存）形态标记：应答追加 Cache-Control。
    pub from_get: bool,
    /// JSON API 形态标记（Google/Cloudflare 风格 `?name=`）：应答走
    /// `application/dns-json` 编码而非 wire。
    pub from_json: bool,
}

/// 解析 DNS 查询报文（取首个 question）。
pub fn parse_query(wire: &[u8]) -> Result<DohQuery, &'static str> {
    if wire.len() < 12 {
        return Err("query too short");
    }
    let id = u16::from_be_bytes([wire[0], wire[1]]);
    let rd = wire[2] & 0x01 != 0;
    let (name, pos) = read_name(wire, 12)?;
    if pos + 4 > wire.len() {
        return Err("truncated question");
    }
    let qtype = u16::from_be_bytes([wire[pos], wire[pos + 1]]);
    Ok(DohQuery {
        id,
        rd,
        name,
        rtype: RecordType::from_u16(qtype),
        wire: wire.to_vec(),
        question: (12, pos + 4),
        from_get: false,
        from_json: false,
    })
}

/// 构造应答报文：ID 回显、QR|RA 置位、RD 复制、question 原样回放、
/// answers 逐条写入（NAME 用压缩指针指向 offset 12 的 question 域名）。
fn build_response(q: &DohQuery, rcode: u8, answers: &[DohRecord]) -> Vec<u8> {
    let question = &q.wire[q.question.0..q.question.1];
    let mut out = Vec::with_capacity(q.wire.len() + answers.len() * 20);
    out.extend_from_slice(&q.id.to_be_bytes());
    out.push(0x80 | u8::from(q.rd)); // QR=1 | RD
    out.push(0x80 | (rcode & 0x0F)); // RA=1 | RCODE
    out.extend_from_slice(&[0, 1]); // QDCOUNT = 1
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&[0, 0, 0, 0]); // NSCOUNT / ARCOUNT
    out.extend_from_slice(question);
    for rec in answers {
        out.extend_from_slice(&[0xC0, 0x0C]); // NAME 压缩指针
        let wire_type = rec.rdata.wire_type();
        out.extend_from_slice(&wire_type.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // CLASS = IN
        out.extend_from_slice(&rec.ttl.to_be_bytes());
        let mut rdata = Vec::with_capacity(32);
        rec.rdata.encode_into(&mut rdata);
        out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        out.extend_from_slice(&rdata);
    }
    out
}

/// 解析应答报文（客户端）：RCODE 分诊 + answers 逐条解码。
pub struct ParsedResponse {
    /// 应答 RCODE 低 4 位。
    pub rcode: u8,
    /// 应答记录（ANSWER 段）。
    pub records: Vec<DohRecord>,
}

/// 解析 DNS 应答报文；畸形报文返回 Err。
pub fn parse_response(wire: &[u8]) -> Result<ParsedResponse, &'static str> {
    if wire.len() < 12 {
        return Err("response too short");
    }
    let rcode = wire[3] & 0x0F;
    let ancount = u16::from_be_bytes([wire[6], wire[7]]);
    let mut p = 12;
    // 跳过全部 question
    let qdcount = u16::from_be_bytes([wire[4], wire[5]]);
    for _ in 0..qdcount {
        let (_, next) = read_name(wire, p)?;
        p = next + 4;
    }
    let mut records = Vec::with_capacity(ancount.min(16) as usize);
    for _ in 0..ancount {
        let (_, next) = read_name(wire, p)?;
        p = next;
        if p + 10 > wire.len() {
            return Err("truncated answer header");
        }
        let rtype = u16::from_be_bytes([wire[p], wire[p + 1]]);
        let ttl = u32::from_be_bytes([wire[p + 4], wire[p + 5], wire[p + 6], wire[p + 7]]);
        let rdlen = u16::from_be_bytes([wire[p + 8], wire[p + 9]]) as usize;
        let rd_start = p + 10;
        let rd_end = rd_start + rdlen;
        if rd_end > wire.len() {
            return Err("truncated rdata");
        }
        let rdata = decode_rdata(rtype, wire, rd_start, rd_end)?;
        records.push(DohRecord { ttl, rdata });
        p = rd_end;
    }
    Ok(ParsedResponse { rcode, records })
}

/// 按 RDATA 区间解码单条记录（域名字段带全局压缩指针视图）。
fn decode_rdata(
    rtype: u16,
    msg: &[u8],
    start: usize,
    end: usize,
) -> Result<DohRData, &'static str> {
    Ok(match RecordType::from_u16(rtype) {
        RecordType::A if end - start == 4 => DohRData::A(Ipv4Addr::new(
            msg[start],
            msg[start + 1],
            msg[start + 2],
            msg[start + 3],
        )),
        RecordType::Aaaa if end - start == 16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&msg[start..end]);
            DohRData::Aaaa(octets.into())
        }
        RecordType::Cname | RecordType::Ns | RecordType::Ptr => {
            let (name, _) = read_name(msg, start)?;
            match RecordType::from_u16(rtype) {
                RecordType::Cname => DohRData::Cname(Cow::Owned(name)),
                RecordType::Ns => DohRData::Ns(Cow::Owned(name)),
                _ => DohRData::Ptr(Cow::Owned(name)),
            }
        }
        RecordType::Txt => {
            let mut segments = Vec::new();
            let mut p = start;
            while p < end {
                let len = msg[p] as usize;
                if p + 1 + len > end {
                    return Err("truncated txt segment");
                }
                segments.push(Cow::Owned(
                    String::from_utf8_lossy(&msg[p + 1..p + 1 + len]).into_owned(),
                ));
                p += 1 + len;
            }
            DohRData::Txt(segments)
        }
        RecordType::Mx if end - start >= 3 => {
            let preference = u16::from_be_bytes([msg[start], msg[start + 1]]);
            let (exchange, _) = read_name(msg, start + 2)?;
            DohRData::Mx {
                preference,
                exchange: Cow::Owned(exchange),
            }
        }
        RecordType::Srv if end - start >= 7 => {
            let priority = u16::from_be_bytes([msg[start], msg[start + 1]]);
            let weight = u16::from_be_bytes([msg[start + 2], msg[start + 3]]);
            let port = u16::from_be_bytes([msg[start + 4], msg[start + 5]]);
            let (target, _) = read_name(msg, start + 6)?;
            DohRData::Srv {
                priority,
                weight,
                port,
                target: Cow::Owned(target),
            }
        }
        _ => DohRData::Raw {
            rtype,
            data: msg[start..end].to_vec(),
        },
    })
}

// ---------- DoH HTTP 服务侧 ----------

/// urlencoded 查询串解析（按 `&`/`=` 切分后 %XX/+ 解码）。
fn parse_urlencoded_pairs(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (k.url_decode(), v.url_decode())
        })
        .collect()
}

/// 解析 JSON API 的 `type` 参数：数字直通 wire 数值，或按名称（大小写
/// 不敏感：A/NS/CNAME/PTR/MX/TXT/AAAA/SRV/ANY）；其余返回 None。
fn parse_type_param(v: &str) -> Option<RecordType> {
    if let Ok(n) = v.parse::<u16>() {
        return Some(RecordType::from_u16(n));
    }
    Some(match v.to_ascii_uppercase().as_str() {
        "A" => RecordType::A,
        "NS" => RecordType::Ns,
        "CNAME" => RecordType::Cname,
        "PTR" => RecordType::Ptr,
        "MX" => RecordType::Mx,
        "TXT" => RecordType::Txt,
        "AAAA" => RecordType::Aaaa,
        "SRV" => RecordType::Srv,
        "ANY" | "*" => RecordType::Any,
        _ => return None,
    })
}

/// 从 HTTP 请求解析 DoH 查询，按形态分流：
/// - GET `?dns=<base64url>` / POST body → RFC 8484 wire；
/// - GET `?name=...[&type=...]` → Google/Cloudflare 风格 JSON API
///   （`type` 缺省 A，数字或名称均可）。
///
/// 解析失败直接返回 400 响应（RFC 8484 §4.1 malformed 语义）。
#[allow(clippy::result_large_err)] // 错误臂即 400 响应本体，装箱反而多一次分配
pub async fn parse_doh_request(req: &mut HttpRequest) -> Result<DohQuery, HttpResponse> {
    let bad = |msg: &str| HttpResponse::text(msg.to_owned()).with_status(400);
    let wire: Vec<u8> = match req.method {
        HttpMethod::GET => {
            let query = req.raw_query().unwrap_or("");
            let mut pairs = parse_urlencoded_pairs(query);
            if let Some(dns_param) = take_param(&mut pairs, "dns").filter(|v| !v.is_empty()) {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(dns_param.as_bytes())
                    .map_err(|_| bad("invalid base64url dns parameter"))?
            } else if let Some(name) = take_param(&mut pairs, "name").filter(|v| !v.is_empty()) {
                let rtype = match take_param(&mut pairs, "type").as_deref() {
                    None | Some("") => RecordType::A,
                    Some(v) => {
                        parse_type_param(v).ok_or_else(|| bad("invalid type parameter"))?
                    }
                };
                return Ok(DohQuery {
                    id: 0,
                    rd: true,
                    name: name.to_ascii_lowercase(),
                    rtype,
                    wire: Vec::new(),
                    question: (0, 0),
                    from_get: false,
                    from_json: true,
                });
            } else if req
                .headers
                .get_by_str("Accept")
                .map(|v| v.as_str().to_ascii_lowercase().contains("dns-json"))
                .unwrap_or(false)
            {
                return Err(bad("missing name parameter"));
            } else {
                return Err(bad("missing dns parameter"));
            }
        }
        HttpMethod::POST => req.body.as_slice().to_vec(),
        _ => return Err(bad("method not allowed")),
    };
    parse_query(&wire)
        .map_err(|_| bad("malformed dns query"))
        .map(|mut q| {
            q.from_get = req.method == HttpMethod::GET;
            q
        })
}

/// 取出指定参数的首个值（消费式，防同名参数重复计数）。
fn take_param(pairs: &mut Vec<(String, String)>, key: &str) -> Option<String> {
    let idx = pairs.iter().position(|(k, _)| k == key)?;
    Some(pairs.remove(idx).1)
}

/// 构造 DoH HTTP 应答：JSON 形态查询走 [`build_json_response`]；wire 形态
/// 输出 `application/dns-message`，GET（可缓存）形态按记录最小 TTL 追加
/// `Cache-Control: max-age=`。记录按查询类型过滤（窄形态返回的地址与查询
/// 类型不符时自然得到 NODATA；Any 查询不过滤）。
pub fn build_doh_response(q: &DohQuery, answer: DohAnswer) -> HttpResponse {
    if q.from_json {
        return build_json_response(q, answer);
    }
    let wire = answer_to_wire(q, answer);
    let mut res = HttpResponse::png(&wire);
    res.add_header("Content-Type".into(), "application/dns-message".into());
    if q.from_get {
        let max_age = parse_response(&wire)
            .ok()
            .and_then(|parsed| parsed.records.iter().map(|rec| rec.ttl).min())
            .unwrap_or(DEFAULT_TTL);
        res.add_header("Cache-Control".into(), format!("max-age={max_age}").into());
    }
    res
}

/// [`DohAnswer`] → 统一分诊（RCODE + 记录按查询类型过滤），wire 与 JSON
/// 两侧共用。
fn resolve_answer(q: &DohQuery, answer: DohAnswer) -> (u8, Vec<DohRecord>) {
    let (rcode, records) = match answer {
        DohAnswer::NxDomain => (3u8, Vec::new()),
        DohAnswer::ServFail => (2u8, Vec::new()),
        DohAnswer::Records(records) => (0u8, records),
    };
    let mut records = records;
    if q.rtype != RecordType::Any {
        records.retain(|rec| rec.rdata.wire_type() == q.rtype.to_u16());
    }
    (rcode, records)
}

/// [`DohAnswer`] → 应答 wire（RCODE 分诊 + 记录按查询类型过滤）。
fn answer_to_wire(q: &DohQuery, answer: DohAnswer) -> Vec<u8> {
    let (rcode, records) = resolve_answer(q, answer);
    build_response(q, rcode, &records)
}

/// RDATA → JSON API 文本形态（Google 风格）：域名带尾点、TXT 各段带引号
/// 空格连接、MX/SRV 点分字段、未识别类型 base64（Google 对 SVCB 等同款）。
fn rdata_json_text(rdata: &DohRData) -> String {
    match rdata {
        DohRData::A(ip) => ip.to_string(),
        DohRData::Aaaa(ip) => ip.to_string(),
        DohRData::Cname(name) | DohRData::Ns(name) | DohRData::Ptr(name) => {
            format!("{name}.")
        }
        DohRData::Txt(segments) => segments
            .iter()
            .map(|seg| format!("\"{seg}\""))
            .collect::<Vec<_>>()
            .join(" "),
        DohRData::Mx {
            preference,
            exchange,
        } => format!("{preference} {exchange}."),
        DohRData::Srv {
            priority,
            weight,
            port,
            target,
        } => format!("{priority} {weight} {port} {target}."),
        DohRData::Raw { data, .. } => {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
        }
    }
}

/// 构造 JSON API 应答（Google/Cloudflare 风格，`application/dns-json`）：
/// Status/TC/RD/RA/AD/CD/Question 恒有，Answer 仅在 NOERROR 且非空时给出
/// （NODATA/NXDOMAIN 省略，Google 同款）。
fn build_json_response(q: &DohQuery, answer: DohAnswer) -> HttpResponse {
    let (rcode, records) = resolve_answer(q, answer);
    let name = format!("{}.", q.name);
    let mut obj = serde_json::Map::new();
    obj.insert("Status".into(), serde_json::json!(rcode));
    obj.insert("TC".into(), serde_json::json!(false));
    obj.insert("RD".into(), serde_json::json!(q.rd));
    obj.insert("RA".into(), serde_json::json!(true));
    obj.insert("AD".into(), serde_json::json!(false));
    obj.insert("CD".into(), serde_json::json!(false));
    obj.insert(
        "Question".into(),
        serde_json::json!([{"name": name, "type": q.rtype.to_u16()}]),
    );
    if rcode == 0 && !records.is_empty() {
        let answers: Vec<serde_json::Value> = records
            .iter()
            .map(|rec| {
                serde_json::json!({
                    "name": name,
                    "type": rec.rdata.wire_type(),
                    "TTL": rec.ttl,
                    "data": rdata_json_text(&rec.rdata),
                })
            })
            .collect();
        obj.insert("Answer".into(), serde_json::json!(answers));
    }
    let mut res = HttpResponse::json(serde_json::Value::Object(obj).to_string());
    res.add_header("Content-Type".into(), "application/dns-json".into());
    res
}

// ---------- DnsServer（规则二三件套，标准 DNS 53 端口监听） ----------

/// 标准 DNS 解析器（内部形态）：入参（域名，已统一小写）与查询类型，
/// 返回统一应答。handler 经 `#[dns_query]` 标注即注册（[`DnsResolverFlag`]），
/// 无需手写包装。
type DnsResolver = std::sync::Arc<
    dyn Fn(&str, RecordType) -> std::pin::Pin<Box<dyn std::future::Future<Output = DohAnswer> + Send>>
        + Send
        + Sync,
>;

/// 标准 DNS 解析入口函数形态（宏生成的 `{fn}_resolver` 即此形态，
/// host 统一小写）。
pub type DnsResolveFn = fn(
    &str,
    RecordType,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = DohAnswer> + Send>>;

/// `#[dns_query]` 标注即注册的标准 DNS 解析条目（inventory）：宏在生成
/// DoH 端点的同时提交 `{fn}_resolver` 入口，[`DnsServer::serve`] 无参
/// 自动取用——标准 DNS 与 DoH 复用同一 handler，零包装零噪音。
pub struct DnsResolverFlag {
    /// 解析入口（宏生成的 `{fn}_resolver`，host 统一小写）。
    pub resolve: DnsResolveFn,
}

crate::inventory::collect!(DnsResolverFlag);

/// [`DnsServer`] 配置（`configure` 内调整）。
#[derive(Clone, Debug)]
pub struct DnsConfig {
    /// 单查询处理超时（解析器侧应用自身超时之外的兜底）。
    pub timeout: std::time::Duration,
    /// 单服务器并发查询上限（UDP 与 TCP 合计）。
    pub max_concurrent: usize,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            timeout: QUERY_TIMEOUT,
            max_concurrent: 512,
        }
    }
}

/// 标准 DNS 协议服务器（UDP + TCP 同端口监听，RFC 1035）：与 HttpServer
/// 同构的三件套形态（规则二）。handler 与 DoH 复用同一份——`#[dns_query]`
/// 标注即注册，`serve()` 无参自动取用，无需任何包装。UDP 应答不做 TC
/// 截断（现代客户端均带 EDNS0，4KB 缓冲覆盖）。
///
/// ```ignore
/// let mut srv = potato::DnsServer::new("0.0.0.0:53");
/// srv.configure(|cfg| cfg.max_concurrent = 1024)?;
/// srv.serve().await
/// ```
pub struct DnsServer {
    addr: String,
    config: DnsConfig,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    grace: std::time::Duration,
}

impl DnsServer {
    /// 创建监听指定地址的服务器（UDP 与 TCP 同端口）。
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            config: DnsConfig::default(),
            shutdown: None,
            grace: std::time::Duration::from_secs(5),
        }
    }

    /// 调整配置（收 Fn，可重复调用）。
    pub fn configure(&mut self, callback: impl Fn(&mut DnsConfig)) -> anyhow::Result<()> {
        callback(&mut self.config);
        Ok(())
    }

    /// 请求优雅关闭（与 HttpServer 同名同语义；Sender 被 drop 同样触发）。
    pub fn shutdown_signal(&mut self) -> anyhow::Result<tokio::sync::oneshot::Sender<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.shutdown = Some(rx);
        Ok(tx)
    }

    /// 设置优雅关闭的连接排空上限时长。
    pub fn set_shutdown_grace(&mut self, grace: std::time::Duration) {
        self.grace = grace;
    }

    /// 启动监听（UDP + TCP 同端口），直到收到 shutdown 信号并排空在途
    /// 查询（上限 `set_shutdown_grace`）。handler 取 `#[dns_query]` 标注
    /// 即注册的解析入口（多条时取第一条）；尚未标注任何 handler 时报错。
    pub async fn serve(&mut self) -> anyhow::Result<()> {
        let resolver = take_inventory_resolver()?;
        use std::sync::{atomic::AtomicUsize, Arc};
        let udp = Arc::new(tokio::net::UdpSocket::bind(&self.addr).await?);
        let tcp = tokio::net::TcpListener::bind(&self.addr).await?;
        let semaphore = Arc::new(tokio::sync::Semaphore::new(self.config.max_concurrent));
        let timeout = self.config.timeout;
        let inflight = Arc::new(AtomicUsize::new(0));

        let udp_task = tokio::spawn(udp_loop(
            Arc::clone(&udp),
            Arc::clone(&resolver),
            Arc::clone(&semaphore),
            timeout,
            Arc::clone(&inflight),
        ));
        let tcp_task = tokio::spawn(tcp_loop(
            tcp,
            resolver,
            semaphore,
            timeout,
            Arc::clone(&inflight),
        ));

        match self.shutdown.take() {
            Some(rx) => {
                let _ = rx.await;
            }
            None => std::future::pending::<()>().await,
        }
        udp_task.abort();
        tcp_task.abort();

        drain_inflight(&inflight, self.grace).await;
        Ok(())
    }
}

// ---------- DoT 服务器（RFC 7858，TLS over TCP 853 端口） ----------

/// DoT 协议服务器（TLS over TCP，RFC 7858）：wire 编解码与标准 DNS 的
/// TCP 形态完全一致（2 字节大端长度前缀多查询循环），handler 与 DoH/
/// 标准 DNS 复用同一份——`#[dns_query]` 标注即注册，`serve(cert_file,
/// key_file)` 无参 resolver 自动取用。
///
/// ```ignore
/// let mut srv = potato::DotServer::new("0.0.0.0:853");
/// srv.serve("cert.pem", "key.pem").await
/// ```
#[cfg(feature = "tls")]
pub struct DotServer {
    addr: String,
    config: DnsConfig,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    grace: std::time::Duration,
}

#[cfg(feature = "tls")]
impl DotServer {
    /// 创建监听指定地址的 DoT 服务器。
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            config: DnsConfig::default(),
            shutdown: None,
            grace: std::time::Duration::from_secs(5),
        }
    }

    /// 调整配置（收 Fn，可重复调用；与 [`DnsServer`] 共用 [`DnsConfig`]）。
    pub fn configure(&mut self, callback: impl Fn(&mut DnsConfig)) -> anyhow::Result<()> {
        callback(&mut self.config);
        Ok(())
    }

    /// 请求优雅关闭（与 HttpServer 同名同语义；Sender 被 drop 同样触发）。
    pub fn shutdown_signal(&mut self) -> anyhow::Result<tokio::sync::oneshot::Sender<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.shutdown = Some(rx);
        Ok(tx)
    }

    /// 设置优雅关闭的连接排空上限时长。
    pub fn set_shutdown_grace(&mut self, grace: std::time::Duration) {
        self.grace = grace;
    }

    /// 启动监听，直到收到 shutdown 信号并排空在途查询（上限
    /// `set_shutdown_grace`）。handler 取 `#[dns_query]` 标注即注册的
    /// 解析入口（多条时取第一条）；尚未标注任何 handler 时报错。
    pub async fn serve(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        use std::sync::Arc;
        let resolver = take_inventory_resolver()?;
        let tls = build_dot_tls_acceptor(cert_file, key_file)?;
        let tcp = tokio::net::TcpListener::bind(&self.addr).await?;
        let semaphore = Arc::new(tokio::sync::Semaphore::new(self.config.max_concurrent));
        let timeout = self.config.timeout;
        let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let accept_task = tokio::spawn(tls_dns_accept_loop(
            tcp,
            tls,
            resolver,
            semaphore,
            timeout,
            inflight.clone(),
        ));

        match self.shutdown.take() {
            Some(rx) => {
                let _ = rx.await;
            }
            None => std::future::pending::<()>().await,
        }
        accept_task.abort();
        drain_inflight(&inflight, self.grace).await;
        Ok(())
    }
}

/// TLS accept 循环：每连接 spawn 一个任务（连接内多查询）。
#[cfg(feature = "tls")]
async fn tls_dns_accept_loop(
    tcp: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    resolver: DnsResolver,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    inflight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    loop {
        let Ok((stream, _)) = tcp.accept().await else {
            break;
        };
        let tls = tls.clone();
        spawn_query_task(
            DnsQuerySource::PendingTls(Box::pin(async move { tls.accept(stream).await })),
            Vec::new(),
            resolver.clone(),
            Arc::clone(&semaphore),
            timeout,
            Arc::clone(&inflight),
        );
    }
}

/// 构建无 ALPN 的 DoT TLS acceptor（RFC 7858 未定义 ALPN 标识）。
#[cfg(feature = "tls")]
fn build_dot_tls_acceptor(cert_file: &str, key_file: &str) -> anyhow::Result<tokio_rustls::TlsAcceptor> {
    use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    crate::crypto::install_default_crypto_provider();
    let certs = CertificateDer::pem_file_iter(cert_file)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key_file)?;
    let provider = crate::crypto::default_crypto_provider_arc();
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config)))
}

// ---------- DoQ 服务器（RFC 9250，QUIC 853 端口） ----------

/// DoQ 协议服务器（DNS over QUIC，RFC 9250）：每查询一个双向 stream 事务
/// （客户端 half-close 界定查询边界，无 2 字节长度前缀），ALPN `doq`，
/// handler 与 DoH/标准 DNS/DoT 复用同一份——`#[dns_query]` 标注即注册，
/// `serve(cert_file, key_file)` 无参 resolver 自动取用。
///
/// ```ignore
/// let mut srv = potato::DoqServer::new("0.0.0.0:853");
/// srv.serve("cert.pem", "key.pem").await
/// ```
#[cfg(feature = "doq")]
pub struct DoqServer {
    addr: String,
    config: DnsConfig,
    shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    grace: std::time::Duration,
}

#[cfg(feature = "doq")]
impl DoqServer {
    /// 创建监听指定地址的 DoQ 服务器。
    pub fn new(addr: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            config: DnsConfig::default(),
            shutdown: None,
            grace: std::time::Duration::from_secs(5),
        }
    }

    /// 调整配置（收 Fn，可重复调用；与 [`DnsServer`] 共用 [`DnsConfig`]）。
    pub fn configure(&mut self, callback: impl Fn(&mut DnsConfig)) -> anyhow::Result<()> {
        callback(&mut self.config);
        Ok(())
    }

    /// 请求优雅关闭（与 HttpServer 同名同语义；Sender 被 drop 同样触发）。
    pub fn shutdown_signal(&mut self) -> anyhow::Result<tokio::sync::oneshot::Sender<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.shutdown = Some(rx);
        Ok(tx)
    }

    /// 设置优雅关闭的连接排空上限时长。
    pub fn set_shutdown_grace(&mut self, grace: std::time::Duration) {
        self.grace = grace;
    }

    /// 启动监听，直到收到 shutdown 信号并排空在途查询（上限
    /// `set_shutdown_grace`）。handler 取 `#[dns_query]` 标注即注册的
    /// 解析入口（多条时取第一条）；尚未标注任何 handler 时报错。
    pub async fn serve(&mut self, cert_file: &str, key_file: &str) -> anyhow::Result<()> {
        use quinn::crypto::rustls::QuicServerConfig;
        use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

        let resolver = take_inventory_resolver()?;
        crate::crypto::install_default_crypto_provider();
        let certs = CertificateDer::pem_file_iter(cert_file)?.collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(key_file)?;
        let provider = crate::crypto::default_crypto_provider_arc();
        let mut tls = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        // RFC 9250 §4.3：DoQ 端点 ALPN 标识固定为 "doq"。
        tls.alpn_protocols = vec![b"doq".to_vec()];
        let mut server_config = quinn::ServerConfig::with_crypto(std::sync::Arc::new(
            QuicServerConfig::try_from(tls)?,
        ));
        // DoQ 只用双向流；单向流额度归零。
        let transport = std::sync::Arc::get_mut(&mut server_config.transport)
            .ok_or_else(|| anyhow::anyhow!("DoqServer: quinn transport config not mutable"))?;
        transport.max_concurrent_bidi_streams((self.config.max_concurrent as u32).into());
        transport.max_concurrent_uni_streams(0u32.into());

        let addr: std::net::SocketAddr = self.addr.parse()?;
        let endpoint = quinn::Endpoint::server(server_config, addr)?;
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(self.config.max_concurrent));
        let timeout = self.config.timeout;
        let inflight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let accept_task = tokio::spawn(doq_accept_loop(
            endpoint,
            resolver,
            semaphore,
            timeout,
            inflight.clone(),
        ));

        match self.shutdown.take() {
            Some(rx) => {
                let _ = rx.await;
            }
            None => std::future::pending::<()>().await,
        }
        accept_task.abort();
        drain_inflight(&inflight, self.grace).await;
        Ok(())
    }
}

/// DoQ accept 循环：每连接 spawn 一个任务（连接内多 stream 事务）。
#[cfg(feature = "doq")]
async fn doq_accept_loop(
    endpoint: quinn::Endpoint,
    resolver: DnsResolver,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    inflight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    loop {
        let Some(connecting) = endpoint.accept().await else {
            break;
        };
        let resolver = resolver.clone();
        let semaphore = semaphore.clone();
        let inflight = inflight.clone();
        inflight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(async move {
            let _permit = semaphore.acquire().await;
            if let Ok(connection) = connecting.await {
                doq_connection_loop(connection, &resolver, timeout).await;
            }
            inflight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
}

/// DoQ 单连接循环：每双向 stream 一个查询事务（RFC 9250 §4.2——客户端
/// half-close 界定查询，服务端读全查询、写应答后同样 half-close）。
#[cfg(feature = "doq")]
async fn doq_connection_loop(
    connection: quinn::Connection,
    resolver: &DnsResolver,
    timeout: std::time::Duration,
) {
    loop {
        let Ok((mut send, mut recv)) = connection.accept_bi().await else {
            break;
        };
        let read = async {
            let wire = recv
                .read_to_end(SECURE_DNS_MAX_RESPONSE)
                .await
                .map_err(|e| anyhow::anyhow!("doq read query: {e}"))?;
            anyhow::Ok(wire)
        };
        let Ok(wire) = tokio::time::timeout(timeout, read).await else {
            break;
        };
        let Ok(wire) = wire else {
            break;
        };
        let Some(response) = handle_wire(&wire, resolver).await else {
            continue;
        };
        let write = async {
            send.write_all(&response).await?;
            // half-close 交还结束权（客户端读完即 stop）
            let _ = send.finish();
            anyhow::Ok(())
        };
        if tokio::time::timeout(timeout, write).await.is_err() {
            break;
        }
    }
}

// ---------- 服务端家族共用件 ----------

/// 取 inventory 注册的标准 DNS 解析入口（多条时取第一条；无条目报错）。
fn take_inventory_resolver() -> anyhow::Result<DnsResolver> {
    match crate::inventory::iter::<DnsResolverFlag>().next() {
        Some(flag) => Ok(std::sync::Arc::new(flag.resolve)),
        None => anyhow::bail!(
            "DnsServer::serve: no resolver registered; annotate a handler with #[potato::dns_query] first"
        ),
    }
}

/// 排空在途查询：最多等 grace 时长。
async fn drain_inflight(
    inflight: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    grace: std::time::Duration,
) {
    use std::sync::atomic::Ordering;
    let _ = tokio::time::timeout(grace, async {
        loop {
            if inflight.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// UDP 收发循环：单查询 spawn 单任务（受信号量与超时约束）。
async fn udp_loop(
    udp: std::sync::Arc<tokio::net::UdpSocket>,
    resolver: DnsResolver,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    inflight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    loop {
        // 缓冲移动进 async 块、随接收结果 owned 返回（无借用冲突）
        let recv = async {
            let mut buf = vec![0u8; UDP_RECV_BUF];
            udp.recv_from(&mut buf)
                .await
                .map(|(len, peer)| {
                    buf.truncate(len);
                    (buf, peer)
                })
        };
        let Ok((wire, peer)) = recv.await else {
            break;
        };
        spawn_query_task(
            DnsQuerySource::Udp(Arc::clone(&udp), peer),
            wire,
            Arc::clone(&resolver),
            Arc::clone(&semaphore),
            timeout,
            Arc::clone(&inflight),
        );
    }
}

/// TCP accept 循环：每连接 spawn 一个任务（连接内多查询）。
async fn tcp_loop(
    tcp: tokio::net::TcpListener,
    resolver: DnsResolver,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    inflight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    loop {
        let Ok((stream, _)) = tcp.accept().await else {
            break;
        };
        spawn_query_task(
            DnsQuerySource::Tcp(stream),
            Vec::new(),
            resolver.clone(),
            Arc::clone(&semaphore),
            timeout,
            Arc::clone(&inflight),
        );
    }
}

/// 在途计数登记 + 受信号量与超时约束地 spawn 单查询处理任务。
fn spawn_query_task(
    source: DnsQuerySource,
    wire: Vec<u8>,
    resolver: DnsResolver,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: std::time::Duration,
    inflight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::Ordering;
    inflight.fetch_add(1, Ordering::SeqCst);
    tokio::spawn(async move {
        let _permit = semaphore.acquire().await;
        let _ = tokio::time::timeout(timeout, run_source(source, wire, &resolver)).await;
        inflight.fetch_sub(1, Ordering::SeqCst);
    });
}

/// 查询来源：UDP（socket + 对端地址，单发单收）、TCP 连接（2 字节长度
/// 前缀多查询循环）或待握手的 TLS 连接（DoT，握手完成后同 TCP 形态）。
enum DnsQuerySource {
    Udp(std::sync::Arc<tokio::net::UdpSocket>, std::net::SocketAddr),
    Tcp(tokio::net::TcpStream),
    #[cfg(feature = "tls")]
    PendingTls(
        std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = std::io::Result<
                            tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
                        >,
                    > + Send,
            >,
        >,
    ),
}

/// 处理一个查询来源直到结束。
async fn run_source(source: DnsQuerySource, wire: Vec<u8>, resolver: &DnsResolver) {
    match source {
        DnsQuerySource::Udp(sock, peer) => {
            let response = handle_wire(&wire, resolver).await;
            if let Some(response) = response {
                let _ = sock.send_to(&response, peer).await;
            }
        }
        DnsQuerySource::Tcp(stream) => framed_dns_loop(stream, resolver).await,
        #[cfg(feature = "tls")]
        DnsQuerySource::PendingTls(handshake) => {
            // TLS 握手失败：连接废弃
            if let Ok(stream) = handshake.await {
                framed_dns_loop(stream, resolver).await;
            }
        }
    }
}

/// 2 字节大端长度前缀多查询循环（标准 DNS TCP 与 DoT 共用形态）。
async fn framed_dns_loop<S>(mut stream: S, resolver: &DnsResolver)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let mut len_buf = [0u8; 2];
        if stream.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let mut wire = vec![0u8; u16::from_be_bytes(len_buf) as usize];
        if stream.read_exact(&mut wire).await.is_err() {
            break;
        }
        let Some(response) = handle_wire(&wire, resolver).await else {
            continue;
        };
        let mut framed = Vec::with_capacity(response.len() + 2);
        framed.extend_from_slice(&(response.len() as u16).to_be_bytes());
        framed.extend_from_slice(&response);
        if stream.write_all(&framed).await.is_err() {
            break;
        }
    }
}

/// 单条 DNS wire 查询 → 应答 wire（解析失败静默丢弃，UDP DNS 惯例）。
async fn handle_wire(wire: &[u8], resolver: &DnsResolver) -> Option<Vec<u8>> {
    let q = parse_query(wire).ok()?;
    let answer = resolver(&q.name, q.rtype).await;
    Some(answer_to_wire(&q, answer))
}

// ---------- 客户端 ----------

/// 统一查询入口（标准协议形态）：`dns://host[:port]` 走标准 DNS（UDP 53
/// 缺省、TC 截断自动转 TCP），`tls://` 走 DoT、`quic://` 走 DoQ（RFC 9250，
/// 需 `doq` feature；均 853 缺省），`http(s)://` 走 DoH。NXDOMAIN →
/// `Ok(None)`，NODATA → `Ok(Some(vec![]))`。
pub async fn dns_query_records(
    url: &str,
    host: &str,
    rtype: RecordType,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    dns_query_records_with_tls(url, host, rtype, None).await
}

/// [`dns_query_records`] 宽形态：自签/私有解析器场景携带 TLS 配置（追加
/// 根证书、mTLS 身份、跳过校验）。`tls://`/`quic://` 两族 scheme 生效，
/// 其余形态忽略。
pub async fn dns_query_records_with_tls(
    url: &str,
    host: &str,
    rtype: RecordType,
    tls: Option<&crate::client::ClientTlsConfig>,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    if let Some(rest) = url.strip_prefix("dns://") {
        let (addr, port) = split_host_port(rest, DEFAULT_DNS_PORT)?;
        return resolve_standard_dns(addr, port, host, rtype).await;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return resolve_doh(url, host, rtype).await;
    }
    if let Some(rest) = url.strip_prefix("tls://") {
        return resolve_dot(rest, host, rtype, tls).await;
    }
    if let Some(rest) = url.strip_prefix("quic://") {
        #[cfg(feature = "doq")]
        return resolve_doq(rest, host, rtype, tls).await;
        #[cfg(not(feature = "doq"))]
        {
            let _ = rest;
            anyhow::bail!("quic:// (DoQ) requires the `doq` feature")
        }
    }
    anyhow::bail!(
        "unsupported url scheme (expect dns:// tls:// quic:// or http(s)://): {url}"
    )
}

/// 窄形态统一入口（与服务端 `#[potato::dns_query]` 同词同返回形）：查询
/// A，未命中再查 AAAA，返回首个地址。NXDOMAIN → `Ok(None)`。
pub async fn dns_query(url: &str, host: &str) -> anyhow::Result<Option<IpAddr>> {
    dns_query_with_tls(url, host, None).await
}

/// [`dns_query`] 宽形态：携带 TLS 配置（见
/// [`dns_query_records_with_tls`]）。
pub async fn dns_query_with_tls(
    url: &str,
    host: &str,
    tls: Option<&crate::client::ClientTlsConfig>,
) -> anyhow::Result<Option<IpAddr>> {
    let first_ip = |records: &Vec<DohRecord>| {
        records.iter().find_map(|rec| match &rec.rdata {
            DohRData::A(ip) => Some(IpAddr::V4(*ip)),
            DohRData::Aaaa(ip) => Some(IpAddr::V6(*ip)),
            _ => None,
        })
    };
    match dns_query_records_with_tls(url, host, RecordType::A, tls).await? {
        Some(records) => {
            if let Some(ip) = first_ip(&records) {
                return Ok(Some(ip));
            }
        }
        None => return Ok(None),
    }
    match dns_query_records_with_tls(url, host, RecordType::Aaaa, tls).await? {
        Some(records) => Ok(first_ip(&records)),
        None => Ok(None),
    }
}

/// 构造查询 wire（ID 由调用方填充：客户端随机、服务端透传）。
fn build_query_wire(id: u16, name: &str, rtype: RecordType) -> Vec<u8> {
    let mut out = Vec::with_capacity(17 + name.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.push(0x01); // RD=1
    out.push(0x00);
    out.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // QDCOUNT = 1
    write_name(&mut out, &name.to_ascii_lowercase());
    out.extend_from_slice(&rtype.to_u16().to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    out
}

/// DoH 查询（GET `?dns=` 形态，可经中间缓存）。
async fn resolve_doh(
    url: &str,
    host: &str,
    rtype: RecordType,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    let wire = build_query_wire(0, host, rtype);
    let dns_param = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&wire);
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut res = crate::client::get_versioned(
        crate::client::http11(format!("{url}{sep}dns={dns_param}")),
        Vec::new(),
    )
    .await?;
    anyhow::ensure!(res.http_code == 200, "doh http status {}", res.http_code);
    finish_response(res.body.data().await)
}

/// 标准 DNS 查询：UDP 优先，TC 截断转 TCP。
async fn resolve_standard_dns(
    addr: &str,
    port: u16,
    host: &str,
    rtype: RecordType,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    let id: u16 = rand::random();
    let wire = build_query_wire(id, host, rtype);
    let mut response = query_udp(addr, port, &wire).await?;
    // TC 位（0x0200）：应答被截断，转 TCP 全量重查
    if response.len() >= 3 && response[2] & 0x02 != 0 {
        response = query_tcp(addr, port, &wire).await?;
    }
    anyhow::ensure!(
        response.len() >= 2 && u16::from_be_bytes([response[0], response[1]]) == id,
        "dns response id mismatch"
    );
    finish_response(&response)
}

/// 拆安全 DNS url 剥 scheme 后的主机与端口（支持 `[v6]:port` 形态，
/// 端口缺省值随承载族：标准 DNS 53 / DoT 与 DoQ 853）。
fn split_host_port(rest: &str, default_port: u16) -> anyhow::Result<(&str, u16)> {
    if let Some(close) = rest.rfind(']') {
        let host = rest
            .get(1..close)
            .ok_or_else(|| anyhow::anyhow!("bad dns url host"))?;
        let port = rest
            .get(close + 1..)
            .and_then(|s| s.strip_prefix(':'))
            .map(str::parse)
            .transpose()?
            .unwrap_or(default_port);
        return Ok((host, port));
    }
    match rest.rsplit_once(':') {
        Some((host, port)) => Ok((host, port.parse()?)),
        None => Ok((rest, default_port)),
    }
}

/// UDP 单发单收（超时 [`QUERY_TIMEOUT`]）。
async fn query_udp(addr: &str, port: u16, wire: &[u8]) -> anyhow::Result<Vec<u8>> {
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    sock.connect((addr, port)).await?;
    sock.send(wire).await?;
    let mut buf = vec![0u8; UDP_RECV_BUF];
    let n = tokio::time::timeout(QUERY_TIMEOUT, sock.recv(&mut buf)).await??;
    buf.truncate(n);
    Ok(buf)
}

/// 2 字节大端长度前缀单查询读写（标准 DNS TCP 与 DoT 共用形态）。
async fn query_framed_stream<S>(mut stream: S, wire: &[u8]) -> anyhow::Result<Vec<u8>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut req = Vec::with_capacity(wire.len() + 2);
    req.extend_from_slice(&(wire.len() as u16).to_be_bytes());
    req.extend_from_slice(wire);
    stream.write_all(&req).await?;
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let mut body = vec![0u8; u16::from_be_bytes(len_buf) as usize];
    stream.read_exact(&mut body).await?;
    anyhow::Ok(body)
}

/// TCP 查询（2 字节大端长度前缀，超时 [`QUERY_TIMEOUT`]）。
async fn query_tcp(addr: &str, port: u16, wire: &[u8]) -> anyhow::Result<Vec<u8>> {
    let stream = tokio::net::TcpStream::connect((addr, port)).await?;
    let write = query_framed_stream(stream, wire);
    tokio::time::timeout(QUERY_TIMEOUT, write).await?
}

/// DoT 查询（TLS over TCP，RFC 7858；2 字节前缀单查询，超时
/// [`QUERY_TIMEOUT`]）。`rest` 为剥 `tls://` 前缀后的 host[:port]。
#[cfg(feature = "tls")]
async fn resolve_dot(
    rest: &str,
    host: &str,
    rtype: RecordType,
    tls: Option<&crate::client::ClientTlsConfig>,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    let (addr, port) = split_host_port(rest, DEFAULT_SECURE_DNS_PORT)?;
    let id: u16 = rand::random();
    let wire = build_query_wire(id, host, rtype);
    let tls = tls
        .cloned()
        .unwrap_or_else(crate::client::ClientTlsConfig::new);
    // DoT 无 ALPN 约定（RFC 7858 未定义标识）
    let config = std::sync::Arc::new(tls.build_client_config(Vec::new())?);
    let connector = tokio_rustls::TlsConnector::from(config);
    let server_name =
        tokio_rustls::rustls::pki_types::ServerName::try_from(addr.to_owned())
            .map_err(|e| anyhow::anyhow!("bad tls server name: {e}"))?;
    let stream = connector
        .connect(server_name, tokio::net::TcpStream::connect((addr, port)).await?)
        .await?;
    let write = query_framed_stream(stream, &wire);
    let response = tokio::time::timeout(QUERY_TIMEOUT, write).await??;
    finish_secure_response(id, &response)
}

/// DoQ 查询（DNS over QUIC，RFC 9250；每查询一个双向 stream 事务——客户端
/// half-close 界定查询、读全应答，ALPN `doq`，超时 [`QUERY_TIMEOUT`]）。
#[cfg(feature = "doq")]
async fn resolve_doq(
    rest: &str,
    host: &str,
    rtype: RecordType,
    tls: Option<&crate::client::ClientTlsConfig>,
) -> anyhow::Result<Option<Vec<DohRecord>>> {
    let (server_name, port) = split_host_port(rest, DEFAULT_SECURE_DNS_PORT)?;
    let id: u16 = rand::random();
    let wire = build_query_wire(id, host, rtype);
    let tls = tls
        .cloned()
        .unwrap_or_else(crate::client::ClientTlsConfig::new);
    // RFC 9250 §4.3：DoQ 客户端 ALPN 标识固定为 "doq"
    let config = tls.build_client_config(vec![b"doq".to_vec()])?;
    // QUIC 握手本地地址族须与目标一致（IPv6-only socket 收发不了 IPv4 目的）
    let target: std::net::SocketAddr = tokio::net::lookup_host((server_name, port))
        .await?
        .next()
        .ok_or_else(|| anyhow::anyhow!("doq target unresolved: {server_name}:{port}"))?;
    let bind: std::net::SocketAddr = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    }
    .parse()?;
    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(std::sync::Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(config)?,
    )));

    let result = async {
        let connection = endpoint.connect(target, server_name)?.await?;
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(&wire).await?;
        // half-close 界定查询边界（RFC 9250 §4.2.1）
        let _ = send.finish();
        recv.read_to_end(SECURE_DNS_MAX_RESPONSE)
            .await
            .map_err(|e| anyhow::anyhow!("doq read response: {e}"))
    };
    let response = tokio::time::timeout(QUERY_TIMEOUT, result).await??;
    finish_secure_response(id, &response)
}

/// 安全承载族应答分诊：ID 回显校验 + [`finish_response`]。
fn finish_secure_response(id: u16, response: &[u8]) -> anyhow::Result<Option<Vec<DohRecord>>> {
    anyhow::ensure!(
        response.len() >= 2 && u16::from_be_bytes([response[0], response[1]]) == id,
        "dns response id mismatch"
    );
    finish_response(response)
}

/// 应答 wire 分诊：NXDOMAIN → None、NODATA → Some(空)、其余非零 RCODE → Err。
fn finish_response(wire: &[u8]) -> anyhow::Result<Option<Vec<DohRecord>>> {
    let parsed = parse_response(wire).map_err(|e| anyhow::anyhow!(e))?;
    match parsed.rcode {
        0 => Ok(Some(parsed.records)),
        3 => Ok(None),
        rcode => anyhow::bail!("dns rcode {rcode}"),
    }
}

// ---------- 测试 ----------

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 A 查询 wire 的测试辅助。
    fn make_query(name: &str, rtype: u16) -> Vec<u8> {
        let mut out = vec![0xAB, 0xCD, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.extend_from_slice(&[0]);
        out.extend_from_slice(&rtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out
    }

    #[test]
    fn roundtrip_narrow_a() {
        let wire = make_query("My.Test", 1);
        let q = parse_query(&wire).unwrap();
        // qname 统一小写
        assert_eq!(q.name, "my.test");
        assert_eq!(q.rtype, RecordType::A);
        assert_eq!(q.id, 0xABCD);
        // 窄形态：文本 IP，AAAA 查询应被过滤为 NODATA
        let answer = answer_from_ip_text(Some("192.0.2.10"));
        let res = build_doh_response(&q, answer);
        assert_eq!(
            res.headers.get("Content-Type").map(|v| v.to_string()),
            Some("application/dns-message".to_owned())
        );
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        let parsed = parse_response(&body).unwrap();
        assert_eq!(parsed.rcode, 0);
        assert_eq!(parsed.records.len(), 1);
        assert_eq!(parsed.records[0].rdata, DohRData::A("192.0.2.10".parse().unwrap()));
    }

    #[test]
    fn roundtrip_txt_and_nxdomain() {
        let q = parse_query(&make_query("my.test", 16)).unwrap();
        let answer = answer_from_records(Some(vec![
            DohRecord::txt(["v=spf1 -all"]).ttl(300),
            DohRecord::txt(["second"]),
        ]));
        let res = build_doh_response(&q, answer);
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        let parsed = parse_response(&body).unwrap();
        assert_eq!(parsed.records.len(), 2);
        assert_eq!(parsed.records[0].ttl, 300);
        assert_eq!(
            parsed.records[0].rdata,
            DohRData::Txt(vec![Cow::Borrowed("v=spf1 -all")])
        );

        // NXDOMAIN
        let q = parse_query(&make_query("missing.test", 1)).unwrap();
        let res = build_doh_response(&q, DohAnswer::NxDomain);
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        assert_eq!(parse_response(&body).unwrap().rcode, 3);
    }

    #[test]
    fn standard_dns_wire_roundtrip() {
        // build_query_wire + finish_response 与服务端应答互通
        let query_wire = build_query_wire(0x1234, "gw.test", RecordType::A);
        let q = parse_query(&query_wire).unwrap();
        let res = build_doh_response(&q, answer_from_ip_text(Some("192.0.2.11")));
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        // 客户端视角：ID 匹配 + 解析出 A 记录
        assert_eq!(u16::from_be_bytes([body[0], body[1]]), 0x1234);
        match finish_response(&body).unwrap() {
            Some(records) => {
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].rdata, DohRData::A("192.0.2.11".parse().unwrap()));
            }
            None => panic!("expect records"),
        }
        // NXDOMAIN → None
        let res = build_doh_response(&q, DohAnswer::NxDomain);
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        assert!(finish_response(&body).unwrap().is_none());
    }

    #[test]
    fn split_host_port_forms() {
        assert_eq!(
            split_host_port("192.168.1.1", DEFAULT_DNS_PORT).unwrap(),
            ("192.168.1.1", 53)
        );
        assert_eq!(
            split_host_port("8.8.8.8:5353", DEFAULT_SECURE_DNS_PORT).unwrap(),
            ("8.8.8.8", 5353)
        );
        assert_eq!(
            split_host_port("[::1]:5354", DEFAULT_SECURE_DNS_PORT).unwrap(),
            ("::1", 5354)
        );
        assert_eq!(
            split_host_port("[::1]", DEFAULT_SECURE_DNS_PORT).unwrap(),
            ("::1", 853)
        );
    }

    #[test]
    fn cname_pointer_decode() {
        // 应答里 NAME/RDATA 均用压缩指针指向 question 域名（offset 12）
        let query = make_query("a.b.test", 5);
        let q = parse_query(&query).unwrap();
        let answer = DohAnswer::Records(vec![DohRecord::cname("target.b.test")]);
        let res = build_doh_response(&q, answer);
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        let parsed = parse_response(&body).unwrap();
        assert_eq!(
            parsed.records[0].rdata,
            DohRData::Cname(Cow::Owned("target.b.test".to_owned()))
        );
    }

    /// 构造带查询串的 GET 请求（JSON API 形态入口）。
    fn make_get_request(query: &str, accept: &str) -> HttpRequest {
        let mut req = HttpRequest::default();
        req.method = HttpMethod::GET;
        req.url_query_raw = Some(query.to_owned().into());
        if !accept.is_empty() {
            req.headers.insert("Accept".into(), accept.to_owned().into());
        }
        req
    }

    /// 读取响应 JSON 体（Data 形态）。
    fn response_json(res: HttpResponse) -> serde_json::Value {
        assert_eq!(
            res.headers.get("Content-Type").map(|v| v.to_string()),
            Some("application/dns-json".to_owned())
        );
        let body = match res.body {
            crate::HttpResponseBody::Data(data) => data,
            _ => panic!("expect data body"),
        };
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn json_api_a_query() {
        let mut req = make_get_request("name=My.Test&type=A", "application/dns-json");
        let q = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(parse_doh_request(&mut req))
            .unwrap();
        // 参数形态：统一小写 + from_json 标记
        assert_eq!(q.name, "my.test");
        assert_eq!(q.rtype, RecordType::A);
        assert!(q.from_json);
        assert!(!q.from_get);
        let res = build_doh_response(&q, answer_from_ip_text(Some("192.0.2.10")));
        let v = response_json(res);
        assert_eq!(v["Status"], 0);
        assert_eq!(v["RD"], true);
        assert_eq!(v["RA"], true);
        assert_eq!(v["Question"][0]["name"], "my.test.");
        assert_eq!(v["Question"][0]["type"], 1);
        assert_eq!(v["Answer"][0]["name"], "my.test.");
        assert_eq!(v["Answer"][0]["type"], 1);
        assert_eq!(v["Answer"][0]["data"], "192.0.2.10");
    }

    #[test]
    fn json_api_type_forms_and_nxdomain() {
        // type 缺省 A / 名称形态 / 数字形态
        for (param, expect) in [
            (None, RecordType::A),
            (Some("AAAA"), RecordType::Aaaa),
            (Some("28"), RecordType::Aaaa),
            (Some("mx"), RecordType::Mx),
            (Some("ANY"), RecordType::Any),
        ] {
            let query = match param {
                Some(v) => format!("name=x.test&type={v}"),
                None => "name=x.test".to_owned(),
            };
            let mut req = make_get_request(&query, "");
            let q = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(parse_doh_request(&mut req))
                .unwrap();
            assert_eq!(q.rtype, expect);
        }

        // NXDOMAIN：Status=3 且无 Answer 键
        let mut req = make_get_request("name=missing.test", "");
        let q = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(parse_doh_request(&mut req))
            .unwrap();
        let res = build_doh_response(&q, DohAnswer::NxDomain);
        let v = response_json(res);
        assert_eq!(v["Status"], 3);
        assert!(v.get("Answer").is_none());

        // NODATA：Status=0 且无 Answer 键
        let res = build_doh_response(&q, DohAnswer::Records(Vec::new()));
        let v = response_json(res);
        assert_eq!(v["Status"], 0);
        assert!(v.get("Answer").is_none());
    }

    #[test]
    fn json_api_record_text_forms() {
        let mut req = make_get_request("name=x.test&type=ANY", "");
        let q = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(parse_doh_request(&mut req))
            .unwrap();
        let res = build_doh_response(
            &q,
            DohAnswer::Records(vec![
                DohRecord::txt(["v=spf1 -all", "part2"]).ttl(120),
                DohRecord::cname("target.x.test"),
                DohRecord::mx(10, "mx.x.test"),
                DohRecord::srv(1, 2, 443, "srv.x.test"),
                DohRecord::raw(64, vec![1, 2, 3]),
            ]),
        );
        let v = response_json(res);
        let answers = v["Answer"].as_array().unwrap();
        assert_eq!(answers.len(), 5);
        assert_eq!(answers[0]["data"], "\"v=spf1 -all\" \"part2\"");
        assert_eq!(answers[0]["TTL"], 120);
        assert_eq!(answers[0]["type"], 16);
        assert_eq!(answers[1]["data"], "target.x.test.");
        assert_eq!(answers[2]["data"], "10 mx.x.test.");
        assert_eq!(answers[3]["data"], "1 2 443 srv.x.test.");
        // Raw：base64（URL_SAFE_NO_PAD，[1,2,3] → "AQID"）
        assert_eq!(answers[4]["data"], "AQID");
    }

    /// 断言请求被 400 拒绝（[`DohQuery`] 无 Debug，走 match 取错误响应）。
    fn expect_bad_request(req: &mut HttpRequest) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        match runtime.block_on(parse_doh_request(req)) {
            Err(res) => assert_eq!(res.http_code, 400),
            Ok(_) => panic!("expect 400 bad request"),
        }
    }

    #[test]
    fn json_api_bad_requests() {
        // 缺 name 且非 dns-json Accept → 400 missing dns parameter
        expect_bad_request(&mut make_get_request("", ""));
        // 缺 name 但 Accept: application/dns-json → 400 missing name
        expect_bad_request(&mut make_get_request("", "application/dns-json"));
        // 非法 type 参数 → 400
        expect_bad_request(&mut make_get_request("name=x.test&type=BOGUS", ""));
        // dns= 优先于 name=（wire 形态不受 JSON 影响）
        let dns_param =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(make_query("x.test", 1));
        let mut req = make_get_request(&format!("dns={dns_param}&name=x.test"), "");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let q = runtime.block_on(parse_doh_request(&mut req)).unwrap();
        assert!(!q.from_json);
        assert_eq!(q.rtype, RecordType::A);
    }
}
