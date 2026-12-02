//! Canonical binary encoding for media frames — the one format every
//! hop speaks: sealed inside TCP envelopes, bare in UDP datagrams, and
//! length-prefixed on the daemon's local viewer socket.
//!
//! Why binary at all: a 30fps stream of JSON+base64 frames pays the
//! serialization tax 60+ times per second (encode on the phone, parse
//! on the laptop) and inflates every frame by a third. Measured on the
//! real pipeline: ~1ms per frame per hop — exactly the milliseconds the
//! decode loop was missing when the backlog formed. JSON stays for
//! control traffic, where the cost is irrelevant and the debuggability
//! is worth it.
//!
//! Layout (all integers little-endian):
//! ```text
//!   0..2   magic "MF"
//!   2      version (1)
//!   3      flags: bit0 = keyframe, bit1 = encoder config (SPS/PPS)
//!   4..12  seq u64 — access unit number, gap detection
//!   12..20 ts u64 — phone wallclock ms at encoder dequeue
//!   20..24 payload len u32
//!   24..   H.264 access unit bytes
//! ```

pub const MAGIC: [u8; 2] = *b"MF";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaFrame {
    pub seq: u64,
    pub ts: u64,
    pub key: bool,
    pub config: bool,
    pub payload: Vec<u8>,
}

impl MediaFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push((self.key as u8) | ((self.config as u8) << 1));
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.ts.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Parse one frame out of the front of `buf`; returns the frame and
    /// the total consumed byte count. None when the buffer is short or
    /// not a media frame at all — the magic check is how transports
    /// demux binary media from JSON control text.
    pub fn decode(buf: &[u8]) -> Option<(Self, usize)> {
        if buf.len() < HEADER_LEN || buf[0..2] != MAGIC {
            return None;
        }
        if buf[2] != VERSION {
            return None;
        }
        let flags = buf[3];
        let seq = u64::from_le_bytes(buf[4..12].try_into().ok()?);
        let ts = u64::from_le_bytes(buf[12..20].try_into().ok()?);
        let len = u32::from_le_bytes(buf[20..24].try_into().ok()?) as usize;
        let total = HEADER_LEN.checked_add(len)?;
        if buf.len() < total {
            return None;
        }
        Some((
            Self {
                seq,
                ts,
                key: flags & 1 != 0,
                config: flags & 2 != 0,
                payload: buf[HEADER_LEN..total].to_vec(),
            },
            total,
        ))
    }

    /// Cheap probe for the demux: is this buffer a binary media frame?
    pub fn is_media(buf: &[u8]) -> bool {
        buf.len() >= 3 && buf[0..2] == MAGIC && buf[2] == VERSION
    }
}

/// UDP datagram plaintext — the lossy media plane. Sealed whole with
/// the family key (nonce || ciphertext, exactly like envelopes), so a
/// datagram is self-authenticating and needs no routing metadata:
/// anyone without the key produces noise that fails AEAD.
///
/// Why fragmentation at all: keyframes at mirror quality run 10-30KB,
/// far over any MTU. IP fragmentation is loss-multiplicative (one lost
/// fragment kills the whole datagram at the IP layer, invisible to us)
/// — application fragments make loss visible per-piece, and a missing
/// piece just means a dropped frame, which FIR heals in one interval.
///
/// Layout (little-endian):
/// ```text
///   0..2   magic "MU"
///   2      version (1)
///   3      flags: bit0 = keyframe, bit1 = encoder config
///   4..12  frame_seq u64 — matches the canonical frame's seq
///   12..14 frag_idx u16
///   14..16 frag_count u16
///   16..24 ts u64 — copied per fragment; reassembly pays no lookup
///   24..   fragment payload
/// ```
pub mod dgram {
    pub const MAGIC: [u8; 2] = *b"MU";
    pub const VERSION: u8 = 1;
    pub const HEADER_LEN: usize = 24;
    /// Payload cap per datagram: under the 1500 MTU with the AEAD
    /// overhead (40 bytes) and IP/UDP headers (28-48) accounted for.
    pub const MAX_FRAGMENT: usize = 1400;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Fragment {
        pub frame_seq: u64,
        pub ts: u64,
        pub key: bool,
        pub config: bool,
        pub frag_idx: u16,
        pub frag_count: u16,
        pub payload: Vec<u8>,
    }

    pub fn encode(f: &Fragment) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + f.payload.len());
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push((f.key as u8) | ((f.config as u8) << 1));
        out.extend_from_slice(&f.frame_seq.to_le_bytes());
        out.extend_from_slice(&f.frag_idx.to_le_bytes());
        out.extend_from_slice(&f.frag_count.to_le_bytes());
        out.extend_from_slice(&f.ts.to_le_bytes());
        out.extend_from_slice(&f.payload);
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Fragment> {
        if buf.len() < HEADER_LEN || buf[0..2] != MAGIC || buf[2] != VERSION {
            return None;
        }
        let flags = buf[3];
        Some(Fragment {
            frame_seq: u64::from_le_bytes(buf[4..12].try_into().ok()?),
            frag_idx: u16::from_le_bytes(buf[12..14].try_into().ok()?),
            frag_count: u16::from_le_bytes(buf[14..16].try_into().ok()?),
            ts: u64::from_le_bytes(buf[16..24].try_into().ok()?),
            key: flags & 1 != 0,
            config: flags & 2 != 0,
            payload: buf[HEADER_LEN..].to_vec(),
        })
    }

    /// Split a canonical media frame's payload into MTU-safe fragments.
    pub fn fragmentize(frame: &super::MediaFrame) -> Vec<Fragment> {
        let count = frame.payload.len().div_ceil(MAX_FRAGMENT).max(1) as u16;
        (0..count)
            .map(|i| {
                let start = i as usize * MAX_FRAGMENT;
                let end = ((i + 1) as usize * MAX_FRAGMENT).min(frame.payload.len());
                Fragment {
                    frame_seq: frame.seq,
                    ts: frame.ts,
                    key: frame.key,
                    config: frame.config,
                    frag_idx: i,
                    frag_count: count,
                    payload: frame.payload[start..end].to_vec(),
                }
            })
            .collect()
    }

    /// Reassembly shelf: fragments of one frame, complete or expired.
    /// Expiry is the loss path — an incomplete frame never reaches the
    /// decoder, the seq gap fires FIR downstream, and the encoder
    /// restarts the chain. Bounded waiting, never a leak.
    pub struct Reassembler {
        frames: std::collections::HashMap<u64, Partial>,
        cap: usize,
    }

    struct Partial {
        ts: u64,
        key: bool,
        config: bool,
        frag_count: u16,
        have: Vec<Option<Vec<u8>>>,
        arrived: std::time::Instant,
    }

    impl Reassembler {
        pub fn new() -> Self {
            Self { frames: std::collections::HashMap::new(), cap: 8 }
        }

        /// Feed one fragment; a complete frame comes out exactly once.
        pub fn push(&mut self, f: Fragment) -> Option<super::MediaFrame> {
            if f.frag_count == 0 || f.frag_idx >= f.frag_count {
                return None;
            }
            // Evict expired partials on traffic — no timer needed.
            let cap = self.cap;
            self.frames.retain(|_, p| p.arrived.elapsed().as_millis() < 500);
            if self.frames.len() >= cap {
                if let Some(oldest) = self.frames.keys().next().copied() {
                    self.frames.remove(&oldest);
                }
            }
            let p = self.frames.entry(f.frame_seq).or_insert_with(|| Partial {
                ts: f.ts,
                key: f.key,
                config: f.config,
                frag_count: f.frag_count,
                have: vec![None; f.frag_count as usize],
                arrived: std::time::Instant::now(),
            });
            if p.frag_count != f.frag_count {
                return None;
            }
            p.have[f.frag_idx as usize] = Some(f.payload);
            if p.have.iter().all(|x| x.is_some()) {
                let p = self.frames.remove(&f.frame_seq)?;
                let mut payload = Vec::new();
                for piece in p.have.into_iter().flatten() {
                    payload.extend_from_slice(&piece);
                }
                return Some(super::MediaFrame {
                    seq: f.frame_seq,
                    ts: p.ts,
                    key: p.key,
                    config: p.config,
                    payload,
                });
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let f = MediaFrame {
            seq: 42,
            ts: 1_700_000_000_123,
            key: true,
            config: false,
            payload: vec![0x65, 0x88, 0x84, 0x00, 0xFF],
        };
        let enc = f.encode();
        assert!(MediaFrame::is_media(&enc));
        let (dec, used) = MediaFrame::decode(&enc).unwrap();
        assert_eq!(dec, f);
        assert_eq!(used, enc.len());
    }

    #[test]
    fn json_is_not_media() {
        assert!(!MediaFrame::is_media(br#"{"type":"frame"}"#));
        assert!(MediaFrame::decode(br#"{"type":"frame"}"#).is_none());
    }

    #[test]
    fn truncated_never_panics() {
        let f = MediaFrame { seq: 1, ts: 2, key: false, config: true, payload: vec![1, 2, 3] };
        let enc = f.encode();
        for cut in 0..enc.len() {
            assert!(MediaFrame::decode(&enc[..cut]).is_none());
        }
    }

    #[test]
    fn datagram_roundtrip_and_reassembly() {
        let frame = MediaFrame {
            seq: 9, ts: 123, key: true, config: false,
            payload: vec![7u8; dgram::MAX_FRAGMENT * 2 + 300],
        };
        let frags = dgram::fragmentize(&frame);
        assert_eq!(frags.len(), 3);
        let mut r = dgram::Reassembler::new();
        assert!(r.push(frags[0].clone()).is_none());
        assert!(r.push(frags[2].clone()).is_none()); // reordering is fine
        let out = r.push(frags[1].clone()).expect("complete on last piece");
        assert_eq!(out, frame);
        // the encoded form parses back to the same fragment
        let enc = dgram::encode(&frags[0]);
        assert_eq!(dgram::decode(&enc).unwrap(), frags[0]);
    }

    #[test]
    fn reassembler_drops_incomplete() {
        let frame = MediaFrame {
            seq: 1, ts: 1, key: false, config: false,
            payload: vec![1u8; dgram::MAX_FRAGMENT + 10],
        };
        let frags = dgram::fragmentize(&frame);
        let mut r = dgram::Reassembler::new();
        assert!(r.push(frags[0].clone()).is_none());
        // second piece never arrives — nothing comes out, no panic
    }
}
