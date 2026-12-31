//! Where a browser keeps its cookies and the rest. WebKit names these stores by an id and keeps
//! them itself, so a profile folder of Ember's holds only the id.

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSDate, NSError, NSString, NSUUID};
use objc2_web_kit::WKWebsiteDataStore;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

const FILE: &str = "store";

fn id(profile: &Path) -> Option<Retained<NSUUID>> {
    let s = std::fs::read_to_string(profile.join(FILE)).ok()?;
    NSUUID::from_string(&NSString::from_str(s.trim()))
}

/// The profile's store, made the first time.
pub(crate) fn open(profile: &Path, mtm: MainThreadMarker) -> Retained<WKWebsiteDataStore> {
    let id = id(profile).unwrap_or_else(|| {
        let id = NSUUID::UUID();
        let made = std::fs::create_dir_all(profile)
            .and_then(|()| std::fs::write(profile.join(FILE), id.UUIDString().to_string()));
        if let Err(e) = made {
            log::warn!("browser profile: {e}");
        }
        id
    });
    // SAFETY: a valid id, on the main thread.
    unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&id, mtm) }
}

/// Deletes what the profile's browser kept, then the folder; whether nothing it kept is left. Its
/// views must be closed. Takes a few seconds at most: not to be called on the main thread.
pub fn forget(profile: &Path) -> bool {
    if let Some(id) = id(profile) {
        let id = id.UUIDString().to_string();
        // Emptied first, which can always be done. WebKit may keep the last page's process, and
        // the store with it, for as long as half an hour.
        let empty = clear(&id);
        let gone = (0..5).any(|n| {
            if n > 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            remove(&id)
        });
        if !gone {
            // The id stays, for the empty store to be used again or removed another time.
            if !empty {
                log::warn!("a browser's data is still there");
            }
            return empty;
        }
    }
    std::fs::remove_dir_all(profile).is_ok() || !profile.exists()
}

fn clear(id: &str) -> bool {
    let id = id.to_string();
    let (tx, rx) = mpsc::channel();
    crate::on_main(move |mtm| {
        let Some(id) = NSUUID::from_string(&NSString::from_str(&id)) else {
            return;
        };
        let done = RcBlock::new(move || {
            let _ = tx.send(());
        });
        // SAFETY: a valid id and block, on the main thread.
        unsafe {
            WKWebsiteDataStore::dataStoreForIdentifier(&id, mtm)
                .removeDataOfTypes_modifiedSince_completionHandler(
                    &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                    &NSDate::distantPast(),
                    &done,
                );
        }
    });
    rx.recv_timeout(Duration::from_secs(5)).is_ok()
}

fn remove(id: &str) -> bool {
    let id = id.to_string();
    let (tx, rx) = mpsc::channel();
    crate::on_main(move |mtm| {
        let Some(id) = NSUUID::from_string(&NSString::from_str(&id)) else {
            let _ = tx.send(true);
            return;
        };
        let done = RcBlock::new(move |e: *mut NSError| {
            // SAFETY: WebKit's own error, or null.
            if let Some(e) = unsafe { e.as_ref() } {
                log::debug!("browser data: {}", e.localizedDescription());
            }
            let _ = tx.send(e.is_null());
        });
        // SAFETY: a valid id and block, on the main thread.
        unsafe {
            WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&id, &done, mtm)
        };
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}
