//! Lets the bridge library find the OS Swift runtime on macOS.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // rust_local_ai's Apple bridge is Swift and may link
    // `@rpath/libswift_Concurrency.dylib`; Cargo does not pass that crate's
    // link args on to dependents, so the rpath is repeated here.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
