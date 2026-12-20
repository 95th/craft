use rustc_hash::FxHashSet;

use crate::{
    ast,
    ast_visitor::AstVisitor,
    bind::{BindCtxt, SymbolId, SymbolKind},
};

pub struct ClosureCapture<'a> {
    ast: &'a ast::AstNodes,
    bcx: &'a BindCtxt,
    decls: FxHashSet<SymbolId>,
    captures: FxHashSet<SymbolId>,
}

impl<'a> ClosureCapture<'a> {
    pub fn new(ast: &'a ast::AstNodes, bcx: &'a BindCtxt) -> Self {
        Self {
            ast,
            bcx,
            decls: FxHashSet::default(),
            captures: FxHashSet::default(),
        }
    }

    pub fn collect(mut self, closure: ast::ExprId) -> Vec<SymbolId> {
        let ast::Expr::Closure(ref c) = self.ast.exprs[closure] else {
            unreachable!();
        };
        for par in c.params.iter() {
            self.ast.visit_stmt(*par, &mut self);
        }
        self.ast.visit_expr(c.body, &mut self);
        let mut captured: Vec<_> = self.captures.into_iter().collect();
        captured.sort();
        captured
    }
}

impl AstVisitor for ClosureCapture<'_> {
    fn visit_expr(&mut self, expr: ast::ExprId) -> bool {
        match self.ast.exprs[expr] {
            ast::Expr::Closure(..) => false,
            ast::Expr::Variable { .. } => {
                let symbol = self.ast.exprs.value_binding(expr);
                if symbol != SymbolId::MAX
                    && let SymbolKind::Let | SymbolKind::Param = self.bcx.symbols[symbol].kind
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
