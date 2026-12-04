//! Sparse writer state over the last immutable reader view.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map};
use std::mem::size_of;
use std::sync::Arc;

use hya_native_v3_wire::domain::{
    Envelope, Event, MessageId, MessageProjection, PartId, PartProjection, Projection,
    ProjectionExtensionState, ProjectionReducerRegistry, SessionProjection,
};

use crate::projection_size::{self, btree_storage, message_bytes, vec_storage};

pub(super) struct Overlay {
    // The canonical reducer sees the session metadata and at most one message.
    scratch: Projection,
    scratch_bytes: usize,
    deleted_extensions: BTreeSet<String>,
    messages: BTreeMap<MessageId, MessageProjection>,
    message_heap: usize,
    appended: Vec<MessageId>,
    order: Option<TranscriptOrder>,
    revert_files_in_base: bool,
}

#[derive(Clone)]
struct TranscriptOrder {
    visible: Vec<MessageId>,
    hidden: Vec<MessageId>,
}

impl Clone for Overlay {
    fn clone(&self) -> Self {
        let scratch = Projection {
            session: self.scratch.session.clone(),
            extensions: self.scratch.extensions.clone(),
            last_seq: self.scratch.last_seq,
        };
        let messages = self.messages.clone();
        Self {
            scratch_bytes: projection_size::projection_bytes(&scratch),
            message_heap: messages.values().map(message_bytes).sum(),
            scratch,
            messages,
            deleted_extensions: self.deleted_extensions.clone(),
            appended: self.appended.clone(),
            order: self.order.clone(),
            revert_files_in_base: self.revert_files_in_base,
        }
    }
}

impl Overlay {
    pub(super) fn new(base: &Projection) -> Self {
        let scratch = metadata(base);
        Self {
            scratch_bytes: projection_size::projection_bytes(&scratch),
            scratch,
            deleted_extensions: BTreeSet::new(),
            messages: BTreeMap::new(),
            message_heap: 0,
            appended: Vec::new(),
            order: None,
            revert_files_in_base: base.session.revert.is_some(),
        }
    }

    pub(super) fn last_seq(&self) -> u64 {
        self.scratch.last_seq
    }

    pub(super) fn bytes(&self) -> usize {
        btree_storage::<String, ()>(self.deleted_extensions.len())
            + self
                .deleted_extensions
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + self.scratch_bytes
            + self.message_heap
            + vec_storage(&self.appended)
            + self.order.as_ref().map_or(0, |order| {
                vec_storage(&order.visible) + vec_storage(&order.hidden)
            })
            + btree_storage::<MessageId, MessageProjection>(self.messages.len())
            + size_of::<Self>()
            - size_of::<Projection>()
            - 2 * size_of::<usize>()
    }

    fn park_message(&mut self) {
        if let Some(row) = self.scratch.session.messages.pop() {
            let heap = message_bytes(&row);
            self.scratch_bytes -= heap;
            self.message_heap += heap;
            self.messages.insert(row.id, row);
        }
    }

    fn visible_count(&self, base: &Projection) -> usize {
        self.order
            .as_ref()
            .map_or(base.session.messages.len() + self.appended.len(), |order| {
                order.visible.len()
            })
    }

    fn visible_id(&self, base: &Projection, index: usize) -> MessageId {
        if let Some(order) = &self.order {
            return order.visible[index];
        }
        base.session.messages.get(index).map_or_else(
            || self.appended[index - base.session.messages.len()],
            |row| row.id,
        )
    }

    fn base_row(base: &Projection, id: MessageId) -> Option<&MessageProjection> {
        base.session
            .messages
            .iter()
            .rev()
            .chain(
                base.session
                    .revert
                    .iter()
                    .flat_map(|revert| revert.hidden.iter().rev()),
            )
            .find(|row| row.id == id)
    }

    fn select_message(&mut self, base: &Projection, id: MessageId) {
        if self.scratch.session.messages.last().map(|row| row.id) == Some(id) {
            return;
        }
        self.park_message();
        if self
            .order
            .as_ref()
            .is_some_and(|order| !order.visible.contains(&id))
        {
            return;
        }
        let old_capacity = vec_storage(&self.scratch.session.messages);
        let row = if let Some(row) = self.messages.remove(&id) {
            self.message_heap -= message_bytes(&row);
            Some(row)
        } else if self.order.is_some() {
            Self::base_row(base, id).cloned()
        } else {
            base.session
                .messages
                .iter()
                .rev()
                .find(|row| row.id == id)
                .cloned()
        };
        if let Some(row) = row {
            self.scratch_bytes += message_bytes(&row);
            self.scratch.session.messages.push(row);
        }
        self.scratch_bytes += vec_storage(&self.scratch.session.messages) - old_capacity;
    }

    fn order(&mut self, base: &Projection) -> &mut TranscriptOrder {
        self.order.get_or_insert_with(|| TranscriptOrder {
            visible: base
                .session
                .messages
                .iter()
                .map(|row| row.id)
                .chain(std::mem::take(&mut self.appended))
                .collect(),
            hidden: base
                .session
                .revert
                .iter()
                .filter(|_| self.revert_files_in_base)
                .flat_map(|revert| revert.hidden.iter().map(|row| row.id))
                .collect(),
        })
    }

    // These events change transcript order. Move IDs here and leave the
    // message payloads shared until a caller asks for a Projection.
    fn reorder(&mut self, base: &Projection, env: &Envelope) -> bool {
        match &env.event {
            Event::SessionReverted { message, files, .. } => {
                let order = self.order(base);
                if let Some(index) = order.visible.iter().position(|id| id == message) {
                    let mut hidden = order.visible.split_off(index);
                    hidden.append(&mut order.hidden);
                    order.hidden = hidden;
                    let mut merged = files.clone();
                    let previous = if self.revert_files_in_base {
                        base.session
                            .revert
                            .as_ref()
                            .unwrap_or_else(|| unreachable!("reader view owns the pending revert"))
                            .files
                            .clone()
                    } else {
                        self.scratch
                            .session
                            .revert
                            .take()
                            .map_or_else(Vec::new, |revert| revert.files)
                    };
                    for old in previous {
                        if let Some(file) = merged.iter_mut().find(|file| file.path == old.path) {
                            file.saved = old.saved;
                        } else {
                            merged.push(old);
                        }
                    }
                    self.revert_files_in_base = false;
                    self.scratch.session.revert =
                        Some(hya_native_v3_wire::domain::RevertProjection {
                            message: *message,
                            files: merged,
                            hidden: Vec::new(),
                        });
                    self.park_message();
                    self.scratch_bytes = projection_size::projection_bytes(&self.scratch);
                }
            }
            Event::SessionUnreverted { .. } => {
                let order = self.order(base);
                order.visible.append(&mut std::mem::take(&mut order.hidden));
                self.revert_files_in_base = false;
                self.scratch.session.revert = None;
                self.scratch_bytes = projection_size::projection_bytes(&self.scratch);
            }
            Event::ContextCompacted {
                message,
                to_message,
                step_cut,
                ..
            } => {
                self.park_message();
                let order = self.order(base);
                if let Some(marker) = order.visible.iter().position(|id| id == message) {
                    order.visible.remove(marker);
                    if let Some(cut) = step_cut {
                        self.select_message(base, *to_message);
                        if let Some(row) = self.scratch.session.messages.last_mut()
                            && let Some(index) = row
                                .parts
                                .iter()
                                .position(|part| part.id() == cut.through_part)
                        {
                            row.folded_parts = index + 1;
                        }
                    }
                    let order = self.order(base);
                    let boundary = if let Some(cut) = step_cut {
                        order.visible.iter().position(|id| *id == cut.kept_head)
                    } else {
                        order
                            .visible
                            .iter()
                            .position(|id| id == to_message)
                            .map(|index| index + 1)
                    };
                    order.visible.insert(
                        boundary.unwrap_or(marker.min(order.visible.len())),
                        *message,
                    );
                }
            }
            _ => return false,
        }
        self.scratch.last_seq = env.seq.0;
        true
    }

    fn load_bundle(&mut self, base: &Projection, bundle: &str) {
        if !self.deleted_extensions.contains(bundle)
            && !self.scratch.extensions.contains_key(bundle)
            && let Some((key, value)) = base.extensions.get_key_value(bundle)
        {
            let before = projection_size::bundle_bytes(&self.scratch, bundle);
            self.scratch.extensions.insert(key.clone(), value.clone());
            self.scratch_bytes += projection_size::bundle_bytes(&self.scratch, bundle) - before;
        }
    }

    pub(super) fn apply(
        &mut self,
        base: &Projection,
        env: &Envelope,
        reducers: &ProjectionReducerRegistry,
    ) -> bool {
        if self.reorder(base, env) {
            return true;
        }
        if let Event::Extension { bundle, .. } = &env.event {
            if let Some(reducer) = reducers.get(bundle) {
                let mut state = ExtensionState {
                    base,
                    overlay: self,
                };
                if reducer.fold_extension_sparse(&mut state, env) {
                    self.scratch.last_seq = env.seq.0;
                    return true;
                }
                return false;
            }
            self.load_bundle(base, bundle);
            self.deleted_extensions.remove(bundle);
        }
        if let Some(id) = projection_size::transcript_message(&env.event) {
            self.select_message(base, id);
            if self.scratch.session.messages.is_empty()
                && matches!(env.event, Event::MessageStarted { .. })
            {
                self.revert_files_in_base = false;
                if let Some(order) = &mut self.order {
                    for id in std::mem::take(&mut order.hidden) {
                        if let Some(row) = self.messages.remove(&id) {
                            self.message_heap -= message_bytes(&row);
                        }
                    }
                    order.visible.push(id);
                } else {
                    self.appended.push(id);
                }
            }
        }
        projection_size::apply(&mut self.scratch, &mut self.scratch_bytes, env, reducers);
        true
    }

    pub(super) fn materialize(mut self, base: Arc<Projection>) -> Projection {
        self.park_message();
        if let Some(order) = self.order.take() {
            return self.materialize_ordered(base, order);
        }
        let Projection {
            session,
            extensions,
            ..
        } = match Arc::try_unwrap(base) {
            Ok(base) => base,
            Err(base) => Projection {
                session: SessionProjection {
                    messages: base
                        .session
                        .messages
                        .iter()
                        .map(|row| self.messages.remove(&row.id).unwrap_or_else(|| row.clone()))
                        .collect(),
                    revert: self
                        .scratch
                        .session
                        .revert
                        .as_ref()
                        .and_then(|_| base.session.revert.clone()),
                    ..SessionProjection::default()
                },
                extensions: base
                    .extensions
                    .iter()
                    .filter(|(key, _)| {
                        !self.scratch.extensions.contains_key(*key)
                            && !self.deleted_extensions.contains(*key)
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                last_seq: 0,
            },
        };
        self.scratch.session.messages = session.messages;
        for row in &mut self.scratch.session.messages {
            if let Some(updated) = self.messages.remove(&row.id) {
                *row = updated;
            }
        }
        self.scratch
            .session
            .messages
            .extend(self.appended.into_iter().map(|id| {
                self.messages
                    .remove(&id)
                    .unwrap_or_else(|| unreachable!("new message is stored in the overlay"))
            }));
        if self.scratch.session.revert.is_some() {
            self.scratch.session.revert = session.revert;
        }
        let mut extensions = extensions;
        for key in &self.deleted_extensions {
            extensions.remove(key);
        }
        extensions.append(&mut self.scratch.extensions);
        self.scratch.extensions = extensions;
        self.scratch
    }
    fn materialize_ordered(mut self, base: Arc<Projection>, order: TranscriptOrder) -> Projection {
        let mut original = HashMap::with_capacity(order.visible.len() + order.hidden.len());
        let base = Arc::try_unwrap(base);
        let (mut extensions, files) = match base {
            Ok(mut base) => {
                for row in base.session.messages.drain(..) {
                    original.insert(row.id, Cow::Owned(row));
                }
                let files = base.session.revert.map(|revert| {
                    for row in revert.hidden {
                        original.insert(row.id, Cow::Owned(row));
                    }
                    revert.files
                });
                (base.extensions, files)
            }
            Err(ref base) => {
                for row in &base.session.messages {
                    original.insert(row.id, Cow::Borrowed(row));
                }
                let files = base.session.revert.as_ref().and_then(|revert| {
                    for row in &revert.hidden {
                        original.insert(row.id, Cow::Borrowed(row));
                    }
                    self.revert_files_in_base.then(|| revert.files.clone())
                });
                (
                    base.extensions
                        .iter()
                        .filter(|(key, _)| {
                            !self.scratch.extensions.contains_key(*key)
                                && !self.deleted_extensions.contains(*key)
                        })
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                    files,
                )
            }
        };
        let mut take_row = |id| {
            self.messages.remove(&id).unwrap_or_else(|| {
                original
                    .remove(&id)
                    .unwrap_or_else(|| unreachable!("ordered message exists"))
                    .into_owned()
            })
        };
        self.scratch.session.messages = order.visible.into_iter().map(&mut take_row).collect();
        if let Some(revert) = &mut self.scratch.session.revert {
            revert.hidden = order.hidden.into_iter().map(take_row).collect();
            if self.revert_files_in_base {
                revert.files =
                    files.unwrap_or_else(|| unreachable!("reader view owns the pending revert"));
            }
        }
        for key in &self.deleted_extensions {
            extensions.remove(key);
        }
        extensions.append(&mut self.scratch.extensions);
        self.scratch.extensions = extensions;
        self.scratch
    }
}

struct ExtensionState<'a> {
    base: &'a Projection,
    overlay: &'a mut Overlay,
}

impl ExtensionState<'_> {
    fn row_from_base(
        base: &Projection,
        id: MessageId,
        index: usize,
        reordered: bool,
    ) -> Option<&MessageProjection> {
        if reordered {
            Overlay::base_row(base, id)
        } else {
            base.session.messages.get(index)
        }
    }
}

impl ProjectionExtensionState for ExtensionState<'_> {
    fn update_bundle(
        &mut self,
        bundle: &str,
        update: &mut dyn FnMut(btree_map::Entry<'_, String, serde_json::Value>),
    ) {
        let overlay = &mut self.overlay;
        overlay.load_bundle(self.base, bundle);
        let old = projection_size::bundle_bytes(&overlay.scratch, bundle);
        projection_size::ProjectionHeapDelta::default().update_bundle(
            &mut overlay.scratch,
            bundle,
            update,
        );
        overlay.scratch_bytes =
            overlay.scratch_bytes - old + projection_size::bundle_bytes(&overlay.scratch, bundle);
        if overlay.scratch.extensions.contains_key(bundle) {
            overlay.deleted_extensions.remove(bundle);
        } else if self.base.extensions.contains_key(bundle) {
            overlay.deleted_extensions.insert(bundle.to_owned());
        }
    }

    fn replace_tool_outputs(&mut self, outputs: Vec<(PartId, String)>) {
        if outputs.is_empty() {
            return;
        }
        let single = outputs.len() == 1;
        let mut outputs: HashMap<_, _> = outputs.into_iter().collect();
        let overlay = &mut self.overlay;
        for index in (0..overlay.visible_count(self.base)).rev() {
            let id = overlay.visible_id(self.base, index);
            let row = overlay
                .scratch
                .session
                .messages
                .last()
                .filter(|row| row.id == id)
                .or_else(|| overlay.messages.get(&id))
                .or_else(|| Self::row_from_base(self.base, id, index, overlay.order.is_some()))
                .unwrap_or_else(|| unreachable!("visible message has a row"));
            if !row.parts.iter().any(|part| {
                (single || matches!(part, PartProjection::Tool { .. }))
                    && outputs.contains_key(&part.id())
            }) {
                continue;
            }
            overlay.select_message(self.base, id);
            for part in &mut overlay.scratch.session.messages[0].parts {
                if let PartProjection::Tool {
                    id,
                    eviction_notice,
                    ..
                } = part
                {
                    if let Some(output) = outputs.remove(id) {
                        let old = eviction_notice.as_ref().map_or(0, String::capacity);
                        overlay.scratch_bytes = overlay.scratch_bytes - old + output.capacity();
                        *eviction_notice = Some(output);
                    }
                } else if single {
                    outputs.remove(&part.id());
                }
                if outputs.is_empty() {
                    return;
                }
            }
        }
    }
}

// Keep the transcript and extension heap in the reader view until a new
// reader needs a full Projection. The reducer still sees pending reverts.
pub(super) fn metadata(base: &Projection) -> Projection {
    let SessionProjection {
        id,
        parent,
        agent,
        model,
        workdir,
        initial_context,
        project,
        kind,
        agent_model_overrides,
        permission_mode,
        pending_groups,
        active_grants,
        title,
        metadata,
        archived,
        ephemeral,
        messages: _,
        forked_from,
        forked_before,
        files,
        revert,
        usage,
        todos,
        todo_last_id,
        file_revision,
    } = &base.session;
    Projection {
        session: SessionProjection {
            id: *id,
            parent: *parent,
            agent: agent.clone(),
            model: model.clone(),
            workdir: workdir.clone(),
            initial_context: initial_context.clone(),
            project: *project,
            kind: *kind,
            agent_model_overrides: agent_model_overrides.clone(),
            permission_mode: permission_mode.clone(),
            pending_groups: pending_groups.clone(),
            active_grants: active_grants.clone(),
            title: title.clone(),
            metadata: metadata.clone(),
            archived: archived.clone(),
            ephemeral: *ephemeral,
            messages: Vec::new(),
            forked_from: *forked_from,
            forked_before: *forked_before,
            files: files.clone(),
            revert: revert
                .as_ref()
                .map(|revert| hya_native_v3_wire::domain::RevertProjection {
                    message: revert.message,
                    hidden: Vec::new(),
                    files: Vec::new(),
                }),
            usage: usage.clone(),
            todos: todos.clone(),
            todo_last_id: *todo_last_id,
            file_revision: *file_revision,
        },
        extensions: BTreeMap::new(),
        last_seq: base.last_seq,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::{
        CompactionStrategy, EventSeq, Role, SessionId, StepCut, ToolCallId,
    };
    use serde_json::{Value, json};

    fn envelope(seq: u64, event: Event) -> Envelope {
        Envelope {
            seq: EventSeq(seq),
            ts_millis: seq as i64,
            event,
        }
    }

    fn check_overlay(
        mut expected: Projection,
        events: Vec<Event>,
        reducers: &ProjectionReducerRegistry,
    ) {
        let base = Arc::new(expected.clone());
        let mut overlay = Overlay::new(&base);
        for event in events {
            let env = envelope(expected.last_seq + 1, event);
            expected.apply_with(&env, reducers);
            assert!(overlay.apply(&base, &env, reducers));
            assert_eq!(
                overlay.scratch_bytes,
                projection_size::projection_bytes(&overlay.scratch),
                "{:?}",
                env.event
            );
        }
        assert_eq!(overlay.materialize(Arc::clone(&base)), expected);
    }

    #[test]
    fn shared_transcript_revert_unrevert_and_step_compaction_match_replay() {
        let session = SessionId::new();
        let [head, tail, summary] = std::array::from_fn(|_| MessageId::new());
        let part = PartId::new();
        let started = |message| Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: None,
            model: None,
        };
        let revert = |message, origin: &str| Event::SessionReverted {
            session,
            message,
            files: vec![hya_native_v3_wire::domain::FileRestore {
                path: "file".into(),
                restored: hya_native_v3_wire::domain::FileState::Absent,
                saved: hya_native_v3_wire::domain::FileState::Omitted {
                    size: 0,
                    reason: origin.into(),
                },
                observed: false,
                error: None,
            }],
        };
        let unrevert = || Event::SessionUnreverted {
            session,
            files: Vec::new(),
        };
        let initial = [
            started(head),
            started(tail),
            Event::TextStart {
                session,
                message: tail,
                part,
            },
            started(summary),
            revert(summary, "first"),
        ];
        let projection = || {
            Projection::from_events(
                &initial
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(index, event)| envelope(index as u64 + 1, event))
                    .collect::<Vec<_>>(),
            )
        };
        let reducers = ProjectionReducerRegistry::new();
        check_overlay(
            projection(),
            vec![
                revert(tail, "second"),
                unrevert(),
                Event::ContextCompacted {
                    session,
                    message: summary,
                    strategy: CompactionStrategy::Rewrite,
                    from_message: head,
                    to_message: tail,
                    folded_count: 1,
                    input_tokens_est: 100,
                    threshold: 50,
                    step_cut: Some(StepCut {
                        through_part: part,
                        kept_head: tail,
                    }),
                },
                Event::TextDelta {
                    session,
                    message: tail,
                    part,
                    delta: "after rewrite".into(),
                },
            ],
            &reducers,
        );
        check_overlay(
            projection(),
            vec![started(MessageId::new()), unrevert()],
            &reducers,
        );
        check_overlay(projection(), vec![revert(tail, "second")], &reducers);
    }

    struct ScopedReducer(PartId);

    impl hya_native_v3_wire::domain::ProjectionReducer for ScopedReducer {
        fn bundle_id(&self) -> &str {
            "scoped"
        }

        fn fold_extension(
            &self,
            projection: &mut Projection,
            _: SessionId,
            kind: &str,
            payload: &Value,
        ) {
            projection
                .extensions
                .insert("scoped".into(), payload.clone());
            projection.extensions.insert("observer".into(), json!(kind));
            for row in &mut projection.session.messages {
                if let Some(PartProjection::Tool {
                    eviction_notice, ..
                }) = row.parts.iter_mut().find(|part| part.id() == self.0)
                {
                    *eviction_notice = Some(kind.to_owned());
                }
            }
        }

        fn fold_extension_sparse(
            &self,
            state: &mut dyn ProjectionExtensionState,
            env: &Envelope,
        ) -> bool {
            let Event::Extension { kind, payload, .. } = &env.event else {
                unreachable!()
            };
            state.update_bundle("scoped", &mut |entry| {
                entry.insert_entry(payload.clone());
            });
            state.update_bundle("observer", &mut |entry| {
                entry.insert_entry(json!(kind));
            });
            state.replace_tool_outputs(vec![(self.0, kind.clone())]);
            true
        }
    }

    #[test]
    fn sparse_reducer_updates_only_its_bundles_and_tool_notices() {
        let session = SessionId::new();
        let message = MessageId::new();
        let part = PartId::new();
        let reducers = ProjectionReducerRegistry::new().with_reducer(Arc::new(ScopedReducer(part)));
        let established = [
            Event::MessageStarted {
                session,
                message,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
            Event::ToolInputStart {
                session,
                message,
                part,
                call: ToolCallId::new(),
                name: "tool".into(),
            },
            Event::Extension {
                session,
                bundle: "untouched".into(),
                kind: "initial".into(),
                payload: json!("x".repeat(4096)),
            },
            Event::Extension {
                session,
                bundle: "observer".into(),
                kind: "initial".into(),
                payload: json!(true),
            },
        ];
        let base = Projection::from_events_with(
            &established
                .into_iter()
                .enumerate()
                .map(|(index, event)| envelope(index as u64 + 1, event))
                .collect::<Vec<_>>(),
            &reducers,
        );
        check_overlay(
            base,
            vec![
                Event::Extension {
                    session,
                    bundle: "scoped".into(),
                    kind: "grow".into(),
                    payload: json!({"heap": "y".repeat(8192)}),
                },
                Event::Extension {
                    session,
                    bundle: "scoped".into(),
                    kind: "clear".into(),
                    payload: json!({}),
                },
            ],
            &reducers,
        );
    }
    #[test]
    fn sparse_deletion_masks_base_through_followup_updates_and_materialization() {
        struct Removing;
        impl hya_native_v3_wire::domain::ProjectionReducer for Removing {
            fn bundle_id(&self) -> &str {
                "state"
            }

            fn fold_extension(&self, p: &mut Projection, _: SessionId, kind: &str, _: &Value) {
                match kind {
                    "delete" => {
                        p.extensions.remove("state");
                    }
                    "insert" => {
                        p.extensions.entry("state".into()).or_insert(json!("new"));
                    }
                    _ => {}
                }
            }

            fn fold_extension_sparse(
                &self,
                state: &mut dyn ProjectionExtensionState,
                env: &Envelope,
            ) -> bool {
                let Event::Extension { kind, .. } = &env.event else {
                    unreachable!()
                };
                state.update_bundle("state", &mut |entry| match (kind.as_str(), entry) {
                    ("delete", btree_map::Entry::Occupied(entry)) => {
                        entry.remove();
                    }
                    ("insert", btree_map::Entry::Vacant(entry)) => {
                        entry.insert(json!("new"));
                    }
                    ("absent", btree_map::Entry::Vacant(_)) => {}
                    _ => panic!("unexpected inherited bundle entry"),
                });
                true
            }
        }
        let session = SessionId::new();
        let reducers = ProjectionReducerRegistry::new().with_reducer(Arc::new(Removing));
        let cache = super::super::ProjectionCache::new();
        let base = Arc::new(Projection {
            last_seq: 1,
            extensions: BTreeMap::from([("state".into(), json!("old"))]),
            ..Projection::default()
        });
        let bytes = projection_size::projection_bytes(&base);
        cache.set_reducers(reducers);
        cache.entries().insert(
            session,
            super::super::Entry {
                sidecar: None,
                charged_sidecar_bytes: 0,
                projection: Arc::clone(&base),
                overlay: None,
                view_bytes: bytes,
                persisted_seq: 0,
                skipped_snapshot_seq: 0,
                unpersisted: 0,
                committed_seq: Some(1),
                bytes,
            },
        );
        let apply = |seq, kind: &str| {
            cache.apply_envelope(
                session,
                &envelope(
                    seq,
                    Event::Extension {
                        session,
                        bundle: "state".into(),
                        kind: kind.into(),
                        payload: Value::Null,
                    },
                ),
                true,
            );
        };
        apply(2, "delete");
        apply(3, "absent");
        let deleted = cache.verified_projection(session, 0).unwrap();
        assert!(!deleted.extensions.contains_key("state"));
        apply(4, "insert");
        assert_eq!(
            cache.verified_projection(session, 0).unwrap().extensions["state"],
            json!("new")
        );
        assert!(!deleted.extensions.contains_key("state"));
        assert_eq!(base.extensions["state"], json!("old"));
    }
}
