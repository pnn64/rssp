//! The graph encoder only needs one zlib configuration. Match the level 6
//! search, block boundaries and Huffman tie breaks of `miniz_oxide` 0.8.9.
//! See LICENSE-miniz for the MIT notice.
mod huffman;

const WINDOW: usize = 32768;
const MAX_LEN: usize = 258;
const BLOCK_LIMIT: usize = 65536 - 8;

struct Chains {
    head: [u16; WINDOW],
    prev: [u16; WINDOW],
}

impl Chains {
    // Index every 3-byte start through the current position. Only the low
    // 16 bits are needed since a candidate can be at most one window back.
    fn insert(&mut self, data: &[u8], start: usize, end: usize) {
        // Flat parts of a graph become runs of zeroes after filtering.
        // Consecutive zero triples all link to their immediate predecessor.
        let index = start % WINDOW;
        let input = &data[start..end];
        let (blocks, tail) = input.as_chunks::<16>();
        if end - start >= 32
            && index + input.len() <= WINDOW
            && blocks.iter().all(|block| *block == [0; 16])
            && tail.iter().all(|&b| b == 0)
        {
            let last = end - 3;
            self.prev[index] = std::mem::replace(&mut self.head[0], last as u16);
            for (offset, slot) in self.prev[index + 1..=last % WINDOW].iter_mut().enumerate() {
                *slot = (start + offset) as u16;
            }
            return;
        }
        for (i, &[a, b, c]) in input.array_windows::<3>().enumerate() {
            let hash = ((usize::from(a) << 10) ^ (usize::from(b) << 5) ^ usize::from(c)) % WINDOW;
            let pos = start + i;
            self.prev[pos % WINDOW] = std::mem::replace(&mut self.head[hash], pos as u16);
        }
    }

    fn longest(&self, data: &[u8], pos: usize, mut len: usize) -> (usize, usize) {
        let input = &data[pos..];
        let limit = input.len().min(MAX_LEN);
        if len >= limit {
            return (0, 0);
        }
        let max_dist = (WINDOW - limit).min(pos);
        let mut best = 0;
        let mut probe = pos;
        // Level 6 budgets 128 probes (32 for long matches), rounded up
        // to triples. A matching suffix consumes the rest of its triple.
        let rounds = if len < 32 { 43 } else { 11 };
        'search: for _ in 0..rounds {
            for _ in 0..3 {
                let link = self.prev[probe % WINDOW];
                let dist = usize::from((pos as u16).wrapping_sub(link));
                if link == 0 || dist > max_dist || dist == 0 {
                    break 'search;
                }
                probe = pos - dist;
                if data[probe + len - 1..=probe + len] != input[len - 1..=len] {
                    continue;
                }
                let candidate = &data[probe..];
                if input[..2] == candidate[..2] {
                    let matched = 2 + prefix_len(&input[2..limit], &candidate[2..limit]);
                    if matched > len {
                        len = matched;
                        best = dist;
                        if len == limit {
                            break 'search;
                        }
                    }
                }
                continue 'search;
            }
        }
        if best == 0 || (len == 3 && best >= 8192) || pos % WINDOW == best {
            (0, 0)
        } else {
            (len, best)
        }
    }
}

fn prefix_len(a: &[u8], b: &[u8]) -> usize {
    let (a8, tail_a) = a.as_chunks::<8>();
    let (b8, tail_b) = b.as_chunks::<8>();
    for (i, (&x, &y)) in a8.iter().zip(b8).enumerate() {
        let bits = u64::from_le_bytes(x) ^ u64::from_le_bytes(y);
        if bits != 0 {
            return i * 8 + bits.trailing_zeros() as usize / 8;
        }
    }
    a8.len() * 8
        + tail_a
            .iter()
            .zip(tail_b)
            .take_while(|(x, y)| x == y)
            .count()
}

// A zero distance marks a literal. For a match, store length minus three.
type Token = [u8; 3];

struct Bits {
    bytes: Vec<u8>,
    pending: u32,
    count: u8,
}

impl Bits {
    fn put(&mut self, value: u16, width: u8) {
        self.pending |= u32::from(value) << self.count;
        self.count += width;
        while self.count >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.count -= 8;
        }
    }

    fn align(&mut self) {
        if self.count != 0 {
            self.put(0, 8 - self.count);
        }
    }

    fn block(&mut self, data: &[u8], tokens: &[Token], last: bool) {
        self.put(u16::from(last), 1);
        let saved = (self.bytes.len(), self.pending, self.count);
        huffman::encode(self, tokens, data.len() < 48);
        if (33..=WINDOW).contains(&data.len()) && self.bytes.len() - saved.0 + 1 >= data.len() {
            self.bytes.truncate(saved.0);
            self.pending = saved.1;
            self.count = saved.2;
            self.put(0, 2);
            self.align();
            let size = data.len() as u16;
            self.bytes.extend_from_slice(&size.to_le_bytes());
            self.bytes.extend_from_slice(&(!size).to_le_bytes());
            self.bytes.extend_from_slice(data);
        }
    }
}

// One extra flag byte per eight tokens in the reference block accounting.
// A pending short match is emitted only after probing its next position.
#[allow(clippy::large_stack_arrays)] // 128 KiB once on the CLI main thread, no recursion.
fn write_blocks(data: &[u8], out: &mut Bits) {
    let mut chains = Chains {
        head: [0; WINDOW],
        prev: [0; WINDOW],
    };
    let mut tokens = Vec::with_capacity((BLOCK_LIMIT + 8) * 8 / 9);
    let mut start = 0;
    let mut pos = 0;
    let mut indexed = 0;
    let mut pending = (0, 0);
    let mut size = 0;
    while pos < data.len() {
        chains.insert(data, indexed, (pos + 3).min(data.len()));
        indexed = pos + 1;
        let (len, dist) = chains.longest(data, pos, pending.0.max(2));
        if pending.0 != 0 && len <= pending.0 {
            let [lo, hi] = (pending.1 as u16).to_le_bytes();
            tokens.push([(pending.0 - 3) as u8, lo, hi]);
            pos += pending.0 - 1;
            pending = (0, 0);
            size += 3;
        } else {
            if pending.0 != 0 {
                tokens.push([data[pos - 1], 0, 0]);
                size += 1;
            }
            if len >= 128 {
                let [lo, hi] = (dist as u16).to_le_bytes();
                tokens.push([(len - 3) as u8, lo, hi]);
                pos += len;
                pending = (0, 0);
                size += 3;
            } else {
                if len == 0 {
                    tokens.push([data[pos], 0, 0]);
                    size += 1;
                }
                pending = (len, dist);
                pos += 1;
            }
        }
        let used = size + 1 + tokens.len() / 8;
        let end = pos - usize::from(pending.0 != 0);
        let raw_len = end - start;
        if used > BLOCK_LIMIT || (raw_len > 31 * 1024 && used * 115 / 128 >= raw_len) {
            out.block(&data[start..end], &tokens, false);
            start = end;
            tokens.clear();
            size = 0;
        }
    }
    out.block(&data[start..], &tokens, true);
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // 5552 is the largest safe batch before reducing the sums modulo 65521.
    for block in data.chunks(5552) {
        let (groups, tail) = block.as_chunks::<16>();
        let mut sums = [0u32; 16];
        let mut weighted = [0u32; 16];
        b += a * (groups.len() * 16) as u32;
        for group in groups {
            for i in 0..16 {
                weighted[i] += sums[i];
                sums[i] += u32::from(group[i]);
            }
        }
        for i in 0..16 {
            a += sums[i];
            b += weighted[i] * 16 + sums[i] * (16 - i as u32);
        }
        for &byte in tail {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

pub(super) fn compress(data: &[u8]) -> Vec<u8> {
    let mut out = Bits {
        bytes: Vec::with_capacity(32768),
        pending: 0,
        count: 0,
    };
    out.bytes.extend_from_slice(&[0x78, 0x9c]);
    write_blocks(data, &mut out);
    out.align();
    out.bytes.extend_from_slice(&adler32(data).to_be_bytes());
    out.bytes
}
