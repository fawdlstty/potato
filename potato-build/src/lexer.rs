//! proto3 词法分析：ident / 数字 / 字符串 / 符号，注释剥除。



#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Ident(String),
    /// 整数字面量（含 0x / 0 八进制 / 普通十进制；负号由语法层组装）。
    Int(i64),
    Float(f64),
    Str(String),
    Sym(char),
}

#[derive(Debug, Clone)]
pub struct Spanned {
    pub tok: Tok,
    pub line: usize,
}

pub struct Lexer {
    src: Vec<char>,
    pos: usize,
    line: usize,
}

/// 溢出/格式错误统一为 Err(usize 行号)。
pub type LexResult<T> = Result<T, String>;

impl Lexer {
    pub fn new(src: &str) -> Self {
        Lexer { src: src.chars().collect(), pos: 0, line: 1 }
    }

    pub fn tokenize(mut self) -> LexResult<Vec<Spanned>> {
        let mut out = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            if self.pos >= self.src.len() {
                break;
            }
            let line = self.line;
            let c = self.src[self.pos];
            let tok = match c {
                'a'..='z' | 'A'..='Z' | '_' => Tok::Ident(self.read_ident()),
                '0'..='9' => self.read_number()?,
                '"' | '\'' => Tok::Str(self.read_string()?),
                _ => {
                    self.pos += 1;
                    Tok::Sym(c)
                }
            };
            out.push(Spanned { tok, line });
        }
        Ok(out)
    }

    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws_and_comments(&mut self) -> LexResult<()> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    if c == '\n' {
                        self.line += 1;
                    }
                    self.pos += 1;
                }
                Some('/') if self.src.get(self.pos + 1) == Some(&'/') => {
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\n' {
                            self.line += 1;
                            break;
                        }
                    }
                }
                Some('/') if self.src.get(self.pos + 1) == Some(&'*') => {
                    let start_line = self.line;
                    self.pos += 2;
                    loop {
                        match self.peek() {
                            Some('*') if self.src.get(self.pos + 1) == Some(&'/') => {
                                self.pos += 2;
                                break;
                            }
                            Some('\n') => {
                                self.line += 1;
                                self.pos += 1;
                            }
                            Some(_) => self.pos += 1,
                            None => return Err(format!("line {start_line}: unterminated block comment")),
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn read_ident(&mut self) -> String {
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                s.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        s
    }

    fn read_number(&mut self) -> LexResult<Tok> {
        let start = self.pos;
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
                s.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        let _ = start;
        // 0x / 0X 十六进制
        if s.len() > 1 && (s.starts_with("0x") || s.starts_with("0X")) {
            return i64::from_str_radix(&s[2..], 16)
                .map(Tok::Int)
                .map_err(|_| format!("line {}: invalid hex literal {s}", self.line));
        }
        // 前导 0 八进制
        if s.len() > 1 && s.starts_with('0') && !s.contains('.') {
            return i64::from_str_radix(&s[1..], 8)
                .map(Tok::Int)
                .map_err(|_| format!("line {}: invalid octal literal {s}", self.line));
        }
        if s.contains('.') || s.contains('e') || s.contains('E') {
            return s
                .parse::<f64>()
                .map(Tok::Float)
                .map_err(|_| format!("line {}: invalid float literal {s}", self.line));
        }
        s.parse::<i64>()
            .map(Tok::Int)
            .map_err(|_| format!("line {}: integer literal out of range: {s}", self.line))
    }

    fn read_string(&mut self) -> LexResult<String> {
        let quote = self.src[self.pos];
        let start_line = self.line;
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                Some(c) if c == quote => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some('\n') | None => return Err(format!("line {start_line}: unterminated string")),
                Some('\\') => {
                    self.pos += 1;
                    let e = self.peek().ok_or_else(|| format!("line {start_line}: bad escape"))?;
                    self.pos += 1;
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        '\'' => out.push('\''),
                        '0' => out.push('\0'),
                        'a' => out.push('\u{7}'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'v' => out.push('\u{b}'),
                        'x' => {
                            let mut v = 0u32;
                            for _ in 0..2 {
                                match self.peek().and_then(|c| c.to_digit(16)) {
                                    Some(d) => {
                                        v = v * 16 + d;
                                        self.pos += 1;
                                    }
                                    None => break,
                                }
                            }
                            out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
                        }
                        'u' => {
                            let mut v = 0u32;
                            for _ in 0..4 {
                                match self.peek().and_then(|c| c.to_digit(16)) {
                                    Some(d) => {
                                        v = v * 16 + d;
                                        self.pos += 1;
                                    }
                                    None => {
                                        return Err(format!("line {start_line}: bad \\u escape"))
                                    }
                                }
                            }
                            out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
                        }
                        other => return Err(format!("line {start_line}: unknown escape \\{other}")),
                    }
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }
}
