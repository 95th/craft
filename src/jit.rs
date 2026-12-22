use craft_runtime as rt;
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
