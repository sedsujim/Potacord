use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=potacord.rc");
    println!("cargo:rerun-if-changed=../../assets/potacord_icon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ico = PathBuf::from("../../assets/potacord_icon.ico");
    if !ico.exists() {
        println!("cargo:warning=potacord_icon.ico not found; building without embedded exe icon");
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_obj = out_dir.join("potacord_res.o");

    let windres = {
        let local_w64 = PathBuf::from(env::var("USERPROFILE").unwrap_or_default())
            .join(".local")
            .join("w64devkit")
            .join("bin")
            .join("windres.exe");
        let msys_mingw = PathBuf::from(r"C:\msys64\mingw64\bin\windres.exe");
        if local_w64.exists() {
            local_w64
        } else if msys_mingw.exists() {
            msys_mingw
        } else {
            PathBuf::from("windres.exe")
        }
    };

    let status = Command::new(&windres)
        .args(["potacord.rc", "-O", "coff", "-o"])
        .arg(&out_obj)
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", out_obj.display());
        }
        Ok(s) => {
            println!("cargo:warning=windres failed with status {s}; exe icon not embedded");
        }
        Err(e) => {
            println!("cargo:warning=windres not available ({e}); exe icon not embedded");
        }
    }
}
