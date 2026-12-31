# Builds dist\Bluelark-Setup-<version>.exe, the one file to share.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$rustHome = (& "$cargoHome\bin\rustc.exe" --print sysroot)
$flags = @(
    '-Ctarget-feature=+crt-static'  # runs without the Visual C++ runtime
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$rustHome=rust"
    "--remap-path-prefix=$root=bluelark"
)
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
$env:PATH = "$cargoHome\bin;$env:PATH"
Push-Location $root
try {
    python tools\licences.py
    if ($LASTEXITCODE) { throw 'collecting the licences failed' }
    # cargo writes its progress to the error stream
    $ErrorActionPreference = 'Continue'
    cargo build --offline --release -p bluelark --target-dir target\installer --config 'profile.release.strip=true'
    $ErrorActionPreference = 'Stop'
    if ($LASTEXITCODE) { throw 'the build failed' }
} finally {
    Pop-Location
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
}
$built = "$root\target\installer\release\bluelark.exe"
$version = (Get-Item $built).VersionInfo.ProductVersion
New-Item -ItemType Directory -Force "$root\dist" | Out-Null
$setup = "$root\dist\Bluelark-Setup-$version.exe"
Copy-Item $built $setup
Get-FileHash $setup -Algorithm SHA256 | Format-List Path, Hash
