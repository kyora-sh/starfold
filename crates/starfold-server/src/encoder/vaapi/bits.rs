//! MSB-first bit writing for the headers the encoder packs itself, and reading for those a
//! probe decodes.

/// Reads a NAL unit from its first header byte on, without the emulation prevention bytes.
pub struct Reader {
    d: Vec<u8>,
    pos: usize,
}

impl Reader {
    pub fn new(nal: &[u8]) -> Reader {
        let mut d = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            d.push(b);
        }
        Reader { d, pos: 0 }
    }

    /// The bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn u(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.d.get(self.pos / 8).ok_or("a header is cut short")?;
            v = v << 1 | (byte >> (7 - self.pos % 8) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }

    pub fn skip(&mut self, n: u32) -> Result<(), String> {
        (0..n).try_for_each(|_| self.u(1).map(|_| ()))
    }

    pub fn flag(&mut self) -> Result<bool, String> {
        Ok(self.u(1)? == 1)
    }

    /// An Exp-Golomb number below 2^24: no header here holds a larger one.
    pub fn ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 23 {
                return Err("a header number out of range".into());
            }
        }
        Ok((1 << zeros) - 1 + self.u(zeros)?)
    }

    pub fn se(&mut self) -> Result<i32, String> {
        let k = self.ue()? as i32;
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -k / 2 })
    }

    /// Whether anything is left before the stop bit.
    pub fn more(&self) -> bool {
        let last = self.d.iter().rposition(|&b| b != 0);
        last.is_some_and(|i| self.pos < i * 8 + 7 - self.d[i].trailing_zeros() as usize)
    }
}

#[derive(Default)]
pub struct Bits {
    buf: Vec<u8>,
    len: usize,
}

impl Bits {
    pub fn new() -> Self {
        Bits::default()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn put(&mut self, n: u32, v: u64) {
        for i in (0..n).rev() {
            if self.len.is_multiple_of(8) {
                self.buf.push(0);
            }
            if (v >> i) & 1 == 1 {
                *self.buf.last_mut().unwrap() |= 0x80 >> (self.len % 8);
            }
            self.len += 1;
        }
    }

    pub fn flag(&mut self, b: bool) {
        self.put(1, b as u64);
    }

    pub fn ue(&mut self, v: u32) {
        let v = v as u64 + 1;
        let n = 64 - v.leading_zeros();
        self.put(n - 1, 0);
        self.put(n, v);
    }

    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 {
            (2 * v - 1) as u32
        } else {
            (-2 * v as i64) as u32
        });
    }

    /// A one, then zeros up to the byte boundary.
    pub fn trailing(&mut self) {
        self.put(1, 1);
        self.align(0);
    }

    pub fn align(&mut self, bit: u64) {
        while !self.len.is_multiple_of(8) {
            self.put(1, bit);
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// An RBSP as an Annex-B NAL unit: start code, the header bytes, emulation prevention.
pub fn nal(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(header);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// `v` as leb128 in exactly `n` bytes.
pub fn leb128_fixed(v: u32, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| {
            let b = ((v >> (7 * i)) & 0x7f) as u8;
            if i + 1 < n {
                b | 0x80
            } else {
                b
            }
        })
        .collect()
}
