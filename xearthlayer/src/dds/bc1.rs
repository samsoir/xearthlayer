//! BC1/DXT1 block compression.
//!
//! BC1 compresses 4×4 blocks of RGB(A) pixels to 8 bytes:
//! - 2 bytes: color0 (RGB565)
//! - 2 bytes: color1 (RGB565)
//! - 4 bytes: 16 2-bit indices (one per pixel)
//!
//! The 2-bit indices select from a 4-color palette:
//! - 00: color0
//! - 01: color1
//! - 10: (2*color0 + color1) / 3
//! - 11: (color0 + 2*color1) / 3

use crate::dds::conversion::*;
use crate::dds::DdsFormat;

/// A 565 endpoint as its three channels: red 0..32, green 0..64, blue 0..32.
pub(crate) type Endpoint = [i32; 3];

/// Bytes of one BC1 block.
pub(crate) const BLOCK_BYTES: usize = DdsFormat::BC1.block_bytes();

/// The two endpoints of a block.
pub(crate) fn endpoints(block: &[u8; BLOCK_BYTES]) -> (u16, u16) {
    (
        u16::from_le_bytes([block[0], block[1]]),
        u16::from_le_bytes([block[2], block[3]]),
    )
}

/// The palette index of texel `i`.
pub(crate) fn index(block: &[u8; BLOCK_BYTES], i: usize) -> usize {
    let indices = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    ((indices >> (2 * i)) & 3) as usize
}

/// A 565 endpoint's three channels.
pub(crate) fn unpack(c: u16) -> Endpoint {
    let c = i32::from(c);
    [(c >> 11) & 31, (c >> 5) & 63, c & 31]
}

/// The 565 value of three channels (the inverse of [`unpack`]).
pub(crate) fn pack([r, g, b]: Endpoint) -> u16 {
    ((r << 11) | (g << 5) | b) as u16
}

/// The four colours a block with endpoints `c0` and `c1` decodes to, with
/// a D3D-exact decoder's arithmetic (bcdec's): interpolated in 565 units.
/// In three-colour mode the fourth is transparent black.
pub(crate) fn palette(c0: u16, c1: u16) -> [[u8; 3]; 4] {
    let (a, b) = (unpack(c0), unpack(c1));
    let expand = |e: Endpoint| [expand5(e[0]), expand6(e[1]), expand5(e[2])];
    if c0 > c1 {
        // Two thirds of `p` and one of `q`.
        let third = |p: Endpoint, q: Endpoint| {
            [
                (((2 * p[0] + q[0]) * 351 + 61) >> 7) as u8,
                (((2 * p[1] + q[1]) * 2763 + 1039) >> 11) as u8,
                (((2 * p[2] + q[2]) * 351 + 61) >> 7) as u8,
            ]
        };
        [expand(a), expand(b), third(a, b), third(b, a)]
    } else {
        let half = [
            (((a[0] + b[0]) * 1053 + 125) >> 8) as u8,
            (((a[1] + b[1]) * 4145 + 1019) >> 11) as u8,
            (((a[2] + b[2]) * 1053 + 125) >> 8) as u8,
        ];
        [expand(a), expand(b), half, [0; 3]]
    }
}

/// A 5-bit channel as 8 bits, as a D3D-exact decoder does.
pub(crate) fn expand5(v: i32) -> u8 {
    ((v * 527 + 23) >> 6) as u8
}

/// A 6-bit channel as 8 bits, as a D3D-exact decoder does.
pub(crate) fn expand6(v: i32) -> u8 {
    ((v * 259 + 33) >> 6) as u8
}

/// BC1 block encoder.
pub struct Bc1Encoder;

impl Bc1Encoder {
    /// Compress a 4×4 RGBA block to 8 bytes.
    ///
    /// # Arguments
    ///
    /// * `pixels` - 16 RGBA pixels in row-major order (64 bytes total)
    ///
    /// # Returns
    ///
    /// 8-byte compressed block
    pub fn compress_block(pixels: &[[u8; 4]; 16]) -> [u8; 8] {
        // Find color bounding box
        let (c0, c1) = Self::find_endpoints(pixels);

        // Ensure c0 > c1 for 4-color mode
        let (c0, c1) = if c0 > c1 { (c0, c1) } else { (c1, c0) };

        // Generate indices
        let indices = Self::generate_indices(pixels, c0, c1);

        // Pack into 8 bytes
        let mut output = [0u8; 8];
        output[0..2].copy_from_slice(&c0.to_le_bytes());
        output[2..4].copy_from_slice(&c1.to_le_bytes());
        output[4..8].copy_from_slice(&indices.to_le_bytes());
        output
    }

    /// Find optimal color endpoints using bounding box method.
    ///
    /// Returns (max_color, min_color) as RGB565 values.
    fn find_endpoints(pixels: &[[u8; 4]; 16]) -> (u16, u16) {
        let mut min_r = 255u8;
        let mut min_g = 255u8;
        let mut min_b = 255u8;
        let mut max_r = 0u8;
        let mut max_g = 0u8;
        let mut max_b = 0u8;

        for pixel in pixels {
            min_r = min_r.min(pixel[0]);
            min_g = min_g.min(pixel[1]);
            min_b = min_b.min(pixel[2]);
            max_r = max_r.max(pixel[0]);
            max_g = max_g.max(pixel[1]);
            max_b = max_b.max(pixel[2]);
        }

        let c0 = rgb888_to_rgb565(max_r, max_g, max_b);
        let c1 = rgb888_to_rgb565(min_r, min_g, min_b);

        (c0, c1)
    }

    /// Generate 2-bit indices for each pixel.
    ///
    /// Each texel takes the colour a decoder shows nearest it, chosen
    /// against [`palette`], the decoded colours and not an approximation of
    /// them (#448). Equal endpoints are three-colour mode, whose other
    /// entries are that one colour: every index is 0.
    fn generate_indices(pixels: &[[u8; 4]; 16], c0: u16, c1: u16) -> u32 {
        if c0 == c1 {
            return 0;
        }
        let colours = palette(c0, c1); // c0 > c1: four-colour mode
        let mut indices = 0u32;
        for (i, pixel) in pixels.iter().enumerate() {
            let best = (0..4)
                .min_by_key(|&k| color_distance_squared(pixel, &colours[k]))
                .unwrap_or(0) as u32;
            indices |= best << (i * 2);
        }
        indices
    }
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;

    #[test]
    fn test_compress_solid_black() {
        let pixels = [[0, 0, 0, 255]; 16];
        let compressed = Bc1Encoder::compress_block(&pixels);

        assert_eq!(compressed.len(), 8);

        // Both endpoints should be black (0x0000)
        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);
        assert_eq!(c0, 0);
        assert_eq!(c1, 0);

        // All indices should be 0 (both colors are the same)
        let indices =
            u32::from_le_bytes([compressed[4], compressed[5], compressed[6], compressed[7]]);
        assert_eq!(indices, 0);
    }

    #[test]
    fn test_compress_solid_white() {
        let pixels = [[255, 255, 255, 255]; 16];
        let compressed = Bc1Encoder::compress_block(&pixels);

        assert_eq!(compressed.len(), 8);

        // Both endpoints should be white (0xFFFF)
        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);
        assert_eq!(c0, 0xFFFF);
        assert_eq!(c1, 0xFFFF);

        // All indices should be 0
        let indices =
            u32::from_le_bytes([compressed[4], compressed[5], compressed[6], compressed[7]]);
        assert_eq!(indices, 0);
    }

    #[test]
    fn test_compress_solid_red() {
        let pixels = [[255, 0, 0, 255]; 16];
        let compressed = Bc1Encoder::compress_block(&pixels);

        // Endpoints should be red
        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);
        assert_eq!(c0, 0xF800); // Red in RGB565
        assert_eq!(c1, 0xF800);
    }

    #[test]
    fn test_compress_two_colors() {
        // Create block with 8 black pixels and 8 white pixels
        let mut pixels = [[0u8, 0, 0, 255]; 16];
        for i in 8..16 {
            pixels[i] = [255, 255, 255, 255];
        }

        let compressed = Bc1Encoder::compress_block(&pixels);

        // Endpoints should be black and white
        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);

        // One should be white (0xFFFF), one black (0x0000)
        assert!(
            (c0 == 0xFFFF && c1 == 0x0000) || (c0 == 0x0000 && c1 == 0xFFFF),
            "Expected black and white endpoints, got c0={:04X} c1={:04X}",
            c0,
            c1
        );
    }

    #[test]
    fn test_compress_gradient() {
        // Create a gradient from black to white
        let mut pixels = [[0u8, 0, 0, 255]; 16];
        for i in 0..16 {
            let val = (i * 255 / 15) as u8;
            pixels[i] = [val, val, val, 255];
        }

        let compressed = Bc1Encoder::compress_block(&pixels);

        // Endpoints should be near black and white
        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);

        // c0 should be > c1 for 4-color mode
        assert!(c0 > c1, "c0 ({:04X}) should be > c1 ({:04X})", c0, c1);

        // One endpoint should be near white, other near black
        let rgb0 = expand5(unpack(c0)[0]);
        let rgb1 = expand5(unpack(c1)[0]);

        assert!(rgb0 > 200 || rgb1 > 200, "Expected one endpoint near white");
        assert!(rgb0 < 50 || rgb1 < 50, "Expected one endpoint near black");
    }

    #[test]
    fn test_find_endpoints_black_white() {
        let mut pixels = [[0u8, 0, 0, 255]; 16];
        pixels[0] = [255, 255, 255, 255];

        let (c0, c1) = Bc1Encoder::find_endpoints(&pixels);

        // Should find white and black
        assert_eq!(c0, 0xFFFF);
        assert_eq!(c1, 0x0000);
    }

    #[test]
    fn test_find_endpoints_rgb() {
        let mut pixels = [[0u8, 0, 0, 255]; 16];
        pixels[0] = [255, 0, 0, 255]; // Red
        pixels[1] = [0, 255, 0, 255]; // Green
        pixels[2] = [0, 0, 255, 255]; // Blue

        let (c0, c1) = Bc1Encoder::find_endpoints(&pixels);

        // Max should have all channels at max
        assert_eq!(c0, 0xFFFF);
        // Min should have all channels at min
        assert_eq!(c1, 0x0000);
    }

    #[test]
    fn test_generate_indices_solid() {
        let pixels = [[128u8, 128, 128, 255]; 16];
        let c0 = rgb888_to_rgb565(128, 128, 128);
        let c1 = rgb888_to_rgb565(128, 128, 128);

        let indices = Bc1Encoder::generate_indices(&pixels, c0, c1);

        // All pixels should map to index 0 or 1 (both are the same color)
        // Check that no index is > 1
        for i in 0..16 {
            let idx = (indices >> (i * 2)) & 0x3;
            assert!(idx <= 1, "Index {} should be 0 or 1, got {}", i, idx);
        }
    }

    #[test]
    fn test_generate_indices_two_colors() {
        // First 8 pixels black, last 8 white
        let mut pixels = [[0u8, 0, 0, 255]; 16];
        for i in 8..16 {
            pixels[i] = [255, 255, 255, 255];
        }

        let c0 = rgb888_to_rgb565(255, 255, 255);
        let c1 = rgb888_to_rgb565(0, 0, 0);

        let indices = Bc1Encoder::generate_indices(&pixels, c0, c1);

        // First 8 should be index 1 (black = c1)
        for i in 0..8 {
            let idx = (indices >> (i * 2)) & 0x3;
            assert_eq!(idx, 1, "Pixel {} should be index 1 (black)", i);
        }

        // Last 8 should be index 0 (white = c0)
        for i in 8..16 {
            let idx = (indices >> (i * 2)) & 0x3;
            assert_eq!(idx, 0, "Pixel {} should be index 0 (white)", i);
        }
    }

    #[test]
    fn test_compress_block_size() {
        let pixels = [[100u8, 150, 200, 255]; 16];
        let compressed = Bc1Encoder::compress_block(&pixels);
        assert_eq!(compressed.len(), 8);
    }

    #[test]
    fn test_compress_4color_mode() {
        // Create a block that requires 4-color mode
        let pixels = [[128u8, 128, 128, 255]; 16];
        let compressed = Bc1Encoder::compress_block(&pixels);

        let c0 = u16::from_le_bytes([compressed[0], compressed[1]]);
        let c1 = u16::from_le_bytes([compressed[2], compressed[3]]);

        // c0 should be >= c1 for 4-color mode (opaque)
        assert!(
            c0 >= c1,
            "Expected 4-color mode (c0 >= c1), got c0={:04X} c1={:04X}",
            c0,
            c1
        );
    }

    /// What a D3D-exact decoder shows for `block`, texel by texel.
    fn decode(block: &[u8]) -> [[u8; 3]; 16] {
        let mut rgba = [0u8; 64];
        bcdec_rs::bc1(block, &mut rgba, 16);
        std::array::from_fn(|i| [rgba[4 * i], rgba[4 * i + 1], rgba[4 * i + 2]])
    }

    /// The four colours of `block`'s endpoints, from [`palette`] (pinned to
    /// the decoder by the palette tests).
    fn decoded_palette(block: &[u8; BLOCK_BYTES]) -> Vec<[u8; 3]> {
        let (c0, c1) = endpoints(block);
        palette(c0, c1).to_vec()
    }

    #[test]
    fn the_palette_is_the_decoders() {
        for step in 0..4096u64 {
            let mut h = (step + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            h ^= h >> 30;
            h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h ^= h >> 27;
            let (c0, c1) = (h as u16, (h >> 16) as u16);
            let mut block = [0u8; BLOCK_BYTES];
            block[..2].copy_from_slice(&c0.to_le_bytes());
            block[2..4].copy_from_slice(&c1.to_le_bytes());
            block[4..].copy_from_slice(&0b11_10_01_00u32.to_le_bytes());
            let got = palette(c0, c1);
            let want = decode(&block);
            assert_eq!(
                got,
                [want[0], want[1], want[2], want[3]],
                "{c0:04x} {c1:04x}"
            );
        }
    }

    /// Every pair of values of each channel, in each mode a decoder meets it
    /// in, decodes per channel as bcdec does. Red decides the mode wherever it
    /// differs; for green and blue, red is set to force each mode.
    #[test]
    fn the_palette_is_the_decoders_for_every_channel_pair() {
        for (channel, shift, max) in [(0usize, 11u16, 31u16), (1, 5, 63), (2, 0, 31)] {
            let forcings: &[(u16, u16)] = if channel == 0 {
                &[(0, 0)]
            } else {
                &[(0, 0), (1 << 11, 0), (0, 1 << 11)]
            };
            for &(f0, f1) in forcings {
                for v0 in 0..=max {
                    for v1 in 0..=max {
                        let (c0, c1) = (f0 | v0 << shift, f1 | v1 << shift);
                        let mut block = [0u8; BLOCK_BYTES];
                        block[..2].copy_from_slice(&c0.to_le_bytes());
                        block[2..4].copy_from_slice(&c1.to_le_bytes());
                        block[4..].copy_from_slice(&0b11_10_01_00u32.to_le_bytes());
                        let (got, want) = (palette(c0, c1), decode(&block));
                        for i in 0..4 {
                            assert_eq!(
                                got[i][channel], want[i][channel],
                                "{c0:04x} {c1:04x} entry {i}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The software encoder gives each texel the palette entry a decoder shows
    /// nearest it (#448: it chose against bit-replicated, 8-bit interpolated
    /// colours no decoder produces).
    #[test]
    fn software_indices_are_the_nearest_decoded_colour() {
        for seed in 0..2000u64 {
            let mut h = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let pixels: [[u8; 4]; 16] = std::array::from_fn(|_| {
                h ^= h << 13;
                h ^= h >> 7;
                h ^= h << 17;
                [h as u8, (h >> 8) as u8, (h >> 16) as u8, 255]
            });
            let block = Bc1Encoder::compress_block(&pixels);
            let decoded = decode(&block);
            let (c0, c1) = endpoints(&block);
            let colours: Vec<[u8; 3]> = if c0 > c1 {
                decoded_palette(&block)
            } else {
                continue;
            };
            for (t, p) in pixels.iter().enumerate() {
                let best = colours
                    .iter()
                    .map(|c| color_distance_squared(p, c))
                    .min()
                    .unwrap();
                assert_eq!(
                    color_distance_squared(p, &decoded[t]),
                    best,
                    "seed {seed} texel {t}"
                );
            }
        }
    }
}
