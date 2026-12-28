use std::{collections::VecDeque, path::Path, process::Command};

use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel,
    attributes::{Attribute, AttributeLoc as Loc},
    basic_block::BasicBlock,
    builder::{Builder, BuilderError},
    context::Context,
    debug_info::{
        AsDIScope, DIFile, DIFlags, DIFlagsConstants, DIScope, DWARFEmissionKind,
        DWARFSourceLanguage, DebugInfoBuilder, debug_metadata_version,
    },
    module::{FlagBehavior, Linkage, Module},
    passes::PassBuilderOptions,
    targets::{
        CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetData, TargetMachine,
    },
    types::{BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType},
    values::{BasicValueEnum, FunctionValue, GlobalValue, PointerValue, StructValue},
};
use rustc_hash::FxHashMap;

use crate::{
    Error,
    ast::Span,
    interner::{StrId, StrInterner},
    ir,
    layout::{FieldLayout, Layout, LayoutId, Layouts},
    lines::SourceLines,
    typechecker::TyCtxt,
    types::{Typ, TypId},
};

const GC_HEAP: u16 = 1;

pub struct Codegen<'ctx, 'a> {
    ir: &'a ir::Ir,
    tcx: &'a mut TyCtxt,
    interner: &'a StrInterner,
    function_worklist: VecDeque<ir::FunctionId>,
    curr_fn: ir::BasicBlockId,
    curr_fn_value: Option<FunctionValue<'ctx>>,
    context: &'ctx Context,
    builder: Builder<'ctx>,
    module: Module<'ctx>,
    target_machine: TargetMachine,
    target_data: TargetData,
    basic_blocks: FxHashMap<ir::BasicBlockId, BasicBlock<'ctx>>,
    reg_map: FxHashMap<ir::RegId, PointerValue<'ctx>>,
    builtin_functions: FxHashMap<&'static str, FunctionValue<'ctx>>,
    functions: FxHashMap<ir::FunctionId, FunctionValue<'ctx>>,
    strings: FxHashMap<StrId, StructValue<'ctx>>,
    debug: Option<DebugInfo<'ctx>>,
    layouts: Layouts,
    layout_pointers: FxHashMap<LayoutId, GlobalValue<'ctx>>,
}

impl<'ctx, 'a> Codegen<'ctx, 'a> {
    pub fn new(
        source: &'a str,
        ir: &'a ir::Ir,
        tcx: &'a mut TyCtxt,
        interner: &'a StrInterner,
        context: &'ctx Context,
    ) -> Result<Self, Error> {
        let builder = context.create_builder();
        let module = context.create_module("main");
        let debug = if cfg!(feature = "opt") {
            None
        } else {
            Some(DebugInfo::new(&module, "test.craft", source))
        };

        Target::initialize_native(&InitializationConfig::default())
            .map_err(|e| Error::Codegen(e))?;
        let triple = TargetMachine::get_default_triple();
        let target = Target::from_triple(&triple)?;
        let target_machine = target
            .create_target_machine(
                &triple,
                "generic",
                "",
                OptimizationLevel::Default,
                RelocMode::Default,
                CodeModel::Default,
            )
            .unwrap();
        module.set_triple(&triple);
        let target_data = target_machine.get_target_data();

        Ok(Self {
            ir,
            tcx,
            interner,
            function_worklist: VecDeque::new(),
            curr_fn: ir::BasicBlockId::MAX,
            context,
            builder,
            module,
            target_machine,
            target_data,
            curr_fn_value: None,
            basic_blocks: FxHashMap::default(),
            reg_map: FxHashMap::default(),
            builtin_functions: FxHashMap::default(),
            functions: FxHashMap::default(),
            strings: FxHashMap::default(),
            debug,
            layouts: Layouts::new(),
            layout_pointers: FxHashMap::default(),
        })
    }

    pub fn generate(mut self) -> Result<(), Error> {
        if cfg!(feature = "trace") {
            println!("Running codegen");
        }
        self.declare_builtins();

        let unit_ty = self.context.struct_type(&[], false);
        let run_ty = unit_ty.fn_type(&[], false);
        let run_fn = self.module.add_function("craft_main", run_ty, None);
        run_fn.add_attribute(
            Loc::Function,
            self.context.create_string_attribute("frame-pointer", "all"),
        );
        run_fn.set_gc("statepoint-example");
        if let Some(debug) = self.debug.as_mut() {
            debug.set_function(run_fn, &self.builder);
        }
        self.gen_function(self.ir.main, run_fn)?;

        while let Some(function) = self.function_worklist.pop_front() {
            let func = self.function(function);
            if let Some(debug) = self.debug.as_mut() {
                debug.set_function(func, &self.builder);
            }
            self.curr_fn_value = Some(func);
            let def = self.ir.functions[&function];
            self.gen_function(def.entry, func)?;
        }

        if cfg!(feature = "trace") {
            println!("{}", self.module.to_string());
        }
        self.module.verify()?;

        self.optimize()?;
        self.write_to_file()?;
        Ok(())
    }

    fn optimize(&mut self) -> Result<(), Error> {
        self.module.run_passes(
            if cfg!(feature = "opt") {
                "default<O2>"
            } else {
                "mem2reg,sroa"
            },
            &self.target_machine,
            PassBuilderOptions::create(),
        )?;

        if cfg!(feature = "trace") {
            println!("After opt:");
            println!("{}", self.module.to_string());
        }

        self.module.run_passes(
            "rewrite-statepoints-for-gc",
            &self.target_machine,
            PassBuilderOptions::create(),
        )?;

        if cfg!(feature = "trace") {
            println!("After rewrite:");
            println!("{}", self.module.to_string());
        }

        Ok(())
    }

    fn write_to_file(&mut self) -> Result<(), Error> {
        std::fs::create_dir_all("target/craft").map_err(|e| Error::Codegen(e.to_string()))?;
        self.target_machine.write_to_file(
            &self.module,
            FileType::Object,
            Path::new("target/craft/main.o"),
        )?;
        self.target_machine.write_to_file(
            &self.module,
            FileType::Assembly,
            Path::new("target/craft/main.s"),
        )?;
        self.module.print_to_file("target/craft/main.ll")?;

        let out = Command::new("cargo")
            .args([
                "rustc",
                #[cfg(feature = "opt")]
                "--release",
                "-p",
                "craft-runtime",
                #[cfg(feature = "trace")]
                "--features=trace",
                "--",
                "-C",
                "link-dead-code",
            ])
            .output()
            .map_err(|e| Error::Codegen(e.to_string()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy_owned(out.stderr);
            println!("{err}");
            return Err(Error::Codegen(format!("{}", out.status)));
        }

        let binary = if cfg!(feature = "opt") {
            "target/release/craft-runtime"
        } else {
            "target/debug/craft-runtime"
        };
        let out = Command::new(binary)
            .stdout(std::io::stdout())
            .stderr(std::io::stderr())
            .output()
            .map_err(|e| Error::Codegen(e.to_string()))?;

        if !out.status.success() {
            return Err(Error::Runtime);
        }
        Ok(())
    }

    fn gen_function(
        &mut self,
        entry: ir::BasicBlockId,
        function: FunctionValue<'ctx>,
    ) -> Result<(), BuilderError> {
        self.curr_fn = entry;
        self.curr_fn_value = Some(function);
        self.define_regs(entry)?;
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
                    let unit = self.context.const_struct(&[], false);
                    self.builder.build_return(Some(&unit))?;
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
            ir::Statement::Assign { place, value, span } => {
                if let Some(debug) = self.debug.as_ref() {
                    debug.set_location(*span, self.context, &self.builder);
                }
                let ptr = self.gen_place(place)?;
                let value = self.gen_rvalue(value)?;
                self.builder.build_store(ptr, value)?;
            }
            ir::Statement::Print(operand, typ) => {
                let value = self.gen_operand(operand)?;
                match self.tcx.types.shallow_resolve(*typ) {
                    Typ::F64 => {
                        let func = self.builtin_functions["craft_print_f64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::I64 => {
                        let func = self.builtin_functions["craft_print_i64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::U64 => {
                        let func = self.builtin_functions["craft_print_u64"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::Bool => {
                        let func = self.builtin_functions["craft_print_bool"];
                        self.builder.build_call(func, &[value.into()], "")?;
                    }
                    Typ::String => {
                        let func = self.builtin_functions["craft_print_string"];
                        let value = value.into_struct_value();
                        let ptr = self.builder.build_extract_value(value, 0, "ptr").unwrap();
                        let len = self.builder.build_extract_value(value, 1, "len").unwrap();
                        self.builder
                            .build_call(func, &[ptr.into(), len.into()], "")?;
                    }
                    _ => {
                        let func = self.builtin_functions["craft_print_obj"];
                        self.builder.build_call(func, &[], "")?;
                    }
                }
            }
            ir::Statement::Panic => {
                self.builder
                    .build_call(self.builtin_functions["craft_panic"], &[], "")?;
            }
        }
        Ok(())
    }

    fn gen_rvalue(&mut self, value: &ir::RValue) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let value = match value {
            ir::RValue::Use(operand) => self.gen_operand(operand)?,
            ir::RValue::Binary { op, typ, lhs, rhs } => self.gen_binary(*op, *typ, lhs, rhs)?,
            ir::RValue::PtrEq { lhs, rhs } => {
                let lhs = self.gen_operand(lhs)?.into_pointer_value();
                let rhs = self.gen_operand(rhs)?.into_pointer_value();
                let b = &self.builder;
                let lhs = b.build_ptr_to_int(lhs, self.context.i64_type(), "")?;
                let rhs = b.build_ptr_to_int(rhs, self.context.i64_type(), "")?;
                b.build_int_compare(IntPredicate::EQ, lhs, rhs, "")?.into()
            }
            ir::RValue::StrEq { lhs, rhs } => {
                let lhs = self.gen_operand(lhs)?.into_struct_value();
                let rhs = self.gen_operand(rhs)?.into_struct_value();
                let b = &self.builder;
                let lhs = b
                    .build_extract_value(lhs, 0, "lhs_ptr")?
                    .into_pointer_value();
                let rhs = b
                    .build_extract_value(rhs, 0, "rhs_ptr")?
                    .into_pointer_value();
                let lhs = b.build_ptr_to_int(lhs, self.context.i64_type(), "")?;
                let rhs = b.build_ptr_to_int(rhs, self.context.i64_type(), "")?;
                b.build_int_compare(IntPredicate::EQ, lhs, rhs, "")?.into()
            }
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
            ir::RValue::HeapAlloc(typ) => {
                let typ = self.typ(*typ);
                let size = typ.size_of().unwrap();
                let layout = self.layout_of(typ);
                let result = self.builder.build_call(
                    self.builtin_functions["craft_alloc"],
                    &[size.into(), layout.into()],
                    "",
                )?;
                let ptr = result
                    .try_as_basic_value()
                    .basic()
                    .unwrap()
                    .into_pointer_value();
                ptr.into()
            }
            ir::RValue::HeapAllocArray { element, len } => {
                let element = self.typ(*element);
                let len = self.gen_operand(len)?;
                let stride = element.size_of().unwrap();
                let size = self
                    .builder
                    .build_int_mul(stride, len.into_int_value(), "size")?;
                let layout = self.dyn_array_layout_of(element);
                let result = self.builder.build_call(
                    self.builtin_functions["craft_alloc"],
                    &[size.into(), layout.into()],
                    "",
                )?;
                let ptr = result
                    .try_as_basic_value()
                    .basic()
                    .unwrap()
                    .into_pointer_value();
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
        global.set_linkage(Linkage::Internal);

        let i64_t = self.context.i64_type();
        let obj = self.context.const_struct(
            &[
                global.as_pointer_value().into(),
                i64_t.const_int(value.len() as u64, false).into(),
            ],
            false,
        );
        self.strings.insert(s, obj);
        Ok(obj)
    }

    fn gen_binary(
        &mut self,
        op: ir::BinaryOp,
        typ: TypId,
        lhs: &ir::Operand,
        rhs: &ir::Operand,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        let lhs = self.gen_operand(lhs)?;
        let rhs = self.gen_operand(rhs)?;
        match self.tcx.types.shallow_resolve(typ) {
            Typ::F64 => self.gen_binary_f64(op, lhs, rhs),
            Typ::I64 => self.gen_binary_i64(op, lhs, rhs),
            Typ::U64 => self.gen_binary_u64(op, lhs, rhs),
            Typ::Bool => self.gen_binary_bool(op, lhs, rhs),
            _ => unreachable!(),
        }
    }

    fn gen_binary_f64(
        &mut self,
        op: ir::BinaryOp,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        use FloatPredicate::*;
        let lhs = lhs.into_float_value();
        let rhs = rhs.into_float_value();
        let b = &self.builder;
        let value = match op {
            ir::BinaryOp::Add => b.build_float_add(lhs, rhs, "")?.into(),
            ir::BinaryOp::Sub => b.build_float_sub(lhs, rhs, "")?.into(),
            ir::BinaryOp::Mul => b.build_float_mul(lhs, rhs, "")?.into(),
            ir::BinaryOp::Div => b.build_float_div(lhs, rhs, "")?.into(),
            ir::BinaryOp::Greater => b.build_float_compare(OGT, lhs, rhs, "")?.into(),
            ir::BinaryOp::GreaterEqual => b.build_float_compare(OGE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Less => b.build_float_compare(OLT, lhs, rhs, "")?.into(),
            ir::BinaryOp::LessEqual => b.build_float_compare(OLE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Equal => b.build_float_compare(OEQ, lhs, rhs, "")?.into(),
            ir::BinaryOp::NotEqual => b.build_float_compare(ONE, lhs, rhs, "")?.into(),
            ir::BinaryOp::BitOr | ir::BinaryOp::BitAnd => unreachable!(),
        };
        Ok(value)
    }

    fn gen_binary_i64(
        &mut self,
        op: ir::BinaryOp,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        use IntPredicate::*;
        let lhs = lhs.into_int_value();
        let rhs = rhs.into_int_value();
        let b = &self.builder;
        let value = match op {
            ir::BinaryOp::Add => b.build_int_add(lhs, rhs, "")?.into(),
            ir::BinaryOp::Sub => b.build_int_sub(lhs, rhs, "")?.into(),
            ir::BinaryOp::Mul => b.build_int_mul(lhs, rhs, "")?.into(),
            ir::BinaryOp::Div => b.build_int_signed_div(lhs, rhs, "")?.into(),
            ir::BinaryOp::Greater => b.build_int_compare(SGT, lhs, rhs, "")?.into(),
            ir::BinaryOp::GreaterEqual => b.build_int_compare(SGE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Less => b.build_int_compare(SLT, lhs, rhs, "")?.into(),
            ir::BinaryOp::LessEqual => b.build_int_compare(SLE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Equal => b.build_int_compare(EQ, lhs, rhs, "")?.into(),
            ir::BinaryOp::NotEqual => b.build_int_compare(NE, lhs, rhs, "")?.into(),
            ir::BinaryOp::BitOr => b.build_or(lhs, rhs, "")?.into(),
            ir::BinaryOp::BitAnd => b.build_and(lhs, rhs, "")?.into(),
        };
        Ok(value)
    }

    fn gen_binary_u64(
        &mut self,
        op: ir::BinaryOp,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        use IntPredicate::*;
        let lhs = lhs.into_int_value();
        let rhs = rhs.into_int_value();
        let b = &self.builder;
        let value = match op {
            ir::BinaryOp::Add => b.build_int_add(lhs, rhs, "")?.into(),
            ir::BinaryOp::Sub => b.build_int_sub(lhs, rhs, "")?.into(),
            ir::BinaryOp::Mul => b.build_int_mul(lhs, rhs, "")?.into(),
            ir::BinaryOp::Div => b.build_int_unsigned_div(lhs, rhs, "")?.into(),
            ir::BinaryOp::Greater => b.build_int_compare(UGT, lhs, rhs, "")?.into(),
            ir::BinaryOp::GreaterEqual => b.build_int_compare(UGE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Less => b.build_int_compare(ULT, lhs, rhs, "")?.into(),
            ir::BinaryOp::LessEqual => b.build_int_compare(ULE, lhs, rhs, "")?.into(),
            ir::BinaryOp::Equal => b.build_int_compare(EQ, lhs, rhs, "")?.into(),
            ir::BinaryOp::NotEqual => b.build_int_compare(NE, lhs, rhs, "")?.into(),
            ir::BinaryOp::BitOr => b.build_or(lhs, rhs, "")?.into(),
            ir::BinaryOp::BitAnd => b.build_and(lhs, rhs, "")?.into(),
        };
        Ok(value)
    }

    fn gen_binary_bool(
        &mut self,
        op: ir::BinaryOp,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, BuilderError> {
        use IntPredicate::*;
        let lhs = lhs.into_int_value();
        let rhs = rhs.into_int_value();
        let b = &self.builder;
        let value = match op {
            ir::BinaryOp::Equal => b.build_int_compare(EQ, lhs, rhs, "")?.into(),
            ir::BinaryOp::NotEqual => b.build_int_compare(NE, lhs, rhs, "")?.into(),
            _ => unreachable!(),
        };
        Ok(value)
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
        };
        Ok(value)
    }

    fn basic_block(&mut self, block: ir::BasicBlockId) -> BasicBlock<'ctx> {
        *self.basic_blocks.entry(block).or_insert_with(|| {
            let name = self.ir.basic_blocks[block].name;
            self.context
                .append_basic_block(self.curr_fn_value.unwrap(), name)
        })
    }

    fn gen_place(&mut self, place: &ir::Place) -> Result<PointerValue<'ctx>, BuilderError> {
        match place {
            ir::Place::Reg(reg) => Ok(self.reg_map[reg]),
            ir::Place::Field(base, index) => {
                let obj = self.gen_place(base)?;
                let base_typ = self.gen_place_typ(base);
                self.builder
                    .build_struct_gep(base_typ, obj, *index as u32, "")
            }
            ir::Place::Index(base, index) => {
                let index = self.gen_operand(index)?;
                let array_typ = base.typ(self.tcx, &self.ir.reg_maps[&self.curr_fn]);
                match self.tcx.types.shallow_resolve(array_typ) {
                    Typ::Array(..) => {
                        let array = self.gen_place(base)?;
                        let pointee_ty = self.typ(array_typ);
                        unsafe {
                            self.builder.build_in_bounds_gep(
                                pointee_ty,
                                array,
                                &[self.context.i64_type().const_zero(), index.into_int_value()],
                                "",
                            )
                        }
                    }
                    &Typ::Ref(t) => {
                        let array = self.gen_place(&base.deref())?;
                        let pointee_ty = self.typ(t);
                        unsafe {
                            self.builder.build_in_bounds_gep(
                                pointee_ty,
                                array,
                                &[index.into_int_value()],
                                "",
                            )
                        }
                    }
                    t => unreachable!("{t:?}"),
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

    fn define_regs(&mut self, entry: ir::BasicBlockId) -> Result<(), BuilderError> {
        self.reg_map.clear();
        let block = self.basic_block(entry);
        self.builder.position_at_end(block);
        let regs = &self.ir.reg_maps[&self.curr_fn];
        for (i, r) in regs.iter().enumerate() {
            let ty = self.typ(r.typ);
            let ptr = self.builder.build_alloca(ty, "")?;
            if let Some(index) = r.param {
                let par = self.curr_fn_value.unwrap().get_nth_param(index).unwrap();
                self.builder.build_store(ptr, par)?;
            }
            let prev = self.reg_map.insert(i as ir::RegId, ptr);
            debug_assert!(prev.is_none());
        }
        Ok(())
    }

    fn gen_place_typ(&mut self, place: &ir::Place) -> BasicTypeEnum<'ctx> {
        let typ = place.typ(self.tcx, &self.ir.reg_maps[&self.curr_fn]);
        self.typ(typ)
    }

    fn declare_builtins(&mut self) {
        let i64_type = self.context.i64_type();
        self.declare_builtin("craft_print_f64", &[self.context.f64_type().into()], None);
        self.declare_builtin("craft_print_i64", &[i64_type.into()], None);
        self.declare_builtin("craft_print_u64", &[i64_type.into()], None);
        self.declare_builtin("craft_print_bool", &[self.context.bool_type().into()], None);
        self.declare_builtin(
            "craft_print_string",
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                i64_type.into(),
            ],
            None,
        );
        self.declare_builtin("craft_print_obj", &[], None);
        self.declare_builtin("craft_panic", &[], None);
        self.declare_alloc_fn();
    }

    fn declare_alloc_fn(&mut self) {
        let i64_t = self.context.i64_type();
        let ptr_t = self.context.ptr_type(AddressSpace::default());
        let typ = self
            .context
            .ptr_type(AddressSpace::from(GC_HEAP))
            .fn_type(&[i64_t.into(), ptr_t.into()], false);
        let alloc_fn = self
            .module
            .add_function("craft_alloc", typ, Some(Linkage::External));
        self.builtin_functions.insert("craft_alloc", alloc_fn);

        let set = |loc: Loc, name: &str, value: u64| {
            let name = Attribute::get_named_enum_kind_id(name);
            let attribute = self.context.create_enum_attribute(name, value);
            alloc_fn.add_attribute(loc, attribute);
        };
        set(Loc::Return, "noalias", 0);
        set(Loc::Function, "nounwind", 0);
        set(Loc::Function, "willreturn", 0);
        set(Loc::Function, "allocsize", (0u64 << 32) | (u32::MAX as u64));
        set(Loc::Function, "allockind", 1 | 8);
    }

    fn declare_builtin(
        &mut self,
        name: &'static str,
        args: &[BasicMetadataTypeEnum<'ctx>],
        ret: Option<BasicTypeEnum<'ctx>>,
    ) {
        let fn_typ = if let Some(ret) = ret {
            ret.fn_type(args, false)
        } else {
            self.context.void_type().fn_type(args, false)
        };
        let fun = self
            .module
            .add_function(name, fn_typ, Some(Linkage::External));
        let gc_leaf = self.context.create_string_attribute("gc-leaf-function", "");
        fun.add_attribute(Loc::Function, gc_leaf);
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
            .add_function(name, fn_typ, Some(Linkage::Internal));
        fun.add_attribute(
            Loc::Function,
            self.context.create_string_attribute("frame-pointer", "all"),
        );
        fun.set_gc("statepoint-example");
        self.functions.insert(function, fun);
        self.function_worklist.push_back(function);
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
            Typ::DynArray(..) => self
                .context
                .struct_type(
                    &[
                        self.context.ptr_type(AddressSpace::from(GC_HEAP)).into(),
                        self.context.i64_type().into(),
                    ],
                    false,
                )
                .into(),
            Typ::Ref(..) => self.context.ptr_type(AddressSpace::from(GC_HEAP)).into(),
            Typ::Unknown(..) | Typ::TypeParam(..) | Typ::Closure(..) => unreachable!(),
        }
    }

    fn fn_typ(&mut self, typ: TypId) -> FunctionType<'ctx> {
        let Typ::Fn(f) = self.tcx.types.shallow_resolve(typ).clone() else {
            unreachable!()
        };
        let params: Vec<_> = f.params.iter().map(|x| self.typ(*x).into()).collect();
        let ret = self.typ(f.ret);
        ret.fn_type(&params, false)
    }

    fn layout_of(&mut self, typ: BasicTypeEnum<'ctx>) -> PointerValue<'ctx> {
        let id = self.layouts.of(typ, &self.target_data);
        self.to_layout_pointer(id)
    }

    fn dyn_array_layout_of(&mut self, element: BasicTypeEnum<'ctx>) -> PointerValue<'ctx> {
        let elem = self.layouts.of(element, &self.target_data);
        let stride = self.target_data.get_abi_size(&element);
        let id = self.layouts.dyn_array(elem, stride);
        self.to_layout_pointer(id)
    }

    fn to_layout_pointer(&mut self, layout: LayoutId) -> PointerValue<'ctx> {
        if let Some(g) = self.layout_pointers.get(&layout) {
            return g.as_pointer_value();
        }

        let layout_value = self.layout_value(layout);
        let global = self
            .module
            .add_global(layout_value.get_type(), None, "layout");
        global.set_linkage(Linkage::Private);
        global.set_initializer(&layout_value);
        self.layout_pointers.insert(layout, global);
        global.as_pointer_value()
    }

    fn layout_value(&mut self, layout: LayoutId) -> StructValue<'ctx> {
        let (tag, payload) = match self.layouts.get(layout).clone() {
            Layout::Scalar => (0, self.scalar_layout()),
            Layout::Ref => (1, self.ref_layout()),
            Layout::Struct { fields } => (2, self.struct_layout(&fields)),
            Layout::Array { elem, stride, len } => (3, self.array_layout(elem, stride, len)),
            Layout::DynArray { elem, stride } => (4, self.dyn_array_layout(elem, stride)),
        };
        let tag = self.context.i32_type().const_int(tag, false);
        self.context
            .const_struct(&[tag.into(), payload.into()], false)
    }

    fn scalar_layout(&mut self) -> StructValue<'ctx> {
        let i64_t = self.context.i64_type();
        let ptr_t = self.context.ptr_type(AddressSpace::default());
        self.context.const_struct(
            &[
                ptr_t.const_null().into(),
                i64_t.const_zero().into(),
                i64_t.const_zero().into(),
            ],
            false,
        )
    }

    fn ref_layout(&mut self) -> StructValue<'ctx> {
        let i64_t = self.context.i64_type();
        let ptr_t = self.context.ptr_type(AddressSpace::default());
        self.context.const_struct(
            &[
                ptr_t.const_null().into(),
                i64_t.const_zero().into(),
                i64_t.const_zero().into(),
            ],
            false,
        )
    }

    fn struct_layout(&mut self, fields: &[FieldLayout]) -> StructValue<'ctx> {
        let i64_t = self.context.i64_type();
        let ptr_t = self.context.ptr_type(AddressSpace::default());
        let field_t = self
            .context
            .struct_type(&[i64_t.into(), ptr_t.into()], false);
        let len = i64_t.const_int(fields.len() as u64, false);
        let fields: Vec<_> = fields
            .iter()
            .map(|f| {
                let offset = i64_t.const_int(f.offset, false);
                let layout = self.to_layout_pointer(f.layout);
                self.context
                    .const_struct(&[offset.into(), layout.into()], false)
            })
            .collect();
        let fields = field_t.const_array(&fields);
        let global = self.module.add_global(fields.get_type(), None, "fields");
        global.set_initializer(&fields);
        global.set_linkage(Linkage::Private);
        let fields_ptr = global.as_pointer_value();
        self.context.const_struct(
            &[fields_ptr.into(), len.into(), i64_t.const_zero().into()],
            false,
        )
    }

    fn array_layout(&mut self, elem: LayoutId, stride: u64, len: u64) -> StructValue<'ctx> {
        let i64_t = self.context.i64_type();
        let elem = self.to_layout_pointer(elem);
        self.context.const_struct(
            &[
                elem.into(),
                i64_t.const_int(stride, false).into(),
                i64_t.const_int(len, false).into(),
            ],
            false,
        )
    }

    fn dyn_array_layout(&mut self, elem: LayoutId, stride: u64) -> StructValue<'ctx> {
        let i64_t = self.context.i64_type();
        let elem = self.to_layout_pointer(elem);
        self.context.const_struct(
            &[
                elem.into(),
                i64_t.const_int(stride, false).into(),
                i64_t.const_zero().into(),
            ],
            false,
        )
    }
}

pub struct DebugInfo<'a> {
    debug: DebugInfoBuilder<'a>,
    file: DIFile<'a>,
    scope: Option<DIScope<'a>>,
    lines: SourceLines,
}

impl<'a> DebugInfo<'a> {
    pub fn new(module: &Module<'a>, file_name: &str, source: &str) -> Self {
        let ctx = module.get_context();
        let version = ctx
            .i32_type()
            .const_int(debug_metadata_version() as u64, false);
        module.add_basic_value_flag("Debug Info Version", FlagBehavior::Warning, version);

        let (debug, comp_unit) = module.create_debug_info_builder(
            true,
            DWARFSourceLanguage::Rust,
            file_name,
            std::env::current_dir().unwrap().to_str().unwrap(),
            "craftc",
            false,
            "",
            0,
            "",
            DWARFEmissionKind::LineTablesOnly,
            0,
            false,
            false,
            "",
            "",
        );
        let file = comp_unit.get_file();
        Self {
            debug,
            file,
            scope: None,
            lines: SourceLines::new(source),
        }
    }

    fn set_function(&mut self, fun: FunctionValue, builder: &Builder) {
        let fun_typ = self
            .debug
            .create_subroutine_type(self.file, None, &[], DIFlags::PUBLIC);
        let subprogram = self.debug.create_function(
            self.file.as_debug_info_scope(),
            fun.get_name().to_str().unwrap(),
            None,
            self.file,
            1,
            fun_typ,
            true,
            true,
            1,
            DIFlags::PUBLIC,
            false,
        );
        fun.set_subprogram(subprogram);
        self.scope = Some(subprogram.as_debug_info_scope());
        builder.unset_current_debug_location();
    }

    fn set_location(&self, span: Span, context: &Context, builder: &Builder) {
        let (line, col) = self.lines.line_col(span.start as usize);
        let loc = self.debug.create_debug_location(
            context,
            line as u32 + 1,
            col as u32,
            self.scope.unwrap(),
            None,
        );
        builder.set_current_debug_location(loc);
    }
}
