// grpc_fields_demo client：生成客户端实际调用全部 rpc，逐字段断言往返一致。
// 边界值覆盖：i64::MIN/MAX、NaN/Inf、负数、空集合、空串/空 bytes、Unicode、
// pre-1970 Timestamp。全部通过 exit 0，任一失败打印 FAIL 汇总 exit 1。
use pb::conformance::v1::{
    AllScalars, ChildEnum, ChildMsg, Deep, Fields, FieldsClient, Inner, Maps, Mid, Mixed, Nested,
    Oneofs, Optionals, Outer, Recursive, ReservedMsg, TopLevelEnum,
    WellKnowns, ZeroFields, nested, outer,
};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

struct Checker {
    pass: u32,
    fail: Vec<String>,
}

impl Checker {
    fn new() -> Self {
        Checker { pass: 0, fail: Vec::new() }
    }
    fn check<T: PartialEq + std::fmt::Debug>(&mut self, name: &str, got: T, want: &T) {
        // NaN != NaN，相等性由调用方用特判前置处理
        if &got == want {
            self.pass += 1;
        } else {
            self.fail.push(format!("{name}: got {got:?}, want {want:?}"));
        }
    }
    fn check_float(&mut self, name: &str, got: f64, want: f64) {
        if got == want || (got.is_nan() && want.is_nan()) {
            self.pass += 1;
        } else {
            self.fail.push(format!("{name}: got {got:?}, want {want:?}"));
        }
    }
    fn finish(self) -> anyhow::Result<()> {
        println!("PASS {} checks", self.pass);
        if self.fail.is_empty() {
            println!("ALL PASS");
            Ok(())
        } else {
            for f in &self.fail {
                println!("FAIL {f}");
            }
            Err(anyhow::anyhow!("{} checks failed", self.fail.len()))
        }
    }
}

fn f32bits(x: f32) -> u32 {
    x.to_bits()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut client = FieldsClient::connect("http://127.0.0.1:35210")
        .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
    client.set_default_metadata(&[("authorization", "Bearer conformance")]);

    // ---------- EchoScalars：15 种标量 + 边界值 ----------
    let scalars = AllScalars {
        f_double: Some(f64::MIN),               // -DBL_MAX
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
        f_string: Some("héllo ∞ 世界 🦀\n\t".to_string()),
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
        .await?;
    let mut c = Checker::new();
    c.check("f_double", s.f_double, &scalars.f_double);
    c.check("f_float", s.f_float.map(f32bits), &scalars.f_float.map(f32bits));
    c.check("f_int32", s.f_int32, &scalars.f_int32);
    c.check("f_int64", s.f_int64, &scalars.f_int64);
    c.check("f_uint32", s.f_uint32, &scalars.f_uint32);
    c.check("f_uint64", s.f_uint64, &scalars.f_uint64);
    c.check("f_sint32", s.f_sint32, &scalars.f_sint32);
    c.check("f_sint64", s.f_sint64, &scalars.f_sint64);
    c.check("f_fixed32", s.f_fixed32, &scalars.f_fixed32);
    c.check("f_fixed64", s.f_fixed64, &scalars.f_fixed64);
    c.check("f_sfixed32", s.f_sfixed32, &scalars.f_sfixed32);
    c.check("f_sfixed64", s.f_sfixed64, &scalars.f_sfixed64);
    c.check("f_bool", s.f_bool, &scalars.f_bool);
    c.check("f_string", s.f_string, &scalars.f_string);
    c.check("f_bytes", s.f_bytes, &scalars.f_bytes);
    c.finish()?;

    // NaN/Inf 往返（PartialEq 特判）
    let s2 = client.echo_scalars(f64::NAN, f32::INFINITY, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, false, String::new(), Vec::new()).await?;
    let mut c = Checker::new();
    c.check_float("nan double", s2.f_double.unwrap(), f64::NAN);
    c.check("inf float", s2.f_float.map(f32bits), &Some(f32::INFINITY.to_bits()));
    // 零值 singular：剥壳后仍为 0 值回传
    c.check("zero roundtrip", s2.f_int32, &Some(0));
    c.finish()?;

    // ---------- EchoOptionals：Option presence 保留 ----------
    let full = Optionals {
        o_int32: Some(-42),
        o_int64: Some(i64::MIN),
        o_bool: Some(false),
        o_double: Some(3.25),
        o_string: Some("opt".to_string()),
        o_bytes: Some(vec![9, 8, 7]),
        o_enum: Some(TopLevelEnum::T_NEG),
        o_msg: Some(Inner { value: Some(7), tag: Some("om".to_string()) }),
    };
    let back = client.echo_optionals(
        full.o_int32, full.o_int64, full.o_bool, full.o_double,
        full.o_string.clone(), full.o_bytes.clone(), full.o_enum, full.o_msg.clone(),
    ).await?;
    let mut c = Checker::new();
    c.check("o_int32", back.o_int32, &full.o_int32);
    c.check("o_int64", back.o_int64, &full.o_int64);
    c.check("o_bool", back.o_bool, &full.o_bool);
    c.check("o_double", back.o_double, &full.o_double);
    c.check("o_string", back.o_string, &full.o_string);
    c.check("o_bytes", back.o_bytes, &full.o_bytes);
    c.check("o_enum", back.o_enum, &full.o_enum);
    c.check("o_msg", back.o_msg, &full.o_msg);
    c.finish()?;

    // 全 None 的 optional：presence 显式缺失回传仍为 None
    let none = client.echo_optionals(None, None, None, None, None, None, None, None).await?;
    let mut c = Checker::new();
    c.check("none o_int32", none.o_int32.is_none(), &true);
    c.check("none o_enum", none.o_enum.is_none(), &true);
    c.check("none o_msg", none.o_msg.is_none(), &true);
    c.finish()?;

    // ---------- EchoRepeateds：含跨 packed 判定的大数组 ----------
    let big: Vec<i32> = (0..200).map(|i| i * 7 - 350).collect();
    let reps = client.echo_repeateds(
        big.clone(),
        vec![1.5, -2.5, f64::INFINITY],
        (-300..300).map(|i| i as i64 * 3).collect(),
        vec![true, false, true, true],
        vec!["a".to_string(), "".to_string(), " unicode ✓".to_string()],
        vec![vec![], vec![1], vec![255u8; 40]],
        vec![TopLevelEnum::T_BIG, TopLevelEnum::T_NEG, TopLevelEnum::T_ZERO],
        vec![
            Inner { value: Some(1), tag: None },
            Inner { value: Some(2), tag: Some("x".to_string()) },
        ],
    ).await?;
    let mut c = Checker::new();
    c.check("r_int32", reps.r_int32, &big);
    c.check("r_double len", reps.r_double.len(), &3);
    c.check_float("r_double[2]", reps.r_double[2], f64::INFINITY);
    c.check("r_sint64 len", reps.r_sint64.len(), &600);
    c.check("r_sint64 mid", reps.r_sint64[300], &0);
    c.check("r_bool", reps.r_bool, &vec![true, false, true, true]);
    c.check("r_string", reps.r_string, &vec!["a".to_string(), "".to_string(), " unicode ✓".to_string()]);
    c.check("r_bytes[0]", reps.r_bytes[0].is_empty(), &true);
    c.check("r_bytes[2] len", reps.r_bytes[2].len(), &40);
    c.check("r_enum", reps.r_enum, &vec![TopLevelEnum::T_BIG, TopLevelEnum::T_NEG, TopLevelEnum::T_ZERO]);
    c.check("r_msg[1]", reps.r_msg[1].clone(), &Inner { value: Some(2), tag: Some("x".to_string()) });
    c.finish()?;

    // ---------- EchoMaps：全 key 类型 + 边界 ----------
    let mut maps = Maps::default();
    maps.m_str_i32 = HashMap::from([("k".to_string(), i32::MIN), ("".to_string(), 1)]);
    maps.m_str_str = HashMap::from([("a".to_string(), "b✓".to_string())]);
    maps.m_i32_str = HashMap::from([(i32::MIN, "neg".to_string()), (0, "zero".to_string())]);
    maps.m_i64_f64 = HashMap::from([(i64::MAX, 1.25), (i64::MIN, -0.0)]);
    maps.m_u32_bool = HashMap::from([(u32::MAX, true), (0, false)]);
    maps.m_u64_bytes = HashMap::from([(u64::MAX, vec![1, 2]), (0, vec![])]);
    maps.m_bool_str = HashMap::from([(true, "yes".to_string()), (false, "no".to_string())]);
    maps.m_si64_si32 = HashMap::from([(-1i64, -1i32), (1, 1)]);
    maps.m_str_enum = HashMap::from([("e".to_string(), TopLevelEnum::T_ONE)]);
    maps.m_str_msg = HashMap::from([("m".to_string(), Inner { value: Some(5), tag: Some("mm".to_string()) })]);
    let back = client.echo_maps(
        maps.m_str_i32.clone(), maps.m_str_str.clone(), maps.m_i32_str.clone(),
        maps.m_i64_f64.clone(), maps.m_u32_bool.clone(), maps.m_u64_bytes.clone(),
        maps.m_bool_str.clone(), maps.m_si64_si32.clone(), maps.m_str_enum.clone(),
        maps.m_str_msg.clone(),
    ).await?;
    let mut c = Checker::new();
    c.check("m_str_i32", back.m_str_i32, &maps.m_str_i32);
    c.check("m_str_str", back.m_str_str, &maps.m_str_str);
    c.check("m_i32_str", back.m_i32_str, &maps.m_i32_str);
    c.check("m_i64_f64", back.m_i64_f64, &maps.m_i64_f64);
    c.check("m_u32_bool", back.m_u32_bool, &maps.m_u32_bool);
    c.check("m_u64_bytes", back.m_u64_bytes, &maps.m_u64_bytes);
    c.check("m_bool_str", back.m_bool_str, &maps.m_bool_str);
    c.check("m_si64_si32", back.m_si64_si32, &maps.m_si64_si32);
    c.check("m_str_enum", back.m_str_enum, &maps.m_str_enum);
    c.check("m_str_msg", back.m_str_msg, &maps.m_str_msg);
    c.finish()?;

    // ---------- EchoOneofs：三种成员 + 全缺省 ----------
    let one = client.echo_oneofs(
        Some(pb::conformance::v1::Choice::CInt32(-9)),
        3,
    ).await?;
    let mut c = Checker::new();
    c.check("choice int32", one.choice, &Some(pb::conformance::v1::Choice::CInt32(-9)));
    c.check("before", one.before, &Some(3));
    c.finish()?;

    let one = client.echo_oneofs(
        Some(pb::conformance::v1::Choice::CMsg(Box::new(Inner { value: Some(2), tag: Some("oc".to_string()) }))),
        0,
    ).await?;
    let mut c = Checker::new();
    c.check("choice msg", one.choice, &Some(pb::conformance::v1::Choice::CMsg(Box::new(Inner { value: Some(2), tag: Some("oc".to_string()) }))));
    c.finish()?;

    let one = client.echo_oneofs(
        Some(pb::conformance::v1::Choice::CEnum(TopLevelEnum::T_BIG)),
        0,
    ).await?;
    let mut c = Checker::new();
    c.check("choice enum", one.choice, &Some(pb::conformance::v1::Choice::CEnum(TopLevelEnum::T_BIG)));
    c.finish()?;

    // 全缺省：oneof None + implicit int 0
    let one = client.echo_oneofs(None, 0).await?;
    let mut c = Checker::new();
    c.check("choice none", one.choice.is_none(), &true);
    c.finish()?;

    // ---------- EchoNested：嵌套 enum / 嵌套 message / 跨引用 ----------
    let sub = nested::Sub {
        name: Some("n1".to_string()),
        leaf: Some(nested::sub::Leaf { n: Some(99) }),
    };
    let back = client.echo_nested(
        nested::Kind::K2,
        sub.clone(),
        Inner { value: Some(-1), tag: Some("np".to_string()) },
        outer::Level::L1,
    ).await?;
    let mut c = Checker::new();
    c.check("nested kind", back.kind, &Some(nested::Kind::K2));
    c.check("nested sub", back.sub, &Some(sub));
    c.check("nested plain", back.plain, &Some(Inner { value: Some(-1), tag: Some("np".to_string()) }));
    c.check("nested cross_level", back.cross_level, &Some(outer::Level::L1));
    c.finish()?;

    // ---------- EchoDeep：多层嵌套引用 + 跨文件深引用 ----------
    let deep = client.echo_deep(
        Mid {
            inner: Some(Inner { value: Some(3), tag: Some("di".to_string()) }),
            items: vec![Inner { value: Some(4), tag: None }],
            sub: Some(nested::Sub { name: Some("ds".to_string()), leaf: None }),
        },
        outer::Direct { label: Some("dd".to_string()) },
    ).await?;
    let mut c = Checker::new();
    c.check("deep mid.inner", deep.mid.clone().unwrap().inner, &Some(Inner { value: Some(3), tag: Some("di".to_string()) }));
    c.check("deep mid.items len", deep.mid.as_ref().unwrap().items.len(), &1);
    c.check("deep mid.sub", deep.mid.as_ref().unwrap().sub.clone(), &Some(nested::Sub { name: Some("ds".to_string()), leaf: None }));
    c.check("deep direct", deep.direct, &Some(outer::Direct { label: Some("dd".to_string()) }));
    c.finish()?;

    // ---------- EchoRecursive：递归消息（自动 Box）三层 ----------
    let tree = Recursive {
        depth: Some(0),
        child: Some(Box::new(Recursive {
            depth: Some(1),
            child: Some(Box::new(Recursive { depth: Some(2), child: None })),
        })),
    };
    // 请求参数为 depth=0 树；服务端重组后回显 root(depth=0) + child(子树)
    let back = client.echo_recursive(
        tree.depth.unwrap(),
        *tree.child.clone().unwrap(),
    ).await?;
    let mut c = Checker::new();
    c.check("recursive depth", back.depth, &Some(0));
    c.check("recursive child", back.child.clone(), &tree.child);
    c.check("recursive leaf none", back.child.unwrap().child.unwrap().child.is_none(), &true);
    c.finish()?;

    // ---------- EchoWellKnowns：well-known 全家桶 ----------
    let ts = UNIX_EPOCH + Duration::new(1_727_400_000, 123_000_000);
    let mut wk = WellKnowns::default();
    wk.ts = Some(ts);
    wk.dur = Some(Duration::new(3661, 500_000_000));
    wk.st = Some(serde_json_obj());
    wk.val = Some(potato::serde_json::json!({"k": [1, "two", null, true, 1.5]}));
    wk.list = Some(vec![potato::serde_json::json!(1), potato::serde_json::json!("x")]);
    wk.mask = Some("user.displayName,photo".to_string());
    wk.any = Some(potato::grpc::Any { type_url: "type.googleapis.com/demo.T".to_string(), value: b"payload".to_vec() });
    wk.w_double = Some(f64::MIN_POSITIVE);
    wk.w_float = Some(-0.5);
    wk.w_int32 = Some(i32::MAX);
    wk.w_int64 = Some(i64::MAX);
    wk.w_uint32 = Some(1);
    wk.w_uint64 = Some(u64::MAX);
    wk.w_bool = Some(true);
    wk.w_string = Some("wrapped".to_string());
    wk.w_bytes = Some(vec![3, 1, 4]);
    let back = client.echo_well_knowns(
        wk.ts.unwrap(), wk.dur.unwrap(), wk.st.clone().unwrap(), wk.val.clone().unwrap(), wk.list.clone().unwrap(),
        wk.mask.clone().unwrap(), wk.any.clone().unwrap(),
        wk.w_double.unwrap(), wk.w_float.unwrap(), wk.w_int32.unwrap(), wk.w_int64.unwrap(),
        wk.w_uint32.unwrap(), wk.w_uint64.unwrap(), wk.w_bool.unwrap(),
        wk.w_string.clone().unwrap(), wk.w_bytes.clone().unwrap(),
    ).await?;
    let mut c = Checker::new();
    c.check("wk ts", back.ts, &Some(ts));
    c.check("wk dur", back.dur, &Some(Duration::new(3661, 500_000_000)));
    c.check("wk st", back.st, &wk.st);
    c.check("wk val", back.val, &wk.val);
    c.check("wk list", back.list, &wk.list);
    c.check("wk mask", back.mask, &wk.mask);
    c.check("wk any", back.any, &wk.any);
    c.check("wk w_double", back.w_double, &wk.w_double);
    c.check("wk w_float", back.w_float.map(f32bits), &wk.w_float.map(f32bits));
    c.check("wk w_int32", back.w_int32, &wk.w_int32);
    c.check("wk w_int64", back.w_int64, &wk.w_int64);
    c.check("wk w_uint32", back.w_uint32, &wk.w_uint32);
    c.check("wk w_uint64", back.w_uint64, &wk.w_uint64);
    c.check("wk w_bool", back.w_bool, &wk.w_bool);
    c.check("wk w_string", back.w_string, &wk.w_string);
    c.check("wk w_bytes", back.w_bytes, &wk.w_bytes);
    c.finish()?;

    // ---------- EchoMixed：跨文件类型 + reserved 消息 ----------
    let back = client.echo_mixed(
        ChildMsg { name: Some("cm".to_string()), size: Some(-123456789) },
        ChildEnum::C_NEG,
        ReservedMsg { keep: Some(11), kept: Some("rk".to_string()) },
        Outer { direct: Some(outer::Direct { label: Some("mo".to_string()) }), level: Some(outer::Level::L2) },
    ).await?;
    let mut c = Checker::new();
    c.check("mixed child", back.child, &Some(ChildMsg { name: Some("cm".to_string()), size: Some(-123456789) }));
    c.check("mixed ce", back.ce, &Some(ChildEnum::C_NEG));
    c.check("mixed reserved", back.reserved, &Some(ReservedMsg { keep: Some(11), kept: Some("rk".to_string()) }));
    c.check("mixed outer", back.outer, &Some(Outer { direct: Some(outer::Direct { label: Some("mo".to_string()) }), level: Some(outer::Level::L2) }));
    c.finish()?;

    // ---------- EchoChild / EchoReserved ----------
    let back = client.echo_child("cc".to_string(), -5).await?;
    let mut c = Checker::new();
    c.check("child", back, &ChildMsg { name: Some("cc".to_string()), size: Some(-5) });
    c.finish()?;

    let back = client.echo_reserved(-7, "rr".to_string()).await?;
    let mut c = Checker::new();
    c.check("reserved", back, &ReservedMsg { keep: Some(-7), kept: Some("rr".to_string()) });
    c.finish()?;

    // ---------- well-known 顶层 rpc ----------
    let back = client.echo_i64(i64::MIN).await?;
    let mut c = Checker::new();
    c.check("echo_i64", back, &Some(i64::MIN));
    c.finish()?;

    let back = client.echo_str("唯一 ✓".to_string()).await?;
    let mut c = Checker::new();
    c.check("echo_str", back, &Some("唯一 ✓".to_string()));
    c.finish()?;

    let pre1970 = UNIX_EPOCH - Duration::new(100, 500_000_000);
    let back = client.echo_ts(pre1970).await?;
    let mut c = Checker::new();
    c.check("echo_ts pre1970", back, &pre1970);
    c.finish()?;

    // ---------- Ping（Empty 无参）/ PingZero（零字段消息）----------
    client.ping().await?;
    println!("PASS ping (google.protobuf.Empty)");
    let back = client.ping_zero().await?;
    let mut c = Checker::new();
    c.check("ping_zero", back, &ZeroFields::default());
    c.finish()?;

    // ---------- server-streaming：StreamInner / StreamEnums ----------
    let mut stream = client.stream_inner(3, "st".to_string()).await?;
    let mut c = Checker::new();
    let mut got = Vec::new();
    while let Some(item) = stream.recv().await {
        got.push(item.expect("stream item"));
    }
    c.check("stream_inner len", got.len(), &3);
    c.check("stream_inner[0]", got[0].clone(), &Inner { value: Some(0), tag: Some("st".to_string()) });
    c.check("stream_inner[2]", got[2].clone(), &Inner { value: Some(2), tag: Some("st".to_string()) });
    c.finish()?;

    let mut stream = client.stream_enums(5, TopLevelEnum::T_NEG).await?;
    let mut c = Checker::new();
    let mut got = Vec::new();
    while let Some(item) = stream.recv().await {
        got.push(item.expect("stream item"));
    }
    c.check("stream_enums len", got.len(), &5);
    c.check("stream_enums top", got[0].top, &Some(TopLevelEnum::T_NEG));
    c.check("stream_enums nested[1]", got[1].nested, &Some(outer::Level::L1));
    c.check("stream_enums nested[4]", got[4].nested, &Some(outer::Level::L1));
    c.finish()?;

    println!("\nconformance demo: all field-roundtrip checks passed.");
    Ok(())
}

fn serde_json_obj() -> potato::serde_json::Map<String, potato::serde_json::Value> {
    let mut m = potato::serde_json::Map::new();
    m.insert("a".to_string(), potato::serde_json::json!(1));
    m.insert(
        "b".to_string(),
        potato::serde_json::json!({"nested": [true, null]}),
    );
    m
}
