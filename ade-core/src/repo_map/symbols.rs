//! LSP symbol overlays for unsaved editor buffers and branch-aware invalidation.

use crate::RepoSymbol;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspFileOverlay {
    pub path: String,
    pub doc_version: i64,
    pub content_sha256: String,
    pub symbols: Vec<RepoSymbol>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LspSymbolOverlay {
    pub head_oid: String,
    pub files: BTreeMap<String, LspFileOverlay>,
}

impl LspSymbolOverlay {
    pub fn upsert(&mut self, head_oid: &str, mut entry: LspFileOverlay) {
        self.invalidate_if_head_changed(head_oid);
        entry.symbols.iter_mut().for_each(|symbol| {
            symbol.tier = crate::SymbolTier::Lsp;
            symbol.path = entry.path.clone();
        });
        self.files.insert(entry.path.clone(), entry);
    }

    pub fn remove_file(&mut self, path: &str) {
        self.files.remove(path);
    }

    pub fn rename_file(&mut self, old_path: &str, new_path: &str) {
        if let Some(mut entry) = self.files.remove(old_path) {
            entry.path = new_path.to_string();
            entry.symbols.iter_mut().for_each(|symbol| {
                symbol.path = new_path.to_string();
            });
            self.files.insert(new_path.to_string(), entry);
        }
    }

    pub fn invalidate_if_head_changed(&mut self, new_head_oid: &str) -> bool {
        if self.head_oid == new_head_oid {
            return false;
        }
        self.head_oid = new_head_oid.to_string();
        self.files.clear();
        true
    }

    /// Prefer LSP symbols for an unsaved buffer (`doc_version > 0`) or an exact
    /// content hash match. A stale saved-buffer overlay is never returned.
    pub fn lookup(&self, path: &str, content_sha256: &str) -> Option<&LspFileOverlay> {
        self.files.get(path).filter(|entry| {
            entry.doc_version > 0 || entry.content_sha256 == content_sha256
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolTier;

    fn entry(path: &str, version: i64, hash: &str) -> LspFileOverlay {
        LspFileOverlay {
            path: path.to_string(),
            doc_version: version,
            content_sha256: hash.to_string(),
            symbols: vec![RepoSymbol {
                name: "from_lsp".into(),
                kind: "function".into(),
                path: path.into(),
                line: 1,
                end_line: 1,
                signature: "fn from_lsp()".into(),
                tier: SymbolTier::Lsp,
            }],
            updated_at_ms: 1,
        }
    }

    #[test]
    fn unsaved_buffer_overrides_disk_and_head_change_clears_cache() {
        let mut overlay = LspSymbolOverlay::default();
        overlay.upsert("head-a", entry("src/a.rs", 2, "buffer-hash"));
        assert!(overlay.lookup("src/a.rs", "disk-hash").is_some());
        assert!(overlay.invalidate_if_head_changed("head-b"));
        assert!(overlay.files.is_empty());
        assert_eq!(overlay.head_oid, "head-b");
    }

    #[test]
    fn saved_overlay_requires_matching_hash_and_rename_updates_symbols() {
        let mut overlay = LspSymbolOverlay::default();
        overlay.upsert("head", entry("src/a.rs", 0, "same"));
        assert!(overlay.lookup("src/a.rs", "different").is_none());
        assert!(overlay.lookup("src/a.rs", "same").is_some());
        overlay.rename_file("src/a.rs", "src/b.rs");
        assert_eq!(overlay.files["src/b.rs"].symbols[0].path, "src/b.rs");
        overlay.remove_file("src/b.rs");
        assert!(overlay.files.is_empty());
    }
}
