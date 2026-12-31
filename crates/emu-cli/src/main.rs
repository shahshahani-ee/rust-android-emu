use anyhow::Result;
use clap::{Parser, Subcommand};
use emu_cli::{start_android, AndroidOptions};
use std::path::{Path, PathBuf};
use vmm_core::VmConfig;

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
                title: "Rust Android Emulator".to_string(),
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
            start_android(AndroidOptions {
                sdk_dir,
                data_dir,
                title: "Rust Android Emulator".to_string(),
                ram_mb,
                vcpus,
                width,
                height,
                use_gfxstream: !no_gfxstream,
                adb_port,
                bt_test_device,
                install_apk,
                headless,
                kernel_log,
                interactive,
                max_seconds,
                shell_cmd,
            })?;
        }
    }

    Ok(())
}
