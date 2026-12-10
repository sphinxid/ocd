//! `Pdf.needsPassword` (`core/src/pdf.ts`, 2.4.6 #68911 #69022): whether a PDF can only be opened with a password.
//!
//! The file is read as Latin-1 text, so each byte is one character and positions are byte offsets.

use md5::Digest;
use std::collections::HashMap;

/// The standard security handler pads every password to 32 bytes with this string, so it also stands for an empty
/// one.
const PADDING: [u8; 32] = [
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08, 0x2e, 0x2e, 0x00, 0xb6,
    0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// A name, with its slash.
    Name(String),
    Number(f64),
    Bool(bool),
    Bytes(Vec<u8>),
    Dict(HashMap<String, Value>),
    Array(Vec<Value>),
    Ref(u64, u64),
    /// Anything the parser doesn't know.
    Undefined,
}

/// Whether the PDF can only be opened with a password. Permissions-only encryption (an empty open password) opens
/// without one, and providers read it, so only the open password counts. A PDF this cannot parse is assumed to open.
pub fn needs_password(bytes: &[u8]) -> bool {
    if find(bytes, b"/Encrypt", 0).is_none() {
        return false;
    }
    let Some(encrypt) = encrypt_dictionary(bytes) else { return false };
    // Public-key handlers open only with the recipient's certificate.
    if let Some(Value::Name(filter)) = encrypt.get("Filter")
        && filter != "/Standard"
    {
        return true;
    }
    let (Some(Value::Number(revision)), Some(Value::Bytes(owner)), Some(Value::Bytes(user))) =
        (encrypt.get("R"), encrypt.get("O"), encrypt.get("U"))
    else {
        return false;
    };
    let revision = *revision;
    if revision >= 5.0 {
        return hardened(sub(user, 32, 40), revision) != sub(user, 0, 32);
    }
    let id = last_value(bytes, "ID", Some(&|value: &Value| matches!(value, Value::Array(items) if matches!(items.first(), Some(Value::Bytes(_))))));
    let first: Vec<u8> = match &id {
        Some(Value::Array(items)) => match items.first() {
            Some(Value::Bytes(first)) => first.clone(),
            _ => vec![],
        },
        _ => vec![],
    };
    let length = match (encrypt.get("V"), encrypt.get("Length")) {
        (Some(Value::Number(v)), _) if *v == 4.0 => 16,
        (_, Some(Value::Number(length))) if revision != 2.0 => (length / 8.0).max(0.0) as usize,
        _ => 5,
    };
    let key = file_key(
        owner,
        encrypt.get("P"),
        &first,
        revision,
        length,
        encrypt.get("EncryptMetadata") != Some(&Value::Bool(false)),
    );
    if revision == 2.0 {
        return rc4(&key, &PADDING) != sub(user, 0, 32);
    }
    let mut check = md5::Md5::new().chain_update(PADDING).chain_update(&first).finalize().to_vec();
    for round in 0..20u8 {
        let key: Vec<u8> = key.iter().map(|byte| byte ^ round).collect();
        check = rc4(&key, &check);
    }
    check != sub(user, 0, 16)
}

/// `Buffer.subarray(start, end)`: clamped to the buffer.
fn sub(bytes: &[u8], start: usize, end: usize) -> &[u8] {
    let end = end.min(bytes.len());
    &bytes[start.min(end)..end]
}

/// JavaScript's `value | 0`.
fn to_int32(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    (value.trunc().rem_euclid(4294967296.0) as u64) as u32 as i32
}

/// Algorithm 2 of ISO 32000-1, for the empty password.
fn file_key(owner: &[u8], permissions: Option<&Value>, id: &[u8], revision: f64, length: usize, metadata: bool) -> Vec<u8> {
    let permissions = match permissions {
        Some(Value::Number(p)) => to_int32(*p),
        _ => 0,
    };
    let mut hash = md5::Md5::new();
    hash.update(PADDING);
    hash.update(sub(owner, 0, 32));
    hash.update(permissions.to_le_bytes());
    hash.update(id);
    if revision >= 4.0 && !metadata {
        hash.update([0xff, 0xff, 0xff, 0xff]);
    }
    let digest = hash.finalize();
    let key = sub(&digest, 0, length).to_vec();
    if revision < 3.0 {
        return key;
    }
    (0..50).fold(key, |previous, _| sub(&md5::Md5::digest(&previous), 0, length).to_vec())
}

/// The AES-256 password hash for the empty password: plain SHA-256 at revision 5, algorithm 2.B of ISO 32000-2 at 6.
fn hardened(salt: &[u8], revision: f64) -> Vec<u8> {
    use cipher::{BlockEncryptMut, KeyIvInit};
    use sha2::Digest as _;
    let mut key = sha2::Sha256::digest(salt).to_vec();
    if revision == 5.0 {
        return key;
    }
    let mut last: i64 = 0;
    let mut round: i64 = 0;
    while round < 64 || last > round - 32 {
        let data = key.repeat(64);
        let encrypted = cbc::Encryptor::<aes::Aes128>::new_from_slices(&key[0..16], &key[16..32])
            .expect("16-byte key and IV")
            .encrypt_padded_vec_mut::<cipher::block_padding::NoPadding>(&data);
        let sum: u32 = encrypted[..16].iter().map(|b| *b as u32).sum();
        key = match sum % 3 {
            0 => sha2::Sha256::digest(&encrypted).to_vec(),
            1 => sha2::Sha384::digest(&encrypted).to_vec(),
            _ => sha2::Sha512::digest(&encrypted).to_vec(),
        };
        last = *encrypted.last().unwrap_or(&0) as i64;
        round += 1;
    }
    key.truncate(32);
    key
}

fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut state: Vec<u8> = (0..=255).collect();
    let mut j = 0usize;
    for i in 0..256 {
        // With an empty key, `key[i % 0]` is `undefined` upstream and the sum is NaN, which `& 255` makes 0.
        j = if key.is_empty() { 0 } else { (j + state[i] as usize + key[i % key.len()] as usize) & 255 };
        state.swap(i, j);
    }
    let (mut i, mut j) = (0usize, 0usize);
    data.iter()
        .map(|byte| {
            i = (i + 1) & 255;
            j = (j + state[i] as usize) & 255;
            state.swap(i, j);
            byte ^ state[(state[i] as usize + state[j] as usize) & 255]
        })
        .collect()
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&at| &haystack[at..at + needle.len()] == needle)
}

/// JavaScript's `\s` over Latin-1 text.
fn js_space(byte: u8) -> bool {
    matches!(byte, 0x09..=0x0d | 0x20 | 0xa0)
}

fn pdf_space(byte: u8) -> bool {
    matches!(byte, 0x00 | 0x09 | 0x0a | 0x0c | 0x0d | 0x20)
}

/// A byte that may continue a token (`[^\0\t\n\f\r ()<>[\]{}/%]`).
fn token_byte(byte: u8) -> bool {
    !pdf_space(byte) && !b"()<>[]{}/%".contains(&byte)
}

/// The newest trailer's /Encrypt entry, either the dictionary itself or a reference to its object. The encryption
/// dictionary is never in an object stream, so the object is found as plain text.
fn encrypt_dictionary(text: &[u8]) -> Option<HashMap<String, Value>> {
    match last_value(text, "Encrypt", None)? {
        Value::Dict(map) => Some(map),
        Value::Ref(reference, generation) => {
            let start = last_object(text, reference, generation)?;
            match parse(text, start)?.0 {
                Value::Dict(map) => Some(map),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The end of the last `(?<![0-9])<ref>\s+<generation>\s+obj(?![A-Za-z0-9])`.
fn last_object(text: &[u8], reference: u64, generation: u64) -> Option<usize> {
    let reference = reference.to_string();
    let generation = generation.to_string();
    let matches_at = |at: usize| -> Option<usize> {
        if at > 0 && text[at - 1].is_ascii_digit() {
            return None;
        }
        let mut pos = at;
        if !text[pos..].starts_with(reference.as_bytes()) {
            return None;
        }
        pos += reference.len();
        let spaces = text[pos..].iter().take_while(|b| js_space(**b)).count();
        if spaces == 0 {
            return None;
        }
        pos += spaces;
        if !text[pos..].starts_with(generation.as_bytes()) {
            return None;
        }
        pos += generation.len();
        let spaces = text[pos..].iter().take_while(|b| js_space(**b)).count();
        if spaces == 0 || !text[pos + spaces..].starts_with(b"obj") {
            return None;
        }
        pos += spaces + 3;
        (!text.get(pos).is_some_and(|b| b.is_ascii_alphanumeric())).then_some(pos)
    };
    (0..text.len()).rev().find_map(matches_at)
}

/// The value after the last `/<key>` (not followed by `[A-Za-z0-9#]`) that `accept` takes, or after the last one.
fn last_value(text: &[u8], key: &str, accept: Option<&dyn Fn(&Value) -> bool>) -> Option<Value> {
    let needle = format!("/{key}");
    let mut at = 0;
    let mut ends = vec![];
    while let Some(found) = find(text, needle.as_bytes(), at) {
        let end = found + needle.len();
        if !text.get(end).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'#') {
            ends.push(end);
        }
        at = end;
    }
    for end in ends.into_iter().rev() {
        let value = parse(text, end).map(|(value, _)| value);
        match accept {
            None => return value,
            Some(accept) => {
                if accept(value.as_ref().unwrap_or(&Value::Undefined)) {
                    return value;
                }
            }
        }
    }
    None
}

/// Reads the PDF object at `start`; names keep their slash, and anything unknown parses as `Undefined`.
fn parse(text: &[u8], start: usize) -> Option<(Value, usize)> {
    let index = skip(text, start);
    let char = *text.get(index)?;
    if text[index..].starts_with(b"<<") {
        let mut map = HashMap::new();
        let mut at = skip(text, index + 2);
        while at < text.len() && !text[at..].starts_with(b">>") {
            let (key, key_end) = parse(text, at)?;
            let Value::Name(key) = key else { return None };
            let (value, value_end) = parse(text, key_end)?;
            map.insert(key[1..].to_string(), value);
            at = skip(text, value_end);
        }
        return Some((Value::Dict(map), at + 2));
    }
    if char == b'<' {
        let end = find(text, b">", index)?;
        let mut hex: Vec<u8> = text[index + 1..end].iter().copied().filter(u8::is_ascii_hexdigit).collect();
        if hex.len() % 2 == 1 {
            hex.push(b'0');
        }
        let bytes = hex.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("00"), 16).unwrap_or(0)).collect();
        return Some((Value::Bytes(bytes), end + 1));
    }
    if char == b'(' {
        return literal(text, index);
    }
    if char == b'[' {
        let mut items = vec![];
        let mut at = skip(text, index + 1);
        while at < text.len() && text[at] != b']' {
            let (item, end) = parse(text, at)?;
            items.push(item);
            at = skip(text, end);
        }
        return Some((Value::Array(items), at + 1));
    }
    let window = &text[index..(index + 256).min(text.len())];
    let slash = usize::from(window.first() == Some(&b'/'));
    let length = slash + window[slash..].iter().take_while(|b| token_byte(**b)).count();
    let token: String = window[..length].iter().map(|b| *b as char).collect();
    let end = index + length;
    if token.starts_with('/') {
        return Some((Value::Name(token), end));
    }
    if token == "true" || token == "false" {
        return Some((Value::Bool(token == "true"), end));
    }
    if !numeric(&token) {
        return if token.is_empty() { None } else { Some((Value::Undefined, end)) };
    }
    if token.bytes().all(|b| b.is_ascii_digit())
        && let Some((generation, length)) = reference(&text[end..(end + 32).min(text.len())])
    {
        return Some((Value::Ref(token.parse().unwrap_or(0), generation), end + length));
    }
    Some((Value::Number(token.parse::<f64>().unwrap_or_else(|_| format!("{token}0").parse().unwrap_or(f64::NAN))), end))
}

/// `^[+-]?(\d+\.?\d*|\.\d+)$`
fn numeric(token: &str) -> bool {
    let body = token.strip_prefix(['+', '-']).unwrap_or(token);
    let (whole, fraction) = match body.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (body, None),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    match fraction {
        None => !whole.is_empty() && digits(whole),
        Some(fraction) => digits(whole) && digits(fraction) && (!whole.is_empty() || !fraction.is_empty()),
    }
}

/// `^\s+(\d+)\s+R(?![^\0\t\n\f\r ()<>[\]{}/%])`: the generation and the matched length of an indirect reference.
fn reference(window: &[u8]) -> Option<(u64, usize)> {
    let mut at = window.iter().take_while(|b| js_space(**b)).count();
    if at == 0 {
        return None;
    }
    let digits = window[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let generation = std::str::from_utf8(&window[at..at + digits]).ok()?.parse().ok()?;
    at += digits;
    let spaces = window[at..].iter().take_while(|b| js_space(**b)).count();
    if spaces == 0 || window.get(at + spaces) != Some(&b'R') {
        return None;
    }
    at += spaces + 1;
    if window.get(at).is_some_and(|b| token_byte(*b)) {
        return None;
    }
    Some((generation, at))
}

fn literal(text: &[u8], start: usize) -> Option<(Value, usize)> {
    let mut bytes = vec![];
    let mut depth = 1;
    let mut at = start + 1;
    while at < text.len() {
        let char = text[at];
        if char == b')' {
            depth -= 1;
            if depth == 0 {
                return Some((Value::Bytes(bytes), at + 1));
            }
        }
        if char == b'(' {
            depth += 1;
        }
        if char != b'\\' {
            bytes.push(char);
            at += 1;
            continue;
        }
        at += 1;
        let next = *text.get(at)?;
        let octal = text[at..(at + 3).min(text.len())].iter().take_while(|b| (b'0'..=b'7').contains(*b)).count();
        if octal > 0 {
            let value = text[at..at + octal].iter().fold(0u32, |acc, b| acc * 8 + (b - b'0') as u32);
            bytes.push((value & 255) as u8);
            at += octal;
            continue;
        }
        if next == b'\r' && text.get(at + 1) == Some(&b'\n') {
            at += 1;
        }
        if next == b'\r' || next == b'\n' {
            at += 1;
            continue;
        }
        bytes.push(match next {
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'b' => 8,
            b'f' => 12,
            other => other,
        });
        at += 1;
    }
    None
}

fn skip(text: &[u8], start: usize) -> usize {
    let mut at = start;
    while at < text.len() {
        if pdf_space(text[at]) {
            at += 1;
            continue;
        }
        if text[at] != b'%' {
            return at;
        }
        while at < text.len() && text[at] != b'\n' && text[at] != b'\r' {
            at += 1;
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    // Generated with pypdf (upstream's fixtures): `-owner` files have only an owner password (permissions-only),
    // `-user` files need "secret" to open. RC4-40 is revision 2, RC4-128 revision 3, AES-128 revision 4 and AES-256
    // revisions 5 and 6.
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf").join(format!("{name}.pdf"))).unwrap()
    }

    fn latin1(bytes: &[u8]) -> String {
        bytes.iter().map(|b| *b as char).collect()
    }

    fn bytes(text: &str) -> Vec<u8> {
        text.chars().map(|c| c as u32 as u8).collect()
    }

    /// pdf.test.ts: "opens %s without a password" and "needs a password for %s".
    #[test]
    fn needs_a_password_only_for_an_open_password() {
        for name in ["plain", "owner-rc40", "owner-rc4", "owner-aes128", "owner-aes256-r5", "owner-aes256"] {
            assert!(!needs_password(&fixture(name)), "{name}");
        }
        for name in ["user-rc40", "user-rc4", "user-aes128", "user-aes256-r5", "user-aes256"] {
            assert!(needs_password(&fixture(name)), "{name}");
        }
    }

    /// pdf.test.ts: "reads the password hashes from literal strings".
    #[test]
    fn reads_the_password_hashes_from_literal_strings() {
        let literal = |raw: &[u8]| {
            let mut out = String::from("(");
            for byte in raw {
                match *byte {
                    0x28 | 0x29 | 0x5c => {
                        out.push('\\');
                        out.push(*byte as char);
                    }
                    0x20..=0x7e => out.push(*byte as char),
                    other => out.push_str(&format!("\\{other:03o}")),
                }
            }
            out.push(')');
            out
        };
        let pattern = regex::Regex::new(r"/([OU]) <([0-9a-f]+)>").unwrap();
        let rewrite = |name: &str| {
            let text = latin1(&fixture(name));
            let replaced = pattern.replace_all(&text, |caps: &regex::Captures| {
                let raw: Vec<u8> = (0..caps[2].len()).step_by(2).map(|i| u8::from_str_radix(&caps[2][i..i + 2], 16).unwrap()).collect();
                format!("/{} {}", &caps[1], literal(&raw))
            });
            bytes(&replaced)
        };
        assert!(!needs_password(&rewrite("owner-rc4")));
        assert!(needs_password(&rewrite("user-rc4")));
    }

    /// pdf.test.ts: "needs a password for public-key encryption".
    #[test]
    fn needs_a_password_for_public_key_encryption() {
        let pdf = latin1(&fixture("owner-rc4")).replacen("/Standard", "/Adobe.PubSec", 1);
        assert!(needs_password(&bytes(&pdf)));
    }

    /// pdf.test.ts: "leaves a PDF whose encryption dictionary it cannot find to the provider".
    #[test]
    fn leaves_a_pdf_whose_encryption_dictionary_it_cannot_find_to_the_provider() {
        let pdf = "%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R/Encrypt 3 0 R>>\n%%EOF\n";
        assert!(!needs_password(pdf.as_bytes()));
        assert!(!needs_password(b"%PDF-1.4\nno encryption here"));
    }

    /// pdf.test.ts (2.4.6, #69022): "ignores non-array /ID entries after the trailer".
    #[test]
    fn ignores_non_array_id_entries_after_the_trailer() {
        let pdf = [fixture("owner-aes128"), b"\n99 0 obj\n<< /Type /StructElem /S /P /ID (elem-1) >>\nendobj\n".to_vec()].concat();
        assert!(!needs_password(&pdf));
    }

    #[test]
    fn helpers() {
        assert_eq!(to_int32(4294963392.0), -3904);
        assert_eq!(to_int32(-3904.0), -3904);
        assert!(numeric("12") && numeric("-1.5") && numeric(".5") && numeric("3.") && !numeric(".") && !numeric("") && !numeric("1e3"));
        assert_eq!(reference(b" 0 R/"), Some((0, 4)));
        assert_eq!(reference(b" 0 Rx"), None);
    }
}
