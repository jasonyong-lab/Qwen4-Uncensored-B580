use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/qwen4ctl.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj = out.join("qwen4ctl_icon.o");
    let mut cmd = Command::new("windres");
    let ok = cmd
        .current_dir("assets")
        .args(["-O", "coff", "app.rc", "-o"])
        .arg(&obj)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg={}", obj.display());
    } else {
        println!("cargo:warning=windres failed; exe icon not embedded");
    }
}
