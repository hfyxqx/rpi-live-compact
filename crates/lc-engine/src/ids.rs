// Session, cut and fold IDs are always single identifiers.
//! ID validation and archive target parsing (port of penro-ids.js).

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 240
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'.' | b'-'))
        && !id.contains("..")
}

// Responses adapters pair a call ID with its item ID. Keep both parts
// in the ingress key; only the digest of that key is used as a file name.
pub fn valid_archive_id(kind: &str, id: &str) -> bool {
    if kind != "ingress" {
        return valid_id(id);
    }
    if id.len() > 240 {
        return false;
    }
    let parts: Vec<&str> = id.split('|').collect();
    parts.len() <= 2 && parts.iter().all(|p| valid_id(p))
}

#[derive(Debug, Clone)]
pub struct ArchiveTarget {
    pub key: String,
    pub result_seq: Option<u64>,
    pub first: Option<String>,
    pub last: Option<String>,
}

// Resolve the same result and line selectors for authorization and paging.
pub fn archive_target(target: &str) -> Option<ArchiveTarget> {
    if target.is_empty() || target.len() > 300 {
        return None;
    }
    let re = regex::Regex::new(r"^([^#]+)(?:#S([0-9]+))?(?:#L([0-9]+)(?:-L([0-9]+))?)?$").ok()?;
    let caps = re.captures(target)?;
    let key = caps.get(1)?.as_str().to_string();
    let result_seq = caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok());
    if caps.get(2).is_some() && (key.contains(':') || result_seq.is_none()) {
        return None;
    }
    caps.get(1)?;
    Some(ArchiveTarget {
        key,
        result_seq,
        first: caps.get(3).map(|m| m.as_str().to_string()),
        last: caps.get(4).map(|m| m.as_str().to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        assert!(valid_id("abc-123_XY.@z"));
        assert!(!valid_id(""));
        assert!(!valid_id("has space"));
        assert!(!valid_id("a..b"));
        assert!(!valid_id(&"x".repeat(241)));
    }

    #[test]
    fn ingress_pair_ids() {
        assert!(valid_archive_id("ingress", "call1|item2"));
        assert!(valid_archive_id("ingress", "call1"));
        assert!(!valid_archive_id("ingress", "a|b|c"));
        assert!(!valid_archive_id("ingress", "ingress:call1")); // colon fails validId
        assert!(valid_archive_id("fold", "foldabc"));
        assert!(!valid_archive_id("fold", "fold abc"));
    }

    #[test]
    fn parses_targets() {
        let t = archive_target("ingress:call1#L3-L12").unwrap();
        assert_eq!(t.key, "ingress:call1");
        assert_eq!(t.first.as_deref(), Some("3"));
        assert_eq!(t.last.as_deref(), Some("12"));
        // #S requires a colon-free key (JS: key.includes(":") rejects).
        let t = archive_target("foldabc#S2").unwrap();
        assert_eq!(t.result_seq, Some(2));
        assert_eq!(t.key, "foldabc");
        assert!(archive_target("ingress:x#S1").is_none());
        assert!(archive_target("fold:abc#S2").is_none());
        assert!(archive_target("fold:index").is_some());
        assert!(archive_target(&"x".repeat(301)).is_none());
    }
}
