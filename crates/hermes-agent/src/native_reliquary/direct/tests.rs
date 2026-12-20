use super::Direct;
use reliquary_memory::{
    MemoryTextField, ObservationCitation, ObservationClaim, ObservationId, ObservationProfile,
    ObservationSource, ObservationStanding, ObservationStatus, ObservationTimeScope, RetrievalCut,
    RetrievalObservation, RetrievalPreview, RetrievalRankedHit,
};
use serde_json::{json, Value};

fn observation() -> ObservationClaim {
    let citation = ObservationCitation {
        owner_id: [1; 16],
        history_generation: [2; 32],
        source: ObservationSource::Observation(ObservationId([3; 32])),
        revision: 1,
        body_id: [4; 32],
        field: MemoryTextField::Content,
        start_byte: 0,
        end_byte: 24,
    };
    let support = ObservationCitation {
        source: ObservationSource::Memory([5; 32]),
        body_id: [6; 32],
        ..citation
    };
    ObservationClaim {
        citation,
        proposition: "Quasar needs a flag bit.".into(),
        profile: ObservationProfile::Ordinary,
        status: ObservationStatus::Observed,
        time_scope: ObservationTimeScope::Current,
        validity: None,
        support: vec![support],
        lineage: vec![],
    }
}

fn observation_preview() -> RetrievalPreview {
    let claim = observation();
    let citation = claim.citation;
    RetrievalPreview {
        cut: RetrievalCut {
            owner_id: hex::encode(citation.owner_id),
            owner_kind: "rel",
            rel_turn: 1,
            memory_version: 1,
            graph_version: 0,
            observation_version: Some(1),
            community_generation: None,
            community_graph_version: None,
            profile_id: None,
        },
        phy_cut: None,
        ranked: vec![RetrievalRankedHit::Observation { citation }],
        query: "Quasar".into(),
        temporal_filter: None,
        temporal_evidence: None,
        memories: vec![],
        observations: vec![RetrievalObservation {
            claim,
            standing: ObservationStanding::Current,
            lexical_score: 1.0,
            semantic_score: None,
            combined_score: None,
            freshness: 0,
        }],
        truncated: false,
    }
}

#[test]
fn native_reliquary_direct_observations_preserve_evidence_and_reject_inline_data() {
    let mut preview = observation_preview();
    let claim = &preview.observations[0].claim;
    let output: Value = serde_json::from_str(&Direct::project_preview(&preview).unwrap()).unwrap();
    assert_eq!(
        output,
        json!({
            "memories": [],
            "observations": [{
                "citation": claim.citation,
                "content": "Quasar needs a flag bit.",
                "status": "Observed",
                "time_scope": "Current",
                "evidence": claim.support,
            }],
            "ranked": preview.ranked,
        })
    );

    let mut unsafe_hit = preview.observations[0].clone();
    unsafe_hit.claim.proposition = "data:text/plain; BASE64,QUJD".into();
    preview.observations.push(unsafe_hit);
    let error = Direct::project_preview(&preview).unwrap_err();
    assert!(error.to_string().contains("excluded text"), "{error}");
}
