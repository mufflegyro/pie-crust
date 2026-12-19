//! AppKit facts the app needs at startup that GPUI does not expose.

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};

/// macOS's Reduce Motion setting (System Settings → Accessibility →
/// Display). Read once at startup and handed to `gpui_kit::motion`; the
/// settings screen's override then wins while it is set.
pub fn system_reduce_motion() -> bool {
    // SAFETY: GPUI runs on AppKit, so NSWorkspace exists; sharedWorkspace
    // returns an autoreleased singleton that is messaged immediately and
    // never stored — the same pattern as `dock.rs`.
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return false;
        }
        let reduce: bool = msg_send![workspace, accessibilityDisplayShouldReduceMotion];
        reduce
    }
}

/// Hides or restores the traffic-light buttons on every window.
///
/// With a transparent titlebar, macOS renders the inactive buttons pale —
/// near-white glass over this app's light chrome — instead of the solid
/// grey a native window shows. The buttons are server-rendered glass on
/// modern macOS: verified on macOS 26 that disabling them, tinting their
/// bezel, or giving them images leaves the composited appearance
/// untouched. Hiding them (`alphaValue` 0 — the standard way apps hide
/// traffic lights) works, and the caller paints grey discs in their place
/// while inactive. GPUI has no API for the native window, so this walks
/// `NSApp.windows`; windows without standard buttons (panels, popups)
/// message nil and are skipped. The trade: a click where an inactive
/// traffic light sits falls through to the content, activating the window
/// (and restoring the buttons) rather than acting — the next click acts.
pub fn set_traffic_lights_visible(visible: bool) {
    let alpha = if visible { 1.0 } else { 0.0 };
    // SAFETY: GPUI runs on AppKit, so NSApplication and its windows exist;
    // every object is messaged immediately and never stored. `windows`
    // returns an autoreleased array, retained for the duration of the loop
    // by the caller's autorelease pool.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        let windows: *mut AnyObject = msg_send![app, windows];
        if windows.is_null() {
            return;
        }
        let count: usize = msg_send![windows, count];
        for index in 0..count {
            let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
            if window.is_null() {
                continue;
            }
            // NSWindowCloseButton, NSWindowMiniaturizeButton, NSWindowZoomButton.
            for kind in 0..3usize {
                let button: *mut AnyObject = msg_send![window, standardWindowButton: kind];
                if button.is_null() {
                    continue;
                }
                let _: () = msg_send![button, setAlphaValue: alpha];
            }
        }
    }
}

/// Opens a clicked link with the system: a URL in the browser, a file path by
/// its own app (a `.dmg` mounts, a folder opens a Finder window). The path
/// must exist — a reported-but-removed file stays quiet instead of surfacing
/// a system error dialog. Returns whether anything was opened.
pub fn open_with_system(target: &str) -> bool {
    if is_disk_image_path(target) {
        return mount_disk_image(target);
    }
    open_via_workspace(target)
}

/// Whether a path names a disk image. `.dmg` is the one the transcript emits
/// (a built package), with sparse images alongside it. URLs are never files.
fn is_disk_image_path(target: &str) -> bool {
    !target.contains("://")
        && std::path::Path::new(target)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "dmg" | "sparseimage" | "sparsebundle"
                )
            })
}

/// Attach a disk image as a fresh volume. `NSWorkspace` silently does
/// nothing when the path it is asked to open is already mounted (the normal
/// case after clicking the same rebuilt DMG twice), while `hdiutil attach`
/// mounts a new copy of the current file. Run off the UI thread so a large or
/// checksummed image does not stall the click; `-autoopen` shows it in Finder.
fn mount_disk_image(target: &str) -> bool {
    if !std::path::Path::new(target).is_file() {
        return false;
    }
    let target = target.to_string();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("/usr/bin/hdiutil")
            .args(["attach", "-autoopen", &target])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
    true
}

fn open_via_workspace(target: &str) -> bool {
    // SAFETY: NSWorkspace and NSURL exist — GPUI runs on AppKit. Both are
    // messaged immediately and never stored.
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return false;
        }
        let ns_string_class = class!(NSString);
        let target_c = match std::ffi::CString::new(target) {
            Ok(string) => string,
            Err(_) => return false,
        };
        let target_string: *mut AnyObject =
            msg_send![ns_string_class, stringWithUTF8String: target_c.as_ptr()];
        if target_string.is_null() {
            return false;
        }
        let url: *mut AnyObject = if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with("file://")
        {
            msg_send![class!(NSURL), URLWithString: target_string]
        } else {
            if !std::path::Path::new(target).exists() {
                return false;
            }
            msg_send![class!(NSURL), fileURLWithPath: target_string]
        };
        if url.is_null() {
            return false;
        }
        let opened: bool = msg_send![workspace, openURL: url];
        opened
    }
}

#[cfg(test)]
mod tests {
    use super::is_disk_image_path;

    #[test]
    fn disk_images_are_recognized_by_extension() {
        assert!(is_disk_image_path("/tmp/pie-crust-0.1.2.dmg"));
        assert!(is_disk_image_path("/tmp/Image.DMG"));
        assert!(is_disk_image_path("dist/app.sparseimage"));
        assert!(!is_disk_image_path("https://example.com/app.dmg"));
        assert!(!is_disk_image_path("/tmp/notes.md"));
        assert!(!is_disk_image_path("/tmp/dmg"));
    }
}
