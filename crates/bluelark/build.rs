//! Adds the icon, version details and manifest to the program.

use std::path::{Path, PathBuf};
use std::process::Command;

const KITS: &str = r"C:\Program Files (x86)\Windows Kits\10\bin";

fn main() {
    println!("cargo:rerun-if-changed=res");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let script = out.join("app.rc");
    std::fs::write(&script, resources(&version)).unwrap();
    let compiled = out.join("app.res");
    let done = Command::new(resource_compiler())
        .arg("/nologo")
        .arg("/fo")
        .arg(&compiled)
        .arg("/i")
        .arg(Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("res"))
        .arg(&script)
        .status()
        .expect("rc.exe did not start");
    assert!(done.success(), "rc.exe failed");
    println!("cargo:rustc-link-arg={}", compiled.display());
    println!("cargo:rustc-link-arg=/MANIFEST:NO");
    // Windows' libraries come from Windows only, never from the folder the setup lies in.
    println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");
    // These two exist only once the Windows feature is on, and Bluelark offers to turn it on.
    println!("cargo:rustc-link-arg=/DELAYLOAD:WinHvPlatform.dll");
    println!("cargo:rustc-link-arg=/DELAYLOAD:WinHvEmulation.dll");
    println!("cargo:rustc-link-arg=delayimp.lib");
}

/// The newest one that the Windows SDK brings along.
fn resource_compiler() -> PathBuf {
    let mut found: Vec<PathBuf> = std::fs::read_dir(KITS)
        .expect("the Windows SDK is missing")
        .flatten()
        .map(|version| version.path().join(r"x64\rc.exe"))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found.pop().expect("rc.exe is missing from the Windows SDK")
}

fn resources(version: &str) -> String {
    let numbers = format!("{},0", version.replace('.', ","));
    format!(
        r#"1 ICON "bluelark.ico"
1 24 "app.manifest"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "FileDescription", "Bluelark"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "Bluelark"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "Bluelark.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}
