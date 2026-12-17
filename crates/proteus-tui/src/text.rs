pub(crate) fn printable(raw: &str) -> String {
    render::<false>(raw, 0)
}

pub(crate) fn printable_prefix(raw: &str, characters: usize) -> String {
    render::<true>(raw, characters)
}

fn render<const BOUNDED: bool>(raw: &str, mut remaining: usize) -> String {
    let capacity = if BOUNDED {
        raw.len().min(remaining.saturating_mul(4))
    } else {
        raw.len()
    };
    let mut out = String::with_capacity(capacity);
    if BOUNDED && remaining == 0 {
        return out;
    }
    for ch in raw.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => {
                if BOUNDED && remaining < 4 {
                    out.push_str(&"    "[..remaining]);
                    break;
                }
                out.push_str("    ");
                if BOUNDED {
                    remaining -= 3;
                }
            }
            '\r' => continue,
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => out.push('�'),
            _ if ch.is_control() => out.push('�'),
            _ => out.push(ch),
        }
        if BOUNDED {
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    out
}
