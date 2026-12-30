use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    Error, FxIndexMap, P,
    ast::{AstNodes, BinaryOp, Expr, ExprId, Span, Stmt, StmtId, Type, TypeId},
    bind::{BindCtxt, SymbolId, SymbolKind},
    capture::ClosureCapture,
    diagnostics::Diagnostics,
    interner::StrInterner,
    types::{FnTy, InferConstraint, Typ, TypId, TypeContext},
};

#[derive(Default)]
pub struct TyCtxt {
    pub bcx: BindCtxt,
    pub types: TypeContext,
    pub expr_types: FxHashMap<ExprId, TypId>,
    pub symbol_types: FxHashMap<SymbolId, TypId>,
    pub captured_symbols: FxHashSet<SymbolId>,
    pub adjustments: FxHashMap<ExprId, Adjustment>,
}

#[derive(Clone, Copy)]
pub enum Adjustment {
    Unsize { len: u32 },
}

pub struct TypeChecker<'a> {
    ast: &'a AstNodes,
    interner: &'a StrInterner,
    diagnostics: &'a mut Diagnostics,
    bcx: BindCtxt,
    types: TypeContext,
    containing_return_typ: Option<TypId>,
    containing_loop_typ: Option<TypId>,
    symbol_types: FxHashMap<SymbolId, TypId>,
    captured_symbols: FxHashSet<SymbolId>,
    expr_types: FxHashMap<ExprId, TypId>,
    integer_literals: Vec<(ExprId, TypId)>,
    deferred_negation_checks: Vec<(ExprId, TypId)>,
    adjustments: FxHashMap<ExprId, Adjustment>,
    has_error: bool,
    diverges: bool,
}

impl<'a> TypeChecker<'a> {
    pub fn new(
        ast: &'a AstNodes,
        interner: &'a StrInterner,
        diagnostics: &'a mut Diagnostics,
        bcx: BindCtxt,
    ) -> Self {
        Self {
            ast,
            interner,
            diagnostics,
            bcx,
            types: TypeContext::new(),
            containing_return_typ: None,
            containing_loop_typ: None,
            symbol_types: FxHashMap::default(),
            captured_symbols: FxHashSet::default(),
            expr_types: FxHashMap::default(),
            integer_literals: Vec::new(),
            deferred_negation_checks: Vec::new(),
            adjustments: FxHashMap::default(),
            has_error: false,
            diverges: false,
        }
    }

    pub fn check(mut self, nodes: &[StmtId]) -> Result<TyCtxt, Error> {
        self.register_default_types();
        self.register_default_functions();

        check_scope(&mut self, nodes, None);
        deferred_check_integers(&mut self);
        check_unbound_types(&mut self);
        if self.has_error {
            return Err(Error::TypeCheck);
        }
        Ok(TyCtxt {
            bcx: self.bcx,
            types: self.types,
            expr_types: self.expr_types,
            symbol_types: self.symbol_types,
            captured_symbols: self.captured_symbols,
            adjustments: self.adjustments,
        })
    }

    fn register_default_functions(&mut self) {
        {
            let arg = self.types.type_param(self.bcx.std.print);
            let params = P::<[TypId]>::from([arg]);
            let ret = self.types.unit;
            let fn_typ = self.types.function(params.clone(), params, ret);
            self.symbol_types.insert(self.bcx.std.print, fn_typ);
        }

        {
            let param = self.types.bool;
            let ret = self.types.unit;
            let fn_typ = self.types.function([].into(), [param].into(), ret);
            self.symbol_types.insert(self.bcx.std.assert, fn_typ);
        }
    }

    fn register_default_types(&mut self) {
        self.symbol_types.insert(self.bcx.std.f64, self.types.f64);
        self.symbol_types.insert(self.bcx.std.i64, self.types.i64);
        self.symbol_types.insert(self.bcx.std.u64, self.types.u64);
        self.symbol_types
            .insert(self.bcx.std.string, self.types.string);
        self.symbol_types.insert(self.bcx.std.bool, self.types.bool);
    }

    fn unify(&mut self, expected: TypId, actual: TypId, span: Span) {
        if let Typ::Never = self.types.shallow_resolve(actual) {
            return;
        }

        if self.types.can_unify(expected, actual) {
            self.types.unify(expected, actual);
        } else {
            let expected = expected.display(self);
            let actual = actual.display(self);
            self.error(format!("expect `{expected}`, found `{actual}`"), span);
        }
    }

    fn coerce(&mut self, expr: ExprId, expected: TypId, actual: TypId, span: Span) {
        if let Typ::Never = self.types.shallow_resolve(actual) {
            return;
        }

        if self.types.can_unify(expected, actual) {
            self.types.unify(expected, actual);
            return;
        }

        let a = self.types.shallow_resolve(expected).clone();
        let b = self.types.shallow_resolve(actual).clone();
        match (a, b) {
            (Typ::DynArray(a), Typ::Ref(b)) => {
                if let &Typ::Array(b, len) = self.types.shallow_resolve(b)
                    && self.types.can_unify(a, b)
                {
                    self.types.unify(a, b);
                    self.adjustments.insert(expr, Adjustment::Unsize { len });
                    return;
                }
            }
            _ => {}
        }

        let expected = expected.display(self);
        let actual = actual.display(self);
        self.error(format!("expect `{expected}`, found `{actual}`"), span);
    }

    fn error(&mut self, message: impl Into<String>, span: Span) {
        self.has_error = true;
        self.diagnostics.push(message, span);
    }
}

fn check_unbound_types(c: &mut TypeChecker) {
    let mut seen = FxHashSet::default();
    for (expr, typ) in c.expr_types.iter() {
        if !seen.insert(typ) {
            continue;
        }
        if c.types.is_unresolved(*typ) {
            if cfg!(feature = "trace") {
                let debug = c.types.debug(*typ);
                println!("Unresolved: {typ:?} = {debug}");
            }
            let span = c.ast.exprs.span(*expr);
            c.diagnostics.push("Cannot infer type", span);
            c.has_error = true;
        }
    }
}

fn deferred_check_integers(c: &mut TypeChecker) {
    for (expr, typ) in std::mem::take(&mut c.integer_literals) {
        let t = c.types.shallow_resolve(typ);
        match t {
            Typ::Unknown(_, InferConstraint::Int) => {
                let default_typ = c.types.i64;
                c.types.unify(typ, default_typ);
                check_literal_range_i64(c, expr);
            }
            Typ::I64 => check_literal_range_i64(c, expr),
            Typ::U64 => check_literal_range_u64(c, expr),
            _ => unreachable!(),
        }
    }

    for (expr, typ) in std::mem::take(&mut c.deferred_negation_checks) {
        if let Typ::U64 = c.types.shallow_resolve(typ) {
            c.error("expect `i64` or `f64`, found `u64`", c.ast.exprs.span(expr));
        }
    }
}

fn check_literal_range_i64(c: &mut TypeChecker, expr: ExprId) {
    let Expr::Int(n) = c.ast.exprs[expr] else {
        unreachable!();
    };
    if n < i64::MIN as i128 || n > i64::MAX as i128 {
        c.error("literal out of range", c.ast.exprs.span(expr));
    }
}

fn check_literal_range_u64(c: &mut TypeChecker, expr: ExprId) {
    let Expr::Int(n) = c.ast.exprs[expr] else {
        unreachable!();
    };
    if n < 0 || n > u64::MAX as i128 {
        c.error("literal out of range", c.ast.exprs.span(expr));
    }
}

fn check_scope(c: &mut TypeChecker, nodes: &[StmtId], trailing_expr: Option<ExprId>) -> TypId {
    let prev_diverges = std::mem::take(&mut c.diverges);
    for node in nodes {
        declare_types(c, *node);
    }
    for node in nodes {
        define_types(c, *node);
    }
    for node in nodes {
        declare_fns(c, *node);
    }
    for node in nodes {
        check_stmt(c, *node);
    }
    let typ = trailing_expr.map(|expr| check_expr(c, expr));
    let scope_diverges = c.diverges;
    c.diverges |= prev_diverges;
    if let Some(typ) = typ {
        typ
    } else if scope_diverges {
        c.types.never
    } else {
        c.types.unit
    }
}

fn declare_types(c: &mut TypeChecker, node: StmtId) {
    match c.ast.stmts[node] {
        Stmt::Struct(..) => {
            let symbol = c.ast.stmts.type_binding(node);
            let typ = c.types.fresh_var();
            c.symbol_types.insert(symbol, typ);
        }
        Stmt::TupleStruct(..) => {
            let symbol = c.ast.stmts.type_binding(node);
            let typ = c.types.fresh_var();
            c.symbol_types.insert(symbol, typ);
        }
        _ => {}
    }
}

fn define_types(c: &mut TypeChecker, node: StmtId) {
    match c.ast.stmts[node] {
        Stmt::Struct(ref s) => {
            let symbol = c.ast.stmts.type_binding(node);
            let type_params = s.type_params.iter().map(|p| check_stmt(c, *p)).collect();
            let mut fields = FxIndexMap::default();
            for (&name, &typ) in s.fields.iter() {
                let typ = check_typ(c, typ);
                fields.insert(name, typ);
            }
            let typ = c.types.named_struct(symbol, type_params, fields);
            c.unify(c.symbol_types[&symbol], typ, c.ast.stmts.span(node));
        }
        Stmt::TupleStruct(ref s) => {
            let type_params: P<[_]> = s.type_params.iter().map(|p| check_stmt(c, *p)).collect();
            let symbol = c.ast.stmts.type_binding(node);
            let mut fields = Vec::new();
            for typ in s.fields.iter() {
                let typ = check_typ(c, *typ);
                fields.push(typ);
            }
            let fields = P::<[_]>::from(fields);
            let typ = c
                .types
                .named_tuple(symbol, type_params.clone(), fields.clone());
            c.unify(c.symbol_types[&symbol], typ, c.ast.stmts.span(node));

            let fn_typ = c.types.function(type_params, fields, typ);
            let value_symbol = c.ast.stmts.value_binding(node);
            c.symbol_types.insert(value_symbol, fn_typ);
        }
        _ => {}
    }
}

fn declare_fns(c: &mut TypeChecker, node: StmtId) {
    if let Stmt::Fn(ref f) = c.ast.stmts[node] {
        let type_params = f.type_params.iter().map(|p| check_stmt(c, *p)).collect();
        let params = f.params.iter().map(|p| check_stmt(c, *p)).collect();
        let ret = f
            .return_typ
            .map(|t| check_typ(c, t))
            .unwrap_or(c.types.unit);
        let typ = c.types.function(type_params, params, ret);
        let symbol = c.ast.stmts.value_binding(node);
        c.symbol_types.insert(symbol, typ);
    }
}

fn check_stmt(c: &mut TypeChecker, node: StmtId) -> TypId {
    match c.ast.stmts[node] {
        Stmt::Let { typ, init, .. } => {
            let init_typ = check_expr(c, init);
            let symbol = c.ast.stmts.value_binding(node);
            if let Some(typ) = typ {
                let typ = check_typ(c, typ);
                c.coerce(init, typ, init_typ, c.ast.exprs.span(init));
                c.symbol_types.insert(symbol, typ);
            } else {
                c.symbol_types.insert(symbol, init_typ);
            }
            c.types.unit
        }
        Stmt::Fn(ref f) => {
            let fn_symbol = c.ast.stmts.value_binding(node);
            let fn_typ = c.symbol_types[&fn_symbol];
            let &Typ::Fn(FnTy { ret, .. }) = c.types.shallow_resolve(fn_typ) else {
                unreachable!();
            };

            let prev_containing_return_typ = c.containing_return_typ.replace(ret);
            let body_typ = check_expr(c, f.body);
            c.coerce(f.body, ret, body_typ, c.ast.exprs.span(f.body));
            c.containing_return_typ = prev_containing_return_typ;
            c.types.unit
        }
        Stmt::Param { typ, .. } => {
            let typ = check_typ(c, typ);
            let symbol = c.ast.stmts.value_binding(node);
            c.symbol_types.insert(symbol, typ);
            typ
        }
        Stmt::Expr { expr, semi } => {
            let typ = check_expr(c, expr);
            if semi { c.types.unit } else { typ }
        }
        Stmt::TypeParam(..) => {
            let symbol = c.ast.stmts.type_binding(node);
            let typ = c.types.type_param(symbol);
            c.symbol_types.insert(symbol, typ);
            typ
        }
        Stmt::Struct(..) => c.types.unit,
        Stmt::TupleStruct(..) => c.types.unit,
    }
}

fn check_expr(c: &mut TypeChecker, node: ExprId) -> TypId {
    let typ = check_expr_inner(c, node);
    let prev = c.expr_types.insert(node, typ);
    debug_assert_eq!(prev, None);
    typ
}

fn check_expr_inner(c: &mut TypeChecker, node: ExprId) -> TypId {
    match c.ast.exprs[node] {
        Expr::Bool(_) => c.types.bool,
        Expr::Int(_) => {
            let typ = c.types.fresh_int_var();
            c.integer_literals.push((node, typ));
            typ
        }
        Expr::Number(_) => c.types.f64,
        Expr::String(_) => c.types.string,
        Expr::Assign { lhs, rhs } => {
            let lhs_typ = check_expr(c, lhs);
            let rhs_typ = check_expr(c, rhs);
            check_assignable_expr(c, lhs);
            c.coerce(rhs, lhs_typ, rhs_typ, c.ast.exprs.span(rhs));
            c.types.unit
        }
        Expr::Binary { lhs, op, rhs } => {
            let lhs_typ = check_expr(c, lhs);
            let rhs_typ = check_expr(c, rhs);
            let typ = c.types.fresh_var();
            c.coerce(lhs, typ, lhs_typ, c.ast.exprs.span(lhs));
            c.coerce(rhs, typ, rhs_typ, c.ast.exprs.span(rhs));
            match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                    match c.types.shallow_resolve(typ) {
                        Typ::I64 | Typ::U64 | Typ::F64 | Typ::Unknown(..) => typ,
                        _ => {
                            let message = format!(
                                "expect `i64`, `u64` or `f64`, found `{}`",
                                lhs_typ.display(c)
                            );
                            c.error(message, c.ast.exprs.span(lhs));
                            c.types.fresh_var()
                        }
                    }
                }
                BinaryOp::BitOr | BinaryOp::BitAnd => match c.types.shallow_resolve(typ) {
                    Typ::I64 | Typ::U64 | Typ::Unknown(..) => typ,
                    _ => {
                        let message =
                            format!("expect `i64` or `u64`, found `{}`", lhs_typ.display(c));
                        c.error(message, c.ast.exprs.span(lhs));
                        c.types.fresh_var()
                    }
                },
                BinaryOp::Greater
                | BinaryOp::GreaterEqual
                | BinaryOp::Less
                | BinaryOp::LessEqual => {
                    match c.types.shallow_resolve(typ) {
                        Typ::I64 | Typ::U64 | Typ::F64 | Typ::Unknown(..) => {}
                        _ => {
                            let message = format!(
                                "expect `i64`, `u64` or `f64`, found `{}`",
                                lhs_typ.display(c)
                            );
                            c.error(message, c.ast.exprs.span(lhs));
                        }
                    }
                    c.types.bool
                }
                BinaryOp::Equal | BinaryOp::NotEqual => c.types.bool,
            }
        }
        Expr::BinaryAssign { lhs, op, rhs } => {
            let lhs_typ = check_expr(c, lhs);
            let rhs_typ = check_expr(c, rhs);
            let typ = c.types.fresh_var();
            c.coerce(lhs, typ, lhs_typ, c.ast.exprs.span(lhs));
            c.coerce(rhs, typ, rhs_typ, c.ast.exprs.span(rhs));
            match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                    match c.types.shallow_resolve(typ) {
                        Typ::I64 | Typ::U64 | Typ::F64 | Typ::Unknown(..) => {}
                        _ => {
                            let message = format!(
                                "expect `i64`, `u64` or `f64`, found `{}`",
                                lhs_typ.display(c)
                            );
                            c.error(message, c.ast.exprs.span(lhs));
                        }
                    }
                }
                BinaryOp::BitOr | BinaryOp::BitAnd => match c.types.shallow_resolve(typ) {
                    Typ::I64 | Typ::U64 | Typ::Unknown(..) => {}
                    _ => {
                        let message =
                            format!("expect `i64` or `u64`, found `{}`", lhs_typ.display(c));
                        c.error(message, c.ast.exprs.span(lhs));
                    }
                },
                _ => unreachable!(),
            }
            c.types.unit
        }
        Expr::And { lhs, rhs } | Expr::Or { lhs, rhs } => {
            let lhs_typ = check_expr(c, lhs);
            c.coerce(lhs, c.types.bool, lhs_typ, c.ast.exprs.span(lhs));
            let prev_diverges = std::mem::take(&mut c.diverges);
            let rhs_typ = check_expr(c, rhs);
            c.coerce(rhs, c.types.bool, rhs_typ, c.ast.exprs.span(rhs));
            c.diverges = prev_diverges;
            c.types.bool
        }
        Expr::Not(expr) => {
            let typ = check_expr(c, expr);
            c.coerce(expr, c.types.bool, typ, c.ast.exprs.span(expr));
            c.types.bool
        }
        Expr::Negate(expr) => {
            let typ = check_expr(c, expr);
            match c.types.shallow_resolve(typ) {
                Typ::I64 | Typ::F64 => typ,
                Typ::Unknown(_, InferConstraint::Int) => {
                    c.deferred_negation_checks.push((expr, typ));
                    typ
                }
                _ => {
                    let message = format!("expect `i64` or `f64`, found `{}`", typ.display(c));
                    c.error(message, c.ast.exprs.span(expr));
                    c.types.fresh_var()
                }
            }
        }
        Expr::Variable { ref typ_args, .. } => {
            let symbol = c.ast.exprs.value_binding(node);
            let mut typ = c.symbol_types[&symbol];
            if let SymbolKind::Fn | SymbolKind::Struct = c.bcx.symbols[symbol].kind {
                typ = c.types.instantiate(typ);
                if let Some(typ_args) = typ_args {
                    unify_typ_args(c, typ, typ_args, c.ast.exprs.span(node));
                }
            }
            typ
        }
        Expr::If {
            cond,
            then_clause,
            else_clause,
        } => {
            let cond_typ = check_expr(c, cond);
            c.coerce(cond, c.types.bool, cond_typ, c.ast.exprs.span(cond));

            let prev_diverges = std::mem::take(&mut c.diverges);
            let then_clause_typ = check_expr(c, then_clause);
            let then_diverges = std::mem::take(&mut c.diverges);

            if let Some(else_clause) = else_clause {
                let else_clause_typ = check_expr(c, else_clause);
                let else_diverges = c.diverges;
                c.diverges = prev_diverges || (then_diverges && else_diverges);
                if then_diverges && else_diverges {
                    c.types.never
                } else if then_diverges {
                    else_clause_typ
                } else if else_diverges {
                    then_clause_typ
                } else {
                    c.coerce(
                        else_clause,
                        then_clause_typ,
                        else_clause_typ,
                        c.ast.exprs.span(else_clause),
                    );
                    then_clause_typ
                }
            } else {
                c.diverges = prev_diverges;
                c.coerce(
                    then_clause,
                    c.types.unit,
                    then_clause_typ,
                    c.ast.exprs.span(then_clause),
                );
                c.types.unit
            }
        }
        Expr::Block { ref stmts, expr } => crate::stack_safe(|| check_scope(c, stmts, expr)),
        Expr::Loop { body } => {
            let prev_diverges = c.diverges;
            let loop_typ = c.types.fresh_var();
            let prev_containing_loop_typ = c.containing_loop_typ.replace(loop_typ);
            let body_typ = check_expr(c, body);
            c.diverges = prev_diverges;
            c.containing_loop_typ = prev_containing_loop_typ;
            c.coerce(body, c.types.unit, body_typ, c.ast.exprs.span(body));
            loop_typ
        }
        Expr::While { cond, body } => {
            let cond_typ = check_expr(c, cond);
            let prev_containing_loop_typ = c.containing_loop_typ.replace(c.types.unit);
            c.coerce(cond, c.types.bool, cond_typ, c.ast.exprs.span(cond));
            let prev_diverges = c.diverges;
            let body_typ = check_expr(c, body);
            c.diverges = prev_diverges;
            c.containing_loop_typ = prev_containing_loop_typ;
            c.coerce(body, c.types.unit, body_typ, c.ast.exprs.span(body));
            c.types.unit
        }
        Expr::For {
            init,
            cond,
            incr,
            body,
        } => {
            if let Some(init) = init {
                check_stmt(c, init);
            }
            if let Some(cond) = cond {
                let typ = check_expr(c, cond);
                c.coerce(cond, c.types.bool, typ, c.ast.exprs.span(cond));
            }
            if let Some(incr) = incr {
                let prev_diverges = c.diverges;
                check_expr(c, incr);
                c.diverges = prev_diverges;
            }
            let prev_diverges = c.diverges;
            let prev_containing_loop_typ = c.containing_loop_typ.replace(c.types.unit);
            let body_typ = check_expr(c, body);
            c.diverges = prev_diverges;
            c.containing_loop_typ = prev_containing_loop_typ;
            c.coerce(body, c.types.unit, body_typ, c.ast.exprs.span(body));
            c.types.unit
        }
        Expr::Break(expr) => {
            c.diverges = true;
            let t = if let Some(expr) = expr {
                check_expr(c, expr)
            } else {
                c.types.unit
            };
            let loop_typ = c.containing_loop_typ.unwrap();
            c.unify(loop_typ, t, c.ast.exprs.span(node));
            c.types.never
        }
        Expr::Continue => {
            c.diverges = true;
            c.types.never
        }
        Expr::Call { callee, ref args } => {
            let callee_typ = check_expr(c, callee);
            let f = match c.types.shallow_resolve(callee_typ).clone() {
                Typ::Fn(f) => f,
                Typ::Closure(f) => f.sig,
                _ => {
                    c.error("call expression requires function", c.ast.exprs.span(node));
                    return c.types.fresh_var();
                }
            };
            if args.len() != f.params.len() {
                c.error(
                    format!("expect {} arguments, found {}", f.params.len(), args.len()),
                    c.ast.exprs.span(node),
                );
                return c.types.fresh_var();
            }
            for (&arg, param) in args.iter().zip(f.params.iter()) {
                let arg_typ = check_expr(c, arg);
                c.coerce(arg, *param, arg_typ, c.ast.exprs.span(arg));
            }
            f.ret
        }
        Expr::Return(value) => {
            let value_typ = if let Some(value) = value {
                check_expr(c, value)
            } else {
                c.types.unit
            };
            c.coerce(
                node,
                value_typ,
                c.containing_return_typ.unwrap(),
                c.ast.exprs.span(node),
            );
            c.diverges = true;
            c.types.never
        }
        Expr::Unit => c.types.unit,
        Expr::Tuple(ref types) => {
            let types = types.iter().map(|t| check_expr(c, *t)).collect();
            c.types.tuple(types)
        }
        Expr::TupleField { obj, index } => {
            let mut expr_typ = check_expr(c, obj);
            while let &Typ::Ref(t) = c.types.shallow_resolve(expr_typ) {
                expr_typ = t;
            }
            let typ = match c.types.shallow_resolve(expr_typ) {
                Typ::Tuple(types) => types.get(index as usize).copied(),
                Typ::NamedTuple(t) => t.fields.get(index as usize).copied(),
                _ => {
                    c.error("unknown field", c.ast.exprs.span(obj));
                    return c.types.fresh_var();
                }
            };
            if let Some(typ) = typ {
                typ
            } else {
                c.error("unknown field", c.ast.exprs.span(node));
                c.types.fresh_var()
            }
        }
        Expr::Struct(ref s) => {
            let symbol = c.ast.exprs.value_binding(node);
            let typ = c.types.instantiate(c.symbol_types[&symbol]);
            if let Some(typ_args) = s.typ_args.as_deref() {
                unify_typ_args(c, typ, typ_args, c.ast.exprs.span(node));
            }

            let Typ::NamedStruct(struct_typ) = c.types.shallow_resolve(typ).clone() else {
                unreachable!()
            };

            for (name, &value) in s.fields.iter() {
                let typ = check_expr(c, value);
                if let Some(&field_typ) = struct_typ.fields.get(name) {
                    c.coerce(value, field_typ, typ, c.ast.exprs.span(value));
                } else {
                    c.error("unknown field", c.ast.exprs.span(value));
                }
            }

            let mut missing = Vec::new();
            for name in struct_typ.fields.keys() {
                if !s.fields.contains_key(name) {
                    missing.push(c.interner.lookup(*name));
                }
            }
            if !missing.is_empty() {
                missing.sort();
                c.error(
                    format!("missing: {}", missing.join(", ")),
                    c.ast.exprs.span(node),
                );
            }
            typ
        }
        Expr::StructField { obj, name } => {
            let mut expr_typ = check_expr(c, obj);
            while let &Typ::Ref(t) = c.types.shallow_resolve(expr_typ) {
                expr_typ = t;
            }
            match c.types.shallow_resolve(expr_typ) {
                Typ::NamedStruct(t) => match t.fields.get(&name) {
                    Some(typ) => *typ,
                    _ => {
                        c.error("unknown field", c.ast.exprs.span(obj));
                        c.types.fresh_var()
                    }
                },
                Typ::Array(..) | Typ::DynArray(..) if c.interner.lookup(name) == "length" => {
                    c.types.u64
                }
                _ => {
                    c.error("unknown field", c.ast.exprs.span(node));
                    c.types.fresh_var()
                }
            }
        }
        Expr::Array(ref elements) => {
            let element_typ = c.types.fresh_var();
            for &expr in elements {
                let typ = check_expr(c, expr);
                c.coerce(expr, element_typ, typ, c.ast.exprs.span(expr));
            }
            c.types.array(element_typ, elements.len() as u32)
        }
        Expr::ArrayRepeat { expr, len } => {
            let element_typ = check_expr(c, expr);
            let len_typ = check_expr(c, len);
            c.coerce(len, c.types.u64, len_typ, c.ast.exprs.span(len));
            if let Expr::Int(..) = c.ast.exprs[len] {
                let len = eval_len(c, len);
                c.types.array(element_typ, len)
            } else {
                c.types.dyn_array(element_typ)
            }
        }
        Expr::ArrayIndex { array, index } => {
            let mut array_typ = check_expr(c, array);
            let index_typ = check_expr(c, index);
            c.coerce(index, c.types.u64, index_typ, c.ast.exprs.span(index));

            while let &Typ::Ref(t) = c.types.shallow_resolve(array_typ) {
                array_typ = t;
            }
            match c.types.shallow_resolve(array_typ) {
                Typ::Array(element_typ, ..) | Typ::DynArray(element_typ) => *element_typ,
                _ => {
                    c.error("expect array", c.ast.exprs.span(array));
                    c.types.fresh_var()
                }
            }
        }
        Expr::Closure(ref f) => {
            let params = f.params.iter().map(|p| check_stmt(c, *p)).collect();
            let ret = f
                .return_typ
                .map(|t| check_typ(c, t))
                .unwrap_or_else(|| c.types.fresh_var());
            let prev_containing_return_typ = c.containing_return_typ.replace(ret);
            let body_typ = check_expr(c, f.body);
            c.coerce(f.body, ret, body_typ, c.ast.exprs.span(f.body));
            c.containing_return_typ = prev_containing_return_typ;
            let captures = ClosureCapture::new(c.ast, &c.bcx).collect(node);
            if captures.is_empty() {
                c.types.function([].into(), params, ret)
            } else {
                c.captured_symbols.extend(&captures);
                let captures = captures
                    .into_iter()
                    .map(|symbol| (symbol, c.symbol_types[&symbol]))
                    .collect();
                c.types.closure(node, params, ret, captures)
            }
        }
        Expr::Ref(e) => {
            if let Expr::ArrayRepeat { len, .. } = c.ast.exprs[e]
                && !matches!(c.ast.exprs[len], Expr::Int(..))
            {
                c.error("non-constant value", c.ast.exprs.span(len));
            }
            let typ = check_expr(c, e);
            c.types.reference(typ)
        }
        Expr::Deref(e) => {
            let typ = check_expr(c, e);
            match c.types.shallow_resolve(typ) {
                Typ::Ref(t) => *t,
                _ => {
                    c.error("expect reference", c.ast.exprs.span(e));
                    c.types.fresh_var()
                }
            }
        }
        Expr::Box(e) => {
            let typ = check_expr(c, e);
            if let Typ::DynArray(..) = c.types.shallow_resolve(typ) {
                return typ;
            }
            c.types.reference(typ)
        }
        Expr::Unbox(e) => {
            let typ = check_expr(c, e);
            match c.types.shallow_resolve(typ) {
                Typ::Ref(..) | Typ::DynArray(..) => c.types.unit,
                _ => {
                    c.error("expect reference", c.ast.exprs.span(e));
                    c.types.fresh_var()
                }
            }
        }
        Expr::Error => unreachable!(),
    }
}

fn check_typ(c: &mut TypeChecker, node: TypeId) -> TypId {
    match c.ast.types[node] {
        Type::Fn { ref params, ret } => {
            let params = params.iter().map(|t| check_typ(c, *t)).collect();
            let ret = ret.map(|t| check_typ(c, t)).unwrap_or(c.types.unit);
            c.types.function([].into(), params, ret)
        }
        Type::Unit => c.types.unit,
        Type::Named { ref typ_args, .. } => {
            let symbol = c.ast.types.type_binding(node);
            let typ = c.types.instantiate(c.symbol_types[&symbol]);
            if let Some(typ_args) = typ_args {
                unify_typ_args(c, typ, typ_args, c.ast.types.span(node));
            }
            typ
        }
        Type::Tuple(ref items) => {
            let types = items.iter().map(|t| check_typ(c, *t)).collect();
            c.types.tuple(types)
        }
        Type::Array { element, len } => {
            let element_typ = check_typ(c, element);
            let len_typ = check_expr(c, len);
            c.coerce(len, c.types.u64, len_typ, c.ast.exprs.span(len));
            let len = eval_len(c, len);
            c.types.array(element_typ, len)
        }
        Type::DynArray { .. } => {
            c.error("unsized type not allowed here", c.ast.types.span(node));
            c.types.fresh_var()
        }
        Type::Ref(e) => {
            if let Type::DynArray { element } = c.ast.types[e] {
                let typ = check_typ(c, element);
                c.types.dyn_array(typ)
            } else {
                let typ = check_typ(c, e);
                c.types.reference(typ)
            }
        }
        Type::Error => unreachable!(),
    }
}

fn unify_typ_args(c: &mut TypeChecker, typ: TypId, typ_args: &[TypeId], span: Span) {
    let Some(typ_params) = c.types.get_type_params(typ) else {
        c.error("unexpected type params", span);
        return;
    };

    if typ_params.len() != typ_args.len() {
        c.error(
            format!(
                "expected {} type params, found {}",
                typ_params.len(),
                typ_args.len()
            ),
            span,
        );
        return;
    }

    let typ_args: Vec<_> = typ_args.iter().map(|t| check_typ(c, *t)).collect();

    for (par, arg) in typ_params.iter().zip(typ_args.iter()) {
        if !c.types.can_unify(*par, *arg) {
            let expected = par.display(c);
            let actual = arg.display(c);
            c.error(
                format!("expect `{expected}` in type arguments, found `{actual}`"),
                span,
            );
            return;
        }
    }

    for (par, arg) in typ_params.iter().zip(typ_args) {
        c.types.unify(*par, arg);
    }
}

fn check_assignable_expr(c: &mut TypeChecker, expr: ExprId) {
    if let Expr::StructField { obj, .. } = c.ast.exprs[expr] {
        let obj_ty = c.expr_types[&obj];
        if let Typ::Array(..) | Typ::DynArray(..) = c.types.shallow_resolve(obj_ty) {
            c.error("invalid assignment target", c.ast.exprs.span(expr));
        }
    }
}

fn eval_len(c: &mut TypeChecker, expr: ExprId) -> u32 {
    match c.ast.eval_len(expr) {
        Ok(n) => n,
        Err(err) => {
            c.error(err, c.ast.exprs.span(expr));
            return 0;
        }
    }
}

impl TypId {
    pub fn display(self, c: &mut TypeChecker) -> String {
        let mut buf = String::new();
        write_typ(self, c, &mut buf);
        buf
    }
}

fn write_typ(typ: TypId, c: &mut TypeChecker, buf: &mut String) {
    use std::fmt::Write;

    match c.types.shallow_resolve(typ).clone() {
        Typ::NamedStruct(t) => {
            buf.push_str(c.interner.lookup(c.bcx.symbols[t.name].name));
            if !t.type_params.is_empty() {
                buf.push('<');
                let mut sep = "";
                for p in t.type_params.iter() {
                    buf.push_str(sep);
                    write_typ(*p, c, buf);
                    sep = ", ";
                }
                buf.push('>');
            }
        }
        Typ::NamedTuple(t) => {
            buf.push_str(c.interner.lookup(c.bcx.symbols[t.name].name));
            if !t.type_params.is_empty() {
                buf.push('<');
                let mut sep = "";
                for p in t.type_params.iter() {
                    buf.push_str(sep);
                    write_typ(*p, c, buf);
                    sep = ", ";
                }
                buf.push('>');
            }
        }
        Typ::TypeParam(symbol) => buf.push_str(c.interner.lookup(c.bcx.symbols[symbol].name)),
        Typ::Fn(f) => {
            buf.push_str("fn");
            if !f.type_params.is_empty() {
                buf.push('<');
                let mut sep = "";
                for p in f.type_params.iter() {
                    buf.push_str(sep);
                    write_typ(*p, c, buf);
                    sep = ", ";
                }
                buf.push('>');
            }
            buf.push('(');
            let mut sep = "";
            for p in f.params.iter() {
                buf.push_str(sep);
                write_typ(*p, c, buf);
                sep = ", ";
            }
            buf.push_str(") -> ");
            write_typ(f.ret, c, buf);
        }
        Typ::Closure(f) => {
            write!(buf, "closure:{}", f.decl.to_idx()).unwrap();
        }
        Typ::Unit => buf.push_str("()"),
        Typ::Bool => buf.push_str("bool"),
        Typ::F64 => buf.push_str("f64"),
        Typ::I64 => buf.push_str("i64"),
        Typ::U64 => buf.push_str("u64"),
        Typ::String => buf.push_str("string"),
        Typ::Unknown(_, InferConstraint::Int) => buf.push_str("{integer}"),
        Typ::Unknown(..) => buf.push_str("<cannot infer>"),
        Typ::Never => buf.push_str("never"),
        Typ::Tuple(types) => {
            buf.push('(');
            let mut sep = "";
            for t in types.iter() {
                buf.push_str(sep);
                write_typ(*t, c, buf);
                sep = ", ";
            }
            buf.push(')')
        }
        Typ::Array(element, len) => {
            buf.push('[');
            write_typ(element, c, buf);
            write!(buf, "; {len}").unwrap();
            buf.push(']');
        }
        Typ::DynArray(element) => {
            buf.push('[');
            write_typ(element, c, buf);
            buf.push(']');
        }
        Typ::Ref(e) => {
            buf.push('&');
            write_typ(e, c, buf);
        }
    }
}
