// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 9-4: dragging a file that is not here yet to Explorer, the desktop or another program
//! (macOS: `file_promise.rs`). OLE carries a description (`CFSTR_FILEDESCRIPTORW`) and a stream
//! for the content (`CFSTR_FILECONTENTS`).
//!
//! * Nothing is fetched until the button was released over a target and that target reads.
//! * The first read fetches the whole file into a private file without a name and checks it.
//!   Only checked bytes are ever handed on; a failure is an error of the read, never an end.
//! * Reads may take as long as the transfer, so they must not run on the GUI thread. The stream
//!   lives in the multithreaded apartment, and a target that would keep the GUI thread waiting
//!   (one that does not copy in the background, `IDataObjectAsyncCapability`) gets an error.
//!
//! The file at the target, its name, the question about an existing file and the removal of an
//! incomplete copy are the target's work, not ours.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation as f;
use windows::Win32::System::Com::{
    self as com, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, STGMEDIUM, STGMEDIUM_0,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory as mem;
use windows::Win32::System::Ole::{self as ole, IDropSource, IDropSource_Impl};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    self as shell, FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, IDataObjectAsyncCapability,
    IDataObjectAsyncCapability_Impl,
};
use windows::core::{BOOL, HRESULT, Interface, PCWSTR, Ref, Result, implement};

/// Fetches the file and returns it complete and checked. Runs on a background thread, once.
pub(super) type Fetch = Arc<dyn Fn() -> std::result::Result<File, String> + Send + Sync>;

/// A file that is promised to whoever it is dropped on.
pub(super) struct Promise {
    pub name: String,
    pub size: u64,
    pub fetch: Fetch,
}

struct State {
    promise: Promise,
    /// The button was released over a target.
    dropped: AtomicBool,
    /// Copies in the background that the target announced and did not end yet.
    copying: AtomicU64,
    /// The result of the only fetch.
    file: Mutex<Option<std::result::Result<File, String>>>,
}

impl State {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<usize> {
        if !self.dropped.load(Ordering::SeqCst) || self.copying.load(Ordering::SeqCst) == 0 {
            return Err(f::STG_E_ACCESSDENIED.into());
        }
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let fetched = file.get_or_insert_with(|| {
            // A panic must not unwind into COM.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.promise.fetch)()))
                .unwrap_or_else(|_| Err("internal error".into()))
        });
        let Ok(file) = fetched else {
            return Err(f::STG_E_READFAULT.into());
        };
        let mut done = 0;
        file.seek(SeekFrom::Start(at))
            .map_err(|_| f::STG_E_READFAULT)?;
        while done < into.len() {
            match file.read(&mut into[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(_) => return Err(f::STG_E_READFAULT.into()),
            }
        }
        // An early end would look like a complete, shorter file.
        if done < into.len() && at + done as u64 != self.promise.size {
            return Err(f::STG_E_READFAULT.into());
        }
        Ok(done)
    }
}

/// Not agile: other apartments must call it through COM, which then uses a thread of its own.
#[implement(IStream, Agile = false)]
struct Content {
    state: Arc<State>,
    at: AtomicU64,
}

impl Content {
    /// Creates a stream in the multithreaded apartment and returns this thread's access to it.
    fn stream(state: &Arc<State>, at: u64) -> Result<IStream> {
        struct Carried(IStream);
        // SAFETY: only the marshalled form crosses threads, which is made for that.
        unsafe impl Send for Carried {}
        let state = state.clone();
        let make = move || {
            let stream: IStream = Content {
                state,
                at: AtomicU64::new(at),
            }
            .into();
            // SAFETY: a new thread that never joined another apartment is in the multithreaded
            // one, which `begin` keeps alive.
            unsafe {
                com::Marshal::CoMarshalInterThreadInterfaceInStream(&IStream::IID, &stream)
                    .map(Carried)
            }
        };
        let carried = std::thread::Builder::new()
            .spawn(make)
            .map_err(|_| f::E_OUTOFMEMORY)?
            .join()
            .map_err(|_| f::E_UNEXPECTED)??;
        unmarshal(carried.0)
    }
}

/// This thread's access to the `IStream` that was marshalled into `carried`.
fn unmarshal(carried: IStream) -> Result<IStream> {
    // OLE releases the stream itself, also when it fails; the binding only borrows it.
    let carried = ManuallyDrop::new(carried);
    // SAFETY: the stream holds one marshalled `IStream`, and its reference is given up here.
    unsafe { com::StructuredStorage::CoGetInterfaceAndReleaseStream(&*carried) }
}

impl ISequentialStream_Impl for Content_Impl {
    fn Read(&self, into: *mut core::ffi::c_void, length: u32, done: *mut u32) -> HRESULT {
        let mut read = 0;
        let result = if into.is_null() {
            f::STG_E_INVALIDPOINTER
        } else {
            // SAFETY: the caller owns `length` writable bytes there.
            let into =
                unsafe { std::slice::from_raw_parts_mut(into.cast::<u8>(), length as usize) };
            let at = self.at.load(Ordering::SeqCst);
            match self.state.read(at, into) {
                Ok(n) => {
                    read = n as u32;
                    self.at.store(at + n as u64, Ordering::SeqCst);
                    if read < length { f::S_FALSE } else { f::S_OK }
                }
                Err(e) => e.code(),
            }
        };
        if !done.is_null() {
            // SAFETY: not null, so writable by contract.
            unsafe { *done = read };
        }
        result
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        f::STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Content_Impl {
    fn Seek(&self, by: i64, from: com::STREAM_SEEK, now: *mut u64) -> Result<()> {
        let from = match from {
            com::STREAM_SEEK_SET => 0,
            com::STREAM_SEEK_CUR => self.at.load(Ordering::SeqCst),
            com::STREAM_SEEK_END => self.state.promise.size,
            _ => return Err(f::STG_E_INVALIDFUNCTION.into()),
        };
        let at = from
            .checked_add_signed(by)
            .filter(|at| *at <= self.state.promise.size)
            .ok_or(f::STG_E_INVALIDFUNCTION)?;
        self.at.store(at, Ordering::SeqCst);
        if !now.is_null() {
            // SAFETY: not null, so writable by contract.
            unsafe { *now = at };
        }
        Ok(())
    }

    fn CopyTo(
        &self,
        to: Ref<'_, IStream>,
        length: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        let to = to.ok()?;
        let mut buffer = vec![0u8; 256 * 1024];
        let mut done = 0;
        let mut result = Ok(());
        while done < length {
            let want = (length - done).min(buffer.len() as u64) as usize;
            let at = self.at.load(Ordering::SeqCst);
            let n = match self.state.read(at, &mut buffer[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            let mut taken = 0;
            // SAFETY: `n` readable bytes and a writable count.
            let end = unsafe { to.Write(buffer.as_ptr().cast(), n as u32, Some(&mut taken)) };
            self.at.store(at + u64::from(taken), Ordering::SeqCst);
            done += u64::from(taken);
            if end.is_err() || taken as usize != n {
                result = Err(if end.is_err() {
                    end
                } else {
                    f::STG_E_MEDIUMFULL
                }
                .into());
                break;
            }
        }
        for count in [read, written] {
            if !count.is_null() {
                // SAFETY: not null, so writable by contract.
                unsafe { *count = done };
            }
        }
        result
    }

    fn Stat(&self, into: *mut com::STATSTG, _: &com::STATFLAG) -> Result<()> {
        if into.is_null() {
            return Err(f::STG_E_INVALIDPOINTER.into());
        }
        // SAFETY: not null, so writable by contract. No name is given.
        unsafe {
            into.write(com::STATSTG {
                r#type: com::STGTY_STREAM.0 as u32,
                cbSize: self.state.promise.size,
                ..Default::default()
            })
        };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        Content::stream(&self.state, self.at.load(Ordering::SeqCst))
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(f::STG_E_ACCESSDENIED.into())
    }
    fn Commit(&self, _: &com::STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Ok(())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &com::LOCKTYPE) -> Result<()> {
        Err(f::STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(f::STG_E_INVALIDFUNCTION.into())
    }
}

/// The registered formats this object offers, in the order they are listed.
#[derive(Clone, Copy)]
struct Formats {
    description: u16,
    content: u16,
    effect: u16,
    zone: u16,
}

impl Formats {
    fn get() -> Self {
        // SAFETY: constant, NUL-terminated names.
        let id = |name: PCWSTR| unsafe { RegisterClipboardFormatW(name) } as u16;
        Self {
            description: id(shell::CFSTR_FILEDESCRIPTORW),
            content: id(shell::CFSTR_FILECONTENTS),
            effect: id(shell::CFSTR_PREFERREDDROPEFFECT),
            zone: id(shell::CFSTR_ZONEIDENTIFIER),
        }
    }

    fn all(self) -> [FORMATETC; 4] {
        [self.description, self.content, self.effect, self.zone].map(|format| FORMATETC {
            cfFormat: format,
            ptd: std::ptr::null_mut(),
            dwAspect: com::DVASPECT_CONTENT.0,
            lindex: if format == self.content { 0 } else { -1 },
            tymed: if format == self.content {
                com::TYMED_ISTREAM.0 as u32
            } else {
                com::TYMED_HGLOBAL.0 as u32
            },
        })
    }
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct Data {
    state: Arc<State>,
    formats: Formats,
}

/// Global memory with a copy of `value`; the receiver of the medium frees it.
fn global<T: Copy>(value: &T) -> Result<STGMEDIUM> {
    // SAFETY: the block is as large as `value`, and locked while it is written.
    let memory = unsafe {
        let memory = mem::GlobalAlloc(mem::GMEM_MOVEABLE, size_of::<T>())?;
        let to = mem::GlobalLock(memory);
        if to.is_null() {
            let _ = f::GlobalFree(Some(memory));
            return Err(f::E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping((&raw const *value).cast::<u8>(), to.cast(), size_of::<T>());
        let _ = mem::GlobalUnlock(memory);
        memory
    };
    Ok(STGMEDIUM {
        tymed: com::TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: memory },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

fn description(promise: &Promise) -> FILEGROUPDESCRIPTORW {
    let mut file = FILEDESCRIPTORW {
        dwFlags: (shell::FD_FILESIZE.0 | shell::FD_PROGRESSUI.0 | shell::FD_UNICODE.0) as u32,
        nFileSizeHigh: (promise.size >> 32) as u32,
        nFileSizeLow: promise.size as u32,
        ..Default::default()
    };
    // `begin` made sure that it fits with a NUL.
    let mut name = [0u16; 260];
    for (to, unit) in name.iter_mut().zip(promise.name.encode_utf16()) {
        *to = unit;
    }
    file.cFileName = name;
    FILEGROUPDESCRIPTORW {
        cItems: 1,
        fgd: [file],
    }
}

impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, asked: *const FORMATETC) -> Result<STGMEDIUM> {
        self.QueryGetData(asked).ok()?;
        // SAFETY: checked for null by `QueryGetData`.
        let format = unsafe { (*asked).cfFormat };
        if format == self.formats.content {
            let stream = Content::stream(&self.state, 0)?;
            return Ok(STGMEDIUM {
                tymed: com::TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if format == self.formats.description {
            return global(&description(&self.state.promise));
        }
        if format == self.formats.effect {
            return global(&ole::DROPEFFECT_COPY.0);
        }
        // Came from another machine: 3 is what a browser gives a download.
        global(&3u32)
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(f::DV_E_FORMATETC.into())
    }

    fn QueryGetData(&self, asked: *const FORMATETC) -> HRESULT {
        // SAFETY: null or a valid structure by contract.
        let Some(asked) = (unsafe { asked.as_ref() }) else {
            return f::E_INVALIDARG;
        };
        let all = self.formats.all();
        let Some(own) = all.iter().find(|own| own.cfFormat == asked.cfFormat) else {
            return f::DV_E_FORMATETC;
        };
        if asked.tymed & own.tymed == 0 {
            return f::DV_E_TYMED;
        }
        if asked.dwAspect != own.dwAspect {
            return f::DV_E_DVASPECT;
        }
        if !matches!(asked.lindex, -1 | 0) {
            return f::DV_E_LINDEX;
        }
        f::S_OK
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if !out.is_null() {
            // SAFETY: not null, so writable by contract.
            unsafe { (*out).ptd = std::ptr::null_mut() };
        }
        f::E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(f::E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != com::DATADIR_GET.0 as u32 {
            return Err(f::E_NOTIMPL.into());
        }
        // SAFETY: the formats are copied.
        unsafe { shell::SHCreateStdEnumFmtEtc(&self.formats.all()) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(f::OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(f::OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(f::OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for Data_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(true.into())
    }
    fn StartOperation(&self, _: Ref<'_, IBindCtx>) -> Result<()> {
        self.state.copying.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok((self.state.copying.load(Ordering::SeqCst) > 0).into())
    }
    fn EndOperation(&self, _: HRESULT, _: Ref<'_, IBindCtx>, _: u32) -> Result<()> {
        let less = |n: u64| n.checked_sub(1);
        let _ = self
            .state
            .copying
            .try_update(Ordering::SeqCst, Ordering::SeqCst, less);
        Ok(())
    }
}

#[implement(IDropSource)]
struct Source(Arc<State>);

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || keys.0 & MK_RBUTTON.0 != 0 {
            f::DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            self.0.dropped.store(true, Ordering::SeqCst);
            f::DRAGDROP_S_DROP
        } else {
            f::S_OK
        }
    }

    fn GiveFeedback(&self, _: ole::DROPEFFECT) -> HRESULT {
        f::DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// `None` for a name that a description cannot carry as one plain file.
fn state(promise: Promise) -> Option<Arc<State>> {
    let name = &promise.name;
    let plain = !name.is_empty()
        && name.encode_utf16().count() < 260
        && !name.contains(['\\', '/', ':', '\0'])
        && !matches!(name.as_str(), "." | "..");
    plain.then(|| {
        Arc::new(State {
            promise,
            dropped: AtomicBool::new(false),
            copying: AtomicU64::new(0),
            file: Mutex::new(None),
        })
    })
}

fn data(state: &Arc<State>) -> IDataObject {
    keep_background_apartment();
    Data {
        state: state.clone(),
        formats: Formats::get(),
    }
    .into()
}

/// The multithreaded apartment stays until the process ends.
fn keep_background_apartment() {
    static KEPT: std::sync::Once = std::sync::Once::new();
    KEPT.call_once(|| {
        // SAFETY: no arguments; the returned number is only for giving the apartment up.
        let _ = unsafe { com::CoIncrementMTAUsage() };
    });
}

fn left_button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_LBUTTON};
    // SAFETY: no pointers.
    unsafe { GetKeyState(i32::from(VK_LBUTTON)) < 0 }
}

/// Starts dragging. `false` if the button is not down or the file cannot be described; `ended`
/// is then not called.
///
/// The drag runs after GPUI has finished the current mouse event: OLE dispatches messages until
/// the button is released, and within its own event GPUI would drop them.
pub(super) fn begin(
    window: &gpui::Window,
    promise: Promise,
    ended: impl Fn() + 'static,
    cx: &gpui::App,
) -> bool {
    let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    else {
        return false;
    };
    let window = handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let Some(state) = state(promise).filter(|_| left_button_down()) else {
        return false;
    };
    cx.foreground_executor()
        .spawn(async move {
            // Released in the meantime: OLE would take that for a drop right here.
            if left_button_down() {
                let (data, source) = (data(&state), IDropSource::from(Source(state.clone())));
                let mut effect = ole::DROPEFFECT_NONE;
                // SAFETY: GPUI initialised OLE on this thread; both objects are alive.
                let _ =
                    unsafe { ole::DoDragDrop(&data, &source, ole::DROPEFFECT_COPY, &mut effect) };
            }
            release_button(window);
            ended();
        })
        .detach();
    true
}

/// OLE swallowed the release. Without one GPUI believes that the button is still down. The place
/// is far outside the window, so it is on no button.
fn release_button(window: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_LBUTTONUP};
    const OUTSIDE: isize = 0x8001_8001;
    // SAFETY: a message without pointers; a window that is gone is an error without effect.
    unsafe { PostMessageW(window, WM_LBUTTONUP, 0, OUTSIDE) };
}

/// gui-test only: takes the file like a target that copies in the background and never replaces a
/// file. Explorer itself is checked by hand and, for its folder object, in the tests below.
#[cfg(feature = "gui-test")]
pub(super) fn write_like_explorer(
    promise: Promise,
    folder: &std::path::Path,
    done: impl Fn(std::result::Result<(), String>) + Send + 'static,
) -> Option<String> {
    struct Carried(IStream);
    // SAFETY: only the marshalled form crosses threads.
    unsafe impl Send for Carried {}
    impl Carried {
        // Takes the whole of it into the thread, not only the field.
        fn take(self) -> IStream {
            self.0
        }
    }
    let name = promise.name.clone();
    let path = folder.join(&name);
    let state = state(promise)?;
    let data = data(&state);
    let asked = state_formats_content();
    state.dropped.store(true, Ordering::SeqCst);
    state.copying.fetch_add(1, Ordering::SeqCst);
    // SAFETY: a valid question; the stream of the medium is taken over and marshalled.
    let carried = unsafe {
        let mut medium = data.GetData(&asked).ok()?;
        let stream = ManuallyDrop::take(&mut medium.u.pstm)?;
        Carried(com::Marshal::CoMarshalInterThreadInterfaceInStream(&IStream::IID, &stream).ok()?)
    };
    std::thread::spawn(move || {
        let copy = move || -> std::result::Result<(), String> {
            let stream = unmarshal(carried.take()).map_err(|e| e.message())?;
            let mut file = File::create_new(&path).map_err(|_| "exists".to_owned())?;
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let mut n = 0;
                // SAFETY: a writable buffer and count.
                let end = unsafe {
                    stream.Read(
                        buffer.as_mut_ptr().cast(),
                        buffer.len() as u32,
                        Some(&mut n),
                    )
                };
                let written = std::io::Write::write_all(&mut file, &buffer[..n as usize]);
                if end.is_err() || written.is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(end.message());
                }
                if n == 0 || end == f::S_FALSE {
                    return Ok(());
                }
            }
        };
        let end = copy();
        state.copying.fetch_sub(1, Ordering::SeqCst);
        done(end);
    });
    Some(name)
}

#[cfg(feature = "gui-test")]
fn state_formats_content() -> FORMATETC {
    Formats::get().all()[1]
}

/// Tests: drops the file on the shell's own folder `target`, as Explorer does.
/// The caller must keep dispatching messages of this thread. The object tells whether the copy
/// is still running.
#[cfg(test)]
fn drop_on_folder(
    promise: Promise,
    target: &std::path::Path,
) -> Result<IDataObjectAsyncCapability> {
    use std::os::windows::ffi::OsStrExt;
    let state = state(promise).ok_or(f::E_INVALIDARG)?;
    let data = data(&state);
    let path: Vec<u16> = target.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a NUL-terminated path; the objects live to the end of the block.
    unsafe {
        let folder: shell::IShellFolder = {
            let item: shell::IShellItem =
                shell::SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
            item.BindToHandler(None, &shell::BHID_SFObject)?
        };
        let to: ole::IDropTarget = folder.CreateViewObject(f::HWND::default())?;
        let at = f::POINTL::default();
        let mut effect = ole::DROPEFFECT_COPY;
        to.DragEnter(&data, MK_LBUTTON, at, &mut effect)?;
        if effect.0 & ole::DROPEFFECT_COPY.0 == 0 {
            return Err(f::DRAGDROP_E_INVALIDHWND.into());
        }
        state.dropped.store(true, Ordering::SeqCst);
        effect = ole::DROPEFFECT_COPY;
        to.Drop(&data, MODIFIERKEYS_FLAGS(0), at, &mut effect)?;
    }
    data.cast()
}

#[cfg(test)]
#[path = "file_promise_windows_tests.rs"]
mod tests;
