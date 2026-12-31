//! Where Bluelark keeps its files. Everything belongs to the current Windows user.

use anyhow::{Context, Result};
use std::path::PathBuf;

fn local_app_data() -> Result<PathBuf> {
    let folder = std::env::var_os("LOCALAPPDATA").context("Windows did not say where apps go")?;
    Ok(PathBuf::from(folder))
}

pub fn program_dir() -> Result<PathBuf> {
    Ok(local_app_data()?.join(r"Programs\Bluelark"))
}

pub fn program() -> Result<PathBuf> {
    Ok(program_dir()?.join("Bluelark.exe"))
}

fn storage() -> Result<PathBuf> {
    Ok(local_app_data()?.join("Bluelark"))
}

/// Google's parts, in the layout of an Android SDK.
pub fn sdk() -> Result<PathBuf> {
    Ok(storage()?.join("sdk"))
}

pub fn downloads() -> Result<PathBuf> {
    Ok(storage()?.join("downloads"))
}

/// The user's Android: installed apps and their data.
pub fn android_data() -> Result<PathBuf> {
    Ok(storage()?.join("android"))
}

pub fn log() -> Result<PathBuf> {
    Ok(storage()?.join("log.txt"))
}

/// The SDK that Android Studio installs, if this PC has one.
pub fn studio_sdk() -> Result<PathBuf> {
    Ok(local_app_data()?.join(r"Android\Sdk"))
}

/// A program that comes with Windows.
pub fn system_program(name: &str) -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windows).join("System32").join(name)
}
