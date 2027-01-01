//! Color conversion utilities for BC compression.

/// Convert RGB888 (8-bit per channel) to RGB565 (16-bit packed).
///
/// RGB565 format:
/// - Bits 15-11: Red (5 bits)
/// - Bits 10-5: Green (6 bits)
/// - Bits 4-0: Blue (5 bits)
pub fn rgb888_to_rgb565(r: u8, g: u8, b: u8) -> u16 {
    let r5 = (r >> 3) as u16; // 8-bit → 5-bit
    let g6 = (g >> 2) as u16; // 8-bit → 6-bit
    let b5 = (b >> 3) as u16; // 8-bit → 5-bit
    (r5 << 11) | (g6 << 5) | b5
}

/// Calculate squared Euclidean distance between two RGB colors.
///
/// Uses perceptual weighting: human eye is more sensitive to green.
/// Weights: R=3, G=6, B=1 (approximates perceptual color space)
pub fn color_distance_squared(a: &[u8; 4], b: &[u8; 3]) -> u32 {
    let dr = (a[0] as i32 - b[0] as i32) * 3;
    let dg = (a[1] as i32 - b[1] as i32) * 6;
    let db = a[2] as i32 - b[2] as i32;
    (dr * dr + dg * dg + db * db) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rgb565_black() {
        let rgb565 = rgb888_to_rgb565(0, 0, 0);
        assert_eq!(rgb565, 0);
    }

    #[test]
    fn test_rgb565_white() {
        let rgb565 = rgb888_to_rgb565(255, 255, 255);
        assert_eq!(rgb565, 0xFFFF);
    }

    #[test]
    fn test_rgb565_red() {
        let rgb565 = rgb888_to_rgb565(255, 0, 0);
        assert_eq!(rgb565, 0xF800); // 11111 000000 00000
    }

    #[test]
    fn test_rgb565_green() {
        let rgb565 = rgb888_to_rgb565(0, 255, 0);
        assert_eq!(rgb565, 0x07E0); // 00000 111111 00000
    }

    #[test]
    fn test_rgb565_blue() {
        let rgb565 = rgb888_to_rgb565(0, 0, 255);
        assert_eq!(rgb565, 0x001F); // 00000 000000 11111
    }

    #[test]
    fn test_color_distance_identical() {
        let color = [128, 64, 192, 255];
        let color_rgb = [128, 64, 192];
        assert_eq!(color_distance_squared(&color, &color_rgb), 0);
    }

    #[test]
    fn test_color_distance_different() {
        let a = [0, 0, 0, 255];
        let b = [255, 255, 255];
        let dist = color_distance_squared(&a, &b);
        // (255*3)^2 + (255*6)^2 + (255)^2 = 765^2 + 1530^2 + 255^2 = 585225 + 2340900 + 65025 = 2991150
        assert_eq!(dist, 2_991_150);
    }

    #[test]
    fn test_color_distance_green_sensitivity() {
        // Green should have more weight than blue
        let black = [0, 0, 0, 255];
        let green = [0, 100, 0];
        let blue = [0, 0, 100];

        let dist_green = color_distance_squared(&black, &green);
        let dist_blue = color_distance_squared(&black, &blue);

        // Green difference should be larger due to 6× weight
        assert!(dist_green > dist_blue);
    }
}
