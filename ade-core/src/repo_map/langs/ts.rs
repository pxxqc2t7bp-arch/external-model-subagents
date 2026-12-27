use super::{block_end, ident_after, keyword_pos, symbol};
use crate::repo_map::langs::Lang;
use crate::repo_map::lexer::strip_comments_and_strings;
use crate::RepoSymbol;

pub fn extract(path: &str, source: &str) -> Vec<RepoSymbol> {
    let lang = Lang::from_path(path).unwrap_or(Lang::TypeScript);
    let stripped = strip_comments_and_strings(source, lang);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut symbols = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let candidates = [
            ("function", "function"),
            ("class", "class"),
            ("interface", "interface"),
            ("enum", "enum"),
            ("type", "type"),
            ("const", "const"),
        ];
        let found = candidates
            .iter()
            .filter_map(|(keyword, kind)| {
                keyword_pos(line, keyword).map(|pos| (pos, *keyword, *kind))
            })
            .min_by_key(|(pos, _, _)| *pos);
        if let Some((pos, keyword, kind)) = found {
            if keyword == "const" && !line[..pos].trim().is_empty() {
                let prefix = line[..pos].trim();
                if !["export", "declare", "export declare"].contains(&prefix) {
                    continue;
                }
            }
            if let Some(name) = ident_after(line, pos + keyword.len()) {
                symbols.push(symbol(
                    path,
                    name,
                    kind,
                    index + 1,
                    block_end(&lines, index),
                    line,
                ));
            }
        }
    }
    symbols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_fake_declarations_in_templates_and_comments() {
        let source = "// class Fake {}\nconst text = `function fake() {}\nclass AlsoFake {}`;\nexport interface Real {\n  value: string;\n}\nexport const answer = 42;\n";
        let symbols = extract("src/a.ts", source);
        assert_eq!(
            symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["text", "Real", "answer"]
        );
        assert_eq!(symbols[1].line, 4);
        assert_eq!(symbols[1].end_line, 6);
    }
}
