use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeType {
    Supports,
    Contradicts,
    Supersedes,
    Methodology,
    Corroborates,
}

impl EdgeType {
    /// The kernel's stored `edges.relationship` spelling for this type.
    ///
    /// `supports`, `contradicts` and `corroborates` are the kernel's
    /// case-folded relationships, stored lower case
    /// (`epigraph_core::edge::relationships::canonical_relationship`);
    /// `supersedes` is the kernel's lineage edge; `METHODOLOGY` is
    /// registered upper case and matched byte-exactly by the kernel's edge
    /// route. A reader that filters edge rows by string should bind
    /// `relationship_spellings(as_str())`, which also matches rows of a
    /// case-folded relationship still in their legacy upper-case spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeType::Supports => "supports",
            EdgeType::Contradicts => "contradicts",
            EdgeType::Supersedes => "supersedes",
            EdgeType::Methodology => "METHODOLOGY",
            EdgeType::Corroborates => "corroborates",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraversalConfig {
    pub max_hops: u8,
    pub edge_types: Vec<EdgeType>,
    pub follow_via_paper: bool,
    pub relevance_prune: f64,
    pub max_subgraph_size: usize,
}

/// A caller's `traversal_config` as submitted: every field optional, any other
/// name refused.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TraversalOverrides {
    max_hops: Option<u8>,
    edge_types: Option<Vec<EdgeType>>,
    follow_via_paper: Option<bool>,
    relevance_prune: Option<f64>,
    max_subgraph_size: Option<usize>,
}

impl TraversalConfig {
    /// The most hops a caller may ask for.
    pub const MAX_HOPS: u8 = 10;
    /// The largest subgraph a caller may ask for.
    pub const MAX_SUBGRAPH_SIZE: usize = 10_000;

    /// This config with the fields `json` names replaced; a field it omits
    /// (or sets to null) keeps this config's value.
    ///
    /// # Errors
    /// What is wrong with `json`: not an object, a field this config does not
    /// have, a value of the wrong type or out of range.
    pub fn with_overrides(self, json: &serde_json::Value) -> Result<Self, String> {
        if !json.is_object() {
            return Err("traversal_config must be a JSON object".into());
        }
        let o = TraversalOverrides::deserialize(json)
            .map_err(|e| format!("invalid traversal_config: {e}"))?;
        if o.max_hops.is_some_and(|h| h > Self::MAX_HOPS) {
            return Err(format!(
                "invalid traversal_config: max_hops must be at most {}",
                Self::MAX_HOPS
            ));
        }
        if o.relevance_prune.is_some_and(|r| !(0.0..=1.0).contains(&r)) {
            return Err("invalid traversal_config: relevance_prune must be between 0 and 1".into());
        }
        if o.max_subgraph_size
            .is_some_and(|n| !(1..=Self::MAX_SUBGRAPH_SIZE).contains(&n))
        {
            return Err(format!(
                "invalid traversal_config: max_subgraph_size must be between 1 and {}",
                Self::MAX_SUBGRAPH_SIZE
            ));
        }
        Ok(Self {
            max_hops: o.max_hops.unwrap_or(self.max_hops),
            edge_types: o.edge_types.unwrap_or(self.edge_types),
            follow_via_paper: o.follow_via_paper.unwrap_or(self.follow_via_paper),
            relevance_prune: o.relevance_prune.unwrap_or(self.relevance_prune),
            max_subgraph_size: o.max_subgraph_size.unwrap_or(self.max_subgraph_size),
        })
    }

    /// [`Self::with_overrides`] for a config stored before submission checked
    /// it: as much of `json` as can be used. A number out of range becomes the
    /// nearest one in range; a field this config does not have, or a value of
    /// the wrong type, is left out.
    #[must_use]
    pub fn with_stored_overrides(self, json: &serde_json::Value) -> Self {
        let mut cfg = self;
        for (name, value) in json.as_object().into_iter().flatten() {
            let in_range = match name.as_str() {
                "max_hops" => value.as_u64().map(|n| n.min(Self::MAX_HOPS.into()).into()),
                "max_subgraph_size" => value
                    .as_u64()
                    .map(|n| n.clamp(1, Self::MAX_SUBGRAPH_SIZE as u64).into()),
                "relevance_prune" => value.as_f64().map(|r| r.clamp(0.0, 1.0).into()),
                _ => None,
            };
            let one = serde_json::json!({ name: in_range.unwrap_or_else(|| value.clone()) });
            if let Ok(next) = cfg.clone().with_overrides(&one) {
                cfg = next;
            }
        }
        cfg
    }
}

impl Default for TraversalConfig {
    fn default() -> Self {
        Self {
            max_hops: 2,
            edge_types: vec![
                EdgeType::Supports,
                EdgeType::Contradicts,
                EdgeType::Supersedes,
                EdgeType::Methodology,
                EdgeType::Corroborates,
            ],
            follow_via_paper: true,
            relevance_prune: 0.3,
            max_subgraph_size: 500,
        }
    }
}

#[allow(clippy::double_must_use)] // async_trait's generated #[must_use] on an already-must-use boxed future
#[async_trait]
pub trait EdgeProvider: Send + Sync {
    async fn neighbors(&self, claim: Uuid, types: &[EdgeType]) -> Vec<(Uuid, EdgeType)>;
}

pub async fn traverse<P, Sim, Fut>(
    seeds: &[Uuid],
    cfg: &TraversalConfig,
    provider: &P,
    relevance: Sim,
) -> Result<crate::synthesis::SubgraphSnapshot, crate::synthesis::errors::SynthesisError>
where
    P: EdgeProvider,
    Sim: Fn(Uuid) -> Fut,
    Fut: std::future::Future<Output = f64>,
{
    use std::collections::{HashSet, VecDeque};

    let mut visited: HashSet<Uuid> = seeds.iter().copied().collect();
    let mut frontier: VecDeque<(Uuid, u8)> = seeds.iter().map(|&id| (id, 0u8)).collect();

    while let Some((claim, hop)) = frontier.pop_front() {
        if visited.len() >= cfg.max_subgraph_size {
            break;
        }
        if hop >= cfg.max_hops {
            continue;
        }
        let neighbors = provider.neighbors(claim, &cfg.edge_types).await;
        for (n, _t) in neighbors {
            if visited.contains(&n) {
                continue;
            }
            if relevance(n).await < cfg.relevance_prune {
                continue;
            }
            visited.insert(n);
            frontier.push_back((n, hop + 1));
            if visited.len() >= cfg.max_subgraph_size {
                break;
            }
        }
    }

    Ok(crate::synthesis::SubgraphSnapshot {
        claim_ids: visited.into_iter().collect(),
        edge_ids: vec![], // populated by caller from edge metadata
        belief_intervals: vec![],
        traversal_config: serde_json::to_value(cfg).unwrap(),
        captured_at: chrono::Utc::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthesis::skill::SynthesisSkill;
    use crate::synthesis::skills::registry_diff::RegistryDiffSkill;
    use std::collections::HashMap;

    struct InMemEdges {
        adj: HashMap<Uuid, Vec<(Uuid, EdgeType)>>,
    }

    #[async_trait]
    impl EdgeProvider for InMemEdges {
        async fn neighbors(&self, claim: Uuid, types: &[EdgeType]) -> Vec<(Uuid, EdgeType)> {
            self.adj
                .get(&claim)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, t)| types.contains(t))
                .collect()
        }
    }

    /// An edge store keyed by the kernel's relationship STRING, the way a
    /// future string-filtering provider would filter
    /// `edges.relationship = ANY($1)` with the requested types' `as_str()`.
    /// A row is followed only when some requested type spells its
    /// relationship exactly.
    struct RelationshipRows {
        rows: Vec<(Uuid, Uuid, &'static str)>,
    }

    #[async_trait]
    impl EdgeProvider for RelationshipRows {
        async fn neighbors(&self, claim: Uuid, types: &[EdgeType]) -> Vec<(Uuid, EdgeType)> {
            self.rows
                .iter()
                .filter(|(src, _, _)| *src == claim)
                .filter_map(|(_, dst, rel)| {
                    types
                        .iter()
                        .find(|t| t.as_str() == *rel)
                        .map(|t| (*dst, *t))
                })
                .collect()
        }
    }

    /// A named field replaces the base's, every omitted one keeps the BASE's
    /// value. Kills: requiring all five fields, and merging over
    /// `TraversalConfig::default()`.
    #[test]
    fn overrides_replace_only_the_fields_they_name() {
        let base = TraversalConfig {
            max_hops: 3,
            edge_types: vec![EdgeType::Methodology],
            follow_via_paper: false,
            relevance_prune: 0.55,
            max_subgraph_size: 77,
        };
        let got = base
            .with_overrides(&serde_json::json!({"max_hops": 1}))
            .expect("a partial config");
        assert_eq!(got.max_hops, 1);
        assert_eq!(got.edge_types, vec![EdgeType::Methodology]);
        assert!(!got.follow_via_paper);
        assert_eq!(got.relevance_prune, 0.55);
        assert_eq!(got.max_subgraph_size, 77);
    }

    #[test]
    fn overrides_refuse_unknown_fields_wrong_types_and_out_of_range_values() {
        for (bad, named) in [
            (serde_json::json!({"max_hop": 1}), "max_hop"),
            (serde_json::json!({"max_hops": "1"}), "invalid type"),
            (serde_json::json!({"max_hops": 11}), "max_hops"),
            (serde_json::json!({"edge_types": ["Refutes"]}), "Refutes"),
            (
                serde_json::json!({"relevance_prune": 1.5}),
                "relevance_prune",
            ),
            (
                serde_json::json!({"relevance_prune": -0.1}),
                "relevance_prune",
            ),
            (
                serde_json::json!({"max_subgraph_size": 0}),
                "max_subgraph_size",
            ),
            (
                serde_json::json!({"max_subgraph_size": 10_001}),
                "max_subgraph_size",
            ),
            (serde_json::json!([1]), "object"),
            (serde_json::json!("max_hops"), "object"),
        ] {
            let e = TraversalConfig::default()
                .with_overrides(&bad)
                .expect_err(&bad.to_string());
            assert!(e.contains(named), "{bad}: {e}");
        }
    }

    /// A stored config keeps every field that can be used. Kills: dropping the
    /// whole config for one bad field, and taking a bad value as it is.
    #[test]
    fn a_stored_config_loses_only_what_cannot_be_used() {
        let base = TraversalConfig {
            relevance_prune: 0.55,
            ..TraversalConfig::default()
        };
        let got = base.with_stored_overrides(&serde_json::json!({
            "max_hops": 12,
            "edge_types": ["Refutes"],
            "follow_via_paper": false,
            "relevance_prune": "high",
            "max_subgraph_size": 0,
            "note": "x",
        }));
        assert_eq!(got.max_hops, TraversalConfig::MAX_HOPS);
        assert_eq!(got.edge_types, TraversalConfig::default().edge_types);
        assert!(!got.follow_via_paper);
        assert_eq!(got.relevance_prune, 0.55);
        assert_eq!(got.max_subgraph_size, 1);
        let got = got.with_stored_overrides(&serde_json::json!({
            "relevance_prune": -1,
            "max_subgraph_size": 10_001,
        }));
        assert_eq!(got.relevance_prune, 0.0);
        assert_eq!(got.max_subgraph_size, TraversalConfig::MAX_SUBGRAPH_SIZE);
    }

    /// Submission accepts what the shipped skills themselves use.
    #[test]
    fn every_shipped_config_is_within_the_accepted_ranges() {
        let shipped: Vec<TraversalConfig> = crate::synthesis::skills::registered_names()
            .filter_map(crate::synthesis::skills::load_by_name)
            .filter_map(|s| s.traversal_config())
            .chain([TraversalConfig::default()])
            .collect();
        assert!(shipped.len() > 1, "some skill ships a config");
        for cfg in shipped {
            let json = serde_json::to_value(&cfg).unwrap();
            let back = TraversalConfig::default()
                .with_overrides(&json)
                .expect("a shipped config is accepted");
            assert_eq!(serde_json::to_value(&back).unwrap(), json);
        }
    }

    #[test]
    fn supersedes_uses_the_kernel_lower_case_spelling() {
        assert_eq!(EdgeType::Supersedes.as_str(), "supersedes");
    }

    const ALL: [EdgeType; 5] = [
        EdgeType::Supports,
        EdgeType::Contradicts,
        EdgeType::Supersedes,
        EdgeType::Methodology,
        EdgeType::Corroborates,
    ];

    /// Every spelling is the one the kernel STORES: the case-folded
    /// relationships (supports, contradicts, corroborates) in their
    /// lower-case canonical form, `supersedes` as the kernel's constant, and
    /// `METHODOLOGY` as the kernel's edge route registers it (byte-exact,
    /// upper-case, not case-folded).
    #[test]
    fn every_spelling_is_the_kernel_stored_spelling() {
        use epigraph_core::edge::relationships::{
            canonical_relationship, CASE_FOLDED_RELATIONSHIPS, SUPERSEDES,
        };
        for t in ALL {
            assert_eq!(
                canonical_relationship(t.as_str()),
                t.as_str(),
                "{t:?}: the kernel stores another spelling"
            );
        }
        for t in [
            EdgeType::Supports,
            EdgeType::Contradicts,
            EdgeType::Corroborates,
        ] {
            assert!(
                CASE_FOLDED_RELATIONSHIPS.contains(&t.as_str()),
                "{t:?} = {:?} is not a kernel case-folded relationship",
                t.as_str()
            );
        }
        assert_eq!(EdgeType::Supersedes.as_str(), SUPERSEDES);
        assert_eq!(EdgeType::Methodology.as_str(), "METHODOLOGY");
    }

    /// For each type, a traversal that requests ONLY that type, through a
    /// provider that filters on the relationship string, follows the row
    /// the kernel writes for it and not a row spelled as another
    /// relationship: the other four types' rows, and, for `METHODOLOGY`
    /// (matched byte-exactly by the kernel), a lower-case `methodology` row.
    #[tokio::test]
    async fn a_single_type_traversal_follows_only_its_kernel_row() {
        let seed = Uuid::from_u128(100);
        let canonical = [
            (EdgeType::Supports, "supports"),
            (EdgeType::Contradicts, "contradicts"),
            (EdgeType::Supersedes, "supersedes"),
            (EdgeType::Methodology, "METHODOLOGY"),
            (EdgeType::Corroborates, "corroborates"),
        ];
        let target = |i: usize| Uuid::from_u128(200 + i as u128);
        let lower_methodology = Uuid::from_u128(300);
        let mut rows: Vec<(Uuid, Uuid, &'static str)> = canonical
            .iter()
            .enumerate()
            .map(|(i, (_, rel))| (seed, target(i), *rel))
            .collect();
        rows.push((seed, lower_methodology, "methodology"));
        let provider = RelationshipRows { rows };
        for (i, (t, _)) in canonical.iter().enumerate() {
            let cfg = TraversalConfig {
                max_hops: 1,
                edge_types: vec![*t],
                ..TraversalConfig::default()
            };
            let snap = traverse(&[seed], &cfg, &provider, |_| async { 1.0 })
                .await
                .unwrap();
            let mut got = snap.claim_ids.clone();
            got.sort();
            assert_eq!(
                got,
                vec![seed, target(i)],
                "{t:?} must reach exactly its own kernel row"
            );
        }
    }

    #[tokio::test]
    async fn supersedes_only_traversal_follows_a_lower_case_supersedes_row() {
        // The kernel writes lineage edges as lower-case `supersedes`; the
        // legacy upper-case spelling is retired (SPEC 10.1). The real
        // Supersedes-only consumer (registry_diff) must reach the prior
        // version through the canonical row, and the match is exact: a
        // legacy upper-case row from the same seed is not followed.
        let newer = Uuid::from_u128(10);
        let older = Uuid::from_u128(11);
        let older_legacy = Uuid::from_u128(12);
        let provider = RelationshipRows {
            rows: vec![
                (newer, older, "supersedes"),
                (newer, older_legacy, "SUPERSEDES"),
            ],
        };
        let cfg = RegistryDiffSkill
            .traversal_config()
            .expect("registry_diff overrides traversal");
        let snap = traverse(&[newer], &cfg, &provider, |_| async { 1.0 })
            .await
            .unwrap();
        assert!(
            snap.claim_ids.contains(&older),
            "lower-case `supersedes` row not followed; reached {:?}",
            snap.claim_ids
        );
        assert!(
            !snap.claim_ids.contains(&older_legacy),
            "legacy upper-case row must not match the canonical filter; reached {:?}",
            snap.claim_ids
        );
        assert_eq!(snap.claim_ids.len(), 2);
    }

    #[tokio::test]
    async fn bfs_respects_max_hops() {
        let a = Uuid::nil();
        let b = Uuid::from_u128(1);
        let c = Uuid::from_u128(2);
        let provider = InMemEdges {
            adj: vec![
                (a, vec![(b, EdgeType::Supports)]),
                (b, vec![(c, EdgeType::Supports)]),
            ]
            .into_iter()
            .collect(),
        };
        let cfg = TraversalConfig {
            max_hops: 1,
            ..TraversalConfig::default()
        };
        let snap = traverse(&[a], &cfg, &provider, |_| async { 1.0 })
            .await
            .unwrap();
        assert_eq!(snap.claim_ids.len(), 2); // a + b, not c
    }

    #[tokio::test]
    async fn bfs_prunes_neighbors_below_relevance_threshold() {
        let a = Uuid::nil();
        let b = Uuid::from_u128(1);
        let c = Uuid::from_u128(2);
        let provider = InMemEdges {
            adj: vec![(a, vec![(b, EdgeType::Supports), (c, EdgeType::Supports)])]
                .into_iter()
                .collect(),
        };
        let cfg = TraversalConfig {
            relevance_prune: 0.5,
            ..TraversalConfig::default()
        };
        let relevance = |id: Uuid| async move {
            if id == Uuid::from_u128(1) {
                0.9
            } else {
                0.1
            }
        };
        let snap = traverse(&[a], &cfg, &provider, relevance).await.unwrap();
        assert!(snap.claim_ids.contains(&a));
        assert!(snap.claim_ids.contains(&b));
        assert!(!snap.claim_ids.contains(&c));
    }

    #[tokio::test]
    async fn bfs_caps_at_max_subgraph_size() {
        // Construct a fan-out of 600 nodes from a single seed.
        // With max_subgraph_size=500 (default), traversal must stop at 500.
        let seed = Uuid::from_u128(0);
        let mut adj: HashMap<Uuid, Vec<(Uuid, EdgeType)>> = HashMap::new();
        let neighbors: Vec<(Uuid, EdgeType)> = (1u128..=600)
            .map(|i| (Uuid::from_u128(i), EdgeType::Supports))
            .collect();
        adj.insert(seed, neighbors);

        let provider = InMemEdges { adj };
        let cfg = TraversalConfig::default(); // max_subgraph_size = 500
        let snap = traverse(&[seed], &cfg, &provider, |_| async { 1.0 })
            .await
            .unwrap();
        assert!(
            snap.claim_ids.len() <= 500,
            "expected <= 500, got {}",
            snap.claim_ids.len()
        );
    }
}
