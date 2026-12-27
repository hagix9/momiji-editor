# SPDX-License-Identifier: Apache-2.0
# Phase 9-2: the Windows release executable. One file that needs nothing installed.
#   - the C runtime is linked in (no vcruntime140.dll on the user's computer);
#   - the build machine's paths (they can hold a user name) become neutral ones, as in
#     build-macos.sh.
# Usage: set CARGO_TARGET_DIR, then: powershell -File scripts\build-windows.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $env:CARGO_TARGET_DIR) { throw 'Set CARGO_TARGET_DIR to a build directory' }
if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS) {
    throw 'RUSTFLAGS is set; it would be replaced (path remapping)'
}
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$flags = @(
    '-Ctarget-feature=+crt-static',
    "--remap-path-prefix=$cargoHome\registry\src=/cargo/registry/src",
    "--remap-path-prefix=$root=/momiji"
)
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
Push-Location $root
try {
    # A native program writes its progress to the error stream; only its exit code counts.
    $ErrorActionPreference = 'Continue'
    cargo build --locked --release -p momiji-app --features native --bin momiji
    $code = $LASTEXITCODE
} finally {
    Pop-Location
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS
}
exit $code
