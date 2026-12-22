fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Programs linked against a staging directory must still find the
    // shared library after the package has moved to another machine.
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => println!("cargo:rustc-link-arg-cdylib=-Wl,-soname,libjanus.so"),
        Ok("macos") => {
            // Reserve room for the signature load command in each universal slice.
            println!("cargo:rustc-link-arg=-Wl,-headerpad,0x1000");
            println!("cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libjanus.dylib");
        }
        _ => {}
    }
}
