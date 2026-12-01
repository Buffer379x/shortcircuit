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

/// Bidirectional controls and invisible format characters that a title never needs: they can
/// reorder or hide the text around them where the title is shown. Zero-width joiner and
/// non-joiner stay, because scripts such as Persian and emoji sequences need them, and so do the
/// tag characters of subdivision flags.
pub(crate) fn hidden_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0001}'
    )
}

/// A link title without hidden format characters and surrounding whitespace, or `None` if it is
/// longer than 160 characters or contains a control character.
pub(crate) fn link_title(value: &str) -> Option<String> {
    let value: String = value.chars().filter(|ch| !hidden_format(*ch)).collect();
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
