//! Default settings and limit bounds shared by the gateway and its CLI.

pub const DEFAULT_MAX_LINE_BYTES: usize = 96 * 1024 * 1024;
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Body and line limits from before 0.3.6, used to migrate existing daemon settings.
pub const LEGACY_DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
pub const LEGACY_DEFAULT_MAX_LINE_BYTES: usize = 48 * 1024 * 1024;
pub const DEFAULT_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_MAX_IDLE_SESSIONS: usize = 64;
pub const DEFAULT_MAX_STORED_RESPONSES: usize = 256;
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 30 * 60;
pub const DEFAULT_MAX_LOW_CACHE_RECORDS: usize = 1_000;
pub const MAX_ALLOWED_LOW_CACHE_RECORDS: usize = 50_000;
pub const DEFAULT_LOW_CACHE_THRESHOLD_BPS: u16 = 5_000;
pub const DEFAULT_MAX_CONTEXT_CAPTURES: usize = 200;
pub const MAX_ALLOWED_CONTEXT_CAPTURES: usize = 10_000;
pub const DEFAULT_CONTEXT_CAPTURE_DISK_MIB: usize = 512;
pub const MIN_CONTEXT_CAPTURE_DISK_MIB: usize = 16;
pub const MAX_CONTEXT_CAPTURE_DISK_MIB: usize = 64 * 1024;
pub const DEFAULT_AUTO_UPDATE_INTERVAL_MINS: u64 = 30;
pub const MIN_AUTO_UPDATE_INTERVAL_MINS: u64 = 5;
pub const MAX_AUTO_UPDATE_INTERVAL_MINS: u64 = 24 * 60;
pub const DEFAULT_GATEWAY_PORT: u16 = 8787;
/// Default passive cooldown duration (5 minutes) applied to a failed route member.
pub const DEFAULT_ROUTE_COOLDOWN_SECS: u64 = 300;

const _: () = assert!(
    DEFAULT_MAX_LINE_BYTES > DEFAULT_MAX_BODY_BYTES,
    "ACP stdio line buffer limit must exceed HTTP request body limit"
);
const _: () = assert!(
    DEFAULT_MAX_LOW_CACHE_RECORDS <= MAX_ALLOWED_LOW_CACHE_RECORDS,
    "default persisted low-cache record limit must not exceed hard upper bound"
);
const _: () = assert!(
    DEFAULT_LOW_CACHE_THRESHOLD_BPS <= 10_000,
    "default low-cache threshold must be valid basis points (0..=10,000)"
);
const _: () = assert!(
    DEFAULT_MAX_CONTEXT_CAPTURES >= 1
        && DEFAULT_MAX_CONTEXT_CAPTURES <= MAX_ALLOWED_CONTEXT_CAPTURES,
    "default full-context capture retention must lie inside its validated range"
);
const _: () = assert!(
    DEFAULT_CONTEXT_CAPTURE_DISK_MIB >= MIN_CONTEXT_CAPTURE_DISK_MIB
        && DEFAULT_CONTEXT_CAPTURE_DISK_MIB <= MAX_CONTEXT_CAPTURE_DISK_MIB,
    "default full-context capture disk quota must lie inside its validated range"
);
