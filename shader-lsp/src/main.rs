mod completion;
mod dxc;
mod ownself;
mod preprocessor;
mod program;
mod protocol;
mod semantic;
mod shaderlab;
mod signature;
mod workspace;

use completion::{enhance_completion, try_local_completion};
use dxc::{DxcJob, DxcWorker};
use ownself::OwnselfWorker;
use preprocessor::{project_source, MacroEnv, ProjectionResult};
use protocol::{
    apply_content_changes, canonicalize_uri, notification, path_to_uri, read_message, request,
    response_err, response_ok, uri_to_path, write_message, Location, Position, Range,
};
use semantic::{
    filter_definitions, format_shader_hover, has_inline_hlsl_code, postprocess_semantic_tokens,
    semantic_tokens_legend,
};
use serde_json::{json, Value};
use shaderlab::{ShaderContext, ShaderIndex, ShaderStageKind};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufReader, BufWriter, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use workspace::UnityWorkspace;

struct DocState {
    uri: String,
    /// Canonicalized filesystem path (computed once at didOpen).
    path: PathBuf,
    language_id: String,
    version: i64,
    text: Arc<String>,
    context_seq: u64,
    available_contexts: Vec<ShaderContext>,
    selected_context_id: Option<String>,
    enabled_keywords: HashSet<String>,
    projection: ProjectionResult,
    validated_macros: dxc::ValidatedMacros,
    cached_semantic_tokens: Option<(i64, u64, Value)>,
}

impl DocState {
    fn is_shaderlab(&self) -> bool {
        self.language_id == "shaderlab"
            || self
                .path
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| e.eq_ignore_ascii_case("shader"))
                .unwrap_or(false)
    }

    // Line offsets affect projection and navigation, but not the picker. Always
    // install the fresh contexts, even when their menu is unchanged.
    fn replace_contexts(&mut self, contexts: Vec<ShaderContext>) -> bool {
        fn entry(ctx: &ShaderContext) -> Option<(ShaderStageKind, &str)> {
            ctx.primary_entry().map(|ep| (ep.stage, ep.name.as_str()))
        }

        if self
            .selected_context_id
            .as_ref()
            .is_some_and(|id| !contexts.iter().any(|c| &c.id == id))
        {
            self.selected_context_id = None;
        }
        let old = std::mem::replace(&mut self.available_contexts, contexts);
        old.len() != self.available_contexts.len()
            || old.iter().zip(&self.available_contexts).any(|(a, b)| {
                a.id != b.id
                    || a.label != b.label
                    || a.shader_path != b.shader_path
                    || a.pass_name != b.pass_name
                    || a.target != b.target
                    || a.keyword_groups != b.keyword_groups
                    || entry(a) != entry(b)
            })
    }

    fn active_context(&self) -> Option<&ShaderContext> {
        if let Some(id) = &self.selected_context_id {
            if let Some(c) = self
                .available_contexts
                .iter()
                .find(|c| &c.id == id || &c.label == id)
            {
                return Some(c);
            }
        }
        // Auto-select: prefer first context that has entry points
        self.available_contexts
            .iter()
            .find(|c| !c.entry_points.is_empty())
            .or_else(|| self.available_contexts.first())
    }

    // Requested keywords from another consumer must not become external defines.
    fn keywords_for(&self, ctx: &ShaderContext) -> BTreeMap<String, bool> {
        let mut states = ctx.resolve_keyword_states(&self.enabled_keywords);
        for name in &self.enabled_keywords {
            let declares =
                |c: &ShaderContext| c.keyword_groups.iter().any(|g| g.keywords.contains(name));
            if !declares(ctx) && self.available_contexts.iter().any(declares) {
                states.insert(name.clone(), false);
            }
        }
        states
    }

    fn resolved_keywords(&self) -> BTreeMap<String, bool> {
        if let Some(ctx) = self.active_context() {
            self.keywords_for(ctx)
        } else {
            self.enabled_keywords
                .iter()
                .map(|k| (k.clone(), true))
                .collect()
        }
    }

    fn build_macro_env(&self) -> MacroEnv {
        let kw_states = self.resolved_keywords();
        let target = self.active_context().map(|c| c.target).unwrap_or(30);
        let stage_macro = self
            .active_context()
            .and_then(|c| c.primary_entry())
            .map(|ep| stage_to_macro(ep.stage));
        MacroEnv::from_context(&kw_states, target, stage_macro)
    }

    fn build_dxc_defines(&self) -> BTreeMap<String, String> {
        let env = self.build_macro_env();
        env.defined
            .into_iter()
            .map(|(k, v)| (k, v.to_string()))
            .collect()
    }

    fn defined_macros(&self) -> BTreeMap<String, i64> {
        let mut defined: BTreeMap<String, i64> = self
            .resolved_keywords()
            .into_iter()
            .filter_map(|(name, on)| on.then_some((name, 1)))
            .collect();
        if let Some(context) = self.active_context() {
            if matches!(context.target, 20 | 25 | 30 | 35 | 40 | 45 | 46 | 50) {
                defined.insert("SHADER_TARGET".to_string(), i64::from(context.target));
            }
        }
        defined
    }

    fn recompute_projection(&mut self) {
        let mut env = self.build_macro_env();
        if let Some(ctx) = self.active_context() {
            for other in &self.available_contexts {
                for key in other.host_macros.keys() {
                    if !env.defined.contains_key(key) {
                        env.undefined.insert(key.clone());
                    }
                }
            }
            for (name, v) in &ctx.host_macros {
                if let Some(v) = v {
                    env.defined.insert(name.clone(), *v);
                    env.undefined.remove(name);
                } else {
                    env.defined.remove(name);
                    env.undefined.insert(name.clone());
                }
            }
        }
        self.projection = if self.is_shaderlab() {
            let mut programs = self.available_contexts.iter().peekable();
            preprocessor::project_programs(&self.text, &env, true, |line| {
                let ctx = programs.next_if(|ctx| ctx.block_start_line == line)?;
                Some(MacroEnv::from_context(
                    &self.keywords_for(ctx),
                    ctx.target,
                    ctx.primary_entry().map(|ep| stage_to_macro(ep.stage)),
                ))
            })
        } else {
            project_source(&self.text, &env, false)
        };
        self.cached_semantic_tokens = None;
    }
}

fn stage_to_macro(stage: ShaderStageKind) -> &'static str {
    match stage {
        ShaderStageKind::Vertex => "SHADER_STAGE_VERTEX",
        ShaderStageKind::Fragment => "SHADER_STAGE_FRAGMENT",
        ShaderStageKind::Geometry => "SHADER_STAGE_GEOMETRY",
        ShaderStageKind::Hull => "SHADER_STAGE_HULL",
        ShaderStageKind::Domain => "SHADER_STAGE_DOMAIN",
        ShaderStageKind::Compute => "SHADER_STAGE_COMPUTE",
    }
}

struct Server {
    writer: Arc<Mutex<BufWriter<Stdout>>>,
    ws: Option<UnityWorkspace>,
    index: ShaderIndex,
    ownself: Option<OwnselfWorker>,
    dxc: Option<DxcWorker>,
    docs: HashMap<String, DocState>,
    next_server_req_id: i64,
    signatures: signature::Cache,
    snippets: bool,
    client_supports_semantic_refresh: bool,
    client_supports_document_context: bool,
    context_lines: bool,
    shutdown_requested: bool,
}

impl Server {
    fn new(writer: Arc<Mutex<BufWriter<Stdout>>>) -> Self {
        Self {
            writer,
            ws: None,
            index: ShaderIndex::default(),
            ownself: None,
            dxc: None,
            docs: HashMap::new(),
            next_server_req_id: 1000,
            signatures: signature::Cache::default(),
            snippets: false,
            client_supports_semantic_refresh: false,
            client_supports_document_context: false,
            context_lines: false,
            shutdown_requested: false,
        }
    }

    fn send(&self, msg: &Value) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = write_message(&mut *w, msg);
        }
    }

    fn send_inactive_regions(&self, doc: &DocState) {
        let msg = notification(
            "textDocument/inactiveRegions",
            json!({
                "textDocument": {
                    "uri": doc.uri,
                    "version": doc.version,
                },
                "regions": doc.projection.inactive_regions,
            }),
        );
        self.send(&msg);
    }

    fn send_document_context(&self, doc: &DocState) {
        if !self.client_supports_document_context {
            return;
        }
        let track = self.context_lines && doc.is_shaderlab();
        let items = build_document_context_items(doc, track);
        let msg = notification(
            "winc/documentContext",
            json!({
                "textDocument": {
                    "uri": doc.uri,
                    "version": doc.version,
                },
                "items": items,
                "trackLine":track && doc.available_contexts.len()>1,
            }),
        );
        self.send(&msg);
    }

    fn send_semantic_refresh(&mut self) {
        if !self.client_supports_semantic_refresh {
            return;
        }
        let id = self.next_server_req_id;
        self.next_server_req_id += 1;
        let msg = request(id, "workspace/semanticTokens/refresh", Value::Null);
        self.send(&msg);
    }

    fn handle_initialize(&mut self, id: Value, params: &Value) {
        self.snippets = params
            .pointer("/capabilities/textDocument/completion/completionItem/snippetSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.client_supports_semantic_refresh = params
            .pointer("/capabilities/workspace/semanticTokens/refreshSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.context_lines = params
            .pointer("/capabilities/experimental/contextLine")
            .and_then(Value::as_bool)
            == Some(true);
        self.client_supports_document_context = params
            .pointer("/capabilities/experimental/documentContext")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let root_path = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
            .or_else(|| {
                params
                    .get("rootPath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            })
            .or_else(|| {
                params
                    .get("workspaceFolders")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|f| f.get("uri"))
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let ws = UnityWorkspace::discover(&root_path);
        self.index = ShaderIndex::build(&ws);

        match OwnselfWorker::spawn(&ws.root) {
            Ok(w) => self.ownself = Some(w),
            Err(e) => eprintln!("[winc-shader-lsp] ownself unavailable: {e}"),
        }

        let writer_clone = Arc::clone(&self.writer);
        self.dxc = Some(DxcWorker::spawn(ws.clone(), move |res| {
            let msg = notification(
                "textDocument/publishDiagnostics",
                json!({
                    "uri": res.uri,
                    "version": res.version,
                    "diagnostics": res.diagnostics,
                }),
            );
            if let Ok(mut w) = writer_clone.lock() {
                let _ = write_message(&mut *w, &msg);
            }
        }));

        self.ws = Some(ws);

        let result = json!({
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": {
                    "openClose": true,
                    "change": 2,
                    "save": { "includeText": false }
                },
                "completionProvider": {
                    "resolveProvider": false,
                    "triggerCharacters": [".", "\"", "/", ":", "#"]
                },
                "hoverProvider": true,
                "definitionProvider": true,
                "documentSymbolProvider": true,
                "signatureHelpProvider": {
                    "triggerCharacters": ["(", ","]
                },
                "semanticTokensProvider": {
                    "legend": semantic_tokens_legend(),
                    "full": true
                },
                "executeCommandProvider": {
                    "commands": [
                        "winc.shader.listContexts",
                        "winc.shader.setContext",
                        "winc.shader.setVariant",
                        "winc.shader.toggleVariant",
                        "winc.shader.status"
                    ]
                }
            },
            "serverInfo": {
                "name": "winc-unity-shader-lsp",
                "version": env!("CARGO_PKG_VERSION")
            }
        });

        self.send(&response_ok(id, result));
    }

    // Refresh consumers only. Body edits invalidate derived data without
    // changing the variant; structural edits may also change unrelated menus.
    fn refresh_dependents(&mut self, path: &Path, structural: bool) {
        let Some(ws) = &self.ws else { return };
        let mut pending = Vec::new();
        for doc in self.docs.values_mut() {
            if doc.path == path {
                continue;
            }
            let contexts = (structural
                || doc
                    .available_contexts
                    .iter()
                    .any(|ctx| ctx.shader_path == path))
            .then(|| self.index.contexts_for_file(ws, &doc.path))
            .filter(|new| new != &doc.available_contexts);
            let affected = self.index.depends_on(&doc.path, path)
                || doc.active_context().is_some_and(|c| {
                    c.shader_path == path
                        || self
                            .index
                            .reverse_contexts
                            .get(path)
                            .is_some_and(|list| list.iter().any(|other| other.id == c.id))
                        || c.preamble_includes
                            .iter()
                            .any(|p| p == path || self.index.depends_on(p, path))
                });
            if contexts.is_none() && !affected {
                continue;
            }
            let menu = if let Some(contexts) = contexts {
                doc.context_seq += 1;
                let changed = doc.replace_contexts(contexts);
                doc.recompute_projection();
                changed
            } else {
                doc.cached_semantic_tokens = None;
                false
            };
            self.signatures.forget_call(&doc.uri);
            pending.push((doc.uri.clone(), menu));
        }
        if !pending.is_empty() {
            for (uri, menu) in pending {
                self.sync_and_schedule(&uri, 180, menu);
            }
            self.send_semantic_refresh();
        }
    }

    fn update_source(&mut self, uri: &str, opening: bool, delay: u64) {
        let (Some(ws), Some(doc)) = (&self.ws, self.docs.get_mut(uri)) else {
            return;
        };
        let path = doc.path.clone();
        if let Some(worker) = &mut self.ownself {
            if let Err(err) =
                worker.notify("winc/source", json!({"uri":uri,"text":doc.text.as_str()}))
            {
                eprintln!("[winc-shader-lsp] source overlay: {err}");
            }
        }
        self.signatures.invalidate(uri, &path, opening);
        Arc::make_mut(&mut self.index.open).insert(path.clone(), Arc::clone(&doc.text));
        let structural = self.index.update_file_canon(ws, &path, &doc.text);
        let menu = if opening || structural || doc.is_shaderlab() {
            let contexts = self.index.contexts_for_file(ws, &path);
            if !opening && structural && contexts != doc.available_contexts {
                doc.context_seq += 1;
            }
            doc.replace_contexts(contexts)
        } else {
            false
        };
        doc.recompute_projection();
        self.sync_and_schedule(uri, delay, opening || menu);
        self.refresh_dependents(&path, structural);
        if opening {
            self.warm(uri);
        }
    }

    fn warm(&mut self, uri: &str) {
        if let (Some(worker), Some(doc)) = (&mut self.ownself, self.docs.get(uri)) {
            worker.warm(doc);
        }
    }

    fn sync_and_schedule(&mut self, uri: &str, debounce_ms: u64, menu_changed: bool) {
        let Some(doc) = self.docs.get(uri) else {
            return;
        };

        // Emit inactive regions & document context BEFORE ownself sync so UI updates immediately
        self.send_inactive_regions(doc);
        if menu_changed {
            self.send_document_context(doc);
        }

        if let Some(own) = &mut self.ownself {
            if let Err(e) =
                own.sync_document(&doc.uri, &doc.language_id, &doc.projection.projected_text)
            {
                eprintln!("[winc-shader-lsp] ownself sync failed: {e}");
            }
            let defined = doc.defined_macros();
            if let Err(e) = own.sync_document_macros(&doc.uri, &defined) {
                eprintln!("[winc-shader-lsp] ownself macro sync failed: {e}");
            }
        }

        if let Some(dxc) = &mut self.dxc {
            let job = DxcJob {
                uri: doc.uri.clone(),
                path: doc.path.clone(),
                text: Arc::clone(&doc.text),
                version: doc.version,
                ticket: 0,
                context: doc.active_context().cloned(),
                shared_ranges: doc
                    .active_context()
                    .map(|ctx| self.index.shared_ranges(ctx))
                    .unwrap_or_default(),
                defines: doc.build_dxc_defines(),
                open_buffers: Arc::clone(&self.index.open),
                debounce_ms,
                macros: Default::default(),
            };
            if let Some(doc) = self.docs.get_mut(uri) {
                doc.validated_macros = Arc::clone(&job.macros);
            }
            dxc.schedule(job);
        }
    }

    fn handle_did_open(&mut self, params: &Value) {
        let Some(td) = params.get("textDocument") else {
            return;
        };
        let Some(raw_uri) = td.get("uri").and_then(Value::as_str) else {
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let raw_path = uri_to_path(&uri).unwrap_or_else(|| PathBuf::from(&uri));
        let path = crate::workspace::canonicalize_clean(&raw_path);
        let language_id = td
            .get("languageId")
            .and_then(Value::as_str)
            .unwrap_or("unity-hlsl")
            .to_string();
        let version = td.get("version").and_then(Value::as_i64).unwrap_or(1);
        let text = td
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let doc = DocState {
            uri: uri.clone(),
            path,
            language_id,
            version,
            text: Arc::new(text),
            context_seq: 1,
            available_contexts: Vec::new(),
            selected_context_id: None,
            enabled_keywords: HashSet::new(),
            projection: ProjectionResult {
                projected_text: String::new(),
                inactive_regions: Vec::new(),
                active_lines: Vec::new(),
            },
            validated_macros: Default::default(),
            cached_semantic_tokens: None,
        };
        self.docs.insert(uri.clone(), doc);
        self.update_source(&uri, true, 0);
    }

    fn context_line(&mut self, params: &Value) {
        if !self.context_lines {
            return;
        }
        let (Some(uri), Some(line), Some(version)) = (
            params.pointer("/textDocument/uri").and_then(Value::as_str),
            params["line"].as_u64(),
            params["version"].as_i64(),
        ) else {
            return;
        };
        let uri = canonicalize_uri(uri);
        let Some(doc) = self.docs.get_mut(&uri) else {
            return;
        };
        if !doc.is_shaderlab() || doc.version != version {
            return;
        }
        let Some(ctx) = doc
            .available_contexts
            .iter()
            .find(|c| (c.block_start_line as u64..=c.block_end_line as u64).contains(&line))
        else {
            return;
        };
        if doc.active_context().is_some_and(|old| old.id == ctx.id) {
            return;
        }
        doc.selected_context_id = Some(ctx.id.clone());
        doc.context_seq += 1;
        doc.cached_semantic_tokens = None;
        self.signatures.forget_call(&uri);
        self.sync_and_schedule(&uri, 180, true);
        self.warm(&uri);
        self.send_semantic_refresh();
    }

    fn handle_did_change(&mut self, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let version = params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64);
        let changes = params
            .get("contentChanges")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();

        if let Some(doc) = self.docs.get_mut(&uri) {
            if let Some(v) = version {
                if v <= doc.version {
                    return;
                }
                doc.version = v;
            }
            Arc::make_mut(&mut self.index.open).remove(&doc.path);
            apply_content_changes(Arc::make_mut(&mut doc.text), changes);
            self.update_source(&uri, false, 180);
        }
    }

    fn handle_did_save(&mut self, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        if let Some(dxc) = &self.dxc {
            dxc.clear_resolve_cache();
        }
        self.update_source(&uri, false, 0);
    }

    fn handle_did_close(&mut self, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let Some(doc) = self.docs.remove(&uri) else {
            return;
        };
        self.signatures.invalidate(&uri, &doc.path, true);
        if let Some(own) = &mut self.ownself {
            let _ = own.notify("winc/source", json!({"uri":uri}));
            own.close_document(&uri);
        }
        if let Some(dxc) = &self.dxc {
            dxc.invalidate(&uri);
        }
        if let Some(ws) = &self.ws {
            let structural = self.index.restore_disk(ws, &doc.path);
            self.refresh_dependents(&doc.path, structural);
        }
    }

    fn handle_completion(&mut self, id: Value, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let Some(doc) = self.docs.get(&uri) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };
        let pos = Position {
            line: params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            character: params
                .pointer("/position/character")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
        };
        if !doc
            .projection
            .active_lines
            .get(pos.line as usize)
            .copied()
            .unwrap_or(true)
        {
            self.send(&response_ok(
                id,
                json!({ "isIncomplete": false, "items": [] }),
            ));
            return;
        }

        let is_sl = doc.is_shaderlab();
        // Fast local path for Rider-grade HLSL semantics, `#pragma`, `#if defined(...)`, and ShaderLab states
        if let Some(local_res) = try_local_completion(
            doc.text.as_str(),
            pos,
            is_sl,
            &doc.path,
            &self.index,
            doc.context_at(pos),
            &doc.enabled_keywords,
        ) {
            self.send(&response_ok(id, local_res));
            return;
        }

        // If triggered explicitly by `:` outside a valid semantic position (e.g. ternary `a ? b : c`),
        // don't spam 512 unrelated variables.
        if params
            .pointer("/context/triggerCharacter")
            .and_then(Value::as_str)
            == Some(":")
        {
            self.send(&response_ok(
                id,
                json!({ "isIncomplete": false, "items": [] }),
            ));
            return;
        }

        let text_arc = Arc::clone(&doc.text);
        let mut forwarded = params.clone();
        if let Some(td) = forwarded
            .get_mut("textDocument")
            .and_then(Value::as_object_mut)
        {
            td.insert("uri".into(), Value::String(uri.clone()));
        }

        let raw = match &mut self.ownself {
            Some(own) => doc
                .member_at(pos)
                .then(|| own.program(doc, pos, "complete", None))
                .flatten()
                .or_else(|| own.call("textDocument/completion", forwarded).ok())
                .unwrap_or(Value::Null),
            None => json!({ "isIncomplete": false, "items": [] }),
        };
        let mut res = enhance_completion(raw, text_arc.as_str(), pos, is_sl);
        if self.snippets {
            self.signatures.seed(doc, pos, &res);
            completion::call_snippets(&mut res, &text_arc, pos);
        }
        self.send(&response_ok(id, res));
    }

    fn handle_definition(&mut self, id: Value, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let pos = Position {
            line: params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            character: params
                .pointer("/position/character")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
        };

        let Some(doc) = self.docs.get(&uri) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };

        if !doc
            .projection
            .active_lines
            .get(pos.line as usize)
            .copied()
            .unwrap_or(true)
        {
            self.send(&response_ok(id, Value::Null));
            return;
        }

        // 1. Direct `#include` / `#include_with_pragmas` jump
        for inc in self.index.includes_for_file(&doc.path) {
            if inc.line == pos.line
                && pos.character >= inc.start_char
                && pos.character <= inc.end_char
            {
                if let Some(resolved) = inc.resolved {
                    let loc = Location {
                        uri: path_to_uri(&resolved),
                        range: Range::new(0, 0, 0, 0),
                    };
                    self.send(&response_ok(id, json!([loc])));
                    return;
                }
            }
        }

        // 2. Direct `#pragma vertex/fragment/kernel <entry>` jump (fills S0 ownself 0/3 gap!)
        if let Some(ep) = self.index.find_pragma_entry_at(&doc.path, pos) {
            if doc.is_shaderlab() {
                if let Some((path, range)) = self.index.direct_entry(&doc.path, &doc.text, &ep) {
                    self.send(&response_ok(
                        id,
                        json!([Location {
                            uri: path_to_uri(&path),
                            range
                        }]),
                    ));
                    return;
                }
            }
            if let Some(result) = self
                .ownself
                .as_mut()
                .and_then(|own| own.program(doc, pos, "entry", Some(&ep)))
            {
                self.send(&response_ok(id, result));
                return;
            }
            if let Some(ws) = &self.ws {
                if let Some((target_path, range)) = self.index.locate_function_definition(
                    ws,
                    &doc.path,
                    &doc.projection.projected_text,
                    &ep,
                ) {
                    let loc = Location {
                        uri: path_to_uri(&target_path),
                        range,
                    };
                    self.send(&response_ok(id, json!([loc])));
                    return;
                }
            }
            if doc.is_shaderlab() {
                self.send(&response_ok(id, Value::Null));
                return;
            }
        }

        if let Some(result) = self
            .ownself
            .as_mut()
            .and_then(|own| own.program(doc, pos, "definition", None))
        {
            self.send(&response_ok(id, result));
            return;
        }
        // 3. Delegate to ownself on projected active buffer & filter inactive hits
        let mut forwarded = params.clone();
        if let Some(td) = forwarded
            .get_mut("textDocument")
            .and_then(Value::as_object_mut)
        {
            td.insert("uri".into(), Value::String(uri.clone()));
        }
        let raw = match &mut self.ownself {
            Some(own) => own
                .call("textDocument/definition", forwarded)
                .unwrap_or(Value::Null),
            None => Value::Null,
        };
        let filtered = filter_definitions(raw, &uri, &doc.projection);
        self.send(&response_ok(id, filtered));
    }

    fn handle_hover(&mut self, id: Value, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let Some(doc) = self.docs.get(&uri) else {
            self.send(&response_ok(id, Value::Null));
            return;
        };
        let pos = Position {
            line: params
                .pointer("/position/line")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            character: params
                .pointer("/position/character")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
        };
        if !doc
            .projection
            .active_lines
            .get(pos.line as usize)
            .copied()
            .unwrap_or(true)
        {
            self.send(&response_ok(id, Value::Null));
            return;
        }

        let mut forwarded = json!({ "textDocument": { "uri": uri }, "position": pos });
        if let Some(names) = doc.validated_macros.get() {
            forwarded["activeMacroNames"] = json!(names);
        }
        let raw = match &mut self.ownself {
            Some(own) => doc
                .member_at(pos)
                .then(|| own.program(doc, pos, "hover", None))
                .flatten()
                .or_else(|| own.call("textDocument/hover", forwarded).ok())
                .unwrap_or(Value::Null),
            None => Value::Null,
        };
        let ws_root = self.ws.as_ref().map(|w| w.root.as_path());
        let cleaned = format_shader_hover(
            raw,
            &doc.text,
            pos,
            doc.is_shaderlab(),
            ws_root,
            doc.context_at(pos),
            &doc.enabled_keywords,
        );
        self.send(&response_ok(id, cleaned));
    }

    fn handle_semantic_tokens(&mut self, id: Value, params: &Value) {
        let Some(raw_uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            self.send(&response_ok(id, json!({ "data": [] })));
            return;
        };
        let uri = canonicalize_uri(raw_uri);
        let Some(doc) = self.docs.get(&uri) else {
            self.send(&response_ok(id, json!({ "data": [] })));
            return;
        };

        let ver = doc.version;
        let seq = doc.context_seq;
        let is_sl = doc.is_shaderlab();

        if let Some((cv, cs, ref cached)) = doc.cached_semantic_tokens {
            if cv == ver && cs == seq {
                self.send(&response_ok(id, cached.clone()));
                return;
            }
        }

        // Pure-shell `.shader` files (only `#pragma`/`#include` inside HLSLPROGRAM)
        // always emit zero post-processed tokens; skip blocking on `ownself`.
        if !has_inline_hlsl_code(doc.text.as_str(), is_sl) {
            let empty = json!({ "data": [] });
            if let Some(doc_mut) = self.docs.get_mut(&uri) {
                doc_mut.cached_semantic_tokens = Some((ver, seq, empty.clone()));
            }
            self.send(&response_ok(id, empty));
            return;
        }

        let text_arc = Arc::clone(&doc.text);
        let (raw, b_types, b_mods) = match &mut self.ownself {
            Some(own) => {
                let r = own
                    .call(
                        "textDocument/semanticTokens/full",
                        json!({ "textDocument": { "uri": uri } }),
                    )
                    .unwrap_or_else(|_| json!({ "data": [] }));
                (r, own.legend_types.clone(), own.legend_modifiers.clone())
            }
            None => (json!({ "data": [] }), Vec::new(), Vec::new()),
        };

        let fixed = if let Some(doc_mut) = self.docs.get_mut(&uri) {
            let res = postprocess_semantic_tokens(
                &raw,
                &b_types,
                &b_mods,
                text_arc.as_str(),
                &doc_mut.projection,
                is_sl,
            );
            doc_mut.cached_semantic_tokens = Some((ver, seq, res.clone()));
            res
        } else {
            json!({ "data": [] })
        };
        self.send(&response_ok(id, fixed));
    }

    fn signature_help(&mut self, mut params: Value) -> Option<Value> {
        let uri = canonicalize_uri(params.pointer("/textDocument/uri")?.as_str()?);
        let doc = self.docs.get(&uri)?;
        let pos = serde_json::from_value(params.get("position")?.clone()).ok()?;
        // An explicit invocation may force a fresh backend query. Never memoize
        // transport failures, or assume a backend has finished indexing.
        let trigger = params
            .pointer("/context/triggerKind")
            .and_then(Value::as_u64);
        let automatic = matches!(trigger, Some(2 | 3));
        if trigger != Some(1) && self.signatures.recent_miss(doc, pos) {
            return None;
        }
        if let Some(result) = signature::help(
            doc,
            pos,
            &mut self.ownself,
            &mut self.signatures,
            &self.index,
            self.ws.as_ref(),
            automatic,
        ) {
            return Some(result);
        }
        params["textDocument"]["uri"] = Value::String(uri);
        let result = self
            .ownself
            .as_mut()?
            .call("textDocument/signatureHelp", params)
            .ok()?;
        if trigger != Some(1) && result.is_null() {
            self.signatures.remember_miss(doc, pos);
        }
        Some(result)
    }

    fn handle_passthrough(&mut self, id: Value, method: &str, params: &Value) {
        let mut forwarded = params.clone();
        if let Some(raw_uri) = forwarded
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let uri = canonicalize_uri(&raw_uri);
            if let Some(td) = forwarded
                .get_mut("textDocument")
                .and_then(Value::as_object_mut)
            {
                td.insert("uri".into(), Value::String(uri));
            }
        }
        let res = match &mut self.ownself {
            Some(own) => own.call(method, forwarded).unwrap_or(Value::Null),
            None => Value::Null,
        };
        self.send(&response_ok(id, res));
    }

    fn handle_execute_command(&mut self, id: Value, params: &Value) {
        let cmd = params.get("command").and_then(Value::as_str).unwrap_or("");
        let arg0 = params
            .get("arguments")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);

        match cmd {
            "winc.shader.status" => {
                let ws_info = self.ws.as_ref().map(|ws| {
                    json!({
                        "root": ws.root.display().to_string(),
                        "unityVersion": ws.unity_version,
                        "packageCount": ws.package_roots.len(),
                        "dxcLibraryDir": ws.dxc_library_dir.as_ref().map(|p| p.display().to_string()),
                        "dxcAvailable": self.dxc.as_ref().map(|d| d.available).unwrap_or(false),
                        "ownselfAvailable": self.ownself.is_some(),
                        "openDocuments": self.docs.keys().collect::<Vec<_>>(),
                    })
                });
                self.send(&response_ok(id, ws_info.unwrap_or(Value::Null)));
            }
            "winc.shader.listContexts" => {
                let Some(raw_uri) = arg0.get("uri").and_then(Value::as_str) else {
                    self.send(&response_err(id, -32602, "Missing `uri` argument"));
                    return;
                };
                let uri = canonicalize_uri(raw_uri);
                if let Some(doc) = self.docs.get(&uri) {
                    let active_id = doc.active_context().map(|c| c.id.clone());
                    let resolved = doc.resolved_keywords();
                    let contexts: Vec<Value> = doc
                        .available_contexts
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "label": c.label,
                                "passName": c.pass_name,
                                "target": c.target,
                                "keywordCount": c.all_keywords().len(),
                                "keywords": c.all_keywords(),
                                "entryPoints": c.entry_points.iter().map(|e| &e.name).collect::<Vec<_>>(),
                            })
                        })
                        .collect();
                    let keywords: Vec<Value> = resolved
                        .iter()
                        .map(|(k, &on)| {
                            json!({
                                "name": k,
                                "enabled": on,
                                "explicit": doc.enabled_keywords.contains(k),
                            })
                        })
                        .collect();
                    self.send(&response_ok(
                        id,
                        json!({
                            "uri": doc.uri,
                            "selectedContextId": doc.selected_context_id,
                            "activeContextId": active_id,
                            "contextSeq": doc.context_seq,
                            "contexts": contexts,
                            "keywords": keywords,
                            "inactiveRegions": doc.projection.inactive_regions,
                        }),
                    ));
                } else if let (Some(ws), Some(path)) = (&self.ws, uri_to_path(&uri)) {
                    let ctxs = self.index.contexts_for_file(ws, &path);
                    self.send(&response_ok(
                        id,
                        json!({
                            "uri": uri,
                            "contexts": ctxs.iter().map(|c| json!({
                                "id": c.id,
                                "label": c.label,
                                "keywordCount": c.all_keywords().len(),
                                "keywords": c.all_keywords(),
                            })).collect::<Vec<_>>(),
                        }),
                    ));
                } else {
                    self.send(&response_err(id, -32602, "Document not found"));
                }
            }
            "winc.shader.setContext" => {
                let Some(raw_uri) = arg0.get("uri").and_then(Value::as_str) else {
                    self.send(&response_err(id, -32602, "Missing `uri` argument"));
                    return;
                };
                let uri = canonicalize_uri(raw_uri);
                let requested = arg0.get("contextId").and_then(Value::as_str);

                let updated = if let Some(doc) = self.docs.get_mut(&uri) {
                    if let Some(req) = requested {
                        let matched = doc
                            .available_contexts
                            .iter()
                            .find(|c| c.id == req || c.label == req || c.id.ends_with(req))
                            .map(|c| c.id.clone());
                        if matched.is_none() {
                            self.send(&response_err(
                                id,
                                -32602,
                                format!("Context `{req}` not found for {uri}"),
                            ));
                            return;
                        }
                        doc.selected_context_id = matched;
                    } else {
                        doc.selected_context_id = None;
                    }
                    doc.context_seq += 1;
                    doc.recompute_projection();
                    Some((
                        doc.active_context().map(|c| c.id.clone()),
                        doc.context_seq,
                        doc.resolved_keywords(),
                    ))
                } else {
                    None
                };

                if let Some((active_id, seq, resolved)) = updated {
                    self.sync_and_schedule(&uri, 0, true);
                    self.warm(&uri);
                    self.send_semantic_refresh();
                    self.send(&response_ok(
                        id,
                        json!({
                            "uri": uri,
                            "activeContextId": active_id,
                            "contextSeq": seq,
                            "keywords": resolved,
                        }),
                    ));
                } else {
                    self.send(&response_err(id, -32602, "Document not open"));
                }
            }
            "winc.shader.setVariant" => {
                let Some(raw_uri) = arg0.get("uri").and_then(Value::as_str) else {
                    self.send(&response_err(id, -32602, "Missing `uri` argument"));
                    return;
                };
                let uri = canonicalize_uri(raw_uri);

                let updated = if let Some(doc) = self.docs.get_mut(&uri) {
                    if arg0.get("clear").and_then(Value::as_bool).unwrap_or(false) {
                        doc.enabled_keywords.clear();
                    }
                    if let Some(map) = arg0.get("keywords").and_then(Value::as_object) {
                        for (k, v) in map {
                            if v.as_bool().unwrap_or(false) {
                                doc.enabled_keywords.insert(k.clone());
                            } else {
                                doc.enabled_keywords.remove(k);
                            }
                        }
                    }
                    if let Some(arr) = arg0.get("enable").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(k) = item.as_str() {
                                doc.enabled_keywords.insert(k.to_string());
                            }
                        }
                    }
                    if let Some(arr) = arg0.get("disable").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(k) = item.as_str() {
                                doc.enabled_keywords.remove(k);
                            }
                        }
                    }
                    doc.context_seq += 1;
                    doc.recompute_projection();
                    Some((
                        doc.active_context().map(|c| c.id.clone()),
                        doc.context_seq,
                        doc.resolved_keywords(),
                        doc.projection.inactive_regions.clone(),
                    ))
                } else {
                    None
                };

                if let Some((active_id, seq, resolved, inactive)) = updated {
                    // Rapid variant rotations often hit a validated answer.
                    // Debounce compilation and avoid a speculative full rebuild.
                    self.sync_and_schedule(&uri, 75, true);
                    if let Some(own) = &mut self.ownself {
                        let _ = own.notify("winc/warm", json!({"cancel": true}));
                    }
                    self.send_semantic_refresh();
                    self.send(&response_ok(
                        id,
                        json!({
                            "uri": uri,
                            "activeContextId": active_id,
                            "contextSeq": seq,
                            "keywords": resolved,
                            "inactiveRegions": inactive,
                        }),
                    ));
                } else {
                    self.send(&response_err(id, -32602, "Document not open"));
                }
            }
            "winc.shader.toggleVariant" => {
                let Some(raw_uri) = arg0.get("uri").and_then(Value::as_str) else {
                    self.send(&response_err(id, -32602, "Missing `uri` argument"));
                    return;
                };
                let Some(keyword) = arg0.get("keyword").and_then(Value::as_str) else {
                    self.send(&response_err(id, -32602, "Missing `keyword` argument"));
                    return;
                };
                let uri = canonicalize_uri(raw_uri);

                let updated = if let Some(doc) = self.docs.get_mut(&uri) {
                    if doc.enabled_keywords.contains(keyword) {
                        doc.enabled_keywords.remove(keyword);
                    } else {
                        // Keep requested selections; the active group resolves suppression.
                        doc.enabled_keywords.insert(keyword.to_string());
                    }
                    doc.context_seq += 1;
                    doc.recompute_projection();
                    Some((
                        doc.active_context().map(|c| c.id.clone()),
                        doc.context_seq,
                        doc.resolved_keywords(),
                        doc.projection.inactive_regions.clone(),
                    ))
                } else {
                    None
                };

                if let Some((active_id, seq, resolved, inactive)) = updated {
                    // Rapid variant rotations often hit a validated answer.
                    // Debounce compilation and avoid a speculative full rebuild.
                    self.sync_and_schedule(&uri, 75, true);
                    if let Some(own) = &mut self.ownself {
                        let _ = own.notify("winc/warm", json!({"cancel": true}));
                    }
                    self.send_semantic_refresh();
                    self.send(&response_ok(
                        id,
                        json!({
                            "uri": uri,
                            "activeContextId": active_id,
                            "contextSeq": seq,
                            "keywords": resolved,
                            "inactiveRegions": inactive,
                        }),
                    ));
                } else {
                    self.send(&response_err(id, -32602, "Document not open"));
                }
            }
            _ => {
                self.send(&response_err(id, -32601, format!("Unknown command: {cmd}")));
            }
        }
    }

    fn run(&mut self) {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        while let Ok(Some(msg)) = read_message(&mut reader) {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            let Some(method) = method else {
                // Response to a server-initiated request (e.g. workspace/semanticTokens/refresh)
                continue;
            };

            match method {
                "initialize" => {
                    if let Some(id) = id {
                        self.handle_initialize(id, &params);
                    }
                }
                "initialized" => {}
                "shutdown" => {
                    self.shutdown_requested = true;
                    if let Some(own) = &mut self.ownself {
                        own.shutdown();
                    }
                    if let Some(id) = id {
                        self.send(&response_ok(id, Value::Null));
                    }
                }
                "exit" => {
                    break;
                }
                "winc/contextLine" => self.context_line(&params),
                "textDocument/didOpen" => self.handle_did_open(&params),
                "textDocument/didChange" => self.handle_did_change(&params),
                "textDocument/didSave" => self.handle_did_save(&params),
                "textDocument/didClose" => self.handle_did_close(&params),
                "textDocument/completion" => {
                    if let Some(id) = id {
                        self.handle_completion(id, &params);
                    }
                }
                "textDocument/definition" => {
                    if let Some(id) = id {
                        self.handle_definition(id, &params);
                    }
                }
                "textDocument/hover" => {
                    if let Some(id) = id {
                        self.handle_hover(id, &params);
                    }
                }
                "textDocument/semanticTokens/full" => {
                    if let Some(id) = id {
                        self.handle_semantic_tokens(id, &params);
                    }
                }
                "textDocument/signatureHelp" => {
                    if let Some(id) = id {
                        let result = self.signature_help(params).unwrap_or(Value::Null);
                        self.send(&response_ok(id, result));
                    }
                }
                "textDocument/documentSymbol" => {
                    if let Some(id) = id {
                        self.handle_passthrough(id, method, &params);
                    }
                }
                "workspace/executeCommand" => {
                    if let Some(id) = id {
                        self.handle_execute_command(id, &params);
                    }
                }
                _ => {
                    if let Some(id) = id {
                        self.send(&response_ok(id, Value::Null));
                    }
                }
            }
        }
    }
}

fn build_document_context_items(doc: &DocState, track: bool) -> Vec<Value> {
    let mut items = Vec::new();
    let is_sl = doc.is_shaderlab();
    let active_ctx = doc.active_context();

    // 1. Shader/Pass Context Selector Pill
    if !track && !doc.available_contexts.is_empty() {
        let active_label = match active_ctx {
            Some(_) if doc.selected_context_id.is_none() => "自动".to_string(),
            Some(ctx) => short_context_label(ctx, is_sl),
            None => "未关联".to_string(),
        };

        let mut sections = Vec::new();
        let auto_detail = active_ctx.map(|c| short_context_label(c, is_sl));
        sections.push(json!({
            "title": "自动选择",
            "items": [
                {
                    "id": "__auto__",
                    "label": "自动匹配最佳上下文",
                    "detail": auto_detail,
                    "state": if doc.selected_context_id.is_none() { "checked" } else { "unchecked" },
                    "command": {
                        "command": "winc.shader.setContext",
                        "arguments": [{ "uri": doc.uri, "contextId": Value::Null }]
                    }
                }
            ]
        }));

        // Group Pass contexts by `.shader` filename preserving discovery order.
        let mut grouped: Vec<(String, Vec<&ShaderContext>)> = Vec::new();
        for ctx in &doc.available_contexts {
            let file_key = ctx
                .shader_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Shader")
                .to_string();
            if let Some((_, list)) = grouped.iter_mut().find(|(k, _)| k == &file_key) {
                list.push(ctx);
            } else {
                grouped.push((file_key, vec![ctx]));
            }
        }

        for (shader_file, ctxs) in grouped {
            let opts: Vec<Value> = ctxs
                .into_iter()
                .map(|ctx| {
                    let is_explicit = doc.selected_context_id.as_deref() == Some(ctx.id.as_str());
                    let is_active = active_ctx.is_some_and(|a| a.id == ctx.id);
                    let state = if is_explicit {
                        "checked"
                    } else if is_active {
                        "implicit"
                    } else {
                        "unchecked"
                    };
                    let kw_count = ctx.all_keywords().len();
                    let sm_major = ctx.target / 10;
                    let sm_minor = ctx.target % 10;
                    let detail = if kw_count > 0 {
                        format!("SM {sm_major}.{sm_minor} · {kw_count} 变体")
                    } else {
                        format!("SM {sm_major}.{sm_minor}")
                    };
                    let label = if ctx.pass_name.is_empty() {
                        ctx.label.clone()
                    } else {
                        ctx.pass_name.clone()
                    };
                    json!({
                        "id": ctx.id,
                        "label": label,
                        "detail": detail,
                        "state": state,
                        "command": {
                            "command": "winc.shader.setContext",
                            "arguments": [{ "uri": doc.uri, "contextId": ctx.id }]
                        }
                    })
                })
                .collect();
            sections.push(json!({
                "title": shader_file,
                "items": opts,
            }));
        }

        items.push(json!({
            "id": "context",
            "prefix": "上下文:",
            "label": active_label,
            "tooltip": "切换当前 Shader/Include 所使用的 Pass 上下文",
            "badge": if doc.selected_context_id.is_some() { "active" } else { "normal" },
            "kind": "select",
            "searchable": doc.available_contexts.len() >= 4,
            "sections": sections,
            "footerActions": []
        }));
    }

    // 2. Shader Keyword Variants Multi-Select Pill
    let resolved = doc.resolved_keywords();
    let mut ordered_kws: Vec<(String, String)> = Vec::new();
    let mut seen_kws: HashSet<String> = HashSet::new();
    if let Some(ctx) = active_ctx {
        for g in &ctx.keyword_groups {
            for kw in g.selectable_keywords() {
                if seen_kws.insert(kw.clone()) {
                    ordered_kws.push((kw, g.directive.clone()));
                }
            }
        }
    }
    let mut extra_enabled: Vec<&String> = doc
        .enabled_keywords
        .iter()
        .filter(|k| !seen_kws.contains(*k) && resolved.get(*k) == Some(&true))
        .collect();
    extra_enabled.sort();
    for kw in extra_enabled {
        ordered_kws.push((kw.clone(), "手动启用".to_string()));
    }

    let total_kws = ordered_kws.len();
    let enabled_kws = ordered_kws
        .iter()
        .filter(|(k, _)| resolved.get(k).copied().unwrap_or(false))
        .count();

    let variant_label = if total_kws == 0 {
        "无变体".to_string()
    } else {
        format!("{enabled_kws} / {total_kws}")
    };

    let target = active_ctx.map(|c| c.target).unwrap_or(30);
    let mut platform_items = vec![
        json!({
            "id": "plat:d3d11",
            "label": "SHADER_API_D3D11",
            "detail": "默认平台",
            "state": "checked",
            "readonly": true
        }),
        json!({
            "id": "plat:desktop",
            "label": "SHADER_API_DESKTOP",
            "detail": "桌面端",
            "state": "checked",
            "readonly": true
        }),
        json!({
            "id": "plat:target",
            "label": format!("SHADER_TARGET={target}"),
            "detail": format!("SM {}.{}", target / 10, target % 10),
            "state": "checked",
            "readonly": true
        }),
    ];
    if let Some(ep) = active_ctx.and_then(|c| c.primary_entry()) {
        platform_items.push(json!({
            "id": format!("plat:stage:{}", ep.name),
            "label": stage_to_macro(ep.stage),
            "detail": format!("入口 {}", ep.name),
            "state": "checked",
            "readonly": true
        }));
    }

    let mut variant_sections = vec![json!({
        "title": "平台与阶段（只读）",
        "items": platform_items,
    })];

    if !ordered_kws.is_empty() {
        let kw_items: Vec<Value> = ordered_kws
            .into_iter()
            .map(|(kw, directive)| {
                let is_on = resolved.get(&kw).copied().unwrap_or(false);
                let is_explicit = doc.enabled_keywords.contains(&kw);
                let (state, detail) = match (is_explicit, is_on) {
                    (true, true) => ("checked", directive),
                    (true, false) => ("suppressed", "被同组覆盖".to_string()),
                    (false, true) => ("implicit", "组默认启用".to_string()),
                    (false, false) => ("unchecked", directive),
                };
                json!({
                    "id": format!("kw:{kw}"),
                    "label": kw,
                    "detail": detail,
                    "state": state,
                    "readonly": false,
                    "command": {
                        "command": "winc.shader.toggleVariant",
                        "arguments": [{ "uri": doc.uri, "keyword": kw }]
                    }
                })
            })
            .collect();
        variant_sections.push(json!({
            "title": "Shader 变体关键字",
            "items": kw_items,
        }));
    }

    let footer_actions = if !doc.enabled_keywords.is_empty() {
        vec![json!({
            "label": "清空全部",
            "detail": format!("已启用 {enabled_kws} / {total_kws}"),
            "command": {
                "command": "winc.shader.setVariant",
                "arguments": [{ "uri": doc.uri, "clear": true }]
            }
        })]
    } else if total_kws > 0 {
        vec![json!({
            "label": "重置默认",
            "detail": format!("共 {total_kws} 个关键字"),
            "command": {
                "command": "winc.shader.setVariant",
                "arguments": [{ "uri": doc.uri, "clear": true }]
            }
        })]
    } else {
        vec![]
    };

    items.push(json!({
        "id": "variants",
        "prefix": "变体:",
        "label": variant_label,
        "tooltip": "切换预处理器宏变体并实时刷新非活动分支与语义着色",
        "badge": if enabled_kws > 0 { "active" } else { "normal" },
        "kind": "multiSelect",
        "searchable": true,
        "sections": variant_sections,
        "footerActions": footer_actions,
    }));

    items
}

fn short_context_label(ctx: &ShaderContext, is_shaderlab: bool) -> String {
    if is_shaderlab {
        if !ctx.pass_name.is_empty() {
            return ctx.pass_name.clone();
        }
        return ctx.label.clone();
    }
    let file_stem = ctx
        .shader_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Shader");
    if ctx.pass_name.is_empty() {
        file_stem.to_string()
    } else {
        format!("{file_stem} · {}", ctx.pass_name)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("winc-unity-shader-lsp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--inspect") {
        let target = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let ws = UnityWorkspace::discover(&target);
        let mut idx = ShaderIndex::build(&ws);
        let ctxs = if target.is_file() {
            idx.contexts_for_file(&ws, &target)
        } else {
            Vec::new()
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "root": ws.root.display().to_string(),
                "unityVersion": ws.unity_version,
                "dxcLibraryDir": ws.dxc_library_dir.as_ref().map(|p| p.display().to_string()),
                "packageCount": ws.package_roots.len(),
                "contexts": ctxs.iter().map(|c| json!({
                    "id": c.id,
                    "label": c.label,
                    "target": c.target,
                    "entryPoints": c.entry_points.iter().map(|e| &e.name).collect::<Vec<_>>(),
                    "keywordCount": c.all_keywords().len(),
                    "keywords": c.all_keywords(),
                    "preambleIncludes": c.preamble_includes.iter().map(|p| ws.relative_display(p)).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }))
            .unwrap()
        );
        return;
    }
    let _ = Path::new(".");

    let writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let mut server = Server::new(writer);
    server.run();
}
