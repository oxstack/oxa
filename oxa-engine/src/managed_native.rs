//! Native provider codecs over the host's private HTTP transport. The host owns upstream I/O.
use hmac::{Hmac, Mac};
use oxa_proto::{codes, AssistantTurn, ChatRequest, OxaError, ProviderHistory, Role, Value, WireMsg};
use oxc_gateway::{anthropic_request, anthropic_stream, openai};
use sha2::{Digest, Sha256};
use std::sync::Arc;

type Signature = Hmac<Sha256>;

#[derive(Clone, Copy)]
enum Wire {
    Messages,
    Responses,
}

#[derive(Clone)]
pub struct ManagedNative {
    wire: Wire,
    model: String,
    // Derived by the host from the provider account, session and route. The provider
    // credential is never given to the runner, and the derived key is never sent upstream.
    key: [u8; 32],
}

impl std::fmt::Debug for ManagedNative {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagedNative([private])")
    }
}

impl ManagedNative {
    pub fn new(wire: &str, model: String, key: [u8; 32]) -> Result<Self, OxaError> {
        let wire = match wire {
            "anthropic_messages" => Wire::Messages,
            "responses" => Wire::Responses,
            _ => return Err(OxaError::new(codes::INVALID, "invalid managed native endpoint")),
        };
        Ok(Self { wire, model, key })
    }

    pub(crate) fn path(&self) -> &'static str {
        match self.wire {
            Wire::Messages => "/v1/messages",
            Wire::Responses => "/v1/responses",
        }
    }

    pub(crate) fn request(&self, request: &ChatRequest, chat: &[u8]) -> Result<(Vec<u8>, Sha256), OxaError> {
        let mut payload: Value = serde_json::from_slice(chat)
            .map_err(|_| OxaError::new(codes::INVALID, "invalid native request"))?;
        if matches!(self.wire, Wire::Responses) && !request.hints.session.is_empty() {
            payload["prompt_cache_key"] =
                Value::String(prompt_cache_key(&request.prefix.sha256, request.hints.session));
        }
        if matches!(self.wire, Wire::Messages) && request.extended_cache_ttl {
            payload["cache_ttl"] = Value::String("1h".to_string());
        }
        let mismatch = || {
            OxaError::new(
                codes::INVALID,
                "saved provider history does not match this route or prompt",
            )
        };
        let scope = self.scope();
        let mut visible = Sha256::new();
        let mut scratch = Vec::new();
        visible.update(request.prefix.sha256);
        for message in request.messages {
            append(&mut visible, message, &mut scratch);
            if let Some(history) = message.provider_history.as_ref() {
                if scope != *history.scope() {
                    return Err(mismatch());
                }
                self.sign(&visible, history.items())
                    .and_then(|mac| mac.verify_slice(history.prefix()).ok())
                    .ok_or_else(mismatch)?;
            }
        }
        let restore = |index: usize| {
            index
                .checked_sub(1)
                .and_then(|index| request.messages.get(index))
                .and_then(|message| message.provider_history.as_ref())
                .map(|history| history.items().to_vec())
        };
        let maximum = Some(u64::from(request.max_tokens));
        let native = match self.wire {
            Wire::Messages => {
                anthropic_request::translate_with_blocks(&payload, &self.model, maximum, restore)
                    .map_err(|error| error.param)
            }
            Wire::Responses => {
                let replay: Vec<_> = request
                    .messages
                    .iter()
                    .enumerate()
                    .filter(|(_, message)| message.role == Role::Assistant)
                    .map(|(index, _)| restore(index + 1).map(openai::request::ReplayItems::new))
                    .collect();
                openai::request::translate(
                    &payload,
                    &self.model,
                    maximum,
                    openai::request::Mode::Api,
                    &replay,
                )
                .map_err(|error| error.param)
            }
        }
        .map_err(|field| OxaError::new(codes::INVALID, format!("invalid native request field {field}")))?;
        // The local relay authenticates and resolves the alias to the upstream model again.
        let mut native = native;
        native["model"] = Value::String(request.model.to_owned());
        Ok((serde_json::to_vec(&native).expect("JSON value"), visible))
    }

    pub(crate) fn stream(&self, model: &str) -> NativeStream {
        match self.wire {
            Wire::Messages => NativeStream::Messages(anthropic_stream::Stream::new(model, 0, true)),
            Wire::Responses => NativeStream::Responses(openai::stream::Stream::new(model, 0, true)),
        }
    }

    pub(crate) fn remember(
        &self,
        mut visible: Sha256,
        turn: &mut AssistantTurn,
        items: Vec<Value>,
    ) -> Result<(), OxaError> {
        if items.is_empty() {
            return Ok(());
        }
        let invalid = || OxaError::new(codes::STREAM_BROKEN, "invalid native provider history");
        append(&mut visible, &turn.msg, &mut Vec::new());
        // Validate bounded provider output before authentication.
        let items: Arc<[Value]> = items.into();
        let scope = self.scope();
        let signature = self
            .sign(&visible, &items)
            .ok_or_else(invalid)?
            .finalize()
            .into_bytes()
            .into();
        turn.msg.provider_history =
            Some(ProviderHistory::from_shared_items(scope, signature, items).map_err(|_| invalid())?);
        Ok(())
    }

    fn scope(&self) -> [u8; 32] {
        let mut mac = Signature::new_from_slice(&self.key).expect("HMAC accepts any key length");
        mac.update(b"oxa-host-provider-scope-v1");
        mac.finalize().into_bytes().into()
    }

    fn sign(&self, visible: &Sha256, items: &[Value]) -> Option<Signature> {
        let mut mac = Signature::new_from_slice(&self.key).expect("HMAC accepts any key length");
        mac.update(b"oxa-host-provider-history-v1");
        mac.update(&visible.clone().finalize());
        // A bounded stream event and the private ProviderHistory codec both cap these items.
        mac.update(&serde_json::to_vec(items).ok()?);
        Some(mac)
    }
}

fn prompt_cache_key(prefix_sha256: &[u8; 32], session: &str) -> String {
    // Share cache affinity between a parent session and its forked subagent children (`<id>.s<n>`).
    let affinity = session_cache_affinity(session);
    let mut hash = Sha256::new();
    hash.update(b"oxa-prompt-cache-key-v1\0");
    hash.update(prefix_sha256);
    hash.update(affinity.as_bytes());
    let digest = hash.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn session_cache_affinity(session: &str) -> &str {
    match session.rsplit_once(".s") {
        Some((parent, suffix))
            if !parent.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            parent
        }
        _ => session,
    }
}

fn append(visible: &mut Sha256, message: &WireMsg, scratch: &mut Vec<u8>) {
    scratch.clear();
    message.write_json(scratch);
    visible.update((scratch.len() as u64).to_be_bytes());
    visible.update(scratch);
}

pub(crate) enum NativeStream {
    Messages(anthropic_stream::Stream),
    Responses(openai::stream::Stream),
}

impl NativeStream {
    pub(crate) fn event(&mut self, data: &str) -> Result<(Vec<Value>, bool), OxaError> {
        let value: Value = serde_json::from_str(data).map_err(|_| invalid_stream())?;
        match self {
            Self::Messages(stream) => Ok((
                stream.event(&value).map_err(|_| invalid_stream())?,
                value["type"] == "message_stop",
            )),
            Self::Responses(stream) => {
                if openai::stream::quota_exhausted(&value) {
                    return Err(crate::info::provider_quota_exhausted(
                        "check the API account's credits and spending limits",
                    ));
                }
                Ok((
                    stream.event(&value),
                    matches!(
                        value["type"].as_str(),
                        Some("response.completed" | "response.incomplete")
                    ),
                ))
            }
        }
    }

    pub(crate) fn finish(self) -> Result<Vec<Value>, OxaError> {
        match self {
            Self::Messages(stream) => Ok(stream.finish().map_err(|_| invalid_stream())?.native_blocks),
            Self::Responses(stream) => {
                let turn = stream.finish();
                if turn.failed {
                    return Err(invalid_stream());
                }
                if turn.has_unemitted_calls() {
                    return Ok(Vec::new());
                }
                Ok(turn.native_blocks)
            }
        }
    }
}

fn invalid_stream() -> OxaError {
    OxaError::new(codes::STREAM_BROKEN, "invalid native provider stream")
}
