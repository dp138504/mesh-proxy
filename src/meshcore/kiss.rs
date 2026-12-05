//! KISS framing (FEND-delimited, FESC-escaped), as used by the MeshCore
//! KISS modem protocol.

pub const FEND: u8 = 0xC0;
pub const FESC: u8 = 0xDB;
pub const TFEND: u8 = 0xDC;
pub const TFESC: u8 = 0xDD;

/// Largest unescaped frame (type byte + payload) the decoder accepts.
pub const MAX_FRAME: usize = 512;

/// Encode one frame: `FEND type payload... FEND`, with escaping.
pub fn encode(type_byte: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(FEND);
    for &b in std::iter::once(&type_byte).chain(payload) {
        match b {
            FEND => out.extend_from_slice(&[FESC, TFEND]),
            FESC => out.extend_from_slice(&[FESC, TFESC]),
            _ => out.push(b),
        }
    }
    out.push(FEND);
    out
}

/// Streaming decoder. Yields complete frames (type byte first).
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
    in_frame: bool,
    escaped: bool,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for &b in bytes {
            if b == FEND {
                if self.in_frame && !self.buf.is_empty() {
                    frames.push(std::mem::take(&mut self.buf));
                }
                self.buf.clear();
                self.in_frame = true;
                self.escaped = false;
                continue;
            }
            if !self.in_frame {
                continue;
            }
            if self.escaped {
                self.escaped = false;
                match b {
                    TFEND => self.buf.push(FEND),
                    TFESC => self.buf.push(FESC),
                    // Bad escape: drop the frame and wait for the next FEND.
                    _ => self.resync(),
                }
            } else if b == FESC {
                self.escaped = true;
            } else if self.buf.len() >= MAX_FRAME {
                self.resync();
            } else {
                self.buf.push(b);
            }
        }
        frames
    }

    fn resync(&mut self) {
        self.buf.clear();
        self.in_frame = false;
        self.escaped = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_delimiters() {
        assert_eq!(
            encode(0x00, &[1, FEND, 2, FESC, 3]),
            [FEND, 0x00, 1, FESC, TFEND, 2, FESC, TFESC, 3, FEND]
        );
    }

    #[test]
    fn round_trips_across_chunk_boundaries() {
        let a = encode(0x00, &[FEND, FESC, 0x42]);
        let b = encode(0x06, &[0x17]);
        let wire: Vec<u8> = [a, b].concat();
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in wire.chunks(3) {
            got.extend(d.push(chunk));
        }
        assert_eq!(got, vec![vec![0x00, FEND, FESC, 0x42], vec![0x06, 0x17]]);
    }

    #[test]
    fn ignores_noise_and_empty_frames() {
        let mut d = Decoder::default();
        assert!(d.push(&[0x55, 0x66, FEND, FEND, FEND]).is_empty());
        assert_eq!(d.push(&[0x06, 0x17, FEND]), vec![vec![0x06, 0x17]]);
    }

    #[test]
    fn resyncs_after_bad_escape_and_overlong_frame() {
        let mut d = Decoder::default();
        assert!(d.push(&[FEND, 0x00, FESC, 0x01, 0x02, FEND]).is_empty());
        let long = vec![0x11; MAX_FRAME + 1];
        assert!(d.push(&[&[FEND][..], &long, &[FEND]].concat()).is_empty());
        assert_eq!(d.push(&[0x06, 0x17, FEND]), vec![vec![0x06, 0x17]]);
    }
}
