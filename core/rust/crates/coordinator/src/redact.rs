//! Log sanitization and secret redaction (SECURITY S-03).
//!
//! Known-secret values are collected from environment variables whose names
//! look secret-bearing (`SECRET`, `TOKEN`, `PASSWORD`, `PASSWD`, `API_KEY`,
//! `APIKEY`, `CREDENTIAL`, `PRIVATE_KEY`, `ACCESS_KEY`), plus any explicit
//! values passed by callers/tests. Log lines are stripped of control
//! characters, have those exact values replaced with `[REDACTED]`, and are
//! truncated to a fixed maximum length.
//!
//! Limit: values that are never present in the coordinator's environment (and
//! are not known to it) cannot be matched; signing passwords stay in the
//! official signing configuration and Hope never logs environment dumps or
//! secret-bearing arguments.

pub const MAX_LOG_LINE_BYTES: usize = 512;

fn looks_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "ACCESS_KEY",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

/// Values of secret-looking environment variables (length >= 6), longest first.
pub fn secret_values_from_env() -> Vec<String> {
    let mut values: Vec<String> = std::env::vars()
        .filter(|(key, value)| looks_secret_name(key) && value.len() >= 6)
        .map(|(_, value)| value)
        .collect();
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

/// Sanitizes one log line: replaces known secret values, strips control
/// characters (tabs kept), and bounds the length.
pub fn sanitize_log_line(line: &str, secrets: &[String]) -> String {
    let mut out: String = line
        .chars()
        .map(|c| {
            if c == '\t' {
                '\t'
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    for secret in secrets {
        if secret.len() >= 6 && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }
    if out.len() > MAX_LOG_LINE_BYTES {
        let mut end = MAX_LOG_LINE_BYTES;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_and_values_are_recognised() {
        assert!(looks_secret_name("HOPE_TEST_API_TOKEN"));
        assert!(looks_secret_name("SIGNING_PASSWORD"));
        assert!(looks_secret_name("aws_secret_access_key"));
        assert!(!looks_secret_name("JAVA_HOME"));
        assert!(!looks_secret_name("PATH"));

        let secrets = vec!["s3cr3t-value".to_string(), "another token".to_string()];
        let line = "token leak-check s3cr3t-value and another token appear here";
        let sanitized = sanitize_log_line(line, &secrets);
        assert_eq!(
            sanitized,
            "token leak-check [REDACTED] and [REDACTED] appear here"
        );
        assert!(!sanitized.contains("s3cr3t"));
        assert!(!sanitized.contains("another token"));
    }

    #[test]
    fn control_chars_are_stripped_and_length_is_bounded() {
        let long = format!("line\u{0007}with\ttab {}", "x".repeat(2000));
        let sanitized = sanitize_log_line(&long, &[]);
        assert!(!sanitized.contains('\u{0007}'));
        assert!(sanitized.contains('\t'));
        assert!(sanitized.len() <= MAX_LOG_LINE_BYTES + '…'.len_utf8());
        assert!(sanitized.ends_with('…'));
        // Short lines with no secrets are unchanged.
        assert_eq!(sanitize_log_line("> Task :app:compileReleaseKotlin", &[]), "> Task :app:compileReleaseKotlin");
    }
}
