/// Index creations are serialized on the real test node. Allow the queue to
/// drain on a busy CI runner before the HTTP client times out.
pub const SHARED_NODE_REQUEST_TIMEOUT_MS: u64 = 120_000;
