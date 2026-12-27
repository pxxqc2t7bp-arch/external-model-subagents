//! Deterministic source imports plus bounded IDE reference overlays.

use super::langs::Lang;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DependencyEdge {
    pub from_file: String,
    pub to_file: String,
    pub kind: String,
}

#[derive(Clone, Debug, Default)]
pub struct ReferenceOverlay {
    pub edges: Vec<DependencyEdge>,
    per_symbol: BTreeMap<String, usize>,
}

impl ReferenceOverlay {
    /// Merge on-demand `executeReferenceProvider` results, capped per symbol.
    pub fn add_references<I>(&mut self, symbol: &str, from_file: &str, targets: I)
    where
        I: IntoIterator<Item = String>,
    {
        let count = self.per_symbol.entry(symbol.to_string()).or_insert(0);
        for target in targets {
            if *count >= 32 {
                break;
            }
            if target == from_file {
                continue;
            }
            let edge = DependencyEdge {
                from_file: from_file.to_string(),
                to_file: target,
                kind: "lsp_ref".to_string(),
            };
            if !self.edges.contains(&edge) {
                self.edges.push(edge);
                *count += 1;
            }
        }
        self.edges.sort();
        self.edges.dedup();
    }
}

pub fn parse_imports(path: &str, source: &str, known_files: &[String]) -> Vec<DependencyEdge> {
    let Some(lang) = Lang::from_path(path) else {
        return Vec::new();
    };
    let known: BTreeSet<&str> = known_files.iter().map(String::as_str).collect();
    let mut targets = BTreeSet::new();
    for raw_line in source.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') && lang != Lang::Python {
            continue;
        }
        match lang {
            Lang::Rust => parse_rust_line(path, line, &known, &mut targets),
            Lang::TypeScript | Lang::JavaScript => {
                parse_ts_line(path, line, &known, &mut targets)
            }
            Lang::Python => parse_python_line(path, line, &known, &mut targets),
            Lang::Go => parse_go_line(path, line, &known, &mut targets),
        }
    }
    targets
        .into_iter()
        .filter(|target| *target != path)
        .map(|target| DependencyEdge {
            from_file: path.to_string(),
            to_file: target.to_string(),
            kind: "import".to_string(),
        })
        .collect()
}

fn insert_resolved<'a>(
    candidates: impl IntoIterator<Item = String>,
    known: &BTreeSet<&'a str>,
    targets: &mut BTreeSet<&'a str>,
) {
    for candidate in candidates {
        if let Some(found) = known.get(candidate.as_str()) {
            targets.insert(*found);
            return;
        }
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn join(dir: &str, child: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in child.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

fn parse_rust_line<'a>(
    path: &str,
    line: &str,
    known: &BTreeSet<&'a str>,
    targets: &mut BTreeSet<&'a str>,
) {
    if let Some(rest) = line.strip_prefix("mod ").and_then(|s| s.strip_suffix(';')) {
        let module = rest.trim();
        if module.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            let dir = parent(path);
            insert_resolved(
                vec![join(dir, &format!("{module}.rs")), join(dir, &format!("{module}/mod.rs"))],
                known,
                targets,
            );
        }
        return;
    }
    let Some(rest) = line.strip_prefix("use crate::") else {
        return;
    };
    let module = rest
        .split(';')
        .next()
        .unwrap_or("")
        .split("::{")
        .next()
        .unwrap_or("")
        .trim();
    let segments: Vec<&str> = module
        .split("::")
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .collect();
    for len in (1..=segments.len()).rev() {
        let base = format!("src/{}", segments[..len].join("/"));
        let before = targets.len();
        insert_resolved(
            vec![format!("{base}.rs"), format!("{base}/mod.rs")],
            known,
            targets,
        );
        if targets.len() != before {
            return;
        }
    }
}

fn quoted_module(line: &str) -> Option<&str> {
    let start = line.find(['\'', '"'])?;
    let quote = line.as_bytes()[start];
    let end = line[start + 1..].find(quote as char)? + start + 1;
    Some(&line[start + 1..end])
}

fn parse_ts_line<'a>(
    path: &str,
    line: &str,
    known: &BTreeSet<&'a str>,
    targets: &mut BTreeSet<&'a str>,
) {
    if !(line.starts_with("import ") || line.starts_with("export ")) {
        return;
    }
    let Some(module) = quoted_module(line) else {
        return;
    };
    if !module.starts_with('.') {
        return;
    }
    let base = join(parent(path), module);
    let candidates = [
        format!("{base}.ts"),
        format!("{base}.tsx"),
        format!("{base}.js"),
        format!("{base}.jsx"),
        format!("{base}/index.ts"),
        format!("{base}/index.tsx"),
        format!("{base}/index.js"),
        base,
    ];
    insert_resolved(candidates, known, targets);
}

fn python_module_candidates(module: &str) -> Vec<String> {
    let base = module.replace('.', "/");
    vec![format!("{base}.py"), format!("{base}/__init__.py")]
}

fn parse_python_line<'a>(
    path: &str,
    line: &str,
    known: &BTreeSet<&'a str>,
    targets: &mut BTreeSet<&'a str>,
) {
    if let Some(rest) = line.strip_prefix("import ") {
        for module in rest.split(',') {
            let module = module.split_whitespace().next().unwrap_or("");
            insert_resolved(python_module_candidates(module), known, targets);
        }
        return;
    }
    let Some(rest) = line.strip_prefix("from ") else {
        return;
    };
    let Some((module, imports)) = rest.split_once(" import ") else {
        return;
    };
    if module.starts_with('.') {
        let dots = module.bytes().take_while(|b| *b == b'.').count();
        let mut dir = parent(path).to_string();
        for _ in 1..dots {
            dir = parent(&dir).to_string();
        }
        let suffix = module.trim_start_matches('.').replace('.', "/");
        let base = join(&dir, &suffix);
        insert_resolved(
            vec![format!("{base}.py"), format!("{base}/__init__.py")],
            known,
            targets,
        );
    } else {
        insert_resolved(python_module_candidates(module), known, targets);
    }
    for imported in imports.split(',') {
        let name = imported.split_whitespace().next().unwrap_or("");
        if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            let base = if module.starts_with('.') {
                join(parent(path), &format!("{}/{}", module.trim_start_matches('.'), name))
            } else {
                format!("{}/{}", module.replace('.', "/"), name)
            };
            insert_resolved(
                vec![format!("{base}.py"), format!("{base}/__init__.py")],
                known,
                targets,
            );
        }
    }
}

fn parse_go_line<'a>(
    path: &str,
    line: &str,
    known: &BTreeSet<&'a str>,
    targets: &mut BTreeSet<&'a str>,
) {
    let is_import = line.starts_with("import ") || line.starts_with('"');
    if !is_import {
        return;
    }
    let Some(module) = quoted_module(line) else {
        return;
    };
    let mut matches: Vec<&str> = known
        .iter()
        .copied()
        .filter(|file| {
            file.ends_with(".go")
                && parent(file).ends_with(module)
                && (parent(file).len() == module.len()
                    || parent(file).as_bytes()[parent(file).len() - module.len() - 1] == b'/')
        })
        .collect();
    matches.sort_unstable();
    if let Some(file) = matches.into_iter().find(|file| *file != path) {
        targets.insert(file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_and_crate_imports_to_known_files() {
        let known = vec![
            "src/lib.rs".into(),
            "src/foo.rs".into(),
            "src/ui/button.ts".into(),
            "src/ui/index.ts".into(),
        ];
        let rust = parse_imports("src/lib.rs", "mod foo;\nuse crate::foo::Thing;", &known);
        assert_eq!(rust.len(), 1);
        assert_eq!(rust[0].to_file, "src/foo.rs");
        let ts = parse_imports("src/ui/index.ts", "export { Button } from './button';", &known);
        assert_eq!(ts[0].to_file, "src/ui/button.ts");
    }

    #[test]
    fn reference_overlay_caps_each_symbol_at_32_edges() {
        let mut overlay = ReferenceOverlay::default();
        overlay.add_references("hot", "a.rs", (0..40).map(|i| format!("f{i}.rs")));
        assert_eq!(overlay.edges.len(), 32);
        assert!(overlay.edges.iter().all(|e| e.kind == "lsp_ref"));
    }
}
