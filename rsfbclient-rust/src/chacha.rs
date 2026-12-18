//! ChaCha20 stream cipher for the firebird wire encryption, as done by the
//! `ChaCha` and `ChaCha64` plugins of Firebird 4+ (`src/plugins/crypt/chacha`).
//!
//! Both use the SHA-256 of the SRP session key as the 256-bit key and the IV
//! the server sends in its plugin-specific data:
//! * `ChaCha`: 12-byte IV and a 32-bit block counter (RFC 8439 layout);
//! * `ChaCha64`: 8-byte IV and a 64-bit block counter, so the keystream does
//!   not wrap after 256 GiB.
//!
//! The 16-byte `ChaCha` plugin data includes the initial counter after the
//! 12-byte nonce. Without an explicit counter both directions start at zero.

use sha2::{Digest, Sha256};

const ROUNDS: usize = 20;
const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[derive(Clone)]
pub struct ChaCha {
    /// Words 4..16 of the state, except the counter words, which are set
    /// from `counter` for each block.
    key: [u32; 8],
    nonce: Nonce,
    counter: u64,
    block: [u8; 64],
    pos: usize,
}

#[derive(Clone, Copy)]
enum Nonce {
    /// `ChaCha`: 32-bit counter in word 12, IV in words 13..16.
    Ietf([u32; 3]),
    /// `ChaCha64`: 64-bit counter in words 12..14, IV in words 14..16.
    Wide([u32; 2]),
}

impl ChaCha {
    /// Cipher for a firebird ChaCha plugin. `session_key` is the SRP session
    /// key, `iv` the complete plugin-specific data sent by the server.
    pub fn for_session(session_key: &[u8], iv: &[u8]) -> Result<ChaCha, String> {
        let key: [u8; 32] = Sha256::digest(session_key).into();
        match iv.get(12..) {
            Some(&[a, b, c, d]) => {
                let counter = u32::from_be_bytes([a, b, c, d]);
                ChaCha::new(&key, &iv[..12], u64::from(counter))
            }
            _ => ChaCha::new(&key, iv, 0),
        }
    }

    pub fn new(key: &[u8; 32], iv: &[u8], counter: u64) -> Result<ChaCha, String> {
        let word = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let nonce = match iv.len() {
            12 => Nonce::Ietf([word(&iv[0..]), word(&iv[4..]), word(&iv[8..])]),
            8 => Nonce::Wide([word(&iv[0..]), word(&iv[4..])]),
            len => return Err(format!("Invalid ChaCha IV length: {} bytes", len)),
        };
        let mut words = [0; 8];
        for (i, w) in words.iter_mut().enumerate() {
            *w = word(&key[i * 4..]);
        }
        let mut cipher = ChaCha {
            key: words,
            nonce,
            counter,
            block: [0; 64],
            pos: 0,
        };
        cipher.refill();
        Ok(cipher)
    }

    fn refill(&mut self) {
        let mut state = [0u32; 16];
        state[..4].copy_from_slice(&CONSTANTS);
        state[4..12].copy_from_slice(&self.key);
        match self.nonce {
            Nonce::Ietf(iv) => {
                state[12] = self.counter as u32;
                state[13..16].copy_from_slice(&iv);
            }
            Nonce::Wide(iv) => {
                state[12] = self.counter as u32;
                state[13] = (self.counter >> 32) as u32;
                state[14..16].copy_from_slice(&iv);
            }
        }

        let mut x = state;
        for _ in 0..ROUNDS / 2 {
            quarter_round(&mut x, 0, 4, 8, 12);
            quarter_round(&mut x, 1, 5, 9, 13);
            quarter_round(&mut x, 2, 6, 10, 14);
            quarter_round(&mut x, 3, 7, 11, 15);
            quarter_round(&mut x, 0, 5, 10, 15);
            quarter_round(&mut x, 1, 6, 11, 12);
            quarter_round(&mut x, 2, 7, 8, 13);
            quarter_round(&mut x, 3, 4, 9, 14);
        }
        for (i, (out, init)) in x.iter().zip(state.iter()).enumerate() {
            self.block[i * 4..i * 4 + 4].copy_from_slice(&out.wrapping_add(*init).to_le_bytes());
        }
        self.pos = 0;
    }

    pub(crate) fn process(&mut self, input: &[u8], output: &mut [u8]) {
        assert!(input.len() == output.len());
        for (x, y) in input.iter().zip(output.iter_mut()) {
            if self.pos == self.block.len() {
                self.counter = match self.nonce {
                    // The IETF layout has a 32-bit counter, as in Firebird.
                    Nonce::Ietf(_) => (self.counter as u32).wrapping_add(1) as u64,
                    Nonce::Wide(_) => self.counter.wrapping_add(1),
                };
                self.refill();
            }
            *y = *x ^ self.block[self.pos];
            self.pos += 1;
        }
    }
}

fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, k) in key.iter_mut().enumerate() {
            *k = i as u8;
        }
        key
    }

    /// RFC 8439, section 2.4.2: encryption with a 12-byte nonce, counter 1.
    #[test]
    fn rfc8439_encryption() {
        let nonce = hex::decode("000000000000004a00000000").unwrap();
        let plain = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected = hex::decode(
            "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0b\
             f91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d8\
             07ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736\
             5af90bbf74a35be6b40b8eedf2785e42874d",
        )
        .unwrap();
        let mut cipher = ChaCha::new(&key(), &nonce, 1).unwrap();
        let mut out = vec![0; plain.len()];
        cipher.process(plain, &mut out);
        assert_eq!(out, expected);
    }

    /// The 64-bit counter layout carries into word 13, where the IETF layout
    /// keeps its IV.
    #[test]
    fn wide_counter_carries_into_the_high_word() {
        let iv = [7u8; 8];
        let mut a = ChaCha::new(&key(), &iv, u32::MAX as u64).unwrap();
        let mut skip = [0u8; 64];
        a.process(&[0u8; 64], &mut skip);
        let mut next = [0u8; 64];
        a.process(&[0u8; 64], &mut next);

        let mut b = ChaCha::new(&key(), &iv, 1 << 32).unwrap();
        let mut expected = [0u8; 64];
        b.process(&[0u8; 64], &mut expected);
        assert_eq!(next, expected);
    }

    #[test]
    fn decrypts_what_it_encrypts_across_blocks() {
        let iv = [1u8; 12];
        let plain: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let mut enc = vec![0; plain.len()];
        let mut writer = ChaCha::for_session(b"session key", &iv).unwrap();
        // Uneven chunks, as the socket hands them out.
        for (p, e) in plain.chunks(37).zip(enc.chunks_mut(37)) {
            writer.process(p, e);
        }
        let mut dec = vec![0; plain.len()];
        ChaCha::for_session(b"session key", &iv)
            .unwrap()
            .process(&enc, &mut dec);
        assert_eq!(dec, plain);
    }

    #[test]
    fn rejects_other_iv_lengths() {
        assert!(ChaCha::new(&key(), &[0; 16], 0).is_err());
    }
}
