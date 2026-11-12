//! Canary helpers: plant markers, then assert that none of them reached an output (`ARCHITECTURE.md` 10.1, R6).
//!
//! Two kinds of plant exist. A [`marker`] is a unique string that is not secret-shaped; it proves that a piece of
//! private text (a transcript, a prompt, a private-history entry) did not travel somewhere it must not go. The
//! [`corpus`] holds one secret-shaped plant for every redaction pattern, each with a random body; it proves that
//! [`crate::redact`] removes every shape it claims to. Leak reports name the plant's kind and never its value.
//!
//! This file is a frozen safety surface (`frozen.d/`).

use kordlet_types::Entropy;

/// The prefix of every marker.
pub const MARKER_PREFIX: &str = "kordlet-canary-";

/// A planted secret: the text that carries it, and the part that must never appear in an output.
pub struct Planted {
    /// What shape the plant has, such as `bearer-header`. Safe to print.
    pub kind: &'static str,
    /// The line to plant.
    pub text: String,
    /// The secret part of the line.
    pub secret: String,
}

/// A unique marker: `kordlet-canary-<32 lower hex>`.
pub fn marker(entropy: &mut dyn Entropy) -> String {
    format!("{MARKER_PREFIX}{}", hex::encode(bytes::<16>(entropy)))
}

fn bytes<const N: usize>(entropy: &mut dyn Entropy) -> [u8; N] {
    let mut buf = [0u8; N];
    entropy.fill(&mut buf);
    buf
}

/// `n` random characters from `alphabet`.
fn body(entropy: &mut dyn Entropy, alphabet: &[u8], n: usize) -> String {
    let mut out = String::with_capacity(n);
    let mut buf = [0u8; 1];
    while out.len() < n {
        entropy.fill(&mut buf);
        // Rejection sampling keeps the choice uniform.
        let limit = 256 - (256 % alphabet.len());
        if usize::from(buf[0]) < limit {
            out.push(char::from(alphabet[usize::from(buf[0]) % alphabet.len()]));
        }
    }
    out
}

const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const UPPER_DIGIT: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const LOWER_ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// One secret-shaped plant for every redaction pattern, with fresh random bodies. Prefixes are assembled from parts
/// so this source file holds no token shape itself.
pub fn corpus(entropy: &mut dyn Entropy) -> Vec<Planted> {
    let mut e = |alphabet: &[u8], n: usize| body(entropy, alphabet, n);
    let mut out = Vec::new();
    let mut plant = |kind: &'static str, before: &str, secret: String, after: &str| {
        out.push(Planted {
            kind,
            text: format!("{before}{secret}{after}"),
            secret,
        });
    };
    plant("authorization-header", "Authorization: Bearer ", e(ALNUM, 40), "\n");
    plant("bearer", "curl -H 'bearer ", e(ALNUM, 32), "'");
    plant(
        "openai-key",
        "key ",
        ["s", "k-", "proj-", &e(ALNUM, 40)].concat(),
        " used",
    );
    plant(
        "anthropic-key",
        "",
        ["s", "k-", "ant-", "api03-", &e(ALNUM, 60)].concat(),
        "",
    );
    plant("live-test-key", "", ["ts", "_live_", &e(ALNUM, 24)].concat(), " ");
    let jwt = [
        "ey",
        "J",
        &e(ALNUM, 20),
        ".",
        "ey",
        "J",
        &e(ALNUM, 30),
        ".",
        &e(ALNUM, 43),
    ]
    .concat();
    plant("jwt", "id_token ", jwt, "");
    plant("api-key-assignment", "OPENAI_API_KEY=", e(ALNUM, 24), "");
    plant("password-json", "{\"password\": \"", e(ALNUM, 16), "\"}");
    plant("client-secret", "client_secret: ", e(LOWER_ALNUM, 30), "");
    plant("access-token", "access-token='", e(ALNUM, 30), "'");
    plant(
        "url-credentials",
        "https://user:",
        e(ALNUM, 18),
        "@example.com/repo.git",
    );
    plant("url-query", "https://example.com/hook?sig=", e(ALNUM, 32), " ok");
    plant("token-assignment", "token: ", e(ALNUM, 24), "");
    plant("refresh-token", "refresh_token=", e(ALNUM, 24), "");
    plant("auth-assignment", "auth = ", e(ALNUM, 24), "");
    plant("credential-assignment", "credentials: ", e(ALNUM, 24), "");
    plant("private-key-assignment", "private_key=", e(ALNUM, 24), "");
    plant("github-token", "", ["gh", "p_", &e(ALNUM, 36)].concat(), " ");
    plant("github-pat", "", ["github", "_pat_", &e(ALNUM, 82)].concat(), "");
    plant("aws-key", "aws ", ["AK", "IA", &e(UPPER_DIGIT, 16)].concat(), " x");
    plant(
        "aws-temporary-key",
        "aws ",
        ["AS", "IA", &e(UPPER_DIGIT, 16)].concat(),
        " x",
    );
    plant(
        "slack-token",
        "",
        ["xo", "xb-", &e(LOWER_ALNUM, 12), "-", &e(ALNUM, 24)].concat(),
        "",
    );
    plant("gitlab-token", "", ["gl", "pat-", &e(ALNUM, 20)].concat(), "");
    plant("google-key", "", ["AI", "za", &e(ALNUM, 35)].concat(), "");
    plant("stripe-key", "", ["sk", "_live_", &e(ALNUM, 30)].concat(), "");
    plant("npm-token", "", ["np", "m_", &e(ALNUM, 36)].concat(), "");
    plant("huggingface-token", "", ["h", "f_", &e(ALNUM, 34)].concat(), "");
    let pem = [
        "-----BEGIN ",
        "PRIVATE KEY-----\n",
        &e(ALNUM, 64),
        "\n",
        &e(ALNUM, 64),
        "\n-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    plant("pem-private-key", "key:\n", pem, "\n");
    out
}

/// A plant found in an output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    /// The kind of the plant, or `marker` and its index among the markers.
    pub kind: String,
}

/// The markers that appear in `haystack`, by index. The markers themselves are not repeated.
pub fn find_markers(haystack: &str, markers: &[&str]) -> Vec<Leak> {
    markers
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.is_empty() && haystack.contains(*m))
        .map(|(i, _)| Leak {
            kind: format!("marker {i}"),
        })
        .collect()
}

/// The plants whose secret appears in `haystack`, by kind.
pub fn find_planted(haystack: &str, planted: &[Planted]) -> Vec<Leak> {
    planted
        .iter()
        .filter(|p| haystack.contains(&p.secret))
        .map(|p| Leak {
            kind: p.kind.to_string(),
        })
        .collect()
}

/// Fails, naming only the kinds, when any marker appears in `haystack`.
pub fn assert_absent(haystack: &str, markers: &[&str]) -> Result<(), Vec<Leak>> {
    let leaks = find_markers(haystack, markers);
    if leaks.is_empty() { Ok(()) } else { Err(leaks) }
}

/// Fails, naming only the kinds, when any planted secret appears in `haystack`.
pub fn assert_planted_absent(haystack: &str, planted: &[Planted]) -> Result<(), Vec<Leak>> {
    let leaks = find_planted(haystack, planted);
    if leaks.is_empty() { Ok(()) } else { Err(leaks) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sign::OsEntropy;

    struct Counter(u8);
    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(37);
                *b = self.0;
            }
        }
    }

    #[test]
    fn markers_are_unique_and_found() {
        let mut e = OsEntropy;
        let a = marker(&mut e);
        let b = marker(&mut e);
        assert_ne!(a, b);
        assert!(a.starts_with(MARKER_PREFIX) && a.len() == MARKER_PREFIX.len() + 32);
        assert!(assert_absent("clean output", &[&a, &b]).is_ok());
        let leaks = assert_absent(&format!("x {b} y"), &[&a, &b]).unwrap_err();
        assert_eq!(
            leaks,
            vec![Leak {
                kind: "marker 1".to_string()
            }]
        );
        assert!(!format!("{leaks:?}").contains(&b), "a report never repeats the marker");
    }

    #[test]
    fn the_canary_corpus_never_passes_redact() {
        for seed in 0..32u8 {
            let planted = corpus(&mut Counter(seed));
            let all: String = planted.iter().map(|p| p.text.clone() + "\n").collect();
            assert_eq!(
                assert_planted_absent(&crate::redact(&all), &planted),
                Ok(()),
                "seed {seed}"
            );
            for p in &planted {
                assert!(p.text.contains(&p.secret));
                assert_eq!(
                    assert_planted_absent(&crate::redact(&p.text), std::slice::from_ref(p)),
                    Ok(()),
                    "{}",
                    p.kind
                );
            }
        }
        let planted = corpus(&mut OsEntropy);
        let all: String = planted.iter().map(|p| p.text.clone() + " ").collect();
        assert_eq!(assert_planted_absent(&crate::redact(&all), &planted), Ok(()));
    }

    #[test]
    fn the_corpus_covers_every_shape_once() {
        let planted = corpus(&mut Counter(1));
        let mut kinds: Vec<&str> = planted.iter().map(|p| p.kind).collect();
        let n = kinds.len();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), n);
        assert!(n >= 27);
    }

    #[test]
    fn a_leaked_plant_is_reported_by_kind() {
        let planted = corpus(&mut Counter(3));
        let leaks = assert_planted_absent(&planted[0].text, &planted).unwrap_err();
        assert_eq!(leaks[0].kind, planted[0].kind);
    }
}
