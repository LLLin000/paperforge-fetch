(() => {
  "use strict";

  const LANES = [
    { key: "local", label: "Local" },
    { key: "oa", label: "OA" },
    { key: "tdm", label: "TDM" },
    { key: "direct", label: "Direct" },
    { key: "webvpn", label: "WebVPN" },
    { key: "browser", label: "Browser" },
  ];

  const FSM_LABELS = {
    queued: "Queued",
    resolving_metadata: "Metadata",
    racing_lanes: "Racing",
    downloading: "Downloading",
    verifying: "Verifying",
    adapting_format: "JATS/HTML -> PDF",
    ready: "Ready",
    manual_required: "1-Step Unlock",
    unlocking: "Unlocking",
    not_entitled: "Not Entitled",
    failed: "Failed",
    cancelled: "Cancelled",
  };

  const state = {
    connected: false,
    demoMode: null,
    activeTab: "live",
    compact: false,
    seq: 0,
    daemon: { listen: "127.0.0.1:18737", version: "0.1.0", ui_url: null },
    papers: new Map(),
    hosts: new Map(),
    jobs: new Map(),
    webvpn: { state: "unknown", ticket_present: false, session_valid: null, message: null },
    browser: { state: "stopped", current_doi: null, launch_count: 0, active_sessions: 0, interactive_active: false },
    authSessions: new Map(),
    sessionsReport: null,
    manualActions: new Map(),
    resolvedBanners: new Map(),
    dismissedNotEntitled: new Set(),
    searchHits: [],
    selectedSearchIndices: new Set(),
    searchMeta: "",
    parsedBatch: null,
    metrics: {
      total_tasks: 0,
      succeeded_tasks: 0,
      cold_network_tasks: 0,
      warm_daemon_tasks: 0,
      warm_cache_hits: 0,
      local_reuses: 0,
      not_entitled_tasks: 0,
      manual_required_count: 0,
      manual_resolved_count: 0,
      manual_timeout_count: 0,
      unexpected_events_count: 0,
    },
    recentEvents: [],
    routeHistory: new Map(),
    schoolType: "zju_wrd",
  };

  let eventSource = null;
  let toastTimer = null;

  const el = {
    root: document.getElementById("hud-root"),
    connDot: document.getElementById("conn-dot"),
    headerSummary: document.getElementById("header-summary"),
    vaultDot: document.getElementById("vault-dot"),
    compactToggle: document.getElementById("btn-compact-toggle"),
    fetchForm: document.getElementById("fetch-form"),
    dropZone: document.getElementById("drop-zone"),
    dropOverlay: document.getElementById("drop-overlay"),
    fetchInput: document.getElementById("fetch-input"),
    filePicker: document.getElementById("file-picker"),
    btnFileBrowse: document.getElementById("btn-file-browse"),
    fetchSubmit: document.getElementById("fetch-submit"),
    chipCampus: document.getElementById("chip-campus"),
    valCampus: document.getElementById("val-campus"),
    chipWebvpn: document.getElementById("chip-webvpn"),
    valWebvpn: document.getElementById("val-webvpn"),
    chipBrowser: document.getElementById("chip-browser"),
    valBrowser: document.getElementById("val-browser"),
    chipZotero: document.getElementById("chip-zotero"),
    valZotero: document.getElementById("val-zotero"),
    priorityZone: document.getElementById("priority-zone"),
    parsedPreview: document.getElementById("parsed-preview"),
    batchJobBar: document.getElementById("batch-job-bar"),
    papersList: document.getElementById("papers-list"),
    papersEmpty: document.getElementById("papers-empty"),
    searchQueryInput: document.getElementById("search-query-input"),
    btnRunSearch: document.getElementById("btn-run-search"),
    searchYearFrom: document.getElementById("search-year-from"),
    searchSort: document.getElementById("search-sort"),
    searchOaOnly: document.getElementById("search-oa-only"),
    searchMeta: document.getElementById("search-meta"),
    searchActionBar: document.getElementById("search-action-bar"),
    searchSelectAll: document.getElementById("search-select-all"),
    searchSelectedLabel: document.getElementById("search-selected-label"),
    btnDownloadSelected: document.getElementById("btn-download-selected"),
    btnExportSearchBib: document.getElementById("btn-export-search-bib"),
    btnExportSearchRis: document.getElementById("btn-export-search-ris"),
    searchResultsList: document.getElementById("search-results-list"),
    searchEmpty: document.getElementById("search-empty"),
    onboardingProgress: document.getElementById("onboarding-progress"),
    onboardingList: document.getElementById("onboarding-list"),
    vaultCampusDesc: document.getElementById("vault-campus-desc"),
    vaultCampusBadge: document.getElementById("vault-campus-badge"),
    vaultWebvpnDesc: document.getElementById("vault-webvpn-desc"),
    vaultWebvpnBadge: document.getElementById("vault-webvpn-badge"),
    vaultZoteroDesc: document.getElementById("vault-zotero-desc"),
    vaultZoteroBadge: document.getElementById("vault-zotero-badge"),
    schoolSelect: document.getElementById("school-select"),
    btnWebvpnLogin: document.getElementById("btn-webvpn-login"),
    btnReloadAuth: document.getElementById("btn-reload-auth"),
    vaultSessionCount: document.getElementById("vault-session-count"),
    publisherSessionsList: document.getElementById("publisher-sessions-list"),
    cooldownsBlock: document.getElementById("cooldowns-block"),
    cooldownCount: document.getElementById("cooldown-count"),
    cooldownsList: document.getElementById("cooldowns-list"),
    statBrowsers: document.getElementById("stat-browsers"),
    statManual: document.getElementById("stat-manual"),
    statCacheSplit: document.getElementById("stat-cache-split"),
    statUnexpected: document.getElementById("stat-unexpected"),
    telemetryCount: document.getElementById("telemetry-count"),
    telemetryList: document.getElementById("telemetry-list"),
    sseSeq: document.getElementById("sse-seq"),
    sseLog: document.getElementById("sse-log"),
    footerDaemon: document.getElementById("footer-daemon"),
    footerHint: document.getElementById("footer-hint"),
    microToast: document.getElementById("micro-toast"),
  };

  function esc(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function showToast(text) {
    el.microToast.textContent = text;
    el.microToast.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      el.microToast.hidden = true;
    }, 2600);
  }

  function formatLatency(ms) {
    if (ms === null || ms === undefined) return "";
    if (ms < 1000) return `${Math.round(ms)} ms`;
    return `${(ms / 1000).toFixed(2)} s`;
  }

  function formatCacheTier(tier) {
    switch (tier) {
      case "local_reuse": return { label: "Local Reuse", cls: "warm" };
      case "warm_cache": return { label: "Warm Cache", cls: "warm" };
      case "warm_daemon": return { label: "Warm Daemon", cls: "warm" };
      case "cold_network": return { label: "Cold Network", cls: "cold" };
      default: return { label: "Network", cls: "cold" };
    }
  }

  function providerToLane(raw) {
    if (!raw) return null;
    const s = String(raw).toLowerCase();
    if (s.includes("local") || s.includes("zotero")) return "local";
    if (s.includes("webvpn")) return "webvpn";
    if (s.includes("institution") || s.includes("campus") || s.includes("direct")) return "direct";
    if (s.includes("browser") || s.includes("manual")) return "browser";
    if (s.includes("tdm") || s === "elsevier" || s === "wiley" || s === "springer") return "tdm";
    if (
      s.includes("oa") || s.includes("openalex") || s.includes("unpaywall") ||
      s.includes("pmc") || s.includes("arxiv") || s.includes("biorxiv") ||
      s.includes("medrxiv") || s.includes("semantic") || s.includes("core") ||
      s.includes("zenodo") || s.includes("osti") || s.includes("doaj")
    ) return "oa";
    return null;
  }

  function inferPublisherFromDoi(doi) {
    if (!doi) return null;
    const d = doi.toLowerCase();
    if (d.startsWith("10.1016/")) return "Elsevier";
    if (d.startsWith("10.1038/") || d.startsWith("10.1007/") || d.startsWith("10.1186/")) return "Springer Nature";
    if (d.startsWith("10.1002/") || d.startsWith("10.1111/")) return "Wiley";
    if (d.startsWith("10.1177/")) return "SAGE";
    if (d.startsWith("10.1097/") || d.startsWith("10.2106/")) return "LWW / JBJS";
    if (d.startsWith("10.1080/")) return "Taylor & Francis";
    if (d.startsWith("10.1093/")) return "Oxford Academic";
    if (d.startsWith("10.1136/")) return "BMJ";
    if (d.startsWith("10.1148/")) return "RSNA";
    if (d.startsWith("10.3390/")) return "MDPI";
    if (d.startsWith("10.1302/")) return "Bone & Joint";
    if (d.startsWith("10.1109/")) return "IEEE";
    if (d.startsWith("10.1021/")) return "ACS";
    return null;
  }

  function isSuccessStatus(status) {
    return ["FOUND_LOCAL", "FETCHED_OA", "FETCHED_TDM", "FETCHED_INSTITUTION", "FETCHED_BROWSER"].includes(status);
  }

  function looksLikeDirectIdentifier(str) {
    const s = str.trim();
    if (!s) return false;
    if (/^(10\.\d{4,}\/|doi:|https?:\/\/(dx\.)?doi\.org\/|pmid:|pmcid:|pmc\d+|arxiv:)/i.test(s)) return true;
    if (/^\d{6,10}$/.test(s)) return true;
    if (s.includes("\n") || /@article|TY\s+-/i.test(s)) return true;
    return false;
  }

  function applySnapshot(snap) {
    if (!snap || typeof snap !== "object") return;
    state.seq = Math.max(state.seq, snap.seq || 0);
    if (snap.daemon) state.daemon = { ...state.daemon, ...snap.daemon };

    state.papers.clear();
    if (snap.papers && typeof snap.papers === "object") {
      for (const [k, p] of Object.entries(snap.papers)) {
        state.papers.set(k, p);
        syncLanesFromPaper(k, p);
      }
    }

    state.hosts.clear();
    if (snap.hosts && typeof snap.hosts === "object") {
      for (const [k, h] of Object.entries(snap.hosts)) state.hosts.set(k, h);
    }

    if (snap.jobs && typeof snap.jobs === "object") {
      state.jobs.clear();
      for (const [id, j] of Object.entries(snap.jobs)) state.jobs.set(id, j);
    }

    if (snap.webvpn) state.webvpn = { ...state.webvpn, ...snap.webvpn };
    if (snap.browser) state.browser = { ...state.browser, ...snap.browser };

    state.authSessions.clear();
    if (snap.auth_sessions && typeof snap.auth_sessions === "object") {
      for (const [k, s] of Object.entries(snap.auth_sessions)) state.authSessions.set(k, s);
    }

    state.manualActions.clear();
    if (snap.pending_manual_actions && typeof snap.pending_manual_actions === "object") {
      for (const [id, act] of Object.entries(snap.pending_manual_actions)) state.manualActions.set(id, act);
    }
    if (snap.manual_waiting_dois && typeof snap.manual_waiting_dois === "object") {
      for (const [id, dois] of Object.entries(snap.manual_waiting_dois)) {
        const act = state.manualActions.get(id);
        if (act && Array.isArray(dois)) act.waiting_dois = dois;
      }
    }

    if (snap.metrics) state.metrics = { ...state.metrics, ...snap.metrics };
    if (Array.isArray(snap.recent_events)) state.recentEvents = snap.recent_events.slice(-60);

    renderAll();
  }

  function syncLanesFromPaper(key, paper) {
    let map = state.routeHistory.get(key);
    if (!map) {
      map = new Map();
      state.routeHistory.set(key, map);
    }
    if (Array.isArray(paper.lanes)) {
      for (const laneRaw of paper.lanes) {
        const lane = providerToLane(laneRaw) || laneRaw;
        if (LANES.some((l) => l.key === lane) && !map.has(lane)) {
          map.set(lane, paper.state === "running" || paper.state === "fetching" ? "racing" : "skip");
        }
      }
    }
    const winLane = providerToLane(paper.telemetry?.route_used || paper.provider);
    if (winLane) {
      if (isSuccessStatus(paper.status)) map.set(winLane, "hit");
      else if (["MANUAL_REQUIRED", "NEEDS_LOGIN", "CHALLENGE"].includes(paper.status)) map.set(winLane, "warn");
      else if (paper.state === "running" || paper.state === "fetching") map.set(winLane, "racing");
    }
  }

  function applyEventEnvelope(env) {
    if (!env || !env.event) return;
    state.seq = Math.max(state.seq, env.seq || 0);
    state.recentEvents.push(env);
    if (state.recentEvents.length > 60) state.recentEvents.shift();

    const ev = env.event;
    switch (ev.type) {
      case "daemon_started":
        state.daemon.listen = ev.listen || state.daemon.listen;
        state.daemon.version = ev.version || state.daemon.version;
        break;
      case "daemon_ui_ready":
        state.daemon.ui_url = ev.ui_url;
        break;
      case "paper_status": {
        const prev = state.papers.get(ev.paper) || {};
        const next = {
          ...prev,
          paper: ev.paper,
          doi: ev.doi ?? prev.doi,
          state: ev.state,
          status: ev.status ?? prev.status,
          provider: ev.provider ?? prev.provider,
          path: ev.path ?? prev.path,
          message: ev.message ?? prev.message,
          elapsed_ms: ev.elapsed_ms ?? prev.elapsed_ms,
          updated_seq: env.seq,
        };
        state.papers.set(ev.paper, next);
        syncLanesFromPaper(ev.paper, next);
        break;
      }
      case "paper_lifecycle": {
        const prev = state.papers.get(ev.paper) || { paper: ev.paper };
        const next = {
          ...prev,
          doi: ev.doi ?? prev.doi,
          lifecycle_state: ev.state,
          job_id: ev.job_id ?? prev.job_id,
          message: ev.detail ?? prev.message,
          updated_seq: env.seq,
        };
        state.papers.set(ev.paper, next);
        break;
      }
      case "manual_group_updated": {
        const cur = state.manualActions.get(ev.action_id) || {
          action_id: ev.action_id, url: ev.representative_url, publisher: ev.publisher,
          channel: "browser", scope: ev.scope, reason: "institutional_sso", solvable: true,
          doi: (ev.waiting_dois || [])[0], state: "pending", step: 1,
        };
        cur.waiting_dois = Array.isArray(ev.waiting_dois) ? ev.waiting_dois : (cur.waiting_dois || []);
        cur.scope = ev.scope || cur.scope;
        cur.publisher = ev.publisher || cur.publisher;
        state.manualActions.set(ev.action_id, cur);
        break;
      }
      case "format_adapted": {
        const prev = state.papers.get(ev.paper) || { paper: ev.paper };
        state.papers.set(ev.paper, {
          ...prev,
          doi: ev.doi ?? prev.doi,
          original_format: ev.original_format,
          pdf_origin: ev.pdf_origin ?? prev.pdf_origin,
          synthesized_pdf_path: ev.synthesized_pdf_path ?? prev.synthesized_pdf_path,
          canonical_json_path: ev.canonical_json_path ?? prev.canonical_json_path,
          fulltext_md_path: ev.fulltext_md_path ?? prev.fulltext_md_path,
          paperforge_ready: !!ev.paperforge_ready,
          updated_seq: env.seq,
        });
        break;
      }
      case "job_updated": {
        const job = ev.job || ev;
        if (job && job.job_id) state.jobs.set(job.job_id, job);
        break;
      }
      case "task_completed": {
        const prev = state.papers.get(ev.paper) || { paper: ev.paper };
        const next = {
          ...prev,
          doi: ev.doi ?? prev.doi,
          state: "done",
          lifecycle_state: isSuccessStatus(ev.status)
            ? "ready"
            : ev.status === "NOT_ENTITLED"
            ? "not_entitled"
            : ev.status === "MANUAL_REQUIRED"
            ? "manual_required"
            : "failed",
          status: ev.status,
          telemetry: ev.telemetry,
          elapsed_ms: ev.telemetry?.latency_ms ?? prev.elapsed_ms,
          provider: ev.telemetry?.route_used ?? prev.provider,
          updated_seq: env.seq,
        };
        state.papers.set(ev.paper, next);
        syncLanesFromPaper(ev.paper, next);
        state.metrics.total_tasks += 1;
        if (isSuccessStatus(ev.status)) state.metrics.succeeded_tasks += 1;
        if (ev.status === "NOT_ENTITLED") state.metrics.not_entitled_tasks += 1;
        const tier = ev.telemetry?.cache_tier;
        if (tier === "cold_network") state.metrics.cold_network_tasks += 1;
        else if (tier === "warm_daemon") state.metrics.warm_daemon_tasks += 1;
        else if (tier === "warm_cache") state.metrics.warm_cache_hits += 1;
        else if (tier === "local_reuse") state.metrics.local_reuses += 1;
        break;
      }
      case "route_decision": {
        let map = state.routeHistory.get(ev.paper);
        if (!map) {
          map = new Map();
          state.routeHistory.set(ev.paper, map);
        }
        const lane = providerToLane(ev.route) || providerToLane(ev.provider);
        if (lane) {
          const r = String(ev.reason || "").toLowerCase();
          if (r.includes("hit") || r.includes("success") || r.includes("verified")) map.set(lane, "hit");
          else if (r.includes("skip") || r.includes("miss") || r.includes("cooldown") || r.includes("406")) map.set(lane, "skip");
          else if (r.includes("manual") || r.includes("login") || r.includes("challenge")) map.set(lane, "warn");
          else map.set(lane, "racing");
        }
        break;
      }
      case "host_blocked":
        state.hosts.set(ev.host, { host: ev.host, state: "blocked", reason: ev.reason, until_epoch_ms: ev.until_epoch_ms, updated_seq: env.seq });
        break;
      case "host_unblocked":
        state.hosts.delete(ev.host);
        break;
      case "host_cooldown":
        if (ev.active) {
          state.hosts.set(ev.host, { host: ev.host, state: "cooldown", reason: ev.reason, until_epoch_ms: ev.until_epoch_ms, publisher: ev.publisher, route: ev.route, updated_seq: env.seq });
        } else {
          state.hosts.delete(ev.host);
        }
        break;
      case "web_vpn_status":
      case "webvpn_status":
        state.webvpn = { state: ev.state, ticket_present: !!ev.ticket_present, session_valid: ev.session_valid ?? null, message: ev.message ?? null, updated_seq: env.seq };
        refreshSessionsOnce();
        break;
      case "auth_state":
        state.authSessions.set(ev.scope, {
          scope: ev.scope, label: ev.label, kind: ev.kind, state: ev.state, valid: ev.valid,
          cookie_count: ev.cookie_count || 0, base_url: ev.base_url, message: ev.message, updated_at_ms: env.ts_ms,
        });
        refreshSessionsOnce();
        break;
      case "browser_status":
        state.browser = { ...state.browser, state: ev.state, current_doi: ev.current_doi ?? null, final_url: ev.final_url ?? null, message: ev.message ?? null, updated_seq: env.seq };
        break;
      case "browser_metrics":
        state.browser = { ...state.browser, launch_count: ev.launch_count ?? state.browser.launch_count, active_sessions: ev.active_sessions ?? state.browser.active_sessions, interactive_active: !!ev.interactive_active, updated_seq: env.seq };
        break;
      case "manual_required":
        state.manualActions.set(ev.action_id, {
          action_id: ev.action_id, paper_key: ev.paper_key, doi: ev.doi, url: ev.url,
          publisher: ev.publisher, channel: ev.channel, scope: ev.scope, reason: ev.reason,
          solvable: ev.solvable !== false, instructions: ev.instructions, timeout_secs: ev.timeout_secs,
          waiting_dois: ev.waiting_dois || (ev.doi ? [ev.doi] : []),
          state: "pending", step: 1,
        });
        state.metrics.manual_required_count += 1;
        break;
      case "manual_started": {
        const cur = state.manualActions.get(ev.action_id) || { action_id: ev.action_id, doi: ev.doi, publisher: ev.publisher, url: ev.url || "", channel: "browser", solvable: true, waiting_dois: [] };
        cur.state = "in_progress";
        cur.step = 2;
        cur.live_message = ev.message || "Waiting for your login in the single managed browser…";
        state.manualActions.set(ev.action_id, cur);
        break;
      }
      case "manual_resolved": {
        const cur = state.manualActions.get(ev.action_id);
        state.manualActions.delete(ev.action_id);
        state.metrics.manual_resolved_count += 1;
        state.resolvedBanners.set(ev.action_id, {
          action_id: ev.action_id, doi: ev.doi || cur?.doi,
          publisher: ev.publisher || cur?.publisher || "Publisher",
          message: ev.message || "Session saved — cascading queued papers with 0 extra popups.",
        });
        refreshSessionsOnce();
        setTimeout(() => {
          state.resolvedBanners.delete(ev.action_id);
          renderPriorityZone();
        }, 7000);
        break;
      }
      case "manual_timeout": {
        const cur = state.manualActions.get(ev.action_id);
        if (cur) {
          cur.state = "timeout";
          cur.live_message = ev.message || "Timed out waiting for sign-in. Click to retry once.";
          cur.step = 1;
        }
        state.metrics.manual_timeout_count += 1;
        break;
      }
      case "manual_dismissed":
        state.manualActions.delete(ev.action_id);
        break;
      case "unexpected_event": {
        state.metrics.unexpected_events_count += 1;
        const p = state.papers.get(ev.paper);
        if (p) {
          if (!p.telemetry) p.telemetry = { unexpected_events: [] };
          if (!Array.isArray(p.telemetry.unexpected_events)) p.telemetry.unexpected_events = [];
          p.telemetry.unexpected_events.push(`${ev.kind}: ${ev.detail}`);
        }
        break;
      }
      default:
        break;
    }

    renderAll();
  }

  async function refreshSessionsOnce() {
    if (state.demoMode) return;
    try {
      const res = await fetch("/api/sessions", { headers: { Accept: "application/json" } });
      if (!res.ok) return;
      const data = await res.json();
      state.sessionsReport = data;
      if (Array.isArray(data.entries)) {
        for (const entry of data.entries) {
          if (entry && entry.scope) state.authSessions.set(entry.scope, entry);
        }
      }
      renderHealthRibbon();
      renderVault();
    } catch {
      // EventSource owns connection recovery
    }
  }

  function connectSSE() {
    if (eventSource) { eventSource.close(); eventSource = null; }
    setConnState("connecting");
    eventSource = new EventSource("/events");
    eventSource.addEventListener("open", () => {
      state.connected = true;
      setConnState("live");
      refreshSessionsOnce();
    });
    eventSource.addEventListener("snapshot", (e) => {
      try {
        state.connected = true;
        applySnapshot(JSON.parse(e.data));
      } catch (err) {
        console.warn("Invalid snapshot", err);
      }
    });
    eventSource.addEventListener("runtime", (e) => {
      try {
        applyEventEnvelope(JSON.parse(e.data));
      } catch (err) {
        console.warn("Invalid runtime event", err);
      }
    });
    eventSource.addEventListener("error", () => {
      state.connected = false;
      setConnState("offline");
    });
  }

  function setConnState(kind) {
    el.connDot.className = "status-dot";
    if (kind === "live") {
      const pendingManual = [...state.manualActions.values()].some((a) => a.solvable && a.state !== "resolved");
      const activeCount = [...state.papers.values()].filter((p) => p.state === "running" || p.state === "fetching" || p.state === "queued").length;
      if (pendingManual) el.connDot.classList.add("status-dot--attention");
      else if (activeCount > 0) el.connDot.classList.add("status-dot--busy");
      else el.connDot.classList.add("status-dot--live");
    } else if (kind === "connecting") {
      el.connDot.classList.add("status-dot--connecting");
    } else {
      el.connDot.classList.add("status-dot--offline");
    }
  }

  function renderAll() {
    renderHeader();
    renderHealthRibbon();
    renderPriorityZone();
    renderParsedPreview();
    renderBatchJobBar();
    renderLivePapers();
    renderSearchResults();
    renderVault();
    renderTelemetry();
    renderFooter();
  }

  function renderHeader() {
    setConnState(state.connected || state.demoMode ? "live" : "offline");
    const papers = [...state.papers.values()];
    const active = papers.filter((p) => p.state === "running" || p.state === "fetching" || p.state === "queued").length;
    const pendingManual = [...state.manualActions.values()].filter((a) => a.solvable).length;

    if (!state.connected && !state.demoMode) el.headerSummary.textContent = "Reconnecting…";
    else if (pendingManual > 0) el.headerSummary.textContent = `${pendingManual} unlock ready`;
    else if (active > 0) el.headerSummary.textContent = `${active} active · ${state.browser.active_sessions || 0} browser`;
    else if (papers.length > 0) {
      const ok = papers.filter((p) => isSuccessStatus(p.status)).length;
      el.headerSummary.textContent = `${ok}/${papers.length} ready · ${state.browser.launch_count || 0} browser`;
    } else el.headerSummary.textContent = "Idle · 0 browsers";

    const vpnIssue = state.webvpn.state === "expired" || state.webvpn.state === "missing";
    el.vaultDot.hidden = !(vpnIssue || pendingManual > 0);
  }

  function setChipDot(chipEl, level) {
    const dot = chipEl.querySelector(".chip-dot");
    if (dot) dot.className = `chip-dot chip-dot--${level}`;
  }

  function renderHealthRibbon() {
    const campusEntry = [...state.authSessions.values()].find((s) => s.kind === "campus");
    const campusOk = state.sessionsReport?.campus_direct_ok ?? campusEntry?.valid ?? null;
    if (campusOk === true) { setChipDot(el.chipCampus, "ok"); el.valCampus.textContent = "Direct OK"; }
    else if (campusOk === false) { setChipDot(el.chipCampus, "warn"); el.valCampus.textContent = "Off-campus"; }
    else { setChipDot(el.chipCampus, "neutral"); el.valCampus.textContent = "Auto"; }

    const w = state.webvpn;
    if (w.session_valid === true || w.state === "valid") { setChipDot(el.chipWebvpn, "ok"); el.valWebvpn.textContent = "Active"; }
    else if (w.state === "expired") { setChipDot(el.chipWebvpn, "warn"); el.valWebvpn.textContent = "Expired"; }
    else if (w.state === "missing" || !w.ticket_present) { setChipDot(el.chipWebvpn, "neutral"); el.valWebvpn.textContent = "Not set"; }
    else if (w.state === "unreachable") { setChipDot(el.chipWebvpn, "err"); el.valWebvpn.textContent = "Offline"; }
    else { setChipDot(el.chipWebvpn, "ok"); el.valWebvpn.textContent = w.state; }

    const activeB = state.browser.active_sessions || 0;
    const launches = state.browser.launch_count || 0;
    if (state.browser.interactive_active) { setChipDot(el.chipBrowser, "busy"); el.valBrowser.textContent = "1 sign-in"; }
    else if (activeB > 0) { setChipDot(el.chipBrowser, "ok"); el.valBrowser.textContent = `${activeB} active`; }
    else { setChipDot(el.chipBrowser, launches <= 1 ? "ok" : "warn"); el.valBrowser.textContent = launches === 0 ? "0 opened" : `${launches} total`; }

    const zoteroOk = state.sessionsReport?.zotero_ok;
    if (zoteroOk === true) { setChipDot(el.chipZotero, "ok"); el.valZotero.textContent = "Connected"; }
    else if (zoteroOk === false) { setChipDot(el.chipZotero, "neutral"); el.valZotero.textContent = "Standby"; }
    else { setChipDot(el.chipZotero, "neutral"); el.valZotero.textContent = "Auto"; }
  }

  function renderPriorityZone() {
    if (state.activeTab !== "live") {
      el.priorityZone.hidden = true;
      return;
    }
    el.priorityZone.hidden = false;
    const cards = [];

    for (const act of state.manualActions.values()) {
      if (!act.solvable) continue;
      const pub = act.publisher || inferPublisherFromDoi(act.doi) || "Publisher";
      const inProgress = act.state === "in_progress";
      const timedOut = act.state === "timeout";
      const step = act.step || (inProgress ? 2 : 1);
      const waitingList = Array.isArray(act.waiting_dois) && act.waiting_dois.length > 0
        ? act.waiting_dois
        : (act.doi ? [act.doi] : []);
      const groupCount = waitingList.length;

      const headline = groupCount > 1
        ? `${groupCount} ${pub} papers queued — sign in ONCE to unlock all ${groupCount}`
        : `${pub} needs one-time sign-in — solvable in 1 step`;
      const reasonText = inProgress
        ? (act.live_message || "Waiting for your login in the single managed browser…")
        : timedOut
        ? (act.live_message || "Previous sign-in window timed out. Ready whenever you are.")
        : (act.instructions || `Complete ${pub} SSO once; Paperforge saves the session and cascades all queued papers automatically.`);

      const steps = [
        { idx: 1, label: "Open once" },
        { idx: 2, label: "Login detected" },
        { idx: 3, label: groupCount > 1 ? `Cascade ${groupCount}` : "Verify PDF" },
        { idx: 4, label: "Saved" },
      ];

      cards.push(`
        <article class="action-card" data-action-id="${esc(act.action_id)}">
          <div class="action-card-head">
            <div class="action-card-title-wrap">
              <svg class="action-icon" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <rect x="3.25" y="7" width="9.5" height="6.75" rx="1.75" stroke="currentColor" stroke-width="1.5"/>
                <path d="M5.5 7V5.25a2.5 2.5 0 0 1 5 0V7" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
              </svg>
              <h3 class="action-card-title">${esc(headline)}</h3>
            </div>
            <span class="solvable-tag">${groupCount > 1 ? `${groupCount} queued · 1-step` : "1-step"}</span>
          </div>
          <p class="action-card-reason">${esc(reasonText)}</p>
          <div class="action-meta-row">
            ${act.doi ? `<span class="mono-chip">${esc(act.doi)}</span>` : ""}
            <span class="mono-chip">${esc(act.scope || act.channel || "session")}</span>
          </div>
          ${groupCount > 1 ? `
            <details class="grouped-dois">
              <summary>View all ${groupCount} queued ${esc(pub)} papers</summary>
              <div class="grouped-doi-list">
                ${waitingList.map((d) => `<span class="mono-chip">${esc(d)}</span>`).join("")}
              </div>
            </details>
          ` : ""}
          <div class="unlock-steps" aria-label="One-shot unlock progress">
            ${steps.map((s) => {
              const cls = s.idx < step ? "is-done" : (s.idx === step && inProgress ? "is-active" : "");
              return `<div class="unlock-step ${cls}"><span class="step-bar"></span><span class="step-label">${s.label}</span></div>`;
            }).join("")}
          </div>
          <div class="action-card-footer">
            <button type="button" class="btn-primary btn-ochre" data-unlock-action="${esc(act.action_id)}" ${inProgress ? "disabled" : ""}>
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <path d="M6.5 3.5H4.25C3.56 3.5 3 4.06 3 4.75V11.75C3 12.44 3.56 13 4.25 13H11.25C11.94 13 12.5 12.44 12.5 11.75V9.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
                <path d="M9 3H13V7M13 3L7.5 8.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>
              </svg>
              ${inProgress ? "Waiting for login…" : (groupCount > 1 ? `Unlock Once for All ${groupCount}` : "Unlock Once in Browser")}
            </button>
            <button type="button" class="btn-ghost btn-xs" data-dismiss-action="${esc(act.action_id)}">Later</button>
          </div>
        </article>
      `);
    }

    for (const banner of state.resolvedBanners.values()) {
      cards.push(`
        <article class="action-card action-card--resolved">
          <div class="action-card-head">
            <div class="action-card-title-wrap">
              <svg class="action-icon" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <circle cx="8" cy="8" r="5.75" stroke="currentColor" stroke-width="1.5"/>
                <path d="M5.5 8.15L7.15 9.8L10.65 6.3" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>
              </svg>
              <h3 class="action-card-title">${esc(banner.publisher)} unlocked &amp; verified</h3>
            </div>
            <span class="solvable-tag">Saved</span>
          </div>
          <p class="action-card-reason">${esc(banner.message)}</p>
        </article>
      `);
    }

    for (const p of state.papers.values()) {
      if (p.status !== "NOT_ENTITLED") continue;
      if (state.dismissedNotEntitled.has(p.paper)) continue;
      const pub = p.telemetry?.publisher || inferPublisherFromDoi(p.doi) || "This publisher";
      const doiLabel = p.doi || p.paper;
      cards.push(`
        <article class="action-card action-card--not-entitled">
          <div class="action-card-head">
            <div class="action-card-title-wrap">
              <svg class="action-icon" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <circle cx="8" cy="8" r="5.75" stroke="currentColor" stroke-width="1.5"/>
                <path d="M5.75 5.75L10.25 10.25" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
              </svg>
              <h3 class="action-card-title">Institution not subscribed (${esc(pub)})</h3>
            </div>
            <span class="solvable-tag">NOT_ENTITLED</span>
          </div>
          <p class="action-card-reason">${esc(p.message || "Confirmed outside institutional subscription. Stopped immediately without retries or login popups.")}</p>
          <div class="action-meta-row">
            <span class="mono-chip">${esc(doiLabel)}</span>
          </div>
          <div class="action-card-footer">
            <button type="button" class="btn-ghost btn-xs" data-copy-ill="${esc(doiLabel)}">Copy DOI / ILL Request</button>
            <button type="button" class="btn-ghost btn-xs" data-dismiss-ne="${esc(p.paper)}">Dismiss</button>
          </div>
        </article>
      `);
    }

    el.priorityZone.innerHTML = cards.join("");
  }

  function renderParsedPreview() {
    const b = state.parsedBatch;
    if (!b || !Array.isArray(b.items) || b.items.length === 0) {
      el.parsedPreview.hidden = true;
      el.parsedPreview.innerHTML = "";
      return;
    }
    el.parsedPreview.hidden = false;
    const total = b.items.length;
    const oaCount = b.items.filter((i) => i.prediction === "oa_direct").length;
    const instCount = b.items.filter((i) => i.prediction === "needs_institution" || i.prediction === "institutional_likely").length;
    const resolveCount = b.items.filter((i) => i.needs_metadata_resolution).length;

    el.parsedPreview.innerHTML = `
      <div class="job-bar-top">
        <span class="job-title">Imported ${total} references <span class="publisher-tag">${esc(b.detected_format || "batch")}</span></span>
        <button type="button" class="btn-ghost btn-xs" id="btn-clear-parsed">Dismiss</button>
      </div>
      <div class="parsed-summary-chips">
        ${oaCount ? `<span class="avail-pill avail-pill--oa">${oaCount} OA direct</span>` : ""}
        ${instCount ? `<span class="avail-pill avail-pill--campus">${instCount} Campus/WebVPN</span>` : ""}
        ${resolveCount ? `<span class="avail-pill avail-pill--unknown">${resolveCount} title resolve</span>` : ""}
      </div>
      <div class="job-controls-row">
        <div class="job-btn-group">
          <button type="button" class="btn-primary btn-xs" id="btn-start-parsed">Fetch All ${total}</button>
          <button type="button" class="btn-ghost btn-xs" id="btn-parsed-bib">Export .bib</button>
        </div>
      </div>
    `;
  }

  function renderBatchJobBar() {
    const jobs = [...state.jobs.values()];
    if (jobs.length === 0) {
      el.batchJobBar.hidden = true;
      el.batchJobBar.innerHTML = "";
      return;
    }
    const job = jobs[jobs.length - 1];
    const counts = job.counts || {};
    const total = Math.max(1, job.total || state.papers.size || 1);
    const ready = (counts.ready || 0);
    const manual = (counts.manual_required || 0) + (counts.unlocking || 0);
    const err = (counts.not_entitled || 0) + (counts.failed || 0) + (counts.cancelled || 0);
    const pctOk = Math.min(100, Math.round((ready / total) * 100));
    const pctWarn = Math.min(100 - pctOk, Math.round((manual / total) * 100));
    const pctErr = Math.min(100 - pctOk - pctWarn, Math.round((err / total) * 100));
    const speed = job.papers_per_sec ? `${Number(job.papers_per_sec).toFixed(1)}/s` : "—";
    const eta = job.eta_ms ? `ETA ${formatLatency(job.eta_ms)}` : "";
    const isPaused = job.state === "paused";

    el.batchJobBar.hidden = false;
    el.batchJobBar.innerHTML = `
      <div class="job-bar-top">
        <span class="job-title">
          ${esc(job.name || job.job_id)}
          <span class="status-badge ${isPaused ? "status-badge--warn" : job.state === "completed" ? "status-badge--ok" : "status-badge--busy"}">${esc(job.state || "running")}</span>
        </span>
        <span class="job-stats">${ready}/${total} ready · ${speed}${eta ? ` · ${eta}` : ""}</span>
      </div>
      <div class="job-progress-track" role="progressbar" aria-valuenow="${pctOk}" aria-valuemin="0" aria-valuemax="100">
        <div class="job-progress-ok" style="width:${pctOk}%"></div>
        <div class="job-progress-warn" style="width:${pctWarn}%"></div>
        <div class="job-progress-err" style="width:${pctErr}%"></div>
      </div>
      <div class="job-controls-row">
        <div class="job-btn-group">
          <button type="button" class="btn-ghost btn-xs" data-job-cmd="${isPaused ? "resume" : "pause"}" data-job-id="${esc(job.job_id)}">${isPaused ? "Resume" : "Pause"}</button>
          <button type="button" class="btn-ghost btn-xs" data-job-cmd="retry_failed" data-job-id="${esc(job.job_id)}">Retry Failed</button>
          <button type="button" class="btn-ghost btn-xs" data-job-cmd="cancel" data-job-id="${esc(job.job_id)}">Cancel</button>
        </div>
        <div class="job-btn-group">
          <button type="button" class="btn-primary btn-xs" id="btn-export-paperforge" data-job-id="${esc(job.job_id)}">PaperForge Bundle</button>
          <button type="button" class="btn-ghost btn-xs" id="btn-export-live-bib" data-job-id="${esc(job.job_id)}">BibTeX</button>
        </div>
      </div>
    `;
  }

  function detectOriginalFormat(p) {
    const t = p.telemetry || {};
    const raw = (p.original_format || t.original_format || "").toLowerCase();
    if (raw === "jats_xml" || raw === "jatsxml" || raw === "xml") return "xml";
    if (raw === "html" || raw === "htm") return "html";
    if (raw === "clipper_md" || raw === "markdown" || raw === "md") return "md";
    if (raw === "pdf") return "pdf";
    const path = (p.path || "").toLowerCase();
    if (path.endsWith(".xml") || path.endsWith(".nxml")) return "xml";
    if (path.endsWith(".html") || path.endsWith(".htm")) return "html";
    if (path.endsWith(".md")) return "md";
    if (path.endsWith(".pdf")) return "pdf";
    return null;
  }

  function renderFormatBadges(p) {
    const t = p.telemetry || {};
    const orig = detectOriginalFormat(p);
    const origin = p.pdf_origin || t.pdf_origin;
    const pfReady = p.paperforge_ready ?? t.paperforge_ready ?? Boolean(p.synthesized_pdf_path || (isSuccessStatus(p.status) && p.path));

    const tags = [];
    if (orig === "xml" || origin === "synthesized_from_jats_xml") {
      tags.push(`<span class="format-tag format-tag--xml">XML</span>`);
    } else if (orig === "html" || origin === "synthesized_from_html") {
      tags.push(`<span class="format-tag format-tag--html">HTML</span>`);
    } else if (orig === "md") {
      tags.push(`<span class="format-tag format-tag--md">Clipper MD</span>`);
    } else if (isSuccessStatus(p.status) || orig === "pdf") {
      tags.push(`<span class="format-tag format-tag--pdf">PDF</span>`);
    }
    if (p.fulltext_md_path && orig !== "md") {
      tags.push(`<span class="format-tag format-tag--md">Clipper MD</span>`);
    }
    if (pfReady && isSuccessStatus(p.status)) {
      tags.push(`<span class="format-tag format-tag--pf">PaperForge Ready</span>`);
    }
    return tags.join("");
  }

  function renderLivePapers() {
    const items = [...state.papers.values()].sort((a, b) => (b.updated_seq || 0) - (a.updated_seq || 0));
    if (items.length === 0) {
      el.papersList.innerHTML = "";
      el.papersEmpty.hidden = false;
      return;
    }
    el.papersEmpty.hidden = true;

    el.papersList.innerHTML = items.map((p) => {
      const doiText = p.doi || p.paper;
      const pub = p.telemetry?.publisher || inferPublisherFromDoi(p.doi) || p.provider || "";
      const isRunning = p.state === "running" || p.state === "fetching" || p.state === "queued";
      const tierInfo = formatCacheTier(p.telemetry?.cache_tier);
      const lat = formatLatency(p.telemetry?.latency_ms ?? p.elapsed_ms);

      let badgeText = "";
      let badgeCls = "latency-badge--active";
      if (isRunning) {
        badgeText = FSM_LABELS[p.lifecycle_state] || "Racing lanes…";
        badgeCls = "latency-badge--active";
      } else if (isSuccessStatus(p.status)) {
        badgeText = lat ? `${lat} · ${tierInfo.label}` : tierInfo.label;
        badgeCls = tierInfo.cls === "warm" ? "latency-badge--warm" : "latency-badge--cold";
      } else if (p.status === "NOT_ENTITLED") {
        badgeText = "Not entitled";
        badgeCls = "latency-badge--err";
      } else if (["MANUAL_REQUIRED", "NEEDS_LOGIN", "CHALLENGE"].includes(p.status)) {
        badgeText = "1-step unlock";
        badgeCls = "latency-badge--warn";
      } else {
        badgeText = p.status || p.state || "Done";
        badgeCls = "latency-badge--err";
      }

      const laneStates = state.routeHistory.get(p.paper) || new Map();
      const bOpens = p.telemetry?.browser_opens ?? 0;
      const msg = p.message || (isSuccessStatus(p.status)
        ? `Verified via ${p.telemetry?.route_used || p.provider || "route"}`
        : p.status || "");

      const lc = p.lifecycle_state;
      const lcLabel = FSM_LABELS[lc] || (isSuccessStatus(p.status) ? "Ready" : null);
      const lcCls = lc === "ready" || isSuccessStatus(p.status)
        ? "fsm-stage--ready"
        : lc === "manual_required" || lc === "unlocking"
        ? "fsm-stage--manual"
        : lc === "not_entitled" || lc === "failed"
        ? "fsm-stage--err"
        : isRunning
        ? "fsm-stage--active"
        : "";

      const origFmt = detectOriginalFormat(p);
      const showJournalPdfBtn = isSuccessStatus(p.status) && (origFmt !== "pdf" || Boolean(p.fulltext_md_path || p.canonical_json_path));

      return `
        <div class="paper-row" data-paper="${esc(p.paper)}">
          <div class="paper-row-top">
            <div class="paper-id-cluster">
              <span class="paper-doi" title="${esc(doiText)}">${esc(doiText)}</span>
              ${pub ? `<span class="publisher-tag">${esc(pub)}</span>` : ""}
              ${renderFormatBadges(p)}
            </div>
            <span class="latency-badge ${badgeCls}">${esc(badgeText)}</span>
          </div>
          <div class="paper-subtitle">
            <span class="paper-msg">${esc(msg)}</span>
            <span class="browser-pill ${bOpens === 0 ? "browser-pill--zero" : ""}">${bOpens === 0 ? "0 browsers" : `${bOpens} browser`}</span>
          </div>
          ${(lcLabel || showJournalPdfBtn) ? `
            <div class="fsm-strip">
              ${lcLabel ? `<span class="fsm-stage ${lcCls}">FSM: ${esc(lcLabel)}</span>` : `<span></span>`}
              ${showJournalPdfBtn ? `<button type="button" class="btn-journal-pdf" data-render-pdf-paper="${esc(p.paper)}" title="Render journal-typeset selectable PDF on demand">Journal PDF</button>` : ""}
            </div>
          ` : ""}
          <div class="lane-strip" aria-label="Parallel acquisition lanes">
            ${LANES.map((l) => {
              const st = laneStates.get(l.key) || "";
              const cls = st ? `lane-pill--${st}` : "";
              return `<span class="lane-pill ${cls}">${l.label}</span>`;
            }).join("")}
          </div>
        </div>
      `;
    }).join("");
  }

  function formatAvailabilityBadge(hit) {
    const raw = Array.isArray(hit.availability) ? hit.availability[0] : (hit.availability || hit.hint || "");
    const s = String(raw).toLowerCase();
    if (s.includes("oa_pdf") || hit.oa_pdf_url) return { cls: "avail-pill--oa", text: "OA PDF" };
    if (s.includes("pmc") || hit.pmcid) return { cls: "avail-pill--pmc", text: "PMC XML" };
    if (s.includes("preprint")) return { cls: "avail-pill--oa", text: "Preprint" };
    if (s.includes("not_entitled")) return { cls: "avail-pill--ne", text: "Not Entitled" };
    if (s.includes("institution") || s.includes("campus")) return { cls: "avail-pill--campus", text: "Campus / Unlock" };
    return { cls: "avail-pill--unknown", text: "Check Route" };
  }

  function renderSearchResults() {
    el.searchMeta.textContent = state.searchMeta;
    if (state.searchHits.length === 0) {
      el.searchResultsList.innerHTML = "";
      el.searchEmpty.hidden = false;
      el.searchActionBar.hidden = true;
      return;
    }
    el.searchEmpty.hidden = true;
    el.searchActionBar.hidden = false;
    el.searchSelectedLabel.textContent = `${state.selectedSearchIndices.size} selected`;
    el.searchSelectAll.checked = state.selectedSearchIndices.size === state.searchHits.length && state.searchHits.length > 0;

    el.searchResultsList.innerHTML = state.searchHits.map((hit, idx) => {
      const checked = state.selectedSearchIndices.has(idx);
      const avail = formatAvailabilityBadge(hit);
      const authors = Array.isArray(hit.authors) && hit.authors.length > 0
        ? hit.authors.slice(0, 2).join(", ") + (hit.authors.length > 2 ? " et al." : "")
        : "";
      const venue = hit.venue || hit.journal || "";
      const year = hit.year || "";
      const cites = hit.citation_count ?? hit.cited_by_count;
      const metaLine = [authors, venue, year].filter(Boolean).join(" · ");
      const idChip = hit.doi || hit.pmcid || (hit.pmid ? `PMID:${hit.pmid}` : "") || (hit.arxiv_id ? `arXiv:${hit.arxiv_id}` : "");
      const sources = Array.isArray(hit.sources) ? hit.sources.slice(0, 3).join(", ") : "";

      return `
        <div class="search-hit">
          <input type="checkbox" class="search-hit-check" data-hit-idx="${idx}" ${checked ? "checked" : ""} aria-label="Select ${esc(hit.title)}" />
          <div class="search-hit-body">
            <h3 class="search-hit-title">${esc(hit.title || idChip || "Untitled paper")}</h3>
            <div class="search-hit-meta">${esc(metaLine)}</div>
            <div class="search-hit-badges">
              <span class="avail-pill ${avail.cls}">${esc(avail.text)}</span>
              ${idChip ? `<span class="mono-chip">${esc(idChip)}</span>` : ""}
              ${cites !== undefined && cites !== null ? `<span class="publisher-tag">${cites} cites</span>` : ""}
              ${sources ? `<span class="mono-dim">${esc(sources)}</span>` : ""}
            </div>
          </div>
        </div>
      `;
    }).join("");
  }

  function renderVault() {
    const campusEntry = [...state.authSessions.values()].find((s) => s.kind === "campus");
    const campusOk = state.sessionsReport?.campus_direct_ok ?? campusEntry?.valid ?? null;
    if (campusOk === true) {
      el.vaultCampusBadge.className = "status-badge status-badge--ok";
      el.vaultCampusBadge.textContent = "Reachable";
      el.vaultCampusDesc.textContent = campusEntry?.message || "Direct institutional IP active (preferred for Springer & OA)";
    } else if (campusOk === false) {
      el.vaultCampusBadge.className = "status-badge status-badge--warn";
      el.vaultCampusBadge.textContent = "Off-campus";
      el.vaultCampusDesc.textContent = campusEntry?.message || "Using WebVPN / CARSI gateway for subscribed publishers";
    } else {
      el.vaultCampusBadge.className = "status-badge status-badge--neutral";
      el.vaultCampusBadge.textContent = "Auto";
      el.vaultCampusDesc.textContent = "Auto-detects campus direct route with gateway fallback";
    }

    const w = state.webvpn;
    const reportKind = state.sessionsReport?.webvpn_kind;
    if (reportKind && ["zju_wrd", "wrd", "carsi", "openathens", "ezproxy", "custom"].includes(reportKind)) {
      el.schoolSelect.value = reportKind;
    }
    if (w.session_valid === true || w.state === "valid") {
      el.vaultWebvpnBadge.className = "status-badge status-badge--ok";
      el.vaultWebvpnBadge.textContent = "Ticket Valid";
      el.vaultWebvpnDesc.textContent = w.message || "Gateway cookie jar verified · passwords not stored";
    } else if (w.state === "expired") {
      el.vaultWebvpnBadge.className = "status-badge status-badge--warn";
      el.vaultWebvpnBadge.textContent = "Expired";
      el.vaultWebvpnDesc.textContent = w.message || "Ticket expired — click One-Click Login once to renew";
    } else if (w.state === "unreachable") {
      el.vaultWebvpnBadge.className = "status-badge status-badge--err";
      el.vaultWebvpnBadge.textContent = "Unreachable";
      el.vaultWebvpnDesc.textContent = w.message || "Transient network error (ticket kept intact)";
    } else {
      el.vaultWebvpnBadge.className = "status-badge status-badge--neutral";
      el.vaultWebvpnBadge.textContent = w.ticket_present ? "Loaded" : "Not Set";
      el.vaultWebvpnDesc.textContent = w.message || "Configure once per school (WRD / CARSI / EZproxy) for seamless access";
    }

    const zoteroOk = state.sessionsReport?.zotero_ok;
    if (zoteroOk === true) {
      el.vaultZoteroBadge.className = "status-badge status-badge--ok";
      el.vaultZoteroBadge.textContent = "Connected";
      el.vaultZoteroDesc.textContent = "Zotero 10+ Local API ready on 127.0.0.1:23119";
    } else {
      el.vaultZoteroBadge.className = "status-badge status-badge--neutral";
      el.vaultZoteroBadge.textContent = "Standby";
      el.vaultZoteroDesc.textContent = "Auto-reuses existing Zotero PDFs; start Zotero to push attachments";
    }

    const pubEntries = [...state.authSessions.values()].filter((s) => s.kind !== "campus" && s.kind !== "webvpn");
    const activeCount = pubEntries.filter((s) => s.valid === true || s.state === "valid" || s.state === "present").length;
    el.vaultSessionCount.textContent = `${activeCount} active`;

    // 1-Time Onboarding Checklist
    const step1 = campusOk === true || w.session_valid === true || w.state === "valid";
    const step2 = activeCount > 0;
    const step3 = zoteroOk === true;
    const doneSteps = [step1, step2, step3].filter(Boolean).length;
    el.onboardingProgress.textContent = `${doneSteps}/3 ready`;
    el.onboardingList.innerHTML = [
      { label: "1. Campus / SSO", ok: step1, state: step1 ? "Verified" : "Set gateway" },
      { label: "2. Publisher Cookies", ok: step2, state: step2 ? `${activeCount} saved` : "Auto-saved on 1st unlock" },
      { label: "3. Zotero Bridge", ok: step3, state: step3 ? "Connected" : "Optional local" },
    ].map((st) => `
      <div class="onboard-step ${st.ok ? "is-ok" : ""}">
        <span class="onboard-step-label">${esc(st.label)}</span>
        <span class="onboard-step-state">${esc(st.state)}</span>
      </div>
    `).join("");

    if (pubEntries.length === 0) {
      el.publisherSessionsList.innerHTML = `
        <div class="list-item">
          <div class="list-item-main">
            <span class="list-item-title">No saved publisher cookies yet</span>
            <span class="list-item-sub">Publisher &amp; CARSI sessions appear here automatically after your first 1-step unlock.</span>
          </div>
        </div>
      `;
    } else {
      el.publisherSessionsList.innerHTML = pubEntries.map((s) => {
        const badge = s.valid === true || s.state === "valid"
          ? { cls: "status-badge--ok", text: "Active" }
          : s.state === "expired"
          ? { cls: "status-badge--warn", text: "Expired" }
          : s.state === "present"
          ? { cls: "status-badge--ok", text: "Saved" }
          : { cls: "status-badge--neutral", text: s.state || "Idle" };
        const kindPrefix = ["carsi", "shibboleth", "openathens"].includes(s.kind) ? `${s.kind.toUpperCase()} · ` : "";
        const cookieMeta = s.cookie_count > 0 ? `${s.cookie_count} cookies` : "profile ready";
        const subText = s.message ? `${kindPrefix}${cookieMeta} · ${s.message}` : `${kindPrefix}${cookieMeta}`;
        return `
          <div class="list-item">
            <div class="list-item-main">
              <span class="list-item-title">${esc(s.label || s.scope)}</span>
              <span class="list-item-sub">${esc(subText)}</span>
            </div>
            <div class="list-item-right">
              <span class="status-badge ${badge.cls}">${esc(badge.text)}</span>
            </div>
          </div>
        `;
      }).join("");
    }

    const hosts = [...state.hosts.values()];
    if (hosts.length === 0) {
      el.cooldownsBlock.hidden = true;
    } else {
      el.cooldownsBlock.hidden = false;
      el.cooldownCount.textContent = `${hosts.length} cooling`;
      el.cooldownsList.innerHTML = hosts.map((h) => `
        <div class="list-item">
          <div class="list-item-main">
            <span class="list-item-title">${esc(h.publisher || h.host)} <span class="mono-dim">${esc(h.route || "")}</span></span>
            <span class="list-item-sub">${esc(h.reason)}</span>
          </div>
          <span class="status-badge status-badge--warn">Cooldown</span>
        </div>
      `).join("");
    }
  }

  function renderTelemetry() {
    const m = state.metrics;
    const launches = state.browser.launch_count || 0;
    el.statBrowsers.textContent = String(launches);
    el.statBrowsers.className = `metric-val ${launches <= 1 ? "metric-val--jade" : "metric-val--warn"}`;
    el.statManual.textContent = String(m.manual_resolved_count || 0);
    const warmTotal = (m.warm_daemon_tasks || 0) + (m.warm_cache_hits || 0) + (m.local_reuses || 0);
    el.statCacheSplit.textContent = `${m.cold_network_tasks || 0} / ${warmTotal}`;
    el.statUnexpected.textContent = String(m.unexpected_events_count || 0);
    el.statUnexpected.className = `metric-val ${(m.unexpected_events_count || 0) > 0 ? "metric-val--warn" : ""}`;

    const tasks = [...state.papers.values()].sort((a, b) => (b.updated_seq || 0) - (a.updated_seq || 0));
    el.telemetryCount.textContent = `${tasks.length} task${tasks.length === 1 ? "" : "s"}`;

    if (tasks.length === 0) {
      el.telemetryList.innerHTML = `
        <div class="list-item">
          <div class="list-item-main">
            <span class="list-item-title">No task telemetry yet</span>
            <span class="list-item-sub">Latency, Cold vs Cache tier, browser opens, and unexpected events stream here live.</span>
          </div>
        </div>
      `;
    } else {
      el.telemetryList.innerHTML = tasks.map((p) => {
        const t = p.telemetry || {};
        const tier = formatCacheTier(t.cache_tier);
        const lat = formatLatency(t.latency_ms ?? p.elapsed_ms);
        const bOpens = t.browser_opens ?? 0;
        const mActs = t.manual_interventions ?? 0;
        const unexpected = Array.isArray(t.unexpected_events) ? t.unexpected_events : [];
        const statusCls = isSuccessStatus(p.status) ? "status-badge--ok"
          : p.status === "NOT_ENTITLED" ? "status-badge--err"
          : ["MANUAL_REQUIRED", "NEEDS_LOGIN", "CHALLENGE"].includes(p.status) ? "status-badge--warn"
          : "status-badge--busy";

        return `
          <div class="telem-row">
            <div class="telem-head">
              <span class="paper-doi">${esc(p.doi || p.paper)}</span>
              <span class="status-badge ${statusCls}">${esc(p.status || p.state)}</span>
            </div>
            <div class="telem-metrics">
              <span>Route: <strong>${esc(t.route_used || p.provider || "—")}</strong></span>
              <span>${esc(tier.label)}${lat ? ` · ${lat}` : ""}</span>
              <span>Browsers: <strong>${bOpens}</strong></span>
              <span>Manual: <strong>${mActs}</strong></span>
            </div>
            ${unexpected.map((u) => `<div class="telem-unexpected">${esc(u)}</div>`).join("")}
          </div>
        `;
      }).join("");
    }

    el.sseSeq.textContent = `seq #${state.seq}`;
    const recent = state.recentEvents.slice(-18).reverse();
    el.sseLog.innerHTML = recent.map((env) => {
      const ev = env.event || {};
      const detail = ev.doi || ev.paper || ev.host || ev.scope || ev.state || ev.message || "";
      return `<div class="sse-line"><span class="sse-seq-num">#${env.seq}</span><span class="sse-type">${esc(ev.type)}</span><span>${esc(detail)}</span></div>`;
    }).join("");
  }

  function renderFooter() {
    const modeLabel = state.demoMode ? "Preview Mode" : `Daemon ${state.daemon.listen || "127.0.0.1"}`;
    el.footerDaemon.textContent = `${modeLabel} · v${state.daemon.version || "0.1.0"}`;
    el.footerHint.textContent = state.demoMode ? "Simulated SSE events" : `EventSource · seq #${state.seq}`;
  }

  function switchTab(tabName) {
    state.activeTab = tabName;
    document.querySelectorAll(".tab-btn").forEach((btn) => {
      const active = btn.dataset.tab === tabName;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", String(active));
    });
    ["live", "search", "vault", "telemetry"].forEach((name) => {
      const panel = document.getElementById(`panel-${name}`);
      if (panel) {
        const active = name === tabName;
        panel.hidden = !active;
        panel.classList.toggle("is-active", active);
      }
    });
    renderPriorityZone();
  }

  function setCompact(isCompact) {
    state.compact = isCompact;
    el.root.setAttribute("data-compact", String(isCompact));
    el.compactToggle.setAttribute("aria-pressed", String(isCompact));
  }

  // API Calls
  async function runSmartInput(raw) {
    const trimmed = raw.trim();
    if (!trimmed) return;

    if (looksLikeDirectIdentifier(trimmed)) {
      if (trimmed.includes("\n") || /@article|TY\s+-/i.test(trimmed)) {
        await parseDroppedOrPasted({ text: trimmed });
      } else {
        await submitFetch([trimmed]);
      }
    } else {
      el.searchQueryInput.value = trimmed;
      switchTab("search");
      await runSearch();
    }
  }

  async function submitFetch(identifiers) {
    if (!identifiers || identifiers.length === 0) return;
    el.fetchSubmit.disabled = true;
    try {
      if (state.demoMode) {
        for (const id of identifiers) {
          const key = id.startsWith("10.") ? `doi:${id}` : id;
          applyEventEnvelope({
            seq: state.seq + 1,
            ts_ms: Date.now(),
            event: { type: "paper_status", paper: key, doi: id.startsWith("10.") ? id : null, state: "running", provider: "openalex", message: "Racing OA, TDM & Campus Direct lanes…" },
          });
          state.routeHistory.set(key, new Map([["local", "skip"], ["oa", "racing"], ["direct", "racing"]]));
        }
        switchTab("live");
        showToast(`Queued ${identifiers.length} paper(s)`);
        return;
      }
      const res = await fetch("/api/fetch", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ identifiers, interactive: true }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      switchTab("live");
      showToast(`Fetched / queued ${identifiers.length} paper(s)`);
    } catch (err) {
      showToast(`Fetch error: ${err.message}`);
    } finally {
      el.fetchSubmit.disabled = false;
    }
  }

  async function parseDroppedOrPasted(payload) {
    try {
      if (state.demoMode) {
        state.parsedBatch = {
          detected_format: payload.filename ? payload.filename.split(".").pop() : "text",
          items: [
            { raw: "10.1038/s41591-024-03112-8", doi: "10.1038/s41591-024-03112-8", prediction: "needs_institution", needs_metadata_resolution: false },
            { raw: "10.1016/j.lancet.2024.11.019", doi: "10.1016/j.lancet.2024.11.019", prediction: "needs_institution", needs_metadata_resolution: false },
            { raw: "10.1186/s13054-024-04991-x", doi: "10.1186/s13054-024-04991-x", prediction: "oa_direct", needs_metadata_resolution: false },
          ],
        };
        switchTab("live");
        renderParsedPreview();
        showToast("Parsed 3 references");
        return;
      }
      const res = await fetch("/api/parse-input", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      state.parsedBatch = body;
      switchTab("live");
      renderParsedPreview();
      showToast(`Parsed ${(body.items || []).length} references`);
    } catch (err) {
      showToast(`Parse error: ${err.message}`);
    }
  }

  async function runSearch() {
    const query = el.searchQueryInput.value.trim();
    if (!query) return;
    el.btnRunSearch.disabled = true;
    try {
      if (state.demoMode) {
        loadDemoSearchHits(query);
        renderSearchResults();
        return;
      }
      const yearFrom = el.searchYearFrom.value ? Number(el.searchYearFrom.value) : null;
      const res = await fetch("/api/search", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          query,
          year_from: yearFrom,
          oa_only: el.searchOaOnly.checked,
          sort: el.searchSort.value,
          limit: 25,
        }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      state.searchHits = Array.isArray(body.hits) ? body.hits : [];
      state.selectedSearchIndices.clear();
      const elapsed = body.elapsed_ms ? ` · ${body.elapsed_ms} ms` : "";
      state.searchMeta = `${state.searchHits.length} hits${elapsed}`;
      renderSearchResults();
    } catch (err) {
      showToast(`Search failed: ${err.message}`);
    } finally {
      el.btnRunSearch.disabled = false;
    }
  }

  async function controlJob(jobId, command) {
    try {
      if (state.demoMode) {
        const j = state.jobs.get(jobId);
        if (j) {
          j.state = command === "pause" ? "paused" : command === "cancel" ? "cancelled" : "running";
          renderBatchJobBar();
          showToast(`Job ${command}`);
        }
        return;
      }
      const res = await fetch("/api/jobs/control", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ job_id: jobId, command }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      showToast(`Job ${command} applied`);
    } catch (err) {
      showToast(`Job control error: ${err.message}`);
    }
  }

  async function exportCitations(format, dois, jobId = null) {
    try {
      if (state.demoMode) {
        showToast(`Exported ${dois.length} citations (${format.toUpperCase()})`);
        return;
      }
      const res = await fetch("/api/export/citations", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ format, dois, job_id: jobId }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      if (body.content) {
        const blob = new Blob([body.content], { type: body.mime || "text/plain;charset=utf-8" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = body.filename || `paperforge-citations.${format === "csl-json" ? "json" : format}`;
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
        showToast(`Downloaded ${a.download}`);
      } else {
        showToast(body.path ? `Saved ${body.path}` : "Citations exported");
      }
    } catch (err) {
      showToast(`Export error: ${err.message}`);
    }
  }

  async function exportPaperForge(jobId) {
    try {
      if (state.demoMode) {
        showToast("PaperForge bundle ready (PDF + canonical.json + fulltext.md)");
        return;
      }
      const res = await fetch("/api/export/paperforge", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ job_id: jobId }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      showToast(`PaperForge bundle exported (${body.count || 0} papers)`);
    } catch (err) {
      showToast(`PaperForge export error: ${err.message}`);
    }
  }

  async function renderJournalPdf(paperKey, btnEl) {
    const p = state.papers.get(paperKey);
    if (!p) return;
    if (btnEl) btnEl.disabled = true;
    try {
      if (state.demoMode) {
        showToast("Journal PDF ready (preview mode: requires live daemon)");
        return;
      }
      const res = await fetch("/api/render-pdf", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          path: p.path || p.canonical_json_path || p.fulltext_md_path || null,
          doi: p.doi || null,
          paper: p.paper,
        }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      if (!body.pdf_base64) throw new Error("missing pdf_base64 in response");

      const raw = atob(body.pdf_base64);
      const bytes = new Uint8Array(raw.length);
      for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
      const blob = new Blob([bytes], { type: "application/pdf" });
      const blobUrl = URL.createObjectURL(blob);
      const win = window.open(blobUrl, "_blank", "noopener");
      if (!win) {
        const a = document.createElement("a");
        a.href = blobUrl;
        a.download = body.filename || "journal-article.pdf";
        document.body.appendChild(a);
        a.click();
        a.remove();
      }
      setTimeout(() => URL.revokeObjectURL(blobUrl), 60000);
      showToast(`Journal PDF (${body.engine || "typeset"}): ${body.filename || "ready"}`);
    } catch (err) {
      showToast(`Journal PDF error: ${err.message}`);
    } finally {
      if (btnEl) btnEl.disabled = false;
    }
  }

  async function triggerManualStart(payload) {
    if (state.demoMode) {
      simulateDemoUnlock(payload.action_id);
      return;
    }
    try {
      const res = await fetch("/api/manual/start", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(body.error || `HTTP ${res.status}`);
      showToast("Opened single managed browser window");
    } catch (err) {
      showToast(`Unlock error: ${err.message}`);
    }
  }

  async function reloadAuth() {
    el.btnReloadAuth.disabled = true;
    try {
      if (state.demoMode) { showToast("Session vault reloaded (demo)"); return; }
      const res = await fetch("/api/auth/reload", { method: "POST" });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      await refreshSessionsOnce();
      showToast("Auth & cookies reloaded");
    } catch (err) {
      showToast(`Reload failed: ${err.message}`);
    } finally {
      el.btnReloadAuth.disabled = false;
    }
  }

  // Demo simulation (?demo=live|search|unlock|vault|telemetry|compact)
  function loadDemoSearchHits(query) {
    el.searchQueryInput.value = query;
    state.searchMeta = "5 fused hits · 240 ms (6 sources)";
    state.searchHits = [
      {
        title: "Deep learning reconstruction for accelerated knee MRI meniscus tear detection",
        authors: ["Y. Chen", "L. Zhang", "M. Wang"],
        venue: "Radiology",
        year: 2024,
        doi: "10.1148/radiol.240812",
        citation_count: 47,
        availability: ["oa_pdf"],
        oa_pdf_url: "https://example.org/oa.pdf",
        sources: ["OpenAlex", "PubMed", "EuropePMC"],
      },
      {
        title: "Automated meniscal segmentation and clinical grading in multi-center 3T MRI",
        authors: ["K. Sato", "R. Patel"],
        venue: "European Radiology",
        year: 2024,
        doi: "10.1007/s00330-024-10912-3",
        citation_count: 29,
        availability: ["institutional_likely"],
        sources: ["OpenAlex", "Crossref"],
      },
      {
        title: "Zero-shot foundation models for musculoskeletal MRI triage: systematic evaluation",
        authors: ["J. Miller", "H. Liu", "A. Gomez"],
        venue: "PMC Open Access",
        year: 2025,
        doi: "10.1186/s13054-024-04991-x",
        pmcid: "PMC11429811",
        citation_count: 18,
        availability: ["pmc_xml"],
        sources: ["EuropePMC", "PubMed"],
      },
      {
        title: "Self-supervised knee cartilage and meniscus representation learning",
        authors: ["S. Park", "D. Kim"],
        venue: "arXiv cs.CV",
        year: 2025,
        arxiv_id: "2501.04118",
        citation_count: 11,
        availability: ["preprint"],
        sources: ["arXiv", "SemanticScholar"],
      },
      {
        title: "Long-term outcomes after arthroscopic meniscal repair vs partial meniscectomy",
        authors: ["T. Brown"],
        venue: "NEJM",
        year: 2024,
        doi: "10.1056/nejmoa2408811",
        citation_count: 84,
        availability: ["not_entitled"],
        sources: ["Crossref", "PubMed"],
      },
    ];
    state.selectedSearchIndices = new Set([0, 1, 2]);
  }

  function initDemoMode(mode) {
    state.demoMode = mode;
    state.connected = true;
    const now = Date.now();

    const demoSnap = {
      seq: 58,
      daemon: { listen: "127.0.0.1:18737", version: "0.1.0", started_at_ms: now - 180000, ui_url: window.location.origin },
      webvpn: { state: "valid", ticket_present: true, session_valid: true, message: "ZJU WRD gateway cookie jar verified · auto-reloads on update", updated_seq: 12 },
      browser: { state: mode === "unlock" ? "interactive_wait" : "idle", current_doi: mode === "unlock" ? "10.1016/j.lancet.2024.11.019" : null, launch_count: 1, active_sessions: mode === "unlock" ? 1 : 0, interactive_active: mode === "unlock", updated_seq: 50 },
      auth_sessions: {
        "campus:zju": { scope: "campus:zju", label: "Campus Direct (ZJU)", kind: "campus", state: "valid", valid: true, cookie_count: 0, message: "Direct institutional IP active (auto-selected for Springer)" },
        "carsi:elsevier": { scope: "carsi:elsevier", label: "Elsevier CARSI / ScienceDirect", kind: "carsi", state: mode === "vault" ? "valid" : "expired", valid: mode === "vault", cookie_count: mode === "vault" ? 5 : 0, message: mode === "vault" ? "Saved SSO cookie · 1-step unlocked for all 8 queued DOIs" : "Needs 1-step campus SSO unlock" },
        "publisher:springer": { scope: "publisher:springer", label: "Springer Nature / BMC", kind: "publisher", state: "valid", valid: true, cookie_count: 4, message: "Campus Direct · reused 11× · 0 popups" },
        "publisher:wiley": { scope: "publisher:wiley", label: "Wiley Online Library", kind: "publisher", state: "valid", valid: true, cookie_count: 6, message: "Saved session · reused 7× · 0 popups" },
      },
      hosts: {
        "link.springer.com": { host: "link.springer.com", state: "cooldown", publisher: "Springer Nature", route: "institution_webvpn", reason: "WebVPN exit IP HTTP 406 — fell back to Campus Direct cleanly", until_epoch_ms: now + 300000, updated_seq: 31 },
      },
      jobs: {
        "job_knee_mri_2025": {
          job_id: "job_knee_mri_2025",
          name: "Batch · knee-mri-review.bib",
          state: "running",
          total: 12,
          counts: { ready: 7, manual_required: 3, racing_lanes: 1, not_entitled: 1 },
          papers_per_sec: 4.8,
          eta_ms: 1900,
        },
      },
      papers: {
        "doi:10.1038/s41591-024-03112-8": {
          paper: "doi:10.1038/s41591-024-03112-8", doi: "10.1038/s41591-024-03112-8", state: "done", lifecycle_state: "ready",
          status: "FETCHED_INSTITUTION", provider: "institution", original_format: "pdf", pdf_origin: "native_publisher_pdf", paperforge_ready: true,
          message: "Verified PDF (14 pages) via Campus Direct after WebVPN 406 fallback", elapsed_ms: 412,
          lanes: ["local", "oa", "webvpn", "direct"],
          telemetry: { latency_ms: 412, cache_tier: "warm_daemon", route_used: "institution_direct", publisher: "Springer Nature", browser_opens: 0, manual_interventions: 0, unexpected_events: ["webvpn_406: Springer CDN blocked WebVPN IP -> Campus Direct fallback succeeded"] },
          updated_seq: 55,
        },
        "doi:10.1302/0301-620x.106b4.bjj-2023-0812": {
          paper: "doi:10.1302/0301-620x.106b4.bjj-2023-0812", doi: "10.1302/0301-620x.106b4.bjj-2023-0812", state: "done", lifecycle_state: "ready",
          status: "FETCHED_OA", provider: "ncbi_pmc", original_format: "jats_xml", pdf_origin: "synthesized_from_jats_xml", paperforge_ready: true,
          message: "PMC JATS XML -> canonical.json + searchable PDF synthesized", elapsed_ms: 340,
          lanes: ["local", "oa"],
          telemetry: { latency_ms: 340, cache_tier: "warm_daemon", route_used: "ncbi_pmc", publisher: "Bone & Joint", browser_opens: 0, manual_interventions: 0, unexpected_events: [] },
          updated_seq: 54,
        },
        "doi:10.1001/jama.2024.19842": {
          paper: "doi:10.1001/jama.2024.19842", doi: "10.1001/jama.2024.19842", state: "running", lifecycle_state: "racing_lanes",
          status: null, provider: "openalex", message: "Racing OA, PMC JATS & Campus Direct lanes in parallel…", elapsed_ms: 145,
          lanes: ["local", "oa", "tdm", "direct"],
          telemetry: { latency_ms: 145, cache_tier: "cold_network", route_used: "oa_race", publisher: "JAMA Network", browser_opens: 0, manual_interventions: 0, unexpected_events: [] },
          updated_seq: 58,
        },
      },
      pending_manual_actions: {},
      metrics: {
        total_tasks: 24, succeeded_tasks: 20, cold_network_tasks: 7, warm_daemon_tasks: 11,
        warm_cache_hits: 4, local_reuses: 2, not_entitled_tasks: 1,
        manual_required_count: 1, manual_resolved_count: 1, manual_timeout_count: 0, unexpected_events_count: 2,
      },
      recent_events: [
        { seq: 54, ts_ms: now - 3100, event: { type: "paper_lifecycle", paper: "doi:10.1302/0301-620x.106b4.bjj-2023-0812", state: "adapting_format" } },
        { seq: 55, ts_ms: now - 2100, event: { type: "task_completed", paper: "doi:10.1038/s41591-024-03112-8", status: "FETCHED_INSTITUTION" } },
        { seq: 57, ts_ms: now - 800, event: { type: "job_updated", job: { job_id: "job_knee_mri_2025", state: "running" } } },
        { seq: 58, ts_ms: now - 250, event: { type: "paper_status", paper: "doi:10.1001/jama.2024.19842", state: "running" } },
      ],
    };

    if (mode === "unlock" || mode === "1") {
      demoSnap.papers["doi:10.1016/j.lancet.2024.11.019"] = {
        paper: "doi:10.1016/j.lancet.2024.11.019", doi: "10.1016/j.lancet.2024.11.019", state: "manual_required", lifecycle_state: "manual_required",
        status: "MANUAL_REQUIRED", provider: "browser", message: "Grouped with 7 other Elsevier DOIs — sign in ONCE to cascade all 8", elapsed_ms: 820,
        lanes: ["local", "oa", "tdm", "direct", "webvpn", "browser"],
        telemetry: { latency_ms: 820, cache_tier: "cold_network", route_used: "browser_manual", publisher: "Elsevier", browser_opens: 0, manual_interventions: 0, unexpected_events: ["elsevier_js_redirect: ScienceDirect OAuth redirect requires 1-step SSO"] },
        updated_seq: 59,
      };
      demoSnap.pending_manual_actions["act_elsevier_group"] = {
        action_id: "act_elsevier_group",
        paper_key: "doi:10.1016/j.lancet.2024.11.019",
        doi: "10.1016/j.lancet.2024.11.019",
        url: "https://www.sciencedirect.com/science/article/pii/S014067362402199X",
        publisher: "Elsevier",
        channel: "browser",
        scope: "publisher:elsevier",
        reason: "institutional_sso",
        solvable: true,
        waiting_dois: [
          "10.1016/j.lancet.2024.11.019",
          "10.1016/j.joca.2024.09.004",
          "10.1016/j.ejrad.2024.111402",
          "10.1016/j.media.2024.103211",
          "10.1016/j.arthro.2024.06.018",
          "10.1016/j.clinimag.2024.110112",
          "10.1016/j.acra.2024.08.007",
          "10.1016/j.mri.2024.05.014",
        ],
        instructions: "8 Elsevier papers are waiting on the same campus SSO scope. Sign in ONCE and all 8 download in parallel with 0 extra popups.",
        created_at_ms: now - 2000,
        timeout_secs: 240,
        state: "pending",
      };
    }

    if (mode === "unlock" || mode === "telemetry") {
      demoSnap.papers["doi:10.1056/nejmoa2408811"] = {
        paper: "doi:10.1056/nejmoa2408811", doi: "10.1056/nejmoa2408811", state: "done", lifecycle_state: "not_entitled",
        status: "NOT_ENTITLED", provider: "institution",
        message: "No institutional subscription detected for this title. Stopped immediately.", elapsed_ms: 290,
        lanes: ["local", "oa", "direct", "webvpn"],
        telemetry: { latency_ms: 290, cache_tier: "warm_daemon", route_used: "institution_direct", publisher: "NEJM", browser_opens: 0, manual_interventions: 0, unexpected_events: [] },
        updated_seq: 52,
      };
    }

    state.sessionsReport = { campus_direct_ok: true, webvpn_kind: "zju_wrd", webvpn_ticket_present: true, webvpn_valid: true, webvpn_state: "valid", zotero_ok: true };
    loadDemoSearchHits("deep learning knee MRI meniscus");
    applySnapshot(demoSnap);

    state.routeHistory.set("doi:10.1038/s41591-024-03112-8", new Map([["local", "skip"], ["oa", "skip"], ["webvpn", "skip"], ["direct", "hit"]]));
    state.routeHistory.set("doi:10.1302/0301-620x.106b4.bjj-2023-0812", new Map([["local", "skip"], ["oa", "hit"]]));
    state.routeHistory.set("doi:10.1001/jama.2024.19842", new Map([["local", "skip"], ["oa", "racing"], ["tdm", "racing"], ["direct", "racing"]]));
    if (demoSnap.papers["doi:10.1016/j.lancet.2024.11.019"]) {
      state.routeHistory.set("doi:10.1016/j.lancet.2024.11.019", new Map([["local", "skip"], ["oa", "skip"], ["tdm", "skip"], ["direct", "skip"], ["webvpn", "skip"], ["browser", "warn"]]));
    }

    if (mode === "compact") { setCompact(true); switchTab("live"); }
    else if (mode === "search") { setCompact(false); switchTab("search"); }
    else if (mode === "vault") { setCompact(false); switchTab("vault"); }
    else if (mode === "telemetry") { setCompact(false); switchTab("telemetry"); }
    else { setCompact(false); switchTab("live"); }
    renderAll();
  }

  function simulateDemoUnlock(actionId) {
    const act = state.manualActions.get(actionId);
    if (!act) return;
    applyEventEnvelope({
      seq: state.seq + 1, ts_ms: Date.now(),
      event: { type: "manual_started", action_id: actionId, doi: act.doi, publisher: act.publisher, scope: act.scope, message: "Waiting for your campus SSO login in the single managed browser…" },
    });
    setTimeout(() => {
      const a = state.manualActions.get(actionId);
      if (a) { a.step = 3; a.live_message = "Login detected! Cascading all queued papers in parallel…"; renderPriorityZone(); }
    }, 1000);
    setTimeout(() => {
      applyEventEnvelope({
        seq: state.seq + 1, ts_ms: Date.now(),
        event: { type: "manual_resolved", action_id: actionId, doi: act.doi, publisher: act.publisher, scope: act.scope, message: "Session saved — all queued Elsevier papers downloaded & verified with 0 extra popups." },
      });
    }, 2000);
  }

  // Event Listeners
  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => switchTab(btn.dataset.tab));
  });

  document.querySelectorAll("[data-jump-tab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      if (state.compact) setCompact(false);
      switchTab(btn.dataset.jumpTab);
    });
  });

  el.compactToggle.addEventListener("click", () => setCompact(!state.compact));

  el.fetchForm.addEventListener("submit", (e) => {
    e.preventDefault();
    const val = el.fetchInput.value;
    if (!val.trim()) return;
    el.fetchInput.value = "";
    runSmartInput(val);
  });

  // Drag & Drop + File Picker for .bib/.ris/.csv/.tsv/.xlsx/.txt
  el.btnFileBrowse.addEventListener("click", () => el.filePicker.click());
  el.filePicker.addEventListener("change", async (e) => {
    const file = e.target.files?.[0];
    if (!file) return;
    await handleFileUpload(file);
    el.filePicker.value = "";
  });

  ["dragenter", "dragover"].forEach((evName) => {
    el.dropZone.addEventListener(evName, (e) => {
      e.preventDefault();
      el.dropZone.classList.add("is-dragover");
      el.dropOverlay.hidden = false;
    });
  });
  ["dragleave", "drop"].forEach((evName) => {
    el.dropZone.addEventListener(evName, (e) => {
      e.preventDefault();
      el.dropZone.classList.remove("is-dragover");
      el.dropOverlay.hidden = true;
    });
  });
  el.dropZone.addEventListener("drop", async (e) => {
    const file = e.dataTransfer?.files?.[0];
    if (file) await handleFileUpload(file);
  });

  async function handleFileUpload(file) {
    const buf = await file.arrayBuffer();
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (let i = 0; i < bytes.length; i += 8192) {
      bin += String.fromCharCode(...bytes.subarray(i, i + 8192));
    }
    await parseDroppedOrPasted({ filename: file.name, content_base64: btoa(bin) });
  }

  // Parsed preview actions
  el.parsedPreview.addEventListener("click", (e) => {
    if (e.target.closest("#btn-clear-parsed")) {
      state.parsedBatch = null;
      renderParsedPreview();
    } else if (e.target.closest("#btn-start-parsed")) {
      const ids = (state.parsedBatch?.items || []).map((i) => i.doi || i.pmcid || i.pmid || i.arxiv_id || i.raw).filter(Boolean);
      state.parsedBatch = null;
      renderParsedPreview();
      submitFetch(ids);
    } else if (e.target.closest("#btn-parsed-bib")) {
      const dois = (state.parsedBatch?.items || []).map((i) => i.doi).filter(Boolean);
      exportCitations("bib", dois);
    }
  });

  // Batch job bar actions
  el.batchJobBar.addEventListener("click", (e) => {
    const cmdBtn = e.target.closest("[data-job-cmd]");
    if (cmdBtn) {
      controlJob(cmdBtn.dataset.jobId, cmdBtn.dataset.jobCmd);
      return;
    }
    const pfBtn = e.target.closest("#btn-export-paperforge");
    if (pfBtn) { exportPaperForge(pfBtn.dataset.jobId); return; }
    const bibBtn = e.target.closest("#btn-export-live-bib");
    if (bibBtn) {
      const dois = [...state.papers.values()].map((p) => p.doi).filter(Boolean);
      exportCitations("bib", dois, bibBtn.dataset.jobId);
    }
  });

  el.papersList.addEventListener("click", (e) => {
    const pdfBtn = e.target.closest("[data-render-pdf-paper]");
    if (pdfBtn) {
      renderJournalPdf(pdfBtn.dataset.renderPdfPaper, pdfBtn);
    }
  });

  // Search actions
  el.btnRunSearch.addEventListener("click", runSearch);
  el.searchQueryInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); runSearch(); }
  });
  el.searchSelectAll.addEventListener("change", (e) => {
    if (e.target.checked) state.searchHits.forEach((_, idx) => state.selectedSearchIndices.add(idx));
    else state.selectedSearchIndices.clear();
    renderSearchResults();
  });
  el.searchResultsList.addEventListener("change", (e) => {
    const cb = e.target.closest("[data-hit-idx]");
    if (!cb) return;
    const idx = Number(cb.dataset.hitIdx);
    if (cb.checked) state.selectedSearchIndices.add(idx);
    else state.selectedSearchIndices.delete(idx);
    el.searchSelectedLabel.textContent = `${state.selectedSearchIndices.size} selected`;
    el.searchSelectAll.checked = state.selectedSearchIndices.size === state.searchHits.length;
  });
  el.btnDownloadSelected.addEventListener("click", () => {
    const ids = [...state.selectedSearchIndices]
      .map((i) => state.searchHits[i])
      .filter(Boolean)
      .map((h) => h.doi || h.pmcid || (h.pmid ? `pmid:${h.pmid}` : null) || (h.arxiv_id ? `arxiv:${h.arxiv_id}` : null) || (h.title ? `title:${h.title}` : null))
      .filter(Boolean);
    submitFetch(ids);
  });
  el.btnExportSearchBib.addEventListener("click", () => {
    const dois = [...state.selectedSearchIndices].map((i) => state.searchHits[i]?.doi).filter(Boolean);
    exportCitations("bib", dois);
  });
  el.btnExportSearchRis.addEventListener("click", () => {
    const dois = [...state.selectedSearchIndices].map((i) => state.searchHits[i]?.doi).filter(Boolean);
    exportCitations("ris", dois);
  });

  // Vault & Manual unlock
  el.btnReloadAuth.addEventListener("click", reloadAuth);
  el.schoolSelect.addEventListener("change", () => { state.schoolType = el.schoolSelect.value; });
  el.btnWebvpnLogin.addEventListener("click", () => {
    const kind = el.schoolSelect.value;
    triggerManualStart({
      channel: kind === "carsi" || kind === "openathens" ? kind : "webvpn",
      school_type: kind,
      scope: `${kind === "carsi" || kind === "openathens" ? "sso" : "webvpn"}:${kind}`,
    });
  });

  el.priorityZone.addEventListener("click", (e) => {
    const unlockBtn = e.target.closest("[data-unlock-action]");
    if (unlockBtn) {
      const id = unlockBtn.dataset.unlockAction;
      const act = state.manualActions.get(id);
      if (act) {
        triggerManualStart({
          action_id: act.action_id, doi: act.doi, url: act.url,
          publisher: act.publisher, channel: act.channel || "browser", scope: act.scope,
        });
      }
      return;
    }
    const dismissAct = e.target.closest("[data-dismiss-action]");
    if (dismissAct) {
      state.manualActions.delete(dismissAct.dataset.dismissAction);
      renderPriorityZone();
      renderHeader();
      return;
    }
    const copyBtn = e.target.closest("[data-copy-ill]");
    if (copyBtn) {
      const doi = copyBtn.dataset.copyIll;
      const text = `Interlibrary Loan Request — DOI: ${doi} (https://doi.org/${doi.replace(/^doi:/i, "")})`;
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(() => showToast("Copied DOI & ILL request")).catch(() => showToast(doi));
      } else showToast("Copied DOI");
      return;
    }
    const dismissNe = e.target.closest("[data-dismiss-ne]");
    if (dismissNe) {
      state.dismissedNotEntitled.add(dismissNe.dataset.dismissNe);
      renderPriorityZone();
    }
  });

  // Boot
  const params = new URLSearchParams(window.location.search);
  const demoParam = params.get("demo");
  const tabParam = params.get("tab");
  if (params.get("compact") === "1") setCompact(true);

  if (demoParam) {
    initDemoMode(demoParam);
    if (tabParam && ["live", "search", "vault", "telemetry"].includes(tabParam)) switchTab(tabParam);
  } else {
    if (tabParam && ["live", "search", "vault", "telemetry"].includes(tabParam)) switchTab(tabParam);
    connectSSE();
  }
})();
