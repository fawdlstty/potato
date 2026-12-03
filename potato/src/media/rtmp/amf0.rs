//! AMF0 命令/数据消息薄封装（基于 rml_amf0 0.3）。
//!
//! 形态（RTMP spec + Adobe「Action Message Format -- AMF 0」）：
//! - 命令消息（type 20 AMF0 / 17 AMF3）：`[命令名 Utf8String][事务 id
//!   Number][命令参数...]`；`_result` / `_error` 是服务端对命令的应答，
//!   事务 id 与请求一致。
//! - AMF3 命令消息（type 17）首字节为「格式切换字节」：0x00 表示后续
//!   仍是 AMF0 编码（绝大多数客户端实际用法）；非 0x00 为真 AMF3 编码，
//!   本层不支持 → Err。
//! - 数据消息（type 18 AMF0 / 15 AMF3）：任意 AMF0 值序列（onMetaData、
//!   `|RtmpSampleAccess` 等）。
//!
//! rml_amf0 适配说明：ECMA array（marker 0x08）解析侧映射为
//! [`Amf0Value::Object`]（键值语义等价，rml_amf0 内建行为），序列化侧
//! onMetaData 等一律用 Object 形态（@setDataFrame 脚本形态对 Object 与
//! ECMA array 均兼容），无需额外变体。

use std::io::Cursor;

use rml_amf0::{deserialize, serialize};

pub use rml_amf0::Amf0Value;

/// AMF3 命令消息的格式切换字节（0x00 = 后续 AMF0 编码）
const AMF3_SWITCH_MARKER: u8 = 0;

/// AMF 封装层错误
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmfError {
    /// 反序列化失败（截断 / 未知 marker / 非法 UTF-8 等）
    Deserialization(String),
    /// 序列化失败（字符串超长等）
    Serialization(String),
    /// 结构不合预期（命令首值非字符串名、缺事务 id 等）
    Malformed(String),
    /// 真 AMF3 编码（首字节非 0x00）——本层仅支持 AMF0 载荷
    UnsupportedAmf3,
}

impl std::fmt::Display for AmfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AmfError::Deserialization(why) => write!(f, "rtmp amf0: deserialize failed: {why}"),
            AmfError::Serialization(why) => write!(f, "rtmp amf0: serialize failed: {why}"),
            AmfError::Malformed(why) => write!(f, "rtmp amf0: malformed: {why}"),
            AmfError::UnsupportedAmf3 => {
                write!(f, "rtmp amf0: AMF3-encoded payload not supported (AMF0 only)")
            }
        }
    }
}

impl std::error::Error for AmfError {}

/// 一条解码后的命令：`[name][transaction_id][values...]`
#[derive(Clone, Debug, PartialEq)]
pub struct AmfCommand {
    /// 命令名（connect / createStream / publish / play / _result /
    /// onStatus / releaseStream / FCPublish 等）
    pub name: String,
    /// 事务 id（应答侧原样带回）
    pub transaction_id: f64,
    /// 命令参数（不含命令名与事务 id）
    pub values: Vec<Amf0Value>,
}

/// 编码命令消息载荷：`[name string][transaction id number][args...]`
pub fn encode_command(name: &str, transaction_id: f64, args: &[Amf0Value]) -> Vec<u8> {
    let mut values = Vec::with_capacity(args.len() + 2);
    values.push(Amf0Value::Utf8String(name.to_string()));
    values.push(Amf0Value::Number(transaction_id));
    values.extend_from_slice(args);
    serialize(&values).expect("command values are serializable by construction")
}

/// 解码 AMF0 命令载荷 → [`AmfCommand`]。首值必须为字符串命令名、第二值
/// 必须为数值事务 id，否则 Malformed。
pub fn decode_command(payload: &[u8]) -> Result<AmfCommand, AmfError> {
    let values = decode_values(payload)?;
    let Some(name) = values.first().and_then(|v| v.clone().get_string()) else {
        return Err(AmfError::Malformed(
            "first value must be the command name string".to_string(),
        ));
    };
    let Some(transaction_id) = values.get(1).and_then(|v| v.clone().get_number()) else {
        return Err(AmfError::Malformed(
            "second value must be the transaction id number".to_string(),
        ));
    };
    Ok(AmfCommand {
        name,
        transaction_id,
        values: values.into_iter().skip(2).collect(),
    })
}

/// 按消息类型解码命令载荷：type 20 走 AMF0；type 17 先看首字节格式切换
/// （0x00 → AMF0，非 0x00 → UnsupportedAmf3）。
pub fn decode_command_message(msg_type: u8, payload: &[u8]) -> Result<AmfCommand, AmfError> {
    match msg_type {
        super::chunk::MSG_COMMAND_AMF0 => decode_command(payload),
        super::chunk::MSG_COMMAND_AMF3 => match payload.first() {
            Some(&AMF3_SWITCH_MARKER) => decode_command(&payload[1..]),
            Some(_) => Err(AmfError::UnsupportedAmf3),
            None => Err(AmfError::Malformed("empty command payload".to_string())),
        },
        other => Err(AmfError::Malformed(format!(
            "not a command message type: {other}"
        ))),
    }
}

/// 编码数据消息载荷（onMetaData / `|RtmpSampleAccess` 等任意值序列）
pub fn encode_data(values: &[Amf0Value]) -> Result<Vec<u8>, AmfError> {
    serialize(&values.to_vec()).map_err(|e| AmfError::Serialization(e.to_string()))
}

/// 解码数据消息载荷为值序列
pub fn decode_data(payload: &[u8]) -> Result<Vec<Amf0Value>, AmfError> {
    decode_values(payload)
}

/// AMF0 值序列解码（rml_amf0 形态适配；ECMA array → Object）
fn decode_values(payload: &[u8]) -> Result<Vec<Amf0Value>, AmfError> {
    let mut cursor = Cursor::new(payload);
    deserialize(&mut cursor).map_err(|e| AmfError::Deserialization(e.to_string()))
}

// ============================================================
// 单测：connect 命令往返、AMF3 首字节形态、onMetaData、ECMA array 降级
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 标准 connect 命令参数（app + tcUrl 对象 + 固定尾参数）
    fn connect_args() -> Vec<Amf0Value> {
        let mut props = HashMap::new();
        props.insert("app".to_string(), Amf0Value::Utf8String("live".to_string()));
        props.insert(
            "tcUrl".to_string(),
            Amf0Value::Utf8String("rtmp://127.0.0.1/live".to_string()),
        );
        props.insert("fpad".to_string(), Amf0Value::Boolean(false));
        props.insert("audioCodecs".to_string(), Amf0Value::Number(3191.0));
        vec![
            Amf0Value::Object(props),
            Amf0Value::Number(1.0),
            Amf0Value::Number(1.0),
            Amf0Value::Number(124625.0),
        ]
    }

    #[test]
    fn connect_command_roundtrip() {
        let payload = encode_command("connect", 1.0, &connect_args());
        let cmd = decode_command(&payload).expect("decode connect");
        assert_eq!(cmd.name, "connect");
        assert_eq!(cmd.transaction_id, 1.0);
        assert_eq!(cmd.values.len(), 4);
        let props = cmd.values[0].clone().get_object_properties().expect("object");
        assert_eq!(
            props.get("app").and_then(|v| v.clone().get_string()),
            Some("live".to_string())
        );
        assert_eq!(
            props.get("tcUrl").and_then(|v| v.clone().get_string()),
            Some("rtmp://127.0.0.1/live".to_string())
        );
    }

    #[test]
    fn amf3_switch_marker_handling() {
        let payload = encode_command("publish", 4.0, &[Amf0Value::Null]);
        // 首字节 0x00 = 格式切换 → AMF0 语义
        let mut switched = vec![AMF3_SWITCH_MARKER];
        switched.extend_from_slice(&payload);
        let cmd = decode_command_message(super::super::chunk::MSG_COMMAND_AMF3, &switched)
            .expect("amf3 switch to amf0");
        assert_eq!(cmd.name, "publish");
        assert_eq!(cmd.transaction_id, 4.0);
        // 真 AMF3 编码（首字节非 0）→ 不支持
        let err = decode_command_message(
            super::super::chunk::MSG_COMMAND_AMF3,
            &[0x05, 0x06],
        )
        .expect_err("true amf3 payload must be rejected");
        assert_eq!(err, AmfError::UnsupportedAmf3);
        // 空载荷 → Malformed
        let err = decode_command_message(super::super::chunk::MSG_COMMAND_AMF3, &[])
            .expect_err("empty payload");
        assert!(matches!(err, AmfError::Malformed(_)));
        // AMF0 类型直通
        let cmd = decode_command_message(super::super::chunk::MSG_COMMAND_AMF0, &payload)
            .expect("amf0 passthrough");
        assert_eq!(cmd.name, "publish");
    }

    #[test]
    fn on_meta_data_roundtrip() {
        // @setDataFrame 脚本形态：["@setDataFrame", "onMetaData", {..}]
        let mut props = HashMap::new();
        props.insert("duration".to_string(), Amf0Value::Number(0.0));
        props.insert("width".to_string(), Amf0Value::Number(1920.0));
        props.insert("videocodecid".to_string(), Amf0Value::Number(7.0));
        props.insert("hasVideo".to_string(), Amf0Value::Boolean(true));
        let values = vec![
            Amf0Value::Utf8String("@setDataFrame".to_string()),
            Amf0Value::Utf8String("onMetaData".to_string()),
            Amf0Value::Object(props),
        ];
        let payload = encode_data(&values).expect("encode data");
        let back = decode_data(&payload).expect("decode data");
        assert_eq!(back.len(), 3);
        assert_eq!(
            back[0].clone().get_string(),
            Some("@setDataFrame".to_string())
        );
        let props = back[2].clone().get_object_properties().expect("object");
        assert_eq!(props.get("width").and_then(|v| v.clone().get_number()), Some(1920.0));
        assert_eq!(props.get("hasVideo").and_then(|v| v.clone().get_boolean()), Some(true));
    }

    #[test]
    fn ecma_array_decodes_as_object() {
        // 手写 ECMA array（marker 0x08 + 4B count + [2B 键长 + 键 + 值] +
        // 对象结束符）：rml_amf0 内建映射为 Object（适配说明见模块头）
        let mut payload = vec![0x08];
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&3u16.to_be_bytes());
        payload.extend_from_slice(b"key");
        payload.push(0x00); // number marker
        payload.extend_from_slice(&42.0f64.to_be_bytes());
        payload.extend_from_slice(&[0, 0, 9]); // object end marker
        let values = decode_data(&payload).expect("decode ecma array");
        let props = values[0].clone().get_object_properties().expect("object");
        assert_eq!(props.get("key").and_then(|v| v.clone().get_number()), Some(42.0));
    }

    #[test]
    fn malformed_command_rejected() {
        // 空载荷
        assert!(decode_command(&[]).is_err());
        // 首值不是字符串（number marker 0x00 + 8B）
        let mut bad = vec![0x00];
        bad.extend_from_slice(&1.0f64.to_be_bytes());
        let err = decode_command(&bad).expect_err("number first value");
        assert!(matches!(err, AmfError::Malformed(_)));
        // 缺事务 id（只有名字）
        let mut name_only = vec![0x02];
        name_only.extend_from_slice(&4u16.to_be_bytes());
        name_only.extend_from_slice(b"play");
        let err = decode_command(&name_only).expect_err("missing transaction id");
        assert!(matches!(err, AmfError::Malformed(_)));
    }
}
