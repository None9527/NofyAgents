"""Shared Rust source scanning helpers for repository gate scripts.

Provides comment/literal masking, `#[cfg(test)]` detection, inline test module
stripping, general `#[cfg(test)]` item stripping, and crate `.rs` traversal
while preserving character offsets and line numbers.
"""
from __future__ import annotations

from collections.abc import Iterator
import pathlib
import re

CHAR_LITERAL_RE = re.compile(
    r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'"
)
CFG_ATTR_START_RE = re.compile(r"#\s*\[\s*cfg\s*\(")
INLINE_MOD_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*([{;])")


def is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _blank_inplace(arrays: tuple[list[str], ...], start: int, end: int) -> None:
    for arr in arrays:
        for idx in range(start, end):
            if arr[idx] != "\n":
                arr[idx] = " "


def mask_rust(source: str) -> tuple[str, str]:
    """Return two same-length copies of `source` preserving newlines and offsets:

    1. `code`: line and nested block comments blanked; string/char literals kept.
    2. `structure`: comments AND string/char literals blanked.
    """
    n = len(source)
    keep_strings = list(source)
    blank_all = list(source)

    i = 0
    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""

        # Line comment: //...
        if ch == "/" and nxt == "/":
            j = source.find("\n", i + 2)
            j = n if j < 0 else j
            _blank_inplace((keep_strings, blank_all), i, j)
            i = j
            continue

        # Nested block comment: /* ... */
        if ch == "/" and nxt == "*":
            depth, j = 1, i + 2
            while j < n and depth > 0:
                if source.startswith("/*", j):
                    depth += 1
                    j += 2
                elif source.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            _blank_inplace((keep_strings, blank_all), i, j)
            i = j
            continue

        prev = source[i - 1] if i > 0 else ""

        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if not is_ident_char(prev):
            raw_prefix = None
            if ch == "r":
                raw_prefix = 1
            elif ch in ("b", "c") and nxt == "r":
                raw_prefix = 2
            if raw_prefix is not None:
                j = i + raw_prefix
                hashes = 0
                while j < n and source[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and source[j] == '"':
                    end_delim = '"' + ("#" * hashes)
                    close = source.find(end_delim, j + 1)
                    end = n if close < 0 else close + len(end_delim)
                    _blank_inplace((blank_all,), i, end)
                    i = end
                    continue

        # Normal / byte / C string literals: "...", b"...", c"..."
        str_start = None
        if ch == '"':
            str_start = i + 1
        elif ch in ("b", "c") and not is_ident_char(prev) and nxt == '"':
            str_start = i + 2
        if str_start is not None:
            j = str_start
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            end = min(j + 1, n)
            _blank_inplace((blank_all,), i, end)
            i = end
            continue

        # Byte char literal b'x' or char literal 'x' (does not match lifetimes like 'a)
        if ch == "b" and not is_ident_char(prev) and nxt == "'":
            match = CHAR_LITERAL_RE.match(source, i + 1)
            if match:
                _blank_inplace((blank_all,), i, match.end())
                i = match.end()
                continue
        if ch == "'":
            match = CHAR_LITERAL_RE.match(source, i)
            if match:
                _blank_inplace((blank_all,), i, match.end())
                i = match.end()
                continue

        i += 1

    return "".join(keep_strings), "".join(blank_all)


def strip_comments_and_literals(source: str) -> str:
    """Replace comments and string/char literals with spaces, preserving line numbers."""
    return mask_rust(source)[1]


def matching_brace(text: str, open_index: int) -> int:
    """Return the index of the `}` matching `{` at `open_index`, or `-1`."""
    depth = 0
    for idx in range(open_index, len(text)):
        ch = text[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return idx
    return -1


def skip_attr(text: str, pos: int) -> int:
    """Given `pos` at `#` of an outer attribute `#[...]`, return index after `]`."""
    n = len(text)
    j = pos + 1
    while j < n and text[j].isspace():
        j += 1
    if j >= n or text[j] != "[":
        return pos + 1
    depth = 1
    j += 1
    while j < n and depth > 0:
        if text[j] == "[":
            depth += 1
        elif text[j] == "]":
            depth -= 1
        j += 1
    return j


def skip_outer_attrs(text: str, pos: int) -> int:
    """Advance past leading whitespace and any stacked outer `#[...]` attributes."""
    n = len(text)
    i = pos
    while True:
        while i < n and text[i].isspace():
            i += 1
        if i < n and text[i] == "#":
            nxt = skip_attr(text, i)
            if nxt > i + 1:
                i = nxt
                continue
        break
    return i


def is_test_cfg(expr: str) -> bool:
    """True when a `#[cfg(...)]` predicate compiles only under `cfg(test)`."""
    s = expr.strip()
    if s == "test":
        return True
    m = re.fullmatch(r"all\s*\((.*)\)", s, re.S)
    if not m:
        return False
    body = m.group(1)
    depth, parts, cur = 0, [], []
    for ch in body:
        if ch == "(":
            depth += 1
            cur.append(ch)
        elif ch == ")":
            depth -= 1
            if depth < 0:
                return False
            cur.append(ch)
        elif ch == "," and depth == 0:
            parts.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    if depth != 0:
        return False
    if cur:
        parts.append("".join(cur).strip())
    return any(is_test_cfg(part) for part in parts)


def _iter_test_cfg_attrs(structure: str) -> Iterator[tuple[int, int]]:
    """Yield `(start, end)` spans of `#[cfg(...)]` attributes satisfying `is_test_cfg`."""
    n = len(structure)
    for m in CFG_ATTR_START_RE.finditer(structure):
        depth, k = 1, m.end()
        while k < n and depth > 0:
            if structure[k] == "(":
                depth += 1
            elif structure[k] == ")":
                depth -= 1
            k += 1
        if depth != 0:
            continue
        close_bracket = re.match(r"\s*\]", structure[k:])
        if not close_bracket:
            continue
        if not is_test_cfg(structure[m.end() : k - 1]):
            continue
        yield m.start(), k + close_bracket.end()


def strip_test_modules(
    code: str, structure: str | None = None
) -> tuple[str, str]:
    """Blank inline `#[cfg(test)]` / `#[cfg(all(test, ...))]` `mod name { ... }` blocks."""
    if structure is None:
        structure = strip_comments_and_literals(code)
    code_chars = list(code)
    struct_chars = list(structure)
    pos = 0
    for start, attr_end in _iter_test_cfg_attrs(structure):
        if start < pos:
            continue
        item_pos = skip_outer_attrs(structure, attr_end)
        rest = INLINE_MOD_RE.match(structure, item_pos)
        if not rest or rest.group(1) != "{":
            continue
        end = matching_brace(structure, rest.end() - 1)
        if end < 0:
            continue
        _blank_inplace((code_chars, struct_chars), start, end + 1)
        pos = end + 1
    return "".join(code_chars), "".join(struct_chars)


def strip_cfg_test_items(code: str, structure: str | None = None) -> str:
    """Blank items annotated with `#[cfg(test)]` / `#[cfg(all(test, ...))]`, preserving lines."""
    if structure is None:
        structure = code
    chars = list(code)
    n = len(structure)
    pos = 0

    for start, attr_end in _iter_test_cfg_attrs(structure):
        if start < pos:
            continue
        i = skip_outer_attrs(structure, attr_end)
        brace_depth = 0
        paren_depth = 0
        seen_brace = False
        while i < n:
            ch = structure[i]
            if ch == "(":
                paren_depth += 1
            elif ch == ")":
                paren_depth = max(0, paren_depth - 1)
            elif ch == "{":
                brace_depth += 1
                seen_brace = True
            elif ch == "}":
                if brace_depth > 0:
                    brace_depth -= 1
                    if seen_brace and brace_depth == 0:
                        i += 1
                        break
            elif ch == ";" and brace_depth == 0 and paren_depth == 0:
                i += 1
                break
            i += 1

        _blank_inplace((chars,), start, i)
        pos = i

    return "".join(chars)


def line_number(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def iter_crate_rs_files(
    root: pathlib.Path, *, src_only: bool = False
) -> Iterator[pathlib.Path]:
    """Yield sorted `.rs` files under `crates/`, skipping any `target` paths."""
    crates_dir = root / "crates"
    paths = crates_dir.glob("*/src/**/*.rs") if src_only else crates_dir.rglob("*.rs")
    for path in sorted(paths):
        if "target" in path.relative_to(root).parts:
            continue
        yield path
