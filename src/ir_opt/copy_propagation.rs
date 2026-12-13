use rustc_hash::FxHashMap;

use crate::{ir, ir_opt::IrOptimizationPass};

pub struct CopyPropagation {
    map: FxHashMap<ir::RegId, ir::RegId>,
    changed: bool,
}

impl IrOptimizationPass for CopyPropagation {
    fn run(&mut self, ir: &mut ir::Ir, function: ir::BasicBlockId) -> bool {
        for block in ir.reachable_postorder(function) {
            self.map.clear();
            for stmt in ir.basic_blocks[block].statements.iter_mut() {
                self.rewrite_stmt(stmt);
            }
        }
        self.changed
    }
}

impl CopyPropagation {
    pub fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            changed: false,
        }
    }

    fn rewrite_stmt(&mut self, stmt: &mut ir::Statement) {
        match stmt {
            ir::Statement::Assign { place, value } => {
                self.rewrite_rvalue(value);
                match place {
                    ir::Place::Reg(reg) => {
                        self.map.remove(reg);
                        self.map.retain(|_, v| v != reg);

                        if let ir::RValue::Use(ir::Operand::Place(ir::Place::Reg(src))) = value
                            && src != reg
                        {
                            self.map.insert(*reg, *src);
                        }
                    }
                    _ => self.rewrite_place(place),
                }
            }
            ir::Statement::Call { callee, .. } => {
                self.rewrite_operand(callee);
            }
            ir::Statement::Param { .. } => {}
            ir::Statement::Print(operand, ..) => self.rewrite_operand(operand),
            ir::Statement::Assert(operand) => self.rewrite_operand(operand),
        }
    }

    fn rewrite_rvalue(&mut self, value: &mut ir::RValue) {
        match value {
            ir::RValue::Use(operand) => self.rewrite_operand(operand),
            ir::RValue::ArrayLength { array } => self.rewrite_operand(array),
            ir::RValue::Binary { lhs, rhs, .. } => {
                self.rewrite_operand(lhs);
                self.rewrite_operand(rhs);
            }
            ir::RValue::Not(operand) => self.rewrite_operand(operand),
            ir::RValue::F64Neg(operand) => self.rewrite_operand(operand),
            ir::RValue::I64Neg(operand) => self.rewrite_operand(operand),
            ir::RValue::String(..) | ir::RValue::Array { .. } | ir::RValue::HeapAlloc(..) => {}
            ir::RValue::ArrayRepeat { value, count, .. } => {
                self.rewrite_operand(value);
                self.rewrite_operand(count);
            }
            ir::RValue::Closure { .. } => {}
        }
    }

    fn rewrite_operand(&mut self, operand: &mut ir::Operand) {
        match operand {
            ir::Operand::Constant(..) => {}
            ir::Operand::Place(place) => self.rewrite_place(place),
        }
    }

    fn rewrite_reg(&mut self, reg: &mut ir::RegId) {
        let mut new_reg = *reg;
        while let Some(&x) = self.map.get(&new_reg) {
            new_reg = x;
        }
        if new_reg != *reg {
            *reg = new_reg;
            self.changed = true;
        }
    }

    fn rewrite_place(&mut self, place: &mut ir::Place) {
        match place {
            ir::Place::Reg(reg) => {
                self.rewrite_reg(reg);
            }
            ir::Place::Field(base, ..) => self.rewrite_place(base),
            ir::Place::Index(base, index) => {
                self.rewrite_place(base);
                self.rewrite_operand(index);
            }
            ir::Place::Deref(place) => {
                self.rewrite_place(place);
            }
        }
    }
}
