use std::collections::HashSet;
use std::error::Error;
use std::mem;

use crate::ast::{BinOp, Block, CallArg, Expr, ExprKind, FuncParam, Stmt, StrPiece, UnOp};
use crate::error::{FlareError, Span};
use crate::lexer::{SpannedToken, StrPart, Token};
use crate::limits::{native_stack_left, ParserLimits};

type ParsedArgs = Vec<CallArg>;

/// 二項演算子の優先順位表(弱い順)。`parse_or` / `parse_and` より強く、
/// 単項より弱い 3 段。和・積の各段は左結合。
const BINARY_LEVELS: &[&[(Token, BinOp)]] = &[
    &[
        (Token::EqEq, BinOp::Eq),
        (Token::Ne, BinOp::Ne),
        (Token::Gt, BinOp::Gt),
        (Token::Lt, BinOp::Lt),
        (Token::Ge, BinOp::Ge),
        (Token::Le, BinOp::Le),
    ],
    &[(Token::Plus, BinOp::Add), (Token::Minus, BinOp::Sub)],
    &[
        (Token::Star, BinOp::Mul),
        (Token::Slash, BinOp::Div),
        (Token::Percent, BinOp::Rem),
    ],
];

enum Tokens {
    Plain(Vec<Token>),
    Spanned(Vec<SpannedToken>),
}

impl Tokens {
    fn get(&self, index: usize) -> Option<&Token> {
        match self {
            Self::Plain(tokens) => tokens.get(index),
            Self::Spanned(tokens) => tokens.get(index).map(|s| &s.token),
        }
    }

    fn get_mut(&mut self, index: usize) -> Option<&mut Token> {
        match self {
            Self::Plain(tokens) => tokens.get_mut(index),
            Self::Spanned(tokens) => tokens.get_mut(index).map(|s| &mut s.token),
        }
    }

    fn source_count(&self) -> usize {
        match self {
            Self::Plain(tokens) => count_source_tokens(tokens),
            Self::Spanned(tokens) => count_source_tokens(tokens.iter().map(|s| &s.token)),
        }
    }
}

pub struct Parser {
    tokens: Tokens,
    pos: usize,
    // Reapplying limits must still count interpolation tokens moved into the AST.
    source_token_count: Option<usize>,
    /// if / while の条件式パース中に 1 以上。条件式内ではメソッド呼び出しの
    /// 省略可能ブロック(`obj.method { ... }`)を消費しない(制御構文の本体
    /// `{ ... }` と区別するため)。
    suppress_block_calls: usize,
    /// マップ / 配列リテラル・引数リスト・グループ化・添字・仮引数リストの
    /// 内側で 1 以上。式中の改行を透過的に無視する。
    depth: usize,
    /// Recursive syntax depth guard.  Unlike `depth`, this also covers
    /// unary expressions, `else if` chains, `if` / `while` condition
    /// expressions, bare call arguments, and embedded newlines.
    nesting: usize,
    limits: ParserLimits,
    rescue_continuation: bool,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self::new_with_limits(tokens, ParserLimits::default())
    }

    pub fn new_with_limits(tokens: Vec<Token>, limits: ParserLimits) -> Self {
        Self::from_tokens(Tokens::Plain(tokens), limits)
    }

    fn from_tokens(tokens: Tokens, limits: ParserLimits) -> Self {
        Self {
            tokens,
            pos: 0,
            source_token_count: None,
            suppress_block_calls: 0,
            depth: 0,
            nesting: 0,
            limits,
            rescue_continuation: false,
        }
    }

    /// Replace limits on an already constructed parser.
    pub fn with_limits(mut self, limits: ParserLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn from_spanned(spanned: Vec<SpannedToken>) -> Self {
        Self::from_spanned_with_limits(spanned, ParserLimits::default())
    }

    pub fn from_spanned_with_limits(spanned: Vec<SpannedToken>, limits: ParserLimits) -> Self {
        Self::from_tokens(Tokens::Spanned(spanned), limits)
    }

    pub fn parse_program(&mut self) -> Result<Vec<Stmt>, Box<dyn Error>> {
        self.check_token_budget()?;
        let mut program = Vec::new();
        self.skip_separators();
        while !self.at(&Token::Eof) {
            program.push(self.parse_stmt()?);
            self.require_statement_separator(&Token::Eof)?;
        }
        if let Some(max) = self.limits.max_depth {
            Self::validate_stmt_depth(&program, max)?;
        }
        Ok(program)
    }
    #[cfg(feature = "cli")]
    pub(crate) fn needs_rescue_continuation(mut self, expression_continues: bool) -> bool {
        self.parse_program().is_err()
            && (self.rescue_continuation || expression_continues && self.at(&Token::Eof))
    }
    fn parse_stmt(&mut self) -> Result<Stmt, Box<dyn Error>> {
        let span = self.peek_span().unwrap_or(Span::new(1, 1));
        let stmt = match self.peek() {
            Token::Fn if matches!(self.peek_n(1), Some(Token::Ident(_))) => {
                return self.parse_def(span);
            }
            Token::Return => self.parse_return(span),
            Token::Ident(_) if self.peek_n(1) == Some(&Token::Eq) => {
                let name = self.expect_ident()?;
                self.bump();
                Ok(Stmt::Assign {
                    name,
                    value: self.parse_expr()?,
                    span,
                })
            }
            _ => Ok(Stmt::Expr(self.parse_expr()?)),
        }?;
        if self.at(&Token::If) {
            self.bump();
            let cond = self.with_nesting(|parser| parser.parse_expr())?;
            Ok(Stmt::Expr(Expr::new(
                ExprKind::If {
                    cond: Box::new(cond),
                    then_body: vec![stmt],
                    else_body: vec![],
                },
                span,
            )))
        } else {
            Ok(stmt)
        }
    }
    fn parse_def(&mut self, span: Span) -> Result<Stmt, Box<dyn Error>> {
        self.expect(Token::Fn)?;
        let name = self.expect_ident()?;
        let params = self.parse_fn_params()?;
        let body = self.parse_brace_block()?;
        Ok(Stmt::Def {
            name,
            params: params.into(),
            body: body.into(),
            span,
        })
    }
    fn parse_fn_params(&mut self) -> Result<Vec<FuncParam>, Box<dyn Error>> {
        let mut params = vec![];
        self.skip_newlines_inside_delimiter();
        if self.at(&Token::LParen) {
            self.bump();
            // Newlines inside default expressions must be transparent, as in `parse_args`.
            let saved = self.enter_delimiter()?;
            let mut seen = HashSet::new();
            let mut seen_default = false;
            let parsed = self.parse_comma_separated(Token::RParen, |p| {
                let name = p.parse_unique_param(&mut seen, "function")?;
                p.skip_newlines_inside_delimiter();
                let default = if p.at(&Token::Eq) {
                    p.bump();
                    seen_default = true;
                    Some(p.parse_expr()?)
                } else {
                    if seen_default {
                        return Err(FlareError::parse(
                            "parameter without default cannot follow parameter with default",
                            p.peek_span(),
                        )
                        .into());
                    }
                    None
                };
                Ok(FuncParam { name, default })
            });
            self.leave_delimiter(saved);
            params = parsed?;
            self.expect(Token::RParen)?;
        }
        Ok(params)
    }
    fn parse_return(&mut self, span: Span) -> Result<Stmt, Box<dyn Error>> {
        self.expect(Token::Return)?;
        if matches!(
            self.peek(),
            Token::Newline | Token::Semicolon | Token::RBrace | Token::Eof
        ) {
            Ok(Stmt::Return(None, span))
        } else {
            Ok(Stmt::Return(Some(self.parse_expr()?), span))
        }
    }
    fn parse_if_expr(&mut self) -> Result<Expr, Box<dyn Error>> {
        let span = self.peek_span().unwrap_or(Span::new(1, 1));
        self.expect(Token::If)?;
        self.suppress_block_calls += 1;
        // `if if if ...` のように条件式そのものが再帰の入口になる。本体ブロックは
        // `parse_brace_block_with_params` が数えるので、ここでは条件式だけを 1 段
        // として数え、if 1 つにつき必ず 1 段になるようにする(`else if` の再帰は
        // 下の明示的な enter/leave が担当する)。
        let cond = self.with_nesting(|parser| parser.parse_expr());
        self.suppress_block_calls -= 1;
        let cond = cond?;
        let then_body = self.parse_brace_block()?;
        // Without an `else` the newline ends this statement (spec §2).
        self.skip_newlines_if_followed_by(&[Token::Else]);
        let mut else_body = vec![];
        if self.at(&Token::Else) {
            self.bump();
            // `rescue` と同じく、本体の前の改行は delimiter の外でも無視する。
            self.skip_newlines();
            // `else if ...` は else の直後が If なら再帰的にパースし、
            // else_body に1文だけ入れる。`elsif` は増やさない。
            if self.at(&Token::If) {
                self.enter_nesting()?;
                let nested = self.parse_if_expr();
                self.leave_nesting();
                else_body = vec![Stmt::Expr(nested?)];
            } else {
                else_body = self.parse_brace_block()?;
            }
        }
        Ok(Expr::new(
            ExprKind::If {
                cond: Box::new(cond),
                then_body,
                else_body,
            },
            span,
        ))
    }
    fn parse_while_expr(&mut self) -> Result<Expr, Box<dyn Error>> {
        let span = self.peek_span().unwrap_or(Span::new(1, 1));
        self.expect(Token::While)?;
        self.suppress_block_calls += 1;
        // if と同じく、条件式の再帰を本体ブロックとは別に 1 段として数える。
        let cond = self.with_nesting(|parser| parser.parse_expr());
        self.suppress_block_calls -= 1;
        let cond = cond?;
        let body = self.parse_brace_block()?;
        Ok(Expr::new(
            ExprKind::While {
                cond: Box::new(cond),
                body,
            },
            span,
        ))
    }
    fn skip_rescue_newlines(&mut self) {
        self.skip_newlines();
        self.rescue_continuation = self.at(&Token::Eof);
    }

    fn parse_try_rescue(&mut self) -> Result<Expr, Box<dyn Error>> {
        let span = self.peek_span().unwrap_or(Span::new(1, 1));
        self.expect(Token::Try)?;
        // 仕様 §2: delimiter の内側では `try` と本体 `{` の間の改行も無視する。
        self.skip_newlines_inside_delimiter();
        let try_body = self.parse_brace_block()?;
        self.skip_rescue_newlines();
        self.expect(Token::Rescue)?;
        self.skip_rescue_newlines();
        let err_param = if self.at(&Token::OrOr) {
            self.bump();
            None
        } else if self.at(&Token::Pipe) {
            self.bump();
            self.skip_rescue_newlines();
            let param = if self.at(&Token::Pipe) {
                None
            } else {
                let name = self.expect_ident()?;
                self.skip_rescue_newlines();
                Some(name)
            };
            self.expect(Token::Pipe)?;
            param
        } else {
            None
        };
        self.skip_rescue_newlines();
        let rescue_body = self.parse_brace_block()?;
        Ok(Expr::new(
            ExprKind::TryRescue {
                try_body,
                err_param,
                rescue_body,
            },
            span,
        ))
    }
    fn parse_expr(&mut self) -> Result<Expr, Box<dyn Error>> {
        self.parse_or()
    }
    fn parse_or(&mut self) -> Result<Expr, Box<dyn Error>> {
        let mut left = self.parse_and()?;
        self.skip_newlines_inside_delimiter();
        // A left-associative chain builds one AST level per iteration, but the
        // loop itself is iterative. Charge nesting so the limit fires before a
        // deep chain exists; otherwise the rejected AST would be freed by the
        // recursive `Box` drop after parsing and could overflow a small stack.
        let mut chain = 0usize;
        while self.at(&Token::OrOr) {
            self.enter_nesting()?;
            chain += 1;
            let span = left.span;
            self.bump();
            self.skip_newlines();
            let right = self.parse_and()?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op: BinOp::Or,
                    right: Box::new(right),
                },
                span,
            );
            self.skip_newlines_inside_delimiter();
        }
        self.leave_nesting_chain(chain);
        Ok(left)
    }
    fn parse_and(&mut self) -> Result<Expr, Box<dyn Error>> {
        let mut left = self.parse_comparison()?;
        self.skip_newlines_inside_delimiter();
        let mut chain = 0usize;
        while self.at(&Token::AndAnd) {
            self.enter_nesting()?;
            chain += 1;
            let span = left.span;
            self.bump();
            self.skip_newlines();
            let right = self.parse_comparison()?;
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op: BinOp::And,
                    right: Box::new(right),
                },
                span,
            );
            self.skip_newlines_inside_delimiter();
        }
        self.leave_nesting_chain(chain);
        Ok(left)
    }
    fn parse_comparison(&mut self) -> Result<Expr, Box<dyn Error>> {
        self.parse_binary_level(0)
    }
    /// 二項演算子を優先順位テーブルで一段ずつ読む。深い level ほど強い。
    /// 各 level は左結合のループで、次の level(または単項)へ再帰する。
    fn parse_binary_level(&mut self, level: usize) -> Result<Expr, Box<dyn Error>> {
        let mut left = if level + 1 < BINARY_LEVELS.len() {
            self.parse_binary_level(level + 1)?
        } else {
            self.parse_unary()?
        };
        self.skip_newlines_inside_delimiter();
        let mut chain = 0usize;
        while let Some(op) = BINARY_LEVELS[level]
            .iter()
            .find(|(t, _)| self.at(t))
            .map(|(_, op)| *op)
        {
            // Same reasoning as `parse_or`: each iteration adds an AST level.
            self.enter_nesting()?;
            chain += 1;
            let span = left.span;
            self.bump();
            self.skip_newlines();
            let right = if level + 1 < BINARY_LEVELS.len() {
                self.parse_binary_level(level + 1)?
            } else {
                self.parse_unary()?
            };
            left = Expr::new(
                ExprKind::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                },
                span,
            );
            self.skip_newlines_inside_delimiter();
        }
        self.leave_nesting_chain(chain);
        Ok(left)
    }
    fn parse_unary(&mut self) -> Result<Expr, Box<dyn Error>> {
        self.skip_newlines_inside_delimiter();
        if self.at(&Token::Bang) {
            let span = self.peek_span().unwrap_or(Span::new(1, 1));
            self.bump();
            let expr = self.with_nesting(|parser| parser.parse_unary())?;
            return Ok(Expr::new(
                ExprKind::Unary {
                    op: UnOp::Not,
                    expr: Box::new(expr),
                },
                span,
            ));
        }
        if self.at(&Token::Minus) {
            let span = self.peek_span().unwrap_or(Span::new(1, 1));
            self.bump();
            let expr = self.with_nesting(|parser| parser.parse_unary())?;
            return Ok(Expr::new(
                ExprKind::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(expr),
                },
                span,
            ));
        }
        self.parse_call()
    }
    fn parse_call(&mut self) -> Result<Expr, Box<dyn Error>> {
        let mut expr = self.parse_primary()?;
        // Postfix operators (`a.b`, `a.b()`, `a[i]`, `a()`) are parsed in a
        // loop, but each one wraps `expr` in a new AST level. Charge nesting
        // per iteration for the same reason as the binary loops: a rejected
        // `x.a.a...` chain must not be built thousands of levels deep only to
        // overflow the stack in its recursive `Drop`.
        let mut chain = 0usize;
        loop {
            self.skip_newlines_inside_delimiter();
            self.skip_newlines_if_followed_by(&[Token::Dot, Token::SafeDot]);
            let safe = self.at(&Token::SafeDot);
            if self.at(&Token::Dot) || safe {
                self.enter_nesting()?;
                chain += 1;
                let span = expr.span;
                self.bump();
                self.skip_newlines();
                if !safe
                    && matches!(expr.kind, ExprKind::Int(_))
                    && matches!(self.peek(), Token::Int(_))
                {
                    return Err(self.parse_err("floating-point literals are not supported"));
                }
                let name = self.expect_ident()?;
                self.skip_newlines_inside_delimiter();
                let receiver = Box::new(expr);
                let kind = if self.is_arg_start()
                    || name.ends_with('?')
                    || (self.at(&Token::LBrace) && self.suppress_block_calls == 0)
                {
                    let args = self.parse_args()?;
                    let block = self.parse_optional_brace_block()?;
                    if safe {
                        ExprKind::SafeCall {
                            receiver,
                            name,
                            args,
                            block,
                        }
                    } else {
                        ExprKind::Call {
                            receiver: Some(receiver),
                            name,
                            args,
                            block,
                        }
                    }
                } else if safe {
                    ExprKind::SafeFieldAccess { receiver, name }
                } else {
                    ExprKind::FieldAccess { receiver, name }
                };
                expr = Expr::new(kind, span);
            } else if self.at(&Token::LBracket) {
                self.enter_nesting()?;
                chain += 1;
                let span = expr.span;
                self.bump();
                self.depth += 1;
                let saved_suppress = self.suppress_block_calls;
                self.suppress_block_calls = 0;
                self.skip_newlines();
                let index = self.parse_expr();
                self.skip_newlines();
                self.suppress_block_calls = saved_suppress;
                self.depth -= 1;
                let index = index?;
                self.expect(Token::RBracket)?;
                expr = Expr::new(
                    ExprKind::Index {
                        base: Box::new(expr),
                        index: Box::new(index),
                    },
                    span,
                );
            } else if self.at(&Token::LParen) {
                self.enter_nesting()?;
                chain += 1;
                let span = expr.span;
                let args = self.parse_args()?;
                let block = self.parse_optional_brace_block()?;
                expr = Expr::new(
                    ExprKind::Invoke {
                        callee: Box::new(expr),
                        args,
                        block,
                    },
                    span,
                );
            } else {
                break;
            }
        }
        self.leave_nesting_chain(chain);
        Ok(expr)
    }
    fn parse_primary(&mut self) -> Result<Expr, Box<dyn Error>> {
        let span = self.peek_span().unwrap_or(Span::new(1, 1));
        match self.peek() {
            Token::Int(v) => {
                let v = *v;
                self.bump();
                Ok(Expr::new(ExprKind::Int(v), span))
            }
            Token::Str(_) => {
                let parts = self.take_string_parts();
                self.expr_from_string_parts(parts, span)
            }
            Token::True => {
                self.bump();
                Ok(Expr::new(ExprKind::Bool(true), span))
            }
            Token::False => {
                self.bump();
                Ok(Expr::new(ExprKind::Bool(false), span))
            }
            Token::Nil => {
                self.bump();
                Ok(Expr::new(ExprKind::Nil, span))
            }
            Token::Fn => {
                self.bump();
                if let Token::Ident(_) = self.peek() {
                    return Err(
                        self.parse_err("named function definition cannot be used as an expression")
                    );
                }
                let params = self.parse_fn_params()?;
                let body = self.parse_brace_block()?;
                Ok(Expr::new(
                    ExprKind::Fn {
                        params: params.into(),
                        body: body.into(),
                    },
                    span,
                ))
            }
            Token::Ident(_) => {
                let name = self.expect_ident()?;
                self.skip_newlines_inside_delimiter();
                // `(` 付き・引数開始トークン・`{` ブロックのいずれかが続けば
                // 呼び出し。`parse_args` は空の引数列を返すので `LBrace` の
                // 分岐は不要(ブロックは `parse_optional_brace_block` が読む)。
                if self.at(&Token::LParen)
                    || self.is_arg_start()
                    || (self.at(&Token::LBrace) && self.suppress_block_calls == 0)
                {
                    let args = self.parse_args()?;
                    Ok(Expr::new(
                        ExprKind::Call {
                            receiver: None,
                            name,
                            args,
                            block: self.parse_optional_brace_block()?,
                        },
                        span,
                    ))
                } else {
                    Ok(Expr::new(ExprKind::Var(name), span))
                }
            }
            Token::LParen => {
                self.bump();
                let saved = self.enter_delimiter()?;
                self.skip_newlines();
                let out = self.parse_expr();
                self.skip_newlines();
                self.leave_delimiter(saved);
                let out = out?;
                self.expect(Token::RParen)?;
                Ok(out)
            }
            Token::LBrace => self.parse_map_literal(span),
            Token::LBracket => self.parse_array_literal(span),
            Token::If => self.parse_if_expr(),
            Token::While => self.parse_while_expr(),
            Token::Try => self.parse_try_rescue(),
            t => Err(self.parse_err(format!("unexpected token: {t}"))),
        }
    }
    fn parse_map_literal(&mut self, span: Span) -> Result<Expr, Box<dyn Error>> {
        self.expect(Token::LBrace)?;
        let saved = self.enter_delimiter()?;
        let entries = self.parse_map_entries();
        self.leave_delimiter(saved);
        let entries = entries?;
        self.expect(Token::RBrace)?;
        Ok(Expr::new(ExprKind::Map(entries), span))
    }
    fn parse_map_entries(&mut self) -> Result<Vec<(String, Expr)>, Box<dyn Error>> {
        let mut seen = HashSet::new();
        self.parse_comma_separated(Token::RBrace, |p| {
            let span = p.peek_span();
            let identifier_key = matches!(p.peek(), Token::Ident(_));
            let key = match p.peek() {
                Token::Str(_) => match p.take_string_parts().as_mut_slice() {
                    [StrPart::Lit(s)] => mem::take(s),
                    _ => {
                        return Err(FlareError::parse(
                            "interpolation is not allowed in map keys",
                            span,
                        )
                        .into())
                    }
                },
                Token::Ident(_) => p.expect_ident()?,
                t => {
                    return Err(
                        p.parse_err(format!("object key must be string or identifier, got {t}"))
                    )
                }
            };
            let key = require_unique(&mut seen, key, span, "map key")?;
            p.skip_newlines_inside_delimiter();
            p.expect(Token::Colon)?;
            let value = if identifier_key {
                p.parse_label_value(&key, span)?
            } else {
                p.parse_expr()?
            };
            Ok((key, value))
        })
    }

    fn parse_label_value(
        &mut self,
        name: &str,
        span: Option<Span>,
    ) -> Result<Expr, Box<dyn Error>> {
        self.skip_newlines_inside_delimiter();
        if matches!(
            self.peek(),
            Token::Comma
                | Token::RParen
                | Token::RBracket
                | Token::RBrace
                | Token::Newline
                | Token::Semicolon
                | Token::Eof
        ) {
            Ok(Expr::new(
                ExprKind::Var(name.to_owned()),
                span.unwrap_or(Span::new(1, 1)),
            ))
        } else {
            self.parse_expr()
        }
    }

    fn parse_array_literal(&mut self, span: Span) -> Result<Expr, Box<dyn Error>> {
        self.expect(Token::LBracket)?;
        let saved = self.enter_delimiter()?;
        let items = self.parse_array_items();
        self.leave_delimiter(saved);
        let items = items?;
        self.expect(Token::RBracket)?;
        Ok(Expr::new(ExprKind::Array(items), span))
    }
    /// delimiter 内のカンマ区切り列を読む。要素前後の改行を無視し、
    /// 末尾カンマを許す。`end` 自体の消費は呼び出し側が行う。
    fn parse_comma_separated<T>(
        &mut self,
        end: Token,
        mut item: impl FnMut(&mut Self) -> Result<T, Box<dyn Error>>,
    ) -> Result<Vec<T>, Box<dyn Error>> {
        self.skip_newlines();
        let mut out = vec![];
        if !self.at(&end) {
            loop {
                out.push(item(self)?);
                self.skip_newlines();
                if self.at(&Token::Comma) {
                    self.bump();
                    self.skip_newlines();
                    if self.at(&end) {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        Ok(out)
    }
    fn parse_array_items(&mut self) -> Result<Vec<Expr>, Box<dyn Error>> {
        self.parse_comma_separated(Token::RBracket, |p| p.parse_expr())
    }
    fn parse_arg(&mut self) -> Result<CallArg, Box<dyn Error>> {
        if let Some((name, value)) = self.parse_kwarg()? {
            Ok(CallArg::Keyword { name, value })
        } else {
            Ok(CallArg::Positional(self.parse_expr()?))
        }
    }

    // Keep positional and keyword arguments in one sequence.  The runtime
    // later separates them for parameter binding, but evaluation must retain
    // this source order.
    fn parse_args(&mut self) -> Result<ParsedArgs, Box<dyn Error>> {
        if self.at(&Token::LParen) {
            self.bump();
            let saved = self.enter_delimiter()?;
            let parsed = self.parse_comma_separated(Token::RParen, |p| p.parse_arg());
            self.leave_delimiter(saved);
            let args = parsed?;
            self.expect(Token::RParen)?;
            return Ok(args);
        }
        if self.is_arg_start() {
            let mut args = vec![];
            loop {
                // 括弧なし引数は区切りが無いため、`f f f ... 1` の引数式の再帰が
                // そのまま Rust のスタックになる。括弧ありの引数リストと同じく、
                // 引数 1 つを 1 段として数える。
                args.push(self.with_nesting(|parser| parser.parse_arg())?);
                if self.at(&Token::Comma) {
                    self.bump();
                } else {
                    break;
                }
            }
            return Ok(args);
        }
        Ok(vec![])
    }
    fn expr_from_string_parts(
        &self,
        mut parts: Vec<StrPart>,
        span: Span,
    ) -> Result<Expr, Box<dyn Error>> {
        if let [StrPart::Lit(s)] = parts.as_mut_slice() {
            return Ok(Expr::new(ExprKind::Str(mem::take(s)), span));
        }
        let mut pieces = vec![];
        for part in parts {
            match part {
                StrPart::Lit(s) => pieces.push(StrPiece::Lit(s)),
                StrPart::Interp(tokens) => pieces.push(StrPiece::Expr(
                    Self::parse_embedded_tokens(tokens, self.limits)?,
                )),
            }
        }
        Ok(Expr::new(ExprKind::StrInterp(pieces), span))
    }

    /// 補間の中身(トークン列、末尾 Eof 付き)を単一の式として読む。
    /// 前後の改行・`;` は許すが、文が 2 つ以上あるとエラー。
    ///
    /// ここでは `max_tokens` を再検査しない。`parse_program` の
    /// `check_token_budget` が `count_source_tokens` で補間内のトークンまで
    /// 含めて数えるため、ここで同じ budget を掛けると二重計上になる。
    /// 構文の深さ(`max_depth`)は補間ごとに独立した経路なので別途検査する。
    fn parse_embedded_tokens(
        tokens: Vec<SpannedToken>,
        limits: ParserLimits,
    ) -> Result<Expr, Box<dyn Error>> {
        let mut parser = Parser::from_spanned_with_limits(tokens, limits);
        parser.skip_separators();
        let expr = parser.parse_expr()?;
        parser.skip_separators();
        if !parser.at(&Token::Eof) {
            return Err(
                FlareError::parse("interpolation must contain a single expression", None).into(),
            );
        }
        Ok(expr)
    }

    fn parse_kwarg(&mut self) -> Result<Option<(String, Expr)>, Box<dyn Error>> {
        if !matches!(self.peek(), Token::Ident(_)) {
            return Ok(None);
        }
        let mut colon = 1;
        while self.depth > 0 && self.peek_n(colon) == Some(&Token::Newline) {
            colon += 1;
        }
        if self.peek_n(colon) != Some(&Token::Colon) {
            return Ok(None);
        }
        let span = self.peek_span();
        let name = self.expect_ident()?;
        self.pos += colon;
        let value = self.parse_label_value(&name, span)?;
        Ok(Some((name, value)))
    }
    fn parse_optional_brace_block(&mut self) -> Result<Option<Block>, Box<dyn Error>> {
        if !self.at(&Token::LBrace) || self.suppress_block_calls > 0 {
            return Ok(None);
        }
        Ok(Some(self.parse_brace_block_with_params()?.0))
    }
    fn parse_brace_block(&mut self) -> Result<Vec<Stmt>, Box<dyn Error>> {
        let (block, params_span) = self.parse_brace_block_with_params()?;
        if !block.params.is_empty() {
            return Err(
                FlareError::parse("block parameters are not allowed here", params_span).into(),
            );
        }
        Ok(block.body)
    }
    fn parse_brace_block_with_params(&mut self) -> Result<(Block, Option<Span>), Box<dyn Error>> {
        // ブロック (`if` / `while` / `fn` / call block) も再帰して parse_stmt に
        // 戻るため、式の production と同じくここで深さを制限する。これをしないと
        // `max_tokens` に遠く及ばない深い `if 1 { if 1 { ... } }` が
        // ガードに届く前にスタックを枯渇させる。
        self.enter_nesting()?;
        // A brace block is a statement sequence, even when it appears inside
        // an array/map/argument delimiter. Save the expression depth so an
        // outer delimiter cannot make a newline in this block join operators
        // or postfix expressions from adjacent statements.
        let saved_depth = self.depth;
        self.depth = 0;
        let saved_suppress = self.suppress_block_calls;
        self.suppress_block_calls = 0;
        let result = self.parse_brace_block_contents();
        self.suppress_block_calls = saved_suppress;
        self.depth = saved_depth;
        self.leave_nesting();
        result
    }

    fn parse_brace_block_contents(&mut self) -> Result<(Block, Option<Span>), Box<dyn Error>> {
        self.expect(Token::LBrace)?;
        // `{\n|x| ... }` のようにパラメータリストの直前に改行が置けるようにする。
        self.skip_newlines();
        let params_span = self.peek_span();
        let params = self.parse_block_params()?;
        // 本文は「文の並び」なので `;` も文の区切りとして扱う。
        self.skip_separators();
        let mut body = vec![];
        while !self.at(&Token::RBrace) {
            body.push(self.parse_stmt()?);
            self.require_statement_separator(&Token::RBrace)?;
        }
        self.expect(Token::RBrace)?;
        let params_span = params_span.filter(|_| !params.is_empty());
        Ok((Block { params, body }, params_span))
    }
    fn parse_block_params(&mut self) -> Result<Vec<String>, Box<dyn Error>> {
        // 空パラメータ `||` は lexer が OrOr 1 トークンにまとめるため、ここで吸収する。
        if self.at(&Token::OrOr) {
            self.bump();
            return Ok(vec![]);
        }
        if !self.at(&Token::Pipe) {
            return Ok(vec![]);
        }
        self.bump();
        self.skip_newlines();
        let mut params = vec![];
        if self.at(&Token::Pipe) {
            self.bump();
            return Ok(params);
        }
        let mut seen = HashSet::new();
        loop {
            params.push(self.parse_unique_param(&mut seen, "block")?);
            self.skip_newlines();
            if self.at(&Token::Comma) {
                self.bump();
                self.skip_newlines();
                if self.at(&Token::Pipe) {
                    break;
                }
            } else {
                break;
            }
        }
        self.expect(Token::Pipe)?;
        Ok(params)
    }
    fn parse_unique_param(
        &mut self,
        seen: &mut HashSet<String>,
        kind: &str,
    ) -> Result<String, Box<dyn Error>> {
        let span = self.peek_span();
        let name = self.expect_ident()?;
        require_unique(seen, name, span, &format!("{kind} parameter"))
    }
    fn is_arg_start(&self) -> bool {
        matches!(
            self.peek(),
            Token::Int(_)
                | Token::Str(_)
                | Token::Ident(_)
                | Token::True
                | Token::False
                | Token::Nil
                | Token::LParen
                | Token::Bang
        )
    }
    /// 文の区切り(改行または `;`)をスキップする。ブロック本文・プログラム
    /// トップレベルなど「文の並び」の境界で使う。
    fn skip_separators(&mut self) {
        while self.at(&Token::Newline) || self.at(&Token::Semicolon) {
            self.bump();
        }
    }
    /// 文の直後で区切りを要求する。終端(`Eof` / `RBrace`)なら何もしない。
    /// 隣接した文は位置付きの構文エラーにする。
    fn require_statement_separator(&mut self, end: &Token) -> Result<(), Box<dyn Error>> {
        if self.at(end) {
            return Ok(());
        }
        if self.at(&Token::Newline) || self.at(&Token::Semicolon) {
            self.skip_separators();
            return Ok(());
        }
        Err(self.parse_err("expected newline or `;` between statements"))
    }
    /// delimiter の内側だけで式中の改行を透過的に無視する。delimiter の外側では
    /// 改行を文の区切りとして残す。
    fn skip_newlines_inside_delimiter(&mut self) {
        if self.depth > 0 {
            self.skip_newlines();
        }
    }
    /// delimiter(リテラル・引数リスト・仮引数リスト等)の内側の改行だけを
    /// スキップする。`;` は文の区切りのままなのでスキップしない(エラーになる)。
    fn skip_newlines(&mut self) {
        while self.at(&Token::Newline) {
            self.bump();
        }
    }
    /// 次の非改行トークンが `tokens` のいずれかなら、その間の改行を読み飛ばす。
    /// 一致しない場合は位置を元に戻す。delimiter の内外によらず使える。
    /// 式継続判定(行末の二項演算子 / 行末 `.` / 次行先頭の `.` や `else` = 仕様 §2)に使う。
    fn skip_newlines_if_followed_by(&mut self, tokens: &[Token]) {
        let start = self.pos;
        while self.at(&Token::Newline) {
            self.bump();
        }
        if start == self.pos {
            return;
        }
        if !tokens.iter().any(|t| self.at(t)) {
            self.pos = start;
        }
    }
    /// `max_tokens` を検査する。
    ///
    /// 補間(`StrPart::Interp`)の中のトークンも source budget に含まれる。
    /// lexer はそれらを `tokens_emitted` に数えるが、`Parser::new` /
    /// `from_spanned` を直接使う呼び出し側では lexer の budget を通らない
    /// ため、Parser 側でも同じ数え方を強制する。
    fn check_token_budget(&mut self) -> Result<(), Box<dyn Error>> {
        // `count_source_tokens` skips synthetic EOF the same way the lexer
        // omits it from `tokens_emitted`, so exact-at-limit decisions match.
        let count = *self
            .source_token_count
            .get_or_insert_with(|| self.tokens.source_count());
        let Some(max) = self.limits.max_tokens else {
            return Ok(());
        };
        if count > max {
            return Err(self.parse_err(format!("token limit exceeded (max {max})")));
        }
        Ok(())
    }

    fn enter_nesting(&mut self) -> Result<(), Box<dyn Error>> {
        if let Some(max) = self.limits.max_depth {
            if self.nesting >= max {
                return Err(self.parse_err(format!("parser nesting limit exceeded (max {max})")));
            }
        }
        // Same guard as the evaluator (issue #317): raising `max_depth` on a
        // small stack must still fail with a positioned error instead of
        // aborting the process with a stack overflow (issue #417).
        if self.limits.max_depth.is_some() && native_stack_left() == Some(0) {
            return Err(self.parse_err("native stack limit exceeded"));
        }
        self.nesting = self.nesting.saturating_add(1);
        Ok(())
    }

    fn leave_nesting(&mut self) {
        self.nesting = self.nesting.saturating_sub(1);
    }

    /// Release the nesting charged by one left-associative chain.
    ///
    /// The chain parsers (`parse_or`, `parse_and`, `parse_binary_level`,
    /// `parse_call`) call `enter_nesting` once per loop iteration so a
    /// too-deep chain is rejected before its AST is built.  Once the chain is
    /// complete it is a single expression again, so all those charges have to
    /// be returned in one step; charging them for the rest of the statement
    /// would reject unrelated sibling expressions.
    fn leave_nesting_chain(&mut self, levels: usize) {
        self.nesting = self.nesting.saturating_sub(levels);
    }

    fn with_nesting<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Box<dyn Error>>,
    ) -> Result<T, Box<dyn Error>> {
        self.enter_nesting()?;
        let result = f(self);
        self.leave_nesting();
        result
    }

    /// Enter a delimiter (parens, index, argument list, array/map literal).
    ///
    /// Inside a `(`/`[`/`{` literal, a trailing `{ ... }` can never start a
    /// block-call body, so the `if`/`while` restriction that forbids them in
    /// a condition does not apply here (issue #421). This mirrors
    /// `parse_brace_block`, which also drops `suppress_block_calls` to 0
    /// while reading the block body.
    fn enter_delimiter(&mut self) -> Result<usize, Box<dyn Error>> {
        self.enter_nesting()?;
        self.depth += 1;
        let saved = self.suppress_block_calls;
        self.suppress_block_calls = 0;
        Ok(saved)
    }

    fn leave_delimiter(&mut self, saved: usize) {
        self.suppress_block_calls = saved;
        self.depth -= 1;
        self.leave_nesting();
    }

    /// Refuses a program that nests deeper than `max`.
    ///
    /// The parser counts the levels while it reads. That is not enough for an
    /// interpolated expression, which has a parser of its own, or for a program
    /// that a host has built.
    ///
    /// The walk has its own stack. If it were recursive, it would overflow the
    /// native one on the programs that it is here to refuse.
    pub fn validate_stmt_depth(stmts: &[Stmt], max: usize) -> Result<(), Box<dyn Error>> {
        enum Node<'a> {
            Stmt(&'a Stmt),
            Expr(&'a Expr),
        }
        let mut stack: Vec<_> = stmts.iter().rev().map(|s| (Node::Stmt(s), 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            if depth > max {
                let span = match node {
                    Node::Stmt(stmt) => stmt.span(),
                    Node::Expr(expr) => expr.span,
                };
                return Err(FlareError::parse(
                    format!("parser nesting limit exceeded (max {max}, observed {depth})"),
                    Some(span),
                )
                .into());
            }
            let stmt = |child| (Node::Stmt(child), depth + 1);
            let expr = |child| (Node::Expr(child), depth + 1);
            let first = stack.len();
            match node {
                Node::Stmt(Stmt::Return(None, _)) => {}
                Node::Stmt(
                    Stmt::Expr(value) | Stmt::Assign { value, .. } | Stmt::Return(Some(value), _),
                ) => stack.push((Node::Expr(value), depth)),
                Node::Stmt(Stmt::Def { params, body, .. }) => {
                    stack.extend(params.iter().filter_map(|p| p.default.as_ref()).map(expr));
                    stack.extend(body.iter().map(stmt));
                }
                Node::Expr(node) => match &node.kind {
                    ExprKind::Int(_)
                    | ExprKind::Str(_)
                    | ExprKind::Bool(_)
                    | ExprKind::Nil
                    | ExprKind::Var(_) => {}
                    ExprKind::StrInterp(pieces) => {
                        stack.extend(pieces.iter().filter_map(|piece| match piece {
                            StrPiece::Expr(child) => Some(expr(child)),
                            StrPiece::Lit(_) => None,
                        }))
                    }
                    ExprKind::Unary { expr: child, .. }
                    | ExprKind::SafeFieldAccess {
                        receiver: child, ..
                    }
                    | ExprKind::FieldAccess {
                        receiver: child, ..
                    } => stack.push(expr(child)),
                    ExprKind::Binary { left, right, .. }
                    | ExprKind::Index {
                        base: left,
                        index: right,
                    } => stack.extend([expr(left), expr(right)]),
                    ExprKind::Map(entries) => {
                        stack.extend(entries.iter().map(|(_, value)| expr(value)))
                    }
                    ExprKind::Array(items) => stack.extend(items.iter().map(expr)),
                    ExprKind::Call {
                        receiver,
                        args,
                        block,
                        ..
                    } => {
                        stack.extend(receiver.iter().map(|receiver| expr(receiver)));
                        stack.extend(args.iter().map(CallArg::value).map(expr));
                        stack.extend(block.iter().flat_map(|block| &block.body).map(stmt));
                    }
                    ExprKind::Invoke {
                        callee,
                        args,
                        block,
                    }
                    | ExprKind::SafeCall {
                        receiver: callee,
                        args,
                        block,
                        ..
                    } => {
                        stack.push(expr(callee));
                        stack.extend(args.iter().map(CallArg::value).map(expr));
                        stack.extend(block.iter().flat_map(|block| &block.body).map(stmt));
                    }
                    ExprKind::If {
                        cond,
                        then_body,
                        else_body,
                    } => {
                        stack.push(expr(cond));
                        stack.extend(then_body.iter().chain(else_body).map(stmt));
                    }
                    ExprKind::While { cond, body } => {
                        stack.push(expr(cond));
                        stack.extend(body.iter().map(stmt));
                    }
                    ExprKind::TryRescue {
                        try_body,
                        rescue_body,
                        ..
                    } => stack.extend(try_body.iter().chain(rescue_body).map(stmt)),
                    ExprKind::Fn { params, body } => {
                        stack.extend(params.iter().filter_map(|p| p.default.as_ref()).map(expr));
                        stack.extend(body.iter().map(stmt));
                    }
                },
            }
            stack[first..].reverse();
        }
        Ok(())
    }

    fn at(&self, token: &Token) -> bool {
        self.peek() == token
    }
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }
    fn peek_span(&self) -> Option<Span> {
        match &self.tokens {
            Tokens::Plain(_) => None,
            Tokens::Spanned(tokens) => tokens.get(self.pos).map(|s| s.span),
        }
    }
    fn parse_err(&self, message: impl Into<String>) -> Box<dyn Error> {
        FlareError::parse(message, self.peek_span()).into()
    }
    fn peek_n(&self, n: usize) -> Option<&Token> {
        self.tokens.get(self.pos + n)
    }
    fn bump(&mut self) {
        self.pos += 1;
    }
    fn expect(&mut self, token: Token) -> Result<(), Box<dyn Error>> {
        if self.peek() == &token {
            self.bump();
            Ok(())
        } else {
            Err(self.parse_err(format!("expected {token}, got {}", self.peek())))
        }
    }
    fn expect_ident(&mut self) -> Result<String, Box<dyn Error>> {
        let Some(Token::Ident(name)) = self.tokens.get_mut(self.pos) else {
            return Err(self.parse_err(format!("expected ident, got {}", self.peek())));
        };
        let name = mem::take(name);
        self.bump();
        Ok(name)
    }
    fn take_string_parts(&mut self) -> Vec<StrPart> {
        let Some(Token::Str(parts)) = self.tokens.get_mut(self.pos) else {
            unreachable!()
        };
        let parts = mem::take(parts);
        self.bump();
        parts
    }
}

/// Add `name` to the names `seen` so far, or fail at `span` if it is one of
/// them.
fn require_unique(
    seen: &mut HashSet<String>,
    name: String,
    span: Option<Span>,
    kind: &str,
) -> Result<String, Box<dyn Error>> {
    if !seen.insert(name.clone()) {
        return Err(FlareError::parse(format!("duplicate {kind}: {name}"), span).into());
    }
    Ok(name)
}

/// ソース上のトークン数を数える(補間内のトークンも含めて再帰的に数える)。
///
/// `max_tokens` は「補間のトークンを含めた source token 数」なので、
/// 最上位の `Vec<Token>` の長さだけでは数え切れない。補間の入れ子は
/// 文字列リテラルの深さと同じなので、補間がネストしてもこの再帰は
/// source のネスト数以内で終わる。
fn count_source_tokens<'a>(tokens: impl IntoIterator<Item = &'a Token>) -> usize {
    let mut count = 0usize;
    for token in tokens {
        // Top-level trailing `Eof` is synthetic (lex pushes it after
        // `tokens_emitted` stops). Skip every `Token::Eof` here; interpolation
        // closers live in `SpannedToken` form and are counted below.
        if matches!(token, Token::Eof) {
            continue;
        }
        count = count.saturating_add(1);
        if let Token::Str(parts) = token {
            for part in parts {
                if let StrPart::Interp(inner) = part {
                    count = count.saturating_add(count_spanned_source_tokens(inner));
                }
            }
        }
    }
    count
}

/// Count tokens inside an interpolation, matching lexer `tokens_emitted`.
///
/// The lexer counts the closing `}` via `next_token`, then stores `Eof` in its
/// place. Counting that `Eof` keeps the parser budget aligned with the lexer.
fn count_spanned_source_tokens(tokens: &[SpannedToken]) -> usize {
    let mut count = 0usize;
    for spanned in tokens {
        count = count.saturating_add(1);
        if let Token::Str(parts) = &spanned.token {
            for part in parts {
                if let StrPart::Interp(inner) = part {
                    count = count.saturating_add(count_spanned_source_tokens(inner));
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::ParserLimits;

    fn parse_with_depth(source: &str, max_depth: usize) -> Result<Vec<Stmt>, Box<dyn Error>> {
        let tokens = crate::lexer::lex(source)?;
        let limits = ParserLimits {
            max_tokens: None,
            max_depth: Some(max_depth),
            ..ParserLimits::default()
        };
        Parser::new_with_limits(tokens, limits).parse_program()
    }

    #[test]
    fn deeply_nested_blocks_are_rejected_by_the_depth_guard() {
        // `max_tokens` に遠く及ばない深さなので、token budget では防げない。
        // block の再帰に depth guard が無いとスタックを枯渇させる。
        let source = "if 1 {\n".repeat(64) + "1\n" + &"}\n".repeat(64);
        let err = parse_with_depth(&source, 8).unwrap_err();
        assert!(format!("{err}").contains("nesting limit exceeded"), "{err}");
    }

    #[test]
    fn deeply_nested_anonymous_functions_are_rejected_by_the_depth_guard() {
        let source = "fn() {\n".repeat(64) + "1\n" + &"}\n".repeat(64);
        let err = parse_with_depth(&source, 8).unwrap_err();
        assert!(format!("{err}").contains("nesting limit exceeded"), "{err}");
    }

    #[test]
    fn deeply_nested_if_and_while_conditions_are_rejected_during_parsing() {
        // The in-parser guard must fire while the condition is still being
        // parsed.  origin/main parses all 64 levels and only the post-parse AST
        // walk sees the depth, so the trailing `)` error wins there.  A
        // trailing token that lexes cleanly keeps the two behaviours
        // distinguishable without overflowing the test thread.
        let if_chain = "if ".repeat(64) + "true " + &"{1} ".repeat(64) + ")";
        let err = parse_with_depth(&if_chain, 8).unwrap_err();
        assert!(format!("{err}").contains("nesting limit exceeded"), "{err}");

        let while_chain = "while ".repeat(64) + "true " + &"{1} ".repeat(64) + ")";
        let err = parse_with_depth(&while_chain, 8).unwrap_err();
        assert!(format!("{err}").contains("nesting limit exceeded"), "{err}");
    }

    #[test]
    fn deeply_nested_bare_call_arguments_are_rejected_during_parsing() {
        // Same shape as above: on origin/main the 64 `f` arguments parse and
        // the trailing `)` is reported instead of the nesting limit.
        let source = "f ".repeat(64) + "1)";
        let err = parse_with_depth(&source, 8).unwrap_err();
        assert!(format!("{err}").contains("nesting limit exceeded"), "{err}");
    }

    #[test]
    fn if_conditions_and_bare_arguments_count_one_level_each() {
        // Each nested `if`/`while` in a condition, and each paren-less argument,
        // advances the budget by exactly one level.  The body block of an `if`
        // counts on its own, so a nested `if` chain in the condition must not be
        // charged twice for the same construct.
        assert!(parse_with_depth("if if if 1 {1} {1} {1}", 3).is_ok());
        assert!(parse_with_depth("if if if 1 {1} {1} {1}", 2).is_err());
        assert!(parse_with_depth("while while while true {1} {1} {1}", 3).is_ok());
        assert!(parse_with_depth("while while while true {1} {1} {1}", 2).is_err());
        assert!(parse_with_depth("f f f 1", 3).is_ok());
        assert!(parse_with_depth("f f f 1", 2).is_err());
    }

    #[test]
    fn condition_bare_calls_enforce_nesting_and_token_limits() {
        for head in ["if", "if false { 0 } else if", "while"] {
            for argument in ["1", "n: 1"] {
                let source = format!("{head} {}{argument} {{ 1 }}", "f ".repeat(64));
                let err = parse_with_depth(&source, 8).unwrap_err();
                assert!(err.to_string().contains("nesting limit exceeded"), "{err}");
            }
            let source = format!("{head} f f 1 {{ 1 }}");
            let depth = if head.starts_with("if false") { 4 } else { 3 };
            parse_with_depth(&source, depth).unwrap();
            assert!(parse_with_depth(&source, depth - 1).is_err());
            let tokens = crate::lexer::lex(&source).unwrap();
            let max = tokens.len() - 2;
            let err = Parser::new_with_limits(tokens, token_budget(max))
                .parse_program()
                .unwrap_err();
            assert!(err.to_string().contains("token limit exceeded"), "{err}");
        }
    }

    #[test]
    fn shallow_blocks_within_the_depth_limit_still_parse() {
        let source = "if 1 {\n".repeat(3) + "1\n" + &"}\n".repeat(3);
        let program = parse_with_depth(&source, 8).unwrap();
        // 入れ子の `if` は外側の 1 つの Stmt::Expr(Expr::If) になり、本体は内側に畳まれる。
        assert_eq!(program.len(), 1);
        assert!(matches!(
            program[0],
            Stmt::Expr(Expr {
                kind: ExprKind::If { .. },
                ..
            })
        ));
    }

    #[test]
    fn flat_program_is_allowed_at_depth_zero() {
        // 最外の構築物が depth 0 なので、guard の基準と post-parse walk の
        // 基準が一致していなければ `max_depth = 0` で平坦なコードまで落ちる。
        parse_with_depth("x = 1\ny = 2\n", 0).unwrap();
    }

    #[test]
    fn count_source_tokens_includes_interpolation_tokens() {
        // 補間の中身が source token budget に含まれることの確認。
        let tokens = crate::lexer::lex("\"a#{1 + 2}b\"").unwrap();
        let counted = count_source_tokens(&tokens);
        let interp: usize = tokens
            .iter()
            .filter_map(|t| match t {
                Token::Str(parts) => Some(parts.len()),
                _ => None,
            })
            .sum();
        assert!(
            counted > interp + 1,
            "counted {counted} should exceed the single outer string token"
        );
    }

    fn token_budget(max: usize) -> ParserLimits {
        ParserLimits {
            max_tokens: Some(max),
            ..ParserLimits::default()
        }
    }

    fn lex_ok(source: &str, max: usize) -> bool {
        crate::lexer::lex_with_limits(source, token_budget(max)).is_ok()
    }

    fn parse_ok_with_tokens(source: &str, max: usize) -> bool {
        let tokens = crate::lexer::lex(source).unwrap();
        Parser::new_with_limits(tokens, token_budget(max))
            .parse_program()
            .is_ok()
    }

    #[test]
    fn token_budget_exact_and_one_over_match_lexer_and_parser() {
        // Short literal: one real token. Exact limit accepts; one under rejects.
        assert!(lex_ok("1", 1));
        assert!(parse_ok_with_tokens("1", 1));
        assert!(!lex_ok("1", 0));
        assert!(!parse_ok_with_tokens("1", 0));

        // Interpolation counts the same way on both paths (inner tokens +
        // the closing `}` the lexer records as interp Eof).
        let interp = "\"a#{1}b\"";
        let counted = count_source_tokens(&crate::lexer::lex(interp).unwrap());
        assert_eq!(counted, 3);
        assert!(lex_ok(interp, counted));
        assert!(parse_ok_with_tokens(interp, counted));
        assert!(!lex_ok(interp, counted - 1));
        assert!(!parse_ok_with_tokens(interp, counted - 1));
    }

    #[test]
    fn everything_inside_a_construct_is_one_level_below_it() {
        let check = |source: &str, levels, column| {
            let tokens = crate::lexer::lex_spanned(source).unwrap();
            let program = Parser::from_spanned(tokens).parse_program().unwrap();
            Parser::validate_stmt_depth(&program, levels).unwrap();
            let err = Parser::validate_stmt_depth(&program, levels - 1).unwrap_err();
            let expected = format!("1:{column}: parser nesting limit exceeded");
            assert!(err.to_string().starts_with(&expected), "{source}: {err}");
        };
        // Each `@` is a place for an expression.
        let same_level = ["@", "a = @", "return @", "x; @; @"];
        let one_level_below = [
            "-@",
            "!@",
            "@ + @",
            "@[@]",
            "@.name",
            r##""#{@} and #{@}""##,
            "[@, @]",
            "{a: @, b: @}",
            "f(@, k: @) { @; @ }",
            "@.f(@)",
            "(@)(@, k: @) { @; @ }",
            "if @ { @; @ } else { @; @ }",
            "while @ { @; @ }",
            "try { @; @ } rescue { @; @ }",
            "fn(p = @, q = @) { @; @ }",
            "fn f(p = @, q = @) { @; @ }",
        ];
        for (levels, shapes) in [(0, &same_level[..]), (1, &one_level_below)] {
            for shape in shapes {
                for (at, _) in shape.match_indices('@') {
                    let (before, after) = (&shape[..at], &shape[at + 1..]);
                    let source = format!("{before}[[0]]{after}").replace('@', "x");
                    check(&source, levels + 2, at + 3);
                }
            }
        }
        // The first one is reported.
        check("[x, [[0]], [[0]]]; [[[0]]]", 3, 7);
    }

    #[test]
    fn nested_and_top_level_fn_args_and_bodies_share_depth_rules() {
        // Arrays create AST depth; parentheses do not.
        let deep = "[".repeat(4) + "1" + &"]".repeat(4);
        let top_args = format!("fn f(x = {deep}) {{ 1 }}");
        let nest_args = format!("if 1 {{ fn f(x = {deep}) {{ 1 }} }}");
        let top_body = format!("fn f() {{ {deep} }}");
        let nest_body = format!("if 1 {{ fn f() {{ {deep} }} }}");

        // Source entry: nested Def pays one extra level for the enclosing block.
        assert!(parse_with_depth(&top_args, 5).is_ok());
        assert!(parse_with_depth(&top_args, 4).is_err());
        assert!(parse_with_depth(&nest_args, 6).is_ok());
        assert!(parse_with_depth(&nest_args, 5).is_err());
        assert!(parse_with_depth(&top_body, 5).is_ok());
        assert!(parse_with_depth(&top_body, 4).is_err());
        assert!(parse_with_depth(&nest_body, 6).is_ok());
        assert!(parse_with_depth(&nest_body, 5).is_err());

        // Public AST entry applies the same Def args/body walk in both positions.
        for (src, ok_at, bad_at) in [
            (&top_args, 5usize, 4usize),
            (&nest_args, 6, 5),
            (&top_body, 5, 4),
            (&nest_body, 6, 5),
        ] {
            let program = parse_with_depth(src, 100).unwrap();
            assert!(
                Parser::validate_stmt_depth(&program, ok_at).is_ok(),
                "expected ok at {ok_at} for {src}"
            );
            assert!(
                Parser::validate_stmt_depth(&program, bad_at).is_err(),
                "expected err at {bad_at} for {src}"
            );
        }
    }
}
