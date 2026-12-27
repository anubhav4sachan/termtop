//! Terminal-injection guard and ANSI-aware width math.
//!
//! `clean` runs on every untrusted string (process names, SSIDs, hostnames, interface names,
//! battery status, command lines) at the render boundary. Dropping ESC, BEL and every other
//! control character is enough: without them a leftover `[31m` or OSC payload is inert
//! printable text, and an unterminated sequence cannot swallow what follows.

/// Removes C0 controls (including ESC, BEL, tab, newline), DEL and C1 (U+0080-U+009F, which
/// includes the 8-bit string terminator). Everything else, `°`, emoji and non-ASCII text
/// included, is kept.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| !(c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c)))
        .collect()
}

#[cfg(test)]
/// Lossy UTF-8 first (invalid bytes become U+FFFD), then [`clean`].
pub fn clean_bytes(b: &[u8]) -> String {
    clean(&String::from_utf8_lossy(b))
}

/// Length of an SGR escape (`ESC [ digits/; m`) at the start of `s`, if there is one.
fn sgr_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("\x1b[")?;
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == ';'))?;
    (rest.as_bytes()[end] == b'm').then_some(2 + end + 1)
}

/// Terminal columns taken by one char: 0 for combining/zero-width, 2 for CJK and emoji.
fn char_width(c: char) -> usize {
    match c as u32 {
        0x0300..=0x036F | 0x200B..=0x200F | 0x20D0..=0x20FF | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F680..=0x1F6FF
        | 0x1F7E0..=0x1F7EB
        | 0x1F900..=0x1F9FF
        | 0x1FA70..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Columns `s` occupies, skipping the SGR escapes we emit ourselves.
pub fn visible_width(s: &str) -> usize {
    let mut w = 0;
    let mut i = 0;
    while i < s.len() {
        if let Some(n) = sgr_len(&s[i..]) {
            i += n;
            continue;
        }
        let c = s[i..].chars().next().unwrap_or(' ');
        w += if c == '\x1b' { 0 } else { char_width(c) };
        i += c.len_utf8();
    }
    w
}

/// Right-pads with spaces to `w` visible columns; longer strings are returned unchanged.
pub fn pad(s: &str, w: usize) -> String {
    let mut out = s.to_string();
    out.extend(std::iter::repeat_n(' ', w.saturating_sub(visible_width(s))));
    out
}

/// Cuts `s` to `w` visible columns. Never cuts inside an escape or through a wide char, and
/// appends a reset if it cut a string whose last colour is still active. Input must already be
/// `clean()`ed: control characters are not special-cased here.
pub fn trunc(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    let mut out = String::new();
    let (mut cols, mut i, mut styled) = (0, 0, false);
    while i < s.len() {
        if let Some(n) = sgr_len(&s[i..]) {
            let esc = &s[i..i + n];
            out.push_str(esc);
            styled = esc != "\x1b[0m" && esc != "\x1b[m";
            i += n;
            continue;
        }
        let c = s[i..].chars().next().unwrap_or(' ');
        let cw = if c == '\x1b' { 0 } else { char_width(c) };
        if cols + cw > w {
            if styled {
                out.push_str("\x1b[0m");
            }
            return out;
        }
        out.push(c);
        cols += cw;
        i += c.len_utf8();
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_drops_esc_bel_c0_del_c1() {
        let dirty = "a\x1b\x07\x00\x08\t\n\r\x7f\u{80}\u{9b}\u{9c}\u{9f}b";
        assert_eq!(clean(dirty), "ab");
    }

    #[test]
    fn clean_unterminated_csi_keeps_rest() {
        // Without ESC the leftover "[31" is inert text, and nothing after it is swallowed.
        assert_eq!(clean("a\x1b[31bcd"), "a[31bcd");
        assert_eq!(clean("x\x1b]0;title\x07rest"), "x]0;titlerest");
    }

    #[test]
    fn clean_keeps_degree_emoji_non_ascii() {
        let s = "41.5°C 🔋 café 無線 \u{a0}\u{ff}";
        assert_eq!(clean(s), s);
    }

    #[test]
    fn clean_bytes_replaces_invalid_utf8() {
        assert_eq!(
            clean_bytes(b"ok\xff\xfe\x1b[0mend"),
            "ok\u{fffd}\u{fffd}[0mend"
        );
    }

    #[test]
    fn trunc_zero_width_is_empty() {
        assert_eq!(trunc("abc", 0), "");
        assert_eq!(trunc("\x1b[31mabc\x1b[0m", 0), "");
        assert_eq!(trunc("", 0), "");
    }

    #[test]
    fn trunc_never_cuts_inside_sgr_and_resets() {
        assert_eq!(trunc("\x1b[31mabcdef\x1b[0m", 3), "\x1b[31mabc\x1b[0m");
        assert_eq!(
            trunc("ab\x1b[1;38;5;196mcdef", 3),
            "ab\x1b[1;38;5;196mc\x1b[0m"
        );
    }

    #[test]
    fn trunc_leaves_strings_that_fit_untouched() {
        assert_eq!(trunc("abc", 3), "abc");
        assert_eq!(trunc("abc", 10), "abc");
        let coloured = "\x1b[31mabc\x1b[0m";
        assert_eq!(trunc(coloured, 3), coloured);
        assert_eq!(trunc("plain text", 5), "plain");
    }

    #[test]
    fn trunc_never_splits_a_wide_char() {
        assert_eq!(trunc("無線LAN", 3), "無");
        assert_eq!(trunc("無線LAN", 4), "無線");
        assert_eq!(trunc("🔋🔋", 1), "");
    }

    #[test]
    fn pad_counts_visible_not_bytes() {
        assert_eq!(pad("°C", 4), "°C  ");
        assert_eq!(pad("\x1b[31mab\x1b[0m", 4), "\x1b[31mab\x1b[0m  ");
        assert_eq!(pad("無", 4), "無  ");
        assert_eq!(pad("abcdef", 3), "abcdef");
    }

    #[test]
    fn visible_width_ignores_sgr() {
        assert_eq!(visible_width("\x1b[1;32mhello\x1b[0m"), 5);
        assert_eq!(visible_width("a\x1b[38;5;196mb"), 2);
        assert_eq!(visible_width(""), 0);
    }

    #[test]
    fn visible_width_counts_cjk_and_emoji_as_two_and_combining_as_zero() {
        assert_eq!(visible_width("無線"), 4);
        assert_eq!(visible_width("🔋"), 2);
        assert_eq!(visible_width("e\u{301}"), 1);
        assert_eq!(visible_width("°"), 1);
    }

    #[test]
    fn only_sgr_is_skipped_other_csi_counts_as_text() {
        // "ESC[2J" (clear screen) is not ours: it must never be treated as invisible.
        assert_eq!(visible_width("a\x1b[2Jb"), 5); // ESC itself is zero-width
        assert_eq!(trunc("a\x1b[2Jb", 3), "a\x1b[2");
    }

    #[test]
    fn trunc_does_not_double_a_reset_already_in_the_string() {
        assert_eq!(trunc("\x1b[31mabc\x1b[0mrest", 3), "\x1b[31mabc\x1b[0m");
        assert_eq!(trunc("\x1b[31mabc\x1b[mrest", 3), "\x1b[31mabc\x1b[m");
        // a colour set after the last reset still needs one
        assert_eq!(trunc("\x1b[0mab\x1b[32mcd", 3), "\x1b[0mab\x1b[32mc\x1b[0m");
    }

    #[test]
    fn newer_emoji_blocks_are_wide() {
        assert_eq!(visible_width("🪫"), 2); // U+1FAAB low battery
        assert_eq!(visible_width("🟢"), 2); // U+1F7E2
    }

    #[test]
    fn lone_esc_is_zero_width_not_an_escape_swallower() {
        assert_eq!(visible_width("a\x1bb"), 2);
        assert_eq!(visible_width("a\x1b[31"), 1 + 3); // unterminated: only the ESC is skipped
    }
}
