use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../findit-ffi/c/layout_check.c");
    println!("cargo:rerun-if-changed=../../include/findit.h");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("../findit-ffi/c/layout_check.c");
    let obj_path = out_dir.join("layout_check.o");
    let lib_path = out_dir.join("liblayout_check.a");

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let mut compile = Command::new(&cc);
    // M2-102: compile the probe for the cargo target, not the host, so
    // `cargo test --target x86_64-apple-darwin` links on Apple silicon (and
    // the arm64 slice on Intel). Apple clang selects the slice with `-arch`.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("aarch64") => {
                compile.args(["-arch", "arm64"]);
            }
            Ok("x86_64") => {
                compile.args(["-arch", "x86_64"]);
            }
            _ => {}
        }
    }
    let status = compile
        .arg("-c")
        .arg("-O2")
        .arg("-I")
        .arg(&include_dir)
        .arg(&c_src)
        .arg("-o")
        .arg(&obj_path)
        .status()
        .expect("failed to execute C compiler for layout_check.c");
    assert!(status.success(), "compiling layout_check.c failed");

    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_string());
    let status = Command::new(&ar)
        .arg("rcs")
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to archive liblayout_check.a");
    assert!(status.success(), "archiving liblayout_check.a failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    // Tests link the probe directly; do not bundle its findit_layout_* symbols
    // into libfindit.a, whose public ABI is exactly include/findit.exports.
    println!("cargo:rustc-link-lib=static:-bundle=layout_check");
}
