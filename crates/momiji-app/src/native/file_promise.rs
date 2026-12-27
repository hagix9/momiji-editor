// SPDX-License-Identifier: Apache-2.0
#![allow(unsafe_code)]

//! Phase 8-10-2: dragging a file that does not exist yet to Finder or another program
//! (`NSFilePromiseProvider`). Nothing is fetched until the file was dropped somewhere; a
//! cancelled drag never calls the writer.
//!
//! GPUI 0.2.2 cannot start such a drag. This module starts an AppKit dragging session from
//! GPUI's own view, while GPUI handles the mouse event that asked for it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Arc;

use block2::DynBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
    NSDraggingSource, NSEvent, NSEventModifierFlags, NSEventType, NSFilePromiseProvider,
    NSFilePromiseProviderDelegate, NSImage, NSView,
};
use objc2_foundation::{
    NSArray, NSError, NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Writes the promised file to exactly this path. Runs on a background queue and may block.
pub(super) type Writer = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

struct PromiseParts {
    name: String,
    write: Writer,
    queue: Retained<NSOperationQueue>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "MomijiFilePromise"]
    #[ivars = PromiseParts]
    struct FilePromise;

    // SAFETY: no additional requirements.
    unsafe impl NSObjectProtocol for FilePromise {}

    // SAFETY: the signatures are those of the protocol. The writer is Send + Sync, so it may be
    // called on the queue.
    unsafe impl NSFilePromiseProviderDelegate for FilePromise {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(&self, _: &NSFilePromiseProvider, _: &NSString) -> Retained<NSString> {
            NSString::from_str(&self.ivars().name)
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(
            &self,
            _: &NSFilePromiseProvider,
            url: &NSURL,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let path = url.path().map(|p| PathBuf::from(p.to_string()));
            let written = match path {
                // A panic must not unwind into AppKit, and `done` must always be called.
                Some(path) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (self.ivars().write)(&path)
                }))
                .unwrap_or_else(|_| Err("internal error".into())),
                None => Err("no path".into()),
            };
            match written {
                Ok(()) => done.call((null_mut(),)),
                Err(text) => done.call((Retained::as_ptr(&error(&text)).cast_mut(),)),
            }
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn queue(&self, _: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }
    }
);

fn error(text: &str) -> Retained<NSError> {
    use objc2_foundation::{NSDictionary, NSLocalizedDescriptionKey};
    let text = NSString::from_str(text);
    // SAFETY: the key is a constant of Foundation and its value is a string, as documented.
    unsafe {
        let info = NSDictionary::<NSString, AnyObject>::from_slices::<NSString>(
            &[NSLocalizedDescriptionKey],
            &[&text],
        );
        NSError::errorWithDomain_code_userInfo(
            &NSString::from_str("MomijiLanShare"),
            1,
            Some(&info),
        )
    }
}

fn provider(name: &str, write: Writer) -> Retained<NSFilePromiseProvider> {
    let queue = NSOperationQueue::new();
    let promise = FilePromise::alloc().set_ivars(PromiseParts {
        name: name.to_owned(),
        write,
        queue,
    });
    // SAFETY: the designated initialiser of NSObject.
    let promise: Retained<FilePromise> = unsafe { msg_send![super(promise), init] };
    let provider = NSFilePromiseProvider::initWithFileType_delegate(
        NSFilePromiseProvider::alloc(),
        &NSString::from_str("public.data"),
        ProtocolObject::from_ref(&*promise),
    );
    // The delegate is a weak reference; the user info keeps it as long as the provider lives.
    // SAFETY: any object is allowed as user info and nothing else reads it.
    unsafe { provider.setUserInfo(Some(&promise)) };
    provider
}

struct SourceParts {
    view: Retained<NSView>,
    ended: Box<dyn Fn()>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MomijiDragSource"]
    #[ivars = SourceParts]
    struct DragSource;

    // SAFETY: no additional requirements.
    unsafe impl NSObjectProtocol for DragSource {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operations(&self, _: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
            // Copy only, and only to other programs.
            if context == NSDraggingContext::OutsideApplication {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _: &NSDraggingSession, _: NSPoint, _: NSDragOperation) {
            // AppKit swallowed the mouse-up. Without one GPUI believes the button is still down
            // and repeats the last mouse move for ever.
            if let Some(up) = mouse_up(&self.ivars().view) {
                self.ivars().view.mouseUp(&up);
            }
            (self.ivars().ended)();
        }
    }
);

/// A release far outside the window, so it is on no button.
fn mouse_up(view: &NSView) -> Option<Retained<NSEvent>> {
    let number = view.window().map_or(0, |w| w.windowNumber());
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseUp,
        NSPoint::new(-100_000., -100_000.),
        NSEventModifierFlags::empty(),
        0.,
        number,
        None,
        0,
        1,
        0.,
    )
}

thread_local! {
    /// The source of the running session; AppKit does not promise to keep it.
    static SOURCE: RefCell<Option<Retained<DragSource>>> = const { RefCell::new(None) };
}

/// Starts dragging. `false` if the current event is not a drag of the left button; `ended`
/// is then not called.
pub(super) fn begin(
    window: &gpui::Window,
    name: &str,
    write: Writer,
    ended: impl Fn() + 'static,
) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    // GPUI also sends moves from a timer; only a real event can start a session.
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return false;
    };
    if event.r#type() != NSEventType::LeftMouseDragged {
        return false;
    }
    let Ok(RawWindowHandle::AppKit(handle)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    else {
        return false;
    };
    // SAFETY: GPUI hands out its live NSView; it is retained here, on the main thread.
    let Some(view) = (unsafe { Retained::retain(handle.ns_view.as_ptr().cast::<NSView>()) }) else {
        return false;
    };
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let item = NSDraggingItem::initWithPasteboardWriter(
        NSDraggingItem::alloc(),
        ProtocolObject::from_ref(&*provider(name, write)),
    );
    let frame = NSRect::new(NSPoint::new(at.x - 16., at.y - 16.), NSSize::new(32., 32.));
    let image = NSImage::imageNamed(&NSString::from_str("NSMultipleDocuments"));
    // SAFETY: an NSImage is a documented kind of contents.
    unsafe { item.setDraggingFrame_contents(frame, image.as_deref().map(|i| i as &AnyObject)) };
    let source = DragSource::alloc(mtm).set_ivars(SourceParts {
        view: view.clone(),
        ended: Box::new(ended),
    });
    // SAFETY: the designated initialiser of NSObject.
    let source: Retained<DragSource> = unsafe { msg_send![super(source), init] };
    SOURCE.with_borrow_mut(|slot| *slot = Some(source.clone()));
    view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_retained_slice(&[item]),
        &event,
        ProtocolObject::from_ref(&*source),
    );
    true
}

/// gui-test only: calls the promise as AppKit does after a drop (name on the main thread, the
/// writer on the promise's own queue). AppKit's own receiver refuses to work outside a real
/// drop, so the drop itself is checked by hand. The result arrives through `done`.
#[cfg(feature = "gui-test")]
pub(super) fn write_like_appkit(
    name: &str,
    write: Writer,
    folder: &Path,
    done: impl Fn(Result<(), String>) + Send + 'static,
) -> Option<String> {
    let mtm = MainThreadMarker::new()?;
    let provider = provider(name, write);
    let delegate = provider.delegate()?;
    let name = delegate
        .filePromiseProvider_fileNameForType(&provider, &provider.fileType(), mtm)
        .to_string();
    let queue = delegate.operationQueueForFilePromiseProvider(&provider, mtm);
    let path = folder.join(&name);
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let finished = block2::RcBlock::new(move |error: *mut NSError| {
        // SAFETY: null or a valid error for the time of the call.
        done(match unsafe { error.as_ref() } {
            Some(error) => Err(error.localizedDescription().to_string()),
            None => Ok(()),
        });
    });
    let work = block2::RcBlock::new(move || {
        delegate
            .filePromiseProvider_writePromiseToURL_completionHandler(&provider, &url, &finished);
    });
    // SAFETY: the block runs once on the queue and uses objects that AppKit itself hands to this
    // queue.
    unsafe { queue.addOperationWithBlock(&work) };
    Some(name)
}
