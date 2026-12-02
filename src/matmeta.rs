//! Column metadata (`<Cat>_htmColCell.mat`).
//!
//! The metadata file holds two MATLAB cell arrays of strings, `ColCell`
//! (column names) and `ColUnits` (column units). Both containers appear in the
//! wild: v5/v7 (binary, possibly compressed) and v7.3 (HDF5-based).  The
//! Python `catsHTM` tries `scipy.io.loadmat` first and falls back to
//! `hdf5storage`; here the format is detected by the file signature.

use std::path::Path;

use consus_mat::model::MatArray;
use hdf5_pure::{File, Object};

use crate::error::{Error, Result};

/// Column names and units of one catalog.
#[derive(Debug, Clone, Default)]
pub struct ColMeta {
    /// Column names, in catalog order.
    pub names: Vec<String>,
    /// Column units, in catalog order; empty units are represented as `" "`,
    /// mirroring the Python `catsHTM` behavior.
    pub units: Vec<String>,
}

impl ColMeta {
    /// Number of catalog columns.
    pub fn ncols(&self) -> usize {
        self.names.len()
    }
}

/// Load `<Cat>_htmColCell.mat` metadata (v5/v7 or v7.3).
pub fn load_colcell(path: &Path) -> Result<ColMeta> {
    if !path.exists() {
        return Err(Error::FileNotFound(path.to_path_buf()));
    }
    let bytes = std::fs::read(path)?;
    if is_hdf5_container(&bytes) {
        load_colcell_v73(path)
    } else {
        load_colcell_v5(&bytes, path)
    }
}

/// MATLAB v7.3 files carry a 512-byte text userblock; the HDF5 signature is
/// then at offset 512.  Plain HDF5 files start with the signature.
fn is_hdf5_container(bytes: &[u8]) -> bool {
    const MAGIC: &[u8] = b"\x89HDF\r\n\x1a\n";
    (bytes.len() >= 8 && &bytes[..8] == MAGIC) || (bytes.len() >= 520 && &bytes[512..520] == MAGIC)
}

fn load_colcell_v5(bytes: &[u8], path: &Path) -> Result<ColMeta> {
    let mat = consus_mat::loadmat_bytes(bytes)?;
    let names = find_strings(&mat.variables, "ColCell", path)?;
    let units_raw = find_strings(&mat.variables, "ColUnits", path)?;
    Ok(finish_meta(names, units_raw))
}

fn load_colcell_v73(path: &Path) -> Result<ColMeta> {
    let file = File::open(path)?;
    let names = read_cell_strings(&file, "ColCell", path)?;
    let units_raw = read_cell_strings(&file, "ColUnits", path)?;
    Ok(finish_meta(names, units_raw))
}

fn finish_meta(names: Vec<String>, units_raw: Vec<String>) -> ColMeta {
    // Empty unit cells map to a single space, like the Python implementation.
    let units: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, _)| match units_raw.get(i) {
            Some(u) if !u.is_empty() => u.clone(),
            _ => String::from(" "),
        })
        .collect();
    ColMeta { names, units }
}

/// Read a MATLAB cell array of strings from a v7.3 (HDF5) file.
///
/// Cell members are stored as HDF5 object references into the hidden
/// `#refs#` group; each referenced object holds one character array.
fn read_cell_strings(file: &File, name: &str, path: &Path) -> Result<Vec<String>> {
    let ds = file.dataset(name).map_err(|_| Error::VariableNotFound {
        file: path.to_path_buf(),
        variable: name.to_string(),
    })?;
    // A plain string dataset is accepted as-is (non-MATLAB-written files).
    if let Ok(strings) = ds.read_string() {
        return Ok(strings);
    }
    let objects = ds.dereference().map_err(|e| {
        Error::context(
            "mat v7.3",
            format!("cannot dereference cell array `{name}`: {e}"),
        )
    })?;
    Ok(objects
        .into_iter()
        .map(|obj| match obj {
            Object::Dataset(ds) => read_char_dataset(&ds),
            // Empty `struct([])` placeholders and anything unexpected.
            _ => String::new(),
        })
        .collect())
}

fn read_char_dataset(ds: &hdf5_pure::Dataset) -> String {
    let clean = |s: String| {
        // Drop NULs and other control characters (some producers encode empty
        // cells as tiny integer placeholder arrays), then trailing blanks.
        s.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    if let Ok(strings) = ds.read_string() {
        return strings.join("");
    }
    if let Ok(strings) = ds.read_vlen_strings(Default::default()) {
        return strings.join("");
    }
    // MATLAB character arrays are stored as unsigned 16-bit code units.
    if let Ok(units) = ds.read_u16() {
        return clean(
            units
                .iter()
                .filter_map(|&u| char::from_u32(u as u32))
                .collect(),
        );
    }
    if let Ok(v) = ds.read_u8() {
        return clean(String::from_utf8_lossy(&v).to_string());
    }
    if let Ok(units) = ds.read_u32() {
        return clean(units.iter().filter_map(|&u| char::from_u32(u)).collect());
    }
    String::new()
}

fn find_strings(variables: &[(String, MatArray)], name: &str, path: &Path) -> Result<Vec<String>> {
    let value = variables
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v)
        .ok_or_else(|| Error::VariableNotFound {
            file: path.to_path_buf(),
            variable: name.to_string(),
        })?;
    match value {
        MatArray::Cell(cell) => Ok(cell.cells().iter().map(cell_string).collect()),
        MatArray::Char(ch) => Ok(vec![ch.data().to_string()]),
        other => Err(Error::VariableNotFound {
            file: path.to_path_buf(),
            variable: format!("{name} (unexpected type {other:?})"),
        }),
    }
}

fn cell_string(value: &MatArray) -> String {
    match value {
        MatArray::Char(ch) => ch.data().to_string(),
        // Empty cells hold 0-element numeric/logical arrays.
        MatArray::Numeric(_) | MatArray::Logical(_) | MatArray::Sparse(_) => String::new(),
        MatArray::Cell(cell) => cell.cells().first().map(cell_string).unwrap_or_default(),
        MatArray::Struct(_) => String::new(),
    }
}
