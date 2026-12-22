//! DuckDB expression text: splitting helpers and a recursive-descent parser.
//!
//! One grammar accepts both formats (`a>=1 AND a<=5` and `((a >= 1) AND (a <= 5))`).
//! Any parse failure turns the whole input into [`Expr::Opaque`]. Column references are
//! handed to a binder callback.

use std::ops::Range;

use arrow_schema::{DataType, TimeUnit};

use crate::expr::{BinaryOp, Expr, Literal, SortExpr, UnaryOp};

/// A column reference found in expression text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnRef {
    /// `#N`.
    Ordinal(usize),
    /// An unqualified (possibly quoted) name.
    Name(String),
    /// A qualified name such as `x.main.t.b`: its full text and last segment.
    Qualified { text: String, last: String },
}

/// Maps column references to expressions.
pub(crate) type Bind<'a> = &'a dyn Fn(ColumnRef) -> Expr;

/// A parsed list item (projection, group or aggregate).
pub(crate) struct Item {
    pub expr: Expr,
    /// The engine text with compress/decompress calls replaced by their first argument.
    pub name: String,
    /// `Some(n)` if the item is a bare `#n` after compress/decompress stripping.
    pub ordinal: Option<usize>,
}

/// Parses an expression; any failure yields `Opaque(text)`.
pub(crate) fn parse_expr(text: &str, bind: Bind) -> Expr {
    parse_item(text, bind).expr
}

/// Parses a list item, also returning its output name and whether it is a bare ordinal.
pub(crate) fn parse_item(text: &str, bind: Bind) -> Item {
    let mut p = match Parser::new(text, bind) {
        Ok(p) => p,
        Err(()) => return opaque_item(text),
    };
    match p.parse_all() {
        Ok(expr) => {
            let mut strips = std::mem::take(&mut p.strips);
            strips.sort_by_key(|(call, _)| call.start);
            let name = render(text, 0..text.len(), &strips).trim().to_string();
            let ordinal = name.strip_prefix('#').and_then(parse_digits);
            Item {
                expr,
                name,
                ordinal,
            }
        }
        Err(()) => opaque_item(text),
    }
}

fn opaque_item(text: &str) -> Item {
    Item {
        expr: Expr::Opaque(text.to_string()),
        name: text.to_string(),
        ordinal: None,
    }
}

/// Parses `lhs <cmp> rhs` with `lhs` bound by `left` and `rhs` by `right`. `None` if the
/// text isn't a single top-level comparison.
pub(crate) fn parse_condition(
    text: &str,
    left: Bind,
    right: Bind,
) -> Option<(Expr, BinaryOp, Expr)> {
    let mut p = Parser::new(text, left).ok()?;
    let lhs = p.parse_add().ok()?;
    let op = if let Some(op) = p.eat_cmp() {
        op
    } else if p.eat_kw("IS") {
        let not = p.eat_kw("NOT");
        (p.eat_kw("DISTINCT") && p.eat_kw("FROM")).then_some(())?;
        if not {
            BinaryOp::IsNotDistinctFrom
        } else {
            BinaryOp::IsDistinctFrom
        }
    } else {
        return None;
    };
    p.bind = right;
    let rhs = p.parse_add().ok()?;
    p.at_end().then_some((lhs, op, rhs))
}

/// Splits a trailing `ASC|DESC [NULLS FIRST|LAST]` off a sort item.
/// Returns the expression text, `ascending` and `nulls_first`.
pub(crate) fn split_sort_suffix(text: &str) -> (&str, bool, Option<bool>) {
    let mut rest = text.trim();
    let mut nulls_first = None;
    if let Some(r) = strip_suffix_word(rest, "NULLS FIRST") {
        (rest, nulls_first) = (r, Some(true));
    } else if let Some(r) = strip_suffix_word(rest, "NULLS LAST") {
        (rest, nulls_first) = (r, Some(false));
    }
    let mut ascending = true;
    if let Some(r) = strip_suffix_word(rest, "ASC") {
        rest = r;
    } else if let Some(r) = strip_suffix_word(rest, "DESC") {
        (rest, ascending) = (r, false);
    }
    (rest, ascending, nulls_first)
}

fn strip_suffix_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let cut = text.len().checked_sub(word.len())?;
    let (head, tail) = (text.get(..cut)?, text.get(cut..)?);
    (tail.eq_ignore_ascii_case(word) && head.ends_with(char::is_whitespace))
        .then(|| head.trim_end())
}

/// The name if `text` is only a (possibly qualified or quoted) name.
pub(crate) fn bare_name(text: &str) -> Option<String> {
    let toks = tokenize(text).ok()?;
    if toks.len() % 2 == 0 {
        return None;
    }
    for (i, t) in toks.iter().enumerate() {
        let ok = match &t.tok {
            Tok::Ident(s) => {
                i % 2 == 0
                    && !["NULL", "TRUE", "FALSE"]
                        .iter()
                        .any(|k| s.eq_ignore_ascii_case(k))
            }
            Tok::Quoted(_) => i % 2 == 0,
            Tok::Sym(".") => i % 2 == 1,
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    match &toks[0].tok {
        Tok::Ident(s) | Tok::Quoted(s) if toks.len() == 1 => Some(s.clone()),
        _ => Some(text.trim().to_string()),
    }
}

/// Splits filter text into conjuncts at top-level `AND`. A conjunct fully enclosed in
/// parentheses whose content is itself a conjunction is flattened.
pub(crate) fn split_conjuncts(text: &str) -> Vec<&str> {
    let text = text.trim();
    let parts = split_top_and(text);
    if parts.len() > 1 {
        return parts.into_iter().flat_map(split_conjuncts).collect();
    }
    if let Some(inner) = strip_outer_parens(text)
        && split_top_and(inner).len() > 1
    {
        return split_conjuncts(inner);
    }
    vec![text]
}

/// Quote and nesting state of a left-to-right byte scan.
#[derive(Default)]
struct Nesting {
    quote: Option<u8>,
    /// Depth of `(` only.
    parens: i32,
    /// Depth of `(` and `[` combined.
    depth: i32,
}

impl Nesting {
    /// Consumes `b`. Returns whether `b` is outside quotes and is not a quote, paren or
    /// bracket.
    fn step(&mut self, b: u8) -> bool {
        if let Some(q) = self.quote {
            if b == q {
                self.quote = None;
            }
            return false;
        }
        match b {
            b'\'' | b'"' => self.quote = Some(b),
            b'(' => {
                self.parens += 1;
                self.depth += 1;
            }
            b')' => {
                self.parens -= 1;
                self.depth -= 1;
            }
            b'[' => self.depth += 1,
            b']' => self.depth -= 1,
            _ => return true,
        }
        false
    }

    /// Whether quotes and parentheses are closed.
    fn closed(&self) -> bool {
        self.parens == 0 && self.quote.is_none()
    }
}

/// Byte offsets of top-level (outside quotes and brackets) characters of `text`.
fn top_level(text: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut n = Nesting::default();
    text.bytes()
        .enumerate()
        .filter(move |&(_, b)| n.step(b) && n.depth == 0)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether the keyword `word` occurs in `bytes` at `i` as a whole word.
fn word_at(bytes: &[u8], i: usize, word: &[u8]) -> bool {
    bytes
        .get(i..i + word.len())
        .is_some_and(|w| w.eq_ignore_ascii_case(word))
        && (i == 0 || !is_ident_byte(bytes[i - 1]))
        && bytes.get(i + word.len()).is_none_or(|&b| !is_ident_byte(b))
}

/// Splits at top-level `AND`, except the `AND` of `BETWEEN x AND y`.
fn split_top_and(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut between = false;
    for (i, _) in top_level(text) {
        if word_at(bytes, i, b"BETWEEN") {
            between = true;
        } else if word_at(bytes, i, b"AND") {
            if between {
                between = false;
            } else {
                parts.push(text[start..i].trim());
                start = i + 3;
            }
        }
    }
    parts.push(text[start..].trim());
    parts
}

/// The content of `text` if it is entirely enclosed in one pair of parentheses.
fn strip_outer_parens(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?;
    // The opening parenthesis must close at the very end.
    let mut n = Nesting::default();
    for b in inner.bytes() {
        n.step(b);
        if n.parens < 0 {
            return None;
        }
    }
    n.closed().then_some(inner)
}

/// Whether quotes and parentheses in `text` balance.
fn balanced(text: &str) -> bool {
    let mut n = Nesting::default();
    for b in text.bytes() {
        n.step(b);
    }
    n.closed()
}

/// Rejoins list entries that DuckDB split at newlines, until quotes and parentheses
/// balance. Returns each entry with whether it balanced.
pub(crate) fn rejoin_entries(entries: Vec<String>) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut acc: Option<String> = None;
    for e in entries {
        let joined = match acc.take() {
            Some(mut a) => {
                a.push('\n');
                a.push_str(&e);
                a
            }
            None => e,
        };
        if balanced(&joined) {
            out.push((joined, true));
        } else {
            acc = Some(joined);
        }
    }
    if let Some(a) = acc {
        out.push((a, false));
    }
    out
}

/// Replaces each stripped call in `range` with the rendering of its first argument.
fn render(text: &str, range: Range<usize>, strips: &[(Range<usize>, Range<usize>)]) -> String {
    let mut out = String::new();
    let mut pos = range.start;
    for (call, arg) in strips {
        if call.start >= pos && call.end <= range.end {
            out.push_str(&text[pos..call.start]);
            out.push_str(&render(text, arg.clone(), strips));
            pos = call.end;
        }
    }
    out.push_str(&text[pos..range.end]);
    out
}

fn parse_digits(s: &str) -> Option<usize> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn cast_type(name: &str, params: &[u64]) -> Option<DataType> {
    let t = match (name.to_ascii_uppercase().as_str(), params) {
        ("BOOLEAN", []) => DataType::Boolean,
        ("TINYINT", []) => DataType::Int8,
        ("SMALLINT", []) => DataType::Int16,
        ("INTEGER", []) => DataType::Int32,
        ("BIGINT", []) => DataType::Int64,
        ("UTINYINT", []) => DataType::UInt8,
        ("USMALLINT", []) => DataType::UInt16,
        ("UINTEGER", []) => DataType::UInt32,
        ("UBIGINT", []) => DataType::UInt64,
        ("FLOAT", []) => DataType::Float32,
        ("DOUBLE", []) => DataType::Float64,
        ("VARCHAR", []) => DataType::Utf8,
        ("BLOB", []) => DataType::Binary,
        ("DATE", []) => DataType::Date32,
        ("TIMESTAMP", []) => DataType::Timestamp(TimeUnit::Microsecond, None),
        ("DECIMAL", &[p, s]) => DataType::Decimal128(u8::try_from(p).ok()?, i8::try_from(s).ok()?),
        _ => return None,
    };
    Some(t)
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ordinal(usize),
    Ident(String),
    Quoted(String),
    Number(String),
    Str(String),
    Sym(&'static str),
}

struct Token {
    tok: Tok,
    span: Range<usize>,
}

const SYMBOLS: [&str; 17] = [
    "::", "!=", "<>", "<=", ">=", "(", ")", ",", ".", "=", "<", ">", "+", "-", "*", "/", "%",
];

fn tokenize(text: &str) -> Result<Vec<Token>, ()> {
    let bytes = text.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let start = i;
        let tok = if b.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if b == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            Tok::Ordinal(parse_digits(&text[start + 1..i]).ok_or(())?)
        } else if b == b'\'' || b == b'"' {
            let mut s = String::new();
            i += 1;
            loop {
                let close = text[i..].find(b as char).ok_or(())? + i;
                s.push_str(&text[i..close]);
                i = close + 1;
                if bytes.get(i) == Some(&b) {
                    s.push(b as char);
                    i += 1;
                } else {
                    break;
                }
            }
            if b == b'\'' {
                Tok::Str(s)
            } else {
                Tok::Quoted(s)
            }
        } else if b.is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(bytes.get(i), Some(b'e' | b'E')) {
                let mut j = i + 1;
                if matches!(bytes.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if bytes.get(j).is_some_and(u8::is_ascii_digit) {
                    i = j;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            Tok::Number(text[start..i].to_string())
        } else if b.is_ascii_alphabetic() || b == b'_' {
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            Tok::Ident(text[start..i].to_string())
        } else {
            let sym = SYMBOLS
                .iter()
                .find(|s| text[i..].starts_with(*s))
                .ok_or(())?;
            i += sym.len();
            Tok::Sym(sym)
        };
        toks.push(Token {
            tok,
            span: start..i,
        });
    }
    Ok(toks)
}

type PResult<T> = Result<T, ()>;

struct Parser<'s, 'b> {
    text: &'s str,
    toks: Vec<Token>,
    pos: usize,
    bind: Bind<'b>,
    /// Stripped compress/decompress calls: (call span, first argument span).
    strips: Vec<(Range<usize>, Range<usize>)>,
}

impl<'s, 'b> Parser<'s, 'b> {
    fn new(text: &'s str, bind: Bind<'b>) -> PResult<Self> {
        Ok(Parser {
            text,
            toks: tokenize(text)?,
            pos: 0,
            bind,
            strips: Vec::new(),
        })
    }

    fn parse_all(&mut self) -> PResult<Expr> {
        let e = self.parse_or()?;
        if self.at_end() { Ok(e) } else { Err(()) }
    }

    fn at_end(&self) -> bool {
        self.pos == self.toks.len()
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.tok)
    }

    fn next(&mut self) -> PResult<Tok> {
        let t = self.toks.get(self.pos).ok_or(())?.tok.clone();
        self.pos += 1;
        Ok(t)
    }

    /// Start offset of the next token.
    fn start(&self) -> usize {
        self.toks
            .get(self.pos)
            .map_or(self.text.len(), |t| t.span.start)
    }

    /// End offset of the last consumed token.
    fn end(&self) -> usize {
        self.pos.checked_sub(1).map_or(0, |p| self.toks[p].span.end)
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let hit = self.is_kw(kw);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect_sym(&mut self, sym: &str) -> PResult<()> {
        if self.eat_sym(sym) { Ok(()) } else { Err(()) }
    }

    fn eat_cmp(&mut self) -> Option<BinaryOp> {
        let op = match self.peek()? {
            Tok::Sym("=") => BinaryOp::Eq,
            Tok::Sym("!=" | "<>") => BinaryOp::NotEq,
            Tok::Sym("<") => BinaryOp::Lt,
            Tok::Sym("<=") => BinaryOp::LtEq,
            Tok::Sym(">") => BinaryOp::Gt,
            Tok::Sym(">=") => BinaryOp::GtEq,
            _ => return None,
        };
        self.pos += 1;
        Some(op)
    }

    fn parse_or(&mut self) -> PResult<Expr> {
        let mut e = self.parse_and()?;
        while self.eat_kw("OR") {
            e = binary(BinaryOp::Or, e, self.parse_and()?);
        }
        Ok(e)
    }

    fn parse_and(&mut self) -> PResult<Expr> {
        let mut e = self.parse_not()?;
        while self.eat_kw("AND") {
            e = binary(BinaryOp::And, e, self.parse_not()?);
        }
        Ok(e)
    }

    fn parse_not(&mut self) -> PResult<Expr> {
        if self.eat_kw("NOT") {
            return Ok(unary(UnaryOp::Not, self.parse_not()?));
        }
        self.parse_cmp()
    }

    fn parse_cmp(&mut self) -> PResult<Expr> {
        let e = self.parse_is()?;
        match self.eat_cmp() {
            Some(op) => Ok(binary(op, e, self.parse_is()?)),
            None => Ok(e),
        }
    }

    fn parse_is(&mut self) -> PResult<Expr> {
        let mut e = self.parse_add()?;
        while self.eat_kw("IS") {
            let not = self.eat_kw("NOT");
            if self.eat_kw("NULL") {
                e = unary(
                    if not {
                        UnaryOp::IsNotNull
                    } else {
                        UnaryOp::IsNull
                    },
                    e,
                );
            } else if self.eat_kw("DISTINCT") && self.eat_kw("FROM") {
                let op = if not {
                    BinaryOp::IsNotDistinctFrom
                } else {
                    BinaryOp::IsDistinctFrom
                };
                e = binary(op, e, self.parse_add()?);
            } else {
                return Err(());
            }
        }
        Ok(e)
    }

    fn parse_add(&mut self) -> PResult<Expr> {
        let mut e = self.parse_mul()?;
        loop {
            let op = if self.eat_sym("+") {
                BinaryOp::Plus
            } else if self.eat_sym("-") {
                BinaryOp::Minus
            } else {
                return Ok(e);
            };
            e = binary(op, e, self.parse_mul()?);
        }
    }

    fn parse_mul(&mut self) -> PResult<Expr> {
        let mut e = self.parse_unary()?;
        loop {
            let op = if self.eat_sym("*") {
                BinaryOp::Multiply
            } else if self.eat_sym("/") {
                BinaryOp::Divide
            } else if self.eat_sym("%") {
                BinaryOp::Modulo
            } else {
                return Ok(e);
            };
            e = binary(op, e, self.parse_unary()?);
        }
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        if self.eat_sym("-") {
            return Ok(unary(UnaryOp::Neg, self.parse_unary()?));
        }
        let start = self.start();
        let mut e = self.parse_primary()?;
        while self.eat_sym("::") {
            e = self.finish_cast(e, start)?;
        }
        Ok(e)
    }

    /// Parses a cast target type; an unmappable type makes the cast `Opaque`.
    fn finish_cast(&mut self, expr: Expr, start: usize) -> PResult<Expr> {
        let Tok::Ident(name) = self.next()? else {
            return Err(());
        };
        let mut params = Vec::new();
        if self.eat_sym("(") {
            loop {
                let Tok::Number(n) = self.next()? else {
                    return Err(());
                };
                params.push(n.parse::<u64>().map_err(|_| ())?);
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
        }
        Ok(match cast_type(&name, &params) {
            Some(to) => Expr::Cast {
                expr: Box::new(expr),
                to,
            },
            None => Expr::Opaque(self.text[start..self.end()].to_string()),
        })
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let start = self.start();
        match self.next()? {
            Tok::Ordinal(n) => Ok((self.bind)(ColumnRef::Ordinal(n))),
            Tok::Number(n) => Ok(Expr::Literal(Literal::Number(n))),
            Tok::Str(s) => Ok(Expr::Literal(Literal::Utf8(s))),
            Tok::Sym("(") => {
                let e = self.parse_or()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            Tok::Ident(s) if s.eq_ignore_ascii_case("NULL") => Ok(Expr::Literal(Literal::Null)),
            Tok::Ident(s) if s.eq_ignore_ascii_case("TRUE") => {
                Ok(Expr::Literal(Literal::Boolean(true)))
            }
            Tok::Ident(s) if s.eq_ignore_ascii_case("FALSE") => {
                Ok(Expr::Literal(Literal::Boolean(false)))
            }
            Tok::Ident(s) if s.eq_ignore_ascii_case("CAST") && self.eat_sym("(") => {
                let e = self.parse_or()?;
                if !self.eat_kw("AS") {
                    return Err(());
                }
                let e = self.finish_cast(e, start)?;
                self.expect_sym(")")?;
                // The span now includes the closing parenthesis.
                Ok(match e {
                    Expr::Opaque(_) => Expr::Opaque(self.text[start..self.end()].to_string()),
                    e => e,
                })
            }
            Tok::Ident(s) => {
                if self.eat_sym("(") {
                    self.finish_call(s.to_lowercase(), start)
                } else {
                    self.finish_name(s)
                }
            }
            Tok::Quoted(s) => {
                if self.eat_sym("(") {
                    self.finish_call(s, start)
                } else {
                    self.finish_name(s)
                }
            }
            Tok::Sym(_) => Err(()),
        }
    }

    fn finish_name(&mut self, first: String) -> PResult<Expr> {
        let start = self.toks[self.pos - 1].span.start;
        let mut last = first;
        let mut qualified = false;
        while self.eat_sym(".") {
            match self.next()? {
                Tok::Ident(s) | Tok::Quoted(s) => last = s,
                _ => return Err(()),
            }
            qualified = true;
        }
        if matches!(self.peek(), Some(Tok::Sym("("))) {
            return Err(());
        }
        let r = if qualified {
            ColumnRef::Qualified {
                text: self.text[start..self.end()].to_string(),
                last,
            }
        } else {
            ColumnRef::Name(last)
        };
        Ok((self.bind)(r))
    }

    /// Parses the rest of `name(...)` after the opening parenthesis.
    fn finish_call(&mut self, name: String, start: usize) -> PResult<Expr> {
        let distinct = self.eat_kw("DISTINCT");
        let mut args = Vec::new();
        let mut first_span = None;
        if !self.eat_sym(")") {
            loop {
                let arg_start = self.start();
                args.push(self.parse_or()?);
                first_span.get_or_insert(arg_start..self.end());
                if self.eat_sym(")") {
                    break;
                }
                self.expect_sym(",")?;
            }
        }
        let call_end = self.end();
        if !distinct
            && (name.starts_with("__internal_compress_")
                || name.starts_with("__internal_decompress_"))
            && let Some(span) = first_span
        {
            self.strips.push((start..call_end, span));
            return Ok(args.swap_remove(0));
        }
        let func = Expr::Function {
            name,
            args,
            distinct,
        };
        if !self.eat_kw("OVER") {
            return Ok(func);
        }
        self.expect_sym("(")?;
        let mut partition_by = Vec::new();
        let mut order_by = Vec::new();
        if self.eat_kw("PARTITION") {
            if !self.eat_kw("BY") {
                return Err(());
            }
            loop {
                partition_by.push(self.parse_or()?);
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        if self.eat_kw("ORDER") {
            if !self.eat_kw("BY") {
                return Err(());
            }
            loop {
                order_by.push(self.parse_sort_item()?);
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.expect_sym(")")?;
        Ok(Expr::Window {
            func: Box::new(func),
            partition_by,
            order_by,
        })
    }

    fn parse_sort_item(&mut self) -> PResult<SortExpr> {
        let expr = self.parse_or()?;
        let ascending = !self.eat_kw("DESC");
        if ascending {
            self.eat_kw("ASC");
        }
        let nulls_first = if self.eat_kw("NULLS") {
            if self.eat_kw("FIRST") {
                Some(true)
            } else if self.eat_kw("LAST") {
                Some(false)
            } else {
                return Err(());
            }
        } else {
            None
        };
        Ok(SortExpr {
            expr,
            ascending,
            nulls_first,
        })
    }
}

fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

fn unary(op: UnaryOp, expr: Expr) -> Expr {
    Expr::Unary {
        op,
        expr: Box::new(expr),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str) -> Expr {
        Expr::UnresolvedColumn(name.to_string())
    }

    fn num(n: &str) -> Expr {
        Expr::Literal(Literal::Number(n.to_string()))
    }

    fn bind(r: ColumnRef) -> Expr {
        match r {
            ColumnRef::Ordinal(n) => Expr::Column(n),
            ColumnRef::Name(name) => col(&name),
            ColumnRef::Qualified { text, .. } => col(&text),
        }
    }

    fn func(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function {
            name: name.to_string(),
            args,
            distinct: false,
        }
    }

    fn cast(expr: Expr, to: DataType) -> Expr {
        Expr::Cast {
            expr: Box::new(expr),
            to,
        }
    }

    #[test]
    fn parses_both_formats() {
        use BinaryOp::*;
        let b = binary;
        let cases = [
            // OR < AND < NOT < comparison < + < *.
            (
                "a = 1 OR b = 2 AND NOT c > 3 + 4 * 5",
                b(
                    Or,
                    b(Eq, col("a"), num("1")),
                    b(
                        And,
                        b(Eq, col("b"), num("2")),
                        unary(
                            UnaryOp::Not,
                            b(
                                Gt,
                                col("c"),
                                b(Plus, num("3"), b(Multiply, num("4"), num("5"))),
                            ),
                        ),
                    ),
                ),
            ),
            (
                "((#0 >= 1) AND (#0 <= 5))",
                b(
                    And,
                    b(GtEq, Expr::Column(0), num("1")),
                    b(LtEq, Expr::Column(0), num("5")),
                ),
            ),
            (
                "#0 IS NOT DISTINCT FROM #1",
                b(IsNotDistinctFrom, Expr::Column(0), Expr::Column(1)),
            ),
            ("a IS NOT NULL", unary(UnaryOp::IsNotNull, col("a"))),
            (
                "b != 'it''s'",
                b(NotEq, col("b"), Expr::Literal(Literal::Utf8("it's".into()))),
            ),
            (
                "x.main.t.b <> -1",
                b(NotEq, col("x.main.t.b"), unary(UnaryOp::Neg, num("1"))),
            ),
            (
                "CAST(l_tax AS DECIMAL(15,2))",
                cast(col("l_tax"), DataType::Decimal128(15, 2)),
            ),
            (
                "l_shipdate>'1995-03-15'::DATE",
                b(
                    Gt,
                    col("l_shipdate"),
                    cast(
                        Expr::Literal(Literal::Utf8("1995-03-15".into())),
                        DataType::Date32,
                    ),
                ),
            ),
            (
                "NULL::VARCHAR",
                cast(Expr::Literal(Literal::Null), DataType::Utf8),
            ),
            // Unmappable cast types make only the cast opaque.
            (
                "CAST(a AS HUGEINT) + 1",
                b(Plus, Expr::Opaque("CAST(a AS HUGEINT)".into()), num("1")),
            ),
            ("#[0.0]", Expr::Opaque("#[0.0]".into())),
            (
                "CASE  WHEN (#0 > 1) THEN 1 ELSE 2 END",
                Expr::Opaque("CASE  WHEN (#0 > 1) THEN 1 ELSE 2 END".into()),
            ),
            (
                "\"substring\"(b, 1, 2)",
                func("substring", vec![col("b"), num("1"), num("2")]),
            ),
            ("\"/\"(a, b)", func("/", vec![col("a"), col("b")])),
            (
                "sum(__internal_decompress_integral_bigint(__internal_compress_integral_usmallint(#1, 1), 1))",
                func("sum", vec![Expr::Column(1)]),
            ),
            (
                "ROW_NUMBER() OVER (PARTITION BY b ORDER BY a ASC NULLS LAST, c DESC)",
                Expr::Window {
                    func: Box::new(func("row_number", vec![])),
                    partition_by: vec![col("b")],
                    order_by: vec![
                        SortExpr {
                            expr: col("a"),
                            ascending: true,
                            nulls_first: Some(false),
                        },
                        SortExpr {
                            expr: col("c"),
                            ascending: false,
                            nulls_first: None,
                        },
                    ],
                },
            ),
            (
                "count(DISTINCT x)",
                Expr::Function {
                    name: "count".into(),
                    args: vec![col("x")],
                    distinct: true,
                },
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(parse_expr(text, &bind), expected, "{text}");
        }

        let item = parse_item("sum(__internal_compress_integral_usmallint(#1, 1))", &bind);
        assert_eq!((item.name.as_str(), item.ordinal), ("sum(#1)", None));
        let item = parse_item("__internal_decompress_string(#2)", &bind);
        assert_eq!((item.name.as_str(), item.ordinal), ("#2", Some(2)));

        // The `AND` of `BETWEEN` is not a conjunction.
        assert_eq!(
            split_conjuncts("((a + 1) BETWEEN 2 AND 5)"),
            ["((a + 1) BETWEEN 2 AND 5)"]
        );
        assert_eq!(
            split_conjuncts("x BETWEEN 1 AND 2 AND y > 3"),
            ["x BETWEEN 1 AND 2", "y > 3"]
        );

        // DuckDB 1.5 splits an expression across list entries at newlines.
        let entries = vec![
            "CASE WHEN (#1 > 1) THEN (\"error\"('More than one row.".to_string(),
            "Use \"SET x=false\" to revert.')) ELSE #0 END".to_string(),
            "#2".to_string(),
            "f('unterminated".to_string(),
        ];
        assert_eq!(
            rejoin_entries(entries),
            vec![
                (
                    "CASE WHEN (#1 > 1) THEN (\"error\"('More than one row.\nUse \"SET x=false\" to revert.')) ELSE #0 END".to_string(),
                    true
                ),
                ("#2".to_string(), true),
                ("f('unterminated".to_string(), false),
            ]
        );
    }
}
