pub mod heap;

use std::cell::RefCell;

use crate::heap::Heap;

#[unsafe(no_mangle)]
pub extern "C" fn craft_alloc(size: u64) -> *mut u8 {
    thread_local! {
        static HEAP: RefCell<Heap> = RefCell::new(Heap::new());
    }

    HEAP.with_borrow_mut(|heap| {
        let size = size as usize;
        if heap.can_allocate(size) {
            heap.alloc(size, &heap::Layout::Scalar)
        } else {
            todo!()
        }
    })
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
