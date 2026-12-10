"""Writes OUT/report.md comparing OUT/before and OUT/after.

usage: report.py OUT BEFORE_SRC AFTER_SRC
"""

import collections
import os
import re
import subprocess
import sys

OUT, BEFORE_SRC, AFTER_SRC = sys.argv[1:4]
NODES = ["A", "B", "CLA", "R", "P", "T", "S", "CLA-dial", "CLA-nobpa", "CLA-tls"]
LEVELS = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"]
CRATES = ["async", "bpa", "bpa-server", "proto", "tcpclv4", "tcpclv4-server"]
LINE = re.compile(r"^\d{4}-\d\d-\d\dT(\d\d:\d\d:\d\d\.\d+)Z\s+(ERROR|WARN|INFO|DEBUG|TRACE) (.*)$")
MARK = re.compile(r"^=== (\S+) (.*)$")
WIDTH = 230

# The guide's Check commands (L17, L20, L21), unescaped from the markdown.
CHECKS = {
    "L17 `?` (Debug) above trace": r'\b(debug|info|warn|error)(_span)?!\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?(?:=\s*\?|[(,]\s*\?[A-Za-z_]|"(?:[^"\\\n]|\\.)*?\{[^}"]*:#?\?\})',
    "L20 message interpolates, ends in `.`/`!`, or says \"successfully\"": r'\b(trace|debug|info|warn|error)!\((?:[^;"]|"(?:[^"\\]|\\.)*")*?"(?=(?:[^"\\\n]|\\.)*?(?:[Ss]uccessfully|\{|[.!]"))(?:[^"\\\n]|\\.)*"\s*,?\s*\);',
    "L21 newline in a message": r'\b(trace|debug|info|warn|error)!\((?:[^;"()]|\((?:[^;"()]|"(?:[^"\\]|\\.)*")*\)|"(?:[^"\\]|\\.)*")*?"(?:[^"\\\n]|\\[^n])*\\n',
}
# A deletion event, in either build's words; a report of a deletion, a route
# whose action is Drop, and a recovery summary are not deletions.
DELETION = re.compile(r"^(bundle deleted|bundle already resolved, duplicate copy dropped|Route lookup silently drops|[Dd]eleting bundle|[Dd]ropping bundle|Bundle .*(deleted|dropped)|[^=]* deleted(?= |$))")
TARGET = re.compile(r"(?:^|[}:] )[a-z_][a-z0-9_]*(?:::[a-z0-9_]+)*: ")
DEBUG_VALUE = re.compile(r'Some\(|\bNone\b|\b[A-Z]\w+ \{ |\bErr\(|\bOk\(|\\"|\b[A-Z]\w+\(\d')


def load(side):
    """Returns (marks, {node: [(time, level, text, step)]}, extra lines per node)."""
    d = os.path.join(OUT, side)
    marks = []
    for raw in open(os.path.join(d, "scen.log")):
        m = MARK.match(raw.rstrip("\n"))
        if m:
            marks.append(m.groups())
    logs, loose = {}, {}
    for node in NODES:
        events, extra = [], 0
        path = os.path.join(d, node + ".log")
        for raw in open(path, errors="replace") if os.path.exists(path) else []:
            raw = raw.rstrip("\n")
            m = LINE.match(raw)
            if not m:
                extra += 1
                continue
            t, level, text = m.groups()
            step = sum(1 for mt, _ in marks if mt <= t) - 1
            events.append((t, level, text, max(step, 0)))
        logs[node], loose[node] = events, extra
    return marks, logs, loose


def message(text):
    """Returns an event's message and fields, without its spans and target."""
    found = list(TARGET.finditer(text))
    return text[found[-1].end():] if found else text


def is_deletion(event):
    return bool(DELETION.match(message(event[2])))


def metrics(marks, logs, loose):
    up = [e for n in NODES for e in logs[n] if e[1] in ("ERROR", "WARN", "INFO")]
    every = [e for n in NODES for e in logs[n]]
    deletions = [e for e in every if is_deletion(e)]
    return collections.OrderedDict(
        [
            ("events at INFO or above", len(up)),
            ("of which WARN or ERROR", sum(e[1] in ("WARN", "ERROR") for e in up)),
            ("INFO+ events with a Debug-formatted value (`Some(`, `Foo { `, `\\\"`)", sum(bool(DEBUG_VALUE.search(e[2])) for e in up)),
            ("INFO+ events ending in `.` or `...`", sum(e[2].endswith(".") for e in up)),
            ("log lines outside any event (multi-line output)", sum(loose.values())),
            ("bundle deletion events", len(deletions)),
            ("... of which carry `bundle.id`", sum("bundle.id=" in e[2] for e in deletions)),
            ("processes killed after 5s of SIGINT", sum("did not exit" in t for _, t in marks)),
        ]
    )


def static_counts(src):
    counts = {}
    dirs = [os.path.join(src, c, "src") for c in CRATES]
    for name, rx in CHECKS.items():
        r = subprocess.run(["rg", "-cUP", rx, *dirs], capture_output=True, text=True)
        counts[name] = sum(int(l.rsplit(":", 1)[1]) for l in r.stdout.splitlines() if l)
    return counts


def show(e):
    text = f"{e[1]:<5} {e[2]}"
    return text if len(text) <= WIDTH else text[: WIDTH - 1] + "…"


def grouped(events):
    """Returns lines, folding identical consecutive lines into one with a count."""
    lines, last, n = [], None, 0
    for e in events:
        s = show(e)
        if s == last:
            n += 1
            continue
        if last is not None:
            lines.append(last + (f"   (x{n})" if n > 1 else ""))
        last, n = s, 1
    if last is not None:
        lines.append(last + (f"   (x{n})" if n > 1 else ""))
    return lines


def block(lines):
    return "\n```text\n" + ("\n".join(lines) if lines else "(nothing)") + "\n```\n"


def heading(w, text):
    w.append("\n" + text + "\n\n")


def main():
    bm, bl, bx = load("before")
    am, al, ax = load("after")
    w = []
    heading(w, "# Logging lab: before and after the logging guide")
    w.append(f"Same scenario, same `bp` client, servers built from `{open(os.path.join(OUT, 'before.rev')).read().strip()}` (before) and the working tree (after). Every node runs at `log-level: debug`; the INFO views below are what an operator sees at the default level.\n")

    heading(w, "## Lines per level")
    w.append("| node | " + " | ".join(LEVELS) + " |\n|---|" + "---|" * len(LEVELS) + "\n")
    for n in NODES:
        bc = collections.Counter(e[1] for e in bl[n])
        ac = collections.Counter(e[1] for e in al[n])
        w.append(f"| {n} | " + " | ".join(f"{bc[l]} → {ac[l]}" for l in LEVELS) + " |\n")
    w.append("\n")

    heading(w, "## Measures")
    w.append("| measure | before | after |\n|---|---|---|\n")
    for (k, b), a in zip(metrics(bm, bl, bx).items(), metrics(am, al, ax).values()):
        w.append(f"| {k} | {b} | {a} |\n")
    w.append("\n")

    heading(w, "## The guide's checks on the six crates the trial changed")
    w.append("Matches of each Check regex in `" + "`, `".join(CRATES) + "` (`src/`). After the trial, the L17 matches left are fields the rule exempts.\n\n")
    w.append("| check | before | after |\n|---|---|---|\n")
    sb, sa = static_counts(BEFORE_SRC), static_counts(AFTER_SRC)
    for k in CHECKS:
        w.append(f"| {k} | {sb[k]} | {sa[k]} |\n")
    w.append("\n")

    heading(w, "## Everything at WARN or ERROR")
    for side, logs in (("before", bl), ("after", al)):
        heading(w, f"### {side}")
        c = collections.Counter(f"{n:<3} {show(e)}" for n in NODES for e in logs[n] if e[1] in ("WARN", "ERROR"))
        w.append(block([f"{v:>2}x {k}" for k, v in c.most_common()]))

    heading(w, "## Deletions, at every level")
    for side, logs in (("before", bl), ("after", al)):
        heading(w, f"### {side}")
        w.append(block([f"{n:<3} {show(e)}" for n in NODES for e in logs[n] if is_deletion(e)]))

    heading(w, "## Step by step")
    w.append("INFO and above for every step; DEBUG too for each failure step.\n")
    for i, (_, title) in enumerate(am):
        if title == "end":
            continue
        heading(w, f"### {i + 1}. {title}")
        for n in NODES:
            b = grouped(e for e in bl[n] if e[3] == i and e[1] not in ("DEBUG", "TRACE"))
            a = grouped(e for e in al[n] if e[3] == i and e[1] not in ("DEBUG", "TRACE"))
            if b or a:
                w.append(f"**{n}** before\n\n" + block(b) + f"\n**{n}** after\n\n" + block(a) + "\n")
            if title.startswith("failure:"):
                bd = grouped(e for e in bl[n] if e[3] == i and e[1] == "DEBUG")
                ad = grouped(e for e in al[n] if e[3] == i and e[1] == "DEBUG")
                if bd or ad:
                    w.append(f"**{n}** DEBUG before\n\n" + block(bd) + f"\n**{n}** DEBUG after\n\n" + block(ad) + "\n")

    path = os.path.join(OUT, "report.md")
    open(path, "w").write("".join(w))
    # Short summary on the terminal.
    for (k, b), a in zip(metrics(bm, bl, bx).items(), metrics(am, al, ax).values()):
        print(f"  {k:<72} {b:>4} -> {a}")


main()
