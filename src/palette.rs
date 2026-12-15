//! The command palette: the actions it can run and the sessions and projects
//! it can jump to.
//!
//! This module is deliberately free of GPUI. It builds the list from app state
//! and narrows it with the same fuzzy matcher as the model picker, so the
//! ranking is testable without a window.

use std::time::SystemTime;

use crate::app::AppState;
use crate::sessions::{Backend, relative_time};
pub use gpui_kit::palette::filter;
pub use gpui_kit::palette::{Item, Section};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    NewChat,
    OpenFolder,
    RefreshSessions,
    RenameSession,
    TogglePin,
    Compact,
    CompactWithInstructions,
    CopyLastResponse,
    RevealProject,
    RevealSession,
    ExportSession,
    ToggleSidebar,
    ToggleCommandCodeAdapter,
    ShowProject,
    ToggleReview,
    Settings,
    Quit,
}

impl Command {
    /// Every command, in the order the palette shows them.
    pub const ALL: [Command; 17] = [
        Command::NewChat,
        Command::OpenFolder,
        Command::RefreshSessions,
        Command::RenameSession,
        Command::TogglePin,
        Command::Compact,
        Command::CompactWithInstructions,
        Command::CopyLastResponse,
        Command::RevealProject,
        Command::RevealSession,
        Command::ExportSession,
        Command::ToggleSidebar,
        Command::ToggleCommandCodeAdapter,
        Command::ShowProject,
        Command::ToggleReview,
        Command::Settings,
        Command::Quit,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Command::NewChat => "new-chat",
            Command::OpenFolder => "open-folder",
            Command::RefreshSessions => "refresh-sessions",
            Command::RenameSession => "rename-session",
            Command::TogglePin => "toggle-pin",
            Command::Compact => "compact",
            Command::CompactWithInstructions => "compact-with-instructions",
            Command::CopyLastResponse => "copy-last-response",
            Command::RevealProject => "reveal-project",
            Command::RevealSession => "reveal-session",
            Command::ExportSession => "export-session",
            Command::ToggleSidebar => "toggle-sidebar",
            Command::ToggleCommandCodeAdapter => "command-code-adapter",
            Command::ShowProject => "show-project",
            Command::ToggleReview => "toggle-review",
            Command::Settings => "settings",
            Command::Quit => "quit",
        }
    }

    pub fn from_id(id: &str) -> Option<Command> {
        Command::ALL.into_iter().find(|command| command.id() == id)
    }

    pub fn title(self) -> &'static str {
        match self {
            Command::NewChat => "New chat",
            Command::OpenFolder => "Open folder...",
            Command::RefreshSessions => "Refresh sessions",
            Command::RenameSession => "Rename session...",
            Command::TogglePin => "Pin session",
            Command::Compact => "Compact context",
            Command::CompactWithInstructions => "Compact with instructions...",
            Command::CopyLastResponse => "Copy last response",
            Command::RevealProject => "Reveal project in Finder",
            Command::RevealSession => "Reveal session file in Finder",
            Command::ExportSession => "Export session…",
            Command::ToggleSidebar => "Toggle sidebar",
            Command::ToggleCommandCodeAdapter => "Command Code adapter",
            Command::ShowProject => "Show project",
            Command::ToggleReview => "Toggle review",
            Command::Settings => "Settings…",
            Command::Quit => "Quit",
        }
    }

    /// Words that are not in the title but should still find the command.
    pub fn keywords(self) -> &'static str {
        match self {
            Command::NewChat => "new session start fresh",
            Command::OpenFolder => "project add folder open",
            Command::RefreshSessions => "reload rescan sidebar",
            Command::RenameSession => "name title chat",
            Command::TogglePin => "pin bookmark unpin",
            Command::Compact => "summarize summary shrink context",
            Command::CompactWithInstructions => "summarize summary shrink context detail",
            Command::CopyLastResponse => "copy clipboard answer",
            Command::RevealProject => "finder folder reveal project",
            Command::RevealSession => "finder file reveal session",
            Command::ExportSession => "export markdown save write file downloads",
            Command::ToggleSidebar => "sidebar hide show layout",
            Command::ToggleCommandCodeAdapter => "command code cmd harness runtime provider",
            Command::ShowProject => "show unhide restore bring back project folder sidebar",
            Command::ToggleReview => "review diff changes uncommitted git pane inspector",
            Command::Settings => "settings preferences config appearance theme dark light mode",
            Command::Quit => "quit exit close app",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Command::NewChat => "add-01",
            Command::OpenFolder => "folder-02",
            Command::RefreshSessions => "refresh",
            Command::RenameSession => "edit-02",
            Command::TogglePin => "bookmark-01",
            Command::Compact | Command::CompactWithInstructions => "shrink",
            Command::CopyLastResponse => "copy-01",
            Command::RevealProject | Command::RevealSession => "folder-open",
            Command::ExportSession => "arrow-up-right-01",
            Command::ToggleSidebar => "layout-align-left",
            Command::ToggleCommandCodeAdapter => "terminal",
            Command::ShowProject => "folder-open",
            Command::ToggleReview => "layers",
            Command::Settings => "settings-02",
            Command::Quit => "arrow-up-right-01",
        }
    }

    /// Whether the command can act right now. Hidden otherwise, so Return
    /// never lands on a dead action.
    pub fn enabled(self, state: &AppState) -> bool {
        let live = state.has_live_session();
        match self {
            Command::NewChat
            | Command::OpenFolder
            | Command::RefreshSessions
            | Command::ToggleSidebar
            | Command::ToggleCommandCodeAdapter
            | Command::Settings
            | Command::Quit => true,
            Command::ToggleReview => state.current_project.is_some(),
            Command::RenameSession | Command::Compact | Command::CompactWithInstructions => {
                live && state.backend == Backend::Pi
            }
            Command::ShowProject => {
                state.current_project.is_some() && state.current_project_hidden()
            }
            Command::TogglePin | Command::RevealSession | Command::ExportSession => {
                state.session_file.is_some()
            }
            Command::CopyLastResponse => state.last_assistant_text().is_some(),
            Command::RevealProject => state.current_project.is_some(),
        }
    }
}

/// Everything the palette can offer, best categories first: commands, then
/// sessions (pinned first, newest next), then projects. The id is what the
/// view hands back when an item is run.
pub fn items(state: &AppState, now: SystemTime) -> Vec<Item> {
    let mut items = Vec::new();

    for command in Command::ALL {
        if !command.enabled(state) {
            continue;
        }
        let title = match command {
            Command::TogglePin => match state.session_file.as_deref() {
                Some(file) if state.is_pinned(file) => "Unpin session",
                _ => "Pin session",
            },
            Command::ToggleCommandCodeAdapter => {
                if state.command_code_enabled() {
                    "Disable Command Code adapter"
                } else {
                    "Enable Command Code adapter"
                }
            }
            _ => command.title(),
        };
        items.push(Item {
            id: format!("cmd:{}", command.id()),
            title: title.to_string(),
            detail: String::new(),
            icon: command.icon(),
            section: Section::Commands,
            keywords: command.keywords().to_string(),
        });
    }

    let mut sessions: Vec<(
        &crate::sessions::ProjectGroup,
        &crate::sessions::SessionMeta,
    )> = state
        .groups
        .iter()
        .flat_map(|group| group.sessions.iter().map(move |session| (group, session)))
        .collect();
    sessions.sort_by_key(|(_, session)| {
        (
            !state.is_pinned(&session.file),
            std::cmp::Reverse(session.updated),
        )
    });
    for (group, session) in sessions {
        items.push(Item {
            id: format!("session:{}", session.file.display()),
            title: session.title(),
            detail: format!("{} · {}", group.name, relative_time(session.updated, now)),
            icon: if state.is_pinned(&session.file) {
                "bookmark-01"
            } else {
                "message-01"
            },
            section: Section::Sessions,
            keywords: format!("{} {}", group.name, session.id),
        });
    }

    for group in &state.groups {
        items.push(Item {
            id: format!("project:{}", group.path.display()),
            title: group.name.clone(),
            detail: group.path.display().to_string(),
            icon: "folder-02",
            section: Section::Projects,
            keywords: group.path.display().to_string(),
        });
    }

    items
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::app::AppState;
    use crate::storage::Settings;

    fn state() -> AppState {
        AppState::new(Settings::default(), PathBuf::from("/tmp/pi-sessions"))
    }

    #[test]
    fn settings_is_listed_always_enabled_and_finds_itself() {
        let state = state();
        assert!(Command::ALL.contains(&Command::Settings));
        assert_eq!(Command::from_id("settings"), Some(Command::Settings));
        assert!(Command::Settings.enabled(&state));
        assert!(Command::Settings.keywords().contains("appearance"));

        let items = items(&state, SystemTime::now());
        assert!(
            items.iter().any(|item| item.id == "cmd:settings"),
            "Settings… must be one of the palette's commands"
        );
    }

    #[test]
    fn show_project_is_available_only_while_the_open_folder_is_hidden() {
        let mut state = state();
        state.current_project = Some(PathBuf::from("/tmp/some-project"));
        // Not hidden: there is nothing to bring back.
        assert!(!Command::ShowProject.enabled(&state));
        // With no open folder the command cannot act at all.
        state.current_project = None;
        assert!(!Command::ShowProject.enabled(&state));

        state.current_project = Some(PathBuf::from("/tmp/some-project"));
        state.set_project_hidden(Path::new("/tmp/some-project"), true);
        assert!(Command::ShowProject.enabled(&state));
        assert!(state.current_project_hidden());

        state.set_project_hidden(Path::new("/tmp/some-project"), false);
        assert!(!Command::ShowProject.enabled(&state));
        assert!(!state.current_project_hidden());
    }

    #[test]
    fn commands_without_a_session_are_kept_and_the_rest_hidden() {
        let state = state();
        let items = items(&state, SystemTime::now());
        let commands: Vec<&str> = items
            .iter()
            .filter(|item| item.section == Section::Commands)
            .map(|item| item.title.as_str())
            .collect();
        assert!(commands.contains(&"New chat"));
        assert!(commands.contains(&"Open folder..."));
        assert!(!commands.contains(&"Rename session..."), "no live session");
        assert!(!commands.contains(&"Compact context"), "no live session");
        assert!(commands.contains(&"Quit"));
    }

    #[test]
    fn quit_is_found_by_its_name() {
        let state = state();
        let items = items(&state, SystemTime::now());
        let filtered = filter(&items, "quit");
        assert_eq!(
            filtered.first().map(|item| item.title.as_str()),
            Some("Quit")
        );
    }

    #[test]
    fn an_empty_query_keeps_commands_first() {
        let state = state();
        let items = items(&state, SystemTime::now());
        let filtered = filter(&items, "");
        let first = filtered.first().expect("at least one command");
        assert_eq!(first.section, Section::Commands);
    }

    #[test]
    fn a_query_finds_a_command_by_an_alias() {
        let state = state();
        let items = items(&state, SystemTime::now());
        let filtered = filter(&items, "sidebar");
        assert!(
            filtered
                .iter()
                .any(|item| item.title == "Toggle sidebar" && item.section == Section::Commands)
        );
    }

    #[test]
    fn a_title_match_outranks_a_keyword_match() {
        let items = vec![
            Item {
                id: "cmd:open-folder".to_string(),
                title: "Open folder…".to_string(),
                detail: String::new(),
                icon: "folder-02",
                section: Section::Commands,
                keywords: "sidebar layout".to_string(),
            },
            Item {
                id: "cmd:toggle-sidebar".to_string(),
                title: "Toggle sidebar".to_string(),
                detail: String::new(),
                icon: "layout-align-left",
                section: Section::Commands,
                keywords: "layout".to_string(),
            },
        ];
        let filtered = filter(&items, "sidebar");
        assert_eq!(
            filtered.first().map(|item| item.title.as_str()),
            Some("Toggle sidebar")
        );
    }
}
