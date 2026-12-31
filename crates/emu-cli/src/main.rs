use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use vmm_core::{DiskConfig, VmConfig};

/// Outside 5554-5585, which adb scans for Google's emulator, and not the 5555 used by the
/// original copy of this project, so both can run at once.
const DEFAULT_ADB_PORT: u16 = 5655;

#[derive(Parser, Debug)]
#[command(name = "rust-android-emu", about = "Rust-based Windows WHPX Android 13 emulator")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Probe Windows Hypervisor Platform (WHPX) availability and capabilities
    Probe,
    /// Boot a raw Linux/Android x86_64 bzImage kernel with serial console output
    Boot {
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initrd: Option<PathBuf>,
        #[arg(
            long,
            default_value = "console=ttyS0,115200 earlyprintk=serial,0x3f8,115200 keep_bootcon nokaslr"
        )]
        cmdline: String,
        #[arg(long, default_value_t = 2048)]
        ram_mb: usize,
        #[arg(long, default_value_t = 1)]
        vcpus: u32,
        #[arg(long)]
        max_seconds: Option<u64>,
    },
    /// Boot the prebuilt Android (API 34/33) x86_64 SDK system image with 4-vCPU SMP + Gfxstream 3D
    #[command(alias = "android")]
    Android13 {
        /// Path to the Android x86_64 SDK system image directory
        /// (defaults to `android-34\google_apis\x86_64` for ARM64 libndk_translation + Google APIs
        /// if installed, otherwise `android-33\google_apis\x86_64` or `android-33\default\x86_64`)
        #[arg(long)]
        sdk_dir: Option<PathBuf>,
        /// Directory for writable per-VM disk images (userdata.img, encryptionkey.img)
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Guest RAM in MiB
        #[arg(long, default_value_t = 3072)]
        ram_mb: usize,
        /// Number of vCPUs (SMP)
        #[arg(long, default_value_t = 4)]
        vcpus: u32,
        /// Display width in pixels (default 1080x1920 Full HD portrait phone, auto-rotates to 1920x1080 landscape)
        #[arg(long, default_value_t = 1080)]
        width: u32,
        /// Display height in pixels (default 1080x1920 Full HD portrait phone, auto-rotates to 1920x1080 landscape)
        #[arg(long, default_value_t = 1920)]
        height: u32,
        /// Disable hardware gfxstream 3D backend (fall back to pure 2D virtio-gpu)
        #[arg(long, default_value_t = false)]
        no_gfxstream: bool,
        /// Host localhost TCP port forwarded to Android adbd (10.0.2.15:5555)
        #[arg(long, default_value_t = DEFAULT_ADB_PORT)]
        adb_port: u16,
        /// Add a simulated Bluetooth heart-rate sensor that needs pairing
        #[arg(long, default_value_t = false)]
        bt_test_device: bool,
        /// Optional path to an APK to automatically install once Android boots
        #[arg(long)]
        install_apk: Option<PathBuf>,
        /// Run without opening a GUI window (for CLI/automated testing)
        #[arg(long, default_value_t = false)]
        headless: bool,
        /// Print every kernel message on the terminal; slows Android down
        #[arg(long, default_value_t = false)]
        kernel_log: bool,
        /// Forward terminal stdin into Android's /dev/hvc0 shell
        #[arg(long, default_value_t = false)]
        interactive: bool,
        /// Optional max run duration in seconds
        #[arg(long)]
        max_seconds: Option<u64>,
        /// Optional diagnostic shell command sent to Android's hvc0 console after boot
        #[arg(long)]
        shell_cmd: Option<String>,
    },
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

fn resolve_android13_sdk_dir(cli_sdk_dir: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = cli_sdk_dir {
        return dir;
    }
    let images = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(r"Android\Sdk\system-images");
    let candidates = [
        r"android-34\google_apis\x86_64",
        r"android-33\google_apis\x86_64",
        r"android-33\default\x86_64",
    ]
    .map(|name| images.join(name));
    candidates
        .iter()
        .find(|dir| dir.join("system.img").is_file())
        .unwrap_or(&candidates[0])
        .clone()
}

fn resolve_data_dir(cli_data_dir: Option<PathBuf>, sdk_dir: &Path) -> PathBuf {
    if let Some(dir) = cli_data_dir {
        return dir;
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\..\images");
    let sdk_str = sdk_dir.to_string_lossy().to_ascii_lowercase();
    if sdk_str.contains("android-34") && sdk_str.contains("google_apis") {
        base.join("android34_google_apis")
    } else if sdk_str.contains("google_apis_playstore") {
        base.join("google_apis_playstore")
    } else if sdk_str.contains("google_apis") {
        base.join("google_apis")
    } else {
        base
    }
}

fn ensure_writable_images(sdk_dir: &Path, data_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(data_dir)?;

    let enc_dst = data_dir.join("encryptionkey.img");
    if !enc_dst.exists() {
        let enc_src = sdk_dir.join("encryptionkey.img");
        log::info!("Copying {:?} -> {:?}", enc_src, enc_dst);
        fs::copy(&enc_src, &enc_dst)?;
    }

    let userdata_dst = data_dir.join("userdata.img");
    if !userdata_dst.exists() {
        log::info!("Creating 2 GiB ext4 userdata image at {:?}", userdata_dst);
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&userdata_dst)?;
        f.set_len(2 * 1024 * 1024 * 1024)?;
        drop(f);

        if let Some((mke2fs, conf)) = find_mke2fs(sdk_dir) {
            let mut cmd = Command::new(&mke2fs);
            if conf.exists() {
                cmd.env("MKE2FS_CONFIG", &conf);
            }
            let status = cmd
                .args(["-t", "ext4", "-b", "4096", "-O", "encrypt,quota,verity", "-F"])
                .arg(&userdata_dst)
                .status()
                .context("Failed to execute mke2fs.exe")?;
            if !status.success() {
                anyhow::bail!("mke2fs failed formatting {:?}", userdata_dst);
            }
        } else {
            log::warn!("mke2fs.exe not found; userdata.img left unformatted");
        }
    }

    Ok((userdata_dst, enc_dst))
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();

    match cli.command {
        Commands::Probe => {
            let caps = whpx_backend::probe_capabilities()?;
            println!("=== WHPX Probe ===");
            println!("Hypervisor Present : {}", caps.hypervisor_present);
            println!("Features           : 0x{:016X}", caps.features);
            println!("  - PartialUnmap   : {}", (caps.features & 0x1) != 0);
            println!("  - LocalApicEmu   : {}", (caps.features & 0x2) != 0);
            println!("  - Xsave          : {}", (caps.features & 0x4) != 0);
            println!("  - DirtyPageTrack : {}", (caps.features & 0x8) != 0);
            println!("  - SpecCtrl       : {}", (caps.features & 0x10) != 0);
            println!("Extended VM Exits  : 0x{:016X}", caps.extended_vm_exits);
            println!("Processor Vendor   : {}", caps.processor_vendor);
            println!("Processor Features : 0x{:016X}", caps.processor_features);
            if !caps.hypervisor_present {
                anyhow::bail!(
                    "WHPX is not enabled. Enable 'Windows Hypervisor Platform' in Windows Optional Features and reboot."
                );
            }
        }
        Commands::Boot {
            kernel,
            initrd,
            cmdline,
            ram_mb,
            vcpus,
            max_seconds,
        } => {
            vmm_core::run_vm(VmConfig {
                kernel_path: kernel,
                initrd_path: initrd,
                cmdline,
                ram_mb,
                vcpu_count: vcpus,
                disks: Vec::new(),
                display_width: 540,
                display_height: 960,
                gfxstream_lib_dir: None,
                adb_port: DEFAULT_ADB_PORT,
                bt_test_device: false,
                adb_path: None,
                install_apk: None,
                headless: true,
                interactive_console: false,
                max_seconds,
                shell_cmd: None,
            })?;
        }
        Commands::Android13 {
            sdk_dir,
            data_dir,
            ram_mb,
            vcpus,
            width,
            height,
            no_gfxstream,
            adb_port,
            bt_test_device,
            install_apk,
            headless,
            kernel_log,
            interactive,
            max_seconds,
            shell_cmd,
        } => {
            let sdk_dir = resolve_android13_sdk_dir(sdk_dir);
            let data_dir = resolve_data_dir(data_dir, &sdk_dir);
            log::info!("Using Android SDK image: {:?} (data dir: {:?})", sdk_dir, data_dir);
            let (userdata_img, enc_img) = ensure_writable_images(&sdk_dir, &data_dir)?;
            let vbmeta_params = parse_vbmeta_params(&sdk_dir.join("VerifiedBootParams.textproto"))?;
            let gfxstream_lib_dir = if no_gfxstream {
                None
            } else {
                find_gfxstream_dir(&sdk_dir)
            };
            let adb_path = find_adb(&sdk_dir);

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
                if kernel_log {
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
                ram_mb,
                vcpu_count: vcpus,
                disks,
                display_width: width,
                display_height: height,
                gfxstream_lib_dir,
                adb_port,
                bt_test_device,
                adb_path,
                install_apk,
                headless,
                interactive_console: interactive,
                max_seconds,
                shell_cmd,
            })?;
        }
    }

    Ok(())
}
