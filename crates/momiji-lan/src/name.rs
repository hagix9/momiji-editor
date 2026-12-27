// SPDX-License-Identifier: Apache-2.0

//! A file name from another machine is only a suggestion.

use crate::limits::MAX_NAME_BYTES;

fn reorders_text(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{61c}')
}

fn reserved_on_windows(stem: &str) -> bool {
    let stem = stem.trim_end().to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port.is_some_and(|n| {
        let mut n = n.chars();
        matches!(n.next(), Some('1'..='9' | '¹' | '²' | '³')) && n.next().is_none()
    })
}

/// A name that stays inside its folder on macOS and Windows, is visible, and reads as it is.
pub fn safe_file_name(input: &str) -> String {
    let mut name: String = input
        .chars()
        .filter(|c| !reorders_text(*c))
        .map(|c| match c {
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    name.truncate(name.trim_end_matches([' ', '.']).len());
    let start = name.trim_start().len();
    name.drain(..name.len() - start);
    if name.starts_with('.') || reserved_on_windows(name.split('.').next().unwrap_or("")) {
        name.insert(0, '_');
    }
    if name.len() > MAX_NAME_BYTES {
        let extension = match name.rfind('.') {
            Some(at) if at > 0 && name.len() - at <= 20 => name[at..].to_owned(),
            _ => String::new(),
        };
        let mut end = MAX_NAME_BYTES - extension.len();
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
        name.push_str(&extension);
    }
    if name.is_empty() {
        name.push_str("file");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_are_kept() {
        for name in ["a.txt", "報告 書.md", "写真🍁.png", "Makefile", "a.tar.gz"] {
            assert_eq!(safe_file_name(name), name);
        }
    }

    #[test]
    fn dangerous_names_become_harmless() {
        for (input, expected) in [
            ("../../etc/passwd", "_.._.._etc_passwd"),
            ("/etc/passwd", "_etc_passwd"),
            ("..\\..\\a.exe", "_.._.._a.exe"),
            ("C:\\a.txt", "C__a.txt"),
            (".ssh", "_.ssh"),
            ("..", "file"),
            (".", "file"),
            ("", "file"),
            ("  a.txt. . ", "a.txt"),
            ("a\0b\n.txt", "a_b_.txt"),
            ("con.txt", "_con.txt"),
            ("LPT1", "_LPT1"),
            ("com¹.log", "_com¹.log"),
            ("conin$", "_conin$"),
            ("photo\u{202e}gnp.exe", "photognp.exe"),
            ("\u{200b}.hidden", "_.hidden"),
        ] {
            let name = safe_file_name(input);
            assert_eq!(name, expected, "{input:?}");
            assert_eq!(safe_file_name(&name), name, "stable");
        }
    }

    #[test]
    fn long_names_keep_the_extension() {
        let name = safe_file_name(&format!("{}.markdown", "紅".repeat(400)));
        assert!(name.len() <= MAX_NAME_BYTES && name.ends_with("紅.markdown"));
        assert!(safe_file_name(&"x.".repeat(400)).len() <= MAX_NAME_BYTES);
    }
}
