//! Core-level test of the streaming iterator (parity with `cone_search`).

use std::path::PathBuf;

use catshtm::Catalog;

#[test]
fn cone_search_iter_matches_cone_search() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../catshtm-rs/fixtures/data");
    let cat = Catalog::open(root, "SYNTH");
    let opts = ConeSearchOptions::default(); // RadiusUnits = arcsec
    let full = cat.cone_search(0.05, 0.02, 300.0, &opts).unwrap();

    let mut rows = 0usize;
    let mut joined = catshtm::io::Table::new();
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

use catshtm::catalog::ConeSearchOptions;
