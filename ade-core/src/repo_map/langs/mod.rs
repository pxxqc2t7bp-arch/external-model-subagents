//! Language-specific lexical symbol extractors.

pub mod go;
pub mod python;
pub mod rust;
pub mod ts;

use crate::RepoSymbol;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
}

impl Lang {
    pub fn from_path(path: &str) -> Option<Self> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "mts" | "cts" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            _ => None,
        }
    }
}

pub trait SymbolExtractor {
    fn extract_symbols(&self, path: &str, source: &str) -> Vec<RepoSymbol>;
}

/// Dependency-free baseline extractor. Every emitted symbol has `SymbolTier::Lex`.
pub struct LexSymbolExtractor;

impl SymbolExtractor for LexSymbolExtractor {
    fn extract_symbols(&self, path: &str, source: &str) -> Vec<RepoSymbol> {
        let Some(lang) = Lang::from_path(path) else {
            return Vec::new();
        };
        extract_for_lang(lang, path, source)
    }
}

pub fn extract_for_lang(lang: Lang, path: &str, source: &str) -> Vec<RepoSymbol> {
    match lang {
        Lang::Rust => rust::extract(path, source),
        Lang::TypeScript | Lang::JavaScript => ts::extract(path, source),
        Lang::Python => python::extract(path, source),
        Lang::Go => go::extract(path, source),
    }
}

pub(crate) fn keyword_pos(line: &str, keyword: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let kw = keyword.as_bytes();
    if kw.is_empty() || bytes.len() < kw.len() {
        return None;
    }
    (0..=bytes.len() - kw.len()).find(|&i| {
        &bytes[i..i + kw.len()] == kw
            && (i == 0 || !is_ident(bytes[i - 1]))
            && (i + kw.len() == bytes.len() || !is_ident(bytes[i + kw.len()]))
    })
}

pub(crate) fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(crate) fn ident_after(line: &str, mut pos: usize) -> Option<String> {
    let bytes = line.as_bytes();
    while pos < bytes.len() && !is_ident(bytes[pos]) {
        pos += 1;
    }
    let start = pos;
    while pos < bytes.len() && is_ident(bytes[pos]) {
        pos += 1;
    }
    (pos > start).then(|| line[start..pos].to_string())
}

pub(crate) fn signature(line: &str) -> String {
    let trimmed = line.trim();
    let end = trimmed.find('{').unwrap_or(trimmed.len());
    trimmed[..end].trim_end().to_string()
}

pub(crate) fn block_end(lines: &[&str], start: usize) -> u32 {
    let mut depth = 0i32;
    let mut opened = false;
    for (offset, line) in lines[start..].iter().enumerate() {
        for byte in line.bytes() {
            match byte {
                b'{' => {
                    depth += 1;
                    opened = true;
                }
                b'}' if opened => {
                    depth -= 1;
                    if depth == 0 {
                        return (start + offset + 1) as u32;
                    }
                }
                _ => {}
            }
        }
    }
    (start + 1) as u32
}

pub(crate) fn symbol(
    path: &str,
    name: String,
    kind: &str,
    line: usize,
    end_line: u32,
    source_line: &str,
) -> RepoSymbol {
    RepoSymbol {
        name,
        kind: kind.to_string(),
        path: path.to_string(),
        line: line as u32,
        end_line,
        signature: signature(source_line),
        tier: crate::SymbolTier::Lex,
    }
}
