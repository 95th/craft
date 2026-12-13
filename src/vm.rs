use bitvec::vec::BitVec;
use rustc_hash::FxHashMap;

use crate::{
    Error,
    chunk::{Code, Opcode},
    heap::{GcRoot, Heap},
};

const TRUE: u8 = 1;
const FALSE: u8 = 0;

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
    stack: Vec<u8>,
    heap: Heap,
    heap2: Vec<u8>,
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
            heap2: Vec::new(),
            safepoints,
            string_pool: FxHashMap::default(),
        }
    }

    #[inline(never)]
    pub fn run(&mut self) -> Result<(), Error> {
        loop {
            let instr = self.frame.instr();
            match instr {
                Opcode::StoreHeap => {
                    let obj = self.frame.reg();
                    let offset = self.frame.u16() as usize;
                    let value = self.frame.reg();
                    let len = self.frame.u16() as usize;

                    let obj = self.load(obj) as usize;
                    let dst = obj + offset;
                    let src = self.frame.sp + value.0 as usize;
                    self.heap2[dst..dst + len].copy_from_slice(&self.stack[src..src + len]);
                }
                Opcode::LoadHeap => {
                    let dest = self.frame.reg();
                    let obj = self.frame.reg();
                    let offset = self.frame.u16() as usize;
                    let len = self.frame.u16() as usize;

                    let obj = self.load(obj) as usize;
                    let src = obj + offset;
                    let dst = self.frame.sp + dest.0 as usize;
                    self.stack[dst..dst + len].copy_from_slice(&self.heap2[src..src + len]);
                }
                Opcode::ConstU8 => {
                    let dest = self.frame.reg();
                    let value = self.frame.u8();
                    self.store_u8(dest, value);
                }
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
                Opcode::HeapAlloc => {
                    let dest = self.frame.reg();
                    let size = self.frame.u32();
                    let layout = self.frame.u32();

                    let obj = self.heap2.len();
                    self.heap2.resize(obj + size as usize, 0);
                    self.store(dest, obj as u64);
                    self.store(Reg(dest.0 + 8), layout as u64);
                }
                Opcode::Call => {
                    let callee = self.frame.reg();
                    let arg_count = self.frame.u8() as usize;
                    let function_obj = self.load(callee) as usize;
                    let function = self.heap.get_field(function_obj, 0);
                    self.call(callee, function);
                    let len = self.heap.get_len(function_obj) as usize;
                    for i in 1..len {
                        // self.stack[self.frame.sp + arg_count + i] =
                        //     self.heap.get_field(function_obj, i);
                        todo!()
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
                    let cond = self.load_u8(cond);
                    if cond == TRUE {
                        self.frame.jump(offset);
                    }
                }
                Opcode::JumpIfFalse => {
                    let cond = self.frame.reg();
                    let offset = self.frame.i32();
                    let cond = self.load_u8(cond);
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
                    // let obj = self.heap.alloc_struct(args, layout);
                    // self.store(dest, obj as u64);
                    todo!()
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
                    let value = self.load_u8(reg);
                    println!("{}", value == TRUE);
                }
                Opcode::PrintObj => {
                    self.frame.reg();
                    println!("<object>");
                }
                Opcode::Assert => {
                    let reg = self.frame.reg();
                    let value = self.load_u8(reg);
                    if value != TRUE {
                        println!("assertion failed!");
                        return Err(Error::Runtime);
                    }
                }
                Opcode::Copy => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let size = self.frame.u16();
                    self.copy(dest, src, size);
                }
                Opcode::CopyU8 => {
                    let dest = self.frame.reg().0 as usize;
                    let src = self.frame.reg().0 as usize;
                    self.stack[self.frame.sp + dest] = self.stack[self.frame.sp + src];
                }
                Opcode::Not => {
                    let dest = self.frame.reg();
                    let src = self.frame.reg();
                    let value = self.load_u8(src);
                    self.store_u8(dest, (value == FALSE) as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::NotEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs != rhs;
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) >= f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) < f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) <= f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64Equal => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) == f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64NotEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = f64::from_bits(lhs) != f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) >= cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) < cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = cast!(lhs, i64) <= cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64GreaterEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs >= rhs;
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64Less => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs < rhs;
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64LessEqual => {
                    let (dest, lhs, rhs) = self.binary_operands();
                    let value = lhs <= rhs;
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::NotEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs != rhs;
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) >= f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) < f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) <= f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64EqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) == f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
                }
                Opcode::F64NotEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = f64::from_bits(lhs) != f64::from_bits(rhs);
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) >= cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) < cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
                }
                Opcode::I64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = cast!(lhs, i64) <= cast!(rhs, i64);
                    self.store_u8(dest, value as u8);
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
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64GreaterEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs >= rhs;
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64LessI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs < rhs;
                    self.store_u8(dest, value as u8);
                }
                Opcode::U64LessEqualI => {
                    let (dest, lhs, rhs) = self.binary_imm_operands();
                    let value = lhs <= rhs;
                    self.store_u8(dest, value as u8);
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

    fn load_u8(&self, reg: Reg) -> u8 {
        self.stack[self.frame.sp + reg.0 as usize]
    }

    fn store_u8(&mut self, reg: Reg, value: u8) {
        self.stack[self.frame.sp + reg.0 as usize] = value;
    }

    fn load(&self, reg: Reg) -> u64 {
        let chunk = *self.stack[self.frame.sp + reg.0 as usize..]
            .first_chunk()
            .unwrap();
        u64::from_ne_bytes(chunk)
    }

    fn store(&mut self, reg: Reg, value: u64) {
        *self.stack[self.frame.sp + reg.0 as usize..]
            .first_chunk_mut()
            .unwrap() = value.to_ne_bytes();
    }

    fn copy(&mut self, dest: Reg, src: Reg, size: u16) {
        let sp = self.stack[self.frame.sp..].as_mut_ptr();
        unsafe {
            std::ptr::copy(
                sp.add(src.0 as usize),
                sp.add(dest.0 as usize),
                size as usize,
            );
        }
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
        // if self.heap.can_allocate(additional) {
        //     return;
        // }

        // let mut roots = Vec::new();
        // let mut collect_roots = |frame: &CallFrame| {
        //     let ip = frame.ip as usize - self.code.as_ptr() as usize;
        //     for i in self.safepoints[&ip].iter_ones() {
        //         let offset = frame.sp + i;
        //         roots.push((self.stack[offset], GcRoot::Stack(offset)));
        //     }
        // };
        // collect_roots(&self.frame);
        // for frame in self.frames.iter() {
        //     collect_roots(frame);
        // }
        // for (str_offset, obj) in self.string_pool.iter() {
        //     roots.push((*obj, GcRoot::StringPool(*str_offset)))
        // }
        // self.heap
        //     .gc_and_reserve(additional, roots, |new_obj, root| match root {
        //         GcRoot::StringPool(i) => {
        //             self.string_pool.insert(i, new_obj);
        //         }
        //         GcRoot::Stack(i) => {
        //             self.stack[i] = new_obj;
        //         }
        //     });
    }
}
