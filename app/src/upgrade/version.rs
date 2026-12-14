//! Natural ordering for tool and conda versions, including pre-release suffixes.
use std::cmp::Ordering;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Token {
    Pre(i8),
    Text(String),
    Number(u64),
    Post,
}

fn tokens(s: &str) -> Vec<Token> {
    let mut s = s.trim();
    if let Some((_, v)) = s.rsplit_once("-v").or_else(|| s.rsplit_once("_v"))
        && v.starts_with(|c: char| c.is_ascii_digit())
    {
        s = v;
    }
    s = s.strip_prefix('v').unwrap_or(s);
    let mut out = Vec::new();
    for part in s.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut rest = part;
        while let Some(first) = rest.as_bytes().first() {
            let digit = first.is_ascii_digit();
            let end = rest
                .find(|c: char| c.is_ascii_digit() != digit)
                .unwrap_or(rest.len());
            let chunk = &rest[..end];
            rest = &rest[end..];
            out.push(match chunk.to_ascii_lowercase().as_str() {
                "dev" => Token::Pre(-5),
                "a" | "alpha" => Token::Pre(-4),
                "b" | "beta" => Token::Pre(-3),
                "rc" | "pre" => Token::Pre(-2),
                "post" => Token::Post,
                val if digit => Token::Number(val.parse().unwrap_or(u64::MAX)),
                val => Token::Text(val.to_owned()),
            });
        }
    }
    out
}

pub fn newer(old: &str, new: &str) -> bool {
    if new.is_empty() {
        return false;
    }
    if old == "-" || old.is_empty() {
        return true;
    }
    let (a, b) = (tokens(old), tokens(new));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    for (x, y) in a.iter().zip(&b) {
        match x.cmp(y) {
            Ordering::Equal => continue,
            order => return order.is_lt(),
        }
    }
    match a.len().cmp(&b.len()) {
        Ordering::Less => !matches!(b[a.len()], Token::Pre(_)),
        Ordering::Greater => matches!(a[b.len()], Token::Pre(_)),
        Ordering::Equal => false,
    }
}

fn parts(s: &str) -> Option<([u64; 3], &str)> {
    let mut rest = &s[s.find(|c: char| c.is_ascii_digit())?..];
    let mut nums = [0; 3];
    for (i, n) in nums.iter_mut().enumerate() {
        if i > 0 {
            if !rest.starts_with('.') || !rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                if i < 2 {
                    return None;
                }
                break;
            }
            rest = &rest[1..];
        }
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        *n = rest[..end].parse().ok()?;
        rest = &rest[end..];
    }
    Some((nums, rest.trim_start_matches(['-', '.', '+'])))
}

pub fn bump(old: &str, new: &str) -> &'static str {
    let sha = |s: &str| (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    if matches!(old, "" | "-" | "—") {
        return "new";
    }
    if sha(old) && sha(new) {
        return "git";
    }
    if let (Some((a, x)), Some((b, y))) = (parts(old), parts(new)) {
        for (i, label) in ["major", "minor", "patch"].iter().enumerate() {
            if a[i] != b[i] {
                return label;
            }
        }
        if x != y {
            return "pre";
        }
    }
    "update"
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prerelease_order_and_bumps() {
        assert!(newer("1.0.0-rc.9", "1.0.0-rc.10"));
        assert!(newer("1.0.0-rc.1", "1.0.0"));
        assert!(!newer("1.0.0", "1.0.0-rc.1"));
        assert!(!newer("2.0", "2.0"));
        for (v, b) in [
            ("2.0.0", "major"),
            ("1.3.0", "minor"),
            ("1.2.4", "patch"),
            ("1.2.3-rc", "pre"),
        ] {
            assert_eq!(bump("1.2.3", v), b);
        }
        assert_eq!(bump("abcdef1", "1234567"), "git");
    }
}
