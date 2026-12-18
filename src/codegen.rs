use std::collections::VecDeque;

use bitvec::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    chunk::{Address, AddressBase, Code, Opcode::*, Reg},
    interner::{StrId, StrInterner},
    ir,
    liveness::{Interval, Liveness, LivenessAnalysis},
    typechecker::TyCtxt,
    types::{
        Typ,
        layout::{LayoutId, LayoutKind, Layouts},
    },
};

pub struct Codegen<'a> {
    ir: &'a ir::Ir,
    tcx: &'a mut TyCtxt,
    layouts: &'a Layouts,
    interner: &'a StrInterner,
    code: Code,
    jump_worklist: Vec<(ir::BasicBlockId, usize)>,
    function_worklist: VecDeque<(ir::FunctionId, usize, bool)>,
    closure_worklist: VecDeque<(ir::ClosureId, usize, bool)>,
    string_worklist: Vec<(StrId, usize)>,
    reg_map: FxHashMap<u32, Reg>,
    next_reg: u16,
    next_scratch_reg: u16,
    max_scratch_reg: u16,
    stmt_idx: usize,
    curr_fn: ir::BasicBlockId,
    curr_liveness: Liveness,
}

impl<'a> Codegen<'a> {
    pub fn new(
        ir: &'a ir::Ir,
        tcx: &'a mut TyCtxt,
        layouts: &'a Layouts,
        interner: &'a StrInterner,
    ) -> Self {
        Self {
            ir,
            tcx,
            layouts,
            interner,
            code: Code::new(),
            jump_worklist: Vec::new(),
            function_worklist: VecDeque::new(),
            closure_worklist: VecDeque::new(),
            string_worklist: Vec::new(),
            reg_map: FxHashMap::default(),
            next_reg: 0,
            next_scratch_reg: 0,
            max_scratch_reg: 0,
            stmt_idx: 0,
            curr_fn: ir::BasicBlockId::MAX,
            curr_liveness: Liveness::default(),
        }
    }

    pub fn generate(mut self) -> Code {
        if cfg!(feature = "trace") {
            println!("Running codegen");
        }
        self.gen_function(self.ir.main);

        while !self.function_worklist.is_empty() || !self.closure_worklist.is_empty() {
            let mut functions = FxHashMap::default();
            while let Some((function, patch_offset, immediate)) = self.function_worklist.pop_front()
            {
                let function = *functions.entry(function).or_insert_with(|| {
                    let function_offset = self.code.len();
                    self.gen_function(self.ir.functions[&function]);
                    function_offset
                });
                if immediate {
                    self.code.write_u32_at(patch_offset, function as u32);
                } else {
                    self.code.write_u64_at(patch_offset, function as u64);
                }
            }

            while let Some((closure, patch_offset, immediate)) = self.closure_worklist.pop_front() {
                let function = *functions.entry(closure).or_insert_with(|| {
                    let offset = self.code.len();
                    self.gen_function(self.ir.closures[&closure]);
                    offset
                });
                if immediate {
                    self.code.write_u32_at(patch_offset, function as u32);
                } else {
                    self.code.write_u64_at(patch_offset, function as u64);
                }
            }
        }

        let code_end = self.code.len();

        let mut strings = FxHashMap::default();
        for (string, patch_offset) in self.string_worklist.drain(..) {
            let string_offset = *strings.entry(string).or_insert_with(|| {
                let string_offset = self.code.len();
                self.code.write_string(self.interner.lookup(string));
                self.code.write_u64_at(patch_offset, string_offset as u64);
                string_offset
            });
            self.code.write_u64_at(patch_offset, string_offset as u64);
        }

        self.code.disassemble(code_end);
        self.code
    }

    fn gen_function(&mut self, function: ir::BasicBlockId) {
        self.curr_fn = function;
        self.curr_liveness = LivenessAnalysis::new(self.ir).compute(function);
        self.allocate_registers();
        self.stmt_idx = 0;
        let offset = self.code.start_function();
        let mut offsets = FxHashMap::default();
        let blocks = self.ir.reachable_reverse_postorder(function);
        if cfg!(feature = "trace") {
            println!("Block order for {function:?}: {blocks:?}");
        }
        for i in 0..blocks.len() {
            offsets.insert(blocks[i], self.code.len());
            self.gen_block(blocks[i], blocks.get(i + 1).copied());
        }

        for (block, patch_offset) in self.jump_worklist.drain(..) {
            self.code.patch_jump(patch_offset, offsets[&block]);
        }
        self.code.update_frame_size(offset, self.max_scratch_reg);
    }

    fn allocate_registers(&mut self) {
        let mut intervals: Vec<_> = self
            .curr_liveness
            .reg_interval
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(reg, interval)| {
                if interval == Interval::UNINIT {
                    None
                } else {
                    Some((reg as ir::RegId, interval))
                }
            })
            .collect();
        intervals.sort_by_key(|(_, i)| i.start);

        let reg_groups = self.collect_reg_groups();

        self.reg_map.clear();
        let mut active_ir_regs = FxHashSet::default();
        let mut active = FxHashMap::<Reg, Used>::default();
        let mut just_freed = Vec::new();
        let mut live = BitVec::<usize>::new();

        let regs = &self.ir.reg_maps[&self.curr_fn];
        for (ir_reg, interval) in intervals {
            if active_ir_regs.contains(&ir_reg) {
                continue;
            }

            for (&reg, used) in active.iter() {
                if used.end <= interval.start {
                    just_freed.push(reg);
                    active_ir_regs.remove(&used.reg);
                }
            }

            while let Some(free) = just_freed.pop() {
                active.remove(&free);
                for i in free.offset..free.offset + free.size {
                    live.set(i as usize, false);
                }
            }

            if let Some(&(ir_start, ir_end)) = reg_groups.get(&ir_reg) {
                let len = (ir_end - ir_start + 1) as usize;

                let start_reg = if let Some(highest_used) = live.iter_ones().next_back() {
                    highest_used + 1
                } else {
                    live.len()
                };

                let mut base = start_reg;
                for j in 0..len {
                    let ir_reg = ir_start + j as u32;
                    let layout = self.layouts.get(regs[ir_reg as usize].layout);
                    base = base.next_multiple_of(layout.align as usize);
                    let reg = Reg {
                        offset: base as u16,
                        size: layout.size as u16,
                    };
                    for _ in 0..layout.size {
                        set_bit(&mut live, base);
                        base += 1;
                    }
                    self.reg_map.insert(ir_reg, reg);
                    let interval = self.curr_liveness.reg_interval[ir_reg as usize];
                    active.insert(
                        reg,
                        Used {
                            reg: ir_reg,
                            end: interval.end,
                        },
                    );
                    active_ir_regs.insert(ir_reg);
                }
            } else {
                let layout = regs[ir_reg as usize].layout;
                let layout = self.layouts.get(layout);
                let mut base = live.len();
                for i in live.iter_zeros() {
                    let i = i.next_multiple_of(layout.align as usize);
                    if live
                        .get(i..i + layout.size as usize)
                        .is_some_and(|x| x.not_any())
                    {
                        base = i;
                        break;
                    }
                }

                base = base.next_multiple_of(layout.align as usize);
                let reg = Reg {
                    offset: base as u16,
                    size: layout.size as u16,
                };

                for _ in 0..layout.size {
                    set_bit(&mut live, base);
                    base += 1;
                }
                self.reg_map.insert(ir_reg, reg);
                active.insert(
                    reg,
                    Used {
                        reg: ir_reg,
                        end: interval.end,
                    },
                );
                active_ir_regs.insert(ir_reg);
            }
        }
        self.next_reg = live.len() as u16;
        self.next_scratch_reg = self.next_reg;
        self.max_scratch_reg = self.next_reg;
    }

    fn collect_reg_groups(&self) -> FxHashMap<ir::RegId, (ir::RegId, ir::RegId)> {
        let mut out = FxHashMap::default();
        let mut param_max = 0;
        for block in self.ir.reachable_postorder(self.curr_fn) {
            for stmt in self.ir.basic_blocks[block].statements.iter() {
                match *stmt {
                    ir::Statement::Call {
                        return_reg,
                        env_reg,
                        ref args,
                        ..
                    } => {
                        let start = return_reg;
                        let end = args.last().copied().unwrap_or(env_reg);
                        for reg in start..=end {
                            out.insert(reg, (start, end));
                        }
                    }
                    ir::Statement::Param { reg } => {
                        param_max = param_max.max(reg);
                    }
                    _ => {}
                }
            }
        }
        if param_max > 0 {
            for reg in 0..=param_max {
                out.insert(reg, (0, param_max));
            }
        }
        out
    }

    fn gen_block(&mut self, block: ir::BasicBlockId, next_block: Option<ir::BasicBlockId>) {
        for stmt in self.ir.basic_blocks[block].statements.iter() {
            self.reset_scratch_regs();
            self.gen_stmt(stmt);
            self.stmt_idx += 1;
        }
        self.reset_scratch_regs();
        self.gen_terminator(block, next_block);
        self.stmt_idx += 1;
    }

    fn gen_terminator(&mut self, block: ir::BasicBlockId, next: Option<ir::BasicBlockId>) {
        match self.ir.basic_blocks[block].terminator {
            ir::Terminator::Jump { target } => {
                if next.is_none_or(|next| next != target) {
                    let start = self.code.op_jump();
                    self.jump_worklist.push((target, start));
                }
            }
            ir::Terminator::Branch {
                ref cond,
                then_block,
                else_block,
            } => {
                let cond = match cond {
                    ir::Operand::Place(place) => {
                        let addr = self.resolve_place(place);
                        self.gen_load_address(addr)
                    }
                    ir::Operand::Constant(..) => {
                        unreachable!("simplify branch opt pass should handle this");
                    }
                };
                if let Some(next) = next {
                    if next == then_block {
                        let false_jump = self.code.op_jump_if_false(cond);
                        self.jump_worklist.push((else_block, false_jump));
                        return;
                    }
                    if next == else_block {
                        let true_jump = self.code.op_jump_if_true(cond);
                        self.jump_worklist.push((then_block, true_jump));
                        return;
                    }
                }
                let false_jump = self.code.op_jump_if_false(cond);
                let true_jump = self.code.op_jump();
                self.jump_worklist.push((then_block, true_jump));
                self.jump_worklist.push((else_block, false_jump));
            }
            ir::Terminator::Return => self.code.op_return(),
        }
    }

    fn gen_stmt(&mut self, stmt: &ir::Statement) {
        match stmt {
            ir::Statement::Assign { place, value } => {
                let addr = self.resolve_place(place);
                let (reg, is_temp) = self.addr_to_reg(addr);
                self.gen_rvalue(value, reg);
                if is_temp {
                    self.code.op_store(addr, reg);
                }
            }
            ir::Statement::Param { .. } => {}
            ir::Statement::Print(operand, typ) => {
                let value = self.gen_operand(operand);
                match self.tcx.types.shallow_resolve(*typ) {
                    Typ::F64 => self.code.op_print_f64(value),
                    Typ::I64 => self.code.op_print_i64(value),
                    Typ::U64 => self.code.op_print_u64(value),
                    Typ::String => self.code.op_print_string(value),
                    Typ::Bool => self.code.op_print_bool(value),
                    _ => self.code.op_print_obj(value),
                }
            }
            ir::Statement::Assert(operand) => {
                let value = self.gen_operand(operand);
                self.code.op_assert(value);
            }
            ir::Statement::Call {
                callee,
                return_reg,
                env_reg,
                ..
            } => {
                let return_reg = self.gen_reg(*return_reg);
                match callee {
                    ir::Operand::Constant(constant) => {
                        let offset = self.code.len() + 1 + std::mem::size_of::<u16>();
                        self.code.op_call_imm(return_reg, 0);
                        match constant {
                            ir::Constant::Function(id) => {
                                self.function_worklist.push_back((*id, offset, true));
                            }
                            ir::Constant::Closure(id) => {
                                self.closure_worklist.push_back((*id, offset, true));
                            }
                            _ => unreachable!(),
                        }
                    }
                    ir::Operand::Place(place) => {
                        let addr = self.resolve_place(place);
                        match self.layouts.get(addr.layout).kind.clone() {
                            LayoutKind::Scalar => {
                                let callee = self.gen_load_address(addr);
                                self.code.op_call(return_reg, callee);
                            }
                            LayoutKind::Struct { fields } => {
                                let callee_addr = Address {
                                    base: addr.base,
                                    offset: addr.offset + fields[0].offset as usize,
                                    layout: fields[0].layout,
                                };
                                let callee = self.gen_load_address(callee_addr);
                                let env_addr = Address {
                                    base: addr.base,
                                    offset: addr.offset + fields[1].offset as usize,
                                    layout: fields[1].layout,
                                };
                                let env = self.gen_load_address(env_addr);
                                let env_reg = self.gen_reg(*env_reg);
                                self.code.op_copy(env_reg, env);
                                self.code.op_call(return_reg, callee);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                let live = self.get_live_regs();
                self.code.add_safepoint(self.code.len(), live);
            }
        }
    }

    fn gen_rvalue(&mut self, value: &ir::RValue, dest: Reg) {
        match value {
            ir::RValue::Use(operand) => self.gen_operand_into(operand, dest),
            ir::RValue::ArrayLength { array } => {
                let reg = self.gen_operand(array);
                self.code.op_array_len(dest, reg);
            }
            ir::RValue::Binary { op, lhs, rhs } => self.gen_binary(*op, lhs, rhs, dest),
            ir::RValue::Not(operand) => {
                let reg = self.gen_operand(operand);
                self.code.op_not(dest, reg);
            }
            ir::RValue::F64Neg(operand) => {
                let reg = self.gen_operand(operand);
                self.code.op_neg_f64(dest, reg);
            }
            ir::RValue::I64Neg(operand) => {
                let reg = self.gen_operand(operand);
                self.code.op_neg_i64(dest, reg);
            }
            ir::RValue::Repeat(operand, len) => {
                let reg = self.gen_operand(operand);
                self.code.op_repeat(dest, reg, *len);
            }
            ir::RValue::String(s) => {
                let offset = self.code.len() + 1 + std::mem::size_of::<u16>();
                self.code.op_string(dest, 0);
                self.string_worklist.push((*s, offset));
                let live = self.get_live_regs();
                self.code.add_safepoint(self.code.len(), live);
            }
            ir::RValue::HeapAlloc(operand, layout) => {
                let reg = self.gen_operand(operand);
                self.code.op_heap_alloc(dest, reg, *layout);
                let live = self.get_live_regs();
                self.code.add_safepoint(self.code.len(), live);
            }
        }
    }

    fn resolve_place(&mut self, place: &ir::Place) -> Address {
        match *place {
            ir::Place::Reg(reg) => {
                let layout = self.ir.reg_maps[&self.curr_fn][reg as usize].layout;
                let reg = self.gen_reg(reg);
                Address::frame(reg.offset as usize, layout)
            }
            ir::Place::Deref(ref place) => {
                let addr = self.resolve_place(place);
                let LayoutKind::Heap(layout) = self.layouts.get(addr.layout).kind else {
                    unreachable!()
                };
                let (reg, is_temp) = self.addr_to_reg(addr);
                if is_temp {
                    self.code.op_load(reg, addr);
                }
                Address::heap(reg, 0, layout)
            }
            ir::Place::Field(ref base, index) => {
                let base_addr = self.resolve_place(base);
                let base_layout = self.resolve_place_layout(base);
                match self.layouts.get(base_layout).kind {
                    LayoutKind::Struct { ref fields } => {
                        let field = &fields[index as usize];
                        Address {
                            base: base_addr.base,
                            offset: base_addr.offset + field.offset as usize,
                            layout: field.layout,
                        }
                    }
                    LayoutKind::Array(layout) => {
                        let field = self.layouts.get(layout);
                        Address {
                            base: base_addr.base,
                            offset: base_addr.offset + index as usize * field.size as usize,
                            layout,
                        }
                    }
                    _ => unreachable!(),
                }
            }
            ir::Place::Index(ref base, ref index) => {
                let base_addr = self.resolve_place(base);
                let base_layout = self.resolve_place_layout(base);
                let index = self.gen_operand(index);
                let LayoutKind::Array(el_layout) = self.layouts.get(base_layout).kind else {
                    unreachable!()
                };
                let stride = self.layouts.get(el_layout).size as u64;
                if stride > 1 {
                    self.code.op_binary_imm(U64MulI, index, index, stride);
                }
                let bound_check = self.new_scratch_reg(1, 1);
                let len = self.layouts.get(base_layout).size;
                self.code
                    .op_binary_imm(U64LessI, bound_check, index, len as u64);
                self.code.op_assert(bound_check);
                if base_addr.offset > 0 {
                    self.code
                        .op_binary_imm(U64AddI, index, index, base_addr.offset as u64);
                }
                if let AddressBase::Heap(reg) | AddressBase::Stack(reg) = base_addr.base {
                    self.code.op_binary(U64Add, index, index, reg);
                }
                Address {
                    base: match base_addr.base {
                        AddressBase::Heap(..) => AddressBase::Heap(index),
                        _ => AddressBase::Stack(index),
                    },
                    offset: 0,
                    layout: el_layout,
                }
            }
        }
    }

    fn resolve_place_layout(&self, place: &ir::Place) -> LayoutId {
        match place {
            ir::Place::Reg(reg) => self.ir.reg_maps[&self.curr_fn][*reg as usize].layout,
            ir::Place::Deref(place) => {
                let layout = self.resolve_place_layout(place);
                let LayoutKind::Heap(layout) = self.layouts.get(layout).kind else {
                    unreachable!()
                };
                layout
            }
            ir::Place::Field(base, index) => {
                let layout = self.resolve_place_layout(base);
                match self.layouts.get(layout).kind {
                    LayoutKind::Struct { ref fields } => fields[*index as usize].layout,
                    LayoutKind::Array(layout) => layout,
                    _ => unreachable!(),
                }
            }
            ir::Place::Index(base, ..) => {
                let layout = self.resolve_place_layout(base);
                let LayoutKind::Array(item) = self.layouts.get(layout).kind else {
                    unreachable!()
                };
                item
            }
        }
    }

    fn gen_load_address(&mut self, addr: Address) -> Reg {
        let (reg, is_temp) = self.addr_to_reg(addr);
        if is_temp {
            self.code.op_load(reg, addr);
        }
        reg
    }

    fn gen_binary(&mut self, op: ir::BinaryOp, lhs: &ir::Operand, rhs: &ir::Operand, dest: Reg) {
        match rhs {
            ir::Operand::Constant(ir::Constant::U64(rhs)) => {
                self.gen_binary_u64(op, lhs, *rhs, dest)
            }
            ir::Operand::Constant(ir::Constant::I64(rhs)) => {
                self.gen_binary_i64(op, lhs, *rhs, dest)
            }
            ir::Operand::Constant(ir::Constant::F64(rhs)) => {
                self.gen_binary_f64(op, lhs, *rhs, dest)
            }
            ir::Operand::Constant(ir::Constant::Bool(rhs)) => {
                self.gen_binary_other(op, lhs, *rhs as u64, dest)
            }
            _ => self.gen_binary_reg(op, lhs, rhs, dest),
        }
    }

    fn gen_binary_u64(&mut self, op: ir::BinaryOp, lhs: &ir::Operand, rhs: u64, dest: Reg) {
        let lhs = self.gen_operand(lhs);
        match op {
            ir::BinaryOp::U64Add => self.code.op_binary_imm(U64AddI, dest, lhs, rhs),
            ir::BinaryOp::U64Sub => self.code.op_binary_imm(U64SubI, dest, lhs, rhs),
            ir::BinaryOp::U64Mul => self.code.op_binary_imm(U64MulI, dest, lhs, rhs),
            ir::BinaryOp::U64Div => self.code.op_binary_imm(U64DivI, dest, lhs, rhs),
            ir::BinaryOp::U64Greater => self.code.op_binary_imm(U64GreaterI, dest, lhs, rhs),
            ir::BinaryOp::U64GreaterEqual => {
                self.code.op_binary_imm(U64GreaterEqualI, dest, lhs, rhs)
            }
            ir::BinaryOp::U64Less => self.code.op_binary_imm(U64LessI, dest, lhs, rhs),
            ir::BinaryOp::U64LessEqual => self.code.op_binary_imm(U64LessEqualI, dest, lhs, rhs),
            ir::BinaryOp::U64Or => self.code.op_binary_imm(U64OrI, dest, lhs, rhs),
            ir::BinaryOp::U64And => self.code.op_binary_imm(U64AndI, dest, lhs, rhs),
            ir::BinaryOp::Equal => self.code.op_binary_imm(EqualI, dest, lhs, rhs),
            ir::BinaryOp::NotEqual => self.code.op_binary_imm(NotEqualI, dest, lhs, rhs),
            _ => unreachable!(),
        }
    }

    fn gen_binary_other(&mut self, op: ir::BinaryOp, lhs: &ir::Operand, rhs: u64, dest: Reg) {
        let lhs = self.gen_operand(lhs);
        match op {
            ir::BinaryOp::Equal => self.code.op_binary_imm(EqualI, dest, lhs, rhs),
            ir::BinaryOp::NotEqual => self.code.op_binary_imm(NotEqualI, dest, lhs, rhs),
            _ => unreachable!(),
        }
    }

    fn gen_binary_i64(&mut self, op: ir::BinaryOp, lhs: &ir::Operand, rhs: i64, dest: Reg) {
        let lhs = self.gen_operand(lhs);
        let rhs = u64::from_ne_bytes(rhs.to_ne_bytes());
        match op {
            ir::BinaryOp::I64Add => self.code.op_binary_imm(I64AddI, dest, lhs, rhs),
            ir::BinaryOp::I64Sub => self.code.op_binary_imm(I64SubI, dest, lhs, rhs),
            ir::BinaryOp::I64Mul => self.code.op_binary_imm(I64MulI, dest, lhs, rhs),
            ir::BinaryOp::I64Div => self.code.op_binary_imm(I64DivI, dest, lhs, rhs),
            ir::BinaryOp::I64Greater => self.code.op_binary_imm(I64GreaterI, dest, lhs, rhs),
            ir::BinaryOp::I64GreaterEqual => {
                self.code.op_binary_imm(I64GreaterEqualI, dest, lhs, rhs)
            }
            ir::BinaryOp::I64Less => self.code.op_binary_imm(I64LessI, dest, lhs, rhs),
            ir::BinaryOp::I64LessEqual => self.code.op_binary_imm(I64LessEqualI, dest, lhs, rhs),
            ir::BinaryOp::I64Or => self.code.op_binary_imm(I64OrI, dest, lhs, rhs),
            ir::BinaryOp::I64And => self.code.op_binary_imm(I64AndI, dest, lhs, rhs),
            ir::BinaryOp::Equal => self.code.op_binary_imm(EqualI, dest, lhs, rhs),
            ir::BinaryOp::NotEqual => self.code.op_binary_imm(NotEqualI, dest, lhs, rhs),
            _ => unreachable!(),
        }
    }

    fn gen_binary_f64(&mut self, op: ir::BinaryOp, lhs: &ir::Operand, rhs: f64, dest: Reg) {
        let lhs = self.gen_operand(lhs);
        let rhs = rhs.to_bits();
        match op {
            ir::BinaryOp::F64Add => self.code.op_binary_imm(F64AddI, dest, lhs, rhs),
            ir::BinaryOp::F64Sub => self.code.op_binary_imm(F64SubI, dest, lhs, rhs),
            ir::BinaryOp::F64Mul => self.code.op_binary_imm(F64MulI, dest, lhs, rhs),
            ir::BinaryOp::F64Div => self.code.op_binary_imm(F64DivI, dest, lhs, rhs),
            ir::BinaryOp::F64Greater => self.code.op_binary_imm(F64GreaterI, dest, lhs, rhs),
            ir::BinaryOp::F64GreaterEqual => {
                self.code.op_binary_imm(F64GreaterEqualI, dest, lhs, rhs)
            }
            ir::BinaryOp::F64Less => self.code.op_binary_imm(F64LessI, dest, lhs, rhs),
            ir::BinaryOp::F64LessEqual => self.code.op_binary_imm(F64LessEqualI, dest, lhs, rhs),
            ir::BinaryOp::F64Equal => self.code.op_binary_imm(F64EqualI, dest, lhs, rhs),
            ir::BinaryOp::F64NotEqual => self.code.op_binary_imm(F64NotEqualI, dest, lhs, rhs),
            _ => unreachable!(),
        }
    }

    fn gen_binary_reg(
        &mut self,
        op: ir::BinaryOp,
        lhs: &ir::Operand,
        rhs: &ir::Operand,
        dest: Reg,
    ) {
        let lhs = self.gen_operand(lhs);
        let rhs = self.gen_operand(rhs);
        match op {
            ir::BinaryOp::F64Add => self.code.op_binary(F64Add, dest, lhs, rhs),
            ir::BinaryOp::F64Sub => self.code.op_binary(F64Sub, dest, lhs, rhs),
            ir::BinaryOp::F64Mul => self.code.op_binary(F64Mul, dest, lhs, rhs),
            ir::BinaryOp::F64Div => self.code.op_binary(F64Div, dest, lhs, rhs),
            ir::BinaryOp::F64Greater => self.code.op_binary(F64Greater, dest, lhs, rhs),
            ir::BinaryOp::F64GreaterEqual => self.code.op_binary(F64GreaterEqual, dest, lhs, rhs),
            ir::BinaryOp::F64Less => self.code.op_binary(F64Less, dest, lhs, rhs),
            ir::BinaryOp::F64LessEqual => self.code.op_binary(F64LessEqual, dest, lhs, rhs),
            ir::BinaryOp::F64Equal => self.code.op_binary(F64Equal, dest, lhs, rhs),
            ir::BinaryOp::F64NotEqual => self.code.op_binary(F64NotEqual, dest, lhs, rhs),
            ir::BinaryOp::I64Add => self.code.op_binary(I64Add, dest, lhs, rhs),
            ir::BinaryOp::I64Sub => self.code.op_binary(I64Sub, dest, lhs, rhs),
            ir::BinaryOp::I64Mul => self.code.op_binary(I64Mul, dest, lhs, rhs),
            ir::BinaryOp::I64Div => self.code.op_binary(I64Div, dest, lhs, rhs),
            ir::BinaryOp::I64Greater => self.code.op_binary(I64Greater, dest, lhs, rhs),
            ir::BinaryOp::I64GreaterEqual => self.code.op_binary(I64GreaterEqual, dest, lhs, rhs),
            ir::BinaryOp::I64Less => self.code.op_binary(I64Less, dest, lhs, rhs),
            ir::BinaryOp::I64LessEqual => self.code.op_binary(I64LessEqual, dest, lhs, rhs),
            ir::BinaryOp::I64Or => self.code.op_binary(I64Or, dest, lhs, rhs),
            ir::BinaryOp::I64And => self.code.op_binary(I64And, dest, lhs, rhs),
            ir::BinaryOp::U64Add => self.code.op_binary(U64Add, dest, lhs, rhs),
            ir::BinaryOp::U64Sub => self.code.op_binary(U64Sub, dest, lhs, rhs),
            ir::BinaryOp::U64Mul => self.code.op_binary(U64Mul, dest, lhs, rhs),
            ir::BinaryOp::U64Div => self.code.op_binary(U64Div, dest, lhs, rhs),
            ir::BinaryOp::U64Greater => self.code.op_binary(U64Greater, dest, lhs, rhs),
            ir::BinaryOp::U64GreaterEqual => self.code.op_binary(U64GreaterEqual, dest, lhs, rhs),
            ir::BinaryOp::U64Less => self.code.op_binary(U64Less, dest, lhs, rhs),
            ir::BinaryOp::U64LessEqual => self.code.op_binary(U64LessEqual, dest, lhs, rhs),
            ir::BinaryOp::U64Or => self.code.op_binary(U64Or, dest, lhs, rhs),
            ir::BinaryOp::U64And => self.code.op_binary(U64And, dest, lhs, rhs),
            ir::BinaryOp::Equal => self.code.op_binary(Equal, dest, lhs, rhs),
            ir::BinaryOp::NotEqual => self.code.op_binary(NotEqual, dest, lhs, rhs),
            ir::BinaryOp::Unreachable => unreachable!(),
        }
    }

    fn gen_operand_into(&mut self, operand: &ir::Operand, dest: Reg) {
        match operand {
            ir::Operand::Constant(constant) => {
                self.gen_constant(*constant, dest);
            }
            ir::Operand::Place(place) => {
                let addr = self.resolve_place(place);
                self.code.op_load(dest, addr);
            }
        }
    }

    fn gen_operand(&mut self, operand: &ir::Operand) -> Reg {
        match operand {
            ir::Operand::Constant(constant) => {
                let layout = constant.layout();
                let dest = self.new_scratch_reg(layout.size as u16, layout.align as u16);
                self.gen_constant(*constant, dest);
                dest
            }
            ir::Operand::Place(place) => {
                let addr = self.resolve_place(place);
                let (reg, is_temp) = self.addr_to_reg(addr);
                if is_temp {
                    self.code.op_load(reg, addr);
                }
                reg
            }
        }
    }

    fn gen_constant(&mut self, constant: ir::Constant, dest: Reg) {
        match constant {
            ir::Constant::Bool(x) => self.code.op_const_u8(dest, if x { 1 } else { 0 }),
            ir::Constant::I64(x) => {
                let x = u64::from_ne_bytes(x.to_ne_bytes());
                self.code.op_const(dest, x);
            }
            ir::Constant::U64(x) => self.code.op_const(dest, x),
            ir::Constant::F64(x) => {
                let x = x.to_bits();
                self.code.op_const(dest, x);
            }
            ir::Constant::Function(id) => {
                let offset = self.code.len() + 1 + std::mem::size_of::<u16>();
                self.code.op_const(dest, 0);
                self.function_worklist.push_back((id, offset, false));
            }
            ir::Constant::Closure(id) => {
                let offset = self.code.len() + 1 + std::mem::size_of::<u16>();
                self.code.op_const(dest, 0);
                self.closure_worklist.push_back((id, offset, false));
            }
        }
    }

    fn get_live_regs(&mut self) -> Vec<u16> {
        let reg_map = &self.ir.reg_maps[&self.curr_fn];
        let mut live = Vec::new();
        for (i, interval) in self.curr_liveness.reg_interval.iter().enumerate() {
            if interval.start < self.stmt_idx && interval.end > self.stmt_idx {
                let reg = self.gen_reg(i as ir::RegId);
                let layout = reg_map[i].layout;
                self.for_each_ref_offset(layout, reg.offset, &mut live);
            }
        }
        live
    }

    fn for_each_ref_offset(&self, layout: LayoutId, offset: u16, collector: &mut Vec<u16>) {
        let layout = self.layouts.get(layout);
        match layout.kind {
            LayoutKind::Scalar => {}
            LayoutKind::Struct { ref fields } => {
                for f in fields {
                    self.for_each_ref_offset(f.layout, offset + f.offset as u16, collector);
                }
            }
            LayoutKind::Array(element) => {
                let element_layout = self.layouts.get(element);
                if element_layout.size == 0 {
                    return;
                }
                for i in 0..layout.size / element_layout.size {
                    self.for_each_ref_offset(
                        element,
                        offset + i as u16 * element_layout.size as u16,
                        collector,
                    );
                }
            }
            LayoutKind::Heap(..) => collector.push(offset),
        }
    }

    fn gen_reg(&self, reg_id: ir::RegId) -> Reg {
        self.reg_map[&reg_id]
    }

    fn new_scratch_reg(&mut self, size: u16, align: u16) -> Reg {
        let offset = self.next_scratch_reg.next_multiple_of(align);
        self.next_scratch_reg = offset + size;
        Reg { offset, size }
    }

    fn reset_scratch_regs(&mut self) {
        self.max_scratch_reg = self.max_scratch_reg.max(self.next_scratch_reg);
        self.next_scratch_reg = self.next_reg;
    }

    fn addr_to_reg(&mut self, addr: Address) -> (Reg, bool) {
        let layout = self.layouts.get(addr.layout);
        match addr.base {
            AddressBase::FramePointer => (
                Reg {
                    offset: addr.offset as u16,
                    size: layout.size as u16,
                },
                false,
            ),
            _ => (
                self.new_scratch_reg(layout.size as u16, layout.align as u16),
                true,
            ),
        }
    }
}

fn set_bit(vec: &mut BitVec, index: usize) {
    while index >= vec.len() {
        vec.push(false);
    }
    vec.set(index, true);
}

#[derive(Clone, Copy)]
struct Used {
    reg: ir::RegId,
    end: usize,
}
