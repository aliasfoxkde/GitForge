#!/usr/bin/env python3
"""Route-vs-docs drift checker for the API gateway.

Cross-checks three surfaces that hand-maintenance lets drift apart:

  1. Routes declared in the axum routers (`.route("/path", get(..)..)`)
     under crates/gitforge-api/src/ — the served truth.
  2. Paths in the hand-written OpenAPI spec (crates/gitforge-api/
     openapi.json "paths" object) — the machine-readable contract.
  3. Endpoints documented in docs/API.md — the human contract.

A route that exists in (1) but not in (2)/(3) is undocumented surface;
an entry in (2)/(3) with no backing route is stale documentation. Both
directions fail the check.

docs/API.md is the human contract for the whole GitForge HTTP surface,
not only for the API gateway: the CI scheduler service (port 42781)
serves its own endpoints (the trigger enqueue and the trigger receipt),
and the git server (port 42782) serves the smart-HTTP routes. A
documented endpoint backed by one of those peer services is not stale
documentation, so those routers are parsed too — as evidence, never as
a source of required OpenAPI or doc entries.

Parse-only: no cargo, no network. `#[cfg(test)]` items are excluded via
brace-span matching (same lexer as unwrap-production-count.py, which is
raw-string/char-literal aware) so test-only routers don't pollute the
source set. Exit 0 = clean, 1 = drift. `--report` lists drift but
always exits 0 (for baseline runs while findings are being fixed).

Prefix convention: the app mounts auth/public routes at the root and
nest()s protected routes under /api (services/api server.rs). The
checker cannot always resolve which router a fragment lands in, so a
fragment matches an entry verbatim OR with the /api prefix added OR
stripped — lenient in the direction that avoids false "missing"
reports. Path parameters are normalized to `{}` since surfaces
disagree on names (`{id}` vs `{job_id}`).
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

# The repo root: GITFORGE_REPO_ROOT wins so the packaged binary can run
# against any checkout; otherwise the script's own location decides
# (scripts/.. in a source tree).
REPO = Path(os.environ.get("GITFORGE_REPO_ROOT", Path(__file__).resolve().parent.parent))
SRC_ROOT = REPO / "crates" / "gitforge-api" / "src"
OPENAPI_JSON = SRC_ROOT.parent / "openapi.json"
API_MD = REPO / "docs" / "API.md"

# Peer services: routers outside the API gateway whose endpoints may also
# be documented in docs/API.md. The gateway binary (services/api) is not one
# of them — it only mounts the gateway routers that (1) already covers.
PEER_SERVICE_ROOTS = sorted(
    p / "src"
    for p in (REPO / "services").iterdir()
    if p.is_dir() and p.name != "api" and (p / "src").is_dir()
)

CFG = re.compile(r"#\[cfg\(test\)\]")
METHODS = "(?:get|post|put|patch|delete|head|options|trace)"
ROUTE_HEAD = re.compile(r'\.route\(\s*("(?:[^"\\]|\\.)*")\s*,')
DOC_LINE = re.compile(r"^(GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|TRACE)\s+(/\S+?)\s*$", re.M)
DOC_INLINE = re.compile(r"`(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|TRACE)\s+(/[^`\s]+)`")
METHOD_WORD = re.compile(r"[.(]" + METHODS + r"\(")

# Endpoints that serve non-JSON content and so live outside the OpenAPI
# contract: the swagger UI + spec JSON the API serves about itself, the HTML
# dashboard page, and the Prometheus text/plain scrape. docs/API.md
# references them under their own sections, not as METHOD-endpoint entries,
# and an OpenAPI spec does not document its own delivery endpoint.
# Excluded so the comparison stays on the JSON REST surface itself.
META_ROUTES = {
    "/swagger-ui",
    "/api-docs/openapi.json",
    "/dashboard",
    "/metrics",
}


# --- lexer (shared with unwrap-production-count.py) ---------------------


def skip_raw_string(src: str, k: int) -> int:
    """k points just past an `r`. Return index past the closing
    quote-hashes, or -1 if not a raw string."""
    hashes = 0
    j = k
    while j < len(src) and src[j] == "#":
        hashes += 1
        j += 1
    if j >= len(src) or src[j] != '"':
        return -1
    j += 1
    end = src.find('"' + "#" * hashes, j)
    return (end + hashes + 1) if end != -1 else len(src)


def blank_comments(src: str) -> str:
    """Blank comment contents (offsets preserved). String literals are
    KEPT — route paths live in them."""
    out = list(src)
    k, n = 0, len(src)
    while k < n:
        c = src[k]
        nxt = src[k + 1] if k + 1 < n else ""
        if c == "/" and nxt == "/":
            j = src.find("\n", k)
            j = n if j == -1 else j
            for i in range(k, j):
                if out[i] != "\n":
                    out[i] = " "
            k = j
        elif c == "/" and nxt == "*":
            j = src.find("*/", k + 2)
            j = n if j == -1 else j + 2
            for i in range(k, j):
                if out[i] != "\n":
                    out[i] = " "
            k = j
        elif c == '"':
            j = k + 1
            while j < n:
                if src[j] == "\\":
                    j += 1
                elif src[j] == '"':
                    break
                j += 1
            k = j + 1
        elif c == "r" and (k == 0 or not (src[k - 1].isalnum() or src[k - 1] == "_")):
            end = skip_raw_string(src, k + 1)
            k = end if end != -1 else k + 1
        else:
            k += 1
    return "".join(out)


def cfg_test_spans(src: str) -> list[tuple[int, int]]:
    """Spans (start, end) of items preceded by #[cfg(test)]."""
    spans = []
    n = len(src)
    for m in CFG.finditer(src):
        i = m.end()
        while i < n and src[i] in " \t\r\n":
            i += 1
        while i < n and (src.startswith("#[", i) or src[i] in "/#"):
            if src.startswith("#[cfg(test)]", i):
                i += len("#[cfg(test)]")
                while i < n and src[i] in " \t\r\n":
                    i += 1
                continue
            j = src.find("\n", i)
            i = j + 1 if j != -1 else n
        brace = src.find("{", i)
        if brace == -1:
            continue
        depth = 0
        k = brace
        in_str = in_chr = in_lc = in_bc = False
        while k < n:
            c = src[k]
            nxt = src[k + 1] if k + 1 < n else ""
            if in_lc:
                if c == "\n":
                    in_lc = False
            elif in_bc:
                if c == "*" and nxt == "/":
                    in_bc = False
                    k += 1
            elif in_str:
                if c == "\\":
                    k += 1
                elif c == '"':
                    in_str = False
            elif in_chr:
                if c == "\\":
                    k += 1
                elif c == "'":
                    in_chr = False
            elif c == "/" and nxt == "/":
                in_lc = True
                k += 1
            elif c == "/" and nxt == "*":
                in_bc = True
                k += 1
            elif c == '"':
                in_str = True
            elif c == "r" and (k == 0 or not (src[k - 1].isalnum() or src[k - 1] == "_")):
                end = skip_raw_string(src, k + 1)
                if end != -1:
                    k = end - 1
            elif c == "'":
                # char literal vs lifetime: a char literal has its closing
                # quote within a few chars; a lifetime does not.
                close = src.find("'", k + 1, k + 6)
                if close != -1:
                    in_chr = True
                    if src[close - 1] == "\\":
                        close = src.find("'", close + 1, k + 8)
                        if close == -1:
                            in_chr = False
                    if in_chr:
                        k = close
            elif c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        spans.append((m.start(), k))
    return spans


def strip_test_items(src: str) -> str:
    out = list(src)
    for a, b in cfg_test_spans(src):
        for i in range(a, min(b, len(out))):
            if out[i] != "\n":
                out[i] = " "
    return "".join(out)


def group_span(src: str, open_idx: int) -> int:
    """Index just past the brace/paren group opened at open_idx."""
    opener = src[open_idx]
    closer = "}" if opener == "{" else ")"
    depth = 0
    k = open_idx
    while k < len(src):
        if src[k] == opener:
            depth += 1
        elif src[k] == closer:
            depth -= 1
            if depth == 0:
                return k + 1
        k += 1
    return len(src)


# --- extraction ----------------------------------------------------------


def norm(path: str) -> str:
    path = path.strip()
    if not path.startswith("/"):
        return path
    path = re.sub(r"\{[^}]*\}", "{}", path)
    return path.rstrip("/") or "/"


def extract_source_routes() -> dict[str, set[str]]:
    """normalized path -> set of method names seen."""
    return extract_routes_from([SRC_ROOT])


def extract_routes_from(roots: list[Path]) -> dict[str, set[str]]:
    """normalized path -> set of method names seen, over the given roots."""
    routes: dict[str, set[str]] = {}
    for root in roots:
        for rs in sorted(root.rglob("*.rs")):
            code = blank_comments(strip_test_items(rs.read_text()))
            for m in ROUTE_HEAD.finditer(code):
                raw = m.group(1)[1:-1]  # strip quotes
                end = group_span(code, m.end() - 1)
                body = code[m.end():end]
                methods = set(METHOD_WORD.findall(body))
                if not methods:
                    methods = {"?"}
                key = norm(raw)
                routes.setdefault(key, set()).update(methods)
    return routes


def extract_openapi_paths() -> set[str]:
    import json

    try:
        spec = json.loads(OPENAPI_JSON.read_text())
    except Exception:
        return set()
    paths = spec.get("paths")
    if not isinstance(paths, dict):
        return set()
    out: set[str] = set()
    for key, methods in paths.items():
        if not isinstance(methods, dict):
            continue
        # Only a plain {method: ...} mapping counts as a documented path;
        # a nested object with no method key is a parse artifact.
        if any(m in methods for m in ("get", "post", "put", "patch", "delete", "head", "options", "trace")):
            out.add(norm(str(key)))
    return out


def extract_doc_endpoints() -> set[str]:
    paths: set[str] = set()
    text = API_MD.read_text()
    for m in DOC_LINE.finditer(text):
        paths.add(norm(m.group(2)))
    for m in DOC_INLINE.finditer(text):
        paths.add(norm(m.group(1)))
    return paths


def covered(path: str, entries: set[str]) -> bool:
    """True if any entry matches path verbatim, /api-prefixed, or
    /api-stripped (bidirectional because the mounting point of a
    fragment — root vs nested — is not resolved statically)."""
    return (
        path in entries
        or ("/api" + path) in entries
        or (path.startswith("/api/") and path[4:] in entries)
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--report",
        action="store_true",
        help="list drift but always exit 0",
    )
    args = ap.parse_args()

    routes = extract_source_routes()
    peer_routes = extract_routes_from(PEER_SERVICE_ROOTS)
    spec_paths = extract_openapi_paths()
    doc_paths = extract_doc_endpoints()

    problems: list[str] = []

    for path in sorted(routes):
        if path in META_ROUTES:
            continue
        if not covered(path, spec_paths):
            problems.append(f"route {path}: no OpenAPI path entry")
        if not covered(path, doc_paths):
            problems.append(f"route {path}: not documented in docs/API.md")

    for path in sorted(spec_paths):
        if not covered(path, set(routes)):
            problems.append(f"OpenAPI path {path}: no backing route")

    for path in sorted(doc_paths):
        # A documented endpoint is backed by the gateway OR by a peer
        # service's router (the CI scheduler's trigger endpoints, the git
        # server's smart-HTTP routes). Both are parsed above.
        if covered(path, set(routes)) or covered(path, set(peer_routes)):
            continue
        problems.append(f"docs/API.md endpoint {path}: no backing route")

    print(
        f"source routes: {len(routes)}, openapi paths: {len(spec_paths)}, "
        f"doc endpoints: {len(doc_paths)}, peer-service routes: {len(peer_routes)}"
    )
    if problems:
        print(f"\ndrift: {len(problems)} finding(s)")
        for p in problems:
            print(f"  - {p}")
        return 0 if args.report else 1
    print("no drift")
    return 0


if __name__ == "__main__":
    sys.exit(main())
