//! Per-thread FIFO queue for user messages sent while the thread is busy.
//!
//! A thread is "busy" for new foreground work while a non-delegated turn is in flight,
//! including the gap between a parent finishing and its auto-delegated children starting
//! (callers take a [`ThreadQueue::enter`] count synchronously before spawning). Background
//! delegated children only block messages addressed to their own role, leaving the requester
//! free to start another turn. User messages that arrive while blocked wait here, unpersisted,
//! and are dispatched one at a time in order when their path is free. Taking the next message
//! and marking the thread busy again happen under one lock, so a newly arriving message can
//! never overtake a queued one.
//!
//! Messages flagged `deliver_mid_turn` can instead be *claimed* by a running turn of the
//! role they address ([`ThreadQueue::claim_for_injection`]) and handed to the agent inside
//! its next args0 MCP tool result. A claim is only final once the caller confirms the result
//! actually went out ([`ThreadQueue::confirm_claim`]); otherwise it is released and the
//! messages return to the front of the queue ([`ThreadQueue::release_claim`]). Whatever is
//! never delivered still runs as a normal turn.
//!
//! While a claim is being transmitted ([`ThreadQueue::begin_transmit`]) its thread is held:
//! nothing is dispatched or claimed from its queue, even once every turn has ended, until the
//! transport settles the claim. Success resumes draining; failure puts the messages back in
//! admission order first. So an earlier message whose delivery fails is never overtaken by a
//! later one.
//!
//! Every mutation bumps a global revision so clients can drop out-of-order updates.

use args0_core::models::{MessageAttachment, ModelTier, SessionMode};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QueuedMessage {
    pub id: String,
    pub conversation_id: String,
    pub content: String,
    /// Target roles fixed by the sender (e.g. a question reply), else parsed from `content`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_roles: Option<Vec<String>>,
    pub mode: Option<SessionMode>,
    pub runner_node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<ModelTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachment>,
    pub queued_at: i64,
    /// May be delivered into a running turn of its target role at that turn's next args0
    /// tool call, instead of waiting to run as its own turn.
    pub deliver_mid_turn: bool,
    /// Admission order, assigned by [`ThreadQueue::admit`]. The queue is always kept in this
    /// order, including when released claims are merged back.
    #[serde(skip)]
    pub seq: u64,
    /// Scratch snapshot a check/job follow-up belongs to; a Fresh rotation of that
    /// snapshot drops the message (see `checks::rotate_scratch_generation`).
    #[serde(skip)]
    pub scratch: Option<(String, u64)>,
    /// Conversation incarnation that admitted this message; if deleted and recreated before
    /// dispatch, the message is dropped instead of adopting the replacement conversation.
    #[serde(skip)]
    pub conversation_incarnation: Option<String>,
}

/// How a queued message relates to a running turn that could receive it mid-turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Injection {
    /// Deliver it into the running turn.
    Deliver,
    /// Not addressed to the running turn's role; leave it queued.
    Skip,
    /// Addressed to the running role but must run as its own turn (overrides, several
    /// roles, or mid-turn delivery turned off). Later messages for the role wait behind it.
    Block,
}

/// Messages handed to a running turn whose delivery isn't confirmed yet.
#[derive(Clone, Debug)]
pub struct Claim {
    pub conversation_id: String,
    pub run_id: String,
    pub messages: Vec<QueuedMessage>,
    /// Owned by a transport that has started sending it (see
    /// [`ThreadQueue::begin_transmit`]); the run ending no longer releases it.
    pub transmitting: bool,
}

/// A confirmed claim, and the next queued message if confirming it left the thread free to
/// run one (taken with the thread marked busy for it, as with [`ThreadQueue::exit`]).
#[derive(Debug)]
pub struct Confirmed {
    pub claim: Claim,
    pub dispatch_now: Option<QueuedMessage>,
}

/// Result of releasing an unconfirmed claim.
#[derive(Debug, Default)]
pub struct Released {
    pub conversation_id: Option<String>,
    /// The thread was already free (no turn in flight and no other transmission held it),
    /// so the oldest message was taken to run now (the thread is marked busy for it, as with
    /// [`ThreadQueue::exit`]).
    pub dispatch_now: Option<QueuedMessage>,
}

#[derive(Default)]
struct Inner {
    scratch_min_gen: HashMap<String, u64>,
    /// In-flight turn count per conversation, including background delegated turns.
    busy: HashMap<String, usize>,
    /// In-flight background delegated turns by conversation and lowercase role. These keep
    /// the thread active, but only hold queued messages addressed to the same role.
    background: HashMap<String, HashMap<String, usize>>,
    /// Default role at admission time, used to classify unadorned messages against background
    /// turns. Dispatch still resolves its own current config when the message actually runs.
    default_roles: HashMap<String, String>,
    queues: HashMap<String, VecDeque<QueuedMessage>>,
    claims: HashMap<u64, Claim>,
    next_claim: u64,
    next_seq: u64,
    revision: u64,
}

fn is_stale_scratch(min_gen: &HashMap<String, u64>, msg: &QueuedMessage) -> bool {
    msg.scratch.as_ref().is_some_and(|(slug, generation)| {
        min_gen.get(slug).is_some_and(|min| generation < min)
    })
}

#[derive(Default)]
pub struct ThreadQueue {
    inner: Mutex<Inner>,
}

impl ThreadQueue {
    /// Marks one more foreground turn in flight for `conversation_id`.
    pub fn enter(&self, conversation_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        *inner.busy.entry(conversation_id.to_string()).or_default() += 1;
    }

    /// Marks a background delegated turn in flight. It blocks only messages addressed to
    /// `role`; other roles may dispatch while the child continues running.
    pub fn enter_background(&self, conversation_id: &str, role: &str) {
        let mut inner = self.inner.lock().unwrap();
        *inner.busy.entry(conversation_id.to_string()).or_default() += 1;
        *inner
            .background
            .entry(conversation_id.to_string())
            .or_default()
            .entry(role.trim().trim_start_matches('@').to_ascii_lowercase())
            .or_default() += 1;
    }

    /// Marks one foreground turn finished. When that leaves the next message unblocked (no
    /// foreground turn, matching background turn, or transmitting claim), pops it and returns
    /// it with the thread already marked busy for it (the caller must dispatch it and release
    /// that count when its turn ends). While held, settling the claim resumes draining instead.
    #[allow(dead_code)]
    pub fn exit(&self, conversation_id: &str) -> Option<QueuedMessage> {
        self.exit_with_coalesce(conversation_id, false)
    }

    /// Marks one foreground turn finished and pops the next queued message if unblocked.
    /// When `coalesce` is true, merges consecutive front-of-queue messages targeting
    /// the same `target_role` (case-insensitive) and `mode` into a single combined turn.
    pub fn exit_with_coalesce(
        &self,
        conversation_id: &str,
        coalesce: bool,
    ) -> Option<QueuedMessage> {
        self.exit_turn_with_coalesce(conversation_id, None, coalesce)
    }

    /// Background counterpart of [`ThreadQueue::exit_with_coalesce`].
    pub fn exit_background_with_coalesce(
        &self,
        conversation_id: &str,
        role: &str,
        coalesce: bool,
    ) -> Option<QueuedMessage> {
        self.exit_turn_with_coalesce(conversation_id, Some(role), coalesce)
    }

    fn exit_turn_with_coalesce(
        &self,
        conversation_id: &str,
        background_role: Option<&str>,
        coalesce: bool,
    ) -> Option<QueuedMessage> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(n) = inner.busy.get_mut(conversation_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                inner.busy.remove(conversation_id);
            }
        }
        if let Some(role) = background_role {
            let role = role.trim().trim_start_matches('@').to_ascii_lowercase();
            if let Some(by_role) = inner.background.get_mut(conversation_id) {
                if let Some(n) = by_role.get_mut(&role) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        by_role.remove(&role);
                    }
                }
                if by_role.is_empty() {
                    inner.background.remove(conversation_id);
                }
            }
        }
        let mut next = Self::take_next_if_free_locked(&mut inner, conversation_id)?;
        if coalesce {
            if let Some(first_role) = Self::single_target_role_key(&next) {
                let mut merged_any = false;
                while let Some(queue) = inner.queues.get_mut(conversation_id) {
                    let matches = queue.front().is_some_and(|cand| {
                        Self::single_target_role_key(cand).as_deref() == Some(first_role.as_str())
                            && cand.mode == next.mode
                            && cand.runner_node == next.runner_node
                            && cand.tier == next.tier
                            && cand.binding_id == next.binding_id
                            && cand.scratch == next.scratch
                    });
                    if !matches {
                        break;
                    }
                    if let Some(extra) = queue.pop_front() {
                        if !extra.content.trim().is_empty() {
                            if !next.content.trim().is_empty() {
                                next.content.push_str("\n\n");
                            }
                            next.content.push_str(&extra.content);
                        }
                        merged_any = true;
                    }
                    if queue.is_empty() {
                        inner.queues.remove(conversation_id);
                        break;
                    }
                }
                if merged_any {
                    inner.revision += 1;
                }
            }
        }
        Some(next)
    }

    fn single_target_role_key(msg: &QueuedMessage) -> Option<String> {
        let roles: Vec<String> = match &msg.explicit_roles {
            Some(r) => r.clone(),
            None => args0_core::parser::parse_tokens(&msg.content).roles,
        };
        if roles.len() == 1 {
            let r = roles[0].trim().trim_start_matches('@').to_ascii_lowercase();
            if !r.is_empty() {
                return Some(r);
            }
        }
        None
    }

    /// Admits a message with no default-role annotation. Explicit or parsed role targets still
    /// participate in background-role blocking; tests and internal callers with an explicit
    /// recipient can use this directly.
    pub fn admit(&self, msg: QueuedMessage) -> Option<QueuedMessage> {
        self.admit_inner(msg, None)
    }

    /// Admits a user message, classifying an unadorned message as targeting `default_role`.
    /// If its path is free and nothing is queued ahead of it, it runs now: returns it with a
    /// foreground busy reservation. Otherwise it is queued (`None`).
    pub fn admit_with_default_role(
        &self,
        msg: QueuedMessage,
        default_role: &str,
    ) -> Option<QueuedMessage> {
        self.admit_inner(msg, Some(default_role))
    }

    fn admit_inner(
        &self,
        mut msg: QueuedMessage,
        default_role: Option<&str>,
    ) -> Option<QueuedMessage> {
        let mut inner = self.inner.lock().unwrap();
        inner.next_seq += 1;
        msg.seq = inner.next_seq;
        let conv = msg.conversation_id.clone();
        if let Some(role) = default_role {
            inner.default_roles.insert(
                conv.clone(),
                role.trim().trim_start_matches('@').to_ascii_lowercase(),
            );
        }
        inner.queues.entry(conv.clone()).or_default().push_back(msg);
        inner.revision += 1;
        Self::take_next_if_free_locked(&mut inner, &conv)
    }

    /// Whether a claim of this thread is being transmitted. Its outcome decides what runs
    /// next (a failure puts earlier messages back at the front), so it holds the thread.
    fn held_by_transmission(inner: &Inner, conversation_id: &str) -> bool {
        inner
            .claims
            .values()
            .any(|c| c.transmitting && c.conversation_id == conversation_id)
    }

    fn background_turn_count(inner: &Inner, conversation_id: &str) -> usize {
        inner
            .background
            .get(conversation_id)
            .map(|by_role| by_role.values().sum())
            .unwrap_or(0)
    }

    fn has_foreground_turn(inner: &Inner, conversation_id: &str) -> bool {
        inner.busy.get(conversation_id).copied().unwrap_or(0)
            > Self::background_turn_count(inner, conversation_id)
    }

    /// Whether the oldest queued message addresses a background role and must remain available
    /// for mid-turn steering (or run after that child). Later messages cannot overtake it.
    fn blocked_by_background(inner: &Inner, conversation_id: &str) -> bool {
        let Some(by_role) = inner.background.get(conversation_id) else {
            return false;
        };
        let Some(msg) = inner
            .queues
            .get(conversation_id)
            .and_then(|queue| queue.front())
        else {
            return false;
        };
        let roles = if let Some(roles) = msg.explicit_roles.as_ref().filter(|roles| !roles.is_empty()) {
            roles.clone()
        } else {
            let parsed = args0_core::parser::parse_tokens(&msg.content).roles;
            if parsed.is_empty() {
                return inner.default_roles.get(conversation_id).is_some_and(|role| {
                    by_role.get(role).copied().unwrap_or(0) > 0
                });
            }
            parsed
        };
        roles.iter().any(|role| {
            let role = role.trim().trim_start_matches('@').to_ascii_lowercase();
            by_role.get(&role).copied().unwrap_or(0) > 0
        })
    }

    /// Takes the next message to run if no foreground turn or matching background turn blocks
    /// it and no transmission holds the thread; the check and busy mark share the caller's lock.
    fn take_next_if_free_locked(inner: &mut Inner, conversation_id: &str) -> Option<QueuedMessage> {
        if Self::has_foreground_turn(inner, conversation_id)
            || Self::held_by_transmission(inner, conversation_id)
            || Self::blocked_by_background(inner, conversation_id)
        {
            return None;
        }
        Self::take_next_locked(inner, conversation_id)
    }

    fn take_next_locked(inner: &mut Inner, conversation_id: &str) -> Option<QueuedMessage> {
        let queue = inner.queues.get_mut(conversation_id)?;
        let next = queue.pop_front();
        if queue.is_empty() {
            inner.queues.remove(conversation_id);
        }
        if next.is_some() {
            *inner.busy.entry(conversation_id.to_string()).or_default() += 1;
            inner.revision += 1;
        }
        next
    }

    /// Replaces a queued message's text. Returns its conversation id, or `None` if it is
    /// no longer queued (already dispatched, delivered or cancelled).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn update(&self, id: &str, content: String) -> Option<String> {
        self.mutate_queued(id, |m| m.content = content)
    }

    /// Replaces a queued message's text and dispatches the front message if editing its
    /// target role unblocked it (e.g. retargeted away from a running background child).
    pub fn update_and_drain(
        &self,
        id: &str,
        content: String,
    ) -> Option<(String, Option<QueuedMessage>)> {
        let mut inner = self.inner.lock().unwrap();
        let m = inner
            .queues
            .values_mut()
            .find_map(|q| q.iter_mut().find(|m| m.id == id))?;
        m.content = content;
        let conv = m.conversation_id.clone();
        inner.revision += 1;
        let dispatch_now = Self::take_next_if_free_locked(&mut inner, &conv);
        Some((conv, dispatch_now))
    }

    /// Turns mid-turn delivery on or off for a queued message. Messages with attachments
    /// cannot be delivered mid-turn (steer is text-only) and stay `deliver_mid_turn = false`.
    /// Returns its conversation id.
    pub fn set_deliver_mid_turn(&self, id: &str, deliver: bool) -> Option<String> {
        self.mutate_queued(id, |m| {
            m.deliver_mid_turn = if m.attachments.is_empty() {
                deliver
            } else {
                false
            };
        })
    }

    /// Collects all canonical attachment blob hashes referenced by currently queued or
    /// in-flight claimed messages so attachment GC never reclaims them before persistence.
    pub fn referenced_attachment_blobs(&self) -> HashSet<String> {
        let inner = self.inner.lock().unwrap();
        let mut out = HashSet::new();
        for q in inner.queues.values() {
            for m in q {
                for att in &m.attachments {
                    out.insert(att.blob_hash.clone());
                }
            }
        }
        for claim in inner.claims.values() {
            for m in &claim.messages {
                for att in &m.attachments {
                    out.insert(att.blob_hash.clone());
                }
            }
        }
        out
    }

    fn mutate_queued(&self, id: &str, f: impl FnOnce(&mut QueuedMessage)) -> Option<String> {
        let mut inner = self.inner.lock().unwrap();
        let m = inner
            .queues
            .values_mut()
            .find_map(|q| q.iter_mut().find(|m| m.id == id))?;
        f(m);
        let conv = m.conversation_id.clone();
        inner.revision += 1;
        Some(conv)
    }

    /// In-flight transports keep their hold until confirmation or release.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn invalidate_scratch_generation(&self, conversation_id: &str, slug: &str, new_gen: u64) -> usize {
        self.invalidate_scratch_generation_and_drain(conversation_id, slug, new_gen).0
    }

    /// Drops stale scratch follow-ups and dispatches the next queued message if removing a
    /// stale head-of-line entry unblocked the queue.
    pub fn invalidate_scratch_generation_and_drain(
        &self,
        conversation_id: &str,
        slug: &str,
        new_gen: u64,
    ) -> (usize, Option<QueuedMessage>) {
        let mut inner = self.inner.lock().unwrap();
        let Inner { scratch_min_gen, queues, claims, .. } = &mut *inner;
        scratch_min_gen.insert(slug.to_owned(), new_gen);
        let mut removed = 0;
        let mut restored = Vec::new();
        claims.retain(|_, claim| {
            if claim.transmitting || claim.conversation_id != conversation_id
                || !claim.messages.iter().any(|m| is_stale_scratch(scratch_min_gen, m))
            {
                return true;
            }
            for msg in claim.messages.drain(..) {
                if is_stale_scratch(scratch_min_gen, &msg) {
                    removed += 1;
                } else {
                    restored.push(msg);
                }
            }
            false
        });
        if !restored.is_empty() {
            let queue = queues.entry(conversation_id.to_owned()).or_default();
            queue.extend(restored);
            queue.make_contiguous().sort_by_key(|m| m.seq);
        }
        if let Some(queue) = queues.get_mut(conversation_id) {
            let before = queue.len();
            queue.retain(|m| !is_stale_scratch(scratch_min_gen, m));
            removed += before - queue.len();
            if queue.is_empty() {
                queues.remove(conversation_id);
            }
        }
        if removed > 0 {
            inner.revision += 1;
        }
        let dispatch_now = if removed > 0 {
            Self::take_next_if_free_locked(&mut inner, conversation_id)
        } else {
            None
        };
        (removed, dispatch_now)
    }

    /// Removes a queued message ("send now", which then dispatches it directly).
    pub fn remove(&self, id: &str) -> Option<QueuedMessage> {
        let mut inner = self.inner.lock().unwrap();
        let conv = inner
            .queues
            .iter()
            .find(|(_, q)| q.iter().any(|m| m.id == id))
            .map(|(c, _)| c.clone())?;
        let queue = inner.queues.get_mut(&conv)?;
        let pos = queue.iter().position(|m| m.id == id)?;
        let removed = queue.remove(pos);
        if queue.is_empty() {
            inner.queues.remove(&conv);
        }
        inner.revision += 1;
        removed
    }

    /// Cancels a queued message and dispatches the new front message if removing the
    /// cancelled one unblocked it (e.g. it was waiting on a background delegated role).
    pub fn cancel(&self, id: &str) -> Option<(QueuedMessage, Option<QueuedMessage>)> {
        let mut inner = self.inner.lock().unwrap();
        let conv = inner
            .queues
            .iter()
            .find(|(_, q)| q.iter().any(|m| m.id == id))
            .map(|(c, _)| c.clone())?;
        let queue = inner.queues.get_mut(&conv)?;
        let pos = queue.iter().position(|m| m.id == id)?;
        let removed = queue.remove(pos)?;
        if queue.is_empty() {
            inner.queues.remove(&conv);
        }
        inner.revision += 1;
        let dispatch_now = Self::take_next_if_free_locked(&mut inner, &conv);
        Some((removed, dispatch_now))
    }

    /// Claims, in order, the leading queued messages `classify` marks [`Injection::Deliver`]
    /// for `run_id`, skipping `Skip` messages and stopping at the first `Block` (so nothing
    /// overtakes an earlier message for the same role). The messages leave the visible queue
    /// until the claim is confirmed or released.
    ///
    /// Returns `None` while the thread is held by a transmitting claim, while `run_id` already
    /// has an outstanding claim, or while another run in the same thread has an unconfirmed claim
    /// carrying messages that `classify` does not mark [`Injection::Skip`]: a later claim could
    /// otherwise be delivered ahead of messages that end up released back to the queue.
    pub fn claim_for_injection(
        &self,
        conversation_id: &str,
        run_id: &str,
        mut classify: impl FnMut(&QueuedMessage) -> Injection,
    ) -> Option<(u64, Vec<QueuedMessage>)> {
        let mut inner = self.inner.lock().unwrap();
        if Self::held_by_transmission(&inner, conversation_id)
            || inner.claims.values().any(|c| {
                c.run_id == run_id
                    || (c.conversation_id == conversation_id
                        && c.messages.iter().any(|m| classify(m) != Injection::Skip))
            })
        {
            return None;
        }
        let queue = inner.queues.get_mut(conversation_id)?;
        let mut taken = Vec::new();
        let mut kept = VecDeque::with_capacity(queue.len());
        let mut blocked = false;
        for msg in queue.drain(..) {
            if blocked {
                kept.push_back(msg);
                continue;
            }
            match classify(&msg) {
                Injection::Deliver => taken.push(msg),
                Injection::Skip => kept.push_back(msg),
                Injection::Block => {
                    blocked = true;
                    kept.push_back(msg);
                }
            }
        }
        if kept.is_empty() {
            inner.queues.remove(conversation_id);
        } else {
            *queue = kept;
        }
        if taken.is_empty() {
            return None;
        }
        inner.next_claim += 1;
        let id = inner.next_claim;
        inner.claims.insert(
            id,
            Claim {
                conversation_id: conversation_id.to_string(),
                run_id: run_id.to_string(),
                messages: taken.clone(),
                transmitting: false,
            },
        );
        inner.revision += 1;
        Some((id, taken))
    }

    /// Whether a claim is still outstanding (not yet confirmed, released, or dropped by
    /// [`ThreadQueue::clear`]). Transports use [`ThreadQueue::begin_transmit`] instead,
    /// which checks this and takes ownership atomically.
    #[cfg(test)]
    pub fn claim_is_live(&self, claim_id: u64) -> bool {
        self.inner.lock().unwrap().claims.contains_key(&claim_id)
    }

    /// Atomically checks that a claim is still live and hands it to the transport that is
    /// about to send it. From then on only that transport settles it ([`confirm_claim`] on
    /// success, [`release_claim`] on failure): [`release_run_claims`] skips it, so a run
    /// ending mid-send can't requeue messages that are going out. [`clear`] still drops it.
    /// `false` means the claim was already released or cleared and must not be sent.
    ///
    /// [`confirm_claim`]: ThreadQueue::confirm_claim
    /// [`release_claim`]: ThreadQueue::release_claim
    /// [`release_run_claims`]: ThreadQueue::release_run_claims
    /// [`clear`]: ThreadQueue::clear
    pub fn begin_transmit(&self, claim_id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Inner { claims, scratch_min_gen, .. } = &mut *inner;
        let Some(claim) = claims.get_mut(&claim_id) else { return false };
        if claim.messages.iter().any(|m| is_stale_scratch(scratch_min_gen, m)) {
            return false;
        }
        claim.transmitting = true;
        true
    }

    /// Finalizes a claim once its messages have gone out. `None` if it was already
    /// released (its messages are queued again) or cleared. If the claim was holding an
    /// otherwise free thread, the next queued message is taken to run now.
    pub fn confirm_claim(&self, claim_id: u64) -> Option<Confirmed> {
        let mut inner = self.inner.lock().unwrap();
        let claim = inner.claims.remove(&claim_id)?;
        let dispatch_now = Self::take_next_if_free_locked(&mut inner, &claim.conversation_id);
        Some(Confirmed { claim, dispatch_now })
    }

    /// Returns an unconfirmed claim's messages to the front of their queue, in order.
    pub fn release_claim(&self, claim_id: u64) -> Released {
        let mut inner = self.inner.lock().unwrap();
        match inner.claims.remove(&claim_id) {
            Some(claim) => Self::requeue_locked(&mut inner, claim),
            None => Released::default(),
        }
    }

    /// Releases every unconfirmed claim of a run that hasn't started transmitting (call when
    /// the run ends, before the thread's busy count for it is dropped). Transmitting claims
    /// stay with their transport, which confirms or releases them when the send finishes.
    pub fn release_run_claims(&self, run_id: &str) -> Vec<Released> {
        let mut inner = self.inner.lock().unwrap();
        let mut ids: Vec<u64> = inner
            .claims
            .iter()
            .filter(|(_, c)| c.run_id == run_id && !c.transmitting)
            .map(|(id, _)| *id)
            .collect();
        // Newest first, so pushing each to the front leaves the oldest claim first.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let mut released = Vec::new();
        for id in ids {
            if let Some(claim) = inner.claims.remove(&id) {
                released.push(Self::requeue_locked(&mut inner, claim));
            }
        }
        released
    }

    /// Merges a claim's messages back into their queue by admission order, so releases in
    /// any order (or around skipped messages for other roles) restore the original FIFO.
    fn requeue_locked(inner: &mut Inner, claim: Claim) -> Released {
        let conv = claim.conversation_id.clone();
        let mut messages = claim.messages;
        messages.retain(|m| !is_stale_scratch(&inner.scratch_min_gen, m));
        if !messages.is_empty() {
            let queue = inner.queues.entry(conv.clone()).or_default();
            queue.extend(messages);
            queue.make_contiguous().sort_by_key(|m| m.seq);
        }
        inner.revision += 1;
        let dispatch_now = Self::take_next_if_free_locked(inner, &conv);
        Released {
            conversation_id: Some(conv),
            dispatch_now,
        }
    }

    /// Drops every queued message for a conversation (e.g. when it is deleted), including
    /// outstanding claims, so a later release can't bring them back and they are no longer
    /// live to send.
    pub fn clear(&self, conversation_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let mut removed = inner.queues.remove(conversation_id).is_some();
        inner.default_roles.remove(conversation_id);
        let before = inner.claims.len();
        inner.claims.retain(|_, c| c.conversation_id != conversation_id);
        removed |= inner.claims.len() != before;
        if removed {
            inner.revision += 1;
        }
        removed
    }

    /// The thread's queued messages and the revision they were read at.
    pub fn list(&self, conversation_id: &str) -> (u64, Vec<QueuedMessage>) {
        let inner = self.inner.lock().unwrap();
        let items = inner
            .queues
            .get(conversation_id)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default();
        (inner.revision, items)
    }

    /// All queued messages (oldest first within each thread) and the current revision.
    pub fn snapshot(&self) -> (u64, Vec<QueuedMessage>) {
        let inner = self.inner.lock().unwrap();
        let mut all: Vec<QueuedMessage> =
            inner.queues.values().flat_map(|q| q.iter().cloned()).collect();
        all.sort_by(|a, b| a.queued_at.cmp(&b.queued_at));
        (inner.revision, all)
    }

    /// `(threads with a turn in flight, queued messages, outstanding injection claims)`.
    pub fn activity_counts(&self) -> (usize, usize, usize) {
        let inner = self.inner.lock().unwrap();
        (
            inner.busy.values().filter(|n| **n > 0).count(),
            inner.queues.values().map(|q| q.len()).sum(),
            inner.claims.len(),
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_busy(&self, conversation_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.busy.contains_key(conversation_id) || Self::held_by_transmission(&inner, conversation_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, conv: &str) -> QueuedMessage {
        QueuedMessage {
            id: id.into(),
            conversation_id: conv.into(),
            content: format!("content {id}"),
            explicit_roles: None,
            mode: None,
            runner_node: None,
            tier: None,
            binding_id: None,
            attachments: Vec::new(),
            queued_at: 0,
            deliver_mid_turn: true,
            seq: 0,
            scratch: None,
            conversation_incarnation: None,
        }
    }

    fn ids(q: &ThreadQueue, conv: &str) -> Vec<String> {
        q.list(conv).1.into_iter().map(|m| m.id).collect()
    }

    #[test]
    fn idle_thread_runs_immediately_busy_thread_queues() {
        let q = ThreadQueue::default();
        assert_eq!(q.admit(msg("a", "t1")).map(|m| m.id), Some("a".into()));
        assert!(q.is_busy("t1"));
        assert_eq!(q.admit(msg("b", "t1")), None);
        // Other threads are independent.
        assert_eq!(q.admit(msg("x", "t2")).map(|m| m.id), Some("x".into()));
        assert_eq!(q.list("t1").1.len(), 1);
    }

    #[test]
    fn drains_in_fifo_order_one_at_a_time() {
        let q = ThreadQueue::default();
        q.admit(msg("a", "t")).unwrap();
        assert!(q.admit(msg("b", "t")).is_none());
        assert!(q.admit(msg("c", "t")).is_none());

        // "a" finishes: "b" is handed out and the thread stays busy for it.
        assert_eq!(q.exit("t").map(|m| m.id), Some("b".into()));
        assert!(q.is_busy("t"));
        // A newly sent message can't jump ahead of "c".
        assert!(q.admit(msg("d", "t")).is_none());
        assert_eq!(q.exit("t").map(|m| m.id), Some("c".into()));
        assert_eq!(q.exit("t").map(|m| m.id), Some("d".into()));
        assert_eq!(q.exit("t"), None);
        assert!(!q.is_busy("t"));
        assert!(q.snapshot().1.is_empty());
    }

    #[test]
    fn waits_for_every_in_flight_turn() {
        let q = ThreadQueue::default();
        q.admit(msg("a", "t")).unwrap();
        q.enter("t"); // e.g. a delegated child of "a"
        assert!(q.admit(msg("b", "t")).is_none());
        assert_eq!(q.exit("t"), None, "child still running");
        assert_eq!(q.exit("t").map(|m| m.id), Some("b".into()));
    }

    #[test]
    fn background_child_does_not_block_requester_after_parent_finishes() {
        let q = ThreadQueue::default();
        q.admit(msg("parent", "t")).unwrap();
        q.enter_background("t", "Reviewer");

        assert!(q.admit_with_default_role(msg("requester-1", "t"), "Coder").is_none());
        assert_eq!(q.exit("t").map(|m| m.id), Some("requester-1".into()));
        assert!(q.is_busy("t"), "the requester and delegated child are still active");

        assert_eq!(q.exit("t"), None, "only the background child remains");
        assert!(q.is_busy("t"), "background work still counts as thread activity");
        assert_eq!(
            q.admit_with_default_role(msg("requester-2", "t"), "Coder")
                .map(|m| m.id),
            Some("requester-2".into()),
            "an unrelated requester role dispatches while the child runs"
        );
        assert_eq!(q.exit("t"), None);
        assert_eq!(q.exit_background_with_coalesce("t", "Reviewer", false), None);
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn background_child_preserves_same_role_queue_and_global_fifo() {
        let q = ThreadQueue::default();
        q.enter_background("t", "Reviewer");

        let mut for_child = msg("reviewer", "t");
        for_child.explicit_roles = Some(vec!["Reviewer".into()]);
        assert!(q.admit(for_child).is_none(), "the child can claim this for steering");

        let mut for_requester = msg("coder", "t");
        for_requester.explicit_roles = Some(vec!["Coder".into()]);
        assert!(
            q.admit(for_requester).is_none(),
            "a later message cannot overtake the queued child-role message"
        );

        assert_eq!(
            q.exit_background_with_coalesce("t", "Reviewer", false)
                .map(|m| m.id),
            Some("reviewer".into())
        );
        assert_eq!(q.exit("t").map(|m| m.id), Some("coder".into()));
        assert_eq!(q.exit("t"), None);
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn cancel_and_update_unblock_waiting_unrelated_role_during_background_turn() {
        let q = ThreadQueue::default();
        q.enter_background("t", "Coder");

        let mut m1 = msg("m1", "t");
        m1.content = "@Coder fix typo".into();
        let mut m2 = msg("m2", "t");
        m2.content = "@Planner next step".into();
        assert!(q.admit(m1).is_none());
        assert!(q.admit(m2).is_none());

        // Cancelling the head-of-line @Coder message immediately unblocks @Planner.
        let (removed, dispatch_now) = q.cancel("m1").unwrap();
        assert_eq!(removed.id, "m1");
        assert_eq!(dispatch_now.map(|m| m.id), Some("m2".into()));
        assert_eq!(q.exit("t"), None);

        // Editing a blocked @Coder message to target @Planner immediately dispatches it.
        let mut m3 = msg("m3", "t");
        m3.content = "@Coder another fix".into();
        assert!(q.admit(m3).is_none());
        let (conv, dispatch_now) = q
            .update_and_drain("m3", "@Planner check design".into())
            .unwrap();
        assert_eq!(conv, "t");
        assert_eq!(dispatch_now.map(|m| m.id), Some("m3".into()));
        assert_eq!(q.exit("t"), None);

        assert_eq!(q.exit_background_with_coalesce("t", "Coder", false), None);
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn invalidate_scratch_unblocks_waiting_message_during_background_turn() {
        let q = ThreadQueue::default();
        q.enter_background("t", "Reviewer");

        let mut stale = msg("stale", "t");
        stale.explicit_roles = Some(vec!["Reviewer".into()]);
        stale.scratch = Some(("scratch-t-reviewer".into(), 0));
        let mut planner = msg("planner", "t");
        planner.explicit_roles = Some(vec!["Planner".into()]);

        assert!(q.admit(stale).is_none());
        assert!(q.admit(planner).is_none());

        let (removed, dispatch_now) =
            q.invalidate_scratch_generation_and_drain("t", "scratch-t-reviewer", 1);
        assert_eq!(removed, 1);
        assert_eq!(dispatch_now.map(|m| m.id), Some("planner".into()));
        assert_eq!(q.exit("t"), None);
        assert_eq!(q.exit_background_with_coalesce("t", "Reviewer", false), None);
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn update_remove_and_clear() {
        let q = ThreadQueue::default();
        q.admit(msg("a", "t")).unwrap();
        q.admit(msg("b", "t"));
        q.admit(msg("c", "t"));
        assert_eq!(q.update("c", "edited".into()), Some("t".into()));
        assert_eq!(q.update("missing", "x".into()), None);
        assert_eq!(q.remove("b").map(|m| m.id), Some("b".into()));
        assert_eq!(q.remove("b"), None);
        let next = q.exit("t").unwrap();
        assert_eq!((next.id.as_str(), next.content.as_str()), ("c", "edited"));

        q.admit(msg("d", "t"));
        assert!(q.clear("t"));
        assert_eq!(q.exit("t"), None);
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn claim_takes_in_order_skips_other_roles_and_stops_at_block() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        for id in ["coder1", "reviewer", "coder2", "coder-fresh", "coder3"] {
            q.admit(msg(id, "t"));
        }
        let (claim, taken) = q
            .claim_for_injection("t", "run-1", |m| match m.id.as_str() {
                "reviewer" => Injection::Skip,
                "coder-fresh" => Injection::Block,
                _ => Injection::Deliver,
            })
            .unwrap();
        let taken: Vec<_> = taken.iter().map(|m| m.id.as_str()).collect();
        // coder3 must not overtake the blocked coder-fresh.
        assert_eq!(taken, ["coder1", "coder2"]);
        assert_eq!(ids(&q, "t"), ["reviewer", "coder-fresh", "coder3"]);
        // Claiming never changes the busy count.
        assert!(q.is_busy("t"));

        let confirmed = q.confirm_claim(claim).unwrap();
        assert_eq!(confirmed.claim.run_id, "run-1");
        assert!(confirmed.dispatch_now.is_none(), "the thread is still busy");
        assert!(q.confirm_claim(claim).is_none(), "confirm is one-shot");
        assert!(q.claim_for_injection("t", "run-1", |_| Injection::Skip).is_none());
        assert!(q.claim_for_injection("missing", "r", |_| Injection::Deliver).is_none());
    }

    #[test]
    fn releases_in_any_order_restore_admission_order() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        for id in ["coder1", "reviewer1", "coder2", "reviewer2"] {
            q.admit(msg(id, "t"));
        }
        let by_prefix = |p: &'static str| {
            move |m: &QueuedMessage| {
                if m.id.starts_with(p) { Injection::Deliver } else { Injection::Skip }
            }
        };
        let (coder, _) = q.claim_for_injection("t", "run-coder", by_prefix("coder")).unwrap();
        let (reviewer, _) = q.claim_for_injection("t", "run-rev", by_prefix("reviewer")).unwrap();
        assert!(ids(&q, "t").is_empty());

        // Released in reverse admission order: still restored oldest-first.
        q.release_claim(reviewer);
        assert_eq!(ids(&q, "t"), ["reviewer1", "reviewer2"]);
        q.release_claim(coder);
        assert_eq!(ids(&q, "t"), ["coder1", "reviewer1", "coder2", "reviewer2"]);
        // Releasing an already-released or unknown claim is a no-op.
        assert!(q.release_claim(coder).conversation_id.is_none());

        // A new message admitted meanwhile stays behind the restored ones.
        let (c, _) = q.claim_for_injection("t", "run-coder", by_prefix("coder")).unwrap();
        q.admit(msg("coder3", "t"));
        let rel = q.release_run_claims("run-coder");
        assert_eq!(rel.len(), 1);
        assert_eq!(ids(&q, "t"), ["coder1", "reviewer1", "coder2", "reviewer2", "coder3"]);
        assert!(q.confirm_claim(c).is_none(), "a released claim can't be confirmed");
    }

    #[test]
    fn one_outstanding_claim_per_run() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let (first, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        q.admit(msg("b", "t"));
        // "b" can't be delivered ahead of "a" while "a" might still be released.
        assert!(q.claim_for_injection("t", "run", |_| Injection::Deliver).is_none());
        assert!(q.claim_is_live(first));
        q.confirm_claim(first).unwrap();
        assert!(!q.claim_is_live(first));
        let (_, taken) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert_eq!(taken[0].id, "b");
    }

    #[test]
    fn rotation_filters_mixed_claims_before_and_during_transmit() {
        for transmitting in [false, true] {
            let q = ThreadQueue::default();
            q.admit(msg("running", "t")).unwrap();
            q.admit(msg("before", "t"));
            let mut stale = msg("stale", "t");
            stale.scratch = Some(("slug".into(), 0));
            q.admit(stale);
            let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
            if transmitting {
                assert!(q.begin_transmit(claim));
            }
            q.admit(msg("after", "t"));
            q.invalidate_scratch_generation("t", "slug", 1);
            assert!(!q.begin_transmit(claim));
            assert_eq!(q.claim_is_live(claim), transmitting);
            q.release_claim(claim);
            assert_eq!(ids(&q, "t"), ["before", "after"]);
        }
    }

    #[test]
    fn transmitting_claims_belong_to_their_transport() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert!(q.begin_transmit(claim));
        // The run ending mid-send leaves the claim with the transport...
        assert!(q.release_run_claims("run").is_empty());
        assert!(ids(&q, "t").is_empty());
        // ...which confirms it on success.
        assert!(q.confirm_claim(claim).is_some());

        // On failure the transport releases it, and the message is queued again.
        q.admit(msg("b", "t"));
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert!(q.begin_transmit(claim));
        assert!(q.release_run_claims("run").is_empty());
        assert!(q.release_claim(claim).conversation_id.is_some());
        assert_eq!(ids(&q, "t"), ["b"]);

        // A claim released before sending starts can't be handed to a transport.
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert_eq!(q.release_run_claims("run").len(), 1);
        assert!(!q.begin_transmit(claim));

        // Deleting the thread still drops a transmitting claim.
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert!(q.begin_transmit(claim));
        assert!(q.clear("t"));
        assert!(q.confirm_claim(claim).is_none());
        assert!(ids(&q, "t").is_empty());
    }

    /// Review #175: A (mid-turn) and B (next turn) are queued; A is being transmitted when
    /// the run ends and the thread's last busy count is released.
    fn transmitting_a_when_the_turn_ends(q: &ThreadQueue) -> u64 {
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let mut b = msg("b", "t");
        b.deliver_mid_turn = false;
        q.admit(b);
        let classify = |m: &QueuedMessage| if m.deliver_mid_turn { Injection::Deliver } else { Injection::Block };
        let (claim, taken) = q.claim_for_injection("t", "run", classify).unwrap();
        assert_eq!(taken[0].id, "a");
        assert!(q.begin_transmit(claim));
        assert!(q.release_run_claims("run").is_empty());
        assert!(q.exit("t").is_none(), "B must not start while A's transmission is unsettled");
        assert!(q.is_busy("t"), "held by the transmission");
        assert!(q.admit(msg("c", "t")).is_none(), "new messages queue behind B");
        assert_eq!(ids(&q, "t"), ["b", "c"]);
        claim
    }

    #[test]
    fn failed_transmission_runs_before_messages_queued_after_it() {
        let q = ThreadQueue::default();
        let claim = transmitting_a_when_the_turn_ends(&q);
        let released = q.release_claim(claim);
        assert_eq!(released.dispatch_now.unwrap().id, "a");
        assert_eq!(ids(&q, "t"), ["b", "c"]);
        assert!(q.exit("t").map(|m| m.id) == Some("b".into()));
        assert!(q.exit("t").map(|m| m.id) == Some("c".into()));
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn successful_transmission_resumes_draining() {
        let q = ThreadQueue::default();
        let claim = transmitting_a_when_the_turn_ends(&q);
        let confirmed = q.confirm_claim(claim).unwrap();
        assert_eq!(confirmed.claim.messages[0].id, "a");
        assert_eq!(confirmed.dispatch_now.unwrap().id, "b");
        assert_eq!(ids(&q, "t"), ["c"]);
        assert!(q.exit("t").map(|m| m.id) == Some("c".into()));
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn transmission_hold_is_per_thread_and_ends_when_cleared() {
        let q = ThreadQueue::default();
        let claim = transmitting_a_when_the_turn_ends(&q);
        assert_eq!(q.admit(msg("other", "u")).unwrap().id, "other", "other threads aren't held");
        assert!(q.clear("t"));
        assert!(!q.is_busy("t"));
        assert!(q.confirm_claim(claim).is_none());
        assert_eq!(q.admit(msg("d", "t")).unwrap().id, "d");
    }

    /// Review #181: `run-1` begins transmitting A, then ends and a replacement `run-2` enters
    /// the thread before A settles; `run-2` must not claim B while A is unsettled.
    fn transmitting_a_before_replacement_run(q: &ThreadQueue) -> u64 {
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let (claim_a, taken) = q
            .claim_for_injection("t", "run-1", |_| Injection::Deliver)
            .unwrap();
        assert_eq!(taken[0].id, "a");
        q.admit(msg("b", "t"));
        assert!(q.begin_transmit(claim_a));
        assert!(q.release_run_claims("run-1").is_empty());
        assert!(q.exit("t").is_none(), "held by A's transmission");

        q.enter("t");
        assert!(
            q.claim_for_injection("t", "run-2", |_| Injection::Deliver)
                .is_none(),
            "replacement run must not claim B while A is transmitting"
        );
        assert_eq!(ids(q, "t"), ["b"]);
        claim_a
    }

    #[test]
    fn replacement_run_cannot_claim_while_earlier_transmission_is_unsettled() {
        // Other threads remain free to claim mid-turn messages while "t" is held, and failed
        // settlement while run-2 is active restores A ahead of B.
        let q = ThreadQueue::default();
        let claim_a = transmitting_a_before_replacement_run(&q);
        q.admit(msg("u-running", "u")).unwrap();
        q.admit(msg("u-a", "u"));
        let (u_claim, u_taken) = q
            .claim_for_injection("u", "run-u", |_| Injection::Deliver)
            .unwrap();
        assert_eq!(u_taken[0].id, "u-a");
        assert!(q.confirm_claim(u_claim).unwrap().dispatch_now.is_none());
        assert!(q.exit("u").is_none());
        assert!(!q.is_busy("u"));

        let released = q.release_claim(claim_a);
        assert!(released.dispatch_now.is_none(), "run-2 still holds the thread busy");
        assert_eq!(ids(&q, "t"), ["a", "b"]);
        let (claim_2, taken) = q
            .claim_for_injection("t", "run-2", |_| Injection::Deliver)
            .unwrap();
        let taken_ids: Vec<_> = taken.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(taken_ids, ["a", "b"]);
        assert!(q.confirm_claim(claim_2).unwrap().dispatch_now.is_none());
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));

        // Successful settlement while run-2 is active lets run-2 claim B afterward.
        let q = ThreadQueue::default();
        let claim_a = transmitting_a_before_replacement_run(&q);
        let confirmed = q.confirm_claim(claim_a).unwrap();
        assert!(confirmed.dispatch_now.is_none(), "run-2 still holds the thread busy");
        assert_eq!(ids(&q, "t"), ["b"]);
        let (claim_2, taken) = q
            .claim_for_injection("t", "run-2", |_| Injection::Deliver)
            .unwrap();
        let taken_ids: Vec<_> = taken.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(taken_ids, ["b"]);
        assert!(q.confirm_claim(claim_2).unwrap().dispatch_now.is_none());
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));

        // Replacement run exits before failed settlement: A is dispatched first, then B.
        let q = ThreadQueue::default();
        let claim_a = transmitting_a_before_replacement_run(&q);
        assert!(q.exit("t").is_none(), "B still waits for A's transmission");
        assert!(q.is_busy("t"));
        assert_eq!(q.release_claim(claim_a).dispatch_now.unwrap().id, "a");
        assert_eq!(ids(&q, "t"), ["b"]);
        assert_eq!(q.exit("t").unwrap().id, "b");
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));

        // Replacement run exits before successful settlement: B resumes draining immediately.
        let q = ThreadQueue::default();
        let claim_a = transmitting_a_before_replacement_run(&q);
        assert!(q.exit("t").is_none(), "B still waits for A's transmission");
        assert!(q.is_busy("t"));
        assert_eq!(q.confirm_claim(claim_a).unwrap().dispatch_now.unwrap().id, "b");
        assert!(ids(&q, "t").is_empty());
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn another_run_cannot_overtake_unconfirmed_same_role_claim() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("coder1", "t"));
        let by_prefix = |p: &'static str| {
            move |m: &QueuedMessage| {
                if m.id.starts_with(p) { Injection::Deliver } else { Injection::Skip }
            }
        };
        let (claim_1, taken) = q
            .claim_for_injection("t", "run-1", by_prefix("coder"))
            .unwrap();
        assert_eq!(taken[0].id, "coder1");
        q.admit(msg("coder2", "t"));
        q.admit(msg("reviewer1", "t"));

        // A second coder run cannot claim coder2 ahead of run-1's unconfirmed coder1.
        assert!(
            q.claim_for_injection("t", "run-2", by_prefix("coder"))
                .is_none()
        );
        // An unrelated role's claim is still allowed before transmission starts.
        let (rev_claim, rev_taken) = q
            .claim_for_injection("t", "run-rev", by_prefix("reviewer"))
            .unwrap();
        assert_eq!(rev_taken[0].id, "reviewer1");
        assert!(q.confirm_claim(rev_claim).unwrap().dispatch_now.is_none());

        assert!(q.release_claim(claim_1).dispatch_now.is_none());
        let (claim_2, taken_2) = q
            .claim_for_injection("t", "run-2", by_prefix("coder"))
            .unwrap();
        let taken_ids: Vec<_> = taken_2.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(taken_ids, ["coder1", "coder2"]);
        assert!(q.confirm_claim(claim_2).unwrap().dispatch_now.is_none());
        assert!(q.exit("t").is_none());
        assert!(!q.is_busy("t"));
    }

    #[test]
    fn clear_also_drops_outstanding_claims() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert!(q.clear("t"));
        assert!(!q.claim_is_live(claim), "a cleared claim must not be sent");
        assert!(q.release_claim(claim).conversation_id.is_none());
        assert!(q.release_run_claims("run").is_empty());
        assert!(ids(&q, "t").is_empty(), "cleared messages must not come back");
    }

    #[test]
    fn release_after_thread_went_idle_dispatches_immediately() {
        let q = ThreadQueue::default();
        q.admit(msg("running", "t")).unwrap();
        q.admit(msg("a", "t"));
        let (claim, _) = q.claim_for_injection("t", "run", |_| Injection::Deliver).unwrap();
        assert_eq!(q.exit("t"), None, "nothing visible left to drain");
        assert!(!q.is_busy("t"));
        let r = q.release_claim(claim);
        assert_eq!(r.dispatch_now.map(|m| m.id), Some("a".into()));
        assert!(q.is_busy("t"), "busy for the message being dispatched");
    }

    #[test]
    fn every_mutation_advances_the_revision() {
        let q = ThreadQueue::default();
        let r0 = q.snapshot().0;
        q.admit(msg("a", "t"));
        let r1 = q.list("t").0;
        q.admit(msg("b", "t"));
        let r2 = q.list("t").0;
        q.update("b", "x".into());
        let r3 = q.list("t").0;
        q.set_deliver_mid_turn("b", false);
        let r4 = q.list("t").0;
        q.remove("b");
        let r5 = q.list("t").0;
        assert!(r0 < r1 && r1 < r2 && r2 < r3 && r3 < r4 && r4 < r5);
    }

    #[test]
    fn coalesces_consecutive_same_role_queued_messages_and_stops_on_different_role() {
        let q = ThreadQueue::default();
        let mut m0 = msg("running", "t");
        m0.explicit_roles = Some(vec!["Coder".into()]);
        q.admit(m0).unwrap();

        let mut m1 = msg("m1", "t");
        m1.explicit_roles = Some(vec!["Coder".into()]);
        m1.content = "Fix #10".into();
        let mut m2 = msg("m2", "t");
        m2.explicit_roles = Some(vec!["coder".into()]);
        m2.content = "Also update #11".into();
        let mut m3 = msg("m3", "t");
        m3.explicit_roles = Some(vec!["Reviewer".into()]);
        m3.content = "Review #10".into();

        q.admit(m1);
        q.admit(m2);
        q.admit(m3);

        let merged = q.exit_with_coalesce("t", true).unwrap();
        assert_eq!(merged.id, "m1");
        assert_eq!(merged.content, "Fix #10\n\nAlso update #11");
        assert_eq!(ids(&q, "t"), vec!["m3"]);

        let next = q.exit_with_coalesce("t", true).unwrap();
        assert_eq!(next.id, "m3");
        assert!(ids(&q, "t").is_empty());
    }
}
