//! BIP-39 entropy and mnemonic conversions.
use fluxd_primitives::hash::sha256;
use std::sync::OnceLock;
use zeroize::Zeroize;

const BIP39_ENGLISH_RAW: &str = include_str!("bip39_english.txt");
// ---------------------------------------------------------------------------
// BIP-39 English 24-Word / 12-Word Entropy Codec (Official 2048-Word List)
// ---------------------------------------------------------------------------

fn bip39_wordlist() -> &'static [&'static str] {
    static WORDS: OnceLock<Vec<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let words: Vec<&'static str> = BIP39_ENGLISH_RAW
            .lines()
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .collect();
        debug_assert_eq!(words.len(), 2048);
        words
    })
}

pub fn bip39_english_raw() -> &'static str {
    BIP39_ENGLISH_RAW
}

/// Returns `true` if `word` (trimmed, ASCII lowercase) is in the canonical 2,048-word BIP-39
/// English wordlist.
pub fn is_valid_bip39_word(word: &str) -> bool {
    let lowered = word.trim().to_ascii_lowercase();
    if lowered.is_empty() || !lowered.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    bip39_wordlist().binary_search(&lowered.as_str()).is_ok()
}

/// Returns up to `max` canonical BIP-39 English words starting with `prefix` (case-insensitive).
pub fn bip39_word_suggestions(prefix: &str, max: usize) -> Vec<&'static str> {
    if max == 0 {
        return Vec::new();
    }
    let lowered = prefix.trim().to_ascii_lowercase();
    if lowered.is_empty() || !lowered.bytes().all(|b| b.is_ascii_lowercase()) {
        return Vec::new();
    }
    let wordlist = bip39_wordlist();
    let start = wordlist.partition_point(|&w| w < lowered.as_str());
    let mut out = Vec::with_capacity(max.min(8));
    for &word in &wordlist[start..] {
        if word.starts_with(lowered.as_str()) {
            out.push(word);
            if out.len() >= max {
                break;
            }
        } else {
            break;
        }
    }
    out
}

/// Encodes 16/20/24/28/32-byte (128..=256-bit) entropy into its canonical 12..=24-word BIP-39 English mnemonic.
pub fn entropy_to_bip39(entropy: &[u8]) -> Result<Vec<&'static str>, String> {
    let (word_count, checksum_bits) = match entropy.len() {
        16 => (12usize, 4usize),
        20 => (15usize, 5usize),
        24 => (18usize, 6usize),
        28 => (21usize, 7usize),
        32 => (24usize, 8usize),
        other => {
            return Err(format!(
                "unsupported BIP-39 entropy length {other} (expected 16, 20, 24, 28, or 32 bytes)"
            ));
        }
    };
    let wordlist = bip39_wordlist();
    let checksum = sha256(entropy)[0] & (0xffu8 << (8 - checksum_bits));
    let mut bits = zeroize::Zeroizing::new(vec![0u8; entropy.len() + 1]);
    bits[..entropy.len()].copy_from_slice(entropy);
    bits[entropy.len()] = checksum;

    let mut words = Vec::with_capacity(word_count);
    for word_idx in 0..word_count {
        let bit_offset = word_idx * 11;
        let mut index: usize = 0;
        for b in 0..11usize {
            let pos = bit_offset + b;
            let bit = (bits[pos / 8] >> (7 - (pos % 8))) & 1;
            index = (index << 1) | (bit as usize);
        }
        words.push(wordlist[index]);
    }
    Ok(words)
}

/// Encodes 256-bit (32-byte) entropy into its canonical 24-word BIP-39 English mnemonic.
pub fn entropy_to_bip39_24(entropy: &[u8; 32]) -> Vec<&'static str> {
    entropy_to_bip39(entropy).expect("32-byte BIP-39 entropy is always valid")
}

/// Decodes a 12-, 15-, 18-, 21-, or 24-word BIP-39 English mnemonic and verifies its SHA-256 checksum.
/// Never echoes input words in error messages.
pub fn bip39_to_entropy(phrase: &str) -> Result<Vec<u8>, String> {
    let wordlist = bip39_wordlist();
    let mut raw_words: Vec<String> = phrase
        .split_whitespace()
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let (entropy_bytes, checksum_bits) = match raw_words.len() {
        24 => (32usize, 8usize),
        21 => (28usize, 7usize),
        18 => (24usize, 6usize),
        15 => (20usize, 5usize),
        12 => (16usize, 4usize),
        other => {
            for w in &mut raw_words {
                w.zeroize();
            }
            return Err(format!(
                "expected 12, 15, 18, 21, or 24 BIP-39 words, got {other} word(s)"
            ));
        }
    };

    let total_bits = raw_words.len() * 11;
    let total_bytes = total_bits.div_ceil(8);
    let mut buf = zeroize::Zeroizing::new(vec![0u8; total_bytes]);
    let mut bit_pos = 0usize;

    let mut parse_err: Option<String> = None;
    for (pos, word) in raw_words.iter().enumerate() {
        match wordlist.binary_search(&word.as_str()) {
            Ok(idx) => {
                for b in (0..11usize).rev() {
                    if ((idx >> b) & 1) != 0 {
                        buf[bit_pos / 8] |= 1u8 << (7 - (bit_pos % 8));
                    }
                    bit_pos += 1;
                }
            }
            Err(_) => {
                parse_err = Some(format!(
                    "word #{} is not in the BIP-39 English wordlist",
                    pos + 1
                ));
                break;
            }
        }
    }
    for w in &mut raw_words {
        w.zeroize();
    }
    if let Some(err) = parse_err {
        return Err(err);
    }

    let mut entropy = buf[..entropy_bytes].to_vec();
    let expected_hash = sha256(&entropy)[0];
    let checksum_mask = 0xffu8 << (8 - checksum_bits);
    let actual_checksum = buf[entropy_bytes] & checksum_mask;
    let expected_checksum = expected_hash & checksum_mask;

    if actual_checksum != expected_checksum {
        entropy.zeroize();
        return Err(
            "invalid BIP-39 seed phrase checksum (check word order and spelling)".to_string(),
        );
    }
    Ok(entropy)
}

/// Parses user-supplied PQ recovery seed input as either a BIP-39 24-word (or legacy 12-word)
/// phrase OR a 16..=64-byte hex seed (new seeds are always 32 bytes / 24 words).
pub fn parse_pq_seed_input(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("PQ seed cannot be empty".to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return bip39_to_entropy(trimmed);
    }
    let raw = fluxd_primitives::hash::hex_decode(trimmed).map_err(|_| {
        "invalid PQ seed (paste a 24-word BIP-39 phrase or a 64-character hex seed)".to_string()
    })?;
    if raw.len() < 16 || raw.len() > 64 {
        return Err(format!(
            "hex PQ seed must be 16 to 64 bytes (32 bytes / 64 hex chars recommended), got {} bytes",
            raw.len()
        ));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bip39_24_word_matches_official_test_vectors_and_validates_checksum() {
        // Official BIP-39 vector: 32 zero bytes -> 23x "abandon" + "art"
        let zeros = [0u8; 32];
        let words_zero = entropy_to_bip39_24(&zeros);
        assert_eq!(words_zero.len(), 24);
        assert_eq!(
            words_zero.join(" "),
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art"
        );
        assert_eq!(
            bip39_to_entropy(&words_zero.join(" ")).expect("decode zeros"),
            zeros.to_vec()
        );

        // Official BIP-39 vector: 0x7f repeated 32 times
        let sevens = [0x7fu8; 32];
        let words_7f = entropy_to_bip39_24(&sevens);
        assert_eq!(
            words_7f.join(" "),
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title"
        );
        assert_eq!(
            parse_pq_seed_input(&words_7f.join(" ")).expect("parse words"),
            sevens.to_vec()
        );
        assert_eq!(
            parse_pq_seed_input(&"7f".repeat(32)).expect("parse hex"),
            sevens.to_vec()
        );

        // Corrupted last word fails SHA-256 checksum check
        let bad = words_zero[..23].join(" ") + " abandon";
        assert!(bip39_to_entropy(&bad).is_err());
    }

    #[test]
    fn bip39_word_lookup_and_prefix_suggestions() {
        assert!(is_valid_bip39_word("abandon"));
        assert!(is_valid_bip39_word("ABANDON"));
        assert!(is_valid_bip39_word("  zoo "));
        assert!(!is_valid_bip39_word(""));
        assert!(!is_valid_bip39_word("notabipword"));

        // Exact unique prefix match returns a single word.
        assert_eq!(bip39_word_suggestions("aband", 5), vec!["abandon"]);
        // Case-insensitive & capped to max count.
        let a_words = bip39_word_suggestions("AB", 3);
        assert_eq!(a_words.len(), 3);
        assert_eq!(a_words[0], "abandon");
        assert!(a_words.iter().all(|w| w.starts_with("ab")));
        // Empty or unknown prefix returns empty suggestions.
        assert!(bip39_word_suggestions("", 5).is_empty());
        assert!(bip39_word_suggestions("zzzzz", 5).is_empty());
    }
}
