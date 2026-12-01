use std::{
    net::{IpAddr, Ipv6Addr},
    sync::Arc,
};

use axum::http::{HeaderMap, Uri, header::HOST, uri::Authority};
use url::Url;

#[derive(Clone)]
pub struct PublicHosts(Arc<[String]>);

impl PublicHosts {
    pub fn parse(values: &str) -> Result<Self, &'static str> {
        let mut hosts = Vec::new();
        for value in values.split(',') {
            let host = normalize_host(value.trim()).ok_or("invalid PUBLIC_HOSTS entry")?;
            if !hosts.contains(&host) {
                hosts.push(host);
            }
            if hosts.len() > 32 {
                return Err("too many PUBLIC_HOSTS entries");
            }
        }
        Ok(Self(hosts.into()))
    }

    pub(crate) fn all(&self) -> &[String] {
        &self.0
    }

    pub(crate) fn contains(&self, host: &str) -> bool {
        self.0.iter().any(|configured| configured == host)
    }
}

pub(crate) fn normalize_host(value: &str) -> Option<String> {
    if let Some(address) = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        let address: Ipv6Addr = address.parse().ok()?;
        return Some(format!("[{address}]"));
    }

    if let Ok(IpAddr::V4(address)) = value.parse() {
        return Some(address.to_string());
    }

    let name = value.strip_suffix('.').unwrap_or(value);
    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    valid.then(|| name.to_ascii_lowercase())
}

fn request_authority(value: &str) -> Option<(String, Option<u16>)> {
    if value.contains('@') {
        return None;
    }
    let authority: Authority = value.parse().ok()?;
    let host = authority.host();
    let suffix = authority.as_str().strip_prefix(host)?;
    let port = if suffix.is_empty() {
        None
    } else {
        Some(authority.port_u16()?)
    };
    Some((normalize_host(host)?, port))
}

pub(crate) fn request_host(uri: &Uri, headers: &HeaderMap) -> Option<String> {
    request_host_port(uri, headers).map(|(host, _)| host)
}

pub(crate) fn request_host_port(uri: &Uri, headers: &HeaderMap) -> Option<(String, Option<u16>)> {
    let mut values = headers.get_all(HOST).iter();
    let header = values.next();
    if values.next().is_some() {
        return None;
    }
    let header = match header {
        Some(header) => Some(request_authority(header.to_str().ok()?)?),
        None => None,
    };
    if let Some(authority) = uri.authority() {
        let uri_host = request_authority(authority.as_str())?;
        if header.is_some_and(|header| header != uri_host) {
            return None;
        }
        return Some(uri_host);
    }
    header
}

pub(crate) fn valid_slug(slug: &str) -> bool {
    slug.len() <= 200
        && slug.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

/// Bidirectional controls, invisible format characters, and fillers that render as blank space
/// that a title never needs: they can reorder or hide the text around them where the title is
/// shown. Zero-width joiner and non-joiner stay, because scripts such as Persian and emoji
/// sequences need them, and so do variation selectors and the tag characters of subdivision
/// flags.
pub(crate) fn hidden_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
    )
}

/// A link title without hidden format characters and surrounding whitespace, or `None` if it is
/// longer than 160 characters or contains a control character. Line and paragraph separators
/// become spaces, because a title is one line.
pub(crate) fn link_title(value: &str) -> Option<String> {
    let value: String = value
        .chars()
        .filter(|ch| !hidden_format(*ch))
        .map(|ch| match ch {
            '\u{2028}' | '\u{2029}' => ' ',
            ch => ch,
        })
        .collect();
    let value = value.trim();
    (value.chars().count() <= 160 && !value.chars().any(char::is_control)).then(|| value.to_owned())
}

pub(crate) fn plain_description(value: &str) -> Option<&str> {
    let value = value.trim();
    (value.chars().count() <= 500 && !value.chars().any(|ch| ch != '\n' && ch.is_control()))
        .then_some(value)
}

pub(crate) fn tag_name(value: &str) -> Option<&str> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.chars().count() <= 40
        && !value.contains(',')
        && !value.chars().any(char::is_control);
    valid.then_some(value)
}

pub(crate) fn link_tags(values: Vec<String>) -> Option<Vec<String>> {
    if values.len() > 20 {
        return None;
    }
    let mut checked = values
        .into_iter()
        .map(|tag| tag_name(&tag).map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    checked.sort_unstable();
    checked.dedup();
    Some(checked)
}

pub(crate) fn valid_target(value: &str) -> bool {
    if value.len() > 4096
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte))
    {
        return false;
    }
    let Some((_, after_scheme)) = value.split_once("://") else {
        return false;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }

    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%'
            && !(bytes.next().is_some_and(|byte| byte.is_ascii_hexdigit())
                && bytes.next().is_some_and(|byte| byte.is_ascii_hexdigit()))
        {
            return false;
        }
    }

    Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Characters that titles must keep although they are invisible or join others.
    const KEPT: [char; 6] = [
        '\u{200C}',
        '\u{200D}',
        '\u{FE0F}',
        '\u{E0067}',
        '\u{E007F}',
        '\u{20E3}',
    ];

    const BLANK_LETTERS: [char; 6] = [
        '\u{115F}', '\u{1160}', '\u{17B4}', '\u{17B5}', '\u{3164}', '\u{FFA0}',
    ];

    #[test]
    fn every_hidden_character_is_removed_and_no_visible_one() {
        let mut hidden = 0;
        for ch in (0..=0x10_FFFF).filter_map(char::from_u32) {
            if !hidden_format(ch) {
                continue;
            }
            hidden += 1;
            // Nothing a reader can see or a script needs is in the set. The Hangul and Khmer
            // fillers are letters by category but render as blank space.
            assert!(
                !ch.is_alphanumeric() || BLANK_LETTERS.contains(&ch),
                "{:04X}",
                ch as u32
            );
            assert!(!ch.is_whitespace(), "{:04X}", ch as u32);
            assert!(!ch.is_control(), "{:04X}", ch as u32);
            assert!(!KEPT.contains(&ch), "{:04X}", ch as u32);
            assert_eq!(
                link_title(&format!(" A{ch}B{ch} ")).as_deref(),
                Some("AB"),
                "{:04X}",
                ch as u32
            );
        }
        assert!(hidden > 60, "{hidden}");
        for ch in BLANK_LETTERS.into_iter().chain([
            '\u{180E}',
            '\u{0600}',
            '\u{0605}',
            '\u{13430}',
            '\u{1343F}',
        ]) {
            assert!(hidden_format(ch), "{:04X}", ch as u32);
        }
    }

    #[test]
    fn joiners_and_emoji_sequences_stay_intact() {
        for title in [
            // Family: man, ZWJ, woman, ZWJ, girl.
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            // The flag of England: black flag, tag letters, cancel tag.
            "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}",
            // Keycap one and a heart with an emoji variation selector.
            "1\u{FE0F}\u{20E3} \u{2764}\u{FE0F}",
            // Persian with a zero-width non-joiner.
            "\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}",
        ] {
            assert_eq!(link_title(title).as_deref(), Some(title));
        }
        assert_eq!(
            link_title("Line\u{2028}break\u{2029}").as_deref(),
            Some("Line break")
        );
    }

    #[test]
    fn titles_keep_visible_text_in_order_for_generated_input() {
        // A fixed xorshift sequence over a pool of hidden, kept, and ordinary characters.
        let pool: Vec<char> = (0..=0x10_FFFF)
            .filter_map(char::from_u32)
            .filter(|ch| hidden_format(*ch))
            .chain(KEPT)
            .chain("aZ09 -\u{00E9}\u{05D0}\u{0627}\u{4E2D}\u{1F600}\u{202F}".chars())
            .collect();
        let mut state: u64 = 0x5EED_1100_F2F2_0001;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2_000 {
            let length = (next() % 40) as usize;
            let input: String = (0..length)
                .map(|_| pool[(next() % pool.len() as u64) as usize])
                .collect();
            let title = link_title(&input).expect("generated input has no control character");
            assert!(!title.chars().any(hidden_format), "{input:?}");
            assert_eq!(link_title(&title).as_deref(), Some(title.as_str()));
            let visible = |text: &str| -> String {
                text.chars()
                    .filter(|ch| !hidden_format(*ch) && !ch.is_whitespace())
                    .collect()
            };
            assert_eq!(visible(&title), visible(&input), "{input:?}");
        }
    }
}
