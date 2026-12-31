<img src="crates/bluelark/res/bluelark.png" width="96" alt="">

# Bluelark

Bluelark runs Android 14 in a window on Windows 11. Apps inside Android can use the PC's own Bluetooth LE adapter, so they find and connect to real devices nearby, with no dongle. They also use the PC's internet connection.

It is written in Rust and runs on the Windows Hypervisor Platform.

**[Download the installer](https://github.com/shahshahani-ee/rust-android-emu/releases/latest)**

## Install

1. Download and open `Bluelark-Setup-1.0.0.exe`. It installs for your Windows user only.
2. The file is not signed, so Windows may show "Windows protected your PC". Choose **More info**, then **Run anyway**.
3. Bluelark offers to turn on the Windows feature "Windows Hypervisor Platform" if it is off. That needs an administrator and a restart.
4. Accept Google's terms. Bluelark then downloads Android 14 from Google (2 GB, once).

You need 64-bit Windows 11, virtualization turned on in the BIOS or UEFI, and about 9 GB of free space.

To remove Bluelark, use Windows' settings. Your Android apps and data stay unless you tick the box to delete them.

## Use

- **Install an app:** drag its APK file onto the window. For an app in several APK files, drag them all together.
- **Touch:** click and drag with the mouse.
- **Keys:** Esc is Back, Home is Home, F1 is Power, F2 and F3 change the volume.
- **adb:** `adb connect 127.0.0.1:5657`

## Limits

- Bluetooth Classic does not work, so no headphones or speakers. Only Bluetooth LE does.
- Bluetooth devices that ask you to type a PIN cannot be paired yet.
- The full 2 GB download on the first start has not been tested yet, nor have PCs other than the one Bluelark was developed on.

If something goes wrong, look in `%LOCALAPPDATA%\Bluelark\log.txt`.

## Build

You need Windows 11, [Rust](https://rustup.rs) for MSVC (tested with 1.97), Visual Studio's C++ build tools with a Windows SDK, and Python 3 for the installer.

```powershell
cargo fetch
cargo test --workspace
.\tools\build-installer.ps1
```

The installer ends up in `dist`.

To start Android from the command line instead, install these with Android Studio's SDK Manager: the Android 14 (API 34) "Google APIs Intel x86_64" system image, Android Emulator and Android SDK Platform-Tools. Then:

```powershell
cargo run --release -p emu-cli -- probe      # can this PC run it?
cargo run --release -p emu-cli -- android    # start Android
cargo run --release -p emu-cli -- android --help
```

Started this way, Android keeps its data in `images` inside this folder and listens for adb on port 5655.

## How it is organised

| Crate | What it does |
| --- | --- |
| `bluelark` | The app: installer, first-start download, launcher |
| `emu-cli` | The command line, and the start code that both share |
| `vmm-core` | Puts the virtual machine together and runs it |
| `whpx-backend` | Talks to the Windows Hypervisor Platform |
| `boot-loader` | Loads the Linux kernel and describes the hardware to it |
| `devices` | Basic PC hardware and the devices Android's emulator image expects |
| `virtio` | Disks, graphics, input, network and console |
| `net-stack` | Internet access through Windows |
| `bt-bridge` | A virtual Bluetooth controller backed by Windows' Bluetooth LE |
| `display` | The window, mouse and keyboard |
| `emu-bt` | Bluetooth LE test tools |

## Licence

Bluelark's code is under the [Apache License 2.0](LICENSE). The libraries it uses have their own licences, listed in [licences.txt](crates/bluelark/res/licences.txt).

Android's system image, graphics library and tools come from Google under [Google's terms](https://developer.android.com/studio/terms). They are not in this repository or in the installer. Android is a trademark of Google LLC. Bluelark is not affiliated with Google.
