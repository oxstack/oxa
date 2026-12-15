//! C3: compaction orchestration (W5).
// adapted from pi packages/coding-agent/src/core/agent-session.ts (compact, auto-compaction)
//
// Byte rules (W1, W5). The summary request is the whole wire plus one user instruction, sent with
// `request` (never pushed). The rebase happens only through `append_entry` of the `Compaction`
// entry: the fold of that entry in `Transcript::apply` reproduces the new head, including exact
// replacement markers for elided results. The entry's `summary` is the full wrapped user message.
// A resumed session replays the same bytes.
use crate::agent_loop::persist;
use crate::exec::{request, RequestOpts};
use crate::SessionState;
use oxa_compact::prompt;
use oxa_compact::{
    active_skills, active_skills_block_within, decide, file_lists, first_kept_index,
    summary_request_with_target, When,
};
use oxa_proto::{
    codes, AgentEvent, AssistantTurn, CompactReason, CompactionResult, Entry, EntryBody, EventSink, Finish,
    HookPoint, HookReply, Level, OxaError, Role, TurnKind, Ui, Usage, Value, WireMsg,
};
use serde_json::json;
use sha2::{Digest, Sha256};

/// What compaction remembers between runs, in memory only (never persisted: a resumed session
/// starts with none). `Default` = nothing remembered.
///
/// * The pending idle summary (V020-OPTIMIZE #7, `oxa.compaction.idleSummary`): a summary made
///   ahead in idle time and not applied yet; see [`maybe_compact`].
/// * The last idle-summary attempt (its `MemoKey` and wire length): one attempt per wire.
/// * The cancelled summaries of the current compaction need (OXA-LOCAL-FIRST R4): the second
///   cancel in a row builds the mechanical summary.
#[derive(Debug, Default, Clone)]
pub struct CompactMemo {
    pending: Option<Pending>,
    idle_tried: Option<(MemoKey, usize)>,
    cancels: Option<(MemoKey, u32)>,
    /// Deterministic edit/check verification lines from `DoneState`, preserved across compactions.
    pub(crate) verified_state: Vec<String>,
}

/// What a remembered summary depends on besides the wire messages: the session, the prefix
/// epoch, the model and the rebases of the transcript. Any rebase (compaction, leaf move,
/// context edit, extension rewrite, epoch), a model switch, a fork or a session switch changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MemoKey {
    session: String,
    prefix: [u8; 32],
    model: String,
    epochs: u32,
    rebases: usize,
    last_rebase: Option<[u8; 32]>,
}

/// A summary computed ahead in idle time.
#[derive(Debug, Clone)]
struct Pending {
    key: MemoKey,
    /// Wire messages the summary request covered (`wire[..covered]`) and their digest.
    covered: usize,
    digest: [u8; 32],
    /// The cut it was made for (index into the wire), as [`cut_point`] computed it then.
    cut: usize,
    /// The summary text (without file lists).
    text: String,
    usage: Usage,
}

fn memo_key(st: &SessionState) -> MemoKey {
    let rebases = st.transcript.rebases();
    MemoKey {
        session: st.sref.id.clone(),
        prefix: st.prefix.sha256,
        model: st.model.clone(),
        epochs: st.stats.epochs,
        rebases: rebases.len(),
        last_rebase: rebases.last().map(|r| r.chain),
    }
}

/// Digest of the first `n` wire messages with their entry origins.
fn wire_digest(st: &SessionState, n: usize) -> [u8; 32] {
    let mut h = Sha256::new();
    for (i, m) in st.transcript.wire()[..n].iter().enumerate() {
        h.update(m.to_json());
        h.update([0u8]);
        h.update(st.transcript.origin(i).unwrap_or("").as_bytes());
        h.update([0u8]);
    }
    h.finalize().into()
}

/// The pending summary still describes this wire: same key, the covered messages unchanged.
fn pending_valid(st: &SessionState, p: &Pending) -> bool {
    p.key == memo_key(st) && st.transcript.wire().len() >= p.covered && wire_digest(st, p.covered) == p.digest
}

/// What one compaction attempt did.
enum Outcome {
    Compacted,
    /// Nothing to summarise, cancelled by a hook, or aborted by the user. The wire is unchanged.
    Skipped,
    /// The summary failed. The wire is unchanged.
    Failed(OxaError),
}

/// A compaction applied to the transcript whose end events are still to be emitted.
struct Applied {
    /// The summary text with file lists (unwrapped).
    summary: String,
    first_kept: String,
    tokens_before: u32,
    details: Value,
    from_hook: bool,
    usage: Option<Usage>,
    head: Vec<WireMsg>,
    /// R4: why the model summary could not be made when the mechanical summary replaced it;
    /// `None` otherwise.
    summary_error: Option<String>,
}

/// Decide with `oxa_compact::decide(transcript.context(), run_ended, &st.compact)` and, unless
/// `No` (or auto-compaction is off and the answer is `AfterReply`), run [`compact_now`] with
/// reason `Threshold` (`AfterReply`) or `Overflow` (`MidRun`). Returns whether it compacted.
///
/// A failed summary (after a reply or mid-run) is replaced by the mechanical record (R4, see
/// [`compact_now`]), so the wire is compacted and the session continues.
///
/// Idle summary (V020-OPTIMIZE #7, `oxa.compaction.idleSummary`): at the end of a run whose
/// context is above 80% of `soft` and not above it, the summary request a threshold compaction
/// would send is sent ahead (background, cancelled by user input) and its text is kept as the
/// pending summary, without a rebase. A later compaction without custom instructions and
/// without a model-switch fit applies it with no model request when it is still valid (same
/// session, prefix epoch, model and rebases, the covered wire messages unchanged) and its kept tail (everything from its
/// cut on, including what was appended since) is at most `2 * keep_tokens + soft / 5` tokens;
/// otherwise it is dropped and the compaction runs as usual. One attempt per wire length; a
/// cancelled or failed idle summary is silent.
pub fn maybe_compact(
    st: &mut SessionState,
    run_ended: bool,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<bool, OxaError> {
    // The runtime switch decides threshold compaction (it overrides `compaction.enabled`); the
    // hard-overflow path does not depend on it.
    let policy = oxa_compact::CompactPolicy {
        enabled: st.auto_compaction,
        ..st.compact
    };
    let reason = match decide(st.transcript.context(), run_ended, &policy) {
        When::No => {
            if run_ended {
                idle_summary(st, sink, ui);
            }
            return Ok(false);
        }
        When::AfterReply if !st.auto_compaction => return Ok(false),
        When::AfterReply => CompactReason::Threshold,
        When::MidRun => CompactReason::Overflow,
    };
    match run_compaction(st, &Spec::of(None, reason), sink, ui) {
        Outcome::Compacted => Ok(true),
        Outcome::Skipped => Ok(false),
        Outcome::Failed(e) if reason == CompactReason::Overflow => Err(e),
        Outcome::Failed(_) => Ok(false),
    }
}

/// Compact now. Sequence: emit `CompactionStart` -> hook `SessionBeforeCompact` (`Cancel` =
/// stop with `aborted`; `Summary` = use it, `from_hook`) -> otherwise one request: the whole
/// wire + `oxa_compact::summary_request`'s instruction as `RequestOpts::extra`, thinking off,
/// `background` only for `Threshold` (F12; `/compact` and overflow recovery are foreground),
/// `TurnKind::Compaction`, `max_tokens = compact.summary_max`, retried per pi's
/// summarization retry events -> `oxa_compact::head_after` -> append the `Compaction` entry
/// (details: file lists) -> `Transcript::rebase(head, compaction)` -> hook `SessionCompact`
/// -> emit `CompactionEnd` -> [`idle_prefill`]. Failure: `CompactionEnd { error_message }`,
/// hook `SessionCompactFailed`, wire unchanged.
///
/// Note: the rebase is the fold of the appended `Compaction` entry (`append_entry` applies it),
/// which logs exactly one `RebaseLog`; calling `Transcript::rebase` as well would log it twice.
/// The summary request is sent without the C2 retry wrapper (`chat_with_retry` may itself call
/// `compact_now` on overflow, so wrapping it would allow unbounded recursion); it has pi's
/// summarization retry instead (`retry::summary_with_retry`, no overflow handling).
///
/// Returns `Err` only when a compaction step other than the summary fails; a failed summary is
/// not a failure (R4), and cancellation and "nothing to summarise" are `Ok`.
///
/// R4: when the summary request fails, its reply is cut or empty, or it
/// is cancelled by the user's input a second time in a row for the same compaction need, the
/// summary is built without the model (`oxa_compact::mechanical_summary`: the user messages,
/// the file lists, the count of tool results left out) and the compaction completes as usual,
/// with `details.mechanical: true` and one warning notice. The hook is `SessionCompact` (the
/// wire was compacted) with `mechanical: true` and `summaryError` (the failure's text) in its
/// payload; `SessionCompactFailed` does not fire.
pub fn compact_now(
    st: &mut SessionState,
    instructions: Option<&str>,
    reason: CompactReason,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<(), OxaError> {
    match run_compaction(st, &Spec::of(instructions, reason), sink, ui) {
        Outcome::Failed(e) => Err(e),
        Outcome::Compacted | Outcome::Skipped => Ok(()),
    }
}

/// L5 (`oxa.compaction.turnStart`): compact before a prompt is sent when the context is above
/// the soft limit. Called by a prompt (and a queued run) after its hook sets accepted it and
/// before its messages are appended, so the prompt lands after the compacted head. Foreground
/// (the user waits): no background priority, no idle prefill (the prompt's own request follows
/// over the same head). A valid pending idle summary is applied with no request (see
/// [`usable_pending`]). Nothing is started when auto-compaction is off or the setting is off.
/// A failed summary is replaced by the mechanical record (R4), so it still compacts; a
/// non-summary error is reported as `CompactionEnd { error_message }` and the prompt continues
/// uncompacted. Returns whether it compacted.
pub(crate) fn compact_at_turn_start(
    st: &mut SessionState,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> bool {
    if !st.auto_compaction || !st.settings.turn_start_compaction() {
        return false;
    }
    if context_estimate(st) <= st.compact.soft {
        return false;
    }
    let spec = Spec {
        instructions: None,
        reason: CompactReason::Threshold,
        background: false,
        prefill_after: false,
        fit: None,
        keep_last_batch: false,
    };
    matches!(run_compaction(st, &spec, sink, ui), Outcome::Compacted)
}

/// What [`compact_mid_run`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MidRun {
    /// Not attempted (setting or auto-compaction off, context at or below the soft limit, or
    /// nothing older than the last tool batch to cut): nothing emitted, no request sent.
    NotRun,
    /// The wire was compacted.
    Compacted,
    /// Attempted but the wire is unchanged: a hook cancelled, the user aborted, or a
    /// non-summary step failed (reported by `CompactionEnd { error_message }`). A failed
    /// summary becomes the mechanical record, so it is not `Unchanged`.
    Unchanged,
}

/// L5 mid-run (`oxa.compaction.midRun`): between two tool steps of a run (after the tool batch
/// and the delivered steering, before the next model request; never mid-stream), compact when
/// the context has passed the soft limit. Foreground (only an abort cancels it), reason
/// `Threshold`, no idle prefill after it (the run's next request follows over the new head), no
/// idle summary started; a valid pending idle summary is applied with no request.
///
/// The unanswered batch (the last assistant message with tool calls, its tool results and any
/// steering message after them) is always in the kept tail, verbatim: the cut is never after
/// the batch's assistant message and its tool results are never elided
/// ([`Spec::keep_last_batch`]). Every other message of the kept tail is treated as usual.
///
/// No thrash: the compaction runs only when the messages it would summarise (before the cut,
/// after a previous summary head) hold at least one assistant message, i.e. an earlier model
/// step older than the last batch. A run's first batch (only the prompt before it) and a wire
/// that is a summary head, maybe a steering or user message, then the last batch, are never
/// folded: the summary would replace little or nothing. Right after
/// a compaction the transcript has no usage (`context()` = 0, so [`context_estimate`] is 0)
/// until the next reply reports it, so the same wire is never compacted twice in a row; the
/// next check comes after a reply and a new batch, which makes the previous batch cuttable.
///
/// The hard-limit path ([`maybe_compact`]) runs after this one as the backstop, unchanged.
pub(crate) fn compact_mid_run(st: &mut SessionState, sink: &mut dyn EventSink, ui: &mut dyn Ui) -> MidRun {
    if !st.auto_compaction || !st.settings.mid_run_compaction() {
        return MidRun::NotRun;
    }
    // Without usage (a rebase since the last reply) the estimate is 0: no compaction until a
    // reply reports the real context.
    if context_estimate(st) <= st.compact.soft {
        return MidRun::NotRun;
    }
    // No thrash: fold only when an earlier model step (an assistant message other than the
    // last batch's) lies before the cut, beyond a previous summary head.
    let Some(cut) = cut_point(st, When::AfterReply, None, true) else {
        return MidRun::NotRun;
    };
    let lower = usize::from(summary_head(st));
    if !st.transcript.wire()[lower..cut]
        .iter()
        .any(|m| m.role == Role::Assistant)
    {
        return MidRun::NotRun;
    }
    let spec = Spec {
        instructions: None,
        reason: CompactReason::Threshold,
        background: false,
        prefill_after: false,
        fit: None,
        keep_last_batch: true,
    };
    match run_compaction(st, &spec, sink, ui) {
        Outcome::Compacted => MidRun::Compacted,
        Outcome::Skipped | Outcome::Failed(_) => MidRun::Unchanged,
    }
}

/// L5 mid-run: index of the first message of the last tool batch (the last assistant message
/// that carries tool calls), or `None` when the wire has none.
fn last_batch_start(wire: &[WireMsg]) -> Option<usize> {
    wire.iter()
        .rposition(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
}

/// L5: the context size to decide a turn-start compaction with: [`Transcript::context`] (the
/// last reply's prompt + completion) plus the messages appended after that reply (an aborted
/// turn's tool result, a user message), estimated as their serialised bytes / 3 rounded up.
/// The first unreported reply starts an estimate over the whole wire. A fresh or just-rebased
/// transcript without a reply has no baseline yet.
pub(crate) fn context_estimate(st: &SessionState) -> u32 {
    estimate_of(&st.transcript)
}

/// [`context_estimate`] over a transcript alone.
fn estimate_of(t: &oxa_session::Transcript) -> u32 {
    let base = t.context();
    let Some(from) = t.usage_wire_len() else {
        return base;
    };
    let wire = t.wire();
    // B2a: image parts are not text; the estimate counts the text form only.
    let bytes: usize = wire[from.min(wire.len())..]
        .iter()
        .map(|m| m.text_json_len())
        .sum();
    let appended = u32::try_from(bytes.div_ceil(3)).unwrap_or(u32::MAX);
    base.saturating_add(appended)
}

#[cfg(test)]
mod estimate_tests {
    use super::estimate_of;
    use oxa_proto::{rebase_why, Role, Usage, WireMsg};
    use oxa_session::Transcript;

    fn usage(prompt: u32, completion: u32) -> Usage {
        Usage {
            prompt,
            completion,
            cached: 0,
            cached_missing: false,
            cache_write: None,
            unreported: false,
        }
    }

    fn tool_result(text: &str) -> WireMsg {
        WireMsg {
            images: Vec::new(),
            role: Role::Tool,
            content: Some(text.to_string()),
            reasoning: None,
            tool_calls: Vec::new(),
            provider_history: None,
            tool_call_id: Some("c1".to_string()),
        }
    }

    #[test]
    fn usage_only_is_the_reported_context() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.set_usage(&usage(100, 20));
        assert_eq!(estimate_of(&t), 120);
    }

    #[test]
    fn appended_tool_result_is_estimated_at_a_third_of_its_bytes() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.set_usage(&usage(100, 20));
        t.push(tool_result(&"x".repeat(3000)));
        let bytes = t.wire().last().expect("tool result").to_json().len();
        assert_eq!(estimate_of(&t), 120 + u32::try_from(bytes.div_ceil(3)).unwrap());
        assert!(estimate_of(&t) > 120 + 1000);
    }

    #[test]
    fn a_reopened_first_unreported_reply_estimates_the_whole_wire_until_a_measurement() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.push(WireMsg::assistant("an unreported reply"));
        let entry = oxa_proto::Entry {
            id: "synthetic-use".into(),
            parent: None,
            ts_ms: 1,
            body: oxa_proto::EntryBody::Usage {
                kind: oxa_proto::TurnKind::Chat.as_str().to_string(),
                usage: Usage::unreported(),
            },
        };
        let mut bytes = Vec::new();
        oxa_session::encode_entry(&entry, &mut bytes);
        let restored = oxa_session::decode_entry(&bytes).unwrap();
        t.apply(&restored);
        let estimate = estimate_of(&t);
        assert!(estimate > 0);
        t.push(WireMsg::assistant("another unreported reply"));
        t.apply(&restored);
        assert!(estimate_of(&t) > estimate);
        t.set_usage(&usage(0, 0));
        assert_eq!(estimate_of(&t), 0);
        assert_eq!(t.usage_wire_len(), Some(t.wire().len()));
    }

    #[test]
    fn without_usage_there_is_no_estimate() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.push(tool_result(&"x".repeat(3000)));
        assert_eq!(estimate_of(&t), 0);
    }

    #[test]
    fn private_provider_history_does_not_inflate_the_token_estimate() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.set_usage(&usage(100, 20));
        let mut message = WireMsg::assistant("visible reply");
        let visible_bytes = message.to_json().len();
        message.provider_history = Some(
            oxa_proto::ProviderHistory::new(
                [1; 32],
                [2; 32],
                vec![serde_json::json!({"type":"reasoning","encrypted_content":"x".repeat(30000)})],
            )
            .unwrap(),
        );
        let entry = oxa_proto::Entry {
            id: "synthetic".into(),
            parent: None,
            ts_ms: 1,
            body: oxa_proto::EntryBody::Msg {
                wire: message,
                parts: vec![],
                tool: None,
            },
        };
        let mut bytes = Vec::new();
        oxa_session::encode_entry(&entry, &mut bytes);
        let oxa_proto::EntryBody::Msg { wire: message, .. } = oxa_session::decode_entry(&bytes).unwrap().body
        else {
            panic!("message")
        };
        assert!(message.provider_history.is_some());
        t.push(message);
        assert_eq!(
            estimate_of(&t),
            120 + u32::try_from(visible_bytes.div_ceil(3)).unwrap()
        );
    }

    #[test]
    fn a_rebase_drops_the_estimate_until_the_next_reply() {
        let mut t = Transcript::default();
        t.push(WireMsg::user("hi"));
        t.set_usage(&usage(100, 20));
        t.rebase(vec![WireMsg::user("summary")], rebase_why::COMPACTION);
        assert_eq!(estimate_of(&t), 0);
        t.push(tool_result(&"x".repeat(3000)));
        assert_eq!(estimate_of(&t), 0);
        t.set_usage(&usage(50, 10));
        t.push(tool_result(&"x".repeat(300)));
        let bytes = t.wire().last().expect("tool result").to_json().len();
        assert_eq!(estimate_of(&t), 60 + u32::try_from(bytes.div_ceil(3)).unwrap());
    }
}

/// How one compaction runs.
///
/// F12: only the threshold (after-reply) summary is a background request (`X-Oxe-Priority:
/// background`, cancelled by user input through `Gate::bg_cancel`). `/compact`, overflow
/// recovery, the pre-switch compaction of S3 and a branch summary are foreground: the user
/// waits on them, and only an abort cancels them.
pub(crate) struct Spec<'a> {
    pub instructions: Option<&'a str>,
    pub reason: CompactReason,
    pub background: bool,
    /// Idle prefill after a successful compaction (not for overflow recovery, where the
    /// retried request follows at once, nor before a model switch).
    pub prefill_after: bool,
    /// S3 / O-145: size the kept tail and the summary for another model's policy.
    pub fit: Option<Fit>,
    /// L5 mid-run: the last tool batch (see [`compact_mid_run`]) is inside the kept tail
    /// whatever its size and its tool results are never elided. `false` everywhere else.
    pub keep_last_batch: bool,
}

impl Spec<'_> {
    fn of(instructions: Option<&str>, reason: CompactReason) -> Spec<'_> {
        Spec {
            instructions,
            reason,
            background: reason == CompactReason::Threshold,
            prefill_after: reason != CompactReason::Overflow,
            fit: None,
            keep_last_batch: false,
        }
    }
}

/// The budget of a compaction that must fit a smaller target model (O-145): the summary is
/// at most `summary_max` tokens and the kept tail at most `tail_max` tokens, chosen so that
/// prefix + summary + tail stay within the target's soft limit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fit {
    pub summary_max: u32,
    pub keep_tokens: u32,
    pub tail_max: u32,
}

/// O-145: compact now with the SOURCE model (the session's current one), sized by `fit` for
/// the switch target, in the foreground and without idle prefill. `Ok(())` only when the wire
/// was rebased; a skipped (nothing to summarise), cancelled or failed compaction is an error
/// and leaves the wire unchanged.
pub(crate) fn compact_for_switch(
    st: &mut SessionState,
    fit: Fit,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<(), OxaError> {
    let spec = Spec {
        instructions: None,
        reason: CompactReason::Manual,
        background: false,
        prefill_after: false,
        fit: Some(fit),
        keep_last_batch: false,
    };
    match run_compaction(st, &spec, sink, ui) {
        Outcome::Compacted => Ok(()),
        Outcome::Skipped => Err(OxaError::new(
            codes::ABORTED,
            "the compaction before the model switch was skipped or cancelled",
        )),
        Outcome::Failed(e) => Err(e),
    }
}

/// How a token count was obtained (OXA-EXACT-COUNTS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Counted {
    /// `Engine::count_prompt`: the engine's own render, what a request would report.
    Exact,
    /// No exact count from the engine: [`prefix_tokens`] + [`messages_tokens`] (message content
    /// only, no template framing). This can over-count on cloud models, whose tokenizer differs
    /// from the local one used for the estimate.
    Estimate,
}

/// The prompt tokens of a request over the session's prefix and `wire`: exact when the engine
/// can count it (`Engine::count_prompt`, one extra request: callers are off the hot path of a
/// normal turn), else the estimate. The second value says which one it is.
pub(crate) fn prompt_tokens(st: &SessionState, wire: &[WireMsg]) -> (u32, Counted) {
    let hints = oxa_proto::Hints {
        session: &st.sref.id,
        idem_key: "",
        kind: TurnKind::Chat,
        background: false,
        snapshot_keep: false,
    };
    let req = oxa_proto::ChatRequest {
        output_schema: None,
        prefix: &st.prefix,
        messages: wire,
        model: &st.model,
        max_tokens: st.info.max_output,
        thinking: st.thinking.enabled(),
        thinking_budget: None,
        thinking_level: Some(st.thinking),
        preserve_thinking: st.info.caps.preserve_thinking != Some(false),
        sampling: None,
        extended_cache_ttl: false,
        hints,
    };
    match st.engine.count_prompt(&req) {
        Ok(Some(n)) => (u32::try_from(n).unwrap_or(u32::MAX), Counted::Exact),
        _ => (
            prefix_tokens(st).saturating_add(messages_tokens(st, wire)),
            Counted::Estimate,
        ),
    }
}

/// Tokens of the frozen prefix (system text + tool list), through the engine's tokenizer.
pub(crate) fn prefix_tokens(st: &SessionState) -> u32 {
    let count = counter(st);
    count(&format!("{}{}", st.prefix.system_text(), st.prefix.tools_json))
}

/// Tokens of `msgs` (content, reasoning, tool calls), counted in one call.
pub(crate) fn messages_tokens(st: &SessionState, msgs: &[WireMsg]) -> u32 {
    if msgs.is_empty() {
        return 0;
    }
    let count = counter(st);
    let text: Vec<String> = msgs.iter().map(message_text).collect();
    count(&text.join("\n"))
}

/// The text whose tokens are counted for one message (as `oxa_compact` counts it).
fn message_text(m: &WireMsg) -> String {
    let mut s = m.content.clone().unwrap_or_default();
    if let Some(r) = &m.reasoning {
        s.push('\n');
        s.push_str(r);
    }
    for call in &m.tool_calls {
        s.push('\n');
        s.push_str(&call.name);
        s.push('\n');
        s.push_str(&call.args_raw);
    }
    s
}

/// S4 (CMP-015 / SET-026): an entry of `compaction.modelOverrides` for the session model that
/// would send the summary to ANOTHER model (`"<id>": "<other>"` or `{"model": "<other>"}`)
/// is ignored: one warning notice per session and epoch, and the summary runs on the session
/// model (one slot: a swap would unload the model and cold-prefill the whole wire).
fn warn_model_override(st: &SessionState, sink: &mut dyn EventSink) {
    let Some(other) = crate::session::override_summary_model(&st.settings, &st.model) else {
        return;
    };
    let key = (st.sref.id.clone(), st.prefix.sha256);
    let mut warned = st
        .shared
        .gate
        .override_warned
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if warned.as_ref() == Some(&key) {
        return;
    }
    *warned = Some(key);
    sink.emit(&AgentEvent::Notice {
        level: Level::Warning,
        text: format!(
            "compaction.modelOverrides: summaries on {other} are not supported (one model is loaded at a time); the summary runs on {}",
            st.model
        ),
    });
}

/// Prefill the current wire in idle time: one request with `max_tokens: 0` (H6),
/// `X-Oxe-Priority: background` (H3), `X-Oxe-Snapshot: keep` (H4), `TurnKind::Prefill`.
/// Skipped (silently, no request) when the engine does not advertise zero-token prefill
/// (`EngineInfo::prefill_only`, from `/props` `oxe_hints`), when hook `CacheWarmingDecision`
/// cancels or when `cacheWarming` is off. Errors are reported as a `Notice` and otherwise
/// ignored: without the hints oxa is correct and only slower. Never pushes anything to the wire.
pub fn idle_prefill(st: &mut SessionState, sink: &mut dyn EventSink, ui: &mut dyn Ui) {
    if !st.info.prefill_only || st.settings.string("cacheWarming").as_deref() == Some("off") {
        return;
    }
    let payload = json!({ "wireMessages": st.transcript.wire().len() });
    if matches!(
        fire_chain(st, HookPoint::CacheWarmingDecision, &payload, sink, ui),
        HookReply::Cancel(_)
    ) {
        return;
    }
    // ENG-002: user input that is already queued wins; input that arrives later cancels it.
    if !st.shared.begin_background() {
        return;
    }
    let opts = RequestOpts {
        kind: TurnKind::Prefill,
        max_tokens: Some(0),
        thinking: None,
        background: true,
        // F11: the hint only when the engine keeps checkpoints.
        snapshot_keep: st.info.caps.snapshot_keep > 0,
        extra: Vec::new(),
        events: false,
        idem_key: String::new(),
    };
    let (expected, first) = (crate::agent_loop::expected_cached(st), st.stats.requests == 0);
    match request(st, &opts, sink, ui) {
        Ok(turn) => {
            crate::agent_loop::note_cache(st, expected, &turn.usage, first, sink);
            // A prefill sets the expected cache of the next chat request (the fold), so its usage
            // is recorded like any other request over this wire.
            let usage = EntryBody::Usage {
                kind: TurnKind::Prefill.as_str().to_string(),
                usage: turn.usage,
            };
            if let Err(e) = persist(st, usage, sink) {
                sink.emit(&AgentEvent::Notice {
                    level: Level::Warning,
                    text: format!("cache warming not recorded: {}", e.message),
                });
            }
        }
        // Cancelled by the user's own input (ENG-002): silently skipped.
        Err(e) if e.code == codes::ABORTED => {}
        Err(e) => sink.emit(&AgentEvent::Notice {
            level: Level::Warning,
            text: format!("cache warming skipped: {}", e.message),
        }),
    }
}

/// V020-OPTIMIZE #13: prefill the user's draft while it is being composed. One zero-token
/// request (H6) over `wire + [draft]` (`RequestOpts::extra`: nothing is pushed or stored),
/// `X-Oxe-Priority: background` (H3), never `X-Oxe-Snapshot: keep` (H4: the draft is
/// speculative), `TurnKind::Prefill`, so that the prompt sent on Enter finds the draft in the
/// engine's cache.
/// The caller ([`crate::Session::prefill_draft`]) has claimed the session and built `draft` with
/// the prompt's own functions.
///
/// Like the boot preload, nothing is recorded: no usage entry, no cache expectation (a lost or
/// partial prefill is never a cache miss: the next chat request only reports more `cached`
/// than expected, which is silent), and the checkpoint the engine reports (past the wire) is not
/// kept as the session's last one. Hook `CacheWarmingDecision` may cancel it. User input
/// cancels it (ENG-002, `bg_cancel`); `stale` is asked once more after the background cancel is
/// armed, so an edit made before that moment is never missed. Returns whether it completed.
pub(crate) fn draft_prefill(
    st: &mut SessionState,
    draft: WireMsg,
    stale: &dyn Fn() -> bool,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> bool {
    let payload = json!({ "wireMessages": st.transcript.wire().len() });
    if matches!(
        fire_chain(st, HookPoint::CacheWarmingDecision, &payload, sink, ui),
        HookReply::Cancel(_)
    ) {
        return false;
    }
    if !st.shared.begin_background() || stale() {
        return false;
    }
    let opts = RequestOpts {
        kind: TurnKind::Prefill,
        max_tokens: Some(0),
        thinking: None,
        background: true,
        // A draft is speculative (it may be edited after the pause): its checkpoint must not
        // evict a kept one of the real conversation on an engine with few slots. No H4.
        snapshot_keep: false,
        extra: vec![draft],
        events: false,
        idem_key: String::new(),
    };
    let snap = st.stats.last_snap_pos;
    let result = request(st, &opts, sink, ui);
    st.stats.last_snap_pos = snap;
    match result {
        Ok(_) => true,
        Err(e) if e.code == codes::ABORTED => false,
        Err(e) => {
            sink.emit(&AgentEvent::Notice {
                level: Level::Warning,
                text: format!("draft prefill skipped: {}", e.message),
            });
            false
        }
    }
}

/// O-152: the setting that turns the boot preload off (`oxa.bootPreload: false`).
pub const SETTING_BOOT_PRELOAD: &str = "oxa.bootPreload";

/// Whether [`boot_preload`] would send a request: a new wire or resumed local snapshot, a prefill-only engine and the
/// preload not switched off. A caller checks this before it claims the session, so a preload
/// that has nothing to do never shows the session as busy.
pub(crate) fn boot_preload_applies(st: &SessionState) -> bool {
    (st.transcript.wire().is_empty()
        || (st.stats.requests == 0 && !st.info.caps.remote && st.info.caps.snapshot_keep > 0))
        && st.info.prefill_only
        && st.settings.string("cacheWarming").as_deref() != Some("off")
        && st.settings.bool(SETTING_BOOT_PRELOAD, true)
}

/// O-152: the boot preload. While a new session waits for its first prompt, prefill its frozen
/// prefix (tools, preamble, identity, skills index, then the project's context and `cwd`) with
/// one zero-token request (H6), `X-Oxe-Priority: background` (H3), `X-Oxe-Snapshot: keep` when
/// advertised (H4), `TurnKind::Prefill`, so that
/// turn 1 finds the prefix in the engine's cache. Generic: no client-specific bytes, the same
/// request an idle prefill sends over an empty wire.
///
/// Sent for an empty wire or a resumed local session with snapshots, when the engine advertises H6 (`EngineInfo::prefill_only`),
/// `cacheWarming` is not `off` and `oxa.bootPreload` is not `false`. User input cancels it
/// (ENG-002). Nothing is recorded: the first chat request still expects a cold start, so a
/// lost preload is never reported as a cache miss. Errors are one warning notice. Returns
/// whether a request completed.
pub fn boot_preload(st: &mut SessionState, sink: &mut dyn EventSink, ui: &mut dyn Ui) -> bool {
    if !boot_preload_applies(st) {
        return false;
    }
    if !st.shared.begin_background() {
        return false;
    }
    let opts = RequestOpts {
        kind: TurnKind::Prefill,
        max_tokens: Some(0),
        thinking: None,
        background: true,
        // H4 / ENG-006: like the idle prefill, the hint whenever the engine keeps checkpoints.
        snapshot_keep: st.info.caps.snapshot_keep > 0,
        extra: Vec::new(),
        events: false,
        idem_key: String::new(),
    };
    let (expected, first) = (crate::agent_loop::expected_cached(st), st.stats.requests == 0);
    match request(st, &opts, sink, ui) {
        Ok(turn) => {
            crate::agent_loop::note_cache(st, expected, &turn.usage, first, sink);
            // The first prompt then expects the preloaded prefix (in memory: the session file
            // holds no entry for a request over an empty wire).
            st.transcript.set_usage(&turn.usage);
            true
        }
        Err(e) if e.code == codes::ABORTED => false,
        Err(e) => {
            sink.emit(&AgentEvent::Notice {
                level: Level::Warning,
                text: format!("prefix preload skipped: {}", e.message),
            });
            false
        }
    }
}

/// E11: park the session's head before a child session takes the engine's one slot
/// (`HostAction::ParkSession`): one zero-token request over the current wire (H6) with
/// `X-Oxe-Snapshot: keep` (H4) in the foreground (the user waits on the tool call). The wire
/// may end with the assistant's tool-call message. Its usage is recorded like a prefill, so
/// the session's next request expects `cached` = this request's `prompt_tokens`. No request
/// when the engine does not advertise H6. -> `{parked, promptTokens, snapPos}`.
pub(crate) fn park(
    st: &mut SessionState,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<Value, OxaError> {
    if !st.info.prefill_only {
        return Ok(json!({ "parked": false }));
    }
    let opts = RequestOpts {
        kind: TurnKind::Prefill,
        max_tokens: Some(0),
        thinking: None,
        background: false,
        snapshot_keep: st.info.caps.snapshot_keep > 0,
        extra: Vec::new(),
        events: false,
        idem_key: String::new(),
    };
    let (expected, first) = (crate::agent_loop::expected_cached(st), st.stats.requests == 0);
    let turn = request(st, &opts, sink, ui)?;
    crate::agent_loop::note_cache(st, expected, &turn.usage, first, sink);
    persist(
        st,
        EntryBody::Usage {
            kind: TurnKind::Prefill.as_str().to_string(),
            usage: turn.usage,
        },
        sink,
    )?;
    Ok(json!({
        "parked": true,
        "promptTokens": turn.usage.prompt,
        "snapPos": turn.timings.and_then(|t| t.snap_pos),
    }))
}

/// The whole compaction with its start and end events. Idle prefill follows a successful one.
fn run_compaction(st: &mut SessionState, spec: &Spec, sink: &mut dyn EventSink, ui: &mut dyn Ui) -> Outcome {
    let reason = spec.reason;
    // Overflow recovery keeps the current prompt; every other reason is a plain cut (W5).
    let when = match reason {
        CompactReason::Overflow => When::MidRun,
        CompactReason::Manual | CompactReason::Threshold => When::AfterReply,
    };
    let mut pending = if spec.instructions.is_none() && spec.fit.is_none() {
        usable_pending(st, when)
    } else {
        None
    };
    if spec.keep_last_batch {
        // A pending cut is made before this run's batches; checked anyway (never cut into it).
        let start = last_batch_start(st.transcript.wire());
        pending = pending.filter(|p| start.is_some_and(|b| p.cut <= b));
    }
    let cut = match &pending {
        Some(p) => p.cut,
        None => match cut_point(st, when, spec.fit.as_ref(), spec.keep_last_batch) {
            Some(cut) => cut,
            None => return Outcome::Skipped,
        },
    };
    warn_model_override(st, sink);
    sink.emit(&AgentEvent::CompactionStart { reason });
    let inner = compact_inner(st, spec, when, cut, pending.as_ref(), sink, ui);
    if matches!(inner, Ok(None)) {
        // Nothing changed (a hook or the user cancelled): the pending summary stays valid.
        st.compact_memo.pending = pending;
    }
    match inner {
        Ok(Some(a)) => {
            let verified_state = std::mem::take(&mut st.compact_memo.verified_state);
            st.compact_memo = CompactMemo {
                verified_state,
                ..CompactMemo::default()
            };
            let mut payload = json!({
                "reason": reason.as_str(),
                "summary": a.summary,
                "firstKeptEntryId": a.first_kept,
                "tokensBefore": a.tokens_before,
                "fromHook": a.from_hook,
                "fromExtension": a.from_hook,
                "willRetry": false,
            });
            // R4: the compaction happened, so `session_compact` fires (not
            // `session_compact_failed`, which means the wire is unchanged); the payload says the
            // model summary failed and why.
            if let Some(err) = &a.summary_error {
                payload["mechanical"] = json!(true);
                payload["summaryError"] = json!(err);
            }
            observe(st, HookPoint::SessionCompact, &payload, sink, ui);
            st.stats.compactions += 1;
            // Rebase clears transcript usage. Count the full request (including the
            // frozen system/tools prefix), not just the surviving message content.
            // The local estimate over-counts (about 2.5x on a small cloud session), so an
            // estimated count never exceeds what the context was before compaction. But after a
            // rebase without usage `tokens_before` is 0 (navigate::rebase_to_leaf), so capping
            // then would force the estimate to 0 and CTX would show 0; keep the honest nonzero
            // estimate in that case.
            let (counted, how) = prompt_tokens(st, &a.head);
            let estimated = if how == Counted::Exact || a.tokens_before == 0 {
                counted
            } else {
                counted.min(a.tokens_before)
            };
            st.stats.context_tokens = estimated;
            sink.emit(&AgentEvent::CompactionEnd {
                reason,
                result: Some(CompactionResult {
                    summary: a.summary,
                    first_kept_entry_id: a.first_kept,
                    tokens_before: a.tokens_before,
                    estimated_tokens_after: estimated,
                    usage: a.usage,
                    details: a.details,
                }),
                aborted: false,
                will_retry: false,
                error_message: None,
            });
            // Overflow recovery is mid-run: the retried chat request follows at once and
            // fills the cache itself, so a prefill here would be a second pass over the head.
            // Before a model switch the head is prefilled by the target, not the source.
            if spec.prefill_after {
                idle_prefill(st, sink, ui);
            }
            Outcome::Compacted
        }
        Ok(None) => {
            sink.emit(&AgentEvent::CompactionEnd {
                reason,
                result: None,
                aborted: true,
                will_retry: false,
                error_message: None,
            });
            Outcome::Skipped
        }
        Err(e) => {
            sink.emit(&AgentEvent::CompactionEnd {
                reason,
                result: None,
                aborted: false,
                will_retry: false,
                error_message: Some(e.message.clone()),
            });
            observe(
                st,
                HookPoint::SessionCompactFailed,
                &json!({
                    "reason": reason.as_str(),
                    "error": e.message,
                    "errorMessage": e.message,
                    "aborted": false,
                    "willRetry": false,
                    "fromExtension": false,
                }),
                sink,
                ui,
            );
            Outcome::Failed(e)
        }
    }
}

/// Steps between the start and end events. `Ok(None)` = cancelled by a hook or the user; the
/// wire is unchanged in that case and in every `Err`.
fn compact_inner(
    st: &mut SessionState,
    spec: &Spec,
    _when: When,
    cut: usize,
    pending: Option<&Pending>,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<Option<Applied>, OxaError> {
    st.transcript.validate_compaction_cut(cut)?;
    let (instructions, reason) = (spec.instructions, spec.reason);
    // OXA-REBASE-NONE-ORIGIN: a cut on a message without an entry origin (rewritten by a
    // declared extension rebase) keeps its tail by value (`details.keptMessages`).
    let wire_len = st.transcript.wire().len();
    let by_value = cut < wire_len && st.transcript.origin(cut).is_none();
    let first_kept = if by_value {
        String::new()
    } else {
        kept_origin(st, cut)?
    };
    // A1: oversized tool results of the kept tail are elided (the summary request below still
    // sends the whole wire).
    let keep_tokens = match spec.fit {
        Some(f) => f.keep_tokens.min(f.tail_max),
        None => st.compact.keep_tokens,
    };
    // L5 mid-run: the last tool batch is exempt (the model has not answered it yet).
    let elide_end = if spec.keep_last_batch {
        last_batch_start(st.transcript.wire()).map_or(wire_len, |b| b.max(cut).min(wire_len))
    } else {
        wire_len
    };
    let tokens_before = st.transcript.context();
    let payload = json!({
        "reason": reason.as_str(),
        "instructions": instructions,
        "customInstructions": instructions,
        "tokensBefore": tokens_before,
        "firstKeptEntryId": first_kept,
        "willRetry": false,
        "preparation": { "firstKeptEntryId": first_kept, "tokensBefore": tokens_before },
    });

    let mut summary_error = None;
    let (summary, details, from_hook, usage) = match fire_chain(
        st,
        HookPoint::SessionBeforeCompact,
        &payload,
        sink,
        ui,
    ) {
        HookReply::Cancel(_) => return Ok(None),
        // A hook summary lands as the head as given: no file lists are added (pi).
        HookReply::Summary { text, details } => (text, details, true, None),
        _ => {
            let (read, modified, skills) = {
                let summarised = summarised(st, &first_kept);
                let (read, modified) = file_lists(&summarised);
                // A `<skill>` tag counts only when this session really has that skill: a prompt
                // that merely quotes the tag never becomes an active skill.
                let loaded: Vec<(String, String)> = if st.settings.compaction_reactivate_skills() {
                    active_skills(&summarised)
                        .into_iter()
                        .filter(|(name, location)| known_skill(st, name, location))
                        .collect()
                } else {
                    Vec::new()
                };
                (read, modified, loaded)
            };
            let mut details = json!({ "readFiles": &read, "modifiedFiles": &modified });
            if !skills.is_empty() {
                details["activeSkills"] = skills
                    .iter()
                    .map(|(name, location)| json!({ "name": name, "location": location }))
                    .collect();
            }
            // The verified-state ledger and skills block are part of the summary, so they share
            // the summary budget: whole entries are kept while they fit and the rest are counted.
            let files = prompt::file_lists_block(&read, &modified);
            let verified = verified_state_block(st, &modified);
            let count = counter(st);
            let summary_max = match spec.fit {
                Some(f) => f.summary_max.min(st.compact.summary_max),
                None => st.compact.summary_max,
            };
            let with_lists = |text: &str| {
                let used = count(text)
                    .saturating_add(count(&files))
                    .saturating_add(count(&verified));
                format!(
                    "{text}{verified}{files}{}",
                    active_skills_block_within(&skills, summary_max.saturating_sub(used), &count)
                )
            };
            if let Some(p) = pending {
                // The idle summary: made for this cut over the same messages, no request.
                details["precomputed"] = json!(true);
                (with_lists(&p.text), details, false, Some(p.usage))
            } else {
                let made = match summary_turn(st, spec, summary_max, sink, ui) {
                    Ok(Some(turn)) => {
                        persist(
                            st,
                            EntryBody::Usage {
                                kind: TurnKind::Compaction.as_str().to_string(),
                                usage: turn.usage,
                            },
                            sink,
                        )?;
                        summary_text(&turn).map(|text| (text, turn.usage))
                    }
                    Ok(None) if !cancelled_twice(st) => return Ok(None),
                    Ok(None) => Err(OxaError::new(
                        codes::ABORTED,
                        "the summary was cancelled twice in a row",
                    )),
                    Err(e) => Err(e),
                };
                match made {
                    Ok((text, usage)) => (with_lists(&text), details, false, Some(usage)),
                    // R4: a summary that could not be made is replaced by the mechanical
                    // one, so the session never blocks on it.
                    Err(e) => {
                        // Self-feedback: say how much memory this cost (the assistant and
                        // tool turns are what the record leaves out) and that it is degraded.
                        let dropped = st.transcript.wire()[..cut]
                            .iter()
                            .filter(|m| matches!(m.role, Role::Assistant | Role::Tool))
                            .count();
                        sink.emit(&AgentEvent::Notice {
                            level: Level::Warning,
                            text: format!(
                                "context compacted without a model summary: {dropped} assistant/tool turns were dropped from memory ({}); an automatic record of the user's messages and files is used instead",
                                e.message
                            ),
                        });
                        details["droppedTurns"] = json!(dropped);
                        details["mechanical"] = json!(true);
                        summary_error = Some(e.message.clone());
                        let mechanical =
                            oxa_compact::mechanical_summary(&st.transcript.wire()[..cut], &read, &modified);
                        // The mechanical summary carries its own file lists already: append the
                        // deterministic verified-state ledger and skills within the summary budget.
                        let used = count(&mechanical).saturating_add(count(&verified));
                        let block =
                            active_skills_block_within(&skills, summary_max.saturating_sub(used), &count);
                        (format!("{mechanical}{verified}{block}"), details, false, None)
                    }
                }
            }
        }
    };

    // The head is the fold of the entry below: the summary, then the wire from the first kept
    // message on (nothing when no tail is kept), oversized tool results elided.
    let mut head = vec![WireMsg::user(prompt::summary_user_message(&summary))];
    let mut tail: Vec<WireMsg> = if first_kept.is_empty() && !by_value {
        Vec::new()
    } else {
        st.transcript.wire()[cut..].to_vec()
    };
    let mut elided =
        {
            let count = counter(st);
            let eligible = elide_end.saturating_sub(cut).min(tail.len());
            let has_read = st.active.get("read").is_some();
            oxa_compact::tail_elisions(&tail[..eligible], keep_tokens, &count, |text| {
                match oxa_tools::save_spill(text.as_bytes(), &st.spill_dir) {
                    Some(path) => prompt::elided_tool_result_at(text.len(), &path, has_read),
                    None => prompt::elided_tool_result(text.len()),
                }
            })
        };
    // Expire transient harness nudges and superseded tool outputs (older check runs or pre-edit
    // reads replaced by a newer edit/read in the kept tail) via the standard `elided` record so
    // reopening reproduces the exact wire.
    let nudge_end = elide_end.saturating_sub(cut).min(tail.len().saturating_sub(1));
    for (idx, msg) in tail[..nudge_end].iter().enumerate() {
        if is_ephemeral_nudge(msg) && !elided.iter().any(|(at, _)| *at == idx) {
            elided.push((idx, "[expired harness notice]".to_string()));
        }
    }
    let superseded_end = elide_end.saturating_sub(cut).min(tail.len());
    for (idx, stub) in superseded_tail_elisions(&tail, superseded_end) {
        if !elided.iter().any(|(at, _)| *at == idx) {
            elided.push((idx, stub));
        }
    }
    elided.sort_by_key(|(at, _)| *at);
    let mut details = details;
    if by_value || !elided.is_empty() {
        if !details.is_object() {
            details = json!({ "hook": details });
        }
        if by_value {
            details["keptMessages"] = oxa_session::Transcript::encode_rebase(&tail);
        }
        if !elided.is_empty() {
            details["elided"] = elided
                .iter()
                .map(|(at, text)| json!({ "at": at, "text": text }))
                .collect();
        }
    }
    for (at, text) in &elided {
        if let Some(m) = tail.get_mut(*at) {
            m.content = Some(text.clone());
        }
    }
    head.extend(tail);
    // A closed native tool batch is structurally valid, but after a changed-prefix
    // rebase its replay authority cannot authorize a same-turn continuation. Start a
    // fresh turn only when this compaction actually invalidates that latest batch.
    let native_batch = head.last().filter(|m| m.role == Role::Tool).and_then(|_| {
        head.iter()
            .rposition(|m| !m.tool_calls.is_empty())
            .filter(|&at| head[at].provider_history.is_some())
    });
    st.transcript.prepare_rebase(&mut head);
    if native_batch.is_some_and(|at| head[at].provider_history.is_none()) {
        if !details.is_object() {
            details = json!({ "hook": details });
        }
        details["nativeToolContinuation"] = json!(true);
        head.push(WireMsg::user(oxa_session::Transcript::NATIVE_TOOL_CONTINUATION));
    }
    let entry = EntryBody::Compaction {
        // The fold replays this text verbatim, so it is the wrapped user message itself.
        summary: prompt::summary_user_message(&summary),
        first_kept: first_kept.clone(),
        tokens_before,
        details: details.clone(),
        from_hook,
    };
    persist(st, entry, sink)?;
    debug_assert!(
        st.transcript.wire() == head.as_slice(),
        "the fold of the Compaction entry must equal head_after"
    );
    Ok(Some(Applied {
        summary,
        first_kept,
        tokens_before,
        details,
        from_hook,
        usage,
        head,
        summary_error,
    }))
}

/// The cut of the kept tail as an index into the wire, or `None` when nothing before it can be
/// summarised (the summary head itself is never summarised twice).
///
/// With `fit` (O-145) the kept tail is cut with the target's `keep_tokens` (at most
/// `tail_max`); when the tail found that way is still above `tail_max`, nothing is kept (the
/// summary alone).
///
/// `keep_last_batch` (L5 mid-run): the cut is never after the first message of the last tool
/// batch (an assistant message, a valid cut point), so the batch is kept whatever its size;
/// `None` when the wire has no tool batch.
fn cut_point(st: &SessionState, when: When, fit: Option<&Fit>, keep_last_batch: bool) -> Option<usize> {
    let count = counter(st);
    let cut = match fit {
        None => first_kept_index(&st.transcript, when, &st.compact, &count),
        Some(f) => {
            let policy = oxa_compact::CompactPolicy {
                keep_tokens: f.keep_tokens.min(f.tail_max),
                ..st.compact
            };
            let wire = st.transcript.wire();
            let cut = first_kept_index(&st.transcript, when, &policy, &count);
            if cut < wire.len() && messages_tokens(st, &wire[cut..]) > f.tail_max {
                wire.len()
            } else {
                cut
            }
        }
    };
    let cut = if keep_last_batch {
        cut.min(last_batch_start(st.transcript.wire())?)
    } else {
        cut
    };
    (cut > usize::from(summary_head(st))).then_some(cut)
}

/// The entry id of the first kept message. Empty when nothing is kept, which the fold reads as
/// "keep no tail".
fn kept_origin(st: &SessionState, cut: usize) -> Result<String, OxaError> {
    match st.transcript.origin(cut) {
        Some(id) => Ok(id.to_string()),
        None if cut >= st.transcript.wire().len() => Ok(String::new()),
        None => Err(OxaError::new(
            codes::INTERNAL,
            "compaction cut has no entry origin",
        )),
    }
}

/// The entries of the current branch that the compaction summarises: everything before the
/// first kept entry (all of them when nothing is kept).
/// Whether `(name, location)` names a skill this session discovered: the tag's name and path
/// must match a skill in `st.resources`, so a plain prompt that quotes a `<skill>` tag is not
/// treated as an active skill.
fn known_skill(st: &SessionState, name: &str, location: &str) -> bool {
    let path = std::path::Path::new(location);
    st.resources
        .skills
        .iter()
        .any(|s| s.name == name && s.path == path)
}

fn summarised<'a>(st: &'a SessionState, first_kept: &str) -> Vec<&'a Entry> {
    let branch = st.tree.branch(st.tree.leaf());
    if first_kept.is_empty() {
        return branch;
    }
    branch.into_iter().take_while(|e| e.id != first_kept).collect()
}

/// R4: count a summary cancelled by the user's input (not an abort) for the current compaction
/// need (the same [`MemoKey`]); `true` on the second one in a row.
fn cancelled_twice(st: &mut SessionState) -> bool {
    if st.shared.cancel.is_cancelled() {
        return false;
    }
    let key = memo_key(st);
    let n = match &st.compact_memo.cancels {
        Some((k, n)) if *k == key => n + 1,
        _ => 1,
    };
    if n >= 2 {
        st.compact_memo.cancels = None;
        true
    } else {
        st.compact_memo.cancels = Some((key, n));
        false
    }
}

/// The options of a summary request: the whole wire plus the instruction (with the soft length
/// target of `oxa.compaction.summaryTarget`, V020-OPTIMIZE #7) as `extra`, thinking off.
fn summary_opts(
    st: &SessionState,
    instructions: Option<&str>,
    background: bool,
    summary_max: u32,
) -> RequestOpts {
    let wire_len = st.transcript.wire().len();
    let words = prompt::summary_target_words(st.settings.summary_target());
    let mut messages = summary_request_with_target(&st.transcript, instructions, words);
    let extra = messages.split_off(wire_len);
    RequestOpts {
        kind: TurnKind::Compaction,
        max_tokens: Some(summary_max),
        thinking: Some(false),
        background,
        snapshot_keep: false,
        extra,
        events: false,
        idem_key: String::new(),
    }
}

/// One summary request: the whole wire plus the instruction as `extra`. `Ok(None)` when aborted.
///
/// `background` (the threshold case only, F12): sent with `X-Oxe-Priority: background` and
/// cancelled by the user's own input (ENG-002); queued input skips it before it is sent.
fn is_ephemeral_nudge(msg: &WireMsg) -> bool {
    if msg.role != Role::User || !msg.images.is_empty() {
        return false;
    }
    let Some(text) = msg.content.as_deref() else {
        return false;
    };
    text.starts_with(crate::prompt::PROVE_IT_NUDGE)
        || text == crate::prompt::WRAP_UP
        || (text.starts_with("[time: ") && text.contains("% of this run's time limit used"))
}

/// Collapse superseded large (`>= 1024 B`) tool results inside `tail[..eligible]`:
/// - an older `bash`/`verify` check output when a newer check run exists later in `tail`
/// - an older `read` of path `P` when a newer edit/write/patch or fresh `read` of `P` exists later in `tail`
fn superseded_tail_elisions(tail: &[WireMsg], eligible: usize) -> Vec<(usize, String)> {
    const MIN_BYTES: usize = 1024;
    if eligible == 0 || tail.is_empty() {
        return Vec::new();
    }
    let mut calls: std::collections::HashMap<&str, (&str, Value)> = std::collections::HashMap::new();
    for msg in tail {
        if msg.role == Role::Assistant {
            for c in &msg.tool_calls {
                let args = serde_json::from_str::<Value>(&c.args_raw).unwrap_or(Value::Null);
                calls.insert(c.id.as_str(), (c.name.as_str(), args));
            }
        }
    }
    let norm = |p: &str| p.trim().trim_start_matches("./").to_string();
    let mut latest_check: Option<usize> = None;
    let mut latest_path_touch: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for (idx, msg) in tail.iter().enumerate() {
        if msg.role != Role::Tool {
            continue;
        }
        let Some(cid) = msg.tool_call_id.as_deref() else {
            continue;
        };
        let Some((name, args)) = calls.get(cid) else {
            continue;
        };
        if crate::think::executed_check(name, args).is_some() {
            latest_check = Some(idx);
        }
        let text = msg.content.as_deref().unwrap_or("");
        match *name {
            "read" if !text.starts_with('[') => {
                if let Some(p) = args.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    latest_path_touch.insert(norm(p), idx);
                }
            }
            "edit" | "write" => {
                if let Some(p) = args.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    latest_path_touch.insert(norm(p), idx);
                }
            }
            "edit_many" => {
                for key in ["files", "edits"] {
                    if let Some(arr) = args.get(key).and_then(Value::as_array) {
                        for item in arr {
                            if let Some(p) =
                                item.get("path").and_then(Value::as_str).filter(|s| !s.is_empty())
                            {
                                latest_path_touch.insert(norm(p), idx);
                            }
                        }
                    }
                }
            }
            "apply_patch" => {
                if let Some(patch) = args.get("patch").and_then(Value::as_str) {
                    for line in patch.lines() {
                        for prefix in [
                            "*** Update File: ",
                            "*** Add File: ",
                            "*** Delete File: ",
                            "*** Move to: ",
                        ] {
                            if let Some(rest) = line.strip_prefix(prefix) {
                                let p = rest.trim();
                                if !p.is_empty() {
                                    latest_path_touch.insert(norm(p), idx);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for (idx, msg) in tail[..eligible].iter().enumerate() {
        if msg.role != Role::Tool || !msg.images.is_empty() {
            continue;
        }
        let Some(text) = msg.content.as_deref() else {
            continue;
        };
        if text.len() < MIN_BYTES || text.starts_with('[') {
            continue;
        }
        let Some(cid) = msg.tool_call_id.as_deref() else {
            continue;
        };
        let Some((name, args)) = calls.get(cid) else {
            continue;
        };
        if crate::think::executed_check(name, args).is_some()
            && latest_check.is_some_and(|latest| latest > idx)
        {
            out.push((
                idx,
                format!(
                    "[superseded check output ({} bytes) — see later check run below]",
                    text.len()
                ),
            ));
            continue;
        }
        if *name == "read" {
            if let Some(raw_p) = args.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let p = norm(raw_p);
                if latest_path_touch.get(&p).is_some_and(|&latest| latest > idx) {
                    out.push((
                        idx,
                        format!(
                            "[superseded read of {p} ({} bytes) — see later edit/read below]",
                            text.len()
                        ),
                    ));
                }
            }
        }
    }
    out
}

fn summary_turn(
    st: &mut SessionState,
    spec: &Spec,
    summary_max: u32,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> Result<Option<AssistantTurn>, OxaError> {
    let (instructions, background) = (spec.instructions, spec.background);
    if background && !st.shared.begin_background() {
        return Ok(None);
    }
    let opts = summary_opts(st, instructions, background, summary_max);
    // pi's summarization retry (CMP-017): transient failures are retried with the
    // `summarization_retry_*` events.
    let source = crate::retry::SummarySource::Compaction(spec.reason);
    match crate::retry::summary_with_retry(st, &opts, source, sink, ui) {
        Ok(turn) => Ok(Some(turn)),
        Err(e) if e.code == codes::ABORTED => Ok(None),
        Err(e) => Err(e),
    }
}

/// V020-OPTIMIZE #7: the idle summary (see [`maybe_compact`]). Called at the end of a run
/// that needs no compaction. Silent: nothing is emitted when it is skipped, cancelled or fails.
/// A completed one records its usage (a `compaction` usage entry, which does not set the
/// expected cache: the next chat request still expects the last chat request's tokens, which
/// the summary request, an append to the same wire, leaves in the engine) and is followed by
/// the idle prefill of the unchanged wire, so the engine's state ends at the wire again.
fn idle_summary(st: &mut SessionState, sink: &mut dyn EventSink, ui: &mut dyn Ui) {
    if !st.auto_compaction || !st.settings.idle_summary() {
        return;
    }
    let (context, soft) = (st.transcript.context(), st.compact.soft);
    if context > soft || u64::from(context) * 5 <= u64::from(soft) * 4 {
        return;
    }
    if let Some(p) = &st.compact_memo.pending {
        if pending_valid(st, p) {
            return;
        }
    }
    st.compact_memo.pending = None;
    let key = memo_key(st);
    let len = st.transcript.wire().len();
    if st.compact_memo.idle_tried.as_ref() == Some(&(key.clone(), len)) {
        return;
    }
    let Some(cut) = cut_point(st, When::AfterReply, None, false) else {
        return;
    };
    // A cut without an entry origin keeps its tail by value: not worth precomputing.
    if cut < len && st.transcript.origin(cut).is_none() {
        return;
    }
    st.compact_memo.idle_tried = Some((key.clone(), len));
    if !st.shared.begin_background() {
        return;
    }
    let opts = summary_opts(st, None, true, st.compact.summary_max);
    let Ok(turn) = request(st, &opts, sink, ui) else {
        return;
    };
    let usage = EntryBody::Usage {
        kind: TurnKind::Compaction.as_str().to_string(),
        usage: turn.usage,
    };
    if persist(st, usage, sink).is_err() {
        return;
    }
    let Ok(text) = summary_text(&turn) else {
        return;
    };
    st.compact_memo.pending = Some(Pending {
        key,
        covered: len,
        digest: wire_digest(st, len),
        cut,
        text,
        usage: turn.usage,
    });
    idle_prefill(st, sink, ui);
}

/// Deterministic harness-owned verified state preserved across compactions (active goal,
/// latest edit/check verification status from `DoneState`, and compact symbol outlines of
/// recently modified files so the model avoids post-compaction re-read storms).
fn verified_state_block(st: &SessionState, modified: &[String]) -> String {
    let mut lines = Vec::new();
    if let Some(goal) = &st.goal {
        let snap = goal.snapshot();
        let text = snap.objective.trim();
        if !text.is_empty() {
            let short: String = text.chars().take(240).collect();
            lines.push(format!("Active goal: {short}"));
        }
    }
    lines.extend(st.compact_memo.verified_state.iter().cloned());

    // Preserve compact symbol maps for up to 6 modified source files (<= 1,400 bytes total).
    let mut symbol_bytes = 0usize;
    let mut symbol_lines = Vec::new();
    for rel in modified.iter().take(6) {
        let path = if std::path::Path::new(rel).is_absolute() {
            std::path::PathBuf::from(rel)
        } else {
            st.cwd.join(rel)
        };
        if !path.starts_with(&st.cwd) {
            continue;
        }
        let budget = 220usize.min(1400usize.saturating_sub(symbol_bytes));
        if budget < 40 {
            break;
        }
        if let Some(summary) = oxa_tools::outline_file_compact(&path, budget) {
            let line = format!("- {rel}: {summary}");
            symbol_bytes += line.len() + 1;
            symbol_lines.push(line);
        }
    }
    if !symbol_lines.is_empty() {
        lines.push("Modified file symbols:".to_string());
        lines.extend(symbol_lines);
    }

    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n<verified-state>\n");
    for line in lines {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str("</verified-state>");
    out
}

/// Delay before launching a speculative background summary during a solo tool call so fast
/// commands never spend an extra model request.
const SPECULATIVE_SUMMARY_AFTER: std::time::Duration = std::time::Duration::from_millis(1500);

/// Background handle for a speculative compaction summary started while a slow solo tool runs.
pub(crate) struct SpeculativeSummary {
    cancel: oxa_proto::CancelToken,
    wake: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    remote: bool,
    key: MemoKey,
    covered: usize,
    digest: [u8; 32],
    cut: usize,
    handle: Option<std::thread::JoinHandle<Option<(String, Usage)>>>,
}

impl Drop for SpeculativeSummary {
    fn drop(&mut self) {
        self.cancel.cancel();
        let (lock, cv) = &*self.wake;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cv.notify_all();
    }
}

/// Start a speculative compaction summary in the background while a slow solo tool call runs
/// (e.g., `cargo test` / `cargo build`), when context is already >= 80% of the soft limit and
/// no valid pending summary exists yet.
///
/// The background request summarizes `wire[..covered]` where `covered = last_batch_start(wire)`,
/// so the wire prefix is 100% cache-aligned and never ends on an unanswered assistant tool call.
/// If the tool finishes before [`SPECULATIVE_SUMMARY_AFTER`], no model request is ever sent.
pub(crate) fn start_speculative_summary(st: &mut SessionState) -> Option<SpeculativeSummary> {
    if !st.auto_compaction || !st.settings.idle_summary() || !st.settings.mid_run_compaction() {
        return None;
    }
    let (context, soft) = (st.transcript.context(), st.compact.soft);
    if soft == 0 || u64::from(context) * 5 <= u64::from(soft) * 4 {
        return None;
    }
    if st
        .compact_memo
        .pending
        .as_ref()
        .is_some_and(|p| pending_valid(st, p))
    {
        return None;
    }
    let hooked = [
        HookPoint::Context,
        HookPoint::ContextWithSystem,
        HookPoint::BeforeProviderRequest,
        HookPoint::SessionBeforeCompact,
    ]
    .iter()
    .any(|p| crate::fire::wants(st, *p));
    if hooked {
        return None;
    }
    let wire = st.transcript.wire();
    let covered = last_batch_start(wire)?;
    if covered == 0 {
        return None;
    }
    let cut = cut_point(st, When::AfterReply, None, true)?;
    let lower = usize::from(summary_head(st));
    if cut > covered
        || (cut < wire.len() && st.transcript.origin(cut).is_none())
        || !wire[lower..cut].iter().any(|m| m.role == Role::Assistant)
    {
        return None;
    }
    let key = memo_key(st);
    if st.compact_memo.idle_tried.as_ref() == Some(&(key.clone(), covered)) {
        return None;
    }
    st.compact_memo.idle_tried = Some((key.clone(), covered));

    let words = prompt::summary_target_words(st.settings.summary_target());
    let kind = if summary_head(st) {
        prompt::SummaryKind::Update
    } else {
        prompt::SummaryKind::Initial
    };
    let shaped = crate::exec::shape_images(
        std::sync::Arc::new(wire[..covered].to_vec()),
        st.info.images == Some(true),
        !st.tune.image_input,
        st.tune.max_image_bytes,
    );
    let mut msgs = (*shaped).clone();
    msgs.push(WireMsg::user(prompt::summary_instruction_with_target(
        kind, None, words,
    )));
    let digest = wire_digest(st, covered);
    let engine = st.engine.clone();
    let prefix = st.prefix.clone();
    let model = st.model.clone();
    let session = st.sref.clone();
    let summary_max = st.compact.summary_max;
    let preserve_thinking = st.info.caps.preserve_thinking != Some(false);
    let extended_cache_ttl = st.settings.extended_cache_ttl(st.goal.is_some());
    let remote = st.info.caps.remote;
    let user_abort = st.shared.cancel.clone();
    let bg_abort = st.shared.gate.bg_cancel.clone();
    let cancel = oxa_proto::CancelToken::new();
    let wake = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_t = cancel.clone();
    let wake_t = wake.clone();
    let done_t = done.clone();
    let sent_t = sent.clone();

    let handle = std::thread::Builder::new()
        .name("oxa-speculative-compact".to_string())
        .spawn(move || -> Option<(String, Usage)> {
            let stop = || cancel_t.is_cancelled() || user_abort.is_cancelled() || bg_abort.is_cancelled();
            let deadline = std::time::Instant::now() + SPECULATIVE_SUMMARY_AFTER;
            {
                let (lock, cv) = &*wake_t;
                let mut aborted = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*aborted {
                    if stop() {
                        done_t.store(true, std::sync::atomic::Ordering::Release);
                        return None;
                    }
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let step = (deadline - now).min(std::time::Duration::from_millis(50));
                    aborted = cv
                        .wait_timeout(aborted, step)
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
                if *aborted || stop() {
                    done_t.store(true, std::sync::atomic::Ordering::Release);
                    return None;
                }
            }
            sent_t.store(true, std::sync::atomic::Ordering::Release);
            let req = oxa_proto::ChatRequest {
                output_schema: None,
                prefix: &prefix,
                messages: &msgs,
                model: &model,
                max_tokens: summary_max,
                thinking: false,
                thinking_level: None,
                thinking_budget: None,
                preserve_thinking,
                sampling: None,
                extended_cache_ttl,
                hints: oxa_proto::Hints {
                    session: &session.id,
                    idem_key: "",
                    kind: TurnKind::Compaction,
                    background: true,
                    snapshot_keep: false,
                },
            };
            let chat_done = std::sync::atomic::AtomicBool::new(false);
            let res = std::thread::scope(|scope| {
                let _watcher = std::thread::Builder::new()
                    .name("oxa-speculative-compact-watch".to_string())
                    .spawn_scoped(scope, || {
                        while !chat_done.load(std::sync::atomic::Ordering::Acquire) {
                            if user_abort.is_cancelled() || bg_abort.is_cancelled() {
                                cancel_t.cancel();
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    });
                let res = engine.chat(&req, &cancel_t, &mut |_| {});
                chat_done.store(true, std::sync::atomic::Ordering::Release);
                res
            });
            done_t.store(true, std::sync::atomic::Ordering::Release);
            let turn = res.ok()?;
            let text = summary_text(&turn).ok()?;
            Some((text, turn.usage))
        })
        .ok()?;

    Some(SpeculativeSummary {
        cancel,
        wake,
        done,
        sent,
        remote,
        key,
        covered,
        digest,
        cut,
        handle: Some(handle),
    })
}

/// Settle a background speculative summary once the solo tool call returns.
/// If already complete, stores it into `st.compact_memo.pending` (0 ms added latency).
/// If still in flight, cancels immediately so the tool return is never stalled.
pub(crate) fn finish_speculative_summary(
    st: &mut SessionState,
    mut spec: SpeculativeSummary,
    sink: &mut dyn EventSink,
) {
    let finished = spec.done.load(std::sync::atomic::Ordering::Acquire);
    let was_sent = spec.sent.load(std::sync::atomic::Ordering::Acquire);
    if !finished {
        spec.cancel.cancel();
        {
            let (lock, cv) = &*spec.wake;
            *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
            cv.notify_all();
        }
        // If not sent yet, the Condvar wakes the thread immediately; if sent to a local engine,
        // wait briefly so the single-slot engine is free before the next foreground turn.
        let wait_limit = if !was_sent {
            std::time::Duration::from_millis(100)
        } else if !spec.remote {
            std::time::Duration::from_secs(2)
        } else {
            return;
        };
        let deadline = std::time::Instant::now() + wait_limit;
        let mut poll = std::time::Duration::from_micros(200);
        while !spec.done.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(poll);
            poll = (poll * 2).min(std::time::Duration::from_millis(10));
        }
        if !spec.done.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
    }
    let Some(handle) = spec.handle.take() else {
        return;
    };
    let Ok(Some((text, usage))) = handle.join() else {
        return;
    };
    let entry = EntryBody::Usage {
        kind: TurnKind::Compaction.as_str().to_string(),
        usage,
    };
    if persist(st, entry, sink).is_err() {
        return;
    }
    st.compact_memo.pending = Some(Pending {
        key: spec.key.clone(),
        covered: spec.covered,
        digest: spec.digest,
        cut: spec.cut,
        text,
        usage,
    });
}

/// The pending idle summary when a compaction (`when`) can use it: still valid, its cut has an
/// entry origin (or keeps nothing), a mid-run cut keeps the current prompt, and its kept tail
/// (from its cut to the end of the wire) is at most `2 * keep_tokens + soft / 5` tokens. Taken
/// out of the memo either way: an unusable one is dropped.
fn usable_pending(st: &mut SessionState, when: When) -> Option<Pending> {
    let p = st.compact_memo.pending.take()?;
    if !pending_valid(st, &p) {
        return None;
    }
    let wire = st.transcript.wire();
    if p.cut < wire.len() && st.transcript.origin(p.cut).is_none() {
        return None;
    }
    if when == When::MidRun {
        if let Some(last_user) = wire.iter().rposition(|m| m.role == Role::User) {
            if p.cut > last_user {
                return None;
            }
        }
    }
    let tail = messages_tokens(st, &wire[p.cut..]);
    let limit = st
        .compact
        .keep_tokens
        .saturating_mul(2)
        .saturating_add(st.compact.soft / 5);
    (tail <= limit).then_some(p)
}

/// The text of a summary reply. A cut-off or empty summary is a failure (pi).
fn summary_text(turn: &AssistantTurn) -> Result<String, OxaError> {
    if turn.finish == Finish::Length {
        return Err(OxaError::new(
            codes::INTERNAL,
            prompt::summary_hit_length("Compaction"),
        ));
    }
    let text = turn.msg.content.as_deref().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Err(OxaError::new(
            codes::INTERNAL,
            prompt::summary_failed("Compaction", Some("empty summary")),
        ));
    }
    Ok(text)
}

/// `true` when the wire starts with a compaction summary message.
fn summary_head(st: &SessionState) -> bool {
    st.transcript.wire().first().is_some_and(|m| {
        m.role == Role::User
            && m.content.as_deref().is_some_and(|c| {
                c.starts_with(prompt::COMPACTION_SUMMARY_PREFIX)
                    && c.ends_with(prompt::COMPACTION_SUMMARY_SUFFIX)
            })
    })
}

/// Token counts through the engine's tokenizer; a failed count falls back to the
/// same ~3 bytes/token heuristic used by [`estimate_of`] instead of raw byte length.
fn counter(st: &SessionState) -> impl Fn(&str) -> u32 {
    let engine = st.engine.clone();
    move |s: &str| {
        engine
            .count_tokens(s)
            .unwrap_or_else(|_| u32::try_from(s.len().div_ceil(3)).unwrap_or(u32::MAX))
    }
}

/// Fire a point through the hook sets in order: `Continue` moves on, any other reply ends the
/// chain and is returned.
fn fire_chain(
    st: &mut SessionState,
    point: HookPoint,
    payload: &Value,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) -> HookReply {
    crate::host::first_reply(st, point, payload, sink, ui)
}

/// Fire an observer point on every hook set; replies are ignored.
fn observe(
    st: &mut SessionState,
    point: HookPoint,
    payload: &Value,
    sink: &mut dyn EventSink,
    ui: &mut dyn Ui,
) {
    crate::host::observe_hooks(st, point, payload, sink, ui)
}

#[cfg(test)]
mod ephemeral_nudge_tests {
    use super::*;

    #[test]
    fn recognizes_harness_nudges_and_keeps_normal_user_messages() {
        assert!(is_ephemeral_nudge(&WireMsg::user(crate::prompt::PROVE_IT_NUDGE)));
        assert!(is_ephemeral_nudge(&WireMsg::user(crate::prompt::WRAP_UP)));
        assert!(is_ephemeral_nudge(&WireMsg::user(
            "[time: 80% of this run's time limit used (48m / 60m); finish up]"
        )));
        assert!(!is_ephemeral_nudge(&WireMsg::user("fix the failing test")));
        assert!(!is_ephemeral_nudge(&WireMsg::assistant(
            crate::prompt::PROVE_IT_NUDGE
        )));
    }

    #[test]
    fn elides_superseded_check_outputs_and_pre_edit_reads_while_keeping_latest() {
        let mk_call = |id: &str, name: &str, args: serde_json::Value| {
            let mut m = WireMsg::assistant("");
            m.tool_calls = vec![oxa_proto::ToolCall {
                id: id.into(),
                name: name.into(),
                args_raw: args.to_string(),
            }];
            m
        };
        let big_log = "test failure line\n".repeat(100);
        let big_src = "pub fn alpha() -> i32 { 1 }\n".repeat(80);
        let tail = vec![
            mk_call("c1", "bash", serde_json::json!({"command": "cargo test"})),
            WireMsg::tool_result("c1", big_log.clone()), // idx 1: superseded by c5
            mk_call("c2", "read", serde_json::json!({"path": "src/lib.rs"})),
            WireMsg::tool_result("c2", big_src.clone()), // idx 3: superseded by edit c3
            mk_call(
                "c3",
                "edit",
                serde_json::json!({"path": "./src/lib.rs", "oldText": "1", "newText": "2"}),
            ),
            WireMsg::tool_result("c3", "Edited src/lib.rs"),
            mk_call("c4", "read", serde_json::json!({"path": "src/other.rs"})),
            WireMsg::tool_result("c4", big_src.clone()), // idx 7: untouched, must stay
            mk_call("c5", "verify", serde_json::json!({"scope": "targeted"})),
            WireMsg::tool_result("c5", big_log.clone()), // idx 9: latest check, must stay
        ];

        let elided = superseded_tail_elisions(&tail, tail.len());
        assert_eq!(elided.len(), 2, "{elided:?}");
        assert_eq!(elided[0].0, 1);
        assert!(elided[0].1.contains("superseded check output"), "{}", elided[0].1);
        assert_eq!(elided[1].0, 3);
        assert!(
            elided[1].1.contains("superseded read of src/lib.rs"),
            "{}",
            elided[1].1
        );
    }
}
