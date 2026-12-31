//! Starts Android from an SDK system image. Shared by the command line and the Bluelark app.

use anyhow::{ensure, Context, Result};
use std::fs::{self, File};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use vmm_core::{DiskConfig, VmConfig};

/// Keeps console programs from opening a window of their own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct AndroidOptions {
    /// Folder with the system image, inside an Android SDK that also has the emulator and
    /// platform tools.
    pub sdk_dir: PathBuf,
    /// Folder for the writable disks, which hold the apps and data.
    pub data_dir: PathBuf,
    pub title: String,
    pub ram_mb: usize,
    pub vcpus: u32,
    pub width: u32,
    pub height: u32,
    pub use_gfxstream: bool,
    pub adb_port: u16,
    pub bt_test_device: bool,
    pub install_apk: Option<PathBuf>,
    pub headless: bool,
    pub kernel_log: bool,
    pub interactive: bool,
    pub max_seconds: Option<u64>,
    pub shell_cmd: Option<String>,
}

fn parse_vbmeta_params(textproto_path: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(textproto_path)
        .with_context(|| format!("Failed to read {textproto_path:?}"))?;
    let mut params = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("param:") {
            let val = rest.trim().trim_matches('"');
            if !val.is_empty() {
                params.push(val.to_string());
            }
        }
    }
    Ok(params)
}

fn find_sdk_root(sdk_dir: &Path) -> Option<PathBuf> {
    sdk_dir.ancestors().nth(4).map(|p| p.to_path_buf())
}

fn find_mke2fs(sdk_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let sdk_root = find_sdk_root(sdk_dir)?;
    let exe = sdk_root.join("platform-tools").join("mke2fs.exe");
    let conf = sdk_root.join("platform-tools").join("mke2fs.conf");
    if exe.exists() {
        Some((exe, conf))
    } else {
        None
    }
}

fn find_gfxstream_dir(sdk_dir: &Path) -> Option<PathBuf> {
    let sdk_root = find_sdk_root(sdk_dir)?;
    let lib64 = sdk_root.join("emulator").join("lib64");
    if lib64.join("libgfxstream_backend.dll").exists() {
        Some(lib64)
    } else {
        None
    }
}

fn find_adb(sdk_dir: &Path) -> Option<PathBuf> {
    let sdk_root = find_sdk_root(sdk_dir)?;
    let exe = sdk_root.join("platform-tools").join("adb.exe");
    if exe.exists() {
        Some(exe)
    } else {
        None
    }
}

const USERDATA_SIZE: u64 = 2 << 30;

fn ensure_writable_images(sdk_dir: &Path, data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(data_dir)?;
    let encryption_key = data_dir.join("encryptionkey.img");
    create_whole(&encryption_key, |unfinished| {
        fs::copy(sdk_dir.join("encryptionkey.img"), unfinished)?;
        Ok(())
    })?;
    let userdata = data_dir.join("userdata.img");
    create_whole(&userdata, |unfinished| format_userdata(sdk_dir, unfinished))?;
    Ok((userdata, encryption_key))
}

/// Creates a missing file under another name first, so that an interrupted start never leaves a
/// half-made disk that later starts would trust.
fn create_whole(path: &Path, create: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    log::info!("Creating {path:?}");
    let unfinished = path.with_extension("unfinished");
    create(&unfinished).with_context(|| format!("Failed to create {path:?}"))?;
    fs::rename(&unfinished, path)?;
    Ok(())
}

/// Makes an empty ext4 disk for Android's apps and data.
fn format_userdata(sdk_dir: &Path, disk: &Path) -> Result<()> {
    let (mke2fs, conf) = find_mke2fs(sdk_dir)
        .context("mke2fs.exe is missing from the SDK's platform-tools")?;
    File::create(disk)?.set_len(USERDATA_SIZE)?;
    let mut cmd = Command::new(&mke2fs);
    if conf.exists() {
        cmd.env("MKE2FS_CONFIG", &conf);
    }
    let status = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-t", "ext4", "-b", "4096", "-O", "encrypt,quota,verity", "-F"])
        .arg(disk)
        .status()
        .context("Failed to execute mke2fs.exe")?;
    ensure!(status.success(), "mke2fs failed formatting {disk:?}");
    Ok(())
}

/// Runs Android until its window is closed.
pub fn start_android(options: AndroidOptions) -> Result<()> {
    let sdk_dir = options.sdk_dir.as_path();
    let (userdata_img, enc_img) = ensure_writable_images(sdk_dir, &options.data_dir)?;
    let vbmeta_params = parse_vbmeta_params(&sdk_dir.join("VerifiedBootParams.textproto"))?;
    let gfxstream_lib_dir = if options.use_gfxstream {
        find_gfxstream_dir(sdk_dir)
    } else {
        None
    };
    let adb_path = find_adb(sdk_dir);

    let mut cmdline_parts = vec![
        "console=hvc0".to_string(),
        // Wiping every page as it is handed out would make even memory that Android only
        // holds back for Windows take up real memory
        "init_on_alloc=0".to_string(),
        // Keeps the log service from copying everything to a console nobody reads
        "androidboot.logcat=*:S".to_string(),
        "nokaslr".to_string(),
        "pci=nocrs".to_string(),
        "androidboot.hardware=ranchu".to_string(),
        "androidboot.qemu=1".to_string(),
        "androidboot.console=hvc0".to_string(),
        "androidboot.boot_devices=pci0000:00/0000:00:03.0".to_string(),
        "androidboot.selinux=permissive".to_string(),
        "androidboot.hardware.hwcomposer=ranchu".to_string(),
        "androidboot.opengles.version=196608".to_string(),
        "androidboot.debug.hwui.renderer=skiagl".to_string(),
        "androidboot.qemu.vsync=60".to_string(),
    ];
    // Each character on the serial port stops the guest once, so only on request. First
    // in line, because the last console becomes /dev/console.
    cmdline_parts.insert(
        0,
        if options.kernel_log {
            "console=ttyS0,115200 earlyprintk=serial,0x3f8,115200 keep_bootcon"
        } else {
            "loglevel=4"
        }
        .to_string(),
    );
    if gfxstream_lib_dir.is_some() {
        cmdline_parts.push("androidboot.hardware.gltransport=virtio-gpu-pipe".to_string());
        cmdline_parts.push("androidboot.qemu.gltransport=virtio-gpu-pipe".to_string());
        cmdline_parts.push("androidboot.hardwareegl=emulation".to_string());
    } else {
        cmdline_parts.push("androidboot.hardware.gralloc=minigbm".to_string());
        cmdline_parts.push("androidboot.hardware.hwcomposer.mode=client".to_string());
        cmdline_parts.push("androidboot.hardwareegl=angle".to_string());
    }
    cmdline_parts.extend(vbmeta_params);
    let cmdline = cmdline_parts.join(" ");

    let disks = vec![
        DiskConfig {
            path: sdk_dir.join("system.img"),
            read_only: true,
            pci_slot: 3, // vda: GPT vbmeta + super
            serial_id: "android-system".to_string(),
        },
        DiskConfig {
            path: sdk_dir.join("vendor.img"),
            read_only: true,
            pci_slot: 4, // vdb
            serial_id: "android-vendor".to_string(),
        },
        DiskConfig {
            path: userdata_img,
            read_only: false,
            pci_slot: 5, // vdc: /data
            serial_id: "android-userdata".to_string(),
        },
        DiskConfig {
            path: enc_img,
            read_only: false,
            pci_slot: 6, // vdd: 0000:00:06.0 -> /metadata
            serial_id: "android-metadata".to_string(),
        },
    ];

    vmm_core::run_vm(VmConfig {
        kernel_path: sdk_dir.join("kernel-ranchu"),
        initrd_path: Some(sdk_dir.join("ramdisk.img")),
        cmdline,
        ram_mb: options.ram_mb,
        vcpu_count: options.vcpus,
        disks,
        display_width: options.width,
        display_height: options.height,
        gfxstream_lib_dir,
        adb_port: options.adb_port,
        bt_test_device: options.bt_test_device,
        adb_path,
        install_apk: options.install_apk,
        headless: options.headless,
        interactive_console: options.interactive,
        max_seconds: options.max_seconds,
        shell_cmd: options.shell_cmd,
        title: options.title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_that_was_not_formatted_is_not_kept() {
        let folder = std::env::temp_dir().join(format!("emu-cli-disk-{}", std::process::id()));
        let sdk = folder.join(r"sdk\system-images\android-34\google_apis\x86_64");
        let tools = folder.join(r"sdk\platform-tools");
        let data = folder.join("data");
        fs::create_dir_all(&sdk).unwrap();
        fs::create_dir_all(&tools).unwrap();
        fs::write(sdk.join("encryptionkey.img"), "key").unwrap();
        let without_program = ensure_writable_images(&sdk, &data).is_err();
        let kept = data.join("userdata.img").exists();
        // A program that fails.
        fs::copy(r"C:\Windows\System32\find.exe", tools.join("mke2fs.exe")).unwrap();
        let failed = ensure_writable_images(&sdk, &data).is_err();
        let kept_after_failure = data.join("userdata.img").exists();
        fs::remove_dir_all(&folder).unwrap();
        assert!(without_program && !kept);
        assert!(failed && !kept_after_failure);
    }
}
