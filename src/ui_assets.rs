fn unpack(mut data: &[u8]) -> String {
    let mut out = Vec::new();
    while let Some((&tag, rest)) = data.split_first() {
        if tag < 128 {
            let (bytes, tail) = rest.split_at(tag as usize + 1);
            out.extend_from_slice(bytes);
            data = tail;
        } else {
            let (distance, tail) = if tag < 192 {
                (rest[0] as usize + 1, &rest[1..])
            } else {
                (u16::from_le_bytes([rest[0], rest[1]]) as usize, &rest[2..])
            };
            for _ in 0..((tag & 63) as usize + 3) {
                out.push(out[out.len() - distance]);
            }
            data = tail;
        }
    }
    String::from_utf8(out).expect("embedded resource is UTF-8")
}

macro_rules! page {
    ($name:ident) => {
        pub(crate) fn $name() -> String {
            unpack(include_bytes!(concat!(
                env!("OUT_DIR"),
                "/",
                stringify!($name)
            )))
        }
    };
}
page!(ade);
page!(sidecar);
page!(run);
page!(subagents);
page!(tools);
page!(app_tools);

#[cfg(test)]
#[test]
fn round_trip() {
    assert_eq!(tools(), include_str!("schemas/tools.json"));
    assert_eq!(app_tools(), include_str!("schemas/app-tools.json"));
    assert_eq!(ade(), include_str!("../ui/ade.html"));
    assert_eq!(sidecar(), include_str!("../ui/sidecar.html"));
    assert_eq!(run(), include_str!("../ui/run.html"));
    assert_eq!(subagents(), include_str!("../ui/subagents.html"));
}
