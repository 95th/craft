use std::collections::VecDeque;

use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel,
    basic_block::BasicBlock,
    builder::{Builder, BuilderError},
    context::Context,
    module::{Linkage, Module},
    passes::PassBuilderOptions,
    targets::{CodeModel, InitializationConfig, RelocMode, Target, TargetMachine},
    types::{BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType},
    values::{BasicValueEnum, FunctionValue, PointerValue, StructValue},
};
use rustc_hash::FxHashMap;

use crate::{
    Error,
    interner::{StrId, StrInterner},
    ir, jit,
    typechecker::TyCtxt,
    types::{Typ, TypId, layout::Layouts},
};

pub struct Codegen<'ctx, 'a> {
    ir: &'a ir::Ir,
    tcx: &'a mut TyCtxt,
    interner: &'a StrInterner,
    layouts: Layouts,
    function_worklist: VecDeque<ir::FunctionId>,
    closure_worklist: VecDeque<ir::ClosureId>,
    curr_fn: ir::BasicBlockId,
    curr_fn_value: Option<FunctionValue<'ctx>>,
    curr_fn_params: FxHashMap<ir::RegId, u32>,
    context: &'ctx Context,
    builder: Builder<'ctx>,
    module: Module<'ctx>,
    basic_blocks: FxHashMap<ir::BasicBlockId, BasicBlock<'ctx>>,
    reg_map: FxHashMap<ir::RegId, PointerValue<'ctx>>,
    builtin_functions: FxHashMap<&'static str, FunctionValue<'ctx>>,
    functions: FxHashMap<ir::FunctionId, FunctionValue<'ctx>>,
    closures: FxHashMap<ir::ClosureId, FunctionValue<'ctx>>,
    strings: FxHashMap<StrId, StructValue<'ctx>>,
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    pub fn new(
        ir: &'a ir::Ir,
        tcx: &'a mut TyCtxt,
        interner: &'a StrInterner,
        context: &'ctx Context,
    ) -> Self {
        let builder = context.create_builder();
        let module = context.create_module("main");
        Self {
            ir,
            tcx,
            interner,
            layouts: Layouts::new(),
            function_worklist: VecDeque::new(),
            closure_worklist: VecDeque::new(),
            curr_fn: ir::BasicBlockId::MAX,
            context,
            builder,
            module,
            curr_fn_value: None,
            curr_fn_params: FxHashMap::default(),
            basic_blocks: FxHashMap::default(),
            reg_map: FxHashMap::default(),
            builtin_functions: FxHashMap::default(),
            functions: FxHashMap::default(),
            closures: FxHashMap::default(),
            strings: FxHashMap::default(),
        }
    }

    pub fn generate(mut self) -> Result<(), Error> {
        if cfg!(feature = "trace") {
            println!("Running codegen");
        }
        self.declare_builtins();

        let main_ty = self.context.void_type().fn_type(&[], false);
        let main_fn = self.module.add_function("main", main_ty, None);
        self.curr_fn = self.ir.main;
        self.curr_fn_value = Some(main_fn);
        self.gen_function()?;

        while !self.function_worklist.is_empty() || !self.closure_worklist.is_empty() {
            while let Some(function) = self.function_worklist.pop_front() {
                let func = self.function(function);
                self.curr_fn_value = Some(func);
                let def = self.ir.functions[&function].clone();

                self.curr_fn = def.entry;
                self.curr_fn_value = Some(func);
                self.gen_function_params(&def);
                self.gen_function()?;
            }

            while let Some(..) = self.closure_worklist.pop_front() {
                todo!()
            }
        }

        if cfg!(feature = "trace") {
            println!("{}", self.module.to_string());
        }
        self.module.verify()?;
        self.optimize()?;
        if cfg!(feature = "jit") {
            jit::run_module(&self.module)?;
        }
        Ok(())
    }

    fn gen_function_params(&mut self, def: &ir::FunctionDef) {
        self.curr_fn_params.clear();
        let mut index = 0;
        for &p in def.params.iter() {
            let typ = self.ir.reg_maps[&self.curr_fn][p as usize].typ;
            let layout = self.layouts.layout(typ, self.tcx);
            if layout.is_zst() {
                continue;
            }
            self.curr_fn_params.insert(p, index);
            index += 1;
        }
    }

    fn optimize(&mut self) -> Result<(), Error> {
        Target::initialize_native(&InitializationConfig::default())
            .map_err(|e| Error::Codegen(e))?;
        let triple = TargetMachine::get_default_triple();
        let target = Target::from_triple(&triple)?;
        let machine = target
            .create_target_machine(
                &triple,
                "generic",
                "",
                OptimizationLevel::Default,
                RelocMode::Default,
                CodeModel::Default,
            )
            .unwrap();
        self.module.set_triple(&triple);

        let pass_options = PassBuilderOptions::create();
        self.module
            .run_passes("default<O2>", &machine, pass_options)?;

        if cfg!(feature = "trace") {
            println!("After opt:");
            println!("{}", self.module.to_string());
        }
        Ok(())
    }

    fn gen_function(&mut self) -> Result<(), BuilderError> {
        self.reg_map.clear();
        let blocks = self.ir.reachable_reverse_postorder(self.curr_fn);
        if cfg!(feature = "trace") {
            println!("Block order for {:?}: {blocks:?}", self.curr_fn);
        }
        for block in blocks {
            self.gen_block(block)?;
        }
        Ok(())
    }

    fn gen_block(&mut self, block: ir::BasicBlockId) -> Result<(), BuilderError> {
        let basic_block = self.basic_block(block);
        self.builder.position_at_end(basic_block);
        for stmt in self.ir.basic_blocks[block].statements.iter() {
            self.gen_stmt(stmt)?;
        }
        self.gen_terminator(block)
    }

    fn gen_terminator(&mut self, block: ir::BasicBlockId) -> Result<(), BuilderError> {
        match self.ir.basic_blocks[block].terminator {
            ir::Terminator::Jump { target } => {
                let target = self.basic_block(target);
                self.builder.build_unconditional_branch(target)?;
            }
            ir::Terminator::Branch {
                ref cond,
                then_block,
                else_block,
            } => {
                let cond = self.gen_operand(cond)?.unwrap().into_int_value();
                let then_block = self.basic_block(then_block);
                let else_block = self.basic_block(else_block);
                self.builder
                    .build_conditional_branch(cond, then_block, else_block)?;
            }
            ir::Terminator::Return(ref value) => {
                if let Some(value) = value {
                    if let Some(value) = self.gen_operand(value)? {
                        self.builder.build_return(Some(&value))?;
                    } else {
                        self.builder.build_return(None)?;
                    }
                } else {
                    self.builder.build_return(None)?;
                }
            }
            ir::Terminator::Diverging => {
                self.builder.build_unreachable()?;
            }
        }
        Ok(())
    }

    fn gen_stmt(&mut self, stmt: &ir::Statement) -> Result<(), BuilderError> {
        match stmt {
            ir::Statement::Def(reg) => self.define_reg(*reg)?,
            ir::Statement::Assign { place, value } => {
                if let Some(value) = self.gen_rvalue(value)? {
                    let ptr = self.gen_place(place)?.unwrap();
                    self.builder.build_store(ptr, value)?;
                }
            }
            ir::Statement::Print(operand, typ) => {
                let value = self.gen_operand(operand)?;
                match self.tcx.types.shallow_resolve(*typ) {
                    Typ::F64 => {
                        let func = self.builtin_functions["print_f64"];
                        self.builder
                            .build_call(func, &[value.unwrap().into()], "")?;
                    }
                    Typ::I64 => {
                        let func = self.builtin_functions["print_i64"];
                        self.builder
                            .build_call(func, &[value.unwrap().into()], "")?;
                    }
                    Typ::U64 => {
                        let func = self.builtin_functions["print_u64"];
                        self.builder
                            .build_call(func, &[value.unwrap().into()], "")?;
                    }
                    Typ::Bool => {
                        let func = self.builtin_functions["print_bool"];
                        self.builder
                            .build_call(func, &[value.unwrap().into()], "")?;
                    }
                    Typ::String => {
                        let func = self.builtin_functions["print_string"];
                        let value = value.unwrap().into_struct_value();
                        let ptr = self.builder.build_extract_value(value, 0, "ptr").unwrap();
                        let len = self.builder.build_extract_value(value, 1, "len").unwrap();
                        self.builder
                            .build_call(func, &[ptr.into(), len.into()], "")?;
                    }
                    _ => {
                        let func = self.builtin_functions["print_obj"];
                        self.builder.build_call(func, &[], "")?;
                    }
                }
            }
            ir::Statement::Panic => {
                self.builder
                    .build_call(self.builtin_functions["panic"], &[], "")?;
            }
        }
        Ok(())
    }

    fn gen_rvalue(
        &mut self,
        value: &ir::RValue,
    ) -> Result<Option<BasicValueEnum<'ctx>>, BuilderError> {
        let value = match value {
            ir::RValue::Use(operand) => return self.gen_operand(operand),
            ir::RValue::Binary { op, lhs, rhs } => self.gen_binary(*op, lhs, rhs)?,
            ir::RValue::Not(operand) => {
                let value = self.gen_operand(operand)?.unwrap();
                self.builder.build_not(value.into_int_value(), "")?.into()
            }
            ir::RValue::F64Neg(operand) => {
                let value = self.gen_operand(operand)?.unwrap();
                self.builder
                    .build_float_neg(value.into_float_value(), "")?
                    .into()
            }
            ir::RValue::I64Neg(operand) => {
                let value = self.gen_operand(operand)?.unwrap();
                self.builder
                    .build_int_neg(value.into_int_value(), "")?
                    .into()
            }
            ir::RValue::String(s) => self.gen_string(*s)?.into(),
            ir::RValue::HeapAlloc(..) => todo!(),
            ir::RValue::Call {
                callee,
                callee_typ,
                args,
                ..
            } => {
                let mut arg_list = Vec::new();
                for arg in args {
                    if let Some(arg) = self.gen_operand(arg)? {
                        arg_list.push(arg.into());
                    }
                }
                let fun_typ = self.fn_typ(*callee_typ);
                let func = self.gen_operand(callee)?.unwrap();
                let result = self.builder.build_indirect_call(
                    fun_typ,
                    func.into_pointer_value(),
                    &arg_list,
                    "",
                )?;
                return Ok(result.try_as_basic_value().basic());
            }
            ir::RValue::CallDirect { function, args } => {
                let f = self.function(*function);
                let mut arg_list = Vec::new();
                for arg in args {
                    if let Some(arg) = self.gen_operand(arg)? {
                        arg_list.push(arg.into());
                    }
                }
                let result = self.builder.build_call(f, &arg_list, "")?;
                return Ok(result.try_as_basic_value().basic());
            }
        };
        Ok(Some(value))
    }

    fn gen_string(&mut self, s: StrId) -> Result<StructValue<'ctx>, BuilderError> {
        if let Some(&ptr) = self.strings.get(&s) {
            return Ok(ptr);
        }
        let value = self.interner.lookup(s);
        let data = self.context.const_string(value.as_bytes(), false);
        let global = self.module.add_global(data.get_type(), None, "");
        global.set_initializer(&data);
        global.set_constant(true);
        global.set_linkage(Linkage::Private);

        let ptr_t = self.context.ptr_type(AddressSpace::default());
        let i64_t = self.context.i64_type();
        let string_typ = self
            .context
            .struct_type(&[ptr_t.into(), i64_t.into()], false);
        let obj = string_typ.const_named_struct(&[
            global.as_pointer_value().into(),
            i64_t.const_int(value.len() as u64, false).into(),
        ]);
        self.strings.insert(s, obj);
        Ok(obj)
    }

    fn gen_binary(
        &mut self,
        op: ir::BinaryOp,
        lhs: &ir::Operand,
        rhs: &ir::Operand,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let lhs = self.gen_operand(lhs)?;
        let rhs = self.gen_operand(rhs)?;
        let (Some(lhs), Some(rhs)) = (lhs, rhs) else {
            return match op {
                ir::BinaryOp::Equal => Ok(self.context.bool_type().const_int(1, false).into()),
                ir::BinaryOp::NotEqual => Ok(self.context.bool_type().const_int(0, false).into()),
                _ => unreachable!(),
            };
        };
        let result = match op {
            ir::BinaryOp::F64Add => self
                .builder
                .build_float_add(lhs.into_float_value(), rhs.into_float_value(), "")?
                .into(),
            ir::BinaryOp::F64Sub => self
                .builder
                .build_float_sub(lhs.into_float_value(), rhs.into_float_value(), "")?
                .into(),
            ir::BinaryOp::F64Mul => self
                .builder
                .build_float_mul(lhs.into_float_value(), rhs.into_float_value(), "")?
                .into(),
            ir::BinaryOp::F64Div => self
                .builder
                .build_float_div(lhs.into_float_value(), rhs.into_float_value(), "")?
                .into(),
            ir::BinaryOp::F64Greater => self
                .builder
                .build_float_compare(
                    FloatPredicate::OGT,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::F64GreaterEqual => self
                .builder
                .build_float_compare(
                    FloatPredicate::OGE,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::F64Less => self
                .builder
                .build_float_compare(
                    FloatPredicate::OLT,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::F64LessEqual => self
                .builder
                .build_float_compare(
                    FloatPredicate::OLE,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::F64Equal => self
                .builder
                .build_float_compare(
                    FloatPredicate::OEQ,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::F64NotEqual => self
                .builder
                .build_float_compare(
                    FloatPredicate::ONE,
                    lhs.into_float_value(),
                    rhs.into_float_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::I64Add | ir::BinaryOp::U64Add => self
                .builder
                .build_int_add(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::I64Sub | ir::BinaryOp::U64Sub => self
                .builder
                .build_int_sub(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::I64Mul | ir::BinaryOp::U64Mul => self
                .builder
                .build_int_mul(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::I64Div => self
                .builder
                .build_int_signed_div(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::U64Div => self
                .builder
                .build_int_unsigned_div(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::I64Greater => self
                .builder
                .build_int_compare(
                    IntPredicate::SGT,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::I64GreaterEqual => self
                .builder
                .build_int_compare(
                    IntPredicate::SGE,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::I64Less => self
                .builder
                .build_int_compare(
                    IntPredicate::SLT,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::I64LessEqual => self
                .builder
                .build_int_compare(
                    IntPredicate::SLE,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::I64Or | ir::BinaryOp::U64Or => self
                .builder
                .build_or(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::I64And | ir::BinaryOp::U64And => self
                .builder
                .build_and(lhs.into_int_value(), rhs.into_int_value(), "")?
                .into(),
            ir::BinaryOp::U64Greater => self
                .builder
                .build_int_compare(
                    IntPredicate::UGT,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::U64GreaterEqual => self
                .builder
                .build_int_compare(
                    IntPredicate::UGE,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::U64Less => self
                .builder
                .build_int_compare(
                    IntPredicate::ULT,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::U64LessEqual => self
                .builder
                .build_int_compare(
                    IntPredicate::ULE,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::Equal => self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::NotEqual => self
                .builder
                .build_int_compare(
                    IntPredicate::NE,
                    lhs.into_int_value(),
                    rhs.into_int_value(),
                    "",
                )?
                .into(),
            ir::BinaryOp::Unreachable => unreachable!(),
        };
        Ok(result)
    }

    fn gen_operand(
        &mut self,
        operand: &ir::Operand,
    ) -> Result<Option<BasicValueEnum<'ctx>>, BuilderError> {
        let value = match operand {
            ir::Operand::Constant(constant) => self.gen_constant(*constant),
            ir::Operand::Place(place) => {
                let Some(ptr) = self.gen_place(place)? else {
                    return Ok(None);
                };
                let typ = self.gen_place_typ(place);
                let value = self.builder.build_load(typ, ptr, "")?;
                value.into()
            }
        };
        Ok(Some(value))
    }

    fn gen_constant(&mut self, constant: ir::Constant) -> BasicValueEnum<'ctx> {
        match constant {
            ir::Constant::Bool(x) => self
                .context
                .bool_type()
                .const_int(if x { 1 } else { 0 }, false)
                .into(),
            ir::Constant::I64(x) => self.context.i64_type().const_int(x as u64, false).into(),
            ir::Constant::U64(x) => self.context.i64_type().const_int(x, false).into(),
            ir::Constant::F64(x) => self.context.f64_type().const_float(x).into(),
            ir::Constant::Function(f) => {
                self.function(f).as_global_value().as_pointer_value().into()
            }
            ir::Constant::Closure(..) => todo!(),
        }
    }

    fn basic_block(&mut self, block: ir::BasicBlockId) -> BasicBlock<'ctx> {
        *self.basic_blocks.entry(block).or_insert_with(|| {
            let name = format!("block_{}", block.to_idx());
            self.context
                .append_basic_block(self.curr_fn_value.unwrap(), &name)
        })
    }

    fn gen_place(&mut self, place: &ir::Place) -> Result<Option<PointerValue<'ctx>>, BuilderError> {
        match place {
            ir::Place::Reg(reg) => Ok(self.gen_reg(*reg)),
            ir::Place::Field(base, index) => {
                let Some(obj) = self.gen_place(base)? else {
                    return Ok(None);
                };
                let base_typ = self.gen_place_typ(base);
                let ptr = self
                    .builder
                    .build_struct_gep(base_typ, obj, *index as u32, "")?;
                Ok(Some(ptr))
            }
            ir::Place::Index(base, index) => {
                let Some(array) = self.gen_place(base)? else {
                    return Ok(None);
                };
                let index = self.gen_operand(index)?.unwrap();
                let array_typ = self.gen_place_typ(base);
                let ptr = unsafe {
                    self.builder.build_in_bounds_gep(
                        array_typ,
                        array,
                        &[self.context.i64_type().const_zero(), index.into_int_value()],
                        "",
                    )?
                };
                Ok(Some(ptr))
            }
            ir::Place::Deref(..) => todo!(),
        }
    }

    fn gen_reg(&mut self, reg: ir::RegId) -> Option<PointerValue<'ctx>> {
        self.reg_map.get(&reg).copied()
    }

    fn define_reg(&mut self, reg: ir::RegId) -> Result<(), BuilderError> {
        let regs = self.ir.reg_maps[&self.curr_fn].clone();
        let typ = regs[reg as usize].typ;
        let layout = self.layouts.layout(typ, self.tcx);
        if layout.is_zst() {
            return Ok(());
        }
        let ty = self.gen_typ(typ);
        let ptr = self.builder.build_alloca(ty, "")?;

        if let Some(&index) = self.curr_fn_params.get(&reg) {
            let par = self.curr_fn_value.unwrap().get_nth_param(index).unwrap();
            self.builder.build_store(ptr, par)?;
        }

        let prev = self.reg_map.insert(reg, ptr);
        debug_assert!(prev.is_none());
        Ok(())
    }

    fn gen_place_typ(&mut self, place: &ir::Place) -> BasicTypeEnum<'ctx> {
        let ir_typ = self.place_typ(place);
        self.gen_typ(ir_typ)
    }

    fn place_typ(&mut self, place: &ir::Place) -> TypId {
        match place {
            ir::Place::Reg(reg) => self.ir.reg_maps[&self.curr_fn][*reg as usize].typ,
            ir::Place::Field(base, index) => {
                let index = *index as usize;
                let base = self.place_typ(base);
                match self.tcx.types.shallow_resolve(base) {
                    Typ::NamedStruct(t) => *t.fields.get_index(index).unwrap().1,
                    Typ::NamedTuple(t) => t.fields[index],
                    Typ::Tuple(t) => t[index],
                    _ => unreachable!(),
                }
            }
            ir::Place::Index(base, ..) => {
                let base = self.place_typ(base);
                match self.tcx.types.shallow_resolve(base) {
                    Typ::Array(element, ..) => *element,
                    _ => unreachable!(),
                }
            }
            _ => todo!(),
        }
    }

    fn declare_builtins(&mut self) {
        self.declare_builtin("print_f64", &[self.context.f64_type().into()]);
        self.declare_builtin("print_i64", &[self.context.i64_type().into()]);
        self.declare_builtin("print_u64", &[self.context.i64_type().into()]);
        self.declare_builtin("print_bool", &[self.context.bool_type().into()]);
        self.declare_builtin(
            "print_string",
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                self.context.i64_type().into(),
            ],
        );
        self.declare_builtin("print_obj", &[]);
        self.declare_builtin("panic", &[]);
    }

    fn declare_builtin(&mut self, name: &'static str, args: &[BasicMetadataTypeEnum<'ctx>]) {
        let typ = self.context.void_type().fn_type(args, false);
        let fun = self.module.add_function(name, typ, Some(Linkage::External));
        self.builtin_functions.insert(name, fun);
    }

    fn function(&mut self, function: ir::FunctionId) -> FunctionValue<'ctx> {
        if let Some(f) = self.functions.get(&function) {
            return *f;
        }
        let def = &self.ir.functions[&function];
        let fn_typ = self.fn_typ(def.typ);
        let name = self.interner.lookup(def.name);
        let fun = self
            .module
            .add_function(name, fn_typ, Some(Linkage::Private));
        self.functions.insert(function, fun);
        self.function_worklist.push_back(function);
        fun
    }

    fn gen_typ(&mut self, typ: TypId) -> BasicTypeEnum<'ctx> {
        match self.tcx.types.shallow_resolve(typ).clone() {
            Typ::I64 | Typ::U64 => self.context.i64_type().into(),
            Typ::F64 => self.context.f64_type().into(),
            Typ::Bool => self.context.bool_type().into(),
            Typ::Fn(..) => self.context.ptr_type(AddressSpace::default()).into(),
            Typ::NamedStruct(t) => {
                let fields: Vec<_> = t.fields.values().map(|t| self.gen_typ(*t).into()).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::Tuple(fields) => {
                let fields: Vec<_> = fields.iter().map(|t| self.gen_typ(*t).into()).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::NamedTuple(t) => {
                let fields: Vec<_> = t.fields.iter().map(|t| self.gen_typ(*t).into()).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::Array(t, len) => self.gen_typ(t).array_type(len).into(),
            Typ::String => self
                .context
                .struct_type(
                    &[
                        self.context.ptr_type(AddressSpace::default()).into(),
                        self.context.i64_type().into(),
                    ],
                    false,
                )
                .into(),
            Typ::Unit | Typ::Never => unreachable!(),
            t => todo!("{t:?}"),
        }
    }

    fn fn_typ(&mut self, typ: TypId) -> FunctionType<'ctx> {
        let Typ::Fn(f) = self.tcx.types.shallow_resolve(typ).clone() else {
            unreachable!()
        };
        let mut params = Vec::new();
        for t in f.params.iter() {
            let layout = self.layouts.layout(*t, self.tcx);
            if layout.is_zst() {
                continue;
            }
            let t = self.gen_typ(*t);
            params.push(t.into());
        }
        let ret_layout = self.layouts.layout(f.ret, self.tcx);
        if ret_layout.is_zst() {
            self.context.void_type().fn_type(&params, false)
        } else {
            let ret = self.gen_typ(f.ret);
            ret.fn_type(&params, false)
        }
    }
}
