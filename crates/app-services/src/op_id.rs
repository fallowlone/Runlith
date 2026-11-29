//! Boot-unique operation identity for journal correlation/causation ids
//! (audit finding F4).
//!
//! A process-wide counter prevents services using the same clock from merging
//! unrelated causal chains. The per-process instance tag distinguishes
//! process lifetimes when the wall clock repeats a timestamp.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

/// Length of the instance tag in hex characters (48 bits).
const INSTANCE_TAG_HEX_LEN: usize = 12;

/// Per-process instance tag, computed once and shared by every service in
/// this process.
fn instance_tag() -> &'static str {
    static TAG: OnceLock<String> = OnceLock::new();
    TAG.get_or_init(|| {
        let pid = std::process::id();
        let wall_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        // ASLR slide entropy: the address of a process-local static.
        // `std` exposes no boot clock, so pid + wall time + slide carry
        // the separation: pid reuse alone is not enough, and a regressed
        // wall clock alone is not enough, to collide.
        static ANCHOR: OnceLock<u8> = OnceLock::new();
        let anchor = ANCHOR.get_or_init(|| 0);
        let address_entropy = std::ptr::from_ref(anchor) as usize;
        let mut hash = Sha256::new();
        hash.update(b"runlith:op-instance:v1\0");
        hash.update(pid.to_le_bytes());
        hash.update(wall_nanos.to_le_bytes());
        hash.update(address_entropy.to_le_bytes());
        let digest = hash.finalize();
        digest
            .iter()
            .take(INSTANCE_TAG_HEX_LEN / 2)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

#[must_use]
pub(crate) fn journal_ids(now_ms: u64) -> (String, String) {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tag = instance_tag();
    (
        format!("op-{now_ms}-{counter}-{tag}"),
        format!("req-{now_ms}-{counter}-{tag}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_tag_is_stable_and_hex_shaped() {
        let first = instance_tag();
        let second = instance_tag();
        assert_eq!(first, second, "tag must be computed once per process");
        assert_eq!(first.len(), INSTANCE_TAG_HEX_LEN);
        assert!(
            first.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "tag must be lowercase hex, got {first:?}"
        );
    }

    #[test]
    fn minted_ids_carry_time_counter_and_instance_segments() {
        let (correlation, causation) = journal_ids(1_700_000_000_000);
        let suffix = correlation.strip_prefix("op-1700000000000-").unwrap();
        let (counter, tag) = suffix.split_once('-').unwrap();
        assert!(counter.parse::<u64>().is_ok());
        assert_eq!(tag, instance_tag());
        assert_eq!(causation, format!("req-1700000000000-{suffix}"));
    }
}
