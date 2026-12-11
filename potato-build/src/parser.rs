//! proto3 递归下降语法解析（proto2 / editions / group / required / extend 明确拒绝）。

use crate::ast::*;
use crate::lexer::{Lexer, Spanned, Tok};

pub struct Parser {
    toks: Vec<Spanned>,
    pos: usize,
    file_name: String,
}

pub type PResult<T> = Result<T, String>;

pub fn parse_file(name: &str, src: &str) -> PResult<File> {
    let toks = Lexer::new(src)
        .tokenize()
        .map_err(|e| format!("{name}: {e}"))?;
    let mut p = Parser { toks, pos: 0, file_name: name.to_string() };
    p.file()
}

impl Parser {
    fn err(&self, msg: impl std::fmt::Display) -> String {
        let line = self.toks.get(self.pos).map(|s| s.line).unwrap_or(0);
        format!("{}: line {line}: {msg}", self.file_name)
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|s| &s.tok)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        self.toks.get(self.pos + n).map(|s| &s.tok)
    }

    fn eat_sym(&mut self, c: char) -> PResult<()> {
        match self.peek() {
            Some(Tok::Sym(x)) if *x == c => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(self.err(format!("expected '{c}'"))),
        }
    }

    fn try_eat_sym(&mut self, c: char) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(x)) if *x == c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_ident(&mut self) -> PResult<String> {
        match self.peek() {
            Some(Tok::Ident(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.err("expected identifier")),
        }
    }

    fn eat_str(&mut self) -> PResult<String> {
        match self.peek() {
            Some(Tok::Str(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.err("expected string literal")),
        }
    }

    fn eat_int(&mut self) -> PResult<i64> {
        let neg = self.try_eat_sym('-');
        match self.peek() {
            Some(Tok::Int(v)) => {
                let v = *v;
                self.pos += 1;
                Ok(if neg { -v } else { v })
            }
            Some(Tok::Float(_)) => Err(self.err("expected integer")),
            _ => Err(self.err("expected integer literal")),
        }
    }

    /// 跳过一个完整的 option（`option ... ;` 或 `[...]` 数值/嵌套花括号值）。
    fn skip_option_statement(&mut self) -> PResult<()> {
        self.expect_ident_no_keyword("option")?;
        self.skip_option_value();
        self.eat_sym(';')
    }

    fn expect_ident_no_keyword(&mut self, kw: &str) -> PResult<()> {
        let got = self.eat_ident()?;
        if got != kw {
            Err(self.err(format!("expected '{kw}', got '{got}'")))
        } else {
            Ok(())
        }
    }

    fn skip_option_value(&mut self) {
        // 值形态：ident / 数字 / 字符串 / { 嵌套 } / (自定义) 联合，宽松跳到顶层分号或 } 之外
        let mut depth = 0usize;
        loop {
            match self.peek() {
                None => return,
                Some(Tok::Sym('{')) => {
                    depth += 1;
                    self.pos += 1;
                }
                Some(Tok::Sym('}')) => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        // 文本格式 option 消息结束，仍等分号
                    }
                }
                Some(Tok::Sym(';')) if depth == 0 => return,
                Some(Tok::Sym(',')) | Some(Tok::Sym(']')) if depth == 0 => return,
                _ => {
                    self.pos += 1;
                }
            }
        }
    }

    /// 跳过字段 option 块 `[a = b, c = d]`。
    fn skip_field_options(&mut self) -> PResult<()> {
        if !self.try_eat_sym('[') {
            return Ok(());
        }
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek() {
                Some(Tok::Sym('[')) => {
                    depth += 1;
                    self.pos += 1;
                }
                Some(Tok::Sym(']')) => {
                    depth -= 1;
                    self.pos += 1;
                }
                Some(_) => {
                    self.pos += 1;
                }
                None => return Err(self.err("unterminated field options")),
            }
        }
        Ok(())
    }

    fn file(&mut self) -> PResult<File> {
        let mut file = File {
            package: Vec::new(),
            imports: Vec::new(),
            messages: Vec::new(),
            enums: Vec::new(),
            services: Vec::new(),
        };

        // syntax 声明
        match self.peek() {
            Some(Tok::Ident(s)) if s == "syntax" => {
                self.pos += 1;
                self.eat_sym('=')?;
                let v = self.eat_str()?;
                self.eat_sym(';')?;
                if v != "proto3" {
                    return Err(format!(
                        "{}: only proto3 is supported (got syntax = \"{v}\")",
                        self.file_name
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "{}: missing syntax declaration; add \"syntax = \\\"proto3\\\";\" as the first statement",
                    self.file_name
                ));
            }
        }

        loop {
            match self.peek() {
                None => break,
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(s)) => match s.as_str() {
                    "package" => {
                        self.pos += 1;
                        file.package = self.eat_dotted_ident()?;
                        self.eat_sym(';')?;
                    }
                    "import" => {
                        self.pos += 1;
                        // public/weak 修饰（语义等同：potato-build 全量生成）
                        if let Some(Tok::Ident(m)) = self.peek() {
                            if m == "public" || m == "weak" {
                                self.pos += 1;
                            }
                        }
                        let path = self.eat_str()?;
                        self.eat_sym(';')?;
                        file.imports.push(path);
                    }
                    "option" => {
                        self.skip_option_statement()?;
                    }
                    "message" => {
                        self.pos += 1;
                        let name = self.eat_ident()?;
                        let msg = self.message_body(name)?;
                        file.messages.push(msg);
                    }
                    "enum" => {
                        self.pos += 1;
                        let e = self.enum_def()?;
                        file.enums.push(e);
                    }
                    "service" => {
                        self.pos += 1;
                        let svc = self.service_def()?;
                        file.services.push(svc);
                    }
                    "extend" => Err(self.err("extend is not supported"))?,
                    "syntax" => Err(self.err("duplicate syntax declaration"))?,
                    other => Err(self.err(format!("unexpected top-level keyword '{other}'")))?,
                },
                Some(_) => return Err(self.err("unexpected token at file level")),
            }
        }
        Ok(file)
    }

    fn eat_dotted_ident(&mut self) -> PResult<Vec<String>> {
        let mut parts = vec![self.eat_ident()?];
        while self.try_eat_sym('.') {
            parts.push(self.eat_ident()?);
        }
        Ok(parts)
    }

    /// 引用类型名：可选前导点（绝对）+ 点分段。
    fn eat_type_name(&mut self) -> PResult<String> {
        let mut s = String::new();
        if self.try_eat_sym('.') {
            s.push('.');
        }
        s.push_str(&self.eat_ident()?);
        while self.try_eat_sym('.') {
            s.push('.');
            s.push_str(&self.eat_ident()?);
        }
        Ok(s)
    }

    fn message_body(&mut self, name: String) -> PResult<Message> {
        let mut msg = Message {
            name,
            fields: Vec::new(),
            oneofs: Vec::new(),
            nested_messages: Vec::new(),
            nested_enums: Vec::new(),
            reserved: Reserved::default(),
        };
        self.eat_sym('{')?;
        loop {
            match self.peek() {
                None => return Err(self.err("unexpected EOF inside message")),
                Some(Tok::Sym('}')) => {
                    self.pos += 1;
                    return Ok(msg);
                }
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(s)) => {
                    let kw = s.clone();
                    match kw.as_str() {
                        "message" => {
                            self.pos += 1;
                            let name = self.eat_ident()?;
                            let nested = self.message_body(name)?;
                            msg.nested_messages.push(nested);
                        }
                        "enum" => {
                            self.pos += 1;
                            let e = self.enum_def()?;
                            msg.nested_enums.push(e);
                        }
                        "oneof" => {
                            self.pos += 1;
                            let oneof_name = self.eat_ident()?;
                            let idx = msg.oneofs.len();
                            msg.oneofs.push(OneofDef { name: oneof_name });
                            self.eat_sym('{')?;
                            loop {
                                match self.peek() {
                                    Some(Tok::Sym('}')) => {
                                        self.pos += 1;
                                        break;
                                    }
                                    Some(Tok::Sym(';')) => {
                                        self.pos += 1;
                                    }
                                    Some(Tok::Ident(s)) if s == "option" => {
                                        self.skip_option_statement()?;
                                    }
                                    _ => {
                                        let mut f = self.field_entry(false)?;
                                        f.oneof_index = Some(idx);
                                        msg.fields.push(f);
                                    }
                                }
                            }
                        }
                        "reserved" => {
                            self.pos += 1;
                            self.reserved_items(&mut msg)?;
                        }
                        "extensions" => Err(self.err("extensions is proto2 syntax, not supported"))?,
                        "group" => Err(self.err("group is not supported"))?,
                        "option" => {
                            self.skip_option_statement()?;
                        }
                        _ => {
                            let f = self.field_entry(false)?;
                            msg.fields.push(f);
                        }
                    }
                }
                Some(_) => return Err(self.err("unexpected token inside message")),
            }
        }
    }

    fn reserved_items(&mut self, msg: &mut Message) -> PResult<()> {
        // reserved 2, 15, 9 to 11; reserved "a", "b";
        if matches!(self.peek(), Some(Tok::Str(_))) {
            loop {
                let s = self.eat_str()?;
                msg.reserved.names.push(s);
                if !self.try_eat_sym(',') {
                    break;
                }
            }
        } else {
            loop {
                let lo = self.eat_int()?;
                let hi = if self.try_eat_ident_kw("to") { self.eat_int()? } else { lo };
                if lo < 1 || hi > 536_870_911 || lo > hi {
                    return Err(self.err("invalid reserved range"));
                }
                msg.reserved.numbers.push((lo as u32, hi as u32));
                if !self.try_eat_sym(',') {
                    break;
                }
            }
        }
        self.eat_sym(';')
    }

    fn try_eat_ident_kw(&mut self, kw: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Ident(s)) if s == kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// `stream` 流标记的歧义消解：`stream.X` 形态里 stream 是类型名首段
    /// （吞掉该 token 后返回 false，交由后续 eat_type_name 接管 `.` 链）；
    /// `stream` 后紧跟非 `.`（如 `)`）时才是流标记（吞掉并返回 true）。
    fn try_stream_marker(&mut self) -> bool {
        match (self.peek(), self.peek_at(1)) {
            (Some(Tok::Ident(s)), Some(Tok::Sym('.'))) if s == "stream" => {
                self.pos += 1;
                false
            }
            (Some(Tok::Ident(s)), _) if s == "stream" => {
                self.pos += 1;
                true
            }
            _ => false,
        }
    }

    /// 字段定义（消息体或 oneof 内；oneof 内不允许 repeated/optional）。
    fn field_entry(&mut self, in_oneof: bool) -> PResult<Field> {
        let mut repeated = false;
        let mut explicit_presence = false;

        // 前缀修饰或类型（类型也可能是 ident：map/message/enum 名等）
        match self.peek() {
            Some(Tok::Ident(s)) if s == "repeated" => {
                if in_oneof {
                    return Err(self.err("repeated is not allowed inside oneof"));
                }
                self.pos += 1;
                repeated = true;
            }
            Some(Tok::Ident(s)) if s == "optional" => {
                // optional 后面必是类型；若 optional 是类型名会写 .optional 或被引号包裹，
                // proto3 里 optional 关键字优先
                self.pos += 1;
                explicit_presence = true;
            }
            _ => {}
        }

        let ty = self.field_type()?;
        let name = self.eat_ident()?;
        self.eat_sym('=')?;
        let number = self.eat_int()?;
        self.skip_field_options()?;
        self.eat_sym(';')?;

        if !(1..=536_870_911).contains(&number) || (19_000..=19_999).contains(&number) {
            return Err(self.err(format!("field number {number} out of valid range")));
        }
        if name.starts_with("__") {
            return Err(self.err(format!("field name '{name}' reserved by protobuf")));
        }
        Ok(Field {
            name,
            number: number as u32,
            kind: ty,
            repeated,
            explicit_presence,
            oneof_index: None,
        })
    }

    fn field_type(&mut self) -> PResult<FieldType> {
        if matches!(self.peek(), Some(Tok::Ident(s)) if s == "group") {
            return Err(self.err("group fields are not supported"));
        }
        if matches!(self.peek(), Some(Tok::Ident(s)) if s == "map") && matches!(self.peek_at(1), Some(Tok::Sym('<'))) {
            self.pos += 2;
            let key = self.scalar_prim()?;
            self.eat_sym(',')?;
            let value = self.field_type()?;
            self.eat_sym('>')?;
            // proto3 map key：整数/bool/string；double/float/bytes 非法
            match key {
                Prim::Bytes | Prim::Double | Prim::Float => {
                    return Err(self.err(format!("invalid map key type {key:?}")));
                }
                _ => {}
            }
            return Ok(FieldType::Map { key, value: Box::new(value) });
        }
        // 标量关键字或引用名
        if let Some(Tok::Ident(s)) = self.peek().cloned() {
            if let Some(p) = scalar_by_name(&s) {
                self.pos += 1;
                return Ok(FieldType::Scalar(p));
            }
        }
        let name = self.eat_type_name()?;
        Ok(FieldType::Named(name))
    }

    fn scalar_prim(&mut self) -> PResult<Prim> {
        match self.peek().cloned() {
            Some(Tok::Ident(s)) => match scalar_by_name(&s) {
                Some(p) => {
                    self.pos += 1;
                    Ok(p)
                }
                None => Err(self.err("expected scalar type as map key")),
            },
            _ => Err(self.err("expected scalar type as map key")),
        }
    }

    fn enum_def(&mut self) -> PResult<EnumDef> {
        let name = self.eat_ident()?;
        self.eat_sym('{')?;
        let mut values: Vec<(String, i32)> = Vec::new();
        let mut allow_alias = false;
        loop {
            match self.peek() {
                None => return Err(self.err("unexpected EOF inside enum")),
                Some(Tok::Sym('}')) => {
                    self.pos += 1;
                    break;
                }
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(s)) if s == "option" => {
                    // option allow_alias = true;
                    self.pos += 1;
                    let n = self.eat_ident()?;
                    if n == "allow_alias" {
                        self.eat_sym('=')?;
                        let v = self.eat_ident()?;
                        if v == "true" {
                            allow_alias = true;
                        }
                    } else {
                        self.skip_option_value();
                    }
                    self.eat_sym(';')?;
                }
                Some(Tok::Ident(s)) if s == "reserved" => {
                    // 枚举内 reserved：宽松跳过到分号
                    self.pos += 1;
                    loop {
                        match self.peek() {
                            Some(Tok::Sym(';')) => break,
                            Some(_) => {
                                self.pos += 1;
                            }
                            None => return Err(self.err("unterminated reserved statement")),
                        }
                    }
                    self.pos += 1;
                }
                Some(Tok::Ident(_)) => {
                    let vname = self.eat_ident()?;
                    self.eat_sym('=')?;
                    let neg = self.try_eat_sym('-');
                    let v = match self.peek() {
                        Some(Tok::Int(n)) => {
                            let n = *n;
                            self.pos += 1;
                            if neg { -n } else { n }
                        }
                        _ => return Err(self.err("expected enum value number")),
                    };
                    if v < i32::MIN as i64 || v > i32::MAX as i64 {
                        return Err(self.err("enum value out of i32 range"));
                    }
                    self.skip_field_options()?;
                    self.eat_sym(';')?;
                    values.push((vname, v as i32));
                }
                Some(_) => return Err(self.err("unexpected token inside enum")),
            }
        }
        if values.is_empty() || values[0].1 != 0 {
            return Err(self.err(format!("enum {name}: first value must be zero (proto3)")));
        }
        if !allow_alias {
            let mut seen = std::collections::BTreeSet::new();
            for (_, v) in &values {
                if !seen.insert(*v) {
                    return Err(self.err(format!("enum {name}: duplicate value {v} without allow_alias")));
                }
            }
        }
        Ok(EnumDef { name, values })
    }

    fn service_def(&mut self) -> PResult<Service> {
        let name = self.eat_ident()?;
        self.eat_sym('{')?;
        let mut rpcs = Vec::new();
        loop {
            match self.peek() {
                None => return Err(self.err("unexpected EOF inside service")),
                Some(Tok::Sym('}')) => {
                    self.pos += 1;
                    break;
                }
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(s)) if s == "option" => {
                    self.skip_option_statement()?;
                }
                Some(Tok::Ident(s)) if s == "rpc" => {
                    self.pos += 1;
                    let mname = self.eat_ident()?;
                    self.eat_sym('(')?;
                    let client_stream = self.try_stream_marker();
                    let input = self.eat_type_name()?;
                    self.eat_sym(')')?;
                    self.expect_ident_no_keyword("returns")?;
                    self.eat_sym('(')?;
                    let server_stream = self.try_stream_marker();
                    let output = self.eat_type_name()?;
                    self.eat_sym(')')?;
                    // 函数体：{} 或 ;（内部 option：google.api.http 注解解析，
                    // 其余宽松跳过）
                    let http = if self.try_eat_sym('{') {
                        self.rpc_body_options()?
                    } else {
                        self.eat_sym(';')?;
                        Vec::new()
                    };
                    rpcs.push(Rpc {
                        name: mname,
                        input,
                        output,
                        client_stream,
                        server_stream,
                        http,
                    });
                }
                _ => return Err(self.err("expected 'rpc' inside service")),
            }
        }
        Ok(Service { name, rpcs })
    }

    /// rpc 函数体内的 option 语句：`option (google.api.http) = {...};` 解析
    /// 为 HttpRule 列表（主选择器在前，additional_bindings 依序追加）；
    /// 其余 option 宽松跳过。函数体的 `}` 由本函数消费。
    fn rpc_body_options(&mut self) -> PResult<Vec<HttpRule>> {
        let mut rules = Vec::new();
        loop {
            match self.peek() {
                None => return Err(self.err("unterminated rpc body")),
                Some(Tok::Sym('}')) => {
                    self.pos += 1;
                    return Ok(rules);
                }
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(s)) if s == "option" => {
                    self.pos += 1;
                    let is_http = self.try_eat_http_annotation_name();
                    if is_http {
                        self.eat_sym('=')?;
                        let rule = self.eat_http_rule_aggregate()?;
                        self.eat_sym(';')?;
                        rules.extend(rule);
                    } else {
                        self.skip_option_value();
                        self.eat_sym(';')?;
                    }
                }
                Some(_) => return Err(self.err("unexpected token inside rpc body (only option statements are allowed)")),
            }
        }
    }

    /// 尝试吃掉 option 名 `(google.api.http)`；命中返回 true。其他形态
    /// （普通名 / 其他自定义注解 / `.field` 字段选择形态）光标不动并返回
    /// false；字段选择形态 `.get` 之类由调用方按不支持报错。
    fn try_eat_http_annotation_name(&mut self) -> bool {
        if !matches!(self.peek(), Some(Tok::Sym('('))) {
            return false;
        }
        // `(google.api.http)` 逐 token 前瞻比对
        let expect = ["google", "api", "http"];
        let save = self.pos;
        self.pos += 1; // (
        for (i, seg) in expect.iter().enumerate() {
            if i > 0 && !self.try_eat_sym('.') {
                self.pos = save;
                return false;
            }
            match self.peek() {
                Some(Tok::Ident(s)) if s == seg => self.pos += 1,
                _ => {
                    self.pos = save;
                    return false;
                }
            }
        }
        if self.try_eat_sym(')') {
            true
        } else {
            // `(google.api.http).get = "..." 字段选择形态：明确不支持
            self.pos = save;
            false
        }
    }

    /// 解析 google.api.http 聚合值 `{ get: "..." body: "*" additional_bindings {...} }`
    /// （text format：分隔符 `,` 可选）。返回主规则 + additional_bindings
    /// 依序排列。
    fn eat_http_rule_aggregate(&mut self) -> PResult<Vec<HttpRule>> {
        // 无花括号形态（`option (google.api.http).get = "/x";`）已由
        // try_eat_http_annotation_name 拦在字段选择分支，这里只认聚合体
        if !matches!(self.peek(), Some(Tok::Sym('{'))) {
            return Err(self.err(
                "google.api.http: aggregate value `{ ... }` required (field-selection form `.get = ...` is not supported)",
            ));
        }
        self.eat_sym('{')?;
        let mut rule = HttpRule {
            method: HttpBindingMethod::Get,
            template: String::new(),
            body: None,
        };
        let mut has_selector = false;
        let mut additional: Vec<HttpRule> = Vec::new();
        loop {
            match self.peek() {
                None => return Err(self.err("unterminated google.api.http aggregate")),
                Some(Tok::Sym('}')) => {
                    self.pos += 1;
                    break;
                }
                Some(Tok::Sym(',')) => {
                    self.pos += 1;
                }
                Some(Tok::Sym(';')) => {
                    self.pos += 1;
                }
                Some(Tok::Ident(key)) => {
                    let key = key.clone();
                    self.pos += 1;
                    match key.as_str() {
                        "get" | "post" | "put" | "patch" | "delete" | "custom" => {
                            if has_selector {
                                return Err(self.err(
                                    "google.api.http: multiple top-level selectors in one rule",
                                ));
                            }
                            self.eat_sym(':')?;
                            if key == "custom" {
                                return Err(self.err(
                                    "google.api.http: custom verb is not supported",
                                ));
                            }
                            rule.method = match key.as_str() {
                                "get" => HttpBindingMethod::Get,
                                "post" => HttpBindingMethod::Post,
                                "put" => HttpBindingMethod::Put,
                                "patch" => HttpBindingMethod::Patch,
                                _ => HttpBindingMethod::Delete,
                            };
                            rule.template = self.eat_str()?;
                            has_selector = true;
                        }
                        "body" => {
                            self.eat_sym(':')?;
                            let v = self.eat_str()?;
                            if v.is_empty() {
                                return Err(self.err("google.api.http: empty body value"));
                            }
                            rule.body = Some(v);
                        }
                        "response_body" => {
                            // 响应体字段选择：解析并忽略（响应整体 JSON 下发，
                            // 不做字段裁剪——与 grpc-gateway 默认差异见 design.md）
                            self.eat_sym(':')?;
                            let _ = self.eat_str()?;
                        }
                        "additional_bindings" => {
                            let sub = self.eat_http_rule_aggregate()?;
                            additional.extend(sub);
                        }
                        other => {
                            return Err(self.err(format!(
                                "google.api.http: unknown field '{other}'"
                            )));
                        }
                    }
                }
                Some(_) => {
                    return Err(self.err("unexpected token inside google.api.http aggregate"));
                }
            }
        }
        if !has_selector {
            return Err(self.err(
                "google.api.http: rule requires exactly one selector (get/post/put/patch/delete)",
            ));
        }
        if rule.template.is_empty() || !rule.template.starts_with('/') {
            return Err(self.err(format!(
                "google.api.http: invalid path template {:?} (must start with '/')",
                rule.template
            )));
        }
        let mut out = vec![rule];
        out.extend(additional);
        Ok(out)
    }
}

pub fn scalar_by_name(name: &str) -> Option<Prim> {
    match name {
        "double" => Some(Prim::Double),
        "float" => Some(Prim::Float),
        "int32" => Some(Prim::Int32),
        "int64" => Some(Prim::Int64),
        "uint32" => Some(Prim::UInt32),
        "uint64" => Some(Prim::UInt64),
        "sint32" => Some(Prim::SInt32),
        "sint64" => Some(Prim::SInt64),
        "fixed32" => Some(Prim::Fixed32),
        "fixed64" => Some(Prim::Fixed64),
        "sfixed32" => Some(Prim::SFixed32),
        "sfixed64" => Some(Prim::SFixed64),
        "bool" => Some(Prim::Bool),
        "string" => Some(Prim::Str),
        "bytes" => Some(Prim::Bytes),
        _ => None,
    }
}
