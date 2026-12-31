//! Lists the Bluetooth LE devices this PC can see.

use std::process::ExitCode;

const USAGE: &str = "Usage: ble-scan [--seconds N]   (1 to 3600, default 20)";
const DEFAULT_SECONDS: u64 = 20;
const MAX_SECONDS: u64 = 3600;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Scan { seconds: u64 },
    Help,
}

fn parse(args: &[String]) -> Result<Command, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => Ok(Command::Scan {
            seconds: DEFAULT_SECONDS,
        }),
        ["-h" | "--help"] => Ok(Command::Help),
        ["--seconds", value] => value
            .parse()
            .ok()
            .filter(|seconds| (1..=MAX_SECONDS).contains(seconds))
            .map(|seconds| Command::Scan { seconds })
            .ok_or_else(|| format!("--seconds must be 1 to {MAX_SECONDS}, not {value:?}")),
        _ => Err(format!("Unexpected arguments: {}", args.join(" "))),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = parse(&args)
        .map_err(|error| format!("{error}\n{USAGE}"))
        .and_then(|command| match command {
            Command::Help => {
                println!("{USAGE}");
                Ok(())
            }
            Command::Scan { seconds } => scan(seconds),
        });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn scan(_seconds: u64) -> Result<(), String> {
    Err("ble-scan works on Windows only.".to_owned())
}

#[cfg(windows)]
fn scan(seconds: u64) -> Result<(), String> {
    use std::time::{Duration, Instant};

    use emu_bt::device::DeviceTable;
    use emu_bt::scanner::{ScanEvent, Scanner};

    let scanner = Scanner::start()
        .map_err(|e| format!("Could not start scanning. Is Bluetooth turned on? ({e})"))?;
    println!("Scanning for {seconds} s...");

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut table = DeviceTable::default();
    let mut unreadable = 0u32;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match scanner.events().recv_timeout(left) {
            Ok(ScanEvent::Advert(advert)) => table.record(&advert),
            Ok(ScanEvent::Unreadable(_)) => unreadable += 1,
            Ok(ScanEvent::Stopped(error)) => {
                return Err(format!(
                    "Windows stopped the scan. Is Bluetooth turned on? ({error:?})"
                ));
            }
            Err(_) => break,
        }
    }
    drop(scanner);

    report::print(&table.by_signal());
    if unreadable > 0 {
        println!("{unreadable} packets could not be read.");
    }
    Ok(())
}

#[cfg(windows)]
mod report {
    use emu_bt::advert::ServiceId;
    use emu_bt::device::Device;

    pub fn print(devices: &[&Device]) {
        println!(
            "\n{:<17}  {:<8}  {:>4}  {:>7}  {:<7}  {:<26}  DETAILS",
            "ADDRESS", "TYPE", "RSSI", "PACKETS", "CONNECT", "NAME"
        );
        for device in devices {
            println!("{}", row(device));
        }
        let named = devices.iter().filter(|d| d.name.is_some()).count();
        let connectable = devices.iter().filter(|d| d.connectable).count();
        println!(
            "\n{} addresses, {named} with a name, {connectable} connectable.",
            devices.len()
        );
    }

    fn row(device: &Device) -> String {
        format!(
            "{:<17}  {:<8}  {:>4}  {:>7}  {:<7}  {:<26}  {}",
            device.address.to_string(),
            device.address_kind.to_string(),
            device.strongest_rssi_dbm,
            device.packets,
            if device.connectable { "yes" } else { "no" },
            device.name.as_deref().unwrap_or("-"),
            details(device)
        )
    }

    fn details(device: &Device) -> String {
        let company = device.company.map(company_label);
        let services = device.services.iter().map(service_label);
        company
            .into_iter()
            .chain(services)
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn company_label(id: u16) -> String {
        match id {
            0x0006 => "Microsoft".to_owned(),
            0x004C => "Apple".to_owned(),
            0x006B => "Polar".to_owned(),
            0x0075 => "Samsung".to_owned(),
            0x00E0 => "Google".to_owned(),
            _ => format!("company {id:04X}"),
        }
    }

    fn service_label(id: &ServiceId) -> String {
        match id {
            ServiceId::Short(0x180D) => "Heart Rate".to_owned(),
            ServiceId::Short(0x180F) => "Battery".to_owned(),
            ServiceId::Short(0x1812) => "Keyboard/mouse (HID)".to_owned(),
            ServiceId::Short(0xFE8D) => "Muse (Interaxon)".to_owned(),
            ServiceId::Short(0xFEEE) => "Polar service".to_owned(),
            _ => format!("service {id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Command, String> {
        parse(&words.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn scans_for_the_default_time_without_arguments() {
        assert_eq!(
            parse_words(&[]),
            Ok(Command::Scan {
                seconds: DEFAULT_SECONDS
            })
        );
    }

    #[test]
    fn accepts_a_time_within_limits() {
        assert_eq!(
            parse_words(&["--seconds", "5"]),
            Ok(Command::Scan { seconds: 5 })
        );
    }

    #[test]
    fn rejects_bad_times_and_unknown_arguments() {
        for words in [
            &["--seconds", "0"][..],
            &["--seconds", "3601"],
            &["--seconds", "-1"],
            &["--seconds", "abc"],
            &["--seconds"],
            &["--fast"],
        ] {
            assert!(parse_words(words).is_err(), "{words:?}");
        }
    }
}
