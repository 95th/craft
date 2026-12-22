use std::mem::{self, MaybeUninit};

const INITIAL_HEAP_SIZE: usize = 100 * 1024;
const MAX_ALIGN: usize = 8;

pub struct Heap {
    raw: RawHeap,
    next_capacity: usize,
}

impl Heap {
    pub fn new() -> Self {
        Self {
            raw: RawHeap::with_capacity(INITIAL_HEAP_SIZE),
            next_capacity: INITIAL_HEAP_SIZE,
        }
    }

    pub fn can_allocate(&self, size: usize) -> bool {
        self.raw.can_allocate(size)
    }

    pub fn alloc(&mut self, size: usize, layout: &'static Layout) -> *mut u8 {
        self.raw.alloc(size, layout)
    }

    pub fn reserve(&mut self, size: usize, roots: &[*mut *mut u8]) {
        let additional = self.raw.get_alloc_size(size);
        let capacity = self.next_capacity.max(self.raw.len + additional);
        let mut to_heap = RawHeap::with_capacity(capacity);

        for &root in roots {
            let obj = unsafe { *root };
            if obj.is_null() {
                continue;
            }
            let obj = self.raw.obj_offset(obj);
            let new_obj = self.raw.forward_obj(obj, &mut to_heap);
            unsafe {
                *root = to_heap.obj_mut_ptr(new_obj as usize);
            }
        }

        let mut curr = 0;
        while curr < to_heap.len {
            let header = to_heap.header(curr + HEADER_LEN);
            self.traverse_and_forward(&mut to_heap, curr, header.layout);
            curr += header.len;
        }

        let needed = to_heap.len + additional;
        self.next_capacity = if needed * 2 > self.raw.capacity() {
            std::cmp::max(needed * 2, self.raw.capacity() * 2)
        } else if needed * 2 < self.raw.capacity() / 4 {
            std::cmp::max(self.raw.capacity() / 2, INITIAL_HEAP_SIZE)
        } else {
            self.raw.capacity()
        };

        if cfg!(feature = "trace") {
            println!(
                "GC: before: {}(capacity: {}), after: {}(capacity: {})",
                self.raw.len,
                self.raw.capacity(),
                to_heap.len,
                to_heap.capacity()
            );
        }

        self.raw = to_heap;
    }

    fn traverse_and_forward(
        &mut self,
        to_heap: &mut RawHeap,
        offset: usize,
        layout: &'static Layout,
    ) {
        match *layout {
            Layout::Scalar => {}
            Layout::Ref => {
                let obj = self.raw.read_u64(offset) as usize;
                let new_obj = self.raw.forward_obj(obj, to_heap);
                to_heap.write_u64(offset, new_obj as u64);
            }
            Layout::Struct { fields } => {
                for &(field, layout) in fields.iter() {
                    let field = offset + field as usize;
                    self.traverse_and_forward(to_heap, field, layout);
                }
            }
            Layout::Array { elem, stride, len } => {
                for i in 0..len as usize {
                    let element = offset + i * stride as usize;
                    self.traverse_and_forward(to_heap, element, elem);
                }
            }
        }
    }
}

struct RawHeap {
    len: usize,
    data: Box<[MaybeUninit<u8>]>,
}

impl RawHeap {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            len: 0,
            data: Box::new_uninit_slice(capacity),
        }
    }

    fn capacity(&self) -> usize {
        self.data.len()
    }

    fn can_allocate(&self, size: usize) -> bool {
        let len = self.get_alloc_size(size);
        self.len + len <= self.capacity()
    }

    fn alloc(&mut self, size: usize, layout: &'static Layout) -> *mut u8 {
        if cfg!(feature = "trace") {
            println!("Allocating {size} bytes with {layout:?}");
        }
        let len = self.get_alloc_size(size);
        assert!(self.len + len <= self.capacity());
        let header = ObjHeader {
            len,
            layout,
            forwarded: false,
        };
        let idx = self.len;
        let ptr = self.obj_mut_ptr(idx + HEADER_LEN);
        unsafe {
            let header_ptr = ptr.sub(HEADER_LEN) as *mut ObjHeader;
            header_ptr.write(header);
        }
        self.len += len;
        ptr
    }

    fn get_alloc_size(&self, size: usize) -> usize {
        debug_assert!(self.len.is_multiple_of(MAX_ALIGN));
        let mut next = self.len + HEADER_LEN + size;
        next = next.next_multiple_of(MAX_ALIGN);
        next - self.len
    }

    fn header(&self, obj: usize) -> ObjHeader {
        unsafe {
            let ptr = self.obj_ptr(obj).sub(HEADER_LEN) as *const ObjHeader;
            ptr.read()
        }
    }

    fn forward_obj(&mut self, old: usize, to_heap: &mut Self) -> usize {
        let mut header = self.header(old);
        if header.forwarded {
            return self.forwarding_address(old);
        }

        let new = to_heap.len;
        to_heap.data[new..new + header.len].copy_from_slice(&self.data[old..old + header.len]);

        header.forwarded = true;
        header.len = new as usize;
        unsafe {
            let ptr = self.obj_mut_ptr(old).sub(HEADER_LEN) as *mut ObjHeader;
            ptr.write(header);
        }
        new
    }

    fn forwarding_address(&self, obj: usize) -> usize {
        let header = self.header(obj);
        debug_assert!(header.forwarded);
        header.len
    }

    fn read_u64(&self, i: usize) -> u64 {
        unsafe {
            let ptr = self.data.as_ptr().add(i) as *const u64;
            *ptr
        }
    }

    fn write_u64(&mut self, i: usize, value: u64) {
        unsafe {
            let ptr = self.data.as_mut_ptr().add(i) as *mut u64;
            *ptr = value;
        }
    }

    fn obj_mut_ptr(&mut self, obj: usize) -> *mut u8 {
        unsafe { self.data.as_mut_ptr().add(obj) as *mut u8 }
    }

    fn obj_ptr(&self, obj: usize) -> *const u8 {
        unsafe { self.data.as_ptr().add(obj) as *const u8 }
    }

    fn obj_offset(&self, obj: *mut u8) -> usize {
        obj as usize - self.data.as_ptr() as usize
    }
}

const HEADER_LEN: usize = mem::size_of::<ObjHeader>();

const _: () = {
    assert!(HEADER_LEN == 24);
};

#[derive(Clone, Copy)]
#[repr(C)]
struct ObjHeader {
    // When true, the `len` field contains the forwarding address
    forwarded: bool,
    len: usize,
    layout: &'static Layout,
}

#[derive(Debug, PartialEq, Eq, Hash)]
#[repr(C)]
pub enum Layout {
    Scalar,
    Ref,
    Struct {
        fields: &'static [(u32, &'static Layout)],
    },
    Array {
        elem: &'static Layout,
        stride: u64,
        len: u64,
    },
}
