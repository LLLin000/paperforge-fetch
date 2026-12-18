#!/usr/bin/env python3
"""Fair same-DOI comparison: paperforge-fetch vs scansci-pdf (legal OA only).

Fresh isolated state per DOI for both tools: no institutional login, no TDM
keys, no browser fallback, same Unpaywall email. scansci runs
`--strategy legal_only` (excludes Sci-Hub/grey sources).
"""
from __future__ import annotations
import argparse, json, os, random, shutil, statistics, subprocess, sys, tempfile, time
from pathlib import Path

def pct(xs, p):
    if not xs: return 0.0
    s = sorted(xs); i = min(len(s)-1, max(0, round((p/100)*(len(s)-1))))
    return round(s[i], 1)

def kill_tree(proc):
    try:
        if os.name == "nt":
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
        else:
            proc.kill()
    except Exception:
        pass

def run(cmd, env, cwd, timeout):
    t0 = time.perf_counter()
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    try:
        out, _ = p.communicate(timeout=timeout)
        return {"rc": p.returncode, "output": out[-4000:], "timed_out": False, "wall_ms": round((time.perf_counter()-t0)*1000, 1)}
    except subprocess.TimeoutExpired:
        kill_tree(p)
        try: out, _ = p.communicate(timeout=5)
        except Exception: out = ""
        return {"rc": None, "output": out[-4000:], "timed_out": True, "wall_ms": round((time.perf_counter()-t0)*1000, 1)}

def find_pdf(d: Path):
    best = None
    for p in d.rglob("*.pdf"):
        try:
            sz = p.stat().st_size
            with p.open("rb") as f: head = f.read(5)
            if sz > 1024 and head == b"%PDF-" and (best is None or sz > best[1]):
                best = (str(p.relative_to(d)), sz)
        except OSError:
            pass
    return best

def fresh_env(base: Path, tool: str):
    home = base / f"home-{tool}"; out = base / f"out-{tool}"
    data = base / f"data-{tool}"; tmp = base / f"tmp-{tool}"
    for p in (home, out, data, tmp): p.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["TMP"] = env["TEMP"] = str(tmp)
    env["UNPAYWALL_EMAIL"] = "bench@example.org"
    for k in ("OPENALEX_API_KEY", "ELSEVIER_API_KEY", "WILEY_TDM_TOKEN", "SPRINGER_API_KEY"):
        env.pop(k, None)
    if tool == "paperforge":
        env["PAPERFORGE_FETCH_DATA_DIR"] = str(data)
        env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(out)
        env["PAPERFORGE_FETCH_BROWSER_ENABLED"] = "0"
        env["PAPERFORGE_FETCH_INSTITUTION_ENABLED"] = "0"
    else:
        env["USERPROFILE"] = env["HOME"] = str(home)
        env["APPDATA"] = str(home / "AppData" / "Roaming")
        env["LOCALAPPDATA"] = str(home / "AppData" / "Local")
        for p in (Path(env["APPDATA"]), Path(env["LOCALAPPDATA"])): p.mkdir(parents=True, exist_ok=True)
    return env, out

def run_paperforge(exe, doi, base, timeout):
    env, out = fresh_env(base, "paperforge")
    r = run([str(exe), "fetch", doi, "--output-dir", str(out), "--ensure-pdf", "--jsonl"], env, str(base), timeout)
    row = None
    for line in reversed(r["output"].splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try: row = json.loads(line); break
            except json.JSONDecodeError: pass
    pdf = find_pdf(out)
    return {"tool": "paperforge", "doi": doi, "success": bool(pdf), "pdf": pdf, "wall_ms": r["wall_ms"], "timed_out": r["timed_out"], "rc": r["rc"], "status": (row or {}).get("status"), "route_used": (row or {}).get("route_used"), "output_tail": r["output"][-800:]}

def run_scansci(exe, doi, base, timeout):
    env, out = fresh_env(base, "scansci")
    cfg = run([str(exe), "config-cmd", "email", "bench@example.org"], env, str(base), 15)
    r = run([str(exe), "get", doi, "--output", str(out), "--no-bibtex", "--strategy", "legal_only"], env, str(base), timeout)
    pdf = find_pdf(out)
    return {"tool": "scansci", "doi": doi, "success": bool(pdf), "pdf": pdf, "wall_ms": r["wall_ms"], "timed_out": r["timed_out"], "rc": r["rc"], "status": "pdf" if pdf else ("timeout" if r["timed_out"] else "no_pdf"), "output_tail": r["output"][-800:]}

def load_dois(args):
    if args.doi: return [{"doi": d, "title": "", "category": "explicit"} for d in args.doi]
    items = []
    for line in Path(args.manifest).read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line: continue
        o = json.loads(line)
        if o.get("doi"): items.append(o)
    rnd = random.Random(args.seed); rnd.shuffle(items)
    return items[:args.limit]

def summarize(rows, tool):
    xs = [r for r in rows if r["tool"] == tool]
    ok = [r for r in xs if r["success"]]
    lat = [r["wall_ms"] for r in xs]; lat_ok = [r["wall_ms"] for r in ok]
    return {"runs": len(xs), "success": len(ok), "success_rate": round(len(ok)/len(xs), 3) if xs else 0, "timeouts": sum(1 for r in xs if r["timed_out"]), "p50_ms_all": pct(lat, 50), "p95_ms_all": pct(lat, 95), "mean_ms_all": round(statistics.mean(lat), 1) if lat else 0, "p50_ms_ok": pct(lat_ok, 50), "p95_ms_ok": pct(lat_ok, 95)}

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", default="benchmarks/manifest-oa.jsonl")
    ap.add_argument("--doi", action="append", default=[])
    ap.add_argument("--limit", type=int, default=8)
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--timeout", type=float, default=60.0)
    ap.add_argument("--paperforge-exe", default="target_official/release/paperforge-fetch.exe" if os.name == "nt" else "target_official/release/paperforge-fetch")
    ap.add_argument("--scansci-exe", default="scansci-pdf")
    ap.add_argument("--out", default="benchmarks/comparison-results.json")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()
    items = load_dois(a); rows = []
    work = Path("benchmarks/.compare-work").resolve(); work.mkdir(parents=True, exist_ok=True)
    for idx, item in enumerate(items):
        doi = item["doi"]
        for tool in ("paperforge", "scansci") if idx % 2 == 0 else ("scansci", "paperforge"):
            base = Path(tempfile.mkdtemp(prefix=f"{idx:03d}-{tool}-", dir=work))
            try:
                r = run_paperforge(a.paperforge_exe, doi, base, a.timeout) if tool == "paperforge" else run_scansci(a.scansci_exe, doi, base, a.timeout)
                r["category"] = item.get("category", ""); r["title"] = item.get("title", "")
                rows.append(r)
                print(f"[{idx+1}/{len(items)}] {doi} {tool}: success={r['success']} time={r['wall_ms']}ms timeout={r['timed_out']} status={r.get('status')}", file=sys.stderr, flush=True)
            finally:
                if not a.keep: shutil.rmtree(base, ignore_errors=True)
    result = {"generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "config": {"manifest": a.manifest, "limit": a.limit, "seed": a.seed, "timeout_s": a.timeout, "scansci_strategy": "legal_only", "browser": False, "institution": False, "unpaywall_email": "bench@example.org"}, "summary": {t: summarize(rows, t) for t in ("paperforge", "scansci")}, "rows": rows}
    Path(a.out).write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if not a.keep: shutil.rmtree(work, ignore_errors=True)
    print(json.dumps(result["summary"], indent=2))
if __name__ == "__main__": main()
