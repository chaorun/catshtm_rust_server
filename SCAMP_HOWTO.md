# SCAMP GAIA-DR4 支持改造指南(HOWTO)

> 适用对象:SCAMP **2.13.x**(astromatic)。**SCAMP ≥ 2.15.1dev 已内置
> GAIA-DR4 档,无需本 patch**——2026-12 实测:2.15.1dev +
> `-ASTREF_CATALOG GAIA-DR4` 对 ASU 兼容端点(`str.nddc.pmo.ac.cn`,
> PMO 数据发布服务)直接跑通,5559 个 DR4 参考星、astrometric 解算
> σ≈0.10″、All done 3s。
> 适用对象:SCAMP(astromatic)2.13.x;目标:让 SCAMP 以
> `ASTREF_CATALOG GAIA-DR4` 直接消费 **本地 catsHTM 后端**(catshtm_server
> 的 ASU/VizieR 端点),同时修复 SCAMP 自身一个影响所有 GAIA 后表的
> 列游标缺陷。
>
> 参考实现:本仓库 `scamp_dr4_epoch_fix.patch`(45 行,基于
> scamp-master,2025-01 版);已实测:`AstromNDets_Reference = 2490`、
> QUERY_STATUS OK、exit 0(检测源 = SCAMP 自带 `tests/extra/` 的 4 个
> MegaCam LDAC,`REF_SERVER` 指向 catshtm_server)。

## 1. 背景:两个事实

1. **SCAMP 内置 VizieR 客户端按"档"硬编码**(`src/astrefcat.c`):
   每个档定义 `-source=<VizieR 表名>`、16 列 `-out=` 列清单、星等档
   列表与解析列序。2.13.1 的档表止于 `GAIA-DR3` 与 `PANSTARRS-1`,
   **没有 GAIA-DR4**。
2. **SCAMP 的 GAIA-DR3 消费分支有一个列游标缺陷**(`astrefcat.c`
   `case ASTREFCAT_GAIADR2/GAIAEDR3/GAIADR3` 块):

```c
epoch = (refcat==ASTREFCAT_GAIADR3) ? GAIA_DR3_EPOCH : atof(cols[cindex++]);
```

   DR3 分支用常数给 `epoch` 时**不推进 `cindex`**,而 VizieR/我们的端点
   都会如实输出 `-out=` 里请求的 Epoch 列——于是其后每一列
   (pmRA/pmDE/e_pmRA/e_pmDE/Gmag/…)在 SCAMP 眼里都**左移一列**:
   astrometry(只用前 5 列位置)不受影响,但 **SOLVE_PHOTOM 的光度链
   会吃到错位的星等**。本 patch 把 epoch 统一改为**按列读取**
   (`epoch = atof(cols[cindex++])`,各表自带真值历元),缺陷随之消除。

## 2. Patch 内容(共三处)

| 文件 | 位置 | 改动 |
|---|---|---|
| `src/astrefcat.h` | 枚举 `astrefenum` | `ASTREFCAT_GAIADR3` 之后插入 `ASTREFCAT_GAIADR4,` |
| `src/astrefcat.h` | `#define GAIA_DR3_EPOCH 2016.0` | 之后加 `#define GAIA_DR4_EPOCH 2017.5` |
| `src/preflist.h` | `ASTREF_CATALOG` 的关键字表(注意**顺序必须与枚举一致**) | `"GAIA-DR3",` 后插入 `"GAIA-DR4",`(注释行同步) |
| `src/astrefcat.c` | 参考档表(2.13.1 里 GAIA-DR3 条目之后) | 新档表项(见下) |
| `src/astrefcat.c` | `case ASTREFCAT_GAIADR2/GAIAEDR3/GAIADR3` 组 | **组里加 `case ASTREFCAT_GAIADR4:`**;epoch 行的 ternary **整体替换**为 `epoch = atof(cols[cindex++]);` |

新档表项(照抄自 patch):

```c
{"GAIA-DR4", "I/355/gaiadr4", {"Dup", "RA_ICRS","DE_ICRS","e_RA_ICRS","e_DE_ICRS",
		"Epoch","pmRA","pmDE","e_pmRA","e_pmDE",
		"Gmag","e_Gmag","BPmag","e_BPmag","RPmag","e_RPmag",""},
	{"Gmag", "BPmag","RPmag",""},
	{"G", "BP", "RP", ""},
	3, 0},
```

要点:`-source` 名 = **`I/355/gaiadr4`**(SCAMP 将原样发出);
`-out` 列序 = SCAMP 解析顺序,后端必须按此顺序输出;
星等档 = G/BP/RP 三档(`ASTREF_BAND DEFAULT` 时取 `Gmag` 构造
`Gmag=<lo>..<hi>` 过滤参数)。

## 3. 打 Patch 与编译

```sh
# 在 scamp 源码根目录(astrefcat.c 所在的上一层)
patch -p1 < /path/to/catshtm_rust_server/scamp_dr4_epoch_fix.patch

./autogen.sh                 # 需要 autoconf/automake/libtool
./configure --prefix=/opt \
  --enable-openblas \
  --with-openblas-libdir=<OpenBLAS 库目录> --with-openblas-incdir=<OpenBLAS 头目录> \
  --with-fftw-libdir=<FFTW 库目录>     --with-fftw-incdir=<FFTW 头目录>
make -j
```

macOS(Homebrew,已实测)参数示例:`/opt` = astromatic 前缀
(cfitsio 等)、`/opt/homebrew/opt/openblas`、`/opt/homebrew/opt/fftw`
、`/opt/homebrew/opt/plplot`;curl 用系统的 `/usr/lib/libcurl.4.dylib`。
若新编译的二进制把 libcurl 链成了 `@rpath`,纠正一次:

```sh
install_name_tool -change @rpath/libcurl.4.dylib /usr/lib/libcurl.4.dylib src/scamp
```

注意 SCAMP **不链接 cfitsio**(`src/fits` 是自带的 FITS 实现)。Linux
上对应包名:`libopenblas-dev`(或 ATLAS)、`libfftw3-dev`、`libcurl4-openssl-dev`;
autoconf/automake/libtool。

## 4. 服务端配套(catshtm_server)

SCAMP 会向 `REF_SERVER` 发出:

```
GET /viz-bin/asu-tsv?&-mime=csv&-source=I/355/gaiadr4&-out.max=100000000
   &-out.meta=&Gmag=<lo>..<hi>&-c=<ra>,%2b<dec>&-c.rd=<deg>
   &-out=Dup,RA_ICRS,DE_ICRS,e_RA_ICRS,e_DE_ICRS,Epoch,pmRA,pmDE,
          e_pmRA,e_pmDE,Gmag,e_Gmag,BPmag,e_BPmag,RPmag,e_RPmag
```

catshtm_server 的响应由 `vizier.toml` 的 `[[vizier_spec]]` 驱动,关键项:

```toml
[[vizier_spec]]
catalog    = "gaiadr4"          # server.toml [[catalog]] 的注册名
table_name = "I/355/gaiadr4"    # SCAMP 以 -source=该名寻址
col_ra     = 0                  # 本地表的赤经列(rad)
col_dec    = 1                  # 赤纬列(rad)

[[vizier_spec.columns]]
vizier  = "Dup"
local   = "duplicated_source"   # 本表缺失 → 按下述 constant 填充
constant = 0

[[vizier_spec.columns]]
vizier  = "RA_ICRS"
local   = "RA"
format  = { precision = 11, width = 15, zero_pad = true,
            scale = 57.29577951308232, type_row_width = 15 }   # rad→deg

[[vizier_spec.columns]]
vizier  = "Epoch"
local   = "Epoch"               # 有真列时读真值;缺失时:
constant = 2016.0               # ← 由本文件控制,不写死在代码
```

### 引擎规则(常量列)

* 本地列**存在** → 永远输出真实列值(常量/空白只在缺列时兜底);
* 缺列且声明了 `constant = <数>` → 输出该常量(经同一格式管道:
  precision/width/缩放/正号全部生效);
* 缺列且未声明 → 空白占位(宽度按 `blank_width`)。
* **过滤/排序列**(`name=lo..hi`、`-sort`)缺列 → `#ERROR`(绝不静默弱选)。

数值全部来自 `vizier.toml` —— **代码里没有任何写死的字段值**。
Gaia DR4 即最终发布,不会再有后续历元档;本机制未来通用的场景是
**其他目录/内部修订表的接入**(仍是:SCAMP 侧按本指南加一档 +
`vizier.toml` 加一段,两处编辑)。

## 5. 运行与验收

```sh
# 检测目录任意(LDAC .cat);ASTREF_SERVER 指向 catshtm_server:
scamp -c <conf> <detection cats...>      # conf 里两行:
#   ASTREF_CATALOG  GAIA-DR4
#   REF_SERVER      <catshtm_server 的 host:port>
```

验收判据(实测参考值,官方 MegaCam 样例):

* SCAMP 输出 `Querying <REF_SERVER> for GAIA-DR4 astrometric reference stars...`
* XML(`WRITE_XML Y`)`FGroups` 表 `AstromNDets_Reference > 0`
  (我们的实测:**2490**,HighSN 2108);`QUERY_STATUS = OK`;exit 0
* 参考弥散量级:σ_Reference ≈ 0.09″(历元 2017.5 外推的合理代价)

## 6. 已知事项

* 上游游标缺陷影响 2.13.1 全部 GAIA-DR2/EDR3/DR3 档的
  `SOLVE_PHOTOM`(astrometry 不受影响);本 patch 一并修复,可单独
  上报 astromatic/scamp。
* catshtm_server 端 SCAMP 的历史兼容入口:
  `I/345/gaia2` → `gaia_gspc` 表、`I/355/gaiadr3` → `gaiadr3` 表、
  `I/355/gaiadr4` → `gaiadr4` 表(`vizier.toml` 以 `table_name` 寻址)。
* gaiadr4 列结构(30 列,混合精度)与读路径(chunked + deflate)由
  `GAIADR4_build_report.json` 记录;catshtm_server 已内置该格式的
  解压与混合 dtype 解码,无需额外配置。

—— catshtm_rust_server 项目,2026-12
