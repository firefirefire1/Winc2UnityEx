"""Register local launchers without replacing existing language providers."""
import argparse
import json
import os
import tempfile
from pathlib import Path

MANAGED = {
    "csharp": ("winc-unity-csharp-lsp", ("winc-unity-lsp",)),
    "shaderlab": ("winc-unity-shader-lsp", ()),
    "unity-hlsl": ("winc-unity-shader-lsp", ()),
}


def configure(path, remove=False):
    base = Path(__file__).resolve().parent
    ext = ".exe" if os.name == "nt" else ""
    desired = {lang: {"command": str(base / f"{bin_name}{ext}")} for lang, (bin_name, _) in MANAGED.items()}
    allowed = {
        lang: {
            desired[lang]["command"],
            str(base / bin_name),
            *(str(base / old) for old in legacies),
        }
        for lang, (bin_name, legacies) in MANAGED.items()
    }

    original = path.read_bytes()
    config = json.loads(original)
    lsp = config.setdefault("lsp", {})
    commands = lsp.setdefault("commands", {})

    for lang in MANAGED:
        for k, v in commands.items():
            if k.lower() == lang:
                cmd_val = v.get("command") if isinstance(v, dict) else None
                if k != lang or cmd_val not in allowed[lang]:
                    raise SystemExit(f"Existing {lang} provider left unchanged")

    changed = False
    if remove:
        for lang in MANAGED:
            if lang in commands:
                del commands[lang]
                changed = True
        if not commands and "commands" in lsp:
            del lsp["commands"]
            changed = True
        if not changed:
            return
    else:
        if lsp.get("enabled") is False:
            raise SystemExit("Enable LSP in Winc before installing")
        for lang, spec in desired.items():
            if commands.get(lang) != spec:
                commands[lang] = spec
                changed = True
        if not changed:
            return

    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        tmp.write((json.dumps(config, ensure_ascii=False, indent=2) + "\n").encode())
    try:
        os.chmod(tmp.name, path.stat().st_mode & 0o777)
        if original != path.read_bytes():
            raise SystemExit("Winc settings changed during update")
        os.replace(tmp.name, path)
    finally:
        Path(tmp.name).unlink(missing_ok=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--remove", action="store_true")
    if os.name == "nt":
        appdata = os.environ.get("APPDATA")
        cfg_path = (Path(appdata) if appdata else Path.home() / "AppData/Roaming") / "winc/config.json"
    else:
        cfg_path = Path.home() / "Library/Application Support/winc/config.json"
    configure(cfg_path, parser.parse_args().remove)
