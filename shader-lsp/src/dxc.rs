use crate::protocol::{Diagnostic, Range};
use crate::shaderlab::{ShaderContext, ShaderStageKind};
use crate::workspace::{canonicalize_clean, normalize_path, UnityWorkspace};
use regex::Regex;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

// A fresh slot per job keeps late results private to the obsolete snapshot.
pub type ValidatedMacros = Arc<std::sync::OnceLock<Vec<String>>>;

#[derive(Debug, Clone)]
pub struct DxcJob {
    pub uri: String,
    pub path: PathBuf,
    pub text: Arc<String>,
    pub version: i64,
    pub ticket: u64,
    pub context: Option<ShaderContext>,
    pub shared_ranges: Vec<(u32, u32)>,
    pub defines: BTreeMap<String, String>,
    pub open_buffers: Arc<HashMap<PathBuf, Arc<String>>>,
    pub debounce_ms: u64,
    pub macros: ValidatedMacros,
}

enum WorkerMsg {
    Job(Box<DxcJob>),
    ClearResolveCache,
}

#[derive(Default)]
struct DxcIncludeCache {
    /// Immutable headers under Library/PackageCache or Unity CGIncludes.
    package_files: HashMap<PathBuf, Arc<String>>,
    /// Project-local headers validated by (file_size, modified_time).
    project_files: HashMap<PathBuf, (u64, SystemTime, Arc<String>)>,
    /// Cached include path resolution: (base_dir_or_sentinel, normalized_spec) -> canonical path.
    resolve_cache: HashMap<(PathBuf, String), Option<PathBuf>>,
}

impl DxcIncludeCache {
    fn is_immutable_path(path: &Path) -> bool {
        let s = path.to_string_lossy().replace('\\', "/");
        s.contains("/Library/PackageCache/") || s.contains("/CGIncludes/")
    }

    fn read_file(&mut self, canon: &Path) -> Option<Arc<String>> {
        // Keep long-running editor sessions bounded across many projects.
        if Self::is_immutable_path(canon) {
            if let Some(hit) = self.package_files.get(canon) {
                return Some(Arc::clone(hit));
            }
            let content = Arc::new(fs::read_to_string(canon).ok()?);
            if self.package_files.len() >= 512 {
                self.package_files.clear();
            }
            self.package_files
                .insert(canon.to_path_buf(), Arc::clone(&content));
            return Some(content);
        }

        let meta = fs::metadata(canon).ok()?;
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if let Some((c_len, c_mtime, c_text)) = self.project_files.get(canon) {
            if *c_len == len && *c_mtime == mtime {
                return Some(Arc::clone(c_text));
            }
        }
        let content = Arc::new(fs::read_to_string(canon).ok()?);
        if self.project_files.len() >= 256 {
            self.project_files.clear();
        }
        self.project_files
            .insert(canon.to_path_buf(), (len, mtime, Arc::clone(&content)));
        Some(content)
    }

    fn clear_resolve_cache(&mut self) {
        self.resolve_cache.clear();
    }
}

#[derive(Debug, Clone)]
pub struct DxcResult {
    pub uri: String,
    pub version: i64,

    pub diagnostics: Vec<Diagnostic>,
}

pub struct DxcWorker {
    tx: mpsc::Sender<WorkerMsg>,
    latest_state: Arc<Mutex<HashMap<String, u64>>>,
    next_ticket: u64,
    pub available: bool,
}

impl DxcWorker {
    pub fn spawn<F>(ws: UnityWorkspace, on_result: F) -> Self
    where
        F: Fn(DxcResult) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let latest_state: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let latest_clone = Arc::clone(&latest_state);
        let dxc_lib = libloading::library_filename("dxcompiler");
        let available = ws
            .dxc_library_dir
            .as_ref()
            .map(|d| d.join(&dxc_lib).is_file())
            .unwrap_or(false);

        thread::spawn(move || {
            let compiler = ws
                .dxc_library_dir
                .as_deref()
                .and_then(|dir| match UnityDxc::new(dir) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("[winc-shader-lsp] DXC init failed: {e}");
                        None
                    }
                });

            let mut cache = DxcIncludeCache::default();
            let mut pending: HashMap<String, (Instant, Box<DxcJob>)> = HashMap::new();

            loop {
                let recv_res = if let Some(next_deadline) = pending.values().map(|(d, _)| *d).min()
                {
                    let wait = next_deadline.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        match rx.try_recv() {
                            Ok(m) => Ok(Some(m)),
                            Err(mpsc::TryRecvError::Empty) => Ok(None),
                            Err(mpsc::TryRecvError::Disconnected) => Err(()),
                        }
                    } else {
                        match rx.recv_timeout(wait) {
                            Ok(m) => Ok(Some(m)),
                            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                            Err(mpsc::RecvTimeoutError::Disconnected) => Err(()),
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(m) => Ok(Some(m)),
                        Err(_) => Err(()),
                    }
                };

                let Ok(first_opt) = recv_res else {
                    break;
                };

                let enqueue = |msg: WorkerMsg,
                               pending: &mut HashMap<String, (Instant, Box<DxcJob>)>,
                               cache: &mut DxcIncludeCache| {
                    match msg {
                        WorkerMsg::ClearResolveCache => cache.clear_resolve_cache(),
                        WorkerMsg::Job(job) => {
                            let deadline = Instant::now() + Duration::from_millis(job.debounce_ms);
                            pending.insert(job.uri.clone(), (deadline, job));
                        }
                    }
                };

                if let Some(msg) = first_opt {
                    enqueue(msg, &mut pending, &mut cache);
                }
                while let Ok(more) = rx.try_recv() {
                    enqueue(more, &mut pending, &mut cache);
                }

                let now = Instant::now();
                let due_uris: Vec<String> = pending
                    .iter()
                    .filter(|(_, (deadline, _))| *deadline <= now)
                    .map(|(u, _)| u.clone())
                    .collect();

                for uri in due_uris {
                    let Some((_, job)) = pending.remove(&uri) else {
                        continue;
                    };
                    if is_stale(&latest_clone, &job.uri, job.ticket) {
                        continue;
                    }
                    let diagnostics = match &compiler {
                        Some(dxc) => dxc.validate_job(&ws, &job, &mut cache),
                        None => Vec::new(),
                    };
                    if is_stale(&latest_clone, &job.uri, job.ticket) {
                        continue;
                    }
                    on_result(DxcResult {
                        uri: job.uri,
                        version: job.version,

                        diagnostics,
                    });
                }
            }
        });

        Self {
            tx,
            latest_state,
            next_ticket: 0,
            available,
        }
    }

    pub fn schedule(&mut self, mut job: DxcJob) {
        // A dependency edit or reopen may reuse both document and variant versions.
        self.next_ticket += 1;
        job.ticket = self.next_ticket;
        if let Ok(mut guard) = self.latest_state.lock() {
            guard.insert(job.uri.clone(), job.ticket);
        }
        let _ = self.tx.send(WorkerMsg::Job(Box::new(job)));
    }

    pub fn clear_resolve_cache(&self) {
        let _ = self.tx.send(WorkerMsg::ClearResolveCache);
    }

    pub fn invalidate(&self, uri: &str) {
        if let Ok(mut guard) = self.latest_state.lock() {
            guard.remove(uri);
        }
    }
}

fn is_stale(latest: &Arc<Mutex<HashMap<String, u64>>>, uri: &str, ticket: u64) -> bool {
    let Ok(guard) = latest.lock() else {
        return false;
    };
    match guard.get(uri) {
        Some(&current) => current != ticket,
        None => true,
    }
}

struct UnityDxc {
    compiler: hassle_rs::DxcCompiler,
    library: hassle_rs::DxcLibrary,
    #[allow(dead_code)]
    dxc: hassle_rs::wrapper::Dxc,
    diag_re: Regex,
}

impl UnityDxc {
    fn new(lib_dir: &Path) -> Result<Self, String> {
        let lib_path = lib_dir.join(libloading::library_filename("dxcompiler"));
        let dxc = hassle_rs::Dxc::new(Some(lib_path))
            .map_err(|e| format!("hassle_rs::Dxc::new failed: {e}"))?;
        let library = dxc
            .create_library()
            .map_err(|e| format!("create_library failed: {e}"))?;
        let compiler = dxc
            .create_compiler()
            .map_err(|e| format!("create_compiler failed: {e}"))?;
        let diag_re = Regex::new(r"(?m)^(.*?):(\d+):(\d+):\s*(error|warning|note):\s*(.*)$")
            .expect("valid regex");
        Ok(Self {
            compiler,
            library,
            dxc,
            diag_re,
        })
    }

    fn validate_job(
        &self,
        ws: &UnityWorkspace,
        job: &DxcJob,
        cache: &mut DxcIncludeCache,
    ) -> Vec<Diagnostic> {
        let ext = job
            .path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let Some(ctx) = &job.context else {
            return vec![];
        };
        // A header is a diagnostic destination, not a translation unit.
        // Use the same host, include order and unsaved buffers as semantic queries.
        let root = &ctx.shader_path;
        let source = if root
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("shader"))
        {
            let Some(host) = job
                .open_buffers
                .get(root)
                .cloned()
                .or_else(|| cache.read_file(root))
            else {
                return vec![];
            };
            let Some((source, _, _)) =
                extract_shaderlab_block_for_dxc(&host, Some(ctx), &job.shared_ranges)
            else {
                return vec![];
            };
            source
        } else {
            rewrite_include_with_pragmas(&job.text).into_owned()
        };
        let Ok(blob) = self.library.create_blob_with_encoding_from_str(&source) else {
            return Vec::new();
        };

        let file_name = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("shader.hlsl");
        let mut out = Vec::new();
        for ep in &ctx.entry_points {
            let mut defines_vec: Vec<(&str, Option<&str>)> = job
                .defines
                .iter()
                .filter(|(k, _)| {
                    !k.starts_with("SHADER_STAGE_") && ctx.keyword_in_stage(k, ep.stage)
                })
                .map(|(k, v)| (k.as_str(), Some(v.as_str())))
                .collect();
            defines_vec.push((crate::stage_to_macro(ep.stage), Some("1")));
            let mut include_handler = MemoryIncludeHandler {
                ws,
                root_file: root,
                open_buffers: &job.open_buffers,
                cache,
                dir_stack: vec![root
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| ws.root.clone())],
                visited_pragma_once: HashSet::new(),
                macros: (ext == "hlsl").then(|| job.defines.keys().cloned().collect()),
            };

            record_macros(&mut include_handler.macros, &source);
            let args = ["-HV 2018", "-Wno-ignored-attributes"];
            let compiled = self.compiler.compile(
                &blob,
                file_name,
                &ep.name,
                stage_to_profile(ep.stage),
                &args,
                Some(&mut include_handler),
                &defines_vec,
            );
            if compiled.is_ok() {
                if let Some(mut names) = include_handler.macros {
                    // Retain only names that occur in the open document, once each.
                    let used = job
                        .text
                        .split(non_ident)
                        .filter_map(|word| names.take(word))
                        .collect();
                    let _ = job.macros.set(used);
                }
            }
            let err_text = match compiled {
                Ok(res) | Err((res, _)) => res
                    .get_error_buffer()
                    .ok()
                    .and_then(|eb| self.library.get_blob_as_string(&eb.into()).ok())
                    .unwrap_or_default(),
            };

            // DXC has no source location for a missing entry. Anchor it
            // only to the matching pragma in this document, never to a
            // similarly numbered line in a consumer or included file.
            if err_text
                .lines()
                .any(|l| l.trim_end_matches('\0').trim() == "error: missing entry point definition")
                && job.text.lines().nth(ep.line as usize).is_some_and(|line| {
                    let mut words = line.trim_start().trim_start_matches('#').split_whitespace();
                    words.next() == Some("pragma")
                        && words.nth(1) == Some(ep.name.as_str())
                        && line.encode_utf16().take(ep.start_char as usize).count()
                            == ep.start_char as usize
                })
            {
                out.push(Diagnostic {
                    range: Range::new(ep.line, ep.start_char, ep.line, ep.end_char),
                    severity: Some(1),
                    source: Some("unity-dxc".into()),
                    message: format!("missing entry point definition: {}", ep.name),
                });
            }
            for diagnostic in self.parse_diagnostics(&err_text, job, root) {
                if !out.contains(&diagnostic) {
                    out.push(diagnostic);
                }
            }
        }
        out
    }

    fn parse_diagnostics(&self, raw: &str, job: &DxcJob, root: &Path) -> Vec<Diagnostic> {
        if raw.trim().is_empty() {
            return Vec::new();
        }
        let target_path = &job.path;
        let lines: Vec<_> = job.text.lines().collect();
        let mut out = Vec::new();

        for cap in self.diag_re.captures_iter(raw) {
            let file_str = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            let line = cap
                .get(2)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(1)
                .saturating_sub(1);
            let col = cap
                .get(3)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(1)
                .saturating_sub(1);
            let level = cap.get(4).map(|m| m.as_str()).unwrap_or("error");
            let msg = cap.get(5).map(|m| m.as_str()).unwrap_or("").trim();

            if level == "note" {
                continue;
            }
            // Unity's shader transpiler rewrites legacy DX9 `VFACE` to `SV_IsFrontFace` on SM4+/DXC.
            if level == "warning" && msg.contains("-Wignored-attributes") && msg.contains("'VFACE'")
            {
                continue;
            }

            // Included sources carry their absolute identity. A same-named
            // sibling must never publish diagnostics to this buffer.
            let same_path = if cfg!(windows) {
                normalize_path(Path::new(file_str))
                    .to_string_lossy()
                    .replace('\\', "/")
                    .eq_ignore_ascii_case(&target_path.to_string_lossy().replace('\\', "/"))
            } else {
                Path::new(file_str) == target_path
            };
            if !same_path
                && !(target_path == root && root.file_name().is_some_and(|name| name == file_str))
            {
                continue;
            }
            let col = lines
                .get(line as usize)
                .and_then(|l| l.get(..col as usize))
                .map(|prefix| prefix.encode_utf16().count() as u32)
                .unwrap_or(col);
            let severity = match level {
                "error" => 1,
                "warning" => 2,
                _ => 3,
            };
            out.push(Diagnostic {
                range: Range::new(line, col, line, col.saturating_add(1)),
                severity: Some(severity),
                source: Some("unity-dxc".to_string()),
                message: msg.to_string(),
            });
        }
        out
    }
}

fn stage_to_profile(stage: ShaderStageKind) -> &'static str {
    match stage {
        ShaderStageKind::Vertex => "vs_6_0",
        ShaderStageKind::Fragment => "ps_6_0",
        ShaderStageKind::Compute => "cs_6_0",
        ShaderStageKind::Geometry => "gs_6_0",
        ShaderStageKind::Hull => "hs_6_0",
        ShaderStageKind::Domain => "ds_6_0",
    }
}

/// Compose shared blocks and the active program with original ShaderLab line numbers.
fn extract_shaderlab_block_for_dxc(
    text: &str,
    ctx: Option<&ShaderContext>,
    shared_ranges: &[(u32, u32)],
) -> Option<(String, String, ShaderStageKind)> {
    let ctx = ctx?;
    let ep = ctx.primary_entry()?;
    let lines: Vec<&str> = text.lines().collect();
    // Unity prepends HLSLINCLUDE/CGINCLUDE to each applicable program.
    // Reset the logical line at every boundary, including after a late shared block.
    let mut out = String::new();
    for &(begin, end) in shared_ranges
        .iter()
        .chain(std::iter::once(&(ctx.block_start_line, ctx.block_end_line)))
    {
        let start = begin as usize + 1;
        let body = lines.get(start..end as usize)?;
        if body.is_empty() {
            continue;
        }
        out.push_str(&format!("#line {}\n", start + 1));
        for line in body {
            if !line.trim_start().starts_with("#pragma ") {
                out.push_str(&rewrite_include_with_pragmas(line));
            }
            out.push('\n');
        }
    }
    if out.is_empty() {
        return None;
    }
    Some((out, ep.name.clone(), ep.stage))
}

/// Unity 的 `#include_with_pragmas` 对 DXC 是未知指令：按原文件引用的语义改写为等长的
/// `#include`（指令名后的位置补空格），让 DXC 正常包含头文件，同时保持行号、列偏移和总长度
/// 与原文件一致，诊断位置无需再换算。
fn rewrite_include_with_pragmas(source: &str) -> Cow<'_, str> {
    const PRAGMAS: &str = "include_with_pragmas";
    const PLAIN: &str = "include";
    if !source.contains(PRAGMAS) {
        return Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len());
    let mut changed = false;
    for (index, line) in source.split_inclusive('\n').enumerate() {
        let bytes = line.as_bytes();
        let mut i = 0;
        if index == 0 && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            i = 3;
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'#' {
            let hash = i;
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            if i < bytes.len() {
                if let Some(after) = line[i..].strip_prefix(PRAGMAS) {
                    let boundary = !after
                        .as_bytes()
                        .first()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
                    if boundary {
                        out.push_str(&line[..=hash]);
                        out.push_str(&line[hash + 1..i]);
                        out.push_str(PLAIN);
                        for _ in 0..PRAGMAS.len() - PLAIN.len() {
                            out.push(' ');
                        }
                        out.push_str(after);
                        changed = true;
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(source)
    }
}

struct MemoryIncludeHandler<'a> {
    ws: &'a UnityWorkspace,
    root_file: &'a Path,
    open_buffers: &'a HashMap<PathBuf, Arc<String>>,
    cache: &'a mut DxcIncludeCache,
    dir_stack: Vec<PathBuf>,
    visited_pragma_once: HashSet<PathBuf>,
    macros: Option<HashSet<String>>,
}

fn non_ident(c: char) -> bool {
    !c.is_ascii_alphanumeric() && c != '_'
}

// Conservatively include inactive definitions and later undefs. An ambiguous
// directive disables the shortcut for the whole job, including its headers.
fn record_macros(slot: &mut Option<HashSet<String>>, source: &str) {
    let Some(names) = slot else { return };
    for (i, _) in source.match_indices('#') {
        let directive = source[i + 1..].trim_start();
        let tail = directive.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        if tail.starts_with('\\') || directive.starts_with("/*") {
            *slot = None;
            return;
        }
        let Some(rest) = directive.strip_prefix("define") else {
            continue;
        };
        let rest = rest.trim_start();
        let name = rest.split(non_ident).next().unwrap_or_default();
        if name.is_empty() || rest[name.len()..].starts_with('\\') || names.len() >= 8192 {
            *slot = None;
            return;
        }
        names.insert(name.to_owned());
    }
}

impl MemoryIncludeHandler<'_> {
    fn resolve_cached(&mut self, norm: &str) -> Option<PathBuf> {
        if self.cache.resolve_cache.len() >= 8192 {
            self.cache.resolve_cache.clear();
        }
        // 1. Absolute path (e.g. preamble includes)
        let as_path = Path::new(norm);
        if as_path.is_absolute() {
            let key = (PathBuf::new(), norm.to_string());
            if let Some(hit) = self.cache.resolve_cache.get(&key) {
                return hit.clone();
            }
            let res = if as_path.is_file() {
                let p = normalize_path(as_path);
                Some(canonicalize_clean(&p))
            } else {
                None
            };
            self.cache.resolve_cache.insert(key, res.clone());
            return res;
        }

        // 2. Relative to current include directory stack (most recent first)
        for dir in self.dir_stack.iter().rev() {
            let key = (dir.clone(), norm.to_string());
            if let Some(hit) = self.cache.resolve_cache.get(&key) {
                if hit.is_some() {
                    return hit.clone();
                }
                continue;
            }
            let cand = normalize_path(&dir.join(norm));
            let res = if cand.is_file() {
                Some(canonicalize_clean(&cand))
            } else {
                None
            };
            self.cache.resolve_cache.insert(key, res.clone());
            if res.is_some() {
                return res;
            }
        }

        // 3. UnityWorkspace resolution (Packages/<pkg>, project root, Assets/, CGIncludes)
        let ws_key = (self.root_file.to_path_buf(), format!("ws:{norm}"));
        if let Some(hit) = self.cache.resolve_cache.get(&ws_key) {
            return hit.clone();
        }
        let res = self
            .ws
            .resolve_include(self.root_file, norm)
            .map(|p| canonicalize_clean(&p));
        self.cache.resolve_cache.insert(ws_key, res.clone());
        res
    }
}

impl hassle_rs::wrapper::DxcIncludeHandler for MemoryIncludeHandler<'_> {
    fn load_source(&mut self, filename: String) -> Option<String> {
        let norm = filename
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();

        let canon = self.resolve_cached(&norm)?;
        let content_arc = self
            .open_buffers
            .get(&canon)
            .cloned()
            .or_else(|| self.cache.read_file(&canon))?;

        if content_arc.contains("#pragma once") && !self.visited_pragma_once.insert(canon.clone()) {
            return Some(String::new());
        }
        if let Some(parent) = canon.parent() {
            if self.dir_stack.last().map(PathBuf::as_path) != Some(parent) {
                self.dir_stack.push(parent.to_path_buf());
            }
        }
        record_macros(&mut self.macros, &content_arc);
        let content = rewrite_include_with_pragmas(&content_arc);
        let filename = canon
            .to_string_lossy()
            .replace('\\', "/")
            .replace('"', "\\\"");
        Some(format!(
            "#line 1 \"{filename}\"\n{}",
            content.trim_start_matches('\u{feff}')
        ))
    }
}

#[test]
fn include_with_pragmas_is_rewritten_to_an_equal_length_include() {
    let source = "Shader \"x\"\n    #include_with_pragmas \"Keywords.hlsl\" // keep\n    #include \"Plain.hlsl\"\n";
    let rewritten = rewrite_include_with_pragmas(source);
    assert!(matches!(rewritten, Cow::Owned(_)));
    assert_eq!(rewritten.len(), source.len());
    assert_eq!(rewritten.lines().count(), source.lines().count());
    assert!(!rewritten.contains("include_with_pragmas"));
    let line = rewritten.lines().nth(1).unwrap();
    assert_eq!(line.len(), source.lines().nth(1).unwrap().len());
    assert!(line.starts_with("    #include "));
    assert!(line.ends_with("\"Keywords.hlsl\" // keep"));
    assert_eq!(rewritten.lines().nth(2), source.lines().nth(2));

    // `#` 与指令之间允许空白，首行的 UTF-8 BOM 不阻止改写。
    let spaced = "\u{feff}#  include_with_pragmas \"a.hlsl\"\n";
    let rewritten = rewrite_include_with_pragmas(spaced);
    assert_eq!(rewritten.len(), spaced.len());
    assert!(rewritten.starts_with("\u{feff}#  include "));
    assert!(!rewritten.contains("include_with_pragmas"));

    // 普通注释、其他指令以及更长的标识符保持原样且不分配。
    let plain = "// #include_with_pragmas\n#include \"a.hlsl\"\n#define include_with_pragmas 1\n#include_with_pragmas_x \"b\"\n";
    assert!(matches!(
        rewrite_include_with_pragmas(plain),
        Cow::Borrowed(_)
    ));
}

#[test]
fn diagnostics_reject_superseded_and_closed_jobs() {
    let latest = Arc::new(Mutex::new(HashMap::from([("a".into(), 2)])));
    assert!(is_stale(&latest, "a", 1));
    assert!(!is_stale(&latest, "a", 2));
    latest.lock().unwrap().remove("a");
    assert!(is_stale(&latest, "a", 2));
}

#[test]
fn macro_evidence_is_conservative() {
    let mut names = Some(HashSet::new());
    record_macros(
        &mut names,
        "# define input(x) x\n#undef input\n#if 0\n#define positionOS other\n#endif",
    );
    assert_eq!(
        names.unwrap(),
        HashSet::from(["input".into(), "positionOS".into()])
    );
    for source in [
        "#/**/define X 1",
        "#def\\\nine X 1",
        "#define /**/X 1",
        "#define pos\\\nitionOS x",
    ] {
        let mut names = Some(HashSet::new());
        record_macros(&mut names, source);
        assert!(names.is_none());
    }
}

#[test]
fn shaderlab_dxc_preserves_shared_order_scope_and_coordinates() {
    use crate::shaderlab::ShaderIndex;
    let ws = UnityWorkspace {
        root: PathBuf::from("/tmp"),
        unity_version: None,
        package_roots: HashMap::new(),
        dxc_library_dir: None,
        cg_includes_dir: None,
    };
    let path = Path::new("/tmp/Shared.shader");
    let src = r#"Shader "Test" {
CGINCLUDE
#define GLOBAL 1
ENDCG
SubShader {
HLSLINCLUDE
float sharedA;
ENDHLSL
Pass {
Name "Forward"
Stencil {
Pass Replace
}
HLSLPROGRAM
#pragma vertex Vert
float Vert() { return sharedA; }
ENDHLSL
}
}
SubShader {
Pass {
CGPROGRAM
#pragma vertex Other
float Other() { return sharedB; }
ENDCG
}
CGINCLUDE
float sharedB;
ENDCG
}
}"#;
    let mut index = ShaderIndex::default();
    for text in [src.to_string(), format!("\n{src}")] {
        index.update_file_canon(&ws, path, &text);
        let contexts = index.contexts_for_file(&ws, path);
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].pass_name, "Forward");
        for (ctx, own, other) in [
            (&contexts[0], "sharedA", "sharedB"),
            (&contexts[1], "sharedB", "sharedA"),
        ] {
            let ranges = index.shared_ranges(ctx);
            let (source, entry, _) =
                extract_shaderlab_block_for_dxc(&text, Some(ctx), &ranges).unwrap();
            let line = |needle: &str| text.lines().position(|l| l.contains(needle)).unwrap() + 1;
            let decl = format!("float {own};");
            assert_eq!(source,format!("#line {}\n#define GLOBAL 1\n#line {}\n{decl}\n#line {}\n\nfloat {entry}() {{ return {own}; }}\n",line("#define GLOBAL"),line(&decl),line(&format!("#pragma vertex {entry}"))));
            assert!(!source.contains(other));
        }
    }
}
