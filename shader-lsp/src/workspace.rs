use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct UnityWorkspace {
    pub root: PathBuf,
    pub unity_version: Option<String>,
    pub package_roots: HashMap<String, PathBuf>,
    pub dxc_library_dir: Option<PathBuf>,
    pub cg_includes_dir: Option<PathBuf>,
}

impl UnityWorkspace {
    pub fn discover(start: &Path) -> Self {
        let root = find_unity_root(start).unwrap_or_else(|| start.to_path_buf());
        let root = canonicalize_clean(&root);
        let unity_version = read_unity_version(&root);
        let package_roots = scan_package_roots(&root);
        let (dxc_library_dir, cg_includes_dir) = find_unity_install_paths(unity_version.as_deref());

        Self {
            root,
            unity_version,
            package_roots,
            dxc_library_dir,
            cg_includes_dir,
        }
    }

    pub fn resolve_include(&self, from_file: &Path, spec: &str) -> Option<PathBuf> {
        let cleaned = spec.trim().trim_matches('"').trim_matches('<').trim_matches('>');
        let norm = cleaned.replace('\\', "/");
        if norm.is_empty() {
            return None;
        }

        // 1. Packages/<pkg>/...
        if let Some(rest) = norm.strip_prefix("Packages/") {
            if let Some((pkg, rel)) = rest.split_once('/') {
                let key = format!("Packages/{pkg}");
                if let Some(base) = self.package_roots.get(&key) {
                    let cand = normalize_path(&base.join(rel));
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }

        // 2. Relative to the including file
        if let Some(parent) = from_file.parent() {
            let cand = normalize_path(&parent.join(&norm));
            if cand.is_file() {
                return Some(cand);
            }
        }

        // 3. Relative to project root (e.g. "Assets/...")
        let cand_root = normalize_path(&self.root.join(&norm));
        if cand_root.is_file() {
            return Some(cand_root);
        }

        // 4. Relative to Assets/
        let cand_assets = normalize_path(&self.root.join("Assets").join(&norm));
        if cand_assets.is_file() {
            return Some(cand_assets);
        }

        // 5. Unity built-in CGIncludes (e.g. UnityCG.cginc, HLSLSupport.cginc)
        if let Some(cg) = &self.cg_includes_dir {
            let cand_cg = normalize_path(&cg.join(&norm));
            if cand_cg.is_file() {
                return Some(cand_cg);
            }
        }

        None
    }

    pub fn relative_display(&self, path: &Path) -> String {
        if let Ok(rel) = path.strip_prefix(&self.root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        path.to_string_lossy().replace('\\', "/")
    }
}

pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

pub fn canonicalize_clean(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .map(strip_verbatim_prefix)
        .unwrap_or_else(|_| path.to_path_buf())
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_unity_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        if cur.join("Assets").is_dir()
            && (cur.join("ProjectSettings").is_dir() || cur.join("Packages").is_dir())
        {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn read_unity_version(root: &Path) -> Option<String> {
    let pv = root.join("ProjectSettings/ProjectVersion.txt");
    let content = fs::read_to_string(pv).ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("m_EditorVersion:") {
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn scan_package_roots(root: &Path) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    // 1. Library/PackageCache/<name>@<version_or_hash>
    let cache = root.join("Library/PackageCache");
    if let Ok(entries) = fs::read_dir(&cache) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let pkg = fname.split('@').next().unwrap_or(fname);
            let key = format!("Packages/{pkg}");
            let canon = canonicalize_clean(&path);
            map.insert(key, canon);
        }
    }
    // 2. Local Packages/<name> overrides PackageCache if present
    let pkgs = root.join("Packages");
    if let Ok(entries) = fs::read_dir(&pkgs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = format!("Packages/{fname}");
            let canon = canonicalize_clean(&path);
            map.insert(key, canon);
        }
    }
    map
}

fn find_unity_install_paths(version: Option<&str>) -> (Option<PathBuf>, Option<PathBuf>) {
    let dxc_lib = libloading::library_filename("dxcompiler");
    let env_dxc = std::env::var_os("WINC_SHADER_DXC_DIR")
        .or_else(|| std::env::var_os("S0_DXC"))
        .map(PathBuf::from)
        .filter(|p| p.join(&dxc_lib).is_file() || p.is_dir());

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        let mut bases: Vec<PathBuf> = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(pf) = std::env::var_os(env_key) {
                let pf = PathBuf::from(pf);
                bases.push(pf.join("Unity").join("Hub").join("Editor"));
                bases.push(pf.join("Unity"));
            }
        }
        bases.push(PathBuf::from(r"C:\Program Files\Unity\Hub\Editor"));
        bases.push(PathBuf::from(r"C:\Program Files\Unity"));

        if let Some(v) = version {
            for base in &bases {
                let data = base.join(v).join("Editor").join("Data");
                if data.is_dir() && !candidates.contains(&data) {
                    candidates.push(data);
                }
            }
        }
        for base in &bases {
            if let Ok(entries) = fs::read_dir(base) {
                let mut dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path().join("Editor").join("Data"))
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                dirs.reverse();
                for d in dirs {
                    if !candidates.contains(&d) {
                        candidates.push(d);
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(v) = version {
            candidates.push(PathBuf::from(format!("/Applications/Unity/{v}/Unity.app/Contents")));
            candidates.push(PathBuf::from(format!(
                "/Applications/Unity/Hub/Editor/{v}/Unity.app/Contents"
            )));
        }
        for base in ["/Applications/Unity", "/Applications/Unity/Hub/Editor"] {
            if let Ok(entries) = fs::read_dir(base) {
                let mut dirs: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path().join("Unity.app/Contents"))
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                dirs.reverse();
                candidates.extend(dirs);
            }
        }
    }

    let mut dxc_dir = env_dxc;
    let mut cg_dir = None;
    for contents in candidates {
        if dxc_dir.is_none() {
            let dxc_subdirs: &[&[&str]] = if cfg!(windows) {
                &[&["Tools"], &["Tools", "dxc"], &["Frameworks"]]
            } else {
                &[&["Frameworks"]]
            };
            for parts in dxc_subdirs {
                let mut cand = contents.clone();
                for part in *parts {
                    cand.push(part);
                }
                if cand.join(&dxc_lib).is_file() {
                    dxc_dir = Some(cand);
                    break;
                }
            }
        }
        if cg_dir.is_none() {
            let cg_subdirs: &[&[&str]] = if cfg!(windows) {
                &[&["Resources", "CGIncludes"], &["CGIncludes"]]
            } else {
                &[&["CGIncludes"], &["Resources", "CGIncludes"]]
            };
            for parts in cg_subdirs {
                let mut cand = contents.clone();
                for part in *parts {
                    cand.push(part);
                }
                if cand.is_dir() {
                    cg_dir = Some(cand);
                    break;
                }
            }
        }
        if dxc_dir.is_some() && cg_dir.is_some() {
            break;
        }
    }
    (dxc_dir, cg_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_parent_dirs() {
        let p = normalize_path(Path::new("/a/b/c/../d/./e.hlsl"));
        assert_eq!(p, PathBuf::from("/a/b/d/e.hlsl"));
    }
}
