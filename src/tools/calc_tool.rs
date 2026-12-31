use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_EXPR_LEN: usize = 2048;
const MAX_VALUES_LEN: usize = 10_000;
const MAX_AST_DEPTH: usize = 64;

#[derive(Deserialize)]
struct PureCalcArgs {
    expression: String,
    #[serde(default)]
    values: Vec<f64>,
}

pub fn eval_pure_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "expression": {
                "type": "string",
                "description": "Pure mathematical expression (+, -, *, /, %, ^, parentheses, sqrt, abs, ln, exp, sin, cos, sum, mean, var, std, pi, e)"
            },
            "values": {
                "type": "array",
                "items": { "type": "number" },
                "description": "Optional numeric array binding n, sum, mean, var, std"
            }
        },
        "required": ["expression"]
    })
}

/// Council モードの ````calc```` ブロック（JSON または数式文字列）から呼び出すラッパ
pub fn exec_eval_pure_raw(raw_text: &str) -> Result<String> {
    let trimmed = raw_text.trim();
    if trimmed.starts_with('{') {
        let val: Value =
            serde_json::from_str(trimmed).context("invalid JSON in `calc` proposal block")?;
        exec_eval_pure(val)
    } else {
        exec_eval_pure(json!({ "expression": trimmed }))
    }
}

/// 副作用ゼロの純粋計算（無条件 Tier-1 自動承認）
pub fn exec_eval_pure(args: Value) -> Result<String> {
    let parsed: PureCalcArgs =
        serde_json::from_value(args).context("invalid eval_pure arguments")?;
    if parsed.expression.trim().is_empty() {
        bail!("expression must not be empty");
    }
    if parsed.expression.len() > MAX_EXPR_LEN {
        bail!("expression exceeds maximum length ({MAX_EXPR_LEN} bytes)");
    }
    if parsed.values.len() > MAX_VALUES_LEN {
        bail!("values array exceeds maximum length ({MAX_VALUES_LEN})");
    }

    let n = parsed.values.len() as f64;
    let sum: f64 = parsed.values.iter().copied().sum();
    let mean = if n > 0.0 { sum / n } else { 0.0 };
    let var = if n > 0.0 {
        parsed
            .values
            .iter()
            .map(|x| (x - mean).powi(2))
            .sum::<f64>()
            / n
    } else {
        0.0
    };
    let std = var.sqrt();

    let vars = [
        ("pi", std::f64::consts::PI),
        ("e", std::f64::consts::E),
        ("n", n),
        ("sum", sum),
        ("mean", mean),
        ("var", var),
        ("std", std),
    ];

    let mut parser = ExprParser {
        bytes: parsed.expression.as_bytes(),
        pos: 0,
        vars: &vars,
    };
    let result = parser.parse_expr(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        bail!("unexpected trailing token at byte {}", parser.pos);
    }
    if !result.is_finite() {
        bail!("non-finite calculation result (NaN or Infinity)");
    }

    println!(
        "[TIER-1 PURE COMPUTATION AUTO-APPROVED] expr=`{}` (dataset_len={}) -> {}",
        parsed.expression.trim(),
        parsed.values.len(),
        result
    );
    Ok(format!("result: {result}"))
}

struct ExprParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    vars: &'a [(&'static str, f64)],
}

impl<'a> ExprParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self, depth: usize) -> Result<f64> {
        if depth > MAX_AST_DEPTH {
            bail!("expression nesting too deep");
        }
        let mut lhs = self.parse_term(depth + 1)?;
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                break;
            }
            match self.bytes[self.pos] {
                b'+' => {
                    self.pos += 1;
                    lhs += self.parse_term(depth + 1)?;
                }
                b'-' => {
                    self.pos += 1;
                    lhs -= self.parse_term(depth + 1)?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_term(&mut self, depth: usize) -> Result<f64> {
        let mut lhs = self.parse_power(depth + 1)?;
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                break;
            }
            match self.bytes[self.pos] {
                b'*' => {
                    self.pos += 1;
                    lhs *= self.parse_power(depth + 1)?;
                }
                b'/' => {
                    self.pos += 1;
                    let rhs = self.parse_power(depth + 1)?;
                    if rhs == 0.0 {
                        bail!("division by zero");
                    }
                    lhs /= rhs;
                }
                b'%' => {
                    self.pos += 1;
                    let rhs = self.parse_power(depth + 1)?;
                    if rhs == 0.0 {
                        bail!("modulo by zero");
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_power(&mut self, depth: usize) -> Result<f64> {
        let base = self.parse_unary(depth + 1)?;
        self.skip_ws();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'^' {
            self.pos += 1;
            let exp = self.parse_power(depth + 1)?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self, depth: usize) -> Result<f64> {
        self.skip_ws();
        if self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'+' {
                self.pos += 1;
                return self.parse_unary(depth + 1);
            }
            if self.bytes[self.pos] == b'-' {
                self.pos += 1;
                return Ok(-self.parse_unary(depth + 1)?);
            }
        }
        self.parse_primary(depth + 1)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<f64> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            bail!("unexpected end of expression");
        }
        if self.bytes[self.pos] == b'(' {
            self.pos += 1;
            let v = self.parse_expr(depth + 1)?;
            self.skip_ws();
            if self.pos >= self.bytes.len() || self.bytes[self.pos] != b')' {
                bail!("missing closing parenthesis");
            }
            self.pos += 1;
            return Ok(v);
        }

        let start = self.pos;
        if self.bytes[start].is_ascii_digit() || self.bytes[start] == b'.' {
            while self.pos < self.bytes.len()
                && (self.bytes[self.pos].is_ascii_digit()
                    || matches!(self.bytes[self.pos], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                if matches!(self.bytes[self.pos], b'+' | b'-')
                    && !matches!(self.bytes[self.pos - 1], b'e' | b'E')
                {
                    break;
                }
                self.pos += 1;
            }
            let s = std::str::from_utf8(&self.bytes[start..self.pos])?;
            return s.parse::<f64>().context("invalid number literal");
        }

        if self.bytes[start].is_ascii_alphabetic() || self.bytes[start] == b'_' {
            while self.pos < self.bytes.len()
                && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
            {
                self.pos += 1;
            }
            let ident = std::str::from_utf8(&self.bytes[start..self.pos])?.to_ascii_lowercase();
            self.skip_ws();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'(' {
                self.pos += 1;
                let arg = self.parse_expr(depth + 1)?;
                self.skip_ws();
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != b')' {
                    bail!("missing `)` after function `{ident}`");
                }
                self.pos += 1;
                return match ident.as_str() {
                    "sqrt" => Ok(arg.sqrt()),
                    "abs" => Ok(arg.abs()),
                    "ln" => Ok(arg.ln()),
                    "exp" => Ok(arg.exp()),
                    "sin" => Ok(arg.sin()),
                    "cos" => Ok(arg.cos()),
                    _ => bail!("unknown pure function `{ident}`"),
                };
            }
            for &(k, val) in self.vars {
                if k == ident {
                    return Ok(val);
                }
            }
            bail!("unknown identifier `{ident}`");
        }

        bail!("unexpected character `{}`", self.bytes[start] as char)
    }
}
