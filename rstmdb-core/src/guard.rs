//! Guard expression evaluation.
//!
//! Guards are boolean expressions that can reference the instance context.
//! The expression language supports:
//!
//! - `ctx.field` - context field access (truthy check)
//! - `ctx.field.nested` - nested field access
//! - `ctx.field == value` - equality (strings, numbers, booleans, null)
//! - `ctx.field != value` - inequality
//! - `ctx.field > value` - greater than (numbers)
//! - `ctx.field >= value` - greater or equal (numbers)
//! - `ctx.field < value` - less than (numbers)
//! - `ctx.field <= value` - less or equal (numbers)
//! - `!expr` - logical NOT
//! - `expr && expr` - logical AND (higher precedence than OR)
//! - `expr || expr` - logical OR
//! - `(expr)` - grouping for precedence control
//!
//! Examples:
//! - `ctx.enabled` - true if enabled is truthy
//! - `ctx.amount > 100 && ctx.approved` - compound condition
//! - `(ctx.a || ctx.b) && ctx.c` - grouping to change precedence
//! - `!ctx.disabled` - negation
//! - `ctx.status == "active"` - string comparison
//!
//! Missing fields: [`GuardExpr::evaluate`] reads a path that does not exist in the
//! context as `null` (so `!ctx.missing` is true). Machines that set
//! `strict_guards` use [`GuardExpr::first_missing_path`] first, and the engine
//! rejects the event with `GUARD_UNKNOWN` instead of evaluating the guard.

use crate::error::CoreError;
use serde_json::Value;

/// A parsed guard expression.
#[derive(Debug, Clone)]
pub enum GuardExpr {
    /// Context field is truthy.
    Truthy(String),
    /// Context field is falsy.
    Falsy(String),
    /// Equality comparison.
    Eq(String, Value),
    /// Inequality comparison.
    Ne(String, Value),
    /// Greater than.
    Gt(String, f64),
    /// Greater or equal.
    Ge(String, f64),
    /// Less than.
    Lt(String, f64),
    /// Less or equal.
    Le(String, f64),
    /// Logical AND.
    And(Box<GuardExpr>, Box<GuardExpr>),
    /// Logical OR.
    Or(Box<GuardExpr>, Box<GuardExpr>),
    /// Logical NOT.
    Not(Box<GuardExpr>),
}

/// Controls how guard expressions are validated at parse time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuardParseMode {
    /// Strict validation for incoming `PUT_MACHINE` definitions (JSON escape
    /// decoding and non-empty field path segments).
    #[default]
    Strict,
    /// Legacy pre-upgrade parsing for persisted `machines.json` and WAL replay:
    /// preserves literal backslashes inside quoted string literals without JSON unescaping
    /// and tolerates legacy empty path segments.
    Legacy,
}

impl GuardParseMode {
    /// Maps a persisted `guard_syntax` field to its [`GuardParseMode`].
    ///
    /// `0` (or an omitted field in pre-upgrade records) maps to [`GuardParseMode::Legacy`]
    /// and `1` to [`GuardParseMode::Strict`]. Any other value was written by a newer
    /// server whose guard syntax this binary does not know, so it returns `None`
    /// instead of guessing.
    pub const fn from_guard_syntax(guard_syntax: u8) -> Option<Self> {
        match guard_syntax {
            rstmdb_wal::GUARD_SYNTAX_LEGACY => Some(Self::Legacy),
            rstmdb_wal::GUARD_SYNTAX_STRICT => Some(Self::Strict),
            _ => None,
        }
    }

    /// Returns the persisted `guard_syntax` value for this parse mode.
    pub const fn to_guard_syntax(self) -> u8 {
        match self {
            Self::Legacy => rstmdb_wal::GUARD_SYNTAX_LEGACY,
            Self::Strict => rstmdb_wal::GUARD_SYNTAX_STRICT,
        }
    }
}

impl GuardExpr {
    /// Parses a guard expression from a string using strict (`PUT_MACHINE`) validation.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        Self::parse_with_mode(s, GuardParseMode::Strict)
    }

    /// Parses a guard expression using an explicit [`GuardParseMode`].
    pub fn parse_with_mode(s: &str, mode: GuardParseMode) -> Result<Self, CoreError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(CoreError::InvalidGuard {
                reason: "empty guard expression".to_string(),
            });
        }

        Parser::with_mode(s, mode).parse_expr()
    }

    /// Evaluates the guard against a context.
    pub fn evaluate(&self, ctx: &Value) -> bool {
        match self {
            GuardExpr::Truthy(field) => {
                let value = get_field(ctx, field);
                is_truthy(&value)
            }
            GuardExpr::Falsy(field) => {
                let value = get_field(ctx, field);
                !is_truthy(&value)
            }
            GuardExpr::Eq(field, expected) => {
                let value = get_field(ctx, field);
                values_equal(&value, expected)
            }
            GuardExpr::Ne(field, expected) => {
                let value = get_field(ctx, field);
                !values_equal(&value, expected)
            }
            GuardExpr::Gt(field, expected) => {
                let value = get_field(ctx, field);
                as_f64(&value).map(|v| v > *expected).unwrap_or(false)
            }
            GuardExpr::Ge(field, expected) => {
                let value = get_field(ctx, field);
                as_f64(&value).map(|v| v >= *expected).unwrap_or(false)
            }
            GuardExpr::Lt(field, expected) => {
                let value = get_field(ctx, field);
                as_f64(&value).map(|v| v < *expected).unwrap_or(false)
            }
            GuardExpr::Le(field, expected) => {
                let value = get_field(ctx, field);
                as_f64(&value).map(|v| v <= *expected).unwrap_or(false)
            }
            GuardExpr::And(left, right) => left.evaluate(ctx) && right.evaluate(ctx),
            GuardExpr::Or(left, right) => left.evaluate(ctx) || right.evaluate(ctx),
            GuardExpr::Not(inner) => !inner.evaluate(ctx),
        }
    }

    /// Returns every context path the expression references, in source order
    /// (without the `ctx.` prefix). A path referenced twice is listed twice.
    pub fn referenced_paths(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        self.collect_paths(&mut paths);
        paths
    }

    /// Returns the first referenced path (in source order, without the `ctx.`
    /// prefix) that is absent from `ctx`, or `None` if every path is present.
    ///
    /// All referenced paths are checked, not only the ones a short-circuiting
    /// evaluation would read, so the result does not depend on evaluation order.
    /// A key that is present with an explicit `null` value counts as present.
    pub fn first_missing_path(&self, ctx: &Value) -> Option<&str> {
        self.referenced_paths()
            .into_iter()
            .find(|path| !has_field(ctx, path))
    }

    fn collect_paths<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            GuardExpr::Truthy(field)
            | GuardExpr::Falsy(field)
            | GuardExpr::Eq(field, _)
            | GuardExpr::Ne(field, _)
            | GuardExpr::Gt(field, _)
            | GuardExpr::Ge(field, _)
            | GuardExpr::Lt(field, _)
            | GuardExpr::Le(field, _) => out.push(field.as_str()),
            GuardExpr::And(left, right) | GuardExpr::Or(left, right) => {
                left.collect_paths(out);
                right.collect_paths(out);
            }
            GuardExpr::Not(inner) => inner.collect_paths(out),
        }
    }
}

/// Returns true if every segment of the dotted `field` path exists in `ctx`.
fn has_field(ctx: &Value, field: &str) -> bool {
    let mut current = ctx;
    for part in field.split('.') {
        match current {
            Value::Object(map) => match map.get(part) {
                Some(next) => current = next,
                None => return false,
            },
            _ => return false,
        }
    }
    true
}

fn get_field(ctx: &Value, field: &str) -> Value {
    let parts: Vec<&str> = field.split('.').collect();
    let mut current = ctx;

    for part in parts {
        match current {
            Value::Object(map) => {
                current = map.get(part).unwrap_or(&Value::Null);
            }
            _ => return Value::Null,
        }
    }

    current.clone()
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .zip(b.as_f64())
            .map(|(a, b)| (a - b).abs() < f64::EPSILON)
            .unwrap_or(false),
        (Value::String(a), Value::String(b)) => a == b,
        _ => false,
    }
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Simple recursive descent parser for guard expressions.
struct Parser<'a> {
    input: &'a str,
    pos: usize,
    mode: GuardParseMode,
}

impl<'a> Parser<'a> {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(input: &'a str) -> Self {
        Self::with_mode(input, GuardParseMode::Strict)
    }

    fn with_mode(input: &'a str, mode: GuardParseMode) -> Self {
        Self {
            input,
            pos: 0,
            mode,
        }
    }

    fn parse_expr(&mut self) -> Result<GuardExpr, CoreError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<GuardExpr, CoreError> {
        let mut left = self.parse_and()?;
        self.skip_whitespace();

        while self.peek_str("||") {
            self.pos += 2;
            self.skip_whitespace();
            let right = self.parse_and()?;
            left = GuardExpr::Or(Box::new(left), Box::new(right));
            self.skip_whitespace();
        }

        Ok(left)
    }

    fn parse_and(&mut self) -> Result<GuardExpr, CoreError> {
        let mut left = self.parse_unary()?;
        self.skip_whitespace();

        while self.peek_str("&&") {
            self.pos += 2;
            self.skip_whitespace();
            let right = self.parse_unary()?;
            left = GuardExpr::And(Box::new(left), Box::new(right));
            self.skip_whitespace();
        }

        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<GuardExpr, CoreError> {
        self.skip_whitespace();

        if self.peek_char() == Some('!') {
            self.pos += 1;
            self.skip_whitespace();
            let inner = self.parse_unary()?; // Recursive to allow !!ctx.a
            return Ok(GuardExpr::Not(Box::new(inner)));
        }

        self.parse_primary()
    }

    fn parse_comparison(&mut self) -> Result<GuardExpr, CoreError> {
        self.skip_whitespace();
        let field = self.parse_field()?;
        self.skip_whitespace();

        // Check for comparison operator
        if self.peek_str("==") {
            self.pos += 2;
            self.skip_whitespace();
            let value = self.parse_value()?;
            return Ok(GuardExpr::Eq(field, value));
        }

        if self.peek_str("!=") {
            self.pos += 2;
            self.skip_whitespace();
            let value = self.parse_value()?;
            return Ok(GuardExpr::Ne(field, value));
        }

        if self.peek_str(">=") {
            self.pos += 2;
            self.skip_whitespace();
            let num = self.parse_number()?;
            return Ok(GuardExpr::Ge(field, num));
        }

        if self.peek_str("<=") {
            self.pos += 2;
            self.skip_whitespace();
            let num = self.parse_number()?;
            return Ok(GuardExpr::Le(field, num));
        }

        if self.peek_char() == Some('>') {
            self.pos += 1;
            self.skip_whitespace();
            let num = self.parse_number()?;
            return Ok(GuardExpr::Gt(field, num));
        }

        if self.peek_char() == Some('<') {
            self.pos += 1;
            self.skip_whitespace();
            let num = self.parse_number()?;
            return Ok(GuardExpr::Lt(field, num));
        }

        // No operator, just truthy check
        Ok(GuardExpr::Truthy(field))
    }

    fn parse_primary(&mut self) -> Result<GuardExpr, CoreError> {
        self.skip_whitespace();

        // Handle parenthesized expressions
        if self.peek_char() == Some('(') {
            self.pos += 1;
            let expr = self.parse_expr()?;
            self.skip_whitespace();
            if self.peek_char() != Some(')') {
                return Err(CoreError::InvalidGuard {
                    reason: "expected ')'".to_string(),
                });
            }
            self.pos += 1;
            return Ok(expr);
        }

        self.parse_comparison()
    }

    fn parse_field(&mut self) -> Result<String, CoreError> {
        let start = self.pos;

        // Expect "ctx." prefix
        if !self.peek_str("ctx.") {
            return Err(CoreError::InvalidGuard {
                reason: "field must start with 'ctx.'".to_string(),
            });
        }
        self.pos += 4;

        // Parse field name (including nested dots)
        while let Some(c) = self.peek_char() {
            if c.is_alphanumeric() || c == '_' || c == '.' {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }

        let field = self.slice(start + 4..self.pos)?;
        if field.is_empty() {
            return Err(CoreError::InvalidGuard {
                reason: "empty field name".to_string(),
            });
        }
        if self.mode == GuardParseMode::Strict && field.split('.').any(|seg| seg.is_empty()) {
            return Err(CoreError::InvalidGuard {
                reason: format!("invalid field path 'ctx.{}': empty path segment", field),
            });
        }

        Ok(field.to_string())
    }

    fn parse_value(&mut self) -> Result<Value, CoreError> {
        self.skip_whitespace();

        // Try to parse as JSON value
        let rest = self.rest()?;

        // Boolean
        if rest.starts_with("true") {
            self.pos += 4;
            return Ok(Value::Bool(true));
        }
        if rest.starts_with("false") {
            self.pos += 5;
            return Ok(Value::Bool(false));
        }
        if rest.starts_with("null") {
            self.pos += 4;
            return Ok(Value::Null);
        }

        // String
        if rest.starts_with('"') {
            return self.parse_string_value();
        }

        // Number
        // A literal too large for an f64 parses to infinity, which no JSON
        // number holds. Only `==`/`!=` literals become JSON values, and
        // PUT_MACHINE panicked on them, so no stored guard has one. Ordering
        // comparisons keep the f64 (infinity included): they always accepted
        // it, and stored definitions may rely on that.
        let num = self.parse_number()?;
        serde_json::Number::from_f64(num)
            .map(Value::Number)
            .ok_or_else(|| CoreError::InvalidGuard {
                reason: format!("number out of range: {num}"),
            })
    }

    fn parse_string_value(&mut self) -> Result<Value, CoreError> {
        if self.peek_char() != Some('"') {
            return Err(CoreError::InvalidGuard {
                reason: "expected string".to_string(),
            });
        }
        let quote_start = self.pos;
        self.pos += 1;
        let content_start = self.pos;

        while let Some(c) = self.peek_char() {
            if c == '"' {
                let value = match self.mode {
                    GuardParseMode::Strict => {
                        let raw = self.slice(quote_start..self.pos + 1)?;
                        serde_json::from_str::<String>(raw).map_err(|e| {
                            CoreError::InvalidGuard {
                                reason: format!("invalid string literal: {}", e),
                            }
                        })?
                    }
                    GuardParseMode::Legacy => self.slice(content_start..self.pos)?.to_string(),
                };
                self.pos += 1;
                return Ok(Value::String(value));
            }
            if c == '\\' {
                // skip the backslash, then the escaped char by its width, so a
                // multi-byte escaped char can't leave `pos` mid-character.
                self.pos += 1;
                if let Some(esc) = self.peek_char() {
                    self.pos += esc.len_utf8();
                }
            } else {
                self.pos += c.len_utf8();
            }
        }

        Err(CoreError::InvalidGuard {
            reason: "unterminated string".to_string(),
        })
    }

    fn parse_number(&mut self) -> Result<f64, CoreError> {
        self.skip_whitespace();
        let start = self.pos;

        // Optional negative sign
        if self.peek_char() == Some('-') {
            self.pos += 1;
        }

        // Integer part
        while let Some(c) = self.peek_char() {
            if c.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }

        // Optional decimal part
        if self.peek_char() == Some('.') {
            self.pos += 1;
            while let Some(c) = self.peek_char() {
                if c.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }

        let num_str = self.slice(start..self.pos)?;
        num_str.parse::<f64>().map_err(|_| CoreError::InvalidGuard {
            reason: format!("invalid number: '{}'", num_str),
        })
    }

    fn skip_whitespace(&mut self) {
        while let Some(c) = self.peek_char() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn slice(&self, range: std::ops::Range<usize>) -> Result<&'a str, CoreError> {
        self.input
            .get(range)
            .ok_or_else(|| CoreError::InvalidGuard {
                reason: "internal parser error: slice not on UTF-8 char boundary".to_string(),
            })
    }

    fn rest(&self) -> Result<&'a str, CoreError> {
        self.input
            .get(self.pos..)
            .ok_or_else(|| CoreError::InvalidGuard {
                reason: "internal parser error: cursor not on UTF-8 char boundary".to_string(),
            })
    }

    fn peek_char(&self) -> Option<char> {
        // char-boundary-safe: `.get` yields None (not a panic) if `pos` ever lands
        // mid-char; the advance methods keep `pos` on a boundary.
        self.input.get(self.pos..).and_then(|s| s.chars().next())
    }

    fn peek_str(&self, s: &str) -> bool {
        self.input
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(s))
    }
}

/// Guard evaluator with caching.
pub struct GuardEvaluator;

impl GuardEvaluator {
    /// Evaluates a guard expression against context.
    pub fn evaluate(guard: &GuardExpr, ctx: &Value) -> bool {
        guard.evaluate(ctx)
    }

    /// Evaluates an optional guard (None = always true).
    pub fn evaluate_opt(guard: Option<&GuardExpr>, ctx: &Value) -> bool {
        guard.map(|g| g.evaluate(ctx)).unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// docs/concepts/valid-time.md: epoch-millisecond valid times compare
    /// exactly in guards; ISO-8601 strings never satisfy an ordering.
    #[test]
    fn epoch_millis_compare_and_iso_strings_do_not() {
        let guard = GuardExpr::parse("ctx.valid_from >= 1704067200000").unwrap();
        assert!(guard.evaluate(&json!({"valid_from": 1_704_067_200_000_i64})));
        assert!(!guard.evaluate(&json!({"valid_from": 1_704_067_199_999_i64})));
        assert!(!guard.evaluate(&json!({"valid_from": "2024-06-01T00:00:00Z"})));
        assert!(!guard.evaluate(&json!({})));
    }

    #[test]
    fn test_truthy_check() {
        let guard = GuardExpr::parse("ctx.enabled").unwrap();
        assert!(guard.evaluate(&json!({"enabled": true})));
        assert!(!guard.evaluate(&json!({"enabled": false})));
        assert!(!guard.evaluate(&json!({"enabled": null})));
        assert!(!guard.evaluate(&json!({})));
    }

    #[test]
    fn test_equality() {
        let guard = GuardExpr::parse("ctx.status == \"active\"").unwrap();
        assert!(guard.evaluate(&json!({"status": "active"})));
        assert!(!guard.evaluate(&json!({"status": "inactive"})));
    }

    #[test]
    fn test_multibyte_input_does_not_panic() {
        // Regression: the hand-rolled parser advanced `pos` by 1 byte per
        // char, so a multi-byte char (via is_alphanumeric / is_whitespace / a string
        // literal) left `pos` mid-character and the next str-slice panicked. The parser
        // now advances by `char::len_utf8`, so untrusted guard strings with multi-byte
        // content parse (or error) without panicking.
        // Multi-byte string literal:
        let guard = GuardExpr::parse("ctx.status == \"café\"").unwrap();
        assert!(guard.evaluate(&json!({"status": "café"})));
        assert!(!guard.evaluate(&json!({"status": "cafe"})));
        // Multi-byte field name (is_alphanumeric is true for 'é'):
        let guard = GuardExpr::parse("ctx.café == 1").unwrap();
        assert!(guard.evaluate(&json!({"café": 1})));
        // Multi-byte whitespace (U+00A0) parses and evaluates cleanly:
        let guard = GuardExpr::parse("ctx.a\u{00A0}==\u{00A0}1").unwrap();
        assert!(guard.evaluate(&json!({ "a": 1 })));
        assert!(!guard.evaluate(&json!({ "a": 2 })));
        // Multi-byte char after backslash escape does not land mid-char;
        // unrecognized escapes fail loudly without panicking.
        assert!(matches!(
            GuardExpr::parse("ctx.s == \"a\\éb\""),
            Err(CoreError::InvalidGuard { .. })
        ));
        assert!(matches!(
            GuardExpr::parse("ctx.s == \"a\\🎉b\""),
            Err(CoreError::InvalidGuard { .. })
        ));
        // Valid escaped backslash followed by multi-byte char decodes properly:
        let guard = GuardExpr::parse("ctx.s == \"a\\\\éb\"").unwrap();
        assert!(guard.evaluate(&json!({ "s": "a\\éb" })));
        let guard = GuardExpr::parse("ctx.s == \"a\\\\🎉b\"").unwrap();
        assert!(guard.evaluate(&json!({ "s": "a\\🎉b" })));
        // Trailing backslash at EOF is rejected cleanly without panicking:
        assert!(GuardExpr::parse("ctx.s == \"abc\\").is_err());
    }

    #[test]
    fn test_string_literal_escape_decoding() {
        let guard = GuardExpr::parse(r#"ctx.s == "a\"b\\c\nd\te""#).unwrap();
        assert!(guard.evaluate(&json!({ "s": "a\"b\\c\nd\te" })));

        let guard = GuardExpr::parse(r#"ctx.s == "caf\u00E9""#).unwrap();
        assert!(guard.evaluate(&json!({ "s": "café" })));

        assert!(matches!(
            GuardExpr::parse(r#"ctx.s == "\q""#),
            Err(CoreError::InvalidGuard { .. })
        ));
        assert!(matches!(
            GuardExpr::parse(r#"ctx.s == "\u12""#),
            Err(CoreError::InvalidGuard { .. })
        ));
    }

    #[test]
    fn test_mid_char_cursor_returns_invalid_guard() {
        let mut parser = Parser::new("é");
        parser.pos = 1;
        assert!(matches!(parser.rest(), Err(CoreError::InvalidGuard { .. })));
        assert!(matches!(
            parser.slice(1..2),
            Err(CoreError::InvalidGuard { .. })
        ));
    }

    #[test]
    fn test_numeric_comparison() {
        let guard = GuardExpr::parse("ctx.amount > 100").unwrap();
        assert!(guard.evaluate(&json!({"amount": 150})));
        assert!(!guard.evaluate(&json!({"amount": 50})));
        assert!(!guard.evaluate(&json!({"amount": 100})));

        let guard = GuardExpr::parse("ctx.amount >= 100").unwrap();
        assert!(guard.evaluate(&json!({"amount": 100})));
    }

    #[test]
    fn test_logical_and() {
        let guard = GuardExpr::parse("ctx.a && ctx.b").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": true})));
        assert!(!guard.evaluate(&json!({"a": true, "b": false})));
        assert!(!guard.evaluate(&json!({"a": false, "b": true})));
    }

    #[test]
    fn test_logical_or() {
        let guard = GuardExpr::parse("ctx.a || ctx.b").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": false})));
        assert!(guard.evaluate(&json!({"a": false, "b": true})));
        assert!(!guard.evaluate(&json!({"a": false, "b": false})));
    }

    #[test]
    fn test_nested_field() {
        let guard = GuardExpr::parse("ctx.order.paid").unwrap();
        assert!(guard.evaluate(&json!({"order": {"paid": true}})));
        assert!(!guard.evaluate(&json!({"order": {"paid": false}})));
        assert!(!guard.evaluate(&json!({"order": {}})));
    }

    #[test]
    fn test_complex_expression() {
        let guard = GuardExpr::parse("ctx.enabled && ctx.amount > 0 || ctx.override").unwrap();
        assert!(guard.evaluate(&json!({"enabled": true, "amount": 10, "override": false})));
        assert!(guard.evaluate(&json!({"enabled": false, "amount": 0, "override": true})));
        assert!(!guard.evaluate(&json!({"enabled": false, "amount": 0, "override": false})));
    }

    #[test]
    fn test_not() {
        let guard = GuardExpr::parse("!ctx.disabled").unwrap();
        assert!(guard.evaluate(&json!({"disabled": false})));
        assert!(!guard.evaluate(&json!({"disabled": true})));
    }

    #[test]
    fn test_inequality() {
        let guard = GuardExpr::parse("ctx.status != \"inactive\"").unwrap();
        assert!(guard.evaluate(&json!({"status": "active"})));
        assert!(!guard.evaluate(&json!({"status": "inactive"})));
    }

    #[test]
    fn test_less_than() {
        let guard = GuardExpr::parse("ctx.count < 10").unwrap();
        assert!(guard.evaluate(&json!({"count": 5})));
        assert!(!guard.evaluate(&json!({"count": 10})));
        assert!(!guard.evaluate(&json!({"count": 15})));
    }

    #[test]
    fn test_less_than_or_equal() {
        let guard = GuardExpr::parse("ctx.count <= 10").unwrap();
        assert!(guard.evaluate(&json!({"count": 5})));
        assert!(guard.evaluate(&json!({"count": 10})));
        assert!(!guard.evaluate(&json!({"count": 15})));
    }

    #[test]
    fn test_equality_with_number() {
        let guard = GuardExpr::parse("ctx.count == 42").unwrap();
        assert!(guard.evaluate(&json!({"count": 42})));
        assert!(!guard.evaluate(&json!({"count": 41})));
    }

    #[test]
    fn test_equality_with_boolean() {
        let guard = GuardExpr::parse("ctx.flag == true").unwrap();
        assert!(guard.evaluate(&json!({"flag": true})));
        assert!(!guard.evaluate(&json!({"flag": false})));

        let guard = GuardExpr::parse("ctx.flag == false").unwrap();
        assert!(guard.evaluate(&json!({"flag": false})));
        assert!(!guard.evaluate(&json!({"flag": true})));
    }

    #[test]
    fn test_equality_with_null() {
        let guard = GuardExpr::parse("ctx.value == null").unwrap();
        assert!(guard.evaluate(&json!({"value": null})));
        assert!(!guard.evaluate(&json!({"value": 123})));
    }

    #[test]
    fn test_negative_number() {
        let guard = GuardExpr::parse("ctx.temp > -10").unwrap();
        assert!(guard.evaluate(&json!({"temp": 5})));
        assert!(guard.evaluate(&json!({"temp": 0})));
        assert!(!guard.evaluate(&json!({"temp": -15})));
    }

    #[test]
    fn test_decimal_number() {
        let guard = GuardExpr::parse("ctx.rate >= 0.5").unwrap();
        assert!(guard.evaluate(&json!({"rate": 0.5})));
        assert!(guard.evaluate(&json!({"rate": 1.0})));
        assert!(!guard.evaluate(&json!({"rate": 0.3})));
    }

    #[test]
    fn test_deeply_nested_field() {
        let guard = GuardExpr::parse("ctx.order.customer.verified").unwrap();
        assert!(guard.evaluate(&json!({"order": {"customer": {"verified": true}}})));
        assert!(!guard.evaluate(&json!({"order": {"customer": {"verified": false}}})));
    }

    #[test]
    fn test_missing_nested_field() {
        let guard = GuardExpr::parse("ctx.order.customer.verified").unwrap();
        // Missing intermediate field should return null/false
        assert!(!guard.evaluate(&json!({"order": {}})));
        assert!(!guard.evaluate(&json!({})));
    }

    #[test]
    fn test_parentheses_with_not() {
        let guard = GuardExpr::parse("!(ctx.a && ctx.b)").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": false})));
        assert!(guard.evaluate(&json!({"a": false, "b": true})));
        assert!(!guard.evaluate(&json!({"a": true, "b": true})));
    }

    #[test]
    fn test_general_parentheses() {
        // Without parentheses: ctx.a || ctx.b && ctx.c means ctx.a || (ctx.b && ctx.c)
        // With parentheses: (ctx.a || ctx.b) && ctx.c changes precedence
        let guard = GuardExpr::parse("(ctx.a || ctx.b) && ctx.c").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": false, "c": true})));
        assert!(guard.evaluate(&json!({"a": false, "b": true, "c": true})));
        assert!(!guard.evaluate(&json!({"a": true, "b": true, "c": false}))); // c=false fails
        assert!(!guard.evaluate(&json!({"a": false, "b": false, "c": true}))); // both a,b false
    }

    #[test]
    fn test_nested_parentheses() {
        let guard = GuardExpr::parse("((ctx.a || ctx.b) && ctx.c) || ctx.d").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": false, "c": true, "d": false})));
        assert!(guard.evaluate(&json!({"a": false, "b": false, "c": false, "d": true})));
        assert!(!guard.evaluate(&json!({"a": false, "b": false, "c": true, "d": false})));
    }

    #[test]
    fn test_parentheses_with_comparison() {
        let guard = GuardExpr::parse("(ctx.a > 10 || ctx.b < 5) && ctx.c").unwrap();
        assert!(guard.evaluate(&json!({"a": 15, "b": 10, "c": true})));
        assert!(guard.evaluate(&json!({"a": 5, "b": 3, "c": true})));
        assert!(!guard.evaluate(&json!({"a": 15, "b": 10, "c": false})));
    }

    #[test]
    fn test_double_not() {
        let guard = GuardExpr::parse("!!ctx.a").unwrap();
        assert!(guard.evaluate(&json!({"a": true})));
        assert!(!guard.evaluate(&json!({"a": false})));
    }

    #[test]
    fn test_complex_and_or_chain() {
        // && has higher precedence than ||
        // ctx.a && ctx.b || ctx.c is parsed as (ctx.a && ctx.b) || ctx.c
        // Use explicit parentheses to change: ctx.a && (ctx.b || ctx.c)
        let guard = GuardExpr::parse("ctx.a && ctx.b || ctx.c").unwrap();
        assert!(guard.evaluate(&json!({"a": true, "b": true, "c": false})));
        assert!(guard.evaluate(&json!({"a": false, "b": false, "c": true})));
        assert!(!guard.evaluate(&json!({"a": true, "b": false, "c": false})));
    }

    #[test]
    fn test_truthy_values() {
        let guard = GuardExpr::parse("ctx.value").unwrap();

        // Truthy
        assert!(guard.evaluate(&json!({"value": true})));
        assert!(guard.evaluate(&json!({"value": 1})));
        assert!(guard.evaluate(&json!({"value": "non-empty"})));
        assert!(guard.evaluate(&json!({"value": [1]})));
        assert!(guard.evaluate(&json!({"value": {"key": "val"}})));

        // Falsy
        assert!(!guard.evaluate(&json!({"value": false})));
        assert!(!guard.evaluate(&json!({"value": 0})));
        assert!(!guard.evaluate(&json!({"value": ""})));
        assert!(!guard.evaluate(&json!({"value": []})));
        assert!(!guard.evaluate(&json!({"value": {}})));
        assert!(!guard.evaluate(&json!({"value": null})));
    }

    #[test]
    fn test_parse_empty_expression() {
        let result = GuardExpr::parse("");
        assert!(result.is_err());

        let result = GuardExpr::parse("   ");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_invalid_field_prefix() {
        let result = GuardExpr::parse("foo.bar");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_empty_field_name() {
        let result = GuardExpr::parse("ctx.");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_unclosed_parenthesis() {
        let result = GuardExpr::parse("!(ctx.a && ctx.b");
        assert!(result.is_err());

        let result = GuardExpr::parse("(ctx.a && ctx.b");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_unterminated_string() {
        let result = GuardExpr::parse("ctx.name == \"unclosed");
        assert!(result.is_err());
    }

    /// A literal too large for an f64 parses to infinity. As an `==`/`!=`
    /// value it cannot become a JSON number: rejected, not a panic (found by
    /// the `guard_parse_eval` fuzz target).
    #[test]
    fn test_equality_with_out_of_range_number_is_invalid() {
        let huge = format!("1{}", "0".repeat(400));
        for guard in [
            format!("ctx.value == {huge}"),
            format!("ctx.value != -{huge}"),
            format!("ctx.a && ctx.value == {huge}.5"),
        ] {
            for mode in [GuardParseMode::Strict, GuardParseMode::Legacy] {
                match GuardExpr::parse_with_mode(&guard, mode) {
                    Err(CoreError::InvalidGuard { reason }) => {
                        assert!(reason.contains("out of range"), "{reason}")
                    }
                    other => panic!("{mode:?} {guard}: {other:?}"),
                }
            }
        }
    }

    /// Ordering comparisons always accepted such a literal (as infinity), so
    /// stored definitions may hold one: they must still load.
    #[test]
    fn test_ordering_with_out_of_range_number_still_parses() {
        let huge = format!("1{}", "0".repeat(400));
        for mode in [GuardParseMode::Strict, GuardParseMode::Legacy] {
            let below = GuardExpr::parse_with_mode(&format!("ctx.value < {huge}"), mode).unwrap();
            let above = GuardExpr::parse_with_mode(&format!("ctx.value > -{huge}"), mode).unwrap();
            let ctx = json!({"value": 1e300});
            assert!(GuardEvaluator::evaluate(&below, &ctx), "{mode:?}");
            assert!(GuardEvaluator::evaluate(&above, &ctx), "{mode:?}");
        }
    }

    #[test]
    fn test_parse_invalid_number() {
        let result = GuardExpr::parse("ctx.value > abc");
        assert!(result.is_err());
    }

    #[test]
    fn test_guard_evaluator_helper() {
        let guard = GuardExpr::parse("ctx.ok").unwrap();
        let ctx = json!({"ok": true});

        assert!(GuardEvaluator::evaluate(&guard, &ctx));
        assert!(GuardEvaluator::evaluate_opt(Some(&guard), &ctx));
        assert!(GuardEvaluator::evaluate_opt(None, &ctx)); // None means always true
    }

    #[test]
    fn test_comparison_with_non_numeric() {
        let guard = GuardExpr::parse("ctx.value > 10").unwrap();
        // String value should fail numeric comparison
        assert!(!guard.evaluate(&json!({"value": "not a number"})));
        assert!(!guard.evaluate(&json!({"value": null})));
    }

    #[test]
    fn test_referenced_paths_in_source_order() {
        let guard = GuardExpr::parse("(ctx.a || !ctx.b.c) && ctx.d != \"x\" && ctx.e > 1").unwrap();
        assert_eq!(guard.referenced_paths(), vec!["a", "b.c", "d", "e"]);
    }

    #[test]
    fn test_first_missing_path() {
        let guard = GuardExpr::parse("!ctx.blocked").unwrap();
        assert_eq!(guard.first_missing_path(&json!({})), Some("blocked"));
        assert_eq!(guard.first_missing_path(&json!({"blocked": false})), None);
        // An explicit null is present, not missing.
        assert_eq!(guard.first_missing_path(&json!({"blocked": null})), None);
        // A non-object context has no fields.
        assert_eq!(guard.first_missing_path(&json!(null)), Some("blocked"));

        // Nested: a missing intermediate, or a non-object intermediate, is missing.
        let guard = GuardExpr::parse("ctx.order.paid").unwrap();
        assert_eq!(guard.first_missing_path(&json!({})), Some("order.paid"));
        assert_eq!(
            guard.first_missing_path(&json!({"order": 5})),
            Some("order.paid")
        );
        assert_eq!(
            guard.first_missing_path(&json!({"order": {"paid": true}})),
            None
        );

        // Every path is checked, even one a short-circuit would skip.
        let guard = GuardExpr::parse("ctx.a || ctx.b").unwrap();
        assert_eq!(guard.first_missing_path(&json!({"a": true})), Some("b"));
    }

    #[test]
    fn test_not_with_comparison() {
        let guard = GuardExpr::parse("!(ctx.amount > 100)").unwrap();
        assert!(guard.evaluate(&json!({"amount": 50})));
        assert!(!guard.evaluate(&json!({"amount": 150})));
    }

    #[test]
    fn test_legacy_mode_preserves_raw_backslashes() {
        // Legacy mode preserves pre-upgrade literal backslash semantics
        // so stored machines.json and WAL definitions never break or change meaning.
        let win_path =
            GuardExpr::parse_with_mode(r#"ctx.path == "C:\dir""#, GuardParseMode::Legacy)
                .expect("legacy mode accepts unescaped backslash");
        assert!(win_path.evaluate(&json!({ "path": r"C:\dir" })));

        let raw_esc = GuardExpr::parse_with_mode(r#"ctx.s == "a\nb""#, GuardParseMode::Legacy)
            .expect("legacy mode preserves raw \\n");
        assert!(raw_esc.evaluate(&json!({ "s": r"a\nb" })));
        assert!(!raw_esc.evaluate(&json!({ "s": "a\nb" })));

        // Strict mode rejects invalid escapes and decodes \n to newline.
        assert!(matches!(
            GuardExpr::parse(r#"ctx.path == "C:\dir""#),
            Err(CoreError::InvalidGuard { .. })
        ));
        let decoded = GuardExpr::parse(r#"ctx.s == "a\nb""#).unwrap();
        assert!(decoded.evaluate(&json!({ "s": "a\nb" })));
    }

    #[test]
    fn test_strict_mode_rejects_empty_path_segments() {
        for expr in ["ctx.a.", "ctx.a..b", "ctx..a", "ctx.a..b == 1"] {
            let err = GuardExpr::parse(expr).unwrap_err();
            match err {
                CoreError::InvalidGuard { reason } => assert!(
                    reason.contains("empty path segment"),
                    "unexpected reason for {expr}: {reason}"
                ),
                other => panic!("expected InvalidGuard for {expr}, got {other:?}"),
            }
            // Persisted pre-upgrade definitions still recover under Legacy mode.
            assert!(GuardExpr::parse_with_mode(expr, GuardParseMode::Legacy).is_ok());
        }
    }
}
