//! Port of `node:src/media/bits.ts`.

use super::errors::MediaError;

/// MSB-first bit reader. Reading past the end gives `MediaError("malformed_tag")`.
pub struct BitReader<'a> {
    pos: usize,
    buf: &'a [u8],
}

impl<'a> BitReader<'a> {
    pub fn new(buf: &'a [u8]) -> BitReader<'a> {
        BitReader { pos: 0, buf }
    }

    /// Number of unread bits.
    pub fn remaining(&self) -> usize {
        self.buf.len() * 8 - self.pos
    }

    /// Skips `n` bits (an error when fewer remain). Node also rejects `n < 0`; `usize` cannot be negative.
    pub fn skip(&mut self, n: usize) -> Result<(), MediaError> {
        if self.remaining() < n {
            return Err(MediaError::new("malformed_tag"));
        }
        self.pos += n;
        Ok(())
    }

    pub fn bit(&mut self) -> Result<u64, MediaError> {
        let byte = self.pos >> 3;
        if byte >= self.buf.len() {
            return Err(MediaError::new("malformed_tag"));
        }
        let v = (self.buf[byte] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Ok(u64::from(v))
    }

    /// `n` bits as an unsigned number (Node: a double, exact up to 2^53; callers use n <= 33).
    pub fn u(&mut self, n: u32) -> Result<u64, MediaError> {
        let mut v = 0u64;
        for _ in 0..n {
            v = v * 2 + self.bit()?;
        }
        Ok(v)
    }

    /// Unsigned Exp-Golomb.
    pub fn ue(&mut self) -> Result<u64, MediaError> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 32 {
                return Err(MediaError::new("malformed_tag"));
            }
        }
        Ok((1u64 << zeros) - 1 + self.u(zeros)?)
    }

    /// Signed Exp-Golomb.
    pub fn se(&mut self) -> Result<i64, MediaError> {
        let k = self.ue()?;
        Ok(if k % 2 == 1 {
            k.div_ceil(2) as i64
        } else {
            -((k / 2) as i64)
        })
    }

    /// AV1 variable-length code uvlc() (AV1 spec 4.10.3).
    pub fn uvlc(&mut self) -> Result<u64, MediaError> {
        let mut leading_zeros = 0u32;
        while self.bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Ok((1u64 << 32) - 1);
            }
        }
        Ok(self.u(leading_zeros)? + (1u64 << leading_zeros) - 1)
    }
}
