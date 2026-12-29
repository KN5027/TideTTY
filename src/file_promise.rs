//! An AppKit file promise is a file that doesn't exist locally yet. Finder
//! supplies the actual destination after the drop, possibly with a new name.
//! Only the promised filename and type are advertised, never SSH credentials.
use std::path::PathBuf;
use tokio::sync::oneshot;

pub struct Destination {
    pub local: PathBuf,
    completion: Completion,
}

// Every accepted promise must be resolved exactly once, even if the tab
// is closed, the worker fails or the owning UI task is dropped.
struct Completion(Option<Box<dyn FnOnce(bool)>>);

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(false);
        }
    }
}

impl Destination {
    pub(super) fn new(local: PathBuf, done: impl FnOnce(bool) + 'static) -> Self {
        Self {
            local,
            completion: Completion(Some(Box::new(done))),
        }
    }

    pub fn finish(mut self, ok: bool) {
        if let Some(done) = self.completion.0.take() {
            done(ok);
        }
    }
}

pub type Offer = oneshot::Sender<Destination>;

#[cfg(target_os = "macos")]
pub use mac::begin;

#[cfg(not(target_os = "macos"))]
pub fn begin(_: &gpui::Window, _: &str, _: Offer) -> bool {
    false
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use block2::DynBlock;
    use objc2::{
        AnyThread, DefinedClass, MainThreadOnly, Message, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, ProtocolObject},
    };
    use objc2_app_kit::{
        NSDraggingItem, NSEventType, NSFilePromiseProvider, NSFilePromiseProviderDelegate, NSView,
        NSWorkspace,
    };
    use objc2_foundation::{
        MainThreadMarker, NSArray, NSError, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
        NSString, NSURL, ns_string,
    };
    use objc2_uniform_type_identifiers::{UTType, UTTypeData};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{cell::Cell, path::Path, ptr};

    struct Ivars {
        name: Retained<NSString>,
        offer: Cell<Option<Offer>>,
    }

    define_class!(
        // SAFETY: NSObject has no additional subclassing requirements.
        // The provider uses AppKit's default main operation queue. Only the
        // GPUI foreground task owns the copied Objective-C completion block.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        struct TideTTYFilePromiseDelegate;

        unsafe impl NSObjectProtocol for TideTTYFilePromiseDelegate {}

        unsafe impl NSFilePromiseProviderDelegate for TideTTYFilePromiseDelegate {
            #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
            fn promised_name(&self, _: &NSFilePromiseProvider, _: &NSString) -> Retained<NSString> {
                self.ivars().name.clone()
            }

            #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
            fn write(
                &self,
                _: &NSFilePromiseProvider,
                url: &NSURL,
                block: &DynBlock<dyn Fn(*mut NSError)>,
            ) {
                if MainThreadMarker::new().is_none() {
                    failed(block);
                    return;
                }
                let Some(offer) = self.ivars().offer.take() else {
                    failed(block);
                    return;
                };
                let Some(local) = url
                    .isFileURL()
                    .then(|| url.to_file_path())
                    .flatten()
                    .filter(|p| {
                        p.is_absolute() && p.file_name().is_some() && !url.hasDirectoryPath()
                    })
                else {
                    failed(block);
                    return;
                };
                let block = block.copy();
                // The completion may outlive this delegate. If the user closed
                // the tab, dropping the undeliverable value reports failure.
                let _ = offer.send(Destination::new(local, move |ok| {
                    if ok {
                        block.call((ptr::null_mut(),));
                    } else {
                        failed(&block);
                    }
                }));
            }
        }
    );

    fn failed(block: &DynBlock<dyn Fn(*mut NSError)>) {
        let error = NSError::new(1, ns_string!("dev.tidetty.TideTTY.SFTP"));
        block.call((Retained::as_ptr(&error).cast_mut(),));
    }

    fn provider(
        mtm: MainThreadMarker,
        name: &str,
        kind: &UTType,
        offer: Offer,
    ) -> Retained<NSFilePromiseProvider> {
        let delegate = TideTTYFilePromiseDelegate::alloc(mtm).set_ivars(Ivars {
            name: NSString::from_str(name),
            offer: Cell::new(Some(offer)),
        });
        // SAFETY: NSObject's designated initializer.
        let delegate: Retained<TideTTYFilePromiseDelegate> =
            unsafe { msg_send![super(delegate), init] };
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &kind.identifier(),
            ProtocolObject::from_ref(&*delegate),
        );
        // SAFETY: delegate is weak. userInfo retains it exactly as long as
        // AppKit owns the promise; the delegate holds no reference back.
        unsafe { provider.setUserInfo(Some(&delegate)) };
        provider
    }

    pub fn begin(window: &gpui::Window, name: &str, offer: Offer) -> bool {
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return false;
        };
        let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
            return false;
        };
        // SAFETY: the AppKit handle borrows this live GPUI NSView for the
        // synchronous mouse-drag callback on the main thread.
        let view = unsafe { raw.ns_view.cast::<NSView>().as_ref() };
        let Some(source) = view.window() else {
            return false;
        };
        let Some(event) = source.currentEvent() else {
            return false;
        };
        if !matches!(
            event.r#type(),
            NSEventType::LeftMouseDragged | NSEventType::LeftMouseDown
        ) || event.window(mtm).as_deref() != Some(&*source)
        {
            return false;
        }

        // SAFETY: UTTypeData is a process-lifetime system constant. A regular
        // file's extension must never cause a directory or package promise.
        let data = unsafe { UTTypeData };
        let kind = Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .and_then(|ext| {
                UTType::typeWithFilenameExtension_conformingToType(&NSString::from_str(ext), data)
            })
            .unwrap_or_else(|| data.retain());
        let promise = provider(mtm, name, &kind, offer);
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*promise),
        );
        let icon = NSWorkspace::sharedWorkspace().iconForContentType(&kind);
        let p = view.convertPoint_fromView(event.locationInWindow(), None);
        let frame = NSRect::new(NSPoint::new(p.x - 16., p.y - 16.), NSSize::new(32., 32.));
        // SAFETY: the image is an NSImage. GPUI 0.3 registers its NSWindow
        // as an NSDraggingSource, offering Copy outside the app and clearing
        // its own mouse tracking when the AppKit session ends.
        unsafe {
            item.setDraggingFrame_contents(frame, Some(&icon));
            let items = NSArray::from_slice(&[&*item]);
            let session: *mut AnyObject = msg_send![view,
                beginDraggingSessionWithItems: &*items, event: &*event, source: &*source
            ];
            !session.is_null()
        }
    }
}
