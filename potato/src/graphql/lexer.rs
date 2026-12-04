//! GraphQL 词法器：name/int/float/string（含 block string）/标点/注释。
//! 逗号与空白同义（仅作 token 分隔），错误带行列位置。

/// 源位置（1 起）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePos {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Name(String),
    Int(i64),
    Float(f64),
    Str(String),
    Punct(char),
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub pos: SourcePos,
}

/// 词法错误（带位置）。
#[derive(Debug)]
pub struct LexError {
    pub message: String,
    pub pos: SourcePos,
}

pub struct Lexer<'a> {
    src: &'a [u8],
    /// 字节偏移
    off: usize,
    line: usize,
    col: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src: src.as_bytes(),
            off: 0,
            line: 1,
            col: 1,
        }
    }

    fn pos(&self) -> SourcePos {
        SourcePos {
            line: self.line,
            column: self.col,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.off).copied()
    }

    fn peek2(&self) -> Option<u8> {
        self.src.get(self.off + 1).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.off += 1;
        // 行终止符按规范为 LF / CR / CRLF 三态：CRLF 由 LF 计行，孤立 CR
        // 在此计行（此前孤立 CR 不计行，其后所有错误位置行号全错）
        if b == b'\n' || (b == b'\r' && self.peek() != Some(b'\n')) {
            self.line += 1;
            self.col = 1;
        } else if (b & 0xC0) != 0x80 {
            // 按 Unicode 码点计列：UTF-8 续字节不计
            self.col += 1;
        }
        Some(b)
    }

    fn skip_ignorable(&mut self) {
        loop {
            match self.peek() {
                // 空白
                Some(b'\t' | b' ' | b'\n' | b'\r') => {
                    self.bump();
                }
                // BOM（EF BB BF 唯一对应 U+FEFF；不完整匹配不得吞字节，
                // 否则 U+F000~U+FFFF 段普通字符的首字节被误吃）
                Some(0xEF)
                    if self.peek2() == Some(0xBB)
                        && self.src.get(self.off + 2) == Some(&0xBF) =>
                {
                    self.bump();
                    self.bump();
                    self.bump();
                }
                // 逗号与空白同义
                Some(b',') => {
                    self.bump();
                }
                // 注释：# 到行尾
                Some(b'#') => {
                    while let Some(b) = self.peek() {
                        if b == b'\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    fn is_name_start(b: u8) -> bool {
        b == b'_' || b.is_ascii_alphabetic()
    }

    fn is_name_cont(b: u8) -> bool {
        b == b'_' || b.is_ascii_alphanumeric()
    }

    fn read_name(&mut self) -> String {
        let start = self.off;
        while self.peek().is_some_and(Self::is_name_cont) {
            self.bump();
        }
        String::from_utf8_lossy(&self.src[start..self.off]).into_owned()
    }

    fn read_number(&mut self, neg: bool) -> Result<Tok, LexError> {
        let mut text = String::new();
        if neg {
            text.push('-');
        }
        let mut is_float = false;
        // 规范 IntValue：`0` 后不得再跟数字（前导零非法）
        if self.peek() == Some(b'0') && self.peek2().is_some_and(|b| b.is_ascii_digit()) {
            return Err(LexError {
                message: "integer literal must not have leading zeros".into(),
                pos: self.pos(),
            });
        }
        // 整数部分
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            text.push(self.bump().expect("peeked digit") as char);
        }
        if text.is_empty() || text.ends_with('-') {
            return Err(LexError {
                message: "expected number".into(),
                pos: self.pos(),
            });
        }
        // 小数部分
        if self.peek() == Some(b'.') && self.peek2().is_some_and(|b| b.is_ascii_digit()) {
            is_float = true;
            text.push(self.bump().expect("peeked dot") as char);
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                text.push(self.bump().expect("peeked digit") as char);
            }
        }
        // 指数部分
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let save = (self.off, self.line, self.col);
            let mut exp = String::from("e");
            self.bump();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                exp.push(self.bump().expect("peeked sign") as char);
            }
            if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    exp.push(self.bump().expect("peeked digit") as char);
                }
                is_float = true;
                text.push_str(&exp);
            } else {
                // 不是完整指数（如 `1e` 后跟 name）：按无指数还原
                self.off = save.0;
                self.line = save.1;
                self.col = save.2;
            }
        }
        if is_float {
            let v = text
                .parse::<f64>()
                .map_err(|_| LexError { message: format!("invalid float `{text}`"), pos: self.pos() })?;
            Ok(Tok::Float(v))
        } else {
            let v = text.parse::<i64>().map_err(|_| LexError {
                message: format!("integer out of range `{text}`"),
                pos: self.pos(),
            })?;
            Ok(Tok::Int(v))
        }
    }

    fn read_string(&mut self) -> Result<Tok, LexError> {
        // block string（"""..."""）或普通字符串
        if self.peek() == Some(b'"')
            && self.peek2() == Some(b'"')
            && self.src.get(self.off + 2) == Some(&b'"')
        {
            self.bump();
            self.bump();
            self.bump();
            return self.read_block_string_body();
        }
        self.bump(); // 开引号
        let mut out = String::new();
        loop {
            match self.bump() {
                None => {
                    return Err(LexError {
                        message: "unterminated string".into(),
                        pos: self.pos(),
                    })
                }
                Some(b'"') => return Ok(Tok::Str(out)),
                // 规范：普通字符串字面量不得含原始行终止符（须转义）
                Some(b'\n' | b'\r') => {
                    return Err(LexError {
                        message: "unterminated string (raw line terminator in string literal)"
                            .into(),
                        pos: self.pos(),
                    });
                }
                Some(b'\\') => match self.bump() {
                    Some(b'"') => out.push('"'),
                    Some(b'\\') => out.push('\\'),
                    Some(b'/') => out.push('/'),
                    Some(b'b') => out.push('\u{0008}'),
                    Some(b'f') => out.push('\u{000C}'),
                    Some(b'n') => out.push('\n'),
                    Some(b'r') => out.push('\r'),
                    Some(b't') => out.push('\t'),
                    Some(b'u') => {
                        let mut cp = 0u32;
                        for _ in 0..4 {
                            let d = match self.bump() {
                                Some(b) if b.is_ascii_hexdigit() => {
                                    (b as char).to_digit(16).unwrap_or(0)
                                }
                                _ => {
                                    return Err(LexError {
                                        message: "invalid unicode escape".into(),
                                        pos: self.pos(),
                                    })
                                }
                            };
                            cp = cp * 16 + d;
                        }
                        // 代理对（\uD800\uDC00 形态）
                        if (0xD800..0xDC00).contains(&cp)
                            && self.peek() == Some(b'\\')
                            && self.peek2() == Some(b'u')
                        {
                            let save = (self.off, self.line, self.col);
                            self.bump();
                            self.bump();
                            let mut lo = 0u32;
                            let mut ok = true;
                            for _ in 0..4 {
                                match self.bump() {
                                    Some(b) if b.is_ascii_hexdigit() => {
                                        lo = lo * 16 + (b as char).to_digit(16).unwrap_or(0)
                                    }
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if ok && (0xDC00..0xE000).contains(&lo) {
                                let c = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                match char::from_u32(c) {
                                    Some(c) => out.push(c),
                                    None => out.push('\u{FFFD}'),
                                }
                            } else {
                                self.off = save.0;
                                self.line = save.1;
                                self.col = save.2;
                                out.push('\u{FFFD}');
                            }
                        } else {
                            match char::from_u32(cp) {
                                Some(c) => out.push(c),
                                None => out.push('\u{FFFD}'),
                            }
                        }
                    }
                    _ => {
                        return Err(LexError {
                            message: "invalid escape sequence".into(),
                            pos: self.pos(),
                        })
                    }
                },
                Some(_) => {
                    // 非 ASCII 字符：按 UTF-8 完整码点回填
                    // bump 已消费首字节；找出完整码点字节数并收集
                    // （首字节已在 bump 中丢掉，需要重新从 off-1 处取）
                    let start = self.off - 1;
                    let first = self.src[start];
                    let len = utf8_len(first);
                    let end = (start + len).min(self.src.len());
                    while self.off < end {
                        self.bump();
                    }
                    match std::str::from_utf8(&self.src[start..end]) {
                        Ok(s) => out.push_str(s),
                        Err(_) => out.push('\u{FFFD}'),
                    }
                }
            }
        }
    }

    fn read_block_string_body(&mut self) -> Result<Tok, LexError> {
        let mut raw = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(LexError {
                        message: "unterminated block string".into(),
                        pos: self.pos(),
                    })
                }
                Some(b'"')
                    if self.peek2() == Some(b'"')
                        && self.src.get(self.off + 2) == Some(&b'"') =>
                {
                    self.bump();
                    self.bump();
                    self.bump();
                    return Ok(Tok::Str(dedent_block_string(&raw)));
                }
                Some(b'\\')
                    if self.peek2() == Some(b'"')
                        && self.src.get(self.off + 2) == Some(&b'"')
                        && self.src.get(self.off + 3) == Some(&b'"') =>
                {
                    // \"\"\" 转义三引号
                    self.bump();
                    self.bump();
                    self.bump();
                    self.bump();
                    raw.push_str("\"\"\"");
                }
                _ => {
                    let start = self.off;
                    let first = self.peek().expect("peeked");
                    // 块字符串内 CR / CRLF 一律归一为 LF（规范行终止三态，
                    // 此前 CRLF 行尾的值里残留 CR 且缩进判定错位）
                    if first == b'\r' {
                        self.bump();
                        if self.peek() == Some(b'\n') {
                            self.bump();
                        }
                        raw.push('\n');
                        continue;
                    }
                    let len = utf8_len(first);
                    let end = (start + len).min(self.src.len());
                    while self.off < end {
                        self.bump();
                    }
                    match std::str::from_utf8(&self.src[start..end]) {
                        Ok(s) => raw.push_str(s),
                        Err(_) => raw.push('\u{FFFD}'),
                    }
                }
            }
        }
    }

    /// 取下一个 token；EOF 返回 None。
    pub fn next_token(&mut self) -> Result<Option<Token>, LexError> {
        self.skip_ignorable();
        let pos = self.pos();
        let Some(b) = self.peek() else {
            return Ok(None);
        };
        let tok = match b {
            b if Self::is_name_start(b) => Tok::Name(self.read_name()),
            b'-' | b'0'..=b'9' => {
                let neg = b == b'-';
                if neg {
                    self.bump();
                }
                self.read_number(neg)?
            }
            b'"' => self.read_string()?,
            b'!' | b'$' | b'&' | b'(' | b')' | b'.' | b':' | b'=' | b'@' | b'[' | b']' | b'{'
            | b'|' | b'}' => {
                // 展开语法严格三点（`Spread ::= "..."`）：一点或两点按错误
                // 拒绝（此前 `..f`/`.f` 被当作展开放行，`....` 拆成两个展开）
                if b == b'.' {
                    self.bump();
                    let mut dots = 1;
                    while dots < 3 && self.peek() == Some(b'.') {
                        self.bump();
                        dots += 1;
                    }
                    if dots != 3 {
                        return Err(LexError {
                            message: "expected `...` (three dots) for fragment spread".into(),
                            pos,
                        });
                    }
                    Tok::Punct('.')
                } else {
                    self.bump();
                    Tok::Punct(b as char)
                }
            }
            _ => {
                // 非 ASCII：按完整 UTF-8 码点回显（此前按单字节 Latin-1
                // 强转，中文等一概乱码）
                let start = self.off;
                let end = (start + utf8_len(b)).min(self.src.len());
                let ch = std::str::from_utf8(&self.src[start..end])
                    .ok()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("\\u{{{:02X}}}", b));
                return Err(LexError {
                    message: format!("unexpected character `{ch}`"),
                    pos,
                });
            }
        };
        Ok(Some(Token { tok, pos }))
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// block string 去公共缩进（按非空行计）并去首尾空行。
fn dedent_block_string(raw: &str) -> String {
    let lines: Vec<&str> = raw.split('\n').collect();
    let mut common: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if i == 0 || line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        common = Some(match common {
            Some(c) => c.min(indent),
            None => indent,
        });
    }
    let cut = common.unwrap_or(0);
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let line = if i == 0 { *line } else { &line[cut.min(line.len())..] };
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    // 去首尾空行
    let trimmed = out.trim_matches('\n');
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex_all(src: &str) -> Vec<Tok> {
        let mut lx = Lexer::new(src);
        let mut out = vec![];
        while let Some(t) = lx.next_token().expect("lex ok") {
            out.push(t.tok);
        }
        out
    }

    #[test]
    fn basic_tokens() {
        let toks = lex_all("query GetUser($id: Int = 3) { user(id: $id) @include(if: true) }");
        assert_eq!(
            toks,
            vec![
                Tok::Name("query".into()),
                Tok::Name("GetUser".into()),
                Tok::Punct('('),
                Tok::Punct('$'),
                Tok::Name("id".into()),
                Tok::Punct(':'),
                Tok::Name("Int".into()),
                Tok::Punct('='),
                Tok::Int(3),
                Tok::Punct(')'),
                Tok::Punct('{'),
                Tok::Name("user".into()),
                Tok::Punct('('),
                Tok::Name("id".into()),
                Tok::Punct(':'),
                Tok::Punct('$'),
                Tok::Name("id".into()),
                Tok::Punct(')'),
                Tok::Punct('@'),
                Tok::Name("include".into()),
                Tok::Punct('('),
                Tok::Name("if".into()),
                Tok::Punct(':'),
                Tok::Name("true".into()),
                Tok::Punct(')'),
                Tok::Punct('}'),
            ]
        );
    }

    #[test]
    fn spread_and_float() {
        let toks = lex_all("{ ...f, b: 1.5e2 }");
        assert_eq!(
            toks,
            vec![
                Tok::Punct('{'),
                Tok::Punct('.'),
                Tok::Name("f".into()),
                Tok::Name("b".into()),
                Tok::Punct(':'),
                Tok::Float(150.0),
                Tok::Punct('}'),
            ]
        );
    }

    #[test]
    fn strings_and_comments() {
        let toks = lex_all("{ # comment, { ignored\n  a: \"x\\n\\u4F60\" }");
        assert_eq!(
            toks,
            vec![
                Tok::Punct('{'),
                Tok::Name("a".into()),
                Tok::Punct(':'),
                Tok::Str("x\n你".into()),
                Tok::Punct('}'),
            ]
        );
    }

    #[test]
    fn block_string_dedent() {
        let toks = lex_all("{ a: \"\"\"hello\n      world\n    \"\"\" }");
        assert_eq!(toks[3], Tok::Str("hello\nworld".into()));
    }

    #[test]
    fn spread_requires_exactly_three_dots() {
        // 规范 Spread ::= "..."：一点/两点拒绝，四点拆出残留错误
        for bad in ["{ .f }", "{ ..f }"] {
            let mut lx = Lexer::new(bad);
            assert!(lx.next_token().is_ok(), "{bad:?}: first punct brace ok");
            assert!(
                lx.next_token().is_err(),
                "should reject: {bad:?} (dots < 3 must not lex as spread)"
            );
        }
        let mut lx = Lexer::new("....f");
        assert!(lx.next_token().is_ok(), "first spread ok");
        assert!(lx.next_token().is_err(), "residual lone dot rejected");
        // 合法三点展开不受影响
        let toks = lex_all("{ ...f }");
        assert_eq!(
            toks,
            vec![Tok::Punct('{'), Tok::Punct('.'), Tok::Name("f".into()), Tok::Punct('}')]
        );
    }

    #[test]
    fn integer_leading_zero_rejected() {
        for bad in ["007", "-01", "0123"] {
            let mut lx = Lexer::new(bad);
            assert!(
                lx.next_token().is_err(),
                "should reject leading zero: {bad:?}"
            );
        }
        let mut lx = Lexer::new("0");
        assert!(matches!(lx.next_token(), Ok(Some(Token { tok: Tok::Int(0), .. }))));
        let mut lx = Lexer::new("10");
        assert!(matches!(lx.next_token(), Ok(Some(Token { tok: Tok::Int(10), .. }))));
    }

    #[test]
    fn cr_line_endings_and_block_string_normalization() {
        // 孤立 CR 计行：其后错误的行号正确
        let mut lx = Lexer::new("{\ra: 1\r}");
        let _ = lx.next_token().expect("punct");
        let t = lx.next_token().expect("name after CR").expect("some");
        assert_eq!(t.pos.line, 2, "lone CR must increment line");
        // 块字符串 CRLF 归一为 LF
        let mut lx = Lexer::new("\"\"\"hello\r\nworld\r\n\"\"\"");
        assert_eq!(
            super::Lexer::next_token(&mut lx).expect("block str").expect("some").tok,
            Tok::Str("hello\nworld".into())
        );
        // 普通字符串原始换行拒绝
        let mut lx = Lexer::new("\"abc\ndef\"");
        assert!(lx.next_token().is_err(), "raw LF in string must be rejected");
    }

    #[test]
    fn non_ascii_error_reports_full_char() {
        let mut lx = Lexer::new("！"); // 全角叹号 U+FF01（首字节 0xEF）
        let err = lx.next_token().expect_err("should error");
        assert!(err.message.contains('！'), "message: {}", err.message);
    }

    #[test]
    fn depth_limit_rejects_deep_nesting() {
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        let doc = format!("{{ a(b: {deep}) {{ c }} }}");
        let err = super::super::parser::parse_document(&doc).expect_err("too deep");
        assert!(err.message.contains("nesting too deep"), "{}", err.message);
        let sel_deep = format!("{{ a {} }}", "{ b ".repeat(200));
        let err = super::super::parser::parse_document(&sel_deep).expect_err("too deep");
        assert!(err.message.contains("nesting too deep"), "{}", err.message);
    }

    #[test]
    fn duplicate_args_and_vars_rejected() {
        let err = super::super::parser::parse_document("{ f(a: 1, a: 2) { ok } }").expect_err("dup arg");
        assert!(err.message.contains("duplicate argument `a`"), "{}", err.message);
        let err = super::super::parser::parse_document("query Q($a: Int, $a: Int) { f(a: $a) { ok } }")
            .expect_err("dup var");
        assert!(
            err.message.contains("duplicate variable definition `$a`"),
            "{}",
            err.message
        );
        // 首个 token 词法错误不再被吞（此前误报「document contains no operations」）
        let err = super::super::parser::parse_document("~ { a }").expect_err("lex err");
        assert!(err.message.contains("unexpected character"), "{}", err.message);
    }
}
