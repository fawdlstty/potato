//! google.protobuf well-known types 的原生映射运行时支持。
//!
//! 映射表（设计正本 proto.md / design.md）：
//! - Timestamp → `std::time::SystemTime`（RFC3339 hand-rolled format/parse，
//!   civil-from-days 算法，零外部依赖，支持 1970 前负时间戳）
//! - Duration → `std::time::Duration`（`"1.5s"` 字符串；负时长不可表示，
//!   解码报错）
//! - FieldMask → `String`（逗号分隔路径）
//! - Struct/Value/ListValue → `serde_json::Map`/`Value`/`Vec<Value>`
//! - Any → `Any`（薄包装，首版仅降级透传 `{"@type", "value": base64}`）
//! - XxxValue 包装 → `Option<T>`（JSON 裸值）
//! - Empty → `()`（`{}`）
//!
//! [`WellKnown`] 提供 wire 二进制的子消息编码；[`WellKnownMessage`] 是
//! 上述映射类型作为独立请求/响应消息时的统一编解码入口（生成代码按
//! 全限定路径调用）。

use super::decode_error::DecodeError;
use super::wire::{self, PrimitiveWire, MAX_RECURSION_DEPTH};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// well-known 映射类型作为消息字段时的 wire 子消息编解码。
pub trait WellKnown: Sized {
    fn wb_encode(&self, buf: &mut Vec<u8>);
    fn wb_encoded_len(&self) -> usize;
    /// `buf` 为子消息载荷；`depth` 递归深度（Value/Struct 嵌套）
    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError>;
    fn wb_to_json(&self) -> serde_json::Value;
    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String>;
}

/// well-known 映射类型作为独立请求/响应消息时的统一编解码。
pub trait WellKnownMessage: Sized {
    fn msg_encode(&self, buf: &mut Vec<u8>);
    fn msg_encoded_len(&self) -> usize;
    fn msg_decode(buf: &[u8]) -> Result<Self, DecodeError>;
    fn msg_to_json(&self) -> serde_json::Value;
    fn msg_from_json(v: &serde_json::Value) -> Result<Self, String>;
}

macro_rules! wk_message_via_wb {
    ($ty:ty) => {
        impl WellKnownMessage for $ty {
            fn msg_encode(&self, buf: &mut Vec<u8>) {
                WellKnown::wb_encode(self, buf);
            }
            fn msg_encoded_len(&self) -> usize {
                WellKnown::wb_encoded_len(self)
            }
            fn msg_decode(buf: &[u8]) -> Result<Self, DecodeError> {
                let mut slice = buf;
                WellKnown::wb_decode(&mut slice, MAX_RECURSION_DEPTH)
            }
            fn msg_to_json(&self) -> serde_json::Value {
                WellKnown::wb_to_json(self)
            }
            fn msg_from_json(v: &serde_json::Value) -> Result<Self, String> {
                WellKnown::wb_from_json(v)
            }
        }
    };
}

// ===== Timestamp → SystemTime =====

fn time_to_epoch(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let total_nanos = d.as_nanos(); // > 0
            let secs = (total_nanos / 1_000_000_000) as i64;
            let rem = (total_nanos % 1_000_000_000) as u32;
            if rem == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - rem)
            }
        }
    }
}

fn epoch_to_time(secs: i64, nanos: u32) -> SystemTime {
    // 值 = secs + nanos/1e9；负秒配正纳秒即 -(|secs| - nanos/1e9)
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else if nanos == 0 {
        UNIX_EPOCH - Duration::from_secs((-secs) as u64)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs((-secs) as u64))
            .map(|t| t + Duration::from_nanos(nanos as u64))
            .unwrap_or(UNIX_EPOCH)
    }
}

/// civil-from-days / days-from-civil（Howard Hinnant 算法），零外部依赖
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn format_timestamp(secs: i64, nanos: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let mut out = format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}");
    if nanos != 0 {
        // 规范 JSON：9 位小数裁掉尾部零，全零则无小数段
        let mut frac = format!("{:09}", nanos);
        while frac.ends_with('0') {
            frac.pop();
        }
        out.push('.');
        out.push_str(&frac);
    }
    out.push('Z');
    out
}

fn parse_timestamp(s: &str) -> Result<SystemTime, String> {
    let invalid = || format!("invalid RFC3339 timestamp: {s:?}");
    let b = s.as_bytes();
    if b.len() < 20 {
        return Err(invalid());
    }
    let year: i64 = s.get(0..4).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ') {
        return Err(invalid());
    }
    let month: u32 = s.get(5..7).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    let day: u32 = s.get(8..10).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    let hour: i64 = s.get(11..13).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    if b[13] != b':' || b[16] != b':' {
        return Err(invalid());
    }
    let min: i64 = s.get(14..16).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    let sec: i64 = s.get(17..19).and_then(|v| v.parse().ok()).ok_or_else(invalid)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return Err(invalid());
    }
    let mut idx = 19;
    let mut nanos: u32 = 0;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return Err(invalid());
        }
        let frac = &s[start..idx];
        let mut scaled: u64 = frac.parse::<u64>().map_err(|_| invalid())?;
        let digits = frac.len();
        if digits > 9 {
            // 超 9 位截断
            scaled /= 10u64.pow((digits - 9) as u32);
        } else {
            scaled *= 10u64.pow(9 - digits as u32);
        }
        nanos = scaled as u32;
    }
    // 时区：Z / ±HH:MM / ±HHMM / ±HH
    let offset_secs: i64 = match b.get(idx) {
        Some(&b'Z') | Some(&b'z') => {
            idx += 1;
            0
        }
        Some(&c) if c == b'+' || c == b'-' => {
            let sign = if c == b'-' { -1 } else { 1 };
            idx += 1;
            let rest = &s[idx..];
            let (oh, om) = if rest.len() >= 5 && rest.as_bytes()[2] == b':' {
                idx += 5;
                (
                    rest.get(0..2).and_then(|v| v.parse::<i64>().ok()).ok_or_else(invalid)?,
                    rest.get(3..5).and_then(|v| v.parse::<i64>().ok()).ok_or_else(invalid)?,
                )
            } else if rest.len() >= 4 && rest.as_bytes()[2].is_ascii_digit() {
                idx += 4;
                (
                    rest.get(0..2).and_then(|v| v.parse::<i64>().ok()).ok_or_else(invalid)?,
                    rest.get(2..4).and_then(|v| v.parse::<i64>().ok()).ok_or_else(invalid)?,
                )
            } else if rest.len() >= 2 {
                idx += 2;
                (
                    rest.get(0..2).and_then(|v| v.parse::<i64>().ok()).ok_or_else(invalid)?,
                    0,
                )
            } else {
                return Err(invalid());
            };
            sign * (oh * 3600 + om * 60)
        }
        _ => return Err(invalid()),
    };
    if idx != b.len() {
        return Err(invalid());
    }
    // 本地钟点 -> UTC epoch（闰秒 :60 截到 :59）
    let leap = if sec == 60 { 1 } else { 0 };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + min * 60 + (sec - leap) - offset_secs;
    if leap == 1 {
        // 闰秒折算为该秒末（59.999999999 后进位），精度损失可接受
        return Ok(epoch_to_time(secs, 999_999_999));
    }
    Ok(epoch_to_time(secs, nanos))
}

impl WellKnown for SystemTime {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        let (secs, nanos) = time_to_epoch(*self);
        wire::put_tag(buf, 1, wire::WIRE_VARINT);
        wire::put_uvarint(buf, secs as u64);
        if nanos != 0 {
            wire::put_tag(buf, 2, wire::WIRE_VARINT);
            wire::put_uvarint(buf, nanos as u64);
        }
    }

    fn wb_encoded_len(&self) -> usize {
        let (secs, nanos) = time_to_epoch(*self);
        wire::tag_len(1) + wire::uvarint_len(secs as u64)
            + if nanos != 0 {
                wire::tag_len(2) + wire::uvarint_len(nanos as u64)
            } else {
                0
            }
    }

    fn wb_decode(buf: &mut &[u8], _depth: u8) -> Result<Self, DecodeError> {
        let mut secs: i64 = 0;
        let mut nanos: u32 = 0;
        while !buf.is_empty() {
            let (field, w) = wire::get_tag(buf)?;
            match (field, w) {
                (1, wire::WIRE_VARINT) => secs = wire::get_uvarint(buf)? as i64,
                (2, wire::WIRE_VARINT) => nanos = wire::get_uvarint(buf)? as u32,
                (_, wt) => wire::skip_field(buf, wt, _depth)?,
            }
        }
        if nanos >= 1_000_000_000 {
            secs += (nanos / 1_000_000_000) as i64;
            nanos %= 1_000_000_000;
        }
        Ok(epoch_to_time(secs, nanos))
    }

    fn wb_to_json(&self) -> serde_json::Value {
        let (secs, nanos) = time_to_epoch(*self);
        serde_json::Value::String(format_timestamp(secs, nanos))
    }

    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::String(s) => parse_timestamp(s),
            other => Err(format!("timestamp must be an RFC3339 string, got {other}")),
        }
    }
}

wk_message_via_wb!(SystemTime);

// ===== Duration → std::time::Duration =====

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let nanos = d.subsec_nanos();
    if nanos == 0 {
        format!("{secs}s")
    } else {
        // 规范 JSON：9 位小数裁掉尾部零
        let mut frac = format!("{:09}", nanos);
        while frac.ends_with('0') {
            frac.pop();
        }
        format!("{secs}.{frac}s")
    }
}

impl WellKnown for Duration {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        wire::put_tag(buf, 1, wire::WIRE_VARINT);
        wire::put_uvarint(buf, self.as_secs());
        if self.subsec_nanos() != 0 {
            wire::put_tag(buf, 2, wire::WIRE_VARINT);
            wire::put_uvarint(buf, self.subsec_nanos() as u64);
        }
    }

    fn wb_encoded_len(&self) -> usize {
        wire::tag_len(1)
            + wire::uvarint_len(self.as_secs())
            + if self.subsec_nanos() != 0 {
                wire::tag_len(2) + wire::uvarint_len(self.subsec_nanos() as u64)
            } else {
                0
            }
    }

    fn wb_decode(buf: &mut &[u8], _depth: u8) -> Result<Self, DecodeError> {
        let mut secs: i64 = 0;
        let mut nanos: u32 = 0;
        while !buf.is_empty() {
            let (field, w) = wire::get_tag(buf)?;
            match (field, w) {
                (1, wire::WIRE_VARINT) => secs = wire::get_uvarint(buf)? as i64,
                (2, wire::WIRE_VARINT) => nanos = wire::get_uvarint(buf)? as u32,
                (_, wt) => wire::skip_field(buf, wt, _depth)?,
            }
        }
        if nanos >= 1_000_000_000 {
            secs += (nanos / 1_000_000_000) as i64;
            nanos %= 1_000_000_000;
        }
        if secs < 0 {
            return Err(DecodeError::invalid_well_known(
                "negative google.protobuf.Duration is not representable as std::time::Duration",
            ));
        }
        Ok(Duration::new(secs as u64, nanos))
    }

    fn wb_to_json(&self) -> serde_json::Value {
        serde_json::Value::String(format_duration(*self))
    }

    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        let s = match v {
            serde_json::Value::String(s) => s,
            other => return Err(format!("duration must be a string like \"1.5s\", got {other}")),
        };
        let Some(stripped) = s.strip_suffix('s') else {
            return Err(format!("duration must end with 's': {s:?}"));
        };
        let (int_part, frac_part) = match stripped.split_once('.') {
            Some((a, b)) => (a, b),
            None => (stripped, ""),
        };
        let secs: u64 = int_part.parse().map_err(|_| format!("invalid duration: {s:?}"))?;
        let mut nanos: u32 = 0;
        if !frac_part.is_empty() {
            if frac_part.len() > 9 || !frac_part.bytes().all(|c| c.is_ascii_digit()) {
                return Err(format!("invalid duration fraction: {s:?}"));
            }
            let mut scaled: u64 = frac_part.parse().map_err(|_| format!("invalid duration: {s:?}"))?;
            scaled *= 10u64.pow(9 - frac_part.len() as u32);
            nanos = scaled as u32;
        }
        Ok(Duration::new(secs, nanos))
    }
}

wk_message_via_wb!(Duration);

// ===== FieldMask → String =====

impl WellKnown for String {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        for path in self.split(',').filter(|p| !p.is_empty()) {
            wire::put_tag(buf, 1, wire::WIRE_LEN);
            wire::put_ld_bytes(buf, path.as_bytes());
        }
    }

    fn wb_encoded_len(&self) -> usize {
        let mut n = 0;
        for path in self.split(',').filter(|p| !p.is_empty()) {
            n += wire::tag_len(1) + wire::ld_len(path.len());
        }
        n
    }

    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError> {
        let mut parts: Vec<String> = Vec::new();
        while !buf.is_empty() {
            let (field, w) = wire::get_tag(buf)?;
            match (field, w) {
                (1, wire::WIRE_LEN) => {
                    parts.push(wire::bytes_to_string(wire::take_ld_bytes(buf)?)?);
                }
                (_, wt) => wire::skip_field(buf, wt, depth)?,
            }
        }
        Ok(parts.join(","))
    }

    fn wb_to_json(&self) -> serde_json::Value {
        serde_json::Value::String(self.clone())
    }

    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::String(s) => Ok(s.clone()),
            other => Err(format!("field mask must be a string, got {other}")),
        }
    }
}

wk_message_via_wb!(String);

// ===== Value / Struct / ListValue → serde_json =====

fn value_encode(v: &serde_json::Value, buf: &mut Vec<u8>) {
    match v {
        serde_json::Value::Null => {
            wire::put_tag(buf, 1, wire::WIRE_VARINT);
            wire::put_uvarint(buf, 0);
        }
        serde_json::Value::Number(n) => {
            let f = n.as_f64().unwrap_or_default();
            wire::put_tag(buf, 2, wire::WIRE_FIXED64);
            wire::put_f64(buf, f);
        }
        serde_json::Value::String(s) => {
            wire::put_tag(buf, 3, wire::WIRE_LEN);
            wire::put_ld_bytes(buf, s.as_bytes());
        }
        serde_json::Value::Bool(b) => {
            wire::put_tag(buf, 4, wire::WIRE_VARINT);
            wire::put_uvarint(buf, u64::from(*b));
        }
        serde_json::Value::Object(map) => {
            wire::put_tag(buf, 5, wire::WIRE_LEN);
            wire::put_uvarint(buf, struct_encoded_len(map) as u64);
            struct_encode(map, buf);
        }
        serde_json::Value::Array(list) => {
            wire::put_tag(buf, 6, wire::WIRE_LEN);
            wire::put_uvarint(buf, list_encoded_len(list) as u64);
            list_encode(list, buf);
        }
    }
}

fn value_encoded_len(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Null => wire::tag_len(1) + 1,
        serde_json::Value::Number(_) => wire::tag_len(2) + 8,
        serde_json::Value::String(s) => wire::tag_len(3) + wire::ld_len(s.len()),
        serde_json::Value::Bool(_) => wire::tag_len(4) + 1,
        serde_json::Value::Object(map) => {
            wire::tag_len(5) + wire::uvarint_len(struct_encoded_len(map) as u64)
                + struct_encoded_len(map)
        }
        serde_json::Value::Array(list) => {
            wire::tag_len(6) + wire::uvarint_len(list_encoded_len(list) as u64) + list_encoded_len(list)
        }
    }
}

fn value_decode(buf: &mut &[u8], depth: u8) -> Result<serde_json::Value, DecodeError> {
    let mut result = serde_json::Value::Null;
    while !buf.is_empty() {
        let (field, w) = wire::get_tag(buf)?;
        match (field, w) {
            (1, wire::WIRE_VARINT) => {
                wire::get_uvarint(buf)?;
                result = serde_json::Value::Null;
            }
            (2, wire::WIRE_FIXED64) => {
                let f = wire::get_f64(buf)?;
                // wire 上数值统一是 double；整数值的 double 还原成整数形态，
                // 保持 serde_json::Value 往返保真（-0.0 等保留 f64 形态）
                result = if f.fract() == 0.0 && f.is_finite() && f >= i64::MIN as f64 && f <= u64::MAX as f64 && !(f == 0.0 && f.is_sign_negative()) {
                    if f >= 0.0 {
                        serde_json::Value::Number(serde_json::Number::from(f as u64))
                    } else {
                        serde_json::Value::Number(serde_json::Number::from(f as i64))
                    }
                } else {
                    serde_json::Number::from_f64(f)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null)
                };
            }
            (3, wire::WIRE_LEN) => {
                let s = wire::bytes_to_string(wire::take_ld_bytes(buf)?)?;
                result = serde_json::Value::String(s);
            }
            (4, wire::WIRE_VARINT) => {
                result = serde_json::Value::Bool(wire::get_uvarint(buf)? != 0);
            }
            (5, wire::WIRE_LEN) => {
                let payload = wire::take_ld_bytes(buf)?;
                let mut inner = payload;
                result = serde_json::Value::Object(struct_decode(&mut inner, depth - 1)?);
            }
            (6, wire::WIRE_LEN) => {
                let payload = wire::take_ld_bytes(buf)?;
                let mut inner = payload;
                result = serde_json::Value::Array(list_decode(&mut inner, depth - 1)?);
            }
            (_, wt) => wire::skip_field(buf, wt, depth)?,
        }
    }
    Ok(result)
}

fn struct_encode(map: &serde_json::Map<String, serde_json::Value>, buf: &mut Vec<u8>) {
    for (k, v) in map {
        wire::put_tag(buf, 1, wire::WIRE_LEN);
        // entry = { key: 1 string, value: 2 message }，长度含两个 tag
        let entry_len = entry_encoded_len(k, v);
        wire::put_uvarint(buf, entry_len as u64);
        wire::put_tag(buf, 1, wire::WIRE_LEN);
        wire::put_ld_bytes(buf, k.as_bytes());
        wire::put_tag(buf, 2, wire::WIRE_LEN);
        wire::put_uvarint(buf, value_encoded_len(v) as u64);
        value_encode(v, buf);
    }
}

fn entry_encoded_len(k: &str, v: &serde_json::Value) -> usize {
    wire::tag_len(1) + wire::ld_len(k.len()) + wire::tag_len(2) + wire::ld_len(value_encoded_len(v))
}

fn struct_encoded_len(map: &serde_json::Map<String, serde_json::Value>) -> usize {
    let mut n = 0;
    for (k, v) in map {
        n += wire::tag_len(1) + wire::ld_len(entry_encoded_len(k, v));
    }
    n
}

fn struct_decode(
    buf: &mut &[u8],
    depth: u8,
) -> Result<serde_json::Map<String, serde_json::Value>, DecodeError> {
    if depth == 0 {
        return Err(DecodeError::depth_exceeded());
    }
    let mut map = serde_json::Map::new();
    while !buf.is_empty() {
        let (field, w) = wire::get_tag(buf)?;
        match (field, w) {
            (1, wire::WIRE_LEN) => {
                let payload = wire::take_ld_bytes(buf)?;
                let mut entry = payload;
                let mut key = String::new();
                let mut value = serde_json::Value::Null;
                while !entry.is_empty() {
                    let (f, ew) = wire::get_tag(&mut entry)?;
                    match (f, ew) {
                        (1, wire::WIRE_LEN) => {
                            key = wire::bytes_to_string(wire::take_ld_bytes(&mut entry)?)?;
                        }
                        (2, wire::WIRE_LEN) => {
                            let vp = wire::take_ld_bytes(&mut entry)?;
                            let mut vi = vp;
                            value = value_decode(&mut vi, depth - 1)?;
                        }
                        (_, ewt) => wire::skip_field(&mut entry, ewt, depth)?,
                    }
                }
                map.insert(key, value);
            }
            (_, wt) => wire::skip_field(buf, wt, depth)?,
        }
    }
    Ok(map)
}

fn list_encode(list: &[serde_json::Value], buf: &mut Vec<u8>) {
    for v in list {
        wire::put_tag(buf, 1, wire::WIRE_LEN);
        wire::put_uvarint(buf, value_encoded_len(v) as u64);
        value_encode(v, buf);
    }
}

fn list_encoded_len(list: &[serde_json::Value]) -> usize {
    let mut n = 0;
    for v in list {
        n += wire::tag_len(1) + wire::ld_len(value_encoded_len(v));
    }
    n
}

fn list_decode(buf: &mut &[u8], depth: u8) -> Result<Vec<serde_json::Value>, DecodeError> {
    if depth == 0 {
        return Err(DecodeError::depth_exceeded());
    }
    let mut out = Vec::new();
    while !buf.is_empty() {
        let (field, w) = wire::get_tag(buf)?;
        match (field, w) {
            (1, wire::WIRE_LEN) => {
                let payload = wire::take_ld_bytes(buf)?;
                let mut inner = payload;
                out.push(value_decode(&mut inner, depth - 1)?);
            }
            (_, wt) => wire::skip_field(buf, wt, depth)?,
        }
    }
    Ok(out)
}

impl WellKnown for serde_json::Value {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        value_encode(self, buf);
    }
    fn wb_encoded_len(&self) -> usize {
        value_encoded_len(self)
    }
    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError> {
        value_decode(buf, depth)
    }
    fn wb_to_json(&self) -> serde_json::Value {
        self.clone()
    }
    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        Ok(v.clone())
    }
}

impl WellKnown for serde_json::Map<String, serde_json::Value> {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        struct_encode(self, buf);
    }
    fn wb_encoded_len(&self) -> usize {
        struct_encoded_len(self)
    }
    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError> {
        struct_decode(buf, depth)
    }
    fn wb_to_json(&self) -> serde_json::Value {
        serde_json::Value::Object(self.clone())
    }
    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Object(m) => Ok(m.clone()),
            other => Err(format!("struct must be a JSON object, got {other}")),
        }
    }
}

impl WellKnown for Vec<serde_json::Value> {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        list_encode(self, buf);
    }
    fn wb_encoded_len(&self) -> usize {
        list_encoded_len(self)
    }
    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError> {
        list_decode(buf, depth)
    }
    fn wb_to_json(&self) -> serde_json::Value {
        serde_json::Value::Array(self.clone())
    }
    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Array(a) => Ok(a.clone()),
            other => Err(format!("list value must be a JSON array, got {other}")),
        }
    }
}

// ===== Any =====

/// `google.protobuf.Any` 的薄包装：不做 type_url 解包展开（无原生对应
/// 物，诚实保留），JSON 首版降级透传为 `{"@type": ..., "value": base64}`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Any {
    pub type_url: String,
    pub value: Vec<u8>,
}

impl WellKnown for Any {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        if !self.type_url.is_empty() {
            wire::put_tag(buf, 1, wire::WIRE_LEN);
            wire::put_ld_bytes(buf, self.type_url.as_bytes());
        }
        if !self.value.is_empty() {
            wire::put_tag(buf, 2, wire::WIRE_LEN);
            wire::put_ld_bytes(buf, &self.value);
        }
    }

    fn wb_encoded_len(&self) -> usize {
        (if self.type_url.is_empty() {
            0
        } else {
            wire::tag_len(1) + wire::ld_len(self.type_url.len())
        }) + (if self.value.is_empty() {
            0
        } else {
            wire::tag_len(2) + wire::ld_len(self.value.len())
        })
    }

    fn wb_decode(buf: &mut &[u8], depth: u8) -> Result<Self, DecodeError> {
        let mut out = Any::default();
        while !buf.is_empty() {
            let (field, w) = wire::get_tag(buf)?;
            match (field, w) {
                (1, wire::WIRE_LEN) => out.type_url = wire::bytes_to_string(wire::take_ld_bytes(buf)?)?,
                (2, wire::WIRE_LEN) => out.value = wire::take_ld_bytes(buf)?.to_vec(),
                (_, wt) => wire::skip_field(buf, wt, depth)?,
            }
        }
        Ok(out)
    }

    fn wb_to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "@type": self.type_url,
            "value": crate::full::grpc::base64_encode(&self.value),
        })
    }

    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Object(m) => {
                let type_url = m
                    .get("@type")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string();
                let value = match m.get("value") {
                    Some(serde_json::Value::String(s)) => crate::full::grpc::base64_decode(s)
                        .ok_or_else(|| "invalid base64 in Any.value".to_string())?,
                    _ => Vec::new(),
                };
                Ok(Any { type_url, value })
            }
            other => Err(format!("Any must be a JSON object, got {other}")),
        }
    }
}

wk_message_via_wb!(Any);
wk_message_via_wb!(serde_json::Value);
wk_message_via_wb!(serde_json::Map<String, serde_json::Value>);
wk_message_via_wb!(std::vec::Vec<serde_json::Value>);

// ===== Empty → () =====

impl WellKnownMessage for () {
    fn msg_encode(&self, _buf: &mut Vec<u8>) {}
    fn msg_encoded_len(&self) -> usize {
        0
    }
    fn msg_decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut slice = buf;
        while !slice.is_empty() {
            let (_f, w) = wire::get_tag(&mut slice)?;
            wire::skip_field(&mut slice, w, MAX_RECURSION_DEPTH)?;
        }
        Ok(())
    }
    fn msg_to_json(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    fn msg_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Object(_) | serde_json::Value::Null => Ok(()),
            other => Err(format!("google.protobuf.Empty must be {{}}, got {other}")),
        }
    }
}

// ===== XxxValue 包装 → Option<T> =====

macro_rules! wk_wrapper_message {
    ($ty:ty) => {
        impl WellKnownMessage for Option<$ty> {
            fn msg_encode(&self, buf: &mut Vec<u8>) {
                if let Some(v) = self {
                    wire::put_tag(buf, 1, <$ty as PrimitiveWire>::WIRE_TYPE);
                    v.prim_encode(buf);
                }
            }
            fn msg_encoded_len(&self) -> usize {
                match self {
                    Some(v) => wire::tag_len(1) + v.prim_encoded_len(),
                    None => 0,
                }
            }
            fn msg_decode(buf: &[u8]) -> Result<Self, DecodeError> {
                let mut out: Option<$ty> = None;
                let mut slice = buf;
                while !slice.is_empty() {
                    let (field, w) = wire::get_tag(&mut slice)?;
                    match (field, w) {
                        (1, wt) if wt == <$ty as PrimitiveWire>::WIRE_TYPE => {
                            out = Some(<$ty as PrimitiveWire>::prim_decode(&mut slice)?);
                        }
                        (_, wt) => wire::skip_field(&mut slice, wt, MAX_RECURSION_DEPTH)?,
                    }
                }
                Ok(out)
            }
            fn msg_to_json(&self) -> serde_json::Value {
                match self {
                    Some(v) => serde_json::json!(v),
                    None => serde_json::Value::Null,
                }
            }
            fn msg_from_json(v: &serde_json::Value) -> Result<Self, String> {
                match v {
                    serde_json::Value::Null => Ok(None),
                    other => serde_json::from_value::<$ty>(other.clone())
                        .map(Some)
                        .map_err(|e| e.to_string()),
                }
            }
        }
    };
}

wk_wrapper_message!(f64);
wk_wrapper_message!(f32);
wk_wrapper_message!(i64);
wk_wrapper_message!(u64);
wk_wrapper_message!(i32);
wk_wrapper_message!(u32);
wk_wrapper_message!(bool);
wk_wrapper_message!(String);

// XxxValue 包装作为消息字段时：映射本身即 Option<T>（字段层 Option presence，
// 子消息为单字段 {1: value}），wire/JSON 编解码与独立消息形态同构。
macro_rules! wk_wrapper_field {
    ($ty:ty) => {
        impl WellKnown for Option<$ty> {
            fn wb_encode(&self, buf: &mut Vec<u8>) {
                if let Some(v) = self {
                    wire::put_tag(buf, 1, <$ty as PrimitiveWire>::WIRE_TYPE);
                    v.prim_encode(buf);
                }
            }
            fn wb_encoded_len(&self) -> usize {
                match self {
                    Some(v) => wire::tag_len(1) + v.prim_encoded_len(),
                    None => 0,
                }
            }
            fn wb_decode(buf: &mut &[u8], _depth: u8) -> Result<Self, DecodeError> {
                let mut out: Option<$ty> = None;
                while !buf.is_empty() {
                    let (field, w) = wire::get_tag(buf)?;
                    match (field, w) {
                        (1, wt) if wt == <$ty as PrimitiveWire>::WIRE_TYPE => {
                            out = Some(<$ty as PrimitiveWire>::prim_decode(buf)?);
                        }
                        (_, wt) => wire::skip_field(buf, wt, MAX_RECURSION_DEPTH)?,
                    }
                }
                Ok(out)
            }
            fn wb_to_json(&self) -> serde_json::Value {
                match self {
                    Some(v) => serde_json::json!(v),
                    None => serde_json::Value::Null,
                }
            }
            fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
                match v {
                    serde_json::Value::Null => Ok(None),
                    other => serde_json::from_value::<$ty>(other.clone())
                        .map(Some)
                        .map_err(|e| e.to_string()),
                }
            }
        }
    };
}

wk_wrapper_field!(f64);
wk_wrapper_field!(f32);
wk_wrapper_field!(i64);
wk_wrapper_field!(u64);
wk_wrapper_field!(i32);
wk_wrapper_field!(u32);
wk_wrapper_field!(bool);
wk_wrapper_field!(String);

// BytesValue 的 JSON 形态是 base64 字符串（规范 bytes 映射），手工实现
impl WellKnownMessage for Option<Vec<u8>> {
    fn msg_encode(&self, buf: &mut Vec<u8>) {
        if let Some(v) = self {
            wire::put_tag(buf, 1, <Vec<u8> as PrimitiveWire>::WIRE_TYPE);
            v.prim_encode(buf);
        }
    }
    fn msg_encoded_len(&self) -> usize {
        match self {
            Some(v) => wire::tag_len(1) + v.prim_encoded_len(),
            None => 0,
        }
    }
    fn msg_decode(buf: &[u8]) -> Result<Self, DecodeError> {
        let mut out: Option<Vec<u8>> = None;
        let mut slice = buf;
        while !slice.is_empty() {
            let (field, w) = wire::get_tag(&mut slice)?;
            match (field, w) {
                (1, wire::WIRE_LEN) => out = Some(<Vec<u8> as PrimitiveWire>::prim_decode(&mut slice)?),
                (_, wt) => wire::skip_field(&mut slice, wt, MAX_RECURSION_DEPTH)?,
            }
        }
        Ok(out)
    }
    fn msg_to_json(&self) -> serde_json::Value {
        match self {
            Some(v) => serde_json::Value::String(crate::full::grpc::base64_encode(v)),
            None => serde_json::Value::Null,
        }
    }
    fn msg_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(s) => crate::full::grpc::base64_decode(s)
                .map(Some)
                .ok_or_else(|| "invalid base64 in bytes value".to_string()),
            other => Err(format!("bytes value must be a base64 string, got {other}")),
        }
    }
}

// BytesValue 作为消息字段：同构映射（JSON base64 形态与独立消息一致）
impl WellKnown for Option<Vec<u8>> {
    fn wb_encode(&self, buf: &mut Vec<u8>) {
        if let Some(v) = self {
            wire::put_tag(buf, 1, <Vec<u8> as PrimitiveWire>::WIRE_TYPE);
            v.prim_encode(buf);
        }
    }
    fn wb_encoded_len(&self) -> usize {
        match self {
            Some(v) => wire::tag_len(1) + v.prim_encoded_len(),
            None => 0,
        }
    }
    fn wb_decode(buf: &mut &[u8], _depth: u8) -> Result<Self, DecodeError> {
        let mut out: Option<Vec<u8>> = None;
        while !buf.is_empty() {
            let (field, w) = wire::get_tag(buf)?;
            match (field, w) {
                (1, wire::WIRE_LEN) => out = Some(<Vec<u8> as PrimitiveWire>::prim_decode(buf)?),
                (_, wt) => wire::skip_field(buf, wt, MAX_RECURSION_DEPTH)?,
            }
        }
        Ok(out)
    }
    fn wb_to_json(&self) -> serde_json::Value {
        match self {
            Some(v) => serde_json::Value::String(crate::full::grpc::base64_encode(v)),
            None => serde_json::Value::Null,
        }
    }
    fn wb_from_json(v: &serde_json::Value) -> Result<Self, String> {
        match v {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(s) => crate::full::grpc::base64_decode(s)
                .map(Some)
                .ok_or_else(|| "invalid base64 in bytes value".to_string()),
            other => Err(format!("bytes value must be a base64 string, got {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_wb<T: WellKnown + PartialEq + std::fmt::Debug>(v: &T) {
        let mut buf = Vec::new();
        v.wb_encode(&mut buf);
        assert_eq!(buf.len(), v.wb_encoded_len());
        let mut slice = buf.as_slice();
        let back = T::wb_decode(&mut slice, MAX_RECURSION_DEPTH).unwrap();
        assert_eq!(slice.len(), 0);
        assert_eq!(&back, v);
    }

    fn roundtrip_json<T: WellKnown + PartialEq + std::fmt::Debug>(v: &T) {
        let j = v.wb_to_json();
        let back = T::wb_from_json(&j).unwrap();
        assert_eq!(&back, v);
    }

    #[test]
    fn timestamp_roundtrips() {
        let cases = [
            UNIX_EPOCH,
            UNIX_EPOCH + Duration::new(1_727_400_000, 123_000_000),
            UNIX_EPOCH - Duration::new(100, 500_000_000),
            UNIX_EPOCH + Duration::new(59_000, 999_999_999),
        ];
        for t in cases {
            roundtrip_wb(&t);
            roundtrip_json(&t);
        }
        // 经典 RFC3339 形态：parse -> format 恒等
        let t = SystemTime::wb_from_json(&serde_json::json!("2024-09-16T09:10:46.021Z")).unwrap();
        assert_eq!(t.wb_to_json(), serde_json::json!("2024-09-16T09:10:46.021Z"));
        let plain = SystemTime::wb_from_json(&serde_json::json!("2024-09-16T09:10:46Z")).unwrap();
        assert_eq!(plain.wb_to_json(), serde_json::json!("2024-09-16T09:10:46Z"));
        // 1970 前
        let pre = SystemTime::wb_from_json(&serde_json::json!("1969-12-31T23:59:59Z")).unwrap();
        assert_eq!(pre, UNIX_EPOCH - Duration::from_secs(1));
        assert_eq!(pre.wb_to_json(), serde_json::json!("1969-12-31T23:59:59Z"));
        // 时区偏移解析
        let with_offset =
            SystemTime::wb_from_json(&serde_json::json!("2024-09-16T17:10:46.021+08:00")).unwrap();
        assert_eq!(with_offset, t);
        // 闰秒截断
        let leap = SystemTime::wb_from_json(&serde_json::json!("2016-12-31T23:59:60Z")).unwrap();
        assert!(leap > UNIX_EPOCH);
        // 非法形态
        assert!(SystemTime::wb_from_json(&serde_json::json!("not-a-time")).is_err());
        assert!(SystemTime::wb_from_json(&serde_json::json!(42)).is_err());
    }

    #[test]
    fn duration_roundtrips() {
        let cases = [
            Duration::from_secs(0),
            Duration::new(3, 0),
            Duration::from_millis(1500),
            Duration::new(1, 1),
        ];
        for d in cases {
            roundtrip_wb(&d);
            roundtrip_json(&d);
        }
        assert_eq!(Duration::from_millis(1500).wb_to_json(), serde_json::json!("1.5s"));
        assert_eq!(Duration::from_secs(3).wb_to_json(), serde_json::json!("3s"));
        let back = Duration::wb_from_json(&serde_json::json!("3.000000001s")).unwrap();
        assert_eq!(back, Duration::new(3, 1));
        assert!(Duration::wb_from_json(&serde_json::json!("-1.5s")).is_err());
        assert!(Duration::wb_from_json(&serde_json::json!("1x")).is_err());
        // 负时长 wire 解码报错（std Duration 不可表示，诚实拒绝）
        let mut buf = Vec::new();
        wire::put_tag(&mut buf, 1, wire::WIRE_VARINT);
        wire::put_uvarint(&mut buf, (-1i64) as u64);
        assert!(Duration::wb_decode(&mut buf.as_slice(), 10).is_err());
    }

    #[test]
    fn field_mask_roundtrip() {
        let mask = "a.b,c.d".to_string();
        roundtrip_wb(&mask);
        roundtrip_json(&mask);
        let empty = String::new();
        roundtrip_wb(&empty);
        let mut buf = Vec::new();
        buf.clear();
        let back = String::wb_decode(&mut buf.as_slice(), 10).unwrap();
        assert_eq!(back, "");
    }

    #[test]
    fn value_struct_list_roundtrip() {
        let v: serde_json::Value = serde_json::json!({
            "n": 1.5, "s": "text", "b": true, "nil": null,
            "list": [1, "two", false, null],
            "nested": {"k": [1.25, {"deep": "value"}]}
        });
        roundtrip_wb(&v);
        // JSON 形态恒等
        assert_eq!(v.wb_to_json(), v);
        assert_eq!(serde_json::Value::wb_from_json(&v).unwrap(), v);

        // 整数值 double 经 wire 归一为整数形态，浮点用例取无歧义小数
        let map: serde_json::Map<String, serde_json::Value> = serde_json::json!({"a": 2.5}).as_object().unwrap().clone();
        roundtrip_wb(&map);
        let list = vec![serde_json::json!(2.5), serde_json::json!("x")];
        roundtrip_wb(&list);
    }

    #[test]
    fn value_depth_limit() {
        // 手工构造深嵌套 Struct
        let mut buf = Vec::new();
        let mut payload = Vec::new();
        let mut inner = Vec::new();
        // 最内层一个 null value
        wire::put_tag(&mut inner, 1, wire::WIRE_VARINT);
        wire::put_uvarint(&mut inner, 0);
        for _ in 0..200 {
            let mut entry = Vec::new();
            wire::put_tag(&mut entry, 1, wire::WIRE_LEN);
            wire::put_ld_bytes(&mut entry, b"k");
            wire::put_tag(&mut entry, 2, wire::WIRE_LEN);
            wire::put_uvarint(&mut entry, wire::ld_len(inner.len()) as u64);
            entry.extend_from_slice(&inner);
            inner = entry;
        }
        wire::put_tag(&mut payload, 5, wire::WIRE_LEN);
        wire::put_uvarint(&mut payload, wire::ld_len(inner.len()) as u64);
        payload.extend_from_slice(&inner);
        buf.extend_from_slice(&payload);
        let mut slice = buf.as_slice();
        let decoded = serde_json::Value::wb_decode(&mut slice, MAX_RECURSION_DEPTH);
        // 深度超限必须报错（不能栈溢出）
        assert!(decoded.is_err());
    }

    #[test]
    fn any_roundtrip() {
        let a = Any {
            type_url: "type.googleapis.com/demo.Foo".to_string(),
            value: vec![1, 2, 3],
        };
        roundtrip_wb(&a);
        let j = a.wb_to_json();
        assert_eq!(j["@type"], serde_json::json!("type.googleapis.com/demo.Foo"));
        let back = Any::wb_from_json(&j).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn empty_message() {
        let mut buf = Vec::new();
        <() as WellKnownMessage>::msg_encode(&(), &mut buf);
        assert!(buf.is_empty());
        assert_eq!(<() as WellKnownMessage>::msg_decode(&buf).unwrap(), ());
        assert_eq!(<() as WellKnownMessage>::msg_to_json(&()), serde_json::json!({}));
        assert_eq!(<() as WellKnownMessage>::msg_from_json(&serde_json::json!({})).unwrap(), ());
        // Empty 带未知字段也能解
        let mut buf = Vec::new();
        wire::put_tag(&mut buf, 9, wire::WIRE_VARINT);
        wire::put_uvarint(&mut buf, 7);
        assert_eq!(<() as WellKnownMessage>::msg_decode(&buf).unwrap(), ());
    }

    #[test]
    fn wrappers_roundtrip() {
        fn rt<T: WellKnownMessage + PartialEq + std::fmt::Debug>(v: &T) {
            let mut buf = Vec::new();
            v.msg_encode(&mut buf);
            assert_eq!(buf.len(), v.msg_encoded_len());
            let back = T::msg_decode(&buf).unwrap();
            assert_eq!(&back, v);
        }
        rt(&Some(42i32));
        rt(&None::<i32>);
        rt(&Some(-7i64));
        rt(&Some(3.5f64));
        rt(&None::<f32>);
        rt(&Some(true));
        rt(&Some("hi".to_string()));
        rt(&None::<String>);
        rt(&Some(vec![9u8, 8]));
        rt(&Some(u64::MAX));
        // JSON
        assert_eq!(Some(42i32).msg_to_json(), serde_json::json!(42));
        assert_eq!(None::<i32>.msg_to_json(), serde_json::Value::Null);
        assert_eq!(Option::<i32>::msg_from_json(&serde_json::json!(7)).unwrap(), Some(7));
        assert_eq!(Option::<i32>::msg_from_json(&serde_json::Value::Null).unwrap(), None);
    }

    #[test]
    fn timestamp_civil_roundtrip() {
        // civil 算法往返抽查（含闰年/世纪边界）
        for &(y, m, d) in &[(1970i64, 1u32, 1u32), (2000, 2, 29), (1900, 3, 1), (2024, 12, 31)] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }
}
