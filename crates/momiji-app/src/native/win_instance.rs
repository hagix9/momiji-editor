// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)] // Windows calls only; each has its reason.

//! Phase 9-2: opening a file from Explorer starts `momiji.exe` again. The new process hands its
//! paths to the Momiji that is already running and ends, so that a document is never open in two
//! of them. macOS does this itself.
//!
//! The channel is a named pipe of this sign-in session and this data folder. Only the user who
//! made it may open it, a pipe made in another sign-in is not trusted, and other computers are
//! refused. Starts of Momiji go one after another until the first one listens, so that several
//! files opened at once meet in one window.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization as acl;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem as fs;
use windows_sys::Win32::System::Pipes as pipes;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

const MAX_MESSAGE: usize = 1 << 20;
const ACCEPTED: u8 = 1;
/// A running Momiji that does not answer must not keep the new one from starting.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long the running one has to take the paths; less than `PATIENCE`.
const TAKE_TIME: Duration = Duration::from_millis(1500);
/// How long a connection has to send its paths. One that stops half-way (a process that was
/// killed or suspended) is dropped, so that the next start still gets its answer in `PATIENCE`.
const SEND_TIME: Duration = Duration::from_millis(1000);
/// How long the other side has to fetch the answer.
const ANSWER_TIME: Duration = Duration::from_millis(500);
/// Another start that is not listening yet.
const START_TIME_MS: u32 = 5000;

/// What another start of Momiji asks for: files to open (or none), and this window in front.
static REQUEST: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);
/// The mutex held while this process starts.
static STARTING: AtomicIsize = AtomicIsize::new(0);

/// Taken by the window's own loop; only then the other start is told that it may end.
pub(super) fn take_request() -> Option<Vec<PathBuf>> {
    REQUEST.lock().ok()?.take()
}

fn offer(paths: Vec<PathBuf>, time: Duration) -> bool {
    let Ok(mut request) = REQUEST.lock() else {
        return false;
    };
    *request = Some(paths);
    drop(request);
    let end = Instant::now() + time;
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let Ok(mut request) = REQUEST.lock() else {
            return false;
        };
        if request.is_none() {
            return true;
        }
        if Instant::now() >= end {
            *request = None; // A window that hangs or is closing: the other one opens the files.
            return false;
        }
    }
}

/// Waits until no other Momiji of this data folder is just starting.
fn wait_for_other_starts(pipe: &[u16]) {
    let name: Vec<u16> = (pipe.iter().copied()).skip(r"\\.\pipe\".len()).collect();
    let local: Vec<u16> = r"Local\".encode_utf16().chain(name).collect();
    // SAFETY: a NUL-terminated name; the handle is kept until `started`.
    unsafe {
        let mutex = CreateMutexW(std::ptr::null(), 0, local.as_ptr());
        if mutex.is_null() {
            return;
        }
        match WaitForSingleObject(mutex, START_TIME_MS) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => STARTING.store(mutex as isize, Ordering::Release),
            _ => {
                CloseHandle(mutex);
            }
        }
    }
}

/// This process listens now (or never will): the next start may go on. Called on the thread
/// that called `hand_over`.
pub(super) fn started() {
    let mutex = STARTING.swap(0, Ordering::AcqRel);
    if mutex != 0 {
        // SAFETY: the mutex of `wait_for_other_starts`, owned by this thread.
        unsafe {
            ReleaseMutex(mutex as _);
            CloseHandle(mutex as _);
        }
    }
}

fn pipe_name() -> Option<Vec<u16>> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let data = super::phase7_runtime::user_data_dir()?;
    let mut hash = DefaultHasher::new();
    data.to_string_lossy().to_lowercase().hash(&mut hash);
    let mut session = 0;
    // SAFETY: writes one number.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return None;
    }
    let name = format!(r"\\.\pipe\momiji-editor-{session}-{:016x}", hash.finish());
    Some(name.encode_utf16().chain([0]).collect())
}

/// The paths as UTF-16 units, each path ended by a zero.
fn encode(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .flat_map(|path| path.as_os_str().encode_wide().chain([0]))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn decode(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let paths: Vec<PathBuf> = units
        .split(|unit| *unit == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(OsString::from_wide(path)))
        .collect();
    paths.iter().all(|path| path.is_absolute()).then_some(paths)
}

/// Gives the paths of this command line to a Momiji that is already running. `true`: it took
/// them, and this process has nothing left to do.
pub(super) fn hand_over() -> bool {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    // `--diff` and the like open a window of their own.
    if arguments
        .iter()
        .any(|a| a.to_string_lossy().starts_with("--"))
    {
        return false;
    }
    let paths: Vec<PathBuf> = arguments
        .into_iter()
        .filter_map(|a| std::path::absolute(PathBuf::from(a)).ok())
        .collect();
    let message = encode(&paths);
    let Some(name) = pipe_name().filter(|_| message.len() <= MAX_MESSAGE) else {
        return false;
    };
    // A window that already listens answers now, whatever another start is doing.
    let mut answer = ask(&name, &message);
    if answer == Answer::NobodyListens {
        wait_for_other_starts(&name);
        answer = ask(&name, &message);
    }
    let taken = answer == Answer::Taken;
    if taken {
        started();
    }
    taken
}

#[derive(Debug, PartialEq)]
enum Answer {
    Taken,
    /// Nobody listens or the others are first. Nothing was sent: asking again cannot open a
    /// file twice.
    NobodyListens,
    None,
}

fn ask(name: &[u16], message: &[u8]) -> Answer {
    let (name, message) = (name.to_vec(), message.to_vec());
    let (done, answer) = std::sync::mpsc::channel();
    let turn = std::sync::Arc::new(AtomicU8::new(WAITING));
    let theirs = turn.clone();
    std::thread::spawn(move || {
        let _ = done.send(send(&name, &message, &theirs).is_ok());
    });
    match answer.recv_timeout(PATIENCE) {
        Ok(true) => Answer::Taken,
        Ok(false) if turn.load(Ordering::Acquire) == WAITING => Answer::NobodyListens,
        Ok(false) => Answer::None,
        // Already sent: the answer is near. Not sent: it never will be, so it may be asked again.
        Err(_) => match turn.swap(GIVEN_UP, Ordering::AcqRel) {
            SENT if answer.recv_timeout(PATIENCE).unwrap_or(false) => Answer::Taken,
            SENT => Answer::None,
            _ => Answer::NobodyListens,
        },
    }
}

const POLL: Duration = Duration::from_millis(5);

const WAITING: u8 = 0;
const SENT: u8 = 1;
const GIVEN_UP: u8 = 2;

fn send(name: &[u16], message: &[u8], turn: &AtomicU8) -> io::Result<()> {
    let mut pipe = loop {
        // SAFETY: a NUL-terminated name; the handle is owned by the `File` below. The other side
        // may identify this process but not act as it.
        let handle = unsafe {
            fs::CreateFileW(
                name.as_ptr(),
                fs::FILE_GENERIC_READ | fs::FILE_GENERIC_WRITE,
                0,
                std::ptr::null(),
                fs::OPEN_EXISTING,
                fs::SECURITY_SQOS_PRESENT | fs::SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: a new handle that nothing else owns.
            break unsafe { File::from_raw_handle(handle) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(error);
        }
        // Busy with another start: the turn comes soon, or `hand_over` gives up.
        // SAFETY: a NUL-terminated name.
        if unsafe { pipes::WaitNamedPipeW(name.as_ptr(), 500) } == 0 {
            if turn.load(Ordering::Acquire) == GIVEN_UP {
                return Err(error);
            }
            std::thread::sleep(POLL);
        }
    };
    let (mut server, mut theirs, mut ours) = (0, 0, 0);
    // SAFETY: an open pipe handle; the calls only take or give numbers. Without the last one
    // Windows would keep the running window in the background.
    unsafe {
        if pipes::GetNamedPipeServerSessionId(pipe.as_raw_handle(), &mut theirs) == 0
            || ProcessIdToSessionId(std::process::id(), &mut ours) == 0
            || theirs != ours
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if pipes::GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server) != 0 {
            AllowSetForegroundWindow(server);
        }
    }
    let go = turn.compare_exchange(WAITING, SENT, Ordering::AcqRel, Ordering::Acquire);
    if go.is_err() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    pipe.write_all(&(message.len() as u32).to_le_bytes())?;
    pipe.write_all(message)?;
    let mut answer = [0];
    pipe.read_exact(&mut answer)?;
    if answer[0] == ACCEPTED {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

/// Starts answering other starts of Momiji. Only the process that holds the recovery lock does.
pub(super) fn listen() {
    let Some(pipe) = pipe_name().and_then(|name| make_pipe(&name)) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("momiji-open-requests".into())
        .spawn(move || serve(pipe));
}

fn make_pipe(name: &[u16]) -> Option<File> {
    // Full access for the owner of the pipe, nothing for anyone else (`OW`: owner rights).
    let rule: Vec<u16> = "D:P(A;;GA;;;OW)".encode_utf16().chain([0]).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: a NUL-terminated text; the result is freed below.
    let made = unsafe {
        acl::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rule.as_ptr(),
            acl::SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if made == 0 {
        return None;
    }
    let access = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: a NUL-terminated name and a descriptor that lives until after the call.
    let handle = unsafe {
        pipes::CreateNamedPipeW(
            name.as_ptr(),
            fs::PIPE_ACCESS_DUPLEX | fs::FILE_FLAG_FIRST_PIPE_INSTANCE,
            pipes::PIPE_TYPE_BYTE
                | pipes::PIPE_READMODE_BYTE
                | pipes::PIPE_WAIT
                | pipes::PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &access,
        )
    };
    // SAFETY: allocated by the conversion above.
    unsafe { LocalFree(descriptor) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a new handle that nothing else owns.
    Some(unsafe { File::from_raw_handle(handle) })
}

/// Answers one connection after another. Only waiting for the next one has no time limit.
fn serve(mut pipe: File) {
    loop {
        // SAFETY: an open pipe handle; no overlapped operation.
        let connected =
            unsafe { pipes::ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
        if connected {
            let end = Instant::now() + SEND_TIME;
            if let Ok(paths) = receive(|part| read_until(&mut pipe, part, end))
                && offer(paths, TAKE_TIME)
                && pipe.write_all(&[ACCEPTED]).is_ok()
            {
                // The other process closes its end when it has the answer. Disconnecting
                // earlier would throw the answer away.
                let end = Instant::now() + ANSWER_TIME;
                while waiting_bytes(&pipe).is_ok() && Instant::now() < end {
                    std::thread::sleep(POLL);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(200));
        }
        // SAFETY: an open pipe handle.
        unsafe { pipes::DisconnectNamedPipe(pipe.as_raw_handle()) };
    }
}

/// Bytes that can be read without waiting; an error once the other side has closed its end.
fn waiting_bytes(pipe: &File) -> io::Result<usize> {
    let mut ready = 0;
    // SAFETY: an open pipe handle; only the number of bytes is asked for.
    let ok = unsafe {
        pipes::PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut ready,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ready as usize)
}

/// Fills `part`, or gives up at `end`: a plain read would wait for a silent connection for ever.
fn read_until(pipe: &mut File, part: &mut [u8], end: Instant) -> io::Result<()> {
    let mut done = 0;
    while done < part.len() {
        let ready = waiting_bytes(pipe)?.min(part.len() - done);
        if ready > 0 {
            done += pipe.read(&mut part[done..done + ready])?;
        } else if Instant::now() < end {
            std::thread::sleep(POLL);
        } else {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
    Ok(())
}

fn receive(mut read: impl FnMut(&mut [u8]) -> io::Result<()>) -> io::Result<Vec<PathBuf>> {
    let mut length = [0; 4];
    read(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; length];
    read(&mut message)?;
    decode(&message).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `REQUEST` is one for the process.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    #[test]
    fn a_request_nobody_takes_is_given_back() {
        let _turn = ONE_AT_A_TIME.lock().unwrap();
        let time = Duration::from_millis(80);
        assert!(!offer(vec!["C:\\a.txt".into()], time));
        assert_eq!(take_request(), None);
        let taker = std::thread::spawn(|| {
            loop {
                if let Some(paths) = take_request() {
                    return paths;
                }
                std::thread::yield_now();
            }
        });
        assert!(offer(Vec::new(), Duration::from_secs(5)));
        assert_eq!(taker.join().unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn open_requests_carry_any_windows_path_and_nothing_else() {
        let odd = PathBuf::from(OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800]));
        let paths = vec![PathBuf::from("C:\\日本 語\\a.txt"), odd];
        let message = encode(&paths);
        assert_eq!(decode(&message), Some(paths));
        assert_eq!(decode(&[]), Some(Vec::new()));
        assert_eq!(decode(&message[1..]), None);
        assert_eq!(decode(&encode(&["relative.txt".into()])), None);
        let mut framed = (message.len() as u32).to_le_bytes().to_vec();
        framed.extend(&message);
        assert_eq!(from_bytes(&framed).unwrap().len(), 2);
        assert!(from_bytes(&framed[..framed.len() - 1]).is_err());
        let huge = (MAX_MESSAGE as u32 + 1).to_le_bytes();
        assert!(from_bytes(&huge).is_err());
    }

    fn from_bytes(mut bytes: &[u8]) -> io::Result<Vec<PathBuf>> {
        receive(|part| bytes.read_exact(part))
    }

    /// P92-IA-03: connections that stop at any point do not keep the next start from its answer.
    #[test]
    fn a_connection_that_stops_half_way_does_not_block_the_next_start() {
        let _turn = ONE_AT_A_TIME.lock().unwrap();
        let text = format!(r"\\.\pipe\momiji-test-{}", std::process::id());
        let name: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let pipe = make_pipe(&name).unwrap();
        std::thread::spawn(move || serve(pipe)); // Ends with the test process.
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let window = seen.clone();
        let over = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = over.clone();
        let window = std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                // Locked first: whoever is answered finds its paths in the list.
                let mut seen = window.lock().unwrap();
                if let Some(paths) = take_request() {
                    seen.push(paths);
                }
                drop(seen);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let whole = encode(&["C:\\stopped.txt".into()]);
        let mut framed = (whole.len() as u32).to_le_bytes().to_vec();
        framed.extend(&whole);
        for (case, sent) in [
            ("nothing", 0),
            ("half a length", 2),
            ("a length", 4),
            ("half a path", 9),
            ("all, but the answer is never read", framed.len()),
        ] {
            let mut stopped = (0..200)
                .find_map(|_| {
                    std::thread::sleep(Duration::from_millis(10));
                    let mut both = std::fs::OpenOptions::new();
                    both.read(true).write(true).open(&text).ok()
                })
                .expect(case);
            stopped.write_all(&framed[..sent]).unwrap();
            let begun = Instant::now();
            let path = PathBuf::from(format!("C:\\{case}.txt"));
            assert_eq!(
                ask(&name, &encode(&[path.clone()])),
                Answer::Taken,
                "{case}"
            );
            let waited = begun.elapsed();
            assert!(waited < PATIENCE, "{case}: {waited:?}");
            println!("{case}: the next start waited {} ms", waited.as_millis());
            assert_eq!(seen.lock().unwrap().last(), Some(&vec![path]), "{case}");
            drop(stopped);
        }
        // Half a request never reaches the window; the whole one did.
        assert_eq!(seen.lock().unwrap().len(), 6);
        over.store(true, Ordering::Release);
        window.join().unwrap();
        let nobody: Vec<u16> = r"\\.\pipe\momiji-test-nobody"
            .encode_utf16()
            .chain([0])
            .collect();
        assert_eq!(ask(&nobody, b"x"), Answer::NobodyListens);
    }

    /// A start whose turn does not come has sent nothing, so it may ask once more.
    #[test]
    fn a_start_that_never_got_its_turn_may_ask_again() {
        let text = format!(r"\\.\pipe\momiji-test-busy-{}", std::process::id());
        let name: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let _pipe = make_pipe(&name).unwrap(); // Nobody serves it.
        let mut both = std::fs::OpenOptions::new();
        let other = both.read(true).write(true).open(&text).unwrap();
        let begun = Instant::now();
        assert_eq!(ask(&name, b"x"), Answer::NobodyListens);
        assert!(begun.elapsed() >= PATIENCE && begun.elapsed() < PATIENCE * 2);
        drop(other);
    }
}
