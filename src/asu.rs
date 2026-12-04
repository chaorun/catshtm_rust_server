//! VizieR ASU-TSV compatibility endpoint (`/viz-bin/asu-tsv`).
//!
//! Serves local catsHTM catalogs through the ASU wire protocol that SCAMP and
//! other CDS clients speak, with the per-catalog column mapping, output
//! formats, and header template driven by a YAML spec (one file per catalog).
//! The interface mirrors the reference PHP endpoint; its formatting quirks
//! are reproduced verbatim (e.g. `e_Gmag` pads to 6 but blanks to 7).
//!
//! Column names resolve through the spec (`vizier` name or the catalog's own
//! name); output columns missing from a given catalog render as blank
//! columns (stable layout for the client), while filter/sort columns that
//! are missing yield a `#ERROR` line (a silently weaker selection would
//! corrupt science results).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::catalog::{ColumnRange, ConeSearchOptions};
use crate::io::Table;

/// One column of an ASU output spec.
#[derive(Debug, Clone, Deserialize)]
pub struct AsuColumn {
    /// Name exposed on the wire (VizieR style, e.g. `Gmag`).
    pub vizier: String,
    /// Local column name in the underlying catsHTM table.
    pub local: String,
    /// Cell formatting rule.
    #[serde(default)]
    pub format: AsuFormat,
    /// Skip this column in every output (used where the downstream parser
    /// has a known column-count bug: SCAMP's GAIA-DR3 branch does not
    /// advance its column cursor for Epoch, so the value must not be sent).
    #[serde(default)]
    pub omit: bool,
    /// Constant value rendered for every row when the local column is
    /// absent (`Dup = 0`, `Epoch = 2016.0` on tables that lack these
    /// quantities).  Present columns always render their real value.
    #[serde(default)]
    pub constant: Option<f64>,
}

/// Cell formatting rule (`type` = `number`|`dup`|`text`); everything else is
/// a verbatim port of the reference PHP formatting (including quirks such as
/// `blank_width` differing from `width` for the `e_*mag` columns).
#[derive(Debug, Clone, Deserialize)]
pub struct AsuFormat {
    /// `number` (default), `dup` (0/1 flag), or `text`.
    #[serde(default)]
    pub r#type: String,
    /// Digits after the decimal point.
    #[serde(default)]
    pub precision: Option<usize>,
    /// Total width used for zero-padding / space padding.
    #[serde(default)]
    pub width: Option<usize>,
    /// `%0<w>.<p>f` zero padding (reference: RA_ICRS `%015.11f`).
    #[serde(default)]
    pub zero_pad: bool,
    /// Prefix `+` for non-negative values (reference: DE_ICRS).
    #[serde(default)]
    pub plus_nonneg: bool,
    /// Prefix a space when the value is < 10 (reference: e_RA_ICRS `%06.4f`).
    #[serde(default)]
    pub lead_space_lt10: bool,
    /// `str_pad(..., width, ' ', STR_PAD_LEFT)` (reference: pmRA width 9).
    #[serde(default)]
    pub left_pad: bool,
    /// Values below this cut render blank (reference: pmRA `<-90`).
    #[serde(default)]
    pub sentinel_lt: Option<f64>,
    /// Blank-cell width (may differ from `width`; PHP quirks preserved).
    #[serde(default)]
    pub blank_width: Option<usize>,
    /// Width shown on the `-;----` type row when different from `width`.
    #[serde(default)]
    pub type_row_width: Option<usize>,
    /// Multiplicative scaling applied before formatting (e.g. 180/pi to
    /// convert a radian column into degrees for VizieR output).
    #[serde(default)]
    pub scale: Option<f64>,
}

impl Default for AsuFormat {
    fn default() -> Self {
        Self {
            r#type: "number".into(),
            precision: None,
            width: None,
            zero_pad: false,
            plus_nonneg: false,
            lead_space_lt10: false,
            left_pad: false,
            sentinel_lt: None,
            blank_width: None,
            type_row_width: None,
            scale: None,
        }
    }
}

/// Per-catalog ASU spec (see `vizier.toml` next to `server.toml`).
#[derive(Debug, Clone, Deserialize)]
pub struct VizierSpec {
    /// Catalog name from the server's `[[catalog]]` list.
    pub catalog: String,
    // Header template (empty fields are skipped; verbatim PHP structure).
    #[serde(default)]
    pub coosys_j2000: String,
    #[serde(default)]
    pub coosys_icrs: String,
    #[serde(default)]
    pub resource: String,
    /// `#Name:` of the catalog (e.g. `I/345`).
    #[serde(default)]
    pub cat_name: String,
    /// `#Title:` of the catalog.
    #[serde(default)]
    pub cat_title: String,
    /// `#Table ` name.
    #[serde(default)]
    pub table: String,
    /// `#Name:` of the table section.
    #[serde(default)]
    pub table_name: String,
    /// `#Title:` of the table section.
    #[serde(default)]
    pub table_title: String,
    #[serde(default)]
    pub ivoid: String,
    #[serde(default)]
    pub publisher: String,
    #[serde(default)]
    pub creator: String,
    /// Rendered as `#INFO related_resource=bibcode:...`.
    #[serde(default)]
    pub bibcode: String,
    #[serde(default)]
    pub landing_page: String,
    /// Rendered as `#INFO publication_id=doi:...`.
    #[serde(default)]
    pub doi: String,
    #[serde(default)]
    pub publication_date: String,
    #[serde(default)]
    pub curation_level: String,
    #[serde(default)]
    pub rights: String,
    #[serde(default)]
    pub contact: String,
    /// Version echoed in the header (reference: `7.32.5`).
    #[serde(default)]
    pub version: String,
    /// Local columns holding the sphere coordinates (default 0/1, radians).
    #[serde(default)]
    pub col_ra: usize,
    #[serde(default)]
    pub col_dec: usize,
    /// Output column definitions; the order is the default `-out` order.
    #[serde(default)]
    pub columns: Vec<AsuColumn>,
    /// Format for locally-named columns selected by `-out` that have no
    /// dedicated spec entry.
    #[serde(default = "default_float_fmt")]
    pub default_format: AsuFormat,
}

fn default_float_fmt() -> AsuFormat {
    AsuFormat::default()
}

/// File wrapper for `vizier.toml` (one `[[vizier_spec]]` per catalog).
#[derive(Debug, Clone, Deserialize)]
pub struct VizierFile {
    pub vizier_spec: Vec<VizierSpec>,
}

/// One resolved output column.
struct OutColumn {
    /// Index into the underlying table (after column trimming).
    idx: usize,
    /// Name printed in the header/type row (VizieR name if known).
    head: String,
    fmt: AsuFormat,
    /// Spec constant used when the local column is absent at runtime.
    constant: Option<f64>,
}

#[allow(clippy::result_large_err)]
fn asu_err(msg: impl std::fmt::Display) -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("#ERROR {msg}\n"),
    )
        .into_response()
}

#[allow(clippy::result_large_err)]
fn asu_err_missing_column(name: &str) -> Response {
    asu_err(format!(
        "kind=MISSING_COLUMN column `{name}` is not present in this catalog"
    ))
}

/// Blank cell per the format rule (PHP uses fixed-space placeholders whose
/// width sometimes differs from the data width — preserved via blank_width).
fn blank(f: &AsuFormat) -> String {
    let w = f
        .blank_width
        .or(f.width)
        .unwrap_or(0);
    " ".repeat(w)
}

/// Render one cell (PHP formatting quirks preserved through the parameters).
/// Column values win; a missing local column falls back to the spec
/// constant (`vizier.toml`), otherwise the blank placeholder.
fn render_cell_opt(
    col: Option<&crate::io::Column>,
    row: usize,
    f: &AsuFormat,
    constant: Option<f64>,
) -> String {
    match f.r#type.as_str() {
        "dup" => {
            let v = col
                .and_then(|c| c.real_row(row))
                .or(constant)
                .unwrap_or(0.0);
            if v == 0.0 || v.is_nan() {
                "0".into()
            } else {
                "1".into()
            }
        }
        "text" => match col {
            Some(c) => c.text_row(row).unwrap_or("").to_string(),
            None => String::new(),
        },
        _ => {
            let mut v = match col {
                Some(c) => c.real_row(row),
                None => constant,
            };
            if let Some(k) = f.scale {
                v = v.map(|x| x * k);
            }
            let v = match v {
                Some(v) => v,
                None => return blank(f), // text column / unspecified constant
            };
            if v.is_nan()
                || f.sentinel_lt
                    .is_some_and(|s| v < s)
            {
                return blank(f);
            }
            let mut s = match (f.zero_pad, f.width, f.precision) {
                (true, Some(w), Some(p)) => {
                    format!("{:0w$.p$}", v, w = w, p = p)
                }
                (_, _, Some(p)) => format!("{v:.p$}", p = p),
                (_, _, None) => format!("{v}"),
            };
            if f.plus_nonneg && v >= 0.0 {
                s.insert(0, '+');
            }
            if f.lead_space_lt10 && v < 10.0 {
                s.insert(0, ' ');
            }
            if f.left_pad {
                if let Some(w) = f.width {
                    if s.len() < w {
                        s = format!("{s:>w$}", w = w);
                    }
                }
            }
            s
        }
    }
}

fn render_cell(col: &crate::io::Column, row: usize, f: &AsuFormat) -> String {
    render_cell_opt(Some(col), row, f, None)
}

/// Type-row width: one `-` per column position (`-;----;---`).
fn type_row_width(f: &AsuFormat, default: usize) -> usize {
    f.type_row_width.or(f.width).or(f.blank_width).unwrap_or(default)
}

/// UTC wall clock as `YYYY-MM-DD HH:MM:SS` (the PHP `date()` echo, in UTC).
fn utc_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second]"
        ))
        .unwrap_or_else(|_| "0000-00-00 00:00:00".into())
}

/// Resolution of a wire name: matched local column, spec-declared but
/// missing from this catalog's local columns (constant/blank filler for
/// output), or unknown.
enum Resolution {
    Col(usize, AsuFormat),
    SpecButMissing(AsuFormat, Option<f64>),
    Unknown,
}

/// Resolve a wire name (spec `vizier` name or local table name).
fn resolve_name(
    spec: &VizierSpec,
    names: &[String],
    name: &str,
) -> Resolution {
    // VizieR name first (case-sensitive, like the reference).
    if let Some(c) = spec.columns.iter().find(|c| c.vizier == name) {
        return match names.iter().position(|n| n == &c.local) {
            Some(i) => Resolution::Col(i, c.format.clone()),
            // Declared in the spec but absent from this catalog (e.g. a
            // catalog release lacking this quantity): constant/blank filler.
            None => Resolution::SpecButMissing(c.format.clone(), c.constant),
        };
    }
    // Spec's local name as a wire name too (e.g. `mag_g` when the spec maps
    // Gmag->mag_g): handy for scripts that think in local column names.
    if let Some(c) = spec.columns.iter().find(|c| c.local == name) {
        return match names.iter().position(|n| n == &c.local) {
            Some(i) => Resolution::Col(i, c.format.clone()),
            None => Resolution::SpecButMissing(c.format.clone(), c.constant),
        };
    }
    match names.iter().position(|n| n == name) {
        Some(i) => Resolution::Col(i, spec.default_format.clone()),
        None => Resolution::Unknown,
    }
}

/// The ASU-TSV endpoint.
#[allow(clippy::result_large_err)]
pub async fn asu_tsv(
    State(st): State<Arc<crate::AppState>>,
    uri: Uri,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let date = utc_now();
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost")
        .to_string();
    let request_url = format!(
        "http://{host}{}{}",
        uri.path(),
        raw.as_deref().map(|q| format!("?{q}")).unwrap_or_default()
    );

    // 1) Source → spec + catalog state.  The SCAMP clients send the VizieR
    //    table name (-source=I/355/gaiadr3), so specs are also keyed by
    //    their `table_name` field.
    let source = params
        .get("-source")
        .cloned()
        .unwrap_or_else(|| match st.viziers.len() {
            1 => st.viziers.keys().next().cloned().unwrap_or_default(),
            _ => String::new(),
        });
    let catalog_key = if st.viziers.contains_key(&source) {
        source.clone()
    } else {
        match st
            .viziers
            .iter()
            .find(|(_, s)| !s.table_name.is_empty() && s.table_name == source)
            .map(|(k, s)| (k.clone(), s.clone()))
        {
            Some((k, _)) => k,
            None => {
                return asu_err(format!(
                    "kind=UNKNOWN_SOURCE source `{source}` has no ASU mapping configured"
                ));
            }
        }
    };
    let spec = st.viziers.get(&catalog_key).expect("catalog key");
    let Some(lc) = st.catalogs.get(&catalog_key) else {
        return asu_err(format!("kind=UNKNOWN_SOURCE catalog `{catalog_key}` is not loaded"));
    };
    let names = &lc.meta.names;

    // 2) Cone parameters.
    let Some(radec) = params.get("-c") else {
        return asu_err("kind=PARAMETER_MISSING -c=<ra>,<dec> is required");
    };
    let mut it = radec.splitn(2, ',');
    let (Some(ra_s), Some(dec_s)) = (it.next(), it.next()) else {
        return asu_err(format!("kind=PARAMETER_INVALID -c `{radec}` must be `ra,dec` in degrees"));
    };
    let (Ok(ra), Ok(dec)) = (ra_s.trim().parse::<f64>(), dec_s.trim().parse::<f64>()) else {
        return asu_err(format!("kind=PARAMETER_INVALID -c `{radec}` is not numeric"));
    };
    let Some(rd_s) = params.get("-c.rd") else {
        return asu_err("kind=PARAMETER_MISSING -c.rd=<radius-deg> is required");
    };
    let Ok(radius_deg) = rd_s.trim().parse::<f64>() else {
        return asu_err(format!("kind=PARAMETER_INVALID -c.rd `{rd_s}` is not numeric"));
    };
    if !(ra.is_finite() && dec.is_finite())
        || !(-90.0..=90.0).contains(&dec)
        || !(radius_deg.is_finite() && radius_deg >= 0.0)
    {
        return asu_err("kind=PARAMETER_INVALID ra/dec/radius out of range");
    }
    if radius_deg > st.cfg.service.max_radius_deg {
        return asu_err(format!(
            "kind=RADIUS_EXCEEDED radius {radius_deg} exceeds max_radius_deg ({})",
            st.cfg.service.max_radius_deg
        ));
    }

    // 3) Column filters from any `name=lo..hi` / `name=value` parameters.
    let known = [
        "-mime",
        "-source",
        "-c",
        "-c.rd",
        "-out",
        "-out.max",
        "-out.meta",
        "-sort",
    ];
    let mut filters: Vec<ColumnRange> = Vec::new();
    for (name, val) in &params {
        if known.contains(&name.as_str()) {
            continue;
        }
        let col = match resolve_name(spec, names, name) {
            Resolution::Col(c, _) => c,
            Resolution::SpecButMissing(_, _) | Resolution::Unknown => {
                return asu_err_missing_column(name);
            }
        };
        let cr = match val.split_once("..") {
            Some((a, b)) => {
                let (Ok(lo), Ok(hi)) = (
                    if a.is_empty() {
                        Ok(f64::NEG_INFINITY)
                    } else {
                        a.trim().parse::<f64>()
                    },
                    if b.is_empty() {
                        Ok(f64::INFINITY)
                    } else {
                        b.trim().parse::<f64>()
                    },
                ) else {
                    return asu_err(format!(
                        "kind=PARAMETER_INVALID filter `{name}={val}` is not numeric"
                    ));
                };
                ColumnRange::range(col, lo, hi)
            }
            None => match val.trim().parse::<f64>() {
                Ok(v) => ColumnRange::exact(col, v),
                Err(_) => {
                    return asu_err(format!(
                        "kind=PARAMETER_INVALID filter `{name}={val}` is not numeric"
                    ));
                }
            },
        };
        filters.push(cr);
    }

    // 4) Sort column (explicit only — order is otherwise the pipeline's).
    let sort_col: Option<usize> = match params.get("-sort") {
        None => None,
        Some(name) => match resolve_name(spec, names, name) {
            Resolution::Col(c, _) => Some(c),
            Resolution::SpecButMissing(_, _) | Resolution::Unknown => {
                return asu_err_missing_column(name);
            }
        },
    };

    // 5) Output row cap: request `-out.max` folded with the deployment cap.
    let mut cap: Option<usize> = None;
    if let Some(s) = params.get("-out.max") {
        match s.trim().parse::<usize>() {
            Ok(n) => cap = Some(n),
            Err(_) => return asu_err(format!("kind=PARAMETER_INVALID -out.max `{s}`")),
        }
    }
    if st.cfg.service.max_results >= 0 {
        cap = Some(cap.unwrap_or(usize::MAX).min(st.cfg.service.max_results as usize));
    }

    // 6) Output columns: default = spec order; `-out=` selects (VizieR or
    //    local names).  Missing-at-runtime columns stay declared only when
    //    the spec references an unknown local name -> error.
    let mut out_cols: Vec<OutColumn> = Vec::new();
    let out_req: Vec<String> = match params.get("-out") {
        Some(s) => s
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        None => spec
            .columns
            .iter()
            .filter(|c| !c.omit)
            .map(|c| c.vizier.clone())
            .collect(),
    };
    for name in &out_req {
        // Downstream parser bug workaround: omit-flagged spec columns (SCAMP
        // GAIA-DR3 / Epoch cursor bug) are dropped wherever requested.
        if spec
            .columns
            .iter()
            .any(|c| (c.vizier == *name || c.local == *name) && c.omit)
        {
            continue;
        }
        let (idx, fmt, constant) = match resolve_name(spec, names, name) {
            // Local column missing for this release: constant/blank filler
            // column (the constant value comes from vizier.toml).
            Resolution::SpecButMissing(fmt, cst) => (usize::MAX, fmt, cst),
            Resolution::Col(idx, fmt) => (idx, fmt, None),
            Resolution::Unknown => return asu_err_missing_column(name),
        };
        // The header name is the wire name requested (VizieR when aliased).
        let head = spec
            .columns
            .iter()
            .find(|c| c.vizier == *name || c.local == *name)
            .map(|c| c.vizier.clone())
            .unwrap_or_else(|| name.clone());
        out_cols.push(OutColumn {
            idx,
            head,
            fmt,
            constant,
        });
    }

    // 7) Collect (shared trikel cache; sequential — the client caps results).
    let entry = st
        .cfg
        .catalog
        .iter()
        .find(|e| e.name == catalog_key)
        .expect("catalog entry exists for a keyed vizier spec")
        .clone();
    let cat = crate::Catalog::with_shared(
        &entry.root,
        crate::dir_of(&entry),
        crate::base_of(&entry),
        lc.index.clone(),
        lc.meta.clone(),
    );
    let opts = ConeSearchOptions {
        col_ra: spec.col_ra,
        col_dec: spec.col_dec,
        only_cone: true,
        radius_units: crate::AngleUnit::Arcsec, // unused here: radius_rad passed directly
        ncat_in_file: 100,
        column_filters: filters,
    };
    let rad = std::f64::consts::PI / 180.0;
    let idx = match cat.index() {
        Ok(i) => i,
        Err(e) => return asu_err(format!("kind=INTERNAL index: {e}")),
    };
    let hits = idx.search_cone_with_sources(ra * rad, dec * rad, radius_deg * rad);
    let mut all = Table::new();
    for id0 in hits {
        let chunk = match cat.cone_chunk_for(
            ra * rad,
            dec * rad,
            radius_deg * rad,
            &opts,
            id0 + 1,
        ) {
            Ok(t) => t,
            Err(e) => return asu_err(format!("kind=INTERNAL {e}")),
        };
        all.append_rows(&chunk);
    }

    // 8) Sort + truncate.
    let sorted = match sort_col {
        Some(c) => all.sort_rows_by(c).0,
        None => all,
    };
    let mut sorted = sorted;
    if let Some(n) = cap {
        sorted.truncate_rows(n);
    }

    // 9) Column trimming: runtime-missing output columns render their spec
    //    constant (vizier.toml), or blank when unspecified (stable layout).
    let mut trimmed_cols: Vec<(String, AsuFormat, Option<crate::io::Column>, Option<f64>)> =
        Vec::with_capacity(out_cols.len());
    for o in &out_cols {
        if o.idx < sorted.ncols() {
            trimmed_cols.push((
                o.head.clone(),
                o.fmt.clone(),
                Some(sorted.column(o.idx).clone()),
                None,
            ));
        } else {
            trimmed_cols.push((o.head.clone(), o.fmt.clone(), None, o.constant));
        }
    }

    // 10) Render: header, type row, data rows.
    let mut out = String::new();
    out.push_str("#  \n");
    out.push_str("#    VizieR Astronomical Server vizier.unistra.fr\n");
    out.push_str(&format!("#    Date: {date} [V7.32.5]\n"));
    out.push_str("#    In case of problem, please report to:\tcds-question@unistra.fr \n");
    out.push_str("# \n");
    out.push_str("# \n");
    if !spec.coosys_j2000.is_empty() {
        out.push_str(&format!("#Coosys\t{}\n", spec.coosys_j2000));
    }
    out.push_str("#INFO\tprotocol=ASU\n");
    out.push_str(&format!("#INFO\trequest_date={date} \n"));
    out.push_str(&format!("#INFO\trequest={request_url} \n"));
    if !spec.contact.is_empty() {
        out.push_str(&format!("#INFO\tcontact={} \n", spec.contact));
    }
    out.push_str(&format!("#INFO\tversion={} \n", spec.version));
    out.push_str(&format!(
        "#INFO\t-out.max={} \n",
        params.get("-out.max").map(String::as_str).unwrap_or("")
    ));
    out.push_str(&format!(
        "#INFO\t-c={} ,rd={} \n",
        params.get("-c").map(String::as_str).unwrap_or(""),
        params.get("-c.rd").map(String::as_str).unwrap_or("")
    ));
    out.push_str(&format!(
        "#Constraint\t-out={} \n",
        params.get("-out").map(String::as_str).unwrap_or("")
    ));
    if !spec.resource.is_empty() {
        out.push_str(&format!("#RESOURCE={} \n", spec.resource));
    }
    if !spec.cat_name.is_empty() {
        out.push_str(&format!("#Name: {} \n", spec.cat_name));
    }
    if !spec.cat_title.is_empty() {
        out.push_str(&format!("#Title: {} \n", spec.cat_title));
    }
    for (k, v) in [
        ("ivoid", &spec.ivoid),
        ("publisher", &spec.publisher),
        ("creator", &spec.creator),
        ("related_resource", &spec.bibcode),
        ("landing_page", &spec.landing_page),
        ("publication_id", &spec.doi),
        ("publication_date", &spec.publication_date),
        ("curation_level", &spec.curation_level),
        ("rights", &spec.rights),
    ] {
        match (k, v.is_empty()) {
            ("related_resource", false) => {
                out.push_str(&format!("#INFO\t{k}=bibcode:{v} \n"));
            }
            ("publication_id", false) => {
                out.push_str(&format!("#INFO\t{k}=doi:{v} \n"));
            }
            (_, false) => {
                out.push_str(&format!("#INFO\t{k}={v} \n"));
            }
            _ => {}
        }
    }
    if !spec.coosys_icrs.is_empty() {
        out.push_str(&format!("#Coosys\t{}\n", spec.coosys_icrs));
    }
    if !spec.table.is_empty() {
        out.push_str(&format!("#Table\t{}:\n", spec.table));
    }
    if !spec.table_name.is_empty() {
        out.push_str(&format!("#Name: {}\n", spec.table_name));
    }
    if !spec.table_title.is_empty() {
        out.push_str(&format!("#Title: {} \n", spec.table_title));
    }
    // Type row.
    let mut type_row = String::from("-");
    for (_head, fmt, _col, _constant) in &trimmed_cols {
        let w = type_row_width(fmt, 12);
        type_row.push_str(&format!(";{}", "-".repeat(w)));
    }
    out.push_str(&type_row);
    out.push('\n');
    // Data rows (constant/blank fillers for runtime-missing columns).
    for r in 0..sorted.nrows() {
        let mut first = true;
        for (head, fmt, col, constant) in &trimmed_cols {
            let _ = head;
            let cell = match col {
                Some(c) if r < c.len() => render_cell_opt(Some(c), r, fmt, *constant),
                _ => render_cell_opt(None, r, fmt, *constant),
            };
            if !first {
                out.push(';');
            }
            first = false;
            out.push_str(&cell);
        }
        out.push('\n');
    }

    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        out,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sample data row embedded in the reference PHP (comment block):
    /// `0;092.20968788919;+24.03464069539; 0.0901; 0.0839;2015.5;    1.499;
    ///  -1.937; 0.173; 0.140;16.9091;0.0013;17.3428;0.0246;16.2143;0.0089`
    /// reproduced through the identical formatting parameters.
    #[test]
    fn asu_row_matches_php_quirks() {
        // Column order mirrors the PHP SQL: dup, ra, dec, ra_err, dec_err,
        // epoch, pmra, pmdec, pmra_err, pmdec_err, g, e_g, bp, e_bp, rp, e_rp.
        let col = |v: f64| crate::io::Column::F64(vec![v]);
        let cols = [
            col(0.0),
            col(92.209_687_889_19),
            col(24.03464069539),
            col(0.0901),
            col(0.0839),
            col(2015.5),
            col(1.499),
            col(-1.937),
            col(0.173),
            col(0.140),
            col(16.9091),
            col(0.0013),
            col(17.3428),
            col(0.0246),
            col(16.2143),
            col(0.0089),
        ];
        let f = |precision: Option<usize>,
                 width: Option<usize>,
                 zero_pad: bool,
                 plus: bool,
                 lead: bool,
                 left_pad: bool,
                 sentinel_lt: Option<f64>,
                 blank_width: Option<usize>| AsuFormat {
            r#type: "number".into(),
            precision,
            width,
            zero_pad,
            plus_nonneg: plus,
            lead_space_lt10: lead,
            left_pad,
            sentinel_lt,
            blank_width,
            type_row_width: None,
            scale: None,
        };
        let fmts = [
            AsuFormat { r#type: "dup".into(), ..AsuFormat::default() },
            f(Some(11), Some(15), true, false, false, false, None, None),
            f(Some(11), Some(14), true, true, false, false, None, None),
            f(Some(4), Some(6), true, false, true, false, None, Some(7)),
            f(Some(4), Some(6), true, false, true, false, None, Some(7)),
            f(Some(1), None, false, false, false, false, None, Some(6)),
            f(Some(3), Some(9), false, false, false, true, Some(-90.0), Some(9)),
            f(Some(3), Some(9), false, false, false, true, Some(-90.0), Some(9)),
            f(Some(3), Some(6), false, false, false, true, Some(-90.0), Some(6)),
            f(Some(3), Some(6), false, false, false, true, Some(-90.0), Some(6)),
            f(Some(4), Some(7), false, false, false, true, Some(-90.0), Some(7)),
            f(Some(4), Some(6), false, false, false, true, Some(-90.0), Some(7)),
            f(Some(4), Some(7), false, false, false, true, Some(-90.0), Some(7)),
            f(Some(4), Some(6), false, false, false, true, Some(-90.0), Some(7)),
            f(Some(4), Some(7), false, false, false, true, Some(-90.0), Some(7)),
            f(Some(4), Some(6), false, false, false, true, Some(-90.0), Some(7)),
        ];
        let row: Vec<String> = cols
            .iter()
            .zip(fmts.iter())
            .map(|(c, f)| render_cell(c, 0, f))
            .collect();
        let got = row.join(";");
        let want = "0;092.20968788919;+24.03464069539; 0.0901; 0.0839;2015.5;    1.499;   -1.937; 0.173; 0.140;16.9091;0.0013;17.3428;0.0246;16.2143;0.0089";
        assert_eq!(got, want);
    }

    /// The shipped `vizier.toml` must parse (guards config regressions: a
    /// stray `:` instead of `=` would otherwise only explode at startup).
    #[test]
    fn vizier_toml_parses() {
        let text = include_str!("../vizier.toml");
        let file: VizierFile = toml::from_str(text).expect("vizier.toml parses");
        let gspc = file
            .vizier_spec
            .iter()
            .find(|s| s.catalog == "gaia_gspc")
            .expect("gaia_gspc spec");
        assert_eq!(gspc.columns.len(), 16, "gaia_gspc must map 16 VizieR columns");
        let gm = gspc
            .columns
            .iter()
            .find(|c| c.vizier == "Gmag")
            .expect("Gmag column defined");
        assert_eq!(gm.local, "mag_g");
        let dr3 = file
            .vizier_spec
            .iter()
            .find(|s| s.catalog == "gaiadr3")
            .expect("gaiadr3 spec");
        assert_eq!(dr3.columns.len(), 16);
        let ra = dr3
            .columns
            .iter()
            .find(|c| c.vizier == "RA_ICRS")
            .expect("RA");
        assert_eq!(ra.local, "RA");
        assert_eq!(ra.format.scale, Some(57.29577951308232));
        // Constant fillers are data-driven from vizier.toml: the 16-column
        // layout stays faithful to the reference PHP (Epoch=2016.0, Dup=0
        // on tables that lack these quantities).
        let dup = dr3
            .columns
            .iter()
            .find(|c| c.vizier == "Dup")
            .unwrap();
        assert_eq!(dup.constant, Some(0.0));
        let epoch = dr3
            .columns
            .iter()
            .find(|c| c.vizier == "Epoch")
            .unwrap();
        assert_eq!(epoch.constant, Some(2016.0));
        assert!(!epoch.omit, "Epoch must be rendered (constant), not omitted");
    }

    /// Blank/sentinel behaviour: NaN and `< sentinel` render as the PHP
    /// fixed-width space placeholders (per-column blank_width).
    #[test]
    fn asu_blank_rules() {
        let col = crate::io::Column::F64(vec![f64::NAN, -99.0, 5.5]);
        let f = AsuFormat {
            r#type: "number".into(),
            precision: Some(3),
            width: Some(9),
            zero_pad: false,
            plus_nonneg: false,
            lead_space_lt10: false,
            left_pad: true,
            sentinel_lt: Some(-90.0),
            blank_width: Some(9),
            type_row_width: None,
            scale: None,
        };
        // Constant-fill path (missing column + spec constant).
        let dup_fmt = AsuFormat {
            r#type: "dup".into(),
            ..AsuFormat::default()
        };
        assert_eq!(
            render_cell_opt(None, 0, &dup_fmt, Some(0.0)),
            "0",
            "constant Dup=0 renders 0"
        );
        assert_eq!(
            render_cell_opt(None, 0, &f, Some(2016.0)),
            " 2016.000",
            "missing Epoch with constant renders via the number format"
        );
        assert_eq!(render_cell_opt(None, 0, &f, None), "         ", "blank without constant");
        assert_eq!(render_cell(&col, 0, &f), "         "); // NaN -> 9 spaces
        assert_eq!(render_cell(&col, 1, &f), "         "); // < -90 -> 9 spaces
        assert_eq!(render_cell(&col, 2, &f), "    5.500"); // right-aligned
    }
}
