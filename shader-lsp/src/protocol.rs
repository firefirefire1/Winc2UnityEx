use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Range {
    pub fn new(start_line: u32, start_char: u32, end_line: u32, end_char: u32) -> Self {
        Self {
            start: Position {
                line: start_line,
                character: start_char,
            },
            end: Position {
                line: end_line,
                character: end_char,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub uri: String,
    pub range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub range: Range,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
}

pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header = String::new();
    loop {
        header.clear();
        let n = reader.read_line(&mut header)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
    }
    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "Missing Content-Length header")
    })?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

pub fn response_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

pub fn response_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

pub fn request(id: i64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Ok(url) = Url::parse(uri) {
        if url.scheme() == "file" {
            return url.to_file_path().ok();
        }
    }
    if uri.starts_with('/') {
        return Some(PathBuf::from(uri));
    }
    #[cfg(windows)]
    if uri.as_bytes().get(1) == Some(&b':') {
        return Some(PathBuf::from(uri));
    }
    None
}

pub fn path_to_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    Url::from_file_path(&abs)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file://{}", abs.display()))
}

pub fn canonicalize_uri(uri: &str) -> String {
    if let Some(p) = uri_to_path(uri) {
        if let Ok(canon) = std::fs::canonicalize(&p) {
            return path_to_uri(&crate::workspace::strip_verbatim_prefix(canon));
        }
        return path_to_uri(&p);
    }
    uri.to_string()
}

/// Apply LSP incremental or full textDocument/didChange contentChanges.
pub fn apply_content_changes(text: &mut String, changes: &[Value]) {
    for change in changes {
        let Some(new_text) = change.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Some(range) = change.get("range") {
            let Some(start_line) = range
                .pointer("/start/line")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
            else {
                *text = new_text.to_string();
                continue;
            };
            let Some(start_char) = range
                .pointer("/start/character")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
            else {
                *text = new_text.to_string();
                continue;
            };
            let Some(end_line) = range
                .pointer("/end/line")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
            else {
                *text = new_text.to_string();
                continue;
            };
            let Some(end_char) = range
                .pointer("/end/character")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
            else {
                *text = new_text.to_string();
                continue;
            };
            let start_off = utf16_pos_to_byte_offset(text, start_line, start_char);
            let end_off = utf16_pos_to_byte_offset(text, end_line, end_char);
            if start_off <= end_off && end_off <= text.len() {
                text.replace_range(start_off..end_off, new_text);
            }
        } else {
            *text = new_text.to_string();
        }
    }
}

pub fn utf16_pos_to_byte_offset(text: &str, line: usize, character: usize) -> usize {
    let mut cur_line = 0usize;
    let mut line_start = 0usize;
    for (idx, b) in text.bytes().enumerate() {
        if cur_line == line {
            line_start = idx;
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }
    if cur_line < line {
        return text.len();
    }
    let slice = &text[line_start..];
    let mut utf16_col = 0usize;
    for (rel_byte, ch) in slice.char_indices() {
        if ch == '\n' || utf16_col >= character {
            return line_start + rel_byte;
        }
        utf16_col += ch.len_utf16();
    }
    text.len()
}
