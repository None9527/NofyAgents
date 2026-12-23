//! Shared display-title normalization (never included in policy state).
use crate::Error;
use std::sync::LazyLock;

static TITLE_CONTROLS: LazyLock<Result<regex::Regex, regex::Error>> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?:\x1b\]|\u{009d})(?:[^\x07\x1b]|\x1b[^\\])*(?:\x07|\x1b\\|$)",
        r"|(?:\x1b\[|\u{009b})[0-?]*[ -/]*[@-~]|\x1b[@-_]",
        r"|[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\u{009f}\u{200b}\u{200e}\u{200f}\u{202a}-\u{202e}\u{2060}-\u{2064}\u{2066}-\u{206f}\u{feff}]"
    ))
});

pub(crate) fn normalize(input: &str, max_words: usize, max_bytes: usize) -> Result<String, Error> {
    let pattern = TITLE_CONTROLS.as_ref().map_err(|error| {
        Error::Composition(format!("invalid built-in session title pattern: {error}"))
    })?;
    let clean = pattern.replace_all(input, "");
    let line = clean
        .split_whitespace()
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(utf8_prefix(&line, max_bytes).trim_end().to_owned())
}

pub(crate) fn utf8_prefix(input: &str, max_bytes: usize) -> &str {
    let mut end = input.len().min(max_bytes);
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    input.get(..end).unwrap_or_default()
}
