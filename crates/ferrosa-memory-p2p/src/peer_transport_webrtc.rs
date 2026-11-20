//! MAAS-T-25b — concrete `webrtc-rs` binding for the peer-transport seam.
//!
//! This module is compiled only under the `webrtc-transport` feature. It wires
//! the dependency-free transport core in `crate::peer_transport` to a real `webrtc-rs`
//! data channel, through the stack's library-neutral
//! [`RtcChannel`](ferrosa_peer_path::stack::RtcChannel):
//!
//! - [`crate::peer_transport::webrtc::RtcDataChannel`] implements
//!   [`crate::peer_transport::DataChannel`] over an `RtcChannel` — its state
//!   → `is_open`, `buffered` + its room under the send mark →
//!   `wait_buffered_below`, `send_bytes` → `send`. A [`crate::peer_transport::PeerTransport`] built
//!   on it inherits
//!   the MR-P2P-03/04/05/06 guarantees unchanged.
//! - [`crate::peer_transport::webrtc::PackReceiver`] is the inbound half: it
//!   feeds each inbound message through [`crate::peer_transport::decode_frame`]
//!   → bounded [`crate::peer_transport::ChunkAssembler`] →
//!   [`crate::pack::PackRef`] deserialize → [`crate::learner_ingest::ingest_pack`] (which
//!   AEAD-verifies before parse — T-33/T-27). Every outcome is recorded in a
//!   [`crate::peer_transport::webrtc::ReceiverHealth`] snapshot so failures are
//!   observable, never silent.
//!
//! # Wire protocol
//!
//! A sealed [`crate::pack::PackRef`] is serialized once and split into
//! ≤`max_frame_payload` byte chunks
//! ([`crate::peer_transport::webrtc::pack_ref_to_wire_chunks`]); each chunk is framed and sent by
//! the transport core. The receiver reassembles the bytes (bounded), then
//! deserializes and ingests. The transport-layer chunking is independent of the
//! AEAD `SealedChunk`s *inside* the `PackRef` — framing is pure MTU sizing and
//! carries ciphertext only.

#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::indexing_slicing)]
#![deny(clippy::panic)]
#![deny(clippy::await_holding_lock)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwapOption;

use ferrosa_peer_path::stack::{ChannelInbox, ChannelState, InboxEnd, RtcChannel};
use tokio::sync::Mutex as AsyncMutex;

use super::{
    AssemblerLimits, ChunkAssembler, DataChannel, PeerTransport, TransportError, decode_frame,
};
use crate::learner_ingest::{ChannelAttestation, PackApplyStore, ingest_pack};
use crate::pack::PackRef;
use crate::pack_crypto::{CipherFloor, Secret};

// ─────────────────────────────────────────────────────────────────────────
// Send side: RtcChannel → DataChannel
// ─────────────────────────────────────────────────────────────────────────

/// Concrete [`DataChannel`] backed by the stack's [`RtcChannel`].
///
/// Construct with [`RtcDataChannel::attach`], naming the send mark its
/// connection was built with.
#[derive(Clone)]
pub struct RtcDataChannel {
    inner: RtcChannel,
    /// The connection's send mark: the channel's own room wait resolves at
    /// exactly this many bytes outstanding.
    send_mark: usize,
    /// Hard cap on `wait_buffered_below` iterations (Power-of-10 R2: bounded).
    max_waits: u32,
}

impl RtcDataChannel {
    /// Attach to an open-or-opening channel.
    ///
    /// `send_mark` is the [`ChannelPolicy::send_mark`](ferrosa_peer_path::stack::ChannelPolicy::send_mark)
    /// its connection was built with. It should equal the
    /// [`super::SendLimits::max_buffered_bytes`] the [`PeerTransport`] is
    /// configured with: then backpressure waits on the channel's own room,
    /// level triggered, rather than polling.
    #[must_use]
    pub fn attach(inner: RtcChannel, send_mark: usize) -> Self {
        Self {
            inner,
            send_mark,
            max_waits: 10_000,
        }
    }

    /// The wrapped channel, e.g. to query `label()` or `close()`.
    pub fn inner(&self) -> &RtcChannel {
        &self.inner
    }
}

impl DataChannel for RtcDataChannel {
    fn is_open(&self) -> bool {
        self.inner.current_state() == ChannelState::Open
    }

    async fn wait_buffered_below(&self, threshold: usize) {
        // Bounded wait (R2). At or over the send mark, the channel's room is
        // exactly "no more than the mark outstanding", so one wait suffices;
        // under it, the room would resolve early, so the count is re-read on
        // a short sleep instead.
        let mut waits = 0u32;
        loop {
            match self.inner.buffered().await {
                Ok(buffered) if buffered > threshold => {}
                Ok(_) => return,
                // Gone: the next send fails by name, so there is nothing to
                // wait for here.
                Err(_closed) => return,
            }
            if threshold >= self.send_mark {
                if self.inner.room().await.is_err() {
                    return;
                }
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            waits += 1;
            if waits >= self.max_waits {
                tracing::warn!(
                    threshold,
                    "wait_buffered_below hit iteration cap; proceeding (best-effort backpressure)"
                );
                return;
            }
        }
    }

    async fn send(&self, frame: &[u8]) -> Result<(), TransportError> {
        self.inner
            .send_bytes(frame)
            .await
            .map(|_sent| ())
            .map_err(TransportError::ChannelSend)
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Wire helpers (producer side)
// ─────────────────────────────────────────────────────────────────────────

/// Errors producing wire chunks from a [`PackRef`].
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("failed to serialize PackRef for the wire: {0}")]
    Serialize(String),
    #[error("max_frame_payload must be non-zero")]
    ZeroChunkSize,
}

/// Serialize a sealed [`PackRef`] and split it into ≤`max_frame_payload`-byte
/// chunks ready for [`PeerTransport::send_pack`]. Carries ciphertext + metadata
/// only (the `PackRef` itself holds no plaintext or key).
pub fn pack_ref_to_wire_chunks(
    pack_ref: &PackRef,
    max_frame_payload: usize,
) -> Result<Vec<Vec<u8>>, WireError> {
    if max_frame_payload == 0 {
        return Err(WireError::ZeroChunkSize);
    }
    let bytes = serde_json::to_vec(pack_ref).map_err(|e| WireError::Serialize(e.to_string()))?;
    Ok(bytes
        .chunks(max_frame_payload)
        .map(|c| c.to_vec())
        .collect())
}

/// Errors from [`send_pack_ref`].
#[derive(Debug, thiserror::Error)]
pub enum SendPackError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Serialize, chunk, and send a sealed [`PackRef`] over a [`PeerTransport`].
/// Inherits the transport's ordering, bounds, backpressure, and
/// cancellation-safety guarantees.
pub async fn send_pack_ref<C: DataChannel>(
    transport: &mut PeerTransport<C>,
    pack_ref: &PackRef,
    max_frame_payload: usize,
) -> Result<(), SendPackError> {
    let chunks = pack_ref_to_wire_chunks(pack_ref, max_frame_payload)?;
    transport.send_pack(&chunks).await?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// Receive side: inbox → assemble → ingest
// ─────────────────────────────────────────────────────────────────────────

/// Observable health of a [`PackReceiver`]. Every frame and pack outcome is
/// counted, and the most recent error is retained so a failing receive path is
/// visible in a health check rather than silently dropping data.
#[derive(Debug, Default, Clone)]
pub struct ReceiverHealth {
    /// Frames handed to the receiver.
    pub frames_received: u64,
    /// Frames rejected at decode or assembly (bounded/ malformed input).
    pub frames_rejected: u64,
    /// Packs fully reassembled and ingested.
    pub packs_applied: u64,
    /// Packs that reassembled but failed deserialize/AEAD/ingest.
    pub packs_failed: u64,
    /// Most recent error message, if any.
    pub last_error: Option<String>,
}

/// Lock-free storage behind [`ReceiverHealth`]: one atomic per counter and an
/// atomically swapped last error, so no update can be lost to a poisoned or
/// contended lock.
#[derive(Default)]
struct HealthCounters {
    frames_received: AtomicU64,
    frames_rejected: AtomicU64,
    packs_applied: AtomicU64,
    packs_failed: AtomicU64,
    last_error: ArcSwapOption<String>,
}

impl HealthCounters {
    /// Each counter is read on its own; a snapshot taken while frames are
    /// in flight is not one consistent cut, but no count is ever lost.
    fn snapshot(&self) -> ReceiverHealth {
        ReceiverHealth {
            frames_received: self.frames_received.load(Ordering::Relaxed),
            frames_rejected: self.frames_rejected.load(Ordering::Relaxed),
            packs_applied: self.packs_applied.load(Ordering::Relaxed),
            packs_failed: self.packs_failed.load(Ordering::Relaxed),
            last_error: self.last_error.load_full().map(|e| e.as_ref().clone()),
        }
    }

    fn frame_received(&self) {
        self.frames_received.fetch_add(1, Ordering::Relaxed);
    }

    fn frame_rejected(&self, error: String) {
        self.frames_rejected.fetch_add(1, Ordering::Relaxed);
        self.last_error.store(Some(Arc::new(error)));
    }

    fn pack_applied(&self) {
        self.packs_applied.fetch_add(1, Ordering::Relaxed);
    }

    fn pack_failed(&self, error: String) {
        self.packs_failed.fetch_add(1, Ordering::Relaxed);
        self.last_error.store(Some(Arc::new(error)));
    }
}

/// Inbound pack receiver: bounded reassembly + AEAD-verified ingest.
///
/// Generic over the learner [`PackApplyStore`]. Shareable via `Arc`, and
/// served from a channel's inbox by [`serve`].
///
/// [`serve`]: PackReceiver::serve
pub struct PackReceiver<S: PackApplyStore> {
    assembler: AsyncMutex<ChunkAssembler>,
    limits: AssemblerLimits,
    max_frame_payload: usize,
    store: S,
    ikm: Secret,
    attestation: ChannelAttestation,
    floor: CipherFloor,
    health: HealthCounters,
}

impl<S: PackApplyStore> PackReceiver<S> {
    /// Create a receiver. `ikm` is the shared input keying material the pack was
    /// sealed with; `attestation` carries the channel-vouched peer fingerprints
    /// (T-29) the ingest path trusts over the pack's self-claim.
    pub fn new(
        store: S,
        ikm: Secret,
        attestation: ChannelAttestation,
        floor: CipherFloor,
        limits: AssemblerLimits,
        max_frame_payload: usize,
    ) -> Self {
        Self {
            assembler: AsyncMutex::new(ChunkAssembler::new(limits)),
            limits,
            max_frame_payload,
            store,
            ikm,
            attestation,
            floor,
            health: HealthCounters::default(),
        }
    }

    /// Snapshot the current health counters.
    pub fn health(&self) -> ReceiverHealth {
        self.health.snapshot()
    }

    /// Handle one framed wire message: decode → bounded-assemble → (on
    /// completion) deserialize + ingest. All failures are recorded in health and
    /// drop the offending input; a tampered or oversized peer can never apply
    /// memory or exhaust it.
    pub async fn handle_frame_bytes(&self, raw: &[u8]) {
        self.health.frame_received();

        let frame = match decode_frame(raw, self.max_frame_payload) {
            Ok(f) => f,
            Err(e) => {
                self.health.frame_rejected(format!("decode: {e}"));
                return;
            }
        };

        // Bounded reassembly. The async lock guard is held only for synchronous
        // assembler ops and dropped before any ingest await (no lock across
        // await — MR-P2P transport actor rule).
        let assembled: Option<Vec<u8>> = {
            let mut asm = self.assembler.lock().await;
            if let Err(e) = asm.accept(frame) {
                drop(asm);
                self.health.frame_rejected(format!("assemble: {e}"));
                return;
            }
            if asm.is_complete() {
                let done = std::mem::replace(&mut *asm, ChunkAssembler::new(self.limits));
                match done.into_assembled() {
                    Ok(bytes) => Some(bytes),
                    Err(e) => {
                        self.health.pack_failed(format!("reassemble: {e}"));
                        None
                    }
                }
            } else {
                None
            }
        };

        let Some(bytes) = assembled else {
            return;
        };

        let pack_ref: PackRef = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(e) => {
                self.health.pack_failed(format!("deserialize PackRef: {e}"));
                return;
            }
        };

        // ingest_pack AEAD-verifies before parse and cross-checks the attested
        // peers (T-33/T-27). It is the only place a pack becomes visible.
        match ingest_pack(
            &self.store,
            &pack_ref,
            &self.ikm,
            &self.attestation,
            self.floor,
        )
        .await
        {
            Ok(_outcome) => self.health.pack_applied(),
            Err(e) => self.health.pack_failed(format!("ingest: {e}")),
        }
    }
}

impl<S: PackApplyStore + Send + Sync + 'static> PackReceiver<S> {
    /// Feed every message on a channel's inbox through
    /// [`handle_frame_bytes`], one at a time, until the channel ends.
    ///
    /// One at a time is the backpressure: while a frame is being ingested the
    /// inbox fills, and a channel built with `Overflow::Backpressure` then
    /// stops reading the association rather than dropping anything.
    ///
    /// [`handle_frame_bytes`]: PackReceiver::handle_frame_bytes
    pub async fn serve(self: Arc<Self>, mut inbox: ChannelInbox) {
        loop {
            match inbox.recv().await {
                Ok(message) => self.handle_frame_bytes(&message.data).await,
                Err(InboxEnd::Closed) => return,
                Err(InboxEnd::Overflowed) => {
                    self.health
                        .pack_failed("inbound queue overflowed; channel closed".into());
                    tracing::warn!("pack channel closed: inbound queue overflowed");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    use chrono::Utc;
    use ferrosa_memory_core::remote_identity::{
        InstanceId, InstanceSigningIdentity, PublicKeyFingerprint,
    };
    use ferrosa_memory_core::types::{EntityEntry, MemoryState};
    use uuid::Uuid;

    use crate::learner_ingest::{FlipOutcome, StagedPack};
    use crate::pack::{CipherSuite, PackProvenanceEnvelope};
    use crate::peer_transport::SendLimits;
    use crate::replication::{PackBuildParams, TeacherSelection, build_and_seal};

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn fingerprint(seed: u128) -> PublicKeyFingerprint {
        InstanceSigningIdentity::generate(InstanceId(id(seed)))
            .public_identity()
            .public_key_fingerprint
    }

    fn entity(entity_id: Uuid) -> EntityEntry {
        EntityEntry {
            tenant_id: id(99),
            entity_id,
            session_id: id(1),
            entity_name: format!("e{entity_id}"),
            entity_type: "concept".into(),
            context_snippet: "ctx".into(),
            entity_embedding: None,
            confidence: 0.9,
            state: MemoryState::Active,
            created_at: Utc::now(),
            ..Default::default()
        }
    }

    /// Minimal in-memory apply store.
    #[derive(Default)]
    struct MemStore {
        applied: StdMutex<HashMap<Uuid, crate::learner_ingest::AppliedVersion>>,
        flips: StdMutex<u64>,
    }

    impl PackApplyStore for MemStore {
        async fn last_applied(
            &self,
            pack_id: Uuid,
        ) -> anyhow::Result<Option<crate::learner_ingest::AppliedVersion>> {
            Ok(self.applied.lock().unwrap().get(&pack_id).cloned())
        }
        async fn stage(&self, _staged: &StagedPack) -> anyhow::Result<()> {
            Ok(())
        }
        async fn flip(&self, staged: &StagedPack) -> anyhow::Result<FlipOutcome> {
            let mut applied = self.applied.lock().unwrap();
            if let Some(current) = applied.get(&staged.pack_id)
                && current.pack_version >= staged.pack_version
            {
                return Ok(FlipOutcome::NotApplied {
                    current: current.clone(),
                });
            }
            applied.insert(
                staged.pack_id,
                crate::learner_ingest::AppliedVersion::of(staged)?,
            );
            *self.flips.lock().unwrap() += 1;
            Ok(FlipOutcome::Applied)
        }
    }

    fn envelope() -> PackProvenanceEnvelope {
        PackProvenanceEnvelope {
            teacher_instance_id: InstanceId(id(2)),
            teacher_fingerprint: fingerprint(2),
            learner_fingerprint: fingerprint(3),
            request_id: None,
            source_namespace: "ns".into(),
        }
    }

    /// Build + seal a real pack and return (PackRef, ikm bytes, attestation).
    fn sealed_pack() -> (PackRef, Vec<u8>, ChannelAttestation) {
        let env = envelope();
        let created = Utc::now();
        let params = PackBuildParams {
            pack_id: id(1000),
            pack_version: 3,
            cipher_suite: CipherSuite::Aes256Gcm,
            engine_version: "ferrosa-test".into(),
            embedding_model: "test-embed".into(),
            embedding_dim: 4,
            summary_first: false,
            created_at: created,
            ttl_expires_at: Some(created + chrono::Duration::hours(1)),
            provenance: env.clone(),
        };
        let selection = TeacherSelection {
            entities: vec![entity(id(1)), entity(id(2))],
            ..Default::default()
        };
        let ikm_bytes = vec![7u8; 32];
        let (pack_ref, _report) = build_and_seal(
            &selection,
            &params,
            &Secret::new(ikm_bytes.clone()),
            64,
            CipherFloor::default(),
        )
        .expect("seal");
        let attestation = ChannelAttestation {
            attested_teacher: env.teacher_fingerprint.clone(),
            attested_learner: env.learner_fingerprint.clone(),
            remote_id: id(555),
        };
        (pack_ref, ikm_bytes, attestation)
    }

    fn receiver(ikm_bytes: Vec<u8>, attestation: ChannelAttestation) -> PackReceiver<MemStore> {
        PackReceiver::new(
            MemStore::default(),
            Secret::new(ikm_bytes),
            attestation,
            CipherFloor::default(),
            AssemblerLimits {
                max_chunks: 4096,
                max_total_bytes: 8 * 1024 * 1024,
                max_frame_payload: 16 * 1024,
            },
            512,
        )
    }

    // Full path: seal → wire-chunk → frame → decode → assemble → ingest.
    #[tokio::test]
    async fn full_path_applies_pack() {
        let (pack_ref, ikm, att) = sealed_pack();
        let recv = receiver(ikm, att);

        // Producer: serialize + chunk + frame exactly as the transport would.
        let payload_chunks = pack_ref_to_wire_chunks(&pack_ref, 512).expect("chunks");
        assert!(payload_chunks.len() > 1, "pack should span multiple frames");
        let total = payload_chunks.len() as u32;
        for (i, payload) in payload_chunks.iter().enumerate() {
            let framed = super::super::encode_frame(i as u32, total, payload, 16 * 1024).unwrap();
            recv.handle_frame_bytes(&framed).await;
        }

        let h = recv.health();
        assert_eq!(h.packs_applied, 1, "pack applied exactly once: {h:?}");
        assert_eq!(h.packs_failed, 0);
        assert_eq!(*recv.store.flips.lock().unwrap(), 1);
        assert_eq!(
            recv.store
                .applied
                .lock()
                .unwrap()
                .get(&id(1000))
                .map(|a| a.pack_version),
            Some(3)
        );
    }

    // Tampering a ciphertext byte must fail AEAD inside ingest → no apply.
    #[tokio::test]
    async fn tampered_ciphertext_does_not_apply() {
        let (mut pack_ref, ikm, att) = sealed_pack();
        // Flip a byte of the first sealed chunk's ciphertext.
        pack_ref.chunks[0].ciphertext[0] ^= 0xff;
        let recv = receiver(ikm, att);

        let payload_chunks = pack_ref_to_wire_chunks(&pack_ref, 512).expect("chunks");
        let total = payload_chunks.len() as u32;
        for (i, payload) in payload_chunks.iter().enumerate() {
            let framed = super::super::encode_frame(i as u32, total, payload, 16 * 1024).unwrap();
            recv.handle_frame_bytes(&framed).await;
        }

        let h = recv.health();
        assert_eq!(h.packs_applied, 0, "tampered pack must not apply");
        assert_eq!(h.packs_failed, 1);
        assert!(h.last_error.unwrap().contains("ingest"));
        assert_eq!(*recv.store.flips.lock().unwrap(), 0);
    }

    // An oversized declared total is rejected by the bounded assembler; memory
    // stays bounded and nothing applies.
    #[tokio::test]
    async fn oversized_total_rejected_bounded() {
        let (_pack_ref, ikm, att) = sealed_pack();
        let recv = PackReceiver::new(
            MemStore::default(),
            Secret::new(ikm),
            att,
            CipherFloor::default(),
            AssemblerLimits {
                max_chunks: 4, // tiny cap
                max_total_bytes: 64,
                max_frame_payload: 64,
            },
            512,
        );
        // Frame declares total = 9 chunks, above the assembler's max_chunks (4).
        let framed = super::super::encode_frame(0, 9, b"some-bytes", 16 * 1024).unwrap();
        recv.handle_frame_bytes(&framed).await;

        let h = recv.health();
        assert_eq!(h.frames_received, 1);
        assert_eq!(h.frames_rejected, 1);
        assert_eq!(h.packs_applied, 0);
        assert!(h.last_error.unwrap().contains("assemble"));
    }

    // Follow-up 6 — health is lock-free: callers on many threads at once each
    // land their count, and there is no lock a panicking update could poison
    // to make later outcomes vanish (the old `if let Ok(..) = lock()` did).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn health_counts_every_frame_from_concurrent_callers() {
        const CALLERS: u64 = 64;
        let (_p, ikm, att) = sealed_pack();
        let recv = Arc::new(receiver(ikm, att));
        let mut tasks = tokio::task::JoinSet::new();
        (0..CALLERS).for_each(|_| {
            let recv = Arc::clone(&recv);
            tasks.spawn(async move { recv.handle_frame_bytes(b"not a frame at all").await });
        });
        while let Some(joined) = tasks.join_next().await {
            joined.expect("caller task");
        }
        let h = recv.health();
        assert_eq!(h.frames_received, CALLERS, "{h:?}");
        assert_eq!(h.frames_rejected, CALLERS, "{h:?}");
        assert!(h.last_error.is_some_and(|e| e.contains("decode")));
    }

    // A malformed frame (bad magic) is dropped, not panicked, and never applies.
    #[tokio::test]
    async fn malformed_frame_dropped() {
        let (_p, ikm, att) = sealed_pack();
        let recv = receiver(ikm, att);
        recv.handle_frame_bytes(b"not a frame at all").await;
        let h = recv.health();
        assert_eq!(h.frames_rejected, 1);
        assert_eq!(h.packs_applied, 0);
        assert!(h.last_error.unwrap().contains("decode"));
    }

    // SendLimits/AssemblerLimits are re-exported sanity (compile-time wiring).
    #[test]
    fn limit_types_wire_together() {
        let _ = SendLimits {
            max_buffered_bytes: 1024,
            max_frame_payload: 512,
            max_chunks: 16,
        };
    }
}
