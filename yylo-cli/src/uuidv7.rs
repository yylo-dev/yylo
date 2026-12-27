use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Packed `(last_ms << 12) | last_seq` for lock-free RFC 9562 monotonicity.
static LAST_TS_SEQ: AtomicU64 = AtomicU64::new(0);

/// Monotonic fallback entropy counter used when `/dev/urandom` is unavailable.
static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);

const MAX_TS_MS: u64 = 0x0000_FFFF_FFFF_FFFF;
const SEQ_MASK: u64 = 0x0FFF;
const SEQ_INIT_MASK: u64 = 0x07FF;

/// Generates a new RFC 9562 UUIDv7 string (`xxxxxxxx-xxxx-7xxx-[89ab]xxx-xxxxxxxxxxxx`).
///
/// Layout:
/// - 48 bits: Unix timestamp in milliseconds (big-endian)
/// -  4 bits: version `0b0111` (7)
/// - 12 bits: random-seeded monotonic sub-millisecond counter (`rand_a`)
/// -  2 bits: variant `0b10` (RFC 9562)
/// - 62 bits: random bits from `/dev/urandom` with xorshift64* fallback (`rand_b`)
pub fn new_id() -> String {
    let now_ms = current_unix_ms();
    let mut rand_bytes = [0u8; 10];
    fill_random_bytes(&mut rand_bytes);

    let rand_a_seed = u64::from(u16::from_be_bytes([rand_bytes[0], rand_bytes[1]])) & SEQ_INIT_MASK;
    let (ts_ms, seq) = next_monotonic_ts_seq(now_ms, rand_a_seed);

    let bytes = encode_uuidv7(ts_ms, seq, &rand_bytes[2..10]);
    format_uuid(&bytes)
}

fn current_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    (ms as u64) & MAX_TS_MS
}

fn next_monotonic_ts_seq(now_ms: u64, rand_a_seed: u64) -> (u64, u16) {
    loop {
        let prev = LAST_TS_SEQ.load(Ordering::Relaxed);
        let prev_ms = prev >> 12;
        let prev_seq = prev & SEQ_MASK;

        let (next_ms, next_seq) = if now_ms > prev_ms {
            (now_ms, rand_a_seed)
        } else if prev_seq < SEQ_MASK {
            (prev_ms, prev_seq + 1)
        } else {
            ((prev_ms.wrapping_add(1)) & MAX_TS_MS, rand_a_seed)
        };

        let next = (next_ms << 12) | next_seq;
        if LAST_TS_SEQ
            .compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return (next_ms, next_seq as u16);
        }
    }
}

fn encode_uuidv7(ts_ms: u64, seq: u16, rand_b: &[u8]) -> [u8; 16] {
    let mut b = [0u8; 16];
    // 48-bit big-endian Unix ms timestamp
    b[0] = (ts_ms >> 40) as u8;
    b[1] = (ts_ms >> 32) as u8;
    b[2] = (ts_ms >> 24) as u8;
    b[3] = (ts_ms >> 16) as u8;
    b[4] = (ts_ms >> 8) as u8;
    b[5] = ts_ms as u8;

    // Version 7 (0111) + 12-bit rand_a / monotonic sequence
    b[6] = 0x70 | (((seq >> 8) as u8) & 0x0F);
    b[7] = (seq & 0xFF) as u8;

    // RFC 9562 variant (10) + 62-bit rand_b
    b[8] = (rand_b[0] & 0x3F) | 0x80;
    b[9..16].copy_from_slice(&rand_b[1..8]);
    b
}

fn format_uuid(b: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn fill_random_bytes(buf: &mut [u8]) {
    if read_dev_urandom(buf).is_ok() {
        return;
    }
    fill_random_xorshift64star(buf);
}

fn read_dev_urandom(buf: &mut [u8]) -> std::io::Result<()> {
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(buf)
}

/// Pure-std xorshift64* PRNG fallback seeded by wall-clock nanos, PID, and atomic counter.
fn fill_random_xorshift64star(buf: &mut [u8]) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    let ctr = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut state = (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(17)
        ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ ctr.wrapping_mul(0xBF58_476D_1CE4_E5B9);

    if state == 0 {
        state = 0x2545_F491_4F6C_DD1D ^ ctr.wrapping_add(1);
    }

    let mut idx = 0;
    while idx < buf.len() {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let out = state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
        let take = (buf.len() - idx).min(out.len());
        buf[idx..idx + take].copy_from_slice(&out[..take]);
        idx += take;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn is_valid_uuidv7_str(s: &str) -> bool {
        let bytes = s.as_bytes();
        if bytes.len() != 36 {
            return false;
        }
        for (i, &ch) in bytes.iter().enumerate() {
            match i {
                8 | 13 | 18 | 23 => {
                    if ch != b'-' {
                        return false;
                    }
                }
                14 => {
                    // Version nibble must be '7'
                    if ch != b'7' {
                        return false;
                    }
                }
                19 => {
                    // RFC 9562 variant nibble must be 8, 9, a, or b
                    if !matches!(ch, b'8' | b'9' | b'a' | b'b') {
                        return false;
                    }
                }
                _ => {
                    if !matches!(ch, b'0'..=b'9' | b'a'..=b'f') {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[test]
    fn uuidv7_format_version_variant_and_timestamp() {
        let before = current_unix_ms();
        let id = new_id();
        let after = current_unix_ms();

        assert!(is_valid_uuidv7_str(&id), "invalid uuidv7: {id}");

        // Extract 48-bit timestamp from first 12 hex digits (8 + '-' + 4)
        let ts_hex = format!("{}{}", &id[0..8], &id[9..13]);
        let ts = u64::from_str_radix(&ts_hex, 16).expect("valid hex timestamp");
        assert!(
            ts >= before && ts <= after + 10,
            "timestamp {ts} outside expected range [{before}, {after}]"
        );
    }

    #[test]
    fn uuidv7_rapid_uniqueness_and_monotonicity() {
        const N: usize = 5_000;
        let mut seen = HashSet::with_capacity(N);
        let mut prev = String::new();

        for _ in 0..N {
            let id = new_id();
            assert!(is_valid_uuidv7_str(&id));
            assert!(seen.insert(id.clone()), "collision detected: {id}");
            if !prev.is_empty() {
                assert!(
                    id > prev,
                    "UUIDv7 must be strictly monotonic: prev={prev} next={id}"
                );
            }
            prev = id;
        }
    }

    #[test]
    fn xorshift_fallback_produces_distinct_nonzero_bytes() {
        let mut a = [0u8; 10];
        let mut b = [0u8; 10];
        fill_random_xorshift64star(&mut a);
        fill_random_xorshift64star(&mut b);
        assert_ne!(a, [0u8; 10]);
        assert_ne!(b, [0u8; 10]);
        assert_ne!(a, b);
    }
}
