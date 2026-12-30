//! Where a browser keeps its cookies and the rest. WebKit names these stores by an id and keeps
//! them itself, so a profile folder of Ember's holds only the id.

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSError, NSString, NSUUID};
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

/// Deletes what the profile's browser kept, then the folder. Its views must be closed. Waits for
/// it (a few seconds at most): not to be called on the main thread.
pub fn forget(profile: &Path) {
    if let Some(id) = id(profile) {
        let id = id.UUIDString().to_string();
        // WebKit lets go of a store shortly after its last view.
        let gone = (0..25).any(|_| {
            let ok = remove(&id);
            if !ok {
                std::thread::sleep(Duration::from_millis(200));
            }
            ok
        });
        if !gone {
            // The id stays, so another try can find it.
            log::warn!("a browser's data is still in use");
            return;
        }
    }
    let _ = std::fs::remove_dir_all(profile);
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
            let _ = tx.send(e.is_null());
        });
        // SAFETY: a valid id and block, on the main thread.
        unsafe {
            WKWebsiteDataStore::removeDataStoreForIdentifier_completionHandler(&id, &done, mtm)
        };
    });
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}
