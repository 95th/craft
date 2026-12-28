use std::cell::RefCell;

use rustc_hash::FxHashSet;

use crate::{
    heap::{Heap, Layout},
    stackmap::{Location, Safepoints},
};

#[unsafe(no_mangle)]
pub extern "C" fn craft_alloc(size: u64, layout: &'static Layout) -> *mut u8 {
    thread_local! {
        static HEAP: RefCell<Heap> = RefCell::new(Heap::new());
    }

    if size == 0 {
        return std::ptr::null_mut();
    }

    HEAP.with_borrow_mut(|heap| {
        let size = size as usize;
        if cfg!(feature = "stress-gc") || !heap.can_allocate(size) {
            let roots = collect_roots();
            heap.reserve(size, &roots);
        }
        heap.alloc(size, layout)
    })
}

fn collect_roots() -> Vec<*mut *mut u8> {
    let safepoints = Safepoints::get();
    let mut roots = FxHashSet::default();

    backtrace::trace(|frame| {
        if let Some(safepoint) = safepoints.find_function(frame.ip() as usize) {
            for location in safepoint.record.locations.iter() {
                if let Location::Indirect {
                    reg: 31, offset, ..
                } = *location
                {
                    let slot = frame.sp() as isize + offset as isize;
                    roots.insert(slot as *mut *mut u8);
                }
            }
        }
        true
    });

    if cfg!(feature = "trace") {
        for &root in roots.iter() {
            println!("Root = {:p}, value = {:p}", root, unsafe { root.read() });
        }
    }
    roots.into_iter().collect()
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_u64(n: u64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_i64(n: i64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_f64(n: f64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_bool(n: bool) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_string(ptr: *const u8, len: u64) {
    unsafe {
        let s = std::slice::from_raw_parts(ptr, len as usize);
        let s = std::str::from_utf8_unchecked(s);
        println!("{s}");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_print_obj() {
    println!("<object>");
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_panic() -> ! {
    eprintln!("PANIC!");
    std::process::exit(3);
}
