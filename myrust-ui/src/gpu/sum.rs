//! Shader source digests used by precompiled pipelines.

use sha2::{Digest, Sha256};

/// Returns the SHA-256, in hex, of a shader source as the repository holds
/// it, with LF line endings. This matches mygo's `gpu.SourceSum`, so a
/// checkout with CRLF hashes to the same precompiled bytes.
pub fn source_sum(source: &str) -> String {
    let normalized = source.replace("\r\n", "\n");
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from_digit(u32::from(*byte >> 4), 16).expect("nibble"));
        text.push(char::from_digit(u32::from(*byte & 0x0f), 16).expect("nibble"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::source_sum;

    #[test]
    fn crlf_and_lf_hash_alike() {
        assert_eq!(source_sum("a\nb\n"), source_sum("a\r\nb\r\n"));
    }

    #[test]
    fn known_digest() {
        // sha256 of "abc\n", with the LF the repository holds.
        assert_eq!(
            source_sum("abc\n"),
            "edeaaff3f1774ad2888673770c6d64097e391bc362d7d6fb34982ddf0efd18cb"
        );
    }
}
