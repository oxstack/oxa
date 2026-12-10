#!/usr/bin/env python3
"""Compare oxa-host resume latency from the same compacted journal, without model calls."""
import argparse
import json
import os
from pathlib import Path
import select
import statistics
import subprocess
import tempfile
import time


def open_worker(binary, project, boot, deadline):
    start = time.monotonic()
    env = dict(os.environ, OXA_SYSTEM_SKILLS_DIR="", HOME=str(project.parent / "home"))
    with subprocess.Popen([binary], cwd=project, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        child.stdin.write(json.dumps(boot).encode() + b"\n")
        child.stdin.flush()
        if not select.select([child.stdout], [], [], deadline)[0]:
            child.kill()
            return None
        line = child.stdout.readline()
        elapsed = (time.monotonic() - start) * 1000
        child.stdin.close()
        status = child.wait(timeout=5)
        if status not in (0, 4) or not line or json.loads(line)["type"] != "host_ready":
            detail = child.stderr.read().decode(errors="replace")
            raise RuntimeError(f"worker exited with status {status}: {detail}")
        return elapsed


def populate(journal, initial, count, compact_every):
    parent = json.loads(initial.splitlines()[-1]).get("id")
    stamp = "2026-01-01T00:00:00.000Z"
    with journal.open("wb") as file:
        file.write(initial)

        def append(kind, entry_id, **fields):
            nonlocal parent
            record = dict(type=kind, id=entry_id, parentId=parent, timestamp=stamp, **fields)
            file.write(json.dumps(record, separators=(",", ":")).encode() + b"\n")
            parent = entry_id

        for index in range(count):
            message = f"Record {index}. " + "Project note, test result, and source reference. " * 22
            append("message", f"m{index:x}", message=dict(role="user", content=message))
            if (index + 1) % compact_every == 0:
                append("compaction", f"c{index:x}", summary=f"Checkpoint after record {index}.",
                       firstKeptEntryId=f"m{max(0, index - 9):x}", tokensBefore=32000,
                       details={}, fromHook=False)


def run(binaries, sizes, compact_every, samples, deadline):
    with tempfile.TemporaryDirectory(prefix="oxa-resume-") as folder:
        root = Path(folder).resolve()
        project, state = root / "project", root / "state"
        for path in (project, state, root / "home"):
            path.mkdir(mode=0o700)
        boot = dict(protocol=1, stateDir=str(state), sessionId="resume-bench", model="bench",
                    endpoint="http://127.0.0.1:9/v1", contextWindow=256000, maxOutput=1024,
                    access="read")
        if open_worker(binaries[0], project, boot, deadline) is None:
            raise RuntimeError("could not start fixture worker")
        journal, = state.rglob("*.jsonl")
        initial = journal.read_bytes()
        boot["resume"] = True
        for size in sizes:
            populate(journal, initial, size, compact_every)
            observations = [[] for _ in binaries]
            for sample in range(samples):
                order = range(len(binaries))
                for index in (order if sample % 2 == 0 else reversed(order)):
                    measured = open_worker(binaries[index], project, boot, deadline)
                    observations[index].append(measured)
            for binary, group in zip(binaries, observations):
                complete = [value for value in group if value is not None]
                print(json.dumps(dict(binary=str(binary), messages=size,
                                      compactions=size // compact_every, journal_bytes=journal.stat().st_size,
                                      ready_ms=[round(value, 1) for value in complete],
                                      median_ms=round(statistics.median(complete), 1) if complete else None,
                                      timed_out=len(group) - len(complete))), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=lambda value: Path(value).resolve(), nargs="+")
    parser.add_argument("--sizes", type=int, nargs="+", default=[100, 10000])
    parser.add_argument("--compact-every", type=int, default=100)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--deadline", type=float, default=20)
    args = parser.parse_args()
    if min(args.compact_every, args.samples, args.deadline, *args.sizes) <= 0:
        parser.error("sizes, frequency, sample count, and deadline must be positive")
    run(args.binaries, args.sizes, args.compact_every, args.samples, args.deadline)
