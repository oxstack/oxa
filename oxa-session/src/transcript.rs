//! A4: the transcript fold (W1).
use oxa_proto::{rebase_why, Entry, EntryBody, FrozenPrefix, TurnKind, Usage, WireMsg};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// One recorded rebase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebaseLog {
    /// One of `oxa_proto::rebase_why`.
    pub why: &'static str,
    /// Wire length (messages) before and after.
    pub before: usize,
    pub after: usize,
    /// Chain hash after the rebase.
    pub chain: [u8; 32],
}

/// The wire of the active branch plus the bookkeeping the cache check needs.
///
/// Invariants (property-tested by A4):
/// * `push` and every non-rebasing entry in `project`/`apply` only append: the previous wire is
///   a prefix of the new one.
/// * `chain()` is `sha256(prev_chain || canonical bytes of the message)` folded over the wire
///   from an all-zero start; after a rebase it is recomputed from the new head.
/// * `expected_cache()` is the number of prompt tokens the engine should report as cached on
///   the next request: `prompt + completion - 1` of the last usage set (F1: the last generated
///   token is never fed; `prompt` for an H6 prefill), or 0 after a rebase until the next
///   `set_usage`. `context()` stays `prompt + completion`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    prefix: Option<FrozenPrefix>,
    wire: Arc<Vec<WireMsg>>,
    /// Entry id that produced each wire message (`None` for a synthetic head).
    origins: Vec<Option<String>>,
    chain: [u8; 32],
    usage: Option<Usage>,
    /// L5: the wire length when `usage` was set (the wire then ends with the reply it counts).
    /// Messages after it were appended since and are not in `usage`. In memory only.
    usage_len: Option<usize>,
    expected: u32,
    /// B6: `prompt` of the last request that answered a user message (the first request of
    /// the user turn in progress); 0 after a rebase.
    turn_base: u32,
    rebases: Vec<RebaseLog>,
}

impl Transcript {
    /// Fold a branch (root first) into a transcript. See `EntryBody` for the per-body rule:
    /// `Msg` appends its `wire`; in-context `BashExecution` (not `excluded`) and `CustomMessage`
    /// append one user message; the last `Prefix` sets the prefix (a later one is an `epoch`
    /// rebase that keeps the messages); `Compaction` rebases to `[user:<summary>]` + the
    /// messages from `first_kept` on and the recorded native-tool fresh turn, if any;
    /// `BranchSummary` appends one user message at its position;
    /// `ContextEdit` rebases by replacing or removing its target message; all other bodies
    /// leave the wire untouched. Summary and bash message texts are produced by the callers of
    /// `rebase`/`push` at run time and by the same pure functions here on replay, so a resumed
    /// session reproduces the same bytes.
    pub fn project(branch: &[Entry]) -> Transcript {
        let mut t = Transcript::default();
        for e in branch {
            t.apply(e);
        }
        t
    }

    /// Fold one more entry (the incremental form of [`Transcript::project`]).
    pub fn apply(&mut self, e: &Entry) {
        let origin = Some(e.id.clone());
        match &e.body {
            EntryBody::Prefix(p) => {
                let later_epoch = self.prefix.is_some();
                let same_prefix = self.prefix.as_ref() == Some(p);
                self.prefix = Some(p.clone());
                if later_epoch {
                    let (wire, origins) = (self.wire.to_vec(), self.origins.clone());
                    self.install_head(wire, origins, rebase_why::EPOCH, same_prefix);
                }
            }
            EntryBody::Msg { wire, .. } => {
                self.push_from(wire.clone(), origin);
            }
            EntryBody::BashExecution {
                command,
                output,
                exit,
                excluded,
            } => {
                if !*excluded {
                    let text = bash_text(command, output, *exit);
                    self.push_from(WireMsg::user(text), origin);
                }
            }
            // Output contracts are process-local. Older versions stored them as
            // messages; keep their audit entries, but never restore their instructions.
            EntryBody::CustomMessage { custom_type, .. }
                if matches!(custom_type.as_str(), "oxa.output_schema" | "oxa.schema_repair") => {}
            EntryBody::CustomMessage { content, .. } => {
                self.push_from(WireMsg::user(content.clone()), origin);
            }
            EntryBody::BranchSummary { summary, .. } => {
                self.push_from(WireMsg::user(summary.clone()), origin);
            }
            EntryBody::Compaction {
                summary,
                first_kept,
                details,
                ..
            } => {
                // Head = [user:summary] + every message from `first_kept` on. An unknown
                // `first_kept` keeps no tail (only the summary remains). A tail without entry
                // origins (messages rewritten by a declared extension rebase) is stored in
                // `details.keptMessages` and replayed from there. `details.elided` (A1) replaces
                // the content of oversized kept tool results: `[{"at": <index in the tail>,
                // "text": ..}]`.
                let cut = self
                    .origins
                    .iter()
                    .position(|o| o.as_deref() == Some(first_kept.as_str()))
                    .unwrap_or(self.wire.len());
                let (mut tail, tail_origins) = match Self::decode_kept(details) {
                    Some(kept) if first_kept.is_empty() => {
                        let n = kept.len();
                        (kept, vec![None; n])
                    }
                    _ => (self.wire[cut..].to_vec(), self.origins[cut..].to_vec()),
                };
                for (at, text) in Self::decode_elided(details) {
                    if let Some(m) = tail.get_mut(at) {
                        m.content = Some(text);
                    }
                }
                let mut wire = vec![WireMsg::user(summary.clone())];
                let mut origins = vec![origin];
                wire.extend(tail);
                origins.extend(tail_origins);
                // Recorded in the same entry as the rebase: a process interruption
                // cannot leave a saved native tool tail without its fresh-turn boundary.
                if details
                    .get("nativeToolContinuation")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                {
                    wire.push(WireMsg::user(Self::NATIVE_TOOL_CONTINUATION));
                    // This is not the summary message identified by the entry id.
                    // A later cut here must persist its tail by value, not alias it.
                    origins.push(None);
                }
                self.install(wire, origins, rebase_why::COMPACTION);
            }
            EntryBody::ContextEdit { target, replacement } => {
                // A target that is not on the wire changes nothing and logs nothing.
                if let Some(i) = self
                    .origins
                    .iter()
                    .position(|o| o.as_deref() == Some(target.as_str()))
                {
                    let mut wire = self.wire.to_vec();
                    let mut origins = self.origins.clone();
                    match replacement {
                        Some(text) => wire[i].content = Some(text.clone()),
                        None => {
                            wire.remove(i);
                            origins.remove(i);
                        }
                    }
                    self.install(wire, origins, rebase_why::CONTEXT_EDIT);
                }
            }
            EntryBody::Usage { kind, usage } => {
                // Only requests over this wire (chat, prefill) set the expected cache; side
                // requests (compaction, branch summary, subagent) do not.
                if kind == TurnKind::Chat.as_str() || kind == TurnKind::Prefill.as_str() {
                    self.set_usage(usage);
                }
            }
            EntryBody::Custom { custom_type, data } if custom_type == Self::EXTENSION_REBASE_ENTRY => {
                // A declared extension rebase (E-INT 3): the stored message list is the wire
                // that was sent. A marker without `messages` (sessions written before the list
                // was stored) or with an unreadable list changes nothing.
                let Some(head) = Self::decode_rebase(data) else {
                    return;
                };
                // A message keeps its entry origin where it is byte-identical to the message it
                // replaces at the same position; any other position has no origin (`None`).
                let origins = head
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        (self.wire.get(i) == Some(m))
                            .then(|| self.origins[i].clone())
                            .flatten()
                    })
                    .collect();
                self.install(head, origins, rebase_why::EXTENSION);
            }
            EntryBody::ModelChange(_) => {
                // Model/route identity is not part of FrozenPrefix. Even an identical
                // following epoch must not carry authority from the previous route.
                for message in Arc::make_mut(&mut self.wire) {
                    message.provider_history = None;
                }
            }
            // Never on the wire.
            EntryBody::Shown { .. }
            | EntryBody::ThinkingLevelChange(_)
            | EntryBody::ModeChange(_)
            | EntryBody::Custom { .. }
            | EntryBody::Label { .. }
            | EntryBody::SessionInfo { .. } => {}
        }
    }
    /// A caller-generated fresh turn after native tool compaction. It carries no new
    /// user intent or replay authority; the summary and kept results retain the task.
    pub const NATIVE_TOOL_CONTINUATION: &'static str = "Continue the current task using the compacted context and tool results above. Follow the existing user instructions and do not repeat completed work.";

    /// `customType` of the `custom` entry that records a declared extension rebase. Its `data`
    /// carries the rebased wire under `messages` ([`Transcript::encode_rebase`]); the fold
    /// applies it as a rebase with `rebase_why::EXTENSION`.
    pub const EXTENSION_REBASE_ENTRY: &'static str = "extension_rebase";

    /// The `messages` value of an [`Transcript::EXTENSION_REBASE_ENTRY`] entry: each message in
    /// the encoding of a `Msg` entry's `wire` object (content, reasoning, tool calls with ids
    /// and `arguments` verbatim; W2).
    pub fn encode_rebase(wire: &[WireMsg]) -> serde_json::Value {
        serde_json::Value::Array(wire.iter().map(crate::store::wire_value).collect())
    }

    /// The message list of an extension-rebase entry's `data`; `None` without a readable list.
    fn decode_rebase(data: &serde_json::Value) -> Option<Vec<WireMsg>> {
        data.get("messages")?
            .as_array()?
            .iter()
            .map(|m| crate::store::decode_wire_value(m).ok())
            .collect()
    }

    /// `details.keptMessages` of a compaction whose kept tail has no entry origins (same
    /// encoding as [`Transcript::encode_rebase`]).
    fn decode_kept(details: &serde_json::Value) -> Option<Vec<WireMsg>> {
        Self::decode_rebase(&serde_json::json!({ "messages": details.get("keptMessages")? }))
    }

    /// `details.elided` of a compaction: `(index in the kept tail, replacement text)`.
    fn decode_elided(details: &serde_json::Value) -> Vec<(usize, String)> {
        details
            .get("elided")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| {
                        let at = usize::try_from(e.get("at")?.as_u64()?).ok()?;
                        Some((at, e.get("text")?.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn prefix(&self) -> Option<&FrozenPrefix> {
        self.prefix.as_ref()
    }
    pub fn wire(&self) -> &[WireMsg] {
        &self.wire
    }
    /// The wire as a shared handle, so a request can hold it while the session state is used
    /// elsewhere, without copying the messages. A later `push` or rebase leaves a held handle
    /// unchanged (copy on write).
    pub fn wire_shared(&self) -> Arc<Vec<WireMsg>> {
        Arc::clone(&self.wire)
    }
    /// Append a message; returns its index. Never changes existing messages.
    pub fn push(&mut self, m: WireMsg) -> usize {
        self.push_from(m, None)
    }
    /// Replace the wire by `head`. `why` must be one of `oxa_proto::rebase_why`; anything else
    /// panics (a bug). Logs a [`RebaseLog`] and zeroes `expected_cache`.
    pub fn rebase(&mut self, head: Vec<WireMsg>, why: &'static str) {
        let origins = vec![None; head.len()];
        self.install(head, origins, why);
    }
    /// Restore the wire of a destination projected from persisted session/tree entries.
    /// Navigation is not a rewrite of the outgoing conversation: retain the destination's
    /// original opaque carriers, including invalidation already performed by its fold.
    /// Callers must use `project` over stored entries, never a hook-supplied wire. This does
    /// not authenticate, rebind or re-sign replay; provider validation remains authoritative.
    /// As with navigation's previous `rebase`, the current frozen prefix stays in force.
    pub fn restore_persisted(&mut self, destination: Transcript) {
        let wire = Arc::unwrap_or_clone(destination.wire);
        let origins = vec![None; wire.len()];
        self.install_prepared(wire, origins, rebase_why::LEAF_MOVE);
    }

    /// Refuse a compaction cut inside a tool exchange or retaining an unfinished batch.
    pub fn validate_compaction_cut(&self, cut: usize) -> Result<(), oxa_proto::OxaError> {
        let cut = cut.min(self.wire.len());
        closed_tools(&self.wire[..cut])?;
        closed_tools(&self.wire[cut..])
    }

    pub(crate) fn validate_compaction(&self, body: &EntryBody) -> Result<(), oxa_proto::OxaError> {
        if let EntryBody::Compaction {
            first_kept, details, ..
        } = body
        {
            let cut = self
                .origins
                .iter()
                .position(|o| o.as_deref() == Some(first_kept))
                .unwrap_or(self.wire.len());
            self.validate_compaction_cut(cut)?;
            if first_kept.is_empty() {
                if let Some(kept) = Self::decode_kept(details) {
                    closed_tools(&kept)?;
                }
            }
        }
        Ok(())
    }

    /// Retain only existing authority whose complete visible prefix is unchanged.
    /// Never accept a replacement carrier supplied by a rebase or hook.
    pub fn prepare_rebase(&self, head: &mut [WireMsg]) {
        let mut unchanged = true;
        for (i, message) in head.iter_mut().enumerate() {
            let old = self.wire.get(i);
            unchanged &= old.is_some_and(|old| {
                old.role == message.role
                    && old.content == message.content
                    && old.reasoning == message.reasoning
                    && old.tool_calls == message.tool_calls
                    && old.tool_call_id == message.tool_call_id
            });
            message.provider_history = old
                .filter(|_| unchanged)
                .and_then(|old| old.provider_history.clone());
        }
    }

    pub fn chain(&self) -> [u8; 32] {
        self.chain
    }
    /// Record the usage of the request that just completed over the current wire (called after
    /// the reply was pushed).
    ///
    /// F1: the engine never feeds the last generated token (`tokens_cached = prompt +
    /// completion - 1`), so a perfect continuation reports `prompt + completion - 1` cached
    /// tokens; an H6 prefill (`completion == 0`) leaves exactly `prompt`.
    pub fn set_usage(&mut self, u: &Usage) {
        if u.unreported {
            // The reply carried no usage: 0 is not a measurement. Keep the context baseline where
            // it was last measured, so `context()` and `usage_wire_len()` stay conservative and
            // the size estimate keeps growing with the appended messages instead of collapsing to
            // zero and hiding the need for compaction. Only the cache stops expecting a
            // continuation (`expected_cache() == 0`).
            self.expected = 0;
            self.usage_len.get_or_insert(0);
            return;
        }
        self.usage = Some(*u);
        self.usage_len = Some(self.wire.len());
        self.expected = u.prompt.saturating_add(u.completion.saturating_sub(1));
        let n = self.wire.len();
        if u.completion > 0 && n >= 2 && self.wire[n - 2].role == oxa_proto::Role::User {
            self.turn_base = u.prompt;
        }
    }
    /// B6: `prompt` of the request that answered the last user message (the first assistant
    /// turn after it starts right after those tokens); 0 when unknown (after a rebase). A
    /// template that drops the reasoning of earlier turns at the next user message re-renders
    /// the history from there.
    pub fn turn_base(&self) -> u32 {
        self.turn_base
    }
    /// Context size in tokens after the last reply: `prompt + completion` of the last usage.
    /// A rebase drops the usage (the size of the new head is unknown until the next reply), so
    /// this is 0 after a rebase until the next `set_usage`.
    pub fn context(&self) -> u32 {
        self.usage.map_or(0, |u| u.prompt.saturating_add(u.completion))
    }
    /// L5: wire length at the last measurement, or zero when the only replies were unreported.
    /// The messages from this index onward need an estimate.
    pub fn usage_wire_len(&self) -> Option<usize> {
        self.usage_len
    }
    pub fn expected_cache(&self) -> u32 {
        self.expected
    }
    pub fn rebases(&self) -> &[RebaseLog] {
        &self.rebases
    }
    /// Entry id that produced wire message `index`.
    pub fn origin(&self, index: usize) -> Option<&str> {
        self.origins.get(index).and_then(|o| o.as_deref())
    }

    /// Append one message produced by entry `origin`; extends the chain.
    fn push_from(&mut self, m: WireMsg, origin: Option<String>) -> usize {
        let idx = self.wire.len();
        self.chain = chain_step(&self.chain, &m);
        Arc::make_mut(&mut self.wire).push(m);
        self.origins.push(origin);
        idx
    }

    /// Replace the wire (and its origins) by a head, recompute the chain, drop the usage and
    /// log the rebase. The only place the wire may shrink or change.
    fn install(&mut self, wire: Vec<WireMsg>, origins: Vec<Option<String>>, why: &'static str) {
        self.install_head(wire, origins, why, true);
    }
    fn install_head(
        &mut self,
        mut wire: Vec<WireMsg>,
        origins: Vec<Option<String>>,
        why: &'static str,
        same_prefix: bool,
    ) {
        if same_prefix {
            self.prepare_rebase(&mut wire);
        } else {
            for message in &mut wire {
                message.provider_history = None;
            }
        }
        self.install_prepared(wire, origins, why);
    }
    fn install_prepared(&mut self, wire: Vec<WireMsg>, origins: Vec<Option<String>>, why: &'static str) {
        assert!(rebase_why::ALL.contains(&why), "unknown rebase cause: {why:?}");
        let before = self.wire.len();
        self.wire = Arc::new(wire);
        self.origins = origins;
        self.chain = chain_of(&self.wire);
        self.usage = None;
        self.usage_len = None;
        self.expected = 0;
        self.turn_base = 0;
        self.rebases.push(RebaseLog {
            why,
            before,
            after: self.wire.len(),
            chain: self.chain,
        });
    }
}

/// One step of the chain: `sha256(prev || canonical bytes of m)`.
fn chain_step(prev: &[u8; 32], m: &WireMsg) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prev);
    h.update(m.to_json());
    h.finalize().into()
}

/// The chain of a whole wire, folded from an all-zero start.
fn chain_of(wire: &[WireMsg]) -> [u8; 32] {
    wire.iter().fold([0u8; 32], |prev, m| chain_step(&prev, m))
}

/// The user message text of an included `!cmd`, in pi's format (`bashExecutionToText`).
/// Public so the live `!cmd` path (oxa-core) pushes the same bytes the fold replays (W1).
pub fn bash_text(command: &str, output: &str, exit: Option<i32>) -> String {
    let mut text = format!("Ran `{command}`\n");
    if output.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str("```\n");
        text.push_str(output);
        text.push_str("\n```");
    }
    if let Some(code) = exit.filter(|c| *c != 0) {
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    text
}

/// Check both sides independently: no orphan/duplicate result, pending call or split batch.
fn closed_tools(wire: &[WireMsg]) -> Result<(), oxa_proto::OxaError> {
    use oxa_proto::Role;
    let mut pending = std::collections::BTreeSet::new();
    let invalid = || {
        oxa_proto::OxaError::new(
            oxa_proto::codes::INVALID,
            "Compaction requires closed tool-call/result boundaries.",
        )
    };
    for message in wire {
        if message.role == Role::Tool {
            if !message
                .tool_call_id
                .as_deref()
                .is_some_and(|id| pending.remove(id))
            {
                return Err(invalid());
            }
        } else {
            if !pending.is_empty() {
                return Err(invalid());
            }
            for call in &message.tool_calls {
                if call.id.is_empty() || !pending.insert(call.id.as_str()) {
                    return Err(invalid());
                }
            }
        }
    }
    if pending.is_empty() {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// A load reuses the ancestry index and the last validated compaction. Old journals with
/// duplicate ids or forward parents still get exact ancestry and cycle validation, but their
/// ancestry can change when more entries arrive, so those journals do not reuse a projection.
#[derive(Default)]
pub(crate) struct CompactionValidation {
    indices: Option<std::collections::HashMap<String, usize>>,
    checkpoint: Option<(usize, Transcript)>,
    unstable_ancestry: bool,
}

impl CompactionValidation {
    /// Keep the validated tip of an append path without retaining archived entry bodies.
    pub(crate) fn into_append_projection(self, entries: &[Entry]) -> Option<CompactionProjection> {
        let last = entries.last()?;
        let (index, head) = self.checkpoint?;
        (index + 1 == entries.len() && !self.unstable_ancestry).then(|| CompactionProjection {
            ids: self
                .indices
                .expect("a compaction checkpoint has an ancestry index"),
            tip: last.id.clone(),
            head,
        })
    }

    pub(crate) fn next(&mut self, entries: &[Entry], entry: &Entry) -> Result<(), oxa_proto::OxaError> {
        if matches!(entry.body, EntryBody::Compaction { .. }) {
            if self.indices.is_none() {
                self.indices = Some(std::collections::HashMap::with_capacity(entries.len()));
                for (index, old) in entries.iter().enumerate() {
                    self.record(index, old);
                }
            }
            let indices = self.indices.as_ref().expect("initialized on first compaction");
            let mut branch = Vec::new();
            let mut parent = entry.parent.as_deref();
            let mut transcript = loop {
                let Some(&index) = parent.and_then(|id| indices.get(id)) else {
                    break Transcript::default();
                };
                if let Some((tip, checkpoint)) = &self.checkpoint {
                    if index == *tip {
                        break checkpoint.clone();
                    }
                }
                if branch.len() >= entries.len() {
                    return Err(oxa_proto::OxaError::new(
                        oxa_proto::codes::INVALID,
                        "Cyclic compaction ancestry.",
                    ));
                }
                let parent_entry = &entries[index];
                branch.push(parent_entry);
                parent = parent_entry.parent.as_deref();
            };
            for e in branch.into_iter().rev() {
                transcript.apply(e);
            }
            transcript.validate_compaction(&entry.body)?;
            if !self.unstable_ancestry {
                transcript.apply(entry);
                // The audit log remains in the session and is irrelevant to validating a cut.
                transcript.rebases.clear();
                self.checkpoint = Some((entries.len(), transcript));
            }
        }
        self.record(entries.len(), entry);
        Ok(())
    }

    fn record(&mut self, index: usize, entry: &Entry) {
        let Some(indices) = &mut self.indices else { return };
        let forward = entry.parent.as_ref().is_some_and(|id| !indices.contains_key(id));
        if indices.insert(entry.id.clone(), index).is_some() || forward {
            self.unstable_ancestry = true;
            self.checkpoint = None;
        }
    }
}

#[derive(Debug)]
pub(crate) struct CompactionProjection {
    ids: std::collections::HashMap<String, usize>,
    tip: String,
    head: Transcript,
}

impl CompactionProjection {
    /// Accept only a linear continuation with unique ids. Branches and legacy ancestry use
    /// the full journal validator.
    pub(crate) fn advance(
        &mut self,
        tail: &[Entry],
        appended: &[Entry],
    ) -> Result<bool, oxa_proto::OxaError> {
        let mut tip = self.tip.as_str();
        let mut ids = std::collections::HashSet::new();
        for entry in tail.iter().chain(appended) {
            if entry.parent.as_deref() != Some(tip)
                || self.ids.contains_key(&entry.id)
                || !ids.insert(entry.id.as_str())
            {
                return Ok(false);
            }
            tip = &entry.id;
        }
        for entry in tail.iter().chain(appended) {
            if matches!(entry.body, EntryBody::Compaction { .. }) {
                self.head.validate_compaction(&entry.body)?;
            }
            self.head.apply(entry);
            self.ids.insert(entry.id.clone(), self.ids.len());
        }
        if let Some(last) = appended.last().or_else(|| tail.last()) {
            self.tip.clone_from(&last.id);
        }
        self.head.rebases.clear();
        Ok(true)
    }
}

/// Validate a single new compaction in stores that already have its entries in memory.
pub(crate) fn validate_append(entries: &[Entry], entry: &Entry) -> Result<(), oxa_proto::OxaError> {
    CompactionValidation::default().next(entries, entry)
}
