//! Write Oxterm's icon as a Windows `.ico` file, for the installer.
//!
//! `cargo run --example write-icon -- oxterm.ico`

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "oxterm.ico".to_string());
    // Shortcut and "Installed apps" sizes; the programs embed their own copy.
    let icon = oxterm::icon::ico(&[16, 20, 24, 32, 40, 48, 64, 128]);
    if let Err(e) = std::fs::write(&path, icon) {
        eprintln!("write-icon: can't write {path}: {e}");
        std::process::exit(1);
    }
}
