//! HDF5 access layer: datasets in the catsHTM product files.
//!
//! Product layout recap (see the catsHTM format documentation):
//!
//! * data dataset `htm_%06d` — the sources of one trixel, stored either as a
//!   plain numeric matrix with raw shape `(Ncol, Nsrc)` (the MATLAB column-major
//!   convention: reading with h5py gives `(Ncol, Nsrc)`, transposing yields one
//!   row per source), or as a compound (MATLAB struct) array with one record
//!   per source;
//! * index dataset `htm_%06d_Ind` — a 2×K matrix of `[line number (1-based),
//!   declination]` samples used for partial loads;
//! * index-file dataset `<Cat>_HTM` — the 13×Ntri HTM tree matrix.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use hdf5_pure::{CompoundMember, Datatype, DatatypeByteOrder, File};

use crate::error::{Error, Result};

/// One column of a [`Table`].
///
/// Compound (MATLAB struct) datasets keep their field precision natively:
/// only the column type varies, values are stored exactly as read, and
/// lifting to `f64` happens at the consumption site (sphere math) or during
/// CSV serialization (which uses the lifted-representation like the Python
/// reference).
#[derive(Debug, Clone)]
pub enum Column {
    /// Double-precision column (plain numeric matrix datasets are read this
    /// way, mirroring the Python convention).
    F64(Vec<f64>),
    /// Single-precision float column.
    F32(Vec<f32>),
    /// Signed 64-bit integer column.
    I64(Vec<i64>),
    /// Signed 32-bit integer column.
    I32(Vec<i32>),
    /// Signed 16-bit integer column.
    I16(Vec<i16>),
    /// Signed 8-bit integer column.
    I8(Vec<i8>),
    /// Unsigned 64-bit integer column.
    U64(Vec<u64>),
    /// Unsigned 32-bit integer column.
    U32(Vec<u32>),
    /// Unsigned 16-bit integer column.
    U16(Vec<u16>),
    /// Unsigned 8-bit / bitfield (boolean) column.
    U8(Vec<u8>),
    /// Text column (from compound/string fields).
    Text(Vec<String>),
}

impl Column {
    /// Number of rows.
    pub fn len(&self) -> usize {
        match self {
            Column::F64(v) => v.len(),
            Column::F32(v) => v.len(),
            Column::I64(v) => v.len(),
            Column::I32(v) => v.len(),
            Column::I16(v) => v.len(),
            Column::I8(v) => v.len(),
            Column::U64(v) => v.len(),
            Column::U32(v) => v.len(),
            Column::U16(v) => v.len(),
            Column::U8(v) => v.len(),
            Column::Text(v) => v.len(),
        }
    }

    /// `true` when the column holds no row.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Numeric view (`None` for non-`F64` and text columns).
    ///
    /// The sphere-math call sites only consume R.A./Dec. columns, which
    /// native products store as `f8`; anything else returns `None`.
    pub fn as_real(&self) -> Option<&[f64]> {
        match self {
            Column::F64(v) => Some(v),
            _ => None,
        }
    }

    /// One row's value lifted to `f64` (any numeric dtype; `None` for text
    /// columns).  Used by consumers that filter arbitrary user-chosen
    /// columns (e.g. column-range cuts in the ASU/VizieR layer).
    pub fn real_row(&self, i: usize) -> Option<f64> {
        Some(match self {
            Column::F64(v) => v[i],
            Column::F32(v) => f64::from(v[i]),
            Column::I64(v) => v[i] as f64,
            Column::I32(v) => f64::from(v[i]),
            Column::I16(v) => f64::from(v[i]),
            Column::I8(v) => f64::from(v[i]),
            Column::U64(v) => v[i] as f64,
            Column::U32(v) => f64::from(v[i]),
            Column::U16(v) => f64::from(v[i]),
            Column::U8(v) => f64::from(v[i]),
            Column::Text(_) => return None,
        })
    }

    /// Text view (`None` for numeric columns).
    pub fn as_text(&self) -> Option<&[String]> {
        match self {
            Column::Text(v) => Some(v),
            _ => None,
        }
    }

    /// Approximate in-memory byte cost of this column (rows × element width;
    /// text columns use stored-capacity accounting via `String` overhead).
    pub fn approx_bytes(&self) -> usize {
        macro_rules! numeric {
            ($v:expr, $t:ty) => {
                $v.len() * std::mem::size_of::<$t>()
            };
        }
        match self {
            Column::F64(v) => numeric!(v, f64),
            Column::F32(v) => numeric!(v, f32),
            Column::I64(v) => numeric!(v, i64),
            Column::I32(v) => numeric!(v, i32),
            Column::I16(v) => numeric!(v, i16),
            Column::I8(v) => numeric!(v, i8),
            Column::U64(v) => numeric!(v, u64),
            Column::U32(v) => numeric!(v, u32),
            Column::U16(v) => numeric!(v, u16),
            Column::U8(v) => numeric!(v, u8),
            Column::Text(v) => {
                v.iter().map(|s| s.len() + std::mem::size_of::<String>()).sum()
            }
        }
    }

    /// One row's text value (`None` for numeric columns) — the string-side
    /// twin of [`Column::real_row`].
    pub fn text_row(&self, i: usize) -> Option<&str> {
        match self {
            Column::Text(v) => Some(v[i].as_str()),
            _ => None,
        }
    }

    /// numpy dtype code of this column (`"f8"`, `"f4"`, `"i8"`, ..., or
    /// `"str"` for text) — the ingredient of [`Table::dtype_sig`].
    pub fn numpy_type(&self) -> &'static str {
        match self {
            Column::F64(_) => "f8",
            Column::F32(_) => "f4",
            Column::I64(_) => "i8",
            Column::I32(_) => "i4",
            Column::I16(_) => "i2",
            Column::I8(_) => "i1",
            Column::U64(_) => "u8",
            Column::U32(_) => "u4",
            Column::U16(_) => "u2",
            Column::U8(_) => "u1",
            Column::Text(_) => "str",
        }
    }

    /// Value of row `i` rendered for CSV output.
    ///
    /// Float columns serialize in their *lifted* representation (the exact
    /// `f64` value of the stored `f32`), matching the Python reference `%.17g`
    /// output under the numeric-equality comparison; integers render as bare
    /// integers.  Zero-allocation: see [`Self::write_csv_value`].
    pub fn csv_value(&self, i: usize) -> String {
        let mut buf = Vec::with_capacity(16);
        // `Write for Vec<u8>` never fails.
        let _ = self.write_csv_value(i, &mut buf);
        String::from_utf8(buf).expect("csv values are utf-8")
    }

    /// Write the value of row `i` as CSV bytes without allocating.
    ///
    /// Floats go through `ryu` (shortest round-trip) with the same policy as
    /// the `String` API: `NaN` renders `nan`, all finite floats render
    /// shortest (integral values get the trailing `.0`, like `296.0`),
    /// matching the previous `{:.1}`/`{}` output.  Integers render bare via
    /// `itoa`; text writes through as bytes.
    pub fn write_csv_value<W: Write>(&self, i: usize, w: &mut W) -> std::io::Result<()> {
        match self {
            Column::F64(v) => {
                let x = v[i];
                if x.is_nan() {
                    return w.write_all(b"nan");
                }
                let mut buf = ryu::Buffer::new();
                w.write_all(buf.format(x).as_bytes())
            }
            Column::F32(v) => {
                let x = v[i];
                if x.is_nan() {
                    return w.write_all(b"nan");
                }
                // Lifted representation: the exact f64 value of the stored f32.
                let mut buf = ryu::Buffer::new();
                w.write_all(buf.format(f64::from(x)).as_bytes())
            }
            Column::I64(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::I32(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::I16(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::I8(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::U64(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::U32(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::U16(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::U8(v) => {
                let mut buf = itoa::Buffer::new();
                w.write_all(buf.format(v[i]).as_bytes())
            }
            Column::Text(v) => w.write_all(v[i].as_bytes()),
        }
    }

    fn extend_from(&mut self, other: &Column) {
        macro_rules! same {
            ($variant:ident) => {
                match (self, other) {
                    (Column::$variant(a), Column::$variant(b)) => a.extend_from_slice(b),
                    _ => unreachable!("dtype mismatch in extend_from (checked by the caller)"),
                }
            };
        }
        match self {
            Column::F64(_) => same!(F64),
            Column::F32(_) => same!(F32),
            Column::I64(_) => same!(I64),
            Column::I32(_) => same!(I32),
            Column::I16(_) => same!(I16),
            Column::I8(_) => same!(I8),
            Column::U64(_) => same!(U64),
            Column::U32(_) => same!(U32),
            Column::U16(_) => same!(U16),
            Column::U8(_) => same!(U8),
            Column::Text(_) => same!(Text),
        }
    }

    // # (retired) diagnostic variant name; extend_from now uses
    // unreachable!() on mismatch, so this helper has no caller:
    // fn variant_name(&self) -> &'static str {
    //     match self {
    //         Column::F64(_) => "F64",
    //         Column::F32(_) => "F32",
    //         Column::I64(_) => "I64",
    //         Column::I32(_) => "I32",
    //         Column::I16(_) => "I16",
    //         Column::I8(_) => "I8",
    //         Column::U64(_) => "U64",
    //         Column::U32(_) => "U32",
    //         Column::U16(_) => "U16",
    //         Column::U8(_) => "U8",
    //         Column::Text(_) => "Text",
    //     }
    // }
}

/// A catalog table: a set of named, equal-length columns.
#[derive(Debug, Clone, Default)]
pub struct Table {
    columns: Vec<Column>,
    names: Vec<String>,
    units: Vec<String>,
}

impl Table {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of rows (0 when empty).
    pub fn nrows(&self) -> usize {
        self.columns.iter().map(Column::len).max().unwrap_or(0)
    }

    /// Approximate in-memory byte cost (Σ column bytes + header strings).
    pub fn approx_bytes(&self) -> usize {
        let data: usize = self.columns.iter().map(Column::approx_bytes).sum();
        let head: usize = self
            .names
            .iter()
            .chain(self.units.iter())
            .map(|s| s.len() + std::mem::size_of::<String>())
            .sum();
        data + head
    }

    /// Number of columns.
    pub fn ncols(&self) -> usize {
        self.columns.len()
    }

    /// `true` when the table has no rows.
    pub fn is_empty(&self) -> bool {
        self.nrows() == 0
    }

    /// Column names (may be shorter than [`ncols`](Self::ncols)).
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Column units (may be shorter than [`ncols`](Self::ncols)).
    pub fn units(&self) -> &[String] {
        &self.units
    }

    /// Set column names.
    pub fn set_names(&mut self, names: Vec<String>) {
        self.names = names;
    }

    /// Set column units.
    pub fn set_units(&mut self, units: Vec<String>) {
        self.units = units;
    }

    /// All columns.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// Access one column.
    pub fn column(&self, i: usize) -> &Column {
        &self.columns[i]
    }

    /// Numeric view of column `i` (`None` for text columns).
    pub fn real(&self, i: usize) -> Option<&[f64]> {
        self.columns[i].as_real()
    }

    /// Append a column.
    pub fn push_column(&mut self, col: Column) {
        self.columns.push(col);
    }

    /// Reserve capacity for `extra` additional rows in every column so that
    /// appends do not reallocate.
    pub fn reserve_rows(&mut self, additional: usize) {
        macro_rules! res {
            ($v:expr) => {
                $v.reserve(additional)
            };
        }
        for col in &mut self.columns {
            match col {
                Column::F64(v) => res!(v),
                Column::F32(v) => res!(v),
                Column::I64(v) => res!(v),
                Column::I32(v) => res!(v),
                Column::I16(v) => res!(v),
                Column::I8(v) => res!(v),
                Column::U64(v) => res!(v),
                Column::U32(v) => res!(v),
                Column::U16(v) => res!(v),
                Column::U8(v) => res!(v),
                Column::Text(v) => res!(v),
            }
        }
    }

    /// Concatenate the rows of `other` onto `self`. Column counts must match
    /// (an empty `other` is a no-op).
    pub fn append_rows(&mut self, other: &Table) {
        if other.ncols() == 0 {
            return;
        }
        if self.columns.is_empty() {
            self.columns = other.columns.clone();
            if self.names.is_empty() {
                self.names = other.names.clone();
                self.units = other.units.clone();
            }
            return;
        }
        assert_eq!(
            self.ncols(),
            other.ncols(),
            "cannot concatenate tables with different column counts"
        );
        for (dst, src) in self.columns.iter_mut().zip(other.columns.iter()) {
            dst.extend_from(src);
        }
    }

    /// Rows selected by `keep` (one bool per row).
    pub fn filter_rows(&self, keep: &[bool]) -> Table {
        let idx: Vec<usize> = keep
            .iter()
            .enumerate()
            .filter_map(|(i, &k)| k.then_some(i))
            .collect();
        self.take_rows(&idx)
    }

    /// Rows selected by index.
    pub fn take_rows(&self, rows: &[usize]) -> Table {
        // Profiling: covers the per-column value copies AND the per-call
        // names/units clone (105 strings per call, once per trixel).
        let t0 = Instant::now();
        let mut out = Table {
            names: self.names.clone(),
            units: self.units.clone(),
            columns: Vec::with_capacity(self.columns.len()),
        };
        for col in &self.columns {
            out.columns.push(match col {
                Column::F64(v) => Column::F64(rows.iter().map(|&i| v[i]).collect()),
                Column::F32(v) => Column::F32(rows.iter().map(|&i| v[i]).collect()),
                Column::I64(v) => Column::I64(rows.iter().map(|&i| v[i]).collect()),
                Column::I32(v) => Column::I32(rows.iter().map(|&i| v[i]).collect()),
                Column::I16(v) => Column::I16(rows.iter().map(|&i| v[i]).collect()),
                Column::I8(v) => Column::I8(rows.iter().map(|&i| v[i]).collect()),
                Column::U64(v) => Column::U64(rows.iter().map(|&i| v[i]).collect()),
                Column::U32(v) => Column::U32(rows.iter().map(|&i| v[i]).collect()),
                Column::U16(v) => Column::U16(rows.iter().map(|&i| v[i]).collect()),
                Column::U8(v) => Column::U8(rows.iter().map(|&i| v[i]).collect()),
                Column::Text(v) => Column::Text(rows.iter().map(|&i| v[i].clone()).collect()),
            });
        }
        TAKE_NS.fetch_add((Instant::now() - t0).as_nanos() as u64, Ordering::Relaxed);
        out
    }

    /// A copy keeping only the selected column indices (order preserved).
    pub fn selected_columns(&self, cols: &[usize]) -> Table {
        Table {
            columns: cols.iter().map(|&c| self.columns[c].clone()).collect(),
            names: cols.iter().map(|&c| self.names[c].clone()).collect(),
            units: cols.iter().map(|&c| self.units[c].clone()).collect(),
        }
    }

    /// Drop every row beyond `n` (cheap column-wise truncation; the negated
    /// clone of `take_rows` for the take-first-N pattern).
    pub fn truncate_rows(&mut self, n: usize) {
        macro_rules! trunc {
            ($v:expr) => {
                $v.truncate(n)
            };
        }
        for col in &mut self.columns {
            match col {
                Column::F64(v) => trunc!(v),
                Column::F32(v) => trunc!(v),
                Column::I64(v) => trunc!(v),
                Column::I32(v) => trunc!(v),
                Column::I16(v) => trunc!(v),
                Column::I8(v) => trunc!(v),
                Column::U64(v) => trunc!(v),
                Column::U32(v) => trunc!(v),
                Column::U16(v) => trunc!(v),
                Column::U8(v) => trunc!(v),
                Column::Text(v) => trunc!(v),
            }
        }
    }

    /// A copy sorted by the ascending values of numeric column `col`.
    /// Returns the sorted table and the source row indices (stable sort).
    pub fn sort_rows_by(&self, col: usize) -> (Table, Vec<usize>) {
        let mut perm: Vec<usize> = (0..self.nrows()).collect();
        macro_rules! sort_real {
            ($v:expr) => {
                perm
                    .sort_by(|&a, &b| $v[a].partial_cmp(&$v[b]).unwrap_or(std::cmp::Ordering::Equal))
            };
        }
        match self.column(col) {
            Column::F64(v) => sort_real!(v),
            Column::F32(v) => sort_real!(v),
            Column::I64(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::I32(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::I16(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::I8(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::U64(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::U32(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::U16(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::U8(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
            Column::Text(v) => perm.sort_by(|&a, &b| v[a].cmp(&v[b])),
        }
        (self.take_rows(&perm), perm)
    }

    /// Render row `i` as a CSV line.
    pub fn csv_row(&self, i: usize) -> String {
        let mut buf = Vec::with_capacity(24 * self.columns.len().max(1));
        self.write_csv_row_into(i, &mut buf);
        String::from_utf8(buf).expect("csv rows are utf-8")
    }

    /// Append the CSV values of row `i` to `buf`, comma-separated, *without a
    /// trailing newline* (callers that emit one row per line add it
    /// themselves).  No intermediate allocations beyond buffer growth.
    pub fn write_csv_row_into(&self, i: usize, buf: &mut Vec<u8>) {
        // Profiling: cumulative row-serialization time (printed via
        // io_trace_stats; ~25 ns overhead per row, amortized negligible).
        let t0 = Instant::now();
        let mut first = true;
        for col in &self.columns {
            if !first {
                buf.push(b',');
            }
            first = false;
            // `Write for Vec<u8>` never fails.
            let _ = col.write_csv_value(i, buf);
        }
        SERIALIZE_NS.fetch_add((Instant::now() - t0).as_nanos() as u64, Ordering::Relaxed);
    }

    /// Write row `i` as a CSV line to an arbitrary writer (for streaming
    /// consumers, e.g. the HTTP service).
    pub fn write_csv_row<W: Write>(&self, i: usize, w: &mut W) -> std::io::Result<()> {
        let mut first = true;
        for col in &self.columns {
            if !first {
                w.write_all(b",")?;
            }
            first = false;
            col.write_csv_value(i, w)?;
        }
        w.write_all(b"\n")
    }

    /// numpy dtype signature of the columns, comma-separated
    /// (e.g. `"f8,f8,f4,i8,u1"`; text columns contribute `"str"`).
    pub fn dtype_sig(&self) -> String {
        self.columns
            .iter()
            .map(Column::numpy_type)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// A CSV header line using column names (falling back to `col{k}`).
    pub fn csv_header(&self) -> String {
        (0..self.ncols())
            .map(|k| {
                self.names
                    .get(k)
                    .filter(|n| !n.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("col{k}"))
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

// # (retired) scalar serializers — replaced by the zero-allocation path
// (`Column::write_csv_value`, ryu/itoa based).  The numeric text is the same
// (shortest round-trip integral `.0`); kept for reference.
// fn format_csv_f64(v: f64) -> String {
//     if v.is_nan() {
//         String::from("nan")
//     } else if v == v.trunc() && v.abs() < 1e15 {
//         format!("{v:.1}")
//     } else {
//         format!("{v}")
//     }
// }
//
// /// Serialize an `f32` column value in its *lifted* representation: the exact
// /// `f64` value of the stored `f32`, formatted like the Python reference
// /// output (numeric-equality comparison parses both sides to the same bit
// /// pattern).
// fn format_csv_f64_f32(v: f32) -> String {
//     if v.is_nan() {
//         String::from("nan")
//     } else {
//         format_csv_f64(f64::from(v))
//     }
// }

/// A numeric matrix as stored on disk (flat, HDF5 row-major order).
#[derive(Debug, Clone)]
pub struct RawMatrix {
    /// Flat data, row-major: element `(i, j)` lives at `data[i * dims[1] + j]`.
    pub data: Vec<f64>,
    /// Dimensions as found in the file.
    pub dims: [usize; 2],
}

impl RawMatrix {
    pub(crate) fn element(&self, i: usize, j: usize) -> f64 {
        self.data[i * self.dims[1] + j]
    }
}

/// Which of the two matrix orientations a dataset uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    /// Raw shape `(Ncol, Nsrc)` — the MATLAB convention; logical rows are the
    /// raw columns.
    ColumnsMajor,
    /// Raw shape `(Nsrc, Ncol)` — already one raw row per source.
    RowsMajor,
}

/// Decide the orientation of a raw `dims` matrix given the expected number of
/// catalog columns.
///
/// Convention (MATLAB-written files) is `(Ncol, Nsrc)`. When
/// `expected_ncol` is `None` the convention is assumed. When both dimensions
/// match `expected_ncol` (a square dataset) the convention wins.
pub fn resolve_orientation(dims: [usize; 2], expected_ncol: Option<usize>) -> Result<Orientation> {
    match expected_ncol {
        None => Ok(Orientation::ColumnsMajor),
        Some(nc) => {
            if dims[0] == nc {
                Ok(Orientation::ColumnsMajor)
            } else if dims[1] == nc {
                Ok(Orientation::RowsMajor)
            } else {
                Err(Error::InvalidArgument(format!(
                    "dataset of shape {}x{} does not have {nc} columns",
                    dims[0], dims[1]
                )))
            }
        }
    }
}

/// Read a full numeric dataset as a flat raw matrix.
pub fn read_raw_matrix(path: &Path, dataset: &str) -> Result<Option<RawMatrix>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let shape = ds.shape()?;
    if shape.len() != 2 {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!("expected a 2D dataset, got shape {shape:?}"),
        });
    }
    let dims = [shape[0] as usize, shape[1] as usize];
    let t1 = Instant::now();
    let data = ds.read_f64()?;
    READ_NS.fetch_add((Instant::now() - t1).as_nanos() as u64, Ordering::Relaxed);
    Ok(Some(RawMatrix { data, dims }))
}

/// Read a logical row window `[row_start, row_end)` of a numeric matrix
/// dataset, oriented as a [`Table`].
pub fn read_table_rows(
    path: &Path,
    dataset: &str,
    row_start: usize,
    row_end: usize,
    expected_ncol: Option<usize>,
    names: Vec<String>,
    units: Vec<String>,
) -> Result<Option<Table>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let shape = ds.shape()?;
    if shape.len() != 2 {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!("expected a 2D dataset, got shape {shape:?}"),
        });
    }
    let dims = [shape[0] as usize, shape[1] as usize];
    let orient = resolve_orientation(dims, expected_ncol)?;
    let n_rows_total = match orient {
        Orientation::ColumnsMajor => dims[1],
        Orientation::RowsMajor => dims[0],
    };
    let row_end = row_end.min(n_rows_total);
    let row_start = row_start.min(row_end);
    let n = row_end - row_start;
    let ncol = match orient {
        Orientation::ColumnsMajor => dims[0],
        Orientation::RowsMajor => dims[1],
    };

    let data = if n == 0 {
        Vec::new()
    } else {
        match orient {
            Orientation::ColumnsMajor => {
                ds.read_f64_region(&[0, row_start as u64], &[ncol as u64, n as u64])?
            }
            Orientation::RowsMajor => {
                ds.read_f64_region(&[row_start as u64, 0], &[n as u64, ncol as u64])?
            }
        }
    };

    // data is raw row-major over the selected region.
    let mut columns = Vec::with_capacity(ncol);
    for c in 0..ncol {
        let col: Vec<f64> = match orient {
            Orientation::ColumnsMajor => data[c * n..(c + 1) * n].to_vec(),
            Orientation::RowsMajor => (0..n).map(|r| data[r * ncol + c]).collect(),
        };
        columns.push(Column::F64(col));
    }
    Ok(Some(Table {
        columns,
        names,
        units,
    }))
}

/// Read a full numeric matrix dataset oriented as a [`Table`].
pub fn read_table(
    path: &Path,
    dataset: &str,
    expected_ncol: Option<usize>,
    names: Vec<String>,
    units: Vec<String>,
) -> Result<Option<Table>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let shape = ds.shape()?;
    if shape.len() != 2 {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!("expected a 2D dataset, got shape {shape:?}"),
        });
    }
    let dims = [shape[0] as usize, shape[1] as usize];
    let t1 = Instant::now();
    let data = ds.read_f64()?;
    READ_NS.fetch_add((Instant::now() - t1).as_nanos() as u64, Ordering::Relaxed);
    let raw = RawMatrix { data, dims };
    let orient = resolve_orientation(raw.dims, expected_ncol)?;
    let n_rows = match orient {
        Orientation::ColumnsMajor => raw.dims[1],
        Orientation::RowsMajor => raw.dims[0],
    };
    let ncol = match orient {
        Orientation::ColumnsMajor => raw.dims[0],
        Orientation::RowsMajor => raw.dims[1],
    };
    let mut columns = Vec::with_capacity(ncol);
    for c in 0..ncol {
        let col: Vec<f64> = match orient {
            Orientation::ColumnsMajor => (0..n_rows).map(|r| raw.element(c, r)).collect(),
            Orientation::RowsMajor => (0..n_rows).map(|r| raw.element(r, c)).collect(),
        };
        columns.push(Column::F64(col));
    }
    Ok(Some(Table {
        columns,
        names,
        units,
    }))
}

/// Read the `htm_%06d_Ind` partial-load index dataset: raw 2×K matrix of
/// `[line number (1-based), declination]`, returned as `(line, dec)` pairs.
pub fn read_ind_index(path: &Path, dataset: &str) -> Result<Option<Vec<(usize, f64)>>> {
    // The `_Ind` dataset is tiny (2×K declination samples, KBs) and part of
    // the pool entry: on a cache hit the whole locate + read + decode cost
    // disappears for repeat queries over the same file.
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    if let Some(hit) = entry
        .lock()
        .expect("file pool mutex")
        .ind_cache
        .get(dataset)
        .cloned()
    {
        DATASETS.fetch_add(1, Ordering::Relaxed);
        return Ok(Some(hit.as_ref().clone()));
    }
    let decoded = {
        trace_ind_raw(path, dataset)?
    };
    let Some(pairs) = decoded else {
        return Ok(None);
    };
    entry
        .lock()
        .expect("file pool mutex")
        .ind_cache
        .insert(dataset.to_string(), std::sync::Arc::new(pairs.clone()));
    Ok(Some(pairs))
}

/// Raw `_Ind` matrix read (locate + read via the pooled file), decoded to
/// `(row index, declination)` pairs.
fn trace_ind_raw(path: &Path, dataset: &str) -> Result<Option<Vec<(usize, f64)>>> {
    let Some(raw) = read_raw_matrix(path, dataset)? else {
        return Ok(None);
    };
    let pairs: Vec<(usize, f64)> = if raw.dims[0] == 2 {
        (0..raw.dims[1])
            .map(|k| (raw.element(0, k) as usize, raw.element(1, k)))
            .collect()
    } else if raw.dims[1] == 2 {
        (0..raw.dims[0])
            .map(|k| (raw.element(k, 0) as usize, raw.element(k, 1)))
            .collect()
    } else {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!(
                "an _Ind dataset must have one dimension of length 2, got {}x{}",
                raw.dims[0], raw.dims[1]
            ),
        });
    };
    Ok(Some(pairs))
}

/// Native layout of a compound (MATLAB struct) dataset, for zero-conversion
/// consumers such as `numpy.recarray`.
///
/// numpy typestr per field, with explicit byte order: `"<f8"`, `"<f4"`,
/// `"<i8"`, ..., `"|u1"` (order-independent single byte).  Text fields are
/// not mapped yet (real products of interest are all-numeric).
#[derive(Debug, Clone)]
pub struct CompoundLayout {
    /// `(field name, numpy typestr)` in on-disk order.
    pub fields: Vec<(String, String)>,
    /// Byte offset of each field inside a record.
    pub offsets: Vec<usize>,
    /// Record size in bytes.
    pub itemsize: usize,
    /// Number of records (rows).
    pub nrows: usize,
}

/// numpy typestr of an HDF5 datatype (native order for 1-byte types;
/// `<`/`>` for little/big endian others); `None` when unsupported (strings).
pub fn numpy_typestr(dtype: &Datatype) -> Option<String> {
    let order = |be: bool| if be { ">" } else { "<" };
    match dtype {
        Datatype::FloatingPoint(fp) => {
            let (n, be) = match fp.size().get() as usize {
                4 => ("f4", fp.byte_order() == DatatypeByteOrder::BigEndian),
                8 => ("f8", fp.byte_order() == DatatypeByteOrder::BigEndian),
                _ => return None,
            };
            Some(format!("{}{n}", order(be)))
        }
        Datatype::FixedPoint(fp) => {
            let signed = fp.layout().signed();
            let be = fp.byte_order() == DatatypeByteOrder::BigEndian;
            let size = fp.size().get() as usize;
            let (c, n) = match (size, signed) {
                (1, false) => ("u1", 1),
                (2, false) => ("u2", 2),
                (4, false) => ("u4", 4),
                (8, false) => ("u8", 8),
                (1, true) => ("i1", 1),
                (2, true) => ("i2", 2),
                (4, true) => ("i4", 4),
                (8, true) => ("i8", 8),
                _ => return None,
            };
            if n == 1 {
                Some(format!("|{c}"))
            } else {
                Some(format!("{}{c}", order(be)))
            }
        }
        Datatype::BitField(bf) => {
            if bf.size().get() as usize == 1 {
                Some("|u1".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Read a compound dataset **without decoding**: returns the raw payload
/// bytes plus the numpy-compatible field layout, so callers can hand
/// `(bytes, layout)` to Python/numpy and build a `recarray` in place.
/// Returns `Ok(None)` for a missing file/dataset and `Err` for non-compound
/// or unsupported (e.g. string-field) datasets.
pub fn read_compound_raw(path: &Path, dataset: &str) -> Result<Option<(CompoundLayout, Vec<u8>)>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let dtype = ds.datatype()?;
    let Datatype::Compound { size, members } = dtype else {
        // Plain (non-compound) dataset — treated as "no compound payload",
        // the caller falls back to the numeric-matrix path.
        return Ok(None);
    };
    let t1 = Instant::now();
    let raw = ds.read_raw()?;
    READ_NS.fetch_add((Instant::now() - t1).as_nanos() as u64, Ordering::Relaxed);
    let rec = size as usize;
    let nrows = if raw.len().is_multiple_of(rec) {
        raw.len() / rec
    } else {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!(
                "payload of {} bytes does not divide record size {}",
                raw.len(),
                rec
            ),
        });
    };
    let mut fields = Vec::with_capacity(members.len());
    let mut offsets = Vec::with_capacity(members.len());
    for member in members.iter() {
        let Some(typestr) = numpy_typestr(&member.datatype) else {
            return Err(Error::UnsupportedLayout {
                file: path.to_path_buf(),
                dataset: dataset.to_string(),
                message: format!("compound field `{}` has no numpy mapping yet", member.name),
            });
        };
        fields.push((member.name.clone(), typestr));
        offsets.push(member.byte_offset as usize);
    }
    Ok(Some((
        CompoundLayout {
            fields,
            offsets,
            itemsize: rec,
            nrows,
        },
        raw,
    )))
}

/// Read a dataset that may hold either a plain numeric matrix or a compound
/// (MATLAB struct) array and return it as a [`Table`].
///
/// Compound fields become columns in on-disk field order with their native
/// precision: floating-point fields as [`Column::F64`]/[`Column::F32`],
/// integer fields as `I*`/`U*` columns, fixed-length strings as
/// [`Column::Text`].
pub fn read_table_any(
    path: &Path,
    dataset: &str,
    expected_ncol: Option<usize>,
    names: Vec<String>,
    units: Vec<String>,
) -> Result<Option<Table>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let dtype = ds.datatype()?;
    if let Datatype::Compound { .. } = dtype {
        let t1 = Instant::now();
        let raw = ds.read_raw()?;
        READ_NS.fetch_add((Instant::now() - t1).as_nanos() as u64, Ordering::Relaxed);
        let t0 = Instant::now();
        let columns = decode_compound(&raw, &dtype, path, dataset)?;
        let decode_ns = (Instant::now() - t0).as_nanos() as u64;
        DECODE_NS.fetch_add(decode_ns, Ordering::Relaxed);
        Ok(Some(Table {
            columns,
            names,
            units,
        }))
    } else {
        drop(file);
        read_table(path, dataset, expected_ncol, names, units)
    }
}

/// Cumulative profiling counters (enabled when the process is started with
/// `CATA_TRACE=1`; always incremented, printed by the caller on demand).
pub struct IoStats {
    /// Total nanoseconds spent in compound field decoding.
    pub decode_ns: u64,
    /// Total nanoseconds spent in `dataset()` object-tree lookups.
    pub locate_ns: u64,
    /// Total nanoseconds spent reading dataset payloads.
    pub read_ns: u64,
    /// Total nanoseconds spent in `File::open` (whole-file load + parse).
    pub open_ns: u64,
    /// Total nanoseconds spent in row CSV serialization.
    pub serialize_ns: u64,
    /// Total nanoseconds in the HTM cone index search (per query).
    pub search_ns: u64,
    /// Total nanoseconds in the per-trixel sphere-distance + row filter.
    pub cone_filter_ns: u64,
    /// Total nanoseconds in `Table::take_rows` row extraction.
    pub take_rows_ns: u64,
    /// Number of trixel datasets accessed through the traced paths.
    pub datasets: u64,
}

static DECODE_NS: AtomicU64 = AtomicU64::new(0);
static LOCATE_NS: AtomicU64 = AtomicU64::new(0);
static READ_NS: AtomicU64 = AtomicU64::new(0);
static OPEN_NS: AtomicU64 = AtomicU64::new(0);
static SERIALIZE_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SEARCH_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static CONE_FILTER_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static TAKE_NS: AtomicU64 = AtomicU64::new(0);
static DATASETS: AtomicU64 = AtomicU64::new(0);

/// Snapshot and reset the cumulative io profiling counters.
pub fn io_trace_stats() -> IoStats {
    IoStats {
        decode_ns: DECODE_NS.swap(0, Ordering::Relaxed),
        locate_ns: LOCATE_NS.swap(0, Ordering::Relaxed),
        read_ns: READ_NS.swap(0, Ordering::Relaxed),
        open_ns: OPEN_NS.swap(0, Ordering::Relaxed),
        serialize_ns: SERIALIZE_NS.swap(0, Ordering::Relaxed),
        search_ns: SEARCH_NS.swap(0, Ordering::Relaxed),
        cone_filter_ns: CONE_FILTER_NS.swap(0, Ordering::Relaxed),
        take_rows_ns: TAKE_NS.swap(0, Ordering::Relaxed),
        datasets: DATASETS.swap(0, Ordering::Relaxed),
    }
}

/// Read a logical row window of a possibly-compound dataset.
pub fn read_table_any_rows(
    path: &Path,
    dataset: &str,
    row_start: usize,
    row_end: usize,
    expected_ncol: Option<usize>,
    names: Vec<String>,
    units: Vec<String>,
) -> Result<Option<Table>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let dtype = ds.datatype()?;
    if let Datatype::Compound { size, .. } = dtype {
        // Compound (MATLAB struct) datasets: read the full payload and slice
        // the flat record range; struct arrays are small enough per trixel that
        // this keeps the shape handling (`(N,)`, `(1, N)`, `(N, 1)`) simple.
        let shape = ds.shape()?;
        let n_total: usize = shape.iter().map(|&d| d as usize).product();
        let row_end = row_end.min(n_total);
        let row_start = row_start.min(row_end);
        let rec = size as usize;
        let raw = ds.read_raw()?;
        let columns = decode_compound(&raw[row_start * rec..row_end * rec], &dtype, path, dataset)?;
        Ok(Some(Table {
            columns,
            names,
            units,
        }))
    } else {
        drop(file);
        read_table_rows(
            path,
            dataset,
            row_start,
            row_end,
            expected_ncol,
            names,
            units,
        )
    }
}

/// Fold a multi-byte bitfield payload into its raw unsigned integer value.
fn b_iter(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |a, &x| (a << 8) | x as u64)
}

/// Decode raw compound records into columns (also used by the io micro-bench).
pub fn decode_compound_pub(
    raw: &[u8],
    dtype: &Datatype,
    path: &Path,
    dataset: &str,
) -> crate::error::Result<Vec<Column>> {
    decode_compound(raw, dtype, path, dataset)
}

/// Decode raw compound records into columns.
fn decode_compound(
    raw: &[u8],
    dtype: &Datatype,
    path: &Path,
    dataset: &str,
) -> Result<Vec<Column>> {
    let Datatype::Compound { size, members } = dtype else {
        unreachable!("decode_compound called on a non-compound datatype");
    };
    let rec = *size as usize;
    if rec == 0 || !raw.len().is_multiple_of(rec) {
        return Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!(
                "compound record size {rec} does not divide the payload ({} bytes)",
                raw.len()
            ),
        });
    }
    let n = raw.len() / rec;
    let mut columns = Vec::with_capacity(members.len());
    for member in members {
        columns.push(decode_member(raw, rec, n, member, path, dataset)?);
    }
    Ok(columns)
}

fn decode_member(
    raw: &[u8],
    rec: usize,
    n: usize,
    member: &CompoundMember,
    path: &Path,
    dataset: &str,
) -> Result<Column> {
    let off = member.byte_offset as usize;
    let width = member.datatype.type_size() as usize;

    // Fast path: read unaligned machine words directly from the interleaved
    // payload.  The caller guarantees `raw.len() == n * rec` and
    // `off + width <= rec`, so every access below stays in bounds.
    let base = raw.as_ptr();
    debug_assert!(!raw.is_empty() && off + width <= rec);

    macro_rules! read_le {
        ($t:ty, $i:expr) => {{
            let p = unsafe { base.add($i * rec + off) as *const $t };
            <$t>::from_le(unsafe { std::ptr::read_unaligned(p) })
        }};
    }
    macro_rules! read_be {
        ($t:ty, $i:expr) => {{
            let p = unsafe { base.add($i * rec + off) as *const $t };
            <$t>::from_be(unsafe { std::ptr::read_unaligned(p) })
        }};
    }

    let at = |i: usize| &raw[i * rec + off..i * rec + off + width];
    match &member.datatype {
        Datatype::FloatingPoint(fp) => {
            let size = fp.size().get() as usize;
            let be = fp.byte_order() == DatatypeByteOrder::BigEndian;
            match (size, be) {
                (4, false) => Ok(Column::F32(
                    (0..n).map(|i| f32::from_bits(read_le!(u32, i))).collect(),
                )),
                (4, true) => Ok(Column::F32(
                    (0..n).map(|i| f32::from_bits(read_be!(u32, i))).collect(),
                )),
                (8, false) => Ok(Column::F64(
                    (0..n).map(|i| f64::from_bits(read_le!(u64, i))).collect(),
                )),
                (8, true) => Ok(Column::F64(
                    (0..n).map(|i| f64::from_bits(read_be!(u64, i))).collect(),
                )),
                _ => Ok(Column::F64(vec![f64::NAN; n])),
            }
        }
        Datatype::FixedPoint(fp) => {
            let size = fp.size().get() as usize;
            let be = fp.byte_order() == DatatypeByteOrder::BigEndian;
            let signed = fp.layout().signed();
            match (size, signed, be) {
                (1, true, _) => Ok(Column::I8((0..n).map(|i| at(i)[0] as i8).collect())),
                (1, false, _) => Ok(Column::U8((0..n).map(|i| at(i)[0]).collect())),
                (2, true, false) => Ok(Column::I16((0..n).map(|i| read_le!(i16, i)).collect())),
                (2, true, true) => Ok(Column::I16((0..n).map(|i| read_be!(i16, i)).collect())),
                (2, false, false) => Ok(Column::U16((0..n).map(|i| read_le!(u16, i)).collect())),
                (2, false, true) => Ok(Column::U16((0..n).map(|i| read_be!(u16, i)).collect())),
                (4, true, false) => Ok(Column::I32((0..n).map(|i| read_le!(i32, i)).collect())),
                (4, true, true) => Ok(Column::I32((0..n).map(|i| read_be!(i32, i)).collect())),
                (4, false, false) => Ok(Column::U32((0..n).map(|i| read_le!(u32, i)).collect())),
                (4, false, true) => Ok(Column::U32((0..n).map(|i| read_be!(u32, i)).collect())),
                (8, true, false) => Ok(Column::I64((0..n).map(|i| read_le!(i64, i)).collect())),
                (8, true, true) => Ok(Column::I64((0..n).map(|i| read_be!(i64, i)).collect())),
                (8, false, false) => Ok(Column::U64((0..n).map(|i| read_le!(u64, i)).collect())),
                (8, false, true) => Ok(Column::U64((0..n).map(|i| read_be!(u64, i)).collect())),
                _ => Ok(Column::F64(vec![f64::NAN; n])),
            }
        }
        Datatype::String { size, .. } => {
            let width = *size as usize;
            let v = (0..n)
                .map(|i| {
                    let b = &raw[i * rec + off..i * rec + off + width];
                    let end = b.iter().position(|&c| c == 0).unwrap_or(width);
                    String::from_utf8_lossy(&b[..end]).trim_end().to_string()
                })
                .collect();
            Ok(Column::Text(v))
        }
        Datatype::BitField(bf) => {
            // Booleans/logicals packed as unsigned bytes; wider bitfields
            // still fit raw into u64.
            let size = bf.size().get() as usize;
            if size == 1 {
                Ok(Column::U8(
                    (0..n)
                        .map(|i| {
                            let b = at(i);
                            b.iter().enumerate().fold(0u8, |_, (_, &x)| x)
                        })
                        .collect(),
                ))
            } else {
                Ok(Column::U64(
                    (0..n)
                        .map(|i| {
                            b_iter(at(i))
                        })
                        .collect(),
                ))
            }
        }
        other => Err(Error::UnsupportedLayout {
            file: path.to_path_buf(),
            dataset: dataset.to_string(),
            message: format!(
                "compound field `{}` has unsupported datatype {other:?}",
                member.name
            ),
        }),
    }
}

// # (retired) direct open without the handle pool — kept for reference;
// every reader now goes through `cached_file`/`open_file_pooled`.
// fn open_file(path: &Path) -> Result<Option<File>> {
//     if !path.exists() {
//         return Ok(None);
//     }
//     Ok(Some(File::open(path)?))
// }

/// One pooled open HDF5 file plus its per-file dataset-handle cache.
///
/// `hdf5_pure::Dataset` is an owned handle with no borrow of the `File`
/// (documented: "can be stored in a struct, cached, cloned, and moved across
/// threads"), so resolving a dataset name once per file lifetime is safe and
/// every later access on the same file skips the object-tree walk — the
/// dominant per-trixel cost on pure-Rust HDF5.
pub struct PoolEntry {
    file: File,
    /// Cached dataset handles by name (static, read-only products).
    ds_cache: HashMap<String, hdf5_pure::Dataset>,
    /// Decoded `_Ind` indices by name (KBs per file; skips locate+read+decode
    /// on repeat queries over the same file).
    ind_cache: HashMap<String, std::sync::Arc<Vec<(usize, f64)>>>,
    /// On-disk size of the file (for the pool byte budget).
    len: u64,
}

impl PoolEntry {
    /// Resolve a dataset through the handle cache.  Cold resolutions add to
    /// `locate` tracing; every access counts in `datasets`.
    pub fn cached_ds(&mut self, name: &str) -> Option<&hdf5_pure::Dataset> {
        if !self.ds_cache.contains_key(name) {
            let t0 = Instant::now();
            let ds = self.file.dataset(name).ok()?;
            LOCATE_NS.fetch_add((Instant::now() - t0).as_nanos() as u64, Ordering::Relaxed);
            self.ds_cache.insert(name.to_string(), ds);
        }
        DATASETS.fetch_add(1, Ordering::Relaxed);
        self.ds_cache.get(name)
    }

    /// The pooled open file, for callers that need the *cold* handle path
    /// (e.g. microbenchmarks measuring the un-cached `dataset()` walk).
    pub fn pooled_file(&self) -> &hdf5_pure::File {
        &self.file
    }
}

/// Process-wide LRU pool of opened HDF5 files.
///
/// Opening an HDF5 file (superblock + object trees for every dataset) costs
/// far more than the data read itself, and catsHTM products pack ~100 trixels
/// per physical file — a large cone touches the same file hundreds of times.
/// The pool keeps the most recently used handles open so the parse happens
/// once per file, not once per trixel; eviction is by total pooled bytes
/// ([`FILE_POOL_BYTES`], overridable via `CATA_POOL_BYTES`).
struct FilePool {
    map: HashMap<PathBuf, Arc<Mutex<PoolEntry>>>,
    order: Vec<PathBuf>,
    /// Sum of pooled file byte sizes (LRU eviction accounting).
    bytes: u64,
    /// Eviction budget for pooled file bytes.
    budget: u64,
}

/// Pool byte budget: trixel files range from ~0.3 MB (2-亿-row GSPC) to
/// ~11 MB (8-亿-row NAS tables), so a naive *entry-count* cap could explode
/// memory on large catalogs; cap pooled bytes instead.  Settables through
/// [`pool_budget_bytes`] (called at startup before the first access) and
/// `CATA_POOL_BYTES` (clamped to 64 MB ..= 32 GB).
const FILE_POOL_BYTES: u64 = 1_500_000_000;
/// Hard entry ceiling: guards against pathological many-tiny-file trees.
/// The byte budget remains the primary constraint.
const FILE_POOL_MAX_ENTRIES: usize = 16_384;

static POOL_BUDGET_BYTES: AtomicU64 = AtomicU64::new(FILE_POOL_BYTES);

/// File-pool byte budget currently in effect (read again after a
/// `set_pool_budget_bytes` call).
pub fn pool_budget_bytes() -> u64 {
    POOL_BUDGET_BYTES.load(Ordering::Relaxed)
}

/// Set the file-pool byte budget **before the first pooled access** (each
/// process may only initialize the pool once).  Later calls are no-ops and
/// return the budget in effect.  Clamped to 64 MB ..= 1 TiB.
pub fn set_pool_budget_bytes(bytes: u64) -> u64 {
    POOL_BUDGET_BYTES
        .compare_exchange(
            FILE_POOL_BYTES,
            bytes.clamp(64_000_000, 1 << 40),
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .unwrap_or_else(|cur| cur)
}

static FILE_POOL: OnceLock<Mutex<FilePool>> = OnceLock::new();

impl FilePool {
    fn get_or_open(&mut self, path: &Path) -> Result<Arc<Mutex<PoolEntry>>> {
        if let Some(handle) = self.map.get(path) {
            return Ok(handle.clone());
        }
        let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let t0 = Instant::now();
        let file = File::open(path)?;
        OPEN_NS.fetch_add((Instant::now() - t0).as_nanos() as u64, Ordering::Relaxed);
        let entry = PoolEntry {
            file,
            ds_cache: HashMap::new(),
            ind_cache: HashMap::new(),
            len,
        };
        let handle = Arc::new(Mutex::new(entry));
        self.map.insert(path.to_path_buf(), handle.clone());
        self.order.push(path.to_path_buf());
        self.bytes += len;
        // LRU eviction by byte budget (and a hard entry ceiling).
        while (self.bytes > self.budget || self.order.len() > FILE_POOL_MAX_ENTRIES)            && self.order.len() > 1
        {
            let oldest = self.order.remove(0);
            if let Some(entry) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.lock().expect("pool entry").len);
            }
            // dropping the last Arc closes the file
        }
        Ok(handle)
    }
}

/// Open (or reuse) an HDF5 file through the process-wide handle pool.
///
/// The returned `Arc<Mutex<PoolEntry>>` must be locked for every dataset
/// access — different files parallelise, accesses to the same file serialise.
pub fn cached_file(path: &Path) -> Result<Option<Arc<Mutex<PoolEntry>>>> {
    if !path.exists() {
        return Ok(None);
    }
    let pool = FILE_POOL.get_or_init(|| {
        Mutex::new(FilePool {
            map: HashMap::new(),
            order: Vec::new(),
            bytes: 0,
            budget: POOL_BUDGET_BYTES.load(Ordering::Relaxed),
        })
    });
    let handle = pool
        .lock()
        .expect("file pool poisoned")
        .get_or_open(path)?;
    Ok(Some(handle))
}

/// List the dataset names of a file (empty when the file does not exist).
pub fn dataset_names(path: &Path) -> Result<Vec<String>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(Vec::new());
    };
    let file = entry.lock().expect("file pool mutex");
    Ok(file.file.root().datasets().unwrap_or_default())
}

/// Number of logical rows of a dataset (shape only, no data read).
///
/// Returns `None` when the file or dataset does not exist.
pub fn dataset_nrows(
    path: &Path,
    dataset: &str,
    expected_ncol: Option<usize>,
) -> Result<Option<usize>> {
    let Some(entry) = cached_file(path)? else {
        return Ok(None);
    };
    let mut file = entry.lock().expect("file pool mutex");
    let Some(ds) = file.cached_ds(dataset) else {
        return Ok(None);
    };
    let shape = ds.shape()?;
    if shape.len() != 2 {
        return Ok(Some(shape.iter().map(|&d| d as usize).product()));
    }
    let dims = [shape[0] as usize, shape[1] as usize];
    Ok(Some(match resolve_orientation(dims, expected_ncol)? {
        Orientation::ColumnsMajor => dims[1],
        Orientation::RowsMajor => dims[0],
    }))
}

/// Resolve `file/dataset` presence.
pub fn has_dataset(path: &Path, dataset: &str) -> bool {
    let Ok(Some(entry)) = cached_file(path) else {
        return false;
    };
    let mut file = entry.lock().expect("file pool mutex");
    file.cached_ds(dataset).is_some()
}

/// Canonical names for the file and dataset holding one trixel's data.
///
/// Trixel ids are **1-based**; datasets are grouped `ncat_in_file` per file:
/// `htm_%06d` datasets inside `<base>_htm_%06d.hdf5` files, matching
/// `script.get_file_dataset_from_trixel_id`.
pub fn trixel_file_and_dataset(
    base: &str,
    trixel_id_1based: usize,
    ncat_in_file: usize,
) -> (PathBuf, String) {
    let file_id = trixel_id_1based / ncat_in_file * ncat_in_file;
    (
        PathBuf::from(format!("{base}_htm_{file_id:06}.hdf5")),
        format!("htm_{trixel_id_1based:06}"),
    )
}
