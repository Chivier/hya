// Pin host/proc-macro `syn` feature sets unified with `hya-backend`.
#[cfg(feature = "codegen")]
use syn as _;
use syn3 as _;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
}
