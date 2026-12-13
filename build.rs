//! For Windows builds, embed the icon and version details in the programs,
//! so Explorer, shortcuts, the taskbar and the installer show them.
//!
//! Uses MinGW's `windres` (set `WINDRES` to use another). Other targets need
//! nothing and skip all of this.

use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

#[path = "src/icon.rs"]
#[allow(dead_code)]
mod icon;

/// Icon sizes Windows picks from, for lists, shortcuts and large views.
const ICON_SIZES: [usize; 8] = [16, 20, 24, 32, 40, 48, 64, 128];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        println!("cargo:warning=no icon embedded: only the GNU (MinGW) toolchain is supported");
        return;
    }

    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    fs::write(out.join("oxterm.ico"), icon::ico(&ICON_SIZES)).expect("write icon");

    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets the version");
    let numbers: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|n| n.parse().unwrap_or(0))
        .collect();
    let comma = format!("{},{},{},0", numbers[0], numbers[1], numbers[2]);
    let rc = format!(
        r#"1 ICON "oxterm.ico"
1 VERSIONINFO
FILEVERSION {comma}
PRODUCTVERSION {comma}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Oxterm"
      VALUE "FileDescription", "Oxterm"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "Oxterm"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "Licensed under the Apache License 2.0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    fs::write(out.join("oxterm.rc"), rc).expect("write resource script");

    let windres = env::var("WINDRES").unwrap_or_else(|_| {
        if cfg!(windows) {
            "windres".into()
        } else {
            "x86_64-w64-mingw32-windres".into()
        }
    });
    let object = out.join("oxterm-resources.o");
    let status = Command::new(&windres)
        .current_dir(&out)
        .args(["--input", "oxterm.rc", "--output-format=coff", "--output"])
        .arg(&object)
        .status();
    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", object.display());
        }
        Ok(s) => panic!("{windres} failed ({s})"),
        Err(e) => println!("cargo:warning=no icon embedded: can't run {windres}: {e}"),
    }
}
