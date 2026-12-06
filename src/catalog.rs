//! Catalog access: cone search and trixel loading over HDF5/HTM products.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::celestial;
use crate::error::{Error, Result};
use crate::htm::HtmIndex;
use crate::io::{self, Table};
use crate::matmeta::{self, ColMeta};

/// Angular units accepted for cone radii (mirrors the Python `RadiusUnits`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AngleUnit {
    /// Arc seconds (the default, as in the Python API).
    #[default]
    Arcsec,
    /// Arc minutes.
    Arcmin,
    /// Degrees.
    Deg,
    /// Radians.
    Rad,
}

impl AngleUnit {
    /// Parse a unit name the way the Python API does (case-insensitive).
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "arcsec" | "arcsecond" | "arcseconds" | "asec" => Ok(AngleUnit::Arcsec),
            "arcmin" | "arcminute" | "arcminutes" | "amin" => Ok(AngleUnit::Arcmin),
            "deg" | "degree" | "degrees" => Ok(AngleUnit::Deg),
            "rad" | "radian" | "radians" => Ok(AngleUnit::Rad),
            other => Err(Error::InvalidArgument(format!(
                "unsupported angle unit `{other}`; use arcsec, arcmin, deg or rad"
            ))),
        }
    }

    /// Convert a value in this unit to radians.
    pub fn to_radians(self, value: f64) -> f64 {
        let rad = 180.0 / std::f64::consts::PI;
        match self {
            AngleUnit::Arcsec => value / (rad * 3600.0),
            AngleUnit::Arcmin => value / (rad * 60.0),
            AngleUnit::Deg => value / rad,
            AngleUnit::Rad => value,
        }
    }
}

/// One numeric column-range filter (both bounds open — identical to the PHP
/// reference's `mag_g>a and mag_g<b` SQL semantics; NaN rows drop like SQL
/// NULLs).  `exact` takes precedence over the range when set (ASU `col=value`).
#[derive(Debug, Clone, Copy)]
pub struct ColumnRange {
    /// 0-based local column index.
    pub col: usize,
    /// Exclusive lower bound.
    pub lo: f64,
    /// Exclusive upper bound.
    pub hi: f64,
    /// Exact-equality value (`col=value`); when `Some`, `lo`/`hi` are unused.
    pub exact: Option<f64>,
}

impl ColumnRange {
    /// `lo < col < hi` (both bounds exclusive).
    pub fn range(col: usize, lo: f64, hi: f64) -> Self {
        Self {
            col,
            lo,
            hi,
            exact: None,
        }
    }

    /// `col == value` (floating-point equality; NaN rows never match).
    pub fn exact(col: usize, value: f64) -> Self {
        Self {
            col,
            lo: 0.0,
            hi: 0.0,
            exact: Some(value),
        }
    }
}

/// Options for [`Catalog::cone_search`].
#[derive(Debug, Clone)]
pub struct ConeSearchOptions {
    /// Column index holding R.A. (0-based), as in the Python `ColRa`.
    pub col_ra: usize,
    /// Column index holding Dec. (0-based), as in the Python `ColDec`.
    pub col_dec: usize,
    /// Keep only sources inside the cone (the Python `OnlyCone`, default
    /// `true`).
    pub only_cone: bool,
    /// Unit of the search radius.
    pub radius_units: AngleUnit,
    /// Datasets per data file (`NcatInFile`, default 100).
    pub ncat_in_file: usize,
    /// Numeric column-range filters applied after the cone cut (all must
    /// pass).  Empty = no filtering.
    pub column_filters: Vec<ColumnRange>,
}

impl Default for ConeSearchOptions {
    fn default() -> Self {
        Self {
            col_ra: 0,
            col_dec: 1,
            only_cone: true,
            radius_units: AngleUnit::Arcsec,
            ncat_in_file: 100,
            column_filters: Vec::new(),
        }
    }
}

/// A local catalog in the HDF5/HTM large-catalog format.
///
/// Loaded trixel tables are kept in a small LRU cache (256 by default): the
/// cross-matching pipeline reloads the same trixels for neighboring queries,
/// and opening an HDF5 dataset dominates the cost of an in-memory row window.
#[derive(Debug)]
pub struct Catalog {
    root: PathBuf,
    name: String,
    base: String,
    cat_dir: PathBuf,
    ncat_in_file: usize,
    index_cache: Mutex<Option<Arc<HtmIndex>>>,
    meta_cache: Mutex<Option<Arc<ColMeta>>>,
    /// Per-worker trixel LRU.  `Arc` so several worker `Catalog`s (and the
    /// HTTP service across requests) can share one process-wide cache.
    trixel_cache: Arc<Mutex<TrixelCache>>,
}

/// LRU cache of loaded trixel tables (shared by worker `Catalog`s).
///
/// The eviction budget is in **bytes** (`approx_bytes` of each cached table),
/// not rows: catalogs differ by >3× in row width (GSPC 105 fat columns vs
/// GAIADR4's 139 B), so a row-count budget would be meaningless across tables.
#[derive(Debug, Default)]
pub struct TrixelCache {
    entries: std::collections::HashMap<usize, TrixelCacheEntry>,
    tick: u64,
    capacity: usize,
    /// Eviction budget (bytes of cached tables).
    byte_budget: usize,
    /// Sum of cached `table.approx_bytes()`.
    bytes: usize,
}

#[derive(Debug)]
struct TrixelCacheEntry {
    table: Arc<Table>,
    ind: Option<Arc<Vec<(usize, f64)>>>,
    used: u64,
}

impl TrixelCache {
    fn get(&mut self, id: usize) -> Option<Arc<Table>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(&id).map(|e| {
            e.used = tick;
            e.table.clone()
        })
    }

    fn insert(&mut self, id: usize, entry: TrixelCacheEntry) {
        if self.capacity == 0 || self.byte_budget == 0 {
            return;
        }
        let tbytes = entry.table.approx_bytes();
        if tbytes > self.byte_budget {
            return; // never cache a trixel larger than the whole budget
        }
        if let Some(old) = self.entries.insert(id, entry) {
            self.bytes -= old.table.approx_bytes();
        }
        self.bytes += tbytes;
        while self.entries.len() > self.capacity || self.bytes > self.byte_budget {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(&k, _)| k);
            match oldest {
                Some(k) => {
                    if let Some(old) = self.entries.remove(&k) {
                        self.bytes -= old.table.approx_bytes();
                    }
                }
                None => break,
            }
        }
    }
}

impl Catalog {
    /// Open the catalog `name` below the catalog root directory
    /// (`catalogs_dir` in the Python API).
    ///
    /// Well-known catalog names are mapped to their on-disk subdirectory
    /// (`'TMASS'` → `2MASS`, `'GAIADR2'` → `GAIA/DR2`, ...); anything else is
    /// used verbatim as the subdirectory, exactly like `script.get_CatDir`.
    pub fn open(root: impl AsRef<Path>, name: &str) -> Catalog {
        Catalog::open_with_base(root, crate::get_cat_dir(name), crate::get_cat_base_name(name))
    }

    /// Open a catalog whose on-disk *directory name* and *file-name prefix*
    /// differ (e.g. the `GAIADR3GSPC/` directory holding `GAIAREF105_*`
    /// files), unlike the well-known catalogs where both coincide.
    ///
    /// `cat_dir` is the subdirectory under `root` (as `get_CatDir` would
    /// return) and `base_name` the file prefix (as `get_CatBaseName`).
    pub fn open_with_base(root: impl AsRef<Path>, cat_dir: &str, base_name: &str) -> Catalog {
        Catalog {
            root: root.as_ref().to_path_buf(),
            name: base_name.to_string(),
            base: base_name.to_string(),
            cat_dir: PathBuf::from(cat_dir),
            ncat_in_file: 100,
            index_cache: Mutex::new(None),
            meta_cache: Mutex::new(None),
            trixel_cache: Arc::new(Mutex::new(TrixelCache {
                entries: std::collections::HashMap::new(),
                tick: 0,
                capacity: 4096,
                // ~300 MB default: matches the historical 600k-row budget on
                // the wide GSPC tables while being meaningful for narrow ones.
                byte_budget: 300_000_000,
                bytes: 0,
            })),
        }
    }

    /// Construct a worker catalog that shares the already-loaded index and
    /// column metadata (`Arc`) with other threads but keeps its own trixel
    /// LRU cache (no lock contention on per-trixel loads).
    pub fn with_shared(
        root: impl AsRef<Path>,
        cat_dir: &str,
        base_name: &str,
        index: Arc<HtmIndex>,
        meta: Arc<ColMeta>,
    ) -> Catalog {
        let cat = Catalog::open_with_base(root, cat_dir, base_name);
        *cat.index_cache.lock().unwrap() = Some(index);
        *cat.meta_cache.lock().unwrap() = Some(meta);
        cat
    }

    /// Like [`Catalog::with_shared`], but the trixel LRU is **shared** with
    /// the caller-provided handle (the HTTP service pins one process-wide
    /// cache per catalog so repeat queries replay from memory, io-free).
    pub fn with_shared_cache(
        root: impl AsRef<Path>,
        cat_dir: &str,
        base_name: &str,
        index: Arc<HtmIndex>,
        meta: Arc<ColMeta>,
        trixel_cache: Arc<Mutex<TrixelCache>>,
    ) -> Catalog {
        let mut cat = Catalog::with_shared(root, cat_dir, base_name, index, meta);
        cat.trixel_cache = trixel_cache;
        cat
    }

    /// The shared trixel-cache handle of this catalog (for pinning one
    /// process-wide cache across request-scoped worker catalogs).
    pub fn trikel_cache_handle(&self) -> Arc<Mutex<TrixelCache>> {
        self.trixel_cache.clone()
    }

    /// Set the trixel-table LRU cache capacity in entries and **bytes**
    /// (`approx_bytes` of cached tables; 0 entries or 0 bytes disables
    /// caching).  The cache never holds more than `capacity` tables or
    /// `byte_budget` bytes in total.
    pub fn set_trixel_cache_capacity(&self, capacity: usize, byte_budget: usize) {
        let mut cache = self.trixel_cache.lock().unwrap();
        cache.capacity = capacity;
        cache.byte_budget = byte_budget;
    }

    /// Drop all cached trixel tables.
    pub fn clear_trixel_cache(&self) {
        self.trixel_cache.lock().unwrap().entries.clear();
    }

    /// Catalog name as passed by the caller.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// On-disk file-name prefix (`get_CatBaseName`).
    pub fn base_name(&self) -> &str {
        &self.base
    }

    /// Directory holding the catalog files.
    pub fn dir(&self) -> PathBuf {
        self.root.join(&self.cat_dir)
    }

    /// Number of trixel datasets per data file (`NcatInFile`).
    pub fn ncat_in_file(&self) -> usize {
        self.ncat_in_file
    }

    /// Path of the HTM index file (`<base>_htm.hdf5`).
    pub fn index_file_path(&self) -> PathBuf {
        self.dir().join(format!("{}_htm.hdf5", self.base))
    }

    /// Path of the column metadata file (`<base>_htmColCell.mat`).
    pub fn colcell_file_path(&self) -> PathBuf {
        self.dir().join(format!("{}_htmColCell.mat", self.base))
    }

    /// Load (and cache) the HTM index of the catalog.
    pub fn index(&self) -> Result<Arc<HtmIndex>> {
        let mut cache = self.index_cache.lock().unwrap();
        if let Some(idx) = cache.as_ref() {
            return Ok(idx.clone());
        }
        let path = self.index_file_path();
        if !path.exists() {
            return Err(Error::FileNotFound(path));
        }
        // Dataset name: `<base>_HTM`; the legacy rule `<first token>_HTM` is
        // accepted as a fallback (see `script.search_htm_ind_legacy`).
        let preferred = format!("{}_HTM", self.base);
        let legacy = format!("{}_HTM", self.base.split('_').next().unwrap_or(&self.base));
        let dataset = if io::has_dataset(&path, &preferred) {
            preferred
        } else if io::has_dataset(&path, &legacy) {
            legacy
        } else {
            let keys = io::dataset_names(&path)?;
            return Err(Error::DatasetNotFound {
                file: path,
                dataset: format!("{preferred} (available datasets: {keys:?})"),
            });
        };
        let raw = io::read_raw_matrix(&path, &dataset)?.ok_or_else(|| Error::DatasetNotFound {
            file: path.clone(),
            dataset: dataset.clone(),
        })?;
        let index = HtmIndex::from_flat(&raw.data, raw.dims[0], raw.dims[1])?;
        let index = Arc::new(index);
        *cache = Some(index.clone());
        Ok(index)
    }

    /// Load (and cache) the column names/units of the catalog.
    pub fn colcell(&self) -> Result<Arc<ColMeta>> {
        let mut cache = self.meta_cache.lock().unwrap();
        if let Some(meta) = cache.as_ref() {
            return Ok(meta.clone());
        }
        let meta = Arc::new(matmeta::load_colcell(&self.colcell_file_path())?);
        *cache = Some(meta.clone());
        Ok(meta)
    }

    /// Number of trixels in the catalog's HTM tree.
    pub fn number_of_trixels(&self) -> Result<usize> {
        Ok(self.index()?.len())
    }

    /// File path and dataset name holding trixel `trixel_id_1based`.
    pub fn trixel_location(&self, trixel_id_1based: usize) -> (PathBuf, String) {
        let (file, dataset) =
            io::trixel_file_and_dataset(&self.base, trixel_id_1based, self.ncat_in_file);
        (self.dir().join(file), dataset)
    }

    /// Load the full content of one trixel (empty table when the dataset does
    /// not exist, mirroring the Python behavior).  Results are cached.
    pub fn load_trixel(&self, trixel_id_1based: usize) -> Result<Arc<Table>> {
        if let Some(table) = self.trixel_cache.lock().unwrap().get(trixel_id_1based) {
            return Ok(table);
        }
        let meta = self.colcell()?;
        let (path, dataset) = self.trixel_location(trixel_id_1based);
        let table = io::read_table_any(
            &path,
            &dataset,
            Some(meta.ncols()),
            meta.names.clone(),
            meta.units.clone(),
        )?
        .unwrap_or_default();
        // Missing datasets yield a truly empty table (0 columns), like the
        // Python `np.empty` fallback; a schema-shaped empty table (with
        // per-column slots) would clash with mixed-dtype appends.
        // # (retired) empty_table_like(meta):
        // let mut t = Table::new();
        // for _ in 0..meta.ncols() {
        //     t.push_column(io::Column::F64(Vec::new()));
        // }
        // t.set_names(meta.names.clone());
        // t.set_units(meta.units.clone());
        // t
        let ind_dataset = format!("{dataset}_Ind");
        let ind = io::read_ind_index(&path, &ind_dataset)?;
        let table = Arc::new(table);
        self.trixel_cache.lock().unwrap().insert(
            trixel_id_1based,
            TrixelCacheEntry {
                table: table.clone(),
                ind: ind.map(Arc::new),
                used: 0,
            },
        );
        Ok(table)
    }

    /// Load a window of rows of one trixel selected through the
    /// `htm_%06d_Ind` declination index, like the Python `load_trix_by_ind`
    /// with a `SearchParValue` range.
    ///
    /// The loaded rows cover the whole `[dec_lo, dec_hi]` window: the row
    /// range runs from the last sampled line below `dec_lo` to the first
    /// sampled line above `dec_hi` (the Python implementation starts at the
    /// sample *closest* to each edge, which can drop rows inside the window).
    /// When a trixel has no `_Ind` dataset, rows are filtered by declination —
    /// the Python code silently returns *nothing* in that case.
    pub fn load_trixel_by_dec(
        &self,
        trixel_id_1based: usize,
        dec_lo: f64,
        dec_hi: f64,
    ) -> Result<Table> {
        let full = self.load_trixel(trixel_id_1based)?;
        let ind = self
            .trixel_cache
            .lock()
            .unwrap()
            .entries
            .get(&trixel_id_1based)
            .and_then(|e| e.ind.clone());

        let Some(ind) = ind else {
            // No index dataset: keep rows in the declination window.
            if full.is_empty() {
                return Ok(Table::new());
            }
            let dec = full.real(1).unwrap_or(&[]);
            let keep: Vec<bool> = dec.iter().map(|&d| d >= dec_lo && d <= dec_hi).collect();
            return Ok(full.filter_rows(&keep));
        };
        if ind.is_empty() {
            return Ok(Table::new());
        }

        // Last sampled line strictly below dec_lo (rows before it are all
        // below the window); 0 when none.
        let mut i_lo = 0usize;
        for (k, &(_, dec)) in ind.iter().enumerate() {
            if dec < dec_lo {
                i_lo = k + 1;
            } else {
                break;
            }
        }
        let start_row = if i_lo == 0 {
            0
        } else {
            ind[i_lo - 1].0.saturating_sub(1)
        };

        // First sampled line strictly above dec_hi (rows after it are all above
        // the window); the tail of the trixel when none.
        let i_hi = ind
            .iter()
            .position(|&(_, dec)| dec > dec_hi)
            .unwrap_or(ind.len() - 1);
        let end_row = if i_hi + 1 == ind.len() {
            // The window reaches beyond the last sample: keep the tail.
            full.nrows().max(ind[i_hi].0)
        } else {
            ind[i_hi].0
        };

        let rows: Vec<usize> = (start_row..end_row.min(full.nrows())).collect();
        Ok(full.take_rows(&rows))
    }

    /// Cone search around `(ra, dec)` (radians) with the radius expressed in
    /// `opts.radius_units`.
    ///
    /// Returns the rows of all sources inside the cone (when `only_cone` is
    /// set) with the catalog column names/units attached to the table.
    pub fn cone_search(
        &self,
        ra: f64,
        dec: f64,
        radius: f64,
        opts: &ConeSearchOptions,
    ) -> Result<Table> {
        let meta = self.colcell()?;
        let radius_rad = opts.radius_units.to_radians(radius);
        let index = self.index()?;

        let mut out = Table::new();
        out.set_names(meta.names.clone());
        out.set_units(meta.units.clone());

        let hits = index.search_cone_with_sources(ra, dec, radius_rad);
        if opts.only_cone {
            // Per-trixel pushdown: decode → exact-cone filter → append only
            // the surviving rows, so the intermediate table and every later
            // copy stay as small as the answer.
            let mut budget = 0usize;
            for &id0 in &hits {
                let node = index.node(id0);
                budget += 0f64.max(node.nsrc) as usize;
            }
            for id0 in hits {
                if !out.columns().is_empty() {
                    out.reserve_rows(budget.saturating_sub(out.nrows()));
                }
                let trixel = self.load_trixel(id0 + 1)?;
                if trixel.is_empty() {
                    continue;
                }
                let col_ra = trixel.real(opts.col_ra).unwrap_or(&[]);
                let col_dec = trixel.real(opts.col_dec).unwrap_or(&[]);
                if col_ra.len() != trixel.nrows() || col_dec.len() != trixel.nrows() {
                    return Err(Error::InvalidArgument(format!(
                        "cone_search columns {}/{} are not numeric catalog columns",
                        opts.col_ra, opts.col_dec
                    )));
                }
                let dist = celestial::sphere_distance_fast_many(ra, dec, col_ra, col_dec);
                let idx: Vec<usize> = (0..trixel.nrows()).filter(|&k| dist[k] < radius_rad).collect();
                out.append_rows(&trixel.take_rows(&idx));
            }
            Ok(out)
        } else {
            // Unconstrained mode: return whole trixels, like the Python
            // `OnlyCone=False`.
            let mut budget = 0usize;
            for &id0 in &hits {
                let node = index.node(id0);
                budget += 0f64.max(node.nsrc) as usize;
            }
            for id0 in hits {
                if !out.columns().is_empty() {
                    out.reserve_rows(budget.saturating_sub(out.nrows()));
                }
                let trixel = self.load_trixel(id0 + 1)?;
                out.append_rows(&trixel);
            }
            Ok(out)
        }
    }
}

/// Native-dtype payload of a cone search result, for zero-conversion
/// consumers (numpy recarray / plain ndarray).
#[derive(Debug, Clone)]
pub enum RawPayload {
    /// Compound (MATLAB struct) datasets: raw record bytes matching
    /// `layout` exactly (fields/offsets/itemsize), one record per row.
    Compound {
        /// numpy-compatible layout of the records.
        layout: io::CompoundLayout,
        /// Raw payload bytes (nrows × itemsize, byte-for-byte from disk).
        data: Vec<u8>,
    },
    /// Plain numeric matrix datasets, re-laid-out **row major** as
    /// `(nrows, ncols)` of f64.
    MatrixF64 {
        /// Row-major bytes, 8 bytes per element.
        data: Vec<u8>,
        /// Number of rows.
        nrows: usize,
        /// Number of columns.
        ncols: usize,
    },
}

/// Result of [`Catalog::cone_search_raw`].
#[derive(Debug, Clone)]
pub struct RawConeResult {
    /// Native-dtype payload.
    pub payload: RawPayload,
    /// Column names (`ColCell`).
    pub names: Vec<String>,
    /// Column units (`ColUnits`).
    pub units: Vec<String>,
    /// Number of sources kept by the (optional) cone filter.
    pub nrows: usize,
}

impl Catalog {
    /// [`cone_search`](Self::cone_search) that skips column decoding and
    /// returns the **native on-disk record bytes** of the surviving rows,
    /// laid out exactly as the product specifies them (compound: raw records;
    /// plain matrix: row-major f64).  RA/Dec columns are still decoded for
    /// the cone filter, but nothing is copied per numeric field.
    pub fn cone_search_raw(
        &self,
        ra: f64,
        dec: f64,
        radius: f64,
        opts: &ConeSearchOptions,
    ) -> Result<RawConeResult> {
        let meta = self.colcell()?;
        let radius_rad = opts.radius_units.to_radians(radius);
        let index = self.index()?;

        let mut data = Vec::new();
        let mut layout: Option<io::CompoundLayout> = None;
        let mut rows: Vec<f64> = Vec::new();
        let mut nrows = 0usize;
        let mut ncols_seen: Option<usize> = None;

        for id0 in index.search_cone_with_sources(ra, dec, radius_rad) {
            let (path, dataset) = self.trixel_location(id0 + 1);
            // Exact cone filter needs the RA/Dec columns; decode once, then
            // copy only the survivors out of the native payload.
            let Some(decoded) = io::read_table_any(
                &path,
                &dataset,
                Some(meta.ncols()),
                meta.names.clone(),
                meta.units.clone(),
            )?
            else {
                // Missing dataset: contributes nothing (matches cone_search).
                continue;
            };
            if decoded.is_empty() {
                continue;
            }
            let col_ra = decoded.real(opts.col_ra).unwrap_or(&[]);
            let col_dec = decoded.real(opts.col_dec).unwrap_or(&[]);
            if col_ra.len() != decoded.nrows() || col_dec.len() != decoded.nrows() {
                return Err(Error::InvalidArgument(format!(
                    "cone_search_raw columns {}/{} are not numeric catalog columns",
                    opts.col_ra, opts.col_dec
                )));
            }
            let dist = celestial::sphere_distance_fast_many(ra, dec, col_ra, col_dec);
            let idx: Vec<usize> = if opts.only_cone {
                (0..decoded.nrows()).filter(|&k| dist[k] < radius_rad).collect()
            } else {
                (0..decoded.nrows()).collect()
            };
            if idx.is_empty() {
                continue;
            }

            match io::read_compound_raw(&path, &dataset)? {
                Some((lay, payload)) => {
                    // First hit fixes the layout; all trixels share it.  Its
                    // `nrows` is the *per-dataset* count, meaningless across
                    // the aggregation — the authoritative row count is in
                    // `RawConeResult.nrows`; zero the field to avoid misuse.
                    let lay_ref = layout.get_or_insert(lay);
                    lay_ref.nrows = 0;
                    let rec = lay_ref.itemsize;
                    for &r in &idx {
                        let lo = r * rec;
                        data.extend_from_slice(&payload[lo..lo + rec]);
                    }
                    nrows += idx.len();
                }
                None => {
                    // Plain matrix: whole-dataset numeric path.
                    let Some(raw) = io::read_raw_matrix(&path, &dataset)? else {
                        continue;
                    };
                    let orient = io::resolve_orientation(raw.dims, Some(meta.ncols()))?;
                    let ncol = match orient {
                        io::Orientation::ColumnsMajor => raw.dims[0],
                        io::Orientation::RowsMajor => raw.dims[1],
                    };
                    match ncols_seen {
                        None => ncols_seen = Some(ncol),
                        Some(n) if n != ncol => {
                            return Err(Error::UnsupportedLayout {
                                file: path,
                                dataset,
                                message: "inconsistent column count across trixels".into(),
                            })
                        }
                        _ => {}
                    }
                    for &r in &idx {
                        for c in 0..ncol {
                            let v = match orient {
                                io::Orientation::ColumnsMajor => raw.element(c, r),
                                io::Orientation::RowsMajor => raw.element(r, c),
                            };
                            rows.push(v);
                        }
                    }
                    nrows += idx.len();
                }
            }
        }

        // Rows were accumulated into a f64 staging vec for the matrix case;
        // compound data is already in `data`.
        let payload = if !data.is_empty() {
            RawPayload::Compound {
                layout: layout
                    .take()
                    .ok_or_else(|| Error::InvalidArgument("internal: compound layout missing".into()))?,
                data,
            }
        } else {
            let ncols = ncols_seen.unwrap_or(0);
            let mut bytes = Vec::with_capacity(rows.len() * 8);
            for v in &rows {
                bytes.extend_from_slice(&v.to_ne_bytes());
            }
            RawPayload::MatrixF64 {
                data: bytes,
                nrows: if ncols == 0 { 0 } else { nrows },
                ncols,
            }
        };
        Ok(RawConeResult {
            payload,
            names: meta.names.clone(),
            units: meta.units.clone(),
            nrows,
        })
    }

    /// Streaming counterpart of [`cone_search`](Self::cone_search): yields
    /// each non-empty post-filter chunk (one table per trixel, catalog
    /// names/units attached) instead of materialising the whole result.  The
    /// chunk sequence is exactly what `cone_search` concatenates.
    pub fn cone_search_iter(
        &self,
        ra: f64,
        dec: f64,
        radius: f64,
        opts: &ConeSearchOptions,
    ) -> Result<ConeChunkIter<'_>> {
        let index = self.index()?;
        let radius_rad = opts.radius_units.to_radians(radius);
        let hits = index.search_cone_with_sources(ra, dec, radius_rad);
        Ok(ConeChunkIter {
            cat: self,
            hits,
            pos: 0,
            opts: opts.clone(),
            radius_rad,
            ra,
            dec,
        })
    }
}

/// Iterator yielding the per-trixel surviving chunks of a cone search.
pub struct ConeChunkIter<'a> {
    cat: &'a Catalog,
    hits: Vec<usize>,
    pos: usize,
    opts: ConeSearchOptions,
    radius_rad: f64,
    ra: f64,
    dec: f64,
}

impl Iterator for ConeChunkIter<'_> {
    type Item = Result<Table>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.hits.len() {
            let id0 = self.hits[self.pos];
            self.pos += 1;
            match self.cat.cone_chunk_for(
                self.ra,
                self.dec,
                self.radius_rad,
                &self.opts,
                id0 + 1,
            ) {
                Ok(chunk) if chunk.nrows() == 0 => continue,
                Ok(chunk) => return Some(Ok(chunk)),
                Err(e) => return Some(Err(e)),
            }
        }
        None
    }
}

impl Catalog {
    /// Shared guts of the cone-chunk paths: load the trixel, compute the
    /// per-row distances and select the surviving row indices.  `None` for a
    /// trixel with no rows (an empty table is a legal, cached result).
    fn cone_chunk_indices(
        &self,
        ra: f64,
        dec: f64,
        radius_rad: f64,
        opts: &ConeSearchOptions,
        trixel_id_1based: usize,
    ) -> Result<Option<(Arc<Table>, Vec<usize>)>> {
        let trixel = self.load_trixel(trixel_id_1based)?;
        if trixel.is_empty() {
            return Ok(None);
        }
        // Profiling: distance + filter only; row extraction is counted
        // inside Table::take_rows itself.
        let t0 = Instant::now();
        let col_ra = trixel.real(opts.col_ra).unwrap_or(&[]);
        let col_dec = trixel.real(opts.col_dec).unwrap_or(&[]);
        if col_ra.len() != trixel.nrows() || col_dec.len() != trixel.nrows() {
            return Err(Error::InvalidArgument(format!(
                "cone_search columns {}/{} are not numeric catalog columns",
                opts.col_ra, opts.col_dec
            )));
        }
        let dist = celestial::sphere_distance_fast_many(ra, dec, col_ra, col_dec);
        let idx: Vec<usize> = if opts.only_cone {
            (0..trixel.nrows()).filter(|&k| dist[k] < radius_rad).collect()
        } else {
            (0..trixel.nrows()).collect()
        };
        let idx: Vec<usize> = if opts.column_filters.is_empty() {
            idx
        } else {
            // All filters must pass on every numeric column; text columns or
            // missing indices make the filter silently unsatisfiable — the
            // caller validates column indices before building the options.
            idx.into_iter()
                .filter(|&k| {
                    opts.column_filters.iter().all(|f| {
                        let pass = trixel
                            .column(f.col)
                            .real_row(k)
                            .map(|v| match f.exact {
                                Some(x) => v == x,
                                None => v > f.lo && v < f.hi,
                            });
                        pass == Some(true)
                    })
                })
                .collect()
        };
        io::CONE_FILTER_NS
            .fetch_add((Instant::now() - t0).as_nanos() as u64, Ordering::Relaxed);
        Ok(Some((trixel, idx)))
    }

    /// One trixel's post-filter slice for a cone query.  Public: the HTTP
    /// service's parallel pipeline drives this from its worker pool.
    pub fn cone_chunk_for(
        &self,
        ra: f64,
        dec: f64,
        radius_rad: f64,
        opts: &ConeSearchOptions,
        trixel_id_1based: usize,
    ) -> Result<Table> {
        match self.cone_chunk_indices(ra, dec, radius_rad, opts, trixel_id_1based)? {
            None => Ok(Table::new()),
            Some((trixel, idx)) => Ok(trixel.take_rows(&idx)),
        }
    }

    /// Call `on_row(&table, row_index)` for each surviving row of the cone
    /// query on one trixel, in chunk order — the same rows as
    /// [`Catalog::cone_chunk_for`] produces, but **without building the
    /// intermediate take_rows table** (serialization reads straight from the
    /// cached trixel).  `Ok(false)` mirrors cone_chunk_for's empty table.
    pub fn with_cone_chunk(
        &self,
        ra: f64,
        dec: f64,
        radius_rad: f64,
        opts: &ConeSearchOptions,
        trixel_id_1based: usize,
        on_row: &mut dyn FnMut(&Table, usize),
    ) -> Result<bool> {
        match self.cone_chunk_indices(ra, dec, radius_rad, opts, trixel_id_1based)? {
            None => Ok(false),
            Some((trixel, idx)) => {
                for &i in &idx {
                    on_row(&trixel, i);
                }
                Ok(true)
            }
        }
    }
}

// # (retired) ...
// naturally.  Kept as a comment for reference: with mixed-precision columns
// an all-`F64` empty table would collide with real mixed-dtype appends
// (`extend_from` panics on dtype mismatch), so missing datasets now return
// `Table::default()` (0 columns), mirroring the Python `np.empty` fallback.
// fn empty_table_like(meta: &ColMeta) -> Table {
//     let mut t = Table::new();
//     for _ in 0..meta.ncols() {
//         t.push_column(io::Column::F64(Vec::new()));
//     }
//     t.set_names(meta.names.clone());
//     t.set_units(meta.units.clone());
//     t
// }
