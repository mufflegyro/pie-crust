//! Syntax highlighting for fenced code blocks.
//!
//! `syntect` parses the grammar and `two-face` supplies the language set and
//! the two themes the palettes draw from. Nothing here loads until a code
//! block is actually highlighted: the syntax set and theme set sit behind
//! `OnceLock`s, so a session with no code pays nothing at startup.
//!
//! A [`CodeHighlight`] lives on each [`crate::markdown::Block::Code`]. It is
//! filled at most once per palette, the first time the block renders after
//! its fence has closed, and keeps the resolved runs for every later frame.
//! The small shared memo in front of the highlighter only exists because a
//! streaming reply re-parses the whole message on its flush cadence and so
//! creates fresh [`crate::markdown::Block`] values with their own empty caches.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::Hsla;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle as SyntaxFontStyle, Style, Theme as SyntectTheme};
use syntect::parsing::SyntaxSet;
use two_face::theme::{EmbeddedThemeName, extra as extra_themes};

use crate::theme::Theme;

/// Blocks larger than these stay plain text: a 2,000-line or 200 KiB paste
/// must never stall a turn in the highlighter.
pub const MAX_HIGHLIGHT_LINES: usize = 2_000;
pub const MAX_HIGHLIGHT_BYTES: usize = 200 * 1024;

/// The shared memo's bound. Each block also caches its own resolved runs;
/// this map only spans a streaming re-parse's fresh block clones. Clearing
/// when full is enough — the common case is one or two code blocks.
const MEMO_CAPACITY: usize = 64;

/// Which palette a highlight resolves for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaletteMode {
    Light,
    Dark,
}

/// One contiguous highlighted span of a code block, ready to become a GPUI
/// text run. Offsets are byte ranges into the block's whole text.
#[derive(Clone, Debug, PartialEq)]
pub struct HighlightRun {
    pub range: Range<usize>,
    pub color: Hsla,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

impl HighlightRun {
    fn from_style(range: Range<usize>, style: Style) -> Self {
        let fg = style.foreground;
        // gpui's `rgba` packs RGBA as 0xRRGGBBAA.
        let color = gpui::rgba(
            ((fg.r as u32) << 24) | ((fg.g as u32) << 16) | ((fg.b as u32) << 8) | fg.a as u32,
        )
        .into();
        Self {
            range,
            color,
            bold: style.font_style.contains(SyntaxFontStyle::BOLD),
            italic: style.font_style.contains(SyntaxFontStyle::ITALIC),
            underline: style.font_style.contains(SyntaxFontStyle::UNDERLINE),
        }
    }

    fn same_look(&self, other: &Self) -> bool {
        self.color == other.color
            && self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
    }
}

/// The palette highlights resolve against, derived from the app's current
/// [`Theme`]. It is a value, not a global: the light palette takes
/// InspiredGitHub's colors, the dark one One Half Dark's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightTheme {
    mode: PaletteMode,
}

impl HighlightTheme {
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            mode: if theme.background.l < 0.5 {
                PaletteMode::Dark
            } else {
                PaletteMode::Light
            },
        }
    }

    pub fn mode(self) -> PaletteMode {
        self.mode
    }

    fn syntect(self) -> &'static SyntectTheme {
        static THEMES: OnceLock<two_face::theme::EmbeddedLazyThemeSet> = OnceLock::new();
        let themes = THEMES.get_or_init(extra_themes);
        match self.mode {
            PaletteMode::Light => themes.get(EmbeddedThemeName::InspiredGithub),
            PaletteMode::Dark => themes.get(EmbeddedThemeName::CatppuccinMocha),
        }
    }
}

/// Per-block highlight cache. Clones share the two slots (one per palette),
/// so cloning a block or re-rendering it never re-runs the highlighter.
#[derive(Clone, Default)]
pub struct CodeHighlight {
    light: Arc<OnceLock<Option<Arc<[HighlightRun]>>>>,
    dark: Arc<OnceLock<Option<Arc<[HighlightRun]>>>>,
}

impl CodeHighlight {
    /// The highlighted runs for this block under `theme`, or `None` when the
    /// block should stay plain (unknown or absent language, over the caps,
    /// or the highlighter failed). The first call per palette fills the slot;
    /// later calls just read it.
    pub fn get(&self, theme: &Theme, lang: &str, text: &str) -> Option<&[HighlightRun]> {
        let mode = HighlightTheme::from_theme(theme).mode();
        let slot = match mode {
            PaletteMode::Light => &self.light,
            PaletteMode::Dark => &self.dark,
        };
        slot.get_or_init(|| highlight_cached(lang, text, mode))
            .as_deref()
    }
}

impl std::fmt::Debug for CodeHighlight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodeHighlight")
    }
}

/// The cache is presentation state, not block identity: two parses of the
/// same fenced code block are the same block whether or not either has been
/// rendered (and highlighted) yet.
impl PartialEq for CodeHighlight {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CodeHighlight {}

/// The lowercase fence token to the syntax extension it resolves through.
/// The alias list is intentional: unknown fences stay plain instead of
/// guessing at a grammar. Full names of the listed languages are accepted
/// too, since models write both `ts` and `typescript`.
fn syntax_token(lang: &str) -> Option<&'static str> {
    match lang {
        "rs" | "rust" => Some("rs"),
        "js" | "javascript" => Some("js"),
        "ts" | "typescript" => Some("ts"),
        "tsx" => Some("tsx"),
        "sh" | "bash" | "zsh" | "shell" => Some("sh"),
        "py" | "python" => Some("py"),
        "toml" => Some("toml"),
        "json" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "diff" | "patch" => Some("diff"),
        "sql" => Some("sql"),
        "md" | "markdown" => Some("md"),
        _ => None,
    }
}

fn syntax_set() -> &'static SyntaxSet {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

/// Whether a block is eligible for highlighting at all: a known language and
/// within the size caps.
fn eligible(lang: &str, text: &str) -> bool {
    if syntax_token(lang).is_none() || text.len() > MAX_HIGHLIGHT_BYTES {
        return false;
    }
    text.lines().take(MAX_HIGHLIGHT_LINES + 1).count() <= MAX_HIGHLIGHT_LINES
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    mode: PaletteMode,
    lang: String,
    text: String,
}

fn highlight_cached(lang: &str, text: &str, mode: PaletteMode) -> Option<Arc<[HighlightRun]>> {
    if !eligible(lang, text) {
        return None;
    }
    let key = CacheKey {
        mode,
        lang: lang.to_string(),
        text: text.to_string(),
    };
    static MEMO: OnceLock<Mutex<HashMap<CacheKey, Arc<[HighlightRun]>>>> = OnceLock::new();
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = memo.lock()
        && let Some(hit) = guard.get(&key)
    {
        return Some(hit.clone());
    }
    let highlighted: Option<Arc<[HighlightRun]>> = highlight(lang, text, mode).map(Arc::from);
    if let Some(runs) = &highlighted
        && let Ok(mut guard) = memo.lock()
    {
        if guard.len() >= MEMO_CAPACITY {
            guard.clear();
        }
        guard.insert(key, runs.clone());
    }
    highlighted
}

/// Highlight `text` as `lang` for `mode`. `None` means draw the block plain.
fn highlight(lang: &str, text: &str, mode: PaletteMode) -> Option<Vec<HighlightRun>> {
    if !eligible(lang, text) {
        return None;
    }
    let token = syntax_token(lang)?;
    let syntaxes = syntax_set();
    let syntax = syntaxes.find_syntax_by_extension(token)?;
    let theme = HighlightTheme { mode }.syntect();
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut runs: Vec<HighlightRun> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let regions = highlighter.highlight_line(line, syntaxes).ok()?;
        for (style, piece) in regions {
            if piece.is_empty() {
                continue;
            }
            let start = offset;
            let end = offset + piece.len();
            offset = end;
            let run = HighlightRun::from_style(start..end, style);
            if let Some(last) = runs.last_mut()
                && last.range.end == run.range.start
                && last.same_look(&run)
            {
                last.range.end = run.range.end;
            } else {
                runs.push(run);
            }
        }
    }
    // The runs must cover the whole block so every byte (including newlines)
    // maps to a text run; a partial result is safer drawn plain.
    (offset == text.len()).then_some(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs_for(lang: &str, text: &str) -> Vec<HighlightRun> {
        highlight(lang, text, PaletteMode::Light).expect("expected highlighted runs")
    }

    /// The foreground color covering the first occurrence of `needle`.
    fn color_of(runs: &[HighlightRun], text: &str, needle: &str) -> Hsla {
        let at = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} in {text:?}"));
        runs.iter()
            .find(|run| run.range.contains(&at))
            .map(|run| run.color)
            .unwrap_or_else(|| panic!("no run covers {needle:?}"))
    }

    #[test]
    fn the_alias_map_resolves_every_documented_fence_token() {
        for token in [
            "rs", "js", "ts", "tsx", "sh", "zsh", "bash", "py", "toml", "json", "yaml", "diff",
            "sql", "md",
        ] {
            let mapped = syntax_token(token)
                .unwrap_or_else(|| panic!("{token} should map to a syntax extension"));
            assert!(
                syntax_set().find_syntax_by_extension(mapped).is_some(),
                "{token} -> {mapped} is not in the syntax set"
            );
            assert!(
                highlight(token, "let x = 1;\n", PaletteMode::Light).is_some(),
                "{token} should highlight"
            );
        }
    }

    #[test]
    fn unknown_and_absent_languages_stay_plain() {
        assert!(highlight("", "plain text", PaletteMode::Light).is_none());
        assert!(highlight("brainfuck", "plain text", PaletteMode::Light).is_none());
        // The same block never highlights, whatever the palette.
        let cache = CodeHighlight::default();
        let light = crate::theme::light();
        let dark = crate::theme::dark();
        assert!(cache.get(&light, "brainfuck", "plain text").is_none());
        assert!(cache.get(&dark, "brainfuck", "plain text").is_none());
        // A known language fills a slot for each palette independently.
        let cache = CodeHighlight::default();
        assert!(cache.get(&light, "rs", "let n = 42;").is_some());
        assert!(cache.get(&dark, "rs", "let n = 42;").is_some());
    }

    #[test]
    fn each_palette_picks_its_own_highlight_theme() {
        let light_theme = crate::theme::light();
        let dark_theme = crate::theme::dark();
        assert_eq!(
            HighlightTheme::from_theme(&light_theme).mode(),
            PaletteMode::Light
        );
        assert_eq!(
            HighlightTheme::from_theme(&dark_theme).mode(),
            PaletteMode::Dark
        );
        let text = "fn main() { let n = 42; }";
        let light = highlight("rs", text, PaletteMode::Light).unwrap();
        let dark = highlight("rs", text, PaletteMode::Dark).unwrap();
        assert_ne!(
            light[0].color, dark[0].color,
            "the two palettes have their own token colours"
        );
    }

    #[test]
    fn oversized_blocks_stay_plain() {
        let many_lines = "let x = 1;\n".repeat(MAX_HIGHLIGHT_LINES + 1);
        assert!(highlight("rs", &many_lines, PaletteMode::Light).is_none());

        let too_big = format!("// {}\n", "x".repeat(MAX_HIGHLIGHT_BYTES));
        assert!(highlight("rs", &too_big, PaletteMode::Light).is_none());

        // Just under the line cap still highlights.
        let at_cap = "let x = 1;\n".repeat(MAX_HIGHLIGHT_LINES);
        assert!(highlight("rs", &at_cap, PaletteMode::Light).is_some());
    }

    #[test]
    #[ignore = "timing probe; run explicitly with --release --ignored --nocapture"]
    fn cold_highlight_cost_probe() {
        let started = std::time::Instant::now();
        let runs = highlight("rs", "fn main() { let n = 42; }\n", PaletteMode::Light).unwrap();
        println!(
            "cold first highlight (syntax + theme load + parse): {:.2} ms, {} runs",
            started.elapsed().as_secs_f64() * 1000.,
            runs.len()
        );
        let started = std::time::Instant::now();
        let _ = highlight("rs", "fn main() { let n = 42; }\n", PaletteMode::Light).unwrap();
        println!(
            "warm highlight: {:.3} ms",
            started.elapsed().as_secs_f64() * 1000.
        );
    }

    #[test]
    fn the_runs_cover_the_whole_block() {
        let text = "fn main() {\n    let n = 42; // note\n}\n";
        let runs = runs_for("rs", text);
        assert_eq!(runs.first().unwrap().range.start, 0);
        assert_eq!(runs.last().unwrap().range.end, text.len());
        for pair in runs.windows(2) {
            assert_eq!(
                pair[0].range.end, pair[1].range.start,
                "runs stay contiguous"
            );
        }
    }

    #[test]
    fn rust_colors_keywords_strings_comments_and_numbers_distinctly() {
        let text = "// note\nfn main() {\n    let s = \"hi\";\n    let n = 42;\n}\n";
        let runs = runs_for("rs", text);
        let colors: Vec<Hsla> = ["note", "fn", "hi", "42"]
            .iter()
            .map(|needle| color_of(&runs, text, needle))
            .collect();
        for i in 0..colors.len() {
            for j in i + 1..colors.len() {
                assert_ne!(colors[i], colors[j], "tokens {i} and {j} share a colour");
            }
        }
    }

    #[test]
    fn the_other_common_languages_color_their_tokens() {
        let cases: [(&str, &str, &[&str]); 4] = [
            (
                "ts",
                "// note\nfunction greet(name: string): number {\n  const s = \"hi\";\n  return 42;\n}\n",
                &["note", "function", "hi", "42"],
            ),
            (
                "bash",
                "# note\nname=\"world\"\necho \"hi $name\"\nif [ \"$name\" = \"world\" ]; then\n  n=$((42 + 1))\n  echo \"$n\"\nfi\n",
                &["note", "if", "hi", "42"],
            ),
            (
                "json",
                "{\"name\": \"pcrust\", \"count\": 42, \"ok\": true, \"x\": null}\n",
                &["pcrust", "42"],
            ),
            (
                "toml",
                "# note\nname = \"pcrust\"\ncount = 42\nenabled = true\n",
                &["note", "name", "\"pcrust\"", "42"],
            ),
        ];
        for (lang, text, needles) in cases {
            let runs = runs_for(lang, text);
            let colors: Vec<Hsla> = needles
                .iter()
                .map(|needle| color_of(&runs, text, needle))
                .collect();
            for i in 0..colors.len() {
                for j in i + 1..colors.len() {
                    assert_ne!(
                        colors[i], colors[j],
                        "{lang}: {:?} and {:?} share a colour",
                        needles[i], needles[j]
                    );
                }
            }
        }
    }
}
