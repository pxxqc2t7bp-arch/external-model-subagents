//! Tiered repository map: lexical/LSP symbols, dependency graph, and ranked slices.

pub mod imports;
pub mod langs;
pub mod lexer;
pub mod rank;
pub mod symbols;

use crate::{sha256_hex, AdeError, AdeErrorKind, AdeResult, RepoSymbol, SymbolTier};
use imports::{parse_imports, DependencyEdge};
use langs::{extract_for_lang, Lang};
use rank::pagerank;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use symbols::LspSymbolOverlay;

const MAX_SOURCE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct FileEntry {
    pub path: String,
    pub content_sha256: String,
    pub doc_version: i64,
    pub tier: SymbolTier,
    pub symbols: Vec<RepoSymbol>,
    pub rank: f64,
}

impl FileEntry {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "content_sha256": self.content_sha256,
            "doc_version": self.doc_version,
            "tier": self.tier.as_str(),
            "symbols": self.symbols.iter().map(RepoSymbol::to_json).collect::<Vec<_>>(),
            "rank": self.rank,
        })
    }

    fn from_json(value: &Value) -> AdeResult<Self> {
        let path = required_string(value, "path")?;
        let symbols = value
            .get("symbols")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(RepoSymbol::from_json).collect())
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            path,
            content_sha256: required_string(value, "content_sha256")?,
            doc_version: value.get("doc_version").and_then(Value::as_i64).unwrap_or(0),
            tier: SymbolTier::parse(value.get("tier").and_then(Value::as_str).unwrap_or("lex")),
            symbols,
            rank: value.get("rank").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RepoMapSlice {
    pub head_oid: String,
    pub token_budget: usize,
    pub estimated_tokens: usize,
    pub rendered: String,
    pub files: Vec<FileEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RepoMapIndex {
    pub head_oid: String,
    pub files: BTreeMap<String, FileEntry>,
    pub edges: Vec<DependencyEdge>,
}

impl RepoMapIndex {
    pub fn build_from_workspace(
        root: &Path,
        head_oid: &str,
        overlay: Option<&LspSymbolOverlay>,
        ref_edges: &[DependencyEdge],
    ) -> AdeResult<Self> {
        let mut paths = Vec::new();
        walk_source_files(root, root, &mut paths)?;
        paths.sort();
        let known_files = paths.clone();
        let mut files = BTreeMap::new();
        for path in &paths {
            let Some(source) = read_source(&root.join(path))? else {
                continue;
            };
            let digest = sha256_hex(source.as_bytes());
            let lang = Lang::from_path(path).expect("walk only returns supported source files");
            let lex_symbols = extract_for_lang(lang, path, &source);
            let active_overlay = overlay.filter(|o| o.head_oid == head_oid);
            let lsp = active_overlay.and_then(|o| o.lookup(path, &digest));
            let (content_sha256, doc_version, tier, symbols) = if let Some(lsp) = lsp {
                (
                    lsp.content_sha256.clone(),
                    lsp.doc_version,
                    SymbolTier::Lsp,
                    lsp.symbols.clone(),
                )
            } else {
                (digest, 0, SymbolTier::Lex, lex_symbols)
            };
            files.insert(
                path.clone(),
                FileEntry {
                    path: path.clone(),
                    content_sha256,
                    doc_version,
                    tier,
                    symbols,
                    rank: 0.0,
                },
            );
        }
        let mut edges = Vec::new();
        for path in files.keys() {
            if let Some(source) = read_source(&root.join(path))? {
                edges.extend(parse_imports(path, &source, &known_files));
            }
        }
        edges.extend_from_slice(ref_edges);
        edges.sort();
        edges.dedup();
        let file_names: Vec<String> = files.keys().cloned().collect();
        let ranks = pagerank(&file_names, &edges, &[], None);
        for (path, entry) in &mut files {
            entry.rank = ranks.get(path).copied().unwrap_or(0.0);
        }
        Ok(Self {
            head_oid: head_oid.to_string(),
            files,
            edges,
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "head_oid": self.head_oid,
            "files": self.files.values().map(FileEntry::to_json).collect::<Vec<_>>(),
            "edges": self.edges.iter().map(|edge| json!({
                "from_file": edge.from_file,
                "to_file": edge.to_file,
                "kind": edge.kind,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        let mut files = BTreeMap::new();
        if let Some(items) = value.get("files").and_then(Value::as_array) {
            for item in items {
                let entry = FileEntry::from_json(item)?;
                files.insert(entry.path.clone(), entry);
            }
        }
        let mut edges = Vec::new();
        if let Some(items) = value.get("edges").and_then(Value::as_array) {
            for item in items {
                edges.push(DependencyEdge {
                    from_file: required_string(item, "from_file")?,
                    to_file: required_string(item, "to_file")?,
                    kind: required_string(item, "kind")?,
                });
            }
        }
        Ok(Self {
            head_oid: required_string(value, "head_oid")?,
            files,
            edges,
        })
    }

    pub fn render_slice(
        &self,
        token_budget: usize,
        focus_files: &[String],
        query: Option<&str>,
    ) -> RepoMapSlice {
        let token_budget = if token_budget == 0 {
            600
        } else {
            token_budget.clamp(200, 2_000)
        };
        let file_names: Vec<String> = self.files.keys().cloned().collect();
        let ranks = pagerank(&file_names, &self.edges, focus_files, query);
        let mut entries: Vec<FileEntry> = self
            .files
            .values()
            .cloned()
            .map(|mut entry| {
                entry.rank = ranks.get(&entry.path).copied().unwrap_or(0.0);
                entry
            })
            .collect();
        entries.sort_by(|a, b| {
            b.rank
                .total_cmp(&a.rank)
                .then_with(|| a.path.cmp(&b.path))
        });

        let max_chars = token_budget * 4;
        let mut rendered = String::from("# Repo Map\n");
        let mut included = Vec::new();
        for entry in entries {
            if rendered.chars().count() >= max_chars {
                break;
            }
            let mut block = format!("## {}\n", entry.path);
            for symbol in &entry.symbols {
                block.push_str(&format!(
                    "- {} {} [{}:{}] {}\n",
                    symbol.kind, symbol.name, symbol.line, symbol.end_line, symbol.signature
                ));
            }
            let remaining = max_chars - rendered.chars().count();
            if block.chars().count() > remaining {
                block = take_chars(&block, remaining);
                rendered.push_str(&block);
                included.push(entry);
                break;
            }
            rendered.push_str(&block);
            included.push(entry);
        }
        let estimated_tokens = rendered.chars().count().div_ceil(4);
        RepoMapSlice {
            head_oid: self.head_oid.clone(),
            token_budget,
            estimated_tokens,
            rendered,
            files: included,
        }
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<RepoSymbol> {
        let query = query.to_ascii_lowercase();
        let mut matches: Vec<RepoSymbol> = self
            .files
            .values()
            .flat_map(|file| file.symbols.iter())
            .filter(|symbol| {
                symbol.name.to_ascii_lowercase().contains(&query)
                    || symbol.path.to_ascii_lowercase().contains(&query)
                    || symbol.kind.to_ascii_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        matches.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line))
        });
        matches.truncate(limit);
        matches
    }
}

fn required_string(value: &Value, key: &str) -> AdeResult<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| {
            AdeError::new(
                AdeErrorKind::InvalidInput,
                format!("repo map cache missing string field: {key}"),
            )
        })
}

fn take_chars(text: &str, count: usize) -> String {
    text.char_indices()
        .nth(count)
        .map(|(index, _)| text[..index].to_string())
        .unwrap_or_else(|| text.to_string())
}

fn read_source(path: &Path) -> AdeResult<Option<String>> {
    let file = File::open(path).map_err(|error| {
        AdeError::new(
            AdeErrorKind::Io,
            format!("failed to open source file {}: {error}", path.display()),
        )
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            AdeError::new(
                AdeErrorKind::Io,
                format!("failed to read source file {}: {error}", path.display()),
            )
        })?;
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn walk_source_files(root: &Path, dir: &Path, output: &mut Vec<String>) -> AdeResult<()> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|error| {
            AdeError::new(
                AdeErrorKind::Io,
                format!("failed to list workspace {}: {error}", dir.display()),
            )
        })?
        .map(|entry| {
            entry.map(|entry| entry.path()).map_err(|error| {
                AdeError::new(AdeErrorKind::Io, format!("workspace entry error: {error}"))
            })
        })
        .collect::<AdeResult<Vec<_>>>()?;
    children.sort();
    for path in children {
        let file_type = fs::symlink_metadata(&path)
            .map_err(|error| {
                AdeError::new(AdeErrorKind::Io, format!("failed to stat {}: {error}", path.display()))
            })?
            .file_type();
        if file_type.is_symlink() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_type.is_dir() {
            if !ignored_dir(name) {
                walk_source_files(root, &path, output)?;
            }
            continue;
        }
        if !file_type.is_file() || sensitive_file(name) || Lang::from_path(name).is_none() {
            continue;
        }
        let relative = path.strip_prefix(root).map_err(|_| {
            AdeError::new(AdeErrorKind::Internal, "workspace path escaped its root")
        })?;
        output.push(relative.to_string_lossy().replace('\\', "/"));
    }
    Ok(())
}

fn ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | "dist" | ".build" | "build" | ".idea" | ".cache"
    )
}

fn sensitive_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.contains("secret")
        || lower.contains("credential")
        || lower == "id_rsa"
        || lower == "id_ed25519"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(path: &str, name: &str) -> RepoSymbol {
        RepoSymbol {
            name: name.into(),
            kind: "function".into(),
            path: path.into(),
            line: 1,
            end_line: 2,
            signature: format!("fn {name}()"),
            tier: SymbolTier::Lex,
        }
    }

    #[test]
    fn token_budget_is_a_hard_ceiling_and_cache_roundtrips() {
        let mut files = BTreeMap::new();
        for index in 0..20 {
            let path = format!("src/file_{index}.rs");
            files.insert(
                path.clone(),
                FileEntry {
                    path: path.clone(),
                    content_sha256: "hash".into(),
                    doc_version: 0,
                    tier: SymbolTier::Lex,
                    symbols: (0..20)
                        .map(|s| symbol(&path, &format!("very_long_symbol_{s}")))
                        .collect(),
                    rank: 0.0,
                },
            );
        }
        let index = RepoMapIndex {
            head_oid: "head".into(),
            files,
            edges: Vec::new(),
        };
        for budget in [1, 200, 600, 2_000, 9_999] {
            let slice = index.render_slice(budget, &[], None);
            assert!(slice.estimated_tokens <= slice.token_budget);
            assert!(slice.rendered.chars().count() <= slice.token_budget * 4);
        }
        let restored = RepoMapIndex::from_json(&index.to_json()).unwrap();
        assert_eq!(restored, index);
        assert_eq!(index.search("symbol_1", 3).len(), 3);
    }
}
