use crate::{
    Error, FxIndexMap,
    ast::{
        AstNodes, BinaryOp, Closure, Expr, ExprId, FnDecl, Span, Stmt, StmtId, StructDecl,
        StructExpr, TupleStructDecl, Type, TypeId,
    },
    diagnostics::Diagnostics,
    interner::{StrId, StrInterner},
    scanner::{
        Scanner,
        Token::{self, *},
    },
};

bitflags::bitflags! {
    #[derive(Clone, Copy)]
    struct Restrictions: u8 {
        const DisallowStruct = 1 << 0;
    }
}

struct Checkpoint<'a> {
    scanner: Scanner<'a>,
    exprs: usize,
    stmts: usize,
    types: usize,
    diagnostics: usize,
    token: Token,
    prev_span: Span,
    had_error: bool,
    panic_mode: bool,
    restrictions: Restrictions,
}

pub struct Parser<'a> {
    scanner: Scanner<'a>,
    ast: &'a mut AstNodes,
    interner: &'a mut StrInterner,
    diagnostics: &'a mut Diagnostics,
    token: Token,
    prev_span: Span,
    had_error: bool,
    panic_mode: bool,
    restrictions: Restrictions,
}

impl<'a> Parser<'a> {
    pub fn new(
        source: &'a str,
        ast: &'a mut AstNodes,
        interner: &'a mut StrInterner,
        diagnostics: &'a mut Diagnostics,
    ) -> Self {
        Self {
            scanner: Scanner::new(source),
            ast,
            interner,
            diagnostics,
            token: Error,
            prev_span: Span::new(0, 0),
            had_error: false,
            panic_mode: false,
            restrictions: Restrictions::empty(),
        }
    }

    pub fn parse(&mut self) -> Result<Vec<StmtId>, Error> {
        self.advance();
        let mut nodes = Vec::new();
        while self.token != Token::Eof {
            nodes.push(declaration(self));
        }
        if self.had_error {
            Err(Error::Parse)
        } else {
            Ok(nodes)
        }
    }

    fn token_text(&mut self) -> StrId {
        self.interner.intern(self.scanner.token_text())
    }

    fn eat(&mut self, token: Token) -> bool {
        if self.token == token {
            self.advance();
            true
        } else {
            false
        }
    }

    fn lookahead<T>(&mut self, callback: impl FnOnce(&mut Self) -> T) -> T {
        let checkpoint = self.checkpoint();
        let result = callback(self);
        self.restore(checkpoint);
        result
    }

    fn with_restriction<T>(
        &mut self,
        restriction: Restrictions,
        callback: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let prev = self.restrictions;
        self.restrictions.insert(restriction);
        let result = callback(self);
        self.restrictions = prev;
        result
    }

    fn without_restriction<T>(
        &mut self,
        restriction: Restrictions,
        callback: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let prev = self.restrictions;
        self.restrictions.remove(restriction);
        let result = callback(self);
        self.restrictions = prev;
        result
    }

    fn checkpoint(&self) -> Checkpoint<'a> {
        Checkpoint {
            scanner: self.scanner.clone(),
            exprs: self.ast.exprs.len(),
            stmts: self.ast.stmts.len(),
            types: self.ast.types.len(),
            diagnostics: self.diagnostics.len(),
            token: self.token,
            prev_span: self.prev_span,
            had_error: self.had_error,
            panic_mode: self.panic_mode,
            restrictions: self.restrictions,
        }
    }

    fn restore(&mut self, c: Checkpoint<'a>) {
        self.scanner = c.scanner;
        self.ast.exprs.truncate(c.exprs);
        self.ast.stmts.truncate(c.stmts);
        self.ast.types.truncate(c.types);
        self.diagnostics.truncate(c.diagnostics);
        self.token = c.token;
        self.prev_span = c.prev_span;
        self.had_error = c.had_error;
        self.panic_mode = c.panic_mode;
        self.restrictions = c.restrictions;
    }

    fn advance(&mut self) {
        self.prev_span = self.scanner.span();
        loop {
            self.token = self.scanner.scan_token();
            if self.token == Error {
                self.error(self.scanner.error_message());
            } else if self.token != Comment {
                break;
            }
        }
    }

    fn consume(&mut self, token: Token, message: &str) {
        if self.token == token {
            self.advance();
            return;
        }

        self.error(message);
    }

    fn error(&mut self, message: &str) {
        self.error_at(message, self.scanner.span());
    }

    fn error_at(&mut self, message: &str, span: Span) {
        if self.panic_mode {
            return;
        }
        self.panic_mode = true;
        self.had_error = true;
        self.diagnostics.push(message, span);
    }
}

fn declaration(p: &mut Parser) -> StmtId {
    match p.token {
        LetKw => let_declaration(p),
        FnKw => fn_declaration(p),
        StructKw => struct_declaration(p),
        _ => expression_statement(p),
    }
}

fn let_declaration(p: &mut Parser) -> StmtId {
    p.advance();
    let start = p.prev_span;
    let name = p.token_text();
    p.consume(Identifier, "expect identifier");
    let type_annotation = if p.eat(Colon) { Some(typ(p)) } else { None };
    p.consume(Equal, "expect '='");
    let init = expression(p);
    p.consume(Semicolon, "expect ';'");
    p.ast.stmts.alloc(
        Stmt::Let {
            name,
            typ: type_annotation,
            init,
        },
        start.to(p.prev_span),
    )
}

fn type_params(p: &mut Parser) -> Box<[StmtId]> {
    let mut type_params = Vec::new();
    if p.eat(Less) {
        loop {
            let name = p.token_text();
            p.consume(Identifier, "expect identifier");
            type_params.push(p.ast.stmts.alloc(Stmt::TypeParam(name), p.prev_span));
            if !p.eat(Comma) {
                break;
            }
        }
        p.consume(Greater, "Expect '>'");
    }
    type_params.into()
}

fn fn_declaration(p: &mut Parser) -> StmtId {
    p.advance();
    let start = p.prev_span;
    let name = p.token_text();
    p.consume(Identifier, "expect identifier");
    let type_params = type_params(p);
    p.consume(OpenParen, "expect '('");
    let mut params = Vec::new();
    if p.token != CloseParen {
        loop {
            let name = p.token_text();
            p.consume(Identifier, "expect identifier");
            let param_span = p.prev_span;
            p.consume(Colon, "expect ':'");
            let typ = typ(p);
            params.push(
                p.ast
                    .stmts
                    .alloc(Stmt::Param { name, typ }, param_span.to(p.prev_span)),
            );
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseParen, "expect ')'");
    let return_typ = if p.eat(RightArrow) {
        Some(typ(p))
    } else {
        None
    };
    p.consume(OpenBrace, "expect '{'");
    let body = block_expr(p);
    p.ast.stmts.alloc(
        Stmt::Fn(Box::new(FnDecl {
            name,
            type_params,
            params: params.into(),
            return_typ,
            body,
        })),
        start.to(p.prev_span),
    )
}

fn struct_declaration(p: &mut Parser) -> StmtId {
    p.advance();
    let start = p.prev_span;
    let name = p.token_text();
    p.consume(Identifier, "expect identifier");

    let type_params = type_params(p);

    if p.eat(OpenParen) {
        let mut fields = Vec::new();
        if p.token != CloseParen {
            loop {
                fields.push(typ(p));
                if !p.eat(Comma) {
                    break;
                }
            }
        }
        p.consume(CloseParen, "expect ')'");
        p.consume(Semicolon, "expect ';'");
        return p.ast.stmts.alloc(
            Stmt::TupleStruct(Box::new(TupleStructDecl {
                name,
                type_params,
                fields: fields.into(),
            })),
            start.to(p.prev_span),
        );
    }

    p.consume(OpenBrace, "expect '{'");
    let mut fields = FxIndexMap::default();
    if p.token != CloseBrace {
        loop {
            let name = p.token_text();
            p.consume(Identifier, "expect identifier");
            let name_span = p.prev_span;
            p.consume(Colon, "expect ':'");
            let typ = typ(p);
            if fields.insert(name, typ).is_some() {
                p.error_at("duplicate field", name_span);
            };
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseBrace, "expect '}'");
    p.ast.stmts.alloc(
        Stmt::Struct(Box::new(StructDecl {
            name,
            type_params,
            fields,
        })),
        start.to(p.prev_span),
    )
}

fn expression_statement(p: &mut Parser) -> StmtId {
    let start = p.scanner.span();
    let expr = expression(p);
    let semi = p.eat(Semicolon);
    p.ast
        .stmts
        .alloc(Stmt::Expr { expr, semi }, start.to(p.prev_span))
}

fn typ(p: &mut Parser) -> TypeId {
    match p.token {
        Identifier => named_typ(p),
        FnKw => fn_typ(p),
        OpenParen => tuple_typ(p),
        OpenBracket => array_typ(p),
        Ampersand => ref_typ(p),
        _ => {
            p.error("unexpected token");
            p.ast.types.alloc(Type::Error, p.scanner.span())
        }
    }
}

fn named_typ(p: &mut Parser) -> TypeId {
    let name = p.token_text();
    p.advance();
    let start = p.prev_span;
    let type_args = type_args(p);
    p.ast.types.alloc(
        Type::Named {
            name,
            typ_args: type_args,
        },
        start.to(p.prev_span),
    )
}

fn type_args(p: &mut Parser) -> Option<Box<[TypeId]>> {
    if !p.eat(Less) {
        return None;
    }
    let mut args = Vec::new();
    loop {
        args.push(typ(p));
        if !p.eat(Comma) {
            break;
        }
    }
    p.consume(Greater, "Expect '>'");
    Some(args.into())
}

fn fn_typ(p: &mut Parser) -> TypeId {
    p.advance();
    let start = p.prev_span;
    p.consume(OpenParen, "expect '('");
    let mut params = Vec::new();
    if p.token != CloseParen {
        loop {
            params.push(typ(p));
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseParen, "expect ')'");
    let ret = if p.eat(RightArrow) {
        Some(typ(p))
    } else {
        None
    };
    p.ast.types.alloc(
        Type::Fn {
            params: params.into(),
            ret,
        },
        start.to(p.prev_span),
    )
}

fn tuple_typ(p: &mut Parser) -> TypeId {
    p.advance();
    let start = p.prev_span;
    if p.eat(CloseParen) {
        return p.ast.types.alloc(Type::Unit, start.to(p.prev_span));
    }

    let t = typ(p);
    if p.eat(CloseParen) {
        return t;
    }

    let mut types = vec![t];
    if p.eat(Comma) {
        loop {
            types.push(typ(p));
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseParen, "expect ')'");
    p.ast
        .types
        .alloc(Type::Tuple(types.into()), start.to(p.prev_span))
}

fn array_typ(p: &mut Parser) -> TypeId {
    p.advance();
    let start = p.prev_span;
    let element = typ(p);
    let typ = if p.eat(Semicolon) {
        let len = expression(p);
        p.consume(CloseBracket, "expect ']'");
        Type::Array { element, len }
    } else {
        p.consume(CloseBracket, "expect ']'");
        Type::DynArray { element }
    };
    p.ast.types.alloc(typ, start.to(p.prev_span))
}

fn ref_typ(p: &mut Parser) -> TypeId {
    p.advance();
    let start = p.prev_span;
    let typ = typ(p);
    p.ast.types.alloc(Type::Ref(typ), start.to(p.prev_span))
}

fn expression(p: &mut Parser) -> ExprId {
    parse_precedence(p, Precedence::Assignment as u8)
}

fn tuple(p: &mut Parser) -> ExprId {
    p.without_restriction(Restrictions::DisallowStruct, |p| {
        p.advance();
        let start = p.prev_span;
        if p.eat(CloseParen) {
            return p.ast.exprs.alloc(Expr::Unit, start.to(p.prev_span));
        }

        let expr = expression(p);
        if p.eat(Comma) {
            let mut exprs = vec![expr];
            loop {
                exprs.push(expression(p));
                if !p.eat(Comma) {
                    break;
                }
            }
            p.consume(CloseParen, "expect ')'");
            return p
                .ast
                .exprs
                .alloc(Expr::Tuple(exprs.into()), start.to(p.prev_span));
        }

        p.consume(CloseParen, "expect ')'");
        expr
    })
}

fn array(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;

    if p.eat(CloseBracket) {
        return p
            .ast
            .exprs
            .alloc(Expr::Array(Box::new([])), start.to(p.prev_span));
    }

    let expr = expression(p);
    if p.eat(Semicolon) {
        let len = expression(p);
        p.consume(CloseBracket, "expect ']'");
        return p
            .ast
            .exprs
            .alloc(Expr::ArrayRepeat { expr, len }, start.to(p.prev_span));
    }

    let mut exprs = vec![expr];
    if p.eat(Comma) {
        loop {
            exprs.push(expression(p));
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseBracket, "expect ']'");
    p.ast
        .exprs
        .alloc(Expr::Array(exprs.into()), start.to(p.prev_span))
}

fn logic_and(p: &mut Parser, lhs: ExprId) -> ExprId {
    let precedence = p.token.precedence() as u8;
    p.advance();
    let rhs = parse_precedence(p, precedence + 1);
    p.ast.exprs.alloc(
        Expr::And { lhs, rhs },
        p.ast.exprs.span(lhs).to(p.prev_span),
    )
}

fn logic_or(p: &mut Parser, lhs: ExprId) -> ExprId {
    let precedence = p.token.precedence() as u8;
    p.advance();
    let rhs = parse_precedence(p, precedence + 1);
    p.ast
        .exprs
        .alloc(Expr::Or { lhs, rhs }, p.ast.exprs.span(lhs).to(p.prev_span))
}

fn binary(p: &mut Parser, lhs: ExprId) -> ExprId {
    let op = match p.token {
        Plus => BinaryOp::Add,
        Minus => BinaryOp::Sub,
        Star => BinaryOp::Mul,
        Slash => BinaryOp::Div,
        Greater => BinaryOp::Greater,
        GreaterEqual => BinaryOp::GreaterEqual,
        Less => BinaryOp::Less,
        LessEqual => BinaryOp::LessEqual,
        EqualEqual => BinaryOp::Equal,
        BangEqual => BinaryOp::NotEqual,
        Bar => BinaryOp::BitOr,
        Ampersand => BinaryOp::BitAnd,
        _ => unreachable!(),
    };
    let precedence = p.token.precedence() as u8;
    p.advance();
    let rhs = parse_precedence(p, precedence + 1);
    p.ast.exprs.alloc(
        Expr::Binary { lhs, op, rhs },
        p.ast.exprs.span(lhs).to(p.prev_span),
    )
}

fn binary_assign(p: &mut Parser, lhs: ExprId) -> ExprId {
    let op = match p.token {
        PlusEqual => BinaryOp::Add,
        MinusEqual => BinaryOp::Sub,
        StarEqual => BinaryOp::Mul,
        SlashEqual => BinaryOp::Div,
        BarEqual => BinaryOp::BitOr,
        AmpersandEqual => BinaryOp::BitAnd,
        _ => unreachable!(),
    };
    let precedence = p.token.precedence() as u8;
    p.advance();
    check_valid_assignment_target(p, lhs);
    let rhs = parse_precedence(p, precedence + 1);
    p.ast.exprs.alloc(
        Expr::BinaryAssign { lhs, op, rhs },
        p.ast.exprs.span(lhs).to(p.prev_span),
    )
}

fn assignment(p: &mut Parser, lhs: ExprId) -> ExprId {
    p.advance();
    check_valid_assignment_target(p, lhs);
    let rhs = expression(p);
    let lhs_span = p.ast.exprs.span(lhs);
    p.ast
        .exprs
        .alloc(Expr::Assign { lhs, rhs }, lhs_span.to(p.prev_span))
}

fn check_valid_assignment_target(p: &mut Parser, expr: ExprId) {
    let span = p.ast.exprs.span(expr);
    if !matches!(
        p.ast.exprs[expr],
        Expr::Variable { .. }
            | Expr::StructField { .. }
            | Expr::TupleField { .. }
            | Expr::ArrayIndex { .. }
            | Expr::Deref(..)
    ) {
        p.error_at("invalid assignment target", span);
    }
}

fn call(p: &mut Parser, lhs: ExprId) -> ExprId {
    p.advance();
    let mut args = Vec::new();
    if p.token != CloseParen {
        loop {
            args.push(expression(p));
            if !p.eat(Comma) {
                break;
            }
        }
    }
    p.consume(CloseParen, "expect ')'");
    p.ast.exprs.alloc(
        Expr::Call {
            callee: lhs,
            args: args.into(),
        },
        p.ast.exprs.span(lhs).to(p.prev_span),
    )
}

fn index(p: &mut Parser, lhs: ExprId) -> ExprId {
    p.advance();
    let index = expression(p);
    p.consume(CloseBracket, "expect ']'");
    p.ast.exprs.alloc(
        Expr::ArrayIndex { array: lhs, index },
        p.ast.exprs.span(lhs).to(p.prev_span),
    )
}

fn dot(p: &mut Parser, lhs: ExprId) -> ExprId {
    p.advance();
    let name = p.scanner.token_text();
    if p.eat(IntegerLiteral) {
        let start = p.ast.exprs.span(lhs);
        let Ok(index) = name.parse() else {
            p.error_at("literal out of range", p.prev_span);
            return p.ast.exprs.alloc(Expr::Error, p.prev_span);
        };
        p.ast
            .exprs
            .alloc(Expr::TupleField { obj: lhs, index }, start.to(p.prev_span))
    } else if p.eat(NumberLiteral) {
        let start = p.ast.exprs.span(lhs);
        let (int, fract) = name.split_once('.').unwrap();
        let int_span = Span::new(
            p.prev_span.start as usize,
            p.prev_span.start as usize + int.len(),
        );
        let Ok(int_index) = int.parse() else {
            p.error_at("literal out of range", int_span);
            return p.ast.exprs.alloc(Expr::Error, int_span);
        };
        let expr = p.ast.exprs.alloc(
            Expr::TupleField {
                obj: lhs,
                index: int_index,
            },
            start.to(int_span),
        );

        let Ok(fract_index) = fract.parse() else {
            let span = Span::new(int_span.end as usize + 1, p.prev_span.end as usize);
            p.error_at("literal out of range", span);
            return p.ast.exprs.alloc(Expr::Error, span);
        };

        p.ast.exprs.alloc(
            Expr::TupleField {
                obj: expr,
                index: fract_index,
            },
            start.to(p.prev_span),
        )
    } else if p.eat(Identifier) {
        p.ast.exprs.alloc(
            Expr::StructField {
                obj: lhs,
                name: p.interner.intern(name),
            },
            p.ast.exprs.span(lhs).to(p.prev_span),
        )
    } else {
        p.error("unexpected token");
        p.ast.exprs.alloc(Expr::Error, p.prev_span)
    }
}

fn unary(p: &mut Parser) -> ExprId {
    let op = p.token;
    p.advance();
    let start = p.prev_span;
    let expr = parse_precedence(p, Precedence::Unary as u8);
    let expr = match op {
        Bang => Expr::Not(expr),
        Minus => match p.ast.exprs[expr] {
            Expr::Int(n) => Expr::Int(-n),
            Expr::Number(n) => Expr::Number(-n),
            _ => Expr::Negate(expr),
        },
        Ampersand => Expr::Ref(expr),
        Star => Expr::Deref(expr),
        BoxKw => Expr::Box(expr),
        DropKw => Expr::Drop(expr),
        _ => unreachable!(),
    };
    p.ast.exprs.alloc(expr, start.to(p.prev_span))
}

fn integer(p: &mut Parser) -> ExprId {
    let text = p.scanner.token_text();
    let Ok(n) = text.parse() else {
        p.error("literal out of range");
        p.advance();
        return p.ast.exprs.alloc(Expr::Error, p.prev_span);
    };
    p.advance();
    p.ast.exprs.alloc(Expr::Int(n), p.prev_span)
}

fn number(p: &mut Parser) -> ExprId {
    let n = p.scanner.token_text().parse().unwrap();
    p.advance();
    p.ast.exprs.alloc(Expr::Number(n), p.prev_span)
}

fn string(p: &mut Parser) -> ExprId {
    let text = p.scanner.token_text();
    let text = p.interner.intern(&text[1..text.len() - 1]);
    p.advance();
    p.ast.exprs.alloc(Expr::String(text), p.prev_span)
}

fn boolean(p: &mut Parser) -> ExprId {
    let value = p.token == Token::TrueKw;
    p.advance();
    p.ast.exprs.alloc(Expr::Bool(value), p.prev_span)
}

fn break_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let mut expr = None;
    if p.token != Semicolon {
        expr = Some(expression(p));
    }
    p.ast.exprs.alloc(Expr::Break(expr), p.prev_span)
}

fn continue_expr(p: &mut Parser) -> ExprId {
    p.advance();
    p.ast.exprs.alloc(Expr::Continue, p.prev_span)
}

fn return_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;
    let value = if p.token != Semicolon {
        Some(expression(p))
    } else {
        None
    };
    p.ast
        .exprs
        .alloc(Expr::Return(value), start.to(p.prev_span))
}

fn variable(p: &mut Parser) -> ExprId {
    let name = p.token_text();
    p.advance();
    let start = p.prev_span;

    let type_args = if p.eat(ColonColon) {
        let type_args = type_args(p);
        if type_args.is_none() {
            p.error("expect '<'");
        }
        type_args
    } else {
        None
    };

    if !p.restrictions.contains(Restrictions::DisallowStruct)
        && p.token == OpenBrace
        && p.lookahead(|p| {
            p.advance();
            p.eat(CloseBrace) || p.eat(Identifier) && p.eat(Colon)
        })
    {
        p.advance(); // eat the '{'
        let mut fields = FxIndexMap::default();
        if p.token != CloseBrace {
            loop {
                let name = p.token_text();
                p.consume(Identifier, "expect identifier");
                let name_span = p.prev_span;
                p.consume(Colon, "expect ':'");
                let expr = expression(p);
                if fields.insert(name, expr).is_some() {
                    p.error_at("duplicate field", name_span);
                };
                if !p.eat(Comma) {
                    break;
                }
            }
        }
        p.consume(CloseBrace, "expect '}'");
        return p.ast.exprs.alloc(
            Expr::Struct(Box::new(StructExpr {
                name,
                typ_args: type_args,
                fields,
            })),
            start.to(p.prev_span),
        );
    }

    p.ast.exprs.alloc(
        Expr::Variable {
            name,
            typ_args: type_args,
        },
        start.to(p.prev_span),
    )
}

fn if_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;
    let cond = p.with_restriction(Restrictions::DisallowStruct, expression);
    p.consume(OpenBrace, "expect '{'");
    let then_clause = block_expr(p);
    let else_clause = if p.eat(ElseKw) {
        Some(match p.token {
            OpenBrace => {
                p.advance();
                block_expr(p)
            }
            IfKw => if_expr(p),
            _ => {
                p.error("unexpected token");
                p.ast.exprs.alloc(Expr::Error, p.prev_span)
            }
        })
    } else {
        None
    };
    p.ast.exprs.alloc(
        Expr::If {
            cond,
            then_clause,
            else_clause,
        },
        start.to(p.prev_span),
    )
}

fn loop_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;
    p.consume(OpenBrace, "expect '{'");
    let body = block_expr(p);
    p.ast
        .exprs
        .alloc(Expr::Loop { body }, start.to(p.prev_span))
}

fn while_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;
    let cond = p.with_restriction(Restrictions::DisallowStruct, expression);
    p.consume(OpenBrace, "expect '{'");
    let body = block_expr(p);
    p.ast
        .exprs
        .alloc(Expr::While { cond, body }, start.to(p.prev_span))
}

fn for_expr(p: &mut Parser) -> ExprId {
    p.advance();
    let start = p.prev_span;
    p.consume(OpenParen, "expect '('");
    let init = if p.eat(Semicolon) {
        None
    } else if p.token == LetKw {
        Some(let_declaration(p))
    } else {
        let expr = expression(p);
        p.consume(Semicolon, "expect ';'");
        let stmt = p.ast.stmts.alloc(
            Stmt::Expr { expr, semi: true },
            p.ast.exprs.span(expr).to(p.prev_span),
        );
        Some(stmt)
    };
    let cond = if p.eat(Semicolon) {
        None
    } else {
        let expr = expression(p);
        p.consume(Semicolon, "expect ';'");
        Some(expr)
    };
    let incr = if p.eat(CloseParen) {
        None
    } else {
        let expr = expression(p);
        p.consume(CloseParen, "expect ')'");
        Some(expr)
    };
    p.consume(OpenBrace, "expect '{'");
    let body = block_expr(p);
    p.ast.exprs.alloc(
        Expr::For {
            init,
            cond,
            incr,
            body,
        },
        start.to(p.prev_span),
    )
}

fn block_expr(p: &mut Parser) -> ExprId {
    crate::stack_safe(|| {
        let start = p.prev_span;
        let mut stmts = Vec::new();
        let mut trailing_expr = None;
        if p.token != CloseBrace && p.token != Eof {
            loop {
                let stmt = declaration(p);
                if p.token == CloseBrace || p.token == Eof {
                    if let Stmt::Expr { expr, semi: false } = p.ast.stmts[stmt] {
                        trailing_expr = Some(expr);
                    } else {
                        stmts.push(stmt);
                    }
                    break;
                }
                stmts.push(stmt);
                if expr_requires_semi(p, stmt) {
                    p.error_at("expect ';'", p.ast.stmts.span(stmt));
                }
            }
        }
        p.consume(CloseBrace, "expect '}'");
        p.ast.exprs.alloc(
            Expr::Block {
                stmts: stmts.into(),
                expr: trailing_expr,
            },
            start.to(p.prev_span),
        )
    })
}

fn closure(p: &mut Parser) -> ExprId {
    let token = p.token;
    p.advance();
    let start = p.prev_span;
    let mut params = Vec::new();
    if token == Bar {
        loop {
            let name = p.token_text();
            p.consume(Identifier, "expect identifier");
            let param_span = p.prev_span;
            p.consume(Colon, "expect ':'");
            let typ = typ(p);
            params.push(
                p.ast
                    .stmts
                    .alloc(Stmt::Param { name, typ }, param_span.to(p.prev_span)),
            );
            if !p.eat(Comma) {
                break;
            }
        }
        p.consume(Bar, "expect '|'");
    }
    let return_typ = if p.eat(RightArrow) {
        Some(typ(p))
    } else {
        None
    };
    p.consume(OpenBrace, "expect '{'");
    let body = block_expr(p);
    p.ast.exprs.alloc(
        Expr::Closure(Box::new(Closure {
            params,
            return_typ,
            body,
        })),
        start.to(p.prev_span),
    )
}

fn parse_precedence(p: &mut Parser, precedence: u8) -> ExprId {
    crate::stack_safe(|| {
        let Some(mut expr) = parse_prefix(p) else {
            p.error("unexpected token");
            p.advance();
            return p.ast.exprs.alloc(Expr::Error, p.prev_span);
        };

        while precedence <= p.token.precedence() as u8 {
            expr = parse_infix(p, expr);
        }

        expr
    })
}

fn parse_prefix(p: &mut Parser) -> Option<ExprId> {
    Some(match p.token {
        OpenParen => tuple(p),
        OpenBracket => array(p),
        Minus | Bang | Star | Ampersand | BoxKw | DropKw => unary(p),
        IntegerLiteral => integer(p),
        NumberLiteral => number(p),
        StringLiteral => string(p),
        TrueKw | FalseKw => boolean(p),
        BreakKw => break_expr(p),
        ContinueKw => continue_expr(p),
        ReturnKw => return_expr(p),
        Identifier => variable(p),
        IfKw => if_expr(p),
        LoopKw => loop_expr(p),
        WhileKw => while_expr(p),
        ForKw => for_expr(p),
        OpenBrace => {
            p.advance();
            block_expr(p)
        }
        Bar | BarBar => closure(p),
        _ => return None,
    })
}

fn parse_infix(p: &mut Parser, lhs: ExprId) -> ExprId {
    match p.token {
        Plus | Minus | Star | Slash | Greater | GreaterEqual | Less | LessEqual | EqualEqual
        | BangEqual | Bar | Ampersand => binary(p, lhs),
        PlusEqual | MinusEqual | StarEqual | SlashEqual | BarEqual | AmpersandEqual => {
            binary_assign(p, lhs)
        }
        BarBar => logic_or(p, lhs),
        AmpersandAmpersand => logic_and(p, lhs),
        Equal => assignment(p, lhs),
        OpenParen => call(p, lhs),
        OpenBracket => index(p, lhs),
        Dot => dot(p, lhs),
        _ => lhs,
    }
}

impl Token {
    fn precedence(self) -> Precedence {
        match self {
            Plus | Minus => Precedence::Term,
            Star | Slash => Precedence::Factor,
            Greater | GreaterEqual | Less | LessEqual => Precedence::Comparison,
            EqualEqual | BangEqual => Precedence::Equality,
            Equal | PlusEqual | MinusEqual | StarEqual | SlashEqual | BarEqual | AmpersandEqual => {
                Precedence::Assignment
            }
            Bar => Precedence::BitOr,
            BarBar => Precedence::Or,
            Ampersand => Precedence::BitAnd,
            AmpersandAmpersand => Precedence::And,
            OpenParen | Dot | OpenBracket => Precedence::Call,
            _ => Precedence::None,
        }
    }
}

fn expr_requires_semi(p: &Parser, stmt: StmtId) -> bool {
    if let Stmt::Expr { expr, semi: false } = p.ast.stmts[stmt] {
        !matches!(
            p.ast.exprs[expr],
            Expr::If { .. } | Expr::While { .. } | Expr::Block { .. } | Expr::For { .. }
        )
    } else {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
enum Precedence {
    None,
    Assignment,
    Or,
    And,
    Equality,
    Comparison,
    BitOr,
    BitAnd,
    Term,
    Factor,
    Unary,
    Call,
}
