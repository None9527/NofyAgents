//! Owns the live logical state without exposing a mutable sealed prefix.
//! Whole-state compatibility operations are conservative: any arbitrary
//! mutable borrow drops the native receipt before returning the SDK value.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use crate::context_policy::history_segments::{NativeHistorySeal, NativeHistoryWrite};
use crate::{Message, RunState};
use crate::{
    ToolCall,
    state::{
        DeterministicToolFailure, DirectResultIntent, DirectResultReceipt, ModelDiscardProgress,
    },
};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::{Deref, DerefMut},
    sync::Arc,
};

pub(super) struct LiveState {
    state: Arc<RunState>,
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    seal: Option<NativeHistorySeal>,
}
impl From<RunState> for LiveState {
    fn from(state: RunState) -> Self {
        Self {
            state: Arc::new(state),
            #[cfg(any(feature = "sqlite", feature = "network-storage"))]
            seal: None,
        }
    }
}
impl Deref for LiveState {
    type Target = RunState;
    fn deref(&self) -> &RunState {
        &self.state
    }
}
impl DerefMut for LiveState {
    fn deref_mut(&mut self) -> &mut RunState {
        self.invalidate();
        Arc::make_mut(&mut self.state)
    }
}
macro_rules! metadata_access {
    ($($name:ident, $field:ident : $ty:ty;)*) => {
        $(pub(super) fn $name(&mut self) -> &mut $ty { &mut Arc::make_mut(&mut self.state).$field })*
    };
}
impl LiveState {
    fn invalidate(&mut self) {
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        {
            self.seal = None;
        }
    }
    pub(super) fn into_public(self) -> RunState {
        Arc::unwrap_or_clone(self.state)
    }
    /// An admitted tool borrows the exact immutable state. Ordinary tools
    /// release it before the next mutation; retained evidence/child contexts
    /// keep the original while the parent makes its first divergent write.
    pub(super) fn freeze_tool_state(&self) -> Arc<RunState> {
        Arc::clone(&self.state)
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(super) fn frozen_history_source(&self) -> Option<crate::context::FrozenToolHistorySource> {
        self.seal
            .clone()
            .map(|seal| crate::context::FrozenToolHistorySource {
                seal,
                state: Arc::downgrade(&self.state),
            })
    }
    pub(super) fn projected_messages(&self) -> Result<Vec<Message>, crate::Error> {
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        if let Some(seal) = &self.seal {
            return crate::context_policy::projected_messages_sealed(self, seal);
        }
        crate::context_policy::projected_messages(self)
    }
    pub(super) fn append(&mut self, message: Message) {
        Arc::make_mut(&mut self.state).messages.push(message);
    }
    pub(super) fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        Arc::make_mut(&mut self.state).messages.extend(messages);
    }
    pub(super) fn replace_history(&mut self, messages: Vec<Message>) {
        self.invalidate();
        Arc::make_mut(&mut self.state).messages = messages;
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(super) fn prepare_write(
        &mut self,
        key: &str,
        expected: Option<u64>,
        revision: u64,
        composition: &str,
        epoch: Option<crate::state::CheckpointEpoch>,
    ) -> Result<NativeHistoryWrite, crate::Error> {
        use crate::Checkpoint;
        if let Some(seal) = self.seal.take() {
            let epoch = epoch.as_ref().ok_or_else(|| {
                crate::Error::Checkpoint("native history store authority missing".into())
            })?;
            seal.validate_binding(key, expected, composition, epoch)?;
            let state = self.snapshot_tail(seal.end())?;
            NativeHistoryWrite::delta(
                seal,
                &self.state,
                Checkpoint {
                    version: 1,
                    revision,
                    composition: composition.into(),
                    state,
                },
            )
        } else {
            Ok(NativeHistoryWrite::full(Checkpoint {
                version: 1,
                revision,
                composition: composition.into(),
                state: self.state.as_ref().clone(),
            }))
        }
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(super) fn install_seal(&mut self, seal: Option<NativeHistorySeal>) {
        self.seal = seal;
    }
    // Tail-clone without cloning the sealed messages. The logical transcript
    // never escapes during detachment; no async work occurs before restore.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(super) fn snapshot_tail(&mut self, start: usize) -> Result<RunState, crate::Error> {
        if start > self.state.messages.len() {
            return Err(crate::Error::Checkpoint(
                "history tail out of bounds".into(),
            ));
        }
        struct Detached<'a> {
            state: &'a mut RunState,
            messages: Vec<Message>,
        }
        impl Drop for Detached<'_> {
            fn drop(&mut self) {
                self.state.messages = std::mem::take(&mut self.messages);
            }
        }
        let state = Arc::make_mut(&mut self.state);
        let messages = std::mem::take(&mut state.messages);
        let detached = Detached { state, messages };
        let mut tail = detached.state.clone();
        tail.messages = detached
            .messages
            .get(start..)
            .ok_or_else(|| crate::Error::Checkpoint("history tail out of bounds".into()))?
            .to_vec();
        Ok(tail)
    }
    pub(super) fn finish_user_command(
        &mut self,
        call_id: &str,
        is_error: bool,
    ) -> Result<(), crate::Error> {
        let state = Arc::make_mut(&mut self.state);
        crate::mailbox::finish_user_command(
            &state.messages,
            &mut state.input_progress,
            &mut state.hook_progress,
            call_id,
            is_error,
        )
    }
    pub(super) fn record_tool_evidence(
        &mut self,
        scope: &crate::events::EventScope,
        composition: &str,
        operation_id: &str,
        call: &ToolCall,
        revision: u64,
    ) -> Result<(), crate::Error> {
        let state = Arc::make_mut(&mut self.state);
        crate::task_evidence::CommittedToolEvidence::record(
            &state.messages,
            &mut state.committed_tool_evidence,
            scope,
            composition,
            operation_id,
            call,
            revision,
        )
    }
    pub(super) fn recipe_output_parts(&mut self) -> (&str, &mut crate::recipe::RecipeProgress) {
        let state = Arc::make_mut(&mut self.state);
        (&state.output, &mut state.recipe_progress)
    }
    metadata_access! {
        agent_message_cursor_mut, agent_message_cursor: u64;
        input_progress_mut, input_progress: crate::mailbox::InputProgress;
        recipe_progress_mut, recipe_progress: crate::recipe::RecipeProgress;
        pending_model_mut, pending_model: Option<crate::model::PendingModel>;
        last_model_discard_mut, last_model_discard: Option<ModelDiscardProgress>;
        model_sequence_mut, model_sequence: u64;
        control_sequence_mut, control_sequence: u64;
        native_exchanges_mut, native_exchanges: Vec<crate::model::native_epoch::NativeExchangeBoundary>;
        native_epoch_projections_mut, native_epoch_projections: Vec<crate::context_policy::NativeEpochProjection>;
        native_scope_proofs_mut, native_scope_proofs: Vec<crate::context_policy::PreparedNativeEpoch>;
        historical_context_scopes_mut, historical_context_scopes: Vec<crate::context_policy::HistoricalContextScope>;
        native_epoch_handoff_mut, native_epoch_handoff: Option<crate::context_policy::NativeEpochHandoff>;
        steps_mut, steps: usize;
        input_tokens_mut, input_tokens: u64;
        output_tokens_mut, output_tokens: u64;
        pending_tools_mut, pending_tools: VecDeque<ToolCall>;
        deterministic_tool_failures_mut, deterministic_tool_failures: VecDeque<DeterministicToolFailure>;
        direct_result_intent_mut, direct_result_intent: Option<DirectResultIntent>;
        direct_result_mut, direct_result: Option<DirectResultReceipt>;
        malformed_tool_calls_mut, malformed_tool_calls: BTreeMap<String, crate::model::ToolCallParseError>;
        in_flight_mut, in_flight: Option<ToolCall>;
        complete_mut, complete: bool;
        output_mut, output: String;
        completion_info_mut, completion_info: crate::CompletionInfo;
        hook_progress_mut, hook_progress: crate::hooks::progress::HookProgress;
        context_progress_mut, context_progress: crate::context_policy::ContextProgress;
    }
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
mod tests;

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) use tests::assert_retired_media_delta;
