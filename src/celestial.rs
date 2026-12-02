//! Spherical geometry and small helpers.
//!
//! Faithful port of `celestial.py` (itself adapted from Eran O. Ofek's Matlab
//! `celestial` package). Angles are in **radians** unless stated otherwise.

use std::f64::consts::PI;

/// Convert a scalar longitude/latitude pair to a unit ("cosine") direction.
pub fn coo2cosined(lon: f64, lat: f64) -> [f64; 3] {
    let cos_lat = lat.cos();
    [lon.cos() * cos_lat, lon.sin() * cos_lat, lat.sin()]
}

/// Convert a unit direction to `(longitude, latitude)`, longitude in `[0, 2π)`.
pub fn cosined2coo(cd: [f64; 3]) -> (f64, f64) {
    let [cd1, cd2, cd3] = cd;
    let mut lon = cd2.atan2(cd1);
    let sll = (cd1 * cd1 + cd2 * cd2).sqrt();
    let lat = if sll != 0.0 {
        (cd3 / sll).atan()
    } else {
        cd3.signum() * PI / 2.0
    };
    if lon < 0.0 {
        lon += 2.0 * PI;
    }
    (lon, lat)
}

/// Cross product of two 3-vectors.
pub fn cross_fast(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Mid point (unit vector) of the shortest great-circle section between two
/// unit vectors.
pub fn gc_mid_section(p1: [f64; 3], p2: [f64; 3]) -> [f64; 3] {
    let c = [p1[0] + p2[0], p1[1] + p2[1], p1[2] + p2[2]];
    let norm = (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
    [c[0] / norm, c[1] / norm, c[2] / norm]
}

/// Angular distance between two points on the sphere (haversine-free, plain
/// `arccos` formulation, argument clipped to `[-1, 1]`).
///
/// Corresponds to `celestial.sphere_distance_fast`.
pub fn sphere_distance_fast(ra1: f64, dec1: f64, ra2: f64, dec2: f64) -> f64 {
    let cos_dist =
        (dec1.sin() * dec2.sin() + dec1.cos() * dec2.cos() * (ra1 - ra2).cos()).clamp(-1.0, 1.0);
    cos_dist.acos()
}

/// Angular distances between one point and a slice of points.
pub fn sphere_distance_fast_many(ra1: f64, dec1: f64, ra2: &[f64], dec2: &[f64]) -> Vec<f64> {
    ra2.iter()
        .zip(dec2.iter())
        .map(|(&r2, &d2)| sphere_distance_fast(ra1, dec1, r2, d2))
        .collect()
}

/// Angular distance and position angle between two points.
///
/// Corresponds to `celestial.sphere_dist_fast`, which returns `(Dist, PA)`:
/// `Dist` has `NaN` replaced by `0.0` (`np.nan_to_num`) and `PA` is normalized
/// to `[0, 2π)`.
pub fn sphere_dist_fast(ra1: f64, dec1: f64, ra2: f64, dec2: f64) -> (f64, f64) {
    let dist = (dec1.sin() * dec2.sin() + dec1.cos() * dec2.cos() * (ra1 - ra2).cos()).acos();
    let dra = ra1 - ra2;
    let sin_dist = dist.sin();
    let sin_pa = dra.sin() * dec2.cos() / sin_dist;
    let cos_pa = (dec2.sin() * dec1.cos() - dec2.cos() * dec1.sin() * dra.cos()) / sin_dist;
    let mut pa = sin_pa.atan2(cos_pa);
    if pa < 0.0 {
        pa += 2.0 * PI;
    }
    let dist = if dist.is_nan() { 0.0 } else { dist };
    (dist, pa)
}

/// Slice version of [`sphere_dist_fast`] with a scalar first point.
pub fn sphere_dist_fast_many(
    ra1: f64,
    dec1: f64,
    ra2: &[f64],
    dec2: &[f64],
) -> (Vec<f64>, Vec<f64>) {
    ra2.iter()
        .zip(dec2.iter())
        .map(|(&r2, &d2)| sphere_dist_fast(ra1, dec1, r2, d2))
        .unzip()
}

/// Check whether a cone (small circle) intersects a convex spherical polygon
/// whose sides are great circles.
///
/// `poles_lon` / `poles_lat` hold the longitudes/latitudes of the poles of the
/// half-spaces defining the polygon (the pole directed into the polygon center).
/// The cone intersects the polygon when every half-space pole is within
/// `π/2 + radius` of the cone center.
///
/// Corresponds to `celestial.cone_in_polysphere` (single cone, one polygon).
pub fn cone_in_polysphere(
    poles_lon: &[f64],
    poles_lat: &[f64],
    lon: f64,
    lat: f64,
    radius: f64,
) -> bool {
    debug_assert_eq!(poles_lon.len(), poles_lat.len());
    poles_lon
        .iter()
        .zip(poles_lat.iter())
        .all(|(&plon, &plat)| {
            let dist =
                (plat.sin() * lat.sin() + plat.cos() * lat.cos() * (plon - lon).cos()).acos();
            dist <= 0.5 * PI + radius
        })
}

/// `cone_in_polysphere` without the `acos`: for thresholds `π/2 + radius < π`
/// the condition `dist ≤ π/2 + radius` is equivalent to
/// `cos(dist) ≥ cos(π/2 + radius)` (cosine is monotonically decreasing on
/// `[0, π]`), and `cos(dist)` is the plain pole×center dot product.  When the
/// threshold reaches π every direction qualifies, so the check short-circuits
/// to `true`.  Used as the conservative tree-walk prefilter; the exact filter
/// happens on the decoded rows.
pub fn cone_in_polysphere_dot(
    poles_lon: &[f64],
    poles_lat: &[f64],
    lon: f64,
    lat: f64,
    radius: f64,
) -> bool {
    debug_assert_eq!(poles_lon.len(), poles_lat.len());
    let threshold = 0.5 * PI + radius;
    if threshold >= PI {
        return true;
    }
    let cos_threshold = threshold.cos();
    poles_lon
        .iter()
        .zip(poles_lat.iter())
        .all(|(&plon, &plat)| {
            let cos_dist = plat.sin() * lat.sin() + plat.cos() * lat.cos() * (plon - lon).cos();
            cos_dist >= cos_threshold
        })
}

/// Position angles of the vertices seen from the polygon center, sorted, and
/// the pole of each consecutive great-circle edge (wrapping around).
///
/// Corresponds to `celestial.polysphere_poles` with the *intended* semantics:
/// the Python version sorts by `sphere_distance_fast(...)[1]`, which is the
/// distance to vertex 1 rather than the position-angle vector returned by
/// `sphere_dist_fast(...)[1]`; the Matlab original sorts by position angle.
pub fn polysphere_poles(verts_lon: &[f64], verts_lat: &[f64]) -> (Vec<f64>, Vec<f64>) {
    debug_assert_eq!(verts_lon.len(), verts_lat.len());
    let n = verts_lon.len();

    // Unit directions of the vertices.
    let cds: Vec<[f64; 3]> = (0..n)
        .map(|i| coo2cosined(verts_lon[i], verts_lat[i]))
        .collect();

    // Center = normalized mean direction.
    let mut mean = [0.0f64; 3];
    for cd in &cds {
        mean[0] += cd[0];
        mean[1] += cd[1];
        mean[2] += cd[2];
    }
    let mean = [mean[0] / n as f64, mean[1] / n as f64, mean[2] / n as f64];
    let (cen_lon, cen_lat) = cosined2coo(mean);

    // Sort vertices by position angle around the center.
    let mut order: Vec<usize> = (0..n).collect();
    let mut pas: Vec<f64> = (0..n)
        .map(|i| sphere_dist_fast(cen_lon, cen_lat, verts_lon[i], verts_lat[i]).1)
        .collect();
    order.sort_by(|&a, &b| {
        pas[a]
            .partial_cmp(&pas[b])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let _ = &mut pas; // keep values stable during sort

    // Poles of the consecutive edges, wrapping around.
    let mut poles_lon = Vec::with_capacity(n);
    let mut poles_lat = Vec::with_capacity(n);
    for k in 0..n {
        let a = cds[order[k]];
        let b = cds[order[(k + 1) % n]];
        let pole = cross_fast(a, b);
        let (plon, plat) = cosined2coo(pole);
        poles_lon.push(plon);
        poles_lat.push(plat);
    }
    (poles_lon, poles_lat)
}

/// Declination range of the great-circle arc between two unit vectors,
/// including interior extrema.
///
/// Along the arc `u(θ) = (a·sin(φ-θ) + b·sinθ)/sinφ` (slerp, `φ` = angle
/// between `a` and `b`) the declination is `asin(u_z)`, so the extrema of
/// `u_z` give the extrema of the declination.  `u_z(θ)` is a sine bump and its
/// only interior critical point solves `tan θ = (b_z - a_z·cos φ)/(a_z·sin φ)`.
pub fn arc_dec_extent(a: [f64; 3], b: [f64; 3]) -> (f64, f64) {
    let dot = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]).clamp(-1.0, 1.0);
    let phi = dot.acos();
    let z_of = |theta: f64| -> f64 {
        if phi < 1e-15 {
            return a[2].clamp(-1.0, 1.0).asin();
        }
        let s = phi.sin();
        let z = (a[2] * (phi - theta).sin() + b[2] * theta.sin()) / s;
        z.clamp(-1.0, 1.0).asin()
    };
    if phi < 1e-15 {
        let lat = a[2].clamp(-1.0, 1.0).asin();
        return (lat, lat);
    }
    let mut lo = z_of(0.0).min(z_of(phi));
    let mut hi = z_of(0.0).max(z_of(phi));
    let az_sin_phi = a[2] * phi.sin();
    let theta = (b[2] - a[2] * phi.cos()).atan2(az_sin_phi);
    for cand in [
        theta,
        theta + std::f64::consts::PI,
        theta - std::f64::consts::PI,
    ] {
        if cand > 0.0 && cand < phi {
            let lat = z_of(cand);
            lo = lo.min(lat);
            hi = hi.max(lat);
        }
    }
    (lo, hi)
}

/// Angular distance between two unit vectors.
pub fn angle_between(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dot = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]).clamp(-1.0, 1.0);
    dot.acos()
}

fn normalize(v: [f64; 3]) -> [f64; 3] {
    let norm = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    [v[0] / norm, v[1] / norm, v[2] / norm]
}

/// Angular distance from a point to a great-circle arc (the shorter of the
/// distances to the arc, zero on it).
pub fn arc_point_dist(a: [f64; 3], b: [f64; 3], p: [f64; 3]) -> f64 {
    let n = normalize(cross_fast(a, b));
    // Closest point of the full great circle to `p`.
    let d = p[0] * n[0] + p[1] * n[1] + p[2] * n[2];
    let q = normalize([p[0] - d * n[0], p[1] - d * n[1], p[2] - d * n[2]]);
    let phi = angle_between(a, b);
    if angle_between(q, a) + angle_between(q, b) <= phi + 1e-12 {
        angle_between(p, q)
    } else {
        angle_between(p, a).min(angle_between(p, b))
    }
}

/// Angular distance from a point to a convex spherical triangle (0 inside).
pub fn point_triangle_dist(corners: &[[f64; 3]; 3], p: [f64; 3]) -> f64 {
    let centroid = normalize([
        corners[0][0] + corners[1][0] + corners[2][0],
        corners[0][1] + corners[1][1] + corners[2][1],
        corners[0][2] + corners[1][2] + corners[2][2],
    ]);
    let mut inside = true;
    for k in 0..3 {
        let mut n = normalize(cross_fast(corners[k], corners[(k + 1) % 3]));
        if n[0] * centroid[0] + n[1] * centroid[1] + n[2] * centroid[2] < 0.0 {
            n = [-n[0], -n[1], -n[2]];
        }
        if p[0] * n[0] + p[1] * n[1] + p[2] * n[2] < 0.0 {
            inside = false;
        }
    }
    if inside {
        return 0.0;
    }
    (0..3)
        .map(|k| arc_point_dist(corners[k], corners[(k + 1) % 3], p))
        .fold(f64::INFINITY, f64::min)
}

/// Given the number of trixels of a complete HTM tree, return
/// `(number_of_levels, number_of_trixels_in_the_highest_level)`.
///
/// `number_of_levels` counts levels from 1 (a tree with 8 root trixels has 1
/// level). Corresponds to `celestial.number_of_trixels_to_level`.
pub fn number_of_trixels_to_level(n_trixels: usize) -> crate::error::Result<(usize, usize)> {
    if n_trixels < 2 {
        return Err(crate::error::Error::InvalidArgument(format!(
            "cannot derive an HTM level from {n_trixels} trixels"
        )));
    }
    let levels = ((n_trixels as f64 / 2.0).ln() / 4.0f64.ln()).floor();
    if levels < 0.0 {
        return Err(crate::error::Error::InvalidArgument(format!(
            "cannot derive an HTM level from {n_trixels} trixels"
        )));
    }
    let levels = levels as usize;
    let highest = 2usize
        .checked_mul(
            4usize
                .checked_pow(levels as u32)
                .ok_or_else(|| crate::error::Error::InvalidArgument("level overflow".into()))?,
        )
        .ok_or_else(|| crate::error::Error::InvalidArgument("level overflow".into()))?;
    Ok((levels, highest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pole_round_trip() {
        let cd = coo2cosined(1.2, -0.3);
        let (lon, lat) = cosined2coo(cd);
        assert!((lon - 1.2).abs() < 1e-12);
        assert!((lat + 0.3).abs() < 1e-12);
    }

    #[test]
    fn dot_prefilter_equals_acos() {
        // The dot-product prefilter must be equivalent to the acos-based
        // cone_in_polysphere: dist ≤ π/2 + r  ⇔  cos(dist) ≥ cos(π/2 + r),
        // with cosine monotonically decreasing on [0, π].
        let mut seed: u64 = 0x5EED_2026_CAFE_F00D;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as f64 / u64::MAX as f64
        };
        for _ in 0..20_000 {
            let lon = rnd() * 2.0 * PI;
            let lat = (rnd() - 0.5) * PI;
            let radius = rnd() * 1.5;
            let mut plon = [0.0f64; 3];
            let mut plat = [0.0f64; 3];
            for k in 0..3 {
                plon[k] = rnd() * 2.0 * PI;
                plat[k] = (rnd() - 0.5) * PI;
            }
            let dot = cone_in_polysphere_dot(&plon, &plat, lon, lat, radius);
            let acos = cone_in_polysphere(&plon, &plat, lon, lat, radius);
            assert_eq!(dot, acos, "prefilter divergence at lon={lon} lat={lat} r={radius} poles={plon:?}/{plat:?}");
        }
    }

    #[test]
    fn known_distance() {
        // 1 degree along the equator.
        let d = sphere_distance_fast(0.0, 0.0, PI / 180.0, 0.0);
        assert!((d - PI / 180.0).abs() < 1e-12);
    }

    #[test]
    fn trixels_to_level() {
        // A full tree through level index 6 holds 8*(4^7-1)/3 = 43688 trixels;
        // the highest level then holds 32768 of them.
        assert_eq!(number_of_trixels_to_level(43688).unwrap(), (7, 32768));
    }
}
