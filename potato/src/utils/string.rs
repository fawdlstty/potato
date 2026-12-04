pub trait StringExt {
    fn http_std_case(&self) -> String;
    fn url_encode(&self) -> String;
    fn url_decode(&self) -> String;
}

impl StringExt for str {
    fn http_std_case(&self) -> String {
        let mut ret = "".to_string();
        let mut upper = true;
        for ch in self.chars() {
            if ch == '-' {
                upper = true;
                ret.push(ch);
            } else if upper {
                ret.push(ch.to_ascii_uppercase());
                upper = false;
            } else {
                ret.push(ch.to_ascii_lowercase());
            }
        }
        ret
    }

    fn url_encode(&self) -> String {
        let mut ret = String::with_capacity(self.len());
        for b in self.as_bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    ret.push(*b as char)
                }
                b' ' => ret.push('+'),
                _ => ret.push_str(&format!("%{b:02X}")),
            }
        }
        ret
    }

    fn url_decode(&self) -> String {
        // 逐字节累积后统一 UTF-8 解码：旧实现按 char 遍历时 `ch as u8`
        // 截断非 ASCII 字符，坏 % 序列落成 0x00，且解码失败整值丢弃。
        let mut ret: Vec<u8> = Vec::with_capacity(self.len());
        let bytes = self.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'%' => {
                    let hex = bytes.get(i + 1..i + 3).and_then(|pair| {
                        let hi = (pair[0] as char).to_digit(16)?;
                        let lo = (pair[1] as char).to_digit(16)?;
                        Some(((hi << 4) | lo) as u8)
                    });
                    match hex {
                        Some(b) => {
                            ret.push(b);
                            i += 3;
                        }
                        // 坏序列按字面量保留，避免静默落成 0x00
                        None => {
                            ret.push(b'%');
                            i += 1;
                        }
                    }
                }
                b'+' => {
                    ret.push(b' ');
                    i += 1;
                }
                b => {
                    ret.push(b);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&ret).into_owned()
    }
}

impl StringExt for String {
    fn http_std_case(&self) -> String {
        self[..].http_std_case()
    }

    fn url_encode(&self) -> String {
        self[..].url_encode()
    }

    fn url_decode(&self) -> String {
        self[..].url_decode()
    }
}

#[macro_export]
macro_rules! ssformat {
    ($len:expr, $($arg:tt)*) => {
        {
            use std::fmt::Write;
            let mut buf = smallstr::SmallString::<[u8; $len]>::new();
            let _ = buf.write_fmt(::core::format_args!($($arg)*));
            buf
        }
    };
}

#[cfg(test)]
mod tests {
    use super::StringExt;

    #[test]
    fn url_decode_round_trips_multibyte_utf8() {
        // 非 ASCII 不得因 `ch as u8` 截断丢字节
        assert_eq!("中文".url_encode().url_decode(), "中文");
        assert_eq!("%E4%B8%AD%E6%96%87".url_decode(), "中文");
    }

    #[test]
    fn url_decode_keeps_malformed_percent_sequences_literally() {
        // 坏 % 序列按字面量保留，不得落成 0x00 或吞掉后续字节
        assert_eq!("%zz".url_decode(), "%zz");
        assert_eq!("100%".url_decode(), "100%");
        assert_eq!("%2".url_decode(), "%2");
    }

    #[test]
    fn url_decode_lossy_instead_of_discarding_whole_value() {
        // 非法 UTF-8 只替换坏字节，不得让整个值变成空串
        assert_eq!("%FF".url_decode(), "\u{FFFD}");
        assert_eq!("a%FFb".url_decode(), "a\u{FFFD}b");
    }
}
