// `screencapturekit` carries a Swift bridge; without this rpath the binary
// aborts at launch with "Library not loaded: @rpath/libswift_Concurrency.dylib".
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,/usr/lib/swift");
    }
}
