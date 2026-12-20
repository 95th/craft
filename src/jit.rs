use inkwell::{OptimizationLevel, module::Module};

use crate::Error;

pub fn run_module(module: &Module) -> Result<(), Error> {
    let engine = module.create_jit_execution_engine(OptimizationLevel::Default)?;
    let mappings = [
        ("print_u64", print_u64 as *const ()),
        ("print_i64", print_i64 as *const ()),
        ("print_f64", print_f64 as *const ()),
        ("print_obj", print_obj as *const ()),
        ("print_bool", print_bool as *const ()),
        ("print_string", print_string as *const ()),
        ("panic", panic_fn as *const ()),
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

fn print_u64(n: u64) {
    println!("{n}");
}

fn print_i64(n: i64) {
    println!("{n}");
}

fn print_f64(n: f64) {
    println!("{n}");
}

fn print_bool(n: bool) {
    println!("{n}");
}

fn print_string(ptr: *const u8, len: u64) {
    unsafe {
        let s = std::slice::from_raw_parts(ptr, len as usize);
        let s = std::str::from_utf8_unchecked(s);
        println!("{s}");
    }
}

fn print_obj() {
    println!("<object>");
}

fn panic_fn() {
    panic!("Panicked.")
}
