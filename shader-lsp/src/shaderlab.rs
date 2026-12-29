use crate::protocol::{Position, Range};
use crate::workspace::UnityWorkspace;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{fs, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShaderStageKind {
    Vertex,
    Fragment,
    Geometry,
    Hull,
    Domain,
    Compute,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryPoint {
    pub stage: ShaderStageKind,
    pub name: String,
    pub line: u32,
    pub start_char: u32,
    pub end_char: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeywordGroup {
    pub directive: String,
    pub local: bool,
    pub keywords: Vec<String>,
    pub has_underscore: bool,
}

impl KeywordGroup {
    /// Keywords that can be toggled in the UI (excluding `_`).
    pub fn selectable_keywords(&self) -> Vec<String> {
        self.keywords
            .iter()
            .filter(|k| !k.chars().all(|c| c == '_'))
            .cloned()
            .collect()
    }

    /// For multi-keyword groups without `_`, Unity implicitly enables the first keyword
    /// unless another keyword in the group is explicitly enabled.
    pub fn implicit_default(&self) -> Option<&str> {
        if !self.has_underscore && self.keywords.len() >= 2 {
            self.keywords.first().map(|s| s.as_str())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncludeRef {
    pub raw: String,
    pub with_pragmas: bool,
    pub line: u32,
    pub start_char: u32,
    pub end_char: u32,
    pub resolved: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ProgramBlock {
    pub occurrence: usize,
    pub subshader: usize,
    pub pass_name: String,
    pub start_line: u32,
    pub end_line: u32,
    pub is_shared_include_block: bool,
    pub target: u32,
    pub entry_points: Vec<EntryPoint>,
    pub keyword_groups: Vec<KeywordGroup>,
    pub includes: Vec<IncludeRef>,
    // Count preceding includes instead of storing volatile line numbers.
    directives: Vec<(usize, String, Option<i64>)>,
}

impl ProgramBlock {
    /// Structural comparison used to avoid full-workspace `rebuild_reverse_contexts`
    /// when a `.shader` edit only touches code/comments inside a Pass body.
    fn structural_eq(&self, other: &Self) -> bool {
        self.directives == other.directives
            && self.pass_name == other.pass_name
            && self.subshader == other.subshader
            && self.is_shared_include_block == other.is_shared_include_block
            && self.target == other.target
            && self.keyword_groups == other.keyword_groups
            && self.entry_points.len() == other.entry_points.len()
            && self
                .entry_points
                .iter()
                .zip(other.entry_points.iter())
                .all(|(a, b)| a.stage == b.stage && a.name == b.name)
            && includes_structural_eq(&self.includes, &other.includes)
    }
}

fn includes_structural_eq(a: &[IncludeRef], b: &[IncludeRef]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.raw == y.raw && x.with_pragmas == y.with_pragmas && x.resolved == y.resolved
        })
}

fn blocks_structural_eq(a: &[ProgramBlock], b: &[ProgramBlock]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.structural_eq(y))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShaderContext {
    pub id: String,
    pub label: String,
    pub shader_path: PathBuf,
    pub pass_name: String,
    pub block_start_line: u32,
    pub block_end_line: u32,
    pub target: u32,
    pub entry_points: Vec<EntryPoint>,
    pub keyword_groups: Vec<KeywordGroup>,
    pub preamble_includes: Vec<PathBuf>,
    #[serde(default)]
    pub host_macros: BTreeMap<String, Option<i64>>,
}

impl ShaderContext {
    pub fn all_keywords(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for g in &self.keyword_groups {
            for kw in g.selectable_keywords() {
                set.insert(kw);
            }
        }
        set.into_iter().collect()
    }

    /// Compute effective macro state (defined -> true, explicitly disabled -> false)
    /// given the user's enabled keyword set, respecting group mutual exclusion & implicit defaults.
    pub fn resolve_keyword_states(&self, user_enabled: &HashSet<String>) -> BTreeMap<String, bool> {
        let mut states: BTreeMap<String, bool> = BTreeMap::new();
        for g in &self.keyword_groups {
            let selectable = g.selectable_keywords();
            if selectable.is_empty() {
                continue;
            }
            // Pick highest-priority user-enabled keyword in this group (leftmost wins like Rider/Unity).
            let chosen = selectable.iter().find(|kw| user_enabled.contains(*kw));
            let active = match chosen {
                Some(kw) => Some(kw.as_str()),
                None => g.implicit_default(),
            };
            for kw in &selectable {
                let is_on = active == Some(kw.as_str());
                // If a keyword appears in multiple groups, enabled wins over disabled.
                let entry = states.entry(kw.clone()).or_insert(false);
                if is_on {
                    *entry = true;
                }
            }
        }
        // Any explicitly enabled user keyword not in declared groups is still respected.
        for kw in user_enabled {
            states.entry(kw.clone()).or_insert(true);
        }
        states
    }

    pub fn keyword_in_stage(&self, name: &str, stage: ShaderStageKind) -> bool {
        let mut declared = false;
        for group in &self.keyword_groups {
            if !group.keywords.iter().any(|k| k == name) {
                continue;
            }
            declared = true;
            let required = match group.directive.rsplit('_').next() {
                Some("vertex") => ShaderStageKind::Vertex,
                Some("fragment") => ShaderStageKind::Fragment,
                Some("geometry") => ShaderStageKind::Geometry,
                Some("hull") => ShaderStageKind::Hull,
                Some("domain") => ShaderStageKind::Domain,
                _ => return true,
            };
            if required == stage {
                return true;
            }
        }
        !declared
    }

    pub fn primary_entry(&self) -> Option<&EntryPoint> {
        self.entry_points
            .iter()
            .find(|e| e.stage == ShaderStageKind::Vertex)
            .or_else(|| {
                self.entry_points
                    .iter()
                    .find(|e| e.stage == ShaderStageKind::Compute)
            })
            .or_else(|| self.entry_points.first())
    }
}

#[derive(Debug, Default)]
pub struct ShaderIndex {
    pub open: Arc<HashMap<PathBuf, Arc<String>>>,
    /// .shader file -> parsed program blocks
    pub shader_blocks: HashMap<PathBuf, Vec<ProgramBlock>>,
    /// Any .shader / .hlsl / .cginc / .compute -> direct includes
    pub file_includes: HashMap<PathBuf, Vec<IncludeRef>>,
    /// Any .hlsl / .cginc / .hlsli -> direct pragma keyword groups declared inside it
    pub file_pragmas: HashMap<PathBuf, Vec<KeywordGroup>>,
    /// Any .hlsl / .cginc / .hlsli -> `#pragma vertex/fragment/...` entries declared inside it
    pub file_entries: HashMap<PathBuf, Vec<EntryPoint>>,
    /// Any .hlsl / .cginc / .hlsli -> highest `#pragma target` declared inside it
    pub file_targets: HashMap<PathBuf, u32>,
    /// Transitive destinations owned by each ShaderLab root.
    consumers: HashMap<PathBuf, HashSet<PathBuf>>,
    /// Header -> all consuming programs.
    pub reverse_contexts: HashMap<PathBuf, Vec<ShaderContext>>,
}

impl ShaderIndex {
    /// Shared ShaderLab source visible to this program, in declaration order.
    /// Read ranges from the current index so line-only edits cannot stale them.
    pub fn shared_ranges(&self, ctx: &ShaderContext) -> Vec<(u32, u32)> {
        let Some(blocks) = self.shader_blocks.get(&ctx.shader_path) else {
            return Vec::new();
        };
        let Some(program) = blocks
            .iter()
            .find(|b| !b.is_shared_include_block && b.start_line == ctx.block_start_line)
        else {
            return Vec::new();
        };
        blocks
            .iter()
            .filter(|b| {
                b.is_shared_include_block && (b.subshader == 0 || b.subshader == program.subshader)
            })
            .map(|b| (b.start_line, b.end_line))
            .collect()
    }

    pub fn read_source(&self, path: &Path, limit: usize) -> Option<Arc<String>> {
        if let Some(text) = self.open.get(path) {
            return (text.len() <= limit).then(|| Arc::clone(text));
        }
        if limit != usize::MAX {
            let meta = fs::metadata(path).ok()?;
            if !meta.is_file() || meta.len() > limit as u64 {
                return None;
            }
        }
        fs::read_to_string(path)
            .ok()
            .filter(|t| t.len() <= limit)
            .map(Arc::new)
    }

    pub fn depends_on(&self, path: &Path, changed: &Path) -> bool {
        let mut queue = vec![path];
        let mut seen = HashSet::new();
        while let Some(current) = queue.pop() {
            if !seen.insert(current) {
                continue;
            }
            if let Some(edges) = self.file_includes.get(current) {
                for target in edges.iter().filter_map(|e| e.resolved.as_deref()) {
                    if target == changed {
                        return true;
                    }
                    queue.push(target);
                }
            }
        }
        false
    }

    pub fn restore_disk(&mut self, ws: &UnityWorkspace, path: &Path) -> bool {
        Arc::make_mut(&mut self.open).remove(path);
        if let Ok(text) = fs::read_to_string(path) {
            return self.update_file_canon(ws, path, &text);
        }
        self.shader_blocks.remove(path);
        self.file_includes.remove(path);
        self.file_pragmas.remove(path);
        self.file_entries.remove(path);
        self.file_targets.remove(path);
        self.refresh_roots(ws, path);
        true
    }

    pub fn build(ws: &UnityWorkspace) -> Self {
        let mut idx = Self::default();
        let mut all_files = Vec::new();
        collect_shader_files(&ws.root.join("Assets"), &mut all_files);
        all_files.sort();

        for path in &all_files {
            if let Ok(text) = fs::read_to_string(path) {
                idx.index_file_canon(ws, path, &text);
            }
        }
        idx.rebuild_reverse_contexts(ws);
        idx
    }

    /// Update a single canonicalized file in the index. Returns `true` if structural metadata
    /// (passes/pragmas/includes/entry-points) changed and reverse contexts were rebuilt.
    pub fn update_file_canon(&mut self, ws: &UnityWorkspace, canon: &Path, text: &str) -> bool {
        let structural_changed = self.index_file_canon(ws, canon, text);
        if structural_changed {
            self.refresh_roots(ws, canon);
        }
        structural_changed
    }

    fn index_file_canon(&mut self, ws: &UnityWorkspace, canon: &Path, text: &str) -> bool {
        let ext = canon
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "shader" {
            let blocks = parse_shaderlab_blocks(ws, canon, text);
            let mut incs = Vec::new();
            for b in &blocks {
                incs.extend(b.includes.clone());
            }
            let structural_changed = self
                .shader_blocks
                .get(canon)
                .map(|old| !blocks_structural_eq(old, &blocks))
                .unwrap_or(true);
            self.shader_blocks.insert(canon.to_path_buf(), blocks);
            self.file_includes.insert(canon.to_path_buf(), incs);
            structural_changed
        } else {
            let (incs, kws, entries, target) = parse_hlsl_directives(ws, canon, text, 0);
            let incs_changed = self
                .file_includes
                .get(canon)
                .map(|old| !includes_structural_eq(old, &incs))
                .unwrap_or(true);
            let kws_changed = self
                .file_pragmas
                .get(canon)
                .map(|old| old != &kws)
                .unwrap_or(true);
            let entries_changed = self
                .file_entries
                .get(canon)
                .map(|old| old != &entries)
                .unwrap_or(true);
            let explicit_target = parse_unconditional_target(text);
            let target_changed = self.file_targets.get(canon) != explicit_target.as_ref();
            let mut structural_changed =
                incs_changed || kws_changed || entries_changed || target_changed;
            self.file_includes.insert(canon.to_path_buf(), incs.clone());
            self.file_pragmas.insert(canon.to_path_buf(), kws.clone());
            self.file_entries
                .insert(canon.to_path_buf(), entries.clone());
            match explicit_target {
                Some(found) => {
                    self.file_targets.insert(canon.to_path_buf(), found);
                }
                None => {
                    self.file_targets.remove(canon);
                }
            }
            if ext == "compute" {
                let block = ProgramBlock {
                    occurrence: 1,
                    subshader: 0,
                    pass_name: "Compute".to_string(),
                    start_line: 0,
                    end_line: text.lines().count().saturating_sub(1) as u32,
                    is_shared_include_block: false,
                    target,
                    entry_points: entries,
                    keyword_groups: kws,
                    directives: vec![],
                    includes: incs,
                };
                let new_blocks = vec![block];
                if self
                    .shader_blocks
                    .get(canon)
                    .map(|old| !blocks_structural_eq(old, &new_blocks))
                    .unwrap_or(true)
                {
                    structural_changed = true;
                }
                self.shader_blocks.insert(canon.to_path_buf(), new_blocks);
            }
            structural_changed
        }
    }

    fn ensure_hlsl_indexed(&mut self, ws: &UnityWorkspace, canon: &Path) {
        if self.file_includes.contains_key(canon) {
            return;
        }
        if let Some(text) = self.read_source(canon, usize::MAX) {
            self.index_file_canon(ws, canon, &text);
        }
    }

    pub fn rebuild_reverse_contexts(&mut self, ws: &UnityWorkspace) {
        self.reverse_contexts.clear();
        self.consumers.clear();
        self.attach_roots(ws, None);
    }

    // Use the old reverse edges before detaching them. An edited include can
    // disconnect a complete subtree, or introduce a cycle into another root.
    fn refresh_roots(&mut self, ws: &UnityWorkspace, path: &Path) {
        let mut roots: HashSet<_> = self
            .reverse_contexts
            .get(path)
            .into_iter()
            .flatten()
            .map(|c| c.shader_path.clone())
            .collect();
        if self.shader_blocks.contains_key(path) || self.consumers.contains_key(path) {
            roots.insert(path.to_path_buf());
        }
        if roots.is_empty() {
            return;
        }
        let touched: HashSet<_> = roots
            .iter()
            .filter_map(|root| self.consumers.remove(root))
            .flatten()
            .collect();
        for dest in touched {
            if let Some(list) = self.reverse_contexts.get_mut(&dest) {
                list.retain(|c| !roots.contains(&c.shader_path));
                if list.is_empty() {
                    self.reverse_contexts.remove(&dest);
                }
            }
        }
        self.attach_roots(ws, Some(&roots));
    }

    fn attach_roots(&mut self, ws: &UnityWorkspace, roots: Option<&HashSet<PathBuf>>) {
        let mut touched = HashSet::new();
        let paths: Vec<_> = match roots {
            Some(set) => set.iter().cloned().collect(),
            None => self.shader_blocks.keys().cloned().collect(),
        };
        for shader_path in paths {
            if !shader_path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("shader"))
            {
                continue;
            }
            let Some(blocks) = self.shader_blocks.get(&shader_path).cloned() else {
                continue;
            };
            let shader_name = shader_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Shader")
                .to_string();
            let rel_shader = ws.relative_display(&shader_path);

            // Collect SubShader-level HLSLINCLUDE / CGINCLUDE blocks
            let shared_blocks: Vec<&ProgramBlock> = blocks
                .iter()
                .filter(|b| b.is_shared_include_block)
                .collect();

            for block in blocks.iter().filter(|b| !b.is_shared_include_block) {
                let mut combined_includes: Vec<IncludeRef> = Vec::new();
                let mut combined_groups: Vec<KeywordGroup> = Vec::new();
                let mut combined_entries: Vec<EntryPoint> = Vec::new();
                let mut combined_target = block.target;
                let mut macros = BTreeMap::new();
                let mut events = Vec::new();
                let mut append = |b: &ProgramBlock, offset: usize| {
                    events.extend(
                        b.directives
                            .iter()
                            .map(|(i, k, v)| (i + offset, k.clone(), *v)),
                    );
                };

                for sb in &shared_blocks {
                    if sb.subshader == 0 || sb.subshader == block.subshader {
                        append(sb, combined_includes.len());
                        combined_includes.extend(sb.includes.clone());
                        combined_groups.extend(sb.keyword_groups.clone());
                    }
                }
                append(block, combined_includes.len());
                combined_includes.extend(block.includes.clone());
                combined_groups.extend(block.keyword_groups.clone());
                combined_entries.extend(block.entry_points.clone());

                // Collect pragmas from all `#include_with_pragmas` recursively
                let mut pragma_visited = HashSet::new();
                for inc in &combined_includes {
                    if inc.with_pragmas {
                        if let Some(target_path) = &inc.resolved {
                            self.collect_pragmas_recursive(
                                ws,
                                target_path,
                                &mut pragma_visited,
                                &mut combined_groups,
                                &mut combined_entries,
                                &mut combined_target,
                            );
                        }
                    }
                }

                // Walk include graph for this Pass block, tracking upstream sibling includes
                // that appeared BEFORE each direct include in the Pass block.
                let mut seen_for_block: HashSet<PathBuf> = HashSet::new();
                let mut preceding_includes: Vec<PathBuf> = Vec::new();

                let mut events = events.into_iter().peekable();
                for (n, inc) in combined_includes.iter().enumerate() {
                    while let Some((_, k, v)) = events.next_if(|(i, _, _)| *i <= n) {
                        macros.insert(k, v);
                    }
                    let Some(canon_target) = &inc.resolved else {
                        continue;
                    };

                    let ctx = ShaderContext {
                        id: format!("{}:{}:{}", rel_shader, block.pass_name, block.occurrence),
                        label: format!("{}:{}", shader_name, block.pass_name),
                        shader_path: shader_path.clone(),
                        pass_name: block.pass_name.clone(),
                        block_start_line: block.start_line,
                        block_end_line: block.end_line,
                        target: combined_target,
                        entry_points: combined_entries.clone(),
                        keyword_groups: combined_groups.clone(),
                        host_macros: macros.clone(),
                        preamble_includes: preceding_includes.clone(),
                    };

                    self.attach_context_recursive(ws, canon_target, &ctx, &mut seen_for_block);

                    // Record this include as a potential upstream preamble for later includes in the same Pass
                    if !inc.with_pragmas && !preceding_includes.contains(canon_target) {
                        preceding_includes.push(canon_target.clone());
                    }
                }
                touched.extend(seen_for_block.iter().cloned());
                self.consumers
                    .entry(shader_path.clone())
                    .or_default()
                    .extend(seen_for_block);
            }
        }

        // Deterministic sort of contexts per file
        for dest in touched {
            let Some(list) = self.reverse_contexts.get_mut(&dest) else {
                continue;
            };
            list.sort_by(|a, b| a.id.cmp(&b.id));
            list.dedup_by(|a, b| a.id == b.id);
        }
    }

    fn collect_pragmas_recursive(
        &mut self,
        ws: &UnityWorkspace,
        canon: &Path,
        visited: &mut HashSet<PathBuf>,
        out: &mut Vec<KeywordGroup>,
        entries: &mut Vec<EntryPoint>,
        target: &mut u32,
    ) {
        if !visited.insert(canon.to_path_buf()) {
            return;
        }
        self.ensure_hlsl_indexed(ws, canon);
        if let Some(kws) = self.file_pragmas.get(canon) {
            out.extend(kws.clone());
        }
        if let Some(found) = self.file_entries.get(canon) {
            for entry in found {
                if !entries
                    .iter()
                    .any(|e| e.name == entry.name && e.stage == entry.stage)
                {
                    entries.push(entry.clone());
                }
            }
        }
        if let Some(&found_target) = self.file_targets.get(canon) {
            *target = (*target).max(found_target);
        }
        let nested: Vec<PathBuf> = self
            .file_includes
            .get(canon)
            .map(|v| v.iter().filter_map(|i| i.resolved.clone()).collect())
            .unwrap_or_default();
        for p in nested {
            self.collect_pragmas_recursive(ws, &p, visited, out, entries, target);
        }
    }

    fn attach_context_recursive(
        &mut self,
        ws: &UnityWorkspace,
        canon: &Path,
        ctx: &ShaderContext,
        seen: &mut HashSet<PathBuf>,
    ) {
        if !seen.insert(canon.to_path_buf()) {
            return;
        }
        // Only index reverse contexts for files inside the project Assets/ or Packages/
        self.reverse_contexts
            .entry(canon.to_path_buf())
            .or_default()
            .push(ctx.clone());

        // Only recurse into project-local Assets/ files to avoid scanning all of URP PackageCache
        if !canon.starts_with(ws.root.join("Assets")) {
            return;
        }
        self.ensure_hlsl_indexed(ws, canon);
        let children: Vec<PathBuf> = self
            .file_includes
            .get(canon)
            .map(|v| v.iter().filter_map(|i| i.resolved.clone()).collect())
            .unwrap_or_default();
        for child in children {
            self.attach_context_recursive(ws, &child, ctx, seen);
        }
    }

    /// Return all ShaderContexts for a file.
    /// - For a `.shader` file, each non-shared Pass block is a context.
    /// - For a `.hlsl`/`.cginc` file, returns all upstream Pass contexts that include it.
    pub fn contexts_for_file(&mut self, ws: &UnityWorkspace, path: &Path) -> Vec<ShaderContext> {
        let canon = if self.shader_blocks.contains_key(path)
            || self.reverse_contexts.contains_key(path)
            || self.file_includes.contains_key(path)
        {
            path.to_path_buf()
        } else {
            crate::workspace::canonicalize_clean(path)
        };
        let ext = canon
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "shader" || ext == "compute" {
            let mut out = Vec::new();
            let Some(blocks) = self.shader_blocks.get(&canon).cloned() else {
                return out;
            };
            let shader_name = canon
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Shader")
                .to_string();
            let rel = ws.relative_display(&canon);
            let shared: Vec<&ProgramBlock> = blocks
                .iter()
                .filter(|b| b.is_shared_include_block)
                .collect();

            for b in blocks.iter().filter(|b| !b.is_shared_include_block) {
                let mut kws = Vec::new();
                let mut ctx_entries = b.entry_points.clone();
                let mut ctx_target = b.target;
                let mut combined_includes: Vec<IncludeRef> = Vec::new();
                for sb in &shared {
                    if sb.subshader == 0 || sb.subshader == b.subshader {
                        kws.extend(sb.keyword_groups.clone());
                        combined_includes.extend(sb.includes.clone());
                    }
                }
                kws.extend(b.keyword_groups.clone());
                combined_includes.extend(b.includes.clone());
                // Merge pragmas from every `#include_with_pragmas` chain, including nested
                // directives inside the referenced headers (lazily indexing them on demand).
                let mut pragma_visited = HashSet::new();
                for inc in &combined_includes {
                    if inc.with_pragmas {
                        if let Some(cp) = &inc.resolved {
                            self.collect_pragmas_recursive(
                                ws,
                                cp,
                                &mut pragma_visited,
                                &mut kws,
                                &mut ctx_entries,
                                &mut ctx_target,
                            );
                        }
                    }
                }
                out.push(ShaderContext {
                    id: format!("{}:{}:{}", rel, b.pass_name, b.occurrence),
                    label: format!("{}:{}", shader_name, b.pass_name),
                    shader_path: canon.clone(),
                    pass_name: b.pass_name.clone(),
                    block_start_line: b.start_line,
                    block_end_line: b.end_line,
                    target: ctx_target,
                    entry_points: ctx_entries,
                    keyword_groups: kws,
                    host_macros: BTreeMap::new(),
                    preamble_includes: Vec::new(),
                });
            }
            return out;
        }

        let mut contexts = self
            .reverse_contexts
            .get(&canon)
            .cloned()
            .unwrap_or_default();
        // A line-only edit does not change the reverse graph. Refresh source coordinates lazily.
        for ctx in &mut contexts {
            if let Some(block) = self.shader_blocks.get(&ctx.shader_path).and_then(|blocks| {
                blocks.iter().find(|b| {
                    !b.is_shared_include_block
                        && b.pass_name == ctx.pass_name
                        && ctx
                            .id
                            .rsplit(':')
                            .next()
                            .and_then(|v| v.parse::<usize>().ok())
                            == Some(b.occurrence)
                })
            }) {
                ctx.block_start_line = block.start_line;
                ctx.block_end_line = block.end_line;
            }
        }
        contexts
    }

    pub fn includes_for_file(&self, path: &Path) -> Vec<IncludeRef> {
        if let Some(v) = self.file_includes.get(path) {
            return v.clone();
        }
        let canon = crate::workspace::canonicalize_clean(path);
        self.file_includes.get(&canon).cloned().unwrap_or_default()
    }

    /// Find an entry point definition (`#pragma vertex/fragment/kernel <name>`) under cursor.
    pub fn find_pragma_entry_at(&self, path: &Path, pos: Position) -> Option<EntryPoint> {
        let matches = |e: &EntryPoint| {
            e.line == pos.line && pos.character >= e.start_char && pos.character <= e.end_char
        };
        let canon = crate::workspace::canonicalize_clean(path);
        let blocks = self
            .shader_blocks
            .get(path)
            .or_else(|| self.shader_blocks.get(&canon));
        if let Some(blocks) = blocks {
            for b in blocks {
                if let Some(entry) = b.entry_points.iter().find(|e| matches(e)) {
                    return Some(entry.clone());
                }
            }
        }
        let entries = self
            .file_entries
            .get(path)
            .or_else(|| self.file_entries.get(&canon));
        if let Some(entries) = entries {
            if let Some(entry) = entries.iter().find(|e| matches(e)) {
                return Some(entry.clone());
            }
        }
        None
    }

    /// Collect candidate HLSL function definitions in `from_path` and its direct/transitive
    /// included project files (for `#pragma vertex/fragment/kernel` completion).
    pub fn collect_candidate_functions(
        &self,
        from_path: &Path,
        from_text: &str,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let self_label = from_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("current")
            .to_string();
        for name in extract_function_names(from_text) {
            if seen_names.insert(name.clone()) {
                out.push((name, self_label.clone()));
            }
        }
        let mut visited: HashSet<PathBuf> = HashSet::new();
        let mut queue: Vec<PathBuf> = self
            .includes_for_file(from_path)
            .into_iter()
            .filter_map(|i| i.resolved)
            .collect();
        while let Some(p) = queue.pop() {
            if !visited.insert(p.clone()) {
                continue;
            }
            // Skip massive PackageCache/CGIncludes headers to keep `#pragma vertex` crisp and instant
            let s = p.to_string_lossy();
            if s.contains("/Library/PackageCache/") || s.contains("/CGIncludes/") {
                continue;
            }
            let file_label = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("include")
                .to_string();
            if let Some(text) = self.read_source(&p, usize::MAX) {
                for name in extract_function_names(&text) {
                    if seen_names.insert(name.clone()) {
                        out.push((name, file_label.clone()));
                    }
                }
            }
            if let Some(nested) = self.file_includes.get(&p) {
                for inc in nested {
                    if let Some(rp) = &inc.resolved {
                        queue.push(rp.clone());
                    }
                }
            }
        }
        out
    }

    /// A cold pragma jump can avoid binding the program when a direct header
    /// has a single unconditional definition. Ambiguity goes to Guarded.
    pub fn direct_entry(
        &self,
        path: &Path,
        source: &str,
        entry: &EntryPoint,
    ) -> Option<(PathBuf, Range)> {
        let blocks = self.shader_blocks.get(path)?;
        let program = blocks.iter().find(|b| {
            !b.is_shared_include_block && b.start_line < entry.line && entry.line < b.end_line
        })?;
        let mut found = None;
        let mut visited = HashSet::new();
        let mut pending = vec![];
        let mut host = String::new();
        for b in blocks.iter().filter(|b| {
            b.start_line == program.start_line
                || b.is_shared_include_block
                    && (b.subshader == 0 || b.subshader == program.subshader)
        }) {
            for line in source
                .lines()
                .skip(b.start_line as usize + 1)
                .take((b.end_line - b.start_line).saturating_sub(1) as usize)
            {
                let code = strip_line_comment(line).trim();
                if code.starts_with('#') && code[1..].trim_start().starts_with("if")
                    || code.contains("/*")
                    || code.ends_with('\\')
                {
                    return None;
                }
                host.push_str(code);
                host.push('\n');
            }
            for inc in &b.includes {
                pending.push((inc.resolved.as_ref()?, true));
            }
        }
        if host.matches(&entry.name).count() != 1 {
            return None;
        }
        let mut budget = 4 * 1024 * 1024;
        while let Some((file, direct)) = pending.pop() {
            if !visited.insert(file) {
                continue;
            }
            if visited.len() > 128 {
                return None;
            }
            let text = self.read_source(file, budget)?;
            budget -= text.len();
            if text.contains(&entry.name) {
                if !direct || found.is_some() || text.matches(&entry.name).count() != 1 {
                    return None;
                }
                let range = unconditional_entry(&text, &entry.name, &host)?;
                found = Some((file.clone(), range));
            }
            if let Some(includes) = self.file_includes.get(file) {
                for inc in includes {
                    if let Some(child) = &inc.resolved {
                        pending.push((child, false));
                    }
                }
            }
        }
        found
    }

    /// Restrict the lexical fallback to the calling program and its shared blocks.
    pub fn locate_function_definition(
        &self,
        ws: &UnityWorkspace,
        from_path: &Path,
        from_text: &str,
        entry: &EntryPoint,
    ) -> Option<(PathBuf, Range)> {
        let func_name = &entry.name;
        let scoped;
        let from_text = if from_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("shader"))
        {
            let blocks = self.shader_blocks.get(from_path)?;
            let program = blocks.iter().find(|b| {
                !b.is_shared_include_block && b.start_line < entry.line && entry.line < b.end_line
            })?;
            let mut text = String::new();
            for (i, line) in from_text.lines().enumerate() {
                let i = i as u32;
                if blocks.iter().any(|b| {
                    b.start_line < i
                        && i < b.end_line
                        && (b.start_line == program.start_line
                            || (b.is_shared_include_block
                                && (b.subshader == 0 || b.subshader == program.subshader)))
                }) {
                    text.push_str(line);
                }
                text.push('\n');
            }
            scoped = text;
            &scoped
        } else {
            from_text
        };
        if let Some(r) = find_function_def_in_text(from_text, func_name) {
            let canon = crate::workspace::canonicalize_clean(from_path);
            return Some((canon, r));
        }
        let mut visited = HashSet::new();
        let mut queue: Vec<PathBuf> = parse_hlsl_directives(ws, from_path, from_text, 0)
            .0
            .into_iter()
            .filter_map(|i| i.resolved)
            .collect();
        while let Some(p) = queue.pop() {
            let canon = crate::workspace::canonicalize_clean(&p);
            if !visited.insert(canon.clone()) {
                continue;
            }
            if let Some(text) = self.read_source(&canon, usize::MAX) {
                if let Some(r) = find_function_def_in_text(&text, func_name) {
                    return Some((canon, r));
                }
                let (nested, _, _, _) = parse_hlsl_directives(ws, &canon, &text, 0);
                for inc in nested {
                    if let Some(rp) = inc.resolved {
                        queue.push(rp);
                    }
                }
            }
        }
        None
    }
}

fn collect_shader_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with('.') {
                continue;
            }
            collect_shader_files(&path, out);
        } else if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "shader" | "hlsl" | "cginc" | "hlsli" | "hlslinc" | "compute"
            ) {
                out.push(crate::workspace::canonicalize_clean(&path));
            }
        }
    }
}

// Only literal, unconditional host directives are safe to project. The full
// compiler and Guarded still execute the original source, including conditions.
fn host_directives(
    body: &str,
    base: u32,
    includes: &[IncludeRef],
) -> Vec<(usize, String, Option<i64>)> {
    let mut result = Vec::new();
    let mut depth = 0usize;
    let mut comment = false;
    for (n, line) in body.lines().enumerate() {
        let code = crate::preprocessor::strip_comments_preserving_state(line, &mut comment);
        let Some(rest) = code.trim_start().strip_prefix('#') else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let op = words.next();
        match op {
            Some("if" | "ifdef" | "ifndef") => depth += 1,
            Some("endif") => depth = depth.saturating_sub(1),
            Some("define" | "undef") if depth == 0 => {
                let Some(name) = words.next() else { continue };
                if name.contains('(') {
                    continue;
                }
                let value = if op == Some("undef") {
                    None
                } else {
                    let Ok(v) = words.next().unwrap_or("1").parse::<i64>() else {
                        continue;
                    };
                    if words.next().is_some() {
                        continue;
                    }
                    Some(v)
                };
                let pos = includes.partition_point(|i| i.line < base + n as u32);
                result.push((pos, name.to_string(), value));
            }
            _ => {}
        }
    }
    result
}

pub fn parse_shaderlab_blocks(
    ws: &UnityWorkspace,
    shader_path: &Path,
    text: &str,
) -> Vec<ProgramBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut occurrences = HashMap::<String, usize>::new();
    let mut subshader = 0;
    let mut current_pass_name = String::from("Pass");
    let mut pass_index = 0usize;
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = strip_line_comment(lines[i]).trim();
        if trimmed.starts_with("SubShader") {
            subshader += 1;
        }
        // Stencil's "Pass Replace"/"Pass Keep" is not a render pass.
        if trimmed.strip_prefix("Pass").is_some_and(|rest| {
            let rest = rest.trim_start();
            rest.is_empty() || rest.starts_with('{')
        }) {
            pass_index += 1;
            current_pass_name = format!("Pass{pass_index}");
        }
        if let Some(name) = parse_pass_name(trimmed) {
            current_pass_name = name;
        }

        let is_hlsl_prog = trimmed == "HLSLPROGRAM" || trimmed == "CGPROGRAM";
        let is_hlsl_inc = trimmed == "HLSLINCLUDE" || trimmed == "CGINCLUDE";
        if is_hlsl_prog || is_hlsl_inc {
            let end_marker = if trimmed.starts_with("HLSL") {
                "ENDHLSL"
            } else {
                "ENDCG"
            };
            let start_line = i as u32;
            let mut j = i + 1;
            let mut body = String::new();
            while j < lines.len() {
                if strip_line_comment(lines[j]).trim() == end_marker {
                    break;
                }
                body.push_str(lines[j]);
                body.push('\n');
                j += 1;
            }
            let end_line = j.min(lines.len().saturating_sub(1)) as u32;
            let (includes, keyword_groups, entry_points, target) =
                parse_hlsl_directives(ws, shader_path, &body, start_line + 1);
            let occurrence = occurrences.entry(current_pass_name.clone()).or_default();
            if !is_hlsl_inc {
                *occurrence += 1;
            }
            blocks.push(ProgramBlock {
                subshader,
                occurrence: *occurrence,
                pass_name: if is_hlsl_inc {
                    "HLSLINCLUDE".to_string()
                } else {
                    current_pass_name.clone()
                },
                start_line,
                end_line,
                is_shared_include_block: is_hlsl_inc,
                target,
                entry_points,
                keyword_groups,
                directives: host_directives(&body, start_line + 1, &includes),
                includes,
            });
            i = j + 1;
            continue;
        }
        i += 1;
    }
    blocks
}

fn parse_pass_name(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("Name")?;
    let rest = rest.trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let after_open = &rest[1..];
    let close = after_open.find('"')?;
    Some(after_open[..close].to_string())
}

pub fn parse_hlsl_directives(
    ws: &UnityWorkspace,
    file_path: &Path,
    text: &str,
    base_line: u32,
) -> (Vec<IncludeRef>, Vec<KeywordGroup>, Vec<EntryPoint>, u32) {
    let mut includes = Vec::new();
    let mut groups = Vec::new();
    let mut entries = Vec::new();
    let mut target = 30u32;

    let mut comment = false;
    for (rel_idx, raw_line) in text.lines().enumerate() {
        let line_no = base_line + rel_idx as u32;
        let code = crate::preprocessor::strip_comments_preserving_state(raw_line, &mut comment);
        let trimmed = code.trim();
        if !trimmed.starts_with('#') {
            continue;
        }
        let after_hash = trimmed[1..].trim_start();

        if let Some(rest) = after_hash
            .strip_prefix("include_with_pragmas")
            .or_else(|| after_hash.strip_prefix("include"))
        {
            let with_pragmas = after_hash.starts_with("include_with_pragmas");
            // Ensure word boundary after directive
            if rest.is_empty()
                || !rest.starts_with(|c: char| c.is_whitespace() || c == '"' || c == '<')
            {
                continue;
            }
            if let Some((spec, s_col, e_col)) = extract_include_span(raw_line) {
                let resolved = ws
                    .resolve_include(file_path, &spec)
                    .map(|p| crate::workspace::canonicalize_clean(&p));
                includes.push(IncludeRef {
                    raw: spec,
                    with_pragmas,
                    line: line_no,
                    start_char: s_col,
                    end_char: e_col,
                    resolved,
                });
            }
        } else if let Some(rest) = after_hash.strip_prefix("pragma") {
            if !rest.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if tokens.is_empty() {
                continue;
            }
            match tokens[0] {
                "vertex" | "fragment" | "geometry" | "hull" | "domain" | "kernel" => {
                    if let Some(&fn_name) = tokens.get(1) {
                        let stage = match tokens[0] {
                            "vertex" => ShaderStageKind::Vertex,
                            "fragment" => ShaderStageKind::Fragment,
                            "geometry" => ShaderStageKind::Geometry,
                            "hull" => ShaderStageKind::Hull,
                            "domain" => ShaderStageKind::Domain,
                            _ => ShaderStageKind::Compute,
                        };
                        let start_char = strip_line_comment(raw_line)
                            .rfind(fn_name)
                            .map(|b| raw_line[..b].encode_utf16().count() as u32)
                            .unwrap_or(0);
                        let end_char = start_char + fn_name.encode_utf16().count() as u32;
                        entries.push(EntryPoint {
                            stage,
                            name: fn_name.to_string(),
                            line: line_no,
                            start_char,
                            end_char,
                        });
                    }
                }
                "target" => {
                    if let Some(&ver) = tokens.get(1) {
                        if let Some(t) = parse_shader_target(ver) {
                            target = t;
                        }
                    }
                }
                dir if tokens.len() >= 2
                    && (dir.starts_with("shader_feature") || dir.starts_with("multi_compile")) =>
                {
                    // Skip built-in multi_compile_fog / multi_compile_instancing / etc. unless explicit tokens exist
                    let kws: Vec<String> = tokens[1..].iter().map(|s| s.to_string()).collect();
                    let has_underscore =
                        kws.len() == 1 || kws.iter().any(|k| k.chars().all(|c| c == '_'));
                    groups.push(KeywordGroup {
                        directive: dir.to_string(),
                        local: dir.contains("_local"),
                        keywords: kws,
                        has_underscore,
                    });
                }
                _ => {}
            }
        }
    }

    (includes, groups, entries, target)
}

fn parse_shader_target(ver: &str) -> Option<u32> {
    let parts: Vec<&str> = ver.split('.').collect();
    if parts.len() == 2 {
        let major: u32 = parts[0].parse().ok()?;
        let minor: u32 = parts[1].parse().ok()?;
        Some(major * 10 + minor)
    } else {
        ver.parse::<u32>().ok().map(|m| m * 10)
    }
}

/// 返回文件中最后一个无关键字的 `#pragma target N`；带关键字的条件 target 只影响
/// 该关键字的变体，不作为基础 target 合并进上下文。
fn parse_unconditional_target(text: &str) -> Option<u32> {
    let mut found = None;
    let mut comment = false;
    for raw_line in text.lines() {
        let code = crate::preprocessor::strip_comments_preserving_state(raw_line, &mut comment);
        let trimmed = code.trim();
        let Some(after_hash) = trimmed.strip_prefix('#') else {
            continue;
        };
        let Some(rest) = after_hash.trim_start().strip_prefix("pragma") else {
            continue;
        };
        if !rest.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() == 2 && tokens[0] == "target" {
            if let Some(parsed) = parse_shader_target(tokens[1]) {
                found = Some(parsed);
            }
        }
    }
    found
}

fn extract_include_span(raw_line: &str) -> Option<(String, u32, u32)> {
    let open = raw_line.find('"').or_else(|| raw_line.find('<'))?;
    let close_ch = if raw_line.as_bytes()[open] == b'"' {
        '"'
    } else {
        '>'
    };
    let rest = &raw_line[open + 1..];
    let rel_close = rest.find(close_ch)?;
    let spec = rest[..rel_close].to_string();
    let start_char = raw_line[..open + 1].encode_utf16().count() as u32;
    let end_char = start_char + spec.encode_utf16().count() as u32;
    Some((spec, start_char, end_char))
}

fn strip_line_comment(line: &str) -> &str {
    if let Some(pos) = line.find("//") {
        &line[..pos]
    } else {
        line
    }
}

fn extract_function_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut brace_depth = 0i32;
    for raw in text.lines() {
        let code = strip_line_comment(raw);
        let trimmed = code.trim();
        if brace_depth == 0
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && !trimmed.ends_with(';')
        {
            if let Some(open) = trimmed.find('(') {
                let head = trimmed[..open].trim();
                let toks: Vec<&str> = head.split_whitespace().collect();
                if toks.len() >= 2 {
                    let name = toks[toks.len() - 1];
                    if !name.is_empty()
                        && (name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_')
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        && !matches!(
                            name,
                            "if" | "for"
                                | "while"
                                | "switch"
                                | "CBUFFER_START"
                                | "Shader"
                                | "SubShader"
                                | "Pass"
                        )
                    {
                        out.push(name.to_string());
                    }
                }
            }
        }
        for ch in code.chars() {
            if ch == '{' {
                brace_depth += 1;
            } else if ch == '}' {
                brace_depth = (brace_depth - 1).max(0);
            }
        }
    }
    out
}

fn unconditional_entry(text: &str, name: &str, host: &str) -> Option<Range> {
    let range = find_function_def_in_text(text, name)?;
    let mut lines = text
        .lines()
        .map(strip_line_comment)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let guard = lines.next()?.strip_prefix("#ifndef ")?.trim();
    if lines.next()?.strip_prefix("#define ")?.trim() != guard
        || host.contains(guard)
        || text.contains("/*")
        || text.contains("\\\n")
        || text.contains("\\\r")
    {
        return None;
    }
    let mut depth = 0usize;
    for (i, line) in text.lines().enumerate() {
        let code = strip_line_comment(line).trim();
        if i == range.start.line as usize {
            let prefix = code.split_once(name)?.0.trim();
            if depth != 1
                || prefix.is_empty()
                || !prefix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                || !code.ends_with(')')
                || !text.lines().nth(i + 1)?.trim().starts_with('{')
            {
                return None;
            }
            return Some(range);
        }
        if let Some(d) = code.strip_prefix('#').map(str::trim_start) {
            if d.starts_with("if") {
                depth += 1;
            }
            if d.starts_with("endif") {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return None;
                }
            }
            if depth == 1 && d.starts_with("el") {
                return None;
            }
        }
    }
    None
}

/// Locate a C/HLSL function definition header matching `func_name(...)` (not a call or pragma).
pub fn find_function_def_in_text(text: &str, func_name: &str) -> Option<Range> {
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let code = strip_line_comment(line);
        let trimmed = code.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("return ") {
            continue;
        }
        // Match word `func_name` followed by optional whitespace and `(`
        let mut search_from = 0;
        while let Some(rel) = code[search_from..].find(func_name) {
            let pos = search_from + rel;
            search_from = pos + func_name.len();
            let before_ok = pos == 0
                || !code.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && code.as_bytes()[pos - 1] != b'_';
            if !before_ok {
                continue;
            }
            let after = code[pos + func_name.len()..].trim_start();
            if !after.starts_with('(') {
                continue;
            }
            // Must have a return type token before the function name on this line
            let prefix = code[..pos].trim();
            if prefix.is_empty()
                || prefix.ends_with('=')
                || prefix.ends_with('.')
                || prefix.ends_with("->")
                || prefix.ends_with('(')
                || prefix.ends_with(',')
            {
                continue;
            }
            // Skip forward declarations ending in `;` unless no body found
            if trimmed.ends_with(';') {
                continue;
            }
            let start_char = line[..pos].encode_utf16().count() as u32;
            let end_char = start_char + func_name.encode_utf16().count() as u32;
            return Some(Range::new(idx as u32, start_char, idx as u32, end_char));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_macro_order_stage_and_incremental_edges() {
        let root = std::env::temp_dir().join(format!("winc-edge-{}", std::process::id()));
        let assets = root.join("Assets");
        fs::create_dir_all(&assets).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let assets = root.join("Assets");
        let ws = UnityWorkspace {
            root: root.clone(),
            unity_version: None,
            package_roots: HashMap::new(),
            dxc_library_dir: None,
            cg_includes_dir: None,
        };
        let header = assets.join("Target.hlsl");
        let other = assets.join("Other.hlsl");
        fs::write(&header, "").unwrap();
        fs::write(&other, "").unwrap();
        let shader = assets.join("Host.shader");
        let source = r#"Shader "Sample" {
SubShader {
HLSLINCLUDE
#define FIRST 2
ENDHLSL
Pass {
HLSLPROGRAM
#pragma vertex V
#pragma multi_compile_fragment _ F
/*
#pragma fragment Fake
#include "Other.hlsl"
*/
#define BEFORE 1
#include "Target.hlsl"
#undef FIRST
#define AFTER 1
#include "Other.hlsl"
ENDHLSL
}
}
}"#;
        let mut index = ShaderIndex::default();
        index.update_file_canon(&ws, &shader, source);
        let ctx = index.contexts_for_file(&ws, &header).pop().unwrap();
        assert_eq!(ctx.entry_points.len(), 1);
        assert!(ctx.keyword_in_stage("F", ShaderStageKind::Fragment));
        assert!(!ctx.keyword_in_stage("F", ShaderStageKind::Vertex));
        assert_eq!(ctx.host_macros["FIRST"], Some(2));
        assert_eq!(ctx.host_macros["BEFORE"], Some(1));
        assert!(!ctx.host_macros.contains_key("AFTER"));
        assert_eq!(
            index.contexts_for_file(&ws, &other)[0].host_macros["FIRST"],
            None
        );
        assert!(index.update_file_canon(&ws, &shader, &source.replace("BEFORE 1", "BEFORE 0")));
        assert_eq!(
            index.contexts_for_file(&ws, &header)[0].host_macros["BEFORE"],
            Some(0)
        );
        index.update_file_canon(&ws, &shader, &source.replace("Target.hlsl", "Other.hlsl"));
        assert!(index.contexts_for_file(&ws, &header).is_empty());
        assert_eq!(index.contexts_for_file(&ws, &other).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cold_entry_requires_unconditional_definition() {
        let source = "#ifndef GUARD\n#define GUARD\nfloat Vert(float v)\n{ return v; }\n#endif";
        assert_eq!(
            unconditional_entry(source, "Vert", "").unwrap().start.line,
            2
        );
        assert!(unconditional_entry(source, "Vert", "#define GUARD").is_none());
        let variant = source.replace("float Vert", "#if USE_A\nfloat Vert");
        assert!(unconditional_entry(&variant, "Vert", "").is_none());
        assert!(
            unconditional_entry(&source.replace("float Vert", "// float Vert"), "Vert", "")
                .is_none()
        );
    }

    #[test]
    fn entry_fallback_excludes_other_passes() {
        let ws = UnityWorkspace {
            root: PathBuf::from("/tmp"),
            unity_version: None,
            package_roots: HashMap::new(),
            dxc_library_dir: None,
            cg_includes_dir: None,
        };
        let path = PathBuf::from("/tmp/Fallback.shader");
        let src = "HLSLPROGRAM\nfloat Vert() { return 1; }\nENDHLSL\nHLSLPROGRAM\n#pragma vertex Vert\nfloat Vert() { return 2; }\nENDHLSL";
        let mut index = ShaderIndex::default();
        index.update_file_canon(&ws, &path, src);
        let ep = &index.shader_blocks[&path][1].entry_points[0];
        let target = index
            .locate_function_definition(&ws, &path, src, ep)
            .unwrap();
        assert_eq!(target.1.start.line, 5);
        let incomplete = src.replace("float Vert() { return 2; }", "");
        assert!(index
            .locate_function_definition(&ws, &path, &incomplete, ep)
            .is_none());
    }

    #[test]
    fn parses_pragma_groups_and_entries() {
        let ws = UnityWorkspace {
            root: PathBuf::from("/tmp"),
            unity_version: None,
            package_roots: HashMap::new(),
            dxc_library_dir: None,
            cg_includes_dir: None,
        };
        let src = r#"
Shader "Test/Demo" {
    SubShader {
        Pass {
            Name "DepthOnly"
            HLSLPROGRAM
            #pragma target 2.0
            #pragma vertex DepthOnlyVertex
            #pragma fragment DepthOnlyFragment
            #pragma shader_feature_local _ALPHATEST_ON
            #pragma multi_compile _A _B
            #include "LitInput.hlsl"
            #include_with_pragmas "CommonKeywords.hlsl"
            ENDHLSL
        }
    }
}
"#;
        let blocks = parse_shaderlab_blocks(&ws, Path::new("/tmp/Demo.shader"), src);
        assert_eq!(blocks.len(), 1);
        let b = &blocks[0];
        assert_eq!(b.pass_name, "DepthOnly");
        assert_eq!(b.target, 20);
        assert_eq!(b.entry_points.len(), 2);
        assert_eq!(b.entry_points[0].name, "DepthOnlyVertex");
        assert_eq!(b.keyword_groups.len(), 2);
        assert!(b.keyword_groups[0].has_underscore);
        assert!(!b.keyword_groups[1].has_underscore);
        assert_eq!(b.keyword_groups[1].implicit_default(), Some("_A"));
        assert_eq!(b.includes.len(), 2);
        assert!(!b.includes[0].with_pragmas);
        assert!(b.includes[1].with_pragmas);
    }

    #[test]
    fn skips_reverse_context_rebuild_on_body_only_edit() {
        let ws = UnityWorkspace {
            root: PathBuf::from("/tmp"),
            unity_version: None,
            package_roots: HashMap::new(),
            dxc_library_dir: None,
            cg_includes_dir: None,
        };
        let path = PathBuf::from("/tmp/NoRebuildDemo.shader");
        let v1 = r#"
Shader "Test/Demo" {
    SubShader {
        Pass {
            Name "DepthOnly"
            HLSLPROGRAM
            #pragma vertex V
            #pragma shader_feature_local _ALPHATEST_ON
            float4 V(float4 p : POSITION) : SV_POSITION { return p; }
            ENDHLSL
        }
    }
}
"#;
        let v2_body_only = v1.replace("return p;", "// comment edit\n            return p;");
        let v3_pragma_changed = v1.replace("_ALPHATEST_ON", "_ALPHATEST_ON _EXTRA");

        let mut idx = ShaderIndex::default();
        assert!(idx.update_file_canon(&ws, &path, v1));
        assert!(!idx.update_file_canon(&ws, &path, &v2_body_only));
        assert!(idx.update_file_canon(&ws, &path, &v3_pragma_changed));
    }

    #[test]
    fn contexts_collect_nested_include_with_pragmas_keywords() {
        let root = std::env::temp_dir().join(format!("winc-shader-pragmas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let assets = root.join("Assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(
            assets.join("Inner.hlsl"),
            "#pragma multi_compile _ INNER_KEYWORD\n#pragma fragment InnerFrag\n",
        )
        .unwrap();
        let outer = "#pragma target 4.5\n#pragma shader_feature_local OUTER_KEYWORD\n#pragma vertex OuterVert\n#include_with_pragmas \"Inner.hlsl\"\n";
        std::fs::write(assets.join("Outer.hlsl"), outer).unwrap();
        let shader = r#"
Shader "Test/Demo" {
    SubShader {
        Pass {
            Name "Forward"
            HLSLPROGRAM
            #pragma vertex V
            #pragma fragment F
            #include_with_pragmas "Outer.hlsl"
            ENDHLSL
        }
    }
}
"#;
        let shader_path = assets.join("Demo.shader");
        std::fs::write(&shader_path, shader).unwrap();
        let ws = UnityWorkspace {
            root: root.clone(),
            unity_version: None,
            package_roots: HashMap::new(),
            dxc_library_dir: None,
            cg_includes_dir: None,
        };
        let mut idx = ShaderIndex::build(&ws);
        let canon = crate::workspace::canonicalize_clean(&shader_path);
        let ctxs = idx.contexts_for_file(&ws, &canon);
        assert_eq!(ctxs.len(), 1);
        let keywords = ctxs[0].all_keywords();
        assert!(
            keywords.contains(&"OUTER_KEYWORD".to_string()),
            "{keywords:?}"
        );
        assert!(
            keywords.contains(&"INNER_KEYWORD".to_string()),
            "{keywords:?}"
        );
        assert_eq!(ctxs[0].target, 45);
        let entry = |stage, name| {
            ctxs[0]
                .entry_points
                .iter()
                .any(|e| e.stage == stage && e.name == name)
        };
        assert!(entry(ShaderStageKind::Vertex, "OuterVert"));
        assert!(entry(ShaderStageKind::Fragment, "InnerFrag"));
        let outer_canon = fs::canonicalize(assets.join("Outer.hlsl")).unwrap();
        let found = idx
            .find_pragma_entry_at(
                &outer_canon,
                Position {
                    line: 2,
                    character: 17,
                },
            )
            .expect("vertex pragma in header");
        assert_eq!(found.name, "OuterVert");
        let _ = std::fs::remove_dir_all(&root);
    }
}
