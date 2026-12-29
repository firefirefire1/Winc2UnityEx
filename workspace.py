"""Unity workspace graph, precompiled DLL reuse, and shadow solution builder."""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile
import xml.etree.ElementTree as ET

BASE = Path(__file__).resolve().parent
MSBUILD_NS = "http://schemas.microsoft.com/developer/msbuild/2003"
AUTO_MAX_EDITABLE_PROJECTS = 4
AUTO_MAX_EDITABLE_FILES = 300
_SLN_PROJ_RE = re.compile(
    r'^Project\("[^"]+"\)\s*=\s*"[^"]+",\s*"([^"]+\.csproj)"', re.M | re.I
)
_CSPROJ_ASM_RE = re.compile(r"<AssemblyName>\s*([^<\s][^<]*?)\s*</AssemblyName>")
_CSPROJ_COMPILE_RE = re.compile(r'<Compile\b[^>]*\bInclude="([^"]+)"')
_CSPROJ_PROJREF_RE = re.compile(r'<ProjectReference\b[^>]*\bInclude="([^"]+)"')


def _strip_ns(tag: str) -> str:
    return tag.split("}", 1)[-1]


def _write_if_changed(target: Path, content: bytes) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    if target.exists():
        try:
            if target.read_bytes() == content:
                return
        except OSError:
            pass
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as tmp:
        tmp.write(content)
        tmp_path = tmp.name
    try:
        os.replace(tmp_path, target)
    finally:
        Path(tmp_path).unlink(missing_ok=True)


def projects(root: Path) -> list[Path]:
    """Return sorted editor-only .csproj paths inside a Unity project root."""
    root = root.resolve()
    sln = root / (root.name + ".sln")
    slnx = root / (root.name + ".slnx")
    if sln.is_file():
        paths = _SLN_PROJ_RE.findall(sln.read_text(encoding="utf-8-sig"))
    elif slnx.is_file():
        paths = [node.attrib["Path"] for node in ET.parse(slnx).iter("Project")]
    else:
        raise ValueError(f"Generate project files in {root} with Unity first")
    result: set[Path] = set()
    for rel in paths:
        lower = rel.lower()
        if not lower.endswith(".csproj") or lower.endswith(".player.csproj"):
            continue
        project = (root / rel.replace("\\", "/")).resolve()
        if not project.is_relative_to(root) or not project.is_file():
            raise ValueError(
                f"Missing or external project {project}. Check Unity project generation."
            )
        result.add(project)
    if not result:
        raise ValueError(f"No editor projects found in {root}")
    return sorted(result)


def solution(root: Path, cache: Path) -> Path:
    """Build a full editor-only .slnx (Phase 1 compatibility helper)."""
    root = root.resolve()
    directory = cache / hashlib.sha256(os.fsencode(root)).hexdigest()[:20]
    doc = ET.Element("Solution")
    for project in projects(root):
        ET.SubElement(doc, "Project", Path=str(project))
    ET.indent(doc)
    target = directory / "Editor.slnx"
    _write_if_changed(target, ET.tostring(doc, encoding="utf-8"))
    return target


@dataclass(frozen=True)
class ProjectInfo:
    name: str
    assembly_name: str
    path: Path
    compile_files: tuple[Path, ...]
    project_refs: tuple[str, ...]
    is_editable: bool
    dll_path: Path | None


class UnityWorkspace:
    """In-memory model of Unity editor projects, dependencies, and compiled DLLs."""

    def __init__(self, root: Path) -> None:
        self.root = root.resolve()
        self.projects_by_name: dict[str, ProjectInfo] = {}
        self.assembly_to_project: dict[str, str] = {}
        self.file_to_projects: dict[Path, list[str]] = {}
        self.deps: dict[str, set[str]] = {}
        self.rev_deps: dict[str, set[str]] = {}
        self.editable_projects: set[str] = set()
        self.unity_version_short: str | None = None
        self._ref_dlls_cache: dict[str, Path] | None = None
        self._dll_map_cache: dict[str, Path] | None = None
        self.refresh()

    def refresh(self) -> None:
        csproj_paths = projects(self.root)
        script_asm_dir = self.root / "Library" / "ScriptAssemblies"
        existing_dlls: dict[str, Path] = (
            {p.stem: p for p in script_asm_dir.glob("*.dll")}
            if script_asm_dir.is_dir()
            else {}
        )
        root_str = os.path.normcase(str(self.root))
        assets_prefix = root_str + os.sep + os.path.normcase("Assets") + os.sep
        packages_prefix = root_str + os.sep + os.path.normcase("Packages") + os.sep
        pkg_cache_prefix = (
            root_str + os.sep + os.path.normcase("Library") + os.sep + os.path.normcase("PackageCache") + os.sep
        )

        by_name: dict[str, ProjectInfo] = {}
        asm_map: dict[str, str] = {}
        file_map: dict[Path, list[str]] = {}
        deps: dict[str, set[str]] = {}
        editable: set[str] = set()

        for csproj in csproj_paths:
            name = csproj.stem
            text = csproj.read_text(encoding="utf-8-sig", errors="replace")
            asm_m = _CSPROJ_ASM_RE.search(text)
            asm_name = asm_m.group(1).strip() if asm_m else name
            proj_dir_str = str(csproj.parent)

            compile_files: list[Path] = []
            has_editable_file = False
            for raw_inc in _CSPROJ_COMPILE_RE.findall(text):
                norm_inc = raw_inc.replace("\\", "/")
                if os.path.isabs(norm_inc):
                    full_str = os.path.normpath(norm_inc)
                else:
                    full_str = os.path.normpath(os.path.join(proj_dir_str, norm_inc))
                norm_full = os.path.normcase(full_str)
                is_ed = norm_full.startswith(assets_prefix) or (
                    norm_full.startswith(packages_prefix)
                    and not norm_full.startswith(pkg_cache_prefix)
                )
                # P1-1: Resolve symlinks only for editable files (37 vs 4,916 lstats!).
                resolved = Path(full_str).resolve() if is_ed else Path(full_str)
                compile_files.append(resolved)
                if is_ed:
                    has_editable_file = True

            proj_refs = [
                Path(ref_inc.replace("\\", "/")).stem
                for ref_inc in _CSPROJ_PROJREF_RE.findall(text)
            ]

            dll_path = existing_dlls.get(asm_name)
            info = ProjectInfo(
                name=name,
                assembly_name=asm_name,
                path=csproj,
                compile_files=tuple(compile_files),
                project_refs=tuple(proj_refs),
                is_editable=has_editable_file,
                dll_path=dll_path,
            )
            by_name[name] = info
            asm_map[asm_name] = name
            deps[name] = set(proj_refs)
            if has_editable_file:
                editable.add(name)
            for cf in compile_files:
                file_map.setdefault(cf, []).append(name)

        rev_deps: dict[str, set[str]] = {name: set() for name in by_name}
        for name, ref_set in deps.items():
            filtered = {r for r in ref_set if r in by_name}
            deps[name] = filtered
            for r in filtered:
                rev_deps[r].add(name)

        self.projects_by_name = by_name
        self.assembly_to_project = asm_map
        self.file_to_projects = file_map
        self.deps = deps
        self.rev_deps = rev_deps
        self.editable_projects = editable
        self.unity_version_short = self._read_unity_version()
        self._ref_dlls_cache = None
        self._dll_map_cache = {
            name: info.dll_path
            for name, info in by_name.items()
            if info.dll_path is not None
        }

    def _read_unity_version(self) -> str | None:
        pv = self.root / "ProjectSettings" / "ProjectVersion.txt"
        try:
            text = pv.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            return None
        match = re.search(r"m_EditorVersion:\s*(\d+\.\d+)", text)
        return match.group(1) if match else None

    def reference_dlls(self, unity_only: bool = True) -> dict[str, Path]:
        """Lazily collect UnityEngine/UnityEditor (or all) <Reference> DLL paths."""
        if self._ref_dlls_cache is None:
            refs: dict[str, Path] = {}
            scan_names = sorted(self.editable_projects) or sorted(self.projects_by_name)[:5]
            for name in scan_names:
                info = self.projects_by_name.get(name)
                if info is None:
                    continue
                try:
                    tree = ET.parse(info.path)
                except (OSError, ET.ParseError):
                    continue
                proj_dir = info.path.parent
                for el in tree.getroot().iter():
                    if _strip_ns(el.tag) != "Reference":
                        continue
                    asm = el.attrib.get("Include", "").split(",", 1)[0].strip()
                    if not asm or asm in refs:
                        continue
                    for sub in el:
                        if _strip_ns(sub.tag) == "HintPath" and sub.text:
                            raw = sub.text.strip().replace("\\", "/")
                            p = Path(raw)
                            resolved = (p if p.is_absolute() else (proj_dir / p)).resolve()
                            if resolved.is_file():
                                refs[asm] = resolved
                            break
            self._ref_dlls_cache = refs
        if not unity_only:
            return self._ref_dlls_cache
        return {
            k: v
            for k, v in self._ref_dlls_cache.items()
            if k == "UnityEngine"
            or k == "UnityEditor"
            or k.startswith(("UnityEngine.", "UnityEditor."))
        }

    def projects_for_file(self, path: Path) -> list[str]:
        resolved = path.resolve()
        return list(self.file_to_projects.get(resolved, ()))

    def dll_map(self, exclude: set[str] | frozenset[str] = frozenset()) -> dict[str, Path]:
        # P0-3: Return cached ScriptAssemblies map without 67 is_file() syscalls per call.
        base = self._dll_map_cache or {}
        if not exclude:
            return dict(base)
        return {name: path for name, path in base.items() if name not in exclude}

    def transitive_deps(self, name: str) -> set[str]:
        seen: set[str] = set()
        stack = list(self.deps.get(name, ()))
        while stack:
            cur = stack.pop()
            if cur in seen or cur == name:
                continue
            seen.add(cur)
            for nxt in self.deps.get(cur, ()):
                if nxt not in seen:
                    stack.append(nxt)
        return seen

    def reverse_closure(self, name: str) -> set[str]:
        """Return all projects that directly or transitively depend on `name` (including `name`)."""
        if name not in self.projects_by_name:
            return set()
        seen: set[str] = {name}
        stack = [name]
        while stack:
            cur = stack.pop()
            for parent in self.rev_deps.get(cur, ()):
                if parent not in seen:
                    seen.add(parent)
                    stack.append(parent)
        return seen

    def has_fresh_dll(self, name: str, dirty_files: set[Path] | None = None) -> bool:
        """True when Unity's precompiled ScriptAssemblies DLL exists and is up to date."""
        info = self.projects_by_name.get(name)
        if info is None or info.dll_path is None:
            return False
        try:
            dll_mtime = info.dll_path.stat().st_mtime_ns
        except OSError:
            return False
        if dirty_files:
            for cf in info.compile_files:
                if cf in dirty_files:
                    return False
        # Check source freshness for editable projects (PackageCache is immutable unless edited).
        if info.is_editable:
            for cf in info.compile_files:
                try:
                    if cf.stat().st_mtime_ns > dll_mtime:
                        return False
                except OSError:
                    return False
        return True

    def should_defer_editable(self, mode: str) -> bool:
        if mode == "lazy":
            return True
        if mode in ("editable", "full"):
            return False
        # Auto mode: eagerly load editable projects when small, defer inactive ones on large projects.
        total_files = sum(
            len(self.projects_by_name[n].compile_files) for n in self.editable_projects
        )
        return (
            len(self.editable_projects) > AUTO_MAX_EDITABLE_PROJECTS
            or total_files > AUTO_MAX_EDITABLE_FILES
        )

    def choose_initial_active(
        self, mode: str = "auto", open_files: tuple[Path, ...] | list[Path] = ()
    ) -> set[str]:
        if mode == "full":
            return set(self.projects_by_name)
        opened_projects: set[str] = set()
        for f in open_files:
            opened_projects.update(self.projects_for_file(f))
        if not self.should_defer_editable(mode):
            base = set(self.editable_projects)
            if not base:
                base = set(self.projects_by_name)
            return base | opened_projects
        if opened_projects:
            return opened_projects
        if "Assembly-CSharp" in self.projects_by_name:
            return {"Assembly-CSharp"}
        if self.editable_projects:
            return {sorted(self.editable_projects)[0]}
        return {sorted(self.projects_by_name)[0]}

    def _expand_active_closure(
        self, seed_active: set[str], dirty_files: set[Path] | None = None
    ) -> set[str]:
        """Ensure every non-active dependency of an active project has a fresh DLL."""
        active = {n for n in seed_active if n in self.projects_by_name}
        if not active:
            active = set(self.editable_projects) or set(self.projects_by_name)
        queue = list(active)
        while queue:
            cur = queue.pop()
            for dep in self.deps.get(cur, ()):
                if dep not in active and not self.has_fresh_dll(dep, dirty_files):
                    active.add(dep)
                    queue.append(dep)
        return active

    def _rewrite_csproj(
        self,
        name: str,
        active: set[str],
        shadow_dir: Path,
    ) -> Path:
        info = self.projects_by_name[name]
        tree = ET.parse(info.path)
        proj_el = tree.getroot()
        ns = proj_el.tag.split("}")[0][1:] if proj_el.tag.startswith("{") else ""
        if ns:
            ET.register_namespace("", ns)

        def qname(local: str) -> str:
            return f"{{{ns}}}{local}" if ns else local

        # Collect full transitive non-active DLL closure to prevent CS0012.
        dll_needed: dict[str, Path] = {}
        for dep in self.transitive_deps(name):
            if dep not in active:
                dep_info = self.projects_by_name[dep]
                if dep_info.dll_path is not None and dep_info.dll_path.is_file():
                    dll_needed[dep_info.assembly_name] = dep_info.dll_path

        existing_refs: set[str] = set()
        proj_dir = info.path.parent

        for child in list(proj_el):
            tag = _strip_ns(child.tag)
            if tag == "PropertyGroup":
                for prop in list(child):
                    pt = _strip_ns(prop.tag)
                    if pt == "BaseDirectory":
                        prop.text = str(self.root)
                    elif pt == "OutputPath":
                        prop.text = str(shadow_dir / "bin" / name) + "/"
            elif tag == "ItemGroup":
                for item in list(child):
                    it = _strip_ns(item.tag)
                    if it == "None":
                        child.remove(item)
                    elif it in ("Compile", "Analyzer", "AdditionalFiles", "EditorConfigFiles"):
                        inc = item.attrib.get("Include")
                        if inc:
                            raw = inc.replace("\\", "/")
                            p = Path(raw)
                            resolved = (p if p.is_absolute() else (proj_dir / p)).resolve()
                            item.attrib["Include"] = str(resolved)
                    elif it == "Reference":
                        inc = item.attrib.get("Include", "").strip()
                        if inc:
                            existing_refs.add(inc.split(",", 1)[0].strip())
                        for sub in item:
                            if _strip_ns(sub.tag) == "HintPath" and sub.text:
                                raw = sub.text.strip().replace("\\", "/")
                                hp = Path(raw)
                                if not hp.is_absolute():
                                    sub.text = str((proj_dir / hp).resolve())
                    elif it == "ProjectReference":
                        inc = item.attrib.get("Include", "")
                        ref_stem = Path(inc.replace("\\", "/")).stem
                        if ref_stem in active:
                            item.attrib["Include"] = str(shadow_dir / f"{ref_stem}.csproj")
                        elif ref_stem in self.projects_by_name:
                            child.remove(item)
                        else:
                            raw = inc.replace("\\", "/")
                            p = Path(raw)
                            if not p.is_absolute():
                                item.attrib["Include"] = str((proj_dir / p).resolve())

        if dll_needed:
            ref_group = ET.SubElement(proj_el, qname("ItemGroup"))
            for asm_name, dll_path in sorted(dll_needed.items()):
                if asm_name in existing_refs:
                    continue
                ref_el = ET.SubElement(ref_group, qname("Reference"), Include=asm_name)
                hp_el = ET.SubElement(ref_el, qname("HintPath"))
                hp_el.text = str(dll_path)

        ET.indent(proj_el)
        content = ET.tostring(proj_el, encoding="utf-8", xml_declaration=True)
        dst = shadow_dir / f"{name}.csproj"
        _write_if_changed(dst, content)
        return dst

    def materialize_solution(
        self,
        seed_active: set[str],
        cache_dir: Path,
        dirty_files: set[Path] | None = None,
        rewrite_dlls: bool = True,
    ) -> tuple[Path, frozenset[str]]:
        """Generate an isolated .slnx (and shadow .csproj files when reusing DLLs)."""
        shadow_dir = cache_dir / hashlib.sha256(os.fsencode(self.root)).hexdigest()[:20]
        if not rewrite_dlls:
            active = {n for n in seed_active if n in self.projects_by_name}
            doc = ET.Element("Solution")
            for name in sorted(active):
                ET.SubElement(doc, "Project", Path=str(self.projects_by_name[name].path))
            ET.indent(doc)
            target = shadow_dir / "Editor.slnx"
            _write_if_changed(target, ET.tostring(doc, encoding="utf-8"))
            return target, frozenset(active)

        active = self._expand_active_closure(seed_active, dirty_files)
        doc = ET.Element("Solution")
        for name in sorted(active):
            shadow_proj = self._rewrite_csproj(name, active, shadow_dir)
            ET.SubElement(doc, "Project", Path=str(shadow_proj))
        ET.indent(doc)
        target = shadow_dir / "Active.slnx"
        _write_if_changed(target, ET.tostring(doc, encoding="utf-8"))
        return target, frozenset(active)


def is_unity_project(root: Path) -> bool:
    return (root / "ProjectSettings" / "ProjectVersion.txt").is_file() and (
        root / "Assets"
    ).is_dir()


def _exec_or_run(argv: list[str]) -> None:
    if os.name == "nt":
        raise SystemExit(subprocess.call(argv))
    os.execv(argv[0], argv)


def main() -> None:
    root = Path.cwd()
    exe_name = "csharp-ls.exe" if os.name == "nt" else "csharp-ls"
    server = BASE / ".tools" / exe_name
    if not server.is_file():
        raise SystemExit(f"Install csharp-ls 0.28.0 in {server.parent}")
    mode = os.environ.get("WINC_UNITY_LSP_MODE", "auto").strip().lower() or "auto"
    if not is_unity_project(root):
        _exec_or_run([str(server)])
    if mode == "full":
        try:
            slnx = solution(root, BASE / ".local" / "solutions")
        except (ValueError, OSError, ET.ParseError) as error:
            raise SystemExit(str(error))
        _exec_or_run([str(server), "--solution", str(slnx)])
    from proxy import run_proxy

    run_proxy(root=root, server=server, cache_dir=BASE / ".local" / "solutions", mode=mode)


if __name__ == "__main__":
    main()
