use std::alloc::Layout;

#[unsafe(no_mangle)]
pub extern "C" fn craft_alloc(size: u64, align: u64) -> *mut u8 {
    unsafe {
        let layout = Layout::from_size_align_unchecked(size as usize, align as usize);
        std::alloc::alloc(layout)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn craft_dealloc(ptr: *mut u8, size: u64, align: u64) {
    unsafe {
        let layout = Layout::from_size_align_unchecked(size as usize, align as usize);
        std::alloc::dealloc(ptr, layout);
    }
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
