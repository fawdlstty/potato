//! GraphQL 语法解析器：多 operation document（query/mutation/subscription，
//! 含 operation name 与变量定义）、选择集、字段、别名、参数（字面量与
//! `$var` 引用）、named fragment、inline fragment、指令。
//! 语法错误带位置返回首个错误。

use std::collections::HashMap;

use lexer::{Lexer, SourcePos, Tok, Token};

use super::lexer;

/// 解析后的值（字面量或变量引用）。
#[derive(Debug, Clone, PartialEq)]
pub enum GqlValue {
    Variable(String),
    Int(i64),
    Float(f64),
    String(String),
    Boolean(bool),
    Null,
    Enum(String),
    List(Vec<GqlValue>),
    Object(Vec<(String, GqlValue)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Query,
    Mutation,
    Subscription,
}

#[derive(Debug, Clone)]
pub struct Directive {
    pub name: String,
    pub args: Vec<(String, GqlValue)>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub struct FieldNode {
    pub alias: Option<String>,
    pub name: String,
    pub args: Vec<(String, GqlValue)>,
    pub directives: Vec<Directive>,
    pub sel: Vec<SelectionNode>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub struct SpreadNode {
    pub name: String,
    pub directives: Vec<Directive>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub struct InlineNode {
    pub cond: Option<String>,
    pub directives: Vec<Directive>,
    pub sel: Vec<SelectionNode>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub enum SelectionNode {
    Field(FieldNode),
    Spread(SpreadNode),
    Inline(InlineNode),
}

#[derive(Debug, Clone)]
pub struct VarDef {
    pub name: String,
    pub default: Option<GqlValue>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub struct Operation {
    pub kind: OpKind,
    pub name: Option<String>,
    pub var_defs: Vec<VarDef>,
    pub sel: Vec<SelectionNode>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone)]
pub struct FragmentDef {
    pub name: String,
    pub cond: Option<String>,
    pub sel: Vec<SelectionNode>,
    pub pos: SourcePos,
}

#[derive(Debug, Clone, Default)]
pub struct Document {
    pub ops: Vec<Operation>,
    pub fragments: HashMap<String, FragmentDef>,
}

/// 解析错误（message 带位置）。
#[derive(Debug)]
pub struct ParseError {
    pub message: String,
    pub pos: SourcePos,
}

impl ParseError {
    fn new(message: impl Into<String>, pos: SourcePos) -> Self {
        Self {
            message: message.into(),
            pos,
        }
    }
}

pub fn parse_document(src: &str) -> Result<Document, ParseError> {
    Parser::new(src).parse()
}

/// 嵌套深度上限（选择集 / 值 / 类型声明）：恶意深嵌套查询在解析期拒绝，
/// 防递归栈溢出打穿线程栈（进程级 abort 不可捕获）。
const MAX_DEPTH: usize = 100;

struct Parser<'a> {
    lexer: Lexer<'a>,
    cur: Option<Token>,
    /// 首个 token 的词法错误（此前 `.ok()` 吞掉，误报为「无 operation」）。
    first_err: Option<ParseError>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        let mut lexer = Lexer::new(src);
        let (cur, first_err) = match lexer.next_token() {
            Ok(t) => (t, None),
            Err(e) => (None, Some(ParseError::new(e.message, e.pos))),
        };
        Self {
            lexer,
            cur,
            first_err,
            depth: 0,
        }
    }

    fn advance(&mut self) -> Result<(), ParseError> {
        self.cur = self
            .lexer
            .next_token()
            .map_err(|e| ParseError::new(e.message, e.pos))?;
        Ok(())
    }

    fn enter(&mut self, pos: SourcePos) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ParseError::new(
                format!("query nesting too deep (limit {MAX_DEPTH})"),
                pos,
            ));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn pos(&self) -> SourcePos {
        self.cur
            .as_ref()
            .map(|t| t.pos)
            .unwrap_or(SourcePos { line: 0, column: 0 })
    }

    fn at_punct(&self, c: char) -> bool {
        matches!(&self.cur, Some(Token { tok: Tok::Punct(p), .. }) if *p == c)
    }

    fn at_name(&self, name: &str) -> bool {
        matches!(&self.cur, Some(Token { tok: Tok::Name(n), .. }) if n == name)
    }

    fn eat_punct(&mut self, c: char) -> Result<bool, ParseError> {
        if self.at_punct(c) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_punct(&mut self, c: char) -> Result<(), ParseError> {
        if self.eat_punct(c)? {
            Ok(())
        } else {
            Err(ParseError::new(format!("expected `{c}`"), self.pos()))
        }
    }

    fn expect_name(&mut self, what: &str) -> Result<String, ParseError> {
        match self.cur.take() {
            Some(Token { tok: Tok::Name(n), .. }) => {
                self.advance()?;
                Ok(n)
            }
            other => {
                self.cur = other;
                Err(ParseError::new(format!("expected {what}"), self.pos()))
            }
        }
    }

    fn parse(&mut self) -> Result<Document, ParseError> {
        if let Some(e) = self.first_err.take() {
            return Err(e);
        }
        let mut doc = Document::default();
        while self.cur.is_some() {
            let pos = self.pos();
            match &self.cur {
                Some(Token { tok: Tok::Name(n), .. }) => match n.as_str() {
                    "query" | "mutation" | "subscription" => {
                        let kind = match n.as_str() {
                            "query" => OpKind::Query,
                            "mutation" => OpKind::Mutation,
                            _ => OpKind::Subscription,
                        };
                        self.advance()?;
                        doc.ops.push(self.parse_operation_tail(kind, pos)?);
                    }
                    "fragment" => {
                        self.advance()?;
                        let name = self.expect_name("fragment name")?;
                        if !self.at_name("on") {
                            return Err(ParseError::new("expected `on` in fragment", self.pos()));
                        }
                        self.advance()?;
                        let cond = self.expect_name("type condition")?;
                        let sel = self.parse_selection_set()?;
                        if doc.fragments.insert(
                            name.clone(),
                            FragmentDef {
                                name,
                                cond: Some(cond),
                                sel,
                                pos,
                            },
                        )
                        .is_some()
                        {
                            return Err(ParseError::new("duplicate fragment definition", pos));
                        }
                    }
                    _ => return Err(ParseError::new("unexpected name in document", pos)),
                },
                Some(Token { tok: Tok::Punct('{'), .. }) => {
                    doc.ops.push(self.parse_operation_tail(OpKind::Query, pos)?);
                }
                _ => return Err(ParseError::new("unexpected token in document", pos)),
            }
        }
        Ok(doc)
    }

    fn parse_operation_tail(&mut self, kind: OpKind, pos: SourcePos) -> Result<Operation, ParseError> {
        // 匿名 query（紧跟选择集）
        if self.at_punct('{') {
            let sel = self.parse_selection_set()?;
            return Ok(Operation {
                kind,
                name: None,
                var_defs: Vec::new(),
                sel,
                pos,
            });
        }
        // operation 简写语法只允许匿名 query
        let name = if matches!(self.cur, Some(Token { tok: Tok::Name(_), .. })) {
            Some(self.expect_name("operation name")?)
        } else if kind != OpKind::Query {
            return Err(ParseError::new("expected operation name", self.pos()));
        } else {
            None
        };
        // 变量定义（规范：变量名必须唯一，重名此前静默共存）
        let mut var_defs = Vec::new();
        if self.eat_punct('(')? {
            let mut seen = std::collections::HashSet::new();
            while !self.at_punct(')') {
                let def = self.parse_var_def()?;
                if !seen.insert(def.name.clone()) {
                    return Err(ParseError::new(
                        format!("duplicate variable definition `${}`", def.name),
                        def.pos,
                    ));
                }
                var_defs.push(def);
            }
            self.expect_punct(')')?;
        }
        // operation 级指令（解析后忽略：无自定义指令执行语义）
        let _ = self.parse_directives()?;
        let sel = self.parse_selection_set()?;
        Ok(Operation {
            kind,
            name,
            var_defs,
            sel,
            pos,
        })
    }

    fn parse_var_def(&mut self) -> Result<VarDef, ParseError> {
        let pos = self.pos();
        self.expect_punct('$')?;
        let name = self.expect_name("variable name")?;
        self.expect_punct(':')?;
        // 类型声明：Name / [Name] / Name! 等（动态参数模型下仅解析不校验）
        self.skip_type()?;
        let default = if self.eat_punct('=')? {
            Some(self.parse_value(true)?)
        } else {
            None
        };
        let _ = self.parse_directives()?;
        Ok(VarDef { name, default, pos })
    }

    /// 跳过类型声明 token 序列：`Name`、`[Type]`、`!`、嵌套。
    fn skip_type(&mut self) -> Result<(), ParseError> {
        let pos = self.pos();
        self.enter(pos)?;
        let r = self.skip_type_inner();
        self.leave();
        r
    }

    fn skip_type_inner(&mut self) -> Result<(), ParseError> {
        if self.eat_punct('[')? {
            self.skip_type()?;
            self.expect_punct(']')?;
        } else {
            self.expect_name("type name")?;
        }
        let _ = self.eat_punct('!')?;
        Ok(())
    }

    fn parse_selection_set(&mut self) -> Result<Vec<SelectionNode>, ParseError> {
        let pos = self.pos();
        self.enter(pos)?;
        let r = self.parse_selection_set_inner();
        self.leave();
        r
    }

    fn parse_selection_set_inner(&mut self) -> Result<Vec<SelectionNode>, ParseError> {
        self.expect_punct('{')?;
        let mut sel = Vec::new();
        while !self.at_punct('}') {
            if self.cur.is_none() {
                return Err(ParseError::new("unterminated selection set", self.pos()));
            }
            sel.push(self.parse_selection()?);
        }
        self.expect_punct('}')?;
        Ok(sel)
    }

    fn parse_selection(&mut self) -> Result<SelectionNode, ParseError> {
        match self.cur.as_ref().map(|t| &t.tok) {
            Some(Tok::Punct('.')) => {
                // 展开片段：... Name | ... on Type
                let pos = self.pos();
                self.advance()?;
                if self.at_name("on") {
                    self.advance()?;
                    let cond = self.expect_name("type condition")?;
                    let directives = self.parse_directives()?;
                    let sel = self.parse_selection_set()?;
                    Ok(SelectionNode::Inline(InlineNode {
                        cond: Some(cond),
                        directives,
                        sel,
                        pos,
                    }))
                } else {
                    let name = self.expect_name("fragment name")?;
                    let directives = self.parse_directives()?;
                    Ok(SelectionNode::Spread(SpreadNode {
                        name,
                        directives,
                        pos,
                    }))
                }
            }
            Some(Tok::Name(_)) => {
                let pos = self.pos();
                let first = self.expect_name("field name")?;
                // alias 形态 `alias: field`：别名吃掉后还需读真字段名
                let (alias, name) = if self.at_punct(':') {
                    self.advance()?;
                    let real = self.expect_name("field name")?;
                    (Some(first), real)
                } else {
                    (None, first)
                };
                let mut args = Vec::new();
                if self.eat_punct('(')? {
                    // 规范：字段参数名必须唯一（此前重名静默 last-win）
                    let mut seen = std::collections::HashSet::new();
                    while !self.at_punct(')') {
                        let key = self.expect_name("argument name")?;
                        self.expect_punct(':')?;
                        let value = self.parse_value(false)?;
                        if !seen.insert(key.clone()) {
                            return Err(ParseError::new(
                                format!("duplicate argument `{key}`"),
                                pos,
                            ));
                        }
                        args.push((key, value));
                    }
                    self.expect_punct(')')?;
                }
                let directives = self.parse_directives()?;
                let sel = if self.at_punct('{') {
                    self.parse_selection_set()?
                } else {
                    Vec::new()
                };
                Ok(SelectionNode::Field(FieldNode {
                    alias,
                    name,
                    args,
                    directives,
                    sel,
                    pos,
                }))
            }
            _ => Err(ParseError::new("expected selection", self.pos())),
        }
    }

    fn parse_directives(&mut self) -> Result<Vec<Directive>, ParseError> {
        let mut out = Vec::new();
        while self.at_punct('@') {
            let pos = self.pos();
            self.advance()?;
            let name = self.expect_name("directive name")?;
            let mut args = Vec::new();
            if self.eat_punct('(')? {
                let mut seen = std::collections::HashSet::new();
                while !self.at_punct(')') {
                    let key = self.expect_name("argument name")?;
                    self.expect_punct(':')?;
                    let value = self.parse_value(false)?;
                    if !seen.insert(key.clone()) {
                        return Err(ParseError::new(
                            format!("duplicate argument `{key}`"),
                            pos,
                        ));
                    }
                    args.push((key, value));
                }
                self.expect_punct(')')?;
            }
            out.push(Directive { name, args, pos });
        }
        Ok(out)
    }

    fn parse_value(&mut self, const_only: bool) -> Result<GqlValue, ParseError> {
        let pos = self.pos();
        match self.cur.as_ref().map(|t| &t.tok) {
            Some(Tok::Punct('$')) => {
                if const_only {
                    return Err(ParseError::new("variable not allowed here", pos));
                }
                self.advance()?;
                let name = self.expect_name("variable name")?;
                Ok(GqlValue::Variable(name))
            }
            Some(Tok::Int(_)) => {
                let v = match self.cur.take() {
                    Some(Token { tok: Tok::Int(v), .. }) => v,
                    _ => unreachable!("matched Int"),
                };
                self.advance()?;
                Ok(GqlValue::Int(v))
            }
            Some(Tok::Float(_)) => {
                let v = match self.cur.take() {
                    Some(Token { tok: Tok::Float(v), .. }) => v,
                    _ => unreachable!("matched Float"),
                };
                self.advance()?;
                Ok(GqlValue::Float(v))
            }
            Some(Tok::Str(_)) => {
                let v = match self.cur.take() {
                    Some(Token { tok: Tok::Str(v), .. }) => v,
                    _ => unreachable!("matched Str"),
                };
                self.advance()?;
                Ok(GqlValue::String(v))
            }
            Some(Tok::Name(_)) => {
                let n = match self.cur.take() {
                    Some(Token { tok: Tok::Name(n), .. }) => n,
                    _ => unreachable!("matched Name"),
                };
                self.advance()?;
                match n.as_str() {
                    "true" => Ok(GqlValue::Boolean(true)),
                    "false" => Ok(GqlValue::Boolean(false)),
                    "null" => Ok(GqlValue::Null),
                    _ => Ok(GqlValue::Enum(n)),
                }
            }
            Some(Tok::Punct('[')) => {
                self.advance()?;
                self.enter(pos)?;
                let r = self.parse_value_list(const_only);
                self.leave();
                r
            }
            Some(Tok::Punct('{')) => {
                self.advance()?;
                self.enter(pos)?;
                let r = self.parse_value_object(const_only);
                self.leave();
                r
            }
            _ => Err(ParseError::new("expected value", pos)),
        }
    }

    fn parse_value_list(&mut self, const_only: bool) -> Result<GqlValue, ParseError> {
        let mut items = Vec::new();
        while !self.at_punct(']') {
            if self.cur.is_none() {
                return Err(ParseError::new("unterminated list value", self.pos()));
            }
            items.push(self.parse_value(const_only)?);
        }
        self.expect_punct(']')?;
        Ok(GqlValue::List(items))
    }

    fn parse_value_object(&mut self, const_only: bool) -> Result<GqlValue, ParseError> {
        let mut fields = Vec::new();
        // 规范：对象值字段名必须唯一（此前重名静默 last-win）
        let mut seen = std::collections::HashSet::new();
        while !self.at_punct('}') {
            if self.cur.is_none() {
                return Err(ParseError::new("unterminated object value", self.pos()));
            }
            let key = self.expect_name("object field name")?;
            self.expect_punct(':')?;
            let value = self.parse_value(const_only)?;
            if !seen.insert(key.clone()) {
                return Err(ParseError::new(
                    format!("duplicate object field `{key}`"),
                    self.pos(),
                ));
            }
            fields.push((key, value));
        }
        self.expect_punct('}')?;
        Ok(GqlValue::Object(fields))
    }
}

impl GqlValue {
    /// 变量展开后的 serde_json 值形态。
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            GqlValue::Variable(_) => serde_json::Value::Null,
            GqlValue::Int(v) => serde_json::Value::from(*v),
            GqlValue::Float(v) => serde_json::Value::from(*v),
            GqlValue::String(v) => serde_json::Value::from(v.as_str()),
            GqlValue::Boolean(v) => serde_json::Value::from(*v),
            GqlValue::Null => serde_json::Value::Null,
            GqlValue::Enum(v) => serde_json::Value::from(v.as_str()),
            GqlValue::List(items) => {
                serde_json::Value::Array(items.iter().map(GqlValue::to_json).collect())
            }
            GqlValue::Object(fields) => {
                let mut map = serde_json::Map::new();
                for (k, v) in fields {
                    map.insert(k.clone(), v.to_json());
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_document() {
        let doc = parse_document(
            "query Q($id: Int = 1, $show: Boolean!) {\n  user(id: $id) {\n    ...u\n    ... on User @skip(if: $show) { email }\n  }\n}\nfragment u on User { id, name }",
        )
        .expect("parse ok");
        assert_eq!(doc.ops.len(), 1);
        let op = &doc.ops[0];
        assert_eq!(op.kind, OpKind::Query);
        assert_eq!(op.name.as_deref(), Some("Q"));
        assert_eq!(op.var_defs.len(), 2);
        assert_eq!(doc.fragments.len(), 1);
        let frag = &doc.fragments["u"];
        assert_eq!(frag.cond.as_deref(), Some("User"));
    }

    #[test]
    fn anonymous_and_alias() {
        let doc = parse_document("{ a: user(id: 2) { id } }").expect("parse ok");
        let op = &doc.ops[0];
        assert_eq!(op.name, None);
        match &op.sel[0] {
            SelectionNode::Field(f) => {
                assert_eq!(f.alias.as_deref(), Some("a"));
                assert_eq!(f.name, "user");
                assert_eq!(f.args[0].0, "id");
            }
            _ => panic!("expected field"),
        }
    }

    #[test]
    fn syntax_error_has_position() {
        let err = parse_document("{ a: }").expect_err("should fail");
        assert!(err.message.contains("expected"));
        assert!(err.pos.line >= 1);
    }

    #[test]
    fn block_and_object_args() {
        let doc = parse_document("{ m(input: {a: 1, b: [true, null, \"x\"]}) { ok } }")
            .expect("parse ok");
        match &doc.ops[0].sel[0] {
            SelectionNode::Field(f) => match &f.args[0].1 {
                GqlValue::Object(fields) => assert_eq!(fields.len(), 2),
                _ => panic!("expected object arg"),
            },
            _ => panic!("expected field"),
        }
    }
}
