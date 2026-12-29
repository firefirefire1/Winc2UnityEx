"""Winc-tailored Hover documentation enhancer for Unity C# symbols."""
from __future__ import annotations

from collections import OrderedDict
from dataclasses import dataclass, field
import json
from pathlib import Path
import re
from typing import Any, Callable

from metadata import ClrTypeInfo, TypeIndex
from workspace import BASE, UnityWorkspace

_CODE_FENCE_RE = re.compile(r"```(?:csharp|cs)?\s*\n(.*?)\n```", re.S | re.I)
_PARAM_LINE_RE = re.compile(r"^[-*•]\s*(?:``|`|\*\*)?([A-Za-z_@][A-Za-z0-9_]*)(?:``|`|\*\*)?\s*:\s*(.*)$")
_XML_TAG_SEE_RE = re.compile(r'<see(?:also)?\s+cref="(?:[A-Z]:)?([^"]+)"\s*/?>', re.I)
_XML_TAG_REF_RE = re.compile(r'<(?:paramref|typeparamref)\s+name="([^"]+)"\s*/?>', re.I)
_XML_TAG_STRIP_RE = re.compile(r"</?(?:c|para|code|b|i|em|strong|remarks|summary|returns|param|typeparam)[^>]*>", re.I)

_USING_RE = re.compile(r"^\s*using\s+(?:(static)\s+)?([A-Za-z_][A-Za-z0-9_.]*)\s*;", re.M)
_NAMESPACE_RE = re.compile(r"^\s*namespace\s+([A-Za-z_][A-Za-z0-9_.]*)", re.M)
_TYPE_DECL_RE = re.compile(
    r"^(?P<mods>(?:(?:public|private|protected|internal|static|sealed|abstract|partial|readonly|ref|unsafe|new)\s+)*)"
    r"(?P<kind>class|struct|interface|enum|record(?:\s+struct|\s+class)?)\s+"
    r"(?P<name>[A-Za-z_][A-Za-z0-9_]*)(?P<rest>.*)$"
)
_METHOD_SIG_RE = re.compile(
    r"^(?P<prefix>(?:(?:public|private|protected|internal|static|virtual|override|abstract|sealed|extern|unsafe|async|new|readonly|ref)\s+)*)"
    r"(?P<ret>[A-Za-z_][A-Za-z0-9_<>,.\[\]?*\s]*?)\s+"
    r"(?:(?P<owner>[A-Za-z_][A-Za-z0-9_<>.]*)\.)?"
    r"(?P<member>[A-Za-z_][A-Za-z0-9_]*)"
    r"(?P<generic><[^>]+>)?"
    r"\((?P<params>.*)\)$"
)
_PROP_OR_FIELD_SIG_RE = re.compile(
    r"^(?P<ret>[A-Za-z_][A-Za-z0-9_<>,.\[\]?*]+)\s+"
    r"(?P<owner>[A-Za-z_][A-Za-z0-9_<>.]+)\.(?P<member>[A-Za-z_][A-Za-z0-9_]+)$"
)
_BARE_MEMBER_RE = re.compile(r"^(?P<owner>[A-Za-z_][A-Za-z0-9_.]+)\.(?P<member>[A-Za-z_][A-Za-z0-9_]+)$")
_BARE_TYPE_RE = re.compile(r"^(?P<name>[A-Za-z_][A-Za-z0-9_.]*)(?P<generic><[^>]+>)?$")

_CS_TO_CLR_TYPE = {
    "bool": "System.Boolean",
    "byte": "System.Byte",
    "sbyte": "System.SByte",
    "char": "System.Char",
    "decimal": "System.Decimal",
    "double": "System.Double",
    "float": "System.Single",
    "int": "System.Int32",
    "uint": "System.UInt32",
    "long": "System.Int64",
    "ulong": "System.UInt64",
    "object": "System.Object",
    "short": "System.Int16",
    "ushort": "System.UInt16",
    "string": "System.String",
    "void": "System.Void",
}

_KEEP_ATTR_PREFIXES = ("Pure", "NotNull", "CanBeNull", "ItemNotNull", "ItemCanBeNull", "MustUseReturnValue", "Obsolete", "Serializable", "Flags")


def _path_to_file_uri(path: Path) -> str:
    # '@' is valid unescaped in RFC 3986 path segments (matches Unity PackageCache URIs).
    return path.as_uri().replace("%40", "@")


def _clean_doc_text(text: str) -> str:
    text = _XML_TAG_SEE_RE.sub(lambda m: m.group(1).rsplit(".", 1)[-1], text)
    text = _XML_TAG_REF_RE.sub(r"\1", text)
    text = _XML_TAG_STRIP_RE.sub("", text)
    text = text.replace("``", "")
    # Collapse inline runs of whitespace while preserving single spaces
    lines = [re.sub(r"\s+", " ", ln).strip() for ln in text.splitlines()]
    return " ".join(ln for ln in lines if ln).strip()


@dataclass
class ParsedHover:
    code: str = ""
    summary: str = ""
    params: list[tuple[str, str]] = field(default_factory=list)
    returns: str = ""
    extras: list[str] = field(default_factory=list)


def parse_raw_hover(markdown: str) -> ParsedHover:
    """Parse csharp-ls hover markdown into structured fields, dropping empty params."""
    parsed = ParsedHover()
    m = _CODE_FENCE_RE.search(markdown)
    if m:
        parsed.code = m.group(1).strip()
        rest = (markdown[: m.start()] + "\n" + markdown[m.end() :]).strip()
    else:
        rest = markdown.strip()

    if not rest:
        return parsed

    section = "summary"
    summary_parts: list[str] = []
    returns_parts: list[str] = []

    for raw_line in rest.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        low = line.lower()
        if low in ("parameters:", "parameters"):
            section = "params"
            continue
        if low.startswith("returns:"):
            section = "returns"
            tail = line[len("returns:") :].strip()
            if tail:
                returns_parts.append(_clean_doc_text(tail))
            continue
        if low in ("returns",):
            section = "returns"
            continue
        if low in ("type parameters:", "exceptions:", "remarks:"):
            section = "extras"
            continue

        if section == "params":
            pm = _PARAM_LINE_RE.match(line)
            if pm:
                pname = pm.group(1).strip()
                pdesc = _clean_doc_text(pm.group(2))
                if pname and pdesc:
                    parsed.params.append((pname, pdesc))
            else:
                # Continuation line of previous param description
                cleaned = _clean_doc_text(line)
                if cleaned and parsed.params:
                    prev_n, prev_d = parsed.params[-1]
                    parsed.params[-1] = (prev_n, f"{prev_d} {cleaned}")
        elif section == "returns":
            cleaned = _clean_doc_text(line)
            if cleaned:
                returns_parts.append(cleaned)
        elif section == "summary":
            cleaned = _clean_doc_text(line)
            if cleaned:
                summary_parts.append(cleaned)
        else:
            cleaned = _clean_doc_text(line)
            if cleaned:
                parsed.extras.append(cleaned)

    parsed.summary = " ".join(summary_parts).strip()
    parsed.returns = " ".join(returns_parts).strip()
    return parsed


@dataclass
class SourceDeclInfo:
    declaration: str
    namespace: str = ""
    enclosing_types: tuple[str, ...] = ()
    attributes: tuple[str, ...] = ()
    summary: str = ""
    params: tuple[tuple[str, str], ...] = ()
    returns: str = ""
    file_path: Path | None = None
    line_no: int = 0


def _parse_xml_doc_lines(doc_lines: list[str]) -> tuple[str, list[tuple[str, str]], str]:
    """Extract <summary>, <param>, and <returns> from C# /// comment lines."""
    if not doc_lines:
        return "", [], ""
    raw = "\n".join(re.sub(r"^\s*///\s?", "", ln) for ln in doc_lines)
    summary_m = re.search(r"<summary>(.*?)</summary>", raw, re.S | re.I)
    summary = _clean_doc_text(summary_m.group(1)) if summary_m else ""
    if not summary and "<" not in raw:
        summary = _clean_doc_text(raw)

    params: list[tuple[str, str]] = []
    for pm in re.finditer(r'<param\s+name="([^"]+)"\s*>(.*?)</param>', raw, re.S | re.I):
        desc = _clean_doc_text(pm.group(2))
        if desc:
            params.append((pm.group(1).strip(), desc))

    returns_m = re.search(r"<returns>(.*?)</returns>", raw, re.S | re.I)
    returns = _clean_doc_text(returns_m.group(1)) if returns_m else ""
    return summary, params, returns


def _extract_attributes_and_docs(lines: list[str], decl_idx: int) -> tuple[list[str], list[str]]:
    """Walk upward from `decl_idx` collecting attribute lines and /// doc comment lines."""
    attrs: list[str] = []
    doc_lines: list[str] = []
    i = decl_idx - 1
    in_docs = False
    while i >= 0:
        s = lines[i].strip()
        if not s:
            if in_docs:
                break
            i -= 1
            continue
        if s.startswith("///"):
            in_docs = True
            doc_lines.append(s)
            i -= 1
            continue
        if not in_docs and s.startswith("[") and s.endswith("]"):
            inner = s[1:-1].strip()
            # Keep concise, meaningful attributes (e.g. [Serializable], [Obsolete(...)])
            for piece in re.split(r",\s*(?=[A-Z])", inner):
                p = piece.strip()
                if any(p.startswith(pref) for pref in _KEEP_ATTR_PREFIXES):
                    attrs.append(f"[{p}]")
            i -= 1
            continue
        break
    attrs.reverse()
    doc_lines.reverse()
    return attrs, doc_lines


def _extract_enclosing_context(lines: list[str], target_idx: int) -> tuple[str, list[str], list[str]]:
    """Find enclosing namespace, enclosing types, and base types above `target_idx`."""
    ns = ""
    enclosing_types: list[tuple[int, str, str]] = []
    brace_depth = 0
    pending_type: tuple[str, str] | None = None

    for idx in range(min(target_idx, len(lines))):
        raw = lines[idx]
        stripped = raw.strip()
        if stripped.startswith("//") or stripped.startswith("/*") or stripped.startswith("*"):
            continue
        ns_m = _NAMESPACE_RE.match(raw)
        if ns_m:
            ns = ns_m.group(1)
        tm = _TYPE_DECL_RE.match(stripped)
        if tm:
            tname = tm.group("name")
            rest = tm.group("rest")
            base_part = ""
            if ":" in rest:
                base_part = rest.split(":", 1)[1].split("{", 1)[0].split("where", 1)[0].strip()
            pending_type = (tname, base_part)

        # Strip simple string literals before counting braces
        cleaned = re.sub(r'"(?:\\.|[^"\\])*"', "", stripped)
        opens = cleaned.count("{")
        closes = cleaned.count("}")
        if opens and pending_type is not None:
            enclosing_types.append((brace_depth, pending_type[0], pending_type[1]))
            pending_type = None
        brace_depth += opens - closes
        while enclosing_types and enclosing_types[-1][0] >= brace_depth:
            enclosing_types.pop()

    names = [t[1] for t in enclosing_types]
    bases = [b.strip() for _, _, bp in enclosing_types for b in bp.split(",") if b.strip()]
    return ns, names, bases


def _collect_declaration_header(lines: list[str], decl_idx: int) -> str:
    """Read a C# declaration header starting at `decl_idx` (joining multi-line headers)."""
    parts: list[str] = []
    for j in range(decl_idx, min(decl_idx + 6, len(lines))):
        s = lines[j].strip()
        if not s:
            break
        # Strip trailing line comment
        s = re.sub(r"\s*//.*$", "", s).strip()
        if "{" in s:
            head = s.split("{", 1)[0].strip()
            if head:
                parts.append(head)
            break
        if "=>" in s:
            head = s.split("=>", 1)[0].strip()
            if head:
                parts.append(head)
            break
        if s.endswith(";"):
            parts.append(s[:-1].strip())
            break
        parts.append(s)
        if s.endswith(")") and j == decl_idx:
            # Could be a method header followed by '{' on next line
            if j + 1 < len(lines) and lines[j + 1].strip().startswith("{"):
                break
    joined = re.sub(r"\s+", " ", " ".join(parts)).strip()
    # Clean trailing comma on enum values
    if joined.endswith(","):
        joined = joined[:-1].strip()
    return joined


def _extract_file_usings(text: str) -> tuple[list[str], list[str]]:
    """Extract candidate namespaces and `using static` types from C# source."""
    namespaces: list[str] = []
    static_types: list[str] = []
    for m in _NAMESPACE_RE.finditer(text):
        ns = m.group(1)
        parts = ns.split(".")
        for end in range(len(parts), 0, -1):
            cand = ".".join(parts[:end])
            if cand not in namespaces:
                namespaces.append(cand)
    for m in _USING_RE.finditer(text):
        is_static, target = m.group(1), m.group(2)
        if is_static:
            if target not in static_types:
                static_types.append(target)
        elif target not in namespaces:
            namespaces.append(target)
    return namespaces, static_types


def _normalize_param_types_for_docid(params_str: str) -> list[str]:
    """Convert C# parameter list like 'float value, float min' -> ['System.Single', 'System.Single']."""
    if not params_str.strip():
        return []
    out: list[str] = []
    depth = 0
    cur: list[str] = []
    for ch in params_str:
        if ch in "<([":
            depth += 1
        elif ch in ">)]":
            depth = max(0, depth - 1)
        if ch == "," and depth == 0:
            out.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    if cur:
        out.append("".join(cur).strip())

    clr_types: list[str] = []
    for p in out:
        # Remove default value '= ...' and attributes '[...]'
        p = re.sub(r"\[[^\]]+\]", "", p)
        p = p.split("=", 1)[0].strip()
        p = re.sub(r"^(?:this|params|ref|out|in)\s+", "", p).strip()
        # Type is everything before the final parameter name token
        tokens = p.rsplit(None, 1)
        t = tokens[0].strip() if len(tokens) == 2 else p
        t = t.rstrip("?")
        if t.endswith("[]"):
            base = _CS_TO_CLR_TYPE.get(t[:-2], t[:-2])
            clr_types.append(base + "[]")
        else:
            clr_types.append(_CS_TO_CLR_TYPE.get(t, t))
    return clr_types


def _build_script_reference_url(
    unity_ver: str | None,
    full_type: str,
    member: str | None = None,
    is_method_or_enum: bool = True,
    explicit_page: str | None = None,
) -> tuple[str, str] | None:
    """Build (label, url) for Unity ScriptReference if symbol is core UnityEngine/UnityEditor."""
    base = (
        f"https://docs.unity3d.com/{unity_ver}/Documentation/ScriptReference"
        if unity_ver
        else "https://docs.unity3d.com/ScriptReference"
    )
    if explicit_page:
        label = explicit_page.removesuffix(".html")
        return f"Unity ScriptReference: {label}", f"{base}/{explicit_page}"

    if full_type.startswith("UnityEngine."):
        rel = full_type[len("UnityEngine.") :]
    elif full_type.startswith("UnityEditor."):
        rel = full_type[len("UnityEditor.") :]
    else:
        return None
    rel = rel.split("`", 1)[0]
    if member:
        sep = "." if (is_method_or_enum or member[0].isupper()) else "-"
        page = f"{rel}{sep}{member}.html"
        label = f"Unity ScriptReference: {rel}.{member}"
    else:
        page = f"{rel}.html"
        label = f"Unity ScriptReference: {rel}"
    return label, f"{base}/{page}"


class AnnotationStore:
    """Lazy loader for pinned open-source JetBrains Unity annotations & lifecycle messages."""

    def __init__(self, json_path: Path | None = None) -> None:
        self._path = json_path or (BASE / "data" / "unity_annotations.json")
        self._loaded = False
        self._annotations: dict[str, list[str]] = {}
        self._annotations_by_prefix: dict[str, list[str]] = {}
        self._messages: dict[str, dict[str, str]] = {}

    def _ensure_loaded(self) -> None:
        if self._loaded:
            return
        self._loaded = True
        try:
            data = json.loads(self._path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return
        ann = data.get("annotations") or {}
        self._annotations = ann
        # Precompute shared attributes per method name (without overload args) for fallback
        by_prefix: dict[str, set[str]] = {}
        for k, attrs in ann.items():
            prefix = k.split("(", 1)[0]
            if prefix not in by_prefix:
                by_prefix[prefix] = set(attrs)
            else:
                by_prefix[prefix] &= set(attrs)
        self._annotations_by_prefix = {k: sorted(v) for k, v in by_prefix.items() if v}
        self._messages = data.get("messages") or {}

    def get_attributes(
        self, full_type: str, member: str | None, params_str: str | None = None
    ) -> list[str]:
        self._ensure_loaded()
        if member is None:
            return list(self._annotations.get(f"T:{full_type}", ()))
        if params_str is not None:
            clr_params = _normalize_param_types_for_docid(params_str)
            doc_id = (
                f"M:{full_type}.{member}({','.join(clr_params)})"
                if clr_params
                else f"M:{full_type}.{member}"
            )
            if doc_id in self._annotations:
                return list(self._annotations[doc_id])
            # Fallback if all annotated overloads of this method share the attribute (e.g. Pure)
            prefix = f"M:{full_type}.{member}"
            if prefix in self._annotations_by_prefix:
                return list(self._annotations_by_prefix[prefix])
        for kind in ("P", "F", "M"):
            key = f"{kind}:{full_type}.{member}"
            if key in self._annotations:
                return list(self._annotations[key])
        return []

    def get_unity_message(self, base_types: list[str], method_name: str) -> dict[str, str] | None:
        self._ensure_loaded()
        for base in base_types:
            short = base.rsplit(".", 1)[-1]
            for ns in ("UnityEngine", "UnityEditor"):
                hit = self._messages.get(f"{ns}.{short}.{method_name}")
                if hit:
                    return hit
        return None


def format_winc_hover(
    *,
    header_comment: str | None,
    attributes: list[str],
    declaration: str,
    summary: str,
    params: list[tuple[str, str]],
    returns: str,
    extras: list[str],
    links: list[tuple[str, str]],
) -> str:
    """Format hover markdown strictly for Winc v0.3.1030 rendering rules."""
    code_lines: list[str] = []
    if header_comment:
        code_lines.append(f"// {header_comment}")
    seen_attrs: set[str] = set()
    for attr in attributes:
        a = attr if attr.startswith("[") else f"[{attr}]"
        if a not in seen_attrs:
            seen_attrs.add(a)
            code_lines.append(a)
    code_lines.append(declaration)

    sections: list[str] = ["```csharp\n" + "\n".join(code_lines) + "\n```"]

    if summary:
        sections.append(summary)

    detail_lines: list[str] = []
    for pname, pdesc in params:
        if pdesc:
            detail_lines.append(f"- {pname} — {pdesc}")
    if returns:
        detail_lines.append(f"- Returns: {returns}")
    for ex in extras:
        if ex:
            detail_lines.append(ex)
    if detail_lines:
        sections.append("\n".join(detail_lines))

    if links:
        link_lines = [f"[{label}]({url})" for label, url in links]
        sections.append("\n".join(link_lines))

    return "\n\n---\n\n".join(sections)


class HoverEnhancer:
    """Enhances csharp-ls hover responses with full declarations, Unity docs, and links."""

    def __init__(self, workspace: UnityWorkspace, type_index: TypeIndex,
                 overlay: Callable[[Path], str | None] | None = None) -> None:
        self._overlay = overlay
        self.workspace = workspace
        self.type_index = type_index
        self.core_managed_index = TypeIndex()
        self.managed_index = TypeIndex()
        self.annotations = AnnotationStore()
        self._file_lines_cache: OrderedDict[Path, tuple[int, list[str]]] = OrderedDict()
        self._pkg_symbol_cache: OrderedDict[
            tuple[str, str, str | None, int | None], tuple[int, SourceDeclInfo | None]
        ] = OrderedDict()
        self._hover_cache: OrderedDict[tuple[int, str, int, int, int, str], dict[str, Any]] = OrderedDict()

    def invalidate_generation(self) -> None:
        # A transform from the previous solution may still be running.
        # Detach its caches so it cannot refill the current generation.
        self._hover_cache = OrderedDict()
        self._pkg_symbol_cache = OrderedDict()
        self._file_lines_cache = OrderedDict()

    def _read_lines(self, path: Path) -> list[str]:
        cache = self._file_lines_cache
        if self._overlay is not None:
            text = self._overlay(path)
            if text is not None:
                return text.splitlines()
        try:
            mtime = path.stat().st_mtime_ns
        except OSError:
            return []
        cached = cache.get(path)
        if cached and cached[0] == mtime:
            cache.move_to_end(path)
            return cached[1]
        try:
            lines = path.read_text(encoding="utf-8-sig", errors="replace").splitlines()
        except OSError:
            return []
        cache[path] = (mtime, lines)
        if len(cache) > 64:
            cache.popitem(last=False)
        return lines

    def _inspect_source_at(self, path: Path, line_no: int) -> SourceDeclInfo | None:
        lines = self._read_lines(path)
        if not lines or line_no < 0 or line_no >= len(lines):
            return None
        decl = _collect_declaration_header(lines, line_no)
        if not decl:
            return None
        attrs, doc_lines = _extract_attributes_and_docs(lines, line_no)
        summary, params, returns = _parse_xml_doc_lines(doc_lines)
        ns, enc_types, _ = _extract_enclosing_context(lines, line_no)
        return SourceDeclInfo(
            declaration=decl,
            namespace=ns,
            enclosing_types=tuple(enc_types),
            attributes=tuple(attrs),
            summary=summary,
            params=tuple(params),
            returns=returns,
            file_path=path,
            line_no=line_no,
        )

    def _find_package_symbol_source(
        self,
        proj_name: str,
        type_short: str,
        member: str | None,
        param_count: int | None = None,
    ) -> SourceDeclInfo | None:
        """Lazily locate a type or member in a deferred package's .cs source files."""
        key = (proj_name, type_short, member, param_count)
        cache = self._pkg_symbol_cache
        if key in cache:
            cached_mtime, cached_info = cache[key]
            if cached_info is None or cached_info.file_path is None:
                cache.move_to_end(key)
                return cached_info
            try:
                if cached_info.file_path.stat().st_mtime_ns == cached_mtime:
                    cache.move_to_end(key)
                    return cached_info
            except OSError:
                pass
            cache.pop(key, None)

        info = self.workspace.projects_by_name.get(proj_name)
        if info is None:
            cache[key] = (0, None)
            return None

        # Score candidate files: exact filename match first, then substring match, then rest.
        t_low = type_short.lower()
        ordered = sorted(
            info.compile_files,
            key=lambda p: (
                0 if p.stem.lower() == t_low else (1 if t_low in p.stem.lower() else 2),
                len(p.name),
            ),
        )
        type_pat = re.compile(
            rf"\b(?:class|struct|interface|enum|record)\s+{re.escape(type_short)}\b"
        )
        member_pat = (
            re.compile(rf"\b{re.escape(member)}\s*(?:<[^>]+>)?\s*(?:\(|=>|{{|=|,|;|$)")
            if member
            else None
        )

        found: SourceDeclInfo | None = None
        fallback_match: SourceDeclInfo | None = None
        for cs_path in ordered:
            lines = self._read_lines(cs_path)
            if not lines:
                continue
            type_line = -1
            for idx, ln in enumerate(lines):
                if type_short in ln and type_pat.search(ln):
                    stripped = ln.strip()
                    if not stripped.startswith("//") and not stripped.startswith("*"):
                        type_line = idx
                        break
            if type_line < 0:
                continue
            if member is None:
                found = self._inspect_source_at(cs_path, type_line)
                if found:
                    break
            else:
                assert member_pat is not None
                for idx in range(type_line + 1, len(lines)):
                    ln = lines[idx]
                    if member not in ln:
                        continue
                    stripped = ln.strip()
                    if stripped.startswith("//") or stripped.startswith("*") or stripped.startswith("return "):
                        continue
                    if member_pat.search(stripped) and not stripped.endswith("."):
                        if (
                            re.match(r"^(?:public|protected|internal|private|static|virtual|override|abstract|extern|readonly|const|new|unsafe|async)\b", stripped)
                            or re.match(rf"^{re.escape(member)}\s*(?:=|,|$)", stripped)
                        ):
                            cand = self._inspect_source_at(cs_path, idx)
                            if cand:
                                if param_count is not None and "(" in cand.declaration and ")" in cand.declaration:
                                    inner = cand.declaration.split("(", 1)[1].rsplit(")", 1)[0].strip()
                                    cand_cnt = len(_normalize_param_types_for_docid(inner)) if inner else 0
                                    if cand_cnt == param_count:
                                        found = cand
                                        break
                                    if fallback_match is None:
                                        fallback_match = cand
                                else:
                                    found = cand
                                    break
                if found:
                    break

        final = found or fallback_match
        final_mtime = 0
        if final and final.file_path is not None:
            try:
                final_mtime = final.file_path.stat().st_mtime_ns
            except OSError:
                final_mtime = 0
        cache[key] = (final_mtime, final)
        if len(cache) > 256:
            cache.popitem(last=False)
        return final

    def enhance(
        self,
        raw_hover: Any,
        *,
        generation: int,
        doc_uri: str,
        doc_version: int,
        position: dict[str, int],
        doc_text: str,
        active_projects: set[str],
        definition_lookup: Callable[[], list[dict[str, Any]]],
    ) -> Any:
        """Enhance a csharp-ls hover response; silently returns `raw_hover` on any issue."""
        if not isinstance(raw_hover, dict):
            return raw_hover
        contents = raw_hover.get("contents")
        if isinstance(contents, dict):
            raw_md = contents.get("value")
        elif isinstance(contents, str):
            raw_md = contents
        else:
            return raw_hover
        if not isinstance(raw_md, str) or not raw_md.strip():
            return raw_hover

        line = int(position.get("line", 0))
        char = int(position.get("character", 0))
        cache_key = (generation, doc_uri, doc_version, line, char, raw_md)
        cache = self._hover_cache
        cached = cache.get(cache_key)
        if cached is not None:
            return dict(raw_hover, contents=cached["contents"])

        try:
            enhanced_md = self._enhance_markdown(
                raw_md,
                doc_text=doc_text,
                line=line,
                active_projects=active_projects,
                definition_lookup=definition_lookup,
            )
        except Exception:
            return raw_hover

        if not enhanced_md:
            return raw_hover

        result = dict(raw_hover)
        result["contents"] = {"kind": "markdown", "value": enhanced_md}
        cache[cache_key] = result
        if len(cache) > 256:
            cache.popitem(last=False)
        return result

    def _enhance_markdown(
        self,
        raw_md: str,
        *,
        doc_text: str,
        line: int,
        active_projects: set[str],
        definition_lookup: Callable[[], list[dict[str, Any]]],
    ) -> str:
        parsed = parse_raw_hover(raw_md)
        if not parsed.code:
            return ""

        code = parsed.code.strip()
        # Local variables / parameters / keywords: just clean markdown without extra lookups
        if code.startswith("("):
            return format_winc_hover(
                header_comment=None,
                attributes=[],
                declaration=code,
                summary=parsed.summary,
                params=parsed.params,
                returns=parsed.returns,
                extras=parsed.extras,
                links=[],
            )

        # Parse signature structure
        sig_kind = "other"
        owner_short: str | None = None
        member_name: str | None = None
        ret_type: str | None = None
        params_str: str | None = None
        generic_str = ""
        existing_prefix = ""

        mm = _METHOD_SIG_RE.match(code)
        if mm:
            sig_kind = "method"
            existing_prefix = mm.group("prefix").strip()
            ret_type = mm.group("ret").strip()
            owner_short = mm.group("owner")
            member_name = mm.group("member")
            generic_str = mm.group("generic") or ""
            params_str = mm.group("params")
        else:
            pm = _PROP_OR_FIELD_SIG_RE.match(code)
            if pm:
                sig_kind = "prop_or_field"
                ret_type = pm.group("ret").strip()
                owner_short = pm.group("owner")
                member_name = pm.group("member")
            else:
                bm = _BARE_MEMBER_RE.match(code)
                if bm:
                    sig_kind = "bare_member"
                    owner_short = bm.group("owner")
                    member_name = bm.group("member")
                else:
                    tm = _BARE_TYPE_RE.match(code)
                    if tm:
                        sig_kind = "bare_type"
                        owner_short = tm.group("name")
                        generic_str = tm.group("generic") or ""

        namespaces, static_types = _extract_file_usings(doc_text)
        # Include static-imported types as candidate namespaces for nested types (e.g. VmdAsset.Curve)
        lookup_ns = namespaces + static_types

        # --- Path 1: Deferred Unity Package DLLs (Library/ScriptAssemblies/*.dll) ---
        if owner_short:
            deferred_dlls = self.workspace.dll_map(exclude=active_projects)
            pkg_hits = self.type_index.resolve_short_name(owner_short, lookup_ns, deferred_dlls)
            if pkg_hits:
                full_type, proj_name, dll_path = pkg_hits[0]
                return self._format_package_symbol(
                    parsed=parsed,
                    sig_kind=sig_kind,
                    full_type=full_type,
                    proj_name=proj_name,
                    dll_path=dll_path,
                    member_name=member_name,
                    ret_type=ret_type,
                    generic_str=generic_str,
                    params_str=params_str,
                )

            # --- Path 2: Unity Engine / Managed Reference DLLs (two-tier lazy, zero decompilation!) ---
            unity_dlls = self.workspace.reference_dlls(unity_only=True)
            if unity_dlls:
                core_dlls = {
                    k: v
                    for k, v in unity_dlls.items()
                    if k in ("UnityEngine.CoreModule", "UnityEditor.CoreModule")
                }
                managed_hits = (
                    self.core_managed_index.resolve_short_name(owner_short, lookup_ns, core_dlls)
                    if core_dlls
                    else []
                )
                hit_index = self.core_managed_index
                if not managed_hits and any(
                    ns == "UnityEngine"
                    or ns == "UnityEditor"
                    or ns.startswith(("UnityEngine.", "UnityEditor."))
                    for ns in lookup_ns
                ):
                    managed_hits = self.managed_index.resolve_short_name(
                        owner_short, lookup_ns, unity_dlls
                    )
                    hit_index = self.managed_index
                if managed_hits:
                    full_type, asm_name, dll_path = managed_hits[0]
                    return self._format_managed_symbol(
                        parsed=parsed,
                        sig_kind=sig_kind,
                        full_type=full_type,
                        asm_name=asm_name,
                        dll_path=dll_path,
                        type_index=hit_index,
                        member_name=member_name,
                        ret_type=ret_type,
                        generic_str=generic_str,
                        params_str=params_str,
                    )

        # --- Path 3: Active Source Symbol (fast ~0.3ms definition lookup) ---
        defs = definition_lookup()
        for loc in defs:
            uri = loc.get("uri") or loc.get("targetUri") or ""
            if not uri.startswith("file://"):
                continue
            from urllib.parse import urlparse
            from urllib.request import url2pathname

            parsed = urlparse(uri)
            raw_path = url2pathname(parsed.path)
            if not raw_path:
                continue
            def_path = Path(raw_path).resolve()
            rng = loc.get("range") or loc.get("targetSelectionRange") or {}
            def_line = int((rng.get("start") or {}).get("line", 0))
            src_info = self._inspect_source_at(def_path, def_line)
            if src_info:
                return self._format_source_symbol(
                    parsed=parsed,
                    sig_kind=sig_kind,
                    member_name=member_name,
                    src_info=src_info,
                    def_path=def_path,
                    def_line=def_line,
                )

        # --- Fallback: clean raw hover without losing info ---
        return format_winc_hover(
            header_comment=None,
            attributes=[],
            declaration=code,
            summary=parsed.summary,
            params=parsed.params,
            returns=parsed.returns,
            extras=parsed.extras,
            links=[],
        )

    def _format_package_symbol(
        self,
        *,
        parsed: ParsedHover,
        sig_kind: str,
        full_type: str,
        proj_name: str,
        dll_path: Path,
        member_name: str | None,
        ret_type: str | None,
        generic_str: str,
        params_str: str | None,
    ) -> str:
        type_short = full_type.rsplit(".", 1)[-1].split("`", 1)[0]
        ns = full_type.rsplit(".", 1)[0] if "." in full_type else ""
        proj_info = self.workspace.projects_by_name.get(proj_name)
        asm_name = proj_info.assembly_name if proj_info else proj_name

        param_count = (
            len(_normalize_param_types_for_docid(params_str))
            if params_str is not None
            else None
        )
        src_info = self._find_package_symbol_source(proj_name, type_short, member_name, param_count)
        clr_type = self.type_index.get_type_info(dll_path, full_type)

        header = f"{full_type if member_name else (ns or full_type)} · {asm_name}"
        attrs: list[str] = list(src_info.attributes) if src_info else []
        declaration = parsed.code

        if src_info and src_info.declaration:
            declaration = src_info.declaration
        elif clr_type is not None:
            declaration = self._build_clr_declaration(
                clr_type, sig_kind, member_name, ret_type, generic_str, params_str, parsed.code
            )

        summary = parsed.summary or (src_info.summary if src_info else "")
        params = parsed.params or (list(src_info.params) if src_info else [])
        returns = parsed.returns or (src_info.returns if src_info else "")

        links: list[tuple[str, str]] = []
        if src_info and src_info.file_path is not None:
            links.append((f"Source: {src_info.file_path.name}", _path_to_file_uri(src_info.file_path)))

        return format_winc_hover(
            header_comment=header,
            attributes=attrs,
            declaration=declaration,
            summary=summary,
            params=params,
            returns=returns,
            extras=parsed.extras,
            links=links,
        )

    def _format_managed_symbol(
        self,
        *,
        parsed: ParsedHover,
        sig_kind: str,
        full_type: str,
        asm_name: str,
        dll_path: Path,
        type_index: TypeIndex,
        member_name: str | None,
        ret_type: str | None,
        generic_str: str,
        params_str: str | None,
    ) -> str:
        ns = full_type.rsplit(".", 1)[0] if "." in full_type else ""
        clr_type = type_index.get_type_info(dll_path, full_type)

        header = f"{full_type if member_name else (ns or full_type)} · {asm_name}"
        declaration = parsed.code
        is_method_or_enum = sig_kind in ("method", "bare_member")
        if clr_type is not None:
            declaration = self._build_clr_declaration(
                clr_type, sig_kind, member_name, ret_type, generic_str, params_str, parsed.code
            )
            if clr_type.kind == "enum" and member_name:
                is_method_or_enum = True

        attrs = self.annotations.get_attributes(full_type, member_name, params_str)
        links: list[tuple[str, str]] = []
        if asm_name.startswith(("UnityEngine", "UnityEditor")):
            sr = _build_script_reference_url(
                self.workspace.unity_version_short,
                full_type,
                member=member_name,
                is_method_or_enum=is_method_or_enum,
            )
            if sr:
                links.append(sr)

        return format_winc_hover(
            header_comment=header,
            attributes=attrs,
            declaration=declaration,
            summary=parsed.summary,
            params=parsed.params,
            returns=parsed.returns,
            extras=parsed.extras,
            links=links,
        )

    def _format_source_symbol(
        self,
        *,
        parsed: ParsedHover,
        sig_kind: str,
        member_name: str | None,
        src_info: SourceDeclInfo,
        def_path: Path,
        def_line: int,
    ) -> str:
        owners = self.workspace.projects_for_file(def_path)
        asm_name = (
            self.workspace.projects_by_name[owners[0]].assembly_name
            if owners and owners[0] in self.workspace.projects_by_name
            else ""
        )
        scope_parts = [p for p in [src_info.namespace, *src_info.enclosing_types] if p]
        scope = ".".join(scope_parts)
        header = f"{scope} · {asm_name}" if (scope and asm_name) else (scope or asm_name or None)

        declaration = src_info.declaration or parsed.code
        summary = parsed.summary or src_info.summary
        params = parsed.params or list(src_info.params)
        returns = parsed.returns or src_info.returns
        links: list[tuple[str, str]] = []

        # Enrich Unity lifecycle methods (Awake, Update, OnEnable, etc.) when undocumented
        if sig_kind == "method" and member_name:
            lines = self._read_lines(def_path)
            _, _, bases = _extract_enclosing_context(lines, def_line)
            msg_info = self.annotations.get_unity_message(bases, member_name)
            if msg_info:
                if not summary and msg_info.get("description"):
                    summary = msg_info["description"]
                if msg_info.get("docPage"):
                    sr = _build_script_reference_url(
                        self.workspace.unity_version_short,
                        "",
                        explicit_page=msg_info["docPage"],
                    )
                    if sr:
                        links.append(sr)

        links.append((f"Source: {def_path.name}", _path_to_file_uri(def_path)))
        return format_winc_hover(
            header_comment=header,
            attributes=list(src_info.attributes),
            declaration=declaration,
            summary=summary,
            params=params,
            returns=returns,
            extras=parsed.extras,
            links=links,
        )

    def _build_clr_declaration(
        self,
        clr_type: ClrTypeInfo,
        sig_kind: str,
        member_name: str | None,
        ret_type: str | None,
        generic_str: str,
        params_str: str | None,
        fallback: str,
    ) -> str:
        if member_name is None:
            return clr_type.format_declaration()
        if clr_type.kind == "enum":
            f = clr_type.fields.get(member_name)
            short_t = clr_type.name.split("`", 1)[0]
            if f is not None and f.constant is not None:
                return f"{short_t}.{member_name} = {f.constant}"
            return f"{short_t}.{member_name}"
        if sig_kind == "method" and ret_type is not None and params_str is not None:
            ms = clr_type.methods.get(member_name)
            mods = ms[0].modifiers if ms else "public"
            prefix = f"{mods} " if mods else ""
            return f"{prefix}{ret_type} {member_name}{generic_str}({params_str})"
        if sig_kind == "prop_or_field" and ret_type is not None:
            f = clr_type.fields.get(member_name)
            if f is not None:
                mods = [m for m in (f.visibility, "const" if f.is_literal else ("static" if f.is_static else "")) if m]
                val = f" = {f.constant}" if f.is_literal and f.constant is not None else ""
                return f"{' '.join(mods)} {ret_type} {member_name}{val}".strip()
            getter = clr_type.methods.get(f"get_{member_name}")
            mods = getter[0].modifiers if getter else "public"
            return f"{mods} {ret_type} {member_name} {{ get; }}".strip()
        return fallback
