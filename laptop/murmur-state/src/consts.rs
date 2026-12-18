//! Wire-fixed ports — shared by the daemon (listeners) and the joiner
//! (dial targets). One home, so the two can never drift.

/// UDP broadcast beacons: discovery + pairing answers.
pub const BEACON_PORT: u16 = 17893;
/// TCP mesh links.
pub const LINK_PORT: u16 = 17894;
/// Ephemeral direct-pair listener (serverless invites).
pub const PAIR_PORT: u16 = 17895;
