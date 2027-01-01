//! Pure-Rust bounded Git metadata reader for `ProjectId::resolve` and
//! `current_git_context`, eliminating native C `git2` / `libgit2-sys` / `libz-sys`.
//!
//! Supports standard `.git/` directories, linked worktrees & submodules
//! (`gitdir:` files + `commondir`), bare repositories, loose refs &
//! `packed-refs`, detached `HEAD`, `[remote "origin"]` URL parsing from
//! `config`, and bounded root-commit discovery across loose objects, packfile
//! v2 (`.idx` + `.pack` with `OBJ_COMMIT` / `OBJ_OFS_DELTA` / `OBJ_REF_DELTA`),
//! `objects/info/alternates`, and `.git/shallow` grafts.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::read::ZlibDecoder;

const MAX_ANCESTOR_DEPTH: usize = 1024;
const MAX_SYMREF_DEPTH: usize = 8;
const MAX_SMALL_GIT_FILE: u64 = 1024 * 1024;
const MAX_CONFIG_OR_PACKED_REFS: u64 = 16 * 1024 * 1024;
const MAX_LOOSE_OBJECT: u64 = 8 * 1024 * 1024;
const MAX_PACK_IDX: u64 = 128 * 1024 * 1024;
const MAX_COMMIT_DEFLATE: usize = 2 * 1024 * 1024;
const MAX_DELTA_DEPTH: usize = 64;
const MAX_PACKS: usize = 256;
const MAX_ALTERNATES: usize = 32;
const MAX_COMMIT_WALK: usize = 500_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitRepo {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitHead {
    pub(crate) git_ref: String,
    pub(crate) commit: String,
}

impl GitRepo {
    /// Discover the enclosing Git repository for `path` (worktree, submodule,
    /// standard checkout, or bare repo). Returns `Ok(None)` when `path` is an
    /// existing non-Git directory/file, or `Err` when `path` cannot be resolved
    /// or its Git metadata is malformed.
    pub(crate) fn discover(path: &Path) -> Result<Option<Self>, String> {
        let canonical =
            dunce::canonicalize(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let start = if canonical.is_file() {
            canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(canonical)
        } else {
            canonical
        };

        let mut cursor: Option<&Path> = Some(start.as_path());
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Some(dir) = cursor else {
                break;
            };
            let dot_git = dir.join(".git");
            if let Ok(meta) = fs::metadata(&dot_git) {
                if meta.is_dir() && dot_git.join("HEAD").is_file() {
                    let git_dir = dunce::canonicalize(&dot_git)
                        .map_err(|err| format!("{}: {err}", dot_git.display()))?;
                    let common_dir = resolve_common_dir(&git_dir)?;
                    return Ok(Some(Self {
                        git_dir,
                        common_dir,
                    }));
                }
                if meta.is_file() {
                    let git_dir = parse_dot_git_file(dir, &dot_git)?;
                    let common_dir = resolve_common_dir(&git_dir)?;
                    return Ok(Some(Self {
                        git_dir,
                        common_dir,
                    }));
                }
            }
            if dir.join("HEAD").is_file()
                && dir.join("objects").is_dir()
                && dir.join("refs").is_dir()
            {
                let git_dir =
                    dunce::canonicalize(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
                let common_dir = resolve_common_dir(&git_dir)?;
                return Ok(Some(Self {
                    git_dir,
                    common_dir,
                }));
            }
            cursor = dir.parent();
        }
        Ok(None)
    }

    pub(crate) fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Resolve `HEAD` to `(git_ref, commit_oid)`.
    ///
    /// Returns `None` when `HEAD` points to an unborn branch or cannot be
    /// parsed, matching `git2::Repository::head()`.
    pub(crate) fn head(&self) -> Option<GitHead> {
        let raw = read_bounded_utf8(&self.git_dir.join("HEAD"), MAX_SMALL_GIT_FILE).ok()?;
        let trimmed = raw.trim_start_matches('\u{feff}').trim();
        if let Some(target) = trimmed.strip_prefix("ref:") {
            let primary_ref = target.trim();
            if !is_safe_ref_name(primary_ref) {
                return None;
            }
            let (resolved_ref, commit) = self.resolve_ref(primary_ref)?;
            Some(GitHead {
                git_ref: resolved_ref,
                commit,
            })
        } else if is_valid_oid(trimmed) {
            Some(GitHead {
                git_ref: "HEAD".to_owned(),
                commit: trimmed.to_ascii_lowercase(),
            })
        } else {
            None
        }
    }

    /// Parse `[remote "origin"]` `url = ...` from `<commondir>/config`.
    pub(crate) fn origin_url(&self) -> Option<String> {
        let config_path = self.common_dir.join("config");
        let content = read_bounded_utf8(&config_path, MAX_CONFIG_OR_PACKED_REFS).ok()?;
        parse_origin_url(&content)
    }

    /// Walk parent pointers from `HEAD` to find all root commit OIDs
    /// (`parent_count == 0`), sorted and deduplicated.
    pub(crate) fn root_commits(&self) -> Result<Vec<String>, String> {
        let Some(head) = self.head() else {
            return Ok(Vec::new());
        };
        let shallow = read_shallow_set(&self.common_dir);
        let mut store = ObjectStore::open(&self.common_dir);
        let mut visited: HashSet<String> = HashSet::new();
        let mut stack: Vec<String> = vec![head.commit];
        let mut roots: Vec<String> = Vec::new();

        while let Some(oid) = stack.pop() {
            if !visited.insert(oid.clone()) {
                continue;
            }
            if visited.len() > MAX_COMMIT_WALK {
                return Err("git commit history walk exceeded bound".to_owned());
            }
            if shallow.contains(&oid) {
                roots.push(oid);
                continue;
            }
            let parents = store.commit_parents(&oid)?;
            if parents.is_empty() {
                roots.push(oid);
            } else {
                for parent in parents {
                    if !visited.contains(&parent) {
                        stack.push(parent);
                    }
                }
            }
        }
        roots.sort_unstable();
        roots.dedup();
        Ok(roots)
    }

    fn resolve_ref(&self, initial_ref: &str) -> Option<(String, String)> {
        let mut current = initial_ref.to_owned();
        let mut packed_cache: Option<HashMap<String, String>> = None;

        for _ in 0..MAX_SYMREF_DEPTH {
            if !is_safe_ref_name(&current) {
                return None;
            }
            if let Some(loose) = self.read_loose_ref(&current) {
                let trimmed = loose.trim_start_matches('\u{feff}').trim();
                if let Some(next) = trimmed.strip_prefix("ref:") {
                    current = next.trim().to_owned();
                    continue;
                }
                if is_valid_oid(trimmed) {
                    return Some((current, trimmed.to_ascii_lowercase()));
                }
                return None;
            }

            let packed = packed_cache.get_or_insert_with(|| read_packed_refs(&self.common_dir));
            if let Some(oid) = packed.get(&current) {
                return Some((current, oid.clone()));
            }
            return None;
        }
        None
    }

    fn read_loose_ref(&self, ref_name: &str) -> Option<String> {
        let rel = safe_ref_relative_path(ref_name)?;
        let worktree_ref = self.git_dir.join(&rel);
        if worktree_ref.is_file() {
            return read_bounded_utf8(&worktree_ref, MAX_SMALL_GIT_FILE).ok();
        }
        if self.common_dir != self.git_dir {
            let common_ref = self.common_dir.join(&rel);
            if common_ref.is_file() {
                return read_bounded_utf8(&common_ref, MAX_SMALL_GIT_FILE).ok();
            }
        }
        None
    }
}

fn parse_dot_git_file(worktree_dir: &Path, dot_git_file: &Path) -> Result<PathBuf, String> {
    let raw = read_bounded_utf8(dot_git_file, MAX_SMALL_GIT_FILE)?;
    let first_line = raw
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .map(str::trim)
        .ok_or_else(|| format!("{}: empty .git file", dot_git_file.display()))?;
    let target = first_line
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{}: invalid gitdir pointer", dot_git_file.display()))?;
    let resolved = resolve_git_path(worktree_dir, target);
    let canonical =
        dunce::canonicalize(&resolved).map_err(|err| format!("{}: {err}", resolved.display()))?;
    if !canonical.is_dir() || !canonical.join("HEAD").is_file() {
        return Err(format!(
            "{}: gitdir does not point to a valid Git directory",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn resolve_common_dir(git_dir: &Path) -> Result<PathBuf, String> {
    let commondir_file = git_dir.join("commondir");
    if !commondir_file.is_file() {
        return Ok(git_dir.to_path_buf());
    }
    let raw = read_bounded_utf8(&commondir_file, MAX_SMALL_GIT_FILE)?;
    let target = raw.trim();
    if target.is_empty() {
        return Ok(git_dir.to_path_buf());
    }
    let resolved = resolve_git_path(git_dir, target);
    dunce::canonicalize(&resolved).map_err(|err| format!("{}: {err}", resolved.display()))
}

fn resolve_git_path(base_dir: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base_dir.join(candidate)
    }
}

fn read_bounded_bytes(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{}: exceeds size bound", path.display()));
    }
    Ok(bytes)
}

fn read_bounded_utf8(path: &Path, limit: u64) -> Result<String, String> {
    let bytes = read_bounded_bytes(path, limit)?;
    String::from_utf8(bytes).map_err(|err| format!("{}: invalid UTF-8: {err}", path.display()))
}

fn is_valid_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_safe_ref_name(ref_name: &str) -> bool {
    !ref_name.is_empty()
        && !ref_name.contains('\\')
        && !ref_name.contains('\0')
        && !Path::new(ref_name).is_absolute()
        && ref_name
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn safe_ref_relative_path(ref_name: &str) -> Option<PathBuf> {
    if !is_safe_ref_name(ref_name) {
        return None;
    }
    let mut path = PathBuf::new();
    for segment in ref_name.split('/') {
        path.push(segment);
    }
    Some(path)
}

fn read_packed_refs(common_dir: &Path) -> HashMap<String, String> {
    let mut refs = HashMap::new();
    let Ok(content) = read_bounded_utf8(&common_dir.join("packed-refs"), MAX_CONFIG_OR_PACKED_REFS)
    else {
        return refs;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(oid), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if is_valid_oid(oid) && is_safe_ref_name(name) {
            refs.insert(name.to_owned(), oid.to_ascii_lowercase());
        }
    }
    refs
}

fn read_shallow_set(common_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(content) = read_bounded_utf8(&common_dir.join("shallow"), MAX_SMALL_GIT_FILE) else {
        return set;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if is_valid_oid(trimmed) {
            set.insert(trimmed.to_ascii_lowercase());
        }
    }
    set
}

/// Parse the primary `url` value under `[remote "origin"]` in Git INI format.
pub(crate) fn parse_origin_url(content: &str) -> Option<String> {
    let mut in_origin = false;
    let mut logical_line = String::new();

    for raw_line in content.trim_start_matches('\u{feff}').lines() {
        let without_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(continued) = strip_trailing_continuation(without_cr) {
            logical_line.push_str(continued);
            continue;
        }
        logical_line.push_str(without_cr);
        if let Some(url) = process_config_line(&logical_line, &mut in_origin) {
            return Some(url);
        }
        logical_line.clear();
    }
    if !logical_line.is_empty() {
        return process_config_line(&logical_line, &mut in_origin);
    }
    None
}

fn process_config_line(logical_line: &str, in_origin: &mut bool) -> Option<String> {
    let stripped = strip_ini_comment(logical_line);
    let line = stripped.trim();

    if line.starts_with('[') {
        if let Some((section, subsection)) = parse_section_header(line) {
            *in_origin =
                section.eq_ignore_ascii_case("remote") && subsection.as_deref() == Some("origin");
        } else {
            *in_origin = false;
        }
    } else if *in_origin
        && let Some((key, raw_value)) = line.split_once('=')
        && key.trim().eq_ignore_ascii_case("url")
    {
        let value = unquote_git_config_value(raw_value.trim());
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn strip_trailing_continuation(line: &str) -> Option<&str> {
    let mut backslashes = 0usize;
    for byte in line.bytes().rev() {
        if byte == b'\\' {
            backslashes += 1;
        } else {
            break;
        }
    }
    if backslashes % 2 == 1 {
        line.get(..line.len().saturating_sub(1))
    } else {
        None
    }
}

fn strip_ini_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                out.push(ch);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                out.push(ch);
            }
            '#' | ';' if !in_quotes => break,
            _ => out.push(ch),
        }
    }
    out
}

fn parse_section_header(line: &str) -> Option<(String, Option<String>)> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?.trim();
    if let Some(quote_idx) = inner.find('"') {
        let section = inner.get(..quote_idx)?.trim();
        let rest = inner.get(quote_idx + 1..)?;
        let mut subsection = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    let next = chars.next()?;
                    subsection.push(next);
                }
                '"' => {
                    closed = true;
                    break;
                }
                _ => subsection.push(ch),
            }
        }
        if !closed || !chars.as_str().trim().is_empty() || section.is_empty() {
            return None;
        }
        return Some((section.to_owned(), Some(subsection)));
    }
    if let Some((section, subsection)) = inner.split_once('.') {
        let sec = section.trim();
        let sub = subsection.trim();
        if !sec.is_empty() && !sub.is_empty() {
            return Some((sec.to_owned(), Some(sub.to_owned())));
        }
    }
    if inner.is_empty() {
        None
    } else {
        Some((inner.to_owned(), None))
    }
}

fn unquote_git_config_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\x08'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            _ => out.push(ch),
        }
    }
    if in_quotes {
        raw.to_owned()
    } else {
        out.trim().to_owned()
    }
}

struct ObjectStore {
    object_dirs: Vec<PathBuf>,
    packs: Option<Vec<PackReader>>,
}

struct PackReader {
    idx_bytes: Vec<u8>,
    total_objects: u32,
    pack_file: File,
}

impl ObjectStore {
    fn open(common_dir: &Path) -> Self {
        let mut object_dirs = vec![common_dir.join("objects")];
        let alternates_path = common_dir.join("objects").join("info").join("alternates");
        if let Ok(content) = read_bounded_utf8(&alternates_path, MAX_SMALL_GIT_FILE) {
            let base_objects = common_dir.join("objects");
            for line in content.lines().take(MAX_ALTERNATES) {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let candidate = resolve_git_path(&base_objects, trimmed);
                if candidate.is_dir() {
                    object_dirs.push(candidate);
                }
            }
        }
        Self {
            object_dirs,
            packs: None,
        }
    }

    fn commit_parents(&mut self, oid_hex: &str) -> Result<Vec<String>, String> {
        if let Some(loose_body) = self.read_loose_commit(oid_hex)? {
            return Ok(parse_commit_parents(&loose_body));
        }
        if let Some(oid_bytes) = decode_sha1_oid(oid_hex) {
            self.ensure_packs_loaded();
            if let Some(body) = self.read_packed_commit(&oid_bytes, 0)? {
                return Ok(parse_commit_parents(&body));
            }
        }
        Err(format!("git commit object not found: {oid_hex}"))
    }

    fn read_loose_commit(&self, oid_hex: &str) -> Result<Option<Vec<u8>>, String> {
        let (Some(prefix), Some(rest)) = (oid_hex.get(..2), oid_hex.get(2..)) else {
            return Err(format!("invalid git object id: {oid_hex}"));
        };
        for objects_dir in &self.object_dirs {
            let path = objects_dir.join(prefix).join(rest);
            if !path.is_file() {
                continue;
            }
            let file = File::open(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let decoder = ZlibDecoder::new(file.take(MAX_LOOSE_OBJECT.saturating_add(1)));
            let mut raw = Vec::new();
            decoder
                .take((MAX_COMMIT_DEFLATE as u64).saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| format!("{}: inflate failed: {err}", path.display()))?;
            if raw.len() > MAX_COMMIT_DEFLATE {
                return Err(format!("{}: commit object exceeds bound", path.display()));
            }
            let Some(nul_pos) = raw.iter().position(|&b| b == 0) else {
                return Err(format!("{}: malformed loose object header", path.display()));
            };
            let header = raw
                .get(..nul_pos)
                .ok_or_else(|| format!("{}: malformed header slice", path.display()))?;
            if !header.starts_with(b"commit ") {
                return Err(format!("{}: expected commit object", path.display()));
            }
            let body = raw
                .get(nul_pos + 1..)
                .ok_or_else(|| format!("{}: malformed body slice", path.display()))?;
            return Ok(Some(body.to_vec()));
        }
        Ok(None)
    }

    fn ensure_packs_loaded(&mut self) {
        if self.packs.is_some() {
            return;
        }
        let mut loaded = Vec::new();
        for objects_dir in &self.object_dirs {
            let pack_dir = objects_dir.join("pack");
            let Ok(entries) = fs::read_dir(&pack_dir) else {
                continue;
            };
            let mut idx_paths: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("idx"))
                .collect();
            idx_paths.sort();
            for idx_path in idx_paths {
                if loaded.len() >= MAX_PACKS {
                    break;
                }
                let pack_path = idx_path.with_extension("pack");
                if !pack_path.is_file() {
                    continue;
                }
                if let Ok(reader) = PackReader::open(&idx_path, &pack_path) {
                    loaded.push(reader);
                }
            }
        }
        self.packs = Some(loaded);
    }

    fn read_packed_commit(
        &mut self,
        oid: &[u8; 20],
        depth: usize,
    ) -> Result<Option<Vec<u8>>, String> {
        if depth > MAX_DELTA_DEPTH {
            return Err("git pack delta chain exceeded depth bound".to_owned());
        }
        let pack_count = self.packs.as_ref().map_or(0, Vec::len);
        for pack_idx in 0..pack_count {
            let maybe_offset = self
                .packs
                .as_ref()
                .and_then(|packs| packs.get(pack_idx))
                .and_then(|pack| pack.find_offset(oid));
            if let Some(offset) = maybe_offset {
                let body = self.read_pack_entry(pack_idx, offset, depth)?;
                return Ok(Some(body));
            }
        }
        Ok(None)
    }

    fn read_pack_entry(
        &mut self,
        pack_idx: usize,
        offset: u64,
        depth: usize,
    ) -> Result<Vec<u8>, String> {
        if depth > MAX_DELTA_DEPTH {
            return Err("git pack delta chain exceeded depth bound".to_owned());
        }
        let header = {
            let pack = self
                .packs
                .as_mut()
                .and_then(|packs| packs.get_mut(pack_idx))
                .ok_or_else(|| "pack index out of range".to_owned())?;
            pack.read_entry_header(offset)?
        };
        match header {
            PackEntryHeader::Commit { data_offset } => {
                let pack = self
                    .packs
                    .as_mut()
                    .and_then(|packs| packs.get_mut(pack_idx))
                    .ok_or_else(|| "pack index out of range".to_owned())?;
                pack.inflate_at(data_offset)
            }
            PackEntryHeader::OfsDelta {
                base_offset,
                data_offset,
            } => {
                let delta = {
                    let pack = self
                        .packs
                        .as_mut()
                        .and_then(|packs| packs.get_mut(pack_idx))
                        .ok_or_else(|| "pack index out of range".to_owned())?;
                    pack.inflate_at(data_offset)?
                };
                let base = self.read_pack_entry(pack_idx, base_offset, depth + 1)?;
                apply_git_delta(&base, &delta)
            }
            PackEntryHeader::RefDelta {
                base_oid,
                data_offset,
            } => {
                let delta = {
                    let pack = self
                        .packs
                        .as_mut()
                        .and_then(|packs| packs.get_mut(pack_idx))
                        .ok_or_else(|| "pack index out of range".to_owned())?;
                    pack.inflate_at(data_offset)?
                };
                let base_hex = encode_hex(&base_oid);
                let base = if let Some(loose) = self.read_loose_commit(&base_hex)? {
                    loose
                } else {
                    self.read_packed_commit(&base_oid, depth + 1)?
                        .ok_or_else(|| format!("missing delta base commit: {base_hex}"))?
                };
                apply_git_delta(&base, &delta)
            }
        }
    }
}

enum PackEntryHeader {
    Commit {
        data_offset: u64,
    },
    OfsDelta {
        base_offset: u64,
        data_offset: u64,
    },
    RefDelta {
        base_oid: [u8; 20],
        data_offset: u64,
    },
}

impl PackReader {
    fn open(idx_path: &Path, pack_path: &Path) -> Result<Self, String> {
        let idx_bytes = read_bounded_bytes(idx_path, MAX_PACK_IDX)?;
        if idx_bytes.get(..8) != Some(b"\xfftOc\x00\x00\x00\x02") {
            return Err(format!(
                "{}: unsupported pack index version",
                idx_path.display()
            ));
        }
        let total_objects = read_be_u32(&idx_bytes, 8 + 255 * 4)
            .ok_or_else(|| format!("{}: truncated fanout table", idx_path.display()))?;
        let min_len = 8usize
            .saturating_add(256 * 4)
            .saturating_add((total_objects as usize).saturating_mul(28));
        if idx_bytes.len() < min_len {
            return Err(format!("{}: truncated pack index", idx_path.display()));
        }
        let pack_file =
            File::open(pack_path).map_err(|err| format!("{}: {err}", pack_path.display()))?;
        Ok(Self {
            idx_bytes,
            total_objects,
            pack_file,
        })
    }

    fn find_offset(&self, oid: &[u8; 20]) -> Option<u64> {
        let first = usize::from(*oid.first()?);
        let lo = if first == 0 {
            0u32
        } else {
            read_be_u32(&self.idx_bytes, 8 + (first - 1) * 4)?
        };
        let hi = read_be_u32(&self.idx_bytes, 8 + first * 4)?;
        if lo >= hi || hi > self.total_objects {
            return None;
        }
        let names_base = 8usize + 256 * 4;
        let mut left = lo;
        let mut right = hi;
        while left < right {
            let mid = left + (right - left) / 2;
            let start = names_base.checked_add((mid as usize).checked_mul(20)?)?;
            let entry = self.idx_bytes.get(start..start.checked_add(20)?)?;
            match entry.cmp(oid.as_slice()) {
                std::cmp::Ordering::Equal => return self.offset_at(mid),
                std::cmp::Ordering::Less => left = mid + 1,
                std::cmp::Ordering::Greater => right = mid,
            }
        }
        None
    }

    fn offset_at(&self, index: u32) -> Option<u64> {
        let total = self.total_objects as usize;
        let offsets32_base = (8usize + 256 * 4)
            .checked_add(total.checked_mul(20)?)?
            .checked_add(total.checked_mul(4)?)?;
        let raw = read_be_u32(
            &self.idx_bytes,
            offsets32_base.checked_add((index as usize).checked_mul(4)?)?,
        )?;
        if raw & 0x8000_0000 == 0 {
            return Some(u64::from(raw));
        }
        let large_idx = (raw & 0x7fff_ffff) as usize;
        let offsets64_base = offsets32_base.checked_add(total.checked_mul(4)?)?;
        read_be_u64(
            &self.idx_bytes,
            offsets64_base.checked_add(large_idx.checked_mul(8)?)?,
        )
    }

    fn read_entry_header(&mut self, offset: u64) -> Result<PackEntryHeader, String> {
        self.pack_file
            .seek(SeekFrom::Start(offset))
            .map_err(|err| format!("pack seek failed: {err}"))?;
        let first = read_single_byte(&mut self.pack_file)?;
        let obj_type = (first >> 4) & 0x07;
        let mut byte = first;
        let mut header_bytes = 1usize;
        while byte & 0x80 != 0 {
            if header_bytes >= 16 {
                return Err("malformed pack object size header".to_owned());
            }
            byte = read_single_byte(&mut self.pack_file)?;
            header_bytes += 1;
        }
        match obj_type {
            1 => {
                let data_offset = self
                    .pack_file
                    .stream_position()
                    .map_err(|err| format!("pack position failed: {err}"))?;
                Ok(PackEntryHeader::Commit { data_offset })
            }
            6 => {
                let mut b = read_single_byte(&mut self.pack_file)?;
                let mut neg = u64::from(b & 0x7f);
                let mut count = 1usize;
                while b & 0x80 != 0 {
                    if count >= 16 {
                        return Err("malformed ofs-delta offset".to_owned());
                    }
                    b = read_single_byte(&mut self.pack_file)?;
                    neg = neg
                        .checked_add(1)
                        .and_then(|v| v.checked_shl(7))
                        .and_then(|v| v.checked_add(u64::from(b & 0x7f)))
                        .ok_or_else(|| "ofs-delta offset overflow".to_owned())?;
                    count += 1;
                }
                let base_offset = offset
                    .checked_sub(neg)
                    .ok_or_else(|| "ofs-delta base before pack start".to_owned())?;
                let data_offset = self
                    .pack_file
                    .stream_position()
                    .map_err(|err| format!("pack position failed: {err}"))?;
                Ok(PackEntryHeader::OfsDelta {
                    base_offset,
                    data_offset,
                })
            }
            7 => {
                let mut base_oid = [0u8; 20];
                self.pack_file
                    .read_exact(&mut base_oid)
                    .map_err(|err| format!("ref-delta base oid read failed: {err}"))?;
                let data_offset = self
                    .pack_file
                    .stream_position()
                    .map_err(|err| format!("pack position failed: {err}"))?;
                Ok(PackEntryHeader::RefDelta {
                    base_oid,
                    data_offset,
                })
            }
            other => Err(format!(
                "unexpected pack object type {other} in commit walk"
            )),
        }
    }

    fn inflate_at(&mut self, data_offset: u64) -> Result<Vec<u8>, String> {
        self.pack_file
            .seek(SeekFrom::Start(data_offset))
            .map_err(|err| format!("pack seek failed: {err}"))?;
        let decoder = ZlibDecoder::new(&mut self.pack_file);
        let mut out = Vec::new();
        decoder
            .take((MAX_COMMIT_DEFLATE as u64).saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|err| format!("pack zlib inflate failed: {err}"))?;
        if out.len() > MAX_COMMIT_DEFLATE {
            return Err("pack commit payload exceeds bound".to_owned());
        }
        Ok(out)
    }
}

fn read_single_byte(file: &mut File) -> Result<u8, String> {
    let mut buf = [0u8; 1];
    file.read_exact(&mut buf)
        .map_err(|err| format!("pack header read failed: {err}"))?;
    let [byte] = buf;
    Ok(byte)
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

fn read_be_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(u64::from_be_bytes(arr))
}

fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, String> {
    let mut pos = 0usize;
    let src_size = read_delta_varint(delta, &mut pos)?;
    let dst_size = read_delta_varint(delta, &mut pos)?;
    if src_size != base.len() {
        return Err("git delta base size mismatch".to_owned());
    }
    if dst_size > MAX_COMMIT_DEFLATE {
        return Err("git delta output exceeds bound".to_owned());
    }
    let mut out = Vec::with_capacity(dst_size);
    while pos < delta.len() {
        let cmd = *delta
            .get(pos)
            .ok_or_else(|| "truncated git delta instruction".to_owned())?;
        pos += 1;
        if cmd & 0x80 != 0 {
            let mut cp_off = 0usize;
            let mut cp_size = 0usize;
            for bit in 0..4usize {
                if cmd & (1u8 << bit) != 0 {
                    let b = usize::from(
                        *delta
                            .get(pos)
                            .ok_or_else(|| "truncated git delta copy offset".to_owned())?,
                    );
                    pos += 1;
                    cp_off |= b << (bit * 8);
                }
            }
            for bit in 0..3usize {
                if cmd & (1u8 << (bit + 4)) != 0 {
                    let b = usize::from(
                        *delta
                            .get(pos)
                            .ok_or_else(|| "truncated git delta copy size".to_owned())?,
                    );
                    pos += 1;
                    cp_size |= b << (bit * 8);
                }
            }
            if cp_size == 0 {
                cp_size = 0x10000;
            }
            let end = cp_off
                .checked_add(cp_size)
                .ok_or_else(|| "git delta copy range overflow".to_owned())?;
            let slice = base
                .get(cp_off..end)
                .ok_or_else(|| "git delta copy out of base bounds".to_owned())?;
            out.extend_from_slice(slice);
        } else if cmd != 0 {
            let len = usize::from(cmd);
            let end = pos
                .checked_add(len)
                .ok_or_else(|| "git delta insert overflow".to_owned())?;
            let slice = delta
                .get(pos..end)
                .ok_or_else(|| "truncated git delta insert literal".to_owned())?;
            pos = end;
            out.extend_from_slice(slice);
        } else {
            return Err("invalid zero opcode in git delta".to_owned());
        }
    }
    if out.len() != dst_size {
        return Err("git delta output size mismatch".to_owned());
    }
    Ok(out)
}

fn read_delta_varint(delta: &[u8], pos: &mut usize) -> Result<usize, String> {
    let mut size = 0usize;
    let mut shift = 0u32;
    loop {
        let byte = *delta
            .get(*pos)
            .ok_or_else(|| "truncated git delta size varint".to_owned())?;
        *pos += 1;
        let part = usize::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| "git delta size varint overflow".to_owned())?;
        size |= part;
        if byte & 0x80 == 0 {
            return Ok(size);
        }
        shift = shift
            .checked_add(7)
            .filter(|&s| s < usize::BITS)
            .ok_or_else(|| "git delta size varint too long".to_owned())?;
    }
}

fn parse_commit_parents(body: &[u8]) -> Vec<String> {
    let mut parents = Vec::new();
    for line in body.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"parent ")
            && let Ok(text) = std::str::from_utf8(rest)
        {
            let oid = text.trim();
            if is_valid_oid(oid) {
                parents.push(oid.to_ascii_lowercase());
            }
        }
    }
    parents
}

fn decode_sha1_oid(hex: &str) -> Option<[u8; 20]> {
    if hex.len() != 40 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 20];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(*bytes.get(idx * 2)?)?;
        let lo = hex_nibble(*bytes.get(idx * 2 + 1)?)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        if let Some(&hi) = HEX.get(usize::from(b >> 4)) {
            out.push(char::from(hi));
        }
        if let Some(&lo) = HEX.get(usize::from(b & 0x0f)) {
            out.push(char::from(lo));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn write_loose_commit(objects_dir: &Path, oid: &str, parents: &[&str], message: &str) {
        let mut body = String::from("tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n");
        for parent in parents {
            body.push_str(&format!("parent {parent}\n"));
        }
        body.push_str("author Nofy <test@nofy.invalid> 1700000000 +0000\n");
        body.push_str("committer Nofy <test@nofy.invalid> 1700000000 +0000\n\n");
        body.push_str(message);
        body.push('\n');
        let raw = format!("commit {}\0{body}", body.len());
        let obj_path = objects_dir.join(&oid[..2]).join(&oid[2..]);
        fs::create_dir_all(obj_path.parent().unwrap()).unwrap();
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw.as_bytes()).unwrap();
        fs::write(obj_path, enc.finish().unwrap()).unwrap();
    }

    #[test]
    fn parses_origin_url_with_comments_quotes_crlf_and_other_remotes() {
        let cfg = "[core]\r\n\trepositoryformatversion = 0\r\n\
                   [remote \"upstream\"]\r\n\turl = https://example.com/other/repo.git\r\n\
                   [remote \"origin\"] # primary\r\n\turl = \"https://example.com/acme/project.git\" ; comment\r\n\
                   \tfetch = +refs/heads/*:refs/remotes/origin/*\r\n";
        assert_eq!(
            parse_origin_url(cfg).as_deref(),
            Some("https://example.com/acme/project.git")
        );
        let legacy = "[remote.origin]\n\turl = git@example.com:acme/proj.git\n";
        assert_eq!(
            parse_origin_url(legacy).as_deref(),
            Some("git@example.com:acme/proj.git")
        );
        let no_origin = "[remote \"upstream\"]\n\turl = https://example.com/x.git\n";
        assert_eq!(parse_origin_url(no_origin), None);
    }

    #[test]
    fn resolves_normal_repo_packed_refs_detached_head_and_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        let git_dir = repo_dir.join(".git");
        fs::create_dir_all(git_dir.join("objects")).unwrap();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();

        let root_oid = "1111111111111111111111111111111111111111";
        let tip_oid = "2222222222222222222222222222222222222222";
        write_loose_commit(&git_dir.join("objects"), root_oid, &[], "root");
        write_loose_commit(&git_dir.join("objects"), tip_oid, &[root_oid], "tip");

        // Packed ref only (no loose refs/heads/main)
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            git_dir.join("packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted\n{tip_oid} refs/heads/main\n"),
        )
        .unwrap();
        fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = https://example.com/acme/demo.git/\n",
        )
        .unwrap();

        let nested = repo_dir.join("crates/sub");
        fs::create_dir_all(&nested).unwrap();
        let repo = GitRepo::discover(&nested).unwrap().unwrap();
        assert_eq!(
            repo.head(),
            Some(GitHead {
                git_ref: "refs/heads/main".to_owned(),
                commit: tip_oid.to_owned(),
            })
        );
        assert_eq!(
            repo.origin_url().as_deref(),
            Some("https://example.com/acme/demo.git/")
        );
        assert_eq!(repo.root_commits().unwrap(), vec![root_oid.to_owned()]);

        // Linked worktree with relative gitdir + commondir and detached HEAD
        let wt_meta = git_dir.join("worktrees/wt1");
        fs::create_dir_all(&wt_meta).unwrap();
        fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
        fs::write(wt_meta.join("HEAD"), format!("{tip_oid}\n")).unwrap();

        let wt_dir = tmp.path().join("wt1");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join(".git"), "gitdir: ../repo/.git/worktrees/wt1\n").unwrap();

        let wt_repo = GitRepo::discover(&wt_dir).unwrap().unwrap();
        assert_eq!(wt_repo.common_dir(), repo.common_dir());
        assert_eq!(
            wt_repo.head(),
            Some(GitHead {
                git_ref: "HEAD".to_owned(),
                commit: tip_oid.to_owned(),
            })
        );
        assert_eq!(wt_repo.root_commits().unwrap(), vec![root_oid.to_owned()]);
    }

    #[test]
    fn unborn_branch_returns_none_head_and_empty_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("empty");
        let git_dir = repo_dir.join(".git");
        fs::create_dir_all(git_dir.join("objects")).unwrap();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let repo = GitRepo::discover(&repo_dir).unwrap().unwrap();
        assert_eq!(repo.head(), None);
        assert!(repo.root_commits().unwrap().is_empty());
    }

    #[test]
    fn resolves_bare_repo_and_chained_symref() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("project.git");
        fs::create_dir_all(bare.join("objects")).unwrap();
        fs::create_dir_all(bare.join("refs/heads")).unwrap();

        let root_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        write_loose_commit(&bare.join("objects"), root_oid, &[], "bare root");
        fs::write(bare.join("HEAD"), "ref: refs/heads/alias\n").unwrap();
        fs::write(bare.join("refs/heads/alias"), "ref: refs/heads/main\n").unwrap();
        fs::write(bare.join("refs/heads/main"), format!("{root_oid}\n")).unwrap();

        let repo = GitRepo::discover(&bare).unwrap().unwrap();
        assert_eq!(
            repo.head(),
            Some(GitHead {
                git_ref: "refs/heads/main".to_owned(),
                commit: root_oid.to_owned(),
            })
        );
        assert_eq!(repo.root_commits().unwrap(), vec![root_oid.to_owned()]);
    }

    fn push_pack_type_size(out: &mut Vec<u8>, obj_type: u8, mut size: usize) {
        let mut first = (obj_type << 4) | ((size & 0x0f) as u8);
        size >>= 4;
        if size > 0 {
            first |= 0x80;
        }
        out.push(first);
        while size > 0 {
            let mut b = (size & 0x7f) as u8;
            size >>= 7;
            if size > 0 {
                b |= 0x80;
            }
            out.push(b);
        }
    }

    fn push_ofs_delta_distance(out: &mut Vec<u8>, mut dist: u64) {
        let mut bytes = vec![(dist & 0x7f) as u8];
        dist >>= 7;
        while dist > 0 {
            dist -= 1;
            bytes.push(0x80 | ((dist & 0x7f) as u8));
            dist >>= 7;
        }
        bytes.reverse();
        out.extend_from_slice(&bytes);
    }

    fn encode_delta_varint(out: &mut Vec<u8>, mut val: usize) {
        loop {
            let mut b = (val & 0x7f) as u8;
            val >>= 7;
            if val > 0 {
                b |= 0x80;
            }
            out.push(b);
            if val == 0 {
                break;
            }
        }
    }

    fn zlib_bytes(data: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn build_insert_delta(base_len: usize, target: &[u8]) -> Vec<u8> {
        let mut delta = Vec::new();
        encode_delta_varint(&mut delta, base_len);
        encode_delta_varint(&mut delta, target.len());
        for chunk in target.chunks(127) {
            delta.push(chunk.len() as u8);
            delta.extend_from_slice(chunk);
        }
        delta
    }

    #[test]
    fn resolves_root_commits_through_packfile_v2_commit_ofs_delta_and_ref_delta() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("packed");
        let git_dir = repo_dir.join(".git");
        let pack_dir = git_dir.join("objects/pack");
        fs::create_dir_all(&pack_dir).unwrap();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();

        let root_oid = "1000000000000000000000000000000000000001";
        let mid_oid = "2000000000000000000000000000000000000002";
        let tip_oid = "3000000000000000000000000000000000000003";

        let root_body = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor N <n@n.invalid> 1 +0000\ncommitter N <n@n.invalid> 1 +0000\n\nroot\n";
        let mid_body = format!(
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent {root_oid}\nauthor N <n@n.invalid> 2 +0000\ncommitter N <n@n.invalid> 2 +0000\n\nmid\n"
        );
        let tip_body = format!(
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent {mid_oid}\nauthor N <n@n.invalid> 3 +0000\ncommitter N <n@n.invalid> 3 +0000\n\ntip\n"
        );

        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&3u32.to_be_bytes());

        // Entry 1: OBJ_COMMIT (root)
        let root_off = pack.len() as u32;
        push_pack_type_size(&mut pack, 1, root_body.len());
        pack.extend_from_slice(&zlib_bytes(root_body));

        // Entry 2: OBJ_OFS_DELTA (mid -> root)
        let mid_off = pack.len() as u32;
        let mid_delta = build_insert_delta(root_body.len(), mid_body.as_bytes());
        push_pack_type_size(&mut pack, 6, mid_delta.len());
        push_ofs_delta_distance(&mut pack, u64::from(mid_off - root_off));
        pack.extend_from_slice(&zlib_bytes(&mid_delta));

        // Entry 3: OBJ_REF_DELTA (tip -> mid)
        let tip_off = pack.len() as u32;
        let tip_delta = build_insert_delta(mid_body.len(), tip_body.as_bytes());
        push_pack_type_size(&mut pack, 7, tip_delta.len());
        pack.extend_from_slice(&decode_sha1_oid(mid_oid).unwrap());
        pack.extend_from_slice(&zlib_bytes(&tip_delta));

        // Trailer checksum placeholder (20 bytes)
        pack.extend_from_slice(&[0u8; 20]);

        // Build idx v2 (objects sorted by OID: 0x10, 0x20, 0x30)
        let entries = [
            (decode_sha1_oid(root_oid).unwrap(), root_off),
            (decode_sha1_oid(mid_oid).unwrap(), mid_off),
            (decode_sha1_oid(tip_oid).unwrap(), tip_off),
        ];
        let mut idx = Vec::new();
        idx.extend_from_slice(b"\xfftOc\x00\x00\x00\x02");
        for bucket in 0u8..=255 {
            let count = entries.iter().filter(|(oid, _)| oid[0] <= bucket).count() as u32;
            idx.extend_from_slice(&count.to_be_bytes());
        }
        for (oid, _) in &entries {
            idx.extend_from_slice(oid);
        }
        for _ in &entries {
            idx.extend_from_slice(&0u32.to_be_bytes());
        }
        for (_, off) in &entries {
            idx.extend_from_slice(&off.to_be_bytes());
        }
        idx.extend_from_slice(&[0u8; 40]);

        fs::write(pack_dir.join("pack-test.pack"), &pack).unwrap();
        fs::write(pack_dir.join("pack-test.idx"), &idx).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git_dir.join("refs/heads/main"), format!("{tip_oid}\n")).unwrap();

        let repo = GitRepo::discover(&repo_dir).unwrap().unwrap();
        assert_eq!(repo.root_commits().unwrap(), vec![root_oid.to_owned()]);
    }
}
