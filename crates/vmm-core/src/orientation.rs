use display::{DisplayRotation, SharedFramebuffer};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Parse a `ROT:...` or `mCurrentRotation=ROTATION_...` line into a `DisplayRotation`.
pub fn parse_rotation_line(line: &str) -> Option<DisplayRotation> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("ROT:") {
        return match rest {
            "ROTATION_0" | "0" => Some(DisplayRotation::Deg0),
            "ROTATION_90" | "90" => Some(DisplayRotation::Deg90),
            "ROTATION_180" | "180" => Some(DisplayRotation::Deg180),
            "ROTATION_270" | "270" => Some(DisplayRotation::Deg270),
            _ => None,
        };
    }
    if trimmed.contains("ROTATION_90") {
        Some(DisplayRotation::Deg90)
    } else if trimmed.contains("ROTATION_270") {
        Some(DisplayRotation::Deg270)
    } else if trimmed.contains("ROTATION_180") {
        Some(DisplayRotation::Deg180)
    } else if trimmed.contains("ROTATION_0") {
        Some(DisplayRotation::Deg0)
    } else {
        None
    }
}

/// Without an answer for this long the shell hangs, and a new one takes over.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Decides when to ask Android for its rotation. Each question starts three programs in the
/// guest, so none is asked while the screen is still: a rotation always redraws it.
struct CheckTimer {
    seen: Option<u64>,
    due: u8,
}

impl CheckTimer {
    /// The rotation can settle just after the last frame, hence a second look.
    const CHECKS_PER_CHANGE: u8 = 2;

    fn new() -> Self {
        Self { seen: None, due: 0 }
    }

    fn is_due(&mut self, drawn: u64, answered: bool) -> bool {
        if self.seen.replace(drawn) != Some(drawn) {
            self.due = Self::CHECKS_PER_CHANGE;
        }
        if self.due == 0 || !answered {
            return false;
        }
        self.due -= 1;
        true
    }
}

/// Spawn a lightweight background watcher that observes Android's real `mCurrentRotation`
/// (`ROTATION_0`, `ROTATION_90`, `ROTATION_180`, `ROTATION_270`) and rotates the Windows
/// host emulator window smoothly via DirectComposition without ever mutating `wm size` or
/// triggering activity relaunches.
pub fn start_rotation_watcher(
    adb_path: Option<PathBuf>,
    adb_port: u16,
    fb: Arc<SharedFramebuffer>,
    drawing: Arc<dyn Fn() -> u64 + Send + Sync>,
    stop_flag: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("rotation-watcher".to_string())
        .spawn(move || {
            let adb_exe = adb_path.unwrap_or_else(|| PathBuf::from("adb"));
            let target = format!("127.0.0.1:{adb_port}");

            // Single persistent in-guest shell loop. Uses `awk` draining stdin cleanly so
            // `dumpsys` never logs `FastPrintWriter: EPIPE` warnings.
            let guest_script = concat!(
                "while [ \"$(getprop sys.boot_completed)\" != \"1\" ]; do sleep 1; done; ",
                "wm fixed-to-user-rotation disabled >/dev/null 2>&1 </dev/null; ",
                "wm user-rotation free >/dev/null 2>&1 </dev/null; ",
                "wm size reset >/dev/null 2>&1 </dev/null; ",
                "wm density reset >/dev/null 2>&1 </dev/null; ",
                "cur=ROTATION_0; echo ROT:ROTATION_0; ",
                "while read -r _; do ",
                "rot=$(dumpsys window displays 2>/dev/null </dev/null | awk '/mCurrentRotation=/ && !p {sub(/.*mCurrentRotation=/, \"\"); sub(/[[:space:]].*/, \"\"); print; p=1}'); ",
                "if [ -n \"$rot\" ] && [ \"$rot\" != \"$cur\" ]; then ",
                "cur=\"$rot\"; echo \"ROT:$rot\"; ",
                "fi; ",
                "echo CHECKED; ",
                "done"
            );

            for _ in 0..10 {
                if stop_flag.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }

            while !stop_flag.load(Ordering::Relaxed) {
                let mut conn = Command::new(&adb_exe);
                conn.args(["connect", &target])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(target_os = "windows")]
                conn.creation_flags(CREATE_NO_WINDOW);
                let _ = conn.status();

                let mut cmd = Command::new(&adb_exe);
                cmd.args(["-s", &target, "shell", guest_script])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                #[cfg(target_os = "windows")]
                cmd.creation_flags(CREATE_NO_WINDOW);

                let Ok(mut child) = cmd.spawn() else {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                };

                let child_id = child.id();
                let stop_killer = Arc::clone(&stop_flag);
                let child_done = Arc::new(AtomicBool::new(false));
                let child_done_c = Arc::clone(&child_done);
                let mut ask = child.stdin.take();
                let answered = Arc::new(AtomicBool::new(true));
                let answered_c = Arc::clone(&answered);
                let drawing = Arc::clone(&drawing);
                std::thread::spawn(move || {
                    let mut checks = CheckTimer::new();
                    let mut asked = Instant::now();
                    while !child_done_c.load(Ordering::Acquire) {
                        let answered = answered_c.load(Ordering::Acquire);
                        let hangs = !answered && asked.elapsed() > ANSWER_TIMEOUT;
                        if hangs {
                            log::warn!("Rotation watcher stopped answering; restarting it");
                        }
                        if hangs || stop_killer.load(Ordering::Relaxed) {
                            #[cfg(target_os = "windows")]
                            {
                                let _ = Command::new("taskkill")
                                    .args(["/PID", &child_id.to_string(), "/F"])
                                    .creation_flags(CREATE_NO_WINDOW)
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .status();
                            }
                            break;
                        }
                        if checks.is_due(drawing(), answered)
                            && let Some(stdin) = &mut ask
                        {
                            answered_c.store(false, Ordering::Release);
                            asked = Instant::now();
                            if stdin.write_all(b"\n").and_then(|()| stdin.flush()).is_err() {
                                ask = None;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                });

                if let Some(stdout) = child.stdout.take() {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines() {
                        if stop_flag.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(line) = line else { break };
                        if line.trim() == "CHECKED" {
                            answered.store(true, Ordering::Release);
                        }
                        if let Some(rot) = parse_rotation_line(&line) {
                            log::info!("Auto-rotation: Android display rotation -> {:?}", rot);
                            fb.set_rotation(rot);
                        }
                    }
                }

                let _ = child.kill();
                let _ = child.wait();
                child_done.store(true, Ordering::Release);

                if !stop_flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        })
        .expect("spawn rotation-watcher thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_is_checked_only_after_drawing() {
        let mut checks = CheckTimer::new();
        assert!(checks.is_due(5, true));
        assert!(!checks.is_due(5, false), "one question at a time");
        assert!(checks.is_due(5, true));
        assert!(!checks.is_due(5, true), "still screen");
        assert!(checks.is_due(6, true));
    }

    #[test]
    fn parses_android_rotation_lines() {
        assert_eq!(parse_rotation_line("ROT:ROTATION_0"), Some(DisplayRotation::Deg0));
        assert_eq!(parse_rotation_line("ROT:ROTATION_90"), Some(DisplayRotation::Deg90));
        assert_eq!(parse_rotation_line("ROT:ROTATION_180"), Some(DisplayRotation::Deg180));
        assert_eq!(parse_rotation_line("ROT:ROTATION_270"), Some(DisplayRotation::Deg270));
        assert_eq!(parse_rotation_line("      mCurrentRotation=ROTATION_90"), Some(DisplayRotation::Deg90));
        assert_eq!(parse_rotation_line("unrelated"), None);
    }
}
