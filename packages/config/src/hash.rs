/// The SHA-256 of a secret that others send, such as that of an API key.
pub type SecretHash = [u8; 32];

/// Reads the hexadecimal digits of a hash. The error names the field, and does not quote the text.
pub fn parse_hash(field: &str, text: &str) -> Result<SecretHash, String> {
    let mut hash = SecretHash::default();
    hex::decode_to_slice(text, &mut hash)
        .map_err(|_| format!("{field} must be the 64 hexadecimal digits of a SHA-256"))?;
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_hash() {
        let mut expected = [0; 32];
        expected[31] = 0xab;
        for digits in ["ab", "AB"] {
            let text = format!("{}{digits}", "0".repeat(62));
            assert_eq!(parse_hash("secret_sha256", &text), Ok(expected));
        }
    }

    #[test]
    fn explains_what_is_no_hash_without_quoting_it() {
        for text in ["", "hunter2", &"0".repeat(63), &"0".repeat(66)] {
            assert_eq!(
                parse_hash("secret_sha256", text).unwrap_err(),
                "secret_sha256 must be the 64 hexadecimal digits of a SHA-256"
            );
        }
    }
}
