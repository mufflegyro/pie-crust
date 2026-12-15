//! The dock's completion badge: how many turns finished while the app was
//! not frontmost.
//!
//! PiCode's rule, kept here: the badge is a nudge, not an inbox. It counts
//! completions that arrived while the app was away and is cleared the moment
//! the app comes back — the view sweeps it in `sweep_completion`.

use std::ffi::CString;

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

/// Shows `count` on the app's dock icon, or clears it when `count` is zero.
/// Must be called on the main thread, which is where the view's pump and
/// sweep both run.
pub fn set_badge(count: u32) {
    if count == 0 {
        set_label(None);
    } else {
        let Ok(label) = CString::new(count.to_string()) else {
            return;
        };
        set_label(Some(label));
    }
}

fn set_label(label: Option<CString>) {
    // SAFETY: GPUI runs on AppKit, so NSApplication, NSDockTile and
    // NSString's UTF-8 factory all exist; the shared application is only
    // messaged, never stored. The label string outlives the call, and
    // setBadgeLabel: retains what it is given (nil clears the badge).
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        let tile: *mut AnyObject = msg_send![app, dockTile];
        if tile.is_null() {
            return;
        }
        match label {
            Some(label) => {
                let string: *mut AnyObject =
                    msg_send![class!(NSString), stringWithUTF8String: label.as_ptr()];
                let _: () = msg_send![tile, setBadgeLabel: string];
            }
            None => {
                let _: () = msg_send![tile, setBadgeLabel: std::ptr::null::<AnyObject>()];
            }
        }
    }
}
