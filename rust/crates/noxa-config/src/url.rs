//! Go-compatible `net/url` subset for config URL validation, query parsing,
//! and credential redaction.

use std::collections::BTreeMap;
use std::fmt::Write as _;

#[derive(Debug, Clone, Default)]
pub(crate) struct GoUrl {
    pub scheme: String,
    pub opaque: String,
    pub user: Option<(String, Option<String>)>,
    pub host: String,
    pub path: String,
    pub raw_path: String,
    pub force_query: bool,
    pub raw_query: String,
    pub fragment: String,
}

impl GoUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("net/url: invalid control character in URL".to_string());
        }
        let (before_frag, fragment) = match raw.split_once('#') {
            Some((a, b)) => (a, unescape(b, EscapeMode::Path)?),
            None => (raw, String::new()),
        };

        let mut u = GoUrl {
            fragment,
            ..GoUrl::default()
        };

        let (scheme, rest) = get_scheme(before_frag)?;
        u.scheme = scheme.to_ascii_lowercase();

        let (rest, raw_query, force_query) = match rest.split_once('?') {
            Some((a, b)) => (a, b.to_string(), b.is_empty()),
            None => (rest, String::new(), false),
        };
        u.raw_query = raw_query;
        u.force_query = force_query;

        if !u.scheme.is_empty() && !rest.starts_with('/') {
            u.opaque = rest.to_string();
            return Ok(u);
        }

        if let Some(after_slashes) = rest.strip_prefix("//") {
            let (authority, path_part) = match after_slashes.find('/') {
                Some(idx) => (&after_slashes[..idx], &after_slashes[idx..]),
                None => (after_slashes, ""),
            };
            let (user, host) = parse_authority(authority)?;
            u.user = user;
            u.host = host;
            set_path(&mut u, path_part)?;
        } else {
            set_path(&mut u, rest)?;
        }

        Ok(u)
    }

    pub fn hostname(&self) -> &str {
        strip_port(&self.host)
    }

    pub fn port(&self) -> &str {
        port_only(&self.host)
    }

    pub fn query(&self) -> BTreeMap<String, Vec<String>> {
        parse_query(&self.raw_query).0
    }

    /// Reconstructs the URL string following Go's `(*url.URL).String()`.
    pub fn to_url_string(&self) -> String {
        let mut out = String::new();
        if !self.scheme.is_empty() {
            out.push_str(&self.scheme);
            out.push(':');
        }
        if !self.opaque.is_empty() {
            out.push_str(&self.opaque);
        } else {
            if self.user.is_some() || !self.host.is_empty() {
                out.push_str("//");
                if let Some((ref user, ref pass)) = self.user {
                    out.push_str(&escape(user, EscapeMode::UserPassword));
                    if let Some(p) = pass {
                        out.push(':');
                        out.push_str(&escape(p, EscapeMode::UserPassword));
                    }
                    out.push('@');
                }
                if !self.host.is_empty() {
                    out.push_str(&escape(&self.host, EscapeMode::Host));
                }
            }
            let escaped = self.escaped_path();
            if !escaped.is_empty() && !escaped.starts_with('/') && !self.host.is_empty() {
                out.push('/');
            }
            out.push_str(&escaped);
        }
        if self.force_query || !self.raw_query.is_empty() {
            out.push('?');
            out.push_str(&self.raw_query);
        }
        if !self.fragment.is_empty() {
            out.push('#');
            out.push_str(&escape(&self.fragment, EscapeMode::Fragment));
        }
        out
    }

    fn escaped_path(&self) -> String {
        if !self.raw_path.is_empty()
            && valid_encoded(&self.raw_path, EscapeMode::Path)
            && unescape(&self.raw_path, EscapeMode::Path).ok().as_deref() == Some(&self.path)
        {
            return self.raw_path.clone();
        }
        if self.path == "*" {
            return "*".to_string();
        }
        escape(&self.path, EscapeMode::Path)
    }
}

fn get_scheme(raw: &str) -> Result<(&str, &str), String> {
    let bytes = raw.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_alphabetic() {
            continue;
        }
        if b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.') {
            if i == 0 {
                return Ok(("", raw));
            }
            continue;
        }
        if b == b':' {
            if i == 0 {
                return Err("missing protocol scheme".to_string());
            }
            return Ok((&raw[..i], &raw[i + 1..]));
        }
        return Ok(("", raw));
    }
    Ok(("", raw))
}

type ParsedAuthority = (Option<(String, Option<String>)>, String);

fn parse_authority(authority: &str) -> Result<ParsedAuthority, String> {
    let Some(at) = authority.rfind('@') else {
        let host = parse_host(authority)?;
        return Ok((None, host));
    };
    let userinfo = &authority[..at];
    let host_raw = &authority[at + 1..];
    let host = parse_host(host_raw)?;
    if !valid_userinfo(userinfo) {
        return Err("net/url: invalid userinfo".to_string());
    }
    let user = if let Some((u, p)) = userinfo.split_once(':') {
        let u = unescape(u, EscapeMode::UserPassword)?;
        let p = unescape(p, EscapeMode::UserPassword)?;
        Some((u, Some(p)))
    } else {
        let u = unescape(userinfo, EscapeMode::UserPassword)?;
        Some((u, None))
    };
    Ok((user, host))
}

fn valid_userinfo(s: &str) -> bool {
    s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b':'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'%'
                    | b'@'
            )
    })
}

fn parse_host(host: &str) -> Result<String, String> {
    if host.starts_with('[') {
        let Some(end) = host.rfind(']') else {
            return Err("missing ']' in host".to_string());
        };
        let colon_port = &host[end + 1..];
        if !valid_optional_port(colon_port) {
            return Err(format!("invalid port {colon_port:?} after host"));
        }
        let inner = &host[1..end];
        if let Some(zone_idx) = inner.find("%25") {
            let host1 = unescape(&host[..1 + zone_idx], EscapeMode::Host)?;
            let host2 = unescape(&host[1 + zone_idx..end], EscapeMode::Zone)?;
            let host3 = unescape(&host[end..], EscapeMode::Host)?;
            return Ok(format!("{host1}{host2}{host3}"));
        }
    } else if let Some(colon) = host.rfind(':') {
        let colon_port = &host[colon..];
        if !valid_optional_port(colon_port) {
            return Err(format!("invalid port {colon_port:?} after host"));
        }
    }
    unescape(host, EscapeMode::Host)
}

fn valid_optional_port(port: &str) -> bool {
    if port.is_empty() {
        return true;
    }
    let Some(digits) = port.strip_prefix(':') else {
        return false;
    };
    digits.bytes().all(|b| b.is_ascii_digit())
}

fn set_path(u: &mut GoUrl, raw_path: &str) -> Result<(), String> {
    let decoded = unescape(raw_path, EscapeMode::Path)?;
    u.path = decoded;
    if escape(&u.path, EscapeMode::Path) == raw_path {
        u.raw_path.clear();
    } else {
        u.raw_path = raw_path.to_string();
    }
    Ok(())
}

fn strip_port(hostport: &str) -> &str {
    let Some(colon) = hostport.find(':') else {
        return hostport;
    };
    if let Some(end) = hostport.find(']') {
        return hostport[..end]
            .strip_prefix('[')
            .unwrap_or(&hostport[..end]);
    }
    &hostport[..colon]
}

fn port_only(hostport: &str) -> &str {
    let Some(colon) = hostport.rfind(':') else {
        return "";
    };
    if let Some(end) = hostport.find(']') {
        return hostport[end + 1..]
            .strip_prefix(':')
            .unwrap_or(&hostport[end + 1..]);
    }
    &hostport[colon + 1..]
}

pub(crate) fn parse_query(raw: &str) -> (BTreeMap<String, Vec<String>>, Option<String>) {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut err: Option<String> = None;
    let mut rest = raw;
    while !rest.is_empty() {
        let (part, next) = match rest.split_once('&') {
            Some((a, b)) => (a, b),
            None => (rest, ""),
        };
        rest = next;
        if part.contains(';') {
            if err.is_none() {
                err = Some("invalid semicolon separator in query".to_string());
            }
            continue;
        }
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let key = match unescape(k, EscapeMode::QueryComponent) {
            Ok(s) => s,
            Err(e) => {
                if err.is_none() {
                    err = Some(e);
                }
                continue;
            }
        };
        let value = match unescape(v, EscapeMode::QueryComponent) {
            Ok(s) => s,
            Err(e) => {
                if err.is_none() {
                    err = Some(e);
                }
                continue;
            }
        };
        map.entry(key).or_default().push(value);
    }
    (map, err)
}

pub(crate) fn encode_query(values: &BTreeMap<String, Vec<String>>) -> String {
    let mut out = String::new();
    for (k, vs) in values {
        let ek = escape(k, EscapeMode::QueryComponent);
        for v in vs {
            if !out.is_empty() {
                out.push('&');
            }
            out.push_str(&ek);
            out.push('=');
            out.push_str(&escape(v, EscapeMode::QueryComponent));
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscapeMode {
    Path,
    Host,
    Zone,
    UserPassword,
    QueryComponent,
    Fragment,
}

fn should_escape(c: u8, mode: EscapeMode) -> bool {
    if c.is_ascii_alphanumeric() {
        return false;
    }
    if matches!(mode, EscapeMode::Host | EscapeMode::Zone)
        && matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b'"'
        )
    {
        return false;
    }
    match c {
        b'-' | b'_' | b'.' | b'~' => return false,
        b'$' | b'&' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'?' | b'@' => match mode {
            EscapeMode::Path => return c == b'?',
            EscapeMode::UserPassword => {
                return matches!(c, b'@' | b'/' | b'?' | b':');
            }
            EscapeMode::QueryComponent => return true,
            EscapeMode::Fragment => return false,
            EscapeMode::Host | EscapeMode::Zone => {}
        },
        _ => {}
    }
    true
}

fn escape(s: &str, mode: EscapeMode) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b == b' ' && mode == EscapeMode::QueryComponent {
            out.push('+');
        } else if should_escape(b, mode) {
            let _ = write!(out, "%{b:02X}");
        } else {
            out.push(b as char);
        }
    }
    out
}

fn unescape(s: &str, mode: EscapeMode) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    let end = (i + 3).min(bytes.len());
                    return Err(format!("invalid URL escape {:?}", &s[i..end]));
                }
                if mode == EscapeMode::Host && unhex(bytes[i + 1]) < 8 && &s[i..i + 3] != "%25" {
                    return Err(format!("invalid URL escape {:?}", &s[i..i + 3]));
                }
                let val = (unhex(bytes[i + 1]) << 4) | unhex(bytes[i + 2]);
                out.push(val);
                i += 3;
            }
            b'+' if mode == EscapeMode::QueryComponent => {
                out.push(b' ');
                i += 1;
            }
            b => {
                if matches!(mode, EscapeMode::Host | EscapeMode::Zone)
                    && b < 0x80
                    && should_escape(b, mode)
                {
                    return Err(format!("invalid character {:?} in host name", b as char));
                }
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn unhex(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    }
}

fn valid_encoded(s: &str, mode: EscapeMode) -> bool {
    for &b in s.as_bytes() {
        if matches!(
            b,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b'"'
        ) {
            continue;
        }
        if b != b'%' && should_escape(b, mode) {
            return false;
        }
    }
    true
}
