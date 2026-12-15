//! Packages Lua source into the simulation sandbox's Lua interpreter guest.

pub const MAX_SOURCE_BYTES: usize = 65_536;
const TEMPLATE: &[u8] = include_bytes!("../../../wasm-ext/lua/rules.wasm");
const MARKER: &[u8; 24] = b"VERA20K_LUA_SOURCE_V1!!\0";

pub fn package(source: &[u8]) -> Result<Vec<u8>, String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!("rules.lua exceeds {MAX_SOURCE_BYTES} bytes"));
    }
    let text = std::str::from_utf8(source).map_err(|_| "rules.lua must be UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err("rules.lua is empty".into());
    }
    review_order(text, |line, token| {
        log::warn!(
            "Lua sync review rules.lua:{line}: {token} iteration order is unspecified. Sort keys before state changes or random draws."
        );
    });
    let mut offsets = TEMPLATE
        .windows(MARKER.len())
        .enumerate()
        .filter_map(|(offset, bytes)| (bytes == MARKER).then_some(offset + MARKER.len()));
    let start = offsets.next().ok_or("Lua guest has no source slot")?;
    if offsets.next().is_some() {
        return Err("Lua guest has duplicate source slots".into());
    }
    let mut bytes = TEMPLATE.to_vec();
    let (length, slot) = bytes
        .get_mut(start..start + 4 + MAX_SOURCE_BYTES)
        .ok_or("Lua guest source slot is truncated")?
        .split_at_mut(4);
    if length != [0; 4] || slot.iter().any(|&byte| byte != b'Z') {
        return Err("Lua guest source slot is malformed".into());
    }
    length.copy_from_slice(&(text.len() as u32).to_le_bytes());
    slot.fill(0);
    slot[..text.len()].copy_from_slice(text.as_bytes());
    Ok(bytes)
}

// Warn at packaging, never alter the module or reject a valid mod. This is a
// lexical review aid, not a proof that unordered iteration affects the match.
fn review_order(text: &str, mut warn: impl FnMut(usize, &str)) {
    fn long_string(b: &[u8]) -> Option<usize> {
        if b.first() != Some(&b'[') {
            return None;
        }
        let eq = b[1..].iter().take_while(|&&c| c == b'=').count();
        if b.get(eq + 1) != Some(&b'[') {
            return None;
        }
        let mut i = eq + 2;
        while i < b.len() {
            if b[i] == b']' {
                let n = b[i + 1..].iter().take_while(|&&c| c == b'=').count();
                if n == eq && b.get(i + n + 1) == Some(&b']') {
                    return Some(i + n + 2);
                }
                i += n;
            }
            i += 1;
        }
        Some(b.len())
    }
    let mut b = text.as_bytes();
    let mut line = 1;
    let mut count = 0;
    while let Some(&c) = b.first() {
        let n = if b.starts_with(b"--") {
            2 + long_string(&b[2..])
                .unwrap_or_else(|| b[2..].iter().take_while(|&&v| v != b'\n').count())
        } else if matches!(c, b'"' | b'\'') {
            let mut i = 1;
            while i < b.len() {
                let v = b[i];
                i += 1;
                if v == c {
                    break;
                }
                if v == b'\\' && i < b.len() {
                    i += 1;
                }
            }
            i
        } else if c == b'[' {
            long_string(b).unwrap_or(1)
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let n = b
                .iter()
                .take_while(|&&v| v.is_ascii_alphanumeric() || v == b'_')
                .count();
            let name = &b[..n];
            if matches!(name, b"pairs" | b"next") {
                warn(line, if name == b"pairs" { "pairs" } else { "next" });
                count += 1;
                if count == 8 {
                    break;
                }
            }
            n
        } else {
            1
        };
        line += b[..n].iter().filter(|&&v| v == b'\n').count();
        b = &b[n..];
    }
}

#[cfg(all(test, tests_map))]
mod order_tests {
    #[test]
    fn ignores_comments_literals_and_ipairs() {
        let mut hits = vec![];
        super::review_order(
            "-- pairs\n--[=[next\npairs]=]\n'next' [==[pairs]==] ipairs(x)\nfor k in pairs(t) do end\nfor k in next,t do end",
            |line, token| hits.push((line, token.to_owned())),
        );
        assert_eq!(hits, [(5, "pairs".to_owned()), (6, "next".to_owned())]);
    }
}
