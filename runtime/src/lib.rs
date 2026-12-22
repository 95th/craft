pub mod heap;

use std::alloc::Layout;

#[unsafe(no_mangle)]
pub extern "C" fn alloc(size: u64) -> *mut u8 {
    let layout = Layout::from_size_align(size as usize, 8).unwrap();
    unsafe { std::alloc::alloc(layout) }
}

#[unsafe(no_mangle)]
pub extern "C" fn print_u64(n: u64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_i64(n: i64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_f64(n: f64) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_bool(n: bool) {
    println!("{n}");
}

#[unsafe(no_mangle)]
pub extern "C" fn print_string(ptr: *const u8, len: u64) {
    unsafe {
        let s = std::slice::from_raw_parts(ptr, len as usize);
        let s = std::str::from_utf8_unchecked(s);
        println!("{s}");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn print_obj() {
    println!("<object>");
}

#[unsafe(no_mangle)]
pub extern "C" fn panic_fn() {
    panic!("Panicked.")
}
