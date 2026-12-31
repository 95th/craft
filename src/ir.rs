use std::collections::VecDeque;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    arena::{Arena, Id},
    ast::{self, Span},
    bind::{Symbol, SymbolId, SymbolKind},
    interner::{StrId, StrInterner},
    typechecker::{Adjustment, TyCtxt},
    types::{Typ, TypId},
};
pub use ast::BinaryOp;

#[derive(Clone)]
struct LoopContext {
    continue_target: BasicBlockId,
    break_target: BasicBlockId,
    break_dest: PlaceId,
}

pub struct Lowering<'a> {
    ast: &'a ast::AstNodes,
    tcx: &'a mut TyCtxt,
    interner: &'a mut StrInterner,
    basic_blocks: Arena<BasicBlock>,
    places: Arena<Place>,
    current_block: BasicBlockId,
    function_worklist: VecDeque<FunctionId>,
    closure_worklist: VecDeque<(ast::ExprId, FunctionId)>,
    loop_contexts: Vec<LoopContext>,
    symbol_registers: FxHashMap<SymbolId, PlaceId>,
    place_map: FxHashMap<BasicBlockId, Arena<Place>>,
    fn_registry: FnRegistry,
    subst: FxHashMap<TypId, TypId>,
    param_count: u32,
}

impl<'a> Lowering<'a> {
    pub fn new(ast: &'a ast::AstNodes, tcx: &'a mut TyCtxt, interner: &'a mut StrInterner) -> Self {
        Self {
            ast,
            tcx,
            interner,
            basic_blocks: Arena::new(),
            places: Arena::new(),
            current_block: BasicBlockId::MAX,
            function_worklist: VecDeque::new(),
            closure_worklist: VecDeque::new(),
            loop_contexts: Vec::new(),
            symbol_registers: FxHashMap::default(),
            place_map: FxHashMap::default(),
            fn_registry: FnRegistry::new(),
            subst: FxHashMap::default(),
            param_count: 0,
        }
    }

    pub fn lower(mut self, stmts: &[ast::StmtId]) -> Ir {
        let main = self.create_block("main_entry");
        self.current_block = main;
        for &stmt in stmts {
            self.lower_stmt(stmt);
        }
        self.finish_function(main);

        let mut functions = FxHashMap::default();
        self.lower_closures(&mut functions);

        while let Some(function_id) = self.function_worklist.pop_front() {
            if functions.contains_key(&function_id) {
                continue;
            }
            let (symbol, subst) = self.fn_registry.vec[function_id as usize].clone();
            let function = self.tcx.bcx.symbols[symbol].declaration;
            let name = match &self.ast.stmts[function] {
                ast::Stmt::Fn(f) => f.name,
                ast::Stmt::TupleStruct(t) => t.name,
                _ => unreachable!(),
            };
            let entry = self.create_block("fn_entry");
            self.current_block = entry;
            self.subst = subst;
            let fn_typ = self.concrete_typ(self.tcx.symbol_types[&symbol]);
            functions.insert(
                function_id,
                FunctionDef {
                    entry,
                    typ: fn_typ,
                    name,
                },
            );
            self.lower_function(function);
            self.finish_function(entry);
            self.lower_closures(&mut functions);
        }

        Ir {
            main,
            functions,
            basic_blocks: self.basic_blocks,
            place_map: self.place_map,
        }
    }

    fn lower_function(&mut self, function: ast::StmtId) {
        self.param_count = 0;
        match &self.ast.stmts[function] {
            ast::Stmt::Fn(f) => {
                for &p in f.params.iter() {
                    self.lower_stmt(p);
                }
                let symbol = self.ast.stmts.value_binding(function);
                let typ = self.tcx.symbol_types[&symbol];
                let Typ::Fn(fn_ty) = self.tcx.types.shallow_resolve(typ).clone() else {
                    unreachable!()
                };
                let reg = self.new_reg(fn_ty.ret, None);
                self.lower_expr_into(reg, f.body);
                self.set_terminator(Terminator::Return(Some(Operand::Place(reg))));
            }
            ast::Stmt::TupleStruct(tuple) => {
                let symbol = self.ast.stmts.type_binding(function);
                let typ = self.tcx.symbol_types[&symbol];
                let Typ::NamedTuple(t) = self.tcx.types.shallow_resolve(typ).clone() else {
                    unreachable!()
                };
                let dest = self.new_reg(typ, None);
                for (i, &typ) in t.fields.iter().enumerate() {
                    let param = self.new_reg(typ, Some(i as u32));
                    let slot = self.places.field(dest, i as u16);
                    self.store_value(
                        slot,
                        RValue::use_place(param),
                        self.ast.types.span(tuple.fields[i]),
                    );
                }
                self.set_terminator(Terminator::Return(Some(Operand::Place(dest))));
            }
            _ => unreachable!(),
        }
    }

    fn lower_closures(&mut self, functions: &mut FxHashMap<FunctionId, FunctionDef>) {
        while let Some((expr, id)) = self.closure_worklist.pop_front() {
            let entry = self.create_block("closure_entry");
            let fn_typ = self.closure_fn_typ(self.tcx.expr_types[&expr]);
            let name = self.interner.intern(&format!("closure_{id}"));
            functions.insert(
                id,
                FunctionDef {
                    entry,
                    typ: fn_typ,
                    name,
                },
            );
            self.current_block = entry;
            self.lower_closure(expr);
            self.finish_function(entry);
        }
    }

    fn finish_function(&mut self, function: BasicBlockId) {
        if cfg!(feature = "trace") {
            for (id, place) in self.places.iter() {
                println!("Place {id:?} = {place:?}");
            }
        }
        self.place_map
            .insert(function, std::mem::take(&mut self.places));
    }

    fn lower_closure(&mut self, closure: ast::ExprId) {
        let typ = self.tcx.expr_types[&closure];
        let ret = match self.tcx.types.shallow_resolve(typ).clone() {
            Typ::Closure(f) => {
                let typ = self.closure_value_typ(typ);
                let env_typ = match self.tcx.types.shallow_resolve(typ) {
                    Typ::Tuple(fields) => fields[1],
                    _ => unreachable!(),
                };
                let env_reg = self.new_reg(env_typ, Some(0));
                let env = self.places.deref(env_reg);
                for (i, (symbol, _)) in f.captures.iter().enumerate() {
                    let slot = self.places.field(env, i as u16);
                    self.symbol_registers.insert(*symbol, slot);
                }
                self.param_count = 1;
                f.sig.ret
            }
            Typ::Fn(f) => {
                self.param_count = 0;
                f.ret
            }
            _ => unreachable!(),
        };

        let ast::Expr::Closure(ref c) = self.ast.exprs[closure] else {
            unreachable!();
        };
        for param in c.params.iter() {
            self.lower_stmt(*param);
        }
        let reg = self.new_reg(ret, None);
        self.lower_expr_into(reg, c.body);
        self.set_terminator(Terminator::Return(Some(Operand::Place(reg))));
    }

    fn lower_stmt(&mut self, stmt: ast::StmtId) {
        let span = self.ast.stmts.span(stmt);
        match self.ast.stmts[stmt] {
            ast::Stmt::Let { init, .. } => {
                let symbol = self.ast.stmts.value_binding(stmt);
                let typ = self.concrete_typ(self.tcx.symbol_types[&symbol]);
                let reg = if self.tcx.captured_symbols.contains(&symbol) {
                    let heap_typ = self.tcx.types.reference(typ);
                    let dest = self.new_reg(heap_typ, None);
                    self.store_value(dest, RValue::HeapAlloc(typ), span);
                    let dest_deref = self.places.deref(dest);
                    self.lower_expr_into(dest_deref, init);
                    dest
                } else {
                    let reg = self.new_reg(typ, None);
                    self.lower_expr_into(reg, init);
                    reg
                };
                self.symbol_registers.insert(symbol, reg);
            }
            ast::Stmt::Expr { expr, .. } => {
                self.lower_expr(expr);
            }
            ast::Stmt::Param { .. } => {
                let index = self.param_count;
                self.param_count += 1;
                let symbol = self.ast.stmts.value_binding(stmt);
                let typ = self.tcx.symbol_types[&symbol];
                let mut param = self.new_reg(typ, Some(index));
                let typ = self.tcx.symbol_types[&symbol];
                if self.tcx.captured_symbols.contains(&symbol) {
                    let heap_typ = self.tcx.types.reference(typ);
                    let captured = self.new_reg(heap_typ, None);
                    self.store_value(captured, RValue::HeapAlloc(typ), span);
                    let dest_deref = self.places.deref(captured);
                    self.store_value(dest_deref, RValue::use_place(param), span);
                    param = captured;
                }
                self.symbol_registers.insert(symbol, param);
            }
            _ => {}
        }
    }

    fn lower_expr(&mut self, expr: ast::ExprId) -> Operand {
        let typ = self.tcx.expr_types[&expr];
        match self.ast.exprs[expr] {
            ast::Expr::Variable { .. } => self.lower_variable(expr, typ),
            ast::Expr::Bool(x) => Operand::Constant(Constant::Bool(x)),
            ast::Expr::Number(x) => Operand::Constant(Constant::F64(x)),
            ast::Expr::Int(x) => {
                if self.resolve_typ(typ) == Typ::U64 {
                    Operand::Constant(Constant::U64(x as u64))
                } else {
                    Operand::Constant(Constant::I64(x as i64))
                }
            }
            _ => Operand::Place(self.lower_place(expr)),
        }
    }

    fn lower_expr_into(&mut self, dest: PlaceId, expr: ast::ExprId) {
        if let Some(&adjustment) = self.tcx.adjustments.get(&expr) {
            let typ = self.concrete_typ(self.tcx.expr_types[&expr]);
            let tmp = self.new_reg(typ, None);
            crate::stack_safe(|| self.unsafe_lower_expr_into(tmp, expr));
            match adjustment {
                Adjustment::Unsize { len } => {
                    let span = self.ast.exprs.span(expr);
                    let ptr_p = self.places.field(dest, 0);
                    let len_p = self.places.field(dest, 1);
                    self.store_value(ptr_p, RValue::use_place(tmp), span);
                    self.store_constant(len_p, Constant::U64(len as u64), span);
                }
            }
        } else {
            crate::stack_safe(|| self.unsafe_lower_expr_into(dest, expr));
        }
    }

    fn unsafe_lower_expr_into(&mut self, dest: PlaceId, expr: ast::ExprId) {
        let span = self.ast.exprs.span(expr);
        let typ = self.tcx.expr_types[&expr];
        match self.ast.exprs[expr] {
            ast::Expr::Bool(x) => {
                self.store_constant(dest, Constant::Bool(x), span);
            }
            ast::Expr::Number(x) => {
                self.store_constant(dest, Constant::F64(x), span);
            }
            ast::Expr::Int(x) => {
                let constant = if self.resolve_typ(typ) == Typ::U64 {
                    Constant::U64(x as u64)
                } else {
                    Constant::I64(x as i64)
                };
                self.store_constant(dest, constant, span);
            }
            ast::Expr::String(s) => {
                self.store_value(dest, RValue::String(s), span);
            }
            ast::Expr::Or { lhs, rhs } => {
                self.lower_expr_into(dest, lhs);

                let merge_block = self.create_block("or_next");
                let false_block = self.create_block("or_rhs");
                self.set_terminator(Terminator::Branch {
                    cond: Operand::Place(dest),
                    then_block: merge_block,
                    else_block: false_block,
                });

                self.current_block = false_block;
                self.lower_expr_into(dest, rhs);
                self.set_terminator(Terminator::Jump {
                    target: merge_block,
                });

                self.current_block = merge_block;
            }
            ast::Expr::And { lhs, rhs } => {
                self.lower_expr_into(dest, lhs);
                let merge_block = self.create_block("and_next");
                let true_block = self.create_block("and_rhs");
                self.set_terminator(Terminator::Branch {
                    cond: Operand::Place(dest),
                    then_block: true_block,
                    else_block: merge_block,
                });

                self.current_block = true_block;
                self.lower_expr_into(dest, rhs);
                self.set_terminator(Terminator::Jump {
                    target: merge_block,
                });

                self.current_block = merge_block;
            }
            ast::Expr::Binary { lhs, op, rhs } => {
                let typ = self.concrete_typ(self.tcx.expr_types[&lhs]);
                let lhs = self.lower_expr(lhs);
                let rhs = self.lower_expr(rhs);
                self.lower_binop(dest, op, typ, lhs, rhs, span)
            }
            ast::Expr::BinaryAssign { lhs, op, rhs } => {
                let typ = self.concrete_typ(self.tcx.expr_types[&lhs]);
                let p = self.lower_place(lhs);
                let rhs = self.lower_expr(rhs);
                self.store_value(
                    p,
                    RValue::Binary {
                        op,
                        typ,
                        lhs: Operand::Place(p),
                        rhs,
                    },
                    span,
                );
            }
            ast::Expr::Not(e) => {
                let reg = self.lower_expr(e);
                self.store_value(dest, RValue::Not(reg), span)
            }
            ast::Expr::Negate(e) => {
                let reg = self.lower_expr(e);
                let value = match self.resolve_typ(typ) {
                    Typ::F64 => RValue::F64Neg(reg),
                    Typ::I64 => RValue::I64Neg(reg),
                    _ => unreachable!(),
                };
                self.store_value(dest, value, span);
            }
            ast::Expr::Call { callee, ref args } => {
                let symbol = self.ast.exprs.value_binding(callee);
                if symbol == self.tcx.bcx.std.print {
                    let arg = self.lower_expr(args[0]);
                    let arg_typ = self.concrete_typ(self.tcx.expr_types[&args[0]]);
                    self.push_stmt(Statement::Print(arg, arg_typ));
                    return;
                }

                if symbol == self.tcx.bcx.std.assert {
                    let cond = self.lower_expr(args[0]);
                    self.assert(cond);
                    return;
                }

                if symbol != SymbolId::MAX
                    && let decl = self.tcx.bcx.symbols[symbol].declaration
                    && let ast::Stmt::TupleStruct(_) = &self.ast.stmts[decl]
                {
                    self.lower_struct_into(dest, args);
                } else {
                    let mut callee_typ = self.concrete_typ(self.tcx.expr_types[&callee]);
                    let callee = self.lower_expr(callee);
                    let mut args = args.iter().map(|x| self.lower_expr(*x)).collect();
                    match callee {
                        Operand::Constant(Constant::Function(f)) => {
                            self.store_value(dest, RValue::CallDirect { function: f, args }, span)
                        }
                        Operand::Constant(..) => unreachable!(),
                        Operand::Place(mut callee) => {
                            // Check if it is a closure
                            if let Typ::Tuple(fields) = self.tcx.types.shallow_resolve(callee_typ) {
                                let fun_p = self.places.field(callee, 0);
                                let env_p = self.places.field(callee, 1);
                                args.insert(0, Operand::Place(env_p));
                                callee = fun_p;
                                callee_typ = fields[0];
                            }
                            self.store_value(
                                dest,
                                RValue::Call {
                                    callee: Operand::Place(callee),
                                    callee_typ,
                                    args,
                                },
                                span,
                            )
                        }
                    }
                }
            }
            ast::Expr::Array(ref values) => {
                for i in 0..values.len() {
                    let index = Operand::Constant(Constant::U64(i as u64));
                    let slot = self.places.index(dest, index);
                    self.lower_expr_into(slot, values[i]);
                }
            }
            ast::Expr::Tuple(ref fields) => {
                self.lower_struct_into(dest, fields);
            }
            ast::Expr::ArrayRepeat { expr, len } => {
                let expr = self.lower_expr(expr);
                let len = self.lower_expr(len);
                self.lower_array_repeat(dest, expr, len, span);
            }
            ast::Expr::Struct(ref s) => {
                let symbol = self.ast.exprs.value_binding(expr);
                let struct_typ = self.tcx.symbol_types[&symbol];
                let Typ::NamedStruct(t) = self.tcx.types.shallow_resolve(struct_typ).clone() else {
                    unreachable!();
                };
                for (i, name) in t.fields.keys().enumerate() {
                    let field = s.fields[name];
                    let slot = self.places.field(dest, i as u16);
                    self.lower_expr_into(slot, field);
                }
            }
            ast::Expr::Box(e) => {
                let typ = self.places.typ(dest, self.tcx);
                if let Typ::DynArray(element) = self.resolve_typ(typ)
                    && let ast::Expr::ArrayRepeat { expr, len } = self.ast.exprs[e]
                {
                    let value = self.lower_expr(expr);
                    let len = self.lower_expr(len);
                    let ptr_p = self.places.field(dest, 0);
                    let len_p = self.places.field(dest, 1);
                    self.store_value(ptr_p, RValue::HeapAllocArray { element, len }, span);
                    self.store_value(len_p, RValue::Use(len), span);
                    self.lower_array_repeat(ptr_p, value, len, span);
                } else {
                    let typ = match self.tcx.types.shallow_resolve(typ) {
                        Typ::Ref(t) => *t,
                        _ => unreachable!(),
                    };
                    self.store_value(dest, RValue::HeapAlloc(typ), span);
                    let dest_deref = self.places.deref(dest);
                    self.lower_expr_into(dest_deref, e);
                }
            }
            ast::Expr::Unbox(e) => {
                let typ = self.tcx.expr_types[&e];
                if let Typ::DynArray(element) = self.resolve_typ(typ) {
                    let p = self.lower_place(e);
                    let ptr_p = self.places.field(p, 0);
                    let len_p = self.places.field(p, 1);
                    self.push_stmt(Statement::Unbox {
                        ptr: Operand::Place(ptr_p),
                        len: Operand::Place(len_p),
                        typ: element,
                    });
                } else {
                    let ptr = self.lower_expr(e);
                    self.push_stmt(Statement::Unbox {
                        ptr,
                        len: Operand::Constant(Constant::U64(1)),
                        typ,
                    });
                }
            }
            ast::Expr::Block { ref stmts, expr } => {
                for &stmt in stmts {
                    self.lower_stmt(stmt);
                }
                if let Some(expr) = expr {
                    self.lower_expr_into(dest, expr)
                }
            }
            ast::Expr::If {
                cond,
                then_clause,
                else_clause,
            } => {
                let cond = self.lower_expr(cond);

                let then_block = self.create_block("if_then");
                let else_block = else_clause.map(|_| self.create_block("if_else"));
                let merge_block = self.create_block("if_next");

                self.set_terminator(Terminator::Branch {
                    cond,
                    then_block,
                    else_block: else_block.unwrap_or(merge_block),
                });

                self.current_block = then_block;
                self.lower_expr_into(dest, then_clause);
                self.set_terminator(Terminator::Jump {
                    target: merge_block,
                });

                if let Some(else_clause) = else_clause
                    && let Some(else_block) = else_block
                {
                    self.current_block = else_block;
                    self.lower_expr_into(dest, else_clause);
                    self.set_terminator(Terminator::Jump {
                        target: merge_block,
                    });
                }

                self.current_block = merge_block;
            }
            ast::Expr::Assign { lhs, rhs } => {
                let p = self.lower_place(lhs);
                self.lower_expr_into(p, rhs);
            }
            ast::Expr::Loop { body } => {
                let loop_block = self.create_block("loop_body");
                let next_block = self.create_block("loop_next");
                self.set_terminator(Terminator::Jump { target: loop_block });

                self.current_block = loop_block;
                self.enter_loop(loop_block, next_block, dest);
                self.lower_expr(body);
                self.loop_contexts.pop();
                self.set_terminator(Terminator::Jump { target: loop_block });

                self.current_block = next_block;
            }
            ast::Expr::While { cond, body } => {
                let body_block = self.create_block("while_body");
                let cond_block = self.create_block("while_cond");
                let merge_block = self.create_block("while_next");

                let cond_reg = self.lower_expr(cond);
                self.set_terminator(Terminator::Branch {
                    cond: cond_reg,
                    then_block: body_block,
                    else_block: merge_block,
                });

                self.current_block = body_block;
                self.enter_loop(cond_block, merge_block, dest);
                self.lower_expr(body);
                self.loop_contexts.pop();
                self.set_terminator(Terminator::Jump { target: cond_block });

                self.current_block = cond_block;
                let cond_reg = self.lower_expr(cond);
                self.set_terminator(Terminator::Branch {
                    cond: cond_reg,
                    then_block: body_block,
                    else_block: merge_block,
                });

                self.current_block = merge_block;
            }
            ast::Expr::For {
                init,
                cond,
                incr,
                body,
            } => {
                if let Some(init) = init {
                    self.lower_stmt(init);
                }

                let body_block = self.create_block("for_body");
                let incr_block = self.create_block("for_incr");
                let merge_block = self.create_block("for_next");

                if let Some(cond) = cond {
                    let cond = self.lower_expr(cond);
                    self.set_terminator(Terminator::Branch {
                        cond,
                        then_block: body_block,
                        else_block: merge_block,
                    });
                } else {
                    self.set_terminator(Terminator::Jump { target: body_block });
                }

                self.current_block = body_block;
                self.enter_loop(incr_block, merge_block, dest);
                self.lower_expr(body);
                self.loop_contexts.pop();
                self.set_terminator(Terminator::Jump { target: incr_block });

                self.current_block = incr_block;
                if let Some(incr) = incr {
                    self.lower_expr(incr);
                }
                if let Some(cond) = cond {
                    let cond = self.lower_expr(cond);
                    self.set_terminator(Terminator::Branch {
                        cond,
                        then_block: body_block,
                        else_block: merge_block,
                    });
                } else {
                    self.set_terminator(Terminator::Jump { target: body_block });
                }

                self.current_block = merge_block;
            }
            ast::Expr::Break(expr) => {
                let LoopContext {
                    break_target,
                    break_dest,
                    ..
                } = *self.loop_contexts.last().unwrap();
                if let Some(expr) = expr {
                    self.lower_expr_into(break_dest, expr);
                }
                self.set_terminator(Terminator::Jump {
                    target: break_target,
                });
                self.current_block = self.create_block("break_next");
            }
            ast::Expr::Continue => {
                let LoopContext {
                    continue_target, ..
                } = *self.loop_contexts.last().unwrap();
                self.set_terminator(Terminator::Jump {
                    target: continue_target,
                });

                self.current_block = self.create_block("continue_next");
            }
            ast::Expr::Return(expr) => {
                let expr = expr.map(|expr| self.lower_expr(expr));
                self.set_terminator(Terminator::Return(expr));
                self.current_block = self.create_block("return_next");
            }
            ast::Expr::Unit => {}
            ast::Expr::Closure(..) => {
                let function_id = self.fn_registry.create_closure(self.tcx, self.interner);
                self.closure_worklist.push_back((expr, function_id));

                let typ = self.tcx.expr_types[&expr];
                match self.tcx.types.shallow_resolve(typ).clone() {
                    Typ::Closure(f) => {
                        let typ = self.closure_value_typ(typ);
                        let env_ref_typ = match self.tcx.types.shallow_resolve(typ) {
                            Typ::Tuple(fields) => fields[1],
                            _ => unreachable!(),
                        };
                        let env_typ = match self.tcx.types.shallow_resolve(env_ref_typ) {
                            Typ::Ref(t) => *t,
                            _ => unreachable!(),
                        };
                        let fun_p = self.places.field(dest, 0);
                        let env_p = self.places.field(dest, 1);
                        self.store_constant(fun_p, Constant::Function(function_id), span);
                        self.store_value(env_p, RValue::HeapAlloc(env_typ), span);

                        let env = self.places.deref(env_p);
                        for (i, (symbol, _)) in f.captures.iter().enumerate() {
                            let p = self.symbol_registers[symbol];
                            let slot = self.places.field(env, i as u16);
                            self.store_value(slot, RValue::use_place(p), span);
                        }
                    }
                    Typ::Fn(..) => self.store_constant(dest, Constant::Function(function_id), span),
                    _ => unreachable!(),
                };
            }
            ast::Expr::Ref(e) => {
                let p = self.lower_place(e);
                self.store_value(dest, RValue::Ref(p), span);
            }
            ast::Expr::Variable { .. }
            | ast::Expr::TupleField { .. }
            | ast::Expr::StructField { .. }
            | ast::Expr::ArrayIndex { .. }
            | ast::Expr::Deref(..) => {
                let p = self.lower_place(expr);
                self.store_value(dest, RValue::use_place(p), span);
            }
            ast::Expr::Error => unreachable!(),
        }
    }

    fn lower_variable(&mut self, expr: ast::ExprId, typ: TypId) -> Operand {
        let symbol_id = self.ast.exprs.value_binding(expr);
        let symbol = &self.tcx.bcx.symbols[symbol_id];
        match symbol.kind {
            SymbolKind::Let | SymbolKind::Param => {
                let p = self.symbol_registers[&symbol_id];
                if self.tcx.captured_symbols.contains(&symbol_id) {
                    Operand::Place(self.places.deref(p))
                } else {
                    Operand::Place(p)
                }
            }
            SymbolKind::Fn => {
                let typ = self.concrete_typ(typ);
                let declared_typ = self.tcx.symbol_types[&symbol_id];
                let function_id =
                    self.fn_registry
                        .create_mono_id(symbol_id, declared_typ, typ, self.tcx);
                self.function_worklist.push_back(function_id);
                Operand::Constant(Constant::Function(function_id))
            }
            _ => unreachable!(),
        }
    }

    fn lower_place(&mut self, expr: ast::ExprId) -> PlaceId {
        let span = self.ast.exprs.span(expr);
        match self.ast.exprs[expr] {
            ast::Expr::Variable { .. } => {
                let typ = self.tcx.expr_types[&expr];
                match self.lower_variable(expr, typ) {
                    Operand::Constant(constant) => {
                        let tmp = self.new_reg_for_expr(expr);
                        self.store_constant(tmp, constant, span);
                        tmp
                    }
                    Operand::Place(p) => p,
                }
            }
            ast::Expr::TupleField { obj, index } => {
                let mut typ = self.concrete_typ(self.tcx.expr_types[&obj]);
                let mut obj = self.lower_place(obj);
                while let &Typ::Ref(t) = self.tcx.types.shallow_resolve(typ) {
                    typ = t;
                    obj = self.places.deref(obj);
                }
                self.places.field(obj, index)
            }
            ast::Expr::StructField { obj, name } => {
                let mut typ = self.concrete_typ(self.tcx.expr_types[&obj]);
                let mut obj = self.lower_place(obj);
                while let &Typ::Ref(t) = self.tcx.types.shallow_resolve(typ) {
                    typ = t;
                    obj = self.places.deref(obj);
                }
                match *self.tcx.types.shallow_resolve(typ) {
                    Typ::NamedStruct(ref t) => {
                        let index = t.fields.get_index_of(&name).unwrap() as u16;
                        self.places.field(obj, index)
                    }
                    Typ::Array(.., len) => {
                        let reg = self.new_reg(self.tcx.types.u64, None);
                        self.store_constant(reg, Constant::U64(len as u64), span);
                        reg
                    }
                    Typ::DynArray(..) => self.places.field(obj, 1),
                    _ => {
                        unreachable!();
                    }
                }
            }
            ast::Expr::ArrayIndex { array, index } => {
                let mut typ = self.concrete_typ(self.tcx.expr_types[&array]);
                let mut arr = self.lower_place(array);
                while let &Typ::Ref(t) = self.tcx.types.shallow_resolve(typ) {
                    typ = t;
                    arr = self.places.deref(arr);
                }
                let index = self.lower_expr(index);
                self.check_bounds(arr, typ, index, span);
                let arr = match self.tcx.types.shallow_resolve(typ) {
                    Typ::Array(..) => arr,
                    Typ::DynArray(..) => self.places.field(arr, 0),
                    _ => unreachable!(),
                };
                self.places.index(arr, index)
            }
            ast::Expr::Deref(e) => {
                let p = self.lower_place(e);
                self.places.deref(p)
            }
            _ => {
                let tmp = self.new_reg_for_expr(expr);
                self.lower_expr_into(tmp, expr);
                tmp
            }
        }
    }

    fn lower_struct_into(&mut self, dest: PlaceId, fields: &[ast::ExprId]) {
        for i in 0..fields.len() {
            let slot = self.places.field(dest, i as u16);
            self.lower_expr_into(slot, fields[i]);
        }
    }

    fn check_bounds(&mut self, arr: PlaceId, typ: TypId, index: Operand, span: Span) {
        let len = match self.tcx.types.shallow_resolve(typ) {
            Typ::Array(.., len) => Operand::Constant(Constant::U64(*len as u64)),
            Typ::DynArray(..) => Operand::Place(self.places.field(arr, 1)),
            _ => unreachable!(),
        };
        let cond = self.new_reg(self.tcx.types.bool, None);
        self.store_value(
            cond,
            RValue::Binary {
                op: BinaryOp::Less,
                typ: self.tcx.types.u64,
                lhs: index,
                rhs: len,
            },
            span,
        );
        self.assert(Operand::Place(cond));
    }

    fn assert_ne(&mut self, value: Operand, constant: Constant, typ: TypId, span: Span) {
        let cond = self.new_reg(self.tcx.types.bool, None);
        self.store_value(
            cond,
            RValue::Binary {
                op: BinaryOp::NotEqual,
                typ,
                lhs: Operand::Constant(constant),
                rhs: value,
            },
            span,
        );
        self.assert(Operand::Place(cond));
    }

    fn assert(&mut self, cond: Operand) {
        let next_block = self.create_block("assert_next");
        let panic_block = self.create_block("panic");
        self.set_terminator(Terminator::Branch {
            cond,
            then_block: next_block,
            else_block: panic_block,
        });

        self.current_block = panic_block;
        self.push_stmt(Statement::Panic);
        self.set_terminator(Terminator::Diverging);
        self.current_block = next_block;
    }

    fn store_constant(&mut self, dest: PlaceId, constant: Constant, span: Span) {
        self.store_value(dest, RValue::Use(Operand::Constant(constant)), span);
    }

    fn store_value(&mut self, dest: PlaceId, value: RValue, span: Span) {
        self.push_stmt(Statement::Assign {
            place: dest,
            value,
            span,
        });
    }

    fn set_terminator(&mut self, terminator: Terminator) {
        if cfg!(feature = "trace") {
            println!("{:?} => {:?}", self.current_block, terminator);
        }
        self.basic_blocks[self.current_block].terminator = terminator;
    }

    fn create_block(&mut self, name: &'static str) -> BasicBlockId {
        self.basic_blocks.alloc(BasicBlock {
            name,
            statements: Vec::new(),
            terminator: Terminator::Return(None),
        })
    }

    fn new_reg_for_expr(&mut self, expr: ast::ExprId) -> PlaceId {
        let typ = self.tcx.expr_types[&expr];
        self.new_reg(typ, None)
    }

    fn new_reg(&mut self, typ: TypId, param: Option<u32>) -> PlaceId {
        let typ = self.concrete_typ(typ);
        self.places.reg(typ, param)
    }

    fn push_stmt(&mut self, statement: Statement) {
        if cfg!(feature = "trace") {
            println!("{:?} => {:?}", self.current_block, statement);
        }
        self.basic_blocks[self.current_block]
            .statements
            .push(statement);
    }

    fn enter_loop(
        &mut self,
        continue_target: BasicBlockId,
        break_target: BasicBlockId,
        break_dest: PlaceId,
    ) {
        self.loop_contexts.push(LoopContext {
            continue_target,
            break_target,
            break_dest,
        })
    }

    fn resolve_typ(&mut self, typ: TypId) -> Typ {
        let typ = self.concrete_typ(typ);
        self.tcx.types.shallow_resolve(typ).clone()
    }

    fn concrete_typ(&mut self, typ: TypId) -> TypId {
        let typ = self.closure_value_typ(typ);
        if self.subst.is_empty() {
            typ
        } else {
            self.tcx.types.substitute(typ, &self.subst)
        }
    }

    fn closure_fn_typ(&mut self, typ: TypId) -> TypId {
        let Typ::Closure(f) = self.tcx.types.shallow_resolve(typ).clone() else {
            return typ;
        };
        let mut params = f.sig.params;
        let fields = f
            .captures
            .iter()
            .map(|(_, t)| {
                let t = self.closure_value_typ(*t);
                self.tcx.types.reference(t)
            })
            .collect();
        let env = self.tcx.types.tuple(fields);
        let env = self.tcx.types.reference(env);
        params = [env]
            .into_iter()
            .chain(params.iter().map(|t| self.closure_value_typ(*t)))
            .collect();
        let ret = self.closure_value_typ(f.sig.ret);
        let fn_typ = self.tcx.types.function([].into(), params, ret);
        self.concrete_typ(fn_typ)
    }

    fn closure_value_typ(&mut self, typ: TypId) -> TypId {
        let Typ::Closure(..) = self.tcx.types.shallow_resolve(typ) else {
            return typ;
        };
        let fn_typ = self.closure_fn_typ(typ);
        let env_typ = match self.tcx.types.shallow_resolve(fn_typ) {
            Typ::Fn(f) => f.params[0],
            _ => unreachable!(),
        };
        let tuple_typ = self.tcx.types.tuple([fn_typ, env_typ].into());
        self.concrete_typ(tuple_typ)
    }

    fn lower_binop(
        &mut self,
        dest: PlaceId,
        op: BinaryOp,
        typ: TypId,
        lhs: Operand,
        rhs: Operand,
        span: Span,
    ) {
        match self.tcx.types.shallow_resolve(typ).clone() {
            Typ::I64 => {
                if op == BinaryOp::Div {
                    self.assert_ne(rhs, Constant::I64(0), self.tcx.types.i64, span)
                }
                self.store_value(dest, RValue::Binary { op, typ, lhs, rhs }, span);
            }
            Typ::U64 => {
                if op == BinaryOp::Div {
                    self.assert_ne(rhs, Constant::U64(0), self.tcx.types.u64, span)
                }
                self.store_value(dest, RValue::Binary { op, typ, lhs, rhs }, span);
            }
            Typ::Unit | Typ::Never | Typ::Closure(..) => {
                self.store_constant(dest, Constant::Bool(op == BinaryOp::Equal), span)
            }
            Typ::F64 | Typ::Bool => {
                self.store_value(dest, RValue::Binary { op, typ, lhs, rhs }, span)
            }
            Typ::Ref(t) => {
                let lhs = self.places.deref(lhs.into_place());
                let rhs = self.places.deref(rhs.into_place());
                self.lower_binop(dest, op, t, Operand::Place(lhs), Operand::Place(rhs), span);
            }
            Typ::Array(t, len) => {
                self.lower_binop_array(
                    dest,
                    op,
                    lhs,
                    rhs,
                    t,
                    Operand::Constant(Constant::U64(len as u64)),
                    span,
                );
            }
            Typ::DynArray(t) => {
                self.lower_binop_dyn_array(dest, op, lhs, rhs, t, span);
            }
            Typ::Tuple(ref fields) => {
                self.lower_binop_struct(dest, op, lhs, rhs, fields.iter().copied(), span);
            }
            Typ::NamedTuple(ref t) => {
                self.lower_binop_struct(dest, op, lhs, rhs, t.fields.iter().copied(), span);
            }
            Typ::NamedStruct(ref t) => {
                self.lower_binop_struct(dest, op, lhs, rhs, t.fields.values().copied(), span);
            }
            Typ::String => {
                self.store_value(dest, RValue::StrEq { lhs, rhs }, span);
                if op == BinaryOp::NotEqual {
                    self.store_value(dest, RValue::Not(Operand::Place(dest)), span);
                }
            }
            Typ::Fn(..) => {
                self.store_value(dest, RValue::PtrEq { lhs, rhs }, span);
                if op == BinaryOp::NotEqual {
                    self.store_value(dest, RValue::Not(Operand::Place(dest)), span);
                }
            }
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn lower_binop_dyn_array(
        &mut self,
        dest: PlaceId,
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
        typ: TypId,
        span: Span,
    ) {
        let lhs = lhs.into_place();
        let rhs = rhs.into_place();
        let lhs_len = Operand::Place(self.places.field(lhs, 1));
        let rhs_len = Operand::Place(self.places.field(rhs, 1));
        let check = self.new_reg(self.tcx.types.bool, None);
        self.store_value(
            dest,
            RValue::Binary {
                op,
                typ: self.tcx.types.u64,
                lhs: lhs_len,
                rhs: rhs_len,
            },
            span,
        );
        let next_block = self.create_block("array_len_cmp_next");
        let true_block = self.create_block("array_len_cmp_true");
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(check),
            then_block: true_block,
            else_block: next_block,
        });
        self.current_block = true_block;
        let lhs_p = self.places.field(lhs, 0);
        let rhs_p = self.places.field(lhs, 0);
        let lhs_ptr = Operand::Place(self.places.deref(lhs_p));
        let rhs_ptr = Operand::Place(self.places.deref(rhs_p));
        self.lower_binop_array(dest, op, lhs_ptr, rhs_ptr, typ, lhs_len, span);
        self.set_terminator(Terminator::Jump { target: next_block });
        self.current_block = next_block;
    }

    fn lower_binop_array(
        &mut self,
        dest: PlaceId,
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
        element: TypId,
        len: Operand,
        span: Span,
    ) {
        let lhs = lhs.into_place();
        let rhs = rhs.into_place();
        self.store_value(
            dest,
            RValue::Use(Operand::Constant(Constant::Bool(op == BinaryOp::Equal))),
            span,
        );
        let i = self.new_reg(self.tcx.types.u64, None);
        let check = self.new_reg(self.tcx.types.bool, None);
        self.store_constant(i, Constant::U64(0), span);
        self.store_value(
            check,
            RValue::Binary {
                op: BinaryOp::Less,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: len,
            },
            span,
        );

        let loop_block = self.create_block("array_eq_body");
        let next_block = self.create_block("array_eq_next");
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(check),
            then_block: loop_block,
            else_block: next_block,
        });

        self.current_block = loop_block;
        let lhs = Operand::Place(self.places.index(lhs, Operand::Place(i)));
        let rhs = Operand::Place(self.places.index(rhs, Operand::Place(i)));
        self.lower_binop(dest, op, element, lhs, rhs, span);
        let incr_block = self.create_block("array_eq_incr");
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(dest),
            then_block: incr_block,
            else_block: next_block,
        });
        self.current_block = incr_block;
        self.store_value(
            i,
            RValue::Binary {
                op: BinaryOp::Add,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: Operand::Constant(Constant::U64(1)),
            },
            span,
        );
        self.store_value(
            check,
            RValue::Binary {
                op: BinaryOp::Less,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: len,
            },
            span,
        );
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(check),
            then_block: loop_block,
            else_block: next_block,
        });
        self.current_block = next_block;
    }

    fn lower_array_repeat(&mut self, dest: PlaceId, expr: Operand, len: Operand, span: Span) {
        let i = self.new_reg(self.tcx.types.u64, None);
        let check = self.new_reg(self.tcx.types.bool, None);
        self.store_constant(i, Constant::U64(0), span);
        self.store_value(
            check,
            RValue::Binary {
                op: BinaryOp::Less,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: len,
            },
            span,
        );

        let loop_block = self.create_block("array_repeat_body");
        let next_block = self.create_block("array_repeat_next");
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(check),
            then_block: loop_block,
            else_block: next_block,
        });

        self.current_block = loop_block;
        let slot = self.places.index(dest, Operand::Place(i));
        self.store_value(slot, RValue::Use(expr), span);
        self.store_value(
            i,
            RValue::Binary {
                op: BinaryOp::Add,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: Operand::Constant(Constant::U64(1)),
            },
            span,
        );

        self.store_value(
            check,
            RValue::Binary {
                op: BinaryOp::Less,
                typ: self.tcx.types.u64,
                lhs: Operand::Place(i),
                rhs: len,
            },
            span,
        );
        self.set_terminator(Terminator::Branch {
            cond: Operand::Place(check),
            then_block: loop_block,
            else_block: next_block,
        });
        self.current_block = next_block;
    }

    fn lower_binop_struct(
        &mut self,
        dest: PlaceId,
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
        fields: impl Iterator<Item = TypId>,
        span: Span,
    ) {
        let lhs = lhs.into_place();
        let rhs = rhs.into_place();
        self.store_value(
            dest,
            RValue::Use(Operand::Constant(Constant::Bool(op == BinaryOp::Equal))),
            span,
        );
        let next_block = self.create_block("struct_eq_next");
        for (i, typ) in fields.enumerate() {
            let lhs = Operand::Place(self.places.field(lhs, i as u16));
            let rhs = Operand::Place(self.places.field(rhs, i as u16));
            self.lower_binop(dest, op, typ, lhs, rhs, span);
            let then_block = self.create_block("struct_eq_body");
            self.set_terminator(Terminator::Branch {
                cond: Operand::Place(dest),
                then_block,
                else_block: next_block,
            });
            self.current_block = then_block;
        }
        self.set_terminator(Terminator::Jump { target: next_block });
        self.current_block = next_block;
    }
}

pub type BasicBlockId = Id<BasicBlock>;
pub type PlaceId = Id<Place>;
pub type FunctionId = u32;

#[derive(PartialEq, Eq, Hash)]
struct InstanceKey {
    symbol: SymbolId,
    type_params: Vec<TypId>,
}

struct FnRegistry {
    map: FxHashMap<InstanceKey, FunctionId>,
    vec: Vec<(SymbolId, FxHashMap<TypId, TypId>)>,
}

impl FnRegistry {
    fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            vec: Vec::new(),
        }
    }

    fn create_mono_id(
        &mut self,
        symbol: SymbolId,
        declared_typ: TypId,
        actual_typ: TypId,
        tcx: &mut TyCtxt,
    ) -> FunctionId {
        if cfg!(feature = "trace") {
            let declared = tcx.types.debug(declared_typ);
            let actual = tcx.types.debug(actual_typ);
            println!("Computing the substitution map");
            println!("Declared: {declared}");
            println!("Actual: {actual}");
        }
        let mut subst = FxHashMap::default();
        let type_params = if let Some(type_params) = tcx.types.get_type_params(declared_typ) {
            for &typ in type_params.iter() {
                if let Typ::TypeParam(..) = tcx.types.shallow_resolve(typ) {
                    subst.insert(typ, tcx.types.fresh_var());
                }
            }
            if !subst.is_empty() {
                let subst_typ = tcx.types.substitute(declared_typ, &subst);
                tcx.types.unify(subst_typ, actual_typ);
            }
            type_params
                .iter()
                .map(|t| tcx.types.resolve(*subst.get(t).unwrap_or(t)))
                .collect()
        } else {
            Vec::new()
        };
        let key = InstanceKey {
            symbol,
            type_params,
        };
        if let Some(id) = self.map.get(&key) {
            return *id;
        }
        let id = self.vec.len() as FunctionId;
        self.vec.push((symbol, subst));
        self.map.insert(key, id);
        id
    }

    fn create_closure(&mut self, tcx: &mut TyCtxt, interner: &mut StrInterner) -> FunctionId {
        let id = self.vec.len() as FunctionId;
        let name = format!("closure_{id}");
        let symbol = tcx.bcx.symbols.alloc(Symbol {
            name: interner.intern(&name),
            kind: SymbolKind::Closure,
            declaration: ast::StmtId::MAX,
        });
        self.vec.push((symbol, Default::default()));
        let key = InstanceKey {
            symbol,
            type_params: Vec::new(),
        };
        self.map.insert(key, id);
        id
    }
}

pub struct Ir {
    pub main: BasicBlockId,
    pub functions: FxHashMap<FunctionId, FunctionDef>,
    pub basic_blocks: Arena<BasicBlock>,
    pub place_map: FxHashMap<BasicBlockId, Arena<Place>>,
}

#[derive(Debug, Clone, Copy)]
pub struct FunctionDef {
    pub name: StrId,
    pub typ: TypId,
    pub entry: BasicBlockId,
}

pub struct BasicBlock {
    pub name: &'static str,
    pub statements: Vec<Statement>,
    pub terminator: Terminator,
}

#[derive(Debug, Clone, Copy)]
pub enum Place {
    Reg { typ: TypId, param: Option<u32> },
    Field(PlaceId, u16),
    Index(PlaceId, Operand),
    Deref(PlaceId),
}

impl Arena<Place> {
    pub fn reg(&mut self, typ: TypId, param: Option<u32>) -> PlaceId {
        self.alloc(Place::Reg { typ, param })
    }

    pub fn field(&mut self, p: PlaceId, index: u16) -> PlaceId {
        self.alloc(Place::Field(p, index))
    }

    pub fn index(&mut self, p: PlaceId, index: Operand) -> PlaceId {
        self.alloc(Place::Index(p, index))
    }

    pub fn deref(&mut self, p: PlaceId) -> PlaceId {
        self.alloc(Place::Deref(p))
    }

    pub fn typ(&self, p: PlaceId, tcx: &mut TyCtxt) -> TypId {
        match self[p] {
            Place::Reg { typ, .. } => typ,
            Place::Field(p, index) => {
                let base = self.typ(p, tcx);
                let index = index as usize;
                match tcx.types.shallow_resolve(base).clone() {
                    Typ::NamedStruct(t) => *t.fields.get_index(index).unwrap().1,
                    Typ::NamedTuple(t) => t.fields[index],
                    Typ::Tuple(fields) => fields[index],
                    Typ::DynArray(t) => match index {
                        0 => tcx.types.reference(t),
                        1 => tcx.types.u64,
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                }
            }
            Place::Index(p, ..) => {
                let base = self.typ(p, tcx);
                match tcx.types.shallow_resolve(base) {
                    Typ::Array(elem, ..) | Typ::Ref(elem) => *elem,
                    t => unreachable!("{t:?}"),
                }
            }
            Place::Deref(p) => {
                let base = self.typ(p, tcx);
                match tcx.types.shallow_resolve(base) {
                    Typ::Ref(inner) => *inner,
                    t => unreachable!("{t:?}"),
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum Statement {
    Assign {
        place: PlaceId,
        value: RValue,
        span: Span,
    },
    Print(Operand, TypId),
    Panic,
    Unbox {
        ptr: Operand,
        len: Operand,
        typ: TypId,
    },
}

#[derive(Debug)]
pub enum Terminator {
    Jump {
        target: BasicBlockId,
    },
    Branch {
        cond: Operand,
        then_block: BasicBlockId,
        else_block: BasicBlockId,
    },
    Return(Option<Operand>),
    Diverging,
}

#[derive(Debug)]
pub enum RValue {
    Use(Operand),
    Binary {
        op: BinaryOp,
        typ: TypId,
        lhs: Operand,
        rhs: Operand,
    },
    PtrEq {
        lhs: Operand,
        rhs: Operand,
    },
    StrEq {
        lhs: Operand,
        rhs: Operand,
    },
    Not(Operand),
    F64Neg(Operand),
    I64Neg(Operand),
    String(StrId),
    Ref(PlaceId),
    HeapAlloc(TypId),
    HeapAllocArray {
        element: TypId,
        len: Operand,
    },
    Call {
        callee: Operand,
        callee_typ: TypId,
        args: Vec<Operand>,
    },
    CallDirect {
        function: FunctionId,
        args: Vec<Operand>,
    },
}

impl RValue {
    fn use_place(p: PlaceId) -> Self {
        Self::Use(Operand::Place(p))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Constant {
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Function(FunctionId),
}

impl PartialEq for Constant {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(l), Self::Bool(r)) => l == r,
            (Self::I64(l), Self::I64(r)) => l == r,
            (Self::U64(l), Self::U64(r)) => l == r,
            (Self::F64(l), Self::F64(r)) => l.to_bits() == r.to_bits(),
            (Self::Function(l), Self::Function(r)) => l == r,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Operand {
    Constant(Constant),
    Place(PlaceId),
}

impl Operand {
    fn into_place(self) -> PlaceId {
        match self {
            Operand::Place(p) => p,
            Operand::Constant(_) => unreachable!(),
        }
    }
}

impl Ir {
    pub fn for_each_successor(&self, entry: BasicBlockId, mut f: impl FnMut(BasicBlockId)) {
        match self.basic_blocks[entry].terminator {
            Terminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                f(then_block);
                f(else_block);
            }
            Terminator::Jump { target } => f(target),
            Terminator::Return(..) | Terminator::Diverging => {}
        }
    }

    pub fn reachable_reverse_postorder(&self, entry: BasicBlockId) -> Vec<BasicBlockId> {
        let mut blocks = self.reachable_postorder(entry);
        blocks.reverse();
        blocks
    }

    pub fn reachable_postorder(&self, entry: BasicBlockId) -> Vec<BasicBlockId> {
        fn dfs(
            ir: &Ir,
            block: BasicBlockId,
            seen: &mut FxHashSet<BasicBlockId>,
            list: &mut Vec<BasicBlockId>,
        ) {
            if !seen.insert(block) {
                return;
            }
            ir.for_each_successor(block, |block| dfs(ir, block, seen, list));
            list.push(block);
        }

        let mut list = Vec::new();
        let mut seen = FxHashSet::default();
        dfs(self, entry, &mut seen, &mut list);
        list
    }
}
