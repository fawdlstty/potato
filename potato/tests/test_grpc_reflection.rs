#![cfg(feature = "grpc")]
//! 内置 gRPC Server Reflection 回归（v1alpha + v1 双服务名）：
//! list_services 全量列出（含内置 Health 与 reflection 自身）、
//! file_containing_symbol / file_by_filename 描述符闭包下发、未知符号
//! error_response(NOT_FOUND=5)。客户端不发 proto 生成物，请求一律手工
//! wire 编码（grpcurl 同款用法：单请求帧 + 读响应流），响应做裸字节
//! 断言（不引 prost-types）。

use potato::grpc::GrpcChannel;

/// 测试端口段（本仓约定 1024-32767，各测试文件分段独占；health 占
/// 22800 段，reflection 从 22900 起）
static PORT_COUNTER: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(22900);

fn get_test_port() -> u16 {
    PORT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

async fn start_h2c_server() -> anyhow::Result<String> {
    let port = get_test_port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = potato::HttpServer::new(addr.clone());
    server.configure(|ctx| {
        ctx.use_handlers();
    })?;
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    // h2c 就绪窗口：客户端连接自带重试语义
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Ok(addr)
}

// ---------- 手工 wire 编码辅助（ServerReflectionRequest） ----------

/// string 字段编码（tag = field<<3|2）
fn req_str(field: u32, value: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    potato::grpc::wire::put_tag(&mut buf, field, potato::grpc::wire::WIRE_LEN);
    potato::grpc::wire::put_ld_bytes(&mut buf, value.as_bytes());
    buf
}

/// varint 解码（测试自用）
fn get_uvarint(buf: &mut &[u8]) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.first()?;
        *buf = &buf[1..];
        result |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// protobuf 顶层字段遍历：产出 (字段号, 载荷切片)。只认 LEN 型字段
/// （reflection 响应的全部关注点都是 LEN），varint 字段跳过。
fn walk_len_fields(buf: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut rest = buf;
    while !rest.is_empty() {
        let Some(tag) = get_uvarint(&mut rest) else { break };
        let field = (tag >> 3) as u32;
        let wire = (tag & 7) as u8;
        match wire {
            2 => {
                let len = match get_uvarint(&mut rest) {
                    Some(n) => n as usize,
                    None => break,
                };
                if rest.len() < len {
                    break;
                }
                out.push((field, &rest[..len]));
                rest = &rest[len..];
            }
            0 => {
                let _ = get_uvarint(&mut rest);
            }
            _ => break,
        }
    }
    out
}

/// 发起一次 reflection 调用（server-streaming 形态），取全部响应消息。
async fn reflect(addr: &str, path: &str, request: Vec<u8>) -> anyhow::Result<Vec<Vec<u8>>> {
    let channel = GrpcChannel::connect(&format!("http://{addr}"))?;
    let mut stream = channel.invoke_server_streaming(path, request).await?;
    let mut out = Vec::new();
    while let Some(item) = stream.recv().await {
        out.push(item?);
    }
    Ok(out)
}

const V1ALPHA: &str = "/.grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo";
const V1: &str = "/.grpc.reflection.v1.ServerReflection/ServerReflectionInfo";

/// 从响应消息提取 oneof 载荷：返回 (oneof 字段号, 载荷)。
fn response_oneof(resp: &[u8]) -> Option<(u32, &[u8])> {
    walk_len_fields(resp).into_iter().find(|(f, _)| matches!(f, 4..=7))
}

#[tokio::test]
async fn reflection_list_services() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    // list_services = field 7，空串载荷
    let responses = reflect(&addr, V1ALPHA, req_str(7, "")).await?;
    assert_eq!(responses.len(), 1, "one request frame expects exactly one response message");
    let (field, payload) = response_oneof(&responses[0]).expect("oneof must be set");
    assert_eq!(field, 6, "must be list_services_response");

    // ListServiceResponse: repeated field 1 (ServiceResponse)，每个
    // ServiceResponse 内 field 1 = 服务全名字符串
    let mut names = Vec::new();
    for (_, svc) in walk_len_fields(payload) {
        for (_, name) in walk_len_fields(svc) {
            names.push(String::from_utf8_lossy(name).into_owned());
        }
    }
    assert!(
        names.iter().any(|n| n == "grpc.health.v1.Health"),
        "list_services must contain built-in Health, got: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "grpc.reflection.v1alpha.ServerReflection"),
        "list_services must contain reflection v1alpha itself"
    );
    assert!(
        names.iter().any(|n| n == "grpc.reflection.v1.ServerReflection"),
        "list_services must contain reflection v1 itself"
    );
    Ok(())
}

/// v1 服务名同语义可用（双服务名注册）。
#[tokio::test]
async fn reflection_v1_service_name() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let responses = reflect(&addr, V1, req_str(7, "")).await?;
    assert_eq!(responses.len(), 1);
    let (field, _) = response_oneof(&responses[0]).expect("oneof must be set");
    assert_eq!(field, 6, "v1 list_services must answer list_services_response");
    Ok(())
}

#[tokio::test]
async fn reflection_file_containing_symbol() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    // file_containing_symbol = field 4
    let responses = reflect(&addr, V1ALPHA, req_str(4, "grpc.health.v1.Health")).await?;
    let (field, payload) = response_oneof(&responses[0]).expect("oneof must be set");
    assert_eq!(field, 4, "must be file_descriptor_response");

    // FileDescriptorResponse: repeated field 1 = FileDescriptorProto 字节
    // （目标 health.proto + 全部传递依赖，本例无依赖即单文件）。裸字节
    // 断言：描述符里能找到服务全名与文件名（避免测试引入 prost-types）。
    let mut all_bytes = Vec::new();
    let mut file_count = 0;
    for (_, desc) in walk_len_fields(payload) {
        all_bytes.extend_from_slice(desc);
        file_count += 1;
    }
    assert_eq!(file_count, 1, "health.proto has no dependencies");
    let sym = b"grpc.health.v1.Health";
    assert!(
        all_bytes.windows(sym.len()).any(|w| w == sym),
        "descriptor bytes must contain the service symbol"
    );
    let name = b"health.proto";
    assert!(
        all_bytes.windows(name.len()).any(|w| w == name),
        "descriptor bytes must contain the file name"
    );
    Ok(())
}

#[tokio::test]
async fn reflection_file_by_filename() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    // file_by_filename = field 3
    let responses = reflect(&addr, V1ALPHA, req_str(3, "health.proto")).await?;
    let (field, payload) = response_oneof(&responses[0]).expect("oneof must be set");
    assert_eq!(field, 4, "must be file_descriptor_response");
    let mut all_bytes = Vec::new();
    for (_, desc) in walk_len_fields(payload) {
        all_bytes.extend_from_slice(desc);
    }
    let sym = b"grpc.health.v1.Health";
    assert!(
        all_bytes.windows(sym.len()).any(|w| w == sym),
        "descriptor bytes must contain the service symbol"
    );
    Ok(())
}

#[tokio::test]
async fn reflection_unknown_symbol_not_found() -> anyhow::Result<()> {
    let addr = start_h2c_server().await?;
    let responses = reflect(&addr, V1ALPHA, req_str(4, "no.such.Symbol")).await?;
    let (field, payload) = response_oneof(&responses[0]).expect("oneof must be set");
    assert_eq!(field, 7, "must be error_response");

    // ErrorResponse: field 1 varint error_code，field 2 string error_message
    let mut rest = payload;
    let tag = get_uvarint(&mut rest).expect("error_code tag");
    assert_eq!((tag >> 3) as u32, 1, "first field must be error_code");
    let wire_type = tag & 7;
    assert_eq!(wire_type, 0, "error_code must be varint");
    let code = get_uvarint(&mut rest).expect("error_code value");
    assert_eq!(code, 5, "unknown symbol must yield NOT_FOUND(5)");
    Ok(())
}
