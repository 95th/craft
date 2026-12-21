use std::collections::VecDeque;

use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel,
    attributes::{Attribute, AttributeLoc},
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
    types::{Typ, TypId},
};

const GC_HEAP: u16 = 1;

pub struct Codegen<'ctx, 'a> {
    ir: &'a ir::Ir,
    tcx: &'a mut TyCtxt,
    interner: &'a StrInterner,
    function_worklist: VecDeque<ir::FunctionId>,
    closure_worklist: VecDeque<ir::ClosureId>,
    curr_fn: ir::BasicBlockId,
    curr_fn_value: Option<FunctionValue<'ctx>>,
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
            function_worklist: VecDeque::new(),
            closure_worklist: VecDeque::new(),
            curr_fn: ir::BasicBlockId::MAX,
            context,
            builder,
            module,
            curr_fn_value: None,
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
        self.gen_function(self.ir.main, main_fn)?;

        while !self.function_worklist.is_empty() || !self.closure_worklist.is_empty() {
            while let Some(function) = self.function_worklist.pop_front() {
                let func = self.function(function);
                self.curr_fn_value = Some(func);
                let def = self.ir.functions[&function];
                self.gen_function(def.entry, func)?;
            }

            while let Some(closure) = self.closure_worklist.pop_front() {
                let func = self.closure(closure);
                self.curr_fn_value = Some(func);
                let def = self.ir.closures[&closure];
                self.gen_function(def.entry, func)?;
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

    fn gen_function(
        &mut self,
        entry: ir::BasicBlockId,
        function: FunctionValue<'ctx>,
    ) -> Result<(), BuilderError> {
        self.reg_map.clear();
        self.curr_fn = entry;
        self.curr_fn_value = Some(function);
        let blocks = self.ir.reachable_reverse_postorder(entry);
        if cfg!(feature = "trace") {
            println!("Block order for {entry:?}: {blocks:?}");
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
                let cond = self.gen_operand(cond)?.into_int_value();
                let then_block = self.basic_block(then_block);
                let else_block = self.basic_block(else_block);
                self.builder
                    .build_conditional_branch(cond, then_block, else_block)?;
            }
            ir::Terminator::Return(ref value) => {
                if let Some(value) = value {
                    let value = self.gen_operand(value)?;
                    self.builder.build_return(Some(&value))?;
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
                let ptr = self.gen_place(place)?;
                let value = self.gen_rvalue(value)?;
                self.builder.build_store(ptr, value)?;
            }
            ir::Statement::Print(operand, typ) => {
                let value = self.gen_operand(operand)?;
                match self.tcx.types.shallow_resolve(*typ) {
                    Typ::F64 => {
                        let func = self.builtin_functions["print_f64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::I64 => {
                        let func = self.builtin_functions["print_i64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::U64 => {
                        let func = self.builtin_functions["print_u64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::Bool => {
                        let func = self.builtin_functions["print_bool"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::String => {
                        let func = self.builtin_functions["print_string"];
                        let value = value.into_struct_value();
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

    fn gen_rvalue(&mut self, value: &ir::RValue) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let value = match value {
            ir::RValue::Use(operand) => self.gen_operand(operand)?,
            ir::RValue::Binary { op, lhs, rhs } => self.gen_binary(*op, lhs, rhs)?,
            ir::RValue::Not(operand) => {
                let value = self.gen_operand(operand)?;
                self.builder.build_not(value.into_int_value(), "")?.into()
            }
            ir::RValue::F64Neg(operand) => {
                let value = self.gen_operand(operand)?;
                self.builder
                    .build_float_neg(value.into_float_value(), "")?
                    .into()
            }
            ir::RValue::I64Neg(operand) => {
                let value = self.gen_operand(operand)?;
                self.builder
                    .build_int_neg(value.into_int_value(), "")?
                    .into()
            }
            ir::RValue::String(s) => self.gen_string(*s)?.into(),
            ir::RValue::HeapAlloc(operand) => {
                let value = self.gen_operand(operand)?;
                let size = value.get_type().size_of().unwrap();
                let result =
                    self.builder
                        .build_call(self.builtin_functions["alloc"], &[size.into()], "")?;
                let ptr = result
                    .try_as_basic_value()
                    .basic()
                    .unwrap()
                    .into_pointer_value();
                self.builder.build_store(ptr, value)?;
                ptr.into()
            }
            ir::RValue::Call {
                callee,
                callee_typ,
                args,
                ..
            } => {
                let mut func = self.gen_operand(callee)?;
                let mut arg_list = Vec::new();
                if func.is_struct_value() {
                    let f = func.into_struct_value();
                    func = self.builder.build_extract_value(f, 0, "ptr")?;
                    let env = self.builder.build_extract_value(f, 1, "env")?;
                    arg_list.push(env.into());
                }
                for arg in args {
                    let arg = self.gen_operand(arg)?;
                    arg_list.push(arg.into());
                }
                let fun_typ = self.fn_typ(*callee_typ);
                let result = self.builder.build_indirect_call(
                    fun_typ,
                    func.into_pointer_value(),
                    &arg_list,
                    "",
                )?;
                result.try_as_basic_value().basic().unwrap()
            }
            ir::RValue::CallDirect { function, args } => {
                let f = self.function(*function);
                let mut arg_list = Vec::new();
                for arg in args {
                    let arg = self.gen_operand(arg)?;
                    arg_list.push(arg.into());
                }
                let result = self.builder.build_call(f, &arg_list, "")?;
                result.try_as_basic_value().basic().unwrap()
            }
        };
        Ok(value)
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

    fn gen_operand(&mut self, operand: &ir::Operand) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let value = match operand {
            ir::Operand::Constant(constant) => self.gen_constant(*constant)?,
            ir::Operand::Place(place) => {
                let typ = self.gen_place_typ(place);
                let ptr = self.gen_place(place)?;
                let value = self.builder.build_load(typ, ptr, "")?;
                value.into()
            }
        };
        Ok(value)
    }

    fn gen_constant(
        &mut self,
        constant: ir::Constant,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let value = match constant {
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
            ir::Constant::Closure(f) => self.closure(f).as_global_value().as_pointer_value().into(),
        };
        Ok(value)
    }

    fn basic_block(&mut self, block: ir::BasicBlockId) -> BasicBlock<'ctx> {
        *self.basic_blocks.entry(block).or_insert_with(|| {
            let name = format!("block_{}", block.to_idx());
            self.context
                .append_basic_block(self.curr_fn_value.unwrap(), &name)
        })
    }

    fn gen_place(&mut self, place: &ir::Place) -> Result<PointerValue<'ctx>, BuilderError> {
        match place {
            ir::Place::Reg(reg) => self.gen_reg(*reg),
            ir::Place::Field(base, index) => {
                let obj = self.gen_place(base)?;
                let base_typ = self.gen_place_typ(base);
                self.builder
                    .build_struct_gep(base_typ, obj, *index as u32, "")
            }
            ir::Place::Index(base, index) => {
                let array = self.gen_place(base)?;
                let index = self.gen_operand(index)?;
                let array_typ = self.gen_place_typ(base);
                unsafe {
                    self.builder.build_in_bounds_gep(
                        array_typ,
                        array,
                        &[self.context.i64_type().const_zero(), index.into_int_value()],
                        "",
                    )
                }
            }
            ir::Place::Deref(inner) => {
                let typ = self.gen_place_typ(inner);
                let ptr = self.gen_place(inner)?;
                let value = self.builder.build_load(typ, ptr, "")?;
                Ok(value.into_pointer_value())
            }
        }
    }

    fn gen_reg(&mut self, reg: ir::RegId) -> Result<PointerValue<'ctx>, BuilderError> {
        Ok(self.reg_map[&reg])
    }

    fn define_reg(&mut self, reg: ir::RegId) -> Result<(), BuilderError> {
        let r = &self.ir.reg_maps[&self.curr_fn][reg as usize];
        let ty = self.typ(r.typ);
        let ptr = self.builder.build_alloca(ty, "")?;

        if let Some(index) = r.param {
            let par = self.curr_fn_value.unwrap().get_nth_param(index).unwrap();
            self.builder.build_store(ptr, par)?;
        }

        let prev = self.reg_map.insert(reg, ptr);
        debug_assert!(prev.is_none());
        Ok(())
    }

    fn gen_place_typ(&mut self, place: &ir::Place) -> BasicTypeEnum<'ctx> {
        let typ = self.place_typ(place);
        self.typ(typ)
    }

    fn place_typ(&mut self, place: &ir::Place) -> TypId {
        match place {
            ir::Place::Reg(reg) => self.ir.reg_maps[&self.curr_fn][*reg as usize].typ,
            ir::Place::Field(base, index) => {
                let base = self.place_typ(base);
                let index = *index as usize;
                match self.tcx.types.shallow_resolve(base).clone() {
                    Typ::NamedStruct(t) => *t.fields.get_index(index).unwrap().1,
                    Typ::NamedTuple(t) => t.fields[index],
                    Typ::Tuple(fields) => fields[index],
                    Typ::Closure(.., captures) => match index {
                        0 => self.tcx.types.reference(self.tcx.types.unit),
                        1 => self
                            .tcx
                            .types
                            .tuple(captures.iter().map(|(_, t)| *t).collect()),
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                }
            }
            ir::Place::Index(base, ..) => {
                let base = self.place_typ(base);
                match self.tcx.types.shallow_resolve(base) {
                    Typ::Array(elem, ..) => *elem,
                    _ => unreachable!(),
                }
            }
            ir::Place::Deref(base) => {
                let base = self.place_typ(base);
                match self.tcx.types.shallow_resolve(base) {
                    Typ::Ref(inner) => *inner,
                    _ => unreachable!(),
                }
            }
        }
    }

    fn declare_builtins(&mut self) {
        let i64_type = self.context.i64_type();
        self.declare_builtin("print_f64", &[self.context.f64_type().into()]);
        self.declare_builtin("print_i64", &[i64_type.into()]);
        self.declare_builtin("print_u64", &[i64_type.into()]);
        self.declare_builtin("print_bool", &[self.context.bool_type().into()]);
        self.declare_builtin(
            "print_string",
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                i64_type.into(),
            ],
        );
        self.declare_builtin("print_obj", &[]);
        self.declare_builtin("panic", &[]);
        self.declare_alloc_fn();
    }

    fn declare_alloc_fn(&mut self) {
        let typ = self
            .context
            .ptr_type(AddressSpace::from(GC_HEAP))
            .fn_type(&[self.context.i64_type().into()], false);
        let alloc_fn = self
            .module
            .add_function("alloc", typ, Some(Linkage::External));
        self.builtin_functions.insert("alloc", alloc_fn);

        let kind = |name: &str| Attribute::get_named_enum_kind_id(name);
        alloc_fn.add_attribute(
            AttributeLoc::Return,
            self.context.create_enum_attribute(kind("noalias"), 0),
        );
        alloc_fn.add_attribute(
            AttributeLoc::Function,
            self.context.create_enum_attribute(kind("nounwind"), 0),
        );
        alloc_fn.add_attribute(
            AttributeLoc::Function,
            self.context.create_enum_attribute(kind("willreturn"), 0),
        );
        alloc_fn.add_attribute(
            AttributeLoc::Function,
            self.context
                .create_enum_attribute(kind("allocsize"), (0u64 << 32) | (u32::MAX as u64)),
        );
        alloc_fn.add_attribute(
            AttributeLoc::Function,
            self.context.create_enum_attribute(kind("allockind"), 1 | 8),
        );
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
        let Typ::Fn(f) = self.tcx.types.shallow_resolve(def.typ).clone() else {
            unreachable!()
        };
        let params: Vec<_> = f.params.iter().map(|t| self.typ(*t).into()).collect();
        let ret = self.typ(f.ret);
        let fn_typ = ret.fn_type(&params, false);
        let name = self.interner.lookup(def.name);
        let fun = self
            .module
            .add_function(name, fn_typ, Some(Linkage::Private));
        self.functions.insert(function, fun);
        self.function_worklist.push_back(function);
        fun
    }

    fn closure(&mut self, closure: ir::ClosureId) -> FunctionValue<'ctx> {
        if let Some(f) = self.closures.get(&closure) {
            return *f;
        }
        let def = &self.ir.closures[&closure];
        let Typ::Closure(f, .., captures) = self.tcx.types.shallow_resolve(def.typ).clone() else {
            unreachable!()
        };
        let mut params: Vec<_> = f.params.iter().map(|t| self.typ(*t).into()).collect();
        if !captures.is_empty() {
            let env_typ = self
                .tcx
                .types
                .tuple(captures.iter().map(|(_, t)| *t).collect());
            let env_typ = self.typ(env_typ);
            params.insert(0, env_typ.into());
        }
        let ret = self.typ(f.ret);
        let fn_typ = ret.fn_type(&params, false);
        let name = self.interner.lookup(def.name);
        let fun = self
            .module
            .add_function(name, fn_typ, Some(Linkage::Private));
        self.closures.insert(closure, fun);
        self.closure_worklist.push_back(closure);
        fun
    }

    fn typ(&mut self, typ: TypId) -> BasicTypeEnum<'ctx> {
        match self.tcx.types.shallow_resolve(typ).clone() {
            Typ::I64 | Typ::U64 => self.context.i64_type().into(),
            Typ::F64 => self.context.f64_type().into(),
            Typ::Bool => self.context.bool_type().into(),
            Typ::Fn(..) => self.context.ptr_type(AddressSpace::default()).into(),
            Typ::Unit | Typ::Never => self.context.struct_type(&[], false).into(),
            Typ::NamedStruct(t) => {
                let fields: Vec<_> = t.fields.values().map(|t| self.typ(*t)).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::Tuple(fields) => {
                let fields: Vec<_> = fields.iter().map(|t| self.typ(*t)).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::NamedTuple(t) => {
                let fields: Vec<_> = t.fields.iter().map(|t| self.typ(*t)).collect();
                self.context.struct_type(&fields, false).into()
            }
            Typ::Array(t, len) => self.typ(t).array_type(len).into(),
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
            Typ::Closure(.., captures) => {
                let fn_ptr = self.context.ptr_type(AddressSpace::default());
                if captures.is_empty() {
                    return fn_ptr.into();
                }
                let env_fields: Vec<_> = captures.iter().map(|(_, t)| self.typ(*t)).collect();
                let env_typ = self.context.struct_type(&env_fields, false);

                self.context
                    .struct_type(&[fn_ptr.into(), env_typ.into()], false)
                    .into()
            }
            Typ::Ref(..) => self.context.ptr_type(AddressSpace::from(GC_HEAP)).into(),
            Typ::Unknown(..) | Typ::TypeParam(..) => unreachable!(),
        }
    }

    fn fn_typ(&mut self, typ: TypId) -> FunctionType<'ctx> {
        let f = match self.tcx.types.shallow_resolve(typ).clone() {
            Typ::Fn(f) => f,
            Typ::Closure(f, ..) => f,
            _ => unreachable!(),
        };
        let params: Vec<_> = f.params.iter().map(|x| self.typ(*x).into()).collect();
        let ret = self.typ(f.ret);
        ret.fn_type(&params, false)
    }
}
