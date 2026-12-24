use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike};

use crate::error::{CoreError, Result};
use crate::model::{CellValue, ColType, ColumnOptions, validate_and_normalize_url};

/// Maximum expression length in bytes to prevent pathological inputs.
pub const MAX_DEFAULT_FORMULA_LEN: usize = 2048;

/// Maximum recursive parser/evaluator nesting depth.
const MAX_NESTING_DEPTH: usize = 64;

/// Returns `true` if `col_type` is allowed to configure `ColumnOptions::default_formula`.
///
/// Virtual/read-only columns (`Formula`, `CreatedAt`, `UpdatedAt`), `Attachment`, and
/// `Reference` are explicitly disallowed.
pub fn supports_default_formula(col_type: ColType) -> bool {
    matches!(
        col_type,
        ColType::Date
            | ColType::Text
            | ColType::Url
            | ColType::Number
            | ColType::Integer
            | ColType::Boolean
            | ColType::SingleSelect
            | ColType::MultiSelect
    )
}

/// Time context for evaluating default-value formulas in local timezone.
///
/// Supports dependency injection for deterministic unit tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultFormulaContext {
    pub local_now: NaiveDateTime,
}

impl DefaultFormulaContext {
    /// Capture current local date & time (`chrono::Local::now()` on native,
    /// `js_sys::Date` local components on `wasm32`).
    pub fn now() -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self {
                local_now: chrono::Local::now().naive_local(),
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let d = js_sys::Date::new_0();
            let year = d.get_full_year() as i32;
            let month = d.get_month() + 1;
            let day = d.get_date();
            let hour = d.get_hours();
            let min = d.get_minutes();
            let sec = d.get_seconds();
            let date = NaiveDate::from_ymd_opt(year, month, day)
                .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).expect("unix epoch"));
            let dt = date
                .and_hms_opt(hour, min, sec)
                .unwrap_or_else(|| date.and_hms_opt(0, 0, 0).expect("midnight"));
            Self { local_now: dt }
        }
    }

    pub fn from_local_datetime(local_now: NaiveDateTime) -> Self {
        Self { local_now }
    }

    pub fn from_local_date(date: NaiveDate) -> Self {
        Self {
            local_now: date.and_hms_opt(0, 0, 0).expect("midnight"),
        }
    }

    pub fn today(&self) -> NaiveDate {
        self.local_now.date()
    }
}

/// Validate a `default_formula` expression against `col_type` and `options`,
/// returning the evaluated preview [`CellValue`] when valid.
pub fn validate_default_formula(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    expr: &str,
) -> Result<CellValue> {
    evaluate_default_formula_with_context(
        column_name,
        col_type,
        options,
        expr,
        DefaultFormulaContext::now(),
    )
}

/// Evaluate a `default_formula` expression using the current local clock and
/// coerce the result into a typed [`CellValue`] for `col_type`.
pub fn evaluate_default_formula(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    expr: &str,
) -> Result<CellValue> {
    evaluate_default_formula_with_context(
        column_name,
        col_type,
        options,
        expr,
        DefaultFormulaContext::now(),
    )
}

/// Evaluate a `default_formula` expression using an explicit [`DefaultFormulaContext`].
pub fn evaluate_default_formula_with_context(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    expr: &str,
    ctx: DefaultFormulaContext,
) -> Result<CellValue> {
    if !supports_default_formula(col_type) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "column type supporting default_formula".to_string(),
            detail: format!(
                "`default_formula` is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        });
    }

    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "non-empty default formula".to_string(),
            detail: "default formula cannot be empty".to_string(),
        });
    }
    if trimmed.len() > MAX_DEFAULT_FORMULA_LEN {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: format!("formula length <= {MAX_DEFAULT_FORMULA_LEN} bytes"),
            detail: format!("default formula is too long ({} bytes)", trimmed.len()),
        });
    }

    let tokens = tokenize(trimmed).map_err(|msg| formula_err(column_name, msg))?;
    let mut parser = Parser::new(&tokens);
    let ast = parser.parse_expr().map_err(|msg| formula_err(column_name, msg))?;
    if !parser.is_at_end() {
        return Err(formula_err(
            column_name,
            format!("unexpected token `{}`", parser.peek_display()),
        ));
    }

    let val = eval_expr(&ast, ctx, 0).map_err(|msg| formula_err(column_name, msg))?;
    coerce_eval_value_for_column(column_name, col_type, options, val)
}

fn formula_err(column_name: &str, detail: String) -> CoreError {
    CoreError::InvalidValue {
        column: column_name.to_string(),
        expected: "valid default formula".to_string(),
        detail,
    }
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    String(String),
    Ident(String),
    Bool(bool),
    Null,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    OrOr,
    Bang,
    Question,
    Colon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
}

impl Token {
    fn display_short(&self) -> String {
        match self {
            Token::Number(n) => n.to_string(),
            Token::String(s) => format!("\"{s}\""),
            Token::Ident(s) => s.clone(),
            Token::Bool(b) => b.to_string(),
            Token::Null => "null".to_string(),
            Token::Plus => "+".to_string(),
            Token::Minus => "-".to_string(),
            Token::Star => "*".to_string(),
            Token::Slash => "/".to_string(),
            Token::Percent => "%".to_string(),
            Token::EqEq => "==".to_string(),
            Token::NotEq => "!=".to_string(),
            Token::Lt => "<".to_string(),
            Token::LtEq => "<=".to_string(),
            Token::Gt => ">".to_string(),
            Token::GtEq => ">=".to_string(),
            Token::AndAnd => "&&".to_string(),
            Token::OrOr => "||".to_string(),
            Token::Bang => "!".to_string(),
            Token::Question => "?".to_string(),
            Token::Colon => ":".to_string(),
            Token::LParen => "(".to_string(),
            Token::RParen => ")".to_string(),
            Token::LBracket => "[".to_string(),
            Token::RBracket => "]".to_string(),
            Token::Comma => ",".to_string(),
            Token::Dot => ".".to_string(),
        }
    }
}

fn tokenize(input: &str) -> std::result::Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // String literal ('...' or "...")
        if ch == '\'' || ch == '"' {
            let quote = ch;
            i += 1;
            let mut buf = String::new();
            let mut closed = false;
            while i < len {
                let c = chars[i];
                if c == '\\' {
                    i += 1;
                    if i >= len {
                        return Err("unterminated escape sequence in string literal".to_string());
                    }
                    match chars[i] {
                        '\\' => buf.push('\\'),
                        '\'' => buf.push('\''),
                        '"' => buf.push('"'),
                        'n' => buf.push('\n'),
                        'r' => buf.push('\r'),
                        't' => buf.push('\t'),
                        other => buf.push(other),
                    }
                    i += 1;
                } else if c == quote {
                    closed = true;
                    i += 1;
                    break;
                } else {
                    buf.push(c);
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated string literal".to_string());
            }
            tokens.push(Token::String(buf));
            continue;
        }

        // Number literal
        if ch.is_ascii_digit() {
            let start = i;
            let mut has_dot = false;
            while i < len {
                let c = chars[i];
                if c.is_ascii_digit() {
                    i += 1;
                } else if c == '.' && !has_dot && i + 1 < len && chars[i + 1].is_ascii_digit() {
                    has_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            let raw: String = chars[start..i].iter().collect();
            let val = raw
                .parse::<f64>()
                .map_err(|_| format!("invalid number literal `{raw}`"))?;
            if !val.is_finite() {
                return Err(format!("non-finite number literal `{raw}`"));
            }
            tokens.push(Token::Number(val));
            continue;
        }

        // Identifier or keyword
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            match ident.as_str() {
                "true" => tokens.push(Token::Bool(true)),
                "false" => tokens.push(Token::Bool(false)),
                "null" => tokens.push(Token::Null),
                _ => tokens.push(Token::Ident(ident)),
            }
            continue;
        }

        // Multi-character operators
        if i + 1 < len {
            let two = (ch, chars[i + 1]);
            match two {
                ('=', '=') => {
                    // Also allow === by consuming a third '='
                    if i + 2 < len && chars[i + 2] == '=' {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    tokens.push(Token::EqEq);
                    continue;
                }
                ('!', '=') => {
                    if i + 2 < len && chars[i + 2] == '=' {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    tokens.push(Token::NotEq);
                    continue;
                }
                ('<', '=') => {
                    tokens.push(Token::LtEq);
                    i += 2;
                    continue;
                }
                ('>', '=') => {
                    tokens.push(Token::GtEq);
                    i += 2;
                    continue;
                }
                ('&', '&') => {
                    tokens.push(Token::AndAnd);
                    i += 2;
                    continue;
                }
                ('|', '|') => {
                    tokens.push(Token::OrOr);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        // Single-character operators and punctuation
        let tok = match ch {
            '+' => Token::Plus,
            '-' => Token::Minus,
            '*' => Token::Star,
            '/' => Token::Slash,
            '%' => Token::Percent,
            '<' => Token::Lt,
            '>' => Token::Gt,
            '!' => Token::Bang,
            '?' => Token::Question,
            ':' => Token::Colon,
            '(' => Token::LParen,
            ')' => Token::RParen,
            '[' => Token::LBracket,
            ']' => Token::RBracket,
            ',' => Token::Comma,
            '.' => Token::Dot,
            other => return Err(format!("unexpected character `{other}`")),
        };
        tokens.push(tok);
        i += 1;
    }

    Ok(tokens)
}

// ---------------------------------------------------------------------------
// AST & Recursive Descent Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Expr {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Expr>),
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
}

#[derive(Debug, Clone, Copy)]
enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy)]
enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
        }
    }

    fn is_at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_display(&self) -> String {
        self.peek()
            .map(Token::display_short)
            .unwrap_or_else(|| "end of expression".to_string())
    }

    fn advance(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos);
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn enter(&mut self) -> std::result::Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err("expression nesting depth exceeded".to_string());
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_expr(&mut self) -> std::result::Result<Expr, String> {
        self.enter()?;
        let res = self.parse_ternary();
        self.leave();
        res
    }

    fn parse_ternary(&mut self) -> std::result::Result<Expr, String> {
        let cond = self.parse_or()?;
        if matches!(self.peek(), Some(Token::Question)) {
            self.advance();
            let then_branch = self.parse_expr()?;
            if !matches!(self.peek(), Some(Token::Colon)) {
                return Err(format!(
                    "expected `:` in ternary expression, found `{}`",
                    self.peek_display()
                ));
            }
            self.advance();
            let else_branch = self.parse_expr()?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_branch: Box::new(then_branch),
                else_branch: Box::new(else_branch),
            })
        } else {
            Ok(cond)
        }
    }

    fn parse_or(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Token::OrOr)) {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_equality()?;
        while matches!(self.peek(), Some(Token::AndAnd)) {
            self.advance();
            let right = self.parse_equality()?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_comparison()?;
        while let Some(op) = match self.peek() {
            Some(Token::EqEq) => Some(BinaryOp::Eq),
            Some(Token::NotEq) => Some(BinaryOp::NotEq),
            _ => None,
        } {
            self.advance();
            let right = self.parse_comparison()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_additive()?;
        while let Some(op) = match self.peek() {
            Some(Token::Lt) => Some(BinaryOp::Lt),
            Some(Token::LtEq) => Some(BinaryOp::LtEq),
            Some(Token::Gt) => Some(BinaryOp::Gt),
            Some(Token::GtEq) => Some(BinaryOp::GtEq),
            _ => None,
        } {
            self.advance();
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_multiplicative()?;
        while let Some(op) = match self.peek() {
            Some(Token::Plus) => Some(BinaryOp::Add),
            Some(Token::Minus) => Some(BinaryOp::Sub),
            _ => None,
        } {
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> std::result::Result<Expr, String> {
        let mut left = self.parse_unary()?;
        while let Some(op) = match self.peek() {
            Some(Token::Star) => Some(BinaryOp::Mul),
            Some(Token::Slash) => Some(BinaryOp::Div),
            Some(Token::Percent) => Some(BinaryOp::Rem),
            _ => None,
        } {
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> std::result::Result<Expr, String> {
        match self.peek() {
            Some(Token::Minus) => {
                self.advance();
                self.enter()?;
                let operand = self.parse_unary();
                self.leave();
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand?),
                })
            }
            Some(Token::Bang) => {
                self.advance();
                self.enter()?;
                let operand = self.parse_unary();
                self.leave();
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(operand?),
                })
            }
            Some(Token::Plus) => {
                self.advance();
                self.enter()?;
                let operand = self.parse_unary();
                self.leave();
                operand
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> std::result::Result<Expr, String> {
        match self.advance().cloned() {
            Some(Token::Null) => Ok(Expr::Null),
            Some(Token::Bool(b)) => Ok(Expr::Bool(b)),
            Some(Token::Number(n)) => Ok(Expr::Number(n)),
            Some(Token::String(s)) => Ok(Expr::String(s)),
            Some(Token::LParen) => {
                let inner = self.parse_expr()?;
                if !matches!(self.peek(), Some(Token::RParen)) {
                    return Err(format!(
                        "expected `)`, found `{}`",
                        self.peek_display()
                    ));
                }
                self.advance();
                Ok(inner)
            }
            Some(Token::LBracket) => {
                let mut items = Vec::new();
                if !matches!(self.peek(), Some(Token::RBracket)) {
                    loop {
                        items.push(self.parse_expr()?);
                        if matches!(self.peek(), Some(Token::Comma)) {
                            self.advance();
                            if matches!(self.peek(), Some(Token::RBracket)) {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                if !matches!(self.peek(), Some(Token::RBracket)) {
                    return Err(format!(
                        "expected `]`, found `{}`",
                        self.peek_display()
                    ));
                }
                self.advance();
                Ok(Expr::Array(items))
            }
            Some(Token::Ident(name)) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.advance();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        loop {
                            args.push(self.parse_expr()?);
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.advance();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        return Err(format!(
                            "expected `)` after arguments to `{name}`, found `{}`",
                            self.peek_display()
                        ));
                    }
                    self.advance();
                    Ok(Expr::Call { name, args })
                } else if matches!(self.peek(), Some(Token::Dot)) {
                    self.advance();
                    let member = match self.peek() {
                        Some(Token::Ident(m)) => format!("{name}.{m}"),
                        _ => format!("{name}."),
                    };
                    Err(format!(
                        "row/context reference `{member}` is not supported in default value formulas"
                    ))
                } else if matches!(
                    name.as_str(),
                    "row" | "children" | "parent" | "ref" | "descendants"
                ) {
                    Err(format!(
                        "row/context reference `{name}` is not supported in default value formulas"
                    ))
                } else {
                    Err(format!(
                        "unknown identifier `{name}` (use function calls like `today()` or string literals)"
                    ))
                }
            }
            Some(other) => Err(format!("unexpected token `{}`", other.display_short())),
            None => Err("unexpected end of expression".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum EvalValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Date(NaiveDate),
    DateTime(NaiveDateTime),
    Array(Vec<EvalValue>),
}

impl EvalValue {
    fn is_truthy(&self) -> bool {
        match self {
            EvalValue::Null => false,
            EvalValue::Bool(b) => *b,
            EvalValue::Number(n) => *n != 0.0 && !n.is_nan(),
            EvalValue::String(s) => !s.is_empty(),
            EvalValue::Date(_) | EvalValue::DateTime(_) => true,
            EvalValue::Array(arr) => !arr.is_empty(),
        }
    }

    fn to_text_string(&self) -> std::result::Result<String, String> {
        match self {
            EvalValue::Null => Ok(String::new()),
            EvalValue::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
            EvalValue::Number(n) => Ok(format_eval_number(*n)),
            EvalValue::String(s) => Ok(s.clone()),
            EvalValue::Date(d) => Ok(d.format("%Y-%m-%d").to_string()),
            EvalValue::DateTime(dt) => Ok(dt.format("%Y-%m-%d %H:%M").to_string()),
            EvalValue::Array(_) => Err("cannot convert array value to text".to_string()),
        }
    }

    fn as_number(&self, op_name: &str) -> std::result::Result<f64, String> {
        match self {
            EvalValue::Number(n) if n.is_finite() => Ok(*n),
            _ => Err(format!("`{op_name}` expects a finite number")),
        }
    }

    fn as_i64_exact(&self, op_name: &str) -> std::result::Result<i64, String> {
        match self {
            EvalValue::Number(n)
                if n.is_finite()
                    && n.fract() == 0.0
                    && *n >= i64::MIN as f64
                    && *n < (i64::MAX as f64) =>
            {
                Ok(*n as i64)
            }
            _ => Err(format!("`{op_name}` expects an integer")),
        }
    }

    fn as_date(&self, fn_name: &str) -> std::result::Result<NaiveDate, String> {
        match self {
            EvalValue::Date(d) => Ok(*d),
            EvalValue::DateTime(dt) => Ok(dt.date()),
            EvalValue::String(s) => parse_date_string(s)
                .ok_or_else(|| format!("`{fn_name}` expects a valid YYYY-MM-DD date, got `{s}`")),
            _ => Err(format!("`{fn_name}` expects a date value")),
        }
    }

    fn as_datetime_parts(&self, fn_name: &str) -> std::result::Result<NaiveDateTime, String> {
        match self {
            EvalValue::DateTime(dt) => Ok(*dt),
            EvalValue::Date(d) => Ok(d.and_hms_opt(0, 0, 0).expect("midnight")),
            EvalValue::String(s) => {
                let t = s.trim();
                if let Ok(dt) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
                    Ok(dt)
                } else if let Ok(dt) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M") {
                    Ok(dt)
                } else if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
                    Ok(d.and_hms_opt(0, 0, 0).expect("midnight"))
                } else {
                    Err(format!(
                        "`{fn_name}` expects a valid date/datetime, got `{s}`"
                    ))
                }
            }
            _ => Err(format!("`{fn_name}` expects a date/datetime value")),
        }
    }
}

fn format_eval_number(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

fn parse_date_string(raw: &str) -> Option<NaiveDate> {
    let t = raw.trim();
    if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return Some(d);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M") {
        return Some(dt.date());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S") {
        return Some(dt.date());
    }
    None
}

fn eval_expr(
    expr: &Expr,
    ctx: DefaultFormulaContext,
    depth: usize,
) -> std::result::Result<EvalValue, String> {
    if depth > MAX_NESTING_DEPTH {
        return Err("expression evaluation depth exceeded".to_string());
    }
    let next_depth = depth + 1;

    match expr {
        Expr::Null => Ok(EvalValue::Null),
        Expr::Bool(b) => Ok(EvalValue::Bool(*b)),
        Expr::Number(n) => Ok(EvalValue::Number(*n)),
        Expr::String(s) => Ok(EvalValue::String(s.clone())),
        Expr::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_expr(item, ctx, next_depth)?);
            }
            Ok(EvalValue::Array(out))
        }
        Expr::Unary { op, operand } => {
            let v = eval_expr(operand, ctx, next_depth)?;
            match op {
                UnaryOp::Neg => {
                    let n = v.as_number("-")?;
                    Ok(EvalValue::Number(-n))
                }
                UnaryOp::Not => Ok(EvalValue::Bool(!v.is_truthy())),
            }
        }
        Expr::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            let c = eval_expr(cond, ctx, next_depth)?;
            if c.is_truthy() {
                eval_expr(then_branch, ctx, next_depth)
            } else {
                eval_expr(else_branch, ctx, next_depth)
            }
        }
        Expr::Binary { op, left, right } => {
            // Short-circuit boolean operators
            match op {
                BinaryOp::And => {
                    let lv = eval_expr(left, ctx, next_depth)?;
                    if !lv.is_truthy() {
                        return Ok(EvalValue::Bool(false));
                    }
                    let rv = eval_expr(right, ctx, next_depth)?;
                    return Ok(EvalValue::Bool(rv.is_truthy()));
                }
                BinaryOp::Or => {
                    let lv = eval_expr(left, ctx, next_depth)?;
                    if lv.is_truthy() {
                        return Ok(EvalValue::Bool(true));
                    }
                    let rv = eval_expr(right, ctx, next_depth)?;
                    return Ok(EvalValue::Bool(rv.is_truthy()));
                }
                _ => {}
            }

            let lv = eval_expr(left, ctx, next_depth)?;
            let rv = eval_expr(right, ctx, next_depth)?;
            eval_binary(*op, lv, rv)
        }
        Expr::Call { name, args } => eval_call(name, args, ctx, next_depth),
    }
}

fn eval_binary(
    op: BinaryOp,
    lv: EvalValue,
    rv: EvalValue,
) -> std::result::Result<EvalValue, String> {
    match op {
        BinaryOp::Add => match (&lv, &rv) {
            (EvalValue::Date(d), EvalValue::Number(_)) => {
                let days = rv.as_i64_exact("+")?;
                let delta = Duration::try_days(days)
                    .ok_or_else(|| "date overflow in `+`".to_string())?;
                let next = d
                    .checked_add_signed(delta)
                    .ok_or_else(|| "date overflow in `+`".to_string())?;
                Ok(EvalValue::Date(next))
            }
            (EvalValue::DateTime(dt), EvalValue::Number(_)) => {
                let days = rv.as_i64_exact("+")?;
                let delta = Duration::try_days(days)
                    .ok_or_else(|| "datetime overflow in `+`".to_string())?;
                let next = dt
                    .checked_add_signed(delta)
                    .ok_or_else(|| "datetime overflow in `+`".to_string())?;
                Ok(EvalValue::DateTime(next))
            }
            (EvalValue::String(_), _) | (_, EvalValue::String(_)) => {
                let ls = lv.to_text_string()?;
                let rs = rv.to_text_string()?;
                Ok(EvalValue::String(format!("{ls}{rs}")))
            }
            (EvalValue::Number(a), EvalValue::Number(b)) => {
                let out = a + b;
                if !out.is_finite() {
                    return Err("numeric overflow in `+`".to_string());
                }
                Ok(EvalValue::Number(out))
            }
            _ => Err("unsupported operand types for `+`".to_string()),
        },
        BinaryOp::Sub => match (&lv, &rv) {
            (EvalValue::Date(d), EvalValue::Number(_)) => {
                let days = rv.as_i64_exact("-")?;
                let delta = Duration::try_days(days)
                    .ok_or_else(|| "date overflow in `-`".to_string())?;
                let next = d
                    .checked_sub_signed(delta)
                    .ok_or_else(|| "date overflow in `-`".to_string())?;
                Ok(EvalValue::Date(next))
            }
            (EvalValue::DateTime(dt), EvalValue::Number(_)) => {
                let days = rv.as_i64_exact("-")?;
                let delta = Duration::try_days(days)
                    .ok_or_else(|| "datetime overflow in `-`".to_string())?;
                let next = dt
                    .checked_sub_signed(delta)
                    .ok_or_else(|| "datetime overflow in `-`".to_string())?;
                Ok(EvalValue::DateTime(next))
            }
            (EvalValue::Number(a), EvalValue::Number(b)) => {
                let out = a - b;
                if !out.is_finite() {
                    return Err("numeric overflow in `-`".to_string());
                }
                Ok(EvalValue::Number(out))
            }
            _ => Err("unsupported operand types for `-`".to_string()),
        },
        BinaryOp::Mul => {
            let a = lv.as_number("*")?;
            let b = rv.as_number("*")?;
            let out = a * b;
            if !out.is_finite() {
                return Err("numeric overflow in `*`".to_string());
            }
            Ok(EvalValue::Number(out))
        }
        BinaryOp::Div => {
            let a = lv.as_number("/")?;
            let b = rv.as_number("/")?;
            if b == 0.0 {
                return Err("division by zero".to_string());
            }
            let out = a / b;
            if !out.is_finite() {
                return Err("numeric overflow in `/`".to_string());
            }
            Ok(EvalValue::Number(out))
        }
        BinaryOp::Rem => {
            let a = lv.as_number("%")?;
            let b = rv.as_number("%")?;
            if b == 0.0 {
                return Err("modulo by zero".to_string());
            }
            let out = a % b;
            if !out.is_finite() {
                return Err("numeric overflow in `%`".to_string());
            }
            Ok(EvalValue::Number(out))
        }
        BinaryOp::Eq => Ok(EvalValue::Bool(values_equal(&lv, &rv))),
        BinaryOp::NotEq => Ok(EvalValue::Bool(!values_equal(&lv, &rv))),
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            let ord = compare_values(&lv, &rv)?;
            let matched = match op {
                BinaryOp::Lt => ord.is_lt(),
                BinaryOp::LtEq => ord.is_le(),
                BinaryOp::Gt => ord.is_gt(),
                BinaryOp::GtEq => ord.is_ge(),
                _ => unreachable!(),
            };
            Ok(EvalValue::Bool(matched))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuit"),
    }
}

fn values_equal(a: &EvalValue, b: &EvalValue) -> bool {
    match (a, b) {
        (EvalValue::Null, EvalValue::Null) => true,
        (EvalValue::Bool(x), EvalValue::Bool(y)) => x == y,
        (EvalValue::Number(x), EvalValue::Number(y)) => (x - y).abs() < 1e-12,
        (EvalValue::String(x), EvalValue::String(y)) => x == y,
        (EvalValue::Date(x), EvalValue::Date(y)) => x == y,
        (EvalValue::DateTime(x), EvalValue::DateTime(y)) => x == y,
        (EvalValue::Date(d), EvalValue::String(s)) | (EvalValue::String(s), EvalValue::Date(d)) => {
            d.format("%Y-%m-%d").to_string() == *s
        }
        (EvalValue::Array(x), EvalValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(xi, yi)| values_equal(xi, yi))
        }
        _ => false,
    }
}

fn compare_values(a: &EvalValue, b: &EvalValue) -> std::result::Result<std::cmp::Ordering, String> {
    match (a, b) {
        (EvalValue::Number(x), EvalValue::Number(y)) => x
            .partial_cmp(y)
            .ok_or_else(|| "cannot compare NaN values".to_string()),
        (EvalValue::String(x), EvalValue::String(y)) => Ok(x.cmp(y)),
        (EvalValue::Date(x), EvalValue::Date(y)) => Ok(x.cmp(y)),
        (EvalValue::DateTime(x), EvalValue::DateTime(y)) => Ok(x.cmp(y)),
        (EvalValue::Date(x), EvalValue::DateTime(y)) => Ok(x.cmp(&y.date())),
        (EvalValue::DateTime(x), EvalValue::Date(y)) => Ok(x.date().cmp(y)),
        _ => Err("cannot compare values of incompatible types".to_string()),
    }
}

fn eval_call(
    name: &str,
    args: &[Expr],
    ctx: DefaultFormulaContext,
    depth: usize,
) -> std::result::Result<EvalValue, String> {
    let lower: String = name
        .chars()
        .filter(|c| *c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();

    // Special form: `if(cond, then, else)` uses lazy branch evaluation
    if lower == "if" {
        if args.len() != 3 {
            return Err(format!("`if` expects 3 arguments, got {}", args.len()));
        }
        let cond = eval_expr(&args[0], ctx, depth)?;
        return if cond.is_truthy() {
            eval_expr(&args[1], ctx, depth)
        } else {
            eval_expr(&args[2], ctx, depth)
        };
    }

    let mut evaluated = Vec::with_capacity(args.len());
    for arg in args {
        evaluated.push(eval_expr(arg, ctx, depth)?);
    }

    match lower.as_str() {
        "today" => {
            expect_arity(name, &evaluated, 0, 0)?;
            Ok(EvalValue::Date(ctx.today()))
        }
        "now" => {
            expect_arity(name, &evaluated, 0, 0)?;
            Ok(EvalValue::DateTime(ctx.local_now))
        }
        "dateadd" => {
            expect_arity(name, &evaluated, 3, 3)?;
            let base = evaluated[0].as_date(name)?;
            let amount = evaluated[1].as_i64_exact(name)?;
            let unit = match &evaluated[2] {
                EvalValue::String(s) => s.trim().to_ascii_lowercase(),
                _ => return Err(format!("`{name}` expects a string unit as 3rd argument")),
            };
            let result = add_date_unit(base, amount, &unit)?;
            Ok(EvalValue::Date(result))
        }
        "startofweek" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let offset = i64::from(d.weekday().num_days_from_monday());
            let delta = Duration::try_days(offset)
                .ok_or_else(|| "date underflow in `startOfWeek`".to_string())?;
            let monday = d
                .checked_sub_signed(delta)
                .ok_or_else(|| "date underflow in `startOfWeek`".to_string())?;
            Ok(EvalValue::Date(monday))
        }
        "endofweek" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let offset = i64::from(6 - d.weekday().num_days_from_monday());
            let delta = Duration::try_days(offset)
                .ok_or_else(|| "date overflow in `endOfWeek`".to_string())?;
            let sunday = d
                .checked_add_signed(delta)
                .ok_or_else(|| "date overflow in `endOfWeek`".to_string())?;
            Ok(EvalValue::Date(sunday))
        }
        "startofmonth" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let first = NaiveDate::from_ymd_opt(d.year(), d.month(), 1)
                .ok_or_else(|| "invalid date in `startOfMonth`".to_string())?;
            Ok(EvalValue::Date(first))
        }
        "endofmonth" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let last_day = days_in_month(d.year(), d.month());
            let last = NaiveDate::from_ymd_opt(d.year(), d.month(), last_day)
                .ok_or_else(|| "invalid date in `endOfMonth`".to_string())?;
            Ok(EvalValue::Date(last))
        }
        "startofyear" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let first = NaiveDate::from_ymd_opt(d.year(), 1, 1)
                .ok_or_else(|| "invalid date in `startOfYear`".to_string())?;
            Ok(EvalValue::Date(first))
        }
        "endofyear" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            let last = NaiveDate::from_ymd_opt(d.year(), 12, 31)
                .ok_or_else(|| "invalid date in `endOfYear`".to_string())?;
            Ok(EvalValue::Date(last))
        }
        "year" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            Ok(EvalValue::Number(f64::from(d.year())))
        }
        "month" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            Ok(EvalValue::Number(f64::from(d.month())))
        }
        "day" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            Ok(EvalValue::Number(f64::from(d.day())))
        }
        "weekday" => {
            let d = optional_date_arg(name, &evaluated, ctx)?;
            Ok(EvalValue::Number(f64::from(
                d.weekday().number_from_monday(),
            )))
        }
        "formatdate" => {
            expect_arity(name, &evaluated, 1, 2)?;
            let dt = evaluated[0].as_datetime_parts(name)?;
            let fmt = if evaluated.len() == 2 {
                match &evaluated[1] {
                    EvalValue::String(s) => s.as_str(),
                    _ => return Err(format!("`{name}` expects a format string as 2nd argument")),
                }
            } else {
                "YYYY-MM-DD"
            };
            Ok(EvalValue::String(format_date_pattern(dt, fmt)))
        }
        "concat" => {
            let mut out = String::new();
            for v in &evaluated {
                out.push_str(&v.to_text_string()?);
            }
            Ok(EvalValue::String(out))
        }
        "upper" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::String(
                evaluated[0].to_text_string()?.to_uppercase(),
            ))
        }
        "lower" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::String(
                evaluated[0].to_text_string()?.to_lowercase(),
            ))
        }
        "trim" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::String(
                evaluated[0].to_text_string()?.trim().to_string(),
            ))
        }
        "round" => {
            expect_arity(name, &evaluated, 1, 2)?;
            let n = evaluated[0].as_number(name)?;
            let digits = if evaluated.len() == 2 {
                evaluated[1].as_i64_exact(name)?.clamp(0, 12) as i32
            } else {
                0
            };
            let factor = 10f64.powi(digits);
            let out = (n * factor).round() / factor;
            if !out.is_finite() {
                return Err("numeric overflow in `round`".to_string());
            }
            Ok(EvalValue::Number(if out == 0.0 { 0.0 } else { out }))
        }
        "floor" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::Number(evaluated[0].as_number(name)?.floor()))
        }
        "ceil" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::Number(evaluated[0].as_number(name)?.ceil()))
        }
        "abs" => {
            expect_arity(name, &evaluated, 1, 1)?;
            Ok(EvalValue::Number(evaluated[0].as_number(name)?.abs()))
        }
        "min" => {
            if evaluated.is_empty() {
                return Err(format!("`{name}` expects at least 1 argument"));
            }
            let mut best = evaluated[0].as_number(name)?;
            for item in &evaluated[1..] {
                let v = item.as_number(name)?;
                if v < best {
                    best = v;
                }
            }
            Ok(EvalValue::Number(best))
        }
        "max" => {
            if evaluated.is_empty() {
                return Err(format!("`{name}` expects at least 1 argument"));
            }
            let mut best = evaluated[0].as_number(name)?;
            for item in &evaluated[1..] {
                let v = item.as_number(name)?;
                if v > best {
                    best = v;
                }
            }
            Ok(EvalValue::Number(best))
        }
        "clamp" => {
            expect_arity(name, &evaluated, 3, 3)?;
            let v = evaluated[0].as_number(name)?;
            let lo = evaluated[1].as_number(name)?;
            let hi = evaluated[2].as_number(name)?;
            if lo > hi {
                return Err("`clamp` requires min <= max".to_string());
            }
            Ok(EvalValue::Number(v.clamp(lo, hi)))
        }
        _ => Err(format!("unknown function `{name}`")),
    }
}

fn expect_arity(
    name: &str,
    args: &[EvalValue],
    min: usize,
    max: usize,
) -> std::result::Result<(), String> {
    if args.len() < min || args.len() > max {
        if min == max {
            return Err(format!("`{name}` expects {min} argument(s), got {}", args.len()));
        }
        return Err(format!(
            "`{name}` expects {min}..={max} arguments, got {}",
            args.len()
        ));
    }
    Ok(())
}

fn optional_date_arg(
    name: &str,
    args: &[EvalValue],
    ctx: DefaultFormulaContext,
) -> std::result::Result<NaiveDate, String> {
    expect_arity(name, args, 0, 1)?;
    if args.is_empty() {
        Ok(ctx.today())
    } else {
        args[0].as_date(name)
    }
}

fn add_date_unit(
    base: NaiveDate,
    amount: i64,
    unit: &str,
) -> std::result::Result<NaiveDate, String> {
    match unit {
        "day" | "days" | "d" => {
            let delta = Duration::try_days(amount)
                .ok_or_else(|| "date overflow in `dateAdd`".to_string())?;
            base.checked_add_signed(delta)
                .ok_or_else(|| "date overflow in `dateAdd`".to_string())
        }
        "week" | "weeks" | "w" => {
            let days = amount
                .checked_mul(7)
                .ok_or_else(|| "week overflow in `dateAdd`".to_string())?;
            let delta = Duration::try_days(days)
                .ok_or_else(|| "date overflow in `dateAdd`".to_string())?;
            base.checked_add_signed(delta)
                .ok_or_else(|| "date overflow in `dateAdd`".to_string())
        }
        "month" | "months" | "m" => add_months_clamped(base, amount),
        "year" | "years" | "y" => {
            let months = amount
                .checked_mul(12)
                .ok_or_else(|| "year overflow in `dateAdd`".to_string())?;
            add_months_clamped(base, months)
        }
        _ => Err(format!(
            "unsupported `dateAdd` unit `{unit}` (expected day/week/month/year)"
        )),
    }
}

fn add_months_clamped(base: NaiveDate, delta_months: i64) -> std::result::Result<NaiveDate, String> {
    let base_total = i64::from(base.year()) * 12 + i64::from(base.month() - 1);
    let target_total = base_total
        .checked_add(delta_months)
        .ok_or_else(|| "month overflow in `dateAdd`".to_string())?;
    let target_year_i64 = target_total.div_euclid(12);
    let target_month0 = target_total.rem_euclid(12) as u32;
    let target_year =
        i32::try_from(target_year_i64).map_err(|_| "year out of range in `dateAdd`".to_string())?;
    let target_month = target_month0 + 1;
    let max_day = days_in_month(target_year, target_month);
    let target_day = base.day().min(max_day);
    NaiveDate::from_ymd_opt(target_year, target_month, target_day)
        .ok_or_else(|| "date out of range in `dateAdd`".to_string())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(30)
}

fn format_date_pattern(dt: NaiveDateTime, fmt: &str) -> String {
    let year = format!("{:04}", dt.year());
    let month = format!("{:02}", dt.month());
    let day = format!("{:02}", dt.day());
    let hour = format!("{:02}", dt.hour());
    let minute = format!("{:02}", dt.minute());

    let mut out = String::with_capacity(fmt.len() + 4);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &fmt[i..];
        if rest.starts_with("YYYY") {
            out.push_str(&year);
            i += 4;
        } else if rest.starts_with("MM") {
            out.push_str(&month);
            i += 2;
        } else if rest.starts_with("DD") {
            out.push_str(&day);
            i += 2;
        } else if rest.starts_with("HH") {
            out.push_str(&hour);
            i += 2;
        } else if rest.starts_with("mm") {
            out.push_str(&minute);
            i += 2;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Target column coercion
// ---------------------------------------------------------------------------

fn coerce_eval_value_for_column(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    val: EvalValue,
) -> Result<CellValue> {
    if matches!(val, EvalValue::Null) {
        return Ok(CellValue::Null);
    }

    match col_type {
        ColType::Date => match val {
            EvalValue::Date(d) => Ok(CellValue::Date(d)),
            EvalValue::DateTime(dt) => Ok(CellValue::Date(dt.date())),
            EvalValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(CellValue::Null)
                } else if let Some(d) = parse_date_string(trimmed) {
                    Ok(CellValue::Date(d))
                } else {
                    Err(CoreError::InvalidValue {
                        column: column_name.to_string(),
                        expected: "YYYY-MM-DD".to_string(),
                        detail: format!("formula evaluated to `{s}`, which is not a valid date"),
                    })
                }
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "date (YYYY-MM-DD)".to_string(),
                detail: format!("formula evaluated to incompatible value `{other:?}` for date column"),
            }),
        },
        ColType::Integer => match val {
            EvalValue::Number(n)
                if n.is_finite()
                    && n.fract() == 0.0
                    && n >= i64::MIN as f64
                    && n < (i64::MAX as f64) =>
            {
                Ok(CellValue::Integer(n as i64))
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "integer".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected integer"),
            }),
        },
        ColType::Number => match val {
            EvalValue::Number(n) if n.is_finite() => Ok(CellValue::Number(n)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "finite number".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected finite number"),
            }),
        },
        ColType::Boolean => match val {
            EvalValue::Bool(b) => Ok(CellValue::Boolean(b)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "boolean".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected boolean"),
            }),
        },
        ColType::Url => match val {
            EvalValue::String(s) => Ok(validate_and_normalize_url(column_name, &s)?
                .map(CellValue::Text)
                .unwrap_or(CellValue::Null)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "URL string".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected URL string"),
            }),
        },
        ColType::Text => match val {
            EvalValue::Array(_) => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "text".to_string(),
                detail: "formula evaluated to array, expected text".to_string(),
            }),
            other => {
                let text = other
                    .to_text_string()
                    .map_err(|detail| formula_err(column_name, detail))?;
                if text.is_empty() {
                    Ok(CellValue::Null)
                } else {
                    Ok(CellValue::Text(text))
                }
            }
        },
        ColType::SingleSelect => match val {
            EvalValue::String(s) => {
                CellValue::parse_from_input(column_name, ColType::SingleSelect, &s, options)
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "single_select choice string".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected string choice"),
            }),
        },
        ColType::MultiSelect => match val {
            EvalValue::Array(items) => {
                let mut selected = Vec::new();
                for item in items {
                    let s = match item {
                        EvalValue::String(s) => s.trim().to_string(),
                        other => {
                            return Err(CoreError::InvalidValue {
                                column: column_name.to_string(),
                                expected: "array of choice strings".to_string(),
                                detail: format!(
                                    "multi_select formula array element must be string, got `{other:?}`"
                                ),
                            });
                        }
                    };
                    if s.is_empty() {
                        continue;
                    }
                    if !options.choices.is_empty()
                        && !options.choices.iter().any(|c| c.value == s)
                    {
                        let valid = options
                            .choices
                            .iter()
                            .map(|c| c.value.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: format!("choices from [{valid}]"),
                            detail: format!("`{s}` is not a configured choice"),
                        });
                    }
                    if !selected.contains(&s) {
                        selected.push(s);
                    }
                }
                Ok(CellValue::MultiSelect(selected))
            }
            EvalValue::String(s) => {
                CellValue::parse_from_input(column_name, ColType::MultiSelect, &s, options)
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "array of choice strings".to_string(),
                detail: format!(
                    "formula evaluated to `{other:?}`, expected array of strings or comma-separated string"
                ),
            }),
        },
        ColType::Formula
        | ColType::CreatedAt
        | ColType::UpdatedAt
        | ColType::Attachment
        | ColType::Reference => Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "column type supporting default_formula".to_string(),
            detail: format!(
                "`default_formula` is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SelectOption;

    fn fixed_ctx() -> DefaultFormulaContext {
        // 2026-12-24 is a Thursday (ISO weekday 4)
        let dt = NaiveDate::from_ymd_opt(2026, 12, 24)
            .unwrap()
            .and_hms_opt(14, 35, 0)
            .unwrap();
        DefaultFormulaContext::from_local_datetime(dt)
    }

    #[test]
    fn date_functions_and_sugar_evaluate_deterministically() {
        let ctx = fixed_ctx();
        let opts = ColumnOptions::default();

        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "today()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "now()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("t", ColType::Text, &opts, "now()", ctx)
                .unwrap(),
            CellValue::Text("2026-12-24 14:35".to_string())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "today() + 7", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "today() - 1", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 23).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "dateAdd(today(), 2, 'weeks')",
                ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 7).unwrap())
        );
        // Month clamping: 2026-01-31 + 1 month -> 2026-02-28
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "dateAdd('2026-01-31', 1, 'month')",
                ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 2, 28).unwrap())
        );
        // Leap year clamping: 2024-02-29 + 1 year -> 2025-02-28
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "dateAdd('2024-02-29', 1, 'year')",
                ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2025, 2, 28).unwrap())
        );
        // ISO week boundaries for 2026-12-24 (Thu): Mon 2026-12-21 .. Sun 2026-12-27
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "startOfWeek()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "endOfWeek()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 27).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "startOfMonth()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "endOfMonth()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "startOfYear()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "endOfYear()", ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("y", ColType::Integer, &opts, "year()", ctx)
                .unwrap(),
            CellValue::Integer(2026)
        );
        assert_eq!(
            evaluate_default_formula_with_context("m", ColType::Integer, &opts, "month()", ctx)
                .unwrap(),
            CellValue::Integer(12)
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Integer, &opts, "day()", ctx)
                .unwrap(),
            CellValue::Integer(24)
        );
        assert_eq!(
            evaluate_default_formula_with_context("w", ColType::Integer, &opts, "weekday()", ctx)
                .unwrap(),
            CellValue::Integer(4)
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "s",
                ColType::Text,
                &opts,
                "formatDate(now(), 'YYYY/MM/DD HH:mm')",
                ctx
            )
            .unwrap(),
            CellValue::Text("2026/12/24 14:35".to_string())
        );
    }

    #[test]
    fn general_expressions_and_column_types_work() {
        let ctx = fixed_ctx();
        let opts = ColumnOptions::default();

        assert_eq!(
            evaluate_default_formula_with_context(
                "title",
                ColType::Text,
                &opts,
                "concat('Task-', formatDate(today(), 'YYYYMMDD'))",
                ctx
            )
            .unwrap(),
            CellValue::Text("Task-20261224".to_string())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "title",
                ColType::Text,
                &opts,
                "upper(trim('  hello  ')) + '-' + lower('WORLD')",
                ctx
            )
            .unwrap(),
            CellValue::Text("HELLO-world".to_string())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "score",
                ColType::Number,
                &opts,
                "round(clamp(max(1, 3.456), 0, 10), 2)",
                ctx
            )
            .unwrap(),
            CellValue::Number(3.46)
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "qty",
                ColType::Integer,
                &opts,
                "floor(3.9) + ceil(1.1) + abs(-5) - min(2, 4)",
                ctx
            )
            .unwrap(),
            CellValue::Integer(8)
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "is_workday",
                ColType::Boolean,
                &opts,
                "weekday() <= 5 && !false",
                ctx
            )
            .unwrap(),
            CellValue::Boolean(true)
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "link",
                ColType::Url,
                &opts,
                "'https://example.com/daily/' + formatDate(today())",
                ctx
            )
            .unwrap(),
            CellValue::Text("https://example.com/daily/2026-12-24".to_string())
        );

        let select_opts = ColumnOptions {
            choices: vec![
                SelectOption::new("Todo", None),
                SelectOption::new("Weekend", None),
                SelectOption::new("Urgent", None),
            ],
            ..Default::default()
        };
        assert_eq!(
            evaluate_default_formula_with_context(
                "status",
                ColType::SingleSelect,
                &select_opts,
                "weekday() >= 6 ? 'Weekend' : 'Todo'",
                ctx
            )
            .unwrap(),
            CellValue::Text("Todo".to_string())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "tags",
                ColType::MultiSelect,
                &select_opts,
                "if(weekday() == 4, ['Todo', 'Urgent'], ['Weekend'])",
                ctx
            )
            .unwrap(),
            CellValue::MultiSelect(vec!["Todo".to_string(), "Urgent".to_string()])
        );
    }

    #[test]
    fn rejects_row_references_bad_types_and_unsafe_urls() {
        let ctx = fixed_ctx();
        let opts = ColumnOptions::default();

        // Row context references rejected
        assert!(
            evaluate_default_formula_with_context("t", ColType::Text, &opts, "row.title", ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context("t", ColType::Text, &opts, "children", ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context("t", ColType::Text, &opts, "parent", ctx)
                .is_err()
        );

        // Division by zero rejected
        assert!(
            evaluate_default_formula_with_context("n", ColType::Number, &opts, "10 / 0", ctx)
                .is_err()
        );

        // Type mismatches rejected
        assert!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "42", ctx).is_err()
        );
        assert!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "'not-a-date'", ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context("i", ColType::Integer, &opts, "3.14", ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context("b", ColType::Boolean, &opts, "'true'", ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context(
                "u",
                ColType::Url,
                &opts,
                "'javascript:alert(1)'",
                ctx
            )
            .is_err()
        );

        // Disallowed column types rejected
        for disallowed in [
            ColType::Formula,
            ColType::CreatedAt,
            ColType::UpdatedAt,
            ColType::Attachment,
            ColType::Reference,
        ] {
            assert!(
                evaluate_default_formula_with_context("x", disallowed, &opts, "'ok'", ctx).is_err(),
                "expected {disallowed:?} to reject default_formula"
            );
        }
    }

    #[test]
    fn supports_snake_case_aliases_leap_year_rollover_and_overflow_guards() {
        let leap_ctx = DefaultFormulaContext::from_local_date(
            NaiveDate::from_ymd_opt(2024, 2, 29).unwrap(),
        );
        let nye_ctx = DefaultFormulaContext::from_local_date(
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        );
        let opts = ColumnOptions::default();

        // snake_case aliases & ISO Monday start_of_week on leap day 2024-02-29 (Thu)
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "start_of_week()",
                leap_ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2024, 2, 26).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "end_of_month()",
                leap_ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2024, 2, 29).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "d",
                ColType::Date,
                &opts,
                "date_add(today(), 1, 'day')",
                nye_ctx
            )
            .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context("d", ColType::Date, &opts, "today() + 1", nye_ctx)
                .unwrap(),
            CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap())
        );
        assert_eq!(
            evaluate_default_formula_with_context(
                "s",
                ColType::Text,
                &opts,
                "format_date(today(), 'YYYY-MM-DD')",
                leap_ctx
            )
            .unwrap(),
            CellValue::Text("2024-02-29".to_string())
        );

        // Overflow, modulo by zero, fractional day addition return explicit Err (never panic)
        for expr in [
            "dateAdd(today(), 999999999, 'year')",
            "today() + 1000000000000",
            "today() - 1000000000000",
            "now() + 1000000000000",
            "now() - 1000000000000",
            "dateAdd(today(), 1000000000000, 'day')",
            "dateAdd(today(), 100000000000, 'week')",
            "today() + 1.5",
            "today() + 9223372036854775808",
        ] {
            assert!(
                evaluate_default_formula_with_context("d", ColType::Date, &opts, expr, leap_ctx)
                    .is_err(),
                "expected explicit error (no panic) for `{expr}`"
            );
        }
        assert!(
            evaluate_default_formula_with_context("n", ColType::Number, &opts, "5 % 0", leap_ctx)
                .is_err()
        );
        assert!(
            evaluate_default_formula_with_context(
                "n",
                ColType::Number,
                &opts,
                "round(1e308, 12)",
                leap_ctx
            )
            .is_err()
        );
        assert!(
            evaluate_default_formula_with_context(
                "i",
                ColType::Integer,
                &opts,
                "9223372036854775808",
                leap_ctx
            )
            .is_err()
        );
    }
}
