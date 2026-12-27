// SPDX-License-Identifier: Apache-2.0

//! The promise as a target sees it, and dropped on the shell's own folder object. A real drag
//! with the mouse is not part of this.

use super::*;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("momiji-ole-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("to")).unwrap();
        Self(path)
    }
    fn to(&self) -> PathBuf {
        self.0.join("to")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ole_ready() {
    // SAFETY: on the test's own thread, which ends with the test.
    unsafe { ole::OleInitialize(None) }.unwrap();
}

/// A promise of `bytes`, and how often it was fetched and on which threads.
fn promise(dir: &Dir, name: &str, bytes: &[u8]) -> (Promise, Arc<AtomicUsize>) {
    let source = dir.0.join("source");
    std::fs::write(&source, bytes).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let (n, main) = (count.clone(), std::thread::current().id());
    let fetch: Fetch = Arc::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
        assert_ne!(std::thread::current().id(), main, "never on the GUI thread");
        File::open(&source).map_err(|e| e.to_string())
    });
    let promise = Promise {
        name: name.into(),
        size: bytes.len() as u64,
        fetch,
    };
    (promise, count)
}

fn stream_of(data: &IDataObject) -> IStream {
    let asked = Formats::get().all()[1];
    // SAFETY: a valid question; the stream of the medium is taken over.
    unsafe {
        let mut medium = data.GetData(&asked).unwrap();
        ManuallyDrop::take(&mut medium.u.pstm).unwrap()
    }
}

fn read(stream: &IStream, length: usize) -> (HRESULT, Vec<u8>) {
    let (mut bytes, mut n) = (vec![0; length], 0);
    // SAFETY: a writable buffer and count.
    let end = unsafe { stream.Read(bytes.as_mut_ptr().cast(), length as u32, Some(&mut n)) };
    bytes.truncate(n as usize);
    (end, bytes)
}

fn dispatch() {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    let mut message = wm::MSG::default();
    // SAFETY: messages of this thread only.
    unsafe {
        while wm::PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, wm::PM_REMOVE) != 0 {
            wm::TranslateMessage(&message);
            wm::DispatchMessageW(&message);
        }
    }
    std::thread::sleep(Duration::from_millis(2));
}

#[test]
fn nothing_is_fetched_before_a_drop_or_for_a_target_that_blocks() {
    ole_ready();
    let dir = Dir::new("early");
    let (promise, count) = promise(&dir, "a.txt", b"content");
    let state = state(promise).unwrap();
    let data = data(&state);
    let stream = stream_of(&data);
    // While the drag goes on, and after a cancelled one.
    assert_eq!(read(&stream, 4).0, f::STG_E_ACCESSDENIED);
    let source = IDropSource::from(Source(state.clone()));
    // SAFETY: plain values.
    unsafe {
        assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), f::S_OK);
        assert_eq!(
            source.QueryContinueDrag(true, MK_LBUTTON),
            f::DRAGDROP_S_CANCEL
        );
        assert_eq!(read(&stream, 4).0, f::STG_E_ACCESSDENIED);
        assert_eq!(
            source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)),
            f::DRAGDROP_S_DROP
        );
    }
    // Dropped, but the target did not say that it copies in the background.
    assert_eq!(read(&stream, 4).0, f::STG_E_ACCESSDENIED);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let copy: IDataObjectAsyncCapability = data.cast().unwrap();
    // SAFETY: no pointers.
    unsafe {
        assert!(copy.GetAsyncMode().unwrap().as_bool());
        copy.StartOperation(None).unwrap();
        assert!(copy.InOperation().unwrap().as_bool());
    }
    assert_eq!(read(&stream, 4), (f::S_OK, b"cont".to_vec()));
    assert_eq!(read(&stream, 9), (f::S_FALSE, b"ent".to_vec()));
    assert_eq!(read(&stream, 9), (f::S_FALSE, vec![]));
    // Another stream starts at the beginning and does not fetch again.
    assert_eq!(read(&stream_of(&data), 7), (f::S_OK, b"content".to_vec()));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// One release too many frees memory that is still in use, and usually nobody notices.
#[test]
fn the_carrier_of_a_stream_is_released_exactly_once() {
    ole_ready();
    let dir = Dir::new("carrier");
    let (promise, _) = promise(&dir, "a.txt", b"content");
    let stream = stream_of(&data(&state(promise).unwrap()));
    // How many there are, by adding one and giving it back.
    let references = |of: &IStream| {
        let table = &of.vtable().base__.base__;
        // SAFETY: a live object; what is added is released.
        unsafe {
            (table.AddRef)(of.as_raw());
            (table.Release)(of.as_raw())
        }
    };
    // SAFETY: a live object of this thread.
    let carrier = || unsafe {
        com::Marshal::CoMarshalInterThreadInterfaceInStream(&IStream::IID, &stream).unwrap()
    };
    // Two more references keep it alive whatever happens.
    let good = carrier();
    let held = (good.clone(), good.clone());
    assert_eq!(references(&held.0), 3);
    assert!(unmarshal(good).is_ok());
    assert_eq!(references(&held.0), 2);
    // Empty by now, so this fails; the reference is given up all the same.
    let empty = held.0.clone();
    assert_eq!(references(&held.0), 3);
    assert!(unmarshal(empty).is_err());
    assert_eq!(references(&held.0), 2);
}

#[test]
fn a_failed_or_short_file_is_an_error_and_never_an_end() {
    ole_ready();
    let dir = Dir::new("failed");
    let (good, _) = promise(&dir, "a.txt", b"content");
    let fail: Fetch = Arc::new(|| Err("no".into()));
    let panic: Fetch = Arc::new(|| panic!("in a test"));
    for (fetch, size) in [(fail, 7), (panic, 7), (good.fetch, 8)] {
        let state = state(Promise {
            name: "a.txt".into(),
            size,
            fetch,
        })
        .unwrap();
        state.dropped.store(true, Ordering::SeqCst);
        state.copying.store(1, Ordering::SeqCst);
        let stream = stream_of(&data(&state));
        for _ in 0..2 {
            assert_eq!(read(&stream, 64), (f::STG_E_READFAULT, vec![]));
        }
    }
}

#[test]
fn only_a_plain_name_is_promised() {
    let fetch: Fetch = Arc::new(|| Err(String::new()));
    let long = "a".repeat(260);
    for name in [
        "", ".", "..", r"a\b", "a/b", r"..\a", "C:a", "a:b", "a\0b", &long,
    ] {
        let promise = Promise {
            name: name.into(),
            size: 0,
            fetch: fetch.clone(),
        };
        assert!(state(promise).is_none(), "{name:?}");
    }
    let promise = Promise {
        name: "日本 語.txt".into(),
        size: 5 << 32 | 7,
        fetch,
    };
    let group = description(&promise);
    let file = { group.fgd }[0];
    let name = { file.cFileName };
    assert!(
        name.iter()
            .copied()
            .take_while(|u| *u != 0)
            .eq("日本 語.txt".encode_utf16())
    );
    assert_eq!(({ file.nFileSizeHigh }, { file.nFileSizeLow }), (5, 7));
}

/// The shell's folder takes the file with its own code: it asks for the background copy, reads
/// the stream on a thread of its own, and this thread keeps running.
#[test]
fn the_shell_copies_the_file_in_the_background() {
    ole_ready();
    let dir = Dir::new("shell");
    let bytes: Vec<u8> = (0..3_000_001u32).map(|i| ((i * 7) >> 3) as u8).collect();
    let (promise, count) = promise(&dir, "日本 語.bin", &bytes);
    let fetch = promise.fetch.clone();
    let slow: Fetch = Arc::new(move || {
        std::thread::sleep(Duration::from_millis(400));
        fetch()
    });
    let copy = drop_on_folder(
        Promise {
            fetch: slow,
            ..promise
        },
        &dir.to(),
    )
    .unwrap();
    let target = dir.to().join("日本 語.bin");
    let (start, mut longest) = (Instant::now(), Duration::ZERO);
    let mut last = start;
    // SAFETY: no pointers.
    while unsafe { copy.InOperation() }.unwrap().as_bool() {
        assert!(start.elapsed() < Duration::from_secs(30), "the copy ends");
        dispatch();
        longest = longest.max(last.elapsed());
        last = Instant::now();
    }
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(longest < Duration::from_millis(200), "{longest:?}");
}
