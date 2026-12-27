use std::{collections::HashMap, env, fs, path::PathBuf};

// High bit denotes a match; bit 6 selects a one-byte or two-byte distance.
fn pack(input: &[u8]) -> Vec<u8> {
    let mut positions: HashMap<&[u8], Vec<usize>> = HashMap::new();
    let mut out = Vec::new();
    let mut at = 0;
    let mut literal = None;
    while at < input.len() {
        let mut best = (0, 0);
        if let Some(priors) = input.get(at..at + 3).and_then(|key| positions.get(key)) {
            for &prior in priors.iter().rev().take(128) {
                if at - prior > u16::MAX as usize {
                    break;
                }
                let len = input[at..]
                    .iter()
                    .zip(&input[prior..])
                    .take(66)
                    .take_while(|(a, b)| a == b)
                    .count();
                if len > best.0 {
                    best = (len, at - prior);
                }
                if len == 66 {
                    break;
                }
            }
        }
        let len = if best.0 >= 4 || best.0 == 3 && best.1 <= 256 {
            literal = None;
            let length = (best.0 - 3) as u8;
            if best.1 <= 256 {
                out.extend([128 | length, (best.1 - 1) as u8]);
            } else {
                out.push(192 | length);
                out.extend((best.1 as u16).to_le_bytes());
            }
            best.0
        } else {
            let start = *literal.get_or_insert_with(|| {
                out.push(0);
                out.len() - 1
            });
            out[start] = (out.len() - start - 1) as u8;
            if out[start] == 127 {
                literal = None;
            }
            out.push(input[at]);
            1
        };
        for pos in at..at + len {
            if let Some(key) = input.get(pos..pos + 3) {
                positions.entry(key).or_default().push(pos);
            }
        }
        at += len;
    }
    out
}

fn main() {
    let dest = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for (name, path) in [
        ("ade", "ui/ade.html"),
        ("run", "ui/run.html"),
        ("sidecar", "ui/sidecar.html"),
        ("subagents", "ui/subagents.html"),
        ("tools", "src/schemas/tools.json"),
        ("app_tools", "src/schemas/app-tools.json"),
    ] {
        println!("cargo:rerun-if-changed={path}");
        fs::write(dest.join(name), pack(&fs::read(path).unwrap())).unwrap();
    }
}
