#!/usr/bin/env python3
"""Compara respostas do servidor OPDS Python (8081) e Rust (8082).

Uso:
    python3 tests/compare_endpoints.py
    python3 tests/compare_endpoints.py --py http://127.0.0.1:8081 --rs http://127.0.0.1:8082
"""

import argparse
import difflib
import json
import random
import re
import sys
import urllib.error
import urllib.request

UPDATED_RE = re.compile(r"<updated>[^<]*</updated>")


def fetch(base, path, method="GET", headers=None):
    request_headers = {"Host": "opds.test:8081"}
    if headers:
        request_headers.update(headers)
    request = urllib.request.Request(base + path, method=method, headers=request_headers)
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, dict(response.headers), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers), error.read()


def normalize(body, path):
    if path.startswith(("/opds", "/api", "/health")):
        text = body.decode("utf-8", "replace")
        return UPDATED_RE.sub("<updated>TS</updated>", text)
    return body


class Comparator:
    def __init__(self, py_base, rs_base):
        self.py_base = py_base
        self.rs_base = rs_base
        self.failures = 0
        self.checks = 0

    def check(self, path, method="GET", headers=None, binary=False):
        self.checks += 1
        py_status, py_headers, py_body = fetch(self.py_base, path, method, headers)
        rs_status, rs_headers, rs_body = fetch(self.rs_base, path, method, headers)
        problems = []

        if py_status != rs_status:
            problems.append(f"status py={py_status} rs={rs_status}")

        if binary:
            if py_body != rs_body:
                problems.append(f"corpo binário py={len(py_body)}B rs={len(rs_body)}B")
        else:
            py_norm = normalize(py_body, path)
            rs_norm = normalize(rs_body, path)
            if py_norm != rs_norm:
                diff = list(
                    difflib.unified_diff(
                        str(py_norm).splitlines(), str(rs_norm).splitlines(), lineterm=""
                    )
                )
                problems.append("corpo diferente:\n" + "\n".join(diff[:20]))

        for name in (
            "Content-Type",
            "Content-Length",
            "Cache-Control",
            "Accept-Ranges",
            "Content-Range",
            "Content-Disposition",
            "WWW-Authenticate",
        ):
            if py_headers.get(name) != rs_headers.get(name):
                problems.append(
                    f"header {name}: py={py_headers.get(name)!r} rs={rs_headers.get(name)!r}"
                )

        if problems:
            self.failures += 1
            print(f"FALHA {method} {path} {headers or ''}")
            for problem in problems:
                print(f"  - {problem}")
        return py_status, py_headers, py_body


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--py", default="http://127.0.0.1:8081")
    parser.add_argument("--rs", default="http://127.0.0.1:8082")
    parser.add_argument(
        "--quick",
        action="store_true",
        help="não baixa todos os livros/capas (testa apenas os 3 primeiros)",
    )
    args = parser.parse_args()
    cmp = Comparator(args.py, args.rs)

    fixed_paths = [
        "/health",
        "/robots.txt",
        "/",
        "/index.html",
        "/web/style.css",
        "/web/app.js",
        "/api/books",
        "/api/books?q=b%C3%ADblia",
        "/api/books?q=padre",
        "/api/books?author=000000000000",
        "/api/authors",
        "/api/tags",
        "/api/stats",
        "/opds",
        "/opds/",
        "/opds/books",
        "/opds/recent",
        "/opds/authors",
        "/opds/tags",
        "/opds/search?q=biblia",
        "/opds/search?q=deus",
        "/opds/search?q=",
        "/opds/search?q=a%26b%3Cc%3E%22",
        "/opds/search.xml",
        "/opds/author/000000000000",
        "/opds/tag/000000000000",
        "/opds/author/abc/",
        "/nao-existe",
        "/cover/000000000000",
        "/book/000000000000/epub",
        "/book/x/y/z",
    ]
    for path in fixed_paths:
        cmp.check(path)

    # URL absoluta via Host + X-Forwarded-Proto
    for path in ("/opds", "/opds/books"):
        cmp.check(path, headers={"X-Forwarded-Proto": "https"})

    # HEAD
    for path in (
        "/health",
        "/robots.txt",
        "/",
        "/index.html",
        "/web/style.css",
        "/web/app.js",
        "/opds",
        "/opds/books",
        "/api/books",
        "/api/stats",
        "/nao-existe",
    ):
        cmp.check(path, method="HEAD")

    # OPTIONS
    for path in ("/opds", "/health", "/api/books"):
        cmp.check(path, method="OPTIONS")

    # Autores e tags reais
    _, _, authors_body = fetch(args.py, "/api/authors")
    for author in json.loads(authors_body)[:5]:
        cmp.check(f"/opds/author/{author['id']}")
    _, _, tags_body = fetch(args.py, "/api/tags")
    for tag in json.loads(tags_body)[:5]:
        cmp.check(f"/opds/tag/{tag['id']}")

    # Livros: capas, download, HEAD e Range
    _, _, books_body = fetch(args.py, "/api/books")
    books = json.loads(books_body)
    sample = books[:3] if args.quick else books
    rng = random.Random(42)
    for book in sample:
        fmt = next(iter(book["formats"])).lower()
        cover_path = f"/cover/{book['id']}"
        book_path = f"/book/{book['id']}/{fmt}"
        cmp.check(cover_path, binary=True)
        cmp.check(cover_path, method="HEAD", binary=True)
        cmp.check(book_path, binary=True)
        cmp.check(book_path, method="HEAD", binary=True)
        size = book["size"]
        ranges = ["bytes=0-0", "bytes=0-1023", "bytes=100-"]
        if size > 2048:
            start = rng.randrange(0, size - 1024)
            ranges.append(f"bytes={start}-{start + 1023}")
        ranges.append(f"bytes={size + 100}-")
        for range_header in ranges:
            cmp.check(book_path, headers={"Range": range_header}, binary=True)

    print(
        f"{cmp.checks} comparações, {cmp.failures} falha(s). "
        f"Livros verificados: {len(sample)}/{len(books)}."
    )
    return 1 if cmp.failures else 0


if __name__ == "__main__":
    sys.exit(main())
