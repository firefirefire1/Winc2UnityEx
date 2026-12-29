"""Non-blocking on-demand LSP orchestrator for Unity projects backed by csharp-ls."""
from __future__ import annotations

from collections import OrderedDict
from concurrent.futures import Future, ThreadPoolExecutor
from dataclasses import dataclass
import itertools
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import sys
import threading
import time
from typing import Any, Callable
from urllib.parse import urlparse
from urllib.request import url2pathname

from completion import CompletionEnhancer
from hover import HoverEnhancer
from metadata import TypeIndex, extract_decompiled_type
from workspace import UnityWorkspace

_WATCHED_EXTS = (".csproj", ".sln", ".slnx")
_ACTION_QUIET_S = 0.4
_DECOR_QUIET_S = 0.22
_PREFETCH_DELAY_S = 0.032
_DECOR_METHODS = frozenset(
    {
        "textDocument/semanticTokens/range",
        "textDocument/semanticTokens/full",
        "textDocument/semanticTokens/full/delta",
        "textDocument/inlayHint",
        "textDocument/documentSymbol",
        "textDocument/foldingRange",
    }
)
_CROSS_ASM_METHODS = frozenset(
    {
        "textDocument/references",
        "textDocument/implementation",
        "textDocument/prepareRename",
        "textDocument/rename",
    }
)
_DEF_METHODS = frozenset(
    {
        "textDocument/definition",
        "textDocument/typeDefinition",
        "textDocument/implementation",
    }
)
_DIAG_DEBOUNCE_S = 0.32  # Let the client’s 120 ms completion debounce finish first.


def uri_to_path(uri: str) -> Path | None:
    if not uri or not uri.startswith("file://"):
        return None
    parsed = urlparse(uri)
    raw = url2pathname(parsed.path)
    if not raw:
        return None
    if parsed.netloc and parsed.netloc not in ("", "localhost"):
        raw = f"\\\\{parsed.netloc}{raw}" if os.name == "nt" else f"//{parsed.netloc}{raw}"
    return Path(raw).resolve()


def _utf16_offset_to_index(line: str, utf16_col: int) -> int:
    if utf16_col <= 0:
        return 0
    raw = line.encode("utf-16-le")
    byte_col = min(utf16_col * 2, len(raw))
    return len(raw[:byte_col].decode("utf-16-le", errors="ignore"))


def _pos_to_offset(text: str, line: int, character: int) -> int:
    if line <= 0:
        end = text.find("\n")
        seg = text if end < 0 else text[:end]
        return _utf16_offset_to_index(seg.rstrip("\r"), character)
    lines = text.splitlines(keepends=True)
    if line >= len(lines):
        return len(text)
    offset = sum(len(lines[i]) for i in range(line))
    seg = lines[line].rstrip("\r\n")
    return offset + _utf16_offset_to_index(seg, character)


def apply_content_changes(text: str, changes: list[dict[str, Any]]) -> str:
    """Apply LSP incremental (UTF-16) or full contentChanges to `text`."""
    for change in changes:
        rng = change.get("range")
        new_text = change.get("text", "")
        if rng is None:
            text = new_text
        else:
            start = _pos_to_offset(text, rng["start"]["line"], rng["start"]["character"])
            end = _pos_to_offset(text, rng["end"]["line"], rng["end"]["character"])
            text = text[:start] + new_text + text[end:]
    return text


class _RawFdStream:
    """Minimal readline/read wrapper over os.read to avoid BufferedReader shutdown races."""

    def __init__(self, fd: int) -> None:
        self._fd = fd
        self._buf = bytearray()

    def _fill(self) -> bool:
        try:
            chunk = os.read(self._fd, 8192)
        except OSError:
            return False
        if not chunk:
            return False
        self._buf.extend(chunk)
        return True

    def readline(self) -> bytes:
        while True:
            idx = self._buf.find(b"\n")
            if idx >= 0:
                out = bytes(self._buf[: idx + 1])
                del self._buf[: idx + 1]
                return out
            if not self._fill():
                out = bytes(self._buf)
                self._buf.clear()
                return out

    def read(self, n: int) -> bytes:
        while len(self._buf) < n:
            if not self._fill():
                break
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out


def read_rpc_message(stream) -> dict[str, Any] | None:
    headers: dict[bytes, bytes] = {}
    while True:
        line = stream.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        if b":" not in line:
            continue
        key, value = line.split(b":", 1)
        headers[key.strip().lower()] = value.strip()
    length_raw = headers.get(b"content-length")
    if not length_raw:
        return None
    length = int(length_raw)
    body = stream.read(length)
    if len(body) < length:
        return None
    return json.loads(body)


def write_rpc_message(stream, message: dict[str, Any]) -> None:
    raw = json.dumps(message, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    stream.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    stream.flush()


@dataclass
class OpenDoc:
    uri: str
    language_id: str
    version: int
    text: str
    dirty: bool = False


class DocumentStore:
    """Thread-safe tracker of open editor documents and unsaved edits across backend swaps."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._docs: dict[str, OpenDoc] = {}
        self._paths: dict[Path, str] = {}

    def overlay(self, path: Path) -> str | None:
        with self._lock:
            doc = self._docs.get(self._paths.get(path, ""))
            return doc.text if doc else None

    def did_open(self, params: dict[str, Any]) -> OpenDoc | None:
        td = params.get("textDocument") or {}
        uri = td.get("uri")
        if not uri:
            return None
        doc = OpenDoc(
            uri=uri,
            language_id=td.get("languageId", "csharp"),
            version=int(td.get("version", 1)),
            text=td.get("text", ""),
            dirty=False,
        )
        with self._lock:
            self._docs[uri] = doc
            path = uri_to_path(uri)
            if path is not None:
                self._paths[path] = uri
        return doc

    def did_change(self, params: dict[str, Any]) -> OpenDoc | None:
        td = params.get("textDocument") or {}
        uri = td.get("uri")
        with self._lock:
            doc = self._docs.get(uri)
            if doc is None:
                return None
            version = int(td.get("version", doc.version + 1))
            if version <= doc.version:
                return None
            doc.version = version
            doc.text = apply_content_changes(doc.text, params.get("contentChanges") or [])
            doc.dirty = True
            return OpenDoc(doc.uri, doc.language_id, doc.version, doc.text, doc.dirty)

    def did_save(self, params: dict[str, Any]) -> OpenDoc | None:
        td = params.get("textDocument") or {}
        uri = td.get("uri")
        with self._lock:
            doc = self._docs.get(uri)
            if doc is None:
                return None
            if "text" in params and isinstance(params["text"], str):
                doc.text = params["text"]
            doc.dirty = False
            return OpenDoc(doc.uri, doc.language_id, doc.version, doc.text, doc.dirty)

    def did_close(self, params: dict[str, Any]) -> str | None:
        td = params.get("textDocument") or {}
        uri = td.get("uri")
        with self._lock:
            self._docs.pop(uri, None)
            path = uri_to_path(uri)
            if path is not None and self._paths.get(path) == uri:
                self._paths.pop(path, None)
        return uri

    def snapshot(self, uri: str) -> tuple[str, int]:
        with self._lock:
            doc = self._docs.get(uri)
            if doc is None:
                return "", 0
            return doc.text, doc.version

    def version(self, uri: str) -> int | None:
        with self._lock:
            doc = self._docs.get(uri)
            return doc.version if doc is not None else None

    def dirty_paths(self) -> set[Path]:
        out: set[Path] = set()
        with self._lock:
            docs = list(self._docs.values())
        for doc in docs:
            if doc.dirty:
                p = uri_to_path(doc.uri)
                if p is not None:
                    out.add(p)
        return out

    def open_paths(self) -> list[Path]:
        out: list[Path] = []
        with self._lock:
            docs = list(self._docs.values())
        for doc in docs:
            p = uri_to_path(doc.uri)
            if p is not None:
                out.append(p)
        return out

    def has_peer(self, uri: str | None) -> bool:
        with self._lock:
            return len(self._docs) > int(uri in self._docs)

    def all_docs(self) -> list[OpenDoc]:
        with self._lock:
            return [
                OpenDoc(d.uri, d.language_id, d.version, d.text, d.dirty)
                for d in self._docs.values()
            ]


class ChildServer:
    """Manages a single csharp-ls child process with both sync and async RPC."""

    def __init__(
        self,
        server: Path,
        slnx: Path,
        cwd: Path,
        on_server_message: Callable[["ChildServer", dict[str, Any]], None],
    ) -> None:
        self.server = server
        self.slnx = slnx
        self.cwd = cwd
        self._on_server_message = on_server_message
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._seq = itertools.count(1)
        self._pending: dict[int, Callable[[dict[str, Any]], None]] = {}
        self._load_cond = threading.Condition()
        self._loaded = False
        self._closed = False

        args = [str(server), "--solution", str(slnx), "--features", "metadata-uris"]
        self.proc = subprocess.Popen(
            args,
            cwd=cwd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self) -> None:
        assert self.proc.stdout is not None
        try:
            while True:
                msg = read_rpc_message(self.proc.stdout)
                if msg is None:
                    break
                if "method" in msg:
                    if msg["method"] == "window/logMessage":
                        text = (msg.get("params") or {}).get("message", "")
                        if (
                            "Finished loading solution" in text
                            or "Solution could not be loaded" in text
                        ):
                            with self._load_cond:
                                self._loaded = True
                                self._load_cond.notify_all()
                    self._on_server_message(self, msg)
                elif "id" in msg:
                    with self._pending_lock:
                        cb = self._pending.pop(msg["id"], None)
                    if cb is not None:
                        cb(msg)
        finally:
            self._closed = True
            with self._load_cond:
                self._loaded = True
                self._load_cond.notify_all()
            with self._pending_lock:
                callbacks = list(self._pending.values())
                self._pending.clear()
            err = {
                "jsonrpc": "2.0",
                "error": {"code": -32800, "message": "csharp-ls reloaded or exited"},
            }
            for cb in callbacks:
                try:
                    cb(err)
                except Exception:
                    pass

    def send(self, msg: dict[str, Any]) -> None:
        if self._closed or self.proc.stdin is None:
            return
        with self._write_lock:
            try:
                write_rpc_message(self.proc.stdin, msg)
            except OSError:
                self._closed = True

    def notify(self, method: str, params: Any = None) -> None:
        payload: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            payload["params"] = params
        self.send(payload)

    def call_async(
        self,
        method: str,
        params: Any,
        on_done: Callable[[dict[str, Any]], None],
    ) -> int:
        req_id = next(self._seq)
        with self._pending_lock:
            if self._closed:
                on_done(
                    {
                        "jsonrpc": "2.0",
                        "error": {"code": -32001, "message": "csharp-ls closed"},
                    }
                )
                return req_id
            self._pending[req_id] = on_done
        payload: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            payload["params"] = params
        self.send(payload)
        return req_id

    def call(self, method: str, params: Any = None, timeout: float = 120.0) -> dict[str, Any]:
        ev = threading.Event()
        box: list[dict[str, Any]] = []

        def _done(resp: dict[str, Any]) -> None:
            box.append(resp)
            ev.set()

        req_id = self.call_async(method, params, _done)
        if not ev.wait(timeout):
            with self._pending_lock:
                self._pending.pop(req_id, None)
            return {
                "jsonrpc": "2.0",
                "error": {"code": -32002, "message": f"Request {method} timed out"},
            }
        return box[0]

    def wait_loaded(self, timeout: float = 60.0) -> bool:
        with self._load_cond:
            return self._load_cond.wait_for(lambda: self._loaded, timeout=timeout)

    def stop(self, already_shutdown: bool = False) -> None:
        if self.proc.poll() is not None:
            return
        if not already_shutdown:
            try:
                self.call("shutdown", timeout=2.0)
                self.notify("exit")
            except Exception:
                pass
        try:
            self.proc.wait(timeout=2.0)
        except Exception:
            pass
        if self.proc.poll() is None:
            try:
                self.proc.terminate()
                self.proc.wait(timeout=1.0)
            except Exception:
                self.proc.kill()


def _extract_uris(result: Any) -> list[str]:
    if not result:
        return []
    items = result if isinstance(result, list) else [result]
    uris: list[str] = []
    for item in items:
        if not isinstance(item, dict):
            continue
        uri = item.get("uri") or item.get("targetUri")
        if isinstance(uri, str):
            uris.append(uri)
    return uris


def _filter_metadata_uris(result: Any) -> Any:
    """Strip csharp:/ decompiled URIs so standard LSP clients never receive unknown schemes."""
    if not result:
        return result
    if isinstance(result, dict):
        uri = result.get("uri") or result.get("targetUri")
        return None if isinstance(uri, str) and uri.startswith("csharp:") else result
    if isinstance(result, list):
        kept = [
            item
            for item in result
            if not (
                isinstance(item, dict)
                and isinstance(item.get("uri") or item.get("targetUri"), str)
                and (item.get("uri") or item.get("targetUri")).startswith("csharp:")
            )
        ]
        return kept
    return result


@dataclass
class Prefetch:
    key: tuple[str, int, int, int, int]
    child: ChildServer
    rid: int
    future: Future
    member_key: tuple[str, int, int, str] | None = None


def _extract_typing_batch(changes: list[dict[str, Any]]) -> tuple[int, int, str] | None:
    """Return (line, final_col, inserted_text) for contiguous single-char typing batches."""
    if not changes or len(changes) > 8:
        return None
    line: int | None = None
    expected_col: int | None = None
    chars: list[str] = []
    for change in changes:
        span = change.get("range")
        ch = change.get("text", "")
        if not span or span.get("start") != span.get("end") or len(ch) != 1:
            return None
        if ch != "." and not (ch.isascii() and (ch.isalnum() or ch == "_")):
            return None
        start = span["start"]
        cur_line = int(start["line"])
        cur_col = int(start["character"])
        if line is None:
            line = cur_line
            expected_col = cur_col + 1
        else:
            if cur_line != line or cur_col != expected_col:
                return None
            expected_col += 1
        chars.append(ch)
    assert line is not None and expected_col is not None
    return line, expected_col, "".join(chars)


def _member_access_context(
    doc_uri: str, doc_text: str, line: int, col: int
) -> tuple[tuple[str, int, int, str], str] | None:
    """If (line, col) is at `receiver.[ident]` end, return ((uri, line, dot_col, before_ident), ident)."""
    rows = doc_text.splitlines()
    if not 0 <= line < len(rows):
        return None
    row = rows[line]
    end = _utf16_offset_to_index(row, col)
    if end < len(row) and (row[end].isalnum() or row[end] == "_"):
        return None
    left = row[:end]
    if "//" in left or '"' in left or "/*" in left:
        return None
    start = end
    while start > 0 and (row[start - 1].isalnum() or row[start - 1] == "_"):
        start -= 1
    before_ident = row[:start]
    if not before_ident.endswith(".") or len(before_ident) < 2:
        return None
    prev_ch = before_ident[-2]
    if not (prev_ch.isalnum() or prev_ch in "_)]"):
        return None
    dot_col = len(before_ident.encode("utf-16-le")) // 2
    return (doc_uri, line, dot_col, before_ident), row[start:end]


def _raw_items_have_text_edit(resp: dict[str, Any]) -> bool:
    result = resp.get("result")
    items = result.get("items") if isinstance(result, dict) else result
    if not isinstance(items, list):
        return False
    return any(isinstance(it, dict) and it.get("textEdit") is not None for it in items)


class UnityLspProxy:
    """Non-blocking stdio LSP proxy with DLL reuse, on-demand promotion, hover & completion."""

    def __init__(
        self,
        root: Path,
        server: Path,
        cache_dir: Path,
        mode: str = "auto",
        in_stream=None,
        out_stream=None,
    ) -> None:
        self.root = root.resolve()
        self.server = server
        self.cache_dir = cache_dir
        self.mode = mode
        self.in_stream = in_stream if in_stream is not None else _RawFdStream(sys.stdin.fileno())
        self.out_stream = out_stream if out_stream is not None else sys.stdout.buffer
        self._out_lock = threading.Lock()
        self._swap_lock = threading.RLock()
        # Separate interactive pool from push diagnostics (P0-1: zero worker starvation!)
        self._pool = ThreadPoolExecutor(max_workers=4, thread_name_prefix="winc-lsp")
        self._diag_pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix="winc-diag")

        self.workspace = UnityWorkspace(self.root)
        self.docs = DocumentStore()
        self.type_index = TypeIndex()
        self.hover_enhancer = HoverEnhancer(self.workspace, self.type_index, self.docs.overlay)
        self.completion_enhancer = CompletionEnhancer(
            self.workspace,
            self.type_index,
            self.hover_enhancer.core_managed_index,
            self.hover_enhancer.annotations,
        )

        self.active_projects: set[str] = set()
        self.slnx_path: Path | None = None
        self.child: ChildServer | None = None
        # Roslyn binds an entire solution. A caller's version alone cannot
        # identify the signature of a method declared in another buffer.
        self._revision = 0
        self.generation = 0
        self._diag_gen: dict[str, int] = {}

        # P0-1: Isolated single-flight push diagnostics with immediate $/cancelRequest on supersede.
        self._push_diag_enabled = os.environ.get("WINC_UNITY_LSP_PULL_DIAG", "0") != "1"
        self._diag_timers_lock = threading.Lock()
        self._diag_timers: dict[str, threading.Timer] = {}
        self._inflight_diag: dict[str, tuple[ChildServer, int]] = {}
        self._warmed_indexes = False
        self._prefetched: Prefetch | None = None
        self._completion_due: tuple[float, tuple, ChildServer, tuple[str, int, int, str] | None] | None = None
        self._local_filter: tuple[str, int, int] | None = None
        self._active_completions = 0

        # Active client_id -> (child, child_req_id) for instant $/cancelRequest forwarding
        self._inflight_lock = threading.Lock()
        self._inflight: dict[Any, tuple[ChildServer, int]] = {}
        self._background_actions: set[Any] = set()  # protected by _inflight_lock
        self._warmup_req: tuple[ChildServer, int] | None = None  # protected by _inflight_lock
        self._warmed_gen = 0
        # Only the dispatcher mutates deferred requests and their deadlines.
        self._deferred_actions: dict[Any, dict] = {}
        self._actions_after = 0.0
        self._deferred_decor: dict[Any, tuple[str, Any]] = {}
        self._decor_after = 0.0

        # Bounded LRU cache for completionItem/resolve to avoid duplicate Tab-accept stalls.
        self._resolve_lock = threading.Lock()
        self._resolve_cache: OrderedDict[tuple[int, str], dict[str, Any]] = OrderedDict()

        self._init_params: dict[str, Any] = {}
        self._cached_config: dict[str, Any] = {}
        self._registered_watchers = False
        self._client_metadata_uris = False
        self._deferred_initialized = False
        self._shutdown_requested = False
        self._incoming: queue.Queue[dict[str, Any] | None] = queue.Queue()
        self._client_pending: dict[Any, tuple[threading.Event, list[dict[str, Any]]]] = {}
        self._client_req_seq = itertools.count(100000)

    def _send_to_client(self, msg: dict[str, Any]) -> None:
        with self._out_lock:
            try:
                write_rpc_message(self.out_stream, msg)
            except OSError:
                pass

    def _send_reply(self, req_id: Any, resp: dict[str, Any]) -> None:
        out: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id}
        if "error" in resp:
            out["error"] = resp["error"]
        else:
            out["result"] = resp.get("result")
        self._send_to_client(out)

    def _source_changed(self, uri: str | None = None) -> None:
        self._revision += 1
        self._diag_gen.clear()
        self.hover_enhancer.invalidate_generation()
        with self._resolve_lock:
            self._resolve_cache.clear()
        # Roslyn pull results belong to the solution. Recheck unchanged callers
        # once per quiet period, serially on the existing low priority queue.
        self._cancel_diag_for_uri("")
        if not self._push_diag_enabled or self.generation == 0 or self._shutdown_requested:
            return
        if self.child is None or not self.child._loaded or not self.docs.has_peer(uri):
            return
        revision, generation = self._revision, self.generation

        def refresh() -> None:
            with self._diag_timers_lock:
                if self._diag_timers.get("") is not timer:
                    return
                self._diag_timers.pop("")
            if self._shutdown_requested or revision != self._revision:
                return
            for other in self.docs.all_docs():
                if other.uri != uri and other.uri.startswith("file://"):
                    try:
                        self._diag_pool.submit(self._run_push_diagnostics, other.uri, other.version,
                                               generation, revision)
                    except RuntimeError:
                        if not self._shutdown_requested:
                            raise
                        return

        timer = threading.Timer(0.65, refresh)
        timer.daemon = True
        with self._diag_timers_lock:
            self._diag_timers[""] = timer
            timer.start()

    def _cancel_diag_for_uri(self, uri: str) -> None:
        with self._diag_timers_lock:
            t = self._diag_timers.pop(uri, None)
            if t is not None:
                t.cancel()
            active = self._inflight_diag.pop(uri, None)
        if active is not None:
            child, req_id = active
            child.notify("$/cancelRequest", {"id": req_id})

    def _cancel_all_diag_timers(self) -> None:
        with self._diag_timers_lock:
            for t in self._diag_timers.values():
                t.cancel()
            self._diag_timers.clear()
            actives = list(self._inflight_diag.values())
            self._inflight_diag.clear()
        for child, req_id in actives:
            child.notify("$/cancelRequest", {"id": req_id})

    def _schedule_diagnostics(self, uri: str, delay_s: float = _DIAG_DEBOUNCE_S) -> None:
        if not self._push_diag_enabled or self._shutdown_requested or not uri.startswith("file://"):
            return
        child = self.child
        if child is None or not child._loaded:
            # P0-1: Defer startup diagnostics until `Finished loading solution` fires!
            return
        ver = self.docs.version(uri)
        gen = self.generation
        revision = self._revision
        if ver is None or gen == 0:
            return

        # Cancel any pending timer AND any in-flight Roslyn diagnostic for this URI immediately!
        self._cancel_diag_for_uri(uri)

        def _fire() -> None:
            with self._diag_timers_lock:
                if self._diag_timers.get(uri) is not timer:
                    return
                self._diag_timers.pop(uri, None)
            if not self._shutdown_requested:
                self._diag_pool.submit(self._run_push_diagnostics, uri, ver, gen, revision)

        with self._diag_timers_lock:
            if delay_s <= 0:
                self._diag_pool.submit(self._run_push_diagnostics, uri, ver, gen, revision)
            else:
                timer = threading.Timer(delay_s, _fire)
                timer.daemon = True
                self._diag_timers[uri] = timer
                timer.start()

    def _run_push_diagnostics(self, uri: str, expected_ver: int, expected_gen: int, revision: int) -> None:
        if self._shutdown_requested:
            return
        child = self.child
        if child is None or self.generation != expected_gen:
            return
        if self._revision != revision or self.docs.version(uri) != expected_ver:
            return

        ev = threading.Event()
        box: list[dict[str, Any]] = []

        def _done(r: dict[str, Any]) -> None:
            box.append(r)
            ev.set()

        req_id = child.call_async("textDocument/diagnostic", {"textDocument": {"uri": uri}}, _done)
        with self._diag_timers_lock:
            self._inflight_diag[uri] = (child, req_id)
        try:
            if not ev.wait(20.0):
                child.notify("$/cancelRequest", {"id": req_id})
                return
        finally:
            with self._diag_timers_lock:
                cur = self._inflight_diag.get(uri)
                if cur is not None and cur[1] == req_id:
                    self._inflight_diag.pop(uri, None)

        resp = box[0]
        if self._shutdown_requested or self.generation != expected_gen:
            return
        if self._revision != revision or self.docs.version(uri) != expected_ver:
            return
        result = resp.get("result")
        if not isinstance(result, dict):
            return
        items = result.get("items")
        if isinstance(items, list):
            self._send_to_client(
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {
                        "uri": uri,
                        "version": expected_ver,
                        "diagnostics": items,
                    },
                }
            )

    def _cancel_warmup(self) -> None:
        with self._inflight_lock:
            active, self._warmup_req = self._warmup_req, None
        if active is not None:
            active[0].notify("$/cancelRequest", {"id": active[1]})

    def _run_completion_warmup(self, uri: str, expected_gen: int) -> None:
        if self._shutdown_requested or self.generation != expected_gen:
            return
        if time.monotonic() < self._decor_after or self._active_completions > 0:
            return
        child = self.child
        if child is None or not child._loaded:
            return
        ev = threading.Event()

        def _done(_r: dict[str, Any]) -> None:
            with self._inflight_lock:
                cur = self._warmup_req
                if cur is not None and cur[0] is child:
                    self._warmup_req = None
            ev.set()

        req_id = child.call_async(
            "textDocument/completion",
            {
                "textDocument": {"uri": uri},
                "position": {"line": 0, "character": 0},
                "context": {"triggerKind": 1},
            },
            _done,
        )
        with self._inflight_lock:
            if not ev.is_set():
                self._warmup_req = (child, req_id)
        ev.wait(10.0)

    def _on_solution_loaded(self) -> None:
        """Schedule initial diagnostics for open docs and warm completion indexes off critical path."""
        docs = self.docs.all_docs()
        for doc in docs:
            self._schedule_diagnostics(doc.uri, delay_s=0.02)
        if not self._warmed_indexes:
            self._warmed_indexes = True
            self._diag_pool.submit(self.completion_enhancer.warm_indexes)
        if docs and self._warmed_gen != self.generation:
            self._warmed_gen = self.generation
            self._diag_pool.submit(self._run_completion_warmup, docs[0].uri, self.generation)

    def _handle_child_message(self, child: ChildServer, msg: dict[str, Any]) -> None:
        if child is not self.child and self.child is not None:
            if "id" in msg:
                child.send({"jsonrpc": "2.0", "id": msg["id"], "result": None})
            return

        method = msg.get("method", "")
        is_request = "id" in msg

        if is_request:
            req_id = msg["id"]
            if method == "workspace/configuration":
                items = (msg.get("params") or {}).get("items") or []
                if self.generation == 1 and not self._cached_config:
                    resp = self._forward_server_request_to_client(method, msg.get("params"))
                    result = resp.get("result")
                    if isinstance(result, list):
                        self._cached_config["items"] = result
                        child.send({"jsonrpc": "2.0", "id": req_id, "result": result})
                        return
                cached = self._cached_config.get("items")
                if isinstance(cached, list) and len(cached) == len(items):
                    value = cached
                else:
                    value = [{} for _ in items]
                child.send({"jsonrpc": "2.0", "id": req_id, "result": value})
                return
            if method == "client/registerCapability":
                if not self._registered_watchers:
                    self._registered_watchers = True
                    resp = self._forward_server_request_to_client(method, msg.get("params"))
                    child.send({"jsonrpc": "2.0", "id": req_id, "result": resp.get("result")})
                else:
                    child.send({"jsonrpc": "2.0", "id": req_id, "result": None})
                return
            if method == "window/workDoneProgress/create":
                if self.generation == 1:
                    resp = self._forward_server_request_to_client(method, msg.get("params"))
                    child.send({"jsonrpc": "2.0", "id": req_id, "result": resp.get("result")})
                else:
                    child.send({"jsonrpc": "2.0", "id": req_id, "result": None})
                return
            resp = self._forward_server_request_to_client(method, msg.get("params"))
            out: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id}
            if "error" in resp:
                out["error"] = resp["error"]
            else:
                out["result"] = resp.get("result")
            child.send(out)
            return

        if method == "$/progress" and self.generation > 1:
            return
        if method == "window/logMessage":
            txt = (msg.get("params") or {}).get("message", "")
            if "Finished loading solution" in txt:
                self._on_solution_loaded()
        self._send_to_client(msg)

    def _forward_server_request_to_client(
        self, method: str, params: Any, timeout: float = 10.0
    ) -> dict[str, Any]:
        proxy_id = f"winc-unity-{next(self._client_req_seq)}"
        ev = threading.Event()
        box: list[dict[str, Any]] = []
        self._client_pending[proxy_id] = (ev, box)
        payload: dict[str, Any] = {"jsonrpc": "2.0", "id": proxy_id, "method": method}
        if params is not None:
            payload["params"] = params
        self._send_to_client(payload)
        if not ev.wait(timeout):
            self._client_pending.pop(proxy_id, None)
            return {"result": None}
        return box[0]

    def _materialize_and_start_child(
        self, target_active: set[str], replay_docs: bool
    ) -> dict[str, Any]:
        with self._swap_lock:
            self._cancel_warmup()
            self._preempt_actions()
            self._cancel_all_diag_timers()
            dirty = self.docs.dirty_paths()
            slnx, final_active = self.workspace.materialize_solution(
                target_active, self.cache_dir, dirty_files=dirty, rewrite_dlls=True
            )
            old_child = self.child
            self.child = None
            if old_child is not None:
                old_child.stop()

            self.generation += 1
            self._revision += 1
            with self._resolve_lock:
                self._resolve_cache.clear()
            self.hover_enhancer.invalidate_generation()
            self.slnx_path = slnx
            self.active_projects = set(final_active)

            child = ChildServer(
                server=self.server,
                slnx=slnx,
                cwd=self.root,
                on_server_message=self._handle_child_message,
            )
            self.child = child
            init_resp = child.call("initialize", self._init_params)

            if replay_docs:
                child.notify("initialized", {})
                docs = self.docs.all_docs()
                for doc in docs:
                    child.notify(
                        "textDocument/didOpen",
                        {
                            "textDocument": {
                                "uri": doc.uri,
                                "languageId": doc.language_id,
                                "version": doc.version,
                                "text": doc.text,
                            }
                        },
                    )
                child.wait_loaded(timeout=60.0)
                for doc in docs:
                    self._schedule_diagnostics(doc.uri, delay_s=0.02)
            return init_resp

    def _promote_projects(self, extra: set[str]) -> bool:
        with self._swap_lock:
            missing = (
                {p for p in extra if p in self.workspace.projects_by_name}
                - self.active_projects
            )
            if not missing:
                return False
            new_active = self.active_projects | missing
            self._materialize_and_start_child(new_active, replay_docs=True)
            return True

    def _reload_from_disk(self) -> None:
        with self._swap_lock:
            self.workspace.refresh()
            self.type_index.invalidate()
            self.hover_enhancer.core_managed_index.invalidate()
            self.hover_enhancer.managed_index.invalidate()
            kept = self.active_projects & set(self.workspace.projects_by_name)
            for path in self.docs.open_paths():
                kept.update(self.workspace.projects_for_file(path))
            if not kept:
                kept = self.workspace.choose_initial_active(self.mode, self.docs.open_paths())
            self._materialize_and_start_child(kept, replay_docs=True)

    def _resolve_projects_for_uris(self, uris: list[str]) -> set[str]:
        found: set[str] = set()
        deferred_dlls: dict[str, Path] | None = None
        for uri in uris:
            if uri.startswith("file://"):
                p = uri_to_path(uri)
                if p is not None:
                    found.update(self.workspace.projects_for_file(p))
            elif uri.startswith("csharp:"):
                full_type = extract_decompiled_type(uri)
                if full_type:
                    if deferred_dlls is None:
                        deferred_dlls = self.workspace.dll_map()
                    found.update(self.type_index.lookup(full_type, deferred_dlls))
        return found

    def _ensure_cross_assembly_loaded(self, params: dict[str, Any]) -> None:
        child = self.child
        assert child is not None
        td = params.get("textDocument") or {}
        req_uri = td.get("uri", "")
        req_path = uri_to_path(req_uri)
        req_projects = set(self.workspace.projects_for_file(req_path)) if req_path else set()
        req_is_package = bool(req_projects) and not any(
            self.workspace.projects_by_name[p].is_editable for p in req_projects
        )

        def_resp = child.call(
            "textDocument/definition",
            {"textDocument": {"uri": req_uri}, "position": params.get("position")},
            timeout=30.0,
        )
        decl_projects = self._resolve_projects_for_uris(_extract_uris(def_resp.get("result")))

        needed: set[str] = set()
        if decl_projects:
            for decl in decl_projects:
                rev = self.workspace.reverse_closure(decl)
                needed.update(rev & self.workspace.editable_projects)
                if self.workspace.projects_by_name[decl].is_editable or req_is_package:
                    needed.add(decl)
        else:
            needed.update(self.workspace.editable_projects)

        if needed - self.active_projects:
            self._promote_projects(needed)

    def _finish_deferred_initialized(self) -> None:
        if not self._deferred_initialized:
            return
        self._deferred_initialized = False
        child = self.child
        assert child is not None
        open_paths = self.docs.open_paths()
        initial = self.workspace.choose_initial_active(self.mode, open_paths)
        dirty = self.docs.dirty_paths()
        _, final_active = self.workspace.materialize_solution(
            initial, self.cache_dir, dirty_files=dirty, rewrite_dlls=True
        )
        self.active_projects = set(final_active)
        child.notify("initialized", {})
        docs = self.docs.all_docs()
        for doc in docs:
            child.notify(
                "textDocument/didOpen",
                {
                    "textDocument": {
                        "uri": doc.uri,
                        "languageId": doc.language_id,
                        "version": doc.version,
                        "text": doc.text,
                    }
                },
            )
            self._schedule_diagnostics(doc.uri, delay_s=0.05)

    def _client_reader_loop(self) -> None:
        while True:
            msg = read_rpc_message(self.in_stream)
            if msg is None:
                self._incoming.put(None)
                break
            # Route client responses to pending server-to-client requests immediately.
            if "method" not in msg and "id" in msg and msg["id"] in self._client_pending:
                entry = self._client_pending.pop(msg["id"], None)
                if entry is not None:
                    ev, box = entry
                    box.append(msg)
                    ev.set()
                continue
            # Forward $/cancelRequest immediately (0 ms delay, bypasses queue!).
            if msg.get("method") == "$/cancelRequest":
                target_id = (msg.get("params") or {}).get("id")
                with self._inflight_lock:
                    entry = self._inflight.get(target_id)
                if entry is not None:
                    child, child_req_id = entry
                    child.notify("$/cancelRequest", {"id": child_req_id})
                else:
                    self._incoming.put(msg)  # May still be queued or deferred.
                continue
            if msg.get("method") in ("textDocument/didChange", "textDocument/completion"):
                # The dispatcher may be waiting on a synchronous navigation request.
                self._cancel_warmup()
                self._cancel_running_actions()
            self._incoming.put(msg)

    def _cancel_running_actions(self) -> None:
        with self._inflight_lock:
            active = [self._inflight[i] for i in self._background_actions]
            self._background_actions.clear()
        for child, child_id in active:
            child.notify("$/cancelRequest", {"id": child_id})

    def _preempt_actions(self) -> None:
        # Also catch actions dispatched after the reader enqueued this message.
        self._cancel_running_actions()
        for i in list(self._deferred_actions):
            self._cancel_deferred(i)

    def _cancel_deferred(self, req_id: Any) -> bool:
        if self._deferred_actions.pop(req_id, None) is not None:
            self._send_reply(req_id, {"error": {"code": -32800, "message": "Code action cancelled"}})
            return True
        if self._deferred_decor.pop(req_id, None) is not None:
            self._send_reply(req_id, {"error": {"code": -32800, "message": "Request cancelled"}})
            return True
        return False

    def _flush_actions(self) -> None:
        for i, params in self._deferred_actions.items():
            self._forward_async(i, "textDocument/codeAction", params, background_action=True)
        self._deferred_actions.clear()

    def _flush_decor(self) -> None:
        if not self._deferred_decor:
            return
        pending = list(self._deferred_decor.items())
        self._deferred_decor.clear()
        for req_id, (method, params) in pending:
            self._forward_async(req_id, method, params)

    def _completion_busy(self) -> bool:
        if self._active_completions > 0 or self._completion_due is not None:
            return True
        return self._prefetched is not None and not self._prefetched.future.done()

    def _should_defer_decor(self, now: float) -> bool:
        return now < self._decor_after or self._completion_busy()

    def _forward_async(
        self,
        req_id: Any,
        method: str,
        params: Any,
        transform: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
        *,
        background_action: bool = False,
    ) -> None:
        """Forward a request to child non-blockingly and run optional transform on worker pool."""
        child = self.child
        if child is None:
            self._send_reply(
                req_id,
                {"error": {"code": -32001, "message": "Language server not initialized"}},
            )
            return

        revision = self._revision

        sensitive = (
            "textDocument/hover", "textDocument/signatureHelp",
            "textDocument/diagnostic", "completionItem/resolve", "textDocument/completion",
        )

        def deliver(response: dict[str, Any]) -> None:
            if revision != self._revision and method in sensitive:
                response = {"error": {"code": -32801, "message": "Document content changed"}}
            self._send_reply(req_id, response)

        finished = False

        def _on_done(resp: dict[str, Any]) -> None:
            nonlocal finished
            with self._inflight_lock:
                finished = True
                self._background_actions.discard(req_id)
                self._inflight.pop(req_id, None)
            if transform is None or (revision != self._revision and method in sensitive):
                deliver(resp)
                return

            def _finish() -> None:
                try:
                    out_resp = transform(resp)
                except Exception:
                    out_resp = resp
                deliver(out_resp)

            self._pool.submit(_finish)

        child_req_id = child.call_async(method, params, _on_done)
        with self._inflight_lock:
            if not finished:  # A closed or very fast child can reply inline.
                self._inflight[req_id] = (child, child_req_id)
                if background_action:
                    self._background_actions.add(req_id)

    def run(self) -> None:
        reader = threading.Thread(target=self._client_reader_loop, daemon=True)
        reader.start()
        try:
            while True:
                # Prefer already queued edits/cancellations over speculative work.
                now = time.monotonic()
                deadlines = []
                if self._completion_due:
                    deadlines.append(self._completion_due[0])
                if self._deferred_decor and not self._completion_busy():
                    deadlines.append(self._decor_after)
                if self._deferred_actions:
                    deadlines.append(self._actions_after)
                if self._deferred_initialized:
                    deadlines.append(now + 0.08)
                timeout = max(0.0, min(deadlines) - now) if deadlines else None
                try:
                    msg = self._incoming.get(timeout=timeout)
                except queue.Empty:
                    now = time.monotonic()
                    if self._completion_due and self._completion_due[0] <= now:
                        self._start_prefetch()
                    elif self._deferred_decor and not self._should_defer_decor(now):
                        self._flush_decor()
                    elif self._deferred_actions and self._actions_after <= now:
                        self._flush_actions()
                    else:
                        self._finish_deferred_initialized()
                    continue
                if msg is None:
                    break
                if msg.get("_internal") == "completion_done":
                    self._active_completions = max(0, self._active_completions - 1)
                    if not self._completion_busy():
                        self._decor_after = min(self._decor_after, time.monotonic())
                        self._flush_decor()
                    continue
                self._dispatch_client_message(msg)
                if self._shutdown_requested and msg.get("method") == "exit":
                    break
        finally:
            self._cancel_warmup()
            self._cancel_all_diag_timers()
            self._pool.shutdown(wait=False)
            self._diag_pool.shutdown(wait=False)
            if self.child is not None:
                self.child.stop(already_shutdown=self._shutdown_requested)

    def _discard_prefetch(self) -> None:
        self._completion_due = None
        pending, self._prefetched = self._prefetched, None
        if pending and not pending.future.done():
            pending.child.notify("$/cancelRequest", {"id": pending.rid})

    def _plan_completion(self, doc: OpenDoc, changes: list[dict]) -> None:
        """Use part of Winc's 120 ms delay. Start member prefetch immediately and keep across typing."""
        if not self.completion_enhancer.snippets or not self.child:
            self._discard_prefetch()
            return
        batch = _extract_typing_batch(changes)
        if batch is None:
            self._discard_prefetch()
            return
        line, col, inserted = batch
        mctx = _member_access_context(doc.uri, doc.text, line, col)
        if mctx is not None:
            member_key, ident_tail = mctx
            dot_col = member_key[2]
            # Keep an existing in-flight or completed prefetch for the SAME receiver across `.p` -> `.per`!
            cur = self._prefetched
            if (
                cur is not None
                and cur.member_key == member_key
                and cur.child is self.child
                and not (cur.future.done() and "error" in cur.future.result())
            ):
                self._completion_due = None
                return
            self._discard_prefetch()
            # Once the editor already owns this receiver's member list, it filters locally at 0 ms.
            if ident_tail and self._local_filter == (doc.uri, line, dot_col):
                return
            trigger = 2 if not ident_tail and inserted.endswith(".") else 1
            self._completion_due = (
                time.monotonic(),
                (doc.uri, doc.version, line, col, trigger),
                self.child,
                member_key,
            )
            self._start_prefetch()
            return

        self._discard_prefetch()
        if "." in inserted:
            return
        rows = doc.text.splitlines()
        if not 0 <= line < len(rows):
            return
        row = rows[line]
        end = _utf16_offset_to_index(row, col)
        if end < len(row) and (row[end].isalnum() or row[end] == "_"):
            return
        left = row[:end]
        if "//" in left or '"' in left or "/*" in left:
            return
        start = end
        while start > 0 and (row[start - 1].isalnum() or row[start - 1] == "_"):
            start -= 1
        if left[:start].strip() or end - start not in (2, 3):
            return
        self._completion_due = (
            time.monotonic() + _PREFETCH_DELAY_S,
            (doc.uri, doc.version, line, col, 1),
            self.child,
            None,
        )

    def _start_prefetch(self) -> None:
        if self._completion_due is None:
            return
        _, key, child, member_key = self._completion_due
        self._completion_due = None
        uri, version, line, col, trigger = key
        if child is not self.child or self.docs.version(uri) != version:
            return
        context: dict[str, Any] = {"triggerKind": trigger}
        if trigger == 2:
            context["triggerCharacter"] = "."
        params = dict(textDocument=dict(uri=uri), position=dict(line=line, character=col), context=context)
        future: Future = Future()
        rid = child.call_async("textDocument/completion", params, future.set_result)
        self._prefetched = Prefetch(key, child, rid, future, member_key=member_key)

    def _dispatch_client_message(self, msg: dict[str, Any]) -> None:
        method = msg.get("method", "")
        params = msg.get("params")
        req_id = msg.get("id")
        is_request = "id" in msg

        if method == "$/cancelRequest":
            target = (params or {}).get("id")
            if not self._cancel_deferred(target):
                with self._inflight_lock:
                    active = self._inflight.get(target)
                if active:
                    active[0].notify(method, {"id": active[1]})
            return
        if method in ("textDocument/didChange", "textDocument/completion",
                      "textDocument/didClose", "shutdown"):
            self._cancel_warmup()
            self._preempt_actions()
        if method == "textDocument/didChange":
            now = time.monotonic()
            self._actions_after = now + _ACTION_QUIET_S
            self._decor_after = now + _DECOR_QUIET_S

        if method in ("textDocument/didOpen", "textDocument/didClose",
                      "workspace/didChangeWatchedFiles", "shutdown"):
            self._discard_prefetch()
            self._local_filter = None
            if method == "shutdown":
                for rid in list(self._deferred_decor):
                    self._cancel_deferred(rid)
        if method == "initialize":
            self._init_params = params or {}
            completion = self._init_params.get("capabilities", {}).get("textDocument", {}).get("completion") or {}
            self.completion_enhancer.snippets = bool(completion.get("completionItem", {}).get("snippetSupport"))
            initial = self.workspace.choose_initial_active(self.mode)
            resp = self._materialize_and_start_child(initial, replay_docs=False)
            if self._push_diag_enabled and isinstance(resp.get("result"), dict):
                caps = resp["result"].get("capabilities")
                if isinstance(caps, dict) and "diagnosticProvider" in caps:
                    new_caps = {k: v for k, v in caps.items() if k != "diagnosticProvider"}
                    resp = dict(resp, result=dict(resp["result"], capabilities=new_caps))
            self._send_reply(req_id, resp)
            return

        if method == "initialized":
            if self.workspace.should_defer_editable(self.mode):
                self._deferred_initialized = True
            else:
                assert self.child is not None
                self.child.notify("initialized", params or {})
            return

        if method == "shutdown":
            self._finish_deferred_initialized()
            self._shutdown_requested = True
            self._cancel_all_diag_timers()
            resp = self.child.call("shutdown", params) if self.child else {"result": None}
            self._send_reply(req_id, resp)
            return

        if method == "exit":
            if self.child is not None:
                self.child.notify("exit")
            return

        if method == "textDocument/didOpen":
            doc = self.docs.did_open(params or {})
            if doc is not None:
                self._source_changed(doc.uri)
            if self._deferred_initialized:
                self._finish_deferred_initialized()
                return
            assert self.child is not None
            if doc is not None:
                p = uri_to_path(doc.uri)
                if p is not None:
                    owners = set(self.workspace.projects_for_file(p))
                    if owners and not (owners <= self.active_projects):
                        self._promote_projects(owners)
                        return
            self.child.notify(method, params)
            if doc is not None:
                self._schedule_diagnostics(doc.uri, delay_s=0.02)
            return

        if self._deferred_initialized:
            self._finish_deferred_initialized()

        assert self.child is not None

        if method == "textDocument/didChange":
            doc = self.docs.did_change(params or {})
            if doc is not None:
                self._source_changed(doc.uri)
                self.child.notify(method, params)
                self.completion_enhancer.history.observe(doc.uri, doc.version, doc.text)
                self._schedule_diagnostics(doc.uri, delay_s=_DIAG_DEBOUNCE_S)
                changes = params.get("contentChanges") or []
                if self.completion_enhancer.snippets:
                    # Winc refreshes light bulbs on diagnostics. Keep these off the
                    # backend during the next short pause, preserving explicit actions.
                    self._actions_after = time.monotonic() + 0.8
                batch = _extract_typing_batch(changes)
                if batch is None or "." in batch[2]:
                    self._local_filter = None
                self._plan_completion(doc, changes)
            return

        if method == "textDocument/didSave":
            doc = self.docs.did_save(params or {})
            self._source_changed(doc.uri if doc else None)
            self._discard_prefetch()
            self.child.notify(method, params)
            if doc is not None:
                self._schedule_diagnostics(doc.uri, delay_s=0.0)
            return

        if method == "textDocument/didClose":
            uri = self.docs.did_close(params or {})
            self.child.notify(method, params)
            if uri:
                self._source_changed(uri)
                self.completion_enhancer.history.close(uri)
                self.completion_enhancer.forget_document(uri)
                self._diag_gen.pop(uri, None)
                self._cancel_diag_for_uri(uri)
                if self._push_diag_enabled:
                    self._send_to_client(
                        {
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": {"uri": uri, "diagnostics": []},
                        }
                    )
            return

        if method == "workspace/didChangeWatchedFiles":
            changes = (params or {}).get("changes") or []
            needs_reload = False
            forwarded_changes: list[dict[str, Any]] = []
            for ch in changes:
                uri = ch.get("uri", "")
                low = uri.lower()
                ctype = ch.get("type")
                if low.endswith(_WATCHED_EXTS):
                    needs_reload = True
                    break
                if low.endswith(".cs"):
                    p = uri_to_path(uri)
                    if ctype == 1:
                        # Winc atomic save (write temp + rename) reports Created (1) on existing files.
                        if p is None or not self.workspace.projects_for_file(p):
                            needs_reload = True
                            break
                        if self.docs.version(uri) is not None:
                            continue
                        forwarded_changes.append(dict(ch, type=2))
                        continue
                    if ctype == 3:
                        if p is not None and not p.exists():
                            needs_reload = True
                            break
                        if self.docs.version(uri) is not None:
                            continue
                        forwarded_changes.append(dict(ch, type=2))
                        continue
                    if ctype == 2 and self.docs.version(uri) is not None:
                        continue
                forwarded_changes.append(ch)
            if needs_reload:
                try:
                    self._reload_from_disk()
                except Exception:
                    self.child.notify(method, params)
                return
            if forwarded_changes:
                self._source_changed()
                self.child.notify(method, {"changes": forwarded_changes})
            return

        if not is_request:
            self.child.notify(method, params)
            return

        # --- Non-blocking request handling ---
        if method == "textDocument/codeAction" and isinstance(params, dict):
            trigger = (params.get("context") or {}).get("triggerKind")
            if trigger != 1 and time.monotonic() < self._actions_after:
                if trigger == 2:
                    self._send_reply(req_id, {"result": []})
                else:
                    # Winc 0.3.1030 omits triggerKind even for Cmd+. and caches [].
                    # Forward after quiet time unless another edit/completion supersedes it.
                    self._deferred_actions[req_id] = params
                return
            self._forward_async(req_id, method, params, background_action=trigger != 1)
            return

        if method in _DECOR_METHODS:
            if self._should_defer_decor(time.monotonic()):
                self._deferred_decor[req_id] = (method, params)
                return
            self._forward_async(req_id, method, params)
            return

        if method == "textDocument/completion" and isinstance(params, dict):
            td_uri = (params.get("textDocument") or {}).get("uri", "")
            pos_param = params.get("position") or {}
            doc_text, doc_ver = self.docs.snapshot(td_uri)
            line = int(pos_param.get("line", 0))
            char = int(pos_param.get("character", 0))

            completion_revision = self._revision

            def _enhance_completion(resp: dict[str, Any]) -> dict[str, Any]:
                if completion_revision != self._revision:
                    return {"error": {"code": -32801, "message": "Completion superseded"}}
                if "result" in resp:
                    enhanced = self.completion_enhancer.enhance(
                        resp["result"],
                        doc_text=doc_text,
                        line=line,
                        character=char,
                        doc_uri=td_uri,
                        doc_version=doc_ver,
                    )
                    return dict(resp, result=enhanced)
                return resp

            def _notify_completion_done() -> None:
                self._incoming.put({"_internal": "completion_done"})

            self._completion_due = None
            pending = self._prefetched
            ctx = params.get("context") or {}
            trigger = ctx.get("triggerKind", 1)
            mctx = _member_access_context(td_uri, doc_text, line, char) if doc_text else None
            if trigger == 2 and ctx.get("triggerCharacter") == ".":
                self._local_filter = (td_uri, line, char)
            elif mctx is not None:
                self._local_filter = (td_uri, line, mctx[0][2])

            exact_match = (
                pending is not None
                and pending.key == (td_uri, doc_ver, line, char, trigger)
                and pending.child is self.child
                and ctx.get("triggerCharacter") == ("." if trigger == 2 else None)
            )
            member_match = (
                not exact_match
                and pending is not None
                and pending.member_key is not None
                and mctx is not None
                and pending.member_key == mctx[0]
                and pending.child is self.child
            )
            if (exact_match or member_match) and not (
                pending.future.done() and "error" in pending.future.result()
            ):
                self._prefetched = None
                self._active_completions += 1
                child, rid, future = pending.child, pending.rid, pending.future
                with self._inflight_lock:
                    self._inflight[req_id] = (child, rid)

                def finish_prefetch(done: Future) -> None:
                    with self._inflight_lock:
                        self._inflight.pop(req_id, None)
                    raw_resp = done.result()
                    if completion_revision == self._revision and member_match and (
                        "error" in raw_resp or _raw_items_have_text_edit(raw_resp)
                    ):
                        # Rare fallback: raw member items had custom textEdit or error; re-query live.
                        try:
                            live_resp = child.call(method, params, timeout=10.0)
                            out_resp = _enhance_completion(live_resp)
                        except Exception:
                            out_resp = raw_resp
                        self._send_reply(req_id, out_resp)
                        _notify_completion_done()
                        return
                    try:
                        out_resp = _enhance_completion(raw_resp)
                    except Exception:
                        out_resp = raw_resp
                    self._send_reply(req_id, out_resp)
                    _notify_completion_done()

                future.add_done_callback(lambda done: self._pool.submit(finish_prefetch, done))
                return
            self._discard_prefetch()
            self._active_completions += 1

            def _enhance_and_notify(resp: dict[str, Any]) -> dict[str, Any]:
                try:
                    return _enhance_completion(resp)
                finally:
                    _notify_completion_done()

            self._forward_async(req_id, method, params, transform=_enhance_and_notify)
            return

        if method == "completionItem/resolve" and isinstance(params, dict):
            data = params.get("data")
            if isinstance(data, dict) and data.get("_wincUnitySynthetic"):
                # Synthetic Unity lifecycle or auto-using item is already fully resolved!
                self._send_reply(req_id, {"result": params})
                return
            cache_key: tuple[int, str] | None = None
            if isinstance(data, str) and data:
                cache_key = (self._revision, data)
            if cache_key is not None:
                with self._resolve_lock:
                    cached = self._resolve_cache.get(cache_key)
                    if cached is not None:
                        self._resolve_cache.move_to_end(cache_key)
                if cached is not None:
                    self._send_reply(req_id, {"result": cached})
                    return

            def _clean_resolve(resp: dict[str, Any]) -> dict[str, Any]:
                if "result" in resp and resp["result"]:
                    enhanced = self.completion_enhancer.enhance_resolved_item(resp["result"])
                    if cache_key is not None and isinstance(enhanced, dict):
                        with self._resolve_lock:
                            self._resolve_cache[cache_key] = enhanced
                            self._resolve_cache.move_to_end(cache_key)
                            if len(self._resolve_cache) > 128:
                                self._resolve_cache.popitem(last=False)
                    return dict(resp, result=enhanced)
                return resp

            self._forward_async(req_id, method, params, transform=_clean_resolve)
            return

        if method == "textDocument/hover" and isinstance(params, dict):
            td_uri = (params.get("textDocument") or {}).get("uri", "")
            pos_param = params.get("position") or {}
            doc_text, doc_ver = self.docs.snapshot(td_uri)
            gen = self._revision
            active_snap = set(self.active_projects)
            child_snap = self.child

            def _enhance_hover(resp: dict[str, Any]) -> dict[str, Any]:
                if "result" not in resp or not resp["result"] or child_snap is None:
                    return resp

                def _def_lookup() -> list[dict[str, Any]]:
                    d_resp = child_snap.call(
                        "textDocument/definition",
                        {"textDocument": {"uri": td_uri}, "position": pos_param},
                        timeout=10.0,
                    )
                    res = d_resp.get("result")
                    if not res:
                        return []
                    return res if isinstance(res, list) else [res]

                enhanced = self.hover_enhancer.enhance(
                    resp["result"],
                    generation=gen,
                    doc_uri=td_uri,
                    doc_version=doc_ver,
                    position=pos_param,
                    doc_text=doc_text,
                    active_projects=active_snap,
                    definition_lookup=_def_lookup,
                )
                return dict(resp, result=enhanced)

            self._forward_async(req_id, method, params, transform=_enhance_hover)
            return

        if method == "textDocument/diagnostic" and isinstance(params, dict):
            uri = (params.get("textDocument") or {}).get("uri", "")
            if self._diag_gen.get(uri) != self.generation and "previousResultId" in params:
                params = {k: v for k, v in params.items() if k != "previousResultId"}
            self._diag_gen[uri] = self.generation
            self._forward_async(req_id, method, params)
            return

        if method in _CROSS_ASM_METHODS and isinstance(params, dict):
            self._ensure_cross_assembly_loaded(params)
            resp = self.child.call(method, params)
            if "result" in resp and not self._client_metadata_uris:
                resp = dict(resp, result=_filter_metadata_uris(resp["result"]))
            self._send_reply(req_id, resp)
            return

        if method in _DEF_METHODS and isinstance(params, dict):
            resp = self.child.call(method, params)
            result = resp.get("result")
            uris = _extract_uris(result)
            meta_uris = [u for u in uris if u.startswith("csharp:")]
            if meta_uris:
                target_projects = self._resolve_projects_for_uris(meta_uris)
                if target_projects - self.active_projects:
                    self._promote_projects(target_projects)
                    resp = self.child.call(method, params)
            if "result" in resp and not self._client_metadata_uris:
                resp = dict(resp, result=_filter_metadata_uris(resp["result"]))
            self._send_reply(req_id, resp)
            return

        # All other requests (semanticTokens, inlayHint, codeLens, documentSymbol, signatureHelp, ...)
        self._forward_async(req_id, method, params)


def run_proxy(root: Path, server: Path, cache_dir: Path, mode: str = "auto") -> None:
    if os.name == "nt":
        import msvcrt

        msvcrt.setmode(sys.stdin.fileno(), os.O_BINARY)
        msvcrt.setmode(sys.stdout.fileno(), os.O_BINARY)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    proxy = UnityLspProxy(root=root, server=server, cache_dir=cache_dir, mode=mode)
    proxy.run()
