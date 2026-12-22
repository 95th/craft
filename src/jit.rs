use craft_runtime as rt;
use inkwell::{OptimizationLevel, module::Module};

use crate::Error;

pub fn run_module(module: &Module) -> Result<(), Error> {
    let engine = module.create_jit_execution_engine(OptimizationLevel::Default)?;
    let mappings = [
        ("craft_print_u64", rt::craft_print_u64 as *const ()),
        ("craft_print_i64", rt::craft_print_i64 as *const ()),
        ("craft_print_f64", rt::craft_print_f64 as *const ()),
        ("craft_print_obj", rt::craft_print_obj as *const ()),
        ("craft_print_bool", rt::craft_print_bool as *const ()),
        ("craft_print_string", rt::craft_print_string as *const ()),
        ("craft_panic", rt::craft_panic as *const ()),
        ("craft_alloc", rt::craft_alloc as *const ()),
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
