#!/usr/bin/env python3
"""Offline standalone benchmark for Oxa fast-path speed and token efficiency.

Measures against a local `oxa` / `oxa-host` / `oxa-fake` build with zero network access:
  1. Binary sizes (`oxa`, `oxa-host`)
  2. Cold CLI startup latency (`oxa --version`, median of N runs)
  3. Cold `oxa -p` single-turn latency over loopback `oxa-fake`
  4. `outline` vs full `read_many` byte/token reduction on a multi-file Rust crate
  5. Wire-live unchanged-read deduplication savings (1st read vs 2nd duplicate read)
  6. Parallel `outline(query, include_body)` single-turn symbol lookup across `oxa-core/src`
  7. Parallel `grep` & `find` turn speed across the full Oxa workspace
  8. Cold `oxa-host` stdio runtime single-turn latency over loopback `oxa-fake`

Usage:
  python3 tools/bench/fast_path_bench.py [--release] [--samples 10] [--json]
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]


def find_bin(name: str, profile_dir: Path) -> Path:
    path = profile_dir / name
    if not path.is_file():
        raise FileNotFoundError(f"missing binary: {path} (build with cargo build first)")
    return path


def bench_version_latency(oxa_bin: Path, samples: int) -> dict[str, float]:
    times_ms: list[float] = []
    # Warm filesystem page cache once.
    subprocess.run([str(oxa_bin), "--version"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    for _ in range(samples):
        t0 = time.perf_counter()
        subprocess.run([str(oxa_bin), "--version"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        times_ms.append((time.perf_counter() - t0) * 1000.0)
    return {
        "median_ms": round(statistics.median(times_ms), 2),
        "min_ms": round(min(times_ms), 2),
        "max_ms": round(max(times_ms), 2),
    }


def start_fake_server(fake_bin: Path, script_path: Path) -> tuple[subprocess.Popen[str], str]:
    proc = subprocess.Popen(
        [str(fake_bin), "--script", str(script_path), "--port", "0"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None
    line = proc.stdout.readline().strip()
    url = line.removeprefix("listening ").strip()
    if not url.startswith("http://"):
        err = proc.stderr.read() if proc.stderr else ""
        proc.kill()
        raise RuntimeError(f"oxa-fake failed to start: {line!r} {err}")
    return proc, url


def run_oxa_json_turn(
    oxa_bin: Path,
    fake_bin: Path,
    cwd: Path,
    script: list[dict],
    prompt: str,
) -> tuple[float, list[dict]]:
    with tempfile.TemporaryDirectory(prefix="oxa-fast-bench-") as tmp:
        tmp_path = Path(tmp)
        script_path = tmp_path / "script.jsonl"
        script_path.write_text(
            "\n".join(json.dumps(turn) for turn in script) + "\n",
            encoding="utf-8",
        )
        proc, url = start_fake_server(fake_bin, script_path)
        try:
            env = {
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(tmp_path / "home"),
                "OXA_ENGINE_URL": url,
                "OXA_AGENT_DIR": str(tmp_path / "agent"),
            }
            (tmp_path / "home").mkdir(parents=True, exist_ok=True)
            t0 = time.perf_counter()
            res = subprocess.run(
                [
                    str(oxa_bin),
                    "-p",
                    "--mode",
                    "json",
                    "--no-session",
                    "--no-context-files",
                    "--no-skills",
                    "--no-extensions",
                    "--no-mcp",
                    "--no-web-search",
                    "--thinking",
                    "off",
                    prompt,
                ],
                cwd=str(cwd),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            if res.returncode != 0:
                raise RuntimeError(f"oxa failed ({res.returncode}): {res.stderr}")
            records = []
            for line in res.stdout.splitlines():
                line = line.strip()
                if line.startswith("{"):
                    try:
                        records.append(json.loads(line))
                    except json.JSONDecodeError:
                        pass
            return elapsed_ms, records
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()


def tool_result_bytes_list(records: list[dict], tool_name: str) -> list[int]:
    out: list[int] = []
    for rec in records:
        if rec.get("type") == "tool_execution_end" and rec.get("toolName") == tool_name:
            total = 0
            result = rec.get("result", {})
            for item in result.get("content", []):
                if isinstance(item, dict) and isinstance(item.get("text"), str):
                    total += len(item["text"].encode("utf-8"))
            out.append(total)
    return out


def tool_result_bytes(records: list[dict], tool_name: str) -> int:
    return sum(tool_result_bytes_list(records, tool_name))


def bench_read_dedup(oxa_bin: Path, fake_bin: Path) -> dict[str, object]:
    target_file = "oxa-core/src/exec.rs"
    script = [
        {"tool_calls": [{"id": "r1", "name": "read", "args": json.dumps({"path": target_file, "limit": 200})}]},
        {"tool_calls": [{"id": "r2", "name": "read", "args": json.dumps({"path": target_file, "limit": 200})}]},
        {"text": "done"},
    ]
    ms, recs = run_oxa_json_turn(oxa_bin, fake_bin, REPO_ROOT, script, "read twice")
    sizes = tool_result_bytes_list(recs, "read")
    first = sizes[0] if len(sizes) > 0 else 0
    second = sizes[1] if len(sizes) > 1 else 0
    saved_pct = round((1.0 - (second / first)) * 100.0, 1) if first else 0.0
    return {
        "first_read_bytes": first,
        "second_unchanged_read_bytes": second,
        "dedup_savings_pct": saved_pct,
        "turn_ms": round(ms, 2),
    }


def bench_symbol_lookup(oxa_bin: Path, fake_bin: Path) -> dict[str, object]:
    script = [
        {
            "tool_calls": [
                {
                    "id": "s1",
                    "name": "outline",
                    "args": json.dumps(
                        {
                            "paths": ["oxa-core/src"],
                            "query": "start_speculative_summary",
                            "include_body": True,
                        }
                    ),
                }
            ]
        },
        {"text": "found"},
    ]
    ms, recs = run_oxa_json_turn(oxa_bin, fake_bin, REPO_ROOT, script, "find symbol")
    return {
        "turn_ms": round(ms, 2),
        "bytes": tool_result_bytes(recs, "outline"),
    }


def bench_parallel_grep_find(oxa_bin: Path, fake_bin: Path) -> dict[str, object]:
    grep_script = [
        {"tool_calls": [{"id": "g1", "name": "grep", "args": json.dumps({"pattern": "DoneState"})}]},
        {"text": "done"},
    ]
    grep_ms, grep_recs = run_oxa_json_turn(oxa_bin, fake_bin, REPO_ROOT, grep_script, "grep workspace")
    find_script = [
        {"tool_calls": [{"id": "f1", "name": "find", "args": json.dumps({"pattern": "*.rs"})}]},
        {"text": "done"},
    ]
    find_ms, find_recs = run_oxa_json_turn(oxa_bin, fake_bin, REPO_ROOT, find_script, "find workspace")
    return {
        "grep_turn_ms": round(grep_ms, 2),
        "grep_bytes": tool_result_bytes(grep_recs, "grep"),
        "find_turn_ms": round(find_ms, 2),
        "find_bytes": tool_result_bytes(find_recs, "find"),
    }


def bench_oxa_host_turn(host_bin: Path, fake_bin: Path, samples: int) -> dict[str, float] | None:
    if not host_bin.is_file():
        return None
    times_ms: list[float] = []
    for _ in range(samples):
        with tempfile.TemporaryDirectory(prefix="oxa-host-bench-") as tmp:
            tmp_path = Path(tmp)
            cwd = tmp_path / "work"
            state = tmp_path / "state"
            cwd.mkdir()
            state.mkdir()
            script_path = tmp_path / "script.jsonl"
            script_path.write_text(json.dumps({"text": "ok"}) + "\n", encoding="utf-8")
            proc, url = start_fake_server(fake_bin, script_path)
            try:
                launch = {
                    "protocol": 1,
                    "stateDir": str(state),
                    "sessionId": "bench-host",
                    "endpoint": f"{url}/v1",
                    "model": "fake-model",
                    "contextWindow": 65536,
                    "maxOutput": 4096,
                    "remote": True,
                    "access": "read",
                }
                payload = json.dumps(launch) + "\n" + json.dumps({"type": "prompt", "id": "p1", "message": "ping"}) + "\n"
                t0 = time.perf_counter()
                host_proc = subprocess.Popen(
                    [str(host_bin)],
                    cwd=str(cwd),
                    env={"PATH": os.environ.get("PATH", ""), "HOME": str(state)},
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                )
                assert host_proc.stdin is not None and host_proc.stdout is not None
                host_proc.stdin.write(payload)
                host_proc.stdin.flush()
                for line in host_proc.stdout:
                    line = line.strip()
                    if line.startswith("{"):
                        try:
                            rec = json.loads(line)
                            if rec.get("type") == "agent_settled":
                                break
                        except json.JSONDecodeError:
                            pass
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                host_proc.stdin.close()
                rc = host_proc.wait(timeout=5)
                if rc != 0:
                    err = host_proc.stderr.read() if host_proc.stderr else ""
                    raise RuntimeError(f"oxa-host failed ({rc}): {err}")
                times_ms.append(elapsed_ms)
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
    return {
        "median_ms": round(statistics.median(times_ms), 2),
        "min_ms": round(min(times_ms), 2),
        "max_ms": round(max(times_ms), 2),
    }


def bench_single_turn(oxa_bin: Path, fake_bin: Path, samples: int) -> dict[str, float]:
    times_ms: list[float] = []
    script = [{"text": "ok"}]
    with tempfile.TemporaryDirectory(prefix="oxa-turn-cwd-") as cwd:
        for _ in range(samples):
            ms, _ = run_oxa_json_turn(oxa_bin, fake_bin, Path(cwd), script, "ping")
            times_ms.append(ms)
    return {
        "median_ms": round(statistics.median(times_ms), 2),
        "min_ms": round(min(times_ms), 2),
        "max_ms": round(max(times_ms), 2),
    }


def bench_outline_vs_read(oxa_bin: Path, fake_bin: Path) -> dict[str, object]:
    target_dir = REPO_ROOT / "oxa-tools" / "src"
    rust_files = sorted(p.name for p in target_dir.glob("*.rs"))[:8]
    raw_bytes = sum((target_dir / f).stat().st_size for f in rust_files)

    outline_script = [
        {
            "tool_calls": [
                {"id": "c1", "name": "outline", "args": json.dumps({"paths": rust_files})}
            ]
        },
        {"text": "outlined"},
    ]
    outline_ms, outline_recs = run_oxa_json_turn(oxa_bin, fake_bin, target_dir, outline_script, "map files")
    outline_bytes = tool_result_bytes(outline_recs, "outline")

    read_script = [
        {
            "tool_calls": [
                {"id": "c1", "name": "read_many", "args": json.dumps({"paths": rust_files})}
            ]
        },
        {"text": "read"},
    ]
    read_ms, read_recs = run_oxa_json_turn(oxa_bin, fake_bin, target_dir, read_script, "read files")
    read_bytes = tool_result_bytes(read_recs, "read_many")

    reduction_pct = round((1.0 - (outline_bytes / raw_bytes)) * 100.0, 1) if raw_bytes else 0.0
    return {
        "files": len(rust_files),
        "raw_source_bytes": raw_bytes,
        "outline_bytes": outline_bytes,
        "outline_vs_raw_reduction_pct": reduction_pct,
        "outline_turn_ms": round(outline_ms, 2),
        "read_many_bytes": read_bytes,
        "read_many_turn_ms": round(read_ms, 2),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="benchmark target/release binaries")
    parser.add_argument("--samples", type=int, default=5, help="samples for latency medians")
    parser.add_argument("--json", action="store_true", help="emit JSON only")
    args = parser.parse_args()

    profile = "release" if args.release else "debug"
    profile_dir = REPO_ROOT / "target" / profile
    oxa_bin = find_bin("oxa", profile_dir)
    fake_bin = find_bin("oxa-fake", profile_dir)
    host_bin = profile_dir / "oxa-host"

    results = {
        "profile": profile,
        "binary_sizes_mb": {
            "oxa": round(oxa_bin.stat().st_size / (1024 * 1024), 2),
            "oxa-host": round(host_bin.stat().st_size / (1024 * 1024), 2) if host_bin.is_file() else None,
        },
        "cold_version_ms": bench_version_latency(oxa_bin, args.samples),
        "cold_single_turn_ms": bench_single_turn(oxa_bin, fake_bin, args.samples),
        "oxa_host_single_turn_ms": bench_oxa_host_turn(host_bin, fake_bin, args.samples),
        "outline_vs_read_many": bench_outline_vs_read(oxa_bin, fake_bin),
        "symbol_lookup_body": bench_symbol_lookup(oxa_bin, fake_bin),
        "unchanged_read_dedup": bench_read_dedup(oxa_bin, fake_bin),
        "parallel_grep_find": bench_parallel_grep_find(oxa_bin, fake_bin),
    }

    if args.json:
        print(json.dumps(results, indent=2))
    else:
        print(f"Oxa Fast-Path Benchmark ({profile})")
        print(f"  Binary sizes:      oxa={results['binary_sizes_mb']['oxa']} MB, oxa-host={results['binary_sizes_mb']['oxa-host']} MB")
        print(f"  oxa --version:     median {results['cold_version_ms']['median_ms']} ms (min {results['cold_version_ms']['min_ms']} ms)")
        print(f"  oxa -p 1-turn:     median {results['cold_single_turn_ms']['median_ms']} ms (min {results['cold_single_turn_ms']['min_ms']} ms)")
        if results["oxa_host_single_turn_ms"]:
            hm = results["oxa_host_single_turn_ms"]
            print(f"  oxa-host 1-turn:   median {hm['median_ms']} ms (min {hm['min_ms']} ms)")
        ov = results["outline_vs_read_many"]
        print(
            f"  outline ({ov['files']} files): {ov['outline_bytes']} B vs {ov['raw_source_bytes']} B raw "
            f"({ov['outline_vs_raw_reduction_pct']}% reduction, turn {ov['outline_turn_ms']} ms)"
        )
        print(f"  read_many ({ov['files']} files): {ov['read_many_bytes']} B (turn {ov['read_many_turn_ms']} ms)")
        sl = results["symbol_lookup_body"]
        print(f"  outline symbol+body: {sl['bytes']} B across oxa-core/src (turn {sl['turn_ms']} ms)")
        dd = results["unchanged_read_dedup"]
        print(
            f"  read dedup:        1st {dd['first_read_bytes']} B -> 2nd {dd['second_unchanged_read_bytes']} B "
            f"({dd['dedup_savings_pct']}% saved)"
        )
        gf = results["parallel_grep_find"]
        print(
            f"  parallel search:   grep {gf['grep_turn_ms']} ms ({gf['grep_bytes']} B), "
            f"find {gf['find_turn_ms']} ms ({gf['find_bytes']} B)"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
