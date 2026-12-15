#!/usr/bin/env python3
"""WCAG 2.1 contrast ratios for the theme's text colors.

Reads the palettes straight out of crates/gpui-kit/src/theme.rs (so the
numbers can never drift from the code), composites any alpha over the
background it sits on, and checks the thresholds the settings issue sets
for the dark theme:

    text            vs background   >= 4.5:1
    text_muted      vs background   >= 4.5:1
    text_placeholder vs background  >= 3.0:1
    user_bubble_text vs user_bubble >= 4.5:1

The light palette is printed as reference only: it is the shipped
PiCode-derived palette and this issue does not change it.

Run:  python3 scripts/contrast.py        (exit 1 on a dark failure)
"""

import re
import sys
from pathlib import Path

THEME_RS = Path(__file__).resolve().parent.parent / "crates/gpui-kit/src/theme.rs"

THRESHOLDS = [
    ("text", "background", 4.5),
    ("text_muted", "background", 4.5),
    ("text_placeholder", "background", 3.0),
    ("user_bubble_text", "user_bubble", 4.5),
]


def linearize(channel: float) -> float:
    # sRGB transfer function (WCAG 2.1).
    return channel / 12.92 if channel <= 0.04045 else ((channel + 0.055) / 1.055) ** 2.4


def luminance(rgb):
    r, g, b = (linearize(c / 255.0) for c in rgb)
    return 0.2126 * r + 0.7152 * g + 0.0722 * b


def over(fg, bg):
    """Composite fg (with alpha) over an opaque bg."""
    r, g, b, a = fg
    return (
        round(a * r + (1 - a) * bg[0]),
        round(a * g + (1 - a) * bg[1]),
        round(a * b + (1 - a) * bg[2]),
    )


def contrast(a, b):
    la, lb = luminance(a), luminance(b)
    hi, lo = max(la, lb), min(la, lb)
    return (hi + 0.05) / (lo + 0.05)


def parse_palette(source: str, name: str) -> dict:
    match = re.search(rf"pub fn {name}\(\) -> Theme \{{(.*?)\n\}}", source, re.S)
    if not match:
        sys.exit(f"could not find pub fn {name}() in {THEME_RS}")
    palette = {}
    for field, kind, digits in re.findall(
        r"(\w+): (rgb|rgba)\(0x([0-9a-fA-F]+)\)", match.group(1)
    ):
        if len(digits) == 6:
            alpha = 1.0
        else:
            alpha = int(digits[6:], 16) / 255.0
        palette[field] = (
            int(digits[0:2], 16),
            int(digits[2:4], 16),
            int(digits[4:6], 16),
            alpha,
        )
    return palette


def main() -> int:
    source = THEME_RS.read_text()
    failed = False
    for theme_name in ("light", "dark"):
        # Only the dark theme is held to the thresholds; light is reference.
        enforce = theme_name == "dark"
        palette = parse_palette(source, theme_name)
        label = "" if enforce else "  (reference)"
        print(f"[{theme_name}]{label}")
        for fg_name, bg_name, minimum in THRESHOLDS:
            bg = palette[bg_name]
            if bg[3] < 1.0:
                sys.exit(f"{theme_name}: background {bg_name} must be opaque")
            fg = over(palette[fg_name], bg[:3])
            ratio = contrast(fg, bg[:3])
            if not enforce:
                verdict = "     "
            else:
                verdict = "PASS" if ratio >= minimum else "FAIL"
                if verdict == "FAIL":
                    failed = True
            print(
                f"  {fg_name:16} on {bg_name:12} {ratio:5.2f}:1 "
                f"(need {minimum}) {verdict}"
            )
        print()
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
