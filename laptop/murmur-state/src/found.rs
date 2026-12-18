//! `murmurctl found` — found a LAN-only (serverless) family on this
//! machine. The founder mints its own credentials: the token is only
//! ever sent to a relay, and there is none — the family key
//! authenticates links. Everything else (invites, joins) happens over
//! the LAN mesh.

use murmur_proto::{AuthToken, DeviceId, FamilyKey};

use crate::config::{self, Config, Secrets};

pub fn found(name: Option<String>, family_name: Option<String>) -> anyhow::Result<DeviceId> {
    let name = name
        .or_else(config::hostname)
        .unwrap_or_else(|| "murmur-laptop".into());
    let id = DeviceId::random();
    let cfg = Config {
        family_kind: murmur_proto::FamilyKind::Serverless,
        server_url: String::new(),
        name,
        ..Config::default()
    };
    let secrets = Secrets {
        device_id: id.to_string(),
        auth_token_hex: AuthToken::random().to_hex(),
        family_key_hex: hex::encode(FamilyKey::random().0),
        family_name: family_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        ..Secrets::default()
    };
    config::provision(&cfg, &secrets)?;
    Ok(id)
}
