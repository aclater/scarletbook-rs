# SPDX-License-Identifier: MIT OR Apache-2.0
"""The weekly cargo-mutants job's verdict (#465): every shard's results together, against the
mutants known to survive (.cargo/mutants-known.toml).

    mutants-known.py check KNOWN RESULTS --expect N [--summary FILE]
    mutants-known.py list MISSED...

`check` reads RESULTS/*/, one directory per shard job, each holding that shard's mutants.out
(cargo-mutants 27.1.0) plus two files the job adds: `shard.json` ({"shard", "of", "exit"}: the
shard and cargo mutants' exit code) and `all-mutants.json` (`cargo mutants --list --json`, every
mutant of the crate, not only the shard's). It fails (exit 1) if

- the run is incomplete: fewer than N shard directories, a shard listed twice, a shard whose
  cargo mutants exited with an error or ran out of time, whose baseline did not pass, or which
  has no outcome for a mutant of its mutants.json; or no mutant was tested at all;
- a missed mutant's key is not in KNOWN, or is missed more often than KNOWN's count.

A key is the file, the function and the change (`replace > with ==`) of a mutant's name,
`<file>:<line>:<col>: <change> in <function>`, without the line and column, which move with
every edit. Two limits of counting: if one mutant of a key becomes caught and another of the
same key becomes missed, the count stays the same and the check does not see it. And the
counts are for every mutant of the crate (all 32 shards), but a weekly run tests only 8 of the
32 shards: a key with some mutants in other shards can have a new miss this week and still be
within its count, with no other mutant changing. So the missed mutants of every listed key are
printed too, by full name, with how many of the key's mutants this run tested, for a person
to compare.

Where a key's mutants were all tested in this run and fewer were missed than KNOWN lists, a
notice says the entry can be lowered (or removed); that does not fail the run. Missed and
failing mutants are printed with their full names. Annotations go to stdout; with --summary,
a Markdown report is appended to FILE (the job summary).

`list` prints KNOWN entries for the missed mutants of one or more missed.txt files (or
mutants.out directories): one entry per key with its count, the class and issue left for a
person to fill in. Run it on the merged missed.txt of a run to start or refresh the list.
"""

import argparse
import json
import re
import sys
import tomllib
from collections import Counter, defaultdict
from pathlib import Path

CLASSES = {"E", "P", "R", "I1", "I2"}
NAME = re.compile(r"^(?P<file>[^:]+):\d+:\d+: (?P<rest>.*)$")
# cargo-mutants exit codes: 0 all caught, 2 missed, 3 timeouts. 124 is timeout(1) running out of time.
EXIT_OK = {0, 2, 3}


def key(name):
    """(file, function, change) of a mutant name; the function is "" if there is none."""
    m = NAME.match(name)
    if not m:
        raise ValueError(f"not a mutant name: {name!r}")
    change, sep, function = m["rest"].rpartition(" in ")
    if not sep:
        change, function = m["rest"], ""
    return m["file"], function, change


def show(k):
    file, function, change = k
    return f"{file}: {change} in {function}" if function else f"{file}: {change}"


def load_known(path):
    """{key: entry} from the TOML list; raises ValueError on a malformed entry."""
    with open(path, "rb") as f:
        data = tomllib.load(f)
    known = {}
    for i, e in enumerate(data.get("missed", []), 1):
        where = f"{path}: entry {i}"
        for field, kind in (("file", str), ("function", str), ("mutant", str), ("count", int),
                            ("class", str), ("issue", int)):
            if not isinstance(e.get(field), kind) or isinstance(e.get(field), bool):
                what = "a string" if kind is str else "an integer"
                raise ValueError(f"{where}: `{field}` missing or not {what}")
        if e["count"] < 1:
            raise ValueError(f"{where}: count must be at least 1")
        if e["class"] not in CLASSES:
            raise ValueError(f"{where}: class must be one of {', '.join(sorted(CLASSES))}")
        if e["issue"] < 1:
            raise ValueError(f"{where}: issue must be an issue number")
        k = (e["file"], e["function"], e["mutant"])
        if k in known:
            raise ValueError(f"{where}: {show(k)} is listed twice")
        known[k] = e
    return known


def read_json(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def read_shard(d, problems):
    """(shard number, names in the shard, tested outcomes {name: summary}, all names or None)."""
    status, shard = d / "shard.json", None
    try:
        s = read_json(status)
        shard, of, rc = s["shard"], s["of"], s["exit"]
    except (OSError, ValueError, KeyError, TypeError) as e:
        problems.append(f"{d.name}: no shard status ({status.name}: {e})")
        return None
    label = f"shard {shard}/{of}"
    if rc == 124:
        problems.append(f"{label}: out of time, the shard did not finish")
    elif rc not in EXIT_OK:
        problems.append(f"{label}: cargo mutants failed (exit {rc})")
    try:
        names = [m["name"] for m in read_json(d / "mutants.json")]
        outcomes = read_json(d / "outcomes.json")
    except (OSError, ValueError, KeyError, TypeError) as e:
        problems.append(f"{label}: no results ({e})")
        return shard, of, [], {}, None
    tested, baseline = {}, None
    for o in outcomes.get("outcomes", []):
        sc = o.get("scenario")
        if sc == "Baseline":
            baseline = o.get("summary")
        elif isinstance(sc, dict) and "Mutant" in sc:
            tested[sc["Mutant"]["name"]] = o.get("summary")
    if names and baseline != "Success":
        problems.append(f"{label}: the baseline (tests on the unmutated tree) "
                        f"{'did not run' if baseline is None else 'failed'}")
    untested = [n for n in names if n not in tested]
    if untested:
        problems.append(f"{label}: {len(untested)} of its {len(names)} mutants not tested")
    elif names and outcomes.get("end_time") is None:
        problems.append(f"{label}: cargo mutants did not finish")
    try:
        everything = [m["name"] for m in read_json(d / "all-mutants.json")]
    except (OSError, ValueError, KeyError, TypeError):
        everything = None
    return shard, of, names, tested, everything


def check(args):
    try:
        known = load_known(args.known)
    except (OSError, ValueError, tomllib.TOMLDecodeError) as e:
        print(f"::error::{e}")
        return 1
    problems, shards, tested, everything = [], {}, {}, None
    dirs = sorted(p for p in Path(args.results).iterdir() if p.is_dir()) if Path(args.results).is_dir() else []
    for d in dirs:
        r = read_shard(d, problems)
        if r is None:
            continue
        shard, of, names, outcomes, alls = r
        if (shard, of) in shards:
            problems.append(f"shard {shard}/{of}: reported twice ({shards[(shard, of)]}, {d.name})")
        shards[(shard, of)] = d.name
        tested.update(outcomes)
        if everything is None and alls is not None:
            everything = alls
    if len(shards) < args.expect:
        problems.append(f"{len(shards)} of {args.expect} shards have results")
    if not tested:
        problems.append("no mutant was tested")

    missed = defaultdict(list)
    for name, summary in tested.items():
        if summary == "MissedMutant":
            missed[key(name)].append(name)
    tested_per_key = Counter(key(n) for n in tested)
    all_per_key = Counter(key(n) for n in everything) if everything is not None else None

    failing, lower, within = [], [], []
    for k, names in sorted(missed.items()):
        allowed = known[k]["count"] if k in known else 0
        if len(names) > allowed:
            why = "not in the list" if k not in known else f"listed {allowed} (#{known[k]['issue']})"
            failing.append((k, why, sorted(names)))
    for k, e in sorted(known.items()):
        n = len(missed.get(k, []))
        if n <= e["count"]:
            within.append((k, e, sorted(missed.get(k, []))))
        # Only a key whose every mutant ran this time can be judged short.
        if n < e["count"] and all_per_key is not None and tested_per_key[k] == all_per_key[k]:
            lower.append((k, e, n))

    def ran(k):
        of = f" of {all_per_key[k]}" if all_per_key is not None else ""
        return f"{tested_per_key[k]}{of} of the key's mutants tested"

    total_missed = sum(len(v) for v in missed.values())
    for p in problems:
        print(f"::error::incomplete run: {p}")
    for k, why, names in failing:
        print(f"::error::missed {len(names)}, {why}: {show(k)}")
        for n in names:
            print(f"  {n}")
    for k, e, names in within:
        print(f"::notice::missed {len(names)} of the {e['count']} listed (#{e['issue']}, {e['class']}), "
              f"{ran(k)}: {show(k)}")
        for n in names:
            print(f"  {n}")
    if everything is None:
        print("::warning::no all-mutants.json: entries that could be lowered are not reported")
    for k, e, n in lower:
        to = "remove the entry" if n == 0 else f"lower its count to {n}"
        print(f"::notice::missed {n} of the {e['count']} listed (#{e['issue']}): {show(k)}; {to}")
    print(f"{len(shards)} shards, {len(tested)} mutants tested, {total_missed} missed, "
          f"{len(known)} keys listed; problems: {len(problems)}, keys over their count or unlisted: "
          f"{len(failing)}, entries that can be lowered: {len(lower)}")

    if args.summary:
        with open(args.summary, "a", encoding="utf-8") as f:
            f.write(f"### Known survivors ({args.known})\n\n")
            f.write(f"{len(shards)} shards, {len(tested)} mutants tested, {total_missed} missed.\n\n")
            if problems:
                f.write("**Incomplete run:**\n\n" + "".join(f"- {p}\n" for p in problems) + "\n")
            if failing:
                f.write("**Missed more often than listed, or not listed:**\n\n```\n")
                for k, why, names in failing:
                    f.write(f"{show(k)}: missed {len(names)}, {why}\n")
                    f.write("".join(f"  {n}\n" for n in names))
                f.write("```\n\n")
            if within:
                f.write("**Listed, within their counts** (a new miss can hide here when not every "
                        "mutant of the key ran):\n\n```\n")
                for k, e, names in within:
                    f.write(f"{show(k)}: missed {len(names)} of {e['count']} listed "
                            f"(#{e['issue']}, {e['class']}), {ran(k)}\n")
                    f.write("".join(f"  {n}\n" for n in names))
                f.write("```\n\n")
            if lower:
                f.write("**Can be lowered** (every mutant of the key ran, fewer missed):\n\n")
                f.write("".join(f"- {show(k)}: missed {n} of {e['count']} (#{e['issue']})\n"
                                for k, e, n in lower) + "\n")
            if not (problems or failing):
                f.write("Every missed mutant is on the list, within its count.\n")
    return 1 if problems or failing else 0


def toml_str(s):
    return json.dumps(s, ensure_ascii=False)


def list_entries(args):
    counts = Counter()
    for p in map(Path, args.missed):
        p = p / "missed.txt" if p.is_dir() else p
        for line in p.read_text(encoding="utf-8").splitlines():
            if line.strip():
                counts[key(line.strip())] += 1
    for (file, function, change), n in sorted(counts.items()):
        print("[[missed]]")
        print(f"file = {toml_str(file)}")
        print(f"function = {toml_str(function)}")
        print(f"mutant = {toml_str(change)}")
        print(f"count = {n}")
        print('class = "?"  # E, P, R, I1 or I2')
        print("issue = 0  # the tracking issue")
        print()
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("check")
    c.add_argument("known")
    c.add_argument("results")
    c.add_argument("--expect", type=int, required=True, help="the number of shard jobs")
    c.add_argument("--summary")
    lp = sub.add_parser("list")
    lp.add_argument("missed", nargs="+")
    args = ap.parse_args()
    return check(args) if args.cmd == "check" else list_entries(args)


if __name__ == "__main__":
    sys.exit(main())
