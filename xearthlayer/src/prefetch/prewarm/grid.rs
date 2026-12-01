//! DSF grid generation and bounds calculation.
//!
//! This module handles the geographic computation of DSF (Digital Surface Format)
//! tile grids centered on a given location. X-Plane uses 1°×1° DSF tiles for
//! scenery organization.

use crate::coord::{tile_to_lat_lon, TileCoord};
use crate::prefetch::tile_based::DsfTileCoord;

/// Bounds for a grid of DSF tiles.
///
/// Represents the geographic extent of a rectangular grid of 1°×1° DSF tiles.
/// Used for filtering terrain files by location.
#[derive(Debug, Clone, Copy)]
pub struct DsfGridBounds {
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

impl DsfGridBounds {
    /// Compute bounds from a list of DSF tiles.
    ///
    /// The bounds encompass all tiles in the list, with max values being
    /// exclusive (DSF tiles are 1° wide, so max = min + count).
    pub fn from_tiles(tiles: &[DsfTileCoord]) -> Self {
        if tiles.is_empty() {
            return Self {
                min_lat: 0.0,
                max_lat: 0.0,
                min_lon: 0.0,
                max_lon: 0.0,
            };
        }

        let min_lat = tiles.iter().map(|t| t.lat).min().unwrap() as f64;
        let max_lat = tiles.iter().map(|t| t.lat).max().unwrap() as f64 + 1.0; // DSF tile is 1° wide
        let min_lon = tiles.iter().map(|t| t.lon).min().unwrap() as f64;
        let max_lon = tiles.iter().map(|t| t.lon).max().unwrap() as f64 + 1.0; // DSF tile is 1° wide

        Self {
            min_lat,
            max_lat,
            min_lon,
            max_lon,
        }
    }

    /// Whether any of a tile's ground area lies inside these bounds.
    ///
    /// The area, not the centre (#494): X-Plane loads every texture a DSF
    /// references, and those straddling the DSF's edge are referenced from
    /// both sides of it. A tile that only touches an edge is outside.
    #[inline]
    pub fn intersects_tile(&self, tile: &TileCoord) -> bool {
        // A tile's south-east corner is the north-west corner of the next
        // tile along the diagonal
        let (north, west) = tile_to_lat_lon(tile);
        let (south, east) = tile_to_lat_lon(&TileCoord {
            row: tile.row + 1,
            col: tile.col + 1,
            zoom: tile.zoom,
        });

        south < self.max_lat && north > self.min_lat && west < self.max_lon && east > self.min_lon
    }
}

/// Generate a grid of DSF tiles centered on the given coordinates.
///
/// The grid is centered on the DSF tile containing (lat, lon), with
/// tiles extending `grid_rows / 2` in latitude and `grid_cols / 2` in longitude.
///
/// # Arguments
///
/// * `lat` - Latitude of center point
/// * `lon` - Longitude of center point
/// * `grid_rows` - Number of tiles in latitude (e.g., 3 for 3 rows)
/// * `grid_cols` - Number of tiles in longitude (e.g., 4 for 4 columns)
///
/// # Returns
///
/// Vector of DSF tile coordinates covering the grid area.
///
/// # Example
///
/// ```ignore
/// // 3×4 grid around Toulouse (LFBO)
/// let tiles = generate_dsf_grid(43.6294, 1.3678, 3, 4);
/// assert_eq!(tiles.len(), 12); // 3 × 4 = 12 tiles
/// ```
pub fn generate_dsf_grid(lat: f64, lon: f64, grid_rows: u32, grid_cols: u32) -> Vec<DsfTileCoord> {
    let center = DsfTileCoord::from_lat_lon(lat, lon);
    let half_rows = (grid_rows / 2) as i32;
    let half_cols = (grid_cols / 2) as i32;

    let mut tiles = Vec::with_capacity((grid_rows * grid_cols) as usize);

    // Generate grid centered on center tile
    // Even sizes: grid_rows=4, half=2 → range -2..=1 (4 tiles)
    // Odd sizes:  grid_rows=3, half=1 → range -1..=1 (3 tiles)
    let max_lat_offset = grid_rows as i32 - 1 - half_rows;
    let max_lon_offset = grid_cols as i32 - 1 - half_cols;
    for lat_offset in -half_rows..=max_lat_offset {
        for lon_offset in -half_cols..=max_lon_offset {
            tiles.push(center.offset(lat_offset, lon_offset));
        }
    }

    tiles
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::to_tile_coords;

    #[test]
    fn test_generate_dsf_grid_8x8() {
        // LFBO airport: 43.6294, 1.3678
        let tiles = generate_dsf_grid(43.6294, 1.3678, 8, 8);

        // Should be 8×8 = 64 tiles
        assert_eq!(tiles.len(), 64);

        // Center should be DSF tile (43, 1)
        let center = DsfTileCoord::from_lat_lon(43.6294, 1.3678);
        assert_eq!(center.lat, 43);
        assert_eq!(center.lon, 1);

        // Grid should include tiles from -4 to +3 offset from center
        // So for lat: 43-4=39 to 43+3=46
        // For lon: 1-4=-3 to 1+3=4
        let min_lat = tiles.iter().map(|t| t.lat).min().unwrap();
        let max_lat = tiles.iter().map(|t| t.lat).max().unwrap();
        let min_lon = tiles.iter().map(|t| t.lon).min().unwrap();
        let max_lon = tiles.iter().map(|t| t.lon).max().unwrap();

        assert_eq!(min_lat, 39); // 43 - 4
        assert_eq!(max_lat, 46); // 43 + 3
        assert_eq!(min_lon, -3); // 1 - 4
        assert_eq!(max_lon, 4); // 1 + 3
    }

    #[test]
    fn test_generate_dsf_grid_4x4() {
        let tiles = generate_dsf_grid(0.0, 0.0, 4, 4);

        // Should be 4×4 = 16 tiles
        assert_eq!(tiles.len(), 16);

        // Grid should be -2 to +1 offset from center (0, 0)
        let min_lat = tiles.iter().map(|t| t.lat).min().unwrap();
        let max_lat = tiles.iter().map(|t| t.lat).max().unwrap();

        assert_eq!(min_lat, -2);
        assert_eq!(max_lat, 1);
    }

    #[test]
    fn test_generate_dsf_grid_3x4_asymmetric() {
        // Matches the empirically measured X-Plane window: 3 rows × 4 cols
        let tiles = generate_dsf_grid(50.0, 8.0, 3, 4);

        // Should be 3×4 = 12 tiles (not 16!)
        assert_eq!(tiles.len(), 12);
    }

    #[test]
    fn test_generate_dsf_grid_near_pole() {
        // Test near north pole - should clamp to valid range
        let tiles = generate_dsf_grid(88.5, 0.0, 4, 4);

        // All tiles should have valid lat (clamped to 89 max)
        for tile in &tiles {
            assert!(tile.lat <= 89, "Latitude should be clamped to 89");
            assert!(tile.lat >= -90);
        }
    }

    #[test]
    fn test_generate_dsf_grid_near_antimeridian() {
        // Test near antimeridian - should wrap correctly
        let tiles = generate_dsf_grid(0.0, 178.0, 8, 8);

        // Should have tiles that wrap from positive to negative longitude
        let has_positive = tiles.iter().any(|t| t.lon > 0);
        let has_negative = tiles.iter().any(|t| t.lon < 0);

        assert!(has_positive);
        assert!(has_negative);
    }

    #[test]
    fn test_dsf_grid_bounds() {
        let tiles = generate_dsf_grid(43.6294, 1.3678, 8, 8);
        let bounds = DsfGridBounds::from_tiles(&tiles);

        // Bounds should cover lat 39-47 (8 tiles starting at 39) and lon -3 to 5
        assert_eq!(bounds.min_lat, 39.0);
        assert_eq!(bounds.max_lat, 47.0); // 46 + 1
        assert_eq!(bounds.min_lon, -3.0);
        assert_eq!(bounds.max_lon, 5.0); // 4 + 1
    }

    #[test]
    fn test_empty_bounds() {
        let bounds = DsfGridBounds::from_tiles(&[]);
        assert_eq!(bounds.min_lat, 0.0);
        assert_eq!(bounds.max_lat, 0.0);
        // Empty bounds intersect nothing, the tile at their corner included
        assert!(!bounds.intersects_tile(&tile_at(0.01, 0.01, 12)));
    }

    /// The grid of the flight in #494: KPSP, 3 rows by 4 columns.
    fn kpsp_bounds() -> DsfGridBounds {
        DsfGridBounds::from_tiles(&generate_dsf_grid(33.83, -116.51, 3, 4))
    }

    fn tile(row: u32, col: u32, zoom: u8) -> TileCoord {
        TileCoord { row, col, zoom }
    }

    fn tile_at(lat: f64, lon: f64, zoom: u8) -> TileCoord {
        to_tile_coords(lat, lon, zoom).unwrap()
    }

    #[test]
    fn a_tile_inside_the_grid_intersects_it() {
        assert!(kpsp_bounds().intersects_tile(&tile_at(33.83, -116.51, 12)));
    }

    #[test]
    fn the_tiles_missed_on_the_kpsp_flight_intersect_the_grid() {
        let bounds = kpsp_bounds();
        for col in 718..=739 {
            assert!(bounds.intersects_tile(&tile(1663, col, 12)), "column {col}");
        }
        for col in 1408..=1415 {
            assert!(bounds.intersects_tile(&tile(3244, col, 13)), "column {col}");
        }
    }

    /// A tile whose centre is outside the grid and whose area crosses the
    /// edge at (`lat`, `lon`), found by walking the zooms: where a degree
    /// line falls inside a tile depends on the zoom.
    fn straddling(
        bounds: &DsfGridBounds,
        lat: f64,
        lon: f64,
        outside: impl Fn(f64, f64) -> bool,
    ) -> TileCoord {
        (10..=14)
            .map(|zoom| tile_at(lat, lon, zoom))
            .find(|t| {
                let (centre_lat, centre_lon) = t.to_lat_lon();
                outside(centre_lat, centre_lon)
            })
            .unwrap_or_else(|| panic!("no straddling tile at {lat},{lon} of {bounds:?}"))
    }

    #[test]
    fn a_tile_crossing_each_edge_intersects_the_grid() {
        let b = kpsp_bounds();
        let north = straddling(&b, b.max_lat, -116.5, |lat, _| lat > b.max_lat);
        let south = straddling(&b, b.min_lat, -116.5, |lat, _| lat < b.min_lat);
        let east = straddling(&b, 33.5, b.max_lon, |_, lon| lon > b.max_lon);
        let west = straddling(&b, 33.5, b.min_lon, |_, lon| lon < b.min_lon);
        for (edge, t) in [
            ("north", north),
            ("south", south),
            ("east", east),
            ("west", west),
        ] {
            assert!(b.intersects_tile(&t), "{edge}: {t:?}");
        }
    }

    #[test]
    fn a_tile_wholly_outside_the_grid_does_not_intersect_it() {
        let b = kpsp_bounds();
        let north = tile_at(b.max_lat, -116.5, 12);
        let south = tile_at(b.min_lat, -116.5, 12);
        let east = tile_at(33.5, b.max_lon, 12);
        let west = tile_at(33.5, b.min_lon, 12);
        // One tile beyond the tile each edge runs through
        for (edge, t) in [
            ("north", tile(north.row - 1, north.col, 12)),
            ("south", tile(south.row + 1, south.col, 12)),
            ("east", tile(east.row, east.col + 1, 12)),
            ("west", tile(west.row, west.col - 1, 12)),
        ] {
            assert!(!b.intersects_tile(&t), "{edge}: {t:?}");
        }
    }

    /// Only where a whole degree is also a tile edge can a tile touch the
    /// grid without crossing it: the equator and multiples of 45 degrees.
    #[test]
    fn a_tile_that_only_touches_an_edge_does_not_intersect_the_grid() {
        let grid = |min_lat, max_lat, min_lon, max_lon| DsfGridBounds {
            min_lat,
            max_lat,
            min_lon,
            max_lon,
        };
        // Zoom 12: row 2048 starts at the equator, column 2048 at 0 degrees,
        // column 2560 at 45 degrees
        let touching = [
            ("north", grid(-3.0, 0.0, 0.0, 4.0), tile(2047, 2050, 12)),
            ("south", grid(0.0, 3.0, 0.0, 4.0), tile(2048, 2050, 12)),
            ("east", grid(0.0, 3.0, 41.0, 45.0), tile(2040, 2560, 12)),
            ("west", grid(0.0, 3.0, 45.0, 49.0), tile(2040, 2559, 12)),
        ];
        for (edge, bounds, t) in touching {
            assert!(!bounds.intersects_tile(&t), "{edge}: {t:?}");
        }
        // Their neighbours across the edge are inside
        let inside = [
            ("north", grid(-3.0, 0.0, 0.0, 4.0), tile(2048, 2050, 12)),
            ("south", grid(0.0, 3.0, 0.0, 4.0), tile(2047, 2050, 12)),
            ("east", grid(0.0, 3.0, 41.0, 45.0), tile(2040, 2559, 12)),
            ("west", grid(0.0, 3.0, 45.0, 49.0), tile(2040, 2560, 12)),
        ];
        for (edge, bounds, t) in inside {
            assert!(bounds.intersects_tile(&t), "{edge}: {t:?}");
        }
    }
}
