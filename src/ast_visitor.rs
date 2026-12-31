use crate::ast::{self, AstNodes};

pub trait AstVisitor {
    // Return true, if should process children
    fn visit_expr(&mut self, _expr: ast::ExprId) -> bool {
        true
    }

    // Return true, if should process children
    fn visit_stmt(&mut self, _stmt: ast::StmtId) -> bool {
        true
    }
}

impl AstNodes {
    pub fn visit_stmt(&self, stmt: ast::StmtId, visitor: &mut impl AstVisitor) {
        visitor.visit_stmt(stmt);
        match self.stmts[stmt] {
            ast::Stmt::Let { init, .. } => self.visit_expr(init, visitor),
            ast::Stmt::Expr { expr, .. } => self.visit_expr(expr, visitor),
            ast::Stmt::Fn(ref fn_decl) => self.visit_expr(fn_decl.body, visitor),
            ast::Stmt::Param { .. }
            | ast::Stmt::Struct(..)
            | ast::Stmt::TupleStruct(..)
            | ast::Stmt::TypeParam(..) => {}
        }
    }

    pub fn visit_expr(&self, expr: ast::ExprId, visitor: &mut impl AstVisitor) {
        crate::stack_safe(|| self.unsafe_visit_expr(expr, visitor))
    }

    fn unsafe_visit_expr(&self, expr: ast::ExprId, visitor: &mut impl AstVisitor) {
        visitor.visit_expr(expr);
        match self.exprs[expr] {
            ast::Expr::Unit
            | ast::Expr::Bool(_)
            | ast::Expr::Number(_)
            | ast::Expr::Int(_)
            | ast::Expr::String(..)
            | ast::Expr::Variable { .. }
            | ast::Expr::Continue => {}

            ast::Expr::Break(expr) => {
                if let Some(expr) = expr {
                    self.visit_expr(expr, visitor);
                }
            }

            ast::Expr::Not(expr)
            | ast::Expr::Negate(expr)
            | ast::Expr::Ref(expr)
            | ast::Expr::Deref(expr)
            | ast::Expr::Box(expr)
            | ast::Expr::Unbox(expr) => self.visit_expr(expr, visitor),

            ast::Expr::Binary { lhs, rhs, .. }
            | ast::Expr::BinaryAssign { lhs, rhs, .. }
            | ast::Expr::And { lhs, rhs }
            | ast::Expr::Or { lhs, rhs }
            | ast::Expr::Assign { lhs, rhs } => {
                self.visit_expr(lhs, visitor);
                self.visit_expr(rhs, visitor);
            }

            ast::Expr::If {
                cond,
                then_clause,
                else_clause,
            } => {
                self.visit_expr(cond, visitor);
                self.visit_expr(then_clause, visitor);
                if let Some(else_clause) = else_clause {
                    self.visit_expr(else_clause, visitor);
                }
            }
            ast::Expr::Block { ref stmts, expr } => {
                for stmt in stmts {
                    self.visit_stmt(*stmt, visitor);
                }
                if let Some(expr) = expr {
                    self.visit_expr(expr, visitor);
                }
            }
            ast::Expr::Loop { body } => {
                self.visit_expr(body, visitor);
            }
            ast::Expr::While { cond, body } => {
                self.visit_expr(cond, visitor);
                self.visit_expr(body, visitor);
            }
            ast::Expr::For {
                init,
                cond,
                incr,
                body,
            } => {
                if let Some(init) = init {
                    self.visit_stmt(init, visitor);
                }
                if let Some(cond) = cond {
                    self.visit_expr(cond, visitor);
                }
                if let Some(incr) = incr {
                    self.visit_expr(incr, visitor);
                }
                self.visit_expr(body, visitor);
            }
            ast::Expr::Call { callee, ref args } => {
                self.visit_expr(callee, visitor);
                for arg in args {
                    self.visit_expr(*arg, visitor);
                }
            }
            ast::Expr::Return(expr) => {
                if let Some(expr) = expr {
                    self.visit_expr(expr, visitor);
                }
            }
            ast::Expr::TupleField { obj, .. } => {
                self.visit_expr(obj, visitor);
            }
            ast::Expr::Tuple(ref fields) => {
                for f in fields {
                    self.visit_expr(*f, visitor);
                }
            }
            ast::Expr::Struct(ref expr) => {
                for f in expr.fields.values() {
                    self.visit_expr(*f, visitor);
                }
            }
            ast::Expr::StructField { obj, .. } => {
                self.visit_expr(obj, visitor);
            }
            ast::Expr::Array(ref values) => {
                for v in values {
                    self.visit_expr(*v, visitor);
                }
            }
            ast::Expr::ArrayRepeat { expr, .. } => {
                self.visit_expr(expr, visitor);
            }
            ast::Expr::ArrayIndex { array, index } => {
                self.visit_expr(array, visitor);
                self.visit_expr(index, visitor);
            }
            ast::Expr::Closure(ref closure) => {
                self.visit_expr(closure.body, visitor);
            }
            ast::Expr::Error => unreachable!(),
        }
    }
}
