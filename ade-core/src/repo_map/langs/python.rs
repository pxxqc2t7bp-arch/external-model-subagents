use super::{ident_after, keyword_pos, symbol};
use crate::repo_map::langs::Lang;
use crate::repo_map::lexer::strip_comments_and_strings;
use crate::RepoSymbol;

pub fn extract(path: &str, source: &str) -> Vec<RepoSymbol> {
    let stripped = strip_comments_and_strings(source, Lang::Python);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut symbols = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let found = [("def", "function"), ("class", "class")]
            .iter()
            .filter_map(|(keyword, kind)| {
                keyword_pos(line, keyword).map(|pos| (pos, *keyword, *kind))
            })
            .min_by_key(|(pos, _, _)| *pos);
        if let Some((pos, keyword, kind)) = found {
            if let Some(name) = ident_after(line, pos + keyword.len()) {
                symbols.push(symbol(
                    path,
                    name,
                    kind,
                    index + 1,
                    python_block_end(&lines, index),
                    line,
                ));
            }
        }
    }
    symbols
}

fn python_block_end(lines: &[&str], start: usize) -> u32 {
    let base_indent = indentation(lines[start]);
    let mut end = start + 1;
    for (index, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if indentation(line) <= base_indent {
            break;
        }
        end = index + 1;
    }
    end as u32
}

fn indentation(line: &str) -> usize {
    line.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_python_blocks_and_ignores_triple_quoted_fakes() {
        let source = "\"\"\"\ndef fake():\n    pass\n\"\"\"\nclass Real:\n    def method(self):\n        return 1\n\ndef top():\n    return 2\n";
        let symbols = extract("pkg/a.py", source);
        assert!(symbols.iter().all(|s| s.name != "fake"));
        let class = symbols.iter().find(|s| s.name == "Real").unwrap();
        assert_eq!((class.line, class.end_line), (5, 7));
        assert!(symbols.iter().any(|s| s.name == "top" && s.line == 9));
    }
}
