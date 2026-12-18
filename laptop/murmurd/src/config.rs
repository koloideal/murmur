//! The daemon's config is defined in the shared `murmur-state` crate —
//! `murmurctl` writes the same files on join/found, so the format
//! cannot fork between writer and reader. This shim keeps the daemon's
//! internal paths (`crate::config::…`) unchanged.

pub use murmur_state::config::{Config, Secrets};

/// ~/.local/share/murmur — secrets, roster.
pub(crate) fn data_path(name: &str) -> std::path::PathBuf {
    murmur_state::data_dir().join(name)
}

/// ~/.cache/murmur — artwork and other transient payloads.
pub(crate) fn cache_dir() -> std::path::PathBuf {
    murmur_state::config::cache_dir()
}
