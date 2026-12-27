// SPDX-License-Identifier: Apache-2.0

// A release build opens no console window beside its own.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(target_os = "macos", windows))]
fn main() {
    #[cfg(feature = "gui-test")]
    relaunch_with_test_isolation();
    momiji_app::native::run();
}

/// Test-only: LaunchServices starts a GUI app without the caller's environment variables. When
/// isolation flags are present, re-exec this same executable once with the requested HOME/data
/// directories so the harness never touches the Owner's real profile. Product builds do not
/// compile this path (`gui-test` only).
#[cfg(all(any(target_os = "macos", windows), feature = "gui-test"))]
fn relaunch_with_test_isolation() {
    use std::ffi::OsString;

    let mut args = std::env::args_os().skip(1);
    let mut forwarded: Vec<OsString> = Vec::new();
    let mut envs: Vec<(String, OsString)> = Vec::new();
    while let Some(arg) = args.next() {
        let option = arg.to_string_lossy().into_owned();
        let target = match option.as_str() {
            "--test-home" => Some("HOME"),
            "--test-data" => Some("MOMIJI_DATA_DIR"),
            "--test-config" => Some("MOMIJI_CONFIG_DIR"),
            "--test-state" => Some("MOMIJI_IME_FIXTURE_STATE"),
            _ => None,
        };
        match target {
            Some(key) => match args.next() {
                Some(value) => envs.push((key.to_owned(), value)),
                None => {
                    eprintln!("{option} requires a value");
                    std::process::exit(2);
                }
            },
            None => forwarded.push(arg),
        }
    }
    if envs.is_empty() {
        return;
    }
    let exe = std::env::current_exe().unwrap_or_else(|error| {
        eprintln!("cannot resolve test executable: {error}");
        std::process::exit(2);
    });
    let status = std::process::Command::new(exe)
        .args(&forwarded)
        .envs(envs)
        .status()
        .unwrap_or_else(|error| {
            eprintln!("test relaunch failed: {error}");
            std::process::exit(2);
        });
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("The native Momiji window is available on macOS and Windows.");
    std::process::exit(1);
}
