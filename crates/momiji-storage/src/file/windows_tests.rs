// SPDX-License-Identifier: Apache-2.0

//! Phase 9: what the Windows save adapter must keep and what it must refuse, on a real volume.

use super::*;
use crate::{LoadedFile, OsMountProbe};
use std::process::Command;

struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(
            random_name(&format!("momiji-win-{label}-"))
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn names(&self) -> Vec<String> {
        let mut out: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Plain;
impl SaveSteps for Plain {}

/// Runs an action right before the replacement.
struct Before<'a>(&'a mut dyn FnMut());
impl SaveSteps for Before<'_> {
    fn before_replace(&mut self) -> io::Result<()> {
        (self.0)();
        Ok(())
    }
}

fn save(path: &Path, before: &Observed, bytes: &[u8]) -> Result<Observed, SaveError> {
    store_with_mount_and_steps(path, Some(before), bytes, None, &OsMountProbe, &mut Plain)
}

fn create(path: &Path, bytes: &[u8]) -> Result<Observed, SaveError> {
    store_with_mount_and_steps(path, None, bytes, None, &OsMountProbe, &mut Plain)
}

fn run(program: &str, args: &[&str]) {
    let done = Command::new(program).args(args).output().unwrap();
    assert!(done.status.success(), "{program} failed");
}

fn access(path: &Path) -> (bool, Option<Vec<u8>>) {
    let file = open_file(path, fs::READ_CONTROL, SHARE_ALL).unwrap();
    AccessList::read(&file).unwrap().parts().unwrap()
}

#[test]
fn a_save_replaces_the_content_and_leaves_no_other_file() {
    let dir = Dir::new("save");
    let path = dir.file("日本語 a.txt", b"one\r\n");
    let (_, first, bytes) = open(&path).unwrap();
    assert_eq!(bytes.as_slice(), b"one\r\n");
    let second = save(&path, &first, "二\r\n".as_bytes()).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), "二\r\n".as_bytes());
    // The returned version is the one on disk now, so the next save goes through.
    verify_current_streaming(&path, &second).unwrap();
    let third = save(&path, &second, b"").unwrap();
    assert!(!third.same_generation(&second));
    assert_eq!(dir.names(), ["日本語 a.txt"]);
}

#[test]
fn a_new_file_never_replaces_an_existing_one() {
    let dir = Dir::new("new");
    let path = dir.0.join("new.txt");
    create(&path, b"mine").unwrap();
    assert!(matches!(
        create(&path, b"other"),
        Err(SaveError::Conflict(Conflict::ExistingTarget))
    ));
    // The name differs only in case: the same file for Windows.
    assert!(matches!(
        create(&dir.0.join("NEW.TXT"), b"other"),
        Err(SaveError::Conflict(Conflict::ExistingTarget))
    ));
    // It appears between the check and the rename.
    let late = dir.0.join("late.txt");
    let mut appear = || std::fs::write(&late, b"theirs").unwrap();
    let result = store_with_mount_and_steps(
        &late,
        None,
        b"mine",
        None,
        &OsMountProbe,
        &mut Before(&mut appear),
    );
    assert!(matches!(
        result,
        Err(SaveError::Conflict(Conflict::ExistingTarget))
    ));
    assert_eq!(std::fs::read(&late).unwrap(), b"theirs");
    assert_eq!(dir.names(), ["late.txt", "new.txt"]);
}

#[test]
fn an_outside_change_is_never_overwritten() {
    let dir = Dir::new("changed");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    std::fs::write(&path, b"two").unwrap();
    assert!(matches!(
        save(&path, &before, b"mine"),
        Err(SaveError::Conflict(Conflict::FileChanged))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"two");
    // Same content in another file (deleted and written again).
    let (_, before, _) = open(&path).unwrap();
    std::fs::rename(&path, dir.0.join("old.txt")).unwrap();
    std::fs::write(&path, b"two").unwrap();
    assert!(matches!(
        save(&path, &before, b"mine"),
        Err(SaveError::Conflict(Conflict::FileChanged))
    ));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        save(&path, &before, b"mine"),
        Err(SaveError::Conflict(Conflict::MissingTarget))
    ));
    assert_eq!(dir.names(), ["old.txt"]);
}

#[test]
fn nobody_can_write_to_the_original_while_it_is_replaced() {
    let dir = Dir::new("guard");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    let mut refused = false;
    let mut write = || {
        refused = code(&std::fs::write(&path, b"theirs").unwrap_err())
            == Some(f::ERROR_SHARING_VIOLATION);
    };
    store_with_mount_and_steps(
        &path,
        Some(&before),
        b"mine",
        None,
        &OsMountProbe,
        &mut Before(&mut write),
    )
    .unwrap();
    assert!(refused);
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
}

#[test]
fn a_file_replaced_in_the_last_moment_is_reported_and_kept() {
    let dir = Dir::new("swap");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    let mut swap = || {
        std::fs::rename(&path, dir.0.join("moved.txt")).unwrap();
        std::fs::write(&path, b"theirs").unwrap();
    };
    let result = store_with_mount_and_steps(
        &path,
        Some(&before),
        b"mine",
        None,
        &OsMountProbe,
        &mut Before(&mut swap),
    );
    let Err(SaveError::Uncertain {
        recovery: Some(kept),
        ..
    }) = result
    else {
        panic!("{:?}", result.map(drop));
    };
    assert_eq!(std::fs::read(kept).unwrap(), b"theirs");
    assert_eq!(std::fs::read(dir.0.join("moved.txt")).unwrap(), b"one");
}

#[test]
fn a_program_holding_the_file_makes_the_save_fail_without_a_change() {
    let dir = Dir::new("locked");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    for share in [
        // Open for writing.
        (fs::FILE_GENERIC_WRITE, SHARE_ALL),
        // Open for reading, but replacing is forbidden.
        (fs::FILE_GENERIC_READ, fs::FILE_SHARE_READ),
    ] {
        let held = open_file(&path, share.0, share.1).unwrap();
        let result = save(&path, &before, b"mine");
        let Err(SaveError::Failed { error, .. }) = result else {
            panic!("{:?}", result.map(drop));
        };
        assert_eq!(code(&error), Some(f::ERROR_SHARING_VIOLATION));
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
    }
    // A reader that allows it (as virus scanners do) is no obstacle and keeps its old view.
    let mut reader = open_file(&path, fs::FILE_GENERIC_READ, SHARE_ALL).unwrap();
    save(&path, &before, b"mine").unwrap();
    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).unwrap();
    assert_eq!(seen, b"one");
    assert_eq!(dir.names(), ["a.txt"]);
}

#[test]
fn access_list_streams_times_and_attributes_are_kept() {
    let dir = Dir::new("attributes");
    let path = dir.file("a.txt", b"one");
    let name = path.to_str().unwrap();
    // An own, protected list: only the current user.
    let user = std::env::var("USERNAME").unwrap();
    run(
        "icacls",
        &[name, "/inheritance:r", "/grant:r", &format!("{user}:F")],
    );
    std::fs::write(
        format!("{name}:Zone.Identifier"),
        b"[ZoneTransfer]\r\nZoneId=3",
    )
    .unwrap();
    run("attrib", &["+H", name]);
    let (list, meta) = (access(&path), symlink_metadata(&path).unwrap());
    assert!(list.0);
    assert_ne!(list, access(&dir.file("inherits.txt", b"")));
    std::thread::sleep(std::time::Duration::from_millis(50));

    let (_, before, _) = open(&path).unwrap();
    save(&path, &before, b"two").unwrap();
    let after = symlink_metadata(&path).unwrap();
    assert_eq!(access(&path), list);
    assert_eq!(
        std::fs::read(format!("{name}:Zone.Identifier")).unwrap(),
        b"[ZoneTransfer]\r\nZoneId=3"
    );
    assert_eq!(after.created, meta.created);
    assert_eq!(after.uid(), meta.uid());
    assert_ne!(after.ino(), meta.ino());
}

#[test]
fn an_inherited_access_list_stays_inherited() {
    let dir = Dir::new("inherited");
    let path = dir.file("a.txt", b"one");
    let list = access(&path);
    let (_, before, _) = open(&path).unwrap();
    save(&path, &before, b"two").unwrap();
    assert_eq!(access(&path), list);
    assert!(!list.0);
}

#[test]
fn what_cannot_be_kept_is_refused() {
    let dir = Dir::new("refused");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    let many = format!("{}:big", path.display());
    std::fs::write(&many, vec![0u8; MAX_STREAM_BYTES as usize + 1]).unwrap();
    // The stream moved the file's times, so observe again to reach the stream check itself.
    drop(before);
    let (_, before, _) = open(&path).unwrap();
    assert!(matches!(
        save(&path, &before, b"mine"),
        Err(SaveError::Conflict(Conflict::UnsupportedAttributes))
    ));

    let read_only = dir.file("r.txt", b"one");
    let mut permissions = std::fs::metadata(&read_only).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&read_only, permissions.clone()).unwrap();
    let (_, before, _) = open(&read_only).unwrap();
    assert!(matches!(
        save(&read_only, &before, b"mine"),
        Err(SaveError::Conflict(Conflict::UnsupportedAttributes))
    ));
    assert_eq!(std::fs::read(&read_only).unwrap(), b"one");
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&read_only, permissions).unwrap();
    assert_eq!(dir.names(), ["a.txt", "r.txt"]);
}

#[test]
fn links_and_junctions_are_refused() {
    let dir = Dir::new("links");
    let path = dir.file("a.txt", b"one");
    let (_, before, _) = open(&path).unwrap();
    std::fs::hard_link(&path, dir.0.join("b.txt")).unwrap();
    assert!(matches!(
        open(&path),
        Err(FileError::Conflict(Conflict::UnsafePath))
    ));
    assert!(save(&path, &before, b"mine").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"one");

    let real = dir.0.join("real");
    std::fs::create_dir_all(real.join("sub")).unwrap();
    std::fs::write(real.join("sub").join("c.txt"), b"one").unwrap();
    let junction = dir.0.join("junction");
    run(
        "cmd",
        &[
            "/c",
            "mklink",
            "/J",
            junction.to_str().unwrap(),
            real.to_str().unwrap(),
        ],
    );
    // As the folder itself and as one above it.
    for below in [
        junction.join("new.txt"),
        junction.join("sub").join("new.txt"),
    ] {
        let result = create(&below, b"mine").map(drop);
        assert!(
            matches!(result, Err(SaveError::Conflict(Conflict::UnsafePath))),
            "{result:?}"
        );
    }
    assert!(matches!(
        open(&junction.join("sub").join("c.txt")),
        Err(FileError::Conflict(Conflict::UnsafePath))
    ));
    assert!(matches!(
        PlatformDir::open_root(&dir.0)
            .unwrap()
            .open_subdir(OsStr::new("junction")),
        Err(SafeReadError::Symlink)
    ));
    std::fs::remove_dir(&junction).unwrap();
    assert!(!real.join("new.txt").exists() && !real.join("sub").join("new.txt").exists());
}

#[test]
fn the_folder_cannot_be_exchanged_during_a_save() {
    let dir = Dir::new("pinned");
    let folder = dir.0.join("above").join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("a.txt");
    std::fs::write(&path, b"one").unwrap();
    let (_, before, _) = open(&path).unwrap();
    let mut refused = 0;
    let mut rename = || {
        for (from, to) in [(folder.clone(), "x"), (dir.0.join("above"), "y")] {
            refused += usize::from(std::fs::rename(from, dir.0.join(to)).is_err());
        }
    };
    store_with_mount_and_steps(
        &path,
        Some(&before),
        b"mine",
        None,
        &OsMountProbe,
        &mut Before(&mut rename),
    )
    .unwrap();
    assert_eq!(refused, 2);
    // And it is free again afterwards.
    std::fs::rename(dir.0.join("above"), dir.0.join("z")).unwrap();
}

#[test]
fn special_and_misleading_names_are_refused() {
    let dir = Dir::new("names");
    for name in [
        "CON",
        "nul.txt",
        "Com1.log",
        "LPT9",
        "COM¹",
        "a.txt:stream",
        "a.txt.",
        "a.txt ",
        "a?b",
        "conin$",
    ] {
        assert!(check_name(OsStr::new(name)).is_err(), "{name}");
        assert!(create(&dir.0.join(name), b"x").is_err(), "{name}");
    }
    for name in [
        "console.txt",
        "COM10",
        "COM",
        "a.b.txt",
        " a",
        ".hidden",
        "nul_.txt",
    ] {
        assert!(check_name(OsStr::new(name)).is_ok(), "{name}");
    }
    assert!(dir.names().is_empty());
}

#[test]
fn network_locations_are_refused_without_contact() {
    for path in [
        r"\\server.invalid\share\a.txt",
        r"\\?\UNC\server.invalid\share\a.txt",
    ] {
        let started = std::time::Instant::now();
        assert!(LoadedFile::open(path, None).is_err());
        assert!(create(Path::new(path), b"x").is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}

#[test]
fn a_path_longer_than_the_old_limit_works() {
    let dir = Dir::new("long");
    let mut folder = PathBuf::from(format!(r"\\?\{}", dir.0.display()));
    for _ in 0..6 {
        folder.push("長".repeat(60));
    }
    std::fs::create_dir_all(&folder).unwrap();
    let plain = PathBuf::from(
        folder
            .join("a.txt")
            .to_str()
            .unwrap()
            .trim_start_matches(r"\\?\"),
    );
    assert!(plain.as_os_str().len() > 300);
    let first = create(&plain, b"one").unwrap();
    save(&plain, &first, b"two").unwrap();
    assert_eq!(open(&plain).unwrap().2.as_slice(), b"two");
    let _ = std::fs::remove_dir_all(format!(r"\\?\{}", dir.0.display()));
}

#[test]
fn exchange_and_exclusive_publish_in_a_folder() {
    let dir = Dir::new("folder");
    let path = dir.file("a.txt", b"old");
    let list = access(&path);
    let folder = PlatformDir::open_root(&dir.0).unwrap();
    let mut temp = folder.create_temp_exclusive(".t-").unwrap();
    temp.file_mut().write_all(b"new").unwrap();
    assert!(matches!(
        folder.publish_new_exclusive(&mut temp, OsStr::new("a.txt")),
        Err(crate::SafeWriteError::AlreadyExists)
    ));
    let old = folder.stat_entry(OsStr::new("a.txt")).unwrap();
    folder
        .swap_existing_atomic(&mut temp, OsStr::new("a.txt"))
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(access(&path), list);
    let name = temp.name().to_os_string();
    assert_eq!(std::fs::read(dir.0.join(&name)).unwrap(), b"old");
    assert!(
        folder
            .unlink_verified_entry(&name, old.dev, old.ino ^ 1)
            .is_err()
    );
    folder
        .unlink_verified_entry(&name, old.dev, old.ino)
        .unwrap();
    // A temporary that is not published goes away by itself.
    drop(folder.create_temp_exclusive(".t-").unwrap());
    assert_eq!(dir.names(), ["a.txt"]);
    folder.sync_dir().unwrap();
}

#[test]
fn a_lock_is_held_until_its_handle_closes() {
    let dir = Dir::new("lock");
    let path = dir.0.join("instance.lock");
    let held = try_lock_exclusive_file(&path).unwrap().unwrap();
    assert!(try_lock_exclusive_file(&path).unwrap().is_none());
    drop(held);
    // The file is still there, as after a crash, and does not block the next start.
    assert!(path.exists());
    assert!(try_lock_exclusive_file(&path).unwrap().is_some());
}

#[test]
fn private_files_are_written_whole_or_not_at_all() {
    let dir = Dir::new("private");
    let path = dir.0.join("state");
    write_private_durable(&path, b"one", true).unwrap();
    assert!(write_private_durable(&path, b"two", true).is_err());
    write_private_durable(&path, b"two", false).unwrap();
    assert!(
        write_private_durable_streaming(&path, false, &mut |out| {
            out.write_all(b"thr")?;
            Err(io::Error::other("stopped"))
        })
        .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"two");
    assert_eq!(dir.names(), ["state"]);
}

#[test]
fn a_save_keeps_the_name_as_the_folder_holds_it() {
    let dir = Dir::new("case");
    dir.file("ReadMe.txt", b"one");
    let (path, before, _) = open(&dir.0.join("readme.TXT")).unwrap();
    assert_eq!(path.file_name().unwrap(), "ReadMe.txt");
    save(&dir.0.join("readme.TXT"), &before, b"two").unwrap();
    assert_eq!(dir.names(), ["ReadMe.txt"]);
    assert_eq!(std::fs::read(&path).unwrap(), b"two");

    // Save As over it with another spelling: the document has the path a later open returns.
    let typed = dir.0.join("README.txt");
    let approved = crate::FileFingerprint::capture(&typed, u64::MAX).unwrap();
    let saved = crate::file::save_as_overwrite_with_approved_and_steps(
        &typed,
        b"three",
        &approved,
        None,
        None,
        &OsMountProbe,
        &mut Plain,
    )
    .unwrap();
    assert_eq!(saved.path(), LoadedFile::open(&typed, None).unwrap().path());
    assert_eq!(dir.names(), ["ReadMe.txt"]);
}

#[test]
fn a_rename_that_fails_never_removes_the_last_name_of_the_old_file() {
    let dir = Dir::new("undo");
    let target = dir.file("a.txt", b"old");
    let lost = || os_error(f::ERROR_IO_DEVICE);

    // It did not happen: the second name goes, the file is as before.
    let (_, kept) = exchange_with(&dir.0, &target, || Err(lost())).unwrap_err();
    assert!(kept.is_none());
    assert_eq!(dir.names(), ["a.txt"]);

    // It did happen, but an error came back: the old content stays.
    let new = dir.file("new.txt", b"new");
    let (_, kept) = exchange_with(&dir.0, &target, || {
        std::fs::rename(&new, &target).unwrap();
        Err(lost())
    })
    .unwrap_err();
    assert_eq!(std::fs::read(kept.unwrap()).unwrap(), b"old");
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
}

/// Fails at one stage.
struct FailAt(SaveStage);
impl SaveSteps for FailAt {
    fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
        if stage == self.0 {
            return Err(os_error(f::ERROR_DISK_FULL));
        }
        Ok(())
    }
}

#[test]
fn a_failure_at_any_stage_keeps_the_original_or_says_where_it_is() {
    for stage in [
        SaveStage::OpenParent,
        SaveStage::Inspect,
        SaveStage::CreateTemporary,
        SaveStage::Write,
        SaveStage::ApplyAttributes,
        SaveStage::SyncFile,
        SaveStage::Recheck,
        SaveStage::Replace,
        SaveStage::VerifyReplacement,
        SaveStage::SyncDirectory,
    ] {
        let dir = Dir::new("stage");
        let path = dir.file("a.txt", b"old");
        let (_, before, _) = open(&path).unwrap();
        let result = store_with_mount_and_steps(
            &path,
            Some(&before),
            b"new",
            None,
            &OsMountProbe,
            &mut FailAt(stage),
        );
        if matches!(
            stage,
            SaveStage::VerifyReplacement | SaveStage::SyncDirectory
        ) {
            let Err(SaveError::Uncertain {
                recovery: Some(old),
                ..
            }) = result
            else {
                panic!("{stage:?}")
            };
            assert_eq!(std::fs::read(old).unwrap(), b"old");
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
        } else {
            assert!(matches!(result, Err(SaveError::Failed { .. })), "{stage:?}");
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert_eq!(dir.names(), ["a.txt"], "{stage:?}");
        }
    }
}

/// Child side of the test below: saves and stops for good at the point it is told.
struct StopAt(Option<SaveStage>, String);
impl SaveSteps for StopAt {
    fn stage(&mut self, stage: SaveStage) -> io::Result<()> {
        if self.0 == Some(stage) {
            stop_here();
        }
        Ok(())
    }
    fn before_replace(&mut self) -> io::Result<()> {
        if self.1 == "before-replace" {
            stop_here();
        }
        Ok(())
    }
    fn linked(&mut self) -> io::Result<()> {
        if self.1 == "linked" {
            stop_here();
        }
        Ok(())
    }
}

fn stop_here() -> ! {
    println!("REACHED");
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

const STOPS: [(&str, Option<SaveStage>); 8] = [
    ("create", Some(SaveStage::CreateTemporary)),
    ("write", Some(SaveStage::Write)),
    ("sync", Some(SaveStage::SyncFile)),
    ("recheck", Some(SaveStage::Recheck)),
    ("before-replace", None),
    ("linked", None),
    ("verify", Some(SaveStage::VerifyReplacement)),
    ("sync-directory", Some(SaveStage::SyncDirectory)),
];

/// P91-IA-01: the saving process is really terminated (`TerminateProcess`) at each main point.
/// The old or the new content is always there under the file's name, the file can be opened
/// again (after the extra name is taken away), and leftovers are found but never removed.
#[test]
fn a_process_killed_while_saving_loses_nothing() {
    use std::io::BufRead;
    const ME: &str = "file::platform::tests::a_process_killed_while_saving_loses_nothing";
    if let (Ok(stop), Some(path)) = (std::env::var("MJ_STOP"), std::env::var_os("MJ_FILE")) {
        let path = PathBuf::from(path);
        let (_, before, _) = open(&path).unwrap();
        let stage = STOPS.iter().find(|(name, _)| *name == stop).unwrap().1;
        let mut steps = StopAt(stage, stop);
        let _ = store_with_mount_and_steps(
            &path,
            Some(&before),
            b"new content\n",
            None,
            &OsMountProbe,
            &mut steps,
        );
        panic!("not stopped");
    }
    for (stop, _) in STOPS {
        let dir = Dir::new("killed");
        let path = dir.file("本文.txt", b"old content\n");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", ME, "--nocapture", "--test-threads=1"])
            .env("MJ_STOP", stop)
            .env("MJ_FILE", &path)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out = io::BufReader::new(child.stdout.take().unwrap());
        let reached = out.lines().any(|line| line.unwrap().contains("REACHED"));
        // While the save runs, its files are not reported as left over.
        let busy = leftover_saves(&dir.0, 9).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(reached, "{stop}");
        assert_eq!(busy, Vec::<PathBuf>::new(), "{stop}");

        let replaced = matches!(stop, "verify" | "sync-directory");
        let expected: &[u8] = if replaced {
            b"new content\n"
        } else {
            b"old content\n"
        };
        assert_eq!(std::fs::read(&path).unwrap(), expected, "{stop}");
        if stop == "linked" {
            assert!(matches!(
                open(&path),
                Err(FileError::Conflict(Conflict::UnsafePath))
            ));
            let extra = interrupted_save_name(&path)
                .unwrap()
                .expect("the extra name");
            assert_eq!(std::fs::read(&extra).unwrap(), expected);
            // Only the new content that was ready; the extra name is not a file of its own.
            assert_eq!(leftover_saves(&dir.0, 9).unwrap().len(), 1);
            assert!(remove_interrupted_save_name(&path).unwrap());
            assert!(!remove_interrupted_save_name(&path).unwrap());
        }
        assert_eq!(interrupted_save_name(&path).unwrap(), None);
        let left = leftover_saves(&dir.0, 9).unwrap();
        assert_eq!(left.len(), dir.names().len() - 1, "{stop}");
        if replaced {
            assert_eq!(std::fs::read(&left[0]).unwrap(), b"old content\n");
        }
        // Normal work goes on, and what was left stays.
        let (_, before, _) = open(&path).unwrap();
        save(&path, &before, b"after\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
        assert_eq!(leftover_saves(&dir.0, 9).unwrap(), left, "{stop}");
    }
}

#[test]
fn only_the_extra_name_of_a_save_is_ever_removed() {
    let dir = Dir::new("extra");
    let hex = "0123456789abcdef0123456789abcdef";
    let path = dir.file("a.txt", b"text");
    // A hard link of the user, also one with a similar name.
    for name in [
        "mine.txt",
        ".momiji-save-1",
        ".momiji-save-0123456789ABCDEF0123456789ABCDEF",
    ] {
        let other = dir.0.join(name);
        std::fs::hard_link(&path, &other).unwrap();
        assert_eq!(interrupted_save_name(&path).unwrap(), None, "{name}");
        assert!(!remove_interrupted_save_name(&path).unwrap());
        std::fs::remove_file(&other).unwrap();
    }
    // The name of a save, but another file.
    let save_name = dir.file(&format!(".momiji-save-{hex}"), b"text");
    std::fs::hard_link(&path, dir.0.join("mine.txt")).unwrap();
    assert!(!remove_interrupted_save_name(&path).unwrap());
    std::fs::remove_file(&save_name).unwrap();
    // Three names: not what a save leaves.
    std::fs::hard_link(&path, &save_name).unwrap();
    assert!(!remove_interrupted_save_name(&path).unwrap());
    assert_eq!(dir.names().len(), 3);
}

type Hook = Box<dyn FnMut(&Path, &Path)>;

thread_local! {
    static WHILE_HELD: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

/// Called by `remove_interrupted_save_name` between its last check and the removal.
pub(super) fn while_the_file_is_held(path: &Path, extra: &Path) {
    WHILE_HELD.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(path, extra);
        }
    });
}

const SAVE_NAME: &str = ".momiji-save-0123456789abcdef0123456789abcdef";

/// What another program can do to the name the user knows.
const ATTACKS: [&str; 7] = [
    "delete",
    "delete (other process)",
    "rename away",
    "MoveFileExW over it",
    "POSIX rename over it",
    "ReplaceFileW",
    "delete on close",
];

fn attack(kind: &str, path: &Path, folder: &Path) -> io::Result<()> {
    let new = folder.join("new.txt");
    let away = folder.join("away.txt");
    match kind {
        "delete" => std::fs::remove_file(path),
        "delete (other process)" => {
            let done = Command::new("cmd")
                .args(["/d", "/c", "del", "/f", "/q"])
                .arg(path)
                .output()?;
            let _ = done;
            if path.exists() {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        }
        "rename away" => std::fs::rename(path, &away),
        "MoveFileExW over it" => {
            std::fs::write(&new, b"another text")?;
            let (from, to) = (wide(&new)?, wide(path)?);
            // SAFETY: both names are NUL terminated.
            last_error_unless(unsafe {
                fs::MoveFileExW(from.as_ptr(), to.as_ptr(), fs::MOVEFILE_REPLACE_EXISTING)
            })
        }
        "POSIX rename over it" => {
            std::fs::write(&new, b"another text")?;
            let file = open_file(&new, fs::DELETE | fs::FILE_READ_ATTRIBUTES, SHARE_ALL)?;
            rename_open_file(&file, path, true)
        }
        "ReplaceFileW" => {
            std::fs::write(&new, b"another text")?;
            let (from, to) = (wide(&new)?, wide(path)?);
            // SAFETY: both names are NUL terminated; the other arguments may be null.
            last_error_unless(unsafe {
                fs::ReplaceFileW(
                    to.as_ptr(),
                    from.as_ptr(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            })
        }
        "delete on close" => OpenOptions::new()
            .access_mode(fs::DELETE)
            .share_mode(SHARE_ALL)
            .custom_flags(fs::FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
            .map(drop),
        _ => unreachable!(),
    }
}

/// P92-IA-01: from the last check to the removal of the extra name, no other program can take
/// the name the user knows away from the file.
#[test]
fn nobody_can_take_the_file_away_while_its_extra_name_is_removed() {
    for kind in ATTACKS {
        let dir = Dir::new("held");
        let path = dir.file("a.txt", b"the only content");
        std::fs::hard_link(&path, dir.0.join(SAVE_NAME)).unwrap();
        let result = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (seen, folder) = (result.clone(), dir.0.clone());
        WHILE_HELD.set(Some(Box::new(move |path, _| {
            *seen.borrow_mut() = Some(attack(kind, path, &folder));
        })));
        let removed = remove_interrupted_save_name(&path);
        WHILE_HELD.set(None);
        let attacked = result.borrow_mut().take().expect("the hook ran");
        println!("{kind}: attack={attacked:?} removed={removed:?}");
        assert!(attacked.is_err(), "{kind} was not kept out");
        assert!(matches!(removed, Ok(true)), "{kind}: {removed:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"the only content", "{kind}");
        assert!(!dir.0.join(SAVE_NAME).exists());
    }
}

/// The control for the test above: the handle that was used before this fix (attributes only,
/// no delete sharing) keeps nobody out.
#[test]
fn a_handle_for_attributes_alone_does_not_protect_a_name() {
    let dir = Dir::new("control");
    let path = dir.file("a.txt", b"the only content");
    let _handle = open_file(
        &path,
        fs::FILE_READ_ATTRIBUTES,
        fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE,
    )
    .unwrap();
    attack("delete", &path, &dir.0).unwrap();
    assert!(!path.exists());
}

/// Another program that already holds the right to delete the file: nothing is removed.
#[test]
fn an_extra_name_stays_while_another_program_may_delete_the_file() {
    for by_extra in [false, true] {
        let dir = Dir::new("other");
        let path = dir.file("a.txt", b"text");
        let extra = dir.0.join(SAVE_NAME);
        std::fs::hard_link(&path, &extra).unwrap();
        let theirs = if by_extra { &extra } else { &path };
        let other = open_file(theirs, fs::DELETE, SHARE_ALL).unwrap();
        if by_extra {
            // The right to delete the extra name is no danger to the name the user knows.
            assert!(remove_interrupted_save_name(&path).unwrap());
            drop(other);
            assert_eq!(dir.names(), ["a.txt"]);
            assert_eq!(std::fs::read(&path).unwrap(), b"text");
            continue;
        }
        assert!(remove_interrupted_save_name(&path).is_err());
        assert!(path.exists() && extra.exists());
        drop(other);
        assert!(remove_interrupted_save_name(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"text");
    }
}

/// The same race without a hook: whoever comes first, the content keeps at least one name.
#[test]
fn a_race_for_the_last_name_never_loses_the_content() {
    let (mut ours, mut theirs) = (0, 0);
    for round in 0..300 {
        let dir = Dir::new("race");
        let path = dir.file("a.txt", b"the only content");
        std::fs::hard_link(&path, dir.0.join(SAVE_NAME)).unwrap();
        let (start, own) = (
            std::sync::Arc::new(std::sync::Barrier::new(2)),
            path.clone(),
        );
        let (go, delete) = (start.clone(), round % 2 == 0);
        let other = std::thread::spawn(move || {
            go.wait();
            let begun = std::time::Instant::now();
            while begun.elapsed() < std::time::Duration::from_micros(round * 10) {
                std::hint::spin_loop();
            }
            if delete {
                std::fs::remove_file(&own).is_ok()
            } else {
                std::fs::rename(&own, own.with_file_name("away.txt")).is_ok()
            }
        });
        start.wait();
        let removed = matches!(remove_interrupted_save_name(&path), Ok(true));
        let taken = other.join().unwrap();
        ours += usize::from(removed);
        theirs += usize::from(taken);
        if removed && taken && delete {
            // The other program deleted the file by its only name, after this was over. That
            // it cannot do so in between is what the test with the hook shows.
            continue;
        }
        let left = dir.names();
        assert!(
            left.iter()
                .any(|name| std::fs::read(dir.0.join(name)).unwrap() == b"the only content"),
            "round {round}: removed={removed} taken={taken} left={left:?}"
        );
    }
    println!("300 races: extra name removed {ours}, name taken by the other {theirs}");
    assert!(ours > 0 && theirs > 0);
}

/// P92-IA-02: the content of such a file is read by the same rules as every other open.
#[test]
fn the_content_of_a_cut_off_save_is_read_like_any_other_file() {
    use crate::Encoding;
    let long = "日本語の本文です。漢字とかなとカナ。\r\n二行目\r\n".repeat(20);
    let clear = "これは日本語の行です。0123456789 abc 漢字とかな\r\n".repeat(20);
    // An odd number of bytes: not UTF-16 as well.
    let clear = clear + "a";
    let cp932 = crate::encode(&clear, Encoding::Cp932, false, None).unwrap();
    let unclear = crate::encode(&long, Encoding::Cp932, false, None).unwrap();
    let utf16 = crate::encode(&long, Encoding::Utf16Le, true, None).unwrap();
    let bom = [b"\xEF\xBB\xBF".as_slice(), long.as_bytes()].concat();
    for (name, bytes, text) in [
        ("utf8", long.clone().into_bytes(), Some(long.as_str())),
        ("utf8 bom", bom, Some(long.as_str())),
        ("cp932", cp932, Some(clear.as_str())),
        // Also valid as UTF-16 without a mark: only the user can tell.
        ("cp932 or utf16", unclear, None),
        ("utf16le bom", utf16, Some(long.as_str())),
        ("empty", Vec::new(), Some("")),
        ("invalid", b"abc \x81\x20 def\x81".to_vec(), None),
    ] {
        let dir = Dir::new("content");
        let path = dir.file("a.txt", &bytes);
        // Not in that state: refused, whatever the content is.
        assert!(matches!(
            crate::read_interrupted_save(&path, 1 << 20),
            Err(FileError::Conflict(Conflict::FileChanged))
        ));
        std::fs::hard_link(&path, dir.0.join(SAVE_NAME)).unwrap();
        let read = crate::read_interrupted_save(&path, 1 << 20).unwrap();
        // The same reading as after the extra name is gone.
        assert!(remove_interrupted_save_name(&path).unwrap());
        let normal = crate::LoadedFile::open(&path, None).unwrap();
        assert_eq!(read.encoding(), normal.decoded().encoding(), "{name}");
        assert_eq!(
            read.is_read_only(),
            normal.decoded().is_read_only(),
            "{name}"
        );
        match text {
            Some(text) => assert_eq!(
                (read.is_read_only(), &*read.text()),
                (false, text),
                "{name}"
            ),
            None => assert!(read.is_read_only(), "{name}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
    }
    let dir = Dir::new("limits");
    let path = dir.file("a.txt", &[b'a'; 100]);
    std::fs::hard_link(&path, dir.0.join(SAVE_NAME)).unwrap();
    assert!(crate::read_interrupted_save(&path, 100).is_ok());
    assert!(matches!(
        crate::read_interrupted_save(&path, 99),
        Err(FileError::TooLarge { .. })
    ));
    assert!(crate::read_interrupted_save(Path::new(r"\\server\share\a.txt"), 100).is_err());
    assert!(crate::read_interrupted_save(&dir.0.join("a.txt:stream"), 100).is_err());
}

#[test]
fn a_folder_that_tells_upper_from_lower_case_keeps_both_files() {
    let dir = Dir::new("case");
    // The switch needs the right to delete children, which an inherited list may not give.
    let me = format!("{}:(OI)(CI)F", std::env::var("USERNAME").unwrap());
    run("icacls", &[dir.0.to_str().unwrap(), "/grant", &me]);
    let _ = Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&dir.0)
        .arg("enable")
        .output();
    let (lower, upper) = (dir.file("a.txt", b"lower"), dir.file("A.txt", b"upper"));
    assert_eq!(
        dir.names().len(),
        2,
        "this folder could not be made case sensitive"
    );
    for (path, other) in [(&lower, &upper), (&upper, &lower)] {
        let kept = std::fs::read(other).unwrap();
        let (_, before, _) = open(path).unwrap();
        save(path, &before, b"saved").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"saved");
        assert_eq!(std::fs::read(other).unwrap(), kept);
        std::fs::write(path, b"different").unwrap();
    }
    assert_eq!(dir.names(), ["A.txt", "a.txt"]);
}
