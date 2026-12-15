//! Installing pi packages from the rail pop-up: turning what the user
//! typed into the exact spec `pi install` receives, and running that
//! install. pi is the only writer — this module asks pi to install and
//! reports what it said; it never touches pi's settings itself.

use std::path::Path;
use std::process::{Command, Stdio};

/// Which flavour of source the pop-up is treating the typed text as.
/// A pasted full spec (`npm:…`, `git:…`, a URL) passes through under
/// either kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Npm,
    GitHub,
}

/// The spec `pi install` will receive, or why the typed text is not one.
pub fn normalize(kind: SourceKind, raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("Type a package name or repo first.".to_string());
    }
    if text.starts_with('-') {
        return Err("A source cannot start with `-`.".to_string());
    }
    if text.chars().any(char::is_whitespace) {
        return Err("A source is one word — no spaces.".to_string());
    }
    // A full spec passes through under either kind.
    for prefix in ["npm:", "git:", "https://", "ssh://"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            if rest.is_empty() {
                return Err("That spec is missing its package or repo.".to_string());
            }
            return Ok(text.to_string());
        }
    }
    match kind {
        SourceKind::Npm => normalize_npm_name(text),
        SourceKind::GitHub => normalize_github_repo(text),
    }
}

fn normalize_npm_name(text: &str) -> Result<String, String> {
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    };
    let ok = if let Some(scoped) = text.strip_prefix('@') {
        // `@scope/name`: exactly one slash, both halves valid.
        let mut halves = scoped.split('/');
        matches!((halves.next(), halves.next(), halves.next()), (Some(scope), Some(name), None) if valid(scope) && valid(name))
    } else {
        !text.contains('/') && valid(text)
    };
    if ok {
        Ok(format!("npm:{text}"))
    } else {
        Err("npm package names look like `pi-foo` or `@scope/pi-foo`.".to_string())
    }
}

fn normalize_github_repo(text: &str) -> Result<String, String> {
    let path = text.strip_prefix("github.com/").unwrap_or(text);
    let mut halves = path.split('/');
    let (owner, repo) = match (halves.next(), halves.next(), halves.next()) {
        (Some(owner), Some(repo), None) => (owner, repo),
        _ => {
            return Err("GitHub repos look like `owner/repo` \
                        (or paste a full `git:…` / `https://…` spec)."
                .to_string());
        }
    };
    // `owner/repo.git` names the same repo; strip before the check so a
    // bare `.git` leaves an empty name and is rejected, not sent on.
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && part.chars().any(|c| c.is_ascii_alphanumeric())
    };
    if !valid(owner) || !valid(repo) {
        return Err("GitHub repos look like `owner/repo`.".to_string());
    }
    Ok(format!("git:github.com/{owner}/{repo}"))
}

/// Runs `pi install <spec>` (global, never `-l`) and returns Ok with a
/// short tail of pi's output, or Err with the tail of its complaint.
/// Synchronous — call off the UI thread. The spec goes as one argv
/// element, never through a shell.
pub fn install(executable: &Path, spec: &str) -> Result<String, String> {
    run_package_command(executable, "install", spec)
}

/// Runs `pi remove <spec>` (global, never `-l`): pi drops the package
/// from its settings and deletes its cached source. Synchronous —
/// call off the UI thread.
pub fn remove(executable: &Path, spec: &str) -> Result<String, String> {
    run_package_command(executable, "remove", spec)
}

/// Where pi's package commands run from: pi's agent directory, when it
/// exists. `pi remove` matches a local spec stored relative to the agent
/// directory (`../../some/extension`, exactly as `pi list` prints it)
/// against the process cwd — run from anywhere else and those rows fail
/// with "No matching package found". A missing agent directory means pi
/// has nothing installed to remove, so the inherited cwd is harmless.
fn working_directory() -> Option<std::path::PathBuf> {
    let dir = crate::discovery::agent_directory();
    dir.is_dir().then_some(dir)
}

fn package_command(executable: &Path, verb: &str, spec: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .arg(verb)
        .arg(spec)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = working_directory() {
        command.current_dir(dir);
    }
    crate::discovery::inherit_login_path(&mut command);
    command
}

fn run_package_command(executable: &Path, verb: &str, spec: &str) -> Result<String, String> {
    let output = package_command(executable, verb, spec)
        .output()
        .map_err(|error| format!("could not run pi: {error}"))?;
    let tail = output_tail(&output.stdout, &output.stderr);
    if output.status.success() {
        Ok(tail)
    } else {
        Err(if tail.is_empty() {
            format!("pi {verb} failed ({})", output.status)
        } else {
            tail
        })
    }
}

/// One installed package as `pi list` reports it: the spec pi holds in
/// its settings, and whether pi's resource config currently filters
/// it out (installed, but its extensions/skills are disabled).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPackage {
    pub spec: String,
    pub filtered: bool,
}

/// Runs `pi list` from the home directory (so a project-local section
/// never mixes in) and parses its user packages. Synchronous — call
/// off the UI thread.
pub fn list(executable: &Path) -> Result<Vec<InstalledPackage>, String> {
    let mut command = Command::new(executable);
    command
        .arg("list")
        .current_dir(crate::discovery::home_directory())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::discovery::inherit_login_path(&mut command);
    let output = command
        .output()
        .map_err(|error| format!("could not run pi: {error}"))?;
    if !output.status.success() {
        let tail = output_tail(&output.stdout, &output.stderr);
        return Err(if tail.is_empty() {
            format!("pi list failed ({})", output.status)
        } else {
            tail
        });
    }
    Ok(parse_list_output(&String::from_utf8_lossy(&output.stdout)))
}

/// Parses `pi list` stdout. Specs sit under a section header at a
/// two-space indent; the four-space path line under each is skipped.
/// A trailing `(filtered)` marker is reported, not kept in the spec —
/// the spec is what `pi remove` takes.
fn parse_list_output(text: &str) -> Vec<InstalledPackage> {
    let mut packages = Vec::new();
    for line in text.lines() {
        if !line.starts_with("  ") || line.starts_with("    ") {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (spec, filtered) = match trimmed.strip_suffix(" (filtered)") {
            Some(spec) => (spec, true),
            None => (trimmed, false),
        };
        packages.push(InstalledPackage {
            spec: spec.to_string(),
            filtered,
        });
    }
    packages
}

/// The last lines of pi's output, capped — enough to diagnose, not a
/// transcript. stdout comes first and stderr last (the order a terminal
/// shows them), so what is kept is pi's complaint rather than the
/// progress line that happens to be the last thing on stdout.
fn output_tail(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(stdout).into_owned();
    let err = String::from_utf8_lossy(stderr);
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    let kept: Vec<&str> = lines.iter().rev().take(8).rev().copied().collect();
    let mut tail = kept.join("\n");
    if tail.len() > 600 {
        // Cut on a character boundary: pi and npm echo the spec back, and
        // a pasted spec can be any UTF-8; slicing mid-character panics.
        let mut start = tail.len() - 600;
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        tail = tail[start..].to_string();
    }
    tail
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_names_gain_the_npm_prefix() {
        assert_eq!(normalize(SourceKind::Npm, "pi-foo").unwrap(), "npm:pi-foo");
        assert_eq!(
            normalize(SourceKind::Npm, "@scope/pi-foo").unwrap(),
            "npm:@scope/pi-foo"
        );
        assert_eq!(
            normalize(SourceKind::Npm, "  pi-foo  ").unwrap(),
            "npm:pi-foo"
        );
    }

    #[test]
    fn full_specs_pass_through_under_either_kind() {
        for spec in [
            "npm:@foo/bar",
            "git:github.com/user/repo",
            "git:git@github.com:user/repo",
            "https://github.com/user/repo",
            "ssh://git@github.com/user/repo",
        ] {
            assert_eq!(normalize(SourceKind::Npm, spec).unwrap(), spec);
            assert_eq!(normalize(SourceKind::GitHub, spec).unwrap(), spec);
        }
    }

    #[test]
    fn github_repos_gain_the_git_prefix() {
        assert_eq!(
            normalize(SourceKind::GitHub, "user/repo").unwrap(),
            "git:github.com/user/repo"
        );
        assert_eq!(
            normalize(SourceKind::GitHub, "github.com/user/repo.git").unwrap(),
            "git:github.com/user/repo"
        );
    }

    #[test]
    fn malformed_sources_are_rejected() {
        for (kind, raw) in [
            (SourceKind::Npm, ""),
            (SourceKind::Npm, "   "),
            (SourceKind::Npm, "two words"),
            (SourceKind::Npm, "-l"),
            (SourceKind::Npm, "@scopeonly"),
            (SourceKind::Npm, "a/b/c"),
            (SourceKind::Npm, "npm:"),
            (SourceKind::GitHub, "repoonly"),
            (SourceKind::GitHub, "a/b/c"),
            (SourceKind::GitHub, "user/"),
            (SourceKind::GitHub, "/repo"),
            (SourceKind::GitHub, "user/re po"),
            (SourceKind::GitHub, "user/.git"),
            (SourceKind::GitHub, "user/.."),
            (SourceKind::GitHub, "../repo"),
        ] {
            assert!(normalize(kind, raw).is_err(), "{kind:?} {raw:?}");
        }
    }

    #[test]
    fn list_output_parses_specs_paths_and_filtered_markers() {
        let out = "User packages:\n  npm:pi-foo\n    /home/u/.pi/agent/npm/node_modules/pi-foo\n  npm:pi-off (filtered)\n    /home/u/.pi/agent/npm/node_modules/pi-off\n  git:github.com/user/repo\n    /home/u/.pi/agent/git/github.com/user/repo\n  ../../local/ext\n    /home/u/local/ext\n";
        assert_eq!(
            parse_list_output(out),
            vec![
                InstalledPackage {
                    spec: "npm:pi-foo".to_string(),
                    filtered: false,
                },
                InstalledPackage {
                    spec: "npm:pi-off".to_string(),
                    filtered: true,
                },
                InstalledPackage {
                    spec: "git:github.com/user/repo".to_string(),
                    filtered: false,
                },
                InstalledPackage {
                    spec: "../../local/ext".to_string(),
                    filtered: false,
                },
            ]
        );
        assert!(parse_list_output("User packages:\n").is_empty());
    }

    #[test]
    fn install_passes_the_spec_as_one_argv_element_without_local_flag() {
        use std::io::Write;
        let dir =
            std::env::temp_dir().join(format!("pie-crust-packages-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("pi");
        let mut file = std::fs::File::create(&script).unwrap();
        writeln!(file, "#!/bin/sh").unwrap();
        writeln!(file, "printf '%s\\n' \"$@\"").unwrap();
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = install(&script, "npm:pi-foo; rm -rf /").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        // One spec, one argv slot: the `;` reached the fake pi as data,
        // and no `-l` was passed.
        assert_eq!(out, "install\nnpm:pi-foo; rm -rf /");
    }

    #[test]
    fn remove_passes_the_spec_as_one_argv_element_from_the_agent_directory() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "pie-crust-packages-remove-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("pi");
        let mut file = std::fs::File::create(&script).unwrap();
        writeln!(file, "#!/bin/sh").unwrap();
        writeln!(file, "printf '%s\\n' \"$@\"").unwrap();
        writeln!(file, "pwd -P").unwrap();
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = remove(&script, "npm:pi-foo; rm -rf /").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let mut lines = out.lines();
        // One verb, one spec, no `-l` — the `;` reached pi as data.
        assert_eq!(lines.next(), Some("remove"));
        assert_eq!(lines.next(), Some("npm:pi-foo; rm -rf /"));
        // pi resolves a relative local source against the cwd for this,
        // so removal runs where user settings resolve their paths.
        if let Some(expected) = working_directory() {
            let shown = lines.next().expect("fake pi prints its cwd");
            assert_eq!(
                std::path::Path::new(shown),
                std::fs::canonicalize(expected).unwrap().as_path()
            );
        }
    }

    #[test]
    fn output_tail_keeps_the_error_not_the_progress_line() {
        let stdout = b"Installing npm:pi-nope...\n";
        let stderr = b"npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/pi-nope\nError: npm install pi-nope failed with code 1\n";
        let tail = output_tail(stdout, stderr);
        assert!(tail.starts_with("Installing npm:pi-nope...\n"), "{tail}");
        assert!(tail.ends_with("Error: npm install pi-nope failed with code 1"));
    }

    #[test]
    fn output_tail_cuts_on_a_character_boundary() {
        // 600 bytes in, the cut lands inside a multi-byte character:
        // `\u{e9}\u{5b58}` is 2 + 3 bytes per pair, so byte 411 is the
        // second byte of an `\u{e9}`. Must not panic.
        let stderr = format!("a{}", "\u{e9}\u{5b58}".repeat(202));
        let tail = output_tail(b"", stderr.as_bytes());
        assert!(!tail.is_empty());
        assert!(tail.len() <= 600);
        assert!(stderr.ends_with(&tail));
    }
}
