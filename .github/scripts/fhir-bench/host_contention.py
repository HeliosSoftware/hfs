#!/usr/bin/env python3
#
# Which suites of one leg ran while the shared Docker host was contended,
# read from the leg's host-contention.txt (written by probe_host() in the
# "Run benchmark suites" step of fhir-benchmark.yml, one line at each suite's
# start and one at its end).
#
# Imported by compare_legs.py (matrix markers and Leg health) and
# report_html.py (HTML report), so both mark the same suites. Not a script.
#
# A suite is contended when either of its two readings has less than
# HOST_MEM_LOW_MB free, or when HOST_CONTAINERS_GROWTH or more containers were
# added on the host between them. The leg's own containers all start before its
# first suite, so any growth is other jobs. The load average is not used: the
# leg's own load dominates it (an uncontended search suite reads 20-35).
#
# The thresholds are set from runs 37782202746, 37986575337, 40547405940 and
# 50912618026 (#1953). The mongodb-elasticsearch leg of 37986575337, whose
# throughput fell to about half, ran import while 10 containers were added and
# every later suite with 0 MB free. The number of containers alone does not
# separate runs: a postgres leg ran at full speed beside 58 idle ones.
#
# Python 3.8-compatible, standard library only.
import re

HOST_MEM_LOW_MB = 1024
HOST_CONTAINERS_GROWTH = 10

_LINE = re.compile(r"\bsuite=(\S+) phase=(start|end)\b")
_MEM = re.compile(r"\bhost_mem_avail_mb=(\d+)(?!\S)")
_CONTAINERS = re.compile(r"\bhost_containers=(\d+)(?!\S)")


def contended_suites(text):
    """{suite: reason} for the contended suites, in run order. A reading that is
    missing or `unknown` never marks a suite."""
    mem, containers = {}, {}
    for line in (text or "").splitlines():
        m = _LINE.search(line)
        if not m:
            continue
        suite, phase = m.groups()
        free, count = _MEM.search(line), _CONTAINERS.search(line)
        mem.setdefault(suite, [])
        if free:
            mem[suite].append(int(free.group(1)))
        if count:
            containers[(suite, phase)] = int(count.group(1))
    out = {}
    for suite, free in mem.items():
        why = []
        if free and min(free) < HOST_MEM_LOW_MB:
            why.append("{:,} MB free".format(min(free)))
        start, end = containers.get((suite, "start")), containers.get((suite, "end"))
        if start is not None and end is not None and end - start >= HOST_CONTAINERS_GROWTH:
            why.append("+%d containers" % (end - start))
        if why:
            out[suite] = ", ".join(why)
    return out


def describe(contended):
    """'import: +10 containers; crud, search: 0 MB free' (suites with one reason together)."""
    by_reason = {}
    for suite, why in contended.items():
        by_reason.setdefault(why, []).append(suite)
    return "; ".join("%s: %s" % (", ".join(s), why) for why, s in by_reason.items())
