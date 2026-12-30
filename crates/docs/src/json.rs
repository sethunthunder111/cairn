//! Finds a field in JSON text, and turns a value into bytes that sort the way
//! the value does.
//!
//! The text is always what `JSON.stringify` made, so there are no spaces, and a
//! name is written the same way every time and can be compared as it stands.
//! Other text gives a wrong answer, but never a panic.

/// The value of a field of the document itself, not of something inside it.
/// `name` is written as in JSON, without the quotes.
pub fn field<'a>(doc: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut rest = doc.strip_prefix(b"{")?;
    loop {
        let (key, after) = rest.split_at_checked(string_len(rest)?)?;
        let after = after.strip_prefix(b":")?;
        let (value, after) = after.split_at_checked(value_len(after)?)?;
        if key.get(1..key.len() - 1) == Some(name) {
            return Some(value);
        }
        rest = after.strip_prefix(b",")?;
    }
}

/// The length of the string that `text` starts with, quotes included.
fn string_len(text: &[u8]) -> Option<usize> {
    if text.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    loop {
        match text.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
}

fn value_len(text: &[u8]) -> Option<usize> {
    match text.first()? {
        b'"' => string_len(text),
        b'{' | b'[' => {
            let mut depth = 0;
            let mut i = 0;
            loop {
                match text.get(i)? {
                    b'"' => {
                        i += string_len(&text[i..])?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        _ => text.iter().position(|b| matches!(b, b',' | b'}' | b']')),
    }
}

/// What a missing field becomes. It sorts before everything else.
pub const ABSENT: &[u8] = &[0];
pub const NULL: &[u8] = &[1];

/// Bytes that compare like the values: null, false, true, numbers, text by code
/// point, then lists and objects. An empty `value` is a field that isn't there. None is the start of another, so an id can follow.
pub fn sortable(value: &[u8]) -> Vec<u8> {
    match value {
        b"" => ABSENT.into(),
        b"null" => NULL.into(),
        b"false" => vec![2],
        b"true" => vec![3],
        [b'"', text @ .., b'"'] => {
            let mut out = Vec::with_capacity(text.len() + 3);
            out.push(5);
            unescape(text, &mut out);
            out.extend([0, 0]);
            out
        }
        [b'{' | b'[', ..] => {
            let mut out = Vec::with_capacity(value.len() + 3);
            out.push(6);
            out.extend_from_slice(value); // No bare zeros in JSON.
            out.extend([0, 0]);
            out
        }
        number => {
            let n: f64 = str::from_utf8(number)
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0.0);
            let bits = (n + 0.0).to_bits(); // Makes -0 into 0.
            let ordered = if bits >> 63 == 1 {
                !bits
            } else {
                bits | 1 << 63
            };
            let mut out = vec![4];
            out.extend(ordered.to_be_bytes());
            out
        }
    }
}

/// Zeros become 0 255, so that 0 0 can end the text.
fn unescape(text: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while let Some(&b) = text.get(i) {
        i += 1;
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let escaped = text.get(i).copied().unwrap_or(b'\\');
        i += 1;
        match escaped {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'u' => {
                let digits = text.get(i..i + 4).and_then(|d| str::from_utf8(d).ok());
                let c = digits.and_then(|d| u16::from_str_radix(d, 16).ok());
                i += 4;
                match c.unwrap_or(0) {
                    0 => out.extend([0, 255]),
                    c if c < 0x80 => out.push(c as u8),
                    // Half of a pair, which isn't text by itself. It keeps the three
                    // bytes it would have, so that two of them are never the same.
                    c => out.extend([
                        0xE0 | (c >> 12) as u8,
                        0x80 | (c >> 6 & 0x3F) as u8,
                        0x80 | (c & 0x3F) as u8,
                    ]),
                }
            }
            other => out.push(other),
        }
    }
}

/// Where values of the same kind as this one begin and end.
pub fn kind(value: &[u8]) -> (Vec<u8>, Vec<u8>) {
    match value[0] {
        2 | 3 => (vec![2], vec![4]), // false and true
        kind => (vec![kind], vec![kind + 1]),
    }
}

/// Takes a sortable value and the id after it apart.
pub fn split(entry: &[u8]) -> (&[u8], &[u8]) {
    let len = match entry.first() {
        Some(4) => 9,
        Some(5 | 6) => {
            // The end is the first 0 0. A zero in the text has a 255 after it.
            let end = entry.windows(2).position(|w| w == [0, 0]);
            end.map_or(entry.len(), |at| at + 2)
        }
        _ => 1,
    };
    entry.split_at(len.min(entry.len()))
}

/// The first bytes after everything that starts with `bytes`.
pub fn after(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    while let Some(last) = out.pop() {
        if last < 255 {
            out.push(last + 1);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_the_documents_own_fields() {
        let doc =
            br#"{"a":{"b":1,"c":["}",{"x":"]\""}]},"q\"":"va\\","b":-2.5e+21,"e":[],"z":null}"#;
        let get = |name: &str| field(doc, name.as_bytes()).map(|v| str::from_utf8(v).unwrap());
        assert_eq!(get("b"), Some("-2.5e+21"));
        assert_eq!(get("q\\\""), Some(r#""va\\""#));
        assert_eq!(get("e"), Some("[]"));
        assert_eq!(get("z"), Some("null"));
        assert_eq!(get("c"), None);
        assert_eq!(field(b"{}", b"a"), None);
        for end in 0..doc.len() {
            field(&doc[..end], b"nothing"); // Doesn't panic.
        }
    }

    #[test]
    fn sorts_like_the_values() {
        let ordered = [
            "null",
            "false",
            "true",
            "-1e+300",
            "-2",
            "-1.5",
            "0",
            "5e-324",
            "1",
            "9",
            "10",
            "1e+21",
            r#""""#,
            r#""\u0000""#,
            r#""\u0001""#,
            r#""\n""#,
            r#""A""#,
            r#""a""#,
            r#""a\u0000""#,
            r#""a\u0000b""#,
            r#""ab""#,
            r#""b""#,
            r#""තේ""#,
            r#""\ud800""#,
            r#""\ud801""#,
            r#""🪨""#,
            "[1]",
            r#"{"a":1}"#,
        ];
        let all: Vec<Vec<u8>> = ordered.iter().map(|v| sortable(v.as_bytes())).collect();
        for w in all.windows(2) {
            assert!(w[0] < w[1], "{w:?}");
            assert!(!w[1].starts_with(&w[0]), "{w:?}");
            assert!(after(&w[0]) <= w[1], "{w:?}");
            let entry = [&w[0][..], b"id"].concat();
            assert_eq!(split(&entry), (&w[0][..], &b"id"[..]));
        }
        assert!(ABSENT < &all[0][..]);
        assert_eq!(sortable(b"-0"), sortable(b"0"));
    }
}
