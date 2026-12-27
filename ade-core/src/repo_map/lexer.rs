//! Comment/string stripping that preserves source newlines and byte positions.

use super::langs::Lang;

/// Replace comments and string literal contents with spaces, preserving every `\n`.
/// Keeping byte positions stable also keeps declaration signatures and line numbers exact.
pub fn strip_comments_and_strings(src: &str, lang: Lang) -> String {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    match lang {
        Lang::Rust => strip_rust(bytes, &mut out),
        Lang::TypeScript | Lang::JavaScript => strip_c_like(bytes, &mut out, true),
        Lang::Go => strip_c_like(bytes, &mut out, false),
        Lang::Python => strip_python(bytes, &mut out),
    }
    // All replacements are ASCII spaces; untouched UTF-8 remains valid.
    String::from_utf8(out).expect("ASCII replacements preserve UTF-8")
}

fn blank(out: &mut [u8], start: usize, end: usize) {
    for byte in &mut out[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

fn line_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn quoted_end(bytes: &[u8], mut i: usize, quote: u8, escapes: bool) -> usize {
    i += 1;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn raw_rust_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let mut p = i;
    if bytes.get(p) == Some(&b'b') {
        p += 1;
    }
    if bytes.get(p) != Some(&b'r') {
        return None;
    }
    p += 1;
    let hash_start = p;
    while bytes.get(p) == Some(&b'#') {
        p += 1;
    }
    if bytes.get(p) == Some(&b'"') {
        Some((p + 1, p - hash_start))
    } else {
        None
    }
}

fn strip_rust(bytes: &[u8], out: &mut [u8]) {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let end = line_end(bytes, i);
            blank(out, i, end);
            i = end;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            blank(out, start, i);
            continue;
        }
        if let Some((content_start, hashes)) = raw_rust_start(bytes, i) {
            let start = i;
            let mut p = content_start;
            while p < bytes.len() {
                if bytes[p] == b'"'
                    && (0..hashes).all(|n| bytes.get(p + 1 + n) == Some(&b'#'))
                {
                    p += 1 + hashes;
                    break;
                }
                p += 1;
            }
            blank(out, start, p);
            i = p;
            continue;
        }
        let normal_string = bytes[i] == b'"'
            || (bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'"'));
        if normal_string {
            let quote = if bytes[i] == b'"' { i } else { i + 1 };
            let end = quoted_end(bytes, quote, b'"', true);
            blank(out, i, end);
            i = end;
            continue;
        }
        i += 1;
    }
}

fn strip_c_like(bytes: &[u8], out: &mut [u8], template: bool) {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let end = line_end(bytes, i);
            blank(out, i, end);
            i = end;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            blank(out, start, i);
            continue;
        }
        let quote = bytes[i];
        if quote == b'"' || quote == b'\'' || quote == b'`' {
            let end = quoted_end(bytes, i, quote, quote != b'`' || template);
            blank(out, i, end);
            i = end;
            continue;
        }
        i += 1;
    }
}

fn python_string_start(bytes: &[u8], i: usize) -> Option<(usize, bool)> {
    let quote = bytes[i];
    if quote == b'"' || quote == b'\'' {
        return Some((i, false));
    }
    if !matches!(bytes[i], b'r' | b'R' | b'f' | b'F' | b'b' | b'B' | b'u' | b'U') {
        return None;
    }
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }
    for width in 1..=2 {
        if let Some(&q) = bytes.get(i + width) {
            if q == b'"' || q == b'\'' {
                let raw = bytes[i..i + width]
                    .iter()
                    .any(|b| matches!(b, b'r' | b'R'));
                return Some((i + width, raw));
            }
        }
    }
    None
}

fn strip_python(bytes: &[u8], out: &mut [u8]) {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let end = line_end(bytes, i);
            blank(out, i, end);
            i = end;
            continue;
        }
        if let Some((quote_pos, raw)) = python_string_start(bytes, i) {
            let quote = bytes[quote_pos];
            let triple = bytes.get(quote_pos + 1) == Some(&quote)
                && bytes.get(quote_pos + 2) == Some(&quote);
            let mut p = quote_pos + if triple { 3 } else { 1 };
            while p < bytes.len() {
                if !raw && bytes[p] == b'\\' {
                    p = (p + 2).min(bytes.len());
                    continue;
                }
                if triple {
                    if bytes[p] == quote
                        && bytes.get(p + 1) == Some(&quote)
                        && bytes.get(p + 2) == Some(&quote)
                    {
                        p += 3;
                        break;
                    }
                } else if bytes[p] == quote {
                    p += 1;
                    break;
                }
                p += 1;
            }
            blank(out, i, p);
            i = p;
            continue;
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_nested_rust_comments_and_raw_strings_without_moving_lines() {
        let src = "fn real() {}\n/* fn fake() {}\n /* struct Nope; */ */\nlet s = r##\"fn raw_fake() {}\"##;\nlet b = b\"class Fake\";\n";
        let stripped = strip_comments_and_strings(src, Lang::Rust);
        assert_eq!(src.lines().count(), stripped.lines().count());
        assert!(stripped.contains("fn real"));
        assert!(!stripped.contains("fake"));
        assert!(!stripped.contains("raw_fake"));
        assert!(!stripped.contains("class Fake"));
    }

    #[test]
    fn strips_template_and_python_triple_quoted_fake_declarations() {
        let ts = "const s = `class Fake {}\nfunction fake() {}`;\nclass Real {}\n";
        let stripped_ts = strip_comments_and_strings(ts, Lang::TypeScript);
        assert!(!stripped_ts.contains("Fake"));
        assert!(!stripped_ts.contains("fake"));
        assert!(stripped_ts.contains("class Real"));
        assert_eq!(ts.lines().count(), stripped_ts.lines().count());

        let py = "s = f'''\ndef fake():\n    pass\n'''\ndef real():\n    pass\n";
        let stripped_py = strip_comments_and_strings(py, Lang::Python);
        assert!(!stripped_py.contains("fake"));
        assert!(stripped_py.contains("def real"));
        assert_eq!(py.lines().count(), stripped_py.lines().count());
    }
}
