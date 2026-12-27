use super::{block_end, ident_after, keyword_pos, symbol};
use crate::repo_map::lexer::strip_comments_and_strings;
use crate::repo_map::langs::Lang;
use crate::RepoSymbol;

pub fn extract(path: &str, source: &str) -> Vec<RepoSymbol> {
    let stripped = strip_comments_and_strings(source, Lang::Rust);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut symbols = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let candidates = [
            ("fn", "function"),
            ("struct", "struct"),
            ("trait", "trait"),
            ("enum", "enum"),
            ("impl", "impl"),
            ("type", "type"),
            ("const", "const"),
            ("static", "static"),
            ("mod", "module"),
        ];
        let mut found = candidates
            .iter()
            .filter_map(|(keyword, kind)| {
                keyword_pos(line, keyword).map(|pos| (pos, *keyword, *kind))
            })
            .min_by_key(|(pos, _, _)| *pos);
        if let Some((pos, keyword, kind)) = found.take() {
            let name = if keyword == "impl" {
                impl_name(&line[pos + keyword.len()..])
            } else {
                ident_after(line, pos + keyword.len())
            };
            if let Some(name) = name {
                let end_line = block_end(&lines, index);
                symbols.push(symbol(
                    path,
                    name,
                    kind,
                    index + 1,
                    end_line,
                    line,
                ));
            }
        }
    }
    symbols
}

fn impl_name(rest: &str) -> Option<String> {
    let bytes = rest.as_bytes();
    let mut pos = 0;
    if bytes.first() == Some(&b'<') {
        let mut depth = 0i32;
        while pos < bytes.len() {
            match bytes[pos] {
                b'<' => depth += 1,
                b'>' => {
                    depth -= 1;
                    if depth == 0 {
                        pos += 1;
                        break;
                    }
                }
                _ => {}
            }
            pos += 1;
        }
    }
    let rest = &rest[pos..];
    if let Some(for_pos) = keyword_pos(rest, "for") {
        return ident_after(rest, for_pos + 3);
    }
    ident_after(rest, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_real_declarations_with_exact_lines() {
        let source = "// fn fake() {}\npub struct Real {\n    value: u32,\n}\n\nimpl Real {\n    pub fn method(&self) {}\n}\n";
        let symbols = extract("src/lib.rs", source);
        assert!(symbols.iter().all(|s| s.name != "fake"));
        let real = symbols.iter().find(|s| s.name == "Real").unwrap();
        assert_eq!((real.line, real.end_line), (2, 4));
        assert!(symbols.iter().any(|s| s.name == "method" && s.line == 7));
    }
}
