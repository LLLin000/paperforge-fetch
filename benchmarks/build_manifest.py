#!/usr/bin/env python3
"""Build a reproducible 100-DOI OpenAlex benchmark manifest."""

from __future__ import annotations

import json
import sys
import time
from pathlib import Path

import requests

TERMS = [
    "rotator cuff",
    "tendinopathy",
    "bone regeneration",
    "biomaterials",
    "platelet-rich plasma",
]
TARGETS = {
    "cached_oa": (30, "has_content.pdf:true", False),
    "oa_repository": (30, "open_access.is_oa:true,has_content.pdf:false", True),
    "closed": (40, "open_access.is_oa:false", False),
}
OUT = Path(__file__).with_name("manifest.jsonl")


def fetch_page(term: str, filter_str: str, page: int = 1, per_page: int = 20):
    params = {
        "search": term,
        "filter": filter_str,
        "per-page": per_page,
        "page": page,
        "select": "doi,display_name,publication_year,has_content,open_access,best_oa_location",
    }
    for attempt in range(4):
        r = requests.get("https://api.openalex.org/works", params=params, timeout=40)
        if r.status_code == 200:
            return r.json().get("results", [])
        if r.status_code == 429:
            wait = int(r.headers.get("Retry-After", "5"))
            time.sleep(min(max(wait, 2), 60))
            continue
        print(f"HTTP {r.status_code}: {r.text[:160]}", file=sys.stderr)
        time.sleep(2 + attempt * 2)
    return []


def main() -> int:
    rows = []
    seen: set[str] = set()
    for category, (target, filter_str, expect_oa) in TARGETS.items():
        per_term = max(8, (target // len(TERMS)) + 4)
        collected = 0
        for term in TERMS:
            if collected >= target:
                break
            results = fetch_page(term, filter_str, per_page=per_term)
            for work in results:
                doi = (work.get("doi") or "").replace("https://doi.org/", "").strip().lower()
                if not doi or doi in seen:
                    continue
                best = work.get("best_oa_location") or {}
                has_content = work.get("has_content") or {}
                oa = work.get("open_access") or {}
                row = {
                    "doi": doi,
                    "title": work.get("display_name"),
                    "year": work.get("publication_year"),
                    "category": category,
                    "source_term": term,
                    "expected_has_content_pdf": bool(has_content.get("pdf")),
                    "expected_oa": bool(oa.get("is_oa")),
                    "expected_best_oa_pdf": bool(best.get("url_for_pdf")),
                }
                seen.add(doi)
                rows.append(row)
                collected += 1
                if collected >= target:
                    break
            time.sleep(0.8)
        print(f"{category}: {collected}/{target}", file=sys.stderr)
    OUT.write_text("".join(json.dumps(r, ensure_ascii=False) + "\n" for r in rows), encoding="utf-8")
    print(f"wrote {len(rows)} rows to {OUT}", file=sys.stderr)
    return 0 if len(rows) >= 90 else 1


if __name__ == "__main__":
    raise SystemExit(main())
