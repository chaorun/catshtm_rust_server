# catshtm_rust_server
国内云盘的星表来源可以参考https://github.com/chaorun/catsHTM/blob/master/CATALOGUES.md
HTTP service over [catsHTM](https://webhome.weizmann.ac.il/home/eofek/matlab/doc/catsHTM_Content.html)
large catalogs (HDF5/HTM format): TOML-configured multi-catalog cone search,
cross-matching, trixel access — **pure streaming CSV**, built on the `catshtm`
rust crate.

基于 [catsHTM](https://webhome.weizmann.ac.il/home/eofek/matlab/doc/catsHTM_Content.html)
大数据表层(HDF5/HTM)的 HTTP 服务:由 TOML 配置声明多星表,提供锥检索、
交叉匹配、trixel 读取——**纯流式 CSV**,构建于 `catshtm` rust crate 之上。

## Install — 安装

```sh
cargo build --release
# binary: target/release/catshtm_server        二进制:target/release/catshtm_server
```

Requires the rust toolchain and the sibling core checkout
(`../catshtm-rs`, with its `fixtures/` used by the integration tests).

需要 Rust 工具链与同级的 core 检出(`../catshtm-rs`,其 `fixtures/` 被集成测试使用)。

## Configure — 配置(`server.toml` + `vizier.toml`)

```toml
[service]
listen = "127.0.0.1:8080"     # bind localhost by default  默认仅本机
max_results = -1              # -1 = no cap (scientific default); N >= 0 = row limit
                              # -1 = 不截断(科学默认);N >= 0 = 行数上限
max_response_megabytes = -1   # -1 = no cap; N >= 0 = raw-body cap in SI MB (row-aligned)
                              # -1 = 不截断;N >= 0 = 响应原始体积上限(SI MB,行边界对齐)
max_radius_deg = 5.0          # cap on the query radius (degrees)  检索半径上限(度)
concurrency = 4               # parallel workers per cone query  每次锥查的并行 worker

# cache budgets — GiB, optional; defaults = the historically validated
# behaviour (1.5 GB file pool / 0.3 GB decoded cache).  Raise explicitly on
# big-memory hosts: pool covers whole-HDF5-file memory states (GAIADR4 =
# 183 GB), decoded is the layer that makes repeat queries millisecond-fast.
# 缓存预算(GiB,可选;默认 = 已验证行为 1.5 GB 文件池 / 0.3 GB 解码缓存)。
# 大内存宿主显式调大:pool 覆盖整个 HDF5 文件的内存态(GAIADR4 = 183 GB),
# decoded 是让重复查询达到毫秒级的那一层。
# cache_pool_gib    = 200
# cache_decoded_gib = 60

[[catalog]]
name = "gaia_gspc"
root = "/data/nas/Catalogues/catsHTM"
dir = "GAIADR3GSPC"           # optional; defaults to name  可选,默认=name
base = "GAIADR3GSPC"          # optional; defaults to name  可选,默认=name

# ASU/VizieR specs live in the fixed companion file vizier.toml (one
# [[vizier_spec]] per catalog with its column mapping + header template;
# see SCAMP_HOWTO.md).  SCAMP clients address a spec by table_name.
# ASU/VizieR 规格在固定的伴生文件 vizier.toml(每星表一个 [[vizier_spec]],
# 列映射+表头模板;见 SCAMP_HOWTO.md)。SCAMP 以 table_name 寻址。
```

## Endpoints — 端点

```sh
./catshtm_server              # reads server.toml / vizier.toml from the cwd

curl http://127.0.0.1:8888/catalogs
# Cone search — one URL per served catalog:
# 锥检索 —— 每张在册星表一个地址:
curl "http://127.0.0.1:8888/catalogue/gaia_gspc?ra=0.1208&dec=0.000563&radius=0.25"   # Gaia GSP-Phot (2016.0)
curl "http://127.0.0.1:8888/catalogue/gaia_ref106?ra=0.1208&dec=0.000563&radius=0.25" # Gaia EDR3 subset
curl "http://127.0.0.1:8888/catalogue/gaiadr3?ra=0.1208&dec=0.000563&radius=0.25"     # Gaia DR3 main (2016.0)
curl "http://127.0.0.1:8888/catalogue/gaiadr4?ra=0.1208&dec=0.000563&radius=0.25"     # Gaia DR4 reduced (2017.5)
curl "http://127.0.0.1:8888/catalogue/ps1strm?ra=0.1208&dec=0.000563&radius=0.25"     # PS1 DR1 streaming subclass
#    ra/dec/radius default to degrees (units=arcsec|arcmin|deg|rad overrides)
#    ra/dec/radius 默认十进制度(units=arcsec|arcmin|deg|rad 可覆盖)
curl -X POST http://127.0.0.1:8888/xmatch \
     -H 'content-type: application/json' \
     -d '{"a":"gaiadr3","b":"ps1strm","radius":2.0,"units":"arcsec"}'
```

- Responses are **streaming chunked CSV**: a `#` query-comment line, the
  **column-name row**, then data — directly readable by
  `astropy.table.Table.read(..., format='csv')`.
- 响应为**流式分块 CSV**:`#` 查询注释行、**列名行**,随后数据,
  可被 `astropy.table.Table.read(..., format='csv')` 直接读取。
- Truncation, if configured (`max_results` / `max_response_megabytes`),
  cuts at a row boundary and emits `# truncated: <source>`; **-1 disables**.
  若配置了截断,按行边界切开并输出 `# truncated: <source>` 注释;**-1 关闭**。
- Data hosts without a Python workflow consume the service directly; the
  `catshtm_query` CLI lives in the core repo's `examples/`.
- 无 Python 工作流的数据宿主直接消费本服务;`catshtm_query` CLI 在
  core 仓库 `examples/` 中。

## ASU/VizieR endpoint (SCAMP) — ASU/VizieR 兼容端点(SCAMP)

`/viz-bin/asu-tsv` (alias `/asu-tsv`) serves local catsHTM catalogs through
the CDS VizieR ASU protocol that SCAMP and similar clients speak:

```
# SCAMP-native forms (ASTREF_CATALOG GAIA-DR2 / GAIA-DR3 / GAIA-DR4 with the
# patched SCAMP): the -source name selects the backend table:
# 三档表名(打过 patch 的 SCAMP 各档原样发出):
GET /viz-bin/asu-tsv?&-source=I/345/gaia2&-c=237.5749676,-33.8101377
    &-c.rd=0.22379426&Gmag=6.0..16.0&-out.max=100000000        # → gaia_gspc
GET /viz-bin/asu-tsv?&-source=I/355/gaiadr3&-c=…&-out.max=…    # → gaiadr3
GET /viz-bin/asu-tsv?&-source=I/355/gaiadr4&-c=…&-out.max=…    # → gaiadr4
```

* `-c` / `-c.rd` are degrees; `name=lo..hi` applies an **exclusive** numeric
  column filter (`name=value` an equality cut); `-sort=<column>` is an
  explicit sort (the reference PHP always sorts by `mag_g`; here it is
  opt-in); `-out.max` folds with the deployment `max_results`.
* The per-catalog column mapping, header template, and cell formatting live
  in a YAML spec (`[[vizier]]` in the server config; see
  `config/vizier/gaia_gspc.yaml`).  Output columns declared in the spec but
  absent from a given catalog release render as blank columns (stable
  layout); filter/sort columns that are missing yield `#ERROR`.
* The data rows reproduce the reference PHP formatting byte-for-byte
  (locked by unit tests); header lines keep the PHP structure with one
  benign difference: trailing whitespace is normalized to a single space.

`/viz-bin/asu-tsv`(别名 `/asu-tsv`)让本地 catsHTM 星表按 CDS VizieR 的 ASU
协议服务 SCAMP 类客户端:`-c`/`-c.rd` 单位为度;`列名=lo..hi` 为**开区间**
数值过滤(`列名=数值` 为等值;-90 哨兵/NaN 按参考实现的空白占位);
`-sort=<列>` 为显式排序(参考 PHP 恒按 mag_g,这里显式化);`-out.max` 与
部署 `max_results` 取 min。逐星表的列映射/表头模板/单元格格式由 YAML
规格驱动(server config 的 `[[vizier]]` 节;样例见
`config/vizier/gaia_gspc.yaml`)。规格声明但本星表缺失的输出列自动输出
为空白列(布局稳定);缺失的过滤/排序列返回 `#ERROR`。数据行与参考 PHP
逐字节一致(单测锁定);头文本结构相同,尾随空白归一为单个空格。

## Build / 构建

Single-crate distribution: the catshtm core sources live in `src/` alongside
the service code — a plain `make build` compiles this repo alone, with no
sibling dependency.  Cross-build the static Linux binary used on the data
hosts with `make musl` (equivalently, export
`CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld` before
`cargo build --release --target x86_64-unknown-linux-musl`).
Integration tests resolve their catalog fixtures from `$CATA_FIXTURES`, or
the sibling development tree when present, and soft-skip otherwise.

单 crate 发行:catshtm 核心源码与服务同在 `src/`,`make build` 单独构建本
仓库,不依赖任何同级目录。交叉构建部署用 Linux 静态二进制用 `make musl`
(等价:先 `export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld`
再 `cargo build --release --target x86_64-unknown-linux-musl`)。集成测试的
星表按 `$CATA_FIXTURES` 或同级开发树解析,缺失时软跳过。

## Security — 安全

Binds to localhost by default; all catalog paths come from the TOML
whitelist; radius/limit caps return 422, malformed parameters 400, unknown
catalogs 404; read-only file access; no credentials are stored or needed.
For public exposure front it with a reverse proxy (authentication is out of
scope for this intranet tool by design).

默认仅绑定本机;星表路径全部来自 TOML 白名单;radius/limit 超限返回 422、
参数非法 400、未知星表 404;文件只读打开;不存储任何凭据。若需公网暴露,
请前置反向代理(本内网工具的设计不含鉴权)。

## Validation — 验证

- 9 route/iter parity tests (tower `oneshot`; fixtures from `../catshtm-rs`)
- **Parallel `/catalogue` pipeline**: workers claim trixel chunks and drain in
  order — byte stream matches the serial pipeline (equivalence test locked);
  DB-host throughput (U.2 NVMe, 2.2 亿行 GSPC): hot 30" cone ≈ 530-660 req/s,
  900" 46→96 MB/s, 3° 16→20 MB/s, 5° 37 MB responses 26→29 MB/s
- 实测(本机 DB):9 个 NAS 星表(约 80 亿行)逐表冒烟全部 200;
  GAIA q0 900″ 流式 CSV 与引擎输出**位级一致**;xmatch 3200/3200 multiset 全等;
  1°/1.5° 六组 Python-fork 参考对拍全 PASS;480+ 压测请求零错误

### Measured cold-start matrix — GAIADR4(20 亿行,U.2 SSD 实测)

服务已启、查询天区首次访问(缓存/页缓存皆冷)的实测矩阵;
4 个银纬(b=0/30/60/85°,astropy gal→icrs)× 7 个半径,每(银纬,半径)
一个独立天区;`/catalogue/gaiadr4`,全量响应:

| 银纬 | 10′ | 15′ | 30′ | 1° | 2° | 3° | 5° |
|---|---|---|---|---|---|---|---|
| b=0(银道面)| 0.45 s / 3.5 MB | 0.49 s / 10.8 MB | 0.63 s / 38 MB | 0.64 s / 68 MB | 1.37 s / 269 MB | 6.09 s / 1.39 GB | **47.98 s / 12.9 GB** |
| b=30 | 1.51 s⁽¹⁾ / 0.6 MB | 0.03 s / 0.7 MB | 0.03 s / 2.4 MB | 0.10 s / 8.9 MB | 0.19 s / 41 MB | 0.63 s / 166 MB | 2.46 s / 619 MB |
| b=60 | 0.065 s / 0.12 MB | 0.008 s | 0.035 s | 0.054 s | 0.12 s | 0.29 s | 0.63 s / 158 MB |
| b=85(极冠)| **0.006 s / 91 KB** | 0.007 s | 0.013 s | 0.055 s | 0.115 s | 0.19 s | **0.40 s / 103 MB** |

⁽¹⁾ 首次触碰所在数据文件(open + 页缓存预热):固定开销 ~0.3–1.5 s,每文件集只发生一次。

**结论**:

* **吞吐恒定 ~200–270 MB/s,与银纬无关**(chunked deflate 解压 → 混合
  dtype 解码 → CSV 序列化 → 网络的一条流水线);银纬差异纯属**源密度
  的差异**(银道面 ≈125× 极冠:同 5° 锥 12.9 GB 对 103 MB)。
* **查询时长 ≈ 响应体量 ÷ 250 MB/s + 首触文件 ~1 s**。
* 银道面 5° 48 s 不是慢——是 9300 万行的 12.9 GB;建议此量级查询配合
  `-out` 列裁剪或更小半径。
* 20 亿行大表、chunked+deflate 存储、single/int64/uint8 混合 dtype 的
  直读路径全部由此矩阵覆盖(逐列数值已与 GSPC/GAIADR3 同源交叉验证:
  同 `source_id` 三历元版本链 2016.0 → 2017.5)。

### SCAMP 实走(打过补丁的 SCAMP 2.13.1,ASTREF_SERVER 指向本端点)

* `GAIA-DR3` 档:`AstromNDets_Reference = 2333`(HighSN 2057),
  σ_ref ≈ 0.083″,QUERY_STATUS OK,exit 0 —— 与部署于
  `172.20.2.20:80` 的 PHP+PostgreSQL 基线**逐位一致**(2330/2055,
  Δ0.13% 为两份 DR3 数据集的边缘差)。
* `GAIA-DR4` 档(patch 新增):`AstromNDets_Reference = 2490`
  (HighSN 2108)—— DR4 精度提升使有效参考多于 DR3。
* 同批检测源(官方 MegaCam LDAC 样例)三方对照:
  DR1-FILE 基线 1587 < DR3 2330/2333 < **DR4 2490**,σ 全部在
  官方判据线(<0.097″)内。
* **Cache budgets**(SCAMP 实走验证):`cache_pool_gib=300` /
  `cache_decoded_gib=60` on the big-memory host → GAIADR4 5° replay
  **0.713 → 0.177 s(663 MB/s)** and galactic-plane 5°(12.9 GB)
  **37.2 → 22.5 s(575 MB/s)**;VmRSS 30.4 GB resident, zero delta across
  replays.
* **Engine regression suite**(`scripts/regression/`):drives
  `catshtm_query` (static CLI) directly over the five catalogs and the
  28-point galactic-latitude matrix — nrows anchors, zero HTTP/service
  dependency (`762d666`).
