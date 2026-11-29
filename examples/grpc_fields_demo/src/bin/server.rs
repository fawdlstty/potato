// grpc_fields_demo server：全字段 conformance 回显服务 + serve_http2_without_encrypt。
// 每个方法把打散参数原样重组回消息返回，供 client 逐字段断言往返一致。
use pb::conformance::v1::{
    AllScalars, ChildEnum, ChildMsg, Deep, EnumMsg, Fields, Inner, Maps, Mid, Mixed, Nested,
    Oneofs, Optionals, Outer, Recursive, ReservedMsg, StreamEnumsReq, TopLevelEnum, WellKnowns,
    ZeroFields, nested,
};
use potato::grpc::{GrpcCtxAccess, Status, Streaming};

mod pb {
    include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs"));
}

/// 回显服务实现（长生命周期单例，方法一律 &self）。
pub struct EchoFields;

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
    ) -> Result<AllScalars, Status> {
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
    ) -> Result<Optionals, Status> {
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
    ) -> Result<pb::conformance::v1::Repeateds, Status> {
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
        m_str_i32: std::collections::HashMap<String, i32>,
        m_str_str: std::collections::HashMap<String, String>,
        m_i32_str: std::collections::HashMap<i32, String>,
        m_i64_f64: std::collections::HashMap<i64, f64>,
        m_u32_bool: std::collections::HashMap<u32, bool>,
        m_u64_bytes: std::collections::HashMap<u64, Vec<u8>>,
        m_bool_str: std::collections::HashMap<bool, String>,
        m_si64_si32: std::collections::HashMap<i64, i32>,
        m_str_enum: std::collections::HashMap<String, TopLevelEnum>,
        m_str_msg: std::collections::HashMap<String, Inner>,
    ) -> Result<Maps, Status> {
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
    ) -> Result<Oneofs, Status> {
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
        cross_level: pb::conformance::v1::outer::Level,
    ) -> Result<Nested, Status> {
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
        direct: pb::conformance::v1::outer::Direct,
    ) -> Result<Deep, Status> {
        Ok(Deep {
            mid: Some(mid),
            direct: Some(direct),
        })
    }

    async fn echo_recursive(&self, depth: i32, child: Recursive) -> Result<Recursive, Status> {
        Ok(Recursive {
            depth: Some(depth),
            child: Some(Box::new(child)),
        })
    }

    async fn echo_well_knowns(
        &self,
        ts: std::time::SystemTime,
        dur: std::time::Duration,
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
    ) -> Result<WellKnowns, Status> {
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
    ) -> Result<Mixed, Status> {
        Ok(Mixed {
            child: Some(child),
            ce: Some(ce),
            reserved: Some(reserved),
            outer: Some(outer),
        })
    }

    async fn echo_child(&self, name: String, size: i64) -> Result<ChildMsg, Status> {
        Ok(ChildMsg {
            name: Some(name),
            size: Some(size),
        })
    }

    async fn echo_reserved(&self, keep: i32, kept: String) -> Result<ReservedMsg, Status> {
        Ok(ReservedMsg {
            keep: Some(keep),
            kept: Some(kept),
        })
    }

    async fn echo_i64(&self, v: i64) -> Result<Option<i64>, Status> {
        Ok(Some(v))
    }

    async fn echo_str(&self, v: String) -> Result<Option<String>, Status> {
        Ok(Some(v))
    }

    async fn echo_ts(&self, v: std::time::SystemTime) -> Result<std::time::SystemTime, Status> {
        Ok(v)
    }

    async fn ping(&self) -> Result<(), Status> {
        Ok(())
    }

    async fn ping_zero(&self) -> Result<ZeroFields, Status> {
        Ok(ZeroFields::default())
    }

    async fn stream_inner(
        &self,
        value: i32,
        tag: String,
    ) -> Result<Streaming<Inner>, Status> {
        // 后台泵推送：方法立即返回 rx，避免 send 阻塞在缓冲满而 rx 尚未返回
        let (tx, rx) = Streaming::channel(4);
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
    ) -> Result<Streaming<EnumMsg>, Status> {
        // 后台泵推送：同 stream_inner，避免缓冲满阻塞 rx 返回
        let (tx, rx) = Streaming::channel(4);
        tokio::spawn(async move {
            for i in 0..count.max(0) {
                let level = match i % 3 {
                    0 => pb::conformance::v1::outer::Level::L0,
                    1 => pb::conformance::v1::outer::Level::L1,
                    _ => pb::conformance::v1::outer::Level::L2,
                };
                let msg = EnumMsg {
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

// 同端口普通 HTTP 路由（gRPC 分发只认 grpc 家族 content-type + 注册路径表）。
#[potato::http_get("/api/plain")]
async fn plain_route() -> potato::HttpResponse {
    potato::HttpResponse::text("plain http response, coexists with grpc on the same port")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut server = potato::HttpServer::new("0.0.0.0:35210");
    server
        .configure(|ctx| {
            ctx.use_handlers();
        })
        .map_err(|e| anyhow::anyhow!("configure failed: {e}"))?;
    println!("gRPC (h2c): 127.0.0.1:35210 /.conformance.v1.Fields/*");
    println!("plain HTTP: http://127.0.0.1:35210/api/plain");
    server.serve_http2_without_encrypt().await
}
