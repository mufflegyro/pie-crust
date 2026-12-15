//! Locating the installed `pi` and reading pi's saved project-trust decisions.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// The settings screen's `pi` override (the PI_EXECUTABLE equivalent).
/// Checked after the env var, which is explicit for this whole process.
static PI_OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

pub fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// pi's agent directory: `PI_CODING_AGENT_DIR` when absolute, else `~/.pi/agent`.
pub fn agent_directory() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home_directory().join(".pi/agent"))
}

/// pi's session directory: `PI_CODING_AGENT_SESSION_DIR` when absolute, else
/// `<agent>/sessions`. Read-only.
pub fn sessions_directory() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_SESSION_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| agent_directory().join("sessions"))
}

pub fn project_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Loads pi once in the background so the first real RPC spawn after launch
/// does not pay the cold Node/module load. `--no-session` writes nothing; the
/// process exits when stdin closes.
pub fn prewarm() {
    std::thread::spawn(|| {
        let Some(executable) = find_pi() else {
            return;
        };
        let mut command = Command::new(executable);
        command
            .args(["--mode", "rpc", "--no-session", "--no-approve"])
            .current_dir(home_directory())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        inherit_login_path(&mut command);
        let Ok(mut child) = command.spawn() else {
            return;
        };
        std::thread::sleep(Duration::from_millis(1500));
        drop(child.stdin.take());
        // Wait for the exit that EOF should cause, but never park this
        // thread on it: a pi that ignores EOF gets killed instead.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => return,
            }
        }
    });
}

/// `PI_EXECUTABLE` first, then the settings screen's override, then PATH and
/// the user's login shell.
///
/// An app launched from Finder does not inherit rc-file PATH entries, so the
/// shell lookup is what usually finds a Homebrew or version-manager install.
/// The expensive lookup is cached after the first run (which `prewarm`
/// performs on a background thread at startup): the shell fallback can take
/// up to five seconds, and session starts run on the UI thread. The env var
/// and the override are read fresh each call — both are cheap `is_file`
/// checks, and neither needs invalidation when the settings screen changes
/// them.
pub fn find_pi() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PI_EXECUTABLE") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(override_path) = PI_OVERRIDE.read()
        && let Some(path) = override_path.as_ref()
        && path.is_file()
    {
        return Some(path.clone());
    }
    static LOOKUP: OnceLock<Option<PathBuf>> = OnceLock::new();
    LOOKUP.get_or_init(|| find_executable("pi")).clone()
}

/// Sets (or clears) the settings screen's `pi` override.
pub fn set_pi_override(path: Option<PathBuf>) {
    if let Ok(mut slot) = PI_OVERRIDE.write() {
        *slot = path;
    }
}

/// The first line of `<executable> --version`, or `None` when it does not
/// answer within a few seconds. The settings screen asks for this while the
/// user waits, so it is bounded like every other lookup here.
pub fn version_of(executable: &Path) -> Option<String> {
    let mut command = Command::new(executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // `pi` and `cmd` are node scripts: a GUI launch's minimal PATH has no
    // node, so the probe would exit 127 and read as "not found".
    inherit_login_path(&mut command);
    let output = run_with_timeout(&mut command, Duration::from_secs(3))?;
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Command Code's CLI. `CMD_EXECUTABLE` first, for a non-PATH install.
/// Cached like [`find_pi`] for the same reason.
pub fn find_command_code() -> Option<PathBuf> {
    static CMD: OnceLock<Option<PathBuf>> = OnceLock::new();
    CMD.get_or_init(|| {
        if let Some(explicit) = std::env::var_os("CMD_EXECUTABLE") {
            let path = PathBuf::from(explicit);
            if path.is_file() {
                return Some(path);
            }
        }
        find_executable("cmd")
    })
    .clone()
}

fn find_executable(name: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|candidate| candidate.is_file())
    {
        return Some(found);
    }

    // Only ask a shell for a plain command name; never let an env value
    // become part of the shell line.
    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
    {
        return None;
    }
    let shell = std::env::var_os("SHELL")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/bin/zsh"));
    let mut command = Command::new(shell);
    command
        .args(["-ilc", &format!("command -v {name}")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    run_with_timeout(&mut command, SHELL_TIMEOUT)?
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with('/'))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

fn run_with_timeout(command: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .ok()
                    .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
            }
            Ok(None) => {}
            Err(_) => return None,
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            // Reap the killed child; a kill without a wait leaves a zombie.
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The PATH a login shell reports, cached once.
///
/// A GUI launch inherits `/usr/bin:/bin:/usr/sbin:/sbin`. `pi` and `cmd` are
/// `#!/usr/bin/env node` scripts, so a child spawned with that PATH exits with
/// "env: node: No such file or directory" even though the app located them
/// through the login shell.
pub fn login_path() -> Option<&'static str> {
    static LOGIN_PATH: OnceLock<Option<String>> = OnceLock::new();
    LOGIN_PATH
        .get_or_init(|| {
            let shell = std::env::var_os("SHELL")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/bin/zsh"));
            if !shell.is_file() {
                return None;
            }
            let mut command = Command::new(&shell);
            command
                .args(["-ilc", "printf '\n%s\n' \"$PATH\""])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let output = run_with_timeout(&mut command, SHELL_TIMEOUT)?;
            output
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| line.contains('/') && line.contains(':'))
                .map(str::to_string)
        })
        .as_deref()
}

/// Prefixes a child's PATH with the login shell's, so the interpreters those
/// node scripts need are found from a GUI launch too.
pub fn inherit_login_path(command: &mut Command) {
    let Some(login) = login_path() else {
        return;
    };
    if login.is_empty() {
        return;
    }
    let current = std::env::var("PATH").unwrap_or_default();
    command.env("PATH", merged_path(current.as_str(), login));
}

/// The PATH a child gets: the current one, plus the login shell's entries
/// unless they are already covered. Entry-to-entry comparison — `login` is a
/// whole PATH string, so comparing it to a single entry can never match.
fn merged_path(current: &str, login: &str) -> String {
    if current.is_empty() {
        return login.to_string();
    }
    // Append only the entries that are missing, so a partially covered
    // login PATH cannot duplicate what is already there.
    let missing: Vec<&str> = login
        .split(':')
        .filter(|entry| !entry.is_empty() && !current.split(':').any(|value| value == *entry))
        .collect();
    if missing.is_empty() {
        current.to_string()
    } else {
        format!("{current}:{}", missing.join(":"))
    }
}

/// pi's saved decision for `project` or its nearest ancestor, from
/// `trust.json` in the agent directory. `None` means no decision was saved.
pub fn trust_decision(project: &Path) -> Option<bool> {
    trust_decision_in(&agent_directory().join("trust.json"), project)
}

fn trust_decision_in(trust_file: &Path, project: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(trust_file).ok()?;
    let entries = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let entries = entries.as_object()?;

    let mut current = canonical(project);
    loop {
        for (key, value) in entries {
            let Some(decision) = value.as_bool() else {
                continue;
            };
            if canonical(Path::new(key)) == current {
                return Some(decision);
            }
        }
        current = current.parent()?.to_path_buf();
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_name_is_the_folder_name() {
        assert_eq!(project_name(Path::new("/tmp/example")), "example");
    }

    #[test]
    fn the_settings_override_decides_where_pi_is_found() {
        let root = std::env::temp_dir().join(format!(
            "pie-crust-override-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&root).expect("create fixture");
        let fake = root.join("pi");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").expect("write the fake pi");

        set_pi_override(Some(fake.clone()));
        if std::env::var_os("PI_EXECUTABLE").is_none() {
            // An explicit PI_EXECUTABLE would win over the override.
            assert_eq!(find_pi(), Some(fake.clone()));
        }
        set_pi_override(None);
        // Cleared, the normal lookup decides — and never the fake.
        assert_ne!(find_pi(), Some(fake));

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn version_probe_reads_the_first_line_or_nothing() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!(
            "pie-crust-version-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&root).expect("create fixture");

        let answering = root.join("pi");
        std::fs::write(&answering, "#!/bin/sh\necho 'pi 9.9.9'\n").expect("write fake");
        std::fs::set_permissions(&answering, std::fs::Permissions::from_mode(0o755))
            .expect("make executable");
        assert_eq!(version_of(&answering).as_deref(), Some("pi 9.9.9"));

        // A file that cannot run answers nothing rather than hanging.
        let silent = root.join("plain");
        std::fs::write(&silent, "not a program").expect("write");
        assert_eq!(version_of(&silent), None);
        assert_eq!(version_of(&root.join("missing")), None);

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn a_child_path_gains_the_login_entries_it_is_missing() {
        assert_eq!(
            merged_path("/usr/bin:/bin", "/opt/homebrew/bin:/usr/bin"),
            // Only the missing entry is appended; /usr/bin is already there.
            "/usr/bin:/bin:/opt/homebrew/bin"
        );
        // Already covered: entry to entry, no duplicate copy appended.
        assert_eq!(
            merged_path(
                "/usr/bin:/bin:/opt/homebrew/bin",
                "/opt/homebrew/bin:/usr/bin"
            ),
            "/usr/bin:/bin:/opt/homebrew/bin"
        );
        // A GUI launch starts with no usable PATH at all.
        assert_eq!(merged_path("", "/opt/homebrew/bin"), "/opt/homebrew/bin");
        // A partial match still appends the rest of the login PATH.
        assert_eq!(
            merged_path(
                "/usr/bin:/bin:/opt/homebrew/bin",
                "/opt/homebrew/bin:/usr/local/bin"
            ),
            "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"
        );
    }

    #[test]
    fn the_nearest_saved_trust_decision_wins() {
        let root = std::env::temp_dir().join(format!(
            "pie-crust-trust-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(root.join("parent/project")).expect("create the fixture project");
        let root = std::fs::canonicalize(&root).expect("canonical fixture root");
        let project = root.join("parent/project");
        let trust_file = root.join("trust.json");

        let mut entries = serde_json::Map::new();
        entries.insert(
            root.join("parent").display().to_string(),
            serde_json::Value::Bool(true),
        );
        entries.insert(
            project.display().to_string(),
            serde_json::Value::Bool(false),
        );
        std::fs::write(&trust_file, serde_json::Value::Object(entries).to_string())
            .expect("write the fixture trust file");

        // The exact folder is checked before the ancestor.
        assert_eq!(trust_decision_in(&trust_file, &project), Some(false));
        // A sibling under the parent falls back to the parent's decision.
        assert_eq!(
            trust_decision_in(&trust_file, &project.with_file_name("sibling")),
            Some(true)
        );
        // An unrelated path has no decision.
        assert_eq!(trust_decision_in(&trust_file, &std::env::temp_dir()), None);

        std::fs::remove_dir_all(&root).expect("remove the fixture folder");
    }
}
