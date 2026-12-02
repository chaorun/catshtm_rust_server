//! Hierarchical Triangular Mesh (HTM) structures.
//!
//! Two representations live here:
//!
//! * [`HtmTree`] — an in-memory tree built from scratch by [`build`], a port of
//!   `celestial.htm_build`. Used by `xmatch_2cats` for trixel corner
//!   coordinates and by tests.
//! * [`HtmIndex`] — the tree as stored in a catalog `<Cat>_htm.hdf5` index
//!   file (13 rows per trixel). Used for cone searches over catalog data.

use crate::celestial;
use crate::error::Result;
use crate::io;

/// One trixel of an [`HtmTree`].
#[derive(Debug, Clone)]
pub struct Trixel {
    /// 1-based trixel index, as used in product file/dataset names.
    pub index: usize,
    /// Level depth, 0 for the root level.
    pub level: usize,
    /// 1-based index of the father trixel (`None` for roots).
    pub father: Option<usize>,
    /// 1-based indices of the four sons (`None` order preserved but empty
    /// semantics are carried by [`HtmTree::is_leaf`]).
    pub sons: [Option<usize>; 4],
    /// The three corner coordinates `[lon, lat]` in radians.
    pub coo: [[f64; 2]; 3],
    /// The three corner unit directions.
    pub cosd: [[f64; 3]; 3],
    /// Poles `[lon, lat]` of the three great-circle edges.
    pub poles: [[f64; 2]; 3],
}

impl Trixel {
    /// Declination range covered by the trixel.
    ///
    /// Note that the great-circle edges can bulge beyond the corners'
    /// declinations (worst for wide edges near the poles and the R.A.
    /// wrap-around), so the range is computed from the exact edge extrema.
    pub fn dec_extent(&self) -> (f64, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for k in 0..3 {
            let (edge_lo, edge_hi) =
                crate::celestial::arc_dec_extent(self.cosd[k], self.cosd[(k + 1) % 3]);
            lo = lo.min(edge_lo);
            hi = hi.max(edge_hi);
        }
        (lo, hi)
    }
}

/// A complete HTM tree with `n_levels` levels (roots at level 0).
#[derive(Debug, Clone)]
pub struct HtmTree {
    trixels: Vec<Trixel>,
    levels: Vec<Vec<usize>>,
}

impl HtmTree {
    /// Number of levels in the tree.
    pub fn n_levels(&self) -> usize {
        self.levels.len()
    }

    /// All trixels, indexed by `trixel.index - 1`.
    pub fn trixels(&self) -> &[Trixel] {
        &self.trixels
    }

    /// 1-based indices of the trixels at level `level`.
    pub fn level(&self, level: usize) -> &[usize] {
        &self.levels[level]
    }

    /// Levels of the tree, each holding 1-based trixel indices.
    pub fn levels(&self) -> &[Vec<usize>] {
        &self.levels
    }

    /// Fetch a trixel by its 1-based index.
    pub fn trixel(&self, index_1based: usize) -> &Trixel {
        &self.trixels[index_1based - 1]
    }
}

/// Build a complete HTM tree with `n_levels` levels (0-based level indices
/// `0..n_levels`). Port of `celestial.htm_build` where the argument is the
/// number of levels to construct.
///
/// Index numbering matches the Matlab/Python tools: roots 1..8 first (four
/// northern, four southern), then each level's trixels in father order, four
/// consecutive sons per father.
pub fn build(n_levels: usize) -> Result<HtmTree> {
    assert!(n_levels >= 1, "an HTM tree needs at least one level");
    let mut trixels: Vec<Trixel> = Vec::new();

    // Roots: four northern, four southern.
    for i in 0..4 {
        let mut coo = [[0.0, 0.0], [PI_2, 0.0], [0.0, PI_2]];
        for v in &mut coo {
            v[0] += i as f64 * PI_2;
        }
        push_root(&mut trixels, coo);
    }
    for i in 0..4 {
        let mut coo = [[0.0, 0.0], [0.0, -PI_2], [PI_2, 0.0]];
        for v in &mut coo {
            v[0] += i as f64 * PI_2;
        }
        push_root(&mut trixels, coo);
    }

    let mut levels: Vec<Vec<usize>> = vec![(1..=8).collect()];

    // Subdivide level by level.
    for level in 1..n_levels {
        let fathers = levels[level - 1].clone();
        let mut this_level = Vec::with_capacity(fathers.len() * 4);
        for &father in &fathers {
            let f = &trixels[father - 1];
            let v1 = f.cosd[0];
            let v2 = f.cosd[1];
            let v3 = f.cosd[2];
            let c0 = celestial::gc_mid_section(v1, v2);
            let c1 = celestial::gc_mid_section(v2, v3);
            let c2 = celestial::gc_mid_section(v3, v1);
            let son_cosd = [[v1, c0, c2], [v2, c1, c0], [v3, c2, c1], [c0, c1, c2]];
            for (j, cosd) in son_cosd.into_iter().enumerate() {
                let index = trixels.len() + 1;
                let mut coo = [[0.0; 2]; 3];
                for (k, cd) in cosd.iter().enumerate() {
                    let (lon, lat) = celestial::cosined2coo(*cd);
                    coo[k] = [lon, lat];
                }
                let (plon, plat) = celestial::polysphere_poles(
                    &coo.iter().map(|c| c[0]).collect::<Vec<_>>(),
                    &coo.iter().map(|c| c[1]).collect::<Vec<_>>(),
                );
                let mut poles = [[0.0; 2]; 3];
                for k in 0..3 {
                    poles[k] = [plon[k], plat[k]];
                }
                trixels.push(Trixel {
                    index,
                    level,
                    father: Some(father),
                    sons: [None; 4],
                    coo,
                    cosd,
                    poles,
                });
                trixels[father - 1].sons[j] = Some(index);
                this_level.push(index);
            }
        }
        levels.push(this_level);
    }

    Ok(HtmTree { trixels, levels })
}

const PI_2: f64 = std::f64::consts::FRAC_PI_2;

fn push_root(trixels: &mut Vec<Trixel>, coo: [[f64; 2]; 3]) {
    let index = trixels.len() + 1;
    let mut cosd = [[0.0; 3]; 3];
    for (k, c) in coo.iter().enumerate() {
        cosd[k] = celestial::coo2cosined(c[0], c[1]);
    }
    let (plon, plat) = celestial::polysphere_poles(
        &coo.iter().map(|c| c[0]).collect::<Vec<_>>(),
        &coo.iter().map(|c| c[1]).collect::<Vec<_>>(),
    );
    let mut poles = [[0.0; 2]; 3];
    for k in 0..3 {
        poles[k] = [plon[k], plat[k]];
    }
    trixels.push(Trixel {
        index,
        level: 0,
        father: None,
        sons: [None; 4],
        coo,
        cosd,
        poles,
    });
}

/// One trixel as stored in a catalog index file (one column of the 13×N
/// matrix).
#[derive(Debug, Clone, Copy)]
pub struct IndexNode {
    /// HTM level (first level is 0).
    pub level: f64,
    /// 1-based index of the father (`NaN` for roots).
    pub father: f64,
    /// 1-based indices of the four sons (`NaN` for leaves).
    pub sons: [f64; 4],
    /// Poles `[lon, lat]` of the three edges.
    pub poles: [[f64; 2]; 3],
    /// Number of sources in the trixel (`NaN`/0 when the trixel holds no
    /// dataset).
    pub nsrc: f64,
}

impl IndexNode {
    /// `true` when the four son slots are all `NaN`, i.e. a leaf.
    pub fn is_leaf(&self) -> bool {
        self.sons.iter().all(|s| s.is_nan())
    }

    /// `true` when the trixel is known to hold at least one source.
    pub fn has_sources(&self) -> bool {
        self.nsrc > 0.0
    }
}

/// The 13×N HTM index of one catalog.
#[derive(Debug, Clone)]
pub struct HtmIndex {
    nodes: Vec<IndexNode>,
}

impl HtmIndex {
    /// Build from the raw 13×N (or N×13) matrix stored in the index file.
    ///
    /// `data` is a flat row-major matrix with `rows * cols` elements, exactly
    /// as read from HDF5; the orientation is normalized here: one dimension
    /// must be 13, the other one is the number of trixels.
    pub fn from_flat(data: &[f64], rows: usize, cols: usize) -> Result<Self> {
        let (nrow, ncol) = if rows == 13 {
            (rows, cols)
        } else if cols == 13 {
            (cols, rows)
        } else {
            return Err(crate::error::Error::InvalidArgument(format!(
                "an HTM index matrix must have one dimension of length 13, got {rows}x{cols}"
            )));
        };
        debug_assert_eq!(nrow, 13);
        let get = |row: usize, col: usize| -> f64 {
            if rows == 13 {
                data[row * cols + col]
            } else {
                data[col * rows + row]
            }
        };
        let mut nodes = Vec::with_capacity(ncol);
        for col in 0..ncol {
            nodes.push(IndexNode {
                level: get(0, col),
                father: get(1, col),
                sons: [get(2, col), get(3, col), get(4, col), get(5, col)],
                poles: [
                    [get(6, col), get(7, col)],
                    [get(8, col), get(9, col)],
                    [get(10, col), get(11, col)],
                ],
                nsrc: get(12, col),
            });
        }
        Ok(HtmIndex { nodes })
    }

    /// Number of trixels in the tree.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// `true` when the index holds no trixel at all.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Access a node by 0-based column index.
    pub fn node(&self, col_0based: usize) -> &IndexNode {
        &self.nodes[col_0based]
    }

    /// Search all leaf trixels intersecting a cone (small circle).
    ///
    /// Returns 0-based trixel indices (column indices into the index matrix),
    /// depth-first in son order — the same order as
    /// `script.htm_search_cone`.
    pub fn search_cone(&self, lon: f64, lat: f64, radius: f64) -> Vec<usize> {
        let mut out = Vec::new();
        for root in 0..8.min(self.nodes.len()) {
            self.search_cone_rec(root, lon, lat, radius, &mut out);
        }
        out
    }

    fn search_cone_rec(&self, col: usize, lon: f64, lat: f64, radius: f64, out: &mut Vec<usize>) {
        let node = &self.nodes[col];
        let plon = [node.poles[0][0], node.poles[1][0], node.poles[2][0]];
        let plat = [node.poles[0][1], node.poles[1][1], node.poles[2][1]];
        // Dot-product prefilter (no acos); the exact filter runs later on the
        // decoded rows, see `celestial::cone_in_polysphere_dot`.
        if !celestial::cone_in_polysphere_dot(&plon, &plat, lon, lat, radius) {
            return;
        }
        if node.is_leaf() {
            out.push(col);
            return;
        }
        for son in node.sons {
            if son.is_nan() || son < 1.0 {
                continue;
            }
            let son = son as usize - 1;
            if son < self.nodes.len() {
                self.search_cone_rec(son, lon, lat, radius, out);
            }
        }
    }

    /// [`search_cone`] restricted to trixels that actually hold sources
    /// (`Nsrc > 0`), matching `script.search_htm_ind`.
    pub fn search_cone_with_sources(&self, lon: f64, lat: f64, radius: f64) -> Vec<usize> {
        let t0 = std::time::Instant::now();
        let ids: Vec<usize> = self
            .search_cone(lon, lat, radius)
            .into_iter()
            .filter(|&col| self.nodes[col].has_sources())
            .collect();
        io::SEARCH_NS.fetch_add(
            (std::time::Instant::now() - t0).as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_shape() {
        let tree = build(3).unwrap();
        // Levels: 8, 32, 128 trixels.
        assert_eq!(tree.level(0).len(), 8);
        assert_eq!(tree.level(1).len(), 32);
        assert_eq!(tree.level(2).len(), 128);
        assert_eq!(tree.trixels().len(), 8 + 32 + 128);
        // Index 1 is the first root, index 9 the first son.
        assert_eq!(tree.trixel(1).sons, [Some(9), Some(10), Some(11), Some(12)]);
        assert_eq!(tree.trixel(9).father, Some(1));
    }

    #[test]
    fn tree_corners_are_unit_vectors() {
        let tree = build(2).unwrap();
        for t in tree.trixels() {
            for cd in &t.cosd {
                let norm = (cd[0] * cd[0] + cd[1] * cd[1] + cd[2] * cd[2]).sqrt();
                assert!((norm - 1.0).abs() < 1e-12);
            }
        }
    }
}
