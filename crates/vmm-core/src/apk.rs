use display::SharedFramebuffer;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// Keeps `adb` from opening a console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Guest shell one-liner that:
/// 1. Bridges `eth0` + `wlan1` on `br0` (`10.0.2.15/24` for ADB, policy-routed only for `10.0.2.15`).
/// 2. Enables TCP `adbd` on port `5555`.
/// 3. Starts `hostapd` on `wlan1` (`SSID=AndroidWifi`, bridged to `br0`) and connects Android's
///    native `wlan0` Wi-Fi stack to `AndroidWifi` so all Android apps get a validated Wi-Fi
///    internet connection through the host Windows network stack.
/// 4. Resets any saved `wm` overrides so Android runs natively at physical Full HD portrait
///    (1080x1920 @ 420dpi) and rotates freely when landscape games launch.
pub const GUEST_ADB_NET_BOOTSTRAP_CMD: &str = "su 0 sh -c 'ip link show br0 >/dev/null 2>&1 || ip link add br0 type bridge; ip addr flush dev eth0 2>/dev/null; ip link set eth0 master br0; ip link set eth0 up; ip link set br0 up; ip addr replace 10.0.2.15/24 dev br0; ip route replace 10.0.2.0/24 dev br0 src 10.0.2.15; ip rule del from all lookup main pref 1 2>/dev/null; ip rule del from 10.0.2.15/32 lookup main pref 100 2>/dev/null; ip rule add from 10.0.2.15/32 lookup main pref 100; if [ \"$(getprop service.adb.tcp.port)\" != \"5555\" ]; then setprop service.adb.tcp.port 5555; stop adbd; start adbd; fi; if ! pidof hostapd >/dev/null 2>&1; then mkdir -p /data/vendor/wifi/hostapd; printf \"interface=wlan1\\nbridge=br0\\ndriver=nl80211\\nssid=AndroidWifi\\nhw_mode=g\\nchannel=6\\nwmm_enabled=1\\n\" > /data/vendor/wifi/hostapd/hostapd.conf; chmod 644 /data/vendor/wifi/hostapd/hostapd.conf; /vendor/bin/hw/hostapd -B /data/vendor/wifi/hostapd/hostapd.conf; sleep 1; fi; cmd wifi set-wifi-enabled enabled >/dev/null 2>&1; cmd wifi connect-network AndroidWifi open >/dev/null 2>&1; (i=0; while [ $i -lt 30 ] && [ \"$(getprop sys.boot_completed)\" != \"1\" ]; do sleep 1; i=$((i+1)); done; wm fixed-to-user-rotation disabled; wm user-rotation free; wm size reset; wm density reset) >/dev/null 2>&1 &'";

/// Background APK installer driven by drag-and-drop (or `--install-apk`).
#[derive(Clone)]
pub struct ApkInstaller {
    tx: mpsc::Sender<PathBuf>,
}

impl ApkInstaller {
    pub fn start(
        adb_path: Option<PathBuf>,
        adb_port: u16,
        base_title: String,
        fb: Arc<SharedFramebuffer>,
        bootstrap_guest_adb: Arc<dyn Fn() + Send + Sync>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let title_gen = Arc::new(AtomicU64::new(0));

        std::thread::Builder::new()
            .name("apk-installer".to_string())
            .spawn(move || {
                let adb_exe = adb_path.unwrap_or_else(|| PathBuf::from("adb"));
                let target = format!("127.0.0.1:{adb_port}");

                while let Ok(first) = rx.recv() {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    // Debounce multi-file drops (e.g. split APKs dropped together)
                    let mut batch = vec![first];
                    let deadline = std::time::Instant::now() + Duration::from_millis(180);
                    while let Some(rem) = deadline.checked_duration_since(std::time::Instant::now())
                    {
                        match rx.recv_timeout(rem) {
                            Ok(next) => batch.push(next),
                            Err(_) => break,
                        }
                    }

                    let (apks, ignored) = partition_apk_paths(batch);
                    for bad in &ignored {
                        log::warn!("Ignoring dropped non-APK file: {:?}", bad);
                    }
                    if apks.is_empty() {
                        set_transient_title(
                            &fb,
                            &title_gen,
                            &base_title,
                            "Only .apk files can be installed",
                            Duration::from_secs(3),
                        );
                        continue;
                    }

                    let label = format_batch_label(&apks);
                    log::info!("APK drop received: {} ({} file(s))", label, apks.len());
                    set_status_title(&fb, &title_gen, &base_title, &format!("Installing {label}..."));

                    match install_batch(
                        &adb_exe,
                        &target,
                        &apks,
                        &label,
                        &fb,
                        &title_gen,
                        &base_title,
                        &bootstrap_guest_adb,
                        &stop_flag,
                    ) {
                        Ok(()) => {
                            log::info!("Successfully installed {label} via ADB ({target})");
                            set_transient_title(
                                &fb,
                                &title_gen,
                                &base_title,
                                &format!("Installed {label}!"),
                                Duration::from_secs(4),
                            );
                        }
                        Err(err) => {
                            log::error!("Failed to install {label}: {err}");
                            let short = truncate_status(&err, 64);
                            set_transient_title(
                                &fb,
                                &title_gen,
                                &base_title,
                                &format!("Install failed: {short}"),
                                Duration::from_secs(6),
                            );
                        }
                    }
                }
            })
            .expect("spawn apk-installer thread");

        Self { tx }
    }

    pub fn enqueue(&self, path: PathBuf) {
        let _ = self.tx.send(path);
    }
}

fn is_apk_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
}

fn partition_apk_paths(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut apks = Vec::new();
    let mut ignored = Vec::new();
    for p in paths {
        if is_apk_file(&p) {
            apks.push(p);
        } else {
            ignored.push(p);
        }
    }
    (apks, ignored)
}

fn format_batch_label(apks: &[PathBuf]) -> String {
    match apks.len() {
        0 => "APK".to_string(),
        1 => apks[0]
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app.apk")
            .to_string(),
        n => {
            let first = apks[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("app.apk");
            format!("{first} (+{} more)", n - 1)
        }
    }
}

fn truncate_status(s: &str, max_chars: usize) -> String {
    let first_line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or(s).trim();
    if first_line.chars().count() <= max_chars {
        first_line.to_string()
    } else {
        let mut out: String = first_line.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

fn set_status_title(
    fb: &Arc<SharedFramebuffer>,
    title_gen: &Arc<AtomicU64>,
    base_title: &str,
    status: &str,
) {
    title_gen.fetch_add(1, Ordering::SeqCst);
    fb.set_window_title(format!("{status} | {base_title}"));
}

fn set_transient_title(
    fb: &Arc<SharedFramebuffer>,
    title_gen: &Arc<AtomicU64>,
    base_title: &str,
    status: &str,
    duration: Duration,
) {
    let my_gen = title_gen.fetch_add(1, Ordering::SeqCst) + 1;
    fb.set_window_title(format!("{status} | {base_title}"));
    let fb_c = Arc::clone(fb);
    let gen_c = Arc::clone(title_gen);
    let base_c = base_title.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        if gen_c.load(Ordering::SeqCst) == my_gen {
            fb_c.set_window_title(base_c);
        }
    });
}

fn run_adb(adb_exe: &Path, args: &[&str]) -> Result<(bool, String, String), String> {
    let out = Command::new(adb_exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to execute {:?}: {e}", adb_exe))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Ok((out.status.success(), stdout, stderr))
}

fn is_adb_online(adb_exe: &Path, target: &str) -> bool {
    match run_adb(adb_exe, &["-s", target, "get-state"]) {
        Ok((true, stdout, _)) => stdout.trim() == "device",
        _ => false,
    }
}

/// Keeps setting up adb until it answers, because Android's boot time varies.
pub fn bring_up_adb(
    adb_exe: &Path,
    adb_port: u16,
    bootstrap_guest_adb: &Arc<dyn Fn() + Send + Sync>,
    stop_flag: &AtomicBool,
) {
    const ROUNDS: u32 = 8;
    let target = format!("127.0.0.1:{adb_port}");
    for _ in 0..ROUNDS {
        match ensure_adb_connected(adb_exe, &target, bootstrap_guest_adb, stop_flag) {
            Ok(()) => return,
            Err(_) if stop_flag.load(Ordering::Relaxed) => return,
            Err(e) => log::warn!("{e}; trying again"),
        }
    }
    log::error!("adb never became ready; installing apps will not work");
}

fn ensure_adb_connected(
    adb_exe: &Path,
    target: &str,
    bootstrap_guest_adb: &Arc<dyn Fn() + Send + Sync>,
    stop_flag: &AtomicBool,
) -> Result<(), String> {
    if is_adb_online(adb_exe, target) {
        return Ok(());
    }

    // First try connecting directly (in case guest eth0 + adbd are already configured)
    let _ = run_adb(adb_exe, &["connect", target]);
    if is_adb_online(adb_exe, target) {
        return Ok(());
    }

    // Bootstrap guest eth0 + adbd over /dev/hvc0 and retry
    log::info!("ADB ({target}) not ready yet; bootstrapping guest eth0 + adbd...");
    bootstrap_guest_adb();

    for attempt in 1..=6 {
        if stop_flag.load(Ordering::Relaxed) {
            return Err("VM shutting down".to_string());
        }
        std::thread::sleep(Duration::from_secs(2));
        let _ = run_adb(adb_exe, &["disconnect", target]);
        let res = run_adb(adb_exe, &["connect", target]);
        if is_adb_online(adb_exe, target) {
            log::info!("ADB connected to {target} on attempt {attempt}");
            return Ok(());
        }
        if attempt == 3 {
            // Re-send bootstrap once in case the guest console wasn't ready on the first try
            bootstrap_guest_adb();
        }
        if let Ok((_, stdout, stderr)) = res {
            log::debug!("adb connect attempt {attempt}: stdout='{stdout}' stderr='{stderr}'");
        }
    }

    Err(format!("Could not connect to ADB at {target}"))
}

fn wait_for_boot_completed(
    adb_exe: &Path,
    target: &str,
    label: &str,
    fb: &Arc<SharedFramebuffer>,
    title_gen: &Arc<AtomicU64>,
    base_title: &str,
    stop_flag: &AtomicBool,
) -> Result<(), String> {
    for i in 0..90 {
        if stop_flag.load(Ordering::Relaxed) {
            return Err("VM shutting down".to_string());
        }
        if let Ok((true, stdout, _)) =
            run_adb(adb_exe, &["-s", target, "shell", "getprop", "sys.boot_completed"])
        {
            if stdout.trim() == "1" {
                return Ok(());
            }
        }
        if i == 0 {
            log::info!("Waiting for Android boot to finish before installing {label}...");
            set_status_title(
                fb,
                title_gen,
                base_title,
                &format!("Waiting for Android boot (queued {label})..."),
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    // Proceed anyway if PackageManager might already be up
    Ok(())
}

fn parse_adb_install_result(ok: bool, stdout: &str, stderr: &str) -> Result<(), String> {
    let combined = if stderr.is_empty() {
        stdout.to_string()
    } else if stdout.is_empty() {
        stderr.to_string()
    } else {
        format!("{stdout} | {stderr}")
    };
    if ok && combined.contains("Success") {
        Ok(())
    } else if combined.is_empty() {
        Err("adb install failed with empty output".to_string())
    } else {
        Err(combined)
    }
}

/// Inspect an APK's ZIP central directory to list all `lib/<abi>/<file>.so` entries.
/// Returns `Some("arm64-v8a")` (or `Some("armeabi-v7a")`) when the APK contains ARM-only
/// native libraries that are missing from `lib/x86_64/` (for example, `libmuse_android.so`
/// bundled alongside x86_64 AndroidX libraries). In that case Android's PackageManager would
/// otherwise pick `x86_64` and crash with `UnsatisfiedLinkError` at runtime unless installed
/// with `--abi arm64-v8a` on an image with `libndk_translation.so`.
fn detect_preferred_abi(apk: &Path) -> Option<&'static str> {
    let mut f = File::open(apk).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 22 {
        return None;
    }

    // Read the last up-to-66 KiB to locate the ZIP End-of-Central-Directory (EOCD) record.
    let tail_len = file_len.min(65536 + 22) as usize;
    f.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).ok()?;

    let mut eocd_pos = None;
    for i in (0..=tail_len - 22).rev() {
        if tail[i..i + 4] == [0x50, 0x4B, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos?;
    let cd_size = u32::from_le_bytes(tail[eocd + 12..eocd + 16].try_into().ok()?) as usize;
    let cd_offset = u32::from_le_bytes(tail[eocd + 16..eocd + 20].try_into().ok()?) as u64;
    if cd_size == 0 || cd_size > 32 * 1024 * 1024 || cd_offset + cd_size as u64 > file_len {
        return None;
    }

    f.seek(SeekFrom::Start(cd_offset)).ok()?;
    let mut cd = vec![0u8; cd_size];
    f.read_exact(&mut cd).ok()?;

    let mut libs_x86_64 = HashSet::<String>::new();
    let mut libs_arm64 = HashSet::<String>::new();
    let mut libs_armv7 = HashSet::<String>::new();

    let mut pos = 0usize;
    while pos + 46 <= cd.len() {
        if cd[pos..pos + 4] != [0x50, 0x4B, 0x01, 0x02] {
            break;
        }
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end > cd.len() {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&cd[name_start..name_end]) {
            if let Some(rest) = name.strip_prefix("lib/") {
                if let Some((abi, so)) = rest.split_once('/') {
                    if so.ends_with(".so") && !so.contains('/') {
                        match abi {
                            "x86_64" => {
                                libs_x86_64.insert(so.to_string());
                            }
                            "arm64-v8a" => {
                                libs_arm64.insert(so.to_string());
                            }
                            "armeabi-v7a" => {
                                libs_armv7.insert(so.to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        pos = name_end + extra_len + comment_len;
    }

    if !libs_arm64.is_empty() && libs_arm64.iter().any(|so| !libs_x86_64.contains(so)) {
        return Some("arm64-v8a");
    }
    if !libs_armv7.is_empty() && libs_armv7.iter().any(|so| !libs_x86_64.contains(so)) {
        return Some("armeabi-v7a");
    }
    None
}

fn guest_supports_abi(adb_exe: &Path, target: &str, abi: &str) -> bool {
    if let Ok((true, stdout, _)) =
        run_adb(adb_exe, &["-s", target, "shell", "getprop", "ro.product.cpu.abilist"])
    {
        return stdout.trim().split(',').any(|a| a.trim() == abi);
    }
    false
}

fn install_single_apk(adb_exe: &Path, target: &str, apk: &Path) -> Result<(), String> {
    let apk_str = apk.to_string_lossy();
    if let Some(abi) = detect_preferred_abi(apk) {
        if guest_supports_abi(adb_exe, target, abi) {
            log::info!(
                "APK {:?} has ARM-only native libs missing from x86_64; installing with --abi {}",
                apk.file_name().unwrap_or_default(),
                abi
            );
            let (ok, stdout, stderr) = run_adb(
                adb_exe,
                &["-s", target, "install", "-r", "-t", "--abi", abi, &apk_str],
            )?;
            if parse_adb_install_result(ok, &stdout, &stderr).is_ok() {
                return Ok(());
            }
            log::warn!(
                "Install with --abi {} failed ({} | {}); retrying default ABI",
                abi,
                stdout,
                stderr
            );
        }
    }
    let (ok, stdout, stderr) = run_adb(adb_exe, &["-s", target, "install", "-r", "-t", &apk_str])?;
    parse_adb_install_result(ok, &stdout, &stderr)
}

#[allow(clippy::too_many_arguments)]
fn install_batch(
    adb_exe: &Path,
    target: &str,
    apks: &[PathBuf],
    label: &str,
    fb: &Arc<SharedFramebuffer>,
    title_gen: &Arc<AtomicU64>,
    base_title: &str,
    bootstrap_guest_adb: &Arc<dyn Fn() + Send + Sync>,
    stop_flag: &AtomicBool,
) -> Result<(), String> {
    for apk in apks {
        if !apk.is_file() {
            return Err(format!("File not found: {}", apk.display()));
        }
    }

    ensure_adb_connected(adb_exe, target, bootstrap_guest_adb, stop_flag)?;
    wait_for_boot_completed(adb_exe, target, label, fb, title_gen, base_title, stop_flag)?;
    set_status_title(fb, title_gen, base_title, &format!("Installing {label}..."));

    if apks.len() == 1 {
        return install_single_apk(adb_exe, target, &apks[0]);
    }

    // Multiple APKs dropped together: first try `install-multiple` (split APK bundle)
    let mut owned_args = vec![
        "-s".to_string(),
        target.to_string(),
        "install-multiple".to_string(),
        "-r".to_string(),
        "-t".to_string(),
    ];
    for apk in apks {
        owned_args.push(apk.to_string_lossy().to_string());
    }
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let (ok, stdout, stderr) = run_adb(adb_exe, &arg_refs)?;
    if parse_adb_install_result(ok, &stdout, &stderr).is_ok() {
        return Ok(());
    }

    // Fall back to installing each APK individually (user dropped multiple separate apps)
    log::info!("install-multiple did not succeed; falling back to installing each APK individually");
    let mut errors = Vec::new();
    for apk in apks {
        if let Err(e) = install_single_apk(adb_exe, target, apk) {
            let name = apk
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("app.apk");
            errors.push(format!("{name}: {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_apk_and_non_apk_paths() {
        let (apks, ignored) = partition_apk_paths(vec![
            PathBuf::from(r"C:\Downloads\game.apk"),
            PathBuf::from(r"C:\Downloads\README.txt"),
            PathBuf::from(r"C:\Downloads\PATCH.APK"),
        ]);
        assert_eq!(apks.len(), 2);
        assert_eq!(ignored.len(), 1);
        assert_eq!(format_batch_label(&apks), "game.apk (+1 more)");
        assert_eq!(format_batch_label(&apks[..1]), "game.apk");
    }

    #[test]
    fn parses_adb_install_outputs() {
        assert!(parse_adb_install_result(true, "Performing Streamed Install\nSuccess", "").is_ok());
        let err = parse_adb_install_result(
            false,
            "",
            "Failure [INSTALL_FAILED_OLDER_SDK: Failed parse]",
        )
        .unwrap_err();
        assert!(err.contains("INSTALL_FAILED_OLDER_SDK"));
    }

    fn build_minimal_zip(entries: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for name in entries {
            let local_off = out.len() as u32;
            let nb = name.as_bytes();
            // Local file header (30 bytes + name)
            out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&[0; 12]);
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(nb);

            // Central directory header (46 bytes + name)
            cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            cd.extend_from_slice(&[0; 12]);
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&[0; 8]);
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_off = out.len() as u32;
        let cd_len = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD (22 bytes)
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn detects_arm64_when_apk_has_arm_only_native_libs() {
        let tmp = std::env::temp_dir().join("rust_emu_test_partial_x86_64.apk");
        let zip = build_minimal_zip(&[
            "lib/arm64-v8a/libandroidx.so",
            "lib/arm64-v8a/libmuse_android.so",
            "lib/x86_64/libandroidx.so",
        ]);
        std::fs::write(&tmp, zip).unwrap();
        assert_eq!(detect_preferred_abi(&tmp), Some("arm64-v8a"));
        let _ = std::fs::remove_file(&tmp);

        let tmp2 = std::env::temp_dir().join("rust_emu_test_full_x86_64.apk");
        let zip2 = build_minimal_zip(&[
            "lib/arm64-v8a/libandroidx.so",
            "lib/x86_64/libandroidx.so",
        ]);
        std::fs::write(&tmp2, zip2).unwrap();
        assert_eq!(detect_preferred_abi(&tmp2), None);
        let _ = std::fs::remove_file(&tmp2);
    }
}
