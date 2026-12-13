use super::{Bits, Token};

#[derive(Clone, Copy, Default)]
struct Code {
    value: u16,
    width: u8,
}

impl Bits {
    fn symbol(&mut self, code: Code) {
        self.put(code.value, code.width);
    }

    fn extra(&mut self, value: u16, width: u8) {
        self.put(value & ((1 << width) - 1), width);
    }
}

// Merge two sorted queues (leaves and internal nodes). On ties take a leaf
// first. Record parent links so one reverse pass gives the depth histogram.
fn depths<const N: usize>(leaves: &[(u16, usize)], limit: usize) -> [usize; 16] {
    let n = leaves.len();
    let mut counts = [0; 16];
    if n < 2 {
        counts[1] = n;
        return counts;
    }
    let mut weights = [0u32; N];
    let mut parent = [0; N];
    let mut leaf_parent = [0; N];
    let (mut leaf, mut branch) = (0, 0);
    for node in 0..n - 1 {
        for _ in 0..2 {
            if leaf < n && (branch == node || u32::from(leaves[leaf].0) <= weights[branch]) {
                weights[node] += u32::from(leaves[leaf].0);
                leaf_parent[leaf] = node;
                leaf += 1;
            } else {
                weights[node] += weights[branch];
                parent[branch] = node;
                branch += 1;
            }
        }
    }
    let mut depth = [0usize; N];
    for i in (0..n - 2).rev() {
        depth[i] = depth[parent[i]] + 1;
    }
    for &p in &leaf_parent[..n] {
        counts[(depth[p] + 1).min(limit)] += 1;
    }

    // Clamping deep codes can overfill the tree. Split the longest
    // shorter code and drop one maximum-length code per excess slot.
    let slots: usize = (1..=limit).map(|i| counts[i] << (limit - i)).sum();
    for _ in (1 << limit)..slots {
        let i = (1..limit)
            .rev()
            .find(|&i| counts[i] > 0)
            .expect("shorter prefix");
        counts[i] -= 1;
        counts[i + 1] += 2;
        counts[limit] -= 1;
    }
    counts
}

fn canonical<const N: usize>(widths: [u8; N]) -> [Code; N] {
    let mut counts = [0u16; 16];
    for &w in &widths {
        counts[w as usize] += 1;
    }
    let mut next = [0u16; 16];
    for i in 2..16 {
        next[i] = (next[i - 1] + counts[i - 1]) * 2;
    }
    widths.map(|width| {
        if width == 0 {
            return Code::default();
        }
        let code = &mut next[width as usize];
        let value = code.reverse_bits() >> (16 - width);
        *code += 1;
        Code { value, width }
    })
}

fn tree<const N: usize>(freq: [u16; N], limit: usize) -> [Code; N] {
    let mut leaves = [(0, 0); N];
    let mut n = 0;
    for (i, f) in freq.into_iter().enumerate() {
        if f != 0 {
            leaves[n] = (f, i);
            n += 1;
        }
    }
    leaves[..n].sort_unstable();
    let counts = depths::<N>(&leaves[..n], limit);
    let mut widths = [0; N];
    for (width, count) in counts.into_iter().enumerate().skip(1) {
        for &(_, sym) in &leaves[n - count..n] {
            widths[sym] = width as u8;
        }
        n -= count;
    }
    canonical(widths)
}

// RFC 1951, section 3.2.7. Code 16 repeats the previous width, 17 and
// 18 encode runs of zeroes. Runs may straddle the two alphabets.
fn pack_widths(mut widths: &[u8], packed: &mut [(u8, u8); 320]) -> usize {
    let mut n = 0;
    let mut prev = 255;
    while let Some(&w) = widths.first() {
        let max = if w == 0 {
            138
        } else if w == prev {
            6
        } else {
            1
        };
        let run = widths.iter().take(max).take_while(|&&v| v == w).count();
        let (sym, extra, used) = match (w, run) {
            (0, 11..) => (18, run - 11, run),
            (0, 3..) => (17, run - 3, run),
            (_, 3..) => (16, run - 3, run),
            _ => (w, 0, 1),
        };
        packed[n] = (sym, extra as u8);
        n += 1;
        prev = w;
        widths = &widths[used..];
    }
    n
}

fn header(out: &mut Bits, lit: &[Code], dist: &[Code]) {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let nl = lit.iter().rposition(|c| c.width > 0).unwrap_or(256) + 1;
    let nd = dist.iter().rposition(|c| c.width > 0).unwrap_or(0) + 1;
    let mut widths = [0; 320];
    for (w, code) in widths.iter_mut().zip(lit[..nl].iter().chain(&dist[..nd])) {
        *w = code.width;
    }
    let mut packed = [(0, 0); 320];
    let n = pack_widths(&widths[..nl + nd], &mut packed);
    let mut freq = [0; 19];
    for &(sym, _) in &packed[..n] {
        freq[sym as usize] += 1;
    }
    let codes = tree(freq, 7);
    let nc = ORDER
        .iter()
        .rposition(|&i| codes[i].width > 0)
        .unwrap_or(0)
        .max(3)
        + 1;
    out.put(2, 2);
    out.put((nl - 257) as u16, 5);
    out.put((nd - 1) as u16, 5);
    out.put((nc - 4) as u16, 4);
    for &i in &ORDER[..nc] {
        out.put(u16::from(codes[i].width), 3);
    }
    for &(sym, extra) in &packed[..n] {
        out.symbol(codes[sym as usize]);
        if sym >= 16 {
            out.put(u16::from(extra), [2, 3, 7][sym as usize - 16]);
        }
    }
}

// Group offsets into four length codes or two distance codes per
// extra-bit width. Length 258 has a dedicated symbol with no extra bits.
const fn group(offset: u16, shift: u8) -> (usize, u8) {
    let bits = ((offset | 1).ilog2() as u8).saturating_sub(shift);
    (((bits as usize) << shift) + (offset >> bits) as usize, bits)
}
const LENGTH: [(usize, u8); 256] = {
    let mut table = [(285, 0); 256];
    let mut i = 0;
    while i < 255 {
        let (sym, width) = group(i as u16, 2);
        table[i] = (257 + sym, width);
        i += 1;
    }
    table
};

fn tables(out: &mut Bits, tokens: &[Token], fixed: bool) -> ([Code; 288], [Code; 32]) {
    if fixed {
        let mut widths = [8; 288];
        widths[144..256].fill(9);
        widths[256..280].fill(7);
        out.put(1, 2);
        return (canonical(widths), canonical([5; 32]));
    }
    let mut lit = [0; 288];
    let mut dist = [0; 32];
    lit[256] = 1;
    for &[value, lo, hi] in tokens {
        let distance = u16::from_le_bytes([lo, hi]);
        if distance == 0 {
            lit[value as usize] += 1;
        } else {
            lit[LENGTH[value as usize].0] += 1;
            dist[group(distance - 1, 1).0] += 1;
        }
    }
    let lit = tree(lit, 15);
    let dist = tree(dist, 15);
    header(out, &lit, &dist);
    (lit, dist)
}

pub(super) fn encode(out: &mut Bits, tokens: &[Token], fixed: bool) {
    let (lit, dist) = tables(out, tokens, fixed);
    for &[value, lo, hi] in tokens {
        let distance = u16::from_le_bytes([lo, hi]);
        if distance == 0 {
            out.symbol(lit[value as usize]);
        } else {
            let (symbol, bits) = LENGTH[value as usize];
            out.symbol(lit[symbol]);
            out.extra(u16::from(value), bits);
            let (symbol, bits) = group(distance - 1, 1);
            out.symbol(dist[symbol]);
            out.extra(distance - 1, bits);
        }
    }
    out.symbol(lit[256]);
}
