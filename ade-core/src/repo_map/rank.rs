//! Deterministic personalized PageRank over repository dependency edges.

use super::imports::DependencyEdge;
use std::collections::BTreeMap;

pub fn pagerank(
    files: &[String],
    edges: &[DependencyEdge],
    focus_files: &[String],
    query: Option<&str>,
) -> BTreeMap<String, f64> {
    if files.is_empty() {
        return BTreeMap::new();
    }
    let query = query.map(str::to_ascii_lowercase);
    let mut weights = BTreeMap::new();
    let mut weight_sum = 0.0;
    for file in files {
        let mut weight = 1.0;
        if focus_files.iter().any(|focus| focus == file) {
            weight += 4.0;
        }
        if query
            .as_ref()
            .is_some_and(|q| file.to_ascii_lowercase().contains(q))
        {
            weight += 2.0;
        }
        weight_sum += weight;
        weights.insert(file.as_str(), weight);
    }
    let personalization: BTreeMap<&str, f64> = weights
        .into_iter()
        .map(|(file, weight)| (file, weight / weight_sum))
        .collect();

    let mut outgoing: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in edges {
        if personalization.contains_key(edge.from_file.as_str())
            && personalization.contains_key(edge.to_file.as_str())
        {
            outgoing
                .entry(edge.from_file.as_str())
                .or_default()
                .push(edge.to_file.as_str());
        }
    }
    for targets in outgoing.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }

    let n = files.len() as f64;
    let mut ranks: BTreeMap<&str, f64> = files.iter().map(|f| (f.as_str(), 1.0 / n)).collect();
    for _ in 0..15 {
        let mut next: BTreeMap<&str, f64> = files
            .iter()
            .map(|file| {
                let p = personalization[file.as_str()];
                (file.as_str(), 0.15 * p)
            })
            .collect();
        let mut dangling = 0.0;
        for file in files {
            let file = file.as_str();
            match outgoing.get(file) {
                Some(targets) if !targets.is_empty() => {
                    let share = 0.85 * ranks[file] / targets.len() as f64;
                    for target in targets {
                        *next.get_mut(target).expect("known target") += share;
                    }
                }
                _ => dangling += 0.85 * ranks[file],
            }
        }
        for file in files {
            *next.get_mut(file.as_str()).expect("known file") +=
                dangling * personalization[file.as_str()];
        }
        ranks = next;
    }
    ranks.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_and_incoming_edges_raise_rank_deterministically() {
        let files = vec!["a.rs".into(), "b.rs".into(), "c.rs".into()];
        let edges = vec![DependencyEdge {
            from_file: "a.rs".into(),
            to_file: "b.rs".into(),
            kind: "import".into(),
        }];
        let ranks = pagerank(&files, &edges, &["c.rs".into()], None);
        assert!(ranks["c.rs"] > ranks["a.rs"]);
        assert!(ranks["b.rs"] > ranks["a.rs"]);
        assert_eq!(ranks, pagerank(&files, &edges, &["c.rs".into()], None));
    }
}
