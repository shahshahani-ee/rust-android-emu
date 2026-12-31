//! Bluelark: Android 14 in a window. One program does it all: started from anywhere, it installs
//! itself; started from where it is installed, it runs Android.
#![windows_subsystem = "windows"]

mod dialog;
mod hash;
mod install;
mod parts;
mod paths;
mod pc;

use anyhow::{ensure, Context, Result};
use emu_cli::{start_android, AndroidOptions};
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;

/// Not the ports of Google's emulator or of this project's command line.
const ADB_PORT: u16 = 5657;
const MOST_PROCESSORS: u32 = 4;

fn main() {
    if let Err(error) = start_log()
        && !has("--quiet")
    {
        dialog::tell("There will be no log", &format!("{error:#}"));
    }
    if let Err(error) = run() {
        log::error!("{error:?}");
        let log = paths::log().unwrap_or_default();
        if !has("--quiet") {
            let text = format!("{error:#}\n\nDetails are in {}", log.display());
            dialog::tell("Bluelark has a problem", &text);
        }
        std::process::exit(1);
    }
}

fn has(option: &str) -> bool {
    std::env::args().skip(1).any(|given| given == option)
}

fn start_log() -> Result<()> {
    let path = paths::log()?;
    fs::create_dir_all(path.parent().context("no folder for the log")?)?;
    // One long log would grow forever.
    const LARGE: u64 = 5_000_000;
    if fs::metadata(&path).is_ok_and(|file| file.len() > LARGE) {
        fs::remove_file(&path)?;
    }
    let file = File::options().create(true).append(true).open(&path)?;
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(file)))
        .init();
    std::panic::set_hook(Box::new(|panic| log::error!("{panic}")));
    Ok(())
}

fn run() -> Result<()> {
    let quiet = has("--quiet");
    let Some(claim) = pc::OnlyOne::claim()? else {
        ensure!(!quiet, "Bluelark is running");
        dialog::tell("Bluelark is already running", "Close its window first, then try again.");
        return Ok(());
    };
    if has("--uninstall") {
        return install::uninstall(quiet);
    }
    let this = std::env::current_exe()?;
    let installed = paths::program()?;
    if !is_same_file(&this, &installed) {
        let done = install::install(&this, quiet)?;
        drop(claim);
        if done && !quiet {
            Command::new(installed).spawn()?;
        }
        return Ok(());
    }
    if !pc::is_ready()? {
        return Ok(());
    }
    let Some(sdk) = parts::provide()? else {
        return Ok(());
    };
    start(&sdk)
}

fn is_same_file(one: &Path, other: &Path) -> bool {
    match (one.canonicalize(), other.canonicalize()) {
        (Ok(one), Ok(other)) => one == other,
        _ => false,
    }
}

fn start(sdk: &Path) -> Result<()> {
    let data_dir = paths::android_data()?;
    if !data_dir.exists() {
        dialog::tell(
            "Android is ready",
            "The first start takes a minute or two, and the window stays black at first.\n\n\
             To install an app, drag its APK file onto the window.",
        );
    }
    let processors = std::thread::available_parallelism().map_or(1, |count| count.get() as u32);
    start_android(AndroidOptions {
        sdk_dir: sdk.join(parts::IMAGE),
        data_dir,
        title: "Bluelark".to_owned(),
        ram_mb: pc::android_memory(),
        vcpus: processors.min(MOST_PROCESSORS),
        width: 1080,
        height: 1920,
        use_gfxstream: true,
        adb_port: ADB_PORT,
        bt_test_device: false,
        install_apk: None,
        headless: false,
        kernel_log: false,
        interactive: false,
        max_seconds: None,
        shell_cmd: None,
    })
}
