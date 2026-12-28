use std::sync::LazyLock;

unsafe extern "C" {
    #[cfg_attr(
        target_os = "macos",
        link_name = "\x01section$start$__LLVM_STACKMAPS$__llvm_stackmaps"
    )]
    static START: u8;

    #[cfg_attr(
        target_os = "macos",
        link_name = "\x01section$end$__LLVM_STACKMAPS$__llvm_stackmaps"
    )]
    static END: u8;
}

fn section() -> &'static [u8] {
    unsafe {
        let start = &raw const START;
        let end = &raw const END;
        let len = end.addr() - start.addr();
        std::slice::from_raw_parts(start, len)
    }
}

pub struct Safepoints {
    vec: Vec<SafepointEntry>,
}

pub struct SafepointEntry {
    pub fn_stack_size: usize,
    pub return_addr: usize,
    pub record: Record,
}

#[derive(Debug)]
struct StackMap {
    pub version: u8,
    pub functions: Vec<FunctionMap>,
    pub constants: Vec<u64>,
}

#[derive(Debug)]
struct FunctionMap {
    pub addr: u64,
    pub stack_size: u64,
    pub records: Vec<Record>,
}

#[derive(Debug)]
pub struct Record {
    pub id: u64,
    pub instr_offset: u32,
    pub locations: Vec<Location>,
    pub live_outs: Vec<Liveout>,
}

#[derive(Debug)]
pub struct Liveout {
    reg: u16,
    size: u8,
}

#[derive(Debug, Clone, Copy)]
pub enum Location {
    Register { reg: u16, size: u16 },
    Direct { reg: u16, offset: i32, size: u16 },
    Indirect { reg: u16, offset: i32, size: u16 },
    Constant { value: i32 },
    ConstantIndex { index: u32 },
}

impl Safepoints {
    pub fn get() -> &'static Self {
        static SINGLETON: LazyLock<Safepoints> =
            LazyLock::new(|| StackMap::parse().into_safepoints());
        &*SINGLETON
    }

    pub fn find_function(&self, return_addr: usize) -> Option<&SafepointEntry> {
        self.vec
            .binary_search_by_key(&return_addr, |e| e.return_addr)
            .ok()
            .map(|i| &self.vec[i])
    }
}

impl StackMap {
    fn into_safepoints(self) -> Safepoints {
        let mut vec = Vec::new();
        for f in self.functions {
            for r in f.records {
                vec.push(SafepointEntry {
                    fn_stack_size: f.stack_size as usize,
                    return_addr: f.addr as usize + r.instr_offset as usize,
                    record: r,
                });
            }
        }
        vec.sort_by_key(|e| e.return_addr);
        Safepoints { vec }
    }

    fn parse() -> Self {
        let r = &mut Reader::new(section());

        let version = r.u8();
        r.u8(); // reserved
        r.u16(); // reserved
        let fn_count = r.u32();
        let const_count = r.u32();
        let record_count = r.u32();
        assert_eq!(version, 3, "unsupported stackmap version");

        let mut functions = Vec::with_capacity(fn_count as usize);
        for _ in 0..fn_count {
            functions.push(FunctionMap::parse(r));
        }

        let mut constants = Vec::with_capacity(const_count as usize);
        for _ in 0..const_count {
            constants.push(r.u64());
        }

        let mut f = 0;
        for _ in 0..record_count {
            let record = Record::parse(r);
            while functions[f].records.len() == functions[f].records.capacity() {
                f += 1;
            }

            if cfg!(feature = "trace") {
                println!(
                    "stack fn addr = {:#x}, instr: {:#x}",
                    functions[f].addr,
                    functions[f].addr + record.instr_offset as u64
                );
            }
            functions[f].records.push(record);
        }

        assert!(r.done());

        StackMap {
            version,
            constants,
            functions,
        }
    }
}

impl FunctionMap {
    fn parse(r: &mut Reader) -> Self {
        let addr = r.u64();
        let stack_size = r.u64();
        let record_count = r.u64();
        FunctionMap {
            addr,
            stack_size,
            records: Vec::with_capacity(record_count as usize),
        }
    }
}

impl Record {
    fn parse(r: &mut Reader) -> Self {
        let id = r.u64();
        let instr_offset = r.u32();
        r.u16(); // reserved
        let location_count = r.u16();

        let mut locations = Vec::with_capacity(location_count as usize);
        for _ in 0..location_count {
            let kind = r.u8();
            r.u8();
            let size = r.u16();
            let reg = r.u16();
            r.u16();
            let offset = r.i32();
            let location = match kind {
                1 => Location::Register { reg, size },
                2 => Location::Direct { reg, offset, size },
                3 => Location::Indirect { reg, offset, size },
                4 => Location::Constant { value: offset },
                5 => Location::ConstantIndex {
                    index: offset as u32,
                },
                _ => unreachable!(),
            };
            locations.push(location);
        }

        r.align8();
        let live_out_count = r.u16();
        let mut live_outs = Vec::with_capacity(0);
        for _ in 0..live_out_count {
            let reg = r.u16();
            r.u8(); //reserved
            let size = r.u8();
            live_outs.push(Liveout { reg, size });
        }

        r.align8();

        Self {
            id,
            instr_offset,
            locations,
            live_outs,
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }
    fn u8(&mut self) -> u8 {
        self.array::<1>()[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.array())
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.array())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.array())
    }
    fn i32(&mut self) -> i32 {
        i32::from_le_bytes(self.array())
    }
    fn align8(&mut self) {
        self.offset = self.offset.next_multiple_of(8);
    }
    fn done(&self) -> bool {
        self.offset >= self.data.len()
    }
    fn array<const N: usize>(&mut self) -> [u8; N] {
        let arr = self.data[self.offset..].first_chunk().unwrap();
        self.offset += N;
        *arr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_basic() {
        let data = [0x03, 0x00, 0x00, 0x00];
        let mut reader = Reader::new(&data);
        assert_eq!(reader.u32(), 3);
        assert_eq!(reader.done(), true);
    }
}
