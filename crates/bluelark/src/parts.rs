//! The parts of Android that Google's licence does not let us include: each user downloads them
//! from Google, once.

use crate::dialog::{self, Progress, Question};
use crate::hash::Checksum;
use crate::paths;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MB: u64 = 1_000_000;
/// Android's own disk, which is made at the first start.
const DISK_SPACE: u64 = 2_200 * MB;
/// From the SDK's root to the system image.
pub const IMAGE: &str = r"system-images\android-34\google_apis\x86_64";

struct Part {
    name: &'static str,
    address: &'static str,
    size: u64,
    /// On the drive while unpacking: the archive and what comes out of it.
    space: u64,
    /// Of the archive, where Google publishes one.
    checksum: Option<Checksum>,
    /// Folder inside the SDK to unpack into.
    into: &'static str,
    /// What to unpack; everything if empty.
    only: &'static [&'static str],
    /// Files that must be there afterwards, exactly as tested.
    files: &'static [(&'static str, Option<Checksum>)],
}

/// The versions that Bluelark was tested with.
const PARTS: [Part; 3] = [
    Part {
        name: "Android tools",
        address: "https://dl.google.com/android/repository/platform-tools_r35.0.2-win.zip",
        size: 6_700_829,
        space: 30 * MB,
        checksum: None,
        into: "",
        only: &[],
        files: &[
            (
                r"platform-tools\adb.exe",
                Some(Checksum::Sha256("0e606318957baac81b997ccd8ee4bcdff79964a9921da07c716aea3e8d856af7")),
            ),
            (
                r"platform-tools\mke2fs.exe",
                Some(Checksum::Sha256("bdc5929f0ef3e3eb10ef0ff20d3f28449680772813c751fc0038c9029666f4d2")),
            ),
        ],
    },
    Part {
        name: "Android graphics",
        address: "https://dl.google.com/android/repository/emulator-windows_x64-14535852.zip",
        size: 425_446_280,
        space: 900 * MB,
        checksum: None,
        into: "",
        only: &[
            "emulator/lib64",
            "emulator/msvcp140*.dll",
            "emulator/vcruntime140*.dll",
            "emulator/LICENSE",
            "emulator/NOTICE.txt",
        ],
        files: &[
            (
                r"emulator\lib64\libgfxstream_backend.dll",
                Some(Checksum::Sha256("3812c3c724ac64cf9836b0b743a303cc6e4ca69c65fd42d6626b9d6b75e701f4")),
            ),
            (r"emulator\vcruntime140.dll", None),
        ],
    },
    Part {
        name: "Android 14",
        address: "https://dl.google.com/android/repository/sys-img/google_apis/x86_64-34_r14.zip",
        size: 1_563_721_130,
        space: 6_100 * MB,
        checksum: Some(Checksum::Sha1("e0f6c9a0691aa27bd597d0deb1bcfdc943ac8ca7")),
        into: r"system-images\android-34\google_apis",
        only: &[],
        files: &[
            (r"system-images\android-34\google_apis\x86_64\system.img", None),
            (r"system-images\android-34\google_apis\x86_64\vendor.img", None),
            (r"system-images\android-34\google_apis\x86_64\ramdisk.img", None),
            (r"system-images\android-34\google_apis\x86_64\kernel-ranchu", None),
            (r"system-images\android-34\google_apis\x86_64\encryptionkey.img", None),
            (r"system-images\android-34\google_apis\x86_64\VerifiedBootParams.textproto", None),
        ],
    },
];

impl Part {
    fn archive(&self) -> &str {
        self.address.rsplit('/').next().unwrap_or(self.address)
    }

    /// Written once the part is unpacked and checked.
    fn marker(&self, sdk: &Path) -> PathBuf {
        sdk.join(format!("{}.ok", self.archive()))
    }

    fn is_ready(&self, sdk: &Path) -> bool {
        self.marker(sdk).is_file() && self.files.iter().all(|(file, _)| sdk.join(file).is_file())
    }

    fn space_needed(&self, sdk: &Path, downloads: &Path) -> u64 {
        if self.is_ready(sdk) {
            return 0;
        }
        let here = fs::metadata(downloads.join(self.archive())).map_or(0, |file| file.len());
        self.space.saturating_sub(here)
    }

    fn check_files(&self, sdk: &Path) -> Result<()> {
        for (file, checksum) in self.files {
            let path = sdk.join(file);
            ensure!(path.is_file(), "{file} is missing from the download");
            if let Some(checksum) = checksum {
                ensure!(checksum.matches(&path)?, "{file} is not the version that was tested");
            }
        }
        Ok(())
    }

    fn fetch(&self, sdk: &Path, downloads: &Path, progress: &Progress) -> Result<()> {
        let archive = downloads.join(self.archive());
        self.download(&archive, progress)?;
        progress.show(format!("Checking {}...", self.name), None);
        if let Some(checksum) = self.checksum
            && !checksum.matches(&archive)?
        {
            fs::remove_file(&archive)?;
            bail!("The download of {} was damaged. Please try again.", self.name);
        }
        progress.show(format!("Unpacking {}...", self.name), None);
        let unpacked = self.unpack(&archive, sdk, progress).and_then(|()| self.check_files(sdk));
        if let Err(error) = unpacked {
            // Otherwise the next try would unpack the same bad file again.
            if !error.root_cause().is::<Cancelled>() {
                fs::remove_file(&archive)?;
            }
            return Err(error);
        }
        fs::write(self.marker(sdk), "")?;
        fs::remove_file(&archive)?;
        Ok(())
    }

    /// Continues where an earlier attempt stopped.
    fn download(&self, archive: &Path, progress: &Progress) -> Result<()> {
        let size = || fs::metadata(archive).map_or(0, |file| file.len());
        if size() > self.size {
            fs::remove_file(archive)?;
        }
        if size() < self.size {
            log::info!("Downloading {}", self.address);
            let child = Command::new(paths::system_program("curl.exe"))
                .args(["--fail", "--location", "--silent", "--show-error"])
                .args(["--retry", "5", "--connect-timeout", "30", "--continue-at", "-"])
                // Gives up on a connection that has gone quiet.
                .args(["--speed-limit", "1", "--speed-time", "60"])
                .arg("--output")
                .arg(archive)
                .arg(self.address)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Windows' download program did not start")?;
            wait(child, progress, || {
                let text = format!("{}: {} of {} MB", self.name, size() / MB, self.size / MB);
                progress.show(text, Some((size(), self.size)));
            })
            .context("The download stopped. Check the internet connection and try again.")?;
        }
        ensure!(size() == self.size, "The download of {} is incomplete.", self.name);
        Ok(())
    }

    fn unpack(&self, archive: &Path, sdk: &Path, progress: &Progress) -> Result<()> {
        let into = sdk.join(self.into);
        fs::create_dir_all(&into)?;
        let child = Command::new(paths::system_program("tar.exe"))
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(&into)
            .args(self.only)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("Windows' unpacking program did not start")?;
        wait(child, progress, || ()).with_context(|| format!("{} could not be unpacked.", self.name))
    }
}

/// Shown nowhere; tells a wish to stop from a fault.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

fn wait(mut child: Child, progress: &Progress, report: impl Fn()) -> Result<()> {
    // Read all along, because a program stops when nobody takes its messages.
    let mut messages = child.stderr.take().context("the program's messages are not available")?;
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        messages.read_to_end(&mut text).map(|_| text)
    });
    let status = loop {
        if progress.is_cancelled() {
            child.kill()?;
            child.wait()?;
            return Err(Cancelled.into());
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        report();
        std::thread::sleep(Duration::from_millis(200));
    };
    let text = reader.join().map_err(|_| anyhow!("the program's messages were lost"))??;
    ensure!(status.success(), "{}", String::from_utf8_lossy(&text).trim());
    Ok(())
}

/// Finds or downloads the parts and returns the SDK that has them; `None` if the user says no.
pub fn provide() -> Result<Option<PathBuf>> {
    let own = paths::sdk()?;
    if PARTS.iter().all(|part| part.is_ready(&own)) {
        return Ok(Some(own));
    }
    let studio = paths::studio_sdk()?;
    if PARTS.iter().all(|part| part.check_files(&studio).is_ok()) {
        log::info!("Using the parts that Android Studio installed");
        return Ok(Some(studio));
    }
    if !agrees_to_download(&own)? {
        return Ok(None);
    }
    let downloads = paths::downloads()?;
    fs::create_dir_all(&own)?;
    fs::create_dir_all(&downloads)?;
    let result = dialog::while_waiting("Getting Android ready", |progress| {
        PARTS
            .iter()
            .filter(|part| !part.is_ready(&own))
            .try_for_each(|part| part.fetch(&own, &downloads, progress))
    });
    match result {
        Ok(()) => Ok(Some(own)),
        Err(error) if error.root_cause().is::<Cancelled>() => Ok(None),
        Err(error) => Err(error),
    }
}

fn agrees_to_download(sdk: &Path) -> Result<bool> {
    let left: u64 = PARTS.iter().filter(|part| !part.is_ready(sdk)).map(|part| part.size).sum();
    let downloads = paths::downloads()?;
    let parts: u64 = PARTS.iter().map(|part| part.space_needed(sdk, &downloads)).sum();
    let needed = parts + if paths::android_data()?.exists() { 0 } else { DISK_SPACE };
    let free = free_space()?;
    if free < needed {
        bail!(
            "Android needs {} GB of free space, but this drive has only {} GB.",
            needed.div_ceil(1000 * MB),
            free / MB / 1000
        );
    }
    let text = format!(
        "Bluelark needs Android 14 and its graphics library. They come straight from Google and \
         are not part of Bluelark, so Google's terms apply to them.\n\n\
         The download is {:.1} GB and is needed only once.\n\n\
         <a href=\"https://developer.android.com/studio/terms\">Read Google's terms</a>",
        left as f64 / MB as f64 / 1000.0
    );
    let answer = dialog::ask(&Question {
        heading: "Download Android from Google?",
        text: &text,
        accept: "I accept the terms - download",
        cancel: true,
        option: None,
    })?;
    Ok(answer.accepted)
}

fn free_space() -> Result<u64> {
    let folder = paths::program_dir()?;
    let mut free = 0;
    // SAFETY: the path outlives the call, and `free` is where the answer goes.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(folder.as_path()), Some(&mut free), None, None)? };
    Ok(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: &[(&str, Option<Checksum>)] = &[
        (
            r"tools\bin\good.txt",
            Some(Checksum::Sha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")),
        ),
        (r"tools\runtime1.dll", None),
    ];

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("bluelark-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            for sub in ["source/tools/bin", "source/tools/extra", "sdk", "downloads"] {
                fs::create_dir_all(folder.join(sub)).unwrap();
            }
            Self(folder)
        }

        /// A part that is "downloaded" from a file on this PC.
        fn part(&self, content: &str) -> Part {
            let source = self.0.join("source");
            fs::write(source.join("tools/bin/good.txt"), content).unwrap();
            fs::write(source.join("tools/runtime1.dll"), "runtime").unwrap();
            fs::write(source.join("tools/extra/unwanted.txt"), "unwanted").unwrap();
            let archive = self.0.join("part.zip");
            let packed = Command::new(paths::system_program("tar.exe"))
                .args(["-a", "-cf"])
                .arg(&archive)
                .arg("-C")
                .arg(&source)
                .arg("tools")
                .status()
                .unwrap();
            assert!(packed.success());
            let address = format!("file:///{}", archive.display()).replace('\\', "/");
            Part {
                name: "Test",
                address: address.leak(),
                size: fs::metadata(&archive).unwrap().len(),
                checksum: None,
                into: "",
                space: 0,
                only: &["tools/bin", "tools/runtime*.dll"],
                files: FILES,
            }
        }

        fn fetch(&self, part: &Part, progress: &Progress) -> Result<()> {
            part.fetch(&self.0.join("sdk"), &self.0.join("downloads"), progress)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_part_is_downloaded_unpacked_and_remembered() {
        let folder = Folder::new("fetch");
        let part = folder.part("abc");
        let sdk = folder.0.join("sdk");
        assert!(!part.is_ready(&sdk));
        folder.fetch(&part, &Progress::default()).unwrap();
        assert!(part.is_ready(&sdk));
        assert!(!sdk.join("tools/extra").exists());
        assert_eq!(fs::read_dir(folder.0.join("downloads")).unwrap().count(), 0);
    }

    #[test]
    fn an_interrupted_download_is_continued() {
        let folder = Folder::new("resume");
        let part = folder.part("abc");
        let whole = fs::read(folder.0.join("part.zip")).unwrap();
        fs::write(folder.0.join("downloads/part.zip"), &whole[..whole.len() / 2]).unwrap();
        folder.fetch(&part, &Progress::default()).unwrap();
        assert!(part.is_ready(&folder.0.join("sdk")));
    }

    #[test]
    fn a_changed_file_is_refused_and_not_kept() {
        let folder = Folder::new("changed");
        let part = folder.part("something else");
        let error = folder.fetch(&part, &Progress::default()).unwrap_err();
        assert!(error.to_string().contains("not the version"), "{error}");
        assert!(!part.is_ready(&folder.0.join("sdk")));
        assert!(!folder.0.join("downloads/part.zip").exists());
    }

    #[test]
    fn a_damaged_archive_is_refused() {
        let folder = Folder::new("damaged");
        let part = Part { checksum: Some(Checksum::Sha1("00")), ..folder.part("abc") };
        let error = folder.fetch(&part, &Progress::default()).unwrap_err();
        assert!(error.to_string().contains("damaged"), "{error}");
    }

    #[test]
    fn an_archive_that_cannot_be_unpacked_is_not_kept() {
        let folder = Folder::new("broken");
        let part = folder.part("abc");
        let archive = folder.0.join("part.zip");
        fs::write(&archive, vec![7; part.size as usize]).unwrap();
        assert!(folder.fetch(&part, &Progress::default()).is_err());
        assert!(!folder.0.join("downloads/part.zip").exists());
    }

    #[test]
    fn a_program_with_many_complaints_does_not_block() {
        let child = Command::new(paths::system_program("cmd.exe"))
            .args(["/d", "/c", "for /l %i in (1,1,3000) do @echo a rather long complaint %i 1>&2"])
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let progress = Progress::default();
        let start = std::time::Instant::now();
        let limit = Duration::from_secs(20);
        wait(child, &progress, || {
            if start.elapsed() > limit {
                progress.cancel();
            }
        })
        .unwrap();
    }

    #[test]
    fn what_is_already_there_needs_no_more_space() {
        let folder = Folder::new("space");
        let part = Part { space: 1_000_000, ..folder.part("abc") };
        let (sdk, downloads) = (folder.0.join("sdk"), folder.0.join("downloads"));
        assert_eq!(part.space_needed(&sdk, &downloads), 1_000_000);
        fs::write(downloads.join("part.zip"), [0; 100]).unwrap();
        assert_eq!(part.space_needed(&sdk, &downloads), 999_900);
        fs::remove_file(downloads.join("part.zip")).unwrap();
        folder.fetch(&part, &Progress::default()).unwrap();
        assert_eq!(part.space_needed(&sdk, &downloads), 0);
    }

    #[test]
    fn a_missing_download_is_reported() {
        let folder = Folder::new("missing");
        let part = Part { address: "file:///C:/no/such/part.zip", ..folder.part("abc") };
        let error = folder.fetch(&part, &Progress::default()).unwrap_err();
        assert!(error.to_string().contains("internet connection"), "{error}");
    }

    #[test]
    fn parts_come_from_google_over_a_secure_connection() {
        for part in &PARTS {
            assert!(part.address.starts_with("https://dl.google.com/android/repository/"));
            assert!(part.checksum.is_some() || part.files.iter().any(|(_, checksum)| checksum.is_some()));
        }
    }
}
