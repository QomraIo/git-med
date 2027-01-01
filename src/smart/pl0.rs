use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

/// Maximum recursive nesting depth permitted in a PL0 expression (stack-overflow DoS guard).
pub const MAX_PL0_DEPTH: usize = 128;

/// Hand-written LL(1) recursive-descent PL0 boolean algebra AST (zero `eval()`).
///
/// Normative SMART v0.1.0-rc Grammar:
/// ```text
/// expr     := or_expr EOF
/// or_expr  := xor_expr ( "or" xor_expr )*
/// xor_expr := and_expr ( "xor" and_expr )*
/// and_expr := not_expr ( "and" not_expr )*
/// not_expr := "not" not_expr | atom
/// atom     := INT | IDENT | "(" or_expr ")"
/// ```
/// Precedence (high -> low): `(...)` > `not` (right-assoc) > `and` > `xor` > `or` (left-assoc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pl0Expr {
    ClassId(i64),
    CompositeRef(String),
    Not(Box<Pl0Expr>),
    And(Box<Pl0Expr>, Box<Pl0Expr>),
    Xor(Box<Pl0Expr>, Box<Pl0Expr>),
    Or(Box<Pl0Expr>, Box<Pl0Expr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pl0Error {
    pub position: usize,
    pub message: String,
}

impl fmt::Display for Pl0Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PL0 error at byte {}: {}", self.position, self.message)
    }
}

impl std::error::Error for Pl0Error {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    LParen,
    RParen,
    Not,
    And,
    Xor,
    Or,
    Int(i64),
    Ident(String),
}

#[derive(Debug, Clone)]
struct Token {
    pos: usize,
    kind: TokenKind,
}

/// Returns `true` if `key` is a valid PL0 composite identifier:
/// starts with `[A-Za-z_]`, remaining chars `[A-Za-z0-9_-]`, and not a PL0 keyword.
pub fn is_valid_composite_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || matches!(key, "not" | "and" | "xor" | "or") {
        return false;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn tokenize(input: &str) -> Result<Vec<Token>, Pl0Error> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'(' {
            tokens.push(Token {
                pos: i,
                kind: TokenKind::LParen,
            });
            i += 1;
            continue;
        }
        if b == b')' {
            tokens.push(Token {
                pos: i,
                kind: TokenKind::RParen,
            });
            i += 1;
            continue;
        }
        // Reject leading '-' (negative integers like `-1` are forbidden in PL0)
        if b == b'-' {
            return Err(Pl0Error {
                position: i,
                message: "unexpected '-' (negative class IDs and leading hyphens are not permitted in PL0)"
                    .to_string(),
            });
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            let word = &input[start..i];
            let kind = match word {
                "not" => TokenKind::Not,
                "and" => TokenKind::And,
                "xor" => TokenKind::Xor,
                "or" => TokenKind::Or,
                _ if word.bytes().all(|c| c.is_ascii_digit()) => {
                    let val = word.parse::<i64>().map_err(|e| Pl0Error {
                        position: start,
                        message: format!("invalid integer class ID '{word}': {e}"),
                    })?;
                    TokenKind::Int(val)
                }
                _ if word.as_bytes()[0].is_ascii_digit() => {
                    return Err(Pl0Error {
                        position: start,
                        message: format!(
                            "invalid token '{word}': identifiers cannot start with a digit"
                        ),
                    });
                }
                _ => TokenKind::Ident(word.to_string()),
            };
            tokens.push(Token { pos: start, kind });
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        return Err(Pl0Error {
            position: i,
            message: format!("unexpected character '{ch}'"),
        });
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    cursor: usize,
    input_len: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.cursor)
    }

    fn next(&mut self) -> Option<Token> {
        if self.cursor < self.tokens.len() {
            let t = self.tokens[self.cursor].clone();
            self.cursor += 1;
            Some(t)
        } else {
            None
        }
    }

    fn enter_depth(&mut self, pos: usize) -> Result<(), Pl0Error> {
        self.depth += 1;
        if self.depth > MAX_PL0_DEPTH {
            return Err(Pl0Error {
                position: pos,
                message: format!("PL0 expression exceeds maximum nesting depth ({MAX_PL0_DEPTH})"),
            });
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_or(&mut self) -> Result<Pl0Expr, Pl0Error> {
        let mut lhs = self.parse_xor()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Or)) {
            self.next();
            let rhs = self.parse_xor()?;
            lhs = Pl0Expr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_xor(&mut self) -> Result<Pl0Expr, Pl0Error> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Xor)) {
            self.next();
            let rhs = self.parse_and()?;
            lhs = Pl0Expr::Xor(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Pl0Expr, Pl0Error> {
        let mut lhs = self.parse_not()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::And)) {
            self.next();
            let rhs = self.parse_not()?;
            lhs = Pl0Expr::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<Pl0Expr, Pl0Error> {
        if let Some(tok) = self.peek()
            && matches!(tok.kind, TokenKind::Not)
        {
            let pos = tok.pos;
            self.next();
            self.enter_depth(pos)?;
            let inner = self.parse_not();
            self.leave_depth();
            return Ok(Pl0Expr::Not(Box::new(inner?)));
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<Pl0Expr, Pl0Error> {
        let tok = self.next().ok_or_else(|| Pl0Error {
            position: self.input_len,
            message: "unexpected end of PL0 expression; expected class ID, composite key, or '('"
                .to_string(),
        })?;
        match tok.kind {
            TokenKind::Int(id) => Ok(Pl0Expr::ClassId(id)),
            TokenKind::Ident(name) => Ok(Pl0Expr::CompositeRef(name)),
            TokenKind::LParen => {
                self.enter_depth(tok.pos)?;
                let expr = self.parse_or();
                self.leave_depth();
                let expr = expr?;
                match self.next() {
                    Some(Token {
                        kind: TokenKind::RParen,
                        ..
                    }) => Ok(expr),
                    Some(other) => Err(Pl0Error {
                        position: other.pos,
                        message: format!("expected ')', found {:?}", other.kind),
                    }),
                    None => Err(Pl0Error {
                        position: self.input_len,
                        message: "unclosed '(' in PL0 expression".to_string(),
                    }),
                }
            }
            other => Err(Pl0Error {
                position: tok.pos,
                message: format!("unexpected token {:?} where atom was expected", other),
            }),
        }
    }
}

/// Parse a PL0 composite expression string with LL(1) recursive descent (depth-capped at 128).
pub fn parse_pl0(input: &str) -> Result<Pl0Expr, Pl0Error> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Err(Pl0Error {
            position: 0,
            message: "empty PL0 expression".to_string(),
        });
    }
    let mut parser = Parser {
        tokens,
        cursor: 0,
        input_len: input.len(),
        depth: 0,
    };
    let expr = parser.parse_or()?;
    if let Some(extra) = parser.peek() {
        return Err(Pl0Error {
            position: extra.pos,
            message: format!("unexpected trailing token {:?}", extra.kind),
        });
    }
    Ok(expr)
}

impl Pl0Expr {
    /// Collect all integer class IDs referenced in this expression.
    pub fn referenced_class_ids(&self, out: &mut HashSet<i64>) {
        match self {
            Self::ClassId(id) => {
                out.insert(*id);
            }
            Self::CompositeRef(_) => {}
            Self::Not(a) => a.referenced_class_ids(out),
            Self::And(a, b) | Self::Xor(a, b) | Self::Or(a, b) => {
                a.referenced_class_ids(out);
                b.referenced_class_ids(out);
            }
        }
    }

    /// Collect all composite key references in this expression.
    pub fn referenced_composites(&self, out: &mut Vec<String>) {
        match self {
            Self::ClassId(_) => {}
            Self::CompositeRef(name) => out.push(name.clone()),
            Self::Not(a) => a.referenced_composites(out),
            Self::And(a, b) | Self::Xor(a, b) | Self::Or(a, b) => {
                a.referenced_composites(out);
                b.referenced_composites(out);
            }
        }
    }
}

/// Validate composite names, parse all expressions, check references, and return a
/// **topological evaluation order** (detecting direct & indirect cycles with exact cycle paths).
pub fn validate_and_sort_composites(
    composites: &BTreeMap<String, String>,
    valid_class_ids: &HashSet<i64>,
) -> Result<(HashMap<String, Pl0Expr>, Vec<String>), String> {
    let mut parsed = HashMap::with_capacity(composites.len());
    for (key, expr_str) in composites {
        if !is_valid_composite_key(key) {
            return Err(format!(
                "invalid composite key '{key}': must match [A-Za-z_][A-Za-z0-9_-]* and not be a PL0 keyword"
            ));
        }
        let ast = parse_pl0(expr_str)
            .map_err(|e| format!("composite '{key}' has invalid PL0 syntax: {e}"))?;
        let mut class_refs = HashSet::new();
        ast.referenced_class_ids(&mut class_refs);
        for cid in class_refs {
            if !valid_class_ids.contains(&cid) {
                return Err(format!(
                    "composite '{key}' references unknown class ID {cid}"
                ));
            }
        }
        let mut comp_refs = Vec::new();
        ast.referenced_composites(&mut comp_refs);
        for cname in comp_refs {
            if !composites.contains_key(&cname) {
                return Err(format!(
                    "composite '{key}' references undefined composite key '{cname}'"
                ));
            }
        }
        parsed.insert(key.clone(), ast);
    }

    // 3-color DFS cycle detection & topological ordering
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        White,
        Gray,
        Black,
    }
    let mut color: HashMap<String, Color> = composites
        .keys()
        .map(|k| (k.clone(), Color::White))
        .collect();
    let mut stack: Vec<String> = Vec::new();
    let mut topo: Vec<String> = Vec::new();

    fn dfs(
        node: &str,
        parsed: &HashMap<String, Pl0Expr>,
        color: &mut HashMap<String, Color>,
        stack: &mut Vec<String>,
        topo: &mut Vec<String>,
    ) -> Result<(), String> {
        color.insert(node.to_string(), Color::Gray);
        stack.push(node.to_string());

        let mut deps = Vec::new();
        if let Some(expr) = parsed.get(node) {
            expr.referenced_composites(&mut deps);
        }
        for dep in deps {
            match color.get(&dep).copied() {
                Some(Color::Gray) => {
                    let pos = stack.iter().position(|s| s == &dep).unwrap_or(0);
                    let mut cycle: Vec<String> = stack[pos..].to_vec();
                    cycle.push(dep);
                    return Err(format!(
                        "cyclic composite definition detected: {}",
                        cycle.join(" -> ")
                    ));
                }
                Some(Color::White) => dfs(&dep, parsed, color, stack, topo)?,
                Some(Color::Black) | None => {}
            }
        }

        stack.pop();
        color.insert(node.to_string(), Color::Black);
        topo.push(node.to_string());
        Ok(())
    }

    for key in composites.keys() {
        if color.get(key).copied() == Some(Color::White) {
            dfs(key, &parsed, &mut color, &mut stack, &mut topo)?;
        }
    }

    Ok((parsed, topo))
}

/// Evaluate a parsed `Pl0Expr` across `n_voxels` given:
/// - `eval_class`: closure mapping `class_id -> Vec<bool>` of length `n_voxels`
/// - `resolved_composites`: already-evaluated composite masks (populated in topological order)
pub fn eval_pl0_mask<F>(
    expr: &Pl0Expr,
    eval_class: &F,
    resolved_composites: &HashMap<String, Vec<bool>>,
) -> Result<Vec<bool>, String>
where
    F: Fn(i64) -> Result<Vec<bool>, String>,
{
    match expr {
        Pl0Expr::ClassId(id) => eval_class(*id),
        Pl0Expr::CompositeRef(name) => resolved_composites
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unresolved composite '{name}'")),
        Pl0Expr::Not(inner) => {
            let mut v = eval_pl0_mask(inner, eval_class, resolved_composites)?;
            for b in &mut v {
                *b = !*b;
            }
            Ok(v)
        }
        Pl0Expr::And(lhs, rhs) => {
            let mut a = eval_pl0_mask(lhs, eval_class, resolved_composites)?;
            let b = eval_pl0_mask(rhs, eval_class, resolved_composites)?;
            for (x, y) in a.iter_mut().zip(b.iter()) {
                *x = *x && *y;
            }
            Ok(a)
        }
        Pl0Expr::Xor(lhs, rhs) => {
            let mut a = eval_pl0_mask(lhs, eval_class, resolved_composites)?;
            let b = eval_pl0_mask(rhs, eval_class, resolved_composites)?;
            for (x, y) in a.iter_mut().zip(b.iter()) {
                *x ^= *y;
            }
            Ok(a)
        }
        Pl0Expr::Or(lhs, rhs) => {
            let mut a = eval_pl0_mask(lhs, eval_class, resolved_composites)?;
            let b = eval_pl0_mask(rhs, eval_class, resolved_composites)?;
            for (x, y) in a.iter_mut().zip(b.iter()) {
                *x = *x || *y;
            }
            Ok(a)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_deeply_nested_expressions_without_stack_overflow() {
        let deep_parens = format!("{}1{}", "(".repeat(200), ")".repeat(200));
        let err = parse_pl0(&deep_parens).unwrap_err();
        assert!(err.message.contains("nesting depth"));

        let deep_nots = format!("{}1", "not ".repeat(200));
        let err2 = parse_pl0(&deep_nots).unwrap_err();
        assert!(err2.message.contains("nesting depth"));
    }

    #[test]
    fn rejects_negative_integers_and_bad_composite_keys() {
        assert!(parse_pl0("-1").is_err());
        assert!(parse_pl0("1 or -2").is_err());
        assert!(!is_valid_composite_key("bad.key"));
        assert!(!is_valid_composite_key("-leading"));
        assert!(!is_valid_composite_key("123abc"));
        assert!(!is_valid_composite_key("and"));
        assert!(is_valid_composite_key("tumor_core-v1"));
    }
}
