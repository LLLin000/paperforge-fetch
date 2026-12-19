#!/usr/bin/env python3
"""Repeatable release validation for paperforge-fetch on a fixed DOI manifest.

Each DOI run uses a fresh data/output/temp directory with browser and
institutional access disabled, so results measure the legal OA/publisher-direct
path rather than cache or persistent state.

Success is strict: a successful outcome status, a verified artifact on disk,
and (in pdf mode) a PDF file in the output directory.  The report also keeps
failure-classification details, harness-vs-internal timeouts, per-DOI
stability, and per-format results so a single aggregate number cannot hide
flapping behavior.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from collections import Counter, defaultdict
from pathlib import Path

SUCCESS_STATUSES = {
    "FETCHED_OA",
    "FETCHED_TDM",
    "FETCHED_INSTITUTION",
    "FETCHED_BROWSER",
    "FOUND_LOCAL",
    "FETCHED_LOCAL",
    "WARM_CACHE",
}

EXPECTED_REASONS: dict[str, set[str | None]] = {
    "FETCHED_OA": {None},
    "FETCHED_TDM": {None},
    "FETCHED_INSTITUTION": {None},
    "FETCHED_BROWSER": {None},
    "FOUND_LOCAL": {None},
    "FETCHED_LOCAL": {None},
    "WARM_CACHE": {None},
    "NEEDS_LOGIN": {"login_required"},
    "MANUAL_REQUIRED": {"login_required", "manual_required", "anti_bot_challenge"},
    "MANUAL_TIMEOUT": {"login_required", "manual_required"},
    "CHALLENGE": {"anti_bot_challenge", "login_required"},
    "NOT_ENTITLED": {"not_subscribed"},
    "NO_OA_VERSION": {"not_subscribed", "manual_acquisition_required"},
    "BLOCKED_BY_HOST": {"anti_bot_challenge", "host_blocked", "host_cooldown"},
    "RATE_LIMITED": {"network_or_rate_limit", "host_cooldown"},
    "VERIFY_REJECTED": {"verification_rejected"},
    "TIMEOUT": {"network_or_rate_limit", "host_cooldown"},
    "NETWORK_ERROR": {"network_or_rate_limit", "host_cooldown"},
    "UNSUPPORTED": {"manual_acquisition_required", "not_subscribed"},
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def wilson_ci(successes: int, total: int) -> list[float] | None:
    if total <= 0:
        return None
    z = 1.959963984540054
    phat = successes / total
    denom = 1 + z * z / total
    center = (phat + z * z / (2 * total)) / denom
    spread = z * ((phat * (1 - phat) + z * z / (4 * total)) / total) ** 0.5 / denom
    return [round(max(0.0, center - spread), 3), round(min(1.0, center + spread), 3)]


def pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, round((p / 100) * (len(ordered) - 1))))
    return round(ordered[idx], 1)


def latency_summary(values: list[float]) -> dict:
    return {
        "p50_ms": pct(values, 50),
        "p95_ms": pct(values, 95),
        "p99_ms": pct(values, 99),
        "mean_ms": round(statistics.mean(values), 1) if values else 0.0,
    }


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
    format_mode: str,
    unpaywall_email: str,
) -> dict:
    data = base / "data"
    out = base / "out"
    tmp = base / "tmp"
    for p in (data, out, tmp):
        p.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["TMP"] = env["TEMP"] = str(tmp)
    env["UNPAYWALL_EMAIL"] = unpaywall_email
    for key in ("OPENALEX_API_KEY", "ELSEVIER_API_KEY", "WILEY_TDM_TOKEN", "SPRINGER_API_KEY"):
        env.pop(key, None)
    env["PAPERFORGE_FETCH_DATA_DIR"] = str(data)
    env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(out)
    env["PAPERFORGE_FETCH_BROWSER_ENABLED"] = "0"
    env["PAPERFORGE_FETCH_INSTITUTION_ENABLED"] = "0"

    command = [str(exe), "fetch", doi, "--output-dir", str(out)]
    if format_mode == "pdf":
        command.append("--ensure-pdf")
    command.append("--jsonl")

    started = time.perf_counter()
    proc = subprocess.Popen(
        command,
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
    artifact = row.get("artifact") or {}
    verification = artifact.get("verification") or {}
    artifact_path = artifact.get("path")
    artifact_file = None
    if artifact_path:
        candidate = Path(artifact_path)
        if not candidate.is_absolute():
            candidate = out / candidate
        if candidate.is_file():
            artifact_file = candidate
    pdf = find_pdf(out)
    status = row.get("status")
    guide = row.get("manual_download") or {}
    manual_reason = guide.get("reason_kind") or None
    verification_ok = verification.get("ok")
    artifact_exists = artifact_file is not None or pdf is not None
    success = (
        status in SUCCESS_STATUSES
        and verification_ok is True
        and artifact_exists
        and (pdf is not None if format_mode == "pdf" else True)
    )
    expected = EXPECTED_REASONS.get(str(status))
    classification_consistent = None if expected is None else manual_reason in expected
    return {
        "doi": doi,
        "rc": proc.returncode,
        "harness_timeout": timed_out,
        "internal_timeout": status == "TIMEOUT",
        "wall_ms": wall_ms,
        "success": success,
        "pdf_found": pdf is not None,
        "pdf": pdf[0] if pdf else None,
        "pdf_bytes": pdf[1] if pdf else 0,
        "artifact_exists": artifact_exists,
        "artifact_format": artifact.get("format"),
        "artifact_bytes": artifact_file.stat().st_size if artifact_file else 0,
        "status": status,
        "route_used": row.get("route_used"),
        "source": row.get("source"),
        "manual_reason": manual_reason,
        "manual_url": guide.get("open_url"),
        "verification_ok": verification_ok,
        "classification_consistent": classification_consistent,
        "message": (row.get("message") or "")[:300],
        "legacy_ok": status in SUCCESS_STATUSES,
    }


def build_per_doi(rows: list[dict]) -> list[dict]:
    by_doi: dict[str, list[dict]] = defaultdict(list)
    for row in rows:
        by_doi[row["doi"]].append(row)
    out = []
    for doi, group in sorted(by_doi.items()):
        ordered = sorted(group, key=lambda r: r.get("repeat", 0))
        success_count = sum(1 for r in ordered if r.get("success"))
        statuses = [str(r.get("status") or "EMPTY") for r in ordered]
        reasons = [r.get("manual_reason") or "none" for r in ordered]
        out.append(
            {
                "doi": doi,
                "title": ordered[0].get("title", ""),
                "category": ordered[0].get("category", ""),
                "runs": len(ordered),
                "success_count": success_count,
                "always_success": success_count == len(ordered),
                "always_fail": success_count == 0,
                "flapping": 0 < success_count < len(ordered),
                "pass_at_3_any": success_count > 0,
                "status_consistent": len(set(statuses)) == 1,
                "statuses": statuses,
                "manual_reasons": reasons,
                "success_by_repeat": [bool(r.get("success")) for r in ordered],
                "wall_ms": [r.get("wall_ms", 0) for r in ordered],
            }
        )
    return out


def summarize(rows: list[dict], per_doi: list[dict] | None = None) -> dict:
    ok = [r for r in rows if r.get("success")]
    pdf_ok = [r for r in rows if r.get("pdf_found")]
    lat_all = [r["wall_ms"] for r in rows]
    lat_ok = [r["wall_ms"] for r in ok]
    statuses = Counter(str(r.get("status") or "EMPTY") for r in rows)
    manual = Counter(str(r.get("manual_reason") or "none") for r in rows)
    format_counts = Counter(
        str(r.get("artifact_format") or ("pdf" if r.get("pdf_found") else "none"))
        for r in ok
    )
    crosstab = Counter(
        f"{r.get('status') or 'EMPTY'} -> {r.get('manual_reason') or 'none'}"
        for r in rows
    )
    classification_checked = [
        r for r in rows if r.get("classification_consistent") is not None
    ]
    classification_mismatches = [
        r for r in classification_checked if not r.get("classification_consistent")
    ]
    mismatch_counts = Counter(
        f"{r.get('status')} -> {r.get('manual_reason') or 'none'}"
        for r in classification_mismatches
    )
    summary = {
        "runs": len(rows),
        "success": len(ok),
        "success_rate": round(len(ok) / len(rows), 3) if rows else 0.0,
        "success_rate_ci95": wilson_ci(len(ok), len(rows)),
        "pdf_found": len(pdf_ok),
        "harness_timeouts": sum(1 for r in rows if r.get("harness_timeout")),
        "internal_timeouts": sum(1 for r in rows if r.get("internal_timeout")),
        "latency_ms_all": latency_summary(lat_all),
        "latency_ms_success": latency_summary(lat_ok),
        "status_counts": dict(statuses.most_common()),
        "manual_reason_counts": dict(manual.most_common()),
        "status_manual_reason_crosstab": dict(crosstab.most_common()),
        "classification_checked": len(classification_checked),
        "classification_consistent": len(classification_checked) - len(classification_mismatches),
        "classification_inconsistent": len(classification_mismatches),
        "classification_mismatches": dict(mismatch_counts.most_common()),
        "success_format_counts": dict(format_counts.most_common()),
    }
    if per_doi is None:
        per_doi = build_per_doi(rows)
    if per_doi:
        summary.update(
            {
                "unique_dois": len(per_doi),
                "always_success_dois": sum(1 for d in per_doi if d["always_success"]),
                "always_fail_dois": sum(1 for d in per_doi if d["always_fail"]),
                "flapping_dois": sum(1 for d in per_doi if d["flapping"]),
                "status_consistent_dois": sum(1 for d in per_doi if d["status_consistent"]),
                "pass_at_3_any_rate": round(
                    sum(1 for d in per_doi if d["pass_at_3_any"]) / len(per_doi), 3
                ),
            }
        )
    return summary


def binary_version(exe: Path) -> str | None:
    try:
        out = subprocess.run(
            [str(exe), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        return (out.stdout or out.stderr).strip() or None
    except Exception:
        return None


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", default="target/release/paperforge-fetch.exe")
    parser.add_argument("--manifest", default="benchmarks/manifest-oa.jsonl")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=45.0)
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--format-mode", choices=("pdf", "fulltext"), default="pdf")
    parser.add_argument("--unpaywall-email", default=os.environ.get("UNPAYWALL_EMAIL", "bench@example.org"))
    parser.add_argument("--out", default="benchmarks/release-validation.json")
    args = parser.parse_args()

    exe = Path(args.exe).resolve()
    if not exe.exists():
        raise SystemExit(f"missing executable: {exe}")
    manifest = Path(args.manifest).resolve()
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
                row = run_one(
                    exe,
                    item["doi"],
                    base,
                    args.timeout,
                    args.format_mode,
                    args.unpaywall_email,
                )
                row["repeat"] = repeat
                row["title"] = item.get("title", "")
                row["category"] = item.get("category", "")
                rows.append(row)
                repeat_rows.append(row)
                print(
                    f"[r{repeat + 1}/{args.repeats} {index + 1}/{len(items)}] "
                    f"{item['doi']} success={row['success']} pdf={row['pdf_found']} "
                    f"status={row['status']} manual={row['manual_reason']} "
                    f"time={row['wall_ms']}ms",
                    file=sys.stderr,
                    flush=True,
                )
            finally:
                shutil.rmtree(base, ignore_errors=True)
        print(
            json.dumps(
                {
                    "repeat": repeat,
                    **summarize(repeat_rows, build_per_doi(repeat_rows)),
                },
                indent=2,
            ),
            flush=True,
        )

    per_doi = build_per_doi(rows)
    result = {
        "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "config": {
            "exe": str(exe),
            "exe_sha256": sha256_file(exe),
            "exe_version": binary_version(exe),
            "manifest": args.manifest,
            "manifest_sha256": sha256_file(manifest),
            "repeats": args.repeats,
            "limit": args.limit,
            "timeout_s": args.timeout,
            "format_mode": args.format_mode,
            "unpaywall_email": args.unpaywall_email,
            "fresh_state": True,
            "browser": False,
            "institution": False,
            "platform": platform.platform(),
        },
        "summary": summarize(rows, per_doi),
        "per_repeat": [
            summarize(
                [r for r in rows if r["repeat"] == repeat],
                build_per_doi([r for r in rows if r["repeat"] == repeat]),
            )
            for repeat in range(args.repeats)
        ],
        "per_doi": per_doi,
        "rows": rows,
    }
    Path(args.out).write_text(
        json.dumps(result, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    print(json.dumps(result["summary"], indent=2), flush=True)


if __name__ == "__main__":
    main()
