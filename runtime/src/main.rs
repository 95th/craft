mod heap;
mod rt;
mod stackmap;

unsafe extern "C" {
    fn craft_main();
}

fn main() {
    unsafe { craft_main() };
}
