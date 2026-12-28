use std::mem;

use memmap2::MmapMut;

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
            let new_obj = self.raw.forward_obj(obj, &mut to_heap);
            unsafe {
                *root = new_obj;
            }
        }

        let mut curr = 0;
        while curr < to_heap.len {
            let obj = to_heap.obj_mut_ptr(curr);
            let header = unsafe { *header(obj) };
            self.traverse_and_forward(&mut to_heap, obj, header.layout);
            curr += header.total_len();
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
        ptr: *mut u8,
        layout: &'static Layout,
    ) {
        match *layout {
            Layout::Scalar => {}
            Layout::Ref => {
                let obj = unsafe { *(ptr as *mut *mut u8) };
                if obj.is_null() {
                    return;
                }
                let new_obj = self.raw.forward_obj(obj, to_heap);
                unsafe {
                    *(ptr as *mut *mut u8) = new_obj;
                }
            }
            Layout::Struct { fields } => {
                for &(field, layout) in fields.iter() {
                    let field = unsafe { ptr.add(field as usize) };
                    self.traverse_and_forward(to_heap, field, layout);
                }
            }
            Layout::Array { elem, stride, len } => {
                for i in 0..len as usize {
                    let ptr = unsafe { ptr.add(i * stride as usize) };
                    self.traverse_and_forward(to_heap, ptr, elem);
                }
            }
            Layout::DynArray { elem, stride } => {
                let len_bytes = unsafe { *header(ptr) }.payload_len();
                let len = len_bytes / stride as usize;
                for i in 0..len {
                    let ptr = unsafe { ptr.add(i * stride as usize) };
                    self.traverse_and_forward(to_heap, ptr, elem);
                }
            }
        }
    }
}

struct RawHeap {
    len: usize,
    data: MmapMut,
}

impl RawHeap {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            len: 0,
            data: MmapMut::map_anon(capacity).unwrap(),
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
        let total_len = self.get_alloc_size(size);
        assert!(self.len + total_len <= self.capacity());
        let obj = self.obj_mut_ptr(self.len);
        unsafe {
            header(obj).write(ObjHeader::new(size, total_len, layout));
        }
        self.len += total_len;
        if cfg!(feature = "trace") {
            println!("Allocated {size} bytes with {layout:?} = {obj:p}");
        }
        obj
    }

    fn get_alloc_size(&self, size: usize) -> usize {
        debug_assert_ne!(size, 0);
        debug_assert!(self.len.is_multiple_of(MAX_ALIGN));
        let mut next = self.len + HEADER_LEN + size;
        next = next.next_multiple_of(MAX_ALIGN);
        next - self.len
    }

    fn forward_obj(&mut self, old: *mut u8, to_heap: &mut Self) -> *mut u8 {
        let h = unsafe { *header(old) };
        if !h.forward.is_null() {
            return h.forward;
        }

        let len = h.total_len();
        let new = to_heap.obj_mut_ptr(to_heap.len);
        unsafe {
            new.sub(HEADER_LEN)
                .copy_from_nonoverlapping(old.sub(HEADER_LEN), len);
        }
        to_heap.len += len;
        unsafe {
            (*header(old)).forward = new;
        }
        if cfg!(feature = "trace") {
            println!("forwarded {old:p} to {new:p}");
        }
        new
    }

    fn obj_mut_ptr(&mut self, obj: usize) -> *mut u8 {
        unsafe { self.data.as_mut_ptr().add(obj + HEADER_LEN) }
    }
}

fn header(obj: *mut u8) -> *mut ObjHeader {
    unsafe { obj.sub(HEADER_LEN) as *mut ObjHeader }
}

const HEADER_LEN: usize = mem::size_of::<ObjHeader>();

const _: () = {
    assert!(HEADER_LEN == 24);
};

#[derive(Clone, Copy)]
#[repr(C)]
struct ObjHeader {
    forward: *mut u8,
    // XXXX XXXX XXXX XXXX
    // ^^-- total_len - payload_len
    //
    // XXXX XXXX XXXX XXXX
    //   ^^ ^^^^ ^^^^ ^^^^ total_len
    len_pad: u64,
    layout: &'static Layout,
}

const HEADER_LEN_MASK: u64 = 0x00ff_ffff_ffff_ffff;
const HEADER_LEN_BITS: u64 = 56;

impl ObjHeader {
    fn new(payload_len: usize, total_len: usize, layout: &'static Layout) -> Self {
        let pad = total_len - payload_len;
        assert!(pad <= u8::MAX as usize);
        let len_pad = total_len as u64 & HEADER_LEN_MASK | (pad as u64) << HEADER_LEN_BITS;
        Self {
            len_pad,
            layout,
            forward: std::ptr::null_mut(),
        }
    }

    fn total_len(&self) -> usize {
        let len = self.len_pad & HEADER_LEN_MASK;
        len as usize
    }

    fn payload_len(&self) -> usize {
        let total_len = self.total_len();
        let padding = (self.len_pad >> HEADER_LEN_BITS) as usize;
        total_len - padding
    }
}

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq, Hash)]
#[repr(C)]
pub enum Layout {
    Scalar,
    Ref,
    Struct {
        fields: &'static [(u64, &'static Layout)],
    },
    Array {
        elem: &'static Layout,
        stride: u64,
        len: u64,
    },
    DynArray {
        elem: &'static Layout,
        stride: u64,
    },
}
