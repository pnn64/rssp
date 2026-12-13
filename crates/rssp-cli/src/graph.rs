use std::fs::File;

mod png;

const WIDTH: usize = 1000;
const HEIGHT: usize = 400;
type Rgb = [u8; 3];

#[derive(Debug, Clone, Copy)]
pub enum ColorScheme {
    Default,
    Alternative,
}

fn gradient(scheme: ColorScheme) -> [Rgb; HEIGHT] {
    let (bottom, top): (Rgb, Rgb) = match scheme {
        ColorScheme::Default => ([0, 184, 204], [130, 0, 161]),
        ColorScheme::Alternative => ([247, 243, 51], [236, 122, 25]),
    };
    std::array::from_fn(|y| {
        let frac = (HEIGHT - 1 - y) as f64 / (HEIGHT - 1) as f64;
        std::array::from_fn(|i| {
            let start = f64::from(bottom[i]);
            (start + (f64::from(top[i]) - start) * frac).round() as u8
        })
    })
}

fn bar_tops(values: &[f64], max_nps: f64) -> [u16; WIDTH] {
    if values.is_empty() || max_nps <= 0.0 || max_nps.is_nan() {
        return [HEIGHT as u16; WIDTH];
    }
    let width = WIDTH as f64 / values.len() as f64;
    let height = |i: usize| (values[i] / max_nps).min(1.0) * HEIGHT as f64;
    std::array::from_fn(|x| {
        let x = x as f64;
        let i = (x / width).floor() as usize;
        if i >= values.len() {
            return HEIGHT as u16;
        }
        let frac = (i as f64).mul_add(-width, x) / width;
        let start = height(i);
        let end = height((i + 1).min(values.len() - 1));
        let bar = frac.mul_add(end - start, start).round() as u32;
        (HEIGHT as u32).saturating_sub(bar) as u16
    })
}

pub fn generate_density_graph_png(
    measure_nps_vec: &[f64],
    max_nps: f64,
    short_hash: &str,
    color_scheme: ColorScheme,
) -> std::io::Result<()> {
    let tops = bar_tops(measure_nps_vec, max_nps);
    let colors = gradient(color_scheme);
    let suffix = match color_scheme {
        ColorScheme::Default => ".png",
        ColorScheme::Alternative => "-alt.png",
    };
    let mut filename = String::with_capacity(short_hash.len() + suffix.len());
    filename.push_str(short_hash);
    filename.push_str(suffix);
    let file = File::create(filename)?;
    png::write_graph(file, &tops, &colors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;

    #[test]
    #[ignore = "explicit graph benchmark, run alone with RSSP_PASS_ITERS=10"]
    fn graph_perf() {
        for n in [0, 32, 1000] {
            let values: Vec<_> = (0..n).map(|i| f64::from(i * 71 % 103)).collect();
            let mut out = Vec::with_capacity(65536);
            crate::perf::measure(&format!("graph/{n}"), WIDTH * HEIGHT, || {
                out.clear();
                let tops = bar_tops(black_box(&values), 103.0);
                let colors = gradient(black_box(ColorScheme::Default));
                png::write_graph(&mut out, &tops, &colors).expect("graph");
                black_box(&out);
            });
        }
    }

    #[test]
    fn graph_bytes() {
        // First eight SHA-1 bytes of the complete png 0.18.1 files from
        // 9e52485. Regenerate with that CLI renderer only if the format changes.
        for (n, normal, alt) in [
            (0, "8a6f062aa2a9ed69", "8a6f062aa2a9ed69"),
            (2, "9bbcbdfa7a5adbce", "7ec1713dfcc93e6c"),
            (32, "b76b2c5ae390588f", "8cf58844587d9964"),
            (997, "cb88a36ef6efd4b4", "320eca8b6e602266"),
            (1000, "02b6b3136335f0dd", "a703d48749c5e80a"),
            (2048, "fa4c441a6fd4085f", "f3a3ca85e2152c2c"),
        ] {
            let values: Vec<_> = (0..n)
                .map(|i| {
                    f64::from(if n == 997 {
                        (i * i * 31 + 29 * i) % 103
                    } else {
                        i * 71 % 103
                    })
                })
                .collect();
            let tops = bar_tops(&values, 103.0);
            for (scheme, expected) in [
                (ColorScheme::Default, normal),
                (ColorScheme::Alternative, alt),
            ] {
                let mut out = Vec::new();
                png::write_graph(&mut out, &tops, &gradient(scheme)).expect("graph");
                assert_eq!(
                    rssp::hash::compute_chart_hash(&out, ""),
                    expected,
                    "{n} {scheme:?}"
                );
            }
        }
    }
}
