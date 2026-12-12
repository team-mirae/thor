//! New random secrets: the OS random source, every character equally likely.

/// Longest secret that can be generated.
pub const LENGTH_MAX: usize = 4096;
pub const LENGTH_DEFAULT: usize = 32;
/// Below this many bits of entropy, generating asks the user first.
pub const WEAK_BITS: u32 = 64;

const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGITS: &str = "0123456789";
/// Symbols that survive `.env` files, URLs and JSON without quoting games:
/// no quotes, backslash, space, `$`, `#` or `;`.
const SYMBOLS: &str = "!@%^&*()-_=+[]{}:,.?";

/// The characters of an alphabet: one of the named ones, or the characters
/// of `spec` itself (repeats dropped). Returns the label to remember it by.
pub fn alphabet(spec: &str) -> Result<(String, Vec<char>), String> {
    let named = |s: String| (spec.to_owned(), s.chars().collect::<Vec<_>>());
    Ok(match spec {
        "" | "alnum" => ("alnum".to_owned(), format!("{LOWER}{UPPER}{DIGITS}").chars().collect()),
        "alnum_symbols" => named(format!("{LOWER}{UPPER}{DIGITS}{SYMBOLS}")),
        "hex" => named("0123456789abcdef".into()),
        "base64url" => named(format!("{UPPER}{LOWER}{DIGITS}-_")),
        "digits" => named(DIGITS.into()),
        "lower" => named(LOWER.into()),
        custom => {
            let mut chars: Vec<char> = Vec::new();
            for c in custom.chars() {
                if c.is_control() {
                    return Err("a custom alphabet cannot hold control characters".into());
                }
                if !chars.contains(&c) {
                    chars.push(c);
                }
            }
            if chars.len() < 2 {
                return Err("a custom alphabet needs at least 2 different characters".into());
            }
            (format!("custom ({} characters)", chars.len()), chars)
        }
    })
}

/// Entropy of `length` characters drawn from `size` equally likely ones,
/// in whole bits (rounded down).
pub fn bits(length: usize, size: usize) -> u32 {
    (length as f64 * (size as f64).log2()).floor() as u32
}

/// `length` characters of `chars`, each drawn independently and uniformly.
/// Random numbers that would favour the first characters (modulo bias) are
/// thrown away and drawn again.
pub fn generate(chars: &[char], length: usize) -> Result<String, String> {
    if chars.len() < 2 {
        return Err("the alphabet needs at least 2 characters".into());
    }
    if length == 0 || length > LENGTH_MAX {
        return Err(format!("length must be between 1 and {LENGTH_MAX}"));
    }
    let n = chars.len() as u64;
    // The largest multiple of n that fits in 32 bits: draws at or above it
    // are rejected.
    let zone = (1u64 << 32) / n * n;
    let mut out = String::with_capacity(length);
    let mut made = 0;
    let mut buf = [0u8; 256];
    while made < length {
        getrandom::fill(&mut buf).map_err(|e| format!("no random numbers: {e}"))?;
        for chunk in buf.as_chunks::<4>().0 {
            let x = u32::from_le_bytes(*chunk) as u64;
            if x < zone {
                out.push(chars[(x % n) as usize]);
                made += 1;
                if made == length {
                    break;
                }
            }
        }
    }
    buf.fill(0);
    Ok(out)
}

/// 32 random bytes.
pub fn key() -> Result<[u8; 32], String> {
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_and_custom_alphabets() {
        assert_eq!(alphabet("alnum").unwrap().1.len(), 62);
        assert_eq!(alphabet("").unwrap().0, "alnum");
        assert_eq!(alphabet("hex").unwrap().1.len(), 16);
        assert_eq!(alphabet("base64url").unwrap().1.len(), 64);
        assert_eq!(alphabet("digits").unwrap().1.len(), 10);
        assert_eq!(alphabet("lower").unwrap().1.len(), 26);
        assert_eq!(alphabet("alnum_symbols").unwrap().1.len(), 62 + 20);
        // Repeats are dropped; one character is not an alphabet.
        let (label, chars) = alphabet("aabbcc!").unwrap();
        assert_eq!((label.as_str(), chars), ("custom (4 characters)", vec!['a', 'b', 'c', '!']));
        assert!(alphabet("zzzz").is_err());
        assert!(alphabet("a\nb").is_err());
    }

    #[test]
    fn entropy_is_length_times_log2_size() {
        assert_eq!(bits(32, 16), 128);
        assert_eq!(bits(32, 62), 190);
        assert_eq!(bits(8, 10), 26);
        assert_eq!(bits(11, 62), 65);
        assert_eq!(bits(10, 62), 59);
    }

    #[test]
    fn generates_only_from_the_alphabet_and_uses_all_of_it() {
        let (_, chars) = alphabet("abc").unwrap();
        let s = generate(&chars, 3000).unwrap();
        assert_eq!(s.chars().count(), 3000);
        for c in ['a', 'b', 'c'] {
            let n = s.chars().filter(|x| *x == c).count();
            // 1000 expected each; far outside this would mean a biased draw.
            assert!((800..1200).contains(&n), "{c}: {n}");
        }
        assert!(s.chars().all(|c| chars.contains(&c)));
        assert_ne!(generate(&chars, 64).unwrap(), generate(&chars, 64).unwrap());
        // Wide characters count as one each.
        let (_, wide) = alphabet("가나다").unwrap();
        assert_eq!(generate(&wide, 5).unwrap().chars().count(), 5);
    }

    #[test]
    fn refuses_impossible_requests() {
        let (_, chars) = alphabet("hex").unwrap();
        assert!(generate(&chars, 0).is_err());
        assert!(generate(&chars, LENGTH_MAX + 1).is_err());
        assert!(generate(&['a'], 8).is_err());
    }
}
