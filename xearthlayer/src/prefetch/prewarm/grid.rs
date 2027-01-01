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

/// Extent of X-Plane's scenery window in degrees: of latitude everywhere,
/// and of longitude at the equator, widening as 1/cos(lat) (about 330 km
/// square; measured, see `docs/dev/xplane-scenery-loading-whitepaper.md`).
pub const XPLANE_WINDOW_DEG: f64 = 3.0;

/// How far prewarm reaches past X-Plane's window on every side (#508), so
/// what X-Plane loads at startup beyond its usual window is already cached.
pub const PREWARM_BUFFER_DEG: f64 = 0.5;

/// The DSF tiles prewarm prepares around an airport at (`lat`, `lon`).
///
/// X-Plane's window centred on the airport itself, not on its tile
/// ([`XPLANE_WINDOW_DEG`] of latitude by that over cos(lat) of longitude),
/// grown by [`PREWARM_BUFFER_DEG`] on every side: every 1 degree tile the
/// result touches. At KSFO that is 5 rows by 6 columns. Latitudes clamp at
/// the poles and longitudes wrap at the antimeridian, as
/// [`DsfTileCoord::offset`] does; each tile appears once.
pub fn prewarm_area(lat: f64, lon: f64) -> Vec<DsfTileCoord> {
    let cos_lat = lat.to_radians().cos().abs().max(0.1); // as lon_tiles_for_latitude
    let half_lat = XPLANE_WINDOW_DEG / 2.0 + PREWARM_BUFFER_DEG;
    let half_lon = XPLANE_WINDOW_DEG / cos_lat / 2.0 + PREWARM_BUFFER_DEG;

    let airport = DsfTileCoord::from_lat_lon(lat, lon);
    // Offsets from the airport's tile of the first and last tile touched:
    // an edge on a tile boundary touches only the tile inside it.
    let south = (lat - half_lat).floor() as i32 - airport.lat;
    let north = (lat + half_lat).ceil() as i32 - 1 - airport.lat;
    let west = (lon - half_lon).floor() as i32 - airport.lon;
    let east = (lon + half_lon).ceil() as i32 - 1 - airport.lon;

    let mut tiles = Vec::new();
    for lat_offset in south..=north {
        for lon_offset in west..=east {
            let tile = airport.offset(lat_offset, lon_offset);
            if !tiles.contains(&tile) {
                tiles.push(tile);
            }
        }
    }
    tiles
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::to_tile_coords;

    /// Inclusive span of an area: (south row, north row, west col, east col).
    fn span(tiles: &[DsfTileCoord]) -> (i32, i32, i32, i32) {
        (
            tiles.iter().map(|t| t.lat).min().unwrap(),
            tiles.iter().map(|t| t.lat).max().unwrap(),
            tiles.iter().map(|t| t.lon).min().unwrap(),
            tiles.iter().map(|t| t.lon).max().unwrap(),
        )
    }

    fn has_no_duplicates(tiles: &[DsfTileCoord]) -> bool {
        let unique: std::collections::HashSet<_> = tiles.iter().map(|t| (t.lat, t.lon)).collect();
        unique.len() == tiles.len()
    }

    /// #508: KSFO's area is X-Plane's window around the airport grown by half
    /// a degree: rows 35 to 39, columns -125 to -120.
    #[test]
    fn ksfo_area_is_the_window_plus_half_a_degree() {
        let tiles = prewarm_area(37.619, -122.375);

        assert_eq!(span(&tiles), (35, 39, -125, -120));
        assert_eq!(tiles.len(), 5 * 6);
        assert!(has_no_duplicates(&tiles));
    }

    /// #508: the flight loaded rows 36 to 38 and columns -124 to -121, the
    /// last column of which the old grid never fetched.
    #[test]
    fn ksfo_area_holds_every_tile_x_plane_loaded() {
        let tiles = prewarm_area(37.619, -122.375);
        for lat in 36..=38 {
            for lon in -124..=-121 {
                assert!(
                    tiles.contains(&DsfTileCoord::new(lat, lon)),
                    "({lat}, {lon}) missing"
                );
            }
        }
    }

    /// Wherever the airport sits in its tile, every side gets X-Plane's
    /// half window plus the buffer, and no more than one tile beyond it.
    #[test]
    fn every_side_has_the_half_window_and_the_buffer() {
        for (lat, lon) in [
            (37.62_f64, -122.8_f64), // west half of its tile
            (37.62, -122.2),         // east half
            (37.5, -122.5),          // the tile's centre
            (37.0, -122.0),          // a tile corner
            (63.985, -22.605),
            (1.364, 103.991),
            (-33.946, 151.177),
        ] {
            let bounds = DsfGridBounds::from_tiles(&prewarm_area(lat, lon));
            let half_lat = XPLANE_WINDOW_DEG / 2.0 + PREWARM_BUFFER_DEG;
            let half_lon = XPLANE_WINDOW_DEG / lat.to_radians().cos() / 2.0 + PREWARM_BUFFER_DEG;
            let at = format!("at ({lat}, {lon}): {bounds:?}");

            assert!(bounds.min_lat <= lat - half_lat, "south {at}");
            assert!(bounds.max_lat >= lat + half_lat, "north {at}");
            assert!(bounds.min_lon <= lon - half_lon, "west {at}");
            assert!(bounds.max_lon >= lon + half_lon, "east {at}");
            assert!(bounds.min_lat > lat - half_lat - 1.0, "south {at}");
            assert!(bounds.max_lat < lat + half_lat + 1.0, "north {at}");
            assert!(bounds.min_lon > lon - half_lon - 1.0, "west {at}");
            assert!(bounds.max_lon < lon + half_lon + 1.0, "east {at}");
        }
    }

    #[test]
    fn the_area_widens_with_latitude() {
        let (s, n, w, e) = span(&prewarm_area(63.985, -22.605)); // BIKF
        assert_eq!((n - s + 1, e - w + 1), (5, 9));
        let (s, n, w, e) = span(&prewarm_area(1.364, 103.991)); // WSSS
        assert_eq!((n - s + 1, e - w + 1), (5, 5));
    }

    #[test]
    fn the_area_near_a_pole_stays_valid_and_unique() {
        let tiles = prewarm_area(88.5, 0.0);
        assert!(tiles.iter().all(|t| (-90..=89).contains(&t.lat)));
        assert!(has_no_duplicates(&tiles));
    }

    #[test]
    fn the_area_wraps_at_the_antimeridian() {
        let tiles = prewarm_area(0.0, 179.5);
        assert!(tiles.iter().any(|t| t.lon > 0));
        assert!(tiles.iter().any(|t| t.lon < 0));
        assert!(tiles.iter().all(|t| (-180..=179).contains(&t.lon)));
        assert!(has_no_duplicates(&tiles));
    }

    #[test]
    fn test_dsf_grid_bounds() {
        let bounds = DsfGridBounds::from_tiles(&prewarm_area(37.619, -122.375));
        assert_eq!(bounds.min_lat, 35.0);
        assert_eq!(bounds.max_lat, 40.0); // 39 + 1
        assert_eq!(bounds.min_lon, -125.0);
        assert_eq!(bounds.max_lon, -119.0); // -120 + 1
    }

    #[test]
    fn test_empty_bounds() {
        let bounds = DsfGridBounds::from_tiles(&[]);
        assert_eq!(bounds.min_lat, 0.0);
        assert_eq!(bounds.max_lat, 0.0);
        // Empty bounds intersect nothing, the tile at their corner included
        assert!(!bounds.intersects_tile(&tile_at(0.01, 0.01, 12)));
    }

    /// The grid of the flight in #494: KPSP, 3 rows by 4 columns, the area
    /// prewarm took before #508.
    fn kpsp_bounds() -> DsfGridBounds {
        DsfGridBounds {
            min_lat: 32.0,
            max_lat: 35.0,
            min_lon: -119.0,
            max_lon: -115.0,
        }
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
