use std::{
    mem,
    ops::{Deref, DerefMut},
};

use crate::types::layout::{LayoutId, LayoutKind, Layouts};

const INITIAL_HEAP_SIZE: usize = 100 * 1024;

pub struct Heap {
    storage: HeapStorage,
    layouts: Layouts,
}

impl Heap {
    pub fn new(layouts: Layouts) -> Self {
        Self {
            storage: HeapStorage::with_capacity(INITIAL_HEAP_SIZE),
            layouts,
        }
    }

    pub fn len_of(&self, layout: LayoutId) -> usize {
        self.layouts.get(layout).size as usize
    }

    pub fn can_allocate(&self, len: usize) -> bool {
        self.storage.can_allocate(len)
    }

    pub fn alloc(&mut self, data: &[u8], layout: LayoutId) -> usize {
        self.storage.alloc(data, layout)
    }

    pub fn alloc_string(&mut self, data: &[u8]) -> usize {
        let item = self.layouts.u8();
        let array = self.layouts.array(item, data.len());
        self.storage.alloc(data, array)
    }

    pub fn data(&self, obj: usize) -> &[u8] {
        let header = self.storage.header(obj);
        debug_assert!(self.layouts.get(header.layout).size > 0);
        let i = obj + HEADER_LEN;
        let len = self.layouts.get(header.layout).size as usize;
        &self.storage[i..i + len]
    }

    pub fn data_mut(&mut self, obj: usize) -> &mut [u8] {
        let header = self.storage.header(obj);
        debug_assert!(self.layouts.get(header.layout).size > 0);
        let i = obj + HEADER_LEN;
        let len = self.layouts.get(header.layout).size as usize;
        &mut self.storage[i..i + len]
    }

    pub fn get_len(&self, obj: usize) -> u32 {
        let header = self.storage.header(obj);
        let layout = self.layouts.get(header.layout);
        let LayoutKind::Array(el) = layout.kind else {
            unreachable!()
        };
        let size = layout.size;
        let el_size = self.layouts.get(el).size;
        if el_size == 0 {
            return 0;
        }
        size / el_size
    }

    pub fn gc_and_reserve(
        &mut self,
        additional: usize,
        roots: Vec<(u64, GcRoot)>,
        mut callback: impl FnMut(u64, GcRoot),
    ) {
        let mut storage = HeapStorage::with_capacity(INITIAL_HEAP_SIZE);
        for (obj, root) in roots {
            let new_obj = self
                .storage
                .forward_obj(obj as usize, &mut storage, &self.layouts);
            callback(new_obj, root);
        }

        let mut curr = 0;
        while curr < storage.len() {
            let header = storage.header(curr);

            forward_recursively(
                curr + HEADER_LEN,
                header.layout,
                &self.layouts,
                &mut self.storage,
                &mut storage,
            );
            let layout = self.layouts.get(header.layout);
            curr += HEADER_LEN + layout.size as usize;
        }

        let needed = storage.len() + additional + HEADER_LEN;
        let new_capacity = if needed * 2 > self.storage.capacity() {
            std::cmp::max(needed * 2, self.storage.capacity() * 2)
        } else if needed * 2 < self.storage.capacity() / 4 {
            std::cmp::max(self.storage.capacity() / 2, INITIAL_HEAP_SIZE)
        } else {
            self.storage.capacity()
        };
        let to_reserve = new_capacity - storage.len();
        storage.reserve(to_reserve);

        if cfg!(feature = "trace") {
            println!(
                "GC: before: {}(capacity: {}), after: {}(capacity: {})",
                self.storage.len(),
                self.storage.capacity(),
                storage.len(),
                storage.capacity()
            );
        }

        self.storage = storage;
    }
}

fn forward_recursively(
    offset: usize,
    layout: LayoutId,
    layouts: &Layouts,
    old: &mut HeapStorage,
    new: &mut HeapStorage,
) {
    let layout = layouts.get(layout);
    match layout.kind {
        LayoutKind::Scalar => {}
        LayoutKind::Array(item) => {
            let item_layout = layouts.get(item);
            let len = if item_layout.size == 0 {
                0
            } else {
                layout.size / item_layout.size
            };
            for i in 0..len {
                let index_offset = i * item_layout.size;
                forward_recursively(offset + index_offset as usize, item, layouts, old, new);
            }
        }
        LayoutKind::Struct { ref fields } => {
            for field in fields.iter() {
                forward_recursively(
                    offset + field.offset as usize,
                    field.layout,
                    layouts,
                    old,
                    new,
                );
            }
        }
        LayoutKind::Heap(..) => {
            let obj = old.read_u64(offset) as usize;
            let new_obj = old.forward_obj(obj, new, layouts);
            new.write_u64(offset, new_obj);
        }
    }
}

struct HeapStorage {
    data: Vec<u8>,
}

impl HeapStorage {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            data: Vec::with_capacity(capacity),
        }
    }

    fn can_allocate(&self, len_bytes: usize) -> bool {
        self.len() + len_bytes + HEADER_LEN <= self.capacity()
    }

    fn header(&self, obj: usize) -> ObjHeader {
        let data: [u8; HEADER_LEN] = *self[obj..].first_chunk().unwrap();
        ObjHeader::from_data(data)
    }

    fn forward_obj(&mut self, obj: usize, target: &mut Self, layouts: &Layouts) -> u64 {
        let header = self.header(obj);
        if header.forwarded {
            return self.forward_address(obj);
        }

        let new_obj = target.len() as u64;
        let len = layouts.get(header.layout).size as usize;
        target.extend_from_slice(&self[obj..obj + HEADER_LEN + len]);
        new_obj
    }

    fn forward_address(&self, obj: usize) -> u64 {
        debug_assert!(self.header(obj).forwarded);
        self.read_u64(obj + 1)
    }

    fn read_u64(&self, i: usize) -> u64 {
        let chunk = self[i..i + 8].first_chunk().unwrap();
        u64::from_ne_bytes(*chunk)
    }

    fn write_u64(&mut self, i: usize, value: u64) {
        let chunk = self[i..i + 8].first_chunk_mut().unwrap();
        *chunk = value.to_ne_bytes();
    }

    fn alloc(&mut self, data: &[u8], layout: LayoutId) -> usize {
        let header = ObjHeader {
            forwarded: false,
            layout,
        };
        let index = self.data.len();
        self.data.reserve(HEADER_LEN + data.len());
        self.data.extend_from_slice(&header.to_data());
        self.data.extend_from_slice(data);
        index
    }
}

impl Deref for HeapStorage {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl DerefMut for HeapStorage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

const HEADER_LEN: usize = mem::size_of::<ObjHeader>();

const _: () = {
    assert!(HEADER_LEN == 8);
};

#[derive(Clone, Copy)]
pub enum GcRoot {
    StringPool(usize),
    Stack(usize),
}

#[derive(Clone, Copy)]
#[repr(C)]
struct ObjHeader {
    forwarded: bool,
    layout: LayoutId,
}

impl ObjHeader {
    fn to_data(self) -> [u8; HEADER_LEN] {
        unsafe { mem::transmute(self) }
    }

    fn from_data(data: [u8; HEADER_LEN]) -> Self {
        unsafe { mem::transmute(data) }
    }
}
