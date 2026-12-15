//! The project walker's pure half: every directory and file under the
//! project, minus the ignored set, bounded and reported. The browse tree
//! (`src/ui/review.rs`) renders what this returns; `@` file search will
//! share it. No GPUI here — fixtures in tests, temp dirs, never the repo.

use std::path::Path;

/// Past this many entries the walk stops and says so (`cap_hit`), rather
/// than spending the session listing a monorepo.
pub const BROWSE_CAP: usize = 20_000;
/// Recursion depth bound, belt-and-braces behind the entry cap.
const MAX_DEPTH: usize = 24;
/// Directory names never shown and never walked, at any level: VCS data,
/// build output and dependency trees would spend the whole cap to say
/// nothing. `.DS_Store` files are skipped by name in the walk itself.
const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "DerivedData",
    ".next",
    ".cache",
    "__pycache__",
    "coverage",
];

/// One walk's whole result: project-relative paths (`/`-joined), in walk
/// order. The tree builder sorts; this stays a faithful listing. `skipped`
/// counts what the listing had to leave out for reasons other than the
/// cap: directories that refused to open, and entries whose names are not
/// UTF-8 (this listing speaks strings, so a lossy name could never be
/// resolved back to the file it came from).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowseWalk {
    pub dirs: Vec<String>,
    pub files: Vec<String>,
    pub cap_hit: bool,
    pub skipped: usize,
}

impl BrowseWalk {
    fn total(&self) -> usize {
        self.dirs.len() + self.files.len()
    }
}

/// Walk `root` (the open project) with the production cap.
pub fn walk_project(root: &Path) -> BrowseWalk {
    walk_with_cap(root, BROWSE_CAP)
}

fn walk_with_cap(root: &Path, cap: usize) -> BrowseWalk {
    let mut walk = BrowseWalk::default();
    walk_dir(root, "", 0, cap, &mut walk);
    walk
}

fn walk_dir(dir: &Path, prefix: &str, depth: usize, cap: usize, walk: &mut BrowseWalk) {
    if walk.cap_hit || depth > MAX_DEPTH {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        walk.skipped += 1;
        return;
    };
    let mut entries: Vec<_> = read
        .filter_map(|entry| match entry {
            Ok(entry) => Some(entry),
            Err(_) => {
                walk.skipped += 1;
                None
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());
    for entry in entries {
        if walk.total() >= cap {
            walk.cap_hit = true;
            return;
        }
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str().map(str::to_owned) else {
            walk.skipped += 1;
            continue;
        };
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(file_type) = entry.file_type() else {
            walk.skipped += 1;
            continue;
        };
        if file_type.is_dir() {
            if IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            walk.dirs.push(relative.clone());
            walk_dir(&entry.path(), &relative, depth + 1, cap, walk);
        } else if name != ".DS_Store" {
            // Files, and symlinks (never recursed, whatever they point at:
            // a `link -> .` fixture must list once, not hang). A symlinked
            // directory surfaces here as a file row; previewing it reads
            // through the link as an ordinary file open would.
            walk.files.push(relative);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "pie-crust-files-test-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Fixture(dir)
        }

        fn write(&self, relative: &str) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x\n").unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ignored_directories_are_neither_listed_nor_walked() {
        let fixture = Fixture::new("ignored");
        fixture.write("src/main.rs");
        fixture.write("src/ui/view.rs");
        fixture.write("target/debug/build.rs");
        fixture.write("node_modules/pkg/index.js");
        fixture.write(".git/config");
        fixture.write("dist/app.dmg");
        fixture.write(".next/cache.js");
        fixture.write("__pycache__/mod.pyc");
        fixture.write("coverage/report.html");
        fixture.write(".github/workflows/ci.yml");
        fixture.write(".env.example");
        fixture.write(".DS_Store");

        let walk = walk_project(&fixture.0);
        assert!(walk.files.contains(&"src/main.rs".to_string()));
        assert!(walk.files.contains(&"src/ui/view.rs".to_string()));
        assert!(walk.files.contains(&".github/workflows/ci.yml".to_string()));
        assert!(
            walk.files.contains(&".env.example".to_string()),
            "dotfiles list"
        );
        assert!(!walk.files.iter().any(|f| f.starts_with("target/")));
        assert!(!walk.files.iter().any(|f| f.starts_with("node_modules/")));
        assert!(!walk.files.iter().any(|f| f.starts_with("dist/")));
        assert!(!walk.files.iter().any(|f| f.starts_with(".git/")));
        assert!(!walk.files.contains(&".DS_Store".to_string()));
        assert!(walk.dirs.contains(&"src".to_string()));
        assert!(!walk.dirs.contains(&"target".to_string()));
        assert!(!walk.cap_hit);
        assert_eq!(walk.skipped, 0, "nothing was left out of this listing");
    }

    #[test]
    fn a_symlink_loop_lists_once_and_never_recurses() {
        let fixture = Fixture::new("symlink");
        fixture.write("real/file.rs");
        std::os::unix::fs::symlink(fixture.0.join("real"), fixture.0.join("link")).unwrap();
        std::os::unix::fs::symlink(&fixture.0, fixture.0.join("loop")).unwrap();

        let walk = walk_project(&fixture.0);
        assert!(walk.files.contains(&"real/file.rs".to_string()));
        assert!(
            walk.files.contains(&"link".to_string()),
            "the link itself lists"
        );
        assert!(
            !walk.files.iter().any(|f| f.starts_with("link/")),
            "never walked through the link"
        );
        assert!(!walk.files.iter().any(|f| f.starts_with("loop/")));
    }

    #[test]
    fn hitting_the_cap_stops_and_reports() {
        let fixture = Fixture::new("cap");
        for i in 0..6 {
            fixture.write(&format!("f{i}.txt"));
        }
        let walk = walk_with_cap(&fixture.0, 3);
        assert_eq!(walk.files.len() + walk.dirs.len(), 3);
        assert!(walk.cap_hit, "the cut is reported, never silent");
    }

    // APFS/HFS+ refuse to create non-UTF-8 names (EILSEQ), so this runs only
    // where the filesystem can hold one; the skip stays defensive either way.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_name_is_counted_and_never_listed() {
        use std::os::unix::ffi::OsStringExt;
        let fixture = Fixture::new("nonutf8");
        fixture.write("ok.txt");
        let odd = fixture.0.join(std::ffi::OsString::from_vec(vec![
            b'f', 0xff, b'.', b't', b'x', b't',
        ]));
        std::fs::write(&odd, "x\n").unwrap();

        let walk = walk_project(&fixture.0);
        assert!(walk.files.contains(&"ok.txt".to_string()));
        assert_eq!(walk.files.len(), 1, "the invalid name is not listed");
        assert_eq!(walk.skipped, 1, "and the omission is reported");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_is_counted_not_silently_empty() {
        use std::os::unix::fs::PermissionsExt;
        // Root reads anything; the check is only meaningful as a user.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let fixture = Fixture::new("unreadable");
        fixture.write("open/a.txt");
        fixture.write("closed/b.txt");
        let closed = fixture.0.join("closed");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();

        let walk = walk_project(&fixture.0);
        // Restore before asserting so Drop can clean the fixture up.
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(walk.files.contains(&"open/a.txt".to_string()));
        assert!(walk.dirs.contains(&"closed".to_string()));
        assert!(!walk.files.iter().any(|f| f.starts_with("closed/")));
        assert_eq!(walk.skipped, 1, "the refused directory is reported");
    }
}
