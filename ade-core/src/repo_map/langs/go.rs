use super::{block_end, ident_after, keyword_pos, symbol};
use crate::repo_map::langs::Lang;
use crate::repo_map::lexer::strip_comments_and_strings;
use crate::RepoSymbol;

pub fn extract(path: &str, source: &str) -> Vec<RepoSymbol> {
    let stripped = strip_comments_and_strings(source, Lang::Go);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut symbols = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let found = [("func", "function"), ("type", "type"), ("const", "const"), ("var", "var")]
            .iter()
            .filter_map(|(keyword, kind)| {
                keyword_pos(line, keyword).map(|pos| (pos, *keyword, *kind))
            })
            .min_by_key(|(pos, _, _)| *pos);
        if let Some((pos, keyword, kind)) = found {
            let name = if keyword == "func" {
                function_name(line, pos + keyword.len())
            } else {
                ident_after(line, pos + keyword.len())
            };
            if let Some(name) = name {
                let actual_kind = if keyword == "type" && line.contains("struct") {
                    "struct"
                } else if keyword == "type" && line.contains("interface") {
                    "interface"
                } else {
                    kind
                };
                symbols.push(symbol(
                    path,
                    name,
                    actual_kind,
                    index + 1,
                    block_end(&lines, index),
                    line,
                ));
            }
        }
    }
    symbols
}

fn function_name(line: &str, pos: usize) -> Option<String> {
    let rest = &line[pos..];
    if rest.trim_start().starts_with('(') {
        let close = rest.find(')')?;
        ident_after(rest, close + 1)
    } else {
        ident_after(rest, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_go_functions_types_and_ignores_raw_string_fakes() {
        let source = "package p\nvar text = `func fake() {}`\n// type Fake struct{}\ntype Real struct {\n\tValue string\n}\nfunc (r *Real) Method() {}\n";
        let symbols = extract("pkg/a.go", source);
        assert!(symbols.iter().all(|s| s.name != "fake" && s.name != "Fake"));
        assert!(symbols.iter().any(|s| s.name == "Real" && s.kind == "struct"));
        assert!(symbols.iter().any(|s| s.name == "Method" && s.line == 7));
    }
}
