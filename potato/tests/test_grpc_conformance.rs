//! gRPC 全字段 conformance 回归：potato-build 生成的消息与服务/客户端代码
//! 在真实 h2c 链路上的逐字段往返断言（全部 15 种标量 × singular/optional/
//! repeated/map、oneof、嵌套、递归、well-known 全家桶、跨文件 import、
//! reserved），另覆盖 gRPC-Web h1 的 binary/text/json 三形态。
//!
//! proto 单一来源：`potato/proto/conformance*.proto`（与 examples/
//! grpc_fields_demo 共享），由 build.rs 在 grpc feature 下编译进 OUT_DIR。
#![cfg(feature = "grpc")]

use pb::conformance::v1::{
    AllScalars, ChildEnum, ChildMsg, Deep, Fields, FieldsClient, Inner, Maps, Mid, Mixed, Nested,
    Oneofs, Optionals, Outer, Recursive, ReservedMsg, TopLevelEnum, WellKnowns, ZeroFields,
    nested, outer,
};
use potato::grpc::Result;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

/// 回显服务：打散参数原样重组返回。宏完成 GrpcDispatch 包装与 inventory 注册。
struct EchoFields;

#[potato::grpc(EchoFields)]
impl Fields for EchoFields {
    async fn echo_scalars(
        &self,
        f_double: f64,
        f_float: f32,
        f_int32: i32,
        f_int64: i64,
        f_uint32: u32,
        f_uint64: u64,
        f_sint32: i32,
        f_sint64: i64,
        f_fixed32: u32,
        f_fixed64: u64,
        f_sfixed32: i32,
        f_sfixed64: i64,
        f_bool: bool,
        f_string: String,
        f_bytes: Vec<u8>,
    ) -> Result<AllScalars> {
        Ok(AllScalars {
            f_double: Some(f_double),
            f_float: Some(f_float),
            f_int32: Some(f_int32),
            f_int64: Some(f_int64),
            f_uint32: Some(f_uint32),
            f_uint64: Some(f_uint64),
            f_sint32: Some(f_sint32),
            f_sint64: Some(f_sint64),
            f_fixed32: Some(f_fixed32),
            f_fixed64: Some(f_fixed64),
            f_sfixed32: Some(f_sfixed32),
            f_sfixed64: Some(f_sfixed64),
            f_bool: Some(f_bool),
            f_string: Some(f_string),
            f_bytes: Some(f_bytes),
        })
    }

    async fn echo_optionals(
        &self,
        o_int32: Option<i32>,
        o_int64: Option<i64>,
        o_bool: Option<bool>,
        o_double: Option<f64>,
        o_string: Option<String>,
        o_bytes: Option<Vec<u8>>,
        o_enum: Option<TopLevelEnum>,
        o_msg: Option<Inner>,
    ) -> Result<Optionals> {
        Ok(Optionals {
            o_int32,
            o_int64,
            o_bool,
            o_double,
            o_string,
            o_bytes,
            o_enum,
            o_msg,
        })
    }

    async fn echo_repeateds(
        &self,
        r_int32: Vec<i32>,
        r_double: Vec<f64>,
        r_sint64: Vec<i64>,
        r_bool: Vec<bool>,
        r_string: Vec<String>,
        r_bytes: Vec<Vec<u8>>,
        r_enum: Vec<TopLevelEnum>,
        r_msg: Vec<Inner>,
    ) -> Result<pb::conformance::v1::Repeateds> {
        Ok(pb::conformance::v1::Repeateds {
            r_int32,
            r_double,
            r_sint64,
            r_bool,
            r_string,
            r_bytes,
            r_enum,
            r_msg,
        })
    }

    async fn echo_maps(
        &self,
        m_str_i32: HashMap<String, i32>,
        m_str_str: HashMap<String, String>,
        m_i32_str: HashMap<i32, String>,
        m_i64_f64: HashMap<i64, f64>,
        m_u32_bool: HashMap<u32, bool>,
        m_u64_bytes: HashMap<u64, Vec<u8>>,
        m_bool_str: HashMap<bool, String>,
        m_si64_si32: HashMap<i64, i32>,
        m_str_enum: HashMap<String, TopLevelEnum>,
        m_str_msg: HashMap<String, Inner>,
    ) -> Result<Maps> {
        Ok(Maps {
            m_str_i32,
            m_str_str,
            m_i32_str,
            m_i64_f64,
            m_u32_bool,
            m_u64_bytes,
            m_bool_str,
            m_si64_si32,
            m_str_enum,
            m_str_msg,
        })
    }

    async fn echo_oneofs(
        &self,
        choice: Option<pb::conformance::v1::Choice>,
        before: i32,
    ) -> Result<Oneofs> {
        Ok(Oneofs {
            before: Some(before),
            choice,
        })
    }

    async fn echo_nested(
        &self,
        kind: nested::Kind,
        sub: nested::Sub,
        plain: Inner,
        cross_level: outer::Level,
    ) -> Result<Nested> {
        Ok(Nested {
            kind: Some(kind),
            sub: Some(sub),
            plain: Some(plain),
            cross_level: Some(cross_level),
        })
    }

    async fn echo_deep(
        &self,
        mid: Mid,
        direct: outer::Direct,
    ) -> Result<Deep> {
        Ok(Deep {
            mid: Some(mid),
            direct: Some(direct),
        })
    }

    async fn echo_recursive(
        &self,
        depth: i32,
        child: Recursive,
    ) -> Result<Recursive> {
        Ok(Recursive {
            depth: Some(depth),
            child: Some(Box::new(child)),
        })
    }

    async fn echo_well_knowns(
        &self,
        ts: SystemTime,
        dur: Duration,
        st: potato::serde_json::Map<String, potato::serde_json::Value>,
        val: potato::serde_json::Value,
        list: Vec<potato::serde_json::Value>,
        mask: String,
        any: potato::grpc::Any,
        w_double: f64,
        w_float: f32,
        w_int32: i32,
        w_int64: i64,
        w_uint32: u32,
        w_uint64: u64,
        w_bool: bool,
        w_string: String,
        w_bytes: Vec<u8>,
    ) -> Result<WellKnowns> {
        Ok(WellKnowns {
            ts: Some(ts),
            dur: Some(dur),
            st: Some(st),
            val: Some(val),
            list: Some(list),
            mask: Some(mask),
            any: Some(any),
            w_double: Some(w_double),
            w_float: Some(w_float),
            w_int32: Some(w_int32),
            w_int64: Some(w_int64),
            w_uint32: Some(w_uint32),
            w_uint64: Some(w_uint64),
            w_bool: Some(w_bool),
            w_string: Some(w_string),
            w_bytes: Some(w_bytes),
        })
    }

    async fn echo_mixed(
        &self,
        child: ChildMsg,
        ce: ChildEnum,
        reserved: ReservedMsg,
        outer: Outer,
    ) -> Result<Mixed> {
        Ok(Mixed {
            child: Some(child),
            ce: Some(ce),
            reserved: Some(reserved),
            outer: Some(outer),
        })
    }

    async fn echo_child(&self, name: String, size: i64) -> Result<ChildMsg> {
        Ok(ChildMsg {
            name: Some(name),
            size: Some(size),
        })
    }

    async fn echo_reserved(
        &self,
        keep: i32,
        kept: String,
    ) -> Result<ReservedMsg> {
        Ok(ReservedMsg {
            keep: Some(keep),
            kept: Some(kept),
        })
    }

    async fn echo_i64(&self, v: i64) -> Result<Option<i64>> {
        Ok(Some(v))
    }

    async fn echo_str(&self, v: String) -> Result<Option<String>> {
        Ok(Some(v))
    }

    async fn echo_ts(&self, v: SystemTime) -> Result<SystemTime> {
        Ok(v)
    }

    async fn ping(&self) -> Result<()> {
        Ok(())
    }

    async fn ping_zero(&self) -> Result<ZeroFields> {
        Ok(ZeroFields::default())
    }

    async fn stream_inner(
        &self,
        value: i32,
        tag: String,
    ) -> Result<potato::grpc::Streaming<Inner>> {
        // 后台泵推送：方法立即返回 rx，避免 send 超过通道缓冲阻塞返回
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            for i in 0..value.max(0) {
                let msg = Inner {
                    value: Some(i),
                    tag: Some(tag.clone()),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    async fn stream_enums(
        &self,
        count: i32,
        base: TopLevelEnum,
    ) -> Result<potato::grpc::Streaming<pb::conformance::v1::EnumMsg>> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            for i in 0..count.max(0) {
                let level = match i % 3 {
                    0 => outer::Level::L0,
                    1 => outer::Level::L1,
                    _ => outer::Level::L2,
                };
                let msg = pb::conformance::v1::EnumMsg {
                    top: Some(base),
                    nested: Some(level),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

/// 同端口普通 HTTP 路由（共存验证）。
#[potato::http_get("/api/conformance_plain")]
async fn plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain ok")
}

const H2C_ADDR: &str = "127.0.0.1:15611";
const H1_ADDR: &str = "127.0.0.1:15612";

async fn wait_port(addr: &str) {
    for _ in 0..100 {
        if std::net::TcpListener::bind(addr).is_err() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("server port not ready: {addr}");
}


/// 消息 -> wire 帧载荷（encode 直写缓冲）。
fn encode_scalars(m: &AllScalars) -> Vec<u8> {
    let mut buf = Vec::with_capacity(m.encoded_len());
    m.encode(&mut buf);
    buf
}

fn write_data_frame(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    potato::grpc::wire::write_frame(&mut buf, potato::grpc::wire::FLAG_DATA, payload);
    buf
}

fn first_data_payload(body: &[u8]) -> Option<Vec<u8>> {
    potato::grpc::wire::parse_frames(body)
        .ok()?
        .into_iter()
        .find(|f| f.flag & potato::grpc::wire::FLAG_TRAILERS == 0)
        .map(|f| f.payload.to_vec())
}

#[tokio::test]
async fn grpc_conformance_full_field_roundtrip() {
    let mut server = potato::HttpServer::new(H2C_ADDR);
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http2_without_encrypt().await;
    });
    wait_port(H2C_ADDR).await;

    let client = FieldsClient::connect(&format!("http://{H2C_ADDR}")).expect("connect");

    // ---- 全部 15 种标量 × 边界值 ----
    let scalars = AllScalars {
        f_double: Some(f64::MIN),
        f_float: Some(-1.5),
        f_int32: Some(i32::MIN),
        f_int64: Some(i64::MIN),
        f_uint32: Some(u32::MAX),
        f_uint64: Some(u64::MAX),
        f_sint32: Some(i32::MIN),
        f_sint64: Some(i64::MAX),
        f_fixed32: Some(u32::MAX),
        f_fixed64: Some(u64::MAX),
        f_sfixed32: Some(i32::MIN),
        f_sfixed64: Some(i64::MIN),
        f_bool: Some(true),
        f_string: Some("héllo ∞ 世界 🦀".to_string()),
        f_bytes: Some(vec![0u8, 1, 255, 128, 7]),
    };
    let s = client
        .echo_scalars(
            scalars.f_double.unwrap(),
            scalars.f_float.unwrap(),
            scalars.f_int32.unwrap(),
            scalars.f_int64.unwrap(),
            scalars.f_uint32.unwrap(),
            scalars.f_uint64.unwrap(),
            scalars.f_sint32.unwrap(),
            scalars.f_sint64.unwrap(),
            scalars.f_fixed32.unwrap(),
            scalars.f_fixed64.unwrap(),
            scalars.f_sfixed32.unwrap(),
            scalars.f_sfixed64.unwrap(),
            scalars.f_bool.unwrap(),
            scalars.f_string.clone().unwrap(),
            scalars.f_bytes.clone().unwrap(),
        )
        .await
        .expect("echo_scalars");
    assert_eq!(s, scalars);

    // NaN/Inf 与零值
    let s2 = client
        .echo_scalars(f64::NAN, f32::INFINITY, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, false, String::new(), Vec::new())
        .await
        .expect("echo_scalars nan");
    assert!(s2.f_double.unwrap().is_nan());
    assert_eq!(s2.f_float.unwrap(), f32::INFINITY);

    // ---- optional：presence 全有 / 全无 ----
    let full = Optionals {
        o_int32: Some(-42),
        o_int64: Some(i64::MIN),
        o_bool: Some(false),
        o_double: Some(3.25),
        o_string: Some("opt".to_string()),
        o_bytes: Some(vec![9, 8, 7]),
        o_enum: Some(TopLevelEnum::T_NEG),
        o_msg: Some(Inner {
            value: Some(7),
            tag: Some("om".to_string()),
        }),
    };
    let back = client
        .echo_optionals(
            full.o_int32,
            full.o_int64,
            full.o_bool,
            full.o_double,
            full.o_string.clone(),
            full.o_bytes.clone(),
            full.o_enum,
            full.o_msg.clone(),
        )
        .await
        .expect("echo_optionals");
    assert_eq!(back, full);

    let none = client
        .echo_optionals(None, None, None, None, None, None, None, None)
        .await
        .expect("echo_optionals none");
    assert!(none.o_int32.is_none() && none.o_enum.is_none() && none.o_msg.is_none());

    // ---- repeated：大数组 + 空元素 ----
    let big: Vec<i32> = (0..200).map(|i| i * 7 - 350).collect();
    let reps = client
        .echo_repeateds(
            big.clone(),
            vec![1.5, -2.5, f64::INFINITY],
            (-300..300).map(|i| i as i64 * 3).collect(),
            vec![true, false, true, true],
            vec!["a".to_string(), String::new(), " ✓".to_string()],
            vec![Vec::new(), vec![1], vec![255u8; 40]],
            vec![TopLevelEnum::T_BIG, TopLevelEnum::T_NEG, TopLevelEnum::T_ZERO],
            vec![
                Inner {
                    value: Some(1),
                    tag: None,
                },
                Inner {
                    value: Some(2),
                    tag: Some("x".to_string()),
                },
            ],
        )
        .await
        .expect("echo_repeateds");
    assert_eq!(reps.r_int32, big);
    assert_eq!(reps.r_sint64.len(), 600);
    assert_eq!(reps.r_double[2], f64::INFINITY);
    assert_eq!(reps.r_enum, vec![TopLevelEnum::T_BIG, TopLevelEnum::T_NEG, TopLevelEnum::T_ZERO]);
    assert_eq!(reps.r_msg[1].tag.as_deref(), Some("x"));

    // ---- maps：全 key 类型 ----
    let maps = Maps {
        m_str_i32: HashMap::from([("k".to_string(), i32::MIN), (String::new(), 1)]),
        m_str_str: HashMap::from([("a".to_string(), "b✓".to_string())]),
        m_i32_str: HashMap::from([(i32::MIN, "neg".to_string()), (0, "zero".to_string())]),
        m_i64_f64: HashMap::from([(i64::MAX, 1.25), (i64::MIN, -0.0)]),
        m_u32_bool: HashMap::from([(u32::MAX, true), (0, false)]),
        m_u64_bytes: HashMap::from([(u64::MAX, vec![1, 2]), (0, Vec::new())]),
        m_bool_str: HashMap::from([(true, "yes".to_string()), (false, "no".to_string())]),
        m_si64_si32: HashMap::from([(-1i64, -1i32), (1, 1)]),
        m_str_enum: HashMap::from([("e".to_string(), TopLevelEnum::T_ONE)]),
        m_str_msg: HashMap::from([(
            "m".to_string(),
            Inner {
                value: Some(5),
                tag: Some("mm".to_string()),
            },
        )]),
    };
    let back = client
        .echo_maps(
            maps.m_str_i32.clone(),
            maps.m_str_str.clone(),
            maps.m_i32_str.clone(),
            maps.m_i64_f64.clone(),
            maps.m_u32_bool.clone(),
            maps.m_u64_bytes.clone(),
            maps.m_bool_str.clone(),
            maps.m_si64_si32.clone(),
            maps.m_str_enum.clone(),
            maps.m_str_msg.clone(),
        )
        .await
        .expect("echo_maps");
    assert_eq!(back.m_str_i32, maps.m_str_i32);
    assert_eq!(back.m_i32_str, maps.m_i32_str);
    assert_eq!(back.m_i64_f64, maps.m_i64_f64);
    assert_eq!(back.m_u64_bytes, maps.m_u64_bytes);
    assert_eq!(back.m_str_msg, maps.m_str_msg);

    // ---- oneof：消息成员 / 枚举成员 / 缺省 ----
    let one = client
        .echo_oneofs(
            Some(pb::conformance::v1::Choice::CMsg(Box::new(Inner {
                value: Some(2),
                tag: Some("oc".to_string()),
            }))),
            3,
        )
        .await
        .expect("echo_oneofs msg");
    assert_eq!(
        one.choice,
        Some(pb::conformance::v1::Choice::CMsg(Box::new(Inner {
            value: Some(2),
            tag: Some("oc".to_string()),
        })))
    );
    assert_eq!(one.before, Some(3));

    let one = client
        .echo_oneofs(Some(pb::conformance::v1::Choice::CEnum(TopLevelEnum::T_BIG)), 0)
        .await
        .expect("echo_oneofs enum");
    assert_eq!(
        one.choice,
        Some(pb::conformance::v1::Choice::CEnum(TopLevelEnum::T_BIG))
    );

    // oneof 包装成员（XxxValue）：变体载荷裸 prim，wire/JSON 往返
    let one = client
        .echo_oneofs(
            Some(pb::conformance::v1::Choice::CWrapperBytes(b"wb-bytes".to_vec())),
            1,
        )
        .await
        .expect("echo_oneofs wrapper bytes");
    assert_eq!(
        one.choice,
        Some(pb::conformance::v1::Choice::CWrapperBytes(b"wb-bytes".to_vec()))
    );
    let one = client
        .echo_oneofs(
            Some(pb::conformance::v1::Choice::CWrapperString("ws".to_string())),
            1,
        )
        .await
        .expect("echo_oneofs wrapper string");
    assert_eq!(
        one.choice,
        Some(pb::conformance::v1::Choice::CWrapperString("ws".to_string()))
    );

    let one = client
        .echo_oneofs(None, 0)
        .await
        .expect("echo_oneofs none");
    assert!(one.choice.is_none());

    // ---- 嵌套：嵌套 enum/message、3 层、跨文件 ----
    let sub = nested::Sub {
        name: Some("n1".to_string()),
        leaf: Some(nested::sub::Leaf { n: Some(99) }),
    };
    let back = client
        .echo_nested(
            nested::Kind::K2,
            sub.clone(),
            Inner {
                value: Some(-1),
                tag: Some("np".to_string()),
            },
            outer::Level::L1,
        )
        .await
        .expect("echo_nested");
    assert_eq!(back.kind, Some(nested::Kind::K2));
    assert_eq!(back.sub, Some(sub));
    assert_eq!(back.cross_level, Some(outer::Level::L1));

    let deep = client
        .echo_deep(
            Mid {
                inner: Some(Inner {
                    value: Some(3),
                    tag: Some("di".to_string()),
                }),
                items: vec![Inner {
                    value: Some(4),
                    tag: None,
                }],
                sub: Some(nested::Sub {
                    name: Some("ds".to_string()),
                    leaf: None,
                }),
            },
            outer::Direct {
                label: Some("dd".to_string()),
            },
        )
        .await
        .expect("echo_deep");
    assert_eq!(
        deep.mid.as_ref().unwrap().inner,
        Some(Inner {
            value: Some(3),
            tag: Some("di".to_string()),
        })
    );
    assert_eq!(deep.direct.unwrap().label.as_deref(), Some("dd"));

    // ---- 递归消息（自动 Box）----
    let tree = Recursive {
        depth: Some(0),
        child: Some(Box::new(Recursive {
            depth: Some(1),
            child: Some(Box::new(Recursive {
                depth: Some(2),
                child: None,
            })),
        })),
    };
    let back = client
        .echo_recursive(tree.depth.unwrap(), *tree.child.clone().unwrap())
        .await
        .expect("echo_recursive");
    assert_eq!(back.depth, Some(0));
    assert_eq!(back.child.as_ref().unwrap().depth, Some(1));
    assert_eq!(
        back.child.as_ref().unwrap().child.as_ref().unwrap().depth,
        Some(2)
    );

    // ---- well-known 全家桶 ----
    let ts = UNIX_EPOCH + Duration::new(1_727_400_000, 123_000_000);
    let mut st = potato::serde_json::Map::new();
    st.insert("a".to_string(), potato::serde_json::json!(1));
    let wk = WellKnowns {
        ts: Some(ts),
        dur: Some(Duration::new(3661, 500_000_000)),
        st: Some(st),
        val: Some(potato::serde_json::json!({"k": [1, "two", null, true, 1.5]})),
        list: Some(vec![potato::serde_json::json!(1), potato::serde_json::json!("x")]),
        mask: Some("user.displayName,photo".to_string()),
        any: Some(potato::grpc::Any {
            type_url: "type.googleapis.com/demo.T".to_string(),
            value: b"payload".to_vec(),
        }),
        w_double: Some(f64::MIN_POSITIVE),
        w_float: Some(-0.5),
        w_int32: Some(i32::MAX),
        w_int64: Some(i64::MAX),
        w_uint32: Some(1),
        w_uint64: Some(u64::MAX),
        w_bool: Some(true),
        w_string: Some("wrapped".to_string()),
        w_bytes: Some(vec![3, 1, 4]),
    };
    let back = client
        .echo_well_knowns(
            wk.ts.unwrap(),
            wk.dur.unwrap(),
            wk.st.clone().unwrap(),
            wk.val.clone().unwrap(),
            wk.list.clone().unwrap(),
            wk.mask.clone().unwrap(),
            wk.any.clone().unwrap(),
            wk.w_double.unwrap(),
            wk.w_float.unwrap(),
            wk.w_int32.unwrap(),
            wk.w_int64.unwrap(),
            wk.w_uint32.unwrap(),
            wk.w_uint64.unwrap(),
            wk.w_bool.unwrap(),
            wk.w_string.clone().unwrap(),
            wk.w_bytes.clone().unwrap(),
        )
        .await
        .expect("echo_well_knowns");
    assert_eq!(back.ts, wk.ts);
    assert_eq!(back.dur, wk.dur);
    assert_eq!(back.st, wk.st);
    assert_eq!(back.val, wk.val);
    assert_eq!(back.list, wk.list);
    assert_eq!(back.mask, wk.mask);
    assert_eq!(back.any, wk.any);
    assert_eq!(back.w_int64, wk.w_int64);
    assert_eq!(back.w_string, wk.w_string);
    assert_eq!(back.w_bytes, wk.w_bytes);

    // ---- 跨文件 import + reserved ----
    let back = client
        .echo_mixed(
            ChildMsg {
                name: Some("cm".to_string()),
                size: Some(-123456789),
            },
            ChildEnum::C_NEG,
            ReservedMsg {
                keep: Some(11),
                kept: Some("rk".to_string()),
            },
            Outer {
                direct: Some(outer::Direct {
                    label: Some("mo".to_string()),
                }),
                level: Some(outer::Level::L2),
            },
        )
        .await
        .expect("echo_mixed");
    assert_eq!(back.ce, Some(ChildEnum::C_NEG));
    assert_eq!(back.reserved.unwrap().keep, Some(11));

    let back = client
        .echo_child("cc".to_string(), -5)
        .await
        .expect("echo_child");
    assert_eq!(back.size, Some(-5));

    // ---- well-known 顶层 rpc ----
    assert_eq!(
        client.echo_i64(i64::MIN).await.expect("echo_i64"),
        Some(i64::MIN)
    );
    assert_eq!(
        client.echo_str("唯一 ✓".to_string()).await.expect("echo_str"),
        Some("唯一 ✓".to_string())
    );
    let pre1970 = UNIX_EPOCH - Duration::new(100, 500_000_000);
    assert_eq!(client.echo_ts(pre1970).await.expect("echo_ts"), pre1970);

    // ---- 零字段 / Empty ----
    client.ping().await.expect("ping");
    let back = client.ping_zero().await.expect("ping_zero");
    assert_eq!(back, ZeroFields::default());

    // ---- server-streaming ----
    let mut stream = client.stream_inner(3, "st".to_string()).await.expect("stream_inner");
    let mut got = Vec::new();
    while let Some(item) = stream.recv().await {
        got.push(item.expect("stream item"));
    }
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].value, Some(0));
    assert_eq!(got[2].tag.as_deref(), Some("st"));

    let mut stream = client.stream_enums(5, TopLevelEnum::T_NEG).await.expect("stream_enums");
    let mut got = Vec::new();
    while let Some(item) = stream.recv().await {
        got.push(item.expect("stream item"));
    }
    assert_eq!(got.len(), 5);
    assert_eq!(got[0].top, Some(TopLevelEnum::T_NEG));
    assert_eq!(got[4].nested, Some(outer::Level::L1));
}

/// gRPC-Web h1 三形态（binary / text base64 / +json）走同一回显服务。
#[tokio::test]
async fn grpc_conformance_grpc_web_h1() {
    let mut server = potato::HttpServer::new(H1_ADDR);
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .expect("configure");
    tokio::spawn(async move {
        let _ = server.serve_http().await;
    });
    wait_port(H1_ADDR).await;

    // 普通路由共存：非 grpc content-type 不被拦截
    let res = potato::get!("http://127.0.0.1:15612/api/conformance_plain")
        .await
        .expect("plain get");
    assert_eq!(res.http_code, 200);

    // binary：AllScalars 空消息 -> 服务端剥壳回 0 值
    let body = write_data_frame(&encode_scalars(&AllScalars::default()));
    let mut res = potato::post!(
        "http://127.0.0.1:15612/.conformance.v1.Fields/EchoScalars",
        body,
        Content_Type = "application/grpc-web+proto"
    )
    .await
    .expect("grpc-web unary");
    assert_eq!(res.http_code, 200);
    let payload = first_data_payload(res.body.data().await).expect("data frame");
    let back = AllScalars::decode(&payload).expect("decode");
    assert_eq!(back.f_int32, Some(0));
    assert_eq!(back.f_string, Some(String::new()));

    // text（base64 帧序列）
    let body = potato::grpc::base64_encode(&write_data_frame(&encode_scalars(&AllScalars::default())))
        .into_bytes();
    let mut res = potato::post!(
        "http://127.0.0.1:15612/.conformance.v1.Fields/EchoScalars",
        body,
        Content_Type = "application/grpc-web-text+proto"
    )
    .await
    .expect("grpc-web-text unary");
    assert_eq!(res.http_code, 200);
    let decoded = potato::grpc::base64_decode(
        std::str::from_utf8(res.body.data().await).expect("utf8"),
    )
    .expect("base64");
    let payload = first_data_payload(&decoded).expect("data frame");
    let back = AllScalars::decode(&payload).expect("decode");
    assert_eq!(back.f_bool, Some(false));

    // +json：请求体为 JSON 对象，响应 canonical JSON
    let body = write_data_frame("{\"f_int32\": 7, \"f_string\": \"j✓\"}".as_bytes());
    let mut res = potato::post!(
        "http://127.0.0.1:15612/.conformance.v1.Fields/EchoScalars",
        body,
        Content_Type = "application/grpc-web+json"
    )
    .await
    .expect("grpc-web json");
    assert_eq!(res.http_code, 200);
    let payload = first_data_payload(res.body.data().await).expect("data frame");
    let v: potato::serde_json::Value =
        potato::serde_json::from_slice(&payload).expect("json");
    assert_eq!(v["f_int32"], 7);
    assert_eq!(v["f_string"], "j✓");
}
