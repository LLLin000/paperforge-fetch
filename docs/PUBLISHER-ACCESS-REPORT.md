# 出版商适配、多格式合成与诚实性能报告（MegaSwarm v2 · 2026-12-18）

> 诚实口径说明：本报告严格区分 **确定性本地 Mock 基准（50 篇样本）** 与 **真实校园网 Live 矩阵（16 篇）**，严格区分 **Cold CLI Start (`cold_network`) / Warm Daemon (`warm_daemon`) / Cold Batch-50 / Local Reuse (`local_reuse`) / Warm Cache (`warm_cache`)**，绝不将热缓存冒充冷启动，绝不将未运行的实测标注为已通过。所有结果均基于本次重新编译的 `target/release/paperforge-fetch.exe`（`--release --features browser`，`28,153,856` 字节，0 warnings）实际跑出；原始 JSON 记录见 [benchmarks/honest-benchmark-results.json](../benchmarks/honest-benchmark-results.json)，复现脚本见 [benchmarks/run_benchmarks.py](../benchmarks/run_benchmarks.py)。
> 相关文档：[README.md](../README.md) · [INSTITUTIONAL-ACCESS.md](INSTITUTIONAL-ACCESS.md) · [PAPERFORGE-INTEGRATION.md](PAPERFORGE-INTEGRATION.md) · [SCANSCI-COMPARISON.md](SCANSCI-COMPARISON.md) · [PRODUCTIZATION-AUDIT.md](PRODUCTIZATION-AUDIT.md)

## 1. 测试环境与合规边界

- **操作系统 / 构建**：Windows (`win32`)；`cargo build --release --features browser`（`1m 09s`, 0 errors, 0 warnings）。
- **Live 矩阵网络环境**：浙江大学校园网直连（`PAPERFORGE_FETCH_INSTITUTION_ENABLED=1`）；本次 Live 矩阵**未配置** `OPENALEX_API_KEY`、`UNPAYWALL_EMAIL`、`ELSEVIER_API_KEY`、`WILEY_TDM_TOKEN`、`SPRINGER_API_KEY`，**未加载** WebVPN ticket，且关闭自动浏览器（`browser_enabled=false`）以测出无人工、无缓存的真实首跳表现。
- **合规边界**：不破解 CAPTCHA、Cloudflare/Akamai/DataDome WAF 或付费墙，不保存用户密码，不放松 PDF/JATS/HTML 标题、DOI 与正文完整度校验。遇到可合法解决的 SSO/MFA/人机验证时，仅返回结构化 `PendingManualAction`（`manual_solvable: true`）并通过**按出版商分组的 1-Shot 解锁队列**让用户单次完成认证；确认机构无订阅或仅为付费摘要页时（`NOT_ENTITLED` / `VERIFY_REJECTED`）直接拦截，0 次浏览器启动、0 垃圾文件落盘。

## 2. 出版商定向适配策略与校验增强（Publisher Policy Registry）

`src/providers/publishers.rs` 已覆盖 25+ 医疗临床及 STM 出版商与合法中文学术直连路由；核心 14 类出版商策略与本次实测如下：

| 出版商 | 路由优先级与针对性策略 | 登录 / 无订阅 / 校验拦截判定 | 本次 Live 矩阵实测（Cold CLI, 0 浏览器） |
|---|---|---|---|
| **Springer Nature / BMC / Nature** | 优先校园直连（`prefer_direct_over_webvpn=true`）+ 快速 PDF + `citation_pdf_url` + NCBI PMC JATS 回退 + 可选 `SPRINGER_API_KEY` TDM；WebVPN HTTP 406 仅标记该出版商 host 不走 WebVPN 并立即回退校园直连 | 406 出口封禁 → `WebVpnEgressBlocked` + direct fallback；SSO → `NEEDS_LOGIN` | 3/3 `FETCHED_INSTITUTION` (PDF)：3,972.8–8,632.6 ms，0 浏览器，0 unexpected |
| **Wiley** | OA/PMC 优先 → 可选 `WILEY_TDM_TOKEN` TDM → 直连/WebVPN 双路线 + 403 challenge 24h host 冷却 → 一次人工浏览器解锁 | 直连 403 challenge → `BLOCKED_BY_HOST`（`manual_solvable=true`）；`auto` 模式走 PMC JATS 成功 | `adhm` (`auto`): `FETCHED_OA` (JATS XML, 310,520 B, 4,123.6 ms)；`jor` (`direct`): `BLOCKED_BY_HOST` (1,507.1 ms, `manual_solvable=true`) |
| **Elsevier / ScienceDirect** | LinkingHub → ScienceDirect PII 映射；有 key 走 Article Retrieval API 并显式解析 `X-ELS-Status` 与 CPE（`EGRESS_NOT_INSTITUTIONAL` vs `NOT_ENTITLED`）；JS `Redirecting` / OAuth / 无会话 403 触发分组 1-Shot 解锁 | `X-ELS-Status: LIMITED TO FIRST PAGE` → `NOT_ENTITLED`（0 浏览器）；JS `Redirecting` / 403 → `BLOCKED_BY_HOST` / `NEEDS_LOGIN`（`manual_solvable=true`） | `10.1016/j.surge...`: `BLOCKED_BY_HOST` (3,298.3 ms, `manual_solvable=true`, 0 浏览器) |
| **SAGE** | 检测 TLS handshake EOF（`is_tls_handshake_eof`）归类 `NETWORK_ERROR`（不误写入 WAF 冷却）；403 challenge 归类 `BLOCKED_BY_HOST` 并提供一次浏览器解锁入口 | TLS EOF → `NETWORK_ERROR`；403 challenge → `BLOCKED_BY_HOST`（`manual_solvable=true`） | `10.1177/1941738112440957`: `BLOCKED_BY_HOST` (1,412.3 ms, `http_403_challenge`, `manual_solvable=true`) |
| **LWW / Wolters Kluwer** | HTML 提取优先显式 `Download PDF` 锚点，过滤 `Author-Document.pdf` / permissions / copyright 模板并记录 `template_pdf_filtered`；严格校验防错文件入库 | 模板 PDF 被校验层硬拒 (`VERIFY_REJECTED`) | `10.1097/jsa...`: `FETCHED_INSTITUTION` (PDF, 414,895 B, 6,084.8 ms, 0 浏览器) |
| **JBJS / Ovid** | DOI → Ovid 全文页 → PDF 链接提取 + 模板过滤 + 严格 DOI/标题校验 | 同 LWW 校验边界 | `10.2106/jbjs.i.00506`: `FETCHED_INSTITUTION` (PDF, 723,065 B, 6,558.4 ms, 0 浏览器) |
| **Bone & Joint** | 接受通过严格正文/标题/DOI 校验的 `<article>` / `.hlFld-Fulltext` / `.bjj-article__body` HTML 全文；**v2 校验加固**：剔除 `<nav>`/侧边栏/购买弹窗，拦截含 `"Purchase the article"` / `"Access this article for"` 的摘要+付费墙页面 | 缺正文或命中付费墙 teaser → `VERIFY_REJECTED` / `NOT_ENTITLED`，绝不将摘要页当作全文入库 | `10.1302/0301-620x...`: `VERIFY_REJECTED` (5,477.9 ms, 0 浏览器 — 目标页仅返回摘要与 £30 购买框，被诚实拦截) |
| **Taylor & Francis** | OA 优先 + 403 challenge 24h host 冷却 + direct/WebVPN 双路线 + 一次人工浏览器解锁 | 403 challenge → `BLOCKED_BY_HOST`（`manual_solvable=true`） | `10.1080/0963828...`: `BLOCKED_BY_HOST` (2,120.6 ms, `manual_solvable=true`) |
| **BMJ** | OA 优先 + 直连/WebVPN + 一次人工解锁（部分期刊由 ScienceDirect 托管，按最终落点 host 分类） | 无会话 403 → `BLOCKED_BY_HOST`（`manual_solvable=true`） | `10.1136/ard.53.6.367` (落点 ScienceDirect): `BLOCKED_BY_HOST` (3,070.0 ms, `manual_solvable=true`) |
| **RSNA Radiology** | OA 优先 + 403 challenge 24h host 冷却 + 一次人工浏览器解锁 | 403 challenge → `BLOCKED_BY_HOST`（`manual_solvable=true`） | `10.1148/rg.e23`: `BLOCKED_BY_HOST` (1,754.4 ms, `manual_solvable=true`) |
| **JOSPT** | OA 优先 + 403 challenge 24h host 冷却 + 一次人工浏览器解锁 | 403 challenge → `BLOCKED_BY_HOST`（`manual_solvable=true`） | `10.2519/jospt.2019.0611`: `BLOCKED_BY_HOST` (1,494.5 ms, `manual_solvable=true`) |
| **Oxford Academic** | OA 仓储优先（OpenAlex/Unpaywall），直连 OUP 403 challenge 冷却不反复撞墙 | OA 仓储命中直接成功；需 published version 时可一次人工解锁 | `10.1093/rheumatology/keg448` (`auto`): `FETCHED_OA` (PDF, 297,713 B, 2,868.3 ms, `oa:openalex`) |
| **MDPI** | OA/PMC 与直连 PDF 并行，校验通过后落盘 | 严格 PDF 校验 | `10.3390/ijms19030826`: `FETCHED_INSTITUTION` (PDF, 905,564 B, 3,583.6 ms, 0 浏览器) |
| **PMC / NCBI** | 识别 PMC PDF proof-of-work 页面（`pmc_pow_interstitial`），**绝不**触发全站 WAF 冷却；自动优先 `eutils efetch` JATS XML，仅缺少 `<body>` 时顺序回退 reader HTML，并支持自动合成排版精良的双栏全文 PDF | PoW HTML → `pmc_pow_interstitial` → JATS XML 回退 + 期刊级 PDF 合成 | Live `10.1002/adhm...` 触发 `pmc_pow_interstitial` 后自动回退 `oa:ncbi_pmc` JATS XML 成功（4,123.6 ms），合成 Tier B 17 页 PDF 仅耗时 27.9 ms |

## 3. 逐任务 Live 实测记录（Cold CLI，2026-12-18T02:48:10Z）

全部 16 个任务均为独立冷启动 CLI 进程（`cache_tier = cold_network`）、0 个浏览器启动、0 次人工操作：

| 任务 DOI | 出版商 | 模式 | 结果 | 格式 / 大小 | Wall 耗时 | Engine 耗时 | 路由 (`route_used`) | 浏览器打开 | 人工次数 | 可人工解决 | 预期外情况 (`unexpected_events`) |
|---|---|---|---|---|---:|---:|---|---:|---:|---|---|
| `10.1007/s11914-017-0384-x` | Springer Nature | direct | `FETCHED_INSTITUTION` | PDF / 4.31 MB | 8,632.6 ms | 8,585 ms | `institution:direct` | 0 | 0 | — | 0 |
| `10.1186/ar2723` | BMC / Springer | direct | `FETCHED_INSTITUTION` | PDF / 310 KB | 3,972.8 ms | 3,792 ms | `institution:direct` | 0 | 0 | — | 0 |
| `10.1038/boneres.2015.29` | Nature / Springer | direct | `FETCHED_INSTITUTION` | PDF / 1.54 MB | 5,811.3 ms | 5,715 ms | `institution:direct` | 0 | 0 | — | 0 |
| `10.1002/jor.24075` | Wiley | direct | `BLOCKED_BY_HOST` | — | 1,507.1 ms | 1,462 ms | — | 0 | 0 | **是** | 2 (`http_403_challenge`, `host_cooldown_hit`) |
| `10.1002/adhm.201400760` | Wiley / PMC | auto | `FETCHED_OA` | JATS XML / 311 KB | 4,123.6 ms | 4,077 ms | `oa:ncbi_pmc` | 0 | 0 | — | 4 (`pmc_pow_interstitial`, Wiley 403/cooldown) |
| `10.1016/j.surge.2017.04.004` | Elsevier | direct | `BLOCKED_BY_HOST` | — | 3,298.3 ms | 3,257 ms | — | 0 | 0 | **是** | 1 (`http_403_challenge: www.sciencedirect.com`) |
| `10.1177/1941738112440957` | SAGE | direct | `BLOCKED_BY_HOST` | — | 1,412.3 ms | 1,374 ms | — | 0 | 0 | **是** | 1 (`http_403_challenge: journals.sagepub.com`) |
| `10.1097/jsa.0b013e3181a3d625` | LWW | direct | `FETCHED_INSTITUTION` | PDF / 415 KB | 6,084.8 ms | 6,037 ms | `institution:direct` | 0 | 0 | — | 0 |
| `10.2106/jbjs.i.00506` | JBJS / Ovid | direct | `FETCHED_INSTITUTION` | PDF / 723 KB | 6,558.4 ms | 6,482 ms | `institution:direct` | 0 | 0 | — | 0 |
| `10.1302/0301-620x.91b12.22370` | Bone & Joint | direct | `VERIFY_REJECTED` | — | 5,477.9 ms | 5,419 ms | — | 0 | 0 | **否** | 1 (`verify_rejected: HTML does not contain a full article body`) |
| `10.1080/09638280701786864` | Taylor & Francis | direct | `BLOCKED_BY_HOST` | — | 2,120.6 ms | 2,082 ms | — | 0 | 0 | **是** | 2 (`http_403_challenge`, `host_cooldown_hit`) |
| `10.1136/ard.53.6.367` | BMJ | direct | `BLOCKED_BY_HOST` | — | 3,070.0 ms | 3,031 ms | — | 0 | 0 | **是** | 1 (`http_403_challenge: www.sciencedirect.com`) |
| `10.1148/rg.e23` | RSNA Radiology | direct | `BLOCKED_BY_HOST` | — | 1,754.4 ms | 1,695 ms | — | 0 | 0 | **是** | 1 (`http_403_challenge: pubs.rsna.org`) |
| `10.2519/jospt.2019.0611` | JOSPT | direct | `BLOCKED_BY_HOST` | — | 1,494.5 ms | 1,453 ms | — | 0 | 0 | **是** | 1 (`http_403_challenge: www.jospt.org`) |
| `10.1093/rheumatology/keg448` | Oxford Academic | auto | `FETCHED_OA` | PDF / 298 KB | 2,868.3 ms | 2,815 ms | `oa:openalex` | 0 | 0 | — | 1 (`http_403_challenge: academic.oup.com` 后 OA 仓储成功) |
| `10.3390/ijms19030826` | MDPI | direct | `FETCHED_INSTITUTION` | PDF / 906 KB | 3,583.6 ms | 3,534 ms | `institution:direct` | 0 | 0 | — | 0 |

**Live 矩阵汇总**：16 篇任务中 **8 篇自动成功**（7 PDF + 1 JATS XML，全部通过严格校验，0 浏览器启动）；**7 篇**挑战/无会话 403 均在 1.4–3.3 s 内快速失败并返回 `manual_solvable=true` 的唯一一次分组解锁入口；**1 篇**（Bone & Joint `10.1302/0301-620x.91b12.22370`）因无机构授权仅返回带 `£30.00` 购买框的摘要 HTML，被加固后的校验器诚实拒绝为 `VERIFY_REJECTED`（零假阳性水文入库）。

### Live 联邦检索与 JATS XML → 期刊级 PDF 合成实测

- **Live Federated Search**（`query: "rotator cuff tendon"`, `--oa --limit 10`）：Wall **3,153.8 ms** / Engine **3,124 ms**，返回 **10 篇**去重结果，**7/7 数据源健康**（OpenAlex、Crossref、PubMed、EuropePMC、arXiv、bioRxiv/medRxiv、Semantic Scholar）。
- **Live Journal-Typeset PDF Synthesis（`10.1002/adhm.201400760`, JATS XML → Lancet/NEJM 风格双栏 PDF）**：
  - **Tier B（纯 Rust `lopdf_pure_rust`）**：`257,385 bytes`，`17 pages`，`verified_ok: true`，渲染耗时 **27.9 ms**；经 [journal_preview_p1.png](../benchmarks/out/journal_preview_p1.png) 与 [journal_preview_p2.png](../benchmarks/out/journal_preview_p2.png) 视觉检查确认页眉刊名、摘要框、双栏排版、运行页眉与完整页脚（含未截断的 `PMCID: PMC4507442`）均无重叠或乱码。
  - **Tier A（无头 Chrome CDP `browser_print_to_pdf`）**：`471,590 bytes`，`16 pages`，`verified_ok: true`；经 [journal_preview_browser_p1.png](../benchmarks/out/journal_preview_browser_p1.png) 与 [journal_preview_browser_p2.png](../benchmarks/out/journal_preview_browser_p2.png) 视觉检查确认首字下沉、刊徽章、Booktabs 样式排版与单层干净页脚（`Verified Fulltext Edition` / `Page X of 16`）无双重重叠。

## 4. 诚实性能分层与 v1 → v2 对比（50 篇确定性本地 Mock）

| 性能分层 (`cache_tier`) | 场景说明 | v1 (n=20) | v2 (n=50, 本次实测) | v2 P95 / 均值或吞吐 |
|---|---|---:|---:|---|
| **Cold CLI Start** (`cold_network`) | 全新 CLI 进程 + 新建 SQLite + 本地 HTTP + PDF 完整校验 + 原子落盘（n=10） | p50 **53.86 ms** | p50 **70.09 ms** | p95 **88.00 ms** / mean 73.85 ms |
| **Warm Daemon (Sequential Cold Network)** (`warm_daemon`) | 常驻 daemon 串行拉取 50 篇未缓存 DOI（跨请求安全限流 + HTTP/2 池预热） | p50 **174.42 ms** | p50 **22.28 ms** (**7.8× 提速**) | p95 **59.63 ms** / mean 26.59 ms |
| **Cold Batch-50 (Parallel + 50-DOI Bulk Prefetch)** (`warm_daemon`) | 全新 daemon 并发批量拉取 50 篇未缓存 DOI（0 缓存命中, 0 浏览器） | 未单独实现 | 总耗时 **487.93 ms** | **102.5 papers/s** |
| **Warm Daemon Local Reuse** (`local_reuse`) | `reload_auth` 清空内存缓存后复用磁盘已校验 PDF（stat + SQLite WAL, n=50） | p50 **2.60 ms** | p50 **1.49 ms** | p95 **1.95 ms** / mean 1.48 ms |
| **Warm Daemon In-Memory Cache (Single)** (`warm_cache`) | 常驻 daemon 持久 TCP 命中内存索引（2s stat TTL, n=50） | p50 **0.64 ms** | p50 **0.30 ms** | p95 **0.70 ms** / mean 0.36 ms |
| **Warm Daemon In-Memory Cache (Batch)** (`warm_cache`) | 单次批量请求全部内存缓存命中（v1: batch-20; v2: batch-50 × 10 轮） | **~3,458 papers/s** | p50 **2.83 ms** | **17,655.4 papers/s** (p95 5.96 ms) |
| **Daemon Persistent TCP Ping** | 持久连接 JSONL `ping`（n=25） | p50 **0.051 ms** | p50 **0.079 ms** | p95 **0.311 ms** |

## 5. 自动化测试与真实 Chrome 冒烟验证结果

- `cargo test`（默认特性，含无条件导出的 `MockBrowserBackend`、UI SSE、FSM/MCP 与 format_adapter）：
  - **182 passed, 0 failed, 0 ignored**（0 warnings）：`lib` 147、`daemon` 5、`format_and_paperforge` 5、`integration` 6、`manual_unlock_and_lifecycle` 5、`publisher_strategies` 7、`search_and_input` 4、`state_machine_and_mcp` 3。
- `cargo test --features browser`（完整 Chromium/CDP 特性）：
  - **182 passed, 0 failed, 3 ignored**（0 warnings；3 个 `#[ignore]` 分别为 `browser::tests::smoke_real_chrome`、`browser::tests::smoke_real_chrome_pmc_pdf`、`smoke_real_chrome_one_shot_lifecycle`）。
- 真实 Chrome 生命周期冒烟测试本地运行（`cargo test --features browser --test manual_unlock_and_lifecycle smoke_real_chrome_one_shot_lifecycle -- --ignored --nocapture`）：
  - **1 passed, 0 failed**（实测关闭后 0 个残留 Chrome/Edge 孤儿进程）。其余 2 个真实外网 Chrome 测试保持 `#[ignore]`。
- 关键验收维度全覆盖：一次性人工解锁与 4-DOI 出版商分组级联（1 张解锁卡解锁全部排队同域论文，0 额外浏览器）；`MANUAL_TIMEOUT` 干净退出；`NOT_ENTITLED` 0 浏览器；50-DOI OpenAlex 单次批量元信息预取；全格式输入解析（含 `.xlsx` 与全角中文 DOI）与 4 种引文导出；JATS/HTML → `canonical.json` / `fulltext.md` / `blocks.raw.jsonl` / 期刊级 PDF 与 Clipper 双向对称性；Zotero 10+ 原始 MIME 与大写 `"DOI"`；`JobManager` 检查点断点续传与 13 工具 MCP JSON-RPC 2.0 服务。

## 6. 尚未在真实线上环境验证的项（如实声明）

1. **付费 TDM API Keys**：本次未提供真实 `OPENALEX_API_KEY`、`ELSEVIER_API_KEY`/`ELSEVIER_INSTTOKEN`、`WILEY_TDM_TOKEN`、`SPRINGER_API_KEY`；TDM 鉴权头、重定向剥离、CPE 与 `X-ELS-Status` 分类已通过本地 mock 测试验证，未在真实付费线上 TDM 端点实测。
2. **非 ZJU 高校真实网关 & 其余 2 个 `#[ignore]` Chrome 外网冒烟**：多学校 WRD / CARSI / EZproxy (`{host_dashed}` & `login?url=`) / custom 模板及 `cookies.txt` 导入均已通过确定性测试，但非 ZJU 校园真实网关需由对应高校用户环境实测；`browser::tests::smoke_real_chrome` 与 `smoke_real_chrome_pmc_pdf` 未在本次运行。
3. **Zotero 10+ 桌面端真实附件写回**：本机测试期间 Zotero Local API (`localhost:23119`) 未运行，HTTP 写回与原始格式 MIME 契约通过确定性单元测试验证。
