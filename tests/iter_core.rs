//! Core-level test of the streaming iterator (parity with `cone_search`).
//!
//! Soft-skips when the synthetic fixtures are absent (bare clone of this
//! repo).  Fixture resolution order: `$CATA_FIXTURES`, then the sibling
//! development tree (`../catshtm-rs/fixtures`), then a repo-internal
//! `catshtm-fixtures/` directory.

use std::path::PathBuf;

use catshtm_server::{Catalog, ConeSearchOptions};

fn fixture_root() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CATA_FIXTURES") {
        return Some(PathBuf::from(p));
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    [
        manifest.join("../catshtm-rs/fixtures"),
        manifest.join("catshtm-fixtures"),
    ]
    .into_iter()
    .find(|cand| cand.join("data/SYNTH/SYNTH_htm.hdf5").exists())
}

#[test]
fn cone_search_iter_matches_cone_search() {
    let Some(base) = fixture_root() else {
        eprintln!("skip: fixtures not found (set CATA_FIXTURES or provide ../catshtm-rs)");
        return;
    };
    let root = base.join("data");
    let cat = Catalog::open(root, "SYNTH");
    let opts = ConeSearchOptions::default(); // RadiusUnits = arcsec
    let full = cat.cone_search(0.05, 0.02, 300.0, &opts).unwrap();

    let mut rows = 0usize;
    let mut joined = catshtm_server::Table::new();
    for chunk in cat.cone_search_iter(0.05, 0.02, 300.0, &opts).unwrap() {
        let t = chunk.unwrap();
        rows += t.nrows();
        joined.append_rows(&t);
    }
    assert_eq!(rows, full.nrows(), "row counts must match");
    assert_eq!(joined.nrows(), full.nrows());
    for c in 0..full.ncols() {
        let a = full.real(c).unwrap();
        let b = joined.real(c).unwrap();
        assert_eq!(a, b, "column {c} must be byte-identical");
    }
    assert_eq!(full.csv_row(0), joined.csv_row(0));
}
