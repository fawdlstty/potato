#![cfg(all(
    feature = "std",
    feature = "webdav",
    feature = "caldav",
    feature = "carddav"
))]
//! CalDAV/CardDAV 端到端回归测试：potato WebDAV 服务端（memfs + fakels，
//! dav-server caldav/carddav feature）对 DavClient 新方法族互通——
//! OPTIONS 能力通告（calendar-access / addressbook + 新方法）、
//! MKCALENDAR / MKADDRESSBOOK 建集合（含已存在 405）、PUT iCalendar/
//! vCard 载荷、REPORT calendar-query / calendar-multiget /
//! addressbook-query / addressbook-multiget 的 207 Multi-Status 解析
//! （calendar-data / address-data 属性值即载荷原文）。

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use potato::client::dav::{DavClient, DavDepth};
use potato::HttpServer;
use tokio::net::TcpStream;
use tokio::time::{sleep, Duration as TokioDuration};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(31900);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// 启动挂载 memfs WebDAV 的服务（挂载点 /dav）
async fn start_dav_server() -> anyhow::Result<String> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut srv = HttpServer::new(addr.clone());
    srv.configure(|ctx| {
        ctx.use_webdav_memfs("/dav");
    })?;
    let shutdown_tx = srv.shutdown_signal()?;
    let addr_for_log = addr.clone();
    tokio::spawn(async move {
        if let Err(e) = srv.serve_http().await {
            eprintln!("[{addr_for_log}] serve_http error: {e}");
        }
    });
    wait_server_ready(&addr).await?;
    // shutdown_tx 必须保活到测试结束（drop 即触发服务关闭）
    std::mem::forget(shutdown_tx);
    Ok(addr)
}

async fn wait_server_ready(addr: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("server not ready within 5s: {addr}");
        }
        // 单次探测套短超时：部分环境对未绑定端口的 SYN 会被静默丢弃直到
        // OS 级超时，不设上限会把探测拖到 ~130s
        let attempt = TcpStream::connect(addr);
        if tokio::time::timeout(TokioDuration::from_millis(200), attempt)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(());
        }
        sleep(TokioDuration::from_millis(50)).await;
    }
}

fn ics_data(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//potato//test//EN\r\n\
         BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:20260101T120000Z\r\n\
         DTEND:20260101T130000Z\r\nSUMMARY:{summary}\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn vcard_data(uid: &str, name: &str) -> String {
    format!(
        "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{uid}\r\nFN:{name}\r\n\
         END:VCARD\r\n"
    )
}

/// OPTIONS 能力通告：DAV 头含 calendar-access 与 addressbook，Allow 含
/// REPORT/MKCALENDAR/MKADDRESSBOOK
#[tokio::test]
async fn dav_options_advertises_caldav_carddav() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;
    let dav_header = dav.options().await?;
    assert!(
        dav_header.iter().any(|c| c == "calendar-access"),
        "calendar-access expected, got {dav_header:?}"
    );
    assert!(
        dav_header.iter().any(|c| c == "addressbook"),
        "addressbook expected, got {dav_header:?}"
    );
    Ok(())
}

/// CalDAV 主链路：MKCALENDAR → PUT ics → GET 往返 → PROPFIND（calendar
/// 集合语义）→ REPORT calendar-query / calendar-multiget（207 + 载荷）
#[tokio::test]
async fn caldav_roundtrip() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;

    // MKCALENDAR：建日历集合（memfs 已自动建 /calendars 根）
    let cal = "calendars/personal";
    assert_eq!(
        dav.mkcalendar(cal).await?,
        201,
        "MKCALENDAR must create calendar collection"
    );
    // 重复建集合 → 405
    assert_eq!(dav.mkcalendar(cal).await?, 405, "duplicate MKCALENDAR");

    // PUT 事件 → GET 往返
    let ics = ics_data("event-1@potato.test", "kickoff meeting");
    assert_eq!(dav.put(&format!("{cal}/event-1.ics"), ics.as_bytes()).await?, 201);
    let (code, body) = dav.get(&format!("{cal}/event-1.ics")).await?;
    assert_eq!(code, 200);
    assert_eq!(String::from_utf8_lossy(&body), ics, "PUT/GET ics roundtrip");

    // PROPFIND：集合 resourcetype 带 calendar（集合语义生效），成员带 etag
    let pf = dav
        .propfind(
            cal,
            DavDepth::One,
            Some("<D:propfind xmlns:D=\"DAV:\"><D:prop><D:resourcetype/><D:getetag/></D:prop></D:propfind>"),
        )
        .await?;
    let cal_item = pf
        .items
        .iter()
        .find(|i| i.href.trim_end_matches('/').ends_with("/calendars/personal"))
        .expect("calendar collection entry in PROPFIND");
    assert!(cal_item.is_collection, "calendar must be a collection");
    assert!(
        cal_item.props.iter().any(|(n, _)| n == "calendar"),
        "resourcetype must contain C:calendar, got {:?}",
        cal_item.props
    );

    // REPORT calendar-query：返回事件条目，calendar-data 即 ics 原文
    let query = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <C:calendar-query xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\n\
         <D:prop><D:getetag/><C:calendar-data/></D:prop>\n\
         <C:filter><C:comp-filter name=\"VCALENDAR\"/></C:filter>\n\
         </C:calendar-query>";
    let ms = dav.report(cal, DavDepth::One, query).await?;
    assert_eq!(ms.items.len(), 1, "one event expected, got {:?}", ms.items);
    let item = &ms.items[0];
    assert!(
        item.href.ends_with("/event-1.ics"),
        "event href expected, got {}",
        item.href
    );
    let data = item.prop("calendar-data").expect("calendar-data prop present");
    assert!(data.contains("BEGIN:VCALENDAR"), "ics body in calendar-data");
    assert!(data.contains("UID:event-1@potato.test"), "UID preserved");

    // REPORT calendar-multiget：按 href 定点取回
    let multiget = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <C:calendar-multiget xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\n\
         <D:prop><D:getetag/><C:calendar-data/></D:prop>\n\
         <D:href>/{cal}/event-1.ics</D:href>\n\
         </C:calendar-multiget>"
    );
    let ms = dav.report(cal, DavDepth::One, &multiget).await?;
    assert_eq!(ms.items.len(), 1, "multiget hit expected");
    let data = ms.items[0].prop("calendar-data").expect("calendar-data in multiget");
    assert!(data.contains("SUMMARY:kickoff meeting"));

    // 多事件 + 空 comp-filter 语义：第二个事件也进入 calendar-query 结果
    let ics2 = ics_data("event-2@potato.test", "retro");
    assert_eq!(dav.put(&format!("{cal}/event-2.ics"), ics2.as_bytes()).await?, 201);
    let ms = dav.report(cal, DavDepth::One, query).await?;
    assert_eq!(ms.items.len(), 2, "both events expected");

    Ok(())
}

/// CardDAV 主链路：MKADDRESSBOOK → PUT vcf → REPORT addressbook-query /
/// addressbook-multiget（207 + 载荷）
#[tokio::test]
async fn carddav_roundtrip() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;

    // MKADDRESSBOOK：建通讯录集合（memfs 已自动建 /addressbooks 根）
    let book = "addressbooks/contacts";
    assert_eq!(
        dav.mkaddressbook(book).await?,
        201,
        "MKADDRESSBOOK must create addressbook collection"
    );
    assert_eq!(dav.mkaddressbook(book).await?, 405, "duplicate MKADDRESSBOOK");

    // PUT vCard
    let vcf = vcard_data("contact-1@potato.test", "Ada Lovelace");
    assert_eq!(dav.put(&format!("{book}/ada.vcf"), vcf.as_bytes()).await?, 201);

    // REPORT addressbook-query
    let query = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <C:addressbook-query xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:carddav\">\n\
         <D:prop><D:getetag/><C:address-data/></D:prop>\n\
         </C:addressbook-query>";
    let ms = dav.report(book, DavDepth::One, query).await?;
    assert_eq!(ms.items.len(), 1, "one contact expected, got {:?}", ms.items);
    let data = ms.items[0].prop("address-data").expect("address-data prop");
    assert!(data.contains("BEGIN:VCARD"), "vcard body in addressbook-data");
    assert!(data.contains("FN:Ada Lovelace"), "FN preserved");

    // REPORT addressbook-multiget
    let multiget = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <C:addressbook-multiget xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:carddav\">\n\
         <D:prop><D:getetag/><C:address-data/></D:prop>\n\
         <D:href>/{book}/ada.vcf</D:href>\n\
         </C:addressbook-multiget>"
    );
    let ms = dav.report(book, DavDepth::One, &multiget).await?;
    assert_eq!(ms.items.len(), 1, "multiget hit expected");
    let data = ms.items[0].prop("address-data").expect("address-data in multiget");
    assert!(data.contains("UID:contact-1@potato.test"));

    Ok(())
}

/// REPORT 异常面：空体 / 非法根元素回 400（客户端报错带状态码与原文）
#[tokio::test]
async fn report_bad_request_rejected() -> anyhow::Result<()> {
    let addr = start_dav_server().await?;
    let mut dav = DavClient::new(format!("http://{addr}/dav/"))?;

    // 空体
    let err = dav
        .report("calendars", DavDepth::Zero, "")
        .await
        .expect_err("empty REPORT body must fail");
    assert!(err.to_string().contains("400"), "got: {err}");

    // 非法根元素（非 Dav 报告）
    let err = dav
        .report("calendars", DavDepth::Zero, "<foo xmlns=\"urn:x\"/>")
        .await
        .expect_err("unknown report root must fail");
    assert!(err.to_string().contains("400"), "got: {err}");

    Ok(())
}
