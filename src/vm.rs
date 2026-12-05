use bitvec::vec::BitVec;
use rustc_hash::FxHashMap;

use crate::{
    Error,
    chunk::{Code, Opcode},
    heap::{GcRoot, Heap},
};

const TRUE: u64 = 1;
const FALSE: u64 = 0;

#[derive(Clone, Copy)]
#[repr(transparent)]
struct Reg(u16);

struct CallFrame {
    ip: *const u8,
    sp: usize,
    size: u16,
}

impl CallFrame {
    fn new(code: &[u8], function: usize, sp: usize) -> Self {
        let mut frame = Self {
            ip: unsafe { code.as_ptr().add(function) },
            sp,
            size: 0,
        };
        let instr = frame.instr();
        debug_assert_eq!(instr, Opcode::FnStart);
        frame.size = frame.u16();
        frame
    }

    fn instr(&mut self) -> Opcode {
        unsafe { std::mem::transmute(self.u8()) }
    }

    fn u8(&mut self) -> u8 {
        unsafe {
            let x = *self.ip;
            self.ip = self.ip.add(1);
            x
        }
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        unsafe {
            let bytes = *(self.ip as *const [u8; N]);
            self.ip = self.ip.add(N);
            bytes
        }
    }

    fn u16(&mut self) -> u16 {
        u16::from_ne_bytes(self.array())
    }

    fn reg(&mut self) -> Reg {
        Reg(self.u16())
    }

    fn i32(&mut self) -> i32 {
        i32::from_ne_bytes(self.array())
    }

    fn u32(&mut self) -> u32 {
        u32::from_ne_bytes(self.array())
    }

    fn u64(&mut self) -> u64 {
        u64::from_ne_bytes(self.array())
    }

    fn jump(&mut self, offset: i32) {
        unsafe {
            self.ip = self.ip.offset(offset as isize);
        }
    }
}

macro_rules! cast {
    ($expr:expr, $t:ident) => {
        $t::from_ne_bytes($expr.to_ne_bytes())
    };
}

pub struct VM {
    code: Vec<u8>,
    stack: Vec<u64>,
    heap: Heap,
    frame: CallFrame,
    frames: Vec<CallFrame>,
    string_pool: FxHashMap<usize, u64>,
    safepoints: FxHashMap<usize, BitVec>,
}

impl VM {
    pub fn new(code: Code) -> Self {
        let (code, layouts, safepoints) = code.into_parts();
        let frame = CallFrame::new(&code, 0, 0);
        Self {
            stack: vec![0; frame.size as usize],
            frame,
            frames: Vec::new(),
            code,
            heap: Heap::new(layouts),
            safepoints,
            string_pool: FxHashMap::default(),
        }
    }

    #[inline(never)]
    pub fn run(&mut self) -> Result<(), Error> {
        loop {
            let instr = self.frame.instr();
            match instr {
                Opcode::Const => {
                    let dest = self.frame.reg();
                    let value = self.frame.u64();
                    self.store(dest, value);
                }
                Opcode::String => {
                    let dest = self.frame.reg();
                    let index = self.frame.u64() as usize;
                    let obj = if let Some(&obj) = self.string_pool.get(&index) {
                        obj
                    } else {
                        let len = self.code[index..].first_chunk().unwrap();
                        let len = u32::from_ne_bytes(*len) as usize;
                        self.reserve_heap(len);
                        let index = index + 4;
                        let data = &self.code[index..index + len];
                        let obj = self.heap.alloc_string(data);
                        obj as u64
                    };
                    self.store(dest, obj);
                }
                Opcode::Call => {
                    let callee = self.frame.reg();
                    let arg_count = self.frame.u8() as usize;
                    let function_obj = self.load(callee) as usize;
                    let function = self.heap.get_field(function_obj, 0);
                    let len = self.heap.get_len(function_obj) as usize;
                    if len == 1 {
                        self.call(callee, function);
                    } else {
                        let sp = self.frame.sp + callee.0 as usize;
                        self.frames.push(std::mem::replace(
                            &mut self.frame,
                            CallFrame::new(&self.code, function as usize, sp),
                        ));
                        if self.stack.len() < sp + self.frame.size as usize {
                            self.stack.resize(sp + self.frame.size as usize, 0);
                        }
                        for i in 1..len {
                            self.stack[sp + arg_count + i] = self.heap.get_field(function_obj, i);
                        }
                    }
                }
                Opcode::CallI => {
                    let dest = self.frame.reg();
                    let function = self.frame.u32() as u64;
                    self.call(dest, function);
                }
                Opcode::JumpIfTrue => {
                    let cond = self.frame.reg();
                    let offset = self.frame.i32();
                    let cond = self.load(cond);
                    if cond == TRUE {
                        self.frame.jump(offset);
                    }
                }
                Opcode::JumpIfFalse => {
                    let cond = self.frame.reg();
                    let offset = self.frame.i32();
                    let cond = self.load(cond);
                    if cond == FALSE {
                        self.frame.jump(offset);
                    }
                }
                Opcode::Jump => {
                    let offset = self.frame.i32();
                    self.frame.jump(offset);
                }
                Opcode::Struct => {
                    let layout = self.frame.u16();
                    let dest = self.frame.reg();
                    let first = self.frame.reg();
                    let count = self.frame.u8();
                    self.reserve_heap(count as usize * 8);
                    let i = self.frame.sp + first.0 as usize;
                    let args = &self.stack[i..i + count as usize];
                    let obj = self.heap.alloc_struct(args, layout);
                    self.store(dest, obj as u64);
                }
                Opcode::RepeatStruct => {
                    let layout = self.frame.u16();
                    let dest = self.frame.reg();
                    let value = self.frame.reg();
                    let count = self.frame.reg();
                    let count = self.load(count) as usize;
                    self.reserve_heap(count * 8);
                    let value = self.load(value);
                    let data = vec![value; count];
                    let obj = self.heap.alloc_struct(&data, layout);
                    self.store(dest, obj as u64);
                }
                Opcode::GetStructProperty => {
                    let dest = self.frame.reg();
                    let obj = self.frame.reg();
                    let index = self.frame.u8();
                    let obj = self.load(obj) as usize;
                    let value = self.heap.get_field(obj, index as usize);
                    self.store(dest, value);
                }
                Opcode::SetStructProperty => {
                    let obj = self.frame.reg();
                    let index = self.frame.u8();
                    let value = self.frame.reg();
                    let obj = self.load(obj) as usize;
                    let value = self.load(value);
                    self.heap.set_field(obj, index as usize, value);
                }
                Opcode::GetStructLen => {
                    let dest = self.frame.reg();
                    let obj = self.frame.reg();
                    let obj = self.load(obj) as usize;
                    let value = self.heap.get_len(obj) as u64;
                    self.store(dest, value);
                }
                Opcode::GetStructIndex => {
                    let dest = self.frame.reg();
                    let obj = self.frame.reg();
                    let index = self.frame.reg();
                    let obj = self.load(obj) as usize;
                    let index = self.load(index) as usize;
                    if let Some(value) = self.heap.get_index(obj, index) {
                        self.store(dest, value);
                    } else {
                        eprintln!("Array index out of bounds");
                        return Err(Error::Runtime);
                    }
                }
                Opcode::SetStructIndex => {
                    let obj = self.frame.reg();
                    let index = self.frame.reg();
                    let value = self.frame.reg();
                    let obj = self.load(obj) as usize;
                    let index = self.load(index) as usize;
                    let value = self.load(value);
                    if !self.heap.set_index(obj, index, value) {
                        eprintln!("Array index out of bounds");
                        return Err(Error::Runtime);
                    }
                }
                Opcode::Return => {
                    if let Some(frame) = self.frames.pop() {
                        self.frame = frame;
                    } else {
                        return Ok(());
                    }
                }
                Opcode::PrintF64 => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    let value = f64::from_bits(value);
                    println!("{value}");
                }
                Opcode::PrintI64 => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    let value = cast!(value, i64);
                    println!("{value}");
                }
                Opcode::PrintU64 => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    println!("{value}");
                }
                Opcode::PrintString => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    let bytes = self.heap.data(value as usize);
                    let value = std::str::from_utf8(bytes).unwrap();
                    println!("{value}");
                }
                Opcode::PrintBool => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    println!("{}", value == TRUE);
                }
                Opcode::PrintObj => {
                    self.frame.reg();
                    println!("<object>");
                }
                Opcode::Assert => {
                    let reg = self.frame.reg();
                    let value = self.load(reg);
                    if value != TRUE {
                        println!("assertion failed!");
                        return Err(Error::Runtime);
                    }
                }
                Opcode::Copy => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let value = self.load(src);
                    self.store(dest, value);
                }
                Opcode::Not => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let value = self.load(src);
                    self.store(dest, (value == FALSE) as u64);
                }
                Opcode::F64Neg => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let value = self.load(src);
                    let value = -f64::from_bits(value);
                    self.store(dest, value.to_bits());
                }
                Opcode::I64Neg => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let value = self.load(src);
                    let value = cast!(value, i64).wrapping_neg();
                    self.store(dest, cast!(value, u64));
                }
                Opcode::Equal => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs == rhs;
                    self.store(dest, value as u64);
                }
                Opcode::NotEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs != rhs;
                    self.store(dest, value as u64);
                }
                Opcode::F64Add => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) + f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64Sub => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) - f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64Mul => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) * f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64Div => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) / f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64Greater => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) > f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) >= f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) < f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) <= f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64Equal => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) == f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64NotEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) != f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::I64Add => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64).wrapping_add(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64Sub => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64).wrapping_sub(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64Mul => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64).wrapping_mul(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64Div => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let rhs = cast!(rhs, i64);
                    if rhs == 0 {
                        eprintln!("Divide by zero");
                        return Err(Error::Runtime);
                    }
                    let value = cast!(lhs, i64).wrapping_div(rhs);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64Greater => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) > cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) >= cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) < cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) <= cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64Or => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) | cast!(rhs, i64);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64And => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) & cast!(rhs, i64);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::U64Add => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs.wrapping_add(rhs);
                    self.store(dest, value);
                }
                Opcode::U64Sub => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs.wrapping_sub(rhs);
                    self.store(dest, value);
                }
                Opcode::U64Mul => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs.wrapping_mul(rhs);
                    self.store(dest, value);
                }
                Opcode::U64Div => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    if rhs == 0 {
                        eprintln!("Divide by zero");
                        return Err(Error::Runtime);
                    }
                    let value = lhs.wrapping_div(rhs);
                    self.store(dest, value);
                }
                Opcode::U64Greater => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs > rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs >= rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs < rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs <= rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64Or => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs | rhs;
                    self.store(dest, value);
                }
                Opcode::U64And => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs & rhs;
                    self.store(dest, value);
                }
                Opcode::EqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs == rhs;
                    self.store(dest, value as u64);
                }
                Opcode::NotEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs != rhs;
                    self.store(dest, value as u64);
                }
                Opcode::F64AddI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) + f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64SubI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) - f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64MulI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) * f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64DivI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) / f64::from_bits(rhs);
                    self.store(dest, value.to_bits());
                }
                Opcode::F64GreaterI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) > f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) >= f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) < f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) <= f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64EqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) == f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::F64NotEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) != f64::from_bits(rhs);
                    self.store(dest, value as u64);
                }
                Opcode::I64AddI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64).wrapping_add(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64SubI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64).wrapping_sub(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64MulI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64).wrapping_mul(cast!(rhs, i64));
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64DivI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let rhs = cast!(rhs, i64);
                    if rhs == 0 {
                        eprintln!("Divide by zero");
                        return Err(Error::Runtime);
                    }
                    let value = cast!(lhs, i64).wrapping_div(rhs);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64GreaterI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) > cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) >= cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) < cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) <= cast!(rhs, i64);
                    self.store(dest, value as u64);
                }
                Opcode::I64OrI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) | cast!(rhs, i64);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::I64AndI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) & cast!(rhs, i64);
                    self.store(dest, cast!(value, u64));
                }
                Opcode::U64AddI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs.wrapping_add(rhs);
                    self.store(dest, value);
                }
                Opcode::U64SubI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs.wrapping_sub(rhs);
                    self.store(dest, value);
                }
                Opcode::U64MulI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs.wrapping_mul(rhs);
                    self.store(dest, value);
                }
                Opcode::U64DivI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    if rhs == 0 {
                        eprintln!("Divide by zero");
                        return Err(Error::Runtime);
                    }
                    let value = lhs.wrapping_div(rhs);
                    self.store(dest, value);
                }
                Opcode::U64GreaterI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs > rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs >= rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs < rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs <= rhs;
                    self.store(dest, value as u64);
                }
                Opcode::U64OrI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs | rhs;
                    self.store(dest, value);
                }
                Opcode::U64AndI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs & rhs;
                    self.store(dest, value);
                }
                Opcode::FnStart => unreachable!(),
            }
        }
    }

    fn binary_operands(&mut self) -> (Reg, u64, u64) {
        let dest = self.frame.reg();
        let lhs = self.frame.reg();
        let rhs = self.frame.reg();
        let lhs = self.load(lhs);
        let rhs = self.load(rhs);
        (dest, lhs, rhs)
    }

    fn binary_imm_operands(&mut self) -> (Reg, u64, u64) {
        let dest = self.frame.reg();
        let lhs = self.frame.reg();
        let rhs = self.frame.u64();
        let lhs = self.load(lhs);
        (dest, lhs, rhs)
    }

    fn load(&self, reg: Reg) -> u64 {
        self.stack[self.frame.sp + reg.0 as usize]
    }

    fn store(&mut self, reg: Reg, value: u64) {
        self.stack[self.frame.sp + reg.0 as usize] = value;
    }

    fn call(&mut self, dest: Reg, function: u64) {
        let sp = self.frame.sp + dest.0 as usize;
        self.frames.push(std::mem::replace(
            &mut self.frame,
            CallFrame::new(&self.code, function as usize, sp),
        ));
        if self.stack.len() < sp + self.frame.size as usize {
            self.stack.resize(sp + self.frame.size as usize, 0);
        }
    }

    fn reserve_heap(&mut self, additional: usize) {
        if self.heap.can_allocate(additional) {
            return;
        }

        let mut roots = Vec::new();
        let mut collect_roots = |frame: &CallFrame| {
            let ip = frame.ip as usize - self.code.as_ptr() as usize;
            for i in self.safepoints[&ip].iter_ones() {
                let offset = frame.sp + i;
                roots.push((self.stack[offset], GcRoot::Stack(offset)));
            }
        };
        collect_roots(&self.frame);
        for frame in self.frames.iter() {
            collect_roots(frame);
        }
        for (str_offset, obj) in self.string_pool.iter() {
            roots.push((*obj, GcRoot::StringPool(*str_offset)))
        }
        self.heap
            .gc_and_reserve(additional, roots, |new_obj, root| match root {
                GcRoot::StringPool(i) => {
                    self.string_pool.insert(i, new_obj);
                }
                GcRoot::Stack(i) => {
                    self.stack[i] = new_obj;
                }
            });
    }
}

#[test]
fn test_run() {
    use std::time::Instant;

    let mut code = Code::new();
    let main = code.start_function();
    code.op_const(1, 35);
    let fib_ref = code.len() + 3;
    code.op_call_imm(0, 0);
    code.op_print_u64(0);
    code.op_return();

    let fib = code.start_function();
    code.write_u64_at(fib_ref, fib as u64);
    code.op_binary_imm(Opcode::U64LessI, 2, 1, 2);

    let false_offset = code.op_jump_if_false(2);
    code.op_copy(0, 1);
    code.op_return();

    code.patch_jump(false_offset, code.len());
    code.op_binary_imm(Opcode::U64SubI, 5, 1, 1);
    code.op_call_imm(4, fib as u32);

    code.op_binary_imm(Opcode::U64SubI, 6, 1, 2);
    code.op_call_imm(5, fib as u32);

    code.op_binary(Opcode::U64Add, 0, 4, 5);
    code.op_return();

    code.update_frame_size(main, 3);
    code.update_frame_size(fib, 10);

    code.disassemble(code.len());

    let mut vm = VM::new(code);
    let start = Instant::now();
    vm.run().expect("Ok");
    println!("took: {:?}", start.elapsed());
}
