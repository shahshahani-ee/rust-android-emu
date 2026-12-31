//! Installs Bluelark for the current user, and removes it again. No administrator needed.

use crate::dialog::{self, Question};
use crate::paths;
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{w, Interface, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegDeleteTreeW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink,
    KF_FLAG_DEFAULT,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Notices of the open-source code inside Bluelark.
const LICENCES: &str = "Licences.txt";
const SHORTCUT: &str = "Bluelark.lnk";
/// Makes Bluelark appear under "Installed apps" in Windows' settings.
const ENTRY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Bluelark");

/// Asks first unless `quiet`. `false` if the user says no.
pub fn install(setup: &Path, quiet: bool) -> Result<bool> {
    let mut desktop = true;
    if !quiet {
        let answer = dialog::ask(&Question {
            heading: "Install Bluelark?",
            text: "Bluelark runs Android 14 in a window, with this PC's own Bluetooth LE and \
                   internet.\n\nIt is installed for you only and can be removed in Windows' \
                   settings.",
            accept: "Install",
            cancel: true,
            option: Some(("Put a shortcut on the desktop", true)),
        })?;
        if !answer.accepted {
            return Ok(false);
        }
        desktop = answer.option;
    }
    let program = paths::program()?;
    fs::create_dir_all(paths::program_dir()?)?;
    fs::write(&program, fs::read(setup)?).context("Bluelark could not be copied")?;
    fs::write(paths::program_dir()?.join(LICENCES), include_str!("../res/licences.txt"))?;
    create_shortcut(&program, &known_folder(&FOLDERID_Programs)?.join(SHORTCUT))?;
    if desktop {
        create_shortcut(&program, &known_folder(&FOLDERID_Desktop)?.join(SHORTCUT))?;
    }
    register(&program)?;
    Ok(true)
}

/// Asks first unless `quiet`. Android's apps and data stay unless the user wants them gone.
pub fn uninstall(quiet: bool) -> Result<()> {
    let mut delete_android = false;
    if !quiet {
        let answer = dialog::ask(&Question {
            heading: "Remove Bluelark?",
            text: "Bluelark and the parts it downloaded are removed. Your Android apps and their \
                   data stay on this PC unless you tick the box.",
            accept: "Remove",
            cancel: true,
            option: Some(("Also delete my Android apps and their data for good", false)),
        })?;
        if !answer.accepted {
            return Ok(());
        }
        delete_android = answer.option;
    }
    stop_adb(&paths::sdk()?)?;
    for folder in [&FOLDERID_Programs, &FOLDERID_Desktop] {
        ignore_missing(fs::remove_file(known_folder(folder)?.join(SHORTCUT)))?;
    }
    ignore_missing(fs::remove_file(paths::program_dir()?.join(LICENCES)))?;
    ignore_missing(fs::remove_dir_all(paths::sdk()?))?;
    ignore_missing(fs::remove_dir_all(paths::downloads()?))?;
    if delete_android {
        ignore_missing(fs::remove_dir_all(paths::android_data()?))?;
    }
    // SAFETY: the name is a constant that ends with a zero.
    let removed = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, ENTRY) };
    if removed != ERROR_FILE_NOT_FOUND {
        removed.ok()?;
    }
    if !quiet {
        dialog::tell("Bluelark is removed", "Thank you for trying it.");
    }
    remove_program_later()
}

/// Google's `adb` keeps running after Android closes, which would keep its folder in use. Only
/// the one from `sdk` is stopped; Android Studio may be using its own.
fn stop_adb(sdk: &Path) -> Result<()> {
    let adb = sdk.join(r"platform-tools\adb.exe");
    if !adb.is_file() {
        return Ok(());
    }
    const SCRIPT: &str = "Get-Process adb -ErrorAction SilentlyContinue | \
        Where-Object Path -eq $env:BLUELARK_ADB | ForEach-Object { \
        Stop-Process -InputObject $_ -Force; $_.WaitForExit(5000) | Out-Null }; exit 0";
    let stopped = Command::new(paths::system_program(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("BLUELARK_ADB", &adb)
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    ensure!(stopped.success(), "Android's connection program could not be stopped");
    Ok(())
}

fn ignore_missing(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// A running program cannot delete itself, so Windows does it a moment later. Under another name,
/// so that a new Bluelark installed in the meantime stays.
fn remove_program_later() -> Result<()> {
    let folder = paths::program_dir()?;
    let removed = folder.join(format!("removed-{}.exe", std::process::id()));
    fs::rename(paths::program()?, &removed)?;
    Command::new(paths::system_program("cmd.exe"))
        .raw_arg("/d /c ping -n 4 127.0.0.1 >nul & del /q \"%BLUELARK_OLD%\" & rmdir \"%BLUELARK%\"")
        .env("BLUELARK", folder)
        .env("BLUELARK_OLD", removed)
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: Windows allocates the text; it is copied and then freed once.
    unsafe {
        let text = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = text.to_hstring();
        CoTaskMemFree(Some(text.0 as _));
        Ok(PathBuf::from(path?.to_os_string()))
    }
}

fn create_shortcut(program: &Path, shortcut: &Path) -> Result<()> {
    // SAFETY: plain COM calls on this thread; the texts outlive them.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(program))?;
        link.SetDescription(w!("Android 14 with Bluetooth"))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut), true)?;
    }
    Ok(())
}

fn register(program: &Path) -> Result<()> {
    let path = program.display().to_string();
    let texts = [
        (w!("DisplayName"), "Bluelark".to_owned()),
        (w!("DisplayVersion"), env!("CARGO_PKG_VERSION").to_owned()),
        (w!("DisplayIcon"), path.clone()),
        (w!("Publisher"), "Bluelark project".to_owned()),
        (w!("InstallLocation"), paths::program_dir()?.display().to_string()),
        (w!("UninstallString"), format!("\"{path}\" --uninstall")),
        (w!("QuietUninstallString"), format!("\"{path}\" --uninstall --quiet")),
    ];
    for (name, text) in texts {
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        set(name, REG_SZ.0, text.as_ptr().cast(), size_of_val(text.as_slice()))?;
    }
    for name in [w!("NoModify"), w!("NoRepair")] {
        set(name, REG_DWORD.0, (&raw const YES).cast(), size_of_val(&YES))?;
    }
    Ok(())
}

static YES: u32 = 1;

fn set(name: PCWSTR, kind: u32, data: *const std::ffi::c_void, length: usize) -> Result<()> {
    // SAFETY: the callers pass data of this length that outlives the call.
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, ENTRY, name, kind, Some(data), length as u32) }.ok()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_own_adb_is_stopped() {
        let folder = std::env::temp_dir().join(format!("bluelark-adb-{}", std::process::id()));
        // Any program that keeps running will do.
        let start = |name: &str| {
            let tools = folder.join(name).join("platform-tools");
            fs::create_dir_all(&tools).unwrap();
            fs::copy(paths::system_program("ping.exe"), tools.join("adb.exe")).unwrap();
            Command::new(tools.join("adb.exe"))
                .args(["-n", "60", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap()
        };
        let (mut own, mut other) = (start("own"), start("other"));
        stop_adb(&folder.join("own")).unwrap();
        let own_stopped = own.try_wait().unwrap().is_some();
        let other_stopped = other.try_wait().unwrap().is_some();
        let _ = own.kill();
        let _ = other.kill();
        let _ = (own.wait(), other.wait());
        fs::remove_dir_all(&folder).unwrap();
        assert!(own_stopped);
        assert!(!other_stopped);
    }
}
