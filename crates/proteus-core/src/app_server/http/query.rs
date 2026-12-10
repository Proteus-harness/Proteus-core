//! Lexical decoding and validation of HTTP query parameters.
//! Routing, session ownership and token authorization stay with their callers.
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};

pub(super) fn query_path(query: Option<&str>) -> Result<String> {
    Ok(query_param(query, Some("path"))?.unwrap_or_default())
}

/// The single optional parameter `name` of a workspace query; any other key
/// except addressing and auth is rejected.
pub(super) fn query_param(query: Option<&str>, name: Option<&str>) -> Result<Option<String>> {
    match name {
        Some(name) => Ok(query_params(query, [name])?.into_iter().next().flatten()),
        None => query_params(query, []).map(|_| None),
    }
}

/// Optional parameters `names` of a workspace query, each at most once.
pub(super) fn query_params<const N: usize>(
    query: Option<&str>,
    names: [&str; N],
) -> Result<[Option<String>; N]> {
    query_params_for(query, names, "query")
}

/// Same validation for the search route, retaining its historical error label.
pub(super) fn query_params_for<const N: usize>(
    query: Option<&str>,
    names: [&str; N],
    context: &str,
) -> Result<[Option<String>; N]> {
    let mut found = [const { None }; N];
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|s| !s.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if matches!(key, "session_dir" | "token") {
            continue;
        }
        match names.iter().position(|name| *name == key) {
            Some(index) if found[index].is_none() => {
                found[index] = Some(percent_decode_query_value(value)?)
            }
            _ => bail!("unknown or duplicate workspace {context} parameter: {key}"),
        }
    }
    Ok(found)
}

pub(super) fn required_session_query(query: Option<&str>) -> Result<PathBuf> {
    let mut session_dir = None;
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|part| !part.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "session_dir" {
            if session_dir.is_some() {
                return Err(anyhow!("duplicate session_dir query parameter"));
            }
            let path = PathBuf::from(percent_decode_query_value(value)?);
            if !path.is_absolute() {
                return Err(anyhow!("session_dir must be an absolute path"));
            }
            session_dir = Some(path);
        }
    }
    session_dir.ok_or_else(|| anyhow!("missing required session_dir query parameter"))
}

pub(super) fn percent_decode_query_value(value: &str) -> Result<String> {
    // Only percent escapes can produce bytes that need UTF-8 validation.
    if value.as_bytes().contains(&b'%') {
        decode_percent_escapes(value)
    } else {
        Ok(value.replace('+', " "))
    }
}

// Keep the byte decoder off the common form-value path.
#[inline(never)]
fn decode_percent_escapes(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                } else {
                    decoded.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(anyhow::Error::from)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_query_preserves_plain_text_spaces_and_percent_escapes() {
        for (query, expected) in [
            ("папка/файл.rs", "папка/файл.rs"),
            ("папка/a+b%2Bc", "папка/a b+c"),
            ("папка/%D1%82", "папка/т"),
            ("a%z+%", "a%z %"),
            ("", ""),
        ] {
            assert_eq!(percent_decode_query_value(query).unwrap(), expected);
        }
        assert!(percent_decode_query_value("папка/%FF").is_err());
    }
}
