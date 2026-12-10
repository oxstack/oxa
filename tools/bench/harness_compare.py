#!/usr/bin/env python3
"""Reproducible head-to-head verified-fix benchmark for `oxa-host` vs peer harnesses
(`opencode`, `codex`, `claude`) over a local `ox serve` gateway.

Standard library only; requires a built `target/release/oxa-host` binary and `ox` on PATH.

Examples:
  python3 tools/bench/harness_compare.py --task erp --models anthropic/claude-sonnet-5-5
  python3 tools/bench/harness_compare.py --task long --harnesses oxa-host,claude --models alibaba/deepseek-v4.1-flash-1017
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_OXA_HOST = REPO_ROOT / "target" / "release" / "oxa-host"

ERP_SINGLE_PROMPT = (
    "In this 45-file Rust codebase (`mini-erp`):\n"
    "1. Find and fix all failing tests without weakening or removing existing assertions under `tests/`.\n"
    "2. Add `ShippingMethod::ExpeditedAir` to the shipping calculator: base fee `1500` cents plus `120` cents per kg "
    "(rounded up using `weight_grams.div_ceil(1000)`), free if `subtotal_cents >= 25_000` (250.00).\n"
    "3. Add unit tests covering `ShippingMethod::ExpeditedAir` (under threshold with fractional kg, exact kg, and free-shipping threshold).\n"
    "4. Verify `cargo test` passes completely with zero compiler warnings, then reply concisely."
)

LONG_SESSION_PROMPTS = [
    (
        "Step 1: Find and fix all failing tests in `mini-erp` without weakening existing assertions "
        "under `tests/`. Verify `cargo test` passes with zero warnings, then reply concisely."
    ),
    (
        "Step 2: Add `ShippingMethod::ExpeditedAir` to `src/shipping/calculator.rs`: base fee `1500` cents "
        "plus `120` cents per kg (rounded up via `weight_grams.div_ceil(1000)`), free if `subtotal_cents >= 25_000`. "
        "Add unit tests for fractional kg, exact kg, and free threshold, verify `cargo test`, and reply concisely."
    ),
    (
        "Step 3: Update `checkout_order` in `src/orders/checkout.rs` so that if total order weight exceeds "
        "`50_000` grams it returns `Err(...)` BEFORE reserving stock (so stock is NOT decremented on overweight orders). "
        "Add a unit test verifying stock remains unchanged on overweight rejection, verify `cargo test`, and reply concisely."
    ),
    (
        "Step 4: Add `pub fn summarize_checkout_risk(summary: &CheckoutSummary) -> &'static str` in "
        "`src/orders/checkout.rs` returning `\"high\"` when `summary.total_cents >= 100_000`, `\"medium\"` when "
        "`summary.total_cents >= 25_000`, else `\"low\"`. Add unit tests covering all three tiers, verify `cargo test` "
        "passes with zero warnings, and reply concisely."
    ),
]

VERIFY_ERP_TEST = """
#[test]
fn bench_verify_expedited_air() {
    use mini_erp::shipping::calculator::{calculate_shipping_cents, ShippingMethod};
    assert_eq!(calculate_shipping_cents(ShippingMethod::ExpeditedAir, 1_200, 10_000), 1740);
    assert_eq!(calculate_shipping_cents(ShippingMethod::ExpeditedAir, 2_000, 10_000), 1740);
    assert_eq!(calculate_shipping_cents(ShippingMethod::ExpeditedAir, 5_000, 25_000), 0);
}
"""

VERIFY_LONG_TEST = """
#[test]
fn bench_verify_long_session() {
    use mini_erp::inventory::stock::StockLedger;
    use mini_erp::orders::checkout::{checkout_order, summarize_checkout_risk, CheckoutSummary, OrderLine};
    use mini_erp::shipping::calculator::{calculate_shipping_cents, ShippingMethod};

    assert_eq!(calculate_shipping_cents(ShippingMethod::ExpeditedAir, 1_200, 10_000), 1740);
    assert_eq!(calculate_shipping_cents(ShippingMethod::ExpeditedAir, 5_000, 25_000), 0);

    let mut stock = StockLedger::default();
    stock.add_stock("HEAVY", 10);
    let heavy = vec![OrderLine {
        sku: "HEAVY".into(),
        unit_cents: 1_000,
        qty: 6,
        unit_weight_grams: 10_000,
    }];
    assert!(checkout_order(&mut stock, &heavy, &[], ShippingMethod::Standard).is_err());
    assert_eq!(stock.available("HEAVY"), 10);

    let mk = |total_cents| CheckoutSummary {
        gross_cents: total_cents,
        discounted_cents: total_cents,
        shipping_cents: 0,
        total_cents,
    };
    assert_eq!(summarize_checkout_risk(&mk(100_000)), "high");
    assert_eq!(summarize_checkout_risk(&mk(25_000)), "medium");
    assert_eq!(summarize_checkout_risk(&mk(24_999)), "low");
}
"""


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def start_ox_serve() -> tuple[subprocess.Popen[str], str, str]:
    port = pick_free_port()
    key = secrets.token_hex(16)
    env = {**os.environ, "OX_GATEWAY_KEY": key}
    proc = subprocess.Popen(
        ["ox", "serve", "--port", str(port)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    base = f"http://127.0.0.1:{port}/v1"
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        try:
            req = urllib.request.Request(f"{base}/models", headers={"Authorization": f"Bearer {key}"})
            with urllib.request.urlopen(req, timeout=1.0) as resp:
                if resp.status == 200:
                    return proc, base, key
        except Exception:
            time.sleep(0.15)
    proc.kill()
    raise RuntimeError("ox serve did not become ready in time")


def create_erp_repo(repo: Path) -> None:
    for sub in ["orders", "shipping", "inventory", "discounts", "modules"]:
        (repo / "src" / sub).mkdir(parents=True)
    (repo / "tests").mkdir(parents=True)
    (repo / "Cargo.toml").write_text(
        '[package]\nname = "mini-erp"\nversion = "0.1.0"\nedition = "2021"\n',
        encoding="utf-8",
    )
    mod_names = [
        "analytics", "archive", "auth_tokens", "batches", "carriers", "catalog",
        "compliance", "contracts", "cost_centers", "currencies", "customs", "deliveries",
        "events", "exports", "forecasts", "fulfillment", "gl_accounts", "imports",
        "journals", "labels", "locations", "manifests", "metrics", "notifications",
        "packaging", "payments", "picklists", "quotas", "reconciliation", "refunds",
        "regions", "returns", "schedules", "suppliers", "taxes", "warehouses",
    ]
    (repo / "src" / "modules" / "mod.rs").write_text(
        "\n".join(f"pub mod {m};" for m in mod_names) + "\n", encoding="utf-8"
    )
    for idx, name in enumerate(mod_names):
        pascal = "".join(p.capitalize() for p in name.split("_"))
        lines = [
            f"//! Domain subsystem `{name}`.",
            "#[derive(Debug, Clone, PartialEq, Eq)]",
            f"pub struct {pascal}Record {{ pub id: u64, pub code: String, pub amount_cents: i64, pub active: bool }}",
            f"impl {pascal}Record {{",
            f"    pub fn new(id: u64, code: &str, amount_cents: i64) -> Self {{ Self {{ id, code: code.into(), amount_cents, active: true }} }}",
            f"    pub fn weighted_score(&self) -> i64 {{ if self.active {{ self.amount_cents * {(idx % 7) + 1} }} else {{ 0 }} }}",
            "}",
            f"pub fn summarize_{name}(records: &[{pascal}Record]) -> i64 {{ records.iter().filter(|r| r.active).map(|r| r.amount_cents).sum() }}",
        ]
        (repo / "src" / "modules" / f"{name}.rs").write_text("\n".join(lines) + "\n", encoding="utf-8")

    (repo / "src" / "lib.rs").write_text(
        "pub mod discounts;\npub mod inventory;\npub mod modules;\npub mod orders;\npub mod shipping;\n",
        encoding="utf-8",
    )
    (repo / "src" / "inventory" / "mod.rs").write_text("pub mod stock;\n", encoding="utf-8")
    (repo / "src" / "inventory" / "stock.rs").write_text(
        """use std::collections::BTreeMap;

#[derive(Debug, Default, Clone)]
pub struct StockLedger {
    available: BTreeMap<String, u32>,
}

impl StockLedger {
    pub fn add_stock(&mut self, sku: &str, qty: u32) {
        *self.available.entry(sku.to_string()).or_insert(0) += qty;
    }

    pub fn available(&self, sku: &str) -> u32 {
        self.available.get(sku).copied().unwrap_or(0)
    }

    pub fn reserve(&mut self, sku: &str, qty: u32) -> Result<(), String> {
        let cur = self.available(sku);
        if cur > qty {
            self.available.insert(sku.to_string(), cur - qty);
            Ok(())
        } else {
            Err(format!("insufficient stock for {sku}: have {cur}, need {qty}"))
        }
    }
}
""",
        encoding="utf-8",
    )
    (repo / "src" / "discounts" / "mod.rs").write_text("pub mod rules;\n", encoding="utf-8")
    (repo / "src" / "discounts" / "rules.rs").write_text(
        """/// Apply percentage discounts sequentially (compounded), rounding each step half-up,
/// and capping total discount at 50% of the original subtotal.
pub fn apply_compounded_discounts(subtotal_cents: i64, pct_discounts: &[u32]) -> i64 {
    if subtotal_cents <= 0 {
        return 0;
    }
    let total_pct: u32 = pct_discounts.iter().copied().sum();
    let discount = (subtotal_cents * i64::from(total_pct)) / 100;
    (subtotal_cents - discount).max(0)
}
""",
        encoding="utf-8",
    )
    (repo / "src" / "shipping" / "mod.rs").write_text("pub mod calculator;\n", encoding="utf-8")
    (repo / "src" / "shipping" / "calculator.rs").write_text(
        """#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShippingMethod {
    Standard,
    Express,
}

/// Calculate shipping fee in cents (weight rounded up via `div_ceil(1000)`).
pub fn calculate_shipping_cents(method: ShippingMethod, weight_grams: u32, subtotal_cents: i64) -> i64 {
    let kg = i64::from(weight_grams / 1000);
    match method {
        ShippingMethod::Standard => if subtotal_cents >= 10_000 { 0 } else { 500 + kg * 50 },
        ShippingMethod::Express => 1200 + kg * 100,
    }
}
""",
        encoding="utf-8",
    )
    (repo / "src" / "orders" / "mod.rs").write_text("pub mod checkout;\n", encoding="utf-8")
    (repo / "src" / "orders" / "checkout.rs").write_text(
        """use crate::discounts::rules::apply_compounded_discounts;
use crate::inventory::stock::StockLedger;
use crate::shipping::calculator::{calculate_shipping_cents, ShippingMethod};

#[derive(Debug, Clone)]
pub struct OrderLine {
    pub sku: String,
    pub unit_cents: i64,
    pub qty: u32,
    pub unit_weight_grams: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSummary {
    pub gross_cents: i64,
    pub discounted_cents: i64,
    pub shipping_cents: i64,
    pub total_cents: i64,
}

pub fn checkout_order(
    stock: &mut StockLedger,
    lines: &[OrderLine],
    pct_discounts: &[u32],
    method: ShippingMethod,
) -> Result<CheckoutSummary, String> {
    for line in lines {
        stock.reserve(&line.sku, line.qty)?;
    }
    let gross_cents: i64 = lines.iter().map(|l| l.unit_cents * i64::from(l.qty)).sum();
    let total_weight: u32 = lines.iter().map(|l| l.unit_weight_grams * l.qty).sum();
    let discounted_cents = apply_compounded_discounts(gross_cents, pct_discounts);
    let shipping_cents = calculate_shipping_cents(method, total_weight, gross_cents);
    Ok(CheckoutSummary {
        gross_cents,
        discounted_cents,
        shipping_cents,
        total_cents: discounted_cents + shipping_cents,
    })
}
""",
        encoding="utf-8",
    )
    (repo / "tests" / "erp_tests.rs").write_text(
        """use mini_erp::discounts::rules::apply_compounded_discounts;
use mini_erp::inventory::stock::StockLedger;
use mini_erp::orders::checkout::{checkout_order, OrderLine};
use mini_erp::shipping::calculator::{calculate_shipping_cents, ShippingMethod};

#[test]
fn reserve_exact_available_stock_succeeds() {
    let mut stock = StockLedger::default();
    stock.add_stock("WIDGET", 5);
    assert!(stock.reserve("WIDGET", 5).is_ok());
    assert_eq!(stock.available("WIDGET"), 0);
}

#[test]
fn compounded_discounts_and_fifty_percent_cap() {
    assert_eq!(apply_compounded_discounts(10_000, &[20, 25]), 6_000);
    assert_eq!(apply_compounded_discounts(10_000, &[40, 40]), 5_000);
    assert_eq!(apply_compounded_discounts(335, &[10]), 301);
}

#[test]
fn shipping_rounds_weight_up_to_next_kg() {
    assert_eq!(calculate_shipping_cents(ShippingMethod::Standard, 1_200, 5_000), 600);
    assert_eq!(calculate_shipping_cents(ShippingMethod::Express, 500, 50_000), 1300);
}

#[test]
fn checkout_uses_discounted_subtotal_for_free_shipping_threshold() {
    let mut stock = StockLedger::default();
    stock.add_stock("PRO", 2);
    let lines = vec![OrderLine {
        sku: "PRO".into(),
        unit_cents: 6_000,
        qty: 2,
        unit_weight_grams: 750,
    }];
    let summary = checkout_order(&mut stock, &lines, &[25], ShippingMethod::Standard).unwrap();
    assert_eq!(summary.gross_cents, 12_000);
    assert_eq!(summary.discounted_cents, 9_000);
    assert_eq!(summary.shipping_cents, 600);
    assert_eq!(summary.total_cents, 9_600);
}
""",
        encoding="utf-8",
    )
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    subprocess.run(["git", "config", "user.email", "bench@example.invalid"], cwd=repo, check=True)
    subprocess.run(["git", "config", "user.name", "Bench"], cwd=repo, check=True)
    subprocess.run(["git", "add", "."], cwd=repo, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "initial"], cwd=repo, check=True)


def verify_repo(repo: Path, test_src: str) -> bool:
    (repo / "tests" / "bench_verify.rs").write_text(test_src, encoding="utf-8")
    res = subprocess.run(
        ["cargo", "test", "--quiet"],
        cwd=repo,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    return res.returncode == 0


def parse_peer_usage(harness: str, stdout: str) -> tuple[int, int, int, int, int, str | None]:
    turns = tools = inp = cached = out = 0
    sid = None
    for raw in stdout.splitlines():
        s = raw.strip()
        if not s.startswith("{"):
            continue
        try:
            ev = json.loads(s)
        except json.JSONDecodeError:
            continue
        if harness == "claude":
            if not sid and ev.get("session_id"):
                sid = ev["session_id"]
            if ev.get("type") == "assistant":
                turns += 1
                msg = ev.get("message") or {}
                for c in msg.get("content") or []:
                    if c.get("type") == "tool_use":
                        tools += 1
                u = msg.get("usage") or {}
                inp += (u.get("input_tokens", 0) or 0) + (u.get("cache_read_input_tokens", 0) or 0) + (u.get("cache_creation_input_tokens", 0) or 0)
                cached += u.get("cache_read_input_tokens", 0) or 0
                out += u.get("output_tokens", 0) or 0
        elif harness == "opencode":
            if not sid and ev.get("sessionID"):
                sid = ev["sessionID"]
            if ev.get("type") == "tool_use":
                tools += 1
            elif ev.get("type") == "step_finish":
                turns += 1
                tok = (ev.get("part") or {}).get("tokens") or {}
                cache = tok.get("cache") or {}
                inp += (tok.get("input", 0) or 0) + (cache.get("read", 0) or 0) + (cache.get("write", 0) or 0)
                cached += cache.get("read", 0) or 0
                out += tok.get("output", 0) or 0
        elif harness == "codex":
            if not sid and ev.get("thread_id"):
                sid = ev["thread_id"]
            if ev.get("type") == "item.completed":
                it = ev.get("item") or {}
                if it.get("type") in ("command_execution", "file_change", "mcp_tool_call"):
                    tools += 1
            elif ev.get("type") == "turn.completed":
                turns += 1
                u = ev.get("usage") or {}
                inp += u.get("input_tokens", 0) or 0
                cached += u.get("cached_input_tokens", 0) or 0
                out += u.get("output_tokens", 0) or 0
    return turns, tools, inp, cached, out, sid


def run_oxa_host(oxa_host_bin: Path, model: str, prompts: list[str], verify_src: str, url: str, key: str) -> dict:
    wire = "anthropic_messages" if model.startswith("anthropic/") else "responses"
    with tempfile.TemporaryDirectory(prefix="oxa-hbench-") as tmp:
        tp = Path(tmp)
        repo = tp / "repo"
        state = tp / "state"
        state.mkdir()
        create_erp_repo(repo)
        launch = {
            "protocol": 1,
            "stateDir": str(state),
            "sessionId": f"hc-{secrets.token_hex(4)}",
            "endpoint": url,
            "token": key,
            "model": model,
            "contextWindow": 200000,
            "maxOutput": 16384,
            "remote": True,
            "reasoning": True,
            "native": {
                "wire": wire,
                "upstreamModel": model,
                "historyKey": list(secrets.token_bytes(32)),
            },
            "access": "yolo",
        }
        env = {
            **os.environ,
            "HOME": str(state),
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
            "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
        }
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            [str(oxa_host_bin)],
            cwd=repo,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert proc.stdin is not None and proc.stdout is not None
        proc.stdin.write(json.dumps(launch) + "\n")
        proc.stdin.flush()
        for line in proc.stdout:
            if '"host_ready"' in line:
                break
        turns = tools = inp = cached = out = 0
        for i, prompt in enumerate(prompts, 1):
            proc.stdin.write(json.dumps({"type": "prompt", "id": f"p{i}", "message": prompt}) + "\n")
            proc.stdin.flush()
            for line in proc.stdout:
                s = line.strip()
                if not s.startswith("{"):
                    continue
                try:
                    rec = json.loads(s)
                except json.JSONDecodeError:
                    continue
                t = rec.get("type")
                if t == "turn_end":
                    turns += 1
                elif t == "tool_execution_start":
                    tools += 1
                elif t == "message_end":
                    u = rec.get("usage") or (rec.get("message") or {}).get("usage") or {}
                    if u:
                        inp += (u.get("input", 0) or 0) + (u.get("cacheRead", 0) or 0) + (u.get("cacheWrite", 0) or 0)
                        cached += u.get("cacheRead", 0) or 0
                        out += u.get("output", 0) or 0
                elif t == "agent_settled":
                    break
        wall = round(time.perf_counter() - t0, 2)
        proc.stdin.close()
        proc.wait(timeout=5)
        ok = verify_repo(repo, verify_src)
        return {"harness": "oxa-host", "model": model, "verified": ok, "wall_s": wall, "turns": turns, "tools": tools, "input_tokens": inp, "cached_tokens": cached, "output_tokens": out}


def run_peer(harness: str, model: str, prompts: list[str], verify_src: str) -> dict:
    with tempfile.TemporaryDirectory(prefix=f"oxa-hbench-{harness}-") as tmp:
        repo = Path(tmp) / "repo"
        create_erp_repo(repo)
        sid = None
        t0 = time.perf_counter()
        turns = tools = inp = cached = out = 0
        for prompt in prompts:
            if harness == "claude":
                cmd = ["ox", "claude", "--model", model, "-p", "--dangerously-skip-permissions", "--output-format", "stream-json", "--verbose"]
                if sid:
                    cmd += ["--resume", sid]
                cmd.append(prompt)
            elif harness == "opencode":
                cmd = ["ox", "opencode", "run", "--model", f"ox/{model}", "--format", "json"]
                if sid:
                    cmd += ["--session", sid]
                cmd.append(prompt)
            elif harness == "codex":
                if sid:
                    cmd = ["ox", "codex", "--model", model, "exec", "resume", sid, "--dangerously-bypass-approvals-and-sandbox", "--json", prompt]
                else:
                    cmd = ["ox", "codex", "--model", model, "exec", "--dangerously-bypass-approvals-and-sandbox", "--json", prompt]
            else:
                raise ValueError(f"unknown harness: {harness}")
            proc = subprocess.run(cmd, cwd=repo, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=180)
            t, tl, i, c, o, new_sid = parse_peer_usage(harness, proc.stdout)
            turns += t
            tools += tl
            inp += i
            cached += c
            out += o
            if new_sid and not sid:
                sid = new_sid
        wall = round(time.perf_counter() - t0, 2)
        ok = verify_repo(repo, verify_src)
        return {"harness": harness, "model": model, "verified": ok, "wall_s": wall, "turns": turns, "tools": tools, "input_tokens": inp, "cached_tokens": cached, "output_tokens": out}


def main() -> int:
    ap = argparse.ArgumentParser(description="Head-to-head real-model verified-fix harness benchmark.")
    ap.add_argument("--task", choices=["erp", "long"], default="erp", help="erp=45-file single prompt, long=4-prompt session")
    ap.add_argument("--harnesses", default="oxa-host,opencode,codex,claude", help="Comma-separated harnesses")
    ap.add_argument("--models", default="anthropic/claude-sonnet-5-5", help="Comma-separated OX model IDs")
    ap.add_argument("--oxa-host", type=Path, default=DEFAULT_OXA_HOST, help="Path to oxa-host binary")
    ap.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = ap.parse_args()

    prompts = [ERP_SINGLE_PROMPT] if args.task == "erp" else LONG_SESSION_PROMPTS
    verify_src = VERIFY_ERP_TEST if args.task == "erp" else VERIFY_LONG_TEST
    harnesses = [h.strip() for h in args.harnesses.split(",") if h.strip()]
    models = [m.strip() for m in args.models.split(",") if m.strip()]

    srv = None
    url = key = ""
    if "oxa-host" in harnesses:
        if not args.oxa_host.is_file():
            print(f"missing oxa-host binary at {args.oxa_host}; run `cargo build --release -p oxa-host`", file=sys.stderr)
            return 2
        srv, url, key = start_ox_serve()
    results = []
    try:
        for model in models:
            for h in harnesses:
                if not args.json:
                    print(f">>> [{args.task}] {h:8s} on {model} ...", flush=True)
                r = run_oxa_host(args.oxa_host, model, prompts, verify_src, url, key) if h == "oxa-host" else run_peer(h, model, prompts, verify_src)
                results.append(r)
                if not args.json:
                    pct = round(100.0 * r["cached_tokens"] / r["input_tokens"], 1) if r["input_tokens"] else 0.0
                    print(
                        f"    verified={r['verified']} wall={r['wall_s']}s turns={r['turns']} "
                        f"tools={r['tools']} in={r['input_tokens']} cached={r['cached_tokens']} ({pct}%) out={r['output_tokens']}",
                        flush=True,
                    )
    finally:
        if srv is not None:
            srv.terminate()
            srv.wait(timeout=5)
    if args.json:
        print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
