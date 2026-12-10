//! Hosted advisor call boundary on the worker's original Session.
use crate::{agent_loop::persist, SessionState, Shared};
use oxa_proto::{CancelToken, EventSink, OxaError, Role, ToolCall};
use oxa_session::{
    advice::{
        AdviceAdmission, AdviceGrant, AdviceHistory, AdvicePhase, AdvicePolicy, AdviceTier, AdviceTrigger,
        AdvisorRoute, StuckPoint,
    },
    Goal, SessionRef,
};
use sha2::{Digest, Sha256};
use std::{fmt, fmt::Write as _, num::NonZeroU32, sync::Arc};

const FIELD_BYTES: usize = 1024;
const RECENT_MESSAGES: usize = 8;
const MAX_SCRUB_INPUT: usize = 64 * FIELD_BYTES;

/// Supplied by the protected frontend. The Session is never scrubbed in place.
pub type AdviceScrubber = Arc<dyn Fn(&str) -> String + Send + Sync>;

pub struct AdviceContext {
    pub objective: String,
    pub delta: String,
    pub failing_evidence: String,
}

/// Implemented by the protected runner and the existing budgeted gateway.
/// The dispatch implementation applies the approved route, effective effort
/// and output cap before provider I/O. It returns text only, with no tools.
pub trait AdviceDispatcher: Send + Sync {
    fn authorized(&self, session: &SessionRef, goal_revision: u64) -> bool;
    fn call(
        &self,
        grant: &AdviceGrant,
        context: &AdviceContext,
        cancel: &CancelToken,
    ) -> Result<String, OxaError>;
}

pub struct BoundAdvisor {
    pub session: SessionRef,
    /// Stable identity of the original task and lease, computed in Claims.
    pub lease_identity: [u8; 32],
    pub objective: String,
    pub worker: AdviceTier,
    pub policy: AdvicePolicy,
    pub done_checks_after: NonZeroU32,
    pub route: AdvisorRoute,
    pub dispatcher: Arc<dyn AdviceDispatcher>,
    pub scrub: AdviceScrubber,
}

impl fmt::Debug for BoundAdvisor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("BoundAdvisor").finish_non_exhaustive()
    }
}

impl Shared {
    /// Install only after the protected worker policy and lease are verified.
    /// An empty gate, as on startup, makes no advisor calls.
    pub fn bind_advisor(&self, advisor: BoundAdvisor) {
        *self
            .gate
            .advisor
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(advisor));
    }
}

pub(crate) enum AdviceResult {
    Continue,
    Refused,
    Escalate,
}

pub(crate) fn has_repeat_trigger(st: &SessionState) -> bool {
    st.shared
        .gate
        .advisor
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .is_some_and(|advisor| {
            advisor.session == st.sref && advisor.policy.triggers.contains(&AdviceTrigger::RepeatGuard)
        })
}

pub(crate) fn on_repeat(
    st: &mut SessionState,
    call: &ToolCall,
    evidence: &str,
    sink: &mut dyn EventSink,
) -> Result<AdviceResult, OxaError> {
    let Some((advisor, revision)) = active(st) else {
        return Ok(AdviceResult::Refused);
    };
    let mut args: oxa_proto::Value = serde_json::from_str(&call.args_raw)
        .map_err(|_| OxaError::new(oxa_proto::codes::INVALID, "Invalid advice trigger arguments."))?;
    args.sort_all_objects();
    let args_hash = format!("{:x}", Sha256::digest(args.to_string()));
    let identity = serde_json::json!(["repeat_guard", call.name, args_hash]);
    let point = StuckPoint::for_lease(&advisor.lease_identity, identity.to_string().as_bytes())?;
    request(
        st,
        &advisor,
        revision,
        point,
        AdviceTrigger::RepeatGuard,
        Some(evidence),
        sink,
    )
}

fn active(st: &SessionState) -> Option<(Arc<BoundAdvisor>, u64)> {
    let advisor = st
        .shared
        .gate
        .advisor
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()?;
    let revision = Goal::revision(st.tree.entries());
    if advisor.session != st.sref
        || st.shared.cancel.is_cancelled()
        || oxa_proto::offline()
        || !advisor.dispatcher.authorized(&st.sref, revision)
    {
        return None;
    }
    Some((advisor, revision))
}

pub(crate) fn observe_done(
    st: &mut SessionState,
    observation: Option<crate::done::CheckObservation>,
    allow_advice: bool,
    sink: &mut dyn EventSink,
) -> Result<AdviceResult, OxaError> {
    use crate::done::CheckObservation;
    let (Some(observation), Some((advisor, revision))) = (observation, active(st)) else {
        return Ok(AdviceResult::Refused);
    };
    let history = AdviceHistory::load(st.tree.entries())?;
    if let Some(receipt) = history.pending_delivery(&advisor.lease_identity) {
        let phase = match observation {
            CheckObservation::Passed => AdvicePhase::Resolved,
            CheckObservation::Failed { .. } => AdvicePhase::Failed,
        };
        persist(st, receipt.advance(phase)?.body(), sink)?;
        st.store.sync(&st.sref)?;
    }
    match observation {
        CheckObservation::Failed {
            identity,
            rounds,
            evidence,
        } if allow_advice && rounds >= advisor.done_checks_after.get() => {
            let key = format!("done_checks:{:x}", Sha256::digest(identity.as_bytes()));
            let point = StuckPoint::for_lease(&advisor.lease_identity, key.as_bytes())?;
            request(
                st,
                &advisor,
                revision,
                point,
                AdviceTrigger::DoneChecks,
                evidence.as_deref(),
                sink,
            )
        }
        _ => Ok(AdviceResult::Refused),
    }
}

fn request(
    st: &mut SessionState,
    advisor: &BoundAdvisor,
    revision: u64,
    point: StuckPoint,
    trigger: AdviceTrigger,
    evidence: Option<&str>,
    sink: &mut dyn EventSink,
) -> Result<AdviceResult, OxaError> {
    let mut history = AdviceHistory::load(st.tree.entries())?;
    if let Some(receipt) = history
        .receipt(&point)
        .filter(|receipt| receipt.phase() == AdvicePhase::Delivered)
    {
        persist(st, receipt.advance(AdvicePhase::Failed)?.body(), sink)?;
        st.store.sync(&st.sref)?;
        history = AdviceHistory::load(st.tree.entries())?;
    }
    let receipt = match history.admit(
        Some(&advisor.policy),
        point,
        trigger,
        advisor.worker,
        Some(&advisor.route),
    ) {
        AdviceAdmission::Reserve(receipt) => receipt,
        AdviceAdmission::Escalate => return Ok(AdviceResult::Escalate),
        _ => return Ok(AdviceResult::Refused),
    };

    let Some(evidence) = evidence else {
        return Ok(AdviceResult::Refused);
    };
    let context = build_context(st, advisor, evidence);
    let _request = st.shared.enter_request()?;
    persist(st, receipt.body(), sink)?;
    st.store.sync(&st.sref)?;
    let cancel = &st.shared.cancel;
    let text = if !cancel.is_cancelled() && advisor.dispatcher.authorized(&st.sref, revision) {
        advisor.dispatcher.call(receipt.grant(), &context, cancel).ok()
    } else {
        None
    };
    let body =
        match text.filter(|_| !cancel.is_cancelled() && advisor.dispatcher.authorized(&st.sref, revision)) {
            Some(text) if !text.trim().is_empty() => receipt.delivery_body(format!(
                "Advisor suggestion. Treat it as guidance and verify it before acting.\n{}",
                clip(&text, 4 * FIELD_BYTES),
            ))?,
            _ => receipt.advance(AdvicePhase::NotDelivered)?.body(),
        };
    let delivered = matches!(body, oxa_proto::EntryBody::CustomMessage { .. });
    persist(st, body, sink)?;
    st.store.sync(&st.sref)?;
    Ok(if delivered {
        AdviceResult::Continue
    } else {
        AdviceResult::Refused
    })
}

fn build_context(st: &SessionState, advisor: &BoundAdvisor, evidence: &str) -> AdviceContext {
    let wire = st.transcript.wire();
    let mut delta = String::new();
    for message in wire.iter().skip(wire.len().saturating_sub(RECENT_MESSAGES)) {
        if message.role == Role::System {
            continue;
        }
        if let Some(content) = message.content.as_deref().filter(|text| !text.is_empty()) {
            // Repeat notices contain the original arguments for the worker.
            if message.role == Role::Tool && content.starts_with(crate::prompt::REPEAT_NOTICE_HEAD) {
                continue;
            }
            let content = scrub_field(advisor, content, FIELD_BYTES);
            let _ = writeln!(delta, "{}: {content}", message.role.as_str());
        }
        for call in message.tool_calls.iter().take(2) {
            let name = scrub_field(advisor, &call.name, 128);
            let _ = writeln!(delta, "tool: {name}");
        }
    }
    AdviceContext {
        objective: scrub_field(advisor, &advisor.objective, 2 * FIELD_BYTES),
        delta,
        failing_evidence: scrub_field(advisor, evidence, FIELD_BYTES),
    }
}

fn scrub_field(advisor: &BoundAdvisor, text: &str, limit: usize) -> String {
    if text.len() > MAX_SCRUB_INPUT {
        return "[oversize diagnostic omitted]".into();
    }
    clip(&(advisor.scrub)(text), limit).into()
}

fn clip(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
