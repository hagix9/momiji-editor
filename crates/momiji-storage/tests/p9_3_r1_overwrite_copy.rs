// SPDX-License-Identifier: Apache-2.0

//! Phase 9-3-R1 (P93-IA-05, P93-IA-04): an approved overwrite of the folder comparison keeps what
//! the existing file has besides its content, or refuses before it changes anything; and it only
//! ever replaces the file that was compared.

#![cfg(any(target_os = "macos", windows))]

use momiji_storage::RecoveryStore;
use momiji_storage::folder_compare::{
    CopyAction, CopyDirection, CopyExecutionContext, CopyFailureReason, CopyFaultInjector,
    CopyItemOutcome, CopySkipReason, FolderCompareConfig, FolderCompareMethod, FolderEntryStatus,
    build_copy_plan, compare_folders, execute_copy_plan,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::{fs, io};

struct Dirs(PathBuf);

impl Dirs {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "momiji-r1-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("l")).unwrap();
        fs::create_dir_all(root.join("r")).unwrap();
        Self(root.canonicalize().unwrap())
    }
    fn left(&self, name: &str) -> PathBuf {
        self.0.join("l").join(name)
    }
    fn right(&self, name: &str) -> PathBuf {
        self.0.join("r").join(name)
    }
    fn names(&self) -> Vec<String> {
        let mut out: Vec<_> = fs::read_dir(self.0.join("r"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        out.sort();
        out
    }
    /// Whether the comparison shows `name` as one row with both sides.
    fn compared(&self, name: &str) -> bool {
        let config = FolderCompareConfig::default();
        let cancel = AtomicBool::new(false);
        let (left, right) = (self.0.join("l"), self.0.join("r"));
        let result = compare_folders(&left, &right, &config, &cancel, |_| {}).unwrap();
        let mut rows = result.entries.iter();
        rows.any(|e| e.relative_path == name && e.left.is_some() && e.right.is_some())
    }
    /// Compares, plans and copies `name` from left to right.
    fn copy(&self, name: &str, hooks: &dyn CopyFaultInjector) -> CopyItemOutcome {
        self.plan_and_copy(name, || {}, hooks)
    }
    fn plan_and_copy(
        &self,
        name: &str,
        after_plan: impl FnOnce(),
        hooks: &dyn CopyFaultInjector,
    ) -> CopyItemOutcome {
        let config = FolderCompareConfig {
            method: FolderCompareMethod::ExactBytes,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (left, right) = (self.0.join("l"), self.0.join("r"));
        let result = compare_folders(&left, &right, &config, &cancel, |_| {}).unwrap();
        let mut plan = build_copy_plan(
            1,
            1,
            &result,
            CopyDirection::LeftToRight,
            &[name.to_owned()],
            100,
            &cancel,
        )
        .unwrap();
        plan.overwrite_approved = true;
        after_plan();
        let context = CopyExecutionContext {
            current_session_id: 1,
            current_compare_generation: 1,
            current_config_hash: config.config_hash(),
            expected_direction: CopyDirection::LeftToRight,
        };
        let store = RecoveryStore::open(self.0.join("data")).unwrap();
        let report = execute_copy_plan(&mut plan, context, &store, &(), hooks, &cancel);
        assert_eq!(report.items.len(), 1);
        report.items[0].outcome.clone()
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program} failed: {:?}", out.status);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Named data, a hidden mark and an own access list: what an ordinary copy would lose.
#[cfg(windows)]
fn dress(path: &Path) {
    let name = path.to_str().unwrap();
    let user = std::env::var("USERNAME").unwrap();
    let grant = format!("{user}:F");
    run("icacls", &[name, "/inheritance:r", "/grant:r", &grant]);
    fs::write(format!("{name}:note"), "合成の値").unwrap();
    run("attrib", &["+H", "+S", name]);
}
#[cfg(windows)]
fn undo_marks(path: &Path) {
    run("attrib", &["-H", "-S", path.to_str().unwrap()]);
}
/// Everything of a file that must stay, without content and change time.
#[cfg(windows)]
fn dressing(path: &Path) -> String {
    use std::os::windows::fs::MetadataExt;
    let name = path.to_str().unwrap();
    let meta = fs::metadata(path).unwrap();
    // 0x26: hidden, system, archive.
    let list = run("icacls", &[name]);
    let list: Vec<_> = list.lines().take_while(|l| !l.trim().is_empty()).collect();
    format!(
        "{:x} {} {:?} {:?}",
        meta.file_attributes() & 0x26,
        meta.creation_time(),
        fs::read(format!("{name}:note")).ok(),
        list
    )
}
#[cfg(target_os = "macos")]
fn dress(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let name = path.to_str().unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
    run(
        "/usr/bin/xattr",
        &["-w", "test.momiji.note", "合成の値", name],
    );
    run("/bin/chmod", &["+a", "everyone deny execute", name]);
    run("/usr/bin/chflags", &["hidden", name]);
}
#[cfg(target_os = "macos")]
fn undo_marks(path: &Path) {
    run("/usr/bin/chflags", &["nohidden", path.to_str().unwrap()]);
}
#[cfg(target_os = "macos")]
fn dressing(path: &Path) -> String {
    use std::os::macos::fs::MetadataExt;
    let name = path.to_str().unwrap();
    let meta = fs::metadata(path).unwrap();
    let list = run("/bin/ls", &["-le", name]);
    let list: Vec<_> = list.lines().skip(1).collect();
    let note = Command::new("/usr/bin/xattr")
        .args(["-p", "test.momiji.note", name])
        .output()
        .unwrap()
        .stdout;
    format!(
        "{:o} {:x} {:?} {note:?} {list:?}",
        meta.st_mode(),
        meta.st_flags(),
        meta.created().unwrap(),
    )
}

fn set_read_only(path: &Path, on: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(on);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn an_overwrite_keeps_what_the_file_has_besides_its_content() {
    let dirs = Dirs::new("kept");
    let (from, to) = (dirs.left("a.txt"), dirs.right("a.txt"));
    fs::write(&to, "old").unwrap();
    dress(&to);
    let before = dressing(&to);
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(&from, "new content").unwrap();
    assert_ne!(before, dressing(&from), "the test file is not special");

    let CopyItemOutcome::Succeeded {
        backup_path: Some(backup),
        ..
    } = dirs.copy("a.txt", &())
    else {
        panic!("not copied");
    };
    assert_eq!(fs::read(&to).unwrap(), b"new content");
    assert_eq!(dressing(&to), before);
    assert_eq!(fs::read(backup).unwrap(), b"old");
    assert_eq!(dirs.names(), ["a.txt"]);
    // The next one still works.
    fs::write(&from, "newer").unwrap();
    assert!(matches!(
        dirs.copy("a.txt", &()),
        CopyItemOutcome::Succeeded { .. }
    ));
    assert_eq!(dressing(&to), before);
}

#[test]
fn a_read_only_file_is_not_overwritten() {
    let dirs = Dirs::new("readonly");
    let to = dirs.right("a.txt");
    fs::write(dirs.left("a.txt"), "new").unwrap();
    fs::write(&to, "old").unwrap();
    dress(&to);
    // Marked before the plan: left out of it.
    set_read_only(&to, true);
    let before = dressing(&to);
    assert!(matches!(
        dirs.copy("a.txt", &()),
        CopyItemOutcome::Skipped(CopySkipReason::DestReadOnly)
    ));
    // Marked after the plan: refused.
    set_read_only(&to, false);
    let outcome = dirs.plan_and_copy("a.txt", || set_read_only(&to, true), &());
    assert!(
        matches!(outcome, CopyItemOutcome::FailedPreCommit(_)),
        "{outcome:?}"
    );
    // Marked only after the file was checked against the plan.
    set_read_only(&to, false);
    let outcome = dirs.copy("a.txt", &AtTemp(|| set_read_only(&to, true)));
    assert!(
        matches!(
            outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestReadOnly)
        ),
        "{outcome:?}"
    );
    assert_eq!(dressing(&to), before);
    assert_eq!(fs::read(&to).unwrap(), b"old");
    assert_eq!(dirs.names(), ["a.txt"]);
    set_read_only(&to, false);
    undo_marks(&to);
}

/// More named data than is kept: refused, and nothing of the file changed.
#[test]
fn what_cannot_be_kept_is_refused_before_anything_changes() {
    let dirs = Dirs::new("toomuch");
    let to = dirs.right("a.txt");
    fs::write(dirs.left("a.txt"), "new").unwrap();
    fs::write(&to, "old").unwrap();
    for i in 0..70 {
        #[cfg(windows)]
        fs::write(format!("{}:s{i}", to.display()), "x").unwrap();
        #[cfg(target_os = "macos")]
        run(
            "/usr/bin/xattr",
            &["-w", &format!("test.s{i}"), "x", to.to_str().unwrap()],
        );
    }
    #[cfg(windows)]
    fs::write(format!("{}:big", to.display()), vec![1u8; 17 << 20]).unwrap();
    let before = dressing(&to);
    let outcome = dirs.copy("a.txt", &());
    assert!(
        matches!(
            outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestAttributesNotKept(_))
        ),
        "{outcome:?}"
    );
    assert_eq!(fs::read(&to).unwrap(), b"old");
    assert_eq!(dressing(&to), before);
    assert_eq!(dirs.names(), ["a.txt"]);
}

/// Locked in Finder, or an access list that forbids replacing: refused, no temporary file stays.
#[cfg(target_os = "macos")]
#[test]
fn a_locked_or_protected_file_is_refused_without_leftovers() {
    let dirs = Dirs::new("locked");
    let to = dirs.right("a.txt");
    let name = to.to_str().unwrap();
    fs::write(dirs.left("a.txt"), "new").unwrap();
    fs::write(&to, "old").unwrap();
    run("/usr/bin/chflags", &["uchg", name]);
    let outcome = dirs.copy("a.txt", &());
    run("/usr/bin/chflags", &["nouchg", name]);
    assert!(
        matches!(
            outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestReadOnly)
        ),
        "{outcome:?}"
    );
    run("/bin/chmod", &["+a", "everyone deny delete", name]);
    let before = dressing(&to);
    let outcome = dirs.copy("a.txt", &());
    assert!(
        matches!(
            outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestAttributesNotKept(_))
        ),
        "{outcome:?}"
    );
    assert_eq!(dressing(&to), before);
    assert_eq!(fs::read(&to).unwrap(), b"old");
    assert_eq!(dirs.names(), ["a.txt"]);
    run("/bin/chmod", &["-N", name]);
}

struct FailWrite;
impl CopyFaultInjector for FailWrite {
    fn on_temp_write(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("synthetic"))
    }
}
struct FailCommit;
impl CopyFaultInjector for FailCommit {
    fn before_commit(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("synthetic"))
    }
}
struct AtTemp<F: Fn()>(F);
impl<F: Fn()> CopyFaultInjector for AtTemp<F> {
    fn on_temp_create(&self, _: &str) -> io::Result<()> {
        (self.0)();
        Ok(())
    }
}
struct AtCommit<F: Fn()>(F);
impl<F: Fn()> CopyFaultInjector for AtCommit<F> {
    fn before_commit(&self, _: &str) -> io::Result<()> {
        (self.0)();
        Ok(())
    }
}

#[test]
fn a_failed_copy_leaves_content_and_attributes() {
    let dirs = Dirs::new("failed");
    let to = dirs.right("a.txt");
    fs::write(dirs.left("a.txt"), "new").unwrap();
    fs::write(&to, "old").unwrap();
    dress(&to);
    let before = dressing(&to);
    for hooks in [&FailWrite as &dyn CopyFaultInjector, &FailCommit] {
        let outcome = dirs.copy("a.txt", hooks);
        assert!(
            matches!(outcome, CopyItemOutcome::FailedPreCommit(_)),
            "{outcome:?}"
        );
        assert_eq!(fs::read(&to).unwrap(), b"old");
        assert_eq!(dressing(&to), before);
        assert_eq!(dirs.names(), ["a.txt"]);
    }
}

/// Another program changes only an attribute at the last moment: its change is not undone.
#[test]
fn attributes_changed_in_the_meantime_stop_the_copy() {
    let dirs = Dirs::new("meantime");
    let to = dirs.right("a.txt");
    fs::write(dirs.left("a.txt"), "new").unwrap();
    fs::write(&to, "old").unwrap();
    let outcome = dirs.copy("a.txt", &AtCommit(|| dress(&to)));
    assert!(
        matches!(
            outcome,
            CopyItemOutcome::FailedPreCommit(CopyFailureReason::DestChangedExternally)
        ),
        "{outcome:?}"
    );
    // The first bytes of the note, as `dressing` shows them.
    assert!(dressing(&to).contains("229, 144, 136, 230"));
    assert_eq!(fs::read(&to).unwrap(), b"old");
}

/// Names that look alike: whichever way the file system counts them, the copy replaces the file
/// it was compared with, or none, and no other file changes.
#[test]
fn only_the_compared_file_is_ever_replaced() {
    let pairs = [
        ("readme.txt", "README.txt"),
        ("メモ.txt", "メモ.TXT"),
        ("École.txt", "école.txt"),
        ("ＡＢＣ.txt", "ａｂｃ.txt"),
        ("が.txt", "か\u{3099}.txt"),
        ("é.txt", "e\u{301}.txt"),
        ("k.txt", "\u{212a}.txt"),
        ("ß.txt", "ẞ.txt"),
        ("i.txt", "İ.txt"),
        ("σ.txt", "ς.txt"),
    ];
    for (left, right) in pairs {
        let dirs = Dirs::new("names");
        fs::write(dirs.left(left), "from left").unwrap();
        fs::write(dirs.right(right), "on the right").unwrap();
        // The file system's own answer.
        let one_file = dirs.right(left).exists();
        let compared = dirs.compared(left);
        let outcome = dirs.copy(left, &());
        let kept = fs::read(dirs.right(right)).unwrap();
        let copied = matches!(outcome, CopyItemOutcome::Succeeded { .. });
        assert!(
            compared || !one_file || !copied,
            "{left} {right}: not compared"
        );
        match (one_file, copied) {
            (true, true) => assert_eq!(kept, b"from left", "{left} {right}"),
            _ => assert_eq!(kept, b"on the right", "{left} {right}"),
        }
        assert!(
            dirs.names().iter().any(|n| n == right) || cfg!(target_os = "macos"),
            "{left} {right}: the name changed"
        );
        assert_eq!(dirs.names().len(), if copied && !one_file { 2 } else { 1 });
    }
}

/// A folder set to tell upper and lower case apart: two files, never taken for one.
#[cfg(windows)]
#[test]
fn a_case_sensitive_folder_keeps_two_files_apart() {
    let dirs = Dirs::new("sensitive");
    let me = format!("{}:(OI)(CI)F", std::env::var("USERNAME").unwrap());
    let right = dirs.0.join("r");
    let plain = right
        .to_str()
        .unwrap()
        .trim_start_matches(r"\\?\")
        .to_owned();
    run("icacls", &[&plain, "/grant", &me]);
    run(
        "fsutil",
        &["file", "setCaseSensitiveInfo", &plain, "enable"],
    );
    fs::write(dirs.right("a.txt"), "lower").unwrap();
    fs::write(dirs.right("A.txt"), "upper").unwrap();
    assert_eq!(dirs.names().len(), 2);
    fs::write(dirs.left("A.txt"), "from left").unwrap();
    let outcome = dirs.copy("A.txt", &());
    assert_eq!(fs::read(dirs.right("a.txt")).unwrap(), b"lower");
    let copied = matches!(outcome, CopyItemOutcome::Succeeded { .. });
    let upper = fs::read(dirs.right("A.txt")).unwrap();
    assert_eq!(upper, if copied { &b"from left"[..] } else { b"upper" });
}

#[test]
fn a_new_file_is_still_copied() {
    let dirs = Dirs::new("new");
    fs::write(dirs.left("n.txt"), "new").unwrap();
    let config = FolderCompareConfig::default();
    let (left, right) = (dirs.0.join("l"), dirs.0.join("r"));
    let cancel = AtomicBool::new(false);
    let result = compare_folders(&left, &right, &config, &cancel, |_| {}).unwrap();
    assert_eq!(result.entries[0].status, FolderEntryStatus::LeftOnly);
    let direction = CopyDirection::LeftToRight;
    let plan = build_copy_plan(1, 1, &result, direction, &["n.txt".into()], 9, &cancel).unwrap();
    assert_eq!(plan.items[0].action, CopyAction::CreateNew);
    assert!(matches!(
        dirs.copy("n.txt", &()),
        CopyItemOutcome::Succeeded { .. }
    ));
    assert_eq!(fs::read(dirs.right("n.txt")).unwrap(), b"new");
}
