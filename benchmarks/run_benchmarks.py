#!/usr/bin/env python3
"""Honest benchmark harness for PaperForge-fetch.

Strictly separates:
  1. Cold CLI Start (Mock Network)      - fresh CLI process + fresh data/out dirs
  2. Warm Daemon (Cold Mock Network)    - persistent daemon, uncached mock-network DOIs
  3. Warm Daemon (Local Reuse)          - persistent daemon, verified local files (new daemon cache)
  4. Warm Daemon (In-Memory Warm Cache) - persistent daemon, repeated fetch (CacheTier::WarmCache)
  5. Optional Live Network Sample       - clearly labeled with env/keys/network, never mixed with mocks
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import shutil
import socket
import shutil
import socketserver
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path


def make_minimal_pdf(title: str, doi: str) -> bytes:
    """Build a tiny, strictly valid, text-extractable PDF containing title & DOI."""
    safe_title = title.replace("(", "[").replace(")", "]")
    stream = (
        f"BT /F1 12 Tf 72 720 Td ({safe_title} {doi} "
        f"Introduction Methods Results Conclusion verified fulltext) Tj ET"
    ).encode("ascii")

    objs: list[bytes] = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        f"5 0 obj\n<< /Length {len(stream)} >>\nstream\n".encode("ascii")
        + stream
        + b"\nendstream\nendobj\n",
    ]
    out = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for obj in objs:
        offsets.append(len(out))
        out.extend(obj)
    xref_pos = len(out)
    out.extend(f"xref\n0 {len(offsets)}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for off in offsets[1:]:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode(
            "ascii"
        )
    )
    return bytes(out)


class ReusableTCPServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def start_mock_server(pdfs: dict[str, bytes]) -> tuple[ReusableTCPServer, int]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args) -> None:
            return

        def _send(self, code: int, ctype: str, body: bytes) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            raw_path, _, query_str = self.path.partition("?")
            path = urllib.parse.unquote(raw_path)
            query = urllib.parse.unquote(query_str)
            host = self.headers.get("Host", f"127.0.0.1:{self.server.server_address[1]}")
            base = f"http://{host}"
            if path == "/works" and "filter=doi:" in query:
                results = []
                for doi in pdfs:
                    results.append(
                        {
                            "doi": f"https://doi.org/{doi}",
                            "display_name": f"Mock Benchmark Study {doi}",
                            "publication_year": 2024,
                            "cited_by_count": 10,
                            "open_access": {"is_oa": True, "oa_url": f"{base}/pdf/{doi}"},
                            "best_oa_location": {
                                "url_for_pdf": f"{base}/pdf/{doi}",
                                "publishedVersion": True,
                            },
                            "oa_locations": [],
                        }
                    )
                payload = json.dumps({"meta": {"count": len(results)}, "results": results}).encode("utf-8")
                self._send(200, "application/json", payload)
                return
            if path.startswith("/works/"):
                doi = path.split("doi.org/")[-1] if "doi.org/" in path else path[len("/works/"):]
                if doi in pdfs:
                    payload = json.dumps(
                        {
                            "has_content": {"pdf": True},
                            "content_urls": {"pdf": f"{base}/pdf/{doi}"},
                            "best_oa_location": None,
                            "locations": [],
                        }
                    ).encode("utf-8")
                    self._send(200, "application/json", payload)
                    return
            if path.startswith("/pdf/"):
                doi = path[len("/pdf/") :]
                if doi in pdfs:
                    self._send(200, "application/pdf", pdfs[doi])
                    return
            if path.startswith("/v2/"):
                self._send(200, "application/json", b'{"best_oa_location":null,"oa_locations":[]}')
                return
            if path == "/idconv":
                self._send(200, "application/json", b'{"records":[]}')
                return
            if path == "/search":
                self._send(200, "application/json", b'{"list":{"entry":[]}}')
                return
            self._send(404, "text/plain", b"not found")

    srv = ReusableTCPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def daemon_rpc(sock_file_r, sock: socket.socket, payload: dict) -> dict:
    sock.sendall((json.dumps(payload) + "\n").encode("utf-8"))
    line = sock_file_r.readline()
    if not line:
        raise RuntimeError("daemon closed connection")
    return json.loads(line)


def pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 3)


def run_mock_benchmarks(exe: Path, count: int) -> dict:
    dois = [f"10.1000/bench.{i:03d}" for i in range(count)]
    pdfs = {d: make_minimal_pdf(f"Mock Benchmark Study {i}", d) for i, d in enumerate(dois)}
    srv, mock_port = start_mock_server(pdfs)
    base = f"http://127.0.0.1:{mock_port}"

    common_env = os.environ.copy()
    common_env.update(
        {
            "OPENALEX_API_KEY": "mock-key",
            "UNPAYWALL_EMAIL": "bench@example.org",
            "PAPERFORGE_FETCH_OPENALEX_API_BASE": base,
            "PAPERFORGE_FETCH_UNPAYWALL_BASE": base,
            "PAPERFORGE_FETCH_EUROPEPMC_BASE": base,
            "PAPERFORGE_FETCH_NCBI_PMC_BASE": f"{base}/idconv",
            "PAPERFORGE_FETCH_NCBI_EUTILS_BASE": f"{base}/eutils",
            "PAPERFORGE_FETCH_HOST_INTERVAL_MS": "0",
            "PAPERFORGE_FETCH_INSTITUTION_ENABLED": "0",
            "PAPERFORGE_FETCH_BROWSER_ENABLED": "0",
        }
    )

    bench_tmp = Path("benchmarks/.bench-tmp").resolve()
    bench_tmp.mkdir(parents=True, exist_ok=True)
    try:
        # 1. Cold CLI Start (fresh CLI process + fresh dirs per DOI)
        cold_cli_ms: list[float] = []
        cold_cli_tiers: list[str] = []
        for doi in dois[: min(10, count)]:
            with tempfile.TemporaryDirectory(dir=bench_tmp) as td:
                env = common_env.copy()
                env["PAPERFORGE_FETCH_DATA_DIR"] = str(Path(td) / "data")
                env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(Path(td) / "out")
                t0 = time.perf_counter()
                proc = subprocess.run(
                    [str(exe), "fetch", doi, "--jsonl"],
                    env=env,
                    capture_output=True,
                    text=True,
                )
                elapsed = (time.perf_counter() - t0) * 1000.0
                if proc.returncode != 0:
                    raise RuntimeError(
                        f"cold CLI fetch failed (rc={proc.returncode}): stdout={proc.stdout!r} stderr={proc.stderr!r}"
                    )
                row = json.loads(proc.stdout.strip().splitlines()[-1])
                assert row["status"] == "FETCHED_OA", f"unexpected cold CLI row: {row}"
                assert row["telemetry"]["browser_opens"] == 0
                cold_cli_ms.append(elapsed)
                cold_cli_tiers.append(row["telemetry"]["cache_tier"])

        # 2, 3, 4. Long-lived Daemon (Warm Daemon Cold Network vs Local Reuse vs Warm Cache)
        with tempfile.TemporaryDirectory(dir=bench_tmp) as td:
            daemon_port = free_port()
            ui_port = free_port()
            env = common_env.copy()
            env["PAPERFORGE_FETCH_DATA_DIR"] = str(Path(td) / "data")
            env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(Path(td) / "out")
            daemon = subprocess.Popen(
                [
                    str(exe),
                    "daemon",
                    "--listen",
                    f"127.0.0.1:{daemon_port}",
                    "--ui-port",
                    str(ui_port),
                ],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                sock = None
                for _ in range(80):
                    try:
                        sock = socket.create_connection(("127.0.0.1", daemon_port), timeout=1.0)
                        break
                    except OSError:
                        time.sleep(0.05)
                if sock is None:
                    raise RuntimeError("daemon failed to start")
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                rfile = sock.makefile("r", encoding="utf-8")

                # Ping latency over persistent TCP
                ping_ms: list[float] = []
                for i in range(25):
                    t0 = time.perf_counter()
                    resp = daemon_rpc(rfile, sock, {"method": "ping", "id": f"p-{i}"})
                    assert resp["ok"] and resp["result"] == "pong"
                    ping_ms.append((time.perf_counter() - t0) * 1000.0)

                # Tier 2a: Warm Daemon, Cold Mock Network (single-paper sequential)
                warm_daemon_cold_net_ms: list[float] = []
                for i, doi in enumerate(dois):
                    t0 = time.perf_counter()
                    resp = daemon_rpc(
                        rfile,
                        sock,
                        {
                            "method": "fetch",
                            "id": f"cold-{i}",
                            "papers": [{"doi": doi}],
                            "job_id": "bench-cold-net",
                            "interactive": False,
                        },
                    )
                    elapsed = (time.perf_counter() - t0) * 1000.0
                    assert resp["ok"], resp
                    row = resp["result"][0]
                    assert row["status"] == "FETCHED_OA", row
                    assert row["telemetry"]["cache_tier"] == "warm_daemon", row["telemetry"]
                    assert row["telemetry"]["browser_opens"] == 0
                    warm_daemon_cold_net_ms.append(elapsed)

                # Tier 2b: Cold Batch-N via bulk metadata prefetch + parallel buffer_unordered
                # (uses a fresh daemon with empty data/output dirs so ZERO local/memory hits occur!)
                with tempfile.TemporaryDirectory(dir=bench_tmp) as td_batch:
                    b_port = free_port()
                    b_ui = free_port()
                    b_env = common_env.copy()
                    b_env["PAPERFORGE_FETCH_DATA_DIR"] = str(Path(td_batch) / "data")
                    b_env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(Path(td_batch) / "out")
                    b_daemon = subprocess.Popen(
                        [
                            str(exe),
                            "daemon",
                            "--listen",
                            f"127.0.0.1:{b_port}",
                            "--ui-port",
                            str(b_ui),
                        ],
                        env=b_env,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    try:
                        bsock = None
                        for _ in range(80):
                            try:
                                bsock = socket.create_connection(("127.0.0.1", b_port), timeout=1.0)
                                break
                            except OSError:
                                time.sleep(0.05)
                        if bsock is None:
                            raise RuntimeError("batch daemon failed to start")
                        bsock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                        brfile = bsock.makefile("r", encoding="utf-8")
                        batch_req_papers = [{"doi": d} for d in dois]
                        t0 = time.perf_counter()
                        bresp = daemon_rpc(
                            brfile,
                            bsock,
                            {
                                "method": "batch_fetch",
                                "id": "cold-batch",
                                "papers": batch_req_papers,
                                "job_id": "bench-cold-batch",
                                "name": f"Cold Batch {count}",
                                "interactive": False,
                            },
                        )
                        cold_batch_total_ms = round((time.perf_counter() - t0) * 1000.0, 3)
                        assert bresp["ok"], bresp
                        b_results = bresp["result"]["results"]
                        assert len(b_results) == count
                        assert all(r["status"] == "FETCHED_OA" for r in b_results)
                        assert all(r["telemetry"]["cache_tier"] == "warm_daemon" for r in b_results)
                        cold_batch_pps = round(count / (cold_batch_total_ms / 1000.0), 1)
                        _ = daemon_rpc(brfile, bsock, {"method": "shutdown", "id": "b-shut"})
                        brfile.close()
                        bsock.close()
                        b_daemon.wait(timeout=5)
                    finally:
                        if b_daemon.poll() is None:
                            b_daemon.kill()
                            b_daemon.wait(timeout=5)

                # Tier 4: Warm Daemon, In-Memory Warm Cache (single-paper & batch)
                warm_cache_single_ms: list[float] = []
                for i, doi in enumerate(dois):
                    t0 = time.perf_counter()
                    resp = daemon_rpc(
                        rfile,
                        sock,
                        {
                            "method": "fetch",
                            "id": f"cache-{i}",
                            "papers": [{"doi": doi}],
                            "job_id": "bench-warm-cache",
                            "interactive": False,
                        },
                    )
                    elapsed = (time.perf_counter() - t0) * 1000.0
                    assert resp["ok"], resp
                    row = resp["result"][0]
                    assert row["telemetry"]["cache_tier"] == "warm_cache", row["telemetry"]
                    assert row["telemetry"]["browser_opens"] == 0
                    warm_cache_single_ms.append(elapsed)

                batch_papers = [{"doi": d} for d in dois]
                warm_cache_batch_ms: list[float] = []
                for i in range(10):
                    t0 = time.perf_counter()
                    resp = daemon_rpc(
                        rfile,
                        sock,
                        {
                            "method": "fetch",
                            "id": f"batch-{i}",
                            "papers": batch_papers,
                            "job_id": "bench-batch",
                            "interactive": False,
                        },
                    )
                    elapsed = (time.perf_counter() - t0) * 1000.0
                    assert resp["ok"] and len(resp["result"]) == count
                    warm_cache_batch_ms.append(elapsed)

                # Tier 3: Local Reuse (clear in-memory cache via ReloadAuth, keep verified PDFs on disk)
                reload_resp = daemon_rpc(rfile, sock, {"method": "reload_auth", "id": "rel-1"})
                assert reload_resp["ok"]
                local_reuse_ms: list[float] = []
                for i, doi in enumerate(dois):
                    t0 = time.perf_counter()
                    resp = daemon_rpc(
                        rfile,
                        sock,
                        {
                            "method": "fetch",
                            "id": f"local-{i}",
                            "papers": [{"doi": doi}],
                            "job_id": "bench-local",
                            "interactive": False,
                        },
                    )
                    elapsed = (time.perf_counter() - t0) * 1000.0
                    assert resp["ok"], resp
                    row = resp["result"][0]
                    assert row["status"] == "FOUND_LOCAL", row
                    assert row["telemetry"]["cache_tier"] == "local_reuse", row["telemetry"]
                    assert row["telemetry"]["browser_opens"] == 0
                    local_reuse_ms.append(elapsed)

                # Snapshot check before graceful Shutdown
                snap_resp = daemon_rpc(rfile, sock, {"method": "state", "id": "st-final"})
                assert snap_resp["ok"]
                metrics = snap_resp["result"]["metrics"]
                shut_resp = daemon_rpc(rfile, sock, {"method": "shutdown", "id": "shut"})
                assert shut_resp["ok"]
                rfile.close()
                sock.close()
                daemon.wait(timeout=5)

                return {
                    "mode": "deterministic_local_mock",
                    "sample_count": count,
                    "cold_cli_count": len(cold_cli_ms),
                    "tiers": {
                        "cold_cli_start_mock_network": {
                            "cache_tier": cold_cli_tiers[0] if cold_cli_tiers else "cold_network",
                            "p50_ms": pct(cold_cli_ms, 50),
                            "p95_ms": pct(cold_cli_ms, 95),
                            "mean_ms": round(statistics.mean(cold_cli_ms), 3),
                        },
                        "warm_daemon_cold_mock_network": {
                            "cache_tier": "warm_daemon",
                            "p50_ms": pct(warm_daemon_cold_net_ms, 50),
                            "p95_ms": pct(warm_daemon_cold_net_ms, 95),
                            "mean_ms": round(statistics.mean(warm_daemon_cold_net_ms), 3),
                        },
                        "cold_batch_mock_network_parallel": {
                            "batch_size": count,
                            "cache_tier": "warm_daemon",
                            "total_ms": cold_batch_total_ms,
                            "papers_per_sec": cold_batch_pps,
                        },
                        "warm_daemon_local_reuse": {
                            "cache_tier": "local_reuse",
                            "p50_ms": pct(local_reuse_ms, 50),
                            "p95_ms": pct(local_reuse_ms, 95),
                            "mean_ms": round(statistics.mean(local_reuse_ms), 3),
                        },
                        "warm_daemon_in_memory_cache_single": {
                            "cache_tier": "warm_cache",
                            "p50_ms": pct(warm_cache_single_ms, 50),
                            "p95_ms": pct(warm_cache_single_ms, 95),
                            "mean_ms": round(statistics.mean(warm_cache_single_ms), 3),
                        },
                        "warm_daemon_in_memory_cache_batch": {
                            "batch_size": count,
                            "p50_ms": pct(warm_cache_batch_ms, 50),
                            "p95_ms": pct(warm_cache_batch_ms, 95),
                            "papers_per_sec_p50": round(
                                count / (pct(warm_cache_batch_ms, 50) / 1000.0), 1
                            )
                            if pct(warm_cache_batch_ms, 50) > 0
                            else 0.0,
                        },
                        "daemon_ping_persistent_tcp": {
                            "p50_ms": pct(ping_ms, 50),
                            "p95_ms": pct(ping_ms, 95),
                        },
                    },
                    "daemon_metrics_snapshot": metrics,
                }
            finally:
                if daemon.poll() is None:
                    daemon.kill()
                    daemon.wait(timeout=5)
    finally:
        srv.shutdown()
        srv.server_close()
        shutil.rmtree(bench_tmp, ignore_errors=True)


def run_live_matrix(exe: Path) -> dict:
    """Run a fresh live-network publisher probe matrix (campus direct, no TDM keys)."""
    cases = [
        ("10.1007/s11914-017-0384-x", "Springer Nature", "direct"),
        ("10.1186/ar2723", "BMC / Springer", "direct"),
        ("10.1038/boneres.2015.29", "Nature / Springer", "direct"),
        ("10.1002/jor.24075", "Wiley (direct)", "direct"),
        ("10.1002/adhm.201400760", "Wiley / PMC (auto OA)", "auto"),
        ("10.1016/j.surge.2017.04.004", "Elsevier", "direct"),
        ("10.1177/1941738112440957", "SAGE", "direct"),
        ("10.1097/jsa.0b013e3181a3d625", "LWW / Wolters Kluwer", "direct"),
        ("10.2106/jbjs.i.00506", "JBJS / Ovid", "direct"),
        ("10.1302/0301-620x.91b12.22370", "Bone & Joint", "direct"),
        ("10.1080/09638280701786864", "Taylor & Francis", "direct"),
        ("10.1136/ard.53.6.367", "BMJ", "direct"),
        ("10.1148/rg.e23", "RSNA Radiology", "direct"),
        ("10.2519/jospt.2019.0611", "JOSPT", "direct"),
        ("10.1093/rheumatology/keg448", "Oxford Academic (auto OA)", "auto"),
        ("10.3390/ijms19030826", "MDPI", "direct"),
    ]

    api_keys_present = {
        "OPENALEX_API_KEY": bool(os.environ.get("OPENALEX_API_KEY")),
        "UNPAYWALL_EMAIL": bool(os.environ.get("UNPAYWALL_EMAIL")),
        "ELSEVIER_API_KEY": bool(os.environ.get("ELSEVIER_API_KEY")),
        "WILEY_TDM_TOKEN": bool(os.environ.get("WILEY_TDM_TOKEN")),
        "SPRINGER_API_KEY": bool(os.environ.get("SPRINGER_API_KEY")),
    }

    bench_tmp = Path("benchmarks/.bench-tmp-live").resolve()
    bench_tmp.mkdir(parents=True, exist_ok=True)
    rows = []
    live_search = {}
    live_format_synthesis = []
    try:
      # Live federated search timing across real OA APIs
      with tempfile.TemporaryDirectory(dir=bench_tmp) as td_search:
          s_env = os.environ.copy()
          s_env["PAPERFORGE_FETCH_DATA_DIR"] = str(Path(td_search) / "data")
          s_env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(Path(td_search) / "out")
          t0 = time.perf_counter()
          s_proc = subprocess.run(
              [str(exe), "search", "rotator cuff tendon", "--oa", "--limit", "10", "--json"],
              env=s_env,
              capture_output=True,
              text=True,
              timeout=30,
          )
          s_ms = round((time.perf_counter() - t0) * 1000.0, 1)
          if s_proc.returncode == 0 and s_proc.stdout.strip():
              s_json = json.loads(s_proc.stdout)
              live_search = {
                  "query": "rotator cuff tendon",
                  "oa_only": True,
                  "wall_ms": s_ms,
                  "engine_ms": s_json.get("elapsed_ms"),
                  "hits": len(s_json.get("hits", [])),
                  "sources_ok": sum(1 for st in s_json.get("source_stats", []) if st.get("ok")),
                  "sources_total": len(s_json.get("source_stats", [])),
              }
          else:
              live_search = {"error": s_proc.stderr.strip(), "wall_ms": s_ms}

      for doi, publisher_label, mode in cases:
        with tempfile.TemporaryDirectory(dir=bench_tmp) as td:
            env = os.environ.copy()
            env["PAPERFORGE_FETCH_DATA_DIR"] = str(Path(td) / "data")
            env["PAPERFORGE_FETCH_OUTPUT_DIR"] = str(Path(td) / "out")
            env["PAPERFORGE_FETCH_INSTITUTION_ENABLED"] = "1"
            env["PAPERFORGE_FETCH_INSTITUTION_MODE"] = mode
            env["PAPERFORGE_FETCH_BROWSER_ENABLED"] = "0"
            env["PAPERFORGE_FETCH_MANUAL_UNLOCK_ENABLED"] = "0"
            t0 = time.perf_counter()
            proc = subprocess.run(
                [str(exe), "fetch", doi, "--institution", "--jsonl"],
                env=env,
                capture_output=True,
                text=True,
                timeout=45,
            )
            wall_ms = round((time.perf_counter() - t0) * 1000.0, 1)
            lines = [ln for ln in proc.stdout.strip().splitlines() if ln.strip()]
            parsed = json.loads(lines[-1]) if lines else {"status": "CLI_ERROR", "stderr": proc.stderr}
            telem = parsed.get("telemetry", {})
            art = parsed.get("artifact") or {}
            rows.append(
                {
                    "doi": doi,
                    "publisher_label": publisher_label,
                    "mode": mode,
                    "status": parsed.get("status"),
                    "source": parsed.get("source"),
                    "format": art.get("format"),
                    "bytes": art.get("bytes"),
                    "wall_ms": wall_ms,
                    "engine_ms": parsed.get("elapsed_ms"),
                    "cache_tier": telem.get("cache_tier"),
                    "route_used": telem.get("route_used"),
                    "browser_opens": telem.get("browser_opens", 0),
                    "manual_interventions": telem.get("manual_interventions", 0),
                    "manual_solvable": bool((parsed.get("manual_action") or {}).get("solvable")),
                    "unexpected_events": telem.get("unexpected_events", []),
                    "message": parsed.get("message"),
                }
            )
            # If real live fetch yielded JATS XML or HTML fulltext, test live Journal PDF synthesis!
            art_path = art.get("path")
            if art.get("format") in ("jats_xml", "html") and art_path and Path(art_path).is_file():
                synth_out = Path(td) / "out" / f"{Path(art_path).stem}.journal.pdf"
                t_synth = time.perf_counter()
                r_proc = subprocess.run(
                    [str(exe), "render-pdf", art_path, "--out", str(synth_out), "--json"],
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                synth_ms = round((time.perf_counter() - t_synth) * 1000.0, 1)
                if r_proc.returncode == 0 and r_proc.stdout.strip():
                    rj = json.loads(r_proc.stdout)
                    live_format_synthesis.append(
                        {
                            "doi": doi,
                            "source_format": art.get("format"),
                            "engine": rj.get("engine"),
                            "pdf_bytes": rj.get("bytes"),
                            "verified_ok": (rj.get("verification") or {}).get("ok"),
                            "wall_ms": synth_ms,
                        }
                    )
            print(
                f"[live] {doi} ({publisher_label}, {mode}) -> {rows[-1]['status']} "
                f"in {wall_ms} ms | route={rows[-1]['route_used']} | browsers={rows[-1]['browser_opens']} "
                f"| unexpected={len(rows[-1]['unexpected_events'])}",
                file=sys.stderr,
                flush=True,
            )
    finally:
        shutil.rmtree(bench_tmp, ignore_errors=True)

    return {
        "mode": "live_network_cold_cli",
        "environment": {
            "os": sys.platform,
            "binary": str(exe),
            "browser_enabled": False,
            "webvpn_ticket_loaded": False,
            "api_keys_present": api_keys_present,
        },
        "live_federated_search": live_search,
        "live_format_synthesis": live_format_synthesis,
        "tasks": rows,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--exe",
        default="target/release/paperforge-fetch.exe"
        if os.name == "nt"
        else "target/release/paperforge-fetch",
    )
    parser.add_argument("--mock-count", type=int, default=50)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--out", default="benchmarks/honest-benchmark-results.json")
    args = parser.parse_args()

    exe = Path(args.exe).resolve()
    if not exe.is_file():
        print(f"ERROR: binary not found at {exe}", file=sys.stderr)
        return 2

    output = {
        "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "mock_benchmark": run_mock_benchmarks(exe, args.mock_count),
    }
    if args.live:
        output["live_benchmark"] = run_live_matrix(exe)

    out_path = Path(args.out)
    out_path.write_text(json.dumps(output, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(output, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
