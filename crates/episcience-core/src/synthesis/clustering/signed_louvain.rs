//! Vendored signed-Louvain helpers (~200 LOC).
//!
//! Decision (per plan §1.12): post-hoc separation, not Traag-signed-Louvain.
//! Rationale: reuses stable positive-only Louvain, isolates signed-graph
//! subtlety into one testable separation step. No maintained Rust
//! signed-Louvain crate exists; this ~200-LOC vendor has smaller surface.
//!
//! All tie-breaks use Uuid ordering for cross-run determinism (HashMap
//! iteration is non-deterministic; all iteration is done on sorted slices).

use std::collections::HashMap;
use uuid::Uuid;

use crate::synthesis::util::cosine;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build adjacency list (both directed sides stored) for positive weights.
fn positive_adj(
    claims: &[Uuid],
    signed_edges: &[(Uuid, Uuid, f64)],
) -> HashMap<Uuid, Vec<(Uuid, f64)>> {
    let claim_set: std::collections::HashSet<Uuid> = claims.iter().copied().collect();
    let mut adj: HashMap<Uuid, Vec<(Uuid, f64)>> =
        claims.iter().map(|&id| (id, Vec::new())).collect();
    for &(u, v, w) in signed_edges {
        if w <= 0.0 {
            continue;
        }
        if claim_set.contains(&u) && claim_set.contains(&v) {
            adj.entry(u).or_default().push((v, w));
            adj.entry(v).or_default().push((u, w));
        }
    }
    adj
}

/// Total weight of all edges incident to `node`.
fn node_strength(node: Uuid, adj: &HashMap<Uuid, Vec<(Uuid, f64)>>) -> f64 {
    adj.get(&node)
        .map(|ns| ns.iter().map(|(_, w)| w).sum())
        .unwrap_or(0.0)
}

/// Total weight of all edges in the graph (each edge counted once from both sides → sum/2).
fn total_weight(adj: &HashMap<Uuid, Vec<(Uuid, f64)>>) -> f64 {
    adj.values()
        .flat_map(|ns| ns.iter().map(|(_, w)| w))
        .sum::<f64>()
        / 2.0
}

/// Sum of positive-edge weights between `node` and members of `community`.
fn weight_to_community(
    node: Uuid,
    community: &[Uuid],
    adj: &HashMap<Uuid, Vec<(Uuid, f64)>>,
) -> f64 {
    let comm_set: std::collections::HashSet<Uuid> = community.iter().copied().collect();
    adj.get(&node)
        .map(|ns| {
            ns.iter()
                .filter(|(n, _)| comm_set.contains(n))
                .map(|(_, w)| w)
                .sum()
        })
        .unwrap_or(0.0)
}

/// Sum of strengths of all nodes in `community` (Sigma_tot in modularity formula).
fn community_strength(community: &[Uuid], adj: &HashMap<Uuid, Vec<(Uuid, f64)>>) -> f64 {
    community.iter().map(|&n| node_strength(n, adj)).sum()
}

// ---------------------------------------------------------------------------
// 1. Positive-only Louvain
// ---------------------------------------------------------------------------

/// Iterative greedy modularity optimisation on positive edges only.
/// Nodes are processed in sorted-Uuid order; ties are broken by Uuid ordering.
/// Returns a partition of `claims` as a `Vec<Vec<Uuid>>` (each inner Vec sorted).
pub fn louvain_positive(claims: &[Uuid], signed_edges: &[(Uuid, Uuid, f64)]) -> Vec<Vec<Uuid>> {
    if claims.is_empty() {
        return vec![];
    }

    let adj = positive_adj(claims, signed_edges);
    let m = total_weight(&adj);

    // Assign each node to its own singleton community.
    // community_of[node] = community_id (represented as min-Uuid of original members)
    let mut community_of: HashMap<Uuid, Uuid> = claims.iter().map(|&id| (id, id)).collect();

    // Sorted node list for deterministic iteration.
    let mut sorted_nodes: Vec<Uuid> = claims.to_vec();
    sorted_nodes.sort();

    let mut improved = true;
    while improved {
        improved = false;

        for &node in &sorted_nodes {
            let current_comm_id = community_of[&node];

            // Build list of neighboring community ids (distinct, sorted for determinism).
            let neighbor_comm_ids: Vec<Uuid> = {
                let mut ids: Vec<Uuid> = adj
                    .get(&node)
                    .map(|ns| ns.iter().map(|(n, _)| community_of[n]).collect())
                    .unwrap_or_default();
                ids.push(current_comm_id); // include own community
                ids.sort();
                ids.dedup();
                ids
            };

            if neighbor_comm_ids.len() == 1 {
                // Only own community — no move possible.
                continue;
            }

            // For each candidate community, compute delta-Q from moving `node` into it.
            // Formula: ΔQ = k_i_in / m - (sigma_tot * k_i) / (2m²)
            //   k_i_in: weight of edges from node to the candidate community
            //   sigma_tot: total strength of the candidate community (excluding node if same)
            //   k_i: strength of node
            //
            // We compare deltas relative to removing node from current community (ΔQ_remove)
            // and adding to best candidate. Use the standard Louvain ΔQ formulation:
            // net gain = delta_add(best) - delta_add(current) where delta_add =
            //   [k_i_in - sigma_tot * k_i / (2m)] / m

            if m == 0.0 {
                // No positive edges at all — no moves improve modularity.
                break;
            }

            let k_i = node_strength(node, &adj);

            // Collect members per candidate community.
            let mut comm_members: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
            for &n in &sorted_nodes {
                comm_members.entry(community_of[&n]).or_default().push(n);
            }

            // Compute delta for removing node from current community and adding to each candidate.
            let best_comm = {
                let mut best_delta = 0.0_f64; // must beat 0 to justify move
                let mut best_id = current_comm_id;

                // Delta for each candidate (including current — nets to 0 → won't replace).
                for &cid in &neighbor_comm_ids {
                    if cid == current_comm_id {
                        continue;
                    }
                    let comm = comm_members.get(&cid).map(|v| v.as_slice()).unwrap_or(&[]);
                    let k_in = weight_to_community(node, comm, &adj);
                    let sigma_tot = community_strength(comm, &adj);

                    // Also compute cost of leaving current community.
                    let curr_comm = comm_members
                        .get(&current_comm_id)
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]);
                    let k_in_curr = weight_to_community(node, curr_comm, &adj)
                        - adj
                            .get(&node)
                            .map(|ns| {
                                ns.iter()
                                    .filter(|(n, _)| *n == node)
                                    .map(|(_, w)| w)
                                    .sum::<f64>()
                            })
                            .unwrap_or(0.0);
                    let sigma_tot_curr = community_strength(curr_comm, &adj) - k_i;

                    let delta_add = (k_in - sigma_tot * k_i / (2.0 * m)) / m;
                    let delta_remove = (k_in_curr - sigma_tot_curr * k_i / (2.0 * m)) / m;
                    let net = delta_add - delta_remove;

                    // Tie-break: prefer community with smaller min-Uuid.
                    if net > best_delta || (net == best_delta && cid < best_id) {
                        best_delta = net;
                        best_id = cid;
                    }
                }
                best_id
            };

            if best_comm != current_comm_id {
                community_of.insert(node, best_comm);
                improved = true;
            }
        }
    }

    // Collect communities, sort each, sort the outer vec by min-Uuid for stability.
    let mut comm_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (&node, &cid) in &community_of {
        comm_map.entry(cid).or_default().push(node);
    }
    let mut result: Vec<Vec<Uuid>> = comm_map.into_values().collect();
    for c in &mut result {
        c.sort();
    }
    result.sort_by_key(|c| c[0]);
    result
}

// ---------------------------------------------------------------------------
// 2. Post-hoc CONTRADICTS separation
// ---------------------------------------------------------------------------

/// For each cluster with intra-cluster CONTRADICTS density > `threshold`,
/// split into two groups by greedy bipartition minimising CONTRADICTS-edge cut.
/// Processes nodes in sorted-Uuid order for determinism.
pub fn separate_on_contradicts(
    clusters: Vec<Vec<Uuid>>,
    signed_edges: &[(Uuid, Uuid, f64)],
    threshold: f64,
) -> Vec<Vec<Uuid>> {
    let mut result = Vec::new();

    for cluster in clusters {
        let n = cluster.len();
        if n <= 1 {
            result.push(cluster);
            continue;
        }

        // Count intra-cluster CONTRADICTS edges (negative weight).
        let neg_count = signed_edges
            .iter()
            .filter(|&&(u, v, w)| w < 0.0 && cluster.contains(&u) && cluster.contains(&v))
            .count();

        let density = neg_count as f64 / n as f64;

        if density <= threshold {
            result.push(cluster);
            continue;
        }

        // Greedy bipartition: assign each node (in sorted-Uuid order) to the side
        // that minimises CONTRADICTS edges within the cluster.
        let mut sorted_cluster = cluster.clone();
        sorted_cluster.sort();

        // side: 0 or 1
        let mut side: HashMap<Uuid, u8> = HashMap::new();
        // First node goes to side 0.
        side.insert(sorted_cluster[0], 0);

        for &node in &sorted_cluster[1..] {
            // Count CONTRADICTS edges to each side.
            let mut neg_to: [i32; 2] = [0, 0];
            for &(u, v, w) in signed_edges {
                if w >= 0.0 {
                    continue;
                }
                let (other, this_node) = if u == node {
                    (v, true)
                } else if v == node {
                    (u, true)
                } else {
                    (Uuid::nil(), false)
                };
                if !this_node {
                    continue;
                }
                if let Some(&s) = side.get(&other) {
                    neg_to[s as usize] += 1;
                }
            }
            // Assign to side with fewer CONTRADICTS edges (minimise intra-side conflict).
            // Tie-break: prefer side 0.
            let assign = if neg_to[0] <= neg_to[1] { 0u8 } else { 1u8 };
            side.insert(node, assign);
        }

        let mut group0: Vec<Uuid> = sorted_cluster
            .iter()
            .filter(|&&n| side.get(&n) == Some(&0))
            .copied()
            .collect();
        let mut group1: Vec<Uuid> = sorted_cluster
            .iter()
            .filter(|&&n| side.get(&n) == Some(&1))
            .copied()
            .collect();
        group0.sort();
        group1.sort();

        if !group0.is_empty() {
            result.push(group0);
        }
        if !group1.is_empty() {
            result.push(group1);
        }
    }

    result.sort_by_key(|c| c[0]);
    result
}

// ---------------------------------------------------------------------------
// 3. Merge until cap
// ---------------------------------------------------------------------------

/// Iteratively merge the two most similar clusters until
/// `clusters.len() <= max`. Similarity is the mean cosine between the two
/// clusters' claims in `embeddings` (a claim with no embedding counts as 0).
///
/// - Clusters without any embedding merge among themselves first: nothing says
///   what they are about, so they are kept out of the topics that are known.
/// - A merged cluster holds at most twice the mean cluster size at `max`
///   clusters, so one broad topic does not end up in a single cluster. The two
///   smallest clusters always fit, so a pair to merge always exists.
/// - Two clusters joined by a CONTRADICTS edge merge only when no other pair
///   can: [`separate_on_contradicts`] may have just split them.
/// - Ties go to the smaller clusters, then to the smaller min-Uuid; without
///   embeddings this merges the two smallest clusters each time.
pub fn merge_until_cap(
    mut clusters: Vec<Vec<Uuid>>,
    signed_edges: &[(Uuid, Uuid, f64)],
    embeddings: &HashMap<Uuid, Vec<f32>>,
    max: usize,
) -> Vec<Vec<Uuid>> {
    if clusters.len() > max && max > 0 {
        let claims: usize = clusters.iter().map(Vec::len).sum();
        let size_cap = 2 * claims.div_ceil(max);

        // Indexed by cluster: the SUM of cosines between two clusters' claims,
        // and whether a CONTRADICTS edge joins them. A merge adds rows up.
        let n = clusters.len();
        let home: HashMap<Uuid, usize> = clusters
            .iter()
            .enumerate()
            .flat_map(|(i, c)| c.iter().map(move |&id| (id, i)))
            .collect();
        let mut sum = vec![vec![0.0f64; n]; n];
        for i in 0..n {
            for j in i + 1..n {
                let mut s = 0.0;
                for a in &clusters[i] {
                    for b in &clusters[j] {
                        if let (Some(a), Some(b)) = (embeddings.get(a), embeddings.get(b)) {
                            s += cosine(a, b);
                        }
                    }
                }
                sum[i][j] = s;
                sum[j][i] = s;
            }
        }
        let mut contradicts = vec![vec![false; n]; n];
        for (a, b, w) in signed_edges {
            if let (true, Some(&i), Some(&j)) = (*w < 0.0, home.get(a), home.get(b)) {
                contradicts[i][j] = true;
                contradicts[j][i] = true;
            }
        }

        let mut unknown: Vec<bool> = clusters
            .iter()
            .map(|c| !c.iter().any(|id| embeddings.contains_key(id)))
            .collect();

        let mut live: Vec<usize> = (0..n).collect();
        while live.len() > max {
            // In (size, min-Uuid) order the first of equal pairs is the
            // smallest, so only a strictly better pair replaces it.
            live.sort_by_key(|&i| (clusters[i].len(), clusters[i][0]));
            let mut best: Option<((bool, bool, f64), usize, usize)> = None;
            for (x, &i) in live.iter().enumerate() {
                for &j in &live[x + 1..] {
                    let (a, b) = (clusters[i].len(), clusters[j].len());
                    if a + b > size_cap {
                        break; // `live` is sorted by size
                    }
                    let key = (
                        !contradicts[i][j],
                        unknown[i] && unknown[j],
                        sum[i][j] / (a * b) as f64,
                    );
                    if best.map_or(true, |(top, ..)| key > top) {
                        best = Some((key, i, j));
                    }
                }
            }
            let (_, i, j) = best.expect("the two smallest clusters fit the size cap");
            let merged = std::mem::take(&mut clusters[j]);
            clusters[i].extend(merged);
            clusters[i].sort();
            unknown[i] &= unknown[j];
            live.retain(|&k| k != j);
            for &k in &live {
                let s = sum[i][k] + sum[j][k];
                sum[i][k] = s;
                sum[k][i] = s;
                let c = contradicts[i][k] || contradicts[j][k];
                contradicts[i][k] = c;
                contradicts[k][i] = c;
            }
        }
        clusters.retain(|c| !c.is_empty());
    }

    clusters.sort_by_key(|c| c[0]);
    clusters
}
