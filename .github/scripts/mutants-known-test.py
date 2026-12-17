# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests of mutants-known.py on small cargo-mutants results in a temporary directory."""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "mutants-known.py"

SEEK = "crates/scarletbook/src/seek.rs"
LOCATE = [f"{SEEK}:{900 + i}:41: replace > with == in locate" for i in range(3)]
HINT = f"{SEEK}:1636:61: replace / with * in AreaIndex::hint"
FILL = "crates/scarletbook/src/audio.rs:3766:37: replace + with * in TrackAudioCursor::fill"
FIELD = "crates/scarletbook/src/audio.rs:2641:13: delete field area from struct TrackCursor expression in TrackCursor::start_indexed"
EVERY = LOCATE + [HINT, FILL, FIELD]

KNOWN = f"""
[[missed]]
file = "{SEEK}"
function = "locate"
mutant = "replace > with =="
count = 2
class = "I2"
issue = 479

[[missed]]
file = "crates/scarletbook/src/audio.rs"
function = "TrackCursor::start_indexed"
mutant = "delete field area from struct TrackCursor expression"
count = 1
class = "E"
issue = 478
"""


def outcome(name, summary):
    return {"scenario": {"Mutant": {"name": name, "file": name.split(":")[0]}}, "summary": summary}


def shard(root, job, n, results, exit=2, baseline="Success", finished=True, untested=()):
    """One shard job's artifact: `results` is {name: summary}; `untested` are listed, not run."""
    d = root / f"mutants-{job}"
    d.mkdir()
    (d / "shard.json").write_text(json.dumps({"shard": n, "of": 16, "exit": exit}))
    names = list(results) + list(untested)
    (d / "mutants.json").write_text(json.dumps([{"name": x} for x in names]))
    (d / "all-mutants.json").write_text(json.dumps([{"name": x} for x in EVERY]))
    outs = ([{"scenario": "Baseline", "summary": baseline}] if baseline else [])
    outs += [outcome(x, s) for x, s in results.items()]
    (d / "outcomes.json").write_text(json.dumps(
        {"outcomes": outs, "end_time": "2026-12-19T05:00:00Z" if finished else None}))
    (d / "missed.txt").write_text("".join(x + "\n" for x, s in results.items() if s == "MissedMutant"))
    return d


def run(cwd, *args):
    """The script in `cwd`, so that the paths it prints are relative."""
    env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"}
    return subprocess.run([sys.executable, "-I", str(SCRIPT), *map(str, args)],
                          cwd=cwd, capture_output=True, text=True, env=env)


# A complete run of four shards: two of the three locate mutants missed (listed: 2), the
# field deletion missed (listed: 1), the rest caught.
BASE = [
    {LOCATE[0]: "MissedMutant", HINT: "CaughtMutant"},
    {LOCATE[1]: "MissedMutant"},
    {LOCATE[2]: "CaughtMutant", FIELD: "MissedMutant"},
    {FILL: "Unviable"},
]


def case(name, shards, known=KNOWN, expect=4):
    """Run `check` on shards given as dicts of shard() keyword arguments (None: no artifact)."""
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "known.toml").write_text(known)
        (t / "results").mkdir()
        for job, kw in enumerate(shards):
            if kw is not None:
                shard(t / "results", job, 4 + job, **kw)
        summary = t / "summary.md"
        r = run(t, "check", "known.toml", "results", "--expect", expect, "--summary", summary)
        out = r.stdout + r.stderr + (summary.read_text() if summary.exists() else "")
        print(f"--- {name}: exit {r.returncode}")
        print("\n".join("    " + x for x in r.stdout.strip().splitlines()))
        return r.returncode, out


def main():
    failures = []
    total = 0

    def expect(cond, what):
        nonlocal total
        total += 1
        if not cond:
            failures.append(what)

    def base(**over):
        s = [{"results": dict(r)} for r in BASE]
        for job, kw in over.items():
            s[int(job[1:])] = kw if kw is None else {"results": dict(BASE[int(job[1:])]), **kw}
        return s

    rc, out = case("known misses within their counts", base())
    expect(rc == 0 and "Every missed mutant is on the list" in out, "known misses pass")
    expect(all(f"  {x}" in out for x in (LOCATE[0], LOCATE[1], FIELD)) and "3 of 3 of the key's" in out,
           "known misses are printed by name, with the key's coverage")

    s = base()
    s[0]["results"][HINT] = "MissedMutant"
    rc, out = case("an unknown miss", s)
    expect(rc == 1 and "not in the list" in out and HINT in out,
           "an unknown miss fails, with its full name")

    s = base()
    s[2]["results"][LOCATE[2]] = "MissedMutant"
    rc, out = case("a known key missed more often than listed", s)
    expect(rc == 1 and "missed 3, listed 2 (#479)" in out and all(x in out for x in LOCATE),
           "an over-count fails, with every name of the key")

    s = base()
    s[1]["results"][LOCATE[1]] = "CaughtMutant"
    rc, out = case("a known key missed less often than listed", s)
    expect(rc == 0 and "::notice::missed 1 of the 2 listed (#479)" in out and "lower its count to 1" in out,
           "an under-count passes with a notice")

    s = base()
    s[1]["results"][LOCATE[1]] = "CaughtMutant"
    del s[2]["results"][LOCATE[2]]
    s[2]["untested"] = []
    # The third locate mutant is not in any shard's results: as in a weekly run, which tests a
    # quarter of the shards, the key was not covered, so no notice.
    rc, out = case("an under-count where the key did not all run", s)
    expect(rc == 0 and "lower its count" not in out and "2 of 3 of the key's mutants tested" in out,
           "a key that did not all run gets no notice that it can be lowered")

    # A weekly run tests a quarter of the shards. Say the full run missed locate's 901 and 902
    # (count 2), which are in shards not run this week, and this week's 900 is a new miss: it is
    # within the count, so the run passes, but its name and the key's coverage are printed.
    s = base()
    del s[1]["results"][LOCATE[1]]
    del s[2]["results"][LOCATE[2]]
    rc, out = case("a new miss below the count, the key's other mutants not run", s)
    expect(rc == 0 and f"::notice::missed 1 of the 2 listed (#479, I2), 1 of 3 of the key's mutants tested" in out
           and f"  {LOCATE[0]}" in out,
           "a new miss below the count passes, with its name and the key's coverage printed")

    rc, out = case("a missing shard", base(j3=None))
    expect(rc == 1 and "3 of 4 shards have results" in out, "a missing shard fails")

    rc, out = case("a shard out of time", base(j3={"exit": 124, "finished": False, "untested": [f"{SEEK}:1700:9: replace + with - in AreaIndex::hint"]}))
    expect(rc == 1 and "out of time" in out and "1 of its 2 mutants not tested" in out,
           "a shard that ran out of time fails")

    rc, out = case("a failed baseline", base(j1={"results": {}, "exit": 4, "baseline": "Failure",
                                                 "untested": [LOCATE[1]]}))
    expect(rc == 1 and "baseline" in out and "exit 4" in out, "a failed baseline fails")

    rc, out = case("a cargo-mutants error", base(j2={"exit": 70}))
    expect(rc == 1 and "cargo mutants failed (exit 70)" in out, "a cargo-mutants error fails")

    rc, out = case("no results at all", [{"results": {}, "baseline": None, "exit": 0}] * 4)
    expect(rc == 1 and "no mutant was tested" in out, "no results fails")

    # Jobs 2 and 3 both claim shard 6.
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "known.toml").write_text(KNOWN)
        (t / "results").mkdir()
        for job, r in enumerate(BASE):
            shard(t / "results", job, 4 + min(job, 2), r)
        r = run(t, "check", "known.toml", "results", "--expect", 4)
        print(f"--- a shard reported twice: exit {r.returncode}")
        print("\n".join("    " + x for x in r.stdout.strip().splitlines()))
        expect(r.returncode == 1 and "reported twice" in r.stdout, "a duplicate shard fails")

    for bad, why in [("class = \"I2\"", "class = \"X\""), ("count = 2", "count = 0"),
                     ("issue = 479", "issue = \"479\"")]:
        rc, out = case(f"a malformed list ({why})", base(), known=KNOWN.replace(bad, why))
        expect(rc == 1 and "entry 1" in out, f"a malformed entry ({why}) fails")

    rc, out = case("an empty list with misses", base(), known="")
    expect(rc == 1 and out.count("not in the list") >= 2, "with an empty list every miss fails")

    # `list` makes entries that `check` accepts once class and issue are filled in.
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        d = shard(t, 0, 0, {LOCATE[0]: "MissedMutant", LOCATE[1]: "MissedMutant", FIELD: "MissedMutant"})
        r = run(t, "list", d.name)
        print("--- list from a missed.txt")
        print("\n".join("    " + x for x in r.stdout.strip().splitlines()))
        expect(r.returncode == 0 and r.stdout.count("[[missed]]") == 2 and "count = 2" in r.stdout,
               "list groups the missed mutants by key")
        filled = r.stdout.replace('class = "?"', 'class = "I2"').replace("issue = 0", "issue = 479")
        rc, out = case("check with the listed entries", base(), known=filled)
        expect(rc == 0, "the listed entries, filled in, pass")

    for f in failures:
        print(f"FAIL: {f}", file=sys.stderr)
    print(f"mutants-known-test.py: {total} checks, {len(failures)} failures")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
