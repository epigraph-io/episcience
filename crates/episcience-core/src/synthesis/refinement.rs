//! Refinement temperature. SciLink's "simulated-annealing agentic pipelines"
//! hold priors strict at first, then progressively thaw as iterations fail.
//! Episcience adopts the same pattern: the first refinement starts cool
//! (small deltas to the original traversal config); each subsequent
//! refinement thaws further (wider depth, lower relevance threshold). Each
//! refinement's prompts also say why the previous attempt was rejected
//! ([`RefinedSkill`]).

use std::sync::Arc;

use crate::synthesis::skill::{SynthesisSkill, SynthesisStage};
use crate::synthesis::traversal::TraversalConfig;
use crate::synthesis::verifier::{VerificationContext, VerificationOutcome, VerificationReason};

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct RefinementTemperature {
    /// Hops added on top of the request's traversal config. Bounded at 3.
    pub depth_delta: u8,
    /// Multiplier on `relevance_prune` (smaller → keeps more neighbours).
    /// Bounded at 0.4 floor (a relevance threshold below 0.22ish becomes
    /// noise).
    pub relevance_prune_relax: f32,
    /// True after the first reject — the verifier may downgrade strict
    /// rubrics (e.g., "every member must be cited" becomes "at least 50%
    /// of members must be cited"). The default rubric does NOT honor
    /// this knob today; future skill rubrics may.
    pub allow_soft_verifier: bool,
}

impl Default for RefinementTemperature {
    fn default() -> Self {
        Self {
            depth_delta: 0,
            relevance_prune_relax: 1.0,
            allow_soft_verifier: false,
        }
    }
}

impl RefinementTemperature {
    /// Anneal one step. Bounded by the hard ceiling `depth_delta <= 3`.
    pub fn anneal(self) -> Self {
        Self {
            depth_delta: self.depth_delta.saturating_add(1).min(3),
            relevance_prune_relax: (self.relevance_prune_relax * 0.8).max(0.4),
            allow_soft_verifier: true,
        }
    }

    /// True if this temperature has hit the refinement ceiling and no
    /// further annealing should spawn a child.
    pub fn at_ceiling(self) -> bool {
        self.depth_delta >= 3
    }

    /// `config` thawed by this temperature: more hops, a lower relevance
    /// threshold. `config` is the request's own (a refinement child copies it
    /// from its parent), not the parent's thawed one, so the steps do not
    /// compound. The cold default changes nothing.
    pub fn apply(self, config: TraversalConfig) -> TraversalConfig {
        TraversalConfig {
            max_hops: config.max_hops.saturating_add(self.depth_delta),
            relevance_prune: config.relevance_prune * f64::from(self.relevance_prune_relax),
            ..config
        }
    }
}

/// A refinement's skill: the synthesis' own, with the reason the previous
/// attempt was rejected added to its prompt guidance, so the model is not
/// asked the same question again. Everything else is the wrapped skill's.
#[derive(Debug)]
pub struct RefinedSkill {
    inner: Arc<dyn SynthesisSkill>,
    narration: Option<String>,
    composition: Option<String>,
}

impl RefinedSkill {
    /// The most characters of a skill's own rejection text the prompts quote.
    const MAX_DETAIL_CHARS: usize = 500;

    pub fn new(inner: Arc<dyn SynthesisSkill>, rejected_for: &VerificationReason) -> Self {
        // Ids are written without brackets: `[<id>]` is the citation syntax.
        let why = match rejected_for {
            VerificationReason::UncitedMember { claim_id } => {
                format!("the narrative did not cite the cluster member claim {claim_id}")
            }
            VerificationReason::HallucinatedCitation { claim_id } => format!(
                "the narrative cited claim {claim_id}, which is in none of the clusters; \
                 add no citation of your own"
            ),
            // Not the token: it is text the model wrote.
            VerificationReason::AbbreviatedCitation { claim_id, .. } => {
                let of = claim_id.map_or_else(String::new, |id| format!(" of claim {id}"));
                format!("the narrative shortened the id{of}; write an id in full or not at all")
            }
            VerificationReason::KernelContradiction { claim_id } => {
                format!("the narrative contradicted the established claim {claim_id}")
            }
            VerificationReason::SkillRejection { detail } => {
                detail.chars().take(Self::MAX_DETAIL_CHARS).collect()
            }
        };
        let with_note = |stage| {
            let own = inner.section(stage).unwrap_or_default();
            format!("{own}\n\nA previous attempt was rejected: {why}. Do not repeat that mistake.")
                .trim_start()
                .to_string()
        };
        // A narration sees one cluster: a claim id from elsewhere would only
        // invite a foreign citation, which stage 4 refuses.
        let narration = match rejected_for {
            VerificationReason::SkillRejection { .. } => Some(with_note(SynthesisStage::Narration)),
            _ => inner.section(SynthesisStage::Narration).map(str::to_string),
        };
        let composition = Some(with_note(SynthesisStage::Composition));
        Self {
            inner,
            narration,
            composition,
        }
    }
}

#[async_trait::async_trait]
impl SynthesisSkill for RefinedSkill {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn section(&self, stage: SynthesisStage) -> Option<&str> {
        match stage {
            SynthesisStage::Narration => self.narration.as_deref(),
            SynthesisStage::Composition => self.composition.as_deref(),
            _ => self.inner.section(stage),
        }
    }

    fn traversal_config(&self) -> Option<TraversalConfig> {
        self.inner.traversal_config()
    }

    async fn verify(&self, ctx: &VerificationContext<'_>) -> VerificationOutcome {
        self.inner.verify(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_cold() {
        let t = RefinementTemperature::default();
        assert_eq!(t.depth_delta, 0);
        assert_eq!(t.relevance_prune_relax, 1.0);
        assert!(!t.allow_soft_verifier);
        assert!(!t.at_ceiling());
    }

    #[test]
    fn anneal_progresses_monotonically() {
        let t0 = RefinementTemperature::default();
        let t1 = t0.anneal();
        assert_eq!(t1.depth_delta, 1);
        assert!(t1.relevance_prune_relax < t0.relevance_prune_relax);
        assert!(t1.allow_soft_verifier);
        assert!(!t1.at_ceiling());

        let t2 = t1.anneal();
        assert_eq!(t2.depth_delta, 2);
        assert!(t2.relevance_prune_relax < t1.relevance_prune_relax);

        let t3 = t2.anneal();
        assert_eq!(t3.depth_delta, 3);
        assert!(t3.at_ceiling());
    }

    #[test]
    fn anneal_caps_at_3() {
        let mut t = RefinementTemperature::default();
        for _ in 0..10 {
            t = t.anneal();
        }
        assert_eq!(t.depth_delta, 3);
        assert!(t.at_ceiling());
        // relevance_prune_relax has a floor of 0.4.
        assert!((t.relevance_prune_relax - 0.4).abs() < 1e-6);
    }

    /// Kills: either knob left unapplied, and a cold temperature that changes
    /// the request's config.
    #[test]
    fn a_temperature_thaws_the_requests_config() {
        let config = TraversalConfig {
            max_hops: 2,
            relevance_prune: 0.5,
            ..TraversalConfig::default()
        };
        let json = |c: &TraversalConfig| serde_json::to_value(c).unwrap();
        let cold = RefinementTemperature::default().apply(config.clone());
        assert_eq!(json(&cold), json(&config));

        let thawed = RefinementTemperature::default()
            .anneal()
            .anneal()
            .apply(config.clone());
        assert_eq!(thawed.max_hops, 4);
        assert!((thawed.relevance_prune - 0.32).abs() < 1e-6);
        assert_eq!(thawed.edge_types, config.edge_types);
        assert_eq!(thawed.max_subgraph_size, config.max_subgraph_size);
    }

    #[derive(Debug)]
    struct Strict;

    #[async_trait::async_trait]
    impl SynthesisSkill for Strict {
        fn name(&self) -> &'static str {
            "strict"
        }
        fn section(&self, stage: SynthesisStage) -> Option<&str> {
            (stage == SynthesisStage::Narration).then_some("own narration")
        }
        fn traversal_config(&self) -> Option<TraversalConfig> {
            Some(TraversalConfig {
                max_hops: 7,
                ..TraversalConfig::default()
            })
        }
        async fn verify(&self, _: &VerificationContext<'_>) -> VerificationOutcome {
            VerificationOutcome::Accept {
                rubric: "strict".into(),
                evidence: serde_json::Value::Null,
            }
        }
    }

    /// Kills: a note that replaces the skill's own guidance, a foreign claim
    /// id in a narration prompt or in citation syntax, an unbounded detail,
    /// and a wrapper that drops the skill's name, config or rubric.
    #[tokio::test]
    async fn a_refined_skill_adds_the_rejection_and_keeps_the_rest() {
        let id = uuid::Uuid::from_u128(7);
        let refined = RefinedSkill::new(
            Arc::new(Strict),
            &VerificationReason::HallucinatedCitation { claim_id: id },
        );
        let composition = refined.section(SynthesisStage::Composition).unwrap();
        assert!(composition.contains(&id.to_string()), "{composition}");
        assert!(!composition.contains('['), "{composition}");
        assert_eq!(
            refined.section(SynthesisStage::Narration),
            Some("own narration")
        );
        assert_eq!(refined.section(SynthesisStage::Overview), None);
        assert_eq!(refined.name(), "strict");
        assert_eq!(refined.traversal_config().unwrap().max_hops, 7);
        let ctx = VerificationContext {
            synthesis_id: id,
            query: "q",
            narrative: "cites nothing",
            cluster_member_ids: &[id],
            sources: &[],
        };
        assert!(matches!(
            refined.verify(&ctx).await,
            VerificationOutcome::Accept { .. }
        ));

        for claim_id in [Some(id), None] {
            let token = "1a2b3c4d".to_string();
            let reason = VerificationReason::AbbreviatedCitation { token, claim_id };
            let refined = RefinedSkill::new(Arc::new(Strict), &reason);
            let composition = refined.section(SynthesisStage::Composition).unwrap();
            assert!(composition.contains("shortened"), "{composition}");
            assert_eq!(
                composition.contains(&id.to_string()),
                claim_id.is_some(),
                "{composition}"
            );
            assert!(!composition.contains("1a2b3c4d"), "{composition}");
            assert_eq!(
                refined.section(SynthesisStage::Narration),
                Some("own narration")
            );
        }

        let refined = RefinedSkill::new(
            Arc::new(Strict),
            &VerificationReason::SkillRejection {
                detail: "z".repeat(9_000),
            },
        );
        for stage in [SynthesisStage::Narration, SynthesisStage::Composition] {
            let section = refined.section(stage).unwrap();
            assert_eq!(section.matches('z').count(), 500);
        }
        let narration = refined.section(SynthesisStage::Narration).unwrap();
        assert!(narration.starts_with("own narration"), "{narration}");
    }
}
