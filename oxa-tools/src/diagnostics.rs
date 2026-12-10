//! Deterministic compiler and test failure extraction for verbose shell output.
//!
//! Strips repetitive progress lines (`Compiling ...`, `test ... ok`, `PASS ...`, `=== RUN`)
//! while preserving compiler errors, failing test stdout/assertions, and final summaries.
//! Pure and deterministic (W4): same input -> identical output.

/// Extract concise compiler/test diagnostics when `text` is clearly a verbose build or test log
/// with meaningful noise that can be removed. Returns `None` for unrecognized outputs or when
/// condensation would not save significant bytes.
pub(crate) fn extract(text: &str) -> Option<String> {
    let (verify_line, body) = match text.split_once('\n') {
        Some((first, rest)) if first.starts_with("verify (") && first.contains("): `") => (Some(first), rest),
        _ => (None, text),
    };
    let lines: Vec<&str> = body.lines().collect();
    if lines.len() < 12 {
        return None;
    }

    let extracted = extract_rust(&lines)
        .or_else(|| extract_pytest(&lines))
        .or_else(|| extract_go(&lines))
        .or_else(|| extract_js_ts(&lines))?;

    let condensed = extracted.trim();
    if condensed.is_empty() {
        return None;
    }
    // Only replace raw output when we save at least 25% AND at least 1024 bytes.
    if condensed.len() + 1024 > body.len() || condensed.len() * 4 >= body.len() * 3 {
        return None;
    }
    let mut result = String::new();
    if let Some(vl) = verify_line {
        result.push_str(vl);
        result.push('\n');
    }
    if let Some(header) = diagnostic_summary_header(condensed) {
        result.push_str(&header);
        result.push('\n');
    }
    result.push_str(condensed);
    Some(result)
}

/// Build a compact 1-line jump header summarizing error/test-failure counts and the first
/// `file:line` location so the model can navigate directly to the root cause.
fn diagnostic_summary_header(condensed: &str) -> Option<String> {
    let mut errors = 0usize;
    let mut failed_tests = 0usize;
    let mut first_loc: Option<String> = None;

    for line in condensed.lines() {
        let t = line.trim();
        if t.starts_with("error[")
            || (t.starts_with("error:")
                && !t.starts_with("error: could not compile")
                && !t.starts_with("error: test failed"))
        {
            errors += 1;
        }
        if (t.starts_with("test ") && t.ends_with("... FAILED"))
            || t.starts_with("FAILED ")
            || t.starts_with("--- FAIL: ")
            || t.starts_with("FAIL [")
        {
            failed_tests += 1;
        }
        if first_loc.is_none() {
            if let Some(loc) = t.strip_prefix("--> ").map(str::trim) {
                if !loc.is_empty() {
                    first_loc = Some(loc.to_string());
                }
            } else if let Some((_, after)) = t.split_once("panicked at ") {
                let loc = after.trim().trim_end_matches(':');
                if !loc.is_empty() {
                    first_loc = Some(loc.to_string());
                }
            } else if t.contains(": error TS") {
                if let Some((loc, _)) = t.split_once(": error TS") {
                    first_loc = Some(loc.trim().to_string());
                }
            } else if t.starts_with("File \"") && t.contains(", line ") {
                first_loc = Some(t.to_string());
            } else if let Some(idx) = t.find(".go:") {
                let after = &t[idx + 4..];
                let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() {
                    let prefix = &t[..idx + 3];
                    let file = prefix.split_whitespace().last().unwrap_or(prefix);
                    first_loc = Some(format!("{file}:{digits}"));
                }
            }
        }
    }

    if errors == 0 && failed_tests == 0 && first_loc.is_none() {
        return None;
    }
    let mut parts = Vec::new();
    if errors > 0 {
        parts.push(format!("{errors} error(s)"));
    }
    if failed_tests > 0 {
        parts.push(format!("{failed_tests} failing test(s)"));
    }
    if let Some(loc) = first_loc {
        parts.push(format!("first: {loc}"));
    }
    Some(format!("[diagnostics: {}]", parts.join(", ")))
}

fn is_status_footer(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("Command exited with code ")
        || t.starts_with("Command timed out after ")
        || t.starts_with("Command aborted")
}

/// Rust: `cargo check` / `cargo build` / `cargo clippy` / `cargo test` / `rustc`.
fn extract_rust(lines: &[&str]) -> Option<String> {
    let looks_rust = lines.iter().any(|l| {
        let t = l.trim_start();
        t.starts_with("error[E")
            || t.starts_with("error: could not compile")
            || t.starts_with("test result: FAILED")
            || (t.starts_with("Compiling ") && t.contains(" v"))
            || t.starts_with("running ") && t.ends_with(" tests")
    });
    if !looks_rust {
        return None;
    }

    let mut out: Vec<&str> = Vec::new();
    let mut in_error_block = false;
    let mut in_failures_section = false;
    let mut saw_diagnostic = false;

    for &line in lines {
        let t = line.trim_start();
        if is_status_footer(line) {
            in_error_block = false;
            out.push(line);
            continue;
        }
        // Entering `failures:` section of `cargo test` output.
        if t == "failures:" {
            in_failures_section = true;
            in_error_block = false;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if in_failures_section {
            if t.starts_with("test result:") {
                out.push(line);
                in_failures_section = false;
            } else if t.starts_with("Running ") && t.contains("target/") {
                in_failures_section = false;
            } else {
                out.push(line);
            }
            continue;
        }
        // Single-line failed test notice (`test foo::bar ... FAILED`).
        if t.starts_with("test ") && t.ends_with("... FAILED") {
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if t.starts_with("test result: FAILED") {
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        // Compiler / cargo error block.
        if t.starts_with("error[") || t.starts_with("error:") {
            in_error_block = true;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if in_error_block {
            if t.is_empty() {
                out.push(line);
                in_error_block = false;
            } else if is_rust_noise(t) {
                in_error_block = false;
            } else {
                out.push(line);
            }
            continue;
        }
        // Nextest style FAIL lines.
        if t.starts_with("FAIL [") || t.starts_with("Summary [") {
            saw_diagnostic = true;
            out.push(line);
        }
    }

    saw_diagnostic.then(|| out.join("\n"))
}

fn is_rust_noise(trimmed: &str) -> bool {
    trimmed.starts_with("Compiling ")
        || trimmed.starts_with("Checking ")
        || trimmed.starts_with("Downloading ")
        || trimmed.starts_with("Downloaded ")
        || trimmed.starts_with("Fresh ")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Running ")
        || (trimmed.starts_with("test ") && trimmed.ends_with("... ok"))
        || (trimmed.starts_with("test ") && trimmed.ends_with("... ignored"))
        || trimmed.starts_with("PASS [")
}

/// Python: `pytest`.
fn extract_pytest(lines: &[&str]) -> Option<String> {
    let looks_pytest = lines.iter().any(|l| {
        l.contains("=== FAILURES ===")
            || l.contains("=== ERRORS ===")
            || l.contains("=== short test summary info ===")
            || l.starts_with("FAILED ")
    });
    if !looks_pytest {
        return None;
    }

    let mut out: Vec<&str> = Vec::new();
    let mut keep = false;
    let mut saw_diagnostic = false;

    for &line in lines {
        let t = line.trim();
        if is_status_footer(line) {
            keep = false;
            out.push(line);
            continue;
        }
        if t.starts_with("===")
            && (t.contains("FAILURES") || t.contains("ERRORS") || t.contains("short test summary"))
        {
            keep = true;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if t.starts_with("===") && t.ends_with("===") && (t.contains("failed") || t.contains("error")) {
            keep = false;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if t.starts_with("===") && t.ends_with("===") && t.contains("warnings summary") {
            keep = false;
            continue;
        }
        if keep {
            out.push(line);
        } else if t.starts_with("FAILED ") || t.starts_with("ERROR ") {
            saw_diagnostic = true;
            out.push(line);
        }
    }

    saw_diagnostic.then(|| out.join("\n"))
}

/// Go: `go test` / `go build`.
fn extract_go(lines: &[&str]) -> Option<String> {
    let looks_go = lines.iter().any(|l| {
        let t = l.trim_start();
        t.starts_with("--- FAIL:")
            || t.starts_with("FAIL\t")
            || t.starts_with("=== RUN   ")
            || t.starts_with("--- PASS:")
    });
    if !looks_go {
        return None;
    }

    let mut out: Vec<&str> = Vec::new();
    let mut in_fail = false;
    let mut saw_diagnostic = false;

    for &line in lines {
        let t = line.trim_start();
        if is_status_footer(line) {
            in_fail = false;
            out.push(line);
            continue;
        }
        if t.starts_with("=== RUN")
            || t.starts_with("=== PAUSE")
            || t.starts_with("=== CONT")
            || t.starts_with("--- PASS:")
            || t.starts_with("ok  \t")
            || t == "PASS"
        {
            in_fail = false;
            continue;
        }
        if t.starts_with("--- FAIL:") || t.starts_with("FAIL\t") || t == "FAIL" || t.starts_with("panic:") {
            in_fail = true;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if in_fail || (t.contains(".go:") && (t.contains(": ") || t.contains("undefined:"))) {
            saw_diagnostic = true;
            out.push(line);
        }
    }

    saw_diagnostic.then(|| out.join("\n"))
}

/// JavaScript / TypeScript: `tsc`, `jest`, `vitest`.
fn extract_js_ts(lines: &[&str]) -> Option<String> {
    let looks_js_ts = lines.iter().any(|l| {
        let t = l.trim_start();
        t.contains("error TS")
            || t.starts_with("FAIL ")
            || t.starts_with("❯ FAIL")
            || t.starts_with("● ")
            || t.starts_with("Test Suites:")
            || t.starts_with("Test Files ")
    });
    if !looks_js_ts {
        return None;
    }

    let mut out: Vec<&str> = Vec::new();
    let mut in_block = false;
    let mut saw_diagnostic = false;

    for &line in lines {
        let t = line.trim_start();
        if is_status_footer(line) {
            in_block = false;
            out.push(line);
            continue;
        }
        if t.starts_with("PASS ") || t.starts_with("✓ ") || t.starts_with("✔ ") || t.starts_with("○ ") {
            in_block = false;
            continue;
        }
        if t.contains("error TS")
            || t.starts_with("FAIL ")
            || t.starts_with("❯ ")
            || t.starts_with("● ")
            || t.starts_with("× ")
            || t.starts_with("AssertionError")
            || t.starts_with("Expected:")
            || t.starts_with("Received:")
            || t.starts_with("Test Suites:")
            || t.starts_with("Test Files ")
            || t.starts_with("Tests:")
            || t.starts_with("Tests ")
        {
            in_block = true;
            saw_diagnostic = true;
            out.push(line);
            continue;
        }
        if in_block {
            if t.is_empty() {
                out.push(line);
                in_block = false;
            } else {
                out.push(line);
            }
        }
    }

    saw_diagnostic.then(|| out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_test_failure_drops_passing_noise_and_keeps_panic() {
        let mut raw = String::new();
        for i in 0..80 {
            raw.push_str(&format!("   Compiling dep_{i} v0.1.0\n"));
        }
        raw.push_str("running 100 tests\n");
        for i in 0..99 {
            raw.push_str(&format!("test suite::pass_{i} ... ok\n"));
        }
        raw.push_str("test suite::broken_retry ... FAILED\n\n");
        raw.push_str("failures:\n\n");
        raw.push_str("---- suite::broken_retry stdout ----\n");
        raw.push_str("thread 'suite::broken_retry' panicked at src/retry.rs:42:9:\n");
        raw.push_str("assertion `left == right` failed\n  left: 2\n right: 3\n\n");
        raw.push_str("failures:\n    suite::broken_retry\n\n");
        raw.push_str("test result: FAILED. 99 passed; 1 failed; 0 ignored\n\n");
        raw.push_str("Command exited with code 101\n");

        let extracted = extract(&raw).expect("should condense noisy rust test output");
        assert!(extracted.len() * 4 < raw.len(), "expected >4x reduction");
        assert!(extracted.contains("suite::broken_retry"));
        assert!(extracted.contains("src/retry.rs:42:9"));
        assert!(extracted.contains("left: 2"));
        assert!(extracted.contains("Command exited with code 101"));
        assert!(!extracted.contains("Compiling dep_0"));
        assert!(!extracted.contains("pass_50 ... ok"));
    }

    #[test]
    fn pytest_failure_drops_passed_lines_and_keeps_assertion() {
        let mut raw = String::new();
        for i in 0..80 {
            raw.push_str(&format!("tests/test_app.py::test_case_{i} PASSED [ 50%]\n"));
        }
        raw.push_str("tests/test_app.py::test_invoice FAILED [100%]\n");
        raw.push_str("=================================== FAILURES ===================================\n");
        raw.push_str("_________________________________ test_invoice _________________________________\n");
        raw.push_str("    def test_invoice():\n>       assert total == 42\nE       assert 41 == 42\n");
        raw.push_str("=========================== short test summary info ============================\n");
        raw.push_str("FAILED tests/test_app.py::test_invoice - assert 41 == 42\n");
        raw.push_str("========================= 1 failed, 80 passed in 0.42s =========================\n");
        raw.push_str("Command exited with code 1\n");

        let extracted = extract(&raw).expect("should condense pytest output");
        assert!(extracted.contains("assert 41 == 42"));
        assert!(extracted.contains("1 failed, 80 passed"));
        assert!(!extracted.contains("test_case_0 PASSED"));
    }

    #[test]
    fn go_test_failure_drops_pass_noise() {
        let mut raw = String::new();
        for i in 0..80 {
            raw.push_str(&format!("=== RUN   TestOk{i}\n--- PASS: TestOk{i} (0.00s)\n"));
        }
        raw.push_str("=== RUN   TestBroken\n");
        raw.push_str("    worker_test.go:19: got 5 want 6\n");
        raw.push_str("--- FAIL: TestBroken (0.01s)\n");
        raw.push_str("FAIL\texample.com/pkg\t0.12s\n");
        raw.push_str("Command exited with code 1\n");

        let extracted = extract(&raw).expect("should condense go test output");
        assert!(extracted.contains("worker_test.go:19: got 5 want 6"));
        assert!(extracted.contains("first: worker_test.go:19"), "{extracted}");
        assert!(extracted.contains("--- FAIL: TestBroken"));
        assert!(!extracted.contains("TestOk0"));
    }

    #[test]
    fn verify_header_and_rust_panic_location_are_preserved() {
        let mut raw = String::from("verify (targeted): `cargo test -p alpha`\nrunning 90 tests\n");
        for i in 0..89 {
            raw.push_str(&format!("test case_{i} ... ok\n"));
        }
        raw.push_str("test case_fail ... FAILED\n\nfailures:\n\n---- case_fail stdout ----\n");
        raw.push_str("thread 'case_fail' panicked at alpha/src/lib.rs:88:9:\nassertion failed\n");
        raw.push_str("\nfailures:\n    case_fail\n\ntest result: FAILED. 89 passed; 1 failed\nCommand exited with code 101\n");

        let extracted = extract(&raw).expect("should condense verify rust test failure");
        assert!(
            extracted.starts_with("verify (targeted): `cargo test -p alpha`\n[diagnostics: "),
            "{extracted}"
        );
        assert!(extracted.contains("first: alpha/src/lib.rs:88:9"), "{extracted}");
    }

    #[test]
    fn unrecognized_output_returns_none() {
        let raw = (0..100)
            .map(|i| format!("plain log line {i}\n"))
            .collect::<String>();
        assert!(extract(&raw).is_none());
    }
}
