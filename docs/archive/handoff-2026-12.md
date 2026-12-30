> **Archived Historical Handoff (pre-v0.1.1)** — Retained for design history only. For current v0.1.7 capabilities and SDK 0.1.0 contracts, see [README.md](../../README.md) and [docs/SDK.md](../SDK.md).

# Paperforge-fetch Handoff

> 目的：把用户截至当前的全部要求、当前实现状态、已知问题、验收标准和下一步工作完整交接给新的实现 agent。
> 本文件只描述要求和现状；尚未完成的部分不要假设已经实现或已经验证。

## 1. 用户的核心要求（逐条）

### 1.1 产品定位

- 项目放在 **`<repo-root>`**，是独立的 Rust 文献全文获取引擎；单独做好后再接入 PaperForge，不把 PaperForge 主流程改乱。
- Zotero 继续作为文献条目和附件的权威来源；PaperForge 负责发现、获取、验证、解析、索引。不要在 PaperForge 里建立第二套文献存储。
- 覆盖医学/科研文献，尤其是开放获取、机构订阅、校园网/WebVPN 场景。

### 1.2 覆盖范围、速度与失败体验

- 用户最在意：**文献覆盖范围、下载速度、下不到时的策略**。
- 不能做“反复尝试、长时间等待、最后大概率还是下不了”的工具。
- 获取失败时必须快速、明确地告诉用户原因和下一步，而不是后台无限重试。
- 用户想要“比市面上文献下载体验好 100 倍”的效果；这应通过合法路由、权限感知、并发竞速、复用连接/缓存、明确失败和一次性人工介入实现，**不是**通过无限重试或绕过访问控制。

### 1.3 实现语言与性能目标

- **用 Rust 写**，并尽量使用最合适的首选库/机制达到 benchmark 高速。
- 每轮都需要具体的性能数据，而不是只写“优化了”。
- **不能把热缓存当作冷启动优化**；热路径、冷启动、首次网络下载必须分开说明。
- 已要求做常驻 **daemon / 长连接**，连接池、Cookie Jar、SQLite ledger、限流器、验证并发、结果缓存等应跨请求复用。
- 避免无意义工作：同一 DOI 并发请求合并、结果/负结果缓存、避免重复启动浏览器、避免对已失败 host 的盲目重试、事件驱动而非轮询。
- benchmark 必须说明样本、网络环境、配置、是否有 API key、是否热缓存，不能给出误导性成功率。

### 1.4 架构与项目参考

- 先研究现有项目（OpenAlex、Unpaywall、Europe PMC、fulltext-article-downloader、paper-fetch、auto-paper-harvester、paperreader、Paperful、fetchpdf、Obscura 等）的真正卡点、限速步骤和可参考设计；不要为了“综合”而照抄一个巨大不可控的爬虫。
- RFC 架构原则是 **entitlement-aware、fail-fast 的全文获取路由器**，而不是一个盲目的站点爬虫：
  1. 本地/Zotero 复用；
  2. OA API/缓存；
  3. 出版商 TDM API；
  4. 有权限的机构直连/校园网/WebVPN；
  5. 真实浏览器辅助认证；
  6. 明确的人工/文献传递出口。
- Obscura 评估结论：只能作为可选轻量解析 lane，不得作为默认/主下载器，不得承担 SSO、WAF 破解或 PDF 下载管理器职责（它没有真正下载管理器、`page.pdf()` 只是栅格输出、无法处理 Cloudflare/DataDome/Akamai 主动挑战、部分 Web/SSO 能力不完整、仍是 0.2.x）。

### 1.5 反爬、权限与合规边界

- 用户曾询问“强力绕过反爬”的方法；已明确回答并确定边界：**不实现验证码破解、Cloudflare/Akamai/DataDome 绕过、代理轮换伪装、共享机构 Cookie、付费墙规避或伪造指纹的教程/功能**。
- 可以做的是：使用官方 API/TDM、用户本人有权限的机构网络/WebVPN、真实浏览器人工认证、明确失败、站点冷却、快速切换合法路线。
- 如果确实是账号没有订阅该出版商，这是无法靠下载器解决的边界；必须明确返回 `NOT_ENTITLED`/对应状态，而不是继续重试或欺骗用户。
- 用户的进一步要求是：**只要不是账号没有订阅那个出版商，其他所有情况都应该有强力策略；允许人工介入，但必须明确人工介入可以解决，并且只让人操作一次就能下载到文献**。这一要求尚未完整实现（见 §4）。

### 1.6 机构访问、校园网与多学校 VPN

- 用户当前在 **浙江大学校园网**；首先目标是在当前网络状态下稳定访问有权限的出版商。
- 已实现/探索 ZJU `webvpn.zju.edu.cn`（Sangfor WRD/Wengine）的 ticket 登录、URL 重写、cookie jar；`vpn.zju.edu.cn` 是 aTrust 门户，不等于 WRD WebVPN，不能混用 Cookie。
- 需要支持更多学校：
  - `wrd`：Sangfor WRD/Wengine；
  - `ezproxy`：EZproxy `login?url=` 或可配置模板；
  - `custom`：通用模板 `{base}`、`{url}`、`{url_encoded}`、`{host}`。
- 需要持续认证和认证状态同步：
  - 凭据文件变化能自动重载；
  - `webvpn-login` 完成后通知运行中的 daemon（`ReloadAuth`）；
  - 识别 ticket 过期、需要重新登录；不把短暂网络错误当过期；
  - 不保存用户密码，只保存 gateway cookies/ticket；cookie 文件是 bearer 凭据，注意不要泄露日志。
- 多个路线要独立建模：`institution`（校园网/机构直连）与 `institution_webvpn`（WebVPN 代理）。`auto` 应能 direct/WebVPN 回退，不能让一个出版商的 403/406 污染整个 WebVPN host/会话；注意 Springer 曾对 WebVPN 出口 IP `210.32.3.86` 返回 HTTP 406 Access Blocked，而校园网直连成功。
- 已确认 WebVPN 编码/会话细节：默认 `wrdvpnisthebest!`、plain 风格可用；`Wxzxvpn2023key@$`/登录密码 key 曾导致失败；跨重定向必须使用 Cookie Jar，手动注入 Cookie header 会丢 ticket/route/refresh 会话。
- 现阶段还不能声称其他学校真实站点已经 live 登录验证；多学校模板/单测已有，真实 smoke 待补。

### 1.7 当前实现已知的架构要点

仓库结构（根目录 `<repo-root>`）：

- `src/main.rs`：CLI（`fetch`, `check`, `doctor`, `pending`, `daemon`, `webvpn-login`, `webvpn-probe`, `state` 等）。
- `src/config.rs`：环境变量配置（输出/data 目录、OpenAlex/Unpaywall/TDM key、并发、超时、浏览器、机构/WebVPN 配置等）。
- `src/router.rs`：本地命中、OA/TDM 候选、机构候选、竞速下载、HTML/XML 处理、验证、账本、事件、浏览器 lane、并发合并。
- `src/providers/{openalex,unpaywall,ncbi_pmc,europepmc,tdm}.rs`：OA/TDM 候选。
- `src/institution.rs`：机构访问、WebVPN 重写、登录、cookie jar、cookie 文件重载、候选生成。
- `src/browser.rs` / `src/browser_manager.rs`：真实 Chromium/CDP 浏览器 lane、持久化 browser manager、状态事件、空闲关闭。
- `src/events.rs`：EventBus、RuntimeSnapshot、广播事件。
- `src/daemon.rs`：TCP JSONL 常驻 daemon 与持久连接。
- `src/ledger.rs`：SQLite ledger（attempts/results/cooldowns/negative/local verification cache）。
- `src/verify/mod.rs`：PDF/JATS XML/HTML 校验（标题/DOI/正文/扫描等）。
- `src/zotero.rs`：Zotero 10+ Local API 写回。
- `docs/PUBLISHER-ACCESS-REPORT.md`、`docs/INSTITUTIONAL-ACCESS.md`、`README.md`：当前实测和策略记录。
- `tests/integration.rs`、`tests/daemon.rs`：集成/daemon 测试。

目前仓库文件整体是未提交/未跟踪状态（`git status` 显示大量 `??`）。接手前先检查实际状态，不要覆盖别人新增工作。

### 1.8 当前性能/状态报告的要求

用户要求：

- 报告**每个出版商**：实际情况、我们的适配策略、具体性能。
- 报告**每个具体任务**：结果、耗时、**打开了几个浏览器**、有多少**预期外情况**（challenge/403/TLS 错误/非预期 HTML/重复 host 等）。
- 浏览器打开不能一直挂着，必须**彻底管理**：空闲关闭、进程树清理、daemon 退出清理、登录浏览器关闭、避免孤儿进程。
- daemon 必须随时掌握全局状态，**事件触发而不是轮询**：不仅是论文下载状态，还包括每个浏览器状态、登录/认证状态、host 冷却、WebVPN 状态、人工介入需求等；基于完整状态做决策，而不是不断重试/启动无数浏览器。
- 所有已发现问题都要继续修复、优化和测试。

### 1.9 已确定但不能偏离的规则

- 不绕过 WAF/CAPTCHA/paywall；人工介入是让用户在自己的真实浏览器里完成合法登录/SSO/MFA/验证，之后由系统自动继续。
- 真实的 `NOT_ENTITLED`（机构没有订阅/没有权限）是明确出口，不能用登录流程或无限重试伪装成可解决。
- 不接受“网络不好所以没关系”作为交付结论；网络/站点问题要分类、给出替代路线或明确人工步骤，但最终仍要如实报告本地无法验证的部分。
- 不把“热缓存”当作冷启动性能。
- 所有依据应来自实际代码/测试/命令结果；未跑的 live 测试要标明未验证。

## 2. 最新、尚未完成的核心要求：一次性人工介入

> 用户原话核心理由：**“只要不是账号没有订阅那个出版商，其他都应该有强力的策略，人工介入也可以，但是必须要明确人工介入可以解决，并且只让人操作一次就下到文献，还有各种问题都做针对性的策略。”**

### 2.1 目标行为

对于不是“机构确实没有订阅该出版商”的情况（例如机构 SSO 登录、过期 WebVPN ticket、Cloudflare/出版商 JS 验证、需要用户自己完成 MFA/CAPTCHA、JS 跳转、单篇需要机构会话等）：

1. 系统应当先自动尝试所有合法的无人工路线（OA、TDM、校园网直连、WebVPN、已有浏览器 profile）。
2. 如果仍需要人工，结果/事件必须**明确说明可以人工解决**，给出唯一清晰的操作入口和目标 URL，不要只返回 `BLOCKED`/`TIMEOUT` 然后让用户猜。
3. 用户只需要在一个持久的**真实可见浏览器会话**里完成这一次操作（登录/SSO/MFA/合法挑战验证/确认授权）。
4. 系统以事件驱动方式检测操作完成（不要每秒轮询浏览器；使用 CDP 页面/导航/生命周期事件、页面条件检测或等价的单次等待），然后**自动在同一个已认证会话里继续解析并下载 PDF**。
5. 下载后必须走现有本地校验（`%PDF-`、页数、正文文本、DOI/标题匹配、排除 supplement/错文件等），通过后原子落盘、写账本/缓存、更新状态，无需用户第二次操作。
6. 登录会话应持久化到 profile/cookies（按站点/学校复用）；同一出版商/学校的后续论文不再让用户重复登录或验证。失败/重试也不能反复打开一堆浏览器。
7. 明确区分：
   - `NOT_ENTITLED`：机构确实没有该出版商订阅/权限；明确告诉用户无法由下载器解决，不要求用户不断登录。
   - `NEEDS_LOGIN` / `MANUAL_REQUIRED` / challenge 等：可通过用户一次合法认证解决；触发一次性交互。
   - `NETWORK_ERROR`/`TIMEOUT`：不能伪装成无权限；按网络/站点策略重试或切换路线。
8. 一次人工介入的状态要进入 daemon 事件和 snapshot（如 `manual_required`/`manual_resolved`、目标 DOI、目标 URL、原因、是否可解决、操作次数），CLI 和 daemon 都能查询。

### 2.2 当前代码与目标之间的缺口（必须处理）

- `browser_manager.rs` 目前只有 `Resolve`、`FetchPdf`、`ResetAuth`、退出/空闲处理；`NeedsLogin`/`Challenge` 会把 DOI 缓存 gate 10 分钟，**没有把用户完成登录/挑战后继续抓取 PDF 的完整流程接起来**。
- `browser::fetch_pdf_with_session` 只是在页面里 `fetch(location.href)` 并返回 PDF；没有交互等待、登录/挑战完成检测、自动继续解析；`fetch_pdf_bytes` 还有固定 6 秒 sleep，且重复启动浏览器逻辑。
- `router.rs` 当前 browser lane 只有在开启 `browser_enabled` 时执行，`NeedsLogin`/`Challenge` 最终作为 terminal 状态返回；没有“人工介入一次 → 同一会话下载验证”的状态机，也没有暴露清楚的人工入口。
- `main.rs` 只有单独的 `webvpn-login` 命令；`fetch` 没有集成“需要时打开一次人工登录并继续下载”的流程；daemon `Fetch` 也没有 interactive/manual 请求语义。
- `events.rs` 有 `login_required`、`browser_status`、`webvpn_status` 等，但没有完整的 `manual_required`/`manual_resolved`、人工动作计数/结果、每个任务浏览器 open 次数/异常事件统计。
- `institution.rs` 的 `probe`/`candidates`、cookie 自动重载等已有基础，但需要把“缺少/过期 WebVPN ticket”与 `fetch` 的一次性交互登录衔接起来（不能要求用户先跑一条命令再自己重试，除非这是明确的降级方式）。
- 403/401 分类仍有歧义：没有可靠区分“登录后可得”和“确实无订阅/付费墙”；需要结合 publisher/页面语义、机构 entitlement 信息、浏览器真实页面判断，避免把无订阅误报成可登录，或把需登录误报成无资格。
- 当前 publisher 适配还主要是通用 DOI landing + 少数 fast path；需要针对所有已测出版商制定并验证明确策略（见 §3）。

### 2.3 建议的验收标准（下一 agent 必须落实）

- 至少有一条可运行的、可测试的 **one-shot manual unlock** 流程：
  - 输入 DOI/URL 和目标出版商；
  - 自动打开一个可见、持久 profile 的浏览器（若已有验证过的 profile 则复用）；
  - 等待用户一次合法操作；
  - 自动检测完成；
  - 自动解析 PDF URL/在会话内取 PDF/HTML 全文；
  - 校验并落盘；
  - 返回成功结果，不要求用户第二次操作；
  - 后续同一站点论文复用认证，不再打开新浏览器或再次要求登录。
- 必须有测试（可用 mock 状态机/浏览器抽象测试；真实 Chrome 冒烟可 `#[ignore]`）覆盖：
  - 人工登录成功后自动完成下载；
  - 用户没有完成时在明确超时后返回 `NEEDS_LOGIN`/人工超时状态，不卡死；
  - `NOT_ENTITLED` 不触发无意义人工流程；
  - 浏览器只启动一次、空闲关闭、shutdown 后无子进程残留；
  - daemon 事件/状态包含人工需求与结果；
  - 同一 DOI/站点不重复启动浏览器。
- 每个任务输出/报告需能显示：浏览器启动次数、人工介入次数、事件计数、异常/预期外情况；不要只在内部日志里藏着。

## 3. 已测出版商情况与适配策略（现状记录，需继续完善）

当前报告的实测数据来自特定 Windows/校园网环境、无 TDM key 的矩阵，见 `docs/PUBLISHER-ACCESS-REPORT.md`；接手后应以实际重跑结果为准，不要把旧数字当新结果。

已知 publisher/站点策略：

- **Springer Nature / BMC / Nature Portfolio**：DOI handle → 出版商 landing/快速 PDF；`citation_pdf_url` HTML 提取；NCBI PMC JATS XML 回退；可选 `SPRINGER_API_KEY` TDM JATS。校园网直连多篇成功。WebVPN 曾遇 Springer CDN HTTP 406 封出口 IP，需 direct fallback。
- **Wiley**：先 OA/PMC；可选 `WILEY_TDM_TOKEN` 走 TDM；直连 HTTP 403 challenge 时应 host 冷却并转浏览器/WebVPN，不要反复撞。
- **Elsevier/ScienceDirect**：LinkingHub → ScienceDirect 映射；配置 `ELSEVIER_API_KEY`/`ELSEVIER_INSTTOKEN` 走 Article Retrieval API；无 key 时可能返回 403/JS `Redirecting`/OAuth 登录，需要交互浏览器/TDM；`X-ELS-Status` 的 limited/not entitled 要明确分类。
- **SAGE**：曾出现 TLS handshake EOF（网络层），应分类为 `NETWORK_ERROR` 而不是无 OA；尝试 alternate route/浏览器但不可无限重试。
- **LWW/Wolters Kluwer、JBJS/Ovid**：landing/HTML 提取优先明确 `Download PDF`/PDF 链接，过滤 `Author-Document.pdf` 模板；验证失败绝不能入库。
- **Bone & Joint**：PDF 不可得时可接受经过正文/标题/DOI 校验的 HTML 全文。
- **Taylor & Francis、BMJ、RSNA、JOSPT、Oxford Academic**：常见直连 challenge/403 或需机构会话；应 OA 优先、host cooldown、WebVPN/direct 双路线、浏览器一次人工认证、TDM（如适用）。
- **MDPI**：OA/PMC 与直连 PDF 均可；保留 OA 优先。
- **PMC/NCBI**：PMC PDF 的 proof-of-work 页面不能被当坏 PDF/全站 WAF；优先 `eutils efetch` JATS XML，缺少 `<body>` 才顺序尝试 HTML，保持各 host 限速。
- **OpenAlex/Unpaywall/仓储**：OpenAlex 读全部 `locations`，Unpaywall 多位置，HTML landing 二次提取，仓库 `/bitstream`/`/download` 支持 Referer/Cookie；预算与 host 限速；HTML 正文验证。
- 需要继续补充/明确：对每个 publisher 的“可获得路径优先级、需要登录的判定、确实无订阅的判定、TDM endpoint/headers、JS redirect 处理、HTML/XML 回退、一次人工介入后的继续流程”，并在 `docs/PUBLISHER-ACCESS-REPORT.md` 报告每任务浏览器启动数和异常事件。

## 4. 当前实现与验证状态（交接时的事实）

- 包名 `paperforge-fetch`，版本 `0.1.0`；Cargo features：默认无 browser，`browser = ["dep:chromiumoxide"]`。
- 最近代码记录（接手后必须重新运行确认，不能直接当现状）：
  - 默认测试曾有 `69 lib + 3 daemon + 6 integration` 通过；
  - `cargo test --features browser` 曾有 `78 passed, 2 ignored` 加 daemon/integration 通过；
  - `cargo build --release --features browser` 曾成功。
- 当前代码文件是未提交/untracked 状态；接手先看 `git status`，不要随意覆盖。
- 已有 CLI 配置/用法：环境变量和参数见 `README.md`、`docs/INSTITUTIONAL-ACCESS.md`；关键 env 包括 `OPENALEX_API_KEY`、`UNPAYWALL_EMAIL`、TDM keys、`PAPERFORGE_FETCH_INSTITUTION_ENABLED`、`PAPERFORGE_FETCH_INSTITUTION_MODE`、`PAPERFORGE_FETCH_WEBVPN_*`、`PAPERFORGE_FETCH_BROWSER_*` 等。
- `webvpn-login` 已经用真实 Chrome 做过 ZJU 登录验证（只保存 gateway cookies，不保存密码）；`webvpn-probe` 可检查 session。不要重复假设 Cookie 可直接从 aTrust 使用。
- Daemon 使用 TCP JSONL，已有订阅事件/状态快照；但需要扩展成完整人工介入/浏览器/认证状态系统并继续避免轮询。
- 旧基准和测试不保证覆盖“真实人工登录 → 自动下载 → 后续复用”的新流程；必须新增并实际运行相关测试。

## 5. 建议的下一步执行顺序

1. **先读代码确认现状**：`src/router.rs` 的 browser lane、`src/browser_manager.rs`、`src/browser.rs`、`src/institution.rs`、`src/events.rs`、`src/daemon.rs`、`src/main.rs`、`docs/PUBLISHER-ACCESS-REPORT.md`。
2. **设计并实现一次性人工介入状态机**（CLI + daemon + browser manager + router + events），优先保证：
   - 明确可解决提示；
   - 只启动一个持久可见浏览器；
   - 事件驱动检测完成；
   - 同一会话自动下载/校验；
   - 后续同站点复用；
   - 真正无订阅时不触发人工。
3. **补足 publisher 定向策略**（js redirect、HTML fulltext、TDM、direct/WebVPN 双路线、host cooldown、wrong-PDF verification guard）。
4. **完善浏览器生命周期**：空闲关闭、close→wait→kill process tree、daemon shutdown、登录浏览器清理；记浏览器启动/异常计数。
5. **完善多学校 WebVPN 与持续认证**：EZproxy/custom/WRD 配置、cookie refresh、WebVPN 与 direct fallback、`fetch` 内按需调用一次 WebVPN 登录，不保存密码。
6. **验证与报告**：
   - 运行 `cargo test`、`cargo test --features browser`；真实 Chrome 测试可标 `#[ignore]` 但必须说明未运行；
   - 至少用真实可达的 mock + 真实网络/校区网络测试；
   - 输出每个 publisher 的策略/结果表、每任务浏览器启动数/人工次数/预期外情况、冷启动与 daemon 热路径分开的性能数据；
   - 更新 README、`docs/INSTITUTIONAL-ACCESS.md`、`docs/PUBLISHER-ACCESS-REPORT.md`。
7. **不要做**：不实现反爬/WAF/验证码/付费墙绕过；不把热缓存冒充冷启动；不为了减少失败而放宽标题/DOI/正文校验；不让登录失败无限循环或启动多个浏览器；不要把未实际运行的 live 结果写成已验证。

## 6. 用户最看重的“完成定义”

- 只要不是账号没有订阅该出版商，遇到登录、SSO/MFA、WebVPN 过期、合法人机验证、JS 跳转、网络临时错误、HTML-only 出版商等问题，都要有明确、针对性的策略。
- 人工介入必须是一个清楚可见的单一入口和一次操作；完成后自动拿到并校验文献；后续不重复打扰。
- 真正无订阅时清晰说明无法由下载器解决，不误导用户反复尝试。
- Daemon 全状态可见、事件驱动、没有无意义轮询/重复浏览器启动；浏览器关得干净。
- 有可复现的性能数据和逐任务/逐出版商报告，指标诚实区分冷启动、缓存、网络、人工介入。

