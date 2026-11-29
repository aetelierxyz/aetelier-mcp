use anyhow::{bail, Result};

pub fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn id_seg(id: &str) -> Result<String> {
    let unsafe_byte = id
        .bytes()
        .any(|b| matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%') || b <= 0x20 || b == 0x7f);
    if id.is_empty() || id.len() > 256 || id.contains("..") || unsafe_byte {
        bail!("invalid id {id:?}: must be a single non-empty path segment");
    }
    Ok(seg(id))
}

#[cfg(test)]
mod tests {
    use super::{id_seg, seg};

    #[test]
    fn percent_encodes_path_segments() {
        assert_eq!(seg("BTC/USDT"), "BTC%2FUSDT");
        assert_eq!(seg("BTC-USD"), "BTC-USD");
        assert_eq!(seg("spot"), "spot");
        assert_eq!(seg("orderbook"), "orderbook");
    }

    #[test]
    fn id_seg_accepts_opaque_ids() {
        assert_eq!(id_seg("00000000").unwrap(), "00000000");
        assert_eq!(id_seg("11111111-1234").unwrap(), "11111111-1234");
    }

    #[test]
    fn id_seg_rejects_traversal_and_separators() {
        assert!(id_seg("../../api/services").is_err());
        assert!(id_seg("..").is_err());
        assert!(id_seg("a/b").is_err());
        assert!(id_seg("a\\b").is_err());
        assert!(id_seg("a?b").is_err());
        assert!(id_seg("a#b").is_err());
        assert!(id_seg("a%2f").is_err());
        assert!(id_seg("").is_err());
        assert!(id_seg("has space").is_err());
    }
}
