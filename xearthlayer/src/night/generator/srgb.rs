//! The sRGB transfer of night lighting, in one place: stored bytes to linear
//! light and back, the byte tables that stand in for the `powf` of each, and
//! the luminance of written bytes.
//!
//! X-Plane applies [`SRGB_GAMMA`] to a texture's stored values; the lit
//! generator, the LED stage and the mip chain all go through here.

use std::sync::OnceLock;

use super::led::luminance;

/// Gamma of the sRGB decode X-Plane applies to a texture's stored values.
pub const SRGB_GAMMA: f32 = 2.2;

/// Stored values (0..255) to linear light.
pub(crate) fn decode(stored: [f32; 3]) -> [f32; 3] {
    stored.map(|v| (v / 255.0).clamp(0.0, 1.0).powf(SRGB_GAMMA))
}

/// Linear light to stored values (0..255).
pub(crate) fn encode(linear: [f32; 3]) -> [f32; 3] {
    linear.map(|c| c.clamp(0.0, 1.0).powf(1.0 / SRGB_GAMMA) * 255.0)
}

/// Linear light to the byte `encode` gives it, rounded to nearest and
/// clamped, exactly, for every input (NaN and anything at or below 0 give
/// 0), with no `powf`: [`ByteEncoder::byte`]. The tables are built once per
/// process; a caller encoding many values holds [`ByteEncoder::get`].
pub(crate) struct ByteEncoder {
    thresholds: &'static [f32; 255],
    /// Bucket of the first threshold (floats share a bucket when their
    /// top 16 bits do).
    first_bucket: usize,
    /// Per bucket from `first_bucket` up to 1.0, how many thresholds lie
    /// at or below the bucket's smallest float.
    starts: Vec<u8>,
}

impl ByteEncoder {
    pub(crate) fn get() -> &'static Self {
        static ENCODER: OnceLock<ByteEncoder> = OnceLock::new();
        ENCODER.get_or_init(|| {
            let thresholds = byte_thresholds();
            let first_bucket = (thresholds[0].to_bits() >> 16) as usize;
            let last_bucket = (1.0f32.to_bits() >> 16) as usize;
            let starts = (first_bucket..last_bucket)
                .map(|k| {
                    let lowest = f32::from_bits((k as u32) << 16);
                    thresholds.partition_point(|&x| x <= lowest) as u8
                })
                .collect();
            Self {
                thresholds,
                first_bucket,
                starts,
            }
        })
    }

    /// The number of thresholds at or below `linear`, counted on from
    /// where its bucket says the count starts (a step or two at most).
    pub(crate) fn byte(&self, linear: f32) -> u8 {
        if linear.is_nan() || linear <= 0.0 {
            return 0;
        }
        if linear >= 1.0 {
            return 255;
        }
        let bucket = (linear.to_bits() >> 16) as usize;
        let mut b = bucket
            .checked_sub(self.first_bucket)
            .map_or(0, |k| usize::from(self.starts[k]));
        while b < self.thresholds.len() && self.thresholds[b] <= linear {
            b += 1;
        }
        b as u8
    }
}

/// Threshold `b - 1` is the least float whose encoded value rounds to `b`
/// or more, found once by bisecting the floats from 0 to 1 (ordered by
/// their bits). Exact because the encode never decreases.
fn byte_thresholds() -> &'static [f32; 255] {
    static TABLE: OnceLock<[f32; 255]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let byte = |bits: u32| {
            encode([f32::from_bits(bits); 3])[0]
                .round()
                .clamp(0.0, 255.0) as u8
        };
        std::array::from_fn(|i| {
            let want = i as u8 + 1;
            let (mut lo, mut hi) = (0u32, 1.0f32.to_bits());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if byte(mid) >= want {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            f32::from_bits(lo)
        })
    })
}

/// Stored byte values (0..255) to linear light, exactly as [`decode`] gives
/// them (the same `powf` of the same 256 inputs), built once per process.
pub(crate) fn linear_table() -> &'static [f32; 256] {
    static TABLE: OnceLock<[f32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| std::array::from_fn(|v| decode([v as f32; 3])[0]))
}

/// The luminance of written bytes: sRGB decoded by `linear` (the
/// [`linear_table`], fetched once by the caller), Rec.709 weights.
pub(crate) fn byte_luminance(linear: &[f32; 256], c: [u8; 3]) -> f32 {
    luminance(c.map(|v| linear[usize::from(v)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_linear_table_is_the_decode() {
        let table = linear_table();
        for v in 0..=255u8 {
            assert_eq!(
                table[usize::from(v)].to_bits(),
                decode([f32::from(v); 3])[0].to_bits(),
                "stored {v}"
            );
        }
    }

    #[test]
    fn byte_luminance_is_its_powf_form_for_every_byte_of_each_channel() {
        for v in 0..=255u8 {
            let w = 255 - v;
            for c in [[v, 0, 0], [0, v, 0], [0, 0, v], [v, v, v], [v, w, v / 2]] {
                assert_eq!(
                    byte_luminance(linear_table(), c).to_bits(),
                    super::super::led::powf_reference::byte_luminance(c).to_bits(),
                    "{c:?}"
                );
            }
        }
    }

    /// What a road texel's channel became before the byte table: encode,
    /// round to nearest, clamp.
    fn encode_round(x: f32) -> u8 {
        encode([x; 3])[0].round().clamp(0.0, 255.0) as u8
    }

    #[test]
    fn the_byte_encoder_is_encode_rounded_for_every_kind_of_input() {
        let mut inputs = vec![
            0.0,
            -0.0,
            1.0,
            1.5,
            -1.0,
            f32::MIN_POSITIVE,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            f32::MAX,
        ];
        // Around every byte boundary: the float steps either side of the
        // linear value whose encoded value is exactly b + 0.5.
        for b in 0..256 {
            let t = ((b as f64 + 0.5) / 255.0).powf(f64::from(SRGB_GAMMA)) as f32;
            let mut x = t;
            for _ in 0..64 {
                x = f32::from_bits(x.to_bits().saturating_sub(1));
            }
            for _ in 0..128 {
                inputs.push(x);
                x = f32::from_bits(x.to_bits() + 1);
            }
        }
        // And a dense sweep of [0, 1.25].
        inputs.extend((0..=2_000_000).map(|i| i as f32 / 1_600_000.0));
        let encoder = ByteEncoder::get();
        for x in inputs {
            assert_eq!(
                encoder.byte(x),
                encode_round(x),
                "linear {x:e} ({:#x})",
                x.to_bits()
            );
        }
    }

    /// Every float from 0 to 1: the byte table assumes the encode is
    /// monotonic. Release only (about a billion `powf`):
    /// `cargo test --release -p xearthlayer --features measurement-tests --lib the_byte_encoder_exhaustive`.
    #[test]
    #[cfg_attr(
        not(feature = "measurement-tests"),
        ignore = "measurement: make test-measurements"
    )]
    fn the_byte_encoder_exhaustive() {
        let (encoder, mut mismatches) = (ByteEncoder::get(), 0u64);
        for bits in 0..=1.0f32.to_bits() {
            let x = f32::from_bits(bits);
            mismatches += u64::from(encoder.byte(x) != encode_round(x));
        }
        assert_eq!(mismatches, 0);
    }
}
