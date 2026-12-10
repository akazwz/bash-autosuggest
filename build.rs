//! Link configuration for the Bash loadable builtin.
//!
//! The shared library deliberately leaves every Bash and GNU Readline symbol undefined:
//! they are provided by the host Bash process that loads it via `enable -f`.
//! ELF linkers allow this for shared objects by default; Apple's `ld` rejects it unless
//! told to resolve undefined symbols at load time through the flat namespace.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-undefined,dynamic_lookup");
    }
}
