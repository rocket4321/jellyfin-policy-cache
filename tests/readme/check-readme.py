#!/usr/bin/env python3
"""Consistency checks for README.md.

Checks (all must pass):
  1. Fenced code blocks are balanced (an unclosed fence renders the rest of the
     document inverted on GitHub).
  2. Every in-page link `](#anchor)` resolves to a heading.
  3. The Prometheus metric list in the README matches the metric names in
     src/metrics.rs, and the stated series count matches the list.
  4. Optionally (--strict) no `[PLACEHOLDER` markers remain.

Usage:
  python3 tests/readme/check-readme.py [--readme README.md] [--metrics src/metrics.rs]
                                  [--metrics-heading "### Exposed metric series"]
                                  [--strict]

Only the Python standard library is used.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path


def github_slug(heading: str) -> str:
    """Approximate GitHub's heading-to-anchor rule."""
    text = heading.replace("`", "").strip().lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def split_lines(path: Path) -> list[str]:
    return path.read_text(encoding="utf-8").split("\n")


def check_fences(lines: list[str]) -> list[str]:
    errors: list[str] = []
    open_line = None

    for number, line in enumerate(lines, start=1):
        if line.lstrip().startswith("```"):
            if open_line is None:
                open_line = number
            else:
                open_line = None

    if open_line is not None:
        errors.append(
            f"unclosed code fence opened at line {open_line}: everything after it "
            "renders as code on GitHub (look for a stray ``` line)"
        )

    return errors


def collect_headings_and_links(lines: list[str]) -> tuple[dict[str, int], list[tuple[int, str]]]:
    in_fence = False
    slugs: dict[str, int] = {}
    links: list[tuple[int, str]] = []

    for number, line in enumerate(lines, start=1):
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue

        match = re.match(r"^(#{1,6})\s+(.*?)\s*$", line)
        if match:
            base = github_slug(match.group(2))
            count = slugs.get(base, 0)
            slugs[base] = count + 1
            if count:
                slugs[f"{base}-{count}"] = 1

        for anchor in re.findall(r"\]\(#([^)]+)\)", line):
            links.append((number, anchor))

    return slugs, links


def check_anchors(lines: list[str]) -> list[str]:
    slugs, links = collect_headings_and_links(lines)
    return [
        f"line {number}: link to #{anchor} does not match any heading"
        for number, anchor in links
        if anchor not in slugs
    ]


def code_metric_names(metrics_path: Path) -> set[str]:
    source = metrics_path.read_text(encoding="utf-8")
    production = source.split("#[cfg(test)]")[0]
    return set(re.findall(r'"(jpc_[A-Za-z0-9_]+)"', production))


def readme_metric_block(lines: list[str], heading: str) -> str | None:
    """Return the text under `heading` up to the next heading outside a code fence.

    Comment lines such as `# Build and process` inside a fenced metric list are
    not headings and must not end the block.
    """
    start = None
    for index, line in enumerate(lines):
        if line.strip() == heading:
            start = index + 1
            break

    if start is None:
        return None

    block: list[str] = []
    in_fence = False

    for line in lines[start:]:
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
            block.append(line)
            continue
        if not in_fence and re.match(r"^#{1,3}\s", line):
            break
        block.append(line)

    return "\n".join(block)


def check_metrics(lines: list[str], metrics_path: Path, heading: str) -> list[str]:
    errors: list[str] = []
    readme_text = "\n".join(lines)
    block = readme_metric_block(lines, heading)

    if block is None:
        return [f"README has no heading {heading!r}"]

    documented = set(re.findall(r"^(jpc_[A-Za-z0-9_]+)", block, re.MULTILINE))
    in_code = code_metric_names(metrics_path)

    for name in sorted(in_code - documented):
        errors.append(f"metric {name} is exported by the code but missing from the README")
    for name in sorted(documented - in_code):
        errors.append(f"metric {name} is documented but not exported by the code")

    stated = re.findall(r"following (\d+) series", readme_text)
    if not stated:
        errors.append("README does not state the metric series count ('following N series')")
    elif int(stated[0]) != len(documented):
        errors.append(
            f"README says {stated[0]} series but lists {len(documented)} metric names"
        )

    return errors


def check_placeholders(lines: list[str]) -> list[str]:
    return [
        f"line {number}: unresolved placeholder"
        for number, line in enumerate(lines, start=1)
        if "[PLACEHOLDER" in line
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--readme", default="README.md")
    parser.add_argument("--metrics", default="src/metrics.rs")
    parser.add_argument("--metrics-heading", default="### Exposed metric series")
    parser.add_argument("--strict", action="store_true")
    args = parser.parse_args()

    readme = Path(args.readme)
    metrics = Path(args.metrics)

    for path in (readme, metrics):
        if not path.is_file():
            print(f"error: {path} not found", file=sys.stderr)
            return 2

    lines = split_lines(readme)
    failures: list[str] = []

    failures += check_fences(lines)
    failures += check_anchors(lines)
    failures += check_metrics(lines, metrics, args.metrics_heading)

    if args.strict:
        failures += check_placeholders(lines)

    if failures:
        print(f"README check failed ({len(failures)} problem(s)):")
        for failure in failures[:25]:
            print(f"  - {failure}")
        if len(failures) > 25:
            print(f"  ... and {len(failures) - 25} more")
        return 1

    print("README check passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
