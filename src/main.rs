//! Pie Crust — a macOS desktop client for the pi and Command Code coding
//! agents.
//!
//! The runtime owns the conversation, models and sessions. This app launches
//! `pi --mode rpc` (or `cmd -p`) in a folder, draws what comes back, and sends
//! prompts.

use gpui::{
    App, Application, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, actions,
    point, prelude::*, px, size,
};
use gpui_kit::{assets, text_input};

mod app;
mod appkit;
mod command_code;
mod discovery;
mod dock;
mod export;
mod files;
mod git;
mod history;
mod packages;
mod palette;
mod protocol;
mod rpc;
mod sessions;
mod storage;
mod transcript;
mod triggers;
mod ui;

use ui::AppView;

actions!(
    app,
    [
        Quit,
        OpenFolder,
        NewChat,
        CloseActiveTab,
        FocusComposer,
        Stop,
        Submit,
        ClosePicker,
        OpenPalette,
        ShowSettings,
        ShowModels,
        Steer,
        Interrupt,
        CopySelection,
        ToggleReview
    ]
);

fn main() {
    let app = Application::new().with_assets(assets::Assets);
    // macOS: closing the window with the traffic light leaves the process in
    // the dock, and AppKit asks the app to handle a click on its icon when no
    // window is visible. GPUI forwards that as `on_reopen`, and does nothing
    // unless a handler is registered — without this, the icon click is a no-op
    // and the only way back in is quitting and relaunching.
    app.on_reopen(|cx| {
        // The badge counts turns finished while the app was away; the view that
        // swept it is gone with the closed window, so coming back clears it.
        dock::set_badge(0);
        open_main_window(cx);
    });
    app.run(|cx: &mut App| {
        text_input::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-o", OpenFolder, None),
            KeyBinding::new("cmd-n", NewChat, None),
            // ⌘T is the browser's new-tab chord; here a tab is a chat,
            // so it shares ⌘N's action.
            KeyBinding::new("cmd-t", NewChat, None),
            // ⌘W closes the current tab (the strip ×'s keyboard twin).
            // Bound here it is handled before AppKit's Close Window
            // key equivalent, so it never closes the window.
            KeyBinding::new("cmd-w", CloseActiveTab, None),
            KeyBinding::new("cmd-l", FocusComposer, None),
            KeyBinding::new("cmd-.", Stop, None),
            KeyBinding::new("cmd-shift-p", OpenPalette, None),
            // ⌘, is the platform's settings shortcut.
            KeyBinding::new("cmd-comma", ShowSettings, None),
            KeyBinding::new("cmd-shift-m", ShowModels, None),
            // ⇧⌘R toggles the review pane beside the conversation.
            KeyBinding::new("cmd-shift-r", ToggleReview, None),
            KeyBinding::new("cmd-c", CopySelection, None),
            KeyBinding::new("enter", Submit, Some(text_input::KEY_CONTEXT)),
            KeyBinding::new("cmd-enter", Steer, Some(text_input::KEY_CONTEXT)),
            // The interrupt half of the Send key pair: ⌘Return steers in
            // Return mode, so this is its alias there and the only steer
            // chord in Command-Return mode, where ⌘Return sends.
            KeyBinding::new("alt-cmd-enter", Interrupt, Some(text_input::KEY_CONTEXT)),
            // Bound at the window level, not just in a text field: an
            // overlay opened from a button or the transcript must be
            // closable with Escape regardless of what holds focus.
            KeyBinding::new("escape", ClosePicker, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());

        // The harness overrides apply before prewarm, so the warmed child
        // is the same wrapped/unwrapped pi a chat will spawn.
        let settings = storage::load();
        discovery::set_pi_override(
            settings
                .pi_executable
                .as_ref()
                .map(std::path::PathBuf::from),
        );
        discovery::set_nono_profile(settings.nono_profile.clone());
        discovery::prewarm();

        // Reduce motion: the system's answer first, then the app's own
        // override from settings — the gate every animation consults.
        gpui_kit::motion::note_system_reduce(appkit::system_reduce_motion());
        gpui_kit::motion::set_override(settings.reduce_motion);
        open_main_window(cx);
    });
}

/// Opens the app's window from the settings on disk, clamped to the display.
///
/// Both entry points share it: launch, and a dock-icon click on a running app
/// whose window was closed. Settings are re-read so the reopened window uses
/// the frame and options as they stand now, not as they were at launch.
fn open_main_window(cx: &mut App) {
    let settings = storage::load();
    let mut bounds = settings
        .window
        .as_ref()
        .map(|frame| {
            Bounds::new(
                point(px(frame.x), px(frame.y)),
                size(px(frame.width.max(900.)), px(frame.height.max(600.))),
            )
        })
        .unwrap_or_else(|| Bounds::centered(None, size(px(1200.), px(820.)), cx));
    // A saved frame can be larger than the display (e.g. after it was resized
    // on a bigger screen). Keep the whole window reachable.
    if let Some(display) = cx.primary_display() {
        bounds = clamped_window(bounds, display.bounds());
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(900.), px(600.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Pie Crust".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.), px(11.))),
        }),
        app_id: Some("pie-crust".into()),
        ..Default::default()
    };
    if let Err(error) = cx.open_window(options, move |window, cx| {
        cx.new(|cx| AppView::new(settings, window, cx))
    }) {
        eprintln!("pie-crust: could not open a window: {error:#}");
        cx.quit();
    }
}

/// Keeps a restored window frame within the display, so a frame saved on a
/// larger screen cannot open partly off-screen.
fn clamped_window(
    bounds: Bounds<gpui::Pixels>,
    screen: Bounds<gpui::Pixels>,
) -> Bounds<gpui::Pixels> {
    let width = bounds.size.width.min(screen.size.width);
    let height = bounds.size.height.min(screen.size.height);
    let max_x = (screen.origin.x + screen.size.width - width).max(screen.origin.x);
    let max_y = (screen.origin.y + screen.size.height - height).max(screen.origin.y);
    let x = bounds.origin.x.clamp(screen.origin.x, max_x);
    let y = bounds.origin.y.clamp(screen.origin.y, max_y);
    Bounds::new(point(x, y), size(width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_window_larger_than_the_screen_is_clamped() {
        let screen = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        let saved = Bounds::new(point(px(660.), px(130.)), size(px(1261.), px(1230.)));
        let clamped = clamped_window(saved, screen);
        assert_eq!(clamped.size, size(px(1261.), px(900.)));
        assert_eq!(clamped.origin, point(px(179.), px(0.)));
    }
}
