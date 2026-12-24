mod heap;
mod rt;

unsafe extern "C" {
    fn craft_main();
}

fn main() {
    unsafe {
        craft_main();
    }
}
