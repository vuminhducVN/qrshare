pub mod capture;
pub mod color;
pub mod config;
pub mod crypto;
pub mod h264;
pub mod host;
pub mod input;
pub mod protocol;
pub mod signaling;
pub mod stun;
pub mod transport;
pub mod upnp;
pub mod viewer;
pub mod viewer_win;

/// Parses clipboard strings in any common format into `(Option<id9>, Option<password>)`:
/// - `"QR Share Remote ID: 362 099 574 | Pass: 135249"`
/// - `"VoltDesk ID: 362 099 574 | Pass: 135249"`
/// - `"362 099 574\n135249"` or `"362099574 / 135249"` or `"362 099 574 135249"`
/// - `"362 099 574"` (ID only) or `"135249"` (password only)
pub fn parse_smart_credentials(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }

    let lower = trimmed.to_ascii_lowercase();
    let explicit_pass = ["pass:", "password:", "mk:", "mật khẩu:"]
        .iter()
        .find_map(|tag| {
            lower.find(tag).map(|idx| {
                let after = &trimmed[idx + tag.len()..];
                after
                    .split(|c: char| c.is_whitespace() || c == '|' || c == ',' || c == ';')
                    .find(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
        })
        .flatten();

    let mut id_digits = String::new();
    let mut id_end_byte = 0usize;
    for (byte_idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() {
            id_digits.push(ch);
            if id_digits.len() == 9 {
                id_end_byte = byte_idx + ch.len_utf8();
                break;
            }
        } else if !id_digits.is_empty() && ch != ' ' && ch != '-' && ch != '_' {
            if id_digits.len() < 9 {
                id_digits.clear();
            }
        }
    }

    if id_digits.len() == 9 {
        let pass = explicit_pass.or_else(|| {
            let rest = trimmed[id_end_byte..].trim();
            rest.split(|c: char| c.is_whitespace() || c == '|' || c == '/' || c == ',' || c == ';')
                .map(|t| t.trim_matches(|c: char| c == ':' || c == '-'))
                .find(|t| {
                    t.len() >= 4
                        && !t.eq_ignore_ascii_case("pass")
                        && !t.eq_ignore_ascii_case("password")
                        && !t.eq_ignore_ascii_case("mk")
                })
                .map(|s| s.to_string())
        });
        return (Some(id_digits), pass);
    }

    if explicit_pass.is_some() {
        return (None, explicit_pass);
    }

    if trimmed.len() >= 4 && trimmed.len() <= 32 && !trimmed.contains(char::is_whitespace) {
        return (None, Some(trimmed.to_string()));
    }

    (None, None)
}
