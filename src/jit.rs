use inkwell::{OptimizationLevel, module::Module};

use crate::Error;

pub fn run_module(module: &Module) -> Result<(), Error> {
    let engine = module.create_jit_execution_engine(OptimizationLevel::Default)?;
    let mappings = [
        ("print_u64", rt::print_u64 as *const ()),
        ("print_i64", rt::print_i64 as *const ()),
        ("print_f64", rt::print_f64 as *const ()),
        ("print_obj", rt::print_obj as *const ()),
        ("print_bool", rt::print_bool as *const ()),
        ("print_string", rt::print_string as *const ()),
        ("panic", rt::panic_fn as *const ()),
        ("alloc", rt::alloc as *const ()),
    ];
    for (name, fn_ptr) in mappings {
        if let Some(function) = module.get_function(name) {
            engine.add_global_mapping(&function, fn_ptr as usize);
        }
    }

    type Main = unsafe extern "C" fn() -> ();
    let f = unsafe { engine.get_function::<Main>("main").unwrap() };
    unsafe { f.call() };
    Ok(())
}

mod rt {
    use std::alloc::Layout;

    pub fn alloc(size: u64) -> *mut u8 {
        let layout = Layout::from_size_align(size as usize, 8).unwrap();
        unsafe { std::alloc::alloc(layout) }
    }

    pub fn print_u64(n: u64) {
        println!("{n}");
    }

    pub fn print_i64(n: i64) {
        println!("{n}");
    }

    pub fn print_f64(n: f64) {
        println!("{n}");
    }

    pub fn print_bool(n: bool) {
        println!("{n}");
    }

    pub fn print_string(ptr: *const u8, len: u64) {
        unsafe {
            let s = std::slice::from_raw_parts(ptr, len as usize);
            let s = std::str::from_utf8_unchecked(s);
            println!("{s}");
        }
    }

    pub fn print_obj() {
        println!("<object>");
    }

    pub fn panic_fn() {
        panic!("Panicked.")
    }
}
