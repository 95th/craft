use std::collections::VecDeque;

use bitvec::vec::BitVec;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    arena::{Arena, Id},
    ast,
    bind::{SymbolId, SymbolKind},
    capture::{CaptureInfo, ClosureCapture},
    interner::StrId,
    typechecker::TyCtxt,
    types::{
        Typ, TypId,
        layout::{Layout, LayoutId, Layouts},
    },
};

#[derive(Clone, Copy)]
struct LoopContext {
    continue_target: BasicBlockId,
    break_target: BasicBlockId,
}

pub struct Lowering<'a> {
    ast: &'a ast::AstNodes,
    tcx: &'a mut TyCtxt,
    basic_blocks: Arena<BasicBlock>,
    reg_map: Vec<Reg>,
    current_block: BasicBlockId,
    function_worklist: VecDeque<FunctionId>,
    closure_worklist: VecDeque<(ast::ExprId, ClosureId)>,
    loop_contexts: Vec<LoopContext>,
    symbol_registers: FxHashMap<SymbolId, RegId>,
    return_reg: RegId,
    reg_maps: FxHashMap<BasicBlockId, Vec<Reg>>,
    fn_registry: FnRegistry,
    subst: FxHashMap<TypId, TypId>,
    captures: CaptureInfo,
    next_closure_id: ClosureId,
    layouts: Layouts,
}

impl<'a> Lowering<'a> {
    pub fn new(ast: &'a ast::AstNodes, tcx: &'a mut TyCtxt) -> Self {
        Self {
            ast,
            tcx,
            basic_blocks: Arena::new(),
            reg_map: Vec::new(),
            current_block: BasicBlockId::MAX,
            function_worklist: VecDeque::new(),
            closure_worklist: VecDeque::new(),
            loop_contexts: Vec::new(),
            symbol_registers: FxHashMap::default(),
            return_reg: RegId::MAX,
            reg_maps: FxHashMap::default(),
            fn_registry: FnRegistry::new(),
            subst: FxHashMap::default(),
            captures: CaptureInfo::default(),
            next_closure_id: 0,
            layouts: Layouts::new(),
        }
    }

    pub fn lower(mut self, stmts: &[ast::StmtId]) -> Ir {
        self.captures = ClosureCapture::new(self.ast, self.tcx).collect(stmts);

        let mut closures = FxHashMap::default();
        let main = self.create_block();
        self.current_block = main;
        for &stmt in stmts {
            self.lower_stmt(stmt);
        }
        self.reg_maps
            .insert(main, std::mem::take(&mut self.reg_map));
        self.lower_closures(&mut closures);

        let mut functions = FxHashMap::default();
        while let Some(function_id) = self.function_worklist.pop_front() {
            if functions.contains_key(&function_id) {
                continue;
            }
            let (symbol, subst) = self.fn_registry.vec[function_id as usize].clone();
            let function = self.tcx.bcx.symbols[symbol].declaration;
            let entry = self.create_block();
            functions.insert(function_id, entry);
            self.current_block = entry;
            self.subst = subst;
            self.lower_function(function);
            self.reg_maps
                .insert(entry, std::mem::take(&mut self.reg_map));
            self.lower_closures(&mut closures);
        }

        Ir {
            main,
            functions,
            closures,
            basic_blocks: self.basic_blocks,
            reg_maps: self.reg_maps,
            layouts: self.layouts.into_inner(),
        }
    }

    fn lower_function(&mut self, function: ast::StmtId) {
        let symbol = self.ast.stmts.value_binding(function);
        let typ = self.tcx.symbol_types[&symbol];
        let Typ::Fn(typ) = self.resolve_typ(typ) else {
            unreachable!()
        };
        self.return_reg = self.new_reg_for_typ(typ.ret);
        match &self.ast.stmts[function] {
            ast::Stmt::Fn(f) => {
                for &p in f.params.iter() {
                    self.lower_stmt(p);
                }
                self.lower_expr_into(self.return_reg, f.body);
            }
            ast::Stmt::TupleStruct(..) => {
                let symbol = self.ast.stmts.type_binding(function);
                let typ = self.tcx.symbol_types[&symbol];
                let Typ::NamedTuple(t) = self.tcx.types.shallow_resolve(typ).clone() else {
                    unreachable!()
                };
                let mut fields = Vec::with_capacity(t.fields.len());
                let mut ref_map = BitVec::with_capacity(t.fields.len());
                for &typ in t.fields.iter() {
                    let reg = self.new_reg_for_typ(typ);
                    self.push_stmt(Statement::Param { reg });
                    fields.push(reg);
                    ref_map.push(self.is_ref_typ(typ));
                }
                self.push_stmt(Statement::Assign {
                    reg: self.return_reg,
                    value: RValue::Struct { fields, ref_map },
                });
            }
            _ => unreachable!(),
        }
    }

    fn lower_closures(&mut self, closures: &mut FxHashMap<ClosureId, BasicBlockId>) {
        while let Some((closure_expr, closure_id)) = self.closure_worklist.pop_front() {
            let entry = self.create_block();
            closures.insert(closure_id, entry);
            self.current_block = entry;
            self.lower_closure(closure_expr);
            self.reg_maps
                .insert(entry, std::mem::take(&mut self.reg_map));
        }
    }

    fn lower_closure(&mut self, closure: ast::ExprId) {
        let typ = self.tcx.expr_types[&closure];
        let Typ::Fn(typ) = self.resolve_typ(typ) else {
            unreachable!()
        };
        self.return_reg = self.new_reg_for_typ(typ.ret);
        let ast::Expr::Closure(ref c) = self.ast.exprs[closure] else {
            unreachable!();
        };
        for param in c.params.iter() {
            self.lower_stmt(*param);
        }
        if let Some(captures) = self.captures.closures.get(&closure).cloned() {
            for symbol in captures {
                let layout = self.layouts.layout(self.tcx.types.u64, &mut self.tcx.types);
                let reg = self.new_reg(true, layout);
                self.push_stmt(Statement::Param { reg });
                self.symbol_registers.insert(symbol, reg);
            }
        }
        self.lower_expr_into(self.return_reg, c.body);
    }

    fn lower_stmt(&mut self, stmt: ast::StmtId) {
        match self.ast.stmts[stmt] {
            ast::Stmt::Let { init, .. } => {
                let (mut reg, symbol) = self.new_reg_for_decl(stmt);
                self.lower_expr_into(reg, init);
                if self.is_captured(symbol) {
                    reg = self.lower_into_cell(reg, symbol);
                }
                self.symbol_registers.insert(symbol, reg);
            }
            ast::Stmt::Expr { expr, .. } => {
                self.lower_expr(expr);
            }
            ast::Stmt::Param { .. } => {
                let (mut reg, symbol) = self.new_reg_for_decl(stmt);
                self.push_stmt(Statement::Param { reg });
                if self.is_captured(symbol) {
                    reg = self.lower_into_cell(reg, symbol);
                }
                self.symbol_registers.insert(symbol, reg);
            }
            _ => {}
        }
    }

    fn lower_into_cell(&mut self, reg: RegId, symbol: SymbolId) -> RegId {
        let typ = self.concrete_typ(self.tcx.symbol_types[&symbol]);
        let layout = self.layouts.layout(typ, &mut self.tcx.types);
        let cell_reg = self.new_reg(true, layout);
        let is_ref = self.is_ref_typ(typ);
        self.push_stmt(Statement::Assign {
            reg: cell_reg,
            value: RValue::Struct {
                fields: vec![reg],
                ref_map: BitVec::repeat(is_ref, 1),
            },
        });
        cell_reg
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
            _ => {
                let dest = self.new_reg_for_expr(expr);
                self.lower_expr_into(dest, expr);
                Operand::Reg(dest)
            }
        }
    }

    fn lower_expr_into(&mut self, dest: RegId, expr: ast::ExprId) {
        crate::stack_safe(|| self.unsafe_lower_expr_into(dest, expr));
    }

    fn unsafe_lower_expr_into(&mut self, dest: RegId, expr: ast::ExprId) {
        let typ = self.tcx.expr_types[&expr];
        match self.ast.exprs[expr] {
            ast::Expr::Bool(x) => {
                self.store_constant(dest, Constant::Bool(x));
            }
            ast::Expr::Number(x) => {
                self.store_constant(dest, Constant::F64(x));
            }
            ast::Expr::Int(x) => {
                let constant = if self.resolve_typ(typ) == Typ::U64 {
                    Constant::U64(x as u64)
                } else {
                    Constant::I64(x as i64)
                };
                self.store_constant(dest, constant);
            }
            ast::Expr::String(s) => {
                self.store_value(dest, RValue::String(s));
            }
            ast::Expr::Or { lhs, rhs } => {
                self.lower_expr_into(dest, lhs);

                let merge_block = self.create_block();
                let false_block = self.create_block();
                self.set_terminator(Terminator::Branch {
                    cond: Operand::Reg(dest),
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
                let merge_block = self.create_block();
                let true_block = self.create_block();
                self.set_terminator(Terminator::Branch {
                    cond: Operand::Reg(dest),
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
                let lhs_typ = self.concrete_typ(self.tcx.expr_types[&lhs]);
                let op = BinaryOp::from_ast(op, self.resolve_typ(lhs_typ));
                let lhs = self.lower_expr(lhs);
                let rhs = self.lower_expr(rhs);

                let layout = self.layouts.layout(lhs_typ, &mut self.tcx.types);
                if self.layouts.is_zst(layout) {
                    let constant = match op {
                        BinaryOp::Equal => Constant::Bool(true),
                        BinaryOp::NotEqual => Constant::Bool(false),
                        _ => unreachable!(),
                    };
                    self.store_constant(dest, constant);
                } else {
                    self.store_value(dest, RValue::Binary { op, lhs, rhs });
                }
            }
            ast::Expr::BinaryAssign { lhs, op, rhs } => {
                let lhs_typ = self.tcx.expr_types[&lhs];
                let op = BinaryOp::from_ast_assign(op, self.resolve_typ(lhs_typ));
                let place = self.lower_place(lhs);
                let rhs = self.lower_expr(rhs);
                match place {
                    Place::Reg(lhs) => {
                        self.store_value(
                            lhs,
                            RValue::Binary {
                                op,
                                lhs: Operand::Reg(lhs),
                                rhs,
                            },
                        );
                    }
                    Place::Field(obj, index) => {
                        let tmp = self.new_reg_for_typ(lhs_typ);
                        self.push_stmt(Statement::Assign {
                            reg: tmp,
                            value: RValue::Field { base: obj, index },
                        });
                        self.push_stmt(Statement::Assign {
                            reg: tmp,
                            value: RValue::Binary {
                                op,
                                lhs: Operand::Reg(tmp),
                                rhs,
                            },
                        });
                        self.push_stmt(Statement::SetField {
                            base: obj,
                            index,
                            value: Operand::Reg(tmp),
                        });
                    }
                    Place::Index(array, index) => {
                        let tmp = self.new_reg_for_typ(lhs_typ);
                        self.push_stmt(Statement::Assign {
                            reg: tmp,
                            value: RValue::Index { base: array, index },
                        });
                        self.push_stmt(Statement::Assign {
                            reg: tmp,
                            value: RValue::Binary {
                                op,
                                lhs: Operand::Reg(tmp),
                                rhs,
                            },
                        });
                        self.push_stmt(Statement::SetIndex {
                            base: array,
                            index,
                            value: Operand::Reg(tmp),
                        });
                    }
                }
            }
            ast::Expr::Not(e) => {
                let reg = self.lower_expr(e);
                self.store_value(dest, RValue::Not(reg))
            }
            ast::Expr::Negate(e) => {
                let reg = self.lower_expr(e);
                let value = match self.resolve_typ(typ) {
                    Typ::F64 => RValue::F64Neg(reg),
                    Typ::I64 => RValue::I64Neg(reg),
                    _ => unreachable!(),
                };
                self.store_value(dest, value);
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
                    let arg = self.lower_expr(args[0]);
                    self.push_stmt(Statement::Assert(arg));
                    return;
                }

                if symbol != SymbolId::MAX
                    && let decl = self.tcx.bcx.symbols[symbol].declaration
                    && let ast::Stmt::TupleStruct(_) = &self.ast.stmts[decl]
                {
                    self.lower_struct_into(dest, args);
                } else {
                    let callee = self.lower_expr(callee);
                    let return_reg = self.new_reg_for_expr(expr);
                    let regs: Vec<_> = args.iter().map(|arg| self.new_reg_for_expr(*arg)).collect();
                    for i in 0..args.len() {
                        self.lower_expr_into(regs[i], args[i]);
                    }
                    self.push_stmt(Statement::Call {
                        callee,
                        return_reg,
                        args: regs,
                    });
                    self.store_value(dest, RValue::Use(Operand::Reg(return_reg)))
                }
            }
            ast::Expr::Array(ref values) => {
                let Typ::Array(el_typ) = self.resolve_typ(typ) else {
                    unreachable!()
                };
                let regs: Vec<_> = values
                    .iter()
                    .map(|arg| self.new_reg_for_expr(*arg))
                    .collect();
                for i in 0..values.len() {
                    self.lower_expr_into(regs[i], values[i]);
                }
                let is_ref = self.is_ref_typ(el_typ);
                self.store_value(
                    dest,
                    RValue::Array {
                        elements: regs,
                        is_ref,
                    },
                )
            }
            ast::Expr::Tuple(ref fields) => {
                self.lower_struct_into(dest, fields);
            }
            ast::Expr::ArrayRepeat { expr, count } => {
                let value = self.lower_expr(expr);
                let count = self.lower_expr(count);
                let is_ref = self.has_ref_typ(expr);
                self.store_value(
                    dest,
                    RValue::ArrayRepeat {
                        value,
                        count,
                        is_ref,
                    },
                )
            }
            ast::Expr::Struct(ref s) => {
                let symbol = self.ast.exprs.value_binding(expr);
                let struct_typ = self.tcx.symbol_types[&symbol];
                let Typ::NamedStruct(t) = self.tcx.types.shallow_resolve(struct_typ).clone() else {
                    unreachable!();
                };
                let regs: Vec<_> = t
                    .fields
                    .keys()
                    .map(|name| self.new_reg_for_expr(s.fields[name]))
                    .collect();
                let mut ref_map = BitVec::with_capacity(t.fields.len());
                for (i, name) in t.fields.keys().enumerate() {
                    let field = s.fields[name];
                    self.lower_expr_into(regs[i], field);
                    ref_map.push(self.has_ref_typ(field));
                }
                self.store_value(
                    dest,
                    RValue::Struct {
                        fields: regs,
                        ref_map,
                    },
                )
            }
            ast::Expr::StructField { obj, name } => {
                let obj_typ = self.tcx.expr_types[&obj];
                let reg = self.lower_expr(obj);
                match self.resolve_typ(obj_typ) {
                    Typ::NamedStruct(t) => {
                        let index = t.fields.get_index_of(&name).unwrap();
                        self.store_value(
                            dest,
                            RValue::Field {
                                base: reg,
                                index: index as u16,
                            },
                        );
                    }
                    Typ::Array(..) => {
                        self.store_value(dest, RValue::ArrayLength { array: reg });
                    }
                    _ => unreachable!(),
                }
            }
            ast::Expr::TupleField { obj, index } => {
                let reg = self.lower_expr(obj);
                self.store_value(dest, RValue::Field { base: reg, index });
            }
            ast::Expr::ArrayIndex { array, index } => {
                let array = self.lower_expr(array);
                let index = self.lower_expr(index);
                self.store_value(dest, RValue::Index { base: array, index });
            }
            ast::Expr::Block { ref stmts, expr } => {
                for &stmt in stmts {
                    self.lower_stmt(stmt);
                }
                if let Some(expr) = expr {
                    self.lower_expr_into(dest, expr)
                }
            }
            ast::Expr::Variable { .. } => {
                let operand = self.lower_variable(expr, typ);
                self.store_value(dest, RValue::Use(operand));
            }
            ast::Expr::If {
                cond,
                then_clause,
                else_clause,
            } => {
                let cond = self.lower_expr(cond);

                let then_block = self.create_block();
                let else_block = else_clause.map(|_| self.create_block());
                let merge_block = self.create_block();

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
                let place = self.lower_place(lhs);
                let lhs_typ = self.concrete_typ(self.tcx.expr_types[&lhs]);
                let layout = self.layouts.layout(lhs_typ, &mut self.tcx.types);
                match place {
                    Place::Reg(reg) => self.lower_expr_into(reg, rhs),
                    Place::Field(obj, index) => {
                        let value = self.lower_expr(rhs);
                        if self.layouts.is_zst(layout) {
                            return;
                        }
                        self.push_stmt(Statement::SetField {
                            base: obj,
                            index,
                            value,
                        });
                    }
                    Place::Index(array, index) => {
                        let value = self.lower_expr(rhs);
                        if self.layouts.is_zst(layout) {
                            return;
                        }
                        self.push_stmt(Statement::SetIndex {
                            base: array,
                            index,
                            value,
                        });
                    }
                }
            }
            ast::Expr::While { cond, body } => {
                let body_block = self.create_block();
                let cond_block = self.create_block();
                let merge_block = self.create_block();

                let cond_reg = self.lower_expr(cond);
                self.set_terminator(Terminator::Branch {
                    cond: cond_reg,
                    then_block: body_block,
                    else_block: merge_block,
                });

                self.current_block = body_block;
                self.enter_loop(cond_block, merge_block);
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

                let body_block = self.create_block();
                let incr_block = self.create_block();
                let merge_block = self.create_block();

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
                self.enter_loop(incr_block, merge_block);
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
            ast::Expr::Break => {
                let context = *self.loop_contexts.last().unwrap();
                self.set_terminator(Terminator::Jump {
                    target: context.break_target,
                });
                self.current_block = self.create_block();
            }
            ast::Expr::Continue => {
                let context = *self.loop_contexts.last().unwrap();
                self.set_terminator(Terminator::Jump {
                    target: context.continue_target,
                });

                self.current_block = self.create_block();
            }
            ast::Expr::Return(expr) => {
                if let Some(expr) = expr {
                    self.lower_expr_into(self.return_reg, expr);
                }
                self.set_terminator(Terminator::Return);
                self.current_block = self.create_block();
            }
            ast::Expr::Unit => {}
            ast::Expr::Closure(..) => {
                let closure_id = self.next_closure_id;
                self.next_closure_id += 1;
                self.closure_worklist.push_back((expr, closure_id));

                let Some(captures) = self.captures.closures.get(&expr).cloned() else {
                    self.store_constant(dest, Constant::Closure(closure_id));
                    return;
                };

                let layout = self.layouts.layout(self.tcx.types.u64, &mut self.tcx.types);
                let closure = self.new_reg(false, layout);
                let captures = captures
                    .into_iter()
                    .map(|symbol| {
                        let capture_reg = self.symbol_registers[&symbol];
                        let layout = self.layouts.layout(self.tcx.types.u64, &mut self.tcx.types);
                        let reg = self.new_reg(true, layout);
                        self.push_stmt(Statement::Assign {
                            reg,
                            value: RValue::Use(Operand::Reg(capture_reg)),
                        });
                        reg
                    })
                    .collect();
                self.push_stmt(Statement::Assign {
                    reg: dest,
                    value: RValue::Closure {
                        closure_id,
                        closure,
                        captures,
                    },
                });
            }
            ast::Expr::Error => unreachable!(),
        }
    }

    fn lower_variable(&mut self, expr: ast::ExprId, typ: TypId) -> Operand {
        let symbol_id = self.ast.exprs.value_binding(expr);
        let symbol = &self.tcx.bcx.symbols[symbol_id];
        match symbol.kind {
            SymbolKind::Let | SymbolKind::Param => {
                let reg = self.symbol_registers[&symbol_id];
                if self.is_captured(symbol_id) {
                    let dest = self.new_reg_for_typ(typ);
                    self.store_value(
                        dest,
                        RValue::Field {
                            base: Operand::Reg(reg),
                            index: 0,
                        },
                    );
                    Operand::Reg(dest)
                } else {
                    Operand::Reg(reg)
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

    fn lower_place(&mut self, expr: ast::ExprId) -> Place {
        match self.ast.exprs[expr] {
            ast::Expr::Variable { .. } => {
                let symbol = self.ast.exprs.value_binding(expr);
                let reg = self.symbol_registers[&symbol];
                if self.is_captured(symbol) {
                    Place::Field(Operand::Reg(reg), 0)
                } else {
                    Place::Reg(reg)
                }
            }
            ast::Expr::TupleField { obj, index } => {
                let obj = self.lower_expr(obj);
                Place::Field(obj, index)
            }
            ast::Expr::StructField { obj, name } => {
                let typ = self.tcx.expr_types[&obj];
                let Typ::NamedStruct(t) = self.tcx.types.shallow_resolve(typ) else {
                    unreachable!();
                };
                let index = t.fields.get_index_of(&name).unwrap() as u16;
                let obj = self.lower_expr(obj);
                Place::Field(obj, index)
            }
            ast::Expr::ArrayIndex { array, index } => {
                let array = self.lower_expr(array);
                let index = self.lower_expr(index);
                Place::Index(array, index)
            }
            _ => unreachable!(),
        }
    }

    fn lower_struct_into(&mut self, dest: RegId, fields: &[ast::ExprId]) {
        let regs: Vec<_> = fields
            .iter()
            .map(|arg| self.new_reg_for_expr(*arg))
            .collect();
        let mut ref_map = BitVec::with_capacity(fields.len());
        for i in 0..fields.len() {
            self.lower_expr_into(regs[i], fields[i]);
            ref_map.push(self.has_ref_typ(fields[i]));
        }
        self.store_value(
            dest,
            RValue::Struct {
                fields: regs,
                ref_map,
            },
        )
    }

    fn is_captured(&self, symbol: SymbolId) -> bool {
        self.captures.all.contains(&symbol)
    }

    fn has_ref_typ(&mut self, expr: ast::ExprId) -> bool {
        self.is_ref_typ(self.tcx.expr_types[&expr])
    }

    fn is_ref_typ(&mut self, typ: TypId) -> bool {
        match self.resolve_typ(typ) {
            Typ::Unit
            | Typ::Bool
            | Typ::F64
            | Typ::I64
            | Typ::U64
            | Typ::Fn(..)
            | Typ::Never
            | Typ::NamedStruct(..)
            | Typ::NamedTuple(..)
            | Typ::Tuple(..) => false,
            Typ::String | Typ::Array(..) => true,
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn store_constant(&mut self, dest: RegId, constant: Constant) {
        self.store_value(dest, RValue::Use(Operand::Constant(constant)));
    }

    fn store_value(&mut self, dest: RegId, value: RValue) {
        let layout = self.reg_map[dest as usize].layout;
        if self.layouts.is_zst(layout) {
            return;
        }

        self.push_stmt(Statement::Assign { reg: dest, value });
    }

    fn set_terminator(&mut self, terminator: Terminator) {
        if cfg!(feature = "trace") {
            println!("{:?} => {:?}", self.current_block, terminator);
        }
        self.basic_blocks[self.current_block].terminator = terminator;
    }

    fn create_block(&mut self) -> BasicBlockId {
        self.basic_blocks.alloc(BasicBlock {
            statements: Vec::new(),
            terminator: Terminator::Return,
        })
    }

    fn new_reg_for_decl(&mut self, stmt: ast::StmtId) -> (RegId, SymbolId) {
        let symbol = self.ast.stmts.value_binding(stmt);
        let typ = self.tcx.symbol_types[&symbol];
        let reg = self.new_reg_for_typ(typ);
        (reg, symbol)
    }

    fn new_reg_for_expr(&mut self, expr: ast::ExprId) -> RegId {
        let typ = self.tcx.expr_types[&expr];
        self.new_reg_for_typ(typ)
    }

    fn new_reg_for_typ(&mut self, typ: TypId) -> RegId {
        let typ = self.concrete_typ(typ);
        let layout = self.layouts.layout(typ, &mut self.tcx.types);
        let is_ref = self.is_ref_typ(typ);
        self.new_reg(is_ref, layout)
    }

    fn new_reg(&mut self, is_ref: bool, layout: LayoutId) -> RegId {
        let reg = self.reg_map.len() as RegId;
        self.reg_map.push(Reg { is_ref, layout });
        reg
    }

    fn push_stmt(&mut self, statement: Statement) {
        if cfg!(feature = "trace") {
            println!("{:?} => {:?}", self.current_block, statement);
        }
        self.basic_blocks[self.current_block]
            .statements
            .push(statement);
    }

    fn enter_loop(&mut self, continue_target: BasicBlockId, break_target: BasicBlockId) {
        self.loop_contexts.push(LoopContext {
            continue_target,
            break_target,
        })
    }

    fn resolve_typ(&mut self, typ: TypId) -> Typ {
        let typ = self.concrete_typ(typ);
        self.tcx.types.shallow_resolve(typ).clone()
    }

    fn concrete_typ(&mut self, typ: TypId) -> TypId {
        if self.subst.is_empty() {
            typ
        } else {
            self.tcx.types.substitute(typ, &self.subst)
        }
    }
}

pub type BasicBlockId = Id<BasicBlock>;
pub type RegId = u32;
pub type FunctionId = u32;
pub type ClosureId = u32;

pub struct Reg {
    pub is_ref: bool,
    pub layout: LayoutId,
}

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
}

pub struct Ir {
    pub main: BasicBlockId,
    pub functions: FxHashMap<FunctionId, BasicBlockId>,
    pub closures: FxHashMap<ClosureId, BasicBlockId>,
    pub basic_blocks: Arena<BasicBlock>,
    pub reg_maps: FxHashMap<BasicBlockId, Vec<Reg>>,
    pub layouts: Arena<Layout>,
}

pub struct BasicBlock {
    pub statements: Vec<Statement>,
    pub terminator: Terminator,
}

#[derive(Clone, Copy)]
enum Place {
    Reg(RegId),
    Field(Operand, u16),
    Index(Operand, Operand),
}

#[derive(Debug)]
pub enum Statement {
    Assign {
        reg: RegId,
        value: RValue,
    },
    SetField {
        base: Operand,
        index: u16,
        value: Operand,
    },
    SetIndex {
        base: Operand,
        index: Operand,
        value: Operand,
    },
    Param {
        reg: RegId,
    },
    Call {
        callee: Operand,
        return_reg: RegId,
        args: Vec<RegId>,
    },
    Print(Operand, TypId),
    Assert(Operand),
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
    Return,
}

#[derive(Debug)]
pub enum RValue {
    Use(Operand),
    Field {
        base: Operand,
        index: u16,
    },
    ArrayLength {
        array: Operand,
    },
    Index {
        base: Operand,
        index: Operand,
    },
    Binary {
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
    },
    Not(Operand),
    F64Neg(Operand),
    I64Neg(Operand),
    String(StrId),
    Struct {
        fields: Vec<RegId>,
        ref_map: BitVec,
    },
    Array {
        elements: Vec<RegId>,
        is_ref: bool,
    },
    ArrayRepeat {
        value: Operand,
        count: Operand,
        is_ref: bool,
    },
    Closure {
        closure_id: ClosureId,
        closure: RegId,
        captures: Vec<RegId>,
    },
}

impl RValue {
    pub fn is_pure(&self) -> bool {
        match self {
            Self::Use(_)
            | Self::Field { .. }
            | Self::ArrayLength { .. }
            | Self::Index { .. }
            | Self::Not(_)
            | Self::F64Neg(_)
            | Self::I64Neg(_)
            | Self::String(..)
            | Self::Struct { .. }
            | Self::Array { .. }
            | Self::ArrayRepeat { .. }
            | Self::Closure { .. } => true,
            Self::Binary { op, .. } => !matches!(op, BinaryOp::I64Div | BinaryOp::U64Div),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Constant {
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Function(FunctionId),
    Closure(ClosureId),
}

impl PartialEq for Constant {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(l), Self::Bool(r)) => l == r,
            (Self::I64(l), Self::I64(r)) => l == r,
            (Self::U64(l), Self::U64(r)) => l == r,
            (Self::F64(l), Self::F64(r)) => l.to_bits() == r.to_bits(),
            (Self::Function(l), Self::Function(r)) => l == r,
            (Self::Closure(l), Self::Closure(r)) => l == r,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Operand {
    Constant(Constant),
    Reg(RegId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
    F64Greater,
    F64GreaterEqual,
    F64Less,
    F64LessEqual,
    F64Equal,
    F64NotEqual,

    I64Add,
    I64Sub,
    I64Mul,
    I64Div,
    I64Greater,
    I64GreaterEqual,
    I64Less,
    I64LessEqual,
    I64Or,
    I64And,

    U64Add,
    U64Sub,
    U64Mul,
    U64Div,
    U64Greater,
    U64GreaterEqual,
    U64Less,
    U64LessEqual,
    U64Or,
    U64And,

    Equal,
    NotEqual,

    Unreachable,
}

impl BinaryOp {
    fn from_ast(op: ast::BinaryOp, typ: Typ) -> Self {
        match typ {
            Typ::F64 => match op {
                ast::BinaryOp::Add => Self::F64Add,
                ast::BinaryOp::Sub => Self::F64Sub,
                ast::BinaryOp::Mul => Self::F64Mul,
                ast::BinaryOp::Div => Self::F64Div,
                ast::BinaryOp::Greater => Self::F64Greater,
                ast::BinaryOp::GreaterEqual => Self::F64GreaterEqual,
                ast::BinaryOp::Less => Self::F64Less,
                ast::BinaryOp::LessEqual => Self::F64LessEqual,
                ast::BinaryOp::Equal => Self::F64Equal,
                ast::BinaryOp::NotEqual => Self::F64NotEqual,
                _ => unreachable!(),
            },
            Typ::I64 => match op {
                ast::BinaryOp::Add => Self::I64Add,
                ast::BinaryOp::Sub => Self::I64Sub,
                ast::BinaryOp::Mul => Self::I64Mul,
                ast::BinaryOp::Div => Self::I64Div,
                ast::BinaryOp::Greater => Self::I64Greater,
                ast::BinaryOp::GreaterEqual => Self::I64GreaterEqual,
                ast::BinaryOp::Less => Self::I64Less,
                ast::BinaryOp::LessEqual => Self::I64LessEqual,
                ast::BinaryOp::Equal => Self::Equal,
                ast::BinaryOp::NotEqual => Self::NotEqual,
                ast::BinaryOp::BitOr => Self::I64Or,
                ast::BinaryOp::BitAnd => Self::I64And,
            },
            Typ::U64 => match op {
                ast::BinaryOp::Add => Self::U64Add,
                ast::BinaryOp::Sub => Self::U64Sub,
                ast::BinaryOp::Mul => Self::U64Mul,
                ast::BinaryOp::Div => Self::U64Div,
                ast::BinaryOp::Greater => Self::U64Greater,
                ast::BinaryOp::GreaterEqual => Self::U64GreaterEqual,
                ast::BinaryOp::Less => Self::U64Less,
                ast::BinaryOp::LessEqual => Self::U64LessEqual,
                ast::BinaryOp::Equal => Self::Equal,
                ast::BinaryOp::NotEqual => Self::NotEqual,
                ast::BinaryOp::BitOr => Self::U64Or,
                ast::BinaryOp::BitAnd => Self::U64And,
            },
            _ => match op {
                ast::BinaryOp::Equal => Self::Equal,
                ast::BinaryOp::NotEqual => Self::NotEqual,
                _ => Self::Unreachable,
            },
        }
    }

    fn from_ast_assign(op: ast::BinaryAssignOp, typ: Typ) -> Self {
        match typ {
            Typ::F64 => match op {
                ast::BinaryAssignOp::Add => Self::F64Add,
                ast::BinaryAssignOp::Sub => Self::F64Sub,
                ast::BinaryAssignOp::Mul => Self::F64Mul,
                ast::BinaryAssignOp::Div => Self::F64Div,
                _ => unreachable!(),
            },
            Typ::I64 => match op {
                ast::BinaryAssignOp::Add => Self::I64Add,
                ast::BinaryAssignOp::Sub => Self::I64Sub,
                ast::BinaryAssignOp::Mul => Self::I64Mul,
                ast::BinaryAssignOp::Div => Self::I64Div,
                ast::BinaryAssignOp::BitOr => Self::I64Or,
                ast::BinaryAssignOp::BitAnd => Self::I64And,
            },
            Typ::U64 => match op {
                ast::BinaryAssignOp::Add => Self::U64Add,
                ast::BinaryAssignOp::Sub => Self::U64Sub,
                ast::BinaryAssignOp::Mul => Self::U64Mul,
                ast::BinaryAssignOp::Div => Self::U64Div,
                ast::BinaryAssignOp::BitOr => Self::U64Or,
                ast::BinaryAssignOp::BitAnd => Self::U64And,
            },
            _ => Self::Unreachable,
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
            Terminator::Return => {}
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

    pub fn regs(&self, entry: BasicBlockId) -> Regs<'_> {
        Regs { ir: self, entry }
    }
}

pub struct Regs<'a> {
    ir: &'a Ir,
    entry: BasicBlockId,
}

impl<'a> Regs<'a> {
    pub fn visit_stmt(&self, stmt: &Statement, visitor: &mut impl RegVisitor) {
        match *stmt {
            Statement::Assign { reg, ref value } => {
                self.visit_rvalue(value, visitor);
                visitor.on_def(reg);
            }
            Statement::SetField {
                base: reg, value, ..
            } => {
                self.visit_operand(reg, visitor);
                self.visit_operand(value, visitor);
            }
            Statement::SetIndex {
                base: reg,
                index,
                value,
            } => {
                self.visit_operand(reg, visitor);
                self.visit_operand(index, visitor);
                self.visit_operand(value, visitor);
            }
            Statement::Param { reg } => {
                visitor.on_def(reg);
            }
            Statement::Print(operand, ..) => self.visit_operand(operand, visitor),
            Statement::Call {
                callee,
                return_reg,
                ref args,
            } => {
                self.visit_operand(callee, visitor);
                for arg in args {
                    visitor.on_use(*arg);
                }
                visitor.on_def(return_reg);
            }
            Statement::Assert(operand) => self.visit_operand(operand, visitor),
        }
    }

    pub fn visit_terminator(&self, block: BasicBlockId, visitor: &mut impl RegVisitor) {
        match self.ir.basic_blocks[block].terminator {
            Terminator::Jump { .. } => {}
            Terminator::Branch { cond, .. } => self.visit_operand(cond, visitor),
            Terminator::Return => {
                if self.entry != self.ir.main {
                    // Return variable is required even though there is no explicit read.
                    visitor.on_use(0);
                }
            }
        }
    }

    pub fn visit_rvalue(&self, value: &RValue, visitor: &mut impl RegVisitor) {
        match *value {
            RValue::Use(operand) => self.visit_operand(operand, visitor),
            RValue::Field { base, .. } => self.visit_operand(base, visitor),
            RValue::ArrayLength { array } => {
                self.visit_operand(array, visitor);
            }
            RValue::Index { base, index } => {
                self.visit_operand(base, visitor);
                self.visit_operand(index, visitor);
            }
            RValue::Binary { lhs, rhs, .. } => {
                self.visit_operand(lhs, visitor);
                self.visit_operand(rhs, visitor);
            }
            RValue::Not(operand) => self.visit_operand(operand, visitor),
            RValue::F64Neg(operand) => self.visit_operand(operand, visitor),
            RValue::I64Neg(operand) => self.visit_operand(operand, visitor),
            RValue::String(..) => {}
            RValue::Struct { ref fields, .. } => {
                for value in fields.iter() {
                    visitor.on_use(*value);
                }
            }
            RValue::Array { ref elements, .. } => {
                for e in elements.iter() {
                    visitor.on_use(*e);
                }
            }
            RValue::ArrayRepeat { value, count, .. } => {
                self.visit_operand(value, visitor);
                self.visit_operand(count, visitor);
            }
            RValue::Closure {
                closure,
                ref captures,
                ..
            } => {
                visitor.on_use(closure);
                for capture in captures {
                    visitor.on_use(*capture);
                }
            }
        }
    }

    pub fn visit_operand(&self, operand: Operand, visitor: &mut impl RegVisitor) {
        match operand {
            Operand::Constant(..) => {}
            Operand::Reg(reg) => visitor.on_use(reg),
        }
    }
}

pub trait RegVisitor {
    fn on_def(&mut self, reg: RegId);
    fn on_use(&mut self, reg: RegId);
}
