# Engine regression suite — 引擎级回归套件

Drives the **`catshtm_query`** static CLI (the catshtm core itself) directly
against the DB data directory.  **No HTTP, no server process** — the numbers
anchor the core read / cone-filter / serialise path that every endpoint is
built on.

驱动 **`catshtm_query`** 静态 CLI 直查 DB 数据目录。不经任何 HTTP/服务进程
——这套数字锚定的是端点底下的核心读路径。

## Usage — 用法

```bash
BUILD_BASELINE=1 ~/miniconda3/bin/python3 engine_regression.py   # record
~/miniconda3/bin/python3 engine_regression.py                    # assert
```

Requires: `catshtm_query` (musl binary, same directory), python3 with
`json` (stdlib only), read access to `/data/pgdisk5/catsHTM`.

## Scope — 范围

1. **Catalog probes**(4 tables,120″ at a reference field):nrows anchor.
2. **GAIADR4 galactic-latitude matrix**(28 independent sky regions,
   4 latitudes × 7 radii, same regions as the README U.2 matrix):
   nrows anchor + single-threaded engine time (informational).

## Anchor semantics — 锚语义

* **`nrows` is HARD** — the number of surviving sources is fully determined
  by the data; any change in the read/filter path shows up here.
* **`elapsed_s` is informational** — the CLI is single-threaded; the HTTP
  service (4 workers) serves the same queries measurably faster.  Latency
  regressions in the service layer are covered by the HTTP-side tests and
  the README validation matrix, not here.

## Out of scope — 范围外

* `ps1strm`:its `class` column is text; the `catshtm_query` recarray JSON
  channel has no numpy mapping for string fields.  The table is served
  (and verified) through `/catalogue` and the ASU endpoint, where CSV
  handles text natively.
* SCAMP end-to-end:covered by `SCAMP_HOWTO.md` (needs the HTTP endpoint
  listening; acceptance numbers 2333 / 2490 recorded there).
* HTTP-side endpoint tests:already locked by `tests/server.rs`
  (tower `oneshot`) and the README validation numbers.
