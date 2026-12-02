use crate::{DeviceId, FamilyKey, Message, PROTO_VERSION, SERVER_ROUTE};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Where a frame goes. Serialized inside the `to` field:
/// `"*"` = all live family devices except sender, `"@server"` = control-plane,
/// `"<device-hex>"` = a single device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    All,
    Server,
    Device(DeviceId),
}

impl Route {
    pub fn device(id: DeviceId) -> Self {
        Self::Device(id)
    }
}

impl Serialize for Route {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Route::All => s.serialize_str("*"),
            Route::Server => s.serialize_str(SERVER_ROUTE),
            Route::Device(id) => s.serialize_str(&id.to_string()),
        }
    }
}

impl<'de> Deserialize<'de> for Route {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.as_str() {
            "*" => Ok(Route::All),
            SERVER_ROUTE => Ok(Route::Server),
            _ => s
                .parse()
                .map(Route::Device)
                .map_err(serde::de::Error::custom),
        }
    }
}

mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(&s)
            .map_err(serde::de::Error::custom)
    }
}

/// The only thing the server ever sees. `payload` is either
/// - a cleartext JSON [`crate::Control`] when `to == Route::Server` or during
///   pairing, or
/// - `FamilyKey::seal(serde_json(Message))` for all device traffic.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    pub from: DeviceId,
    pub to: Route,
    pub seq: u64,
    #[serde(with = "b64")]
    pub payload: Vec<u8>,
}

impl Envelope {
    /// Wrap and encrypt an E2E message for `to`.
    pub fn seal(
        from: DeviceId,
        to: Route,
        seq: u64,
        key: &FamilyKey,
        msg: &Message,
    ) -> anyhow::Result<Self> {
        // Media frames travel sealed as canonical binary — JSON+base64
        // would cost a millisecond-class serialization tax per frame
        // per hop, and media is the only traffic where that matters.
        // Everything else stays JSON: cheap, debuggable, correct.
        let pt = match msg {
            Message::ScreenFrame { seq, key: k, config, ts, data_b64 } => {
                crate::media::MediaFrame {
                    seq: *seq,
                    ts: *ts,
                    key: *k,
                    config: *config,
                    payload: data_b64.clone(),
                }
                .encode()
            }
            _ => serde_json::to_vec(msg)?,
        };
        anyhow::ensure!(
            pt.len() <= crate::MAX_PAYLOAD,
            "message over wire cap ({}B > {}B) — dropped, never truncated",
            pt.len(),
            crate::MAX_PAYLOAD,
        );
        Ok(Self {
            v: PROTO_VERSION,
            from,
            to,
            seq,
            payload: key.seal(&pt)?,
        })
    }

    /// Wrap a cleartext control message.
    pub fn control(
        from: DeviceId,
        to: Route,
        seq: u64,
        ctl: &crate::Control,
    ) -> anyhow::Result<Self> {
        let payload = serde_json::to_vec(ctl)?;
        anyhow::ensure!(
            payload.len() <= crate::MAX_PAYLOAD,
            "control frame over wire cap ({}B > {}B)",
            payload.len(),
            crate::MAX_PAYLOAD,
        );
        Ok(Self {
            v: PROTO_VERSION,
            from,
            to,
            seq,
            payload,
        })
    }

    /// Decrypt payload into an E2E message.
    pub fn open(&self, key: &FamilyKey) -> anyhow::Result<Message> {
        let pt = key.open(&self.payload)?;
        // Demux by magic: binary media frames never parse as JSON and
        // JSON never starts with "MF\x01" — the check is exact.
        if crate::media::MediaFrame::is_media(&pt) {
            let (mf, _) = crate::media::MediaFrame::decode(&pt)
                .ok_or_else(|| anyhow::anyhow!("truncated media frame"))?;
            return Ok(Message::ScreenFrame {
                seq: mf.seq,
                key: mf.key,
                config: mf.config,
                ts: mf.ts,
                data_b64: mf.payload,
            });
        }
        Ok(serde_json::from_slice(&pt)?)
    }

    /// Parse payload as a cleartext control message.
    pub fn control_payload(&self) -> anyhow::Result<crate::Control> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("envelope is serializable")
    }

    pub fn from_json(s: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            s.len() <= crate::MAX_ENVELOPE_JSON,
            "envelope over wire cap ({}B > {}B)",
            s.len(),
            crate::MAX_ENVELOPE_JSON,
        );
        Ok(serde_json::from_str(s)?)
    }

    /// Drop-check for ingress: a peer on a different protocol version
    /// can't be reasoned with — its frames must die here, loudly.
    pub fn proto_mismatch(&self) -> bool {
        self.v != PROTO_VERSION
    }
}
