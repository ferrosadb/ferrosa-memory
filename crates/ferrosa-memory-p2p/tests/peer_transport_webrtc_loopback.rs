//! MAAS-T-25b — loopback integration test for the concrete `webrtc-rs` path.
//!
//! Stands up two in-process peer connections from the stack and performs **real**
//! ICE/DTLS/SCTP over UDP loopback: the offerer seals a pack and sends it
//! through [`RtcDataChannel`] + [`PeerTransport`]; the answerer's
//! [`PackReceiver`] reassembles, AEAD-opens, and ingests it.
//!
//! It needs UDP loopback, so it lives in `needs_loopback_net`: the default
//! nextest profile leaves it out and the CI integration job runs it:
//!
//! ```text
//! cargo nextest run --profile needs_loopback_net -p ferrosa-memory-sync \
//!   --features webrtc-transport --test peer_transport_webrtc_loopback
//! ```

#![cfg(feature = "webrtc-transport")]

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use ferrosa_memory_core::remote_identity::{
    InstanceId, InstanceSigningIdentity, PublicKeyFingerprint,
};
use ferrosa_memory_core::types::{EntityEntry, MemoryState};
use uuid::Uuid;

use ferrosa_memory_p2p::learner_ingest::{
    AppliedVersion, ChannelAttestation, FlipOutcome, PackApplyStore, StagedPack,
};
use ferrosa_memory_p2p::pack::{CipherSuite, PackProvenanceEnvelope, PackRef};
use ferrosa_memory_p2p::pack_crypto::{CipherFloor, Secret};
use ferrosa_memory_p2p::peer_transport::webrtc::{PackReceiver, RtcDataChannel, send_pack_ref};
use ferrosa_memory_p2p::peer_transport::{AssemblerLimits, PeerTransport, SendLimits};
use ferrosa_memory_p2p::replication::{PackBuildParams, TeacherSelection, build_and_seal};

use ferrosa_peer_path::stack::{
    AddressFamilies, ChannelPolicy, Gathering, InboundPolicy, OfferGathering, Overflow,
    PeerProfile, PeerStack,
};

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

#[derive(Default)]
struct MemStore {
    applied: std::sync::Mutex<std::collections::HashMap<Uuid, AppliedVersion>>,
}

impl PackApplyStore for MemStore {
    async fn last_applied(&self, pack_id: Uuid) -> anyhow::Result<Option<AppliedVersion>> {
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
        applied.insert(staged.pack_id, AppliedVersion::of(staged)?);
        Ok(FlipOutcome::Applied)
    }
}

/// Build + seal a real pack; return (PackRef, ikm bytes, attestation).
fn sealed_pack() -> (PackRef, Vec<u8>, ChannelAttestation) {
    let env = PackProvenanceEnvelope {
        teacher_instance_id: InstanceId(id(2)),
        teacher_fingerprint: fingerprint(2),
        learner_fingerprint: fingerprint(3),
        request_id: None,
        source_namespace: "ns".into(),
    };
    let created = Utc::now();
    let params = PackBuildParams {
        pack_id: id(1000),
        pack_version: 5,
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
        entities: vec![entity(id(1)), entity(id(2)), entity(id(3))],
        ..Default::default()
    };
    let ikm = vec![9u8; 32];
    let (pack_ref, _report) = build_and_seal(
        &selection,
        &params,
        &Secret::new(ikm.clone()),
        256,
        CipherFloor::default(),
    )
    .expect("seal");
    let attestation = ChannelAttestation {
        attested_teacher: env.teacher_fingerprint.clone(),
        attested_learner: env.learner_fingerprint.clone(),
        remote_id: id(555),
    };
    (pack_ref, ikm, attestation)
}

/// A pack channel, but the same SCTP over the same kind of path as the control
/// channel, so it is built the one way this system builds a peer connection:
/// through the stack, with the packet budget already applied. IPv4 and the
/// loopback candidate, so ICE completes on a host with no routable interface.
fn build_stack() -> PeerStack {
    PeerStack::build(&PeerProfile {
        families: AddressFamilies::Ipv4,
        loopback: true,
        ice_timeouts: None,
        gathering: Gathering::AllInterfaces,
    })
    .expect("stack")
}

/// What the learner side uses: one frame at a time, never shedding.
/// The pack channel's send mark, and the transport's buffered bound: one
/// number, as `peer_session` builds it.
const SEND_MARK: usize = 256 * 1024;

const POLICY: ChannelPolicy = ChannelPolicy {
    inbound: InboundPolicy {
        capacity: 64,
        overflow: Overflow::Backpressure,
    },
    send_mark: SEND_MARK,
};

mod needs_loopback_net {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_full_pack_send_assemble_open_ingest() {
        // rustls 0.23 needs an explicit process-global CryptoProvider when both
        // ring and aws-lc-rs are present in the dependency tree (they are here).
        // `install_default` fails only when one is already installed, so that is
        // asserted rather than discarded.
        if rustls::crypto::ring::default_provider()
            .install_default()
            .is_err()
        {
            assert!(
                rustls::crypto::CryptoProvider::get_default().is_some(),
                "installing the ring provider failed and no provider is installed"
            );
        }

        let (pack_ref, ikm, attestation) = sealed_pack();

        let stack = build_stack();
        let (pc_off, _refused) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("off pc");
        let (pc_answerer, mut incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("answerer pc");

        let receiver = Arc::new(PackReceiver::new(
            MemStore::default(),
            Secret::new(ikm),
            attestation,
            CipherFloor::default(),
            AssemblerLimits {
                max_chunks: 4096,
                max_total_bytes: 8 * 1024 * 1024,
                max_frame_payload: 16 * 1024,
            },
            16 * 1024,
        ));

        // Offerer: create the data channel. Non-trickle offer and answer: the
        // stack waits for gathering so every host candidate is in the SDP.
        let (dc, _offerer_inbox) = pc_off.create_channel("pack").await.expect("create dc");
        let offer = pc_off.offer(OfferGathering::Complete).await.expect("offer");
        let answer = pc_answerer.answer(&offer).await.expect("answer");
        pc_off.accept_answer(&answer).await.expect("accept answer");

        // Answerer: serve the PackReceiver from the inbound channel's inbox.
        let (_answerer_dc, inbox) = tokio::time::timeout(Duration::from_secs(15), incoming.next())
            .await
            .expect("inbound channel in time")
            .expect("inbound channel");
        tokio::spawn(receiver.clone().serve(inbox));

        dc.wait_open(Duration::from_secs(15))
            .await
            .expect("data channel opened");

        // Send the sealed pack over the real channel through the transport core.
        let max_frame_payload = 16 * 1024usize;
        let rtc = RtcDataChannel::attach(dc.clone(), SEND_MARK);
        let mut transport = PeerTransport::new(
            rtc,
            SendLimits {
                max_buffered_bytes: SEND_MARK,
                max_frame_payload,
                max_chunks: 8192,
            },
        );
        transport.mark_open().expect("mark open");
        send_pack_ref(&mut transport, &pack_ref, max_frame_payload)
            .await
            .expect("send pack");

        // Poll the receiver until it applies the pack (bounded).
        let mut applied = false;
        for _ in 0..100 {
            if receiver.health().packs_applied == 1 {
                applied = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let h = receiver.health();
        assert!(
            applied,
            "receiver should apply exactly one pack; health={h:?}"
        );
        assert_eq!(h.packs_failed, 0, "no failures expected; health={h:?}");

        pc_off.close().await.expect("close offerer");
        pc_answerer.close().await.expect("close answerer");
    }
}
