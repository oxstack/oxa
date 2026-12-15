//! The environment note (`oxa.envNote`, on by default): what the model cannot know
//! by itself, the date, time and time zone, and the session's runtime facts.
//!
//! Cache rule (W1/W3): nothing here goes into the frozen prefix. The note is appended to the
//! END of the user message a prompt adds, and stored in that entry's wire bytes, so every
//! later request and a resume replay it unchanged: history bytes never change, only new
//! bytes are appended. The first prompt carries a full [`ENV_OPEN`] block. Renew it when the
//! date or runtime facts change, or the active wire no longer carries the block. Between full
//! blocks, append a short time line ([`TIME_NOTE`]) only when the minute changes.
//!
//! Provenance: the prompt stores the note it appended as a [`Part::EnvNote`] of the same entry,
//! so the editor refill and the display drop exactly that suffix ([`strip_note`]) and nothing a
//! user typed (a literal `<env>` block, an older session, `envNote` off).
use crate::SessionState;
use oxa_proto::{EntryBody, Part, Role, WireMsg};
use oxa_session::LocalTime;

/// First line of a full environment note.
pub const ENV_OPEN: &str = "<env>";
pub const ENV_CLOSE: &str = "</env>";
/// The short time note: `{hm}`, `{zone}`.
pub const TIME_NOTE: &str = "[local time {hm} {zone}]";

/// The runtime facts of the full block that do not depend on the clock.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvFacts {
    /// `nb_NO` (from `LC_ALL` / `LC_MESSAGES` / `LANG`); empty = not set or `C`/`POSIX`.
    pub locale: String,
    /// `Linux 7.3.0-60-omarchy`; empty = unknown.
    pub kernel: String,
    pub model: String,
    pub n_ctx: u32,
    pub thinking: String,
    pub mode: String,
    pub bash_network: bool,
    /// The sandbox cannot enforce a refused bash network (no OS sandbox): the note must not
    /// claim "off" then.
    pub network_unenforced: bool,
    pub offline: bool,
    /// No OS sandbox on this platform: bash runs with the user's rights.
    pub no_os_sandbox: bool,
    /// Bash is available but its executor cannot provide OS isolation (including the
    /// interactive Linux fallback when bubblewrap is unavailable).
    pub bash_unsandboxed: bool,
    /// Compact Turn-0 workspace summary (`Workspace: ...`, `Layout: ...`), empty for empty dirs.
    pub workspace: Vec<String>,
}

/// The date line's `{weekday} {date}` (the key that says whether the wire already has today).
fn date_key(t: &LocalTime) -> String {
    format!("Date: {} {}", t.weekday, t.date)
}

/// The full block.
pub fn full_block(t: &LocalTime, f: &EnvFacts) -> String {
    let mut date = format!(
        "{}, local time {} {} ({})",
        date_key(t),
        t.hm,
        t.zone_label(),
        t.utc_offset()
    );
    if !f.locale.is_empty() {
        date.push_str(&format!(", locale {}", f.locale));
    }
    let mut lines = vec![ENV_OPEN.to_string(), date];
    if !f.kernel.is_empty() {
        lines.push(format!("Kernel: {}", f.kernel));
    }
    let mut model = format!("Model: {}", f.model);
    if f.n_ctx > 0 {
        model.push_str(&format!(", context {} tokens", f.n_ctx));
    }
    model.push_str(&format!(", thinking {}", f.thinking));
    lines.push(model);
    lines.push(format!(
        "Session: {} mode, bash network {}, offline {}",
        f.mode,
        if f.bash_network {
            "on"
        } else if f.network_unenforced {
            oxa_proto::NET_NOT_RESTRICTED_NOTICE
        } else {
            "off"
        },
        if f.offline { "yes" } else { "no" }
    ));
    // A network the platform cannot restrict is itself a missing OS sandbox: say it even when
    // bash networking is enabled, so the model is not told only "bash network on".
    if f.bash_unsandboxed {
        lines.push("Sandbox: none. Bash commands run with your user rights and no OS isolation.".to_string());
    } else if f.no_os_sandbox || f.network_unenforced {
        lines.push("Sandbox: none. There is no OS sandbox on this platform, so bash is disabled while the bash network is off.".to_string());
    }
    for line in &f.workspace {
        lines.push(line.clone());
    }
    lines.push(
        "Use this date for \"today\", \"latest\" and \"recent\" (also for web_search freshness).".to_string(),
    );
    lines.push(ENV_CLOSE.to_string());
    lines.join("\n")
}

/// The short note.
pub fn time_note(t: &LocalTime) -> String {
    TIME_NOTE
        .replace("{hm}", &t.hm)
        .replace("{zone}", &t.zone_label())
}

/// Split the full note around its clock time so the date, zone and runtime facts can be compared.
fn full_parts(note: &str) -> Option<(&str, &str, &str)> {
    let (date, clock_and_facts) = note
        .strip_prefix(ENV_OPEN)?
        .strip_prefix('\n')?
        .split_once(", local time ")?;
    let (clock, facts) = clock_and_facts.split_once(' ')?;
    Some((date, clock, facts))
}

/// Choose a note using generated notes from the active wire, newest first.
fn note_for<'a>(notes: impl Iterator<Item = &'a str>, t: &LocalTime, f: &EnvFacts) -> Option<String> {
    let full = full_block(t, f);
    let mut notes = notes.peekable();
    let latest_time = notes
        .peek()
        .filter(|note| note.starts_with("[local time "))
        .copied();
    let prior_full = notes.find_map(full_parts);
    if let (Some((date, clock, facts)), Some((old_date, old_clock, old_facts))) =
        (full_parts(&full), prior_full)
    {
        if date == old_date && facts == old_facts {
            let time = time_note(t);
            let unchanged = latest_time.map_or(clock == old_clock, |old| old == time);
            return (!unchanged).then_some(time);
        }
    }
    Some(full)
}

/// `text` + the note, separated by a blank line (the typed text stays a byte prefix, so a
/// draft prefilled before the minute changed still matches up to the note).
pub fn append_note(text: &str, note: &str) -> String {
    if text.is_empty() {
        note.to_string()
    } else {
        format!("{text}\n\n{note}")
    }
}

/// The note oxa recorded for a stored user message (its [`Part::EnvNote`]), if it appended one.
pub fn recorded_note(parts: &[Part]) -> Option<&str> {
    parts.iter().rev().find_map(|p| match p {
        Part::EnvNote(note) => Some(note.as_str()),
        _ => None,
    })
}

/// The typed text of a stored user message (editor refill, display): its wire `content`
/// without the note recorded in `parts` (exactly the [`append_note`] suffix). Without a
/// recorded note, or when the content does not end with it, `content` is returned unchanged.
pub fn strip_note<'a>(content: &'a str, parts: &[Part]) -> &'a str {
    let Some(note) = recorded_note(parts) else {
        return content;
    };
    if content == note {
        return "";
    }
    content
        .strip_suffix(note)
        .and_then(|typed| typed.strip_suffix("\n\n"))
        .unwrap_or(content)
}

/// `LC_ALL` > `LC_MESSAGES` > `LANG`, without the encoding (`nb_NO.UTF-8` -> `nb_NO`).
pub fn locale_from(get: impl Fn(&str) -> Option<String>) -> String {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(v) = get(key).filter(|v| !v.trim().is_empty()) {
            let base = v.split(['.', '@']).next().unwrap_or("").trim().to_string();
            return if base == "C" || base == "POSIX" {
                String::new()
            } else {
                base
            };
        }
    }
    String::new()
}

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|r| format!("Linux {}", r.trim()))
        .unwrap_or_default()
}

/// `OXA_ENV_NOTE=0` (also `false`, `no`, `off`) / `=1` (`true`, `yes`, `on`) overrides the
/// setting for this process (the PARITY harness turns the note off: it checks pi's bytes).
pub const ENV_SWITCH: &str = "OXA_ENV_NOTE";

/// Whether the note is on for this session: [`ENV_SWITCH`], else `oxa.envNote` (unset = on).
pub fn enabled(st: &SessionState) -> bool {
    let forced = std::env::var(ENV_SWITCH)
        .ok()
        .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => Some(false),
            "1" | "true" | "yes" | "on" => Some(true),
            _ => None,
        });
    forced.unwrap_or_else(|| st.settings.bool("oxa.envNote", true))
}

/// The facts of `st` now.
pub fn facts(st: &SessionState) -> EnvFacts {
    EnvFacts {
        locale: locale_from(|k| std::env::var(k).ok()),
        kernel: kernel(),
        model: oxa_proto::speed_family(&st.model, &st.info.models)
            .unwrap_or(&st.model)
            .to_owned(),
        n_ctx: st.info.n_ctx,
        thinking: st.thinking.as_str().to_string(),
        mode: st.mode.as_str().to_string(),
        bash_network: st.sandbox.network(),
        network_unenforced: !st.sandbox.network_enforced(),
        offline: oxa_proto::offline(),
        no_os_sandbox: !oxa_proto::OS_SANDBOX,
        bash_unsandboxed: st.sandbox.persistence_notice() == Some(oxa_sandbox::NO_OS_SANDBOX_NOTICE),
        workspace: crate::repo_profile::summarize(&st.cwd),
    }
}

thread_local! {
    static TEST_TIME: std::cell::RefCell<Option<LocalTime>> = const { std::cell::RefCell::new(None) };
}

/// Pin the environment-note clock on this thread for a test, restoring it even on panic.
/// Other threads and normal sessions keep using the real clock.
#[doc(hidden)]
pub fn with_time_for_tests<R>(time: LocalTime, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<LocalTime>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_TIME.with(|t| *t.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(TEST_TIME.with(|t| t.replace(Some(time))));
    run()
}

/// The note a new user message gets when there is fresh information for the model.
fn note_now(st: &SessionState) -> Option<String> {
    if !enabled(st) {
        return None;
    }
    let t = TEST_TIME.with(|t| t.borrow().clone()).or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        oxa_session::local_time(now)
    })?;
    let notes = st
        .transcript
        .wire()
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, msg)| {
            if msg.role != Role::User {
                return None;
            }
            let origin = st.transcript.origin(index)?;
            let EntryBody::Msg { parts, .. } = &st.tree.get(origin)?.body else {
                return None;
            };
            let note = recorded_note(parts)?;
            msg.content.as_deref()?.ends_with(note).then_some(note)
        });
    note_for(notes, &t, &facts(st))
}

/// The user message `msg` with the note appended when the note is on, and the note appended
/// (to store as [`Part::EnvNote`]); `(msg, None)` unchanged when it is off.
pub fn add_note(st: &SessionState, mut msg: WireMsg) -> (WireMsg, Option<String>) {
    match note_now(st) {
        Some(note) => {
            msg.content = Some(append_note(msg.content.as_deref().unwrap_or(""), &note));
            (msg, Some(note))
        }
        None => (msg, None),
    }
}

/// [`add_note`] without the provenance (the draft prefill: same bytes, never stored).
pub fn with_note(st: &SessionState, msg: WireMsg) -> WireMsg {
    add_note(st, msg).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_is_thread_local_and_restored_after_panic() {
        assert!(TEST_TIME.with(|v| v.borrow().is_none()));
        let outer = t("2026-01-02", "03:04");
        with_time_for_tests(outer.clone(), || {
            std::thread::spawn(|| assert!(TEST_TIME.with(|v| v.borrow().is_none())))
                .join()
                .unwrap();
            let result = std::panic::catch_unwind(|| {
                with_time_for_tests(t("2026-01-03", "03:05"), || {
                    assert_eq!(
                        TEST_TIME.with(|v| v.borrow().as_ref().unwrap().hm.clone()),
                        "03:05"
                    );
                    panic!("test clock unwinding");
                });
            });
            assert!(result.is_err());
            assert_eq!(TEST_TIME.with(|v| v.borrow().clone()), Some(outer));
        });
        assert!(TEST_TIME.with(|v| v.borrow().is_none()));
    }

    fn t(date: &str, hm: &str) -> LocalTime {
        LocalTime {
            date: date.into(),
            weekday: "Saturday",
            hm: hm.into(),
            zone: "CET".into(),
            offset_min: 60,
        }
    }

    fn f() -> EnvFacts {
        EnvFacts {
            locale: "nb_NO".into(),
            kernel: "Linux 7.3.0-60-omarchy".into(),
            model: "ornith-35b-a3b-local".into(),
            n_ctx: 131072,
            thinking: "medium".into(),
            mode: "workspace".into(),
            bash_network: false,
            network_unenforced: false,
            offline: false,
            no_os_sandbox: false,
            bash_unsandboxed: false,
            workspace: Vec::new(),
        }
    }

    #[test]
    fn the_full_block_reads_as_intended() {
        assert_eq!(
            full_block(&t("2026-11-14", "13:42"), &f()),
            "<env>\nDate: Saturday 2026-11-14, local time 13:42 CET (UTC+01:00), locale nb_NO\n\
             Kernel: Linux 7.3.0-60-omarchy\n\
             Model: ornith-35b-a3b-local, context 131072 tokens, thinking medium\n\
             Session: workspace mode, bash network off, offline no\n\
             Use this date for \"today\", \"latest\" and \"recent\" (also for web_search freshness).\n</env>"
        );
        assert_eq!(time_note(&t("2026-11-14", "09:05")), "[local time 09:05 CET]");
    }

    #[test]
    fn offline_off_linux_tells_the_model_network_is_not_restricted() {
        let mut facts = f();
        facts.offline = true;
        facts.network_unenforced = true;
        let block = full_block(&t("2026-11-14", "13:42"), &facts);
        assert!(
            block.contains("bash network is NOT restricted on this platform (no OS sandbox), offline yes"),
            "{block}"
        );
        assert!(!block.contains("bash network off"), "{block}");
        facts.bash_network = true;
        let block = full_block(&t("2026-11-14", "13:42"), &facts);
        assert!(block.contains("bash network on"), "{block}");
        // Networking on does not hide the missing OS sandbox.
        assert!(block.contains("Sandbox: none."), "{block}");
    }

    #[test]
    fn env_note_names_a_missing_sandbox_and_is_unchanged_with_one() {
        let with = full_block(&t("2026-11-14", "13:42"), &f());
        assert!(!with.contains("Sandbox:"));
        let none = full_block(
            &t("2026-11-14", "13:42"),
            &EnvFacts {
                no_os_sandbox: true,
                ..f()
            },
        );
        assert!(none.contains("Sandbox: none. There is no OS sandbox on this platform"));
        assert_eq!(none.replace(
            "Sandbox: none. There is no OS sandbox on this platform, so bash is disabled while the bash network is off.\n", ""), with);
    }

    #[test]
    fn interactive_unsandboxed_bash_is_not_described_as_disabled() {
        let block = full_block(
            &t("2026-11-14", "13:42"),
            &EnvFacts {
                bash_network: false,
                network_unenforced: true,
                bash_unsandboxed: true,
                ..f()
            },
        );
        assert!(block.contains("bash network is NOT restricted"), "{block}");
        assert!(
            block.contains("Bash commands run with your user rights and no OS isolation"),
            "{block}"
        );
        assert!(!block.contains("bash is disabled"), "{block}");
    }

    #[test]
    fn notes_refresh_on_new_minutes_days_and_runtime_facts() {
        let first = t("2026-11-14", "13:42");
        let next = t("2026-11-14", "13:50");
        let original = f();
        let n1 = note_for(std::iter::empty(), &first, &original).unwrap();
        assert!(n1.starts_with(ENV_OPEN));
        assert_eq!(note_for([n1.as_str()].into_iter(), &first, &original), None);
        let n2 = note_for([n1.as_str()].into_iter(), &next, &original).unwrap();
        assert_eq!(n2, "[local time 13:50 CET]");
        let notes = [n2.as_str(), n1.as_str()];
        assert_eq!(note_for(notes.into_iter(), &next, &original), None);
        let n3 = note_for(notes.into_iter(), &t("2026-11-15", "00:10"), &original).unwrap();
        assert!(n3.starts_with(ENV_OPEN) && n3.contains("2026-11-15"));
        let changed = EnvFacts {
            mode: "yolo".into(),
            ..original.clone()
        };
        let update = note_for(notes.into_iter(), &next, &changed).unwrap();
        assert!(update.starts_with(ENV_OPEN) && update.contains("Session: yolo mode"));
        // A wire without the block (after a compaction) gets it again.
        assert!(note_for([n2.as_str()].into_iter(), &next, &original)
            .unwrap()
            .starts_with(ENV_OPEN));
    }

    #[test]
    fn strip_removes_only_the_recorded_note() {
        let full = full_block(&t("2026-11-14", "13:42"), &f());
        let noted = |n: &str| vec![Part::EnvNote(n.to_string())];
        assert_eq!(
            strip_note(&append_note("hi\nthere", &full), &noted(&full)),
            "hi\nthere"
        );
        let short = "[local time 13:42 CET]";
        assert_eq!(strip_note(&append_note("hi", short), &noted(short)), "hi");
        assert_eq!(strip_note(&append_note("", short), &noted(short)), "");
        // A typed text that itself ends like a note keeps it: only the recorded suffix goes.
        let literal = "Explain this format:\n\n<env>\nexample\n</env>";
        assert_eq!(strip_note(&append_note(literal, short), &noted(short)), literal);
        // No recorded note (note off, an older session): the text as stored.
        assert_eq!(strip_note(literal, &[]), literal);
        assert_eq!(
            strip_note("hi\n\n[local time 13:42 CET]", &[]),
            "hi\n\n[local time 13:42 CET]"
        );
        // A recorded note that is not the suffix changes nothing.
        assert_eq!(strip_note("hi", &noted(short)), "hi");
    }

    #[test]
    fn locale_order_and_cleanup() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(locale_from(env(&[("LANG", "nb_NO.UTF-8")])), "nb_NO");
        assert_eq!(
            locale_from(env(&[("LANG", "en_US.UTF-8"), ("LC_ALL", "de_DE@euro")])),
            "de_DE"
        );
        assert_eq!(locale_from(env(&[("LANG", "C.UTF-8")])), "");
        assert_eq!(locale_from(env(&[])), "");
    }
}
