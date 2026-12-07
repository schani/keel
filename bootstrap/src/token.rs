#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Literals
    Int(i64),
    IntMinMagnitude,
    Float(f64),
    Str(String),
    InterpStr(Vec<InterpChunk>),
    Ident(String),

    // Keywords
    Module,
    Import,
    Pub,
    Fn,
    Struct,
    Enum,
    Trait,
    Impl,
    Capability,
    Extern,
    Let,
    Mut,
    Inout,
    If,
    Else,
    While,
    For,
    In,
    Match,
    Return,
    Break,
    Continue,
    Defer,
    With,
    Catch,
    Test,
    True,
    False,
    And,
    Or,
    Not,
    As,
    Arena,
    Unsafe,
    Opaque,
    Type,

    // Symbols
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    Semi,
    Dot,
    DotDot,
    DotDotEq,
    Arrow,      // ->
    FatArrow,   // =>
    Question,   // ?
    QuestionQuestion, // ??
    Bang,       // !
    Pipe,       // |
    PipePipe,   // ||
    AmpAmp,     // &&
    At,         // @
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    EqEq,
    BangEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    BitAnd,
    BitXor,
    Shl,
    Shr,

    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpChunk {
    Lit(String),
    Expr(String),
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
}

fn int_kind(value: u64) -> Option<TokenKind> {
    if value == i64::MIN.unsigned_abs() {
        Some(TokenKind::IntMinMagnitude)
    } else {
        i64::try_from(value).ok().map(TokenKind::Int)
    }
}

pub fn lex(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut out = Vec::with_capacity(n / 4);

    while i < n {
        let c = bytes[i];
        // Whitespace
        if c == b' ' || c == b'\t' || c == b'\r' {
            i += 1;
            col += 1;
            continue;
        }
        if c == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        // Line comment //
        if c == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment /* ... */
        if c == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            col += 2;
            let mut depth = 1;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                    col += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                    col += 2;
                } else if bytes[i] == b'\n' {
                    i += 1;
                    line += 1;
                    col = 1;
                } else {
                    i += 1;
                    col += 1;
                }
            }
            continue;
        }

        let start_line = line;
        let start_col = col;

        // Triple-quoted raw string """..."""
        if c == b'"' && i + 3 <= n && &bytes[i..i + 3] == b"\"\"\"" {
            i += 3;
            col += 3;
            let mut s = String::new();
            let mut closed = false;
            while i < n {
                if i + 3 <= n && &bytes[i..i + 3] == b"\"\"\"" {
                    i += 3;
                    col += 3;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 0;
                }
                s.push(bytes[i] as char);
                i += 1;
                col += 1;
            }
            if !closed {
                return Err(format!("{}:{}: unterminated triple-quoted string", start_line, start_col));
            }
            out.push(Token {
                kind: TokenKind::Str(s),
                line: start_line,
                col: start_col,
            });
            continue;
        }

        // String literal (supports {expr} interpolation and escapes)
        if c == b'"' {
            i += 1;
            col += 1;
            let mut chunks = Vec::new();
            let mut cur = String::new();
            let mut has_interp = false;
            let mut closed = false;
            while i < n {
                let ch = bytes[i];
                if ch == b'"' {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if ch == b'\\' && i + 1 < n {
                    let next = bytes[i + 1];
                    match next {
                        b'n' => cur.push('\n'),
                        b'r' => cur.push('\r'),
                        b't' => cur.push('\t'),
                        b'\\' => cur.push('\\'),
                        b'"' => cur.push('"'),
                        b'{' => cur.push('{'),
                        b'}' => cur.push('}'),
                        b'0' => cur.push('\0'),
                        _ => {
                            cur.push('\\');
                            cur.push(next as char);
                        }
                    }
                    i += 2;
                    col += 2;
                    continue;
                }
                if ch == b'{' && i + 1 < n && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
                    // Only interpolate if a closing '}' appears before '"' or newline
                    let mut k = i + 1;
                    let mut found_close = false;
                    while k < n {
                        let kc = bytes[k];
                        if kc == b'}' { found_close = true; break; }
                        if kc == b'"' || kc == b'\n' || kc == b'\\' { break; }
                        k += 1;
                    }
                    if found_close {
                    has_interp = true;
                    if !cur.is_empty() {
                        chunks.push(InterpChunk::Lit(std::mem::take(&mut cur)));
                    }
                    i += 1;
                    col += 1;
                    let mut expr_s = String::new();
                    let mut depth = 1;
                    let mut in_str = false;
                    while i < n && depth > 0 {
                        let bc = bytes[i];
                        if bc == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                            in_str = !in_str;
                            expr_s.push('"');
                        } else if !in_str && bc == b'{' {
                            depth += 1;
                            expr_s.push('{');
                        } else if !in_str && bc == b'}' {
                            depth -= 1;
                            if depth > 0 {
                                expr_s.push('}');
                            }
                        } else {
                            if bc == b'\n' {
                                line += 1;
                                col = 0;
                            }
                            expr_s.push(bc as char);
                        }
                        i += 1;
                        col += 1;
                    }
                    chunks.push(InterpChunk::Expr(expr_s));
                    continue;
                    }
                }
                if ch == b'\n' {
                    line += 1;
                    col = 0;
                }
                // Handle UTF-8 multi-byte chars cleanly
                let rest = &src[i..];
                let ch_full = rest.chars().next().unwrap();
                cur.push(ch_full);
                let clen = ch_full.len_utf8();
                i += clen;
                col += 1;
            }
            if !closed {
                return Err(format!("{}:{}: unterminated string literal", start_line, start_col));
            }
            if has_interp {
                if !cur.is_empty() {
                    chunks.push(InterpChunk::Lit(cur));
                }
                out.push(Token {
                    kind: TokenKind::InterpStr(chunks),
                    line: start_line,
                    col: start_col,
                });
            } else {
                out.push(Token {
                    kind: TokenKind::Str(cur),
                    line: start_line,
                    col: start_col,
                });
            }
            continue;
        }

        // Char / byte literal 'a' or b'a'
        if c == b'\'' || (c == b'b' && i + 1 < n && bytes[i + 1] == b'\'') {
            if c == b'b' {
                i += 1;
                col += 1;
            }
            i += 1;
            col += 1;
            let val: i64;
            if i < n && bytes[i] == b'\\' && i + 1 < n {
                val = match bytes[i + 1] {
                    b'n' => b'\n' as i64,
                    b'r' => b'\r' as i64,
                    b't' => b'\t' as i64,
                    b'\\' => b'\\' as i64,
                    b'\'' => b'\'' as i64,
                    b'0' => 0,
                    other => other as i64,
                };
                i += 2;
                col += 2;
            } else if i < n {
                val = bytes[i] as i64;
                i += 1;
                col += 1;
            } else {
                return Err(format!("{}:{}: unterminated char literal", start_line, start_col));
            }
            if i >= n || bytes[i] != b'\'' {
                return Err(format!("{}:{}: expected closing quote in char literal", start_line, start_col));
            }
            i += 1;
            col += 1;
            out.push(Token {
                kind: TokenKind::Int(val),
                line: start_line,
                col: start_col,
            });
            continue;
        }

        // Number literal (int, hex 0x.., float, decimal suffix `d` e.g. 19.99d)
        if c.is_ascii_digit() {
            let start = i;
            if c == b'0' && i + 1 < n && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
                i += 2;
                col += 2;
                while i < n && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                    col += 1;
                }
                let hex_str: String = src[start + 2..i].chars().filter(|&ch| ch != '_').collect();
                if hex_str.is_empty() {
                    return Err(format!("{}:{}: expected hexadecimal digits", start_line, start_col));
                }
                let kind = u64::from_str_radix(&hex_str, 16).ok().and_then(int_kind)
                    .ok_or_else(|| format!("{}:{}: integer literal out of range", start_line, start_col))?;
                out.push(Token { kind, line: start_line, col: start_col });
                continue;
            }
            let mut is_float = false;
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
                col += 1;
            }
            let prev_is_dot = matches!(out.last().map(|t| &t.kind), Some(TokenKind::Dot));
            if !prev_is_dot && i + 1 < n && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                is_float = true;
                i += 1;
                col += 1;
                while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                    col += 1;
                }
            }
            let raw: String = src[start..i].chars().filter(|&ch| ch != '_').collect();
            if is_float {
                let v: f64 = raw.parse()
                    .map_err(|_| format!("{}:{}: invalid float '{}'", start_line, start_col, raw))?;
                out.push(Token { kind: TokenKind::Float(v), line: start_line, col: start_col });
            } else {
                let kind = raw.parse::<u64>().ok().and_then(int_kind)
                    .ok_or_else(|| format!("{}:{}: integer literal out of range", start_line, start_col))?;
                out.push(Token { kind, line: start_line, col: start_col });
            }
            continue;
        }

        // Identifiers & Keywords
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
                col += 1;
            }
            let word = &src[start..i];
            let kind = match word {
                "module" => TokenKind::Module,
                "import" => TokenKind::Import,
                "pub" => TokenKind::Pub,
                "fn" => TokenKind::Fn,
                "struct" => TokenKind::Struct,
                "enum" => TokenKind::Enum,
                "trait" => TokenKind::Trait,
                "impl" => TokenKind::Impl,
                "capability" => TokenKind::Capability,
                "extern" => TokenKind::Extern,
                "let" => TokenKind::Let,
                "mut" => TokenKind::Mut,
                "inout" => TokenKind::Inout,
                "if" => TokenKind::If,
                "else" => TokenKind::Else,
                "while" => TokenKind::While,
                "for" => TokenKind::For,
                "in" => TokenKind::In,
                "match" => TokenKind::Match,
                "return" => TokenKind::Return,
                "break" => TokenKind::Break,
                "continue" => TokenKind::Continue,
                "defer" => TokenKind::Defer,
                "with" => TokenKind::With,
                "catch" => TokenKind::Catch,
                "test" => TokenKind::Test,
                "true" => TokenKind::True,
                "false" => TokenKind::False,
                "and" => TokenKind::And,
                "or" => TokenKind::Or,
                "not" => TokenKind::Not,
                "as" => TokenKind::As,
                "arena" => TokenKind::Arena,
                "unsafe" => TokenKind::Unsafe,
                "opaque" => TokenKind::Opaque,
                "type" => TokenKind::Type,
                _ => TokenKind::Ident(word.to_string()),
            };
            out.push(Token { kind, line: start_line, col: start_col });
            continue;
        }

        // Multi-char & single-char operators
        let next = if i + 1 < n { bytes[i + 1] } else { 0 };
        let next2 = if i + 2 < n { bytes[i + 2] } else { 0 };
        let (kind, step) = match (c, next, next2) {
            (b'.', b'.', b'=') => (TokenKind::DotDotEq, 3),
            (b'.', b'.', _) => (TokenKind::DotDot, 2),
            (b'-', b'>', _) => (TokenKind::Arrow, 2),
            (b'=', b'>', _) => (TokenKind::FatArrow, 2),
            (b'=', b'=', _) => (TokenKind::EqEq, 2),
            (b'!', b'=', _) => (TokenKind::BangEq, 2),
            (b'<', b'=', _) => (TokenKind::LtEq, 2),
            (b'>', b'=', _) => (TokenKind::GtEq, 2),
            (b'<', b'<', _) => (TokenKind::Shl, 2),
            (b'>', b'>', _) => (TokenKind::Shr, 2),
            (b'?', b'?', _) => (TokenKind::QuestionQuestion, 2),
            (b'|', b'|', _) => (TokenKind::PipePipe, 2),
            (b'&', b'&', _) => (TokenKind::AmpAmp, 2),
            (b'+', b'=', _) => (TokenKind::PlusEq, 2),
            (b'-', b'=', _) => (TokenKind::MinusEq, 2),
            (b'*', b'=', _) => (TokenKind::StarEq, 2),
            (b'/', b'=', _) => (TokenKind::SlashEq, 2),
            (b'(', _, _) => (TokenKind::LParen, 1),
            (b')', _, _) => (TokenKind::RParen, 1),
            (b'{', _, _) => (TokenKind::LBrace, 1),
            (b'}', _, _) => (TokenKind::RBrace, 1),
            (b'[', _, _) => (TokenKind::LBracket, 1),
            (b']', _, _) => (TokenKind::RBracket, 1),
            (b',', _, _) => (TokenKind::Comma, 1),
            (b':', _, _) => (TokenKind::Colon, 1),
            (b';', _, _) => (TokenKind::Semi, 1),
            (b'.', _, _) => (TokenKind::Dot, 1),
            (b'?', _, _) => (TokenKind::Question, 1),
            (b'!', _, _) => (TokenKind::Bang, 1),
            (b'|', _, _) => (TokenKind::Pipe, 1),
            (b'&', _, _) => (TokenKind::BitAnd, 1),
            (b'^', _, _) => (TokenKind::BitXor, 1),
            (b'@', _, _) => (TokenKind::At, 1),
            (b'+', _, _) => (TokenKind::Plus, 1),
            (b'-', _, _) => (TokenKind::Minus, 1),
            (b'*', _, _) => (TokenKind::Star, 1),
            (b'/', _, _) => (TokenKind::Slash, 1),
            (b'%', _, _) => (TokenKind::Percent, 1),
            (b'=', _, _) => (TokenKind::Eq, 1),
            (b'<', _, _) => (TokenKind::Lt, 1),
            (b'>', _, _) => (TokenKind::Gt, 1),
            _ => {
                return Err(format!(
                    "{}:{}: unexpected character '{}'",
                    start_line, start_col, c as char
                ));
            }
        };
        i += step;
        col += step;
        out.push(Token { kind, line: start_line, col: start_col });
    }

    out.push(Token { kind: TokenKind::Eof, line, col });
    Ok(out)
}
