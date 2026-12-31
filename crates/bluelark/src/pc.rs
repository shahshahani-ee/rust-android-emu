//! Checks that this PC can run Android, and turns on the Windows feature it needs.

use crate::dialog::{self, Question};
use crate::paths;
use anyhow::{ensure, Result};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    CreateMutexW, GetExitCodeProcess, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

const DONE: u32 = 0;
const DONE_AFTER_RESTART: u32 = 3010;
const SMALL_PC_MB: u64 = 7_000;

/// Held while Bluelark runs, because two of them would damage Android's disk.
pub struct OnlyOne(HANDLE);

impl OnlyOne {
    /// `None` if Bluelark is already running.
    pub fn claim() -> Result<Option<Self>> {
        // SAFETY: the name is a constant; the last error belongs to the call before.
        unsafe {
            let handle = CreateMutexW(None, false, w!(r"Local\Bluelark"))?;
            let taken = GetLastError() == ERROR_ALREADY_EXISTS;
            let claim = Self(handle);
            Ok((!taken).then_some(claim))
        }
    }
}

impl Drop for OnlyOne {
    fn drop(&mut self) {
        // SAFETY: the handle came from `CreateMutexW` and is not used again.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn can_run_android() -> bool {
    // SAFETY: loads a Windows library from its own folder. It is missing while the feature is
    // off, and nothing may call it then.
    let library = unsafe {
        LoadLibraryExW(w!("WinHvPlatform.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
    };
    library.is_ok() && whpx_backend::probe_capabilities().is_ok_and(|found| found.hypervisor_present)
}

/// `true` if Android can start now.
pub fn is_ready() -> Result<bool> {
    if can_run_android() {
        return Ok(true);
    }
    let answer = dialog::ask(&Question {
        heading: "Turn on a Windows feature?",
        text: "Android needs \"Windows Hypervisor Platform\". Windows asks for an administrator's \
               permission, and the PC has to restart afterwards.\n\nIf it is already on, \
               virtualization is turned off in the PC's BIOS or UEFI settings, often under the \
               name Intel VT-x or AMD-V.",
        accept: "Turn it on",
        cancel: true,
        option: None,
    })?;
    if !answer.accepted {
        return Ok(false);
    }
    let result = turn_on_feature()?;
    ensure!(
        [DONE, DONE_AFTER_RESTART].contains(&result),
        "Windows could not turn the feature on (code {result})."
    );
    dialog::tell("Restart the PC", "The feature is on after a restart. Then start Bluelark again.");
    Ok(false)
}

fn turn_on_feature() -> Result<u32> {
    let program = HSTRING::from(paths::system_program("dism.exe").as_path());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: w!("/online /enable-feature /featurename:HypervisorPlatform /all /norestart"),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let mut code = 0;
    // SAFETY: the texts outlive the call, and the process handle is closed once.
    unsafe {
        ShellExecuteExW(&mut info)?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let result = GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess)?;
        result?;
    }
    Ok(code)
}

/// Memory for Android in MB; less on a small PC.
pub fn android_memory() -> usize {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: the structure knows its own size.
    let known = unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok();
    if known && status.ullTotalPhys / (1 << 20) < SMALL_PC_MB { 2048 } else { 3072 }
}
