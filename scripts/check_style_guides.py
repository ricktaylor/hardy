#!/usr/bin/env python3
"""Check the style guides and the agent guide that indexes them.

Run from anywhere; exits non-zero and prints one line per failure.

Templates a guide points at live in `docs/style_guides/templates/`. A guide is `docs/style_guides/<name>.md` with this shape:

    # <Title>
    **Scope.** <at most 60 words>
    ## <Group>                       (optional)
    ### <ID> <rule title>            IDs share one prefix per file, numbered 1..N; append-only, so document order may differ
    <body paragraphs and optional **Why.** / **Do.** / **Don't.** / **Exceptions.** / **Check.** lines>
    ## Before handing back           (last section, at most 10 "- [ ]" items, each citing an ID or linking a guide)

The agent guide (`AGENTS.md`) must link every guide, and every `- **<ID>** <title>` line in it must
match the rule heading in the guide exactly.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GUIDES_DIR = ROOT / "docs" / "style_guides"
TEMPLATES_DIR = GUIDES_DIR / "templates"
AGENTS = ROOT / "AGENTS.md"

SCOPE_MAX_WORDS = 60
CHECKLIST_MAX_ITEMS = 10
LABELS = {"Why", "Do", "Don't", "Exceptions", "Check"}

RULE_RE = re.compile(r"^### ([A-Z]{1,2})(\d+) (.+)$")
LABEL_RE = re.compile(r"^\*\*([A-Za-z' ]+)\.\*\*")
ID_RE = re.compile(r"\b(C|T|RD|DD|RM|CR)(\d+)\b")
LINK_RE = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
INDEX_LINE_RE = re.compile(r"^- \*\*([A-Z]{1,2}\d+)\*\* (.+)$")

failures: list[str] = []


def fail(path: Path, line_no: int | None, msg: str) -> None:
    where = f"{path.relative_to(ROOT)}:{line_no}" if line_no else str(path.relative_to(ROOT))
    failures.append(f"{where}: {msg}")


def slug(heading: str) -> str:
    """GitHub's heading anchor: lowercase, drop punctuation, spaces to hyphens."""
    text = re.sub(r"`", "", heading.strip())
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = text.lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def prose_lines(lines: list[str]) -> list[tuple[int, str]]:
    """Lines outside fenced code blocks, with inline code removed, 1-indexed."""
    out, fence = [], None
    for i, line in enumerate(lines, 1):
        stripped = line.lstrip()
        if stripped.startswith("```") or stripped.startswith("~~~"):
            marker = stripped[:3]
            if fence is None:
                fence = marker
            elif fence == marker:
                fence = None
            continue
        if fence is None:
            out.append((i, re.sub(r"`[^`]*`", "", line)))
    return out


def headings(path: Path) -> dict[str, int]:
    seen: dict[str, int] = {}
    anchors: dict[str, int] = {}
    for i, line in prose_lines(path.read_text().split("\n")):
        if line.startswith("#"):
            base = slug(line.lstrip("#"))
            n = seen.get(base, 0)
            seen[base] = n + 1
            anchors[base if n == 0 else f"{base}-{n}"] = i
    return anchors


class Guide:
    def __init__(self, path: Path):
        self.path = path
        self.lines = path.read_text().split("\n")
        self.prefix: str | None = None
        self.rules: dict[str, tuple[int, str]] = {}  # ID -> (line, title)


def check_guide(guide: Guide) -> None:
    path, lines = guide.path, guide.lines
    prose = prose_lines(lines)

    if not lines or not lines[0].startswith("# "):
        fail(path, 1, "first line must be the `# Title`")
    body = [(i, l) for i, l in prose[1:] if l.strip()]
    if not body or not body[0][1].startswith("**Scope.**"):
        fail(path, body[0][0] if body else 1, "first paragraph after the title must start with `**Scope.**`")
    else:
        words = len(body[0][1].split()) - 1
        if words > SCOPE_MAX_WORDS:
            fail(path, body[0][0], f"Scope is {words} words; at most {SCOPE_MAX_WORDS}")

    expected = 1
    last_h2: tuple[int, str] | None = None
    in_checklist = False
    checklist_items: list[tuple[int, str]] = []
    for i, line in prose:
        if line.startswith("## "):
            last_h2 = (i, line[3:].strip())
            in_checklist = last_h2[1] == "Before handing back"
            continue
        m = RULE_RE.match(line)
        if m:
            prefix, num, title = m.group(1), int(m.group(2)), m.group(3).strip()
            if guide.prefix is None:
                guide.prefix = prefix
            elif prefix != guide.prefix:
                fail(path, i, f"rule prefix {prefix} differs from this guide's {guide.prefix}")
            if f"{prefix}{num}" in guide.rules:
                fail(path, i, f"rule {prefix}{num} is defined twice")
            expected = max(expected, num + 1)
            if in_checklist:
                fail(path, i, "rule after `## Before handing back`")
            if title.endswith("."):
                fail(path, i, "rule title ends with a period")
            if "](" in title:
                fail(path, i, "rule title contains a link; move it to the body")
            guide.rules[f"{prefix}{num}"] = (i, title)
            continue
        if line.startswith("### "):
            fail(path, i, "`###` heading that is not a rule (`### <ID> <title>`)")
        lm = LABEL_RE.match(line)
        if lm:
            label = lm.group(1)
            if label == "Rule":
                fail(path, i, "`**Rule.**` label: the title is the rule; write the body as a plain paragraph")
            elif label not in LABELS and label != "Scope":
                fail(path, i, f"unknown label `**{label}.**`; allowed: {', '.join(sorted(LABELS))}")
            if "None stated" in line:
                fail(path, i, "`None stated`: omit the line instead")
            if i >= 2 and lines[i - 2].strip() != "":
                fail(path, i, f"no blank line before `**{label}.**`")
        if in_checklist and line.startswith("- "):
            if not line.startswith("- [ ] "):
                fail(path, i, "checklist item must start with `- [ ] `")
            checklist_items.append((i, line))

    numbers = sorted(int(r[len(guide.prefix or ""):]) for r in guide.rules)
    if numbers and numbers != list(range(1, len(numbers) + 1)):
        missing = sorted(set(range(1, max(numbers) + 1)) - set(numbers))
        fail(path, None, f"rule numbers must be 1..N without gaps; missing {guide.prefix}{missing}")
    if last_h2 is None or last_h2[1] != "Before handing back":
        fail(path, None, "last `##` section must be `Before handing back`")
    if len(checklist_items) > CHECKLIST_MAX_ITEMS:
        fail(path, checklist_items[CHECKLIST_MAX_ITEMS][0], f"more than {CHECKLIST_MAX_ITEMS} checklist items")
    for i, item in checklist_items:
        if not ID_RE.search(item) and not LINK_RE.search(item):
            fail(path, i, "checklist item cites no rule ID and links no guide")


def check_ids_and_links(path: Path, all_ids: dict[str, Guide]) -> None:
    for i, line in prose_lines(path.read_text().split("\n")):
        for m in ID_RE.finditer(line):
            if m.group(0) not in all_ids:
                fail(path, i, f"cites {m.group(0)}, which no guide defines")
        for m in LINK_RE.finditer(line):
            target = m.group(1)
            if target.startswith(("http://", "https://", "mailto:")):
                continue
            file_part, _, fragment = target.partition("#")
            target_path = (path.parent / file_part).resolve() if file_part else path
            if not target_path.exists():
                fail(path, i, f"link target does not exist: {target}")
                continue
            if fragment and target_path.suffix == ".md" and fragment not in headings(target_path):
                fail(path, i, f"anchor not found: {target}")


PATH_RE = re.compile(r"`([a-z_][a-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)+)[!(]?[^`]*`")


def check_code_references(path: Path, identifiers: set[str]) -> None:
    """A Rust path a guide cites (`hardy_async::sync::spin::Mutex`) must still name something in the tree."""
    fence = None
    for i, raw in enumerate(path.read_text().split("\n"), 1):
        stripped = raw.lstrip()
        if stripped.startswith("```") or stripped.startswith("~~~"):
            marker = stripped[:3]
            fence = None if fence == marker else (fence or marker)
            continue
        if fence:
            continue
        for m in PATH_RE.finditer(raw):
            last = m.group(1).rsplit("::", 1)[-1]
            if last not in identifiers:
                fail(path, i, f"`{m.group(1)}` names `{last}`, which no tracked .rs or .toml file contains")


def tracked_identifiers() -> set[str]:
    import subprocess

    files = subprocess.run(
        ["git", "ls-files", "*.rs", "*.toml"], capture_output=True, text=True, cwd=ROOT, check=True
    ).stdout.split()
    idents: set[str] = set()
    for f in files:
        idents.update(re.findall(r"[A-Za-z_][A-Za-z0-9_]*", (ROOT / f).read_text(errors="ignore")))
    return idents


def check_templates(guides: list[Guide]) -> None:
    """Every template is linked from a guide, and a template holds no guide machinery (IDs, labels)."""
    linked = "\n".join(g.path.read_text() for g in guides)
    for template in sorted(TEMPLATES_DIR.glob("*.md")):
        rel = f"templates/{template.name}"
        if f"]({rel})" not in linked:
            fail(template, None, "template is not linked from any guide")
        for i, line in enumerate(template.read_text().split("\n"), 1):
            if RULE_RE.match(line) or LABEL_RE.match(line):
                fail(template, i, "template contains a rule heading or label; templates hold only the document skeleton")


def check_agents(guides: list[Guide], all_ids: dict[str, Guide]) -> None:
    text = AGENTS.read_text()
    for guide in guides:
        rel = guide.path.relative_to(ROOT).as_posix()
        if rel not in text:
            fail(AGENTS, None, f"does not link {rel}")
    for i, line in prose_lines(text.split("\n")):
        m = INDEX_LINE_RE.match(line)
        if not m:
            continue
        rule_id, title = m.group(1), m.group(2).strip()
        if rule_id not in all_ids:
            fail(AGENTS, i, f"{rule_id} is not defined in any guide")
            continue
        actual = all_ids[rule_id].rules[rule_id][1]
        if title != actual:
            fail(AGENTS, i, f"{rule_id} title differs from the guide: expected `{actual}`")


def main() -> int:
    guides = [Guide(p) for p in sorted(GUIDES_DIR.glob("*.md"))]
    if not guides:
        fail(GUIDES_DIR, None, "no guides found")
    for guide in guides:
        check_guide(guide)

    all_ids: dict[str, Guide] = {}
    prefixes: dict[str, Path] = {}
    for guide in guides:
        if guide.prefix:
            if guide.prefix in prefixes:
                fail(guide.path, None, f"prefix {guide.prefix} already used by {prefixes[guide.prefix].name}")
            prefixes[guide.prefix] = guide.path
        for rule_id in guide.rules:
            all_ids[rule_id] = guide

    identifiers = tracked_identifiers()
    for guide in guides:
        check_ids_and_links(guide.path, all_ids)
        check_code_references(guide.path, identifiers)
    check_ids_and_links(AGENTS, all_ids)
    check_templates(guides)
    check_agents(guides, all_ids)

    for line in failures:
        print(line)
    if failures:
        print(f"{len(failures)} failure(s)")
        return 1
    print(f"ok: {len(guides)} guides, {len(all_ids)} rules")
    return 0


if __name__ == "__main__":
    sys.exit(main())
