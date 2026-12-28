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


DOCUMENTS = [
    "README.md",
    "docs/CONFIGURATION.md",
    "docs/AVAILABILITY.md",
    "docs/OPERATIONS.md",
    "docs/STATUS-REFERENCE.md",
    "docs/JELLYFIN_COMPATIBILITY.md",
]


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


def check_links(pages: dict[Path, list[str]]) -> list[str]:
    """Check relative links, and anchors within and between documents."""
    headings = {
        path.resolve(): collect_headings_and_links(lines)[0]
        for path, lines in pages.items()
    }
    errors: list[str] = []

    for path, lines in pages.items():
        in_fence = False
        for number, line in enumerate(lines, start=1):
            if line.lstrip().startswith("```"):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for link in re.findall(r"\]\(([^)\s]+)\)", line):
                if "://" in link:
                    continue
                name, _, anchor = link.partition("#")
                target = (path.parent / name if name else path).resolve()
                if not target.exists():
                    errors.append(f"{path}:{number}: {link} points to a missing file")
                elif anchor and target in headings and anchor not in headings[target]:
                    errors.append(f"{path}:{number}: {link} does not match any heading")

    return errors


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
        return [f"documentation has no heading {heading!r}"]

    documented = set(re.findall(r"^(jpc_[A-Za-z0-9_]+)", block, re.MULTILINE))
    in_code = code_metric_names(metrics_path)

    for name in sorted(in_code - documented):
        errors.append(f"metric {name} is exported by the code but missing from the documentation")
    for name in sorted(documented - in_code):
        errors.append(f"metric {name} is documented but not exported by the code")

    stated = re.findall(r"following (\d+) series", readme_text)
    if not stated:
        errors.append("documentation does not state the metric series count ('following N series')")
    elif int(stated[0]) != len(documented):
        errors.append(
            f"documentation says {stated[0]} series but lists {len(documented)} metric names"
        )

    return errors


def check_placeholders(lines: list[str]) -> list[str]:
    return [
        f"line {number}: unresolved placeholder"
        for number, line in enumerate(lines, start=1)
        if "[PLACEHOLDER" in line
    ]



def check_jellyfin_docs(
    readme_text: str,
    config_sample: Path,
    status_sample: Path,
) -> list[str]:
    import json
    import re

    failures: list[str] = []

    def section(heading: str) -> str:
        lines = readme_text.splitlines()
        start = next(
            (i for i, line in enumerate(lines) if line.strip() == heading),
            None,
        )
        if start is None:
            failures.append(f"documentation is missing heading: {heading}")
            return ""

        level = len(heading) - len(heading.lstrip("#"))
        end = len(lines)
        for i in range(start + 1, len(lines)):
            match = re.match(r"^(#{1,6})\s", lines[i])
            if match and len(match.group(1)) <= level:
                end = i
                break
        return "\n".join(lines[start:end])

    config_lines = config_sample.read_text().splitlines()
    expected_config_entries = [
        '    min_interval: "0"',
        '      min_interval: "0"',
        '        min_interval: "0"',
    ]
    for entry in expected_config_entries:
        count = config_lines.count(entry)
        if count != 1:
            failures.append(
                f"{config_sample}: expected exactly one line {entry!r}; found {count}"
            )

    config_sections = [
        ("### Jellyfin library scan", "min_interval"),
        ("#### Media-info repair", "min_interval"),
        ("#### Follow-up Jellyfin tasks", "min_interval"),
    ]
    for heading, field in config_sections:
        content = section(heading)
        if field not in content:
            failures.append(f"documentation section {heading!r} is missing {field}")

    status_sections = [
        (
            "#### `jellyfin_library_scan`",
            (
                "min_interval", "last_duration_ms", "last_timed_out",
                "jellyfin_last_duration_ms", "jellyfin_last_outcome",
                "jellyfin_last_error", "skipped",
            ),
        ),
        (
            "#### `media_info_repair`",
            (
                "min_interval", "last_duration_ms", "last_timed_out",
                "last_attempted",
            ),
        ),
        (
            "#### `jellyfin_followup_tasks[]`",
            (
                "min_interval", "last_duration_ms", "last_timed_out",
                "jellyfin_last_duration_ms", "jellyfin_last_outcome",
                "jellyfin_last_error",
            ),
        ),
    ]
    for heading, fields in status_sections:
        content = section(heading)
        for field in fields:
            if field not in content:
                failures.append(
                    f"documentation section {heading!r} is missing {field}"
                )

    try:
        status = json.loads(status_sample.read_text())
    except (OSError, json.JSONDecodeError) as exc:
        failures.append(f"{status_sample}: cannot read valid JSON: {exc}")
        return failures

    masters = status.get("masters")
    if not isinstance(masters, list) or not masters:
        failures.append(f"{status_sample}: expected a non-empty masters array")
        return failures

    master = masters[0]
    expected_fields = {
        "jellyfin_library_scan": {
            "enabled", "activation", "poll_interval", "timeout",
            "min_interval", "continue_on_failure", "last_duration_ms",
            "last_timed_out", "jellyfin_last_duration_ms",
            "jellyfin_last_outcome", "jellyfin_last_error", "applicable",
            "in_progress", "started_at", "last_attempt_at", "last_outcome",
            "last_error", "last_completed_at", "last_success_at",
        },
        "media_info_repair": {
            "enabled", "max_items", "require_master", "wake_master",
            "min_interval", "last_duration_ms", "last_timed_out",
            "unprobed_items", "last_attempt_at", "last_outcome",
            "last_attempted", "last_requested", "last_repaired",
            "skipped_after_retries", "last_error",
        },
    }

    for object_name, expected in expected_fields.items():
        obj = master.get(object_name)
        if not isinstance(obj, dict):
            failures.append(
                f"{status_sample}: masters[0].{object_name} must be an object"
            )
            continue
        actual = set(obj)
        for field in sorted(expected - actual):
            failures.append(
                f"{status_sample}: {object_name} is missing {field}"
            )
        for field in sorted(actual - expected):
            failures.append(
                f"{status_sample}: {object_name} has unexpected field {field}"
            )

    followups = master.get("jellyfin_followup_tasks")
    if not isinstance(followups, list) or not followups:
        failures.append(
            f"{status_sample}: expected a non-empty jellyfin_followup_tasks array"
        )
    else:
        followup_fields = {
            "task", "timeout", "min_interval", "continue_on_failure",
            "require_master", "last_duration_ms", "last_timed_out",
            "jellyfin_last_duration_ms", "jellyfin_last_outcome",
            "jellyfin_last_error", "wake_master", "last_attempt_at",
            "last_completed_at", "last_outcome", "last_error",
        }
        for index, task in enumerate(followups):
            if not isinstance(task, dict):
                failures.append(
                    f"{status_sample}: follow-up entry {index} must be an object"
                )
                continue
            actual = set(task)
            for field in sorted(followup_fields - actual):
                failures.append(
                    f"{status_sample}: follow-up entry {index} is missing {field}"
                )
            for field in sorted(actual - followup_fields):
                failures.append(
                    f"{status_sample}: follow-up entry {index} has unexpected field {field}"
                )

    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--readme", nargs="+", default=DOCUMENTS)
    parser.add_argument("--metrics", default="src/metrics.rs")
    parser.add_argument("--metrics-heading", default="### Exposed metric series")
    parser.add_argument("--config-sample", default="config.full.sample.yaml")
    parser.add_argument("--status-sample", default="status.sample.json")
    parser.add_argument("--strict", action="store_true")
    args = parser.parse_args()

    documents = [Path(item) for item in args.readme]
    metrics = Path(args.metrics)
    config_sample = Path(args.config_sample)
    status_sample = Path(args.status_sample)

    for path in (*documents, metrics, config_sample, status_sample):
        if not path.is_file():
            print(f"error: {path} not found", file=sys.stderr)
            return 2

    pages = {path: split_lines(path) for path in documents}
    lines = [line for page in pages.values() for line in page]
    failures: list[str] = []

    for path, page in pages.items():
        failures += [f"{path}: {error}" for error in check_fences(page)]
    failures += check_links(pages)
    failures += check_metrics(lines, metrics, args.metrics_heading)
    failures += check_jellyfin_docs("\n".join(lines), config_sample, status_sample)

    if args.strict:
        for path, page in pages.items():
            failures += [f"{path}: {error}" for error in check_placeholders(page)]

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
