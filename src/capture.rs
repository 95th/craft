use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    P, ast,
    ast_visitor::AstVisitor,
    bind::{SymbolId, SymbolKind},
    typechecker::TyCtxt,
};

#[derive(Default)]
pub struct CaptureInfo {
    pub closures: FxHashMap<ast::ExprId, P<[SymbolId]>>,
    pub all: FxHashSet<SymbolId>,
}

pub struct ClosureCapture<'a> {
    ast: &'a ast::AstNodes,
    tcx: &'a mut TyCtxt,
}

impl<'a> ClosureCapture<'a> {
    pub fn new(ast: &'a ast::AstNodes, tcx: &'a mut TyCtxt) -> Self {
        Self { ast, tcx }
    }

    pub fn collect(&mut self, stmts: &[ast::StmtId]) {
        let closures = self.collect_closures_and_variables(stmts);

        for closure in closures {
            let captures = self.collect_captures_in_closure(closure);
            if cfg!(feature = "trace") {
                println!("closure = {closure:?}, captures = {}", captures.len());
            }
            if !captures.is_empty() {
                let mut captures: Vec<_> = captures.into_iter().collect();
                captures.sort();
                let info = self.tcx.types.capture_info_mut();
                info.all.extend(&captures);
                info.closures.insert(closure, captures.into());
            }
        }
    }

    fn collect_closures_and_variables(&self, stmts: &[ast::StmtId]) -> Vec<ast::ExprId> {
        struct Visitor<'a> {
            ast: &'a ast::AstNodes,
            closures: Vec<ast::ExprId>,
        }

        impl AstVisitor for Visitor<'_> {
            fn visit_expr(&mut self, expr: ast::ExprId) -> bool {
                if let ast::Expr::Closure(..) = self.ast.exprs[expr] {
                    self.closures.push(expr);
                }
                true
            }
        }

        let mut visitor = Visitor {
            ast: self.ast,
            closures: Vec::new(),
        };
        for stmt in stmts {
            self.ast.visit_stmt(*stmt, &mut visitor);
        }
        visitor.closures
    }

    fn collect_captures_in_closure(&self, closure: ast::ExprId) -> FxHashSet<SymbolId> {
        struct Visitor<'a> {
            ast: &'a ast::AstNodes,
            tcx: &'a TyCtxt,
            decls: FxHashSet<SymbolId>,
            captures: FxHashSet<SymbolId>,
        }

        impl AstVisitor for Visitor<'_> {
            fn visit_expr(&mut self, expr: ast::ExprId) -> bool {
                match self.ast.exprs[expr] {
                    ast::Expr::Closure(..) => false,
                    ast::Expr::Variable { .. } => {
                        let symbol = self.ast.exprs.value_binding(expr);
                        if symbol != SymbolId::MAX
                            && let SymbolKind::Let | SymbolKind::Param =
                                self.tcx.bcx.symbols[symbol].kind
                            && !self.decls.contains(&symbol)
                        {
                            self.captures.insert(symbol);
                        }
                        true
                    }
                    _ => true,
                }
            }
            fn visit_stmt(&mut self, stmt: ast::StmtId) -> bool {
                match self.ast.stmts[stmt] {
                    ast::Stmt::Let { .. } | ast::Stmt::Param { .. } => {
                        let symbol = self.ast.stmts.value_binding(stmt);
                        self.decls.insert(symbol);
                        true
                    }
                    ast::Stmt::Expr { .. } => true,
                    _ => false,
                }
            }
        }

        let mut visitor = Visitor {
            ast: self.ast,
            tcx: self.tcx,
            decls: FxHashSet::default(),
            captures: FxHashSet::default(),
        };
        let ast::Expr::Closure(ref c) = self.ast.exprs[closure] else {
            unreachable!();
        };
        for par in c.params.iter() {
            self.ast.visit_stmt(*par, &mut visitor);
        }
        self.ast.visit_expr(c.body, &mut visitor);
        visitor.captures
    }
}
