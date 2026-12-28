fn main() {
    let obj = "target/craft/main.o";
    println!("cargo:rerun-if-changed={}", obj);
    println!("cargo:rustc-link-arg-bins={}", obj);
}
