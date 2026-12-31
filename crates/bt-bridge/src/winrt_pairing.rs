//! Pairs a real device with Windows.

use std::time::Duration;
use windows::Devices::Bluetooth::BluetoothLEDevice;
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationCustomPairing, DeviceInformationPairing,
    DevicePairingKinds, DevicePairingRequestedEventArgs, DevicePairingResult,
    DevicePairingResultStatus,
};
use windows::Foundation::{AsyncStatus, IAsyncOperation, TypedEventHandler};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IDOK, MB_ICONQUESTION, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW,
    PostMessageW, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR};

/// Pairing state is read afresh, because a `BluetoothLEDevice` keeps an old copy.
fn pairing_info(device: &BluetoothLEDevice) -> windows::core::Result<DeviceInformationPairing> {
    DeviceInformation::CreateFromIdAsync(&device.DeviceId()?)?
        .get()?
        .Pairing()
}

pub fn is_paired(device: &BluetoothLEDevice) -> bool {
    pairing_info(device)
        .and_then(|info| info.IsPaired())
        .unwrap_or_else(|e| {
            log::warn!("bt-bridge: could not read the Windows pairing state: {e}");
            false
        })
}

/// Pairs without a PIN, or by comparing a number shown on both devices.
///
/// Devices that show a PIN to type in are not supported yet. Gives up soon after `should_stop`
/// returns true, and closes the number-match window if it is still open.
pub fn pair(device: &BluetoothLEDevice, should_stop: &dyn Fn() -> bool) -> Result<(), String> {
    let text = |e: windows::core::Error| e.to_string();
    let info = pairing_info(device).map_err(text)?;
    if info.IsPaired().map_err(text)? {
        return Ok(());
    }
    let name = device
        .Name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let title = format!(
        "Pair Bluetooth device {:012X}",
        device.BluetoothAddress().unwrap_or_default()
    );
    let handler_title = title.clone();
    let custom = info.Custom().map_err(text)?;
    let handler = TypedEventHandler::<
        DeviceInformationCustomPairing,
        DevicePairingRequestedEventArgs,
    >::new(move |_, args| match args.as_ref() {
        Some(args) => answer(args, &name, &handler_title),
        None => Ok(()),
    });
    let token = custom.PairingRequested(&handler).map_err(text)?;
    let result = custom
        .PairAsync(DevicePairingKinds::ConfirmOnly | DevicePairingKinds::ConfirmPinMatch)
        .map_err(text)
        .and_then(|operation| wait(&operation, should_stop));
    let _ = custom.RemovePairingRequested(token);
    close_question(&title);
    describe(result?)
}

fn wait(
    operation: &IAsyncOperation<DevicePairingResult>,
    should_stop: &dyn Fn() -> bool,
) -> Result<DevicePairingResultStatus, String> {
    let text = |e: windows::core::Error| e.to_string();
    while operation.Status().map_err(text)? == AsyncStatus::Started {
        if should_stop() {
            let _ = operation.Cancel();
            return Err("pairing was cancelled or the device went away".to_string());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    operation
        .GetResults()
        .and_then(|result| result.Status())
        .map_err(text)
}

fn answer(
    args: &DevicePairingRequestedEventArgs,
    name: &str,
    title: &str,
) -> windows::core::Result<()> {
    match args.PairingKind()? {
        // The user already asked for this pairing inside Android.
        DevicePairingKinds::ConfirmOnly => args.Accept(),
        DevicePairingKinds::ConfirmPinMatch => {
            let pin = args.Pin()?.to_string_lossy();
            let question = format!(
                "Does \"{name}\" show this number?\n\n{pin}\n\nPress OK only if it matches."
            );
            if confirm(&question, title) {
                args.Accept()
            } else {
                Ok(())
            }
        }
        other => {
            log::warn!("bt-bridge: pairing method {} is not supported yet", other.0);
            Ok(())
        }
    }
}

/// The window has a Cancel button rather than "No", because Windows only lets such a window be
/// closed from outside.
fn confirm(question: &str, title: &str) -> bool {
    // SAFETY: both strings live until the call returns, and no owner window is needed.
    let choice = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(question),
            &HSTRING::from(title),
            MB_OKCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    choice == IDOK
}

/// Closes the question for this device if it is still open. The title holds the address, so no
/// other window matches.
fn close_question(title: &str) {
    // SAFETY: the title lives until the call returns; a window that has gone is just not found.
    unsafe {
        if let Ok(window) = FindWindowW(PCWSTR::null(), &HSTRING::from(title)) {
            let _ = PostMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn describe(status: DevicePairingResultStatus) -> Result<(), String> {
    use DevicePairingResultStatus as S;
    let problem = match status {
        S::Paired | S::AlreadyPaired => return Ok(()),
        S::NotReadyToPair => "the device is not in pairing mode",
        S::ConnectionRejected => "the device refused the connection",
        S::TooManyConnections => "the device is connected to too many others",
        S::AuthenticationTimeout => "the device did not answer in time",
        S::AuthenticationFailure => "the device and Windows did not agree on a key",
        S::RejectedByHandler | S::PairingCanceled => {
            "pairing was cancelled, or needs a PIN, which is not supported yet"
        }
        S::OperationAlreadyInProgress => "Windows is already pairing this device",
        S::RemoteDeviceHasAssociation => "the device is still paired with something else",
        S::AccessDenied => "Windows denied access",
        other => return Err(format!("Windows pairing status {}", other.0)),
    };
    Err(problem.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_question_can_be_closed_from_outside() {
        let title = format!("Pairing window test {}", std::process::id());
        let asked = title.clone();
        let question = std::thread::spawn(move || confirm("Closes by itself.", &asked));
        for _ in 0..100 {
            if question.is_finished() {
                break;
            }
            close_question(&title);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(question.is_finished(), "the window stayed open");
        assert!(!question.join().expect("no panic"));
    }

    #[test]
    fn statuses_become_plain_messages() {
        assert_eq!(describe(DevicePairingResultStatus::Paired), Ok(()));
        assert_eq!(describe(DevicePairingResultStatus::AlreadyPaired), Ok(()));
        let message = describe(DevicePairingResultStatus::NotReadyToPair).expect_err("an error");
        assert!(message.contains("pairing mode"));
        let message = describe(DevicePairingResultStatus::Failed).expect_err("an error");
        assert!(message.contains("19"));
    }
}
