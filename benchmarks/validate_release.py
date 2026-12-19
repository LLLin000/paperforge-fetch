#!/usr/bin/env python3
"""Repeatable release validation for paperforge-fetch on a fixed DOI manifest.

Each DOI run uses a fresh data/output/temp directory with browser and
institutional access disabled, so results measure the legal OA/publisher-direct
path rather than cache or persistent state. Output includes per-run status,
manual guide category, verification result and latency quantiles.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path


def pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, round((p / 100) * (len(ordered) - 1))))
    return round(ordered[idx], 1)


def kill_tree(proc: subprocess.Popen[str]) -> None:
    try:
        if os.name == "nt":
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                capture_output=True,
            )
        else:
            proc.kill()
    except Exception:
        pass


def find_pdf(directory: Path) -> tuple[str, int] | None:
    best = None
    for path in directory.rglob("*.pdf"):
        try:
            size = path.stat().st_size
            with path.open("rb") as handle:
                magic = handle.read(5)
            if size > 1024 and magic == b"%PDF-":
                candidate = (str(path.relative_to(directory)), size)
                if best is None or candidate[1] > best[1]:
                    best = candidate
        except OSError:
            pass
    return best


def load_items(path: str) -> list[dict]:
    items = []
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        obj = json.loads(line)
        if obj.get("doi"):
            items.append(obj)
    return items


def parse_jsonl(output: str) -> dict | None:
    for line in reversed(output.splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                continue
    return None


def run_one(
    exe: Path,
    doi: str,
    base: Path,
    timeout: float,
) -> dict:
    data = base / "data"
    out = base / "out"
    tmp = base / "tmp"
    for p in (data, out, tmp):
        p.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["TMP"] = env["TEMP"] = str(tmp)
    env["UNPAYWALL_EMAIL"] = "bench@example.org"
    for key in ("OPENALEX_API_KEY", "ELSEVIER_API_KEY", "WILEY_TDM_TOKEN", "SPRINGER_API_KEY"):
        env.pop(key, None)
    env["PAPERFORGE_FETCH_DATA_DIR"] = str(data)
    env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(out)
    env["PAPERFORGE_FETCH_BROWSER_ENABLED"] = "0"
    env["PAPERFORGE_FETCH_INSTITUTION_ENABLED"] = "0"

    started = time.perf_counter()
    proc = subprocess.Popen(
        [
            str(exe),
            "fetch",
            doi,
            "--output-dir",
            str(out),
            "--ensure-pdf",
            "--jsonl",
        ],
        env=env,
        cwd=str(base),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
    )
    timed_out = False
    try:
        output, _ = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        kill_tree(proc)
        try:
            output, _ = proc.communicate(timeout=5)
        except Exception:
            output = ""
    wall_ms = round((time.perf_counter() - started) * 1000, 1)
    row = parse_jsonl(output) or {}
    pdf = find_pdf(out)
    status = row.get("status")
    guide = row.get("manual_download") or {}
    return {
        "doi": doi,
        "rc": proc.returncode,
        "timed_out": timed_out,
        "wall_ms": wall_ms,
        "pdf_found": pdf is not None,
        "pdf": pdf[0] if pdf else None,
        "pdf_bytes": pdf[1] if pdf else 0,
        "status": status,
        "route_used": row.get("route_used"),
        "source": row.get("source"),
        "manual_reason": guide.get("reason_kind"),
        "manual_url": guide.get("open_url"),
        "verification_ok": ((row.get("artifact") or {}).get("verification") or {}).get("ok"),
        "message": (row.get("message") or "")[:300],
        "legacy_ok": status in {"FETCHED_OA", "FOUND_LOCAL", "FETCHED_LOCAL", "WARM_CACHE"},
    }


def summarize(rows: list[dict]) -> dict:
    ok = [r for r in rows if r["pdf_found"]]
    lat_all = [r["wall_ms"] for r in rows]
    lat_ok = [r["wall_ms"] for r in ok]
    statuses = Counter(str(r.get("status") or "EMPTY") for r in rows)
    manual = Counter(str(r.get("manual_reason") or "none") for r in rows)
    return {
        "runs": len(rows),
        "pdf_success": len(ok),
        "pdf_success_rate": round(len(ok) / len(rows), 3) if rows else 0.0,
        "timed_out": sum(1 for r in rows if r["timed_out"]),
        "p50_ms_all": pct(lat_all, 50),
        "p95_ms_all": pct(lat_all, 95),
        "mean_ms_all": round(statistics.mean(lat_all), 1) if lat_all else 0.0,
        "p50_ms_success": pct(lat_ok, 50),
        "p95_ms_success": pct(lat_ok, 95),
        "status_counts": dict(statuses.most_common()),
        "manual_reason_counts": dict(manual.most_common()),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", default="target/release/paperforge-fetch.exe")
    parser.add_argument("--manifest", default="benchmarks/manifest-oa.jsonl")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=45.0)
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--out", default="benchmarks/release-validation.json")
    args = parser.parse_args()

    exe = Path(args.exe).resolve()
    if not exe.exists():
        raise SystemExit(f"missing executable: {exe}")
    items = load_items(args.manifest)
    if args.limit > 0:
        items = items[: args.limit]

    rows: list[dict] = []
    work = Path("benchmarks/.release-validation").resolve()
    work.mkdir(parents=True, exist_ok=True)
    for repeat in range(args.repeats):
        repeat_rows = []
        for index, item in enumerate(items):
            base = Path(tempfile.mkdtemp(prefix=f"r{repeat}-{index:03d}-", dir=work))
            try:
                row = run_one(exe, item["doi"], base, args.timeout)
                row["repeat"] = repeat
                row["title"] = item.get("title", "")
                row["category"] = item.get("category", "")
                rows.append(row)
                repeat_rows.append(row)
                print(
                    f"[r{repeat + 1}/{args.repeats} {index + 1}/{len(items)}] "
                    f"{item['doi']} pdf={row['pdf_found']} status={row['status']} "
                    f"manual={row['manual_reason']} time={row['wall_ms']}ms",
                    file=sys.stderr,
                    flush=True,
                )
            finally:
                shutil.rmtree(base, ignore_errors=True)
        print(json.dumps({"repeat": repeat, **summarize(repeat_rows)}, indent=2), flush=True)

    result = {
        "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "config": {
            "exe": str(exe),
            "manifest": args.manifest,
            "repeats": args.repeats,
            "limit": args.limit,
            "timeout_s": args.timeout,
            "fresh_state": True,
            "browser": False,
            "institution": False,
        },
        "summary": summarize(rows),
        "per_repeat": [
            summarize([r for r in rows if r["repeat"] == repeat])
            for repeat in range(args.repeats)
        ],
        "rows": rows,
    }
    Path(args.out).write_text(
        json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    shutil.rmtree(work, ignore_errors=True)
    print(json.dumps({"summary": result["summary"], "per_repeat": result["per_repeat"]}, indent=2))


if __name__ == "__main__":
    main()
