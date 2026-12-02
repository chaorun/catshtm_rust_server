//! Cross-matching: nearest-neighbour matching on the sphere and the
//! `xmatch_2cats` pipeline.

use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::catalog::{Catalog, ConeSearchOptions};
use crate::celestial;
use crate::error::Result;
use crate::htm::{self, HtmIndex};
use crate::io::Table;

/// Binary search on a sorted column vector, returning the 1-based index of the
/// nearest value (the `mfind_bin` of the Python code).
///
/// The result carries the same "add 1 to be safely above the searched value"
/// semantics as the original.
pub fn mfind_bin(x_sorted: &[f64], val: f64) -> usize {
    let n = x_sorted.len();
    if n == 0 {
        return 0;
    }
    if n < 2 {
        return 1;
    }
    let mut i1: f64 = 1.0;
    let mut i2: f64 = n as f64;
    let mut im: f64 = (0.5 * (i1 + i2)).floor();
    loop {
        if val > x_sorted[(im - 1.0) as usize] {
            i1 = im;
        } else {
            i2 = im;
        }
        let prev = im;
        im = (0.5 * (i1 + i2)).floor();
        if im == prev {
            break;
        }
    }
    im as usize
}

/// Rows of `cat` (sorted by declination in column `col_dec`) within `radius`
/// radians of `(lon, lat)`; returns 0-based row indices
/// (the `search_sortedlat` of the Python code).
pub fn search_sortedlat(
    cat: &Table,
    col_ra: usize,
    col_dec: usize,
    lon: f64,
    lat: f64,
    radius: f64,
) -> Vec<usize> {
    let ncat = cat.nrows();
    if ncat == 0 {
        return Vec::new();
    }
    let ra = cat.real(col_ra).unwrap_or(&[]);
    let dec = cat.real(col_dec).unwrap_or(&[]);
    if ra.len() != ncat || dec.len() != ncat {
        return Vec::new();
    }

    let inear_lo = mfind_bin(dec, lat - radius);
    let inear_hi = mfind_bin(dec, lat + radius);
    let ilow = inear_lo.max(1);
    let ihigh = (ncat.min(inear_hi + 1)).max(ilow); // 1-based, inclusive
    let lo0 = ilow - 1;
    let hi0 = ihigh; // exclusive

    let (dist, _) = celestial::sphere_dist_fast_many(lon, lat, &ra[lo0..hi0], &dec[lo0..hi0]);
    dist.iter()
        .enumerate()
        .filter(|(_, &d)| d <= radius)
        .map(|(k, _)| lo0 + k)
        .collect()
}

/// One matched reference source: all catalog counterparts within the radius.
#[derive(Debug, Clone)]
pub struct MatchEntry {
    /// Row index into the reference catalog.
    pub ind_ref: usize,
    /// Row indices into the searched catalog.
    pub ind_cat: Vec<usize>,
    /// Angular distances (radians) for each counterpart.
    pub dist: Vec<f64>,
}

/// Result of [`match_cats`].
#[derive(Debug, Clone, Default)]
pub struct MatchResult {
    /// Number of counterparts per reference source.
    pub nfound: Vec<usize>,
    /// Minimum distance (radians) per reference source, `NaN` when unmatched.
    pub min_dist: Vec<f64>,
    /// Position angle of the closest counterpart, `NaN` when unmatched.
    pub min_pa: Vec<f64>,
    /// One entry per *matched* reference source.
    pub entries: Vec<MatchEntry>,
    /// Closest counterpart row per reference source (`None` when unmatched).
    pub ind_cat_min_dist: Vec<Option<usize>>,
}

/// For each entry of `refcat`, find all sources of `cat` within `radius`
/// radians (`cat` must be sorted by its declination column).
///
/// Port of `script.match_cats`, with the row-offset bug fixed: the original
/// computes `Ilow[Icr]` where `Ilow[Iref]` is meant, producing wrong
/// counterpart indices whenever a reference source has no candidate at all.
pub fn match_cats(
    cat: &Table,
    refcat: &Table,
    radius: f64,
    col_ra: usize,
    col_dec: usize,
) -> MatchResult {
    let ncat = cat.nrows();
    let nref = refcat.nrows();
    let cat_ra = cat.real(col_ra).unwrap_or(&[]);
    let cat_dec = cat.real(col_dec).unwrap_or(&[]);
    let ref_ra = refcat.real(col_ra).unwrap_or(&[]);
    let ref_dec = refcat.real(col_dec).unwrap_or(&[]);

    let mut out = MatchResult {
        nfound: vec![0; nref],
        min_dist: vec![f64::NAN; nref],
        min_pa: vec![f64::NAN; nref],
        entries: Vec::new(),
        ind_cat_min_dist: vec![None; nref],
    };
    if ncat == 0 || nref == 0 {
        return out;
    }

    for iref in 0..nref {
        let up = mfind_bin(cat_dec, ref_dec[iref] + radius);
        let low = mfind_bin(cat_dec, ref_dec[iref] - radius);
        let ilow = low.max(1);
        let iupp = ncat.min(up + 1); // 1-based, inclusive
        if iupp < ilow {
            continue;
        }
        let lo0 = ilow - 1;
        let hi0 = iupp; // exclusive

        let (dist, pa) = celestial::sphere_dist_fast_many(
            ref_ra[iref],
            ref_dec[iref],
            &cat_ra[lo0..hi0],
            &cat_dec[lo0..hi0],
        );
        let rel: Vec<usize> = dist
            .iter()
            .enumerate()
            .filter(|(_, &d)| d <= radius)
            .map(|(k, _)| k)
            .collect();
        if rel.is_empty() {
            continue;
        }
        out.nfound[iref] = rel.len();
        let (best_k, &best_d) = rel
            .iter()
            .enumerate()
            .min_by(|(_, &a), (_, &b)| {
                dist[a]
                    .partial_cmp(&dist[b])
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(k, &r)| (k, &dist[r]))
            .unwrap();
        out.min_dist[iref] = best_d;
        out.min_pa[iref] = pa[rel[best_k]];
        out.ind_cat_min_dist[iref] = Some(lo0 + rel[best_k]);
        out.entries.push(MatchEntry {
            ind_ref: iref,
            ind_cat: rel.iter().map(|&k| lo0 + k).collect(),
            dist: rel.iter().map(|&k| dist[k]).collect(),
        });
    }
    out
}

/// Per-source result of [`sources_match`].
#[derive(Debug, Clone, Default)]
pub struct SourcesMatch {
    /// The reference rows found around the input catalog (sorted by
    /// declination).
    pub cat_h: Table,
    /// Per input source: row into `cat_h` of the closest match.
    pub matched_row: Vec<Option<usize>>,
    /// Per input source: number of `cat_h` rows within the search radius.
    pub nmatch: Vec<usize>,
    /// Per input source: distance (radians) of the closest match.
    pub dist: Vec<f64>,
}

/// Match the rows of `cat` (columns 0/1 = R.A./Dec. in radians) against the
/// on-disk catalog, like the Python `script.sources_match`.
pub fn sources_match(
    catalog: &Catalog,
    cat: &Table,
    search_radius_arcsec: f64,
) -> Result<SourcesMatch> {
    const RAD: f64 = 180.0 / std::f64::consts::PI;
    let search_radius_rad = search_radius_arcsec / (RAD * 3600.0);

    let ra = cat.real(0).unwrap_or(&[]).to_vec();
    let dec = cat.real(1).unwrap_or(&[]).to_vec();
    let nsrc = cat.nrows();

    // Robust center: median of the input coordinates (NaNs ignored).
    let med_ra = nan_median(&ra);
    let med_dec = nan_median(&dec);

    // Cone that covers all input sources, with a tiny relative margin.
    let d = celestial::sphere_distance_fast_many(med_ra, med_dec, &ra, &dec);
    let dmax = d.iter().cloned().fold(f64::NAN, f64::max);
    let radius_arcsec = dmax * (1.0 + 10.0 * f64::EPSILON) * RAD * 3600.0;

    let cat_h_unsorted = catalog.cone_search(
        med_ra,
        med_dec,
        radius_arcsec,
        &ConeSearchOptions::default(),
    )?;
    let (cat_h, _) = cat_h_unsorted.sort_rows_by(1);

    let mut out = SourcesMatch {
        matched_row: vec![None; nsrc],
        nmatch: vec![0; nsrc],
        dist: vec![f64::NAN; nsrc],
        cat_h,
    };

    for isrc in 0..nsrc {
        let rows = search_sortedlat(&out.cat_h, 0, 1, ra[isrc], dec[isrc], search_radius_rad);
        if rows.is_empty() {
            continue;
        }
        out.nmatch[isrc] = rows.len();
        let cat_ra = out.cat_h.real(0).unwrap_or(&[]);
        let cat_dec = out.cat_h.real(1).unwrap_or(&[]);
        let mut best: Option<(usize, f64)> = None;
        for &r in &rows {
            let dist = celestial::sphere_distance_fast(ra[isrc], dec[isrc], cat_ra[r], cat_dec[r]);
            if best.is_none_or(|(_, d)| dist < d) {
                best = Some((r, dist));
            }
        }
        let (row, dist) = best.unwrap();
        out.matched_row[isrc] = Some(row);
        out.dist[isrc] = dist;
    }
    Ok(out)
}

fn nan_median(values: &[f64]) -> f64 {
    let mut v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// Options for [`xmatch_2cats`].
#[derive(Debug, Clone)]
pub struct XmatchOptions {
    /// Search radius in `radius_units` (default 2 arcsec, as in the Python
    /// API).
    pub search_radius: f64,
    /// Unit of the search radius (the Python `RadiusUnits`).
    pub radius_units: crate::catalog::AngleUnit,
    /// When set, cross-matching rows are saved below this directory.
    pub output: Option<std::path::PathBuf>,
    /// Save the combined `cross-matching_result_full.txt`.
    pub save_in_one_file: bool,
    /// Save the two per-catalog files.
    pub save_in_separate_files: bool,
    /// Print progress information.
    pub verbose: bool,
    /// Number of worker threads for the trixel loop (the Python code is
    /// single-threaded).  `1` (the default) keeps the sequential behavior;
    /// `0` picks the number of logical CPUs.  Values `> 1` require
    /// `on_trixel` to be `None` and `XmatchOptions::output` to be `Some`
    /// (files are staged per worker and merged in trixel order).
    pub parallel: usize,
}

impl Default for XmatchOptions {
    fn default() -> Self {
        Self {
            search_radius: 2.0,
            radius_units: crate::catalog::AngleUnit::Arcsec,
            output: None,
            save_in_one_file: true,
            save_in_separate_files: true,
            verbose: false,
            parallel: 1,
        }
    }
}

/// Per-trixel notification passed to the optional `on_trixel` callback.
#[derive(Debug)]
pub struct XmatchTrixelEvent<'a> {
    /// 1-based trixel index of catalog 1.
    pub trixel_index: usize,
    /// Rows of the catalog-1 trixel.
    pub cat1: &'a Table,
    /// Catalog-2 rows around the trixel, sorted by declination.
    pub cat2_sorted: &'a Table,
    /// Per `cat1` row: closest `cat2_sorted` row (`None` when unmatched).
    pub nearest: &'a [Option<usize>],
    /// Per `cat1` row: distance (radians) of the closest match.
    pub dist: &'a [f64],
    /// Per `cat1` row: number of `cat2` counterparts within the radius.
    pub nmatch: &'a [usize],
}

/// Summary of an [`xmatch_2cats`] run.
#[derive(Debug, Clone, Default)]
pub struct XmatchSummary {
    /// Number of trixels of catalog 1 that were visited.
    pub trixels_visited: usize,
    /// Number of non-empty trixels of catalog 1 that were cross-matched.
    pub trixels_matched: usize,
    /// Total number of catalog-1 sources processed.
    pub sources_processed: usize,
    /// Total number of catalog-1 sources with at least one counterpart.
    pub sources_matched: usize,
}

/// Cross-match two HDF5/HTM catalogs: for every source of `name1`, find the
/// nearest source of `name2` within the search radius.
///
/// Port of `script.xmatch_2cats` (without the interactive debugger hooks).
/// Per-trixel results are reported to `on_trixel` and, when `opts.output` is
/// set, appended to CSV files named like the Python version.  With
/// [`XmatchOptions::parallel`] `> 1` the trixel loop runs on a worker pool;
/// the on-disk output is then merged in trixel order so that the files are
/// byte-identical to the sequential run, and `on_trixel` must be `None`.
pub fn xmatch_2cats<F>(
    root: impl AsRef<Path>,
    name1: &str,
    name2: &str,
    opts: &XmatchOptions,
    mut on_trixel: Option<F>,
) -> Result<XmatchSummary>
where
    F: FnMut(&XmatchTrixelEvent),
{
    let radius_rad = opts.radius_units.to_radians(opts.search_radius);
    let parallel = match opts.parallel {
        0 => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        n => n,
    };
    if parallel > 1 {
        if on_trixel.is_some() {
            return Err(crate::error::Error::InvalidArgument(
                "xmatch_2cats: on_trixel callbacks require parallel=1".to_string(),
            ));
        }
        return xmatch_2cats_parallel(root.as_ref(), name1, name2, opts, radius_rad, parallel);
    }
    let cb: Option<&mut dyn FnMut(&XmatchTrixelEvent)> = on_trixel.as_mut().map(|f| f as _);
    xmatch_2cats_sequential(root, name1, name2, opts, radius_rad, cb)
}

type TrixelCallback<'a> = &'a mut dyn FnMut(&XmatchTrixelEvent);

/// Sequential driver (the original single-threaded pipeline).
fn xmatch_2cats_sequential(
    root: impl AsRef<Path>,
    name1: &str,
    name2: &str,
    opts: &XmatchOptions,
    radius_rad: f64,
    mut on_trixel: Option<TrixelCallback>,
) -> Result<XmatchSummary> {
    let setup = XmatchSetup::open(root.as_ref(), name1, name2, opts.verbose)?;
    let cat1 = Catalog::open(root.as_ref(), name1);
    let cat2 = Catalog::open(root.as_ref(), name2);

    let meta1 = setup.meta1.clone();
    let meta2 = setup.meta2.clone();
    let mut summary = XmatchSummary::default();
    let mut writers = Writers::create(opts, name1, name2, &meta1, &meta2)?;

    for &trixel_index in &setup.level1 {
        summary.trixels_visited += 1;
        let node = setup.index1.node(trixel_index - 1);
        if !node.has_sources() {
            continue;
        }
        summary.trixels_matched += 1;

        let m = match_one_trixel(
            &cat1,
            &cat2,
            &setup.index2,
            &setup.tree,
            radius_rad,
            trixel_index,
        )?;
        if m.t1.is_empty() {
            continue;
        }
        summary.sources_processed += m.t1.nrows();
        summary
            .sources_matched
            += m.nearest.iter().filter(|mm| mm.is_some()).count();

        writers.write_trixel(trixel_index, &m.t1, &m.cat2_sorted, &m.nearest)?;

        if let Some(cb) = on_trixel.as_mut() {
            cb(&XmatchTrixelEvent {
                trixel_index,
                cat1: &m.t1,
                cat2_sorted: &m.cat2_sorted,
                nearest: &m.nearest,
                dist: &m.dist,
                nmatch: &m.nmatch,
            });
        }
    }

    writers.finish()?;
    Ok(summary)
}

/// Shared state both drivers pre-compute once per catalog pair.
struct XmatchSetup {
    index1: Arc<HtmIndex>,
    index2: Arc<HtmIndex>,
    meta1: Arc<crate::matmeta::ColMeta>,
    meta2: Arc<crate::matmeta::ColMeta>,
    tree: Arc<htm::HtmTree>,
    /// All level-1 (= finest common level) trixel indices, in order; the
    /// sequential and the parallel driver visit them in this exact order.
    level1: Vec<usize>,
}

impl XmatchSetup {
    fn open(
        root: &Path,
        name1: &str,
        name2: &str,
        verbose: bool,
    ) -> Result<Self> {
        let cat1 = Catalog::open(root, name1);
        let cat2 = Catalog::open(root, name2);
        let index1 = cat1.index()?;
        let index2 = cat2.index()?;
        let meta1 = cat1.colcell()?;
        let meta2 = cat2.colcell()?;

        let (l1, _) = celestial::number_of_trixels_to_level(index1.len())?;
        let (l2, _) = celestial::number_of_trixels_to_level(index2.len())?;
        let lmax = l1.max(l2);
        if verbose {
            eprintln!("{name1}: {} trixels (level {l1})", index1.len());
            eprintln!("{name2}: {} trixels (level {l2})", index2.len());
        }

        // The built tree supplies trixel corner coordinates; its level `l-1`
        // holds exactly the deepest trixels of a catalog with `l` levels.
        let tree = Arc::new(htm::build(lmax)?);
        let level1 = tree.level(l1 - 1).to_vec();
        Ok(Self {
            index1,
            index2,
            meta1,
            meta2,
            tree,
            level1,
        })
    }
}

/// One catalog-1 trixel cross-matched against the catalog-2 window.
struct TrixelMatch {
    /// Loaded rows of the catalog-1 trixel.
    t1: Arc<Table>,
    /// Catalog-2 rows around the trixel, sorted by declination.
    cat2_sorted: Table,
    /// Per cat1 row: closest cat2_sorted row (`None` when unmatched).
    nearest: Vec<Option<usize>>,
    /// Per cat1 row: distance (radians) of the closest match.
    dist: Vec<f64>,
    /// Per cat1 row: number of cat2 counterparts within the radius.
    nmatch: Vec<usize>,
}

/// The per-trixel pipeline shared by the sequential and the parallel drivers
/// (circumscribed cone construction, catalog-2 window selection, declination
/// sort, nearest-neighbour matching).
///
/// Circumscribed cone around the trixel corners, enlarged by the search
/// radius (vector-mean center; the Python code averages longitudes
/// arithmetically, which breaks near the R.A. wrap-around).
#[allow(clippy::too_many_arguments)]
fn match_one_trixel(
    cat1: &Catalog,
    cat2: &Catalog,
    index2: &HtmIndex,
    tree: &htm::HtmTree,
    radius_rad: f64,
    trixel_index: usize,
) -> Result<TrixelMatch> {
    let t1 = cat1.load_trixel(trixel_index)?;
    if t1.is_empty() {
        return Ok(TrixelMatch {
            t1,
            cat2_sorted: Table::new(),
            nearest: Vec::new(),
            dist: Vec::new(),
            nmatch: Vec::new(),
        });
    }
    let n_t1 = t1.nrows();

    let trix = tree.trixel(trixel_index);
    let mut center = [0.0f64; 3];
    for corner in &trix.cosd {
        for k in 0..3 {
            center[k] += corner[k];
        }
    }
    let (mean_ra, mean_dec) = celestial::cosined2coo(center);
    let corners_ra: Vec<f64> = trix.coo.iter().map(|c| c[0]).collect();
    let corners_dec: Vec<f64> = trix.coo.iter().map(|c| c[1]).collect();
    // Declination extent of the whole trixel: the great-circle edges bulge
    // beyond the corners' declinations (the Python code only uses the corners
    // and drops such sources).
    let (trix_dec_lo, trix_dec_hi) = trix.dec_extent();
    let min_dec = trix_dec_lo - radius_rad;
    let max_dec = trix_dec_hi + radius_rad;
    // For a convex region the farthest point from an interior center is a
    // corner, so the circumscribed cone radius needs corners only.
    let d_corner =
        celestial::sphere_distance_fast_many(mean_ra, mean_dec, &corners_ra, &corners_dec);
    let circ_radius = d_corner.iter().cloned().fold(f64::NEG_INFINITY, f64::max) + radius_rad;

    // Catalog-2 trixels overlapping the cone.  `search_cone` is a
    // conservative pole-based prefilter; the candidates are refined with the
    // exact triangle distance to the cone center and a declination overlap
    // check before loading any data.
    let center = celestial::coo2cosined(mean_ra, mean_dec);
    let id2s: Vec<usize> = index2
        .search_cone(mean_ra, mean_dec, circ_radius)
        .into_iter()
        .map(|id0| id0 + 1)
        .filter(|&id2| {
            let t2 = tree.trixel(id2);
            let (dec_lo, dec_hi) = t2.dec_extent();
            dec_hi >= min_dec && dec_lo <= max_dec
                && celestial::point_triangle_dist(&t2.cosd, center) <= circ_radius
        })
        .collect();
    let mut cat2_rows = Table::new();
    for id2 in id2s {
        let part = cat2.load_trixel_by_dec(id2, min_dec, max_dec)?;
        cat2_rows.append_rows(&part);
    }
    if cat2_rows.is_empty() {
        return Ok(TrixelMatch {
            t1,
            cat2_sorted: Table::new(),
            nearest: vec![None; n_t1],
            dist: vec![f64::NAN; n_t1],
            nmatch: vec![0; n_t1],
        });
    }
    let (cat2_sorted, _) = cat2_rows.sort_rows_by(1);

    let mr = match_cats(&cat2_sorted, &t1, radius_rad, 0, 1);
    Ok(TrixelMatch {
        t1,
        cat2_sorted,
        nearest: mr.ind_cat_min_dist,
        dist: mr.min_dist,
        nmatch: mr.nfound,
    })
}

/// CSV writers for the optional on-disk output.
struct Writers {
    full: Option<Box<dyn Write>>,
    cat1: Option<Box<dyn Write>>,
    cat2: Option<Box<dyn Write>>,
    ncol1: usize,
}

impl Writers {
    fn create(
        opts: &XmatchOptions,
        name1: &str,
        name2: &str,
        meta1: &crate::matmeta::ColMeta,
        meta2: &crate::matmeta::ColMeta,
    ) -> Result<Self> {
        let Some(dir) = &opts.output else {
            return Ok(Self {
                full: None,
                cat1: None,
                cat2: None,
                ncol1: meta1.ncols(),
            });
        };
        std::fs::create_dir_all(dir)?;

        let header1 = header_line(name1, meta1);
        let header2 = header_line(name2, meta2);

        let mut w = Self {
            full: None,
            cat1: None,
            cat2: None,
            ncol1: meta1.ncols(),
        };
        if opts.save_in_one_file {
            let mut f = std::io::BufWriter::new(std::fs::File::create(
                dir.join("cross-matching_result_full.txt"),
            )?);
            writeln!(f, "# {header1},{header2}")?;
            w.full = Some(Box::new(f));
        }
        if opts.save_in_separate_files {
            let mut f1 = std::io::BufWriter::new(std::fs::File::create(
                dir.join(format!("cross-matching_result_{name1}.txt")),
            )?);
            writeln!(f1, "# {header1}")?;
            w.cat1 = Some(Box::new(f1));
            let mut f2 = std::io::BufWriter::new(std::fs::File::create(
                dir.join(format!("cross-matching_result_{name2}.txt")),
            )?);
            writeln!(f2, "# {header2}")?;
            w.cat2 = Some(Box::new(f2));
        }
        Ok(w)
    }

    fn write_trixel(
        &mut self,
        _trixel_index: usize,
        t1: &Table,
        cat2_sorted: &Table,
        nearest: &[Option<usize>],
    ) -> Result<()> {
        for (r, m) in nearest.iter().enumerate() {
            let Some(row) = m else { continue };
            if let Some(w) = self.full.as_mut() {
                writeln!(w, "{},{}", t1.csv_row(r), cat2_sorted.csv_row(*row))?;
            }
            if let Some(w) = self.cat1.as_mut() {
                writeln!(w, "{}", t1.csv_row(r))?;
            }
            if let Some(w) = self.cat2.as_mut() {
                writeln!(w, "{}", cat2_sorted.csv_row(*row))?;
            }
        }
        let _ = self.ncol1;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        for w in [self.full.as_mut(), self.cat1.as_mut(), self.cat2.as_mut()]
            .into_iter()
            .flatten()
        {
            w.flush()?;
        }
        Ok(())
    }
}

/// Header line of the cross-matching CSV files:/// `cat1:col (unit),cat1:col (unit),...` — public so the HTTP service matches
/// the on-disk output byte for byte.
pub fn header_line(name: &str, meta: &crate::matmeta::ColMeta) -> String {
    (0..meta.ncols())
        .map(|i| format!("{name}:{} ({})", meta.names[i], meta.units[i]))
        .collect::<Vec<_>>()
        .join(",")
}

/// The CSV payloads produced by one claimed chunk of level-1 trixels.  The
/// three payloads are staged per chunk and written to the final files in
/// strict chunk order after the worker pool joins.
struct ChunkOut {
    chunk_no: usize,
    /// Rows for `cross-matching_result_full.txt` (empty when not requested).
    full: Vec<u8>,
    /// Rows for `cross-matching_result_<cat1>.txt`.
    cat1: Vec<u8>,
    /// Rows for `cross-matching_result_<cat2>.txt`.
    cat2: Vec<u8>,
}

/// Parallel driver, `parallel > 1`.
///
/// The level-1 trixels are cut into fixed-size chunks that workers claim
/// through an atomic cursor, so chunk `k` always covers the same trixels the
/// sequential loop visits at that point.  Each chunk stages its CSV payloads
/// in memory; after the pool joins they are written to the final files in
/// strict chunk order, keeping the on-disk bytes identical to the sequential
/// run (at the cost of buffering the staged output until the flush).
fn xmatch_2cats_parallel(
    root: &Path,
    name1: &str,
    name2: &str,
    opts: &XmatchOptions,
    radius_rad: f64,
    parallel: usize,
) -> Result<XmatchSummary> {
    let setup = Arc::new(XmatchSetup::open(root, name1, name2, opts.verbose)?);
    let dir1 = crate::get_cat_dir(name1).to_string();
    let base1 = crate::get_cat_base_name(name1).to_string();
    let dir2 = crate::get_cat_dir(name2).to_string();
    let base2 = crate::get_cat_base_name(name2).to_string();

    let chunk = 64;
    let n_chunks = setup.level1.len().div_ceil(chunk);
    let n_workers = parallel.min(n_chunks.max(1)).max(1);
    if opts.verbose {
        eprintln!("xmatch_2cats: {n_workers} workers over {n_chunks} chunks");
    }
    // Finished chunks keyed by claim order; drained sequentially after the
    // pool joins.
    let queue =
        std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::BTreeMap::<usize, ChunkOut>::new(),
        ));
    let cursor = std::sync::atomic::AtomicUsize::new(0);

    // Final output files, opened (and headered) exactly once up front.
    let (mut final_full, mut final_cat1, mut final_cat2) = if let Some(dir) = &opts.output {
        std::fs::create_dir_all(dir)?;
        let mk = |name: &str, header: String| -> Result<BufWriter<std::fs::File>> {
            let f = std::fs::File::create(dir.join(name))?;
            let mut w = BufWriter::new(f);
            writeln!(w, "# {header}")?;
            Ok(w)
        };
        let full = if opts.save_in_one_file {
            Some(mk(
                "cross-matching_result_full.txt",
                header_line(name1, &setup.meta1) + "," + &header_line(name2, &setup.meta2),
            )?)
        } else {
            None
        };
        let w1 = if opts.save_in_separate_files {
            Some(mk(
                &format!("cross-matching_result_{name1}.txt"),
                header_line(name1, &setup.meta1),
            )?)
        } else {
            None
        };
        let w2 = if opts.save_in_separate_files {
            Some(mk(
                &format!("cross-matching_result_{name2}.txt"),
                header_line(name2, &setup.meta2),
            )?)
        } else {
            None
        };
        (full, w1, w2)
    } else {
        (None, None, None)
    };

    let save_full = opts.output.is_some() && opts.save_in_one_file;
    let save_cat1 = opts.output.is_some() && opts.save_in_separate_files;
    let save_cat2 = save_cat1;

    let total = std::thread::scope(|scope| -> Result<XmatchSummary> {
        let mut handles = Vec::with_capacity(n_workers);
        for _ in 0..n_workers {
            let setup = setup.clone();
            let queue = queue.clone();
            let cursor = &cursor;
            let dir1 = dir1.as_str();
            let base1 = base1.as_str();
            let dir2 = dir2.as_str();
            let base2 = base2.as_str();
            handles.push(scope.spawn(move || -> Result<XmatchSummary> {
                let cat1 = Catalog::with_shared(
                    root,
                    dir1,
                    base1,
                    setup.index1.clone(),
                    setup.meta1.clone(),
                );
                let cat2 = Catalog::with_shared(
                    root,
                    dir2,
                    base2,
                    setup.index2.clone(),
                    setup.meta2.clone(),
                );
                let mut summary = XmatchSummary::default();
                loop {
                    let c = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if c >= n_chunks {
                        break;
                    }
                    let lo = c * chunk;
                    let hi = (lo + chunk).min(setup.level1.len());
                    let mut out = ChunkOut {
                        chunk_no: c,
                        full: Vec::with_capacity(4096),
                        cat1: Vec::with_capacity(2048),
                        cat2: Vec::with_capacity(2048),
                    };
                    let mut full = WriteSink::new(&mut out.full, save_full);
                    let mut sink1 = WriteSink::new(&mut out.cat1, save_cat1);
                    let mut sink2 = WriteSink::new(&mut out.cat2, save_cat2);
                    for &trixel_index in &setup.level1[lo..hi] {
                        summary.trixels_visited += 1;
                        let node = setup.index1.node(trixel_index - 1);
                        if !node.has_sources() {
                            continue;
                        }
                        summary.trixels_matched += 1;

                        let m = match_one_trixel(
                            &cat1, &cat2, &setup.index2, &setup.tree, radius_rad, trixel_index,
                        )?;
                        if m.t1.is_empty() {
                            continue;
                        }
                        summary.sources_processed += m.t1.nrows();
                        summary
                            .sources_matched
                            += m.nearest.iter().filter(|m| m.is_some()).count();

                        write_matches(&mut full, &m, WhichOut::Full)?;
                        write_matches(&mut sink1, &m, WhichOut::Cat1)?;
                        write_matches(&mut sink2, &m, WhichOut::Cat2)?;
                    }
                    queue.lock().unwrap().insert(out.chunk_no, out);
                }
                Ok(summary)
            }));
        }

        let mut summary = XmatchSummary::default();
        for h in handles {
            let ws = h.join().map_err(|_| {
                crate::error::Error::InvalidArgument("xmatch worker panicked".to_string())
            })??;
            summary.trixels_visited += ws.trixels_visited;
            summary.trixels_matched += ws.trixels_matched;
            summary.sources_processed += ws.sources_processed;
            summary.sources_matched += ws.sources_matched;
        }
        Ok(summary)
    })?;

    // Drain the finished chunks in strict chunk order (all workers are done,
    // so every chunk number is present).
    let mut chunks = queue.lock().unwrap();
    for c in 0..n_chunks {
        let out = chunks.remove(&c).expect("every chunk must be present");
        if let Some(w) = final_full.as_mut() {
            w.write_all(&out.full)?;
        }
        if let Some(w) = final_cat1.as_mut() {
            w.write_all(&out.cat1)?;
        }
        if let Some(w) = final_cat2.as_mut() {
            w.write_all(&out.cat2)?;
        }
    }
    debug_assert!(chunks.is_empty());
    drop(chunks);
    if let Some(w) = final_full.as_mut() {
        w.flush()?;
    }
    if let Some(w) = final_cat1.as_mut() {
        w.flush()?;
    }
    if let Some(w) = final_cat2.as_mut() {
        w.flush()?;
    }
    Ok(total)
}

/// Either appends into the staged buffer (option on) or discards into a
/// reusable scratch buffer (option off).
struct WriteSink<'a> {
    buf: Option<&'a mut Vec<u8>>,
    scratch: Vec<u8>,
}

impl<'a> WriteSink<'a> {
    fn new(buf: &'a mut Vec<u8>, enabled: bool) -> Self {
        Self {
            buf: if enabled { Some(buf) } else { None },
            scratch: Vec::new(),
        }
    }

    /// Live target of the sink (the staged buffer or the discard scratch).
    fn buf_vec(&mut self) -> &mut Vec<u8> {
        match self.buf.as_mut() {
            Some(b) => b,
            None => &mut self.scratch,
        }
    }
}

// # (retired) std::io::Write view of the sink — write_matches now appends
// directly through [`WriteSink::buf_vec`] via `Table::write_csv_row_into`.
// impl Write for WriteSink<'_> {
//     fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
//         match self.buf.as_mut() {
//             // The staged payloads are UTF-8 by construction.
//             Some(b) => {
//                 b.push_str(&String::from_utf8_lossy(data));
//                 Ok(data.len())
//             }
//             None => Ok(data.len()),
//         }
//     }
//     fn flush(&mut self) -> std::io::Result<()> {
//         Ok(())
//     }
// }

/// Which of the three output files the sink feeds.
#[derive(Debug, Clone, Copy)]
enum WhichOut {
    /// `cross-matching_result_full.txt` — cat1 row, cat2 row.
    Full,
    /// `cross-matching_result_<cat1>.txt` — cat1 row only.
    Cat1,
    /// `cross-matching_result_<cat2>.txt` — cat2 row only.
    Cat2,
}

/// Extend a sink with the matched rows of one trixel.
fn write_matches(w: &mut WriteSink, m: &TrixelMatch, which: WhichOut) -> std::io::Result<()> {
    for (r, mm) in m.nearest.iter().enumerate() {
        let Some(row) = mm else { continue };
        match which {
            WhichOut::Full => {
                m.t1.write_csv_row_into(r, w.buf_vec());
                w.buf_vec().push(b',');
                m.cat2_sorted.write_csv_row_into(*row, w.buf_vec());
                w.buf_vec().push(b'\n');
            }
            WhichOut::Cat1 => {
                m.t1.write_csv_row_into(r, w.buf_vec());
                w.buf_vec().push(b'\n');
            }
            WhichOut::Cat2 => {
                m.cat2_sorted.write_csv_row_into(*row, w.buf_vec());
                w.buf_vec().push(b'\n');
            }
        }
    }
    Ok(())
}

