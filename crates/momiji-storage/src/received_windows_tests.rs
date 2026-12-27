// SPDX-License-Identifier: Apache-2.0

//! The same promises as in `received.rs` for macOS, on a real Windows volume.

use super::*;
use std::process::Command;

struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        let name = crate::file::platform::random_name(&format!("momiji-received-{label}-"));
        let path = std::env::temp_dir().join(name.unwrap());
        std::fs::create_dir_all(&path).unwrap();
        Self(crate::mount::plain_path(path.canonicalize().unwrap()))
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Action = Box<dyn Fn(&Path)>;

thread_local! {
    /// Runs right before every rename of this thread, with the wanted path.
    static BEFORE_RENAME: std::cell::RefCell<Option<Action>> =
        const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// How often this thread tried to remove a file, and whether that fails.
    static BEFORE_REMOVAL: std::cell::Cell<Option<(u32, bool)>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn before_removal() -> io::Result<()> {
    let Some((tries, fails)) = BEFORE_REMOVAL.get() else {
        return Ok(());
    };
    BEFORE_REMOVAL.set(Some((tries + 1, fails)));
    if fails {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn before_rename(target: &Path) -> io::Result<()> {
    BEFORE_RENAME.with_borrow(|f| {
        if let Some(f) = f {
            f(target)
        }
    });
    Ok(())
}

fn at_the_rename<T>(action: Action, work: impl FnOnce() -> T) -> T {
    BEFORE_RENAME.set(Some(action));
    let end = work();
    BEFORE_RENAME.set(None);
    end
}

fn run(program: &str, args: &[&str]) {
    let done = Command::new(program).args(args).output().unwrap();
    assert!(done.status.success(), "{program} failed");
}

/// The access control list as text, read by path like any other program would.
fn access(path: &Path) -> (bool, Option<Vec<u8>>) {
    let file = OpenOptions::new()
        .access_mode(fs::READ_CONTROL)
        .open(path)
        .unwrap();
    AccessList::read(&file).unwrap().parts().unwrap()
}

fn private() -> (bool, Option<Vec<u8>>) {
    let wanted = only_for_the_user().unwrap();
    AccessList::copy_of(wanted.0).unwrap().parts().unwrap()
}

#[test]
fn an_existing_file_is_never_replaced() {
    let d = Dir::new("exists");
    std::fs::write(d.0.join("日本 語.txt"), b"mine").unwrap();
    std::fs::create_dir(d.0.join("日本 語 (2).txt")).unwrap();
    let mut f = ReceivedFile::create(&d.0, 5).unwrap();
    f.write(b"other").unwrap();
    let at = f.publish("日本 語.txt").unwrap();
    assert_eq!(at, d.0.join("日本 語 (3).txt"));
    assert_eq!(std::fs::read(&at).unwrap(), b"other");
    assert_eq!(std::fs::read(d.0.join("日本 語.txt")).unwrap(), b"mine");
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    let error = f.publish_exact("日本 語.txt").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(d.names().len(), 3);
}

/// Upper and lower case name the same file; a read-only file is no exception.
#[test]
fn another_case_is_the_same_name() {
    let d = Dir::new("case");
    let mine = d.0.join("Report.TXT");
    std::fs::write(&mine, b"mine").unwrap();
    let mut kept = std::fs::metadata(&mine).unwrap().permissions();
    kept.set_readonly(true);
    std::fs::set_permissions(&mine, kept.clone()).unwrap();
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    assert_eq!(f.publish("report.txt").unwrap(), d.0.join("report (2).txt"));
    assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
    #[allow(clippy::permissions_set_readonly_false)]
    kept.set_readonly(false);
    std::fs::set_permissions(&mine, kept).unwrap();
}

#[test]
fn a_file_put_there_in_the_last_moment_stays() {
    for other_names in [true, false] {
        let d = Dir::new("last-moment");
        let mut f = ReceivedFile::create(&d.0, 5).unwrap();
        f.write(b"other").unwrap();
        let first = d.0.join("a.txt");
        let put = move |target: &Path| {
            if target == first {
                std::fs::write(target, b"mine").unwrap();
            }
        };
        let end = at_the_rename(Box::new(put), || {
            f.publish_when("a.txt", other_names, &|| true)
        });
        assert_eq!(std::fs::read(d.0.join("a.txt")).unwrap(), b"mine");
        if other_names {
            assert_eq!(end.unwrap(), d.0.join("a (2).txt"));
        } else {
            assert_eq!(end.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(d.names(), ["a.txt"]);
        }
    }
}

/// While a file arrives nobody can read, change, exchange or remove it, nor its folder.
#[test]
fn neither_the_file_nor_its_folder_can_be_exchanged() {
    let d = Dir::new("held");
    let above = d.0.join("above");
    let folder = above.join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let mut f = ReceivedFile::create(&folder, 5).unwrap();
    f.write(b"other").unwrap();
    let temporary = f.at.clone();
    assert!(std::fs::read(&temporary).is_err());
    assert!(std::fs::write(&temporary, b"x").is_err());
    assert!(std::fs::remove_file(&temporary).is_err());
    assert!(std::fs::rename(&temporary, folder.join("b")).is_err());
    let (from, up) = (folder.clone(), above.clone());
    let moved = d.0.join("moved");
    let swap = move |_: &Path| {
        assert!(std::fs::rename(&from, &moved).is_err());
        assert!(std::fs::rename(&up, &moved).is_err());
    };
    let at = at_the_rename(Box::new(swap), || f.publish("a.txt")).unwrap();
    assert_eq!(at, folder.join("a.txt"));
    assert_eq!(std::fs::read(&at).unwrap(), b"other");
    // Nothing is held any more.
    std::fs::rename(&above, d.0.join("later")).unwrap();
}

/// Whatever the folder hands on to new files, others get nothing.
#[test]
fn only_the_user_may_read_a_received_file() {
    let d = Dir::new("access");
    // S-1-1-0 is everybody.
    run(
        "icacls",
        &[d.0.to_str().unwrap(), "/grant", "*S-1-1-0:(OI)(CI)(F)"],
    );
    // The control: an ordinary new file does get it.
    std::fs::write(d.0.join("ordinary"), b"").unwrap();
    assert_ne!(access(&d.0.join("ordinary")), private());
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    assert_eq!(
        AccessList::read(&f.file).unwrap().parts().unwrap(),
        private()
    );
    let at = f.publish("a.txt").unwrap();
    assert_eq!(access(&at), private());
    assert!(private().0, "nothing is inherited");
}

#[test]
fn a_volume_must_say_that_it_protects_files() {
    assert!(says_safe(0x3e7_2eff), "NTFS");
    for flags in [
        0,
        0x6,
        0x0002_0206,
        FILE_PERSISTENT_ACLS,
        FILE_NAMED_STREAMS,
    ] {
        assert!(!says_safe(flags), "{flags:#x}");
    }
    check_folder(&Dir::new("says").0).unwrap();
    let error = io::Error::from_raw_os_error(f::ERROR_NOT_SUPPORTED as i32);
    assert!(is_unsafe_folder(&error));
    assert!(!is_unsafe_folder(&io::ErrorKind::Unsupported.into()));
}

#[test]
fn a_network_folder_is_refused_without_contact() {
    for folder in [r"\\server.invalid\share", r"\\?\UNC\server.invalid\share"] {
        for end in [
            check_folder(Path::new(folder)),
            ReceivedFile::create(Path::new(folder), 0).map(drop),
        ] {
            assert_eq!(end.unwrap_err().kind(), io::ErrorKind::Unsupported);
        }
    }
}

#[test]
fn an_unpublished_file_is_hidden_and_leaves_nothing() {
    use std::os::windows::fs::MetadataExt;
    let d = Dir::new("drop");
    let mut f = ReceivedFile::create(&d.0, 3).unwrap();
    f.write(b"abc").unwrap();
    let names = d.names();
    assert_eq!(names.len(), 1);
    assert!(names[0].starts_with(PREFIX) && names[0].ends_with(SUFFIX));
    let hidden = |name: &str| {
        let meta = std::fs::symlink_metadata(d.0.join(name)).unwrap();
        meta.file_attributes() & fs::FILE_ATTRIBUTE_HIDDEN != 0
    };
    assert!(hidden(&names[0]));
    drop(f);
    assert!(d.names().is_empty());
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    f.publish("seen.txt").unwrap();
    assert!(!hidden("seen.txt"));
}

#[test]
fn a_file_that_may_not_appear_any_more_leaves_nothing() {
    let d = Dir::new("may-not");
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    let error = f.publish_when("a.txt", true, &|| false).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(d.names().is_empty());
}

#[test]
fn another_folder_in_the_place_of_the_chosen_one_is_refused() {
    let d = Dir::new("folder");
    let (chosen, other) = (d.0.join("chosen"), d.0.join("other"));
    std::fs::create_dir(&chosen).unwrap();
    std::fs::create_dir(&other).unwrap();
    let meta = crate::os_meta::metadata(&chosen).unwrap();
    let same = Some((meta.dev(), meta.ino()));
    assert!(ReceivedFile::create_in(&chosen, same, 0).is_ok());
    std::fs::remove_dir(&chosen).unwrap();
    run(
        "cmd",
        &[
            "/c",
            "mklink",
            "/J",
            chosen.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    let error = ReceivedFile::create_in(&chosen, same, 0).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(std::fs::read_dir(&other).unwrap().next().is_none());
    std::fs::remove_dir(&chosen).unwrap();
}

/// Whatever looks like a file of an earlier run stays: nothing proves who made it.
#[test]
fn nothing_that_lies_in_the_folder_is_removed() {
    let d = Dir::new("kept");
    let name = |c: &str| format!("{PREFIX}{}{SUFFIX}", c.repeat(32));
    let put = |name: &str| std::fs::write(d.0.join(name), name).unwrap();
    // Exactly our form with one name and our owner, a similar one, and an ordinary file.
    let plain = [name("0"), name("z"), "a.part".to_owned()];
    plain.iter().for_each(|n| put(n));
    // One that another program has open, one with two names, one behind a link, and a folder.
    put(&name("1"));
    let _open = File::open(d.0.join(name("1"))).unwrap();
    put("two names");
    std::fs::hard_link(d.0.join("two names"), d.0.join(name("2"))).unwrap();
    std::fs::create_dir(d.0.join(name("3"))).unwrap();
    // Hidden with the list of our own temporary files, as an ended run leaves it.
    let left = create_alone(&d.0.join(name("4")), &only_for_the_user().unwrap()).unwrap();
    drop(left);
    let before = d.names();
    let first = ReceivedFile::create(&d.0, 0).unwrap();
    let second = ReceivedFile::create(&d.0, 0).unwrap();
    assert_eq!(d.names().len(), before.len() + 2);
    drop(first);
    second.publish("b.txt").unwrap();
    let mut after = d.names();
    after.retain(|n| n != "b.txt");
    assert_eq!(after, before);
    for n in &plain {
        assert_eq!(std::fs::read_to_string(d.0.join(n)).unwrap(), *n);
    }
}

/// A temporary file that cannot be removed is said once and tried once, and nothing succeeds.
#[test]
fn a_file_that_cannot_be_removed_is_counted() {
    let d = Dir::new("left");
    take_left_behind();
    let tries = |work: &dyn Fn()| {
        BEFORE_REMOVAL.set(Some((0, true)));
        work();
        BEFORE_REMOVAL.replace(None).unwrap().0
    };
    let file = || ReceivedFile::create(&d.0, 0).unwrap();
    assert_eq!(tries(&|| drop(file())), 1);
    assert_eq!(take_left_behind(), 1);
    assert_eq!(take_left_behind(), 0);
    assert_eq!(
        tries(&|| assert!(file().into_unnamed(&|| true).is_err())),
        1
    );
    let refused = || assert!(file().publish_when("a.txt", true, &|| false).is_err());
    assert_eq!(tries(&refused), 1);
    assert_eq!(take_left_behind(), 2);
    assert_eq!(d.names().len(), 3);
    assert!(!d.0.join("a.txt").exists());
    // The normal ends say nothing.
    drop(file());
    file().publish("a.txt").unwrap();
    drop(file().into_unnamed(&|| true).unwrap());
    assert_eq!(take_left_behind(), 0);
    assert_eq!(d.names().len(), 4);
}

#[test]
fn files_started_at_the_same_time_do_not_remove_each_other() {
    let d = Dir::new("same-time");
    std::thread::scope(|scope| {
        for t in 0..6 {
            let folder = &d.0;
            scope.spawn(move || {
                for i in 0..20 {
                    let f = ReceivedFile::create(folder, 0).expect("created");
                    f.publish(&format!("{t}-{i}")).expect("published");
                }
            });
        }
    });
    assert_eq!(d.names().len(), 120);
}

/// Paths, other streams, device names, and names that Windows would silently change.
#[test]
fn misleading_names_are_refused() {
    let d = Dir::new("names");
    std::fs::write(d.0.join("mine.txt"), b"mine").unwrap();
    for name in [
        "",
        ".",
        "..",
        "a/b",
        r"a\b",
        r"..\a",
        r"C:\a",
        "C:a",
        "/a",
        "a\0b",
        "mine.txt:x",
        "mine.txt::$DATA",
        "x:y",
        "NUL",
        "nul.txt",
        "COM1",
        "com¹.txt",
        "CONOUT$",
        "a.",
        "a ",
        "a*",
        "a?",
        "a\n",
    ] {
        let f = ReceivedFile::create(&d.0, 0).unwrap();
        assert!(f.publish(name).is_err(), "{name:?}");
    }
    assert_eq!(d.names(), ["mine.txt"]);
    assert!(std::fs::read(d.0.join("mine.txt:x")).is_err());
}

#[test]
fn a_file_larger_than_the_free_space_is_refused_before_writing() {
    let d = Dir::new("full");
    let error = ReceivedFile::create(&d.0, u64::MAX / 2).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert!(d.names().is_empty());
}

#[test]
fn the_result_is_marked_as_received() {
    let d = Dir::new("mark");
    let mut f = ReceivedFile::create(&d.0, 3).unwrap();
    f.write(b"abc").unwrap();
    let at = f.publish("a.cmd").unwrap();
    let mark = std::fs::read_to_string(d.0.join("a.cmd:Zone.Identifier")).unwrap();
    assert!(mark.contains("ZoneId=3"));
    assert_eq!(std::fs::read(&at).unwrap(), b"abc");
}

#[test]
fn a_folder_deeper_than_the_old_limit_works() {
    let d = Dir::new("deep");
    let folder = (0..12).fold(d.0.clone(), |at, i| {
        at.join(format!("{i}-{}", "深".repeat(20)))
    });
    std::fs::create_dir_all(PathBuf::from(format!(r"\\?\{}", folder.display()))).unwrap();
    let f = ReceivedFile::create(&folder, 0).unwrap();
    let name = format!("{}.txt", "長".repeat(60));
    let at = f.publish(&name).unwrap();
    assert!(crate::os_meta::symlink_metadata(&at).is_ok_and(|m| m.is_file()));
    // Beyond what the file system takes: an error, and nothing is left.
    let f = ReceivedFile::create(&folder, 0).unwrap();
    assert!(f.publish(&"a".repeat(300)).is_err());
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[test]
fn an_unnamed_file_is_readable_and_leaves_nothing() {
    use std::io::{Read, Seek};
    let d = Dir::new("unnamed");
    let mut f = ReceivedFile::create(&d.0, 3).unwrap();
    f.write(b"abc").unwrap();
    let mut file = f.into_unnamed(&|| true).unwrap();
    let mut text = String::new();
    file.rewind().unwrap();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "abc");
    drop(file);
    assert!(d.names().is_empty());
    let f = ReceivedFile::create(&d.0, 0).unwrap();
    assert!(f.into_unnamed(&|| false).is_err());
    assert!(d.names().is_empty());
}
