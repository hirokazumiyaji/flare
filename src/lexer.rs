use std::error::Error;
use std::fmt;

use crate::error::{FlareError, Span};
use crate::limits::ParserLimits;

#[derive(Debug, Clone, PartialEq)]
pub enum StrPart {
    Lit(String),
    /// `#{ ... }` の中身のトークン列(末尾 Eof 付き)。文字列として切り出さず
    /// トークン単位で読むため、中の文字列リテラル内の `{` `}` に惑わされない。
    Interp(Vec<SpannedToken>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Int(i64),
    Str(Vec<StrPart>),
    Ident(String),
    True,
    False,
    Nil,
    Fn,
    Return,
    If,
    Else,
    While,
    Try,
    Rescue,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    EqEq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
    AndAnd,
    OrOr,
    Bang,
    LParen,
    RParen,
    Comma,
    Dot,
    SafeDot,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Pipe,
    Semicolon,
    Colon,
    Newline,
    Eof,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "integer `{n}`"),
            Self::Str(_) => f.write_str("string"),
            Self::Ident(s) => {
                f.write_str("identifier `")?;
                write_ident_escaped(f, s)?;
                f.write_str("`")
            }
            Self::True => f.write_str("`true`"),
            Self::False => f.write_str("`false`"),
            Self::Nil => f.write_str("`nil`"),
            Self::Fn => f.write_str("`fn`"),
            Self::Return => f.write_str("`return`"),
            Self::If => f.write_str("`if`"),
            Self::Else => f.write_str("`else`"),
            Self::While => f.write_str("`while`"),
            Self::Try => f.write_str("`try`"),
            Self::Rescue => f.write_str("`rescue`"),
            Self::Plus => f.write_str("`+`"),
            Self::Minus => f.write_str("`-`"),
            Self::Star => f.write_str("`*`"),
            Self::Slash => f.write_str("`/`"),
            Self::Percent => f.write_str("`%`"),
            Self::Eq => f.write_str("`=`"),
            Self::EqEq => f.write_str("`==`"),
            Self::Ne => f.write_str("`!=`"),
            Self::Gt => f.write_str("`>`"),
            Self::Lt => f.write_str("`<`"),
            Self::Ge => f.write_str("`>=`"),
            Self::Le => f.write_str("`<=`"),
            Self::AndAnd => f.write_str("`&&`"),
            Self::OrOr => f.write_str("`||`"),
            Self::Bang => f.write_str("`!`"),
            Self::LParen => f.write_str("`(`"),
            Self::RParen => f.write_str("`)`"),
            Self::Comma => f.write_str("`,`"),
            Self::Dot => f.write_str("`.`"),
            Self::SafeDot => f.write_str("`&.`"),
            Self::LBrace => f.write_str("`{`"),
            Self::RBrace => f.write_str("`}`"),
            Self::LBracket => f.write_str("`[`"),
            Self::RBracket => f.write_str("`]`"),
            Self::Pipe => f.write_str("`|`"),
            Self::Semicolon => f.write_str("`;`"),
            Self::Colon => f.write_str("`:`"),
            Self::Newline => f.write_str("newline"),
            Self::Eof => f.write_str("end of input"),
        }
    }
}

fn write_ident_escaped(f: &mut fmt::Formatter<'_>, s: &str) -> fmt::Result {
    for ch in s.chars() {
        if ch.is_control() {
            write!(f, "U+{:04X}", ch as u32)?;
        } else {
            f.write_str(ch.encode_utf8(&mut [0; 4]))?;
        }
    }
    Ok(())
}

/// Token with its start position (1-based line/col).
#[derive(Debug, Clone, PartialEq)]
pub struct SpannedToken {
    pub token: Token,
    pub span: Span,
}

struct Lexer<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: usize,
    col: usize,
    limits: ParserLimits,
    tokens_emitted: usize,
    interpolation_depth: usize,
}

/// The positioned error for a source that exceeds its byte budget.
///
/// The lexer reports it when a decoded `&str` is too large.  The CLI's
/// byte-counting reader reports the same value before UTF-8 validation, so an
/// oversized file or endless stdin stream fails identically without being
/// buffered in full (issue #324).
pub fn source_size_error(max: usize) -> FlareError {
    FlareError::lex(format!("source exceeds maximum size of {max} bytes"), 1, 1)
}

impl<'a> Lexer<'a> {
    fn new(input: &'a str, limits: ParserLimits) -> Result<Self, Box<dyn Error>> {
        if let Some(max) = limits.max_source_bytes {
            if input.len() > max {
                return Err(source_size_error(max).into());
            }
        }
        // A leading UTF-8 BOM is not source text (§2). Check the raw byte
        // length above first so the BOM still counts toward max_source_bytes,
        // and strip exactly one occurrence so a second BOM is rejected below.
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        Ok(Self {
            chars: input.chars().peekable(),
            line: 1,
            col: 1,
            limits,
            tokens_emitted: 0,
            interpolation_depth: 0,
        })
    }

    fn span(&self) -> Span {
        Span::new(self.line, self.col)
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.chars.next()?;
        if ch == '\n' || (ch == '\r' && self.peek() != Some('\n')) {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn peek(&mut self) -> Option<char> {
        self.chars.peek().copied()
    }

    fn spanned(&self, token: Token, span: Span) -> SpannedToken {
        SpannedToken { token, span }
    }

    /// `=` `!` `>` `<` の後に `=` が続けば 2 文字トークン。
    fn suffixed_eq(&mut self, span: Span, doubled: Token, single: Token) -> SpannedToken {
        if self.peek() == Some('=') {
            self.bump();
            self.spanned(doubled, span)
        } else {
            self.spanned(single, span)
        }
    }

    /// 入力からトークンを 1 つ読む。空白・コメントは読み飛ばす。
    /// EOF に達したら `None` を返す。内部で返すトークンはすべてこの
    /// wrapper を通し、補間内を含む token 数を一貫して制限する。
    fn next_token(&mut self) -> Result<Option<SpannedToken>, Box<dyn Error>> {
        let result = self.next_token_inner()?;
        if let Some(token) = &result {
            self.tokens_emitted = self.tokens_emitted.saturating_add(1);
            if let Some(max) = self.limits.max_tokens {
                if self.tokens_emitted > max {
                    let span = token.span;
                    return Err(FlareError::lex(
                        format!("token limit exceeded (max {max})"),
                        span.line,
                        span.col,
                    )
                    .into());
                }
            }
        }
        Ok(result)
    }

    fn next_token_inner(&mut self) -> Result<Option<SpannedToken>, Box<dyn Error>> {
        loop {
            let Some(c) = self.peek() else {
                return Ok(None);
            };
            match c {
                ' ' | '\t' => {
                    self.bump();
                }
                '\r' | '\n' => {
                    let span = self.span();
                    self.bump();
                    if c == '\r' && self.peek() == Some('\n') {
                        self.bump();
                    }
                    return Ok(Some(self.spanned(Token::Newline, span)));
                }
                ';' => {
                    let span = self.span();
                    self.bump();
                    return Ok(Some(self.spanned(Token::Semicolon, span)));
                }
                '#' => {
                    while self.peek().is_some_and(|ch| !matches!(ch, '\r' | '\n')) {
                        self.bump();
                    }
                }
                '0'..='9' => {
                    let span = self.span();
                    let mut s = String::new();
                    while let Some(d) = self.peek() {
                        if d.is_ascii_digit() {
                            s.push(d);
                            self.bump();
                        } else if d == '_' {
                            let separator = self.span();
                            self.bump();
                            if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                                return Err(FlareError::lex(
                                    "integer separator must be between digits",
                                    separator.line,
                                    separator.col,
                                )
                                .into());
                            }
                        } else {
                            break;
                        }
                    }
                    match s.parse::<i64>() {
                        Ok(v) => return Ok(Some(self.spanned(Token::Int(v), span))),
                        Err(_) => {
                            return Err(FlareError::lex(
                                format!("integer literal out of range: {s}"),
                                span.line,
                                span.col,
                            )
                            .into());
                        }
                    }
                }
                '"' | '\'' => {
                    let span = self.span();
                    self.bump();
                    let token = self.lex_string_token(span, c)?;
                    return Ok(Some(self.spanned(token, span)));
                }
                '(' | ')' | ',' | '{' | '}' | '[' | ']' | '.' | ':' | '+' | '-' | '*' | '/'
                | '%' => {
                    let span = self.span();
                    self.bump();
                    // or-pattern が single_char_token の定義域と一致するため、
                    // None は到達不能。 Producer/consumer を二重化しないため
                    // テーブル側を正とし、万一のずれはエラーに落とす。
                    match single_char_token(c) {
                        Some(t) => return Ok(Some(self.spanned(t, span))),
                        None => {
                            return Err(FlareError::lex(
                                format!("unexpected char: {c}"),
                                span.line,
                                span.col,
                            )
                            .into());
                        }
                    }
                }
                '=' => {
                    let span = self.span();
                    self.bump();
                    return Ok(Some(self.suffixed_eq(span, Token::EqEq, Token::Eq)));
                }
                '!' => {
                    let span = self.span();
                    self.bump();
                    return Ok(Some(self.suffixed_eq(span, Token::Ne, Token::Bang)));
                }
                '&' => {
                    let span = self.span();
                    self.bump();
                    let token = match self.peek() {
                        Some('&') => Token::AndAnd,
                        Some('.') => Token::SafeDot,
                        _ => {
                            return Err(
                                FlareError::lex("unexpected char: &", span.line, span.col).into()
                            )
                        }
                    };
                    self.bump();
                    return Ok(Some(self.spanned(token, span)));
                }
                '|' => {
                    let span = self.span();
                    self.bump();
                    if self.peek() == Some('|') {
                        self.bump();
                        return Ok(Some(self.spanned(Token::OrOr, span)));
                    }
                    return Ok(Some(self.spanned(Token::Pipe, span)));
                }
                '>' => {
                    let span = self.span();
                    self.bump();
                    return Ok(Some(self.suffixed_eq(span, Token::Ge, Token::Gt)));
                }
                '<' => {
                    let span = self.span();
                    self.bump();
                    return Ok(Some(self.suffixed_eq(span, Token::Le, Token::Lt)));
                }
                _ if is_ident_start(c) => {
                    let span = self.span();
                    let mut s = String::new();
                    while let Some(ch) = self.peek() {
                        if is_ident_continue(ch) {
                            s.push(ch);
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    if self.peek() == Some('?') {
                        self.bump();
                        s.push('?');
                    }
                    let t = match s.as_str() {
                        "fn" => Token::Fn,
                        "return" => Token::Return,
                        "if" => Token::If,
                        "else" => Token::Else,
                        "while" => Token::While,
                        "try" => Token::Try,
                        "rescue" => Token::Rescue,
                        "true" => Token::True,
                        "false" => Token::False,
                        "nil" => Token::Nil,
                        _ => Token::Ident(s),
                    };
                    return Ok(Some(self.spanned(t, span)));
                }
                _ => {
                    let span = self.span();
                    return Err(FlareError::lex(
                        format!("unexpected char: {c}"),
                        span.line,
                        span.col,
                    )
                    .into());
                }
            }
        }
    }

    /// 文字列リテラルの中身を読む。開始引用符は消費済みであること。
    /// `open` は開き引用符の位置で、未終端のときはそれを指す。
    fn lex_string_token(&mut self, open: Span, quote: char) -> Result<Token, Box<dyn Error>> {
        let mut parts: Vec<StrPart> = vec![];
        let mut lit = String::new();
        loop {
            let ch = self.bump().ok_or_else(|| {
                FlareError::lex("unterminated string literal", open.line, open.col)
            })?;
            match ch {
                ch if ch == quote => break,
                '\\' => {
                    let esc = self.bump().ok_or_else(|| {
                        FlareError::lex("unterminated string literal", open.line, open.col)
                    })?;
                    if quote == '\'' {
                        if !matches!(esc, '\'' | '\\') {
                            lit.push('\\');
                        }
                        lit.push(esc);
                    } else {
                        lit.push(match esc {
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            '"' => '"',
                            '\\' => '\\',
                            '#' => '#',
                            other => other,
                        });
                    }
                }
                '#' if quote == '"' && self.peek() == Some('{') => {
                    let interp_open = Span::new(self.line, self.col - 1);
                    self.bump();
                    if !lit.is_empty() {
                        parts.push(StrPart::Lit(std::mem::take(&mut lit)));
                    }
                    parts.push(StrPart::Interp(self.lex_interp_tokens(interp_open)?));
                }
                other => lit.push(other),
            }
        }
        if !lit.is_empty() || parts.is_empty() {
            parts.push(StrPart::Lit(lit));
        }
        Ok(Token::Str(parts))
    }

    /// `#{` の直後から対応する `}` までをトークン列として切り出す。
    /// トークン単位で `{` `}` を数えるため、中の文字列リテラル内の
    /// 括弧に惑わされない。末尾に Eof を付けて返す。
    fn lex_interp_tokens(&mut self, open: Span) -> Result<Vec<SpannedToken>, Box<dyn Error>> {
        if let Some(max) = self.limits.max_interpolation_depth {
            if self.interpolation_depth >= max {
                return Err(FlareError::lex(
                    format!("interpolation nesting limit exceeded (max {max})"),
                    self.line,
                    self.col,
                )
                .into());
            }
        }
        self.interpolation_depth += 1;
        let result = self.lex_interp_tokens_inner(open);
        self.interpolation_depth -= 1;
        result
    }

    fn lex_interp_tokens_inner(&mut self, open: Span) -> Result<Vec<SpannedToken>, Box<dyn Error>> {
        let mut out = vec![];
        let mut depth = 0usize;
        loop {
            let Some(st) = self.next_token()? else {
                return Err(FlareError::lex(
                    "unterminated string interpolation",
                    open.line,
                    open.col,
                )
                .into());
            };
            match &st.token {
                Token::LBrace => {
                    depth += 1;
                    out.push(st);
                }
                Token::RBrace if depth == 0 => {
                    out.push(SpannedToken {
                        token: Token::Eof,
                        span: st.span,
                    });
                    return Ok(out);
                }
                Token::RBrace => {
                    depth -= 1;
                    out.push(st);
                }
                _ => out.push(st),
            }
        }
    }
}

pub fn lex(input: &str) -> Result<Vec<Token>, Box<dyn Error>> {
    lex_with_limits(input, ParserLimits::default())
}

pub fn lex_with_limits(input: &str, limits: ParserLimits) -> Result<Vec<Token>, Box<dyn Error>> {
    Ok(lex_spanned_with_limits(input, limits)?
        .into_iter()
        .map(|s| s.token)
        .collect())
}

pub fn lex_spanned(input: &str) -> Result<Vec<SpannedToken>, Box<dyn Error>> {
    lex_spanned_with_limits(input, ParserLimits::default())
}

pub fn lex_spanned_with_limits(
    input: &str,
    limits: ParserLimits,
) -> Result<Vec<SpannedToken>, Box<dyn Error>> {
    let mut lx = Lexer::new(input, limits)?;
    let mut tokens = Vec::new();
    while let Some(st) = lx.next_token()? {
        tokens.push(st);
    }
    let span = lx.span();
    tokens.push(SpannedToken {
        token: Token::Eof,
        span,
    });
    Ok(tokens)
}

fn single_char_token(c: char) -> Option<Token> {
    Some(match c {
        '(' => Token::LParen,
        ')' => Token::RParen,
        ',' => Token::Comma,
        '{' => Token::LBrace,
        '}' => Token::RBrace,
        '[' => Token::LBracket,
        ']' => Token::RBracket,
        '.' => Token::Dot,
        ':' => Token::Colon,
        '+' => Token::Plus,
        '-' => Token::Minus,
        '*' => Token::Star,
        '/' => Token::Slash,
        '%' => Token::Percent,
        _ => return None,
    })
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
