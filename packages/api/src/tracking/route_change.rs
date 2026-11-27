use geo::{Distance, Haversine, Point};
use kiddo::{ImmutableKdTree, SquaredEuclidean};
use redis_store::r_types::{GeoPoint, Latitude, Longitude};
use std::f64;
use std::num::NonZero;

#[derive(Debug, Clone)]
pub struct Polyline {
    pub points: Vec<GeoPoint>,
    /// Each item is the index of its vertex in `points`.
    pub kdtree: ImmutableKdTree<f64, 2>,
}

/// Vertices whose neighbouring segments are checked for the closest point.
const NEAREST_VERTICES: NonZero<usize> = NonZero::new(2).unwrap();

/// Squared planar distance between two `[lat, lon]` pairs.
fn squared_distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dlat = a[0] - b[0];
    let dlon = a[1] - b[1];
    dlat * dlat + dlon * dlon
}

impl Polyline {
    pub fn new(points: Vec<GeoPoint>) -> Self {
        // Create a k-d tree for the points (O(n log n)). Built from a slice,
        // so each item is its position in `points`, duplicates included.
        let coords: Vec<[f64; 2]> =
            points.iter().map(|p| [p.lat.0, p.lon.0]).collect();
        let kdtree = ImmutableKdTree::new_from_slice(&coords);
        Polyline { points, kdtree }
    }

    pub fn find_closest_point(&self, current_location: GeoPoint) -> GeoPoint {
        // Find the two nearest vertices in the k-d tree (O(log n)), exact
        // and nearest first.
        let nearest: Vec<usize> = self
            .kdtree
            .nearest_n::<SquaredEuclidean>(
                &[current_location.lat.0, current_location.lon.0],
                NEAREST_VERTICES,
            )
            .into_iter()
            .map(|n| n.item as usize)
            .collect();

        // `<f64>::MAX`, not `f64::MAX`: the bare path resolves to the
        // deprecated `std::f64::MAX` module constant, which fails CI's
        // `-D warnings`. The angle brackets force the inherent associated
        // constant on the primitive.
        let mut min_distance_sq = <f64>::MAX;
        let mut closest_point = self.points[nearest[0]]; // nearest vertex

        for &idx in nearest.iter() {
            if idx > 0 {
                let p1 = &self.points[idx - 1];
                let p2 = &self.points[idx];
                let closest = self.find_closest_point_on_segment(
                    p1,
                    p2,
                    &current_location,
                );
                let dist_sq = squared_distance(
                    [closest.lat.0, closest.lon.0],
                    [current_location.lat.0, current_location.lon.0],
                );
                if dist_sq < min_distance_sq {
                    min_distance_sq = dist_sq;
                    closest_point = closest;
                }
            }
            if idx < self.points.len() - 1 {
                let p1 = &self.points[idx];
                let p2 = &self.points[idx + 1];
                let closest = self.find_closest_point_on_segment(
                    p1,
                    p2,
                    &current_location,
                );
                let dist_sq = squared_distance(
                    [closest.lat.0, closest.lon.0],
                    [current_location.lat.0, current_location.lon.0],
                );
                if dist_sq < min_distance_sq {
                    min_distance_sq = dist_sq;
                    closest_point = closest;
                }
            }
        }

        closest_point
    }

    fn find_closest_point_on_segment(
        &self,
        p1: &GeoPoint,
        p2: &GeoPoint,
        p: &GeoPoint,
    ) -> GeoPoint {
        let x = p.lon.0;
        let y = p.lat.0;
        let x1 = p1.lon.0;
        let y1 = p1.lat.0;
        let x2 = p2.lon.0;
        let y2 = p2.lat.0;

        let a = x - x1;
        let b = y - y1;
        let c = x2 - x1;
        let d = y2 - y1;

        let dot = a * c + b * d;
        let len_sq = c * c + d * d;
        let mut param = -1.0;

        if len_sq != 0.0 {
            param = dot / len_sq;
        }

        let (xx, yy) = if param < 0.0 {
            (x1, y1)
        } else if param > 1.0 {
            (x2, y2)
        } else {
            (x1 + param * c, y1 + param * d)
        };

        GeoPoint {
            lat: Latitude(yy),
            lon: Longitude(xx),
        }
    }

    pub fn get_distance_between_two_points_in_meters(
        &self,
        a: GeoPoint,
        b: GeoPoint,
    ) -> f64 {
        let point_a = Point::new(a.lat.0, a.lon.0);
        let point_b = Point::new(b.lat.0, b.lon.0);
        Haversine::distance(point_a, point_b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint {
            lat: Latitude(lat),
            lon: Longitude(lon),
        }
    }

    #[test]
    fn a_single_point_polyline_returns_that_point() {
        let line = Polyline::new(vec![pt(-1.29, 36.82)]);
        assert_eq!(line.find_closest_point(pt(-1.30, 36.80)), pt(-1.29, 36.82));
    }

    #[test]
    fn the_closest_point_can_lie_inside_a_segment() {
        // A long east-west leg, with the driver beside its middle: the
        // answer is the foot of the perpendicular, not either vertex.
        let line = Polyline::new(vec![
            pt(-1.30, 36.80),
            pt(-1.30, 36.90),
            pt(-1.20, 36.90),
        ]);
        let got = line.find_closest_point(pt(-1.301, 36.85));
        assert!((got.lat.0 - -1.30).abs() < 1e-12, "{got:?}");
        assert!((got.lon.0 - 36.85).abs() < 1e-12, "{got:?}");
    }

    #[test]
    fn duplicate_vertices_keep_their_own_indices() {
        // Repeated fixes at a stop, more than one tree bucket holds.
        let mut points = vec![pt(-1.30, 36.80); 40];
        points.push(pt(-1.30, 36.81));
        points.extend(vec![pt(-1.30, 36.82); 40]);
        points.push(pt(-1.25, 36.82));
        let line = Polyline::new(points);
        let got = line.find_closest_point(pt(-1.26, 36.825));
        assert!((got.lat.0 - -1.26).abs() < 1e-12, "{got:?}");
        assert!((got.lon.0 - 36.82).abs() < 1e-12, "{got:?}");
    }

    #[test]
    #[should_panic(expected = "index out of bounds")]
    fn an_empty_polyline_panics_on_query_as_before() {
        Polyline::new(Vec::new()).find_closest_point(pt(0.0, 0.0));
    }

    /// The previous search with a linear scan for the two nearest vertices
    /// in place of the tree.
    fn reference(points: &[GeoPoint], at: GeoPoint) -> GeoPoint {
        let line = Polyline::new(points.to_vec());
        let key = |i: &usize| {
            squared_distance(
                [points[*i].lat.0, points[*i].lon.0],
                [at.lat.0, at.lon.0],
            )
        };
        let mut order: Vec<usize> = (0..points.len()).collect();
        order.sort_by(|a, b| key(a).total_cmp(&key(b)));
        let mut best = (<f64>::MAX, points[order[0]]);
        for &idx in order.iter().take(2) {
            let mut segments = Vec::new();
            if idx > 0 {
                segments.push((idx - 1, idx));
            }
            if idx < points.len() - 1 {
                segments.push((idx, idx + 1));
            }
            for (a, b) in segments {
                let c = line
                    .find_closest_point_on_segment(&points[a], &points[b], &at);
                let d =
                    squared_distance([c.lat.0, c.lon.0], [at.lat.0, at.lon.0]);
                if d < best.0 {
                    best = (d, c);
                }
            }
        }
        best.1
    }

    #[test]
    fn matches_the_previous_search_on_a_city_route() {
        // A deterministic wandering route around Nairobi, and queries near it.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5
        };
        let mut points = vec![pt(-1.29, 36.82)];
        for _ in 0..300 {
            let last = *points.last().unwrap();
            points.push(pt(
                last.lat.0 + next() * 0.002,
                last.lon.0 + next() * 0.002,
            ));
        }
        let line = Polyline::new(points.clone());
        for i in 0..500 {
            let base = points[i % points.len()];
            let at =
                pt(base.lat.0 + next() * 0.003, base.lon.0 + next() * 0.003);
            assert_eq!(
                line.find_closest_point(at),
                reference(&points, at),
                "query {i}"
            );
        }
    }
}
