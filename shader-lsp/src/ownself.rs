use crate::protocol::{notification, path_to_uri, read_message, request, write_message};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct OwnselfWorker {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    opened: HashSet<String>,
    versions: HashMap<String, i64>,
    last_sent: HashMap<String, String>,
    last_macros: HashMap<String, String>,
    pub legend_types: Vec<String>,
    pub legend_modifiers: Vec<String>,
}

impl OwnselfWorker {
    pub fn spawn(workspace_root: &Path) -> Result<Self, String> {
        let bin = find_ownself_binary().ok_or_else(|| {
            "Could not locate ownself ShaderLab.LanguageServer binary (set WINC_SHADER_OWNSELF)"
                .to_string()
        })?;

        let mut cmd = if bin.extension().and_then(|s| s.to_str()) == Some("dll") {
            let mut c = Command::new("dotnet");
            c.arg(&bin);
            c
        } else {
            Command::new(&bin)
        };
        // Avoid instrumenting every cold semantic path during interactive edits.
        // Respect explicit runtime tuning from the host.
        if std::env::var_os("DOTNET_TieredPGO").is_none()
            && std::env::var_os("COMPlus_TieredPGO").is_none()
        {
            cmd.env("DOTNET_TieredPGO", "0");
        }
        cmd.current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn ownself ({}): {e}", bin.display()))?;
        let stdin = BufWriter::new(child.stdin.take().ok_or("No ownself stdin")?);
        let stdout = BufReader::new(child.stdout.take().ok_or("No ownself stdout")?);

        let mut worker = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            opened: HashSet::new(),
            versions: HashMap::new(),
            last_sent: HashMap::new(),
            last_macros: HashMap::new(),
            legend_types: Vec::new(),
            legend_modifiers: Vec::new(),
        };

        // DXC publishes diagnostics. Background analysis here would eagerly
        // expand includes even when only single-file highlighting is needed.
        let init_res = worker.call(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": path_to_uri(workspace_root),
                "initializationOptions": { "diagnostics": false },
                "capabilities": {
                    "textDocument": {
                        "completion": { "completionItem": { "snippetSupport": false } },
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "semanticTokens": { "requests": { "full": true } }
                    }
                }
            }),
        )?;

        if let Some(arr) = init_res
            .pointer("/capabilities/semanticTokensProvider/legend/tokenTypes")
            .and_then(Value::as_array)
        {
            worker.legend_types = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(arr) = init_res
            .pointer("/capabilities/semanticTokensProvider/legend/tokenModifiers")
            .and_then(Value::as_array)
        {
            worker.legend_modifiers = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }

        worker.notify("initialized", json!({}))?;
        Ok(worker)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let msg = notification(method, params);
        write_message(&mut self.stdin, &msg).map_err(|e| format!("ownself write error: {e}"))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = request(id, method, params);
        write_message(&mut self.stdin, &msg).map_err(|e| format!("ownself write error: {e}"))?;

        loop {
            let incoming = read_message(&mut self.stdout)
                .map_err(|e| format!("ownself read error: {e}"))?
                .ok_or_else(|| "ownself exited unexpectedly".to_string())?;

            if let Some(msg_id) = incoming.get("id") {
                if incoming.get("method").is_some() {
                    // Server-to-client request (e.g. client/registerCapability): reply null
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": Value::Null
                    });
                    let _ = write_message(&mut self.stdin, &reply);
                    continue;
                }
                if msg_id.as_i64() == Some(id) {
                    if let Some(err) = incoming.get("error") {
                        return Err(format!("ownself error for {method}: {err}"));
                    }
                    return Ok(incoming.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            // Ignore server notifications (diagnostics/logMessage); DXC owns diagnostics.
        }
    }

    /// Sync a single document's line/column-preserving projected active text to ownself.
    /// Never calls global `shaderlab.setAnalysisVariant`, keeping open tabs 100% isolated.
    pub fn sync_document(
        &mut self,
        uri: &str,
        language_id: &str,
        projected_text: &str,
    ) -> Result<(), String> {
        let ownself_lang = if language_id == "shaderlab" {
            "shaderlab"
        } else {
            "hlsl"
        };
        if !self.opened.contains(uri) {
            self.opened.insert(uri.to_string());
            self.versions.insert(uri.to_string(), 1);
            self.last_sent
                .insert(uri.to_string(), projected_text.to_string());
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": ownself_lang,
                        "version": 1,
                        "text": projected_text,
                    }
                }),
            )
        } else {
            if self.last_sent.get(uri).map(|s| s.as_str()) == Some(projected_text) {
                return Ok(());
            }
            let ver = self.versions.entry(uri.to_string()).or_insert(1);
            *ver += 1;
            let v = *ver;
            self.last_sent
                .insert(uri.to_string(), projected_text.to_string());
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": v },
                    "contentChanges": [{ "text": projected_text }]
                }),
            )
        }
    }

    pub fn sync_document_macros(
        &mut self,
        uri: &str,
        defined: &BTreeMap<String, i64>,
    ) -> Result<(), String> {
        let signature = defined
            .iter()
            .map(|(name, value)| format!("{name}={value};"))
            .collect::<String>();
        if self.last_macros.get(uri).map(String::as_str) == Some(signature.as_str()) {
            return Ok(());
        }
        self.call(
            "workspace/executeCommand",
            json!({
                "command": "shaderlab.setDocumentMacros",
                "arguments": [{
                    "uri": uri,
                    "definedMacros": defined,
                }]
            }),
        )?;
        self.last_macros.insert(uri.to_string(), signature);
        Ok(())
    }

    pub fn close_document(&mut self, uri: &str) {
        if self.opened.remove(uri) {
            self.versions.remove(uri);
            self.last_sent.remove(uri);
            self.last_macros.remove(uri);
            let _ = self.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            );
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.call("shutdown", Value::Null);
        let _ = self.notify("exit", Value::Null);
        for _ in 0..10 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for OwnselfWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn find_ownself_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WINC_SHADER_OWNSELF") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent().map(Path::to_path_buf);
        for _ in 0..5 {
            if let Some(dir) = cur {
                roots.push(dir.clone());
                cur = dir.parent().map(Path::to_path_buf);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }

    let rel_candidates = [
        "ShaderLab.LanguageServer.dll",
        "ShaderLab.LanguageServer.exe",
        "ShaderLab.LanguageServer",
        ".tools/ownself/ShaderLab.LanguageServer.dll",
        ".local/s0/own/src/ShaderLab.LanguageServer/bin/Release/net10.0/ShaderLab.LanguageServer.dll",
    ];
    for r in roots {
        for rel in rel_candidates {
            let p = r.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}
