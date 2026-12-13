//! RGB8 density graphs. Preserve the adaptive filter order and tie breaks of png 0.18.
use super::{HEIGHT, Rgb, WIDTH};
use std::io::{self, Write};

mod deflate;

const STRIDE: usize = WIDTH * 3;
const BACKGROUND: Rgb = [30, 40, 47];

fn paeth(left: u8, up: u8, corner: u8) -> u8 {
    // FPNGE's byte-wide Paeth identity. The corner can only win when
    // the two differences have opposite signs, and must win strictly.
    let a = up.abs_diff(corner);
    let b = left.abs_diff(corner);
    let between = (left < corner) != (up < corner);
    if between && a.abs_diff(b) < a.min(b) {
        corner
    } else if a <= b {
        left
    } else {
        up
    }
}

// Each column is background, the first pixel of a bar, or inside a bar.
// The fourth state supplies the zero pixels just left of the image.
// Index by (left state, current state) to cover all four filter inputs.
fn filter_row(tops: &[u16; WIDTH], y: u16, palette: [(Rgb, Rgb); 4], row: &mut [u8]) {
    let mut transitions = [0u8; WIDTH];
    let mut counts = [0u32; 16];
    let mut left = 3;
    for (&top, pair) in tops.iter().zip(&mut transitions) {
        let state = u8::from(top <= y) + u8::from(top < y);
        *pair = left * 4 + state;
        counts[usize::from(*pair)] += 1;
        left = state;
    }

    // Score each distinct transition once. The last equal score wins,
    // except that the first zero score terminates the search.
    let mut residuals = [[[0; 3]; 16]; 4];
    let mut costs = [0u32; 4];
    for (pair, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let (left, corner) = palette[pair / 4];
        let (pixel, up) = palette[pair % 4];
        for i in 0..3 {
            let predictions = [
                up[i],
                left[i],
                left[i].midpoint(up[i]),
                paeth(left[i], up[i], corner[i]),
            ];
            for (k, prediction) in predictions.into_iter().enumerate() {
                let diff = pixel[i].wrapping_sub(prediction);
                residuals[k][pair][i] = diff;
                costs[k] += count * u32::from(diff.cast_signed().unsigned_abs());
            }
        }
    }
    let mut best = 0;
    for k in 1..4 {
        if costs[best] != 0 && costs[k] <= costs[best] {
            best = k;
        }
    }
    row[0] = [2, 1, 3, 4][best];
    for (pixel, pair) in row[1..].as_chunks_mut::<3>().0.iter_mut().zip(transitions) {
        *pixel = residuals[best][usize::from(pair)];
    }
}

fn filter_pixels(tops: &[u16; WIDTH], colors: &[Rgb; HEIGHT]) -> Vec<u8> {
    let mut pixels = vec![0; (STRIDE + 1) * HEIGHT];
    let mut prev_bg = [0; 3];
    let mut prev_bar = [0; 3];
    for (y, (&bar, row)) in colors
        .iter()
        .zip(pixels.as_chunks_mut::<{ STRIDE + 1 }>().0)
        .enumerate()
    {
        let palette = [
            (BACKGROUND, prev_bg),
            (bar, prev_bg),
            (bar, prev_bar),
            ([0; 3], [0; 3]),
        ];
        filter_row(tops, y as u16, palette, row);
        prev_bg = BACKGROUND;
        prev_bar = bar;
    }
    pixels
}

const CRC: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ if crc % 2 == 1 { 0xedb8_8320 } else { 0 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn chunk(out: &mut impl Write, tag: [u8; 4], data: &[u8]) -> io::Result<()> {
    let mut crc = !0u32;
    for &byte in tag.iter().chain(data) {
        crc = (crc >> 8) ^ CRC[usize::from(crc as u8 ^ byte)];
    }
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(&tag)?;
    out.write_all(data)?;
    out.write_all(&(!crc).to_be_bytes())
}

pub(super) fn write_graph(
    mut out: impl Write,
    tops: &[u16; WIDTH],
    colors: &[Rgb; HEIGHT],
) -> io::Result<()> {
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut header = [0; 13];
    header[..4].copy_from_slice(&(WIDTH as u32).to_be_bytes());
    header[4..8].copy_from_slice(&(HEIGHT as u32).to_be_bytes());
    header[8..10].copy_from_slice(&[8, 2]);
    chunk(&mut out, *b"IHDR", &header)?;
    let pixels = filter_pixels(tops, colors);
    chunk(&mut out, *b"IDAT", &deflate::compress(&pixels))?;
    chunk(&mut out, *b"IEND", &[])
}
