#!/usr/bin/env python3
"""Measure one strict → turbo → strict session through the public Oxa RPC protocol."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def command(proc, kind, **fields):
    start = time.monotonic()
    proc.stdin.write(json.dumps({"type": kind, **fields}) + "\n")
    proc.stdin.flush()
    first = None
    usage = None
    for line in proc.stdout:
        event = json.loads(line)
        if event["type"] == "response":
            if not event["success"]:
                raise RuntimeError(event.get("error", "RPC command failed"))
            if kind != "prompt":
                return {"switch_ms": round(1000 * (time.monotonic() - start), 2)}
        if event["type"] == "message_update" and first is None:
            first = round(1000 * (time.monotonic() - start))
        if event["type"] == "message_end" and event["message"]["role"] == "assistant":
            usage = event["message"]["usage"]
        if event["type"] == "agent_settled":
            if first is None or not usage or event.get("aborted"):
                raise RuntimeError("No completed streaming reply")
            cached = usage["cacheRead"]
            prompt = usage["input"] + cached
            return dict(first_delta_ms=first, prompt=prompt, cached=cached,
                        output=usage["output"], hit_percent=round(100 * cached / prompt, 2))
    raise RuntimeError("Oxa closed before replying")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oxa", default="target/debug/oxa")
    parser.add_argument("--model", default="qwen4-35b-a3b-local")
    args = parser.parse_args()
    binary = Path(shutil.which(args.oxa) or args.oxa).resolve()
    with tempfile.TemporaryDirectory() as root:
        project = Path(root, "project")
        project.mkdir()
        env = {"HOME": root, "PATH": os.environ["PATH"],
               "OXA_ENGINE_URL": os.environ.get("OXA_ENGINE_URL", "http://127.0.0.1:8090/v1")}
        with subprocess.Popen([binary, "--mode", "rpc", "--model", args.model, "--no-tools"],
                              cwd=project, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as proc:
            model = args.model
            for suffix, prompt in [
                ("", "Write a one-line Rust function double(n: u32) returning n times two. Code only."),
                ("", "Give one assert_eq! test for it. Code only."),
                (":turbo", "Give another test for zero. Code only."),
                ("", "What does double(9) return? Number only."),
            ]:
                row = {"model": args.model + suffix}
                if model != row["model"]:
                    model = row["model"]
                    row.update(command(proc, "set_model", modelId=model))
                row.update(command(proc, "prompt", message=prompt))
                print(json.dumps(row), flush=True)
            proc.stdin.close()
            if proc.wait():
                raise RuntimeError("Oxa exited unsuccessfully")


if __name__ == "__main__":
    main()
