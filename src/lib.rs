//! `catshtm_server` library: TOML config parsing and the axum router, so
//! tests can drive the routes without binding a port.

mod asu;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

static DECODED_BUDGET: OnceLock<Mutex<Option<usize>>> = OnceLock::new();
fn decoded_budget_cell() -> &'static Mutex<Option<usize>> {
    DECODED_BUDGET.get_or_init(|| Mutex::new(None))
}

use axum::body::Body;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

// ---------------------------------------------------------------------------
// Embedded catshtm core (single-crate distribution; sources synced verbatim
// from the upstream development tree, anchor commit recorded in the repo log).
pub mod catalog;
pub mod celestial;
pub mod error;
pub mod htm;
pub mod io;
pub mod matmeta;
pub mod xmatch;

pub use catalog::{AngleUnit, Catalog, ConeChunkIter, ConeSearchOptions, TrixelCache};
pub use error::Error;
pub use htm::{HtmIndex, HtmTree, Trixel};
pub use io::{Column, Table};
pub use matmeta::ColMeta;
pub use xmatch::{
    match_cats, search_sortedlat, sources_match, xmatch_2cats, MatchEntry, MatchResult,
    SourcesMatch, XmatchOptions, XmatchSummary, XmatchTrixelEvent,
};

/// Return the on-disk subdirectory of a catalog (`script.get_CatDir`).
///
/// Well-known catalog names are mapped to their product directory; anything
/// else is used verbatim.
pub fn get_cat_dir(cat_name: &str) -> &str {
    match cat_name {
        "TMASS" => "2MASS",
        "TMASSxsc" => "2MASSxsc",
        "DECaLS" => "DECaLS/DR5",
        "GAIADR1" => "GAIA/DR1",
        "GAIADR2" => "GAIA/DR2",
        "GAIAEDR3" => "GAIA/DRE3",
        "GALEX" => "GALEX/DR6Plus7",
        "HSCv2" => "HST/HSCv2",
        "IPHAS" => "IPHAS/DR2",
        "NEDz" => "NED/20180502",
        "SDSSDR10" => "SDSS/DR10",
        "SDSSoffset" => "SDSS/DR14offset",
        "SpecSDSS" => "SpecSDSS/DR14",
        "SAGE" => "Spitzer/SAGE",
        "IRACgc" => "Spitzer/IRACgc",
        "UKIDSS" => "UKIDSS/DR10",
        "VISTAviking" => "VISTA/Viking/DR2",
        "VSTatlas" => "VST/ATLAS/DR3",
        "VSTkids" => "VST/KiDS/DR3",
        "ztfSrcLCDR1" => "./ZTF/SrcLCDR1",
        "ztfDR1var" => "./ZTF/ztfDR1var",
        "ATLASREFCAT2" => "ATLASREFCAT2",
        other => other,
    }
}

/// Return the on-disk file-name prefix of a catalog
/// (`script.get_CatBaseName`); currently the identity.
pub fn get_cat_base_name(cat_name: &str) -> &str {
    cat_name
}

/// Names of the index-file dataset and file for a catalog
/// (`script.get_index_filename`).
pub fn get_index_filename(cat_name: &str) -> (String, String) {
    let base = get_cat_base_name(cat_name);
    (format!("{base}_htm.hdf5"), format!("{base}_HTM"))
}

/// TOML configuration root.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub service: ServiceSection,
    /// One entry per served catalog.
    #[serde(default)]
    pub catalog: Vec<CatalogEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServiceSection {
    /// e.g. `"127.0.0.1:8080"`.
    pub listen: String,
    /// Cap on the rows a single query may return; **-1 = no cap** (the
    /// scientific default), N >= 0 = hard row limit.  Only `limit` request
    /// parameters are opt-in; per-row completion is the cut point.
    #[serde(default = "default_negative_one")]
    pub max_results: i64,
    /// Cap on the raw (uncompressed) response size in **SI MB**
    /// (N × 1_000_000 bytes); **-1 = no cap**.  Cuts at a row boundary, so
    /// the actual body may exceed the cap by at most one (complete) row plus
    /// the truncation comment line.  Only values -1 or >= 0 are accepted.
    #[serde(default = "default_negative_one")]
    pub max_response_megabytes: i64,
    /// Cap on the query radius, in degrees (explicit deployment choice).
    #[serde(default = "default_max_radius_deg")]
    pub max_radius_deg: f64,
    /// Concurrent workers for `/catalogue` streaming (None = 4; 0 → 4).
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// File-pool byte budget in **GiB** (memory state of the whole HDF5
    /// data files; the pool keeps most-recently-used files resident).  See
    /// plan PLAN_20261206100000 — defaults to the library's 1.5 GB; set
    /// explicitly (e.g. 512) on big-memory hosts so hot catalogs stay
    /// fully resident.
    #[serde(default)]
    pub cache_pool_gib: Option<f64>,
    /// Trixel-cache (decoded rows) byte budget in **GiB**; defaults to the
    /// library's 300 MB.  This is the layer that makes repeat queries
    /// millisecond-fast; size it to cover the active sky regions.
    #[serde(default)]
    pub cache_decoded_gib: Option<f64>,
}

fn default_negative_one() -> i64 {
    -1
}

fn default_max_radius_deg() -> f64 {
    5.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogEntry {
    /// Short name used in URLs.
    pub name: String,
    /// Catalog root directory (the `catalogs_dir` of the Python API).
    pub root: PathBuf,
    /// On-disk subdirectory; defaults to `name`.
    #[serde(default)]
    pub dir: Option<String>,
    /// On-disk file-name prefix; defaults to `name`.
    #[serde(default)]
    pub base: Option<String>,
    /// Load the index at startup (default: true).
    #[serde(default = "default_true")]
    pub preload_index: bool,
}

fn default_true() -> bool {
    true
}

struct LoadedCatalog {
    dir: String,
    base: String,
    index: Arc<crate::HtmIndex>,
    meta: Arc<ColMeta>,
    /// Process-wide trixel LRU (shared across requests and workers): repeat
    /// queries replay from memory with no dataset read/decode at all.
    trixel_cache: Arc<Mutex<crate::TrixelCache>>,
}

/// Run-time state shared by the routes.
#[derive(Clone)]
pub struct AppState {
    cfg: Arc<ServerConfig>,
    catalogs: Arc<HashMap<String, Arc<LoadedCatalog>>>,
    /// ASU/VizieR specs keyed by the serving catalog name.
    viziers: Arc<HashMap<String, Arc<crate::asu::VizierSpec>>>,
}

/// Parse and validate a TOML config file.
pub fn load_config(path: &Path) -> Result<ServerConfig, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    validate_config(toml::from_str(&text).map_err(|e| format!("parse config: {e}"))?)
}

/// Validate an in-memory config (used directly by tests).
pub fn validate_config(mut cfg: ServerConfig) -> Result<ServerConfig, String> {
    let mut seen = std::collections::HashSet::new();
    if cfg.service.max_results == 0 {
        return Err("max_results must be -1 or positive".into());
    }
    if cfg.service.max_results < -1 {
        return Err(format!(
            "max_results must be -1 or >= 0, got {}",
            cfg.service.max_results
        ));
    }
    if cfg.service.max_response_megabytes == 0 {
        return Err("max_response_megabytes must be -1 or positive".into());
    }
    if cfg.service.max_response_megabytes < -1 {
        return Err(format!(
            "max_response_megabytes must be -1 or >= 0, got {}",
            cfg.service.max_response_megabytes
        ));
    }
    if cfg.service.max_radius_deg <= 0.0 {
        return Err("max_radius_deg must be positive".into());
    }
    if cfg.service.listen.is_empty() {
        return Err("listen must not be empty".into());
    }
    for entry in &mut cfg.catalog {
        if !seen.insert(entry.name.clone()) {
            return Err(format!("duplicate catalog name: {}", entry.name));
        }
        if !entry.root.exists() {
            return Err(format!(
                "catalog {}: root {} missing",
                entry.name,
                entry.root.display()
            ));
        }
    }
    Ok(cfg)
}

/// Load every configured catalog's index/metadata (called at startup).
///
/// `vizier_path` = the fixed companion spec file (`vizier.toml`, next to
/// `server.toml`); `None` is only used by tests.
pub fn build_state(cfg: ServerConfig, vizier_path: Option<&Path>) -> Result<AppState, String> {
    // Cache budgets must be in place before any query touches the pool or
    // the trixel caches (static init happens on first pooled access).
    if let Some(gib) = cfg.service.cache_pool_gib {
        let b = (gib.max(0.0625) * 1024.0 * 1024.0 * 1024.0) as u64;
        let applied = io::set_pool_budget_bytes(b);
        eprintln!(
            "cache: file-pool budget set to {} GiB ({} bytes)",
            b >> 30,
            applied
        );
    }
    if let Some(gib) = cfg.service.cache_decoded_gib {
        let b = (gib.max(0.0625) * 1024.0 * 1024.0 * 1024.0) as usize;
        if b > 0 {
            eprintln!("cache: trikel cache budget set to {} GiB", b >> 30);
            *decoded_budget_cell().lock().unwrap() = Some(b);
        }
    }
    let mut catalogs = HashMap::new();
    for entry in &cfg.catalog {
        let cat = crate::Catalog::open_with_base(&entry.root, dir_of(entry), base_of(entry));
        let index = cat
            .index()
            .map_err(|e| format!("catalog {}: index: {e}", entry.name))?;
        let meta = cat
            .colcell()
            .map_err(|e| format!("catalog {}: colmeta: {e}", entry.name))?;
        // Row budget tuned for the service: the default 1e6 rows x ~105 f64
        // columns would pin ~800 MB; 600k rows caps ~300 MB while still
        // holding the full 5deg GSPC cone (1508 trixels x ~315 rows).
        let decoded_bytes = decoded_budget_cell().lock().unwrap().unwrap_or(300_000_000);
        cat.set_trixel_cache_capacity(4096, decoded_bytes);
        let trixel_cache = cat.trikel_cache_handle();
        let n = index.len();
        catalogs.insert(
            entry.name.clone(),
            Arc::new(LoadedCatalog {
                dir: dir_of(entry).to_string(),
                base: base_of(entry).to_string(),
                index,
                meta,
                trixel_cache,
            }),
        );
        eprintln!("loaded catalog {} ({} trixels)", entry.name, n);
    }
    let mut viziers = HashMap::new();
    if let Some(vpath) = vizier_path {
        let text = std::fs::read_to_string(vpath)
            .map_err(|e| format!("vizier spec {}: read: {e}", vpath.display()))?;
        for spec in toml::from_str::<crate::asu::VizierFile>(&text)
            .map_err(|e| format!("vizier spec {}: parse: {e}", vpath.display()))?
            .vizier_spec
        {
            if !cfg.catalog.iter().any(|c| c.name == spec.catalog) {
                return Err(format!(
                    "vizier spec references unknown catalog `{}`",
                    spec.catalog
                ));
            }
            eprintln!("loaded vizier spec for {}", spec.catalog);
            viziers.insert(spec.catalog.clone(), Arc::new(spec));
        }
    }
    Ok(AppState {
        cfg: Arc::new(cfg),
        catalogs: Arc::new(catalogs),
        viziers: Arc::new(viziers),
    })
}

fn dir_of(e: &CatalogEntry) -> &str {
    e.dir.as_deref().unwrap_or(&e.name)
}

fn base_of(e: &CatalogEntry) -> &str {
    e.base.as_deref().unwrap_or(&e.name)
}

/// Assemble the axum router.
pub fn build_router(state: AppState) -> Router {
    let st = Arc::new(state);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/catalogs", get(catalogs))
        .route("/catalogue/{name}", get(catalogue))
        .route("/xmatch", post(xmatch_handler))
        .route("/viz-bin/asu-tsv", get(crate::asu::asu_tsv))
        .route("/asu-tsv", get(crate::asu::asu_tsv))
        .with_state(st)
}

const CSV_CT: &str = "text/csv; charset=utf-8";

fn err_resp(code: StatusCode, msg: String) -> Response {
    (code, format!("{msg}\n")).into_response()
}

// ------------------------------------------------------------------ healthz

async fn healthz(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(json!({"status": "ok", "catalogs": st.catalogs.len()}))
}

// ------------------------------------------------------------------ catalogs

async fn catalogs(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut list = Vec::new();
    for (name, lc) in st.catalogs.iter() {
        list.push(json!({
            "name": name,
            "trixels": lc.index.len(),
            "ncols": lc.meta.ncols(),
            "dir": lc.dir,
            "base": lc.base,
        }));
    }
    Json(json!({"catalogs": list}))
}

// ------------------------------------------------------------------ catalogue

#[derive(Debug, Deserialize)]
pub struct CatalogueParams {
    /// ICRS (or catalog-epoch) right ascension, **degrees**.
    pub ra: f64,
    /// Declination, degrees.
    pub dec: f64,
    /// Search radius; unit via `units`, default **degrees**.
    pub radius: f64,
    /// arcsec | arcmin | deg | rad.
    pub units: Option<String>,
    pub limit: Option<usize>,
}

/// Effective truncation settings of one streaming query.
///
/// Sources: the explicit request `limit` and the TOML `max_results` (rows).
/// `bytes` never comes from the request; `None` = no cap.
#[derive(Debug, Clone, Copy)]
pub struct EffectiveCap {
    pub rows: Option<usize>,
    pub bytes: Option<u64>,
}

/// Resolve the effective cap from config + an explicit (opt-in) request limit.
pub fn effective_cap(st: &AppState, explicit_limit: Option<usize>) -> EffectiveCap {
    let cfg_rows = if st.cfg.service.max_results >= 0 {
        Some(st.cfg.service.max_results as usize)
    } else {
        None
    };
    let bytes = if st.cfg.service.max_response_megabytes >= 0 {
        Some(st.cfg.service.max_response_megabytes as u64 * 1_000_000)
    } else {
        None
    };
    let rows = match (explicit_limit, cfg_rows) {
        (Some(l), Some(c)) => Some(l.min(c)),
        (Some(l), None) => Some(l),
        (None, c) => c,
    };
    EffectiveCap { rows, bytes }
}

#[allow(clippy::result_large_err)]
async fn catalogue(
    State(st): State<Arc<AppState>>,
    AxPath(name): AxPath<String>,
    Query(p): Query<CatalogueParams>,
) -> Result<Response, Response> {
    let start = std::time::Instant::now();
    let lc = st
        .catalogs
        .get(&name)
        .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, format!("unknown catalog {name}")))?
        .clone();
    if !(p.ra.is_finite() && p.dec.is_finite()) || p.dec < -90.0 || p.dec > 90.0 {
        return Err(err_resp(StatusCode::BAD_REQUEST, "ra/dec out of range".into()));
    }
    if !(p.radius.is_finite() && p.radius >= 0.0) {
        return Err(err_resp(StatusCode::BAD_REQUEST, "radius invalid".into()));
    }
    let u = p.units.as_deref().unwrap_or("deg");
    let units =
        AngleUnit::parse(u).map_err(|e| err_resp(StatusCode::BAD_REQUEST, e.to_string()))?;
    let radius_deg = match units {
        AngleUnit::Deg => p.radius,
        AngleUnit::Arcsec => p.radius / 3600.0,
        AngleUnit::Arcmin => p.radius / 60.0,
        AngleUnit::Rad => p.radius * (180.0 / std::f64::consts::PI),
    };
    if radius_deg > st.cfg.service.max_radius_deg {
        return Err(err_resp(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "radius exceeds max_radius_deg ({})",
                st.cfg.service.max_radius_deg
            ),
        ));
    }
    let cap = effective_cap(&st, p.limit);

    let rad = std::f64::consts::PI / 180.0;
    let (ra, dec) = (p.ra * rad, p.dec * rad);
    // The radius is already in radians for the core when `RadiusUnits=Rad`.
    let radius_rad = radius_deg * rad;
    let opts = ConeSearchOptions {
        radius_units: AngleUnit::Rad,
        ..ConeSearchOptions::default()
    };

    let entry = st
        .cfg
        .catalog
        .iter()
        .find(|e| e.name == name)
        .expect("entry exists")
        .clone();
    let meta_names = lc.meta.names.clone();

    let hits = lc.index.search_cone_with_sources(ra, dec, radius_rad);

    // Parallel streaming pipeline: workers claim trixel chunks through an
    // atomic cursor, load + filter + serialize into per-chunk buffers, and
    // finished chunks land in an ordered map.  After the pool joins the body
    // is assembled in chunk order — the byte stream matches the serial
    // pipeline exactly.
    let chunk_size = 64usize;
    let n_chunks = hits.len().div_ceil(chunk_size);
    let workers =
        st.cfg
            .service
            .concurrency
            .unwrap_or(4)
            .max(1)
            .min(n_chunks.max(1));

    let build = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let truncated = std::sync::atomic::AtomicU8::new(0); // 1 rows, 2 bytes
        let emitted_rows = std::sync::atomic::AtomicUsize::new(0);
        let emitted_bytes = std::sync::atomic::AtomicU64::new(0);
        let chunks: std::sync::Mutex<std::collections::BTreeMap<usize, Vec<u8>>> =
            std::sync::Mutex::new(std::collections::BTreeMap::new());
        let errors: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

        let header = format!(
            "# query ra={ra} dec={dec} radius={} units={} limit={:?} rows_cap={:?} bytes_cap={:?} workers={}\n",
            p.radius,
            units_name(units),
            p.limit,
            cap.rows,
            cap.bytes,
            workers,
        );
        let mut body = header.into_bytes();
        body.extend_from_slice(meta_names.join(",").as_bytes());
        body.push(b'\n');

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for w in 0..workers {
                let cursor = &cursor;
                let stop = &stop;
                let truncated = &truncated;
                let emitted_rows = &emitted_rows;
                let emitted_bytes = &emitted_bytes;
                let chunks = &chunks;
                let index = lc.index.clone();
                let meta = lc.meta.clone();
                let trixel_cache = lc.trixel_cache.clone();
                let root = entry.root.clone();
                let dir = dir_of(&entry).to_string();
                let base = base_of(&entry).to_string();
                let opts = opts.clone();
                let cap_rows = cap.rows;
                let cap_bytes = cap.bytes;
                let hits = hits.clone();
                let worker = w;
                handles.push(scope.spawn(move || -> Result<(), String> {
                    let cat = crate::Catalog::with_shared_cache(
                        &root,
                        &dir,
                        &base,
                        index,
                        meta,
                        trixel_cache,
                    );
                    loop {
                        if stop.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let c = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if c >= n_chunks {
                            break;
                        }
                        let lo = c * chunk_size;
                        let hi = (lo + chunk_size).min(hits.len());
                        let mut buf: Vec<u8> = Vec::with_capacity(96 * 1024);
                        let mut stop_after = false;
                        for tid0 in &hits[lo..hi] {
                            // Direct-serialize path: no intermediate
                            // take_rows table — the on_row callback reads
                            // straight from the cached trixel.  Same rows,
                            // same order, same bytes as
                            // cone_chunk_for + per-row serialization.
                            cat.with_cone_chunk(
                                ra,
                                dec,
                                radius_rad,
                                &opts,
                                tid0 + 1,
                                &mut |trixel, i| {
                                    if stop_after {
                                        return;
                                    }
                                    if cap_rows.is_some_and(|r| {
                                        emitted_rows
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            >= r
                                    }) {
                                        truncated
                                            .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
                                            .ok();
                                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                        stop_after = true;
                                        return;
                                    }
                                    let row_start = buf.len() as u64;
                                    trixel.write_csv_row_into(i, &mut buf);
                                    buf.push(b'\n');
                                    if cap_bytes.is_some_and(|b| {
                                        emitted_bytes
                                            .fetch_add(
                                                (buf.len() as u64) - row_start,
                                                std::sync::atomic::Ordering::Relaxed,
                                            )
                                            >= b
                                    }) {
                                        truncated
                                            .compare_exchange(0, 2, Ordering::Relaxed, Ordering::Relaxed)
                                            .ok();
                                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                        stop_after = true;
                                    }
                                },
                            )
                            .map_err(|e| e.to_string())?;
                            if stop_after {
                                break;
                            }
                        }
                        // Every completed chunk is recorded (even empty), so
                        // the drain loop can tell "empty" from "cut short".
                        chunks
                            .lock()
                            .expect("chunk map")
                            .insert(c, buf);
                        let _ = worker;
                    }
                    Ok(())
                }));
            }
            for h in handles {
                if let Err(e) = h
                    .join()
                    .expect("worker panicked")
                {
                    errors.lock().expect("errors").push(e);
                }
            }
        });

        let err_list = errors.into_inner().expect("errors");
        if !err_list.is_empty() {
            return Err(err_list.join("; "));
        }

        let chunks = chunks.into_inner().expect("chunks");
        // The truncation note prints at the end of the body: caps may trip
        // mid-chunk, so there is no stable insertion point inside the stream.
        match truncated.load(Ordering::Relaxed) {
            0 => {}
            1 => body.extend_from_slice(b"# truncated: max_results\n"),
            _ => body.extend_from_slice(b"# truncated: max_response_megabytes\n"),
        }
        for c in 0..n_chunks {
            if let Some(bytes) = chunks.get(&c) {
                body.extend_from_slice(bytes);
            }
        }

        if std::env::var("CATA_TRACE").as_deref() == Ok("1") {
            let s = crate::io::io_trace_stats();
            let total_ms = start.elapsed().as_millis() as u64;
            let explained = s.locate_ns / 1_000_000
                + s.read_ns / 1_000_000
                + s.decode_ns / 1_000_000
                + s.open_ns / 1_000_000
                + s.serialize_ns / 1_000_000
                + s.search_ns / 1_000_000
                + s.cone_filter_ns / 1_000_000
                + s.take_rows_ns / 1_000_000;
            let unexplained = total_ms.saturating_sub(explained);
            eprintln!(
                "[trace] query total={}ms hits={} chunk_done={} | open={}ms locate={}ms read={}ms decode={}ms serial={}ms search={}ms cone={}ms take={}ms datasets={} unexplained={}ms",
                total_ms,
                hits.len(),
                chunks.len(),
                s.open_ns / 1_000_000,
                s.locate_ns / 1_000_000,
                s.read_ns / 1_000_000,
                s.decode_ns / 1_000_000,
                s.serialize_ns / 1_000_000,
                s.search_ns / 1_000_000,
                s.cone_filter_ns / 1_000_000,
                s.take_rows_ns / 1_000_000,
                s.datasets,
                unexplained,
            );
        }
        Ok(body)
    });

    let body = build
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(([(axum::http::header::CONTENT_TYPE, CSV_CT)], Body::from(body)).into_response())
}

fn units_name(u: AngleUnit) -> &'static str {
    match u {
        AngleUnit::Arcsec => "arcsec",
        AngleUnit::Arcmin => "arcmin",
        AngleUnit::Deg => "deg",
        AngleUnit::Rad => "rad",
    }
}

// ------------------------------------------------------------------ xmatch

#[derive(Debug, Deserialize)]
pub struct XmatchReq {
    /// First catalog name (short name from the config).
    pub a: String,
    /// Second catalog name.
    pub b: String,
    /// Search radius; unit via `units` (default degrees).
    pub radius: f64,
    pub units: Option<String>,
}

#[allow(clippy::result_large_err)]
async fn xmatch_handler(
    State(st): State<Arc<AppState>>,
    Json(req): Json<XmatchReq>,
) -> Result<Response, Response> {
    let entry_a = st
        .catalogs
        .get(&req.a)
        .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, format!("unknown catalog {}", req.a)))?;
    let entry_b = st
        .catalogs
        .get(&req.b)
        .ok_or_else(|| err_resp(StatusCode::NOT_FOUND, format!("unknown catalog {}", req.b)))?;
    let u = req.units.as_deref().unwrap_or("deg");
    let units =
        AngleUnit::parse(u).map_err(|e| err_resp(StatusCode::BAD_REQUEST, e.to_string()))?;
    let radius_deg = match units {
        AngleUnit::Deg => req.radius,
        AngleUnit::Arcsec => req.radius / 3600.0,
        AngleUnit::Arcmin => req.radius / 60.0,
        AngleUnit::Rad => req.radius * (180.0 / std::f64::consts::PI),
    };
    if radius_deg > st.cfg.service.max_radius_deg {
        return Err(err_resp(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "radius exceeds max_radius_deg ({})",
                st.cfg.service.max_radius_deg
            ),
        ));
    }
    // xmatch_2cats takes a single catalogs_dir for both catalogs.
    let root_a = cfg_root(&st, &req.a);
    let root_b = cfg_root(&st, &req.b);
    if root_a != root_b {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            format!(
                "xmatch requires both catalogs under one root ({root_a:?} vs {root_b:?})"
            ),
        ));
    }

    let radius = match units {
        AngleUnit::Deg => req.radius * (std::f64::consts::PI / 180.0),
        AngleUnit::Arcsec => req.radius / (180.0 * 3600.0 / std::f64::consts::PI),
        AngleUnit::Arcmin => req.radius / (180.0 * 60.0 / std::f64::consts::PI),
        AngleUnit::Rad => req.radius,
    };
    let opts = XmatchOptions {
        search_radius: radius,
        radius_units: AngleUnit::Rad,
        ..XmatchOptions::default()
    };
    let meta_a: Arc<ColMeta> = entry_a.meta.clone();
    let meta_b: Arc<ColMeta> = entry_b.meta.clone();
    let cfg_root = root_a.clone();
    // The core resolves catalogs by their *file prefix*, which the config
    // carries in `base` (the short URL name may differ in case).
    let base_a = entry_a.base.clone();
    let base_b = entry_b.base.clone();
    let a = req.a.clone();
    let b = req.b.clone();
    let cap = effective_cap(&st, None);
    // Bytes counted from the response start: both header lines join it.
    let mut sent_bytes = 0usize;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(8);
    tokio::task::spawn_blocking(move || {
        let header = format!(
            "# xmatch a={a} b={b} radius={radius} units={}\n",
            units_name(units)
        );
        sent_bytes += header.len();
        if tx.blocking_send(Ok(header.into_bytes())).is_err() {
            return;
        }
        let mut row_header = xmatch::header_line(&a, &meta_a) + "," + &xmatch::header_line(&b, &meta_b);
        row_header.insert_str(0, "# ");
        row_header.push('\n');
        sent_bytes += row_header.len();
        if tx.blocking_send(Ok(row_header.into_bytes())).is_err() {
            return;
        }
        let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut total = 0usize;
        let mut truncated: Option<&'static str> = None;
        let mut cb = |ev: &xmatch::XmatchTrixelEvent| {
            if truncated.is_some() {
                return; // already cut; keep the callback a no-op
            }
            for (r, m) in ev.nearest.iter().enumerate() {
                if let Some(row) = m {
                    // Complete the row first (row-aligned cut).
                    ev.cat1.write_csv_row_into(r, &mut buf);
                    buf.push(b',');
                    ev.cat2_sorted.write_csv_row_into(*row, &mut buf);
                    buf.push(b'\n');
                    total += 1;
                    if cap.rows.is_some_and(|c| total >= c) {
                        truncated = Some("max_results");
                    } else if cap
                        .bytes
                        .is_some_and(|lb| (sent_bytes + buf.len()) as u64 >= lb)
                    {
                        truncated = Some("max_response_megabytes");
                    }
                    if let Some(cause) = truncated {
                        buf.extend_from_slice(format!("# truncated: {cause}\n").as_bytes());
                        let _ = tx.blocking_send(Ok(std::mem::take(&mut buf)));
                        return;
                    }
                    if buf.len() >= 256 * 1024 {
                        // The callback cannot fail; drop the buffer into the
                        // channel and keep a new one on the next event.
                        let chunk_len = buf.len();
                        if tx.blocking_send(Ok(std::mem::take(&mut buf))).is_err() {
                            return;
                        }
                        sent_bytes += chunk_len;
                    }
                }
            }
        };
        // NOTE: callback + parallel are mutually exclusive; the streaming
        // path uses the sequential pipeline (parallel = 1).
        let opts = XmatchOptions {
            parallel: 1,
            ..opts
        };
        if let Err(e) = xmatch::xmatch_2cats(cfg_root, &base_a, &base_b, &opts, Some(&mut cb)) {
            let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
            return;
        }
        if !buf.is_empty() {
            let _ = tx.blocking_send(Ok(buf));
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    Ok(([(axum::http::header::CONTENT_TYPE, CSV_CT)], Body::from_stream(stream)).into_response())
}

fn cfg_root(st: &Arc<AppState>, name: &str) -> PathBuf {
    st.cfg
        .catalog
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.root.clone())
        .expect("entry exists")
}
