//! Local opaque identifiers for sessions and reservations.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Generates a unique-enough local id such as `s-1a2b...`. Includes time,
/// pid, and a process-wide counter mixed with splitmix64.
pub fn new_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let lo = nanos as u64;
    let hi = (nanos >> 64) as u64;
    let mixed = splitmix64(
        lo ^ hi.rotate_left(17) ^ ((std::process::id() as u64) << 32) ^ seq.wrapping_mul(0x9E37_79B9),
    );
    format!("{prefix}-{mixed:016x}{seq:04x}")
}

pub fn session_id() -> String {
    new_id("s")
}

pub fn reservation_id() -> String {
    new_id("rs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_within_a_burst() {
        let mut seen = HashSet::new();
        for _ in 0..10_000 {
            let id = session_id();
            assert!(id.starts_with("s-"));
            assert!(seen.insert(id), "duplicate id generated");
        }
    }
}
