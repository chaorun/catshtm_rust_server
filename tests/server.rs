//! Integration tests for the HTTP routes (tower `oneshot`, no open port).

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;

use catshtm_server::{build_router, build_state, CatalogEntry, ServerConfig, ServiceSection};

fn data_root() -> PathBuf {
    // Fixture resolution order: `$CATA_FIXTURES`, the sibling development
    // tree (`../catshtm-rs/fixtures`), then a repo-internal
    // `catshtm-fixtures/` — a bare clone skips the integration tests softly.
    if let Some(p) = std::env::var_os("CATA_FIXTURES") {
        return PathBuf::from(p);
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.join("../catshtm-rs/fixtures/data")
}

fn fixtures_present() -> bool {
    data_root().join("SYNTH/SYNTH_htm.hdf5").exists()
}

fn state_from_or_skip(cfg: ServerConfig) -> Option<catshtm_server::AppState> {
    if !fixtures_present() {
        eprintln!("skip: fixtures not found (set CATA_FIXTURES or provide ../catshtm-rs)");
        return None;
    }
    Some(build_state(cfg, None).expect("state"))
}

fn test_config() -> ServerConfig {
    ServerConfig {
        service: ServiceSection {
            listen: "127.0.0.1:0".to_string(),
            max_results: -1,
            max_response_megabytes: -1,
            max_radius_deg: 5.0,
            concurrency: None,
            cache_pool_gib: None,
            cache_decoded_gib: None,
        },
        catalog: vec![CatalogEntry {
            name: "synth".to_string(),
            root: data_root(),
            dir: Some("SYNTH".to_string()),
            base: Some("SYNTH".to_string()),
            preload_index: true,
        }],
    }
}

async fn request(app: Router, path: &str, method: &str, body: Option<String>) -> (StatusCode, String) {
    let builder = match method {
        "POST" => Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.unwrap_or_default()))
            .unwrap(),
        _ => Request::builder().method("GET").uri(path).body(Body::empty()).unwrap(),
    };
    let resp = app.oneshot(builder).await.expect("oneshot");
    let code = resp.status();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec())
        .expect("utf8");
    (code, text)
}

#[tokio::test]
async fn healthz_and_catalogs() {
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);

    let (code, body) = request(app.clone(), "/healthz", "GET", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body.contains("\"catalogs\":1"), "{body}");

    let (code, body) = request(app, "/catalogs", "GET", None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body.contains("\"name\":\"synth\""), "{body}");
    assert!(body.contains("\"trixels\":"), "{body}");
}

#[tokio::test]
async fn catalogue_csv_matches_core() {
    // Query picked from fixtures/queries.csv (300 arcsec = 0.083333.. deg,
    // i.e. radius=0.083333333333333333 with units=deg) around (0.05, 0.02) rad.
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);

    let (code, body) = request(
        app,
        "/catalogue/synth?ra=2.8647889756541162&dec=1.1459155907645238&radius=0.083333333333333333&units=deg",
        "GET",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let lines: Vec<&str> = body.lines().collect();
    // header comment + column-name row
    let first = lines[0];
    assert!(first.starts_with("# query"), "{first}");
    assert_eq!(lines[1], "RA,Dec,Mag,Err,Id", "colnames: {}", lines[1]);
    // 5 sources inside the 300" cone, same rows the CLI prints.  With no
    // caps configured there must be NO truncation marker.
    assert_eq!(lines.len(), 2 + 5, "lines: {}", lines.len());
    assert!(!body.contains("# truncated"), "no caps → no truncation");
    let data0 = lines[2];
    assert!(data0.starts_with("0.05107846870981815"), "{data0}");
}

#[tokio::test]
async fn catalogue_request_limit_truncates_rows() {
    // 300" cone holds 5 rows; an explicit limit=2 cuts at 2 complete rows
    // and marks the cause.
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);
    let (code, body) = request(
        app,
        "/catalogue/synth?ra=2.8647889756541162&dec=1.1459155907645238&radius=0.083333333333333333&units=deg&limit=2",
        "GET",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2 + 2 + 1, "2 data rows + truncation note: {body}");
    assert!(body.contains("# truncated: max_results"), "{body}");
}

#[tokio::test]
async fn catalogue_toml_max_results_truncates_rows() {
    // TOML max_results = 2 caps the same 5-row cone at 2 rows.
    let mut cfg = test_config();
    cfg.service.max_results = 2;
    let Some(state) = state_from_or_skip(cfg) else { return; };
    let app = build_router(state);
    let (code, body) = request(
        app,
        "/catalogue/synth?ra=2.8647889756541162&dec=1.1459155907645238&radius=0.083333333333333333&units=deg",
        "GET",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2 + 2 + 1, "2 data rows + truncation note: {body}");
    assert!(body.contains("# truncated: max_results"), "{body}");
}

#[tokio::test]
async fn catalogue_30arcsec_is_empty() {
    // 30 arcsec = 0.008333.. deg around (0.05, 0.02): the nearest synthetic
    // source sits 233" away, so an empty result is the *correct* answer.
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);
    let (code, body) = request(
        app,
        "/catalogue/synth?ra=2.8647889756541162&dec=1.1459155907645238&radius=0.008333333333333333&units=deg",
        "GET",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "empty result: {body}");
}

#[tokio::test]
async fn catalogue_unknown_catalog_404() {
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);
    let (code, _body) = request(app, "/catalogue/nope?ra=1&dec=1&radius=1", "GET", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn catalogue_radius_cap_422() {
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);
    let (code, _body) = request(app, "/catalogue/synth?ra=1&dec=1&radius=10", "GET", None).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn catalogue_dec_validation_400() {
    let Some(state) = state_from_or_skip(test_config()) else { return; };
    let app = build_router(state);
    let (code, _body) = request(app, "/catalogue/synth?ra=1&dec=99&radius=1", "GET", None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn xmatch_csv_flow() {
    // Two catalogs must share one root: point both entries at the fixtures.
    let mut cfg = test_config();
    cfg.catalog.push(CatalogEntry {
        name: "synth2".to_string(),
        root: data_root(),
        dir: Some("SYNTH2".to_string()),
        base: Some("SYNTH2".to_string()),
        preload_index: true,
    });
    let Some(state) = state_from_or_skip(cfg) else { return; };
    let app = build_router(state);

    let (code, body) = request(
        app,
        "/xmatch",
        "POST",
        Some(r#"{"a":"synth","b":"synth2","radius":2.0,"units":"arcsec"}"#.to_string()),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    // header comment + row header + matched rows (3200)
    let lines: Vec<&str> = body.lines().collect();
    let rowhdr = lines[1];
    assert!(rowhdr.contains("synth2:Id"), "xmatch header: {rowhdr}");
    assert_eq!(lines.len(), 2 + 3200, "{}", lines.len());
}
