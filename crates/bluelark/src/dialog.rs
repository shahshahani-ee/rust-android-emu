//! Questions, messages and progress, shown with Windows' own dialogs.

use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use windows::core::{w, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, IDCANCEL, SW_SHOWNORMAL};

const TITLE: PCWSTR = w!("Bluelark");
/// The program's icon in its resources.
const ICON: PCWSTR = PCWSTR(1 as *const u16);
const ACCEPT: i32 = 100;
const BAR_LENGTH: u64 = 1000;

pub struct Question<'a> {
    pub heading: &'a str,
    /// May contain links: `<a href="https://...">text</a>`.
    pub text: &'a str,
    pub accept: &'a str,
    /// Without one, there is only the button that closes the dialog.
    pub cancel: bool,
    /// Text of a box to tick, and whether it starts ticked.
    pub option: Option<(&'a str, bool)>,
}

pub struct Answer {
    pub accepted: bool,
    pub option: bool,
}

pub fn ask(question: &Question) -> Result<Answer> {
    let heading = HSTRING::from(question.heading);
    let text = HSTRING::from(question.text);
    let accept = HSTRING::from(question.accept);
    let (option, ticked) = question.option.unwrap_or(("", false));
    let option = HSTRING::from(option);
    let buttons = [TASKDIALOG_BUTTON { nButtonID: ACCEPT, pszButtonText: PCWSTR(accept.as_ptr()) }];
    let mut config = config(&heading, &text);
    config.cButtons = 1;
    config.pButtons = buttons.as_ptr();
    config.pfCallback = Some(open_links);
    config.dwFlags = config.dwFlags | TDF_ENABLE_HYPERLINKS;
    if question.cancel {
        config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
    }
    if question.option.is_some() {
        config.pszVerificationText = PCWSTR(option.as_ptr());
    }
    if ticked {
        config.dwFlags = config.dwFlags | TDF_VERIFICATION_FLAG_CHECKED;
    }
    let (mut button, mut ticked) = (0, BOOL(0));
    // SAFETY: all texts and the button list outlive the call.
    unsafe { TaskDialogIndirect(&config, Some(&mut button), None, Some(&mut ticked))? };
    Ok(Answer { accepted: button == ACCEPT, option: ticked.as_bool() })
}

pub fn tell(heading: &str, text: &str) {
    let question = Question { heading, text, accept: "Close", cancel: false, option: None };
    if let Err(error) = ask(&question) {
        log::error!("No dialog for \"{heading}\": {error}");
    }
}

fn config(heading: &HSTRING, text: &HSTRING) -> TASKDIALOGCONFIG {
    TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        // SAFETY: asks for this program's own module.
        hInstance: unsafe { GetModuleHandleW(None) }.unwrap_or_default().into(),
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT,
        pszWindowTitle: TITLE,
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: ICON },
        pszMainInstruction: PCWSTR(heading.as_ptr()),
        pszContent: PCWSTR(text.as_ptr()),
        ..Default::default()
    }
}

unsafe extern "system" fn open_links(
    window: HWND,
    event: TASKDIALOG_NOTIFICATIONS,
    _: WPARAM,
    address: LPARAM,
    _: isize,
) -> HRESULT {
    if event == TDN_HYPERLINK_CLICKED {
        // SAFETY: Windows passes the address from the dialog's own text.
        unsafe {
            ShellExecuteW(window, w!("open"), PCWSTR(address.0 as _), None, None, SW_SHOWNORMAL);
        }
    }
    S_OK
}

/// What a running job tells the person waiting for it.
#[derive(Default)]
pub struct Progress {
    text: Mutex<String>,
    /// Done and total; without it, the bar only shows that something is going on.
    amount: Mutex<Option<(u64, u64)>>,
    cancelled: AtomicBool,
    finished: AtomicBool,
}

impl Progress {
    pub fn show(&self, text: String, amount: Option<(u64, u64)>) {
        *self.text.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = text;
        *self.amount.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = amount;
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Closes the dialog when the job ends, also by a panic.
struct Finish<'a>(&'a Progress);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Release);
    }
}

/// Runs `job` while a dialog shows its progress and offers to cancel it.
pub fn while_waiting<T: Send>(
    heading: &str,
    job: impl FnOnce(&Progress) -> Result<T> + Send,
) -> Result<T> {
    let progress = Progress::default();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let _finish = Finish(&progress);
            job(&progress)
        });
        let (heading, text) = (HSTRING::from(heading), HSTRING::from(" "));
        let mut config = config(&heading, &text);
        config.dwCommonButtons = TDCBF_CANCEL_BUTTON;
        config.dwFlags = config.dwFlags | TDF_SHOW_PROGRESS_BAR | TDF_CALLBACK_TIMER | TDF_CAN_BE_MINIMIZED;
        config.pfCallback = Some(update);
        config.lpCallbackData = &raw const progress as isize;
        // SAFETY: the texts and `progress` outlive the call.
        let shown = unsafe { TaskDialogIndirect(&config, None, None, None) };
        if shown.is_err() {
            progress.cancel();
        }
        let result = worker.join().map_err(|_| anyhow!("the job stopped unexpectedly"))?;
        shown?;
        result
    })
}

unsafe extern "system" fn update(
    window: HWND,
    event: TASKDIALOG_NOTIFICATIONS,
    _: WPARAM,
    _: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: `while_waiting` passes its `Progress`, which outlives the dialog.
    let progress = unsafe { &*(data as *const Progress) };
    let finished = progress.finished.load(Ordering::Acquire);
    if event == TDN_BUTTON_CLICKED && !finished {
        // The dialog stays until the job has stopped.
        progress.cancel();
        return S_FALSE;
    }
    if event != TDN_TIMER {
        return S_OK;
    }
    // SAFETY: only sends messages to the dialog that made this call.
    let send = |message: TASKDIALOG_MESSAGES, first: usize, second: isize| unsafe {
        SendMessageW(window, message.0 as u32, WPARAM(first), LPARAM(second));
    };
    if finished {
        send(TDM_CLICK_BUTTON, IDCANCEL.0 as usize, 0);
        return S_OK;
    }
    let text = if progress.is_cancelled() {
        "Stopping...".to_owned()
    } else {
        progress.text.lock().map(|text| text.clone()).unwrap_or_default()
    };
    let text = HSTRING::from(text);
    send(TDM_UPDATE_ELEMENT_TEXT, TDE_CONTENT.0 as usize, text.as_ptr() as isize);
    let amount = progress.amount.lock().map(|amount| *amount).unwrap_or_default();
    send(TDM_SET_MARQUEE_PROGRESS_BAR, usize::from(amount.is_none()), 0);
    match amount {
        Some((done, total)) => {
            let position = done.min(total) * BAR_LENGTH / total.max(1);
            send(TDM_SET_PROGRESS_BAR_RANGE, 0, (BAR_LENGTH as isize) << 16);
            send(TDM_SET_PROGRESS_BAR_POS, position as usize, 0);
        }
        None => send(TDM_SET_PROGRESS_BAR_MARQUEE, 1, 0),
    }
    S_OK
}
