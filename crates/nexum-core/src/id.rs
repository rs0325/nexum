//! 暗号学的乱数による ID 生成および UNIX 時刻ヘルパー。

use std::time::{SystemTime, UNIX_EPOCH};

/// 16 バイトの暗号学的乱数（32 文字 hex）を用いたプレフィックス付き ID を生成する。
pub fn new_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS CSPRNG must be available");
    let hex = hex_encode(&bytes);
    if prefix.is_empty() {
        hex
    } else {
        format!("{prefix}_{hex}")
    }
}

/// 現在の UNIX エポック経過ミリ秒を返す。
pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn プレフィックス付きidが一意かつ32桁hexで生成される() {
        let a = new_id("ses");
        let b = new_id("ses");
        assert_ne!(a, b);
        assert!(a.starts_with("ses_"));
        let hex_part = a.strip_prefix("ses_").expect("prefix");
        assert_eq!(hex_part.len(), 32);
        assert!(hex_part.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn プレフィックス空でも32桁hexが生成される() {
        let id = new_id("");
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn unix時刻ミリ秒が正の値を返す() {
        assert!(unix_time_ms() > 0);
    }
}
