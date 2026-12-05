//! Bounded open clusters. Page edges never end a fingerprint cluster.
use crate::pairing::{budget, Limits};
use h_common::error::Result;
use h_turn::{proxy_pair::MAX_REQ_TIME_GAP_US, PairCandidate};
use std::collections::{BTreeMap, BTreeSet};

type Fingerprint = (String, String, u32, u64, u64);
fn fingerprint(c: &PairCandidate) -> Fingerprint {
    (
        c.session_id.clone(),
        c.agent_kind.clone(),
        c.call_count,
        c.total_input_tokens,
        c.total_output_tokens,
    )
}
pub(crate) fn candidate_bytes(c: &PairCandidate) -> usize {
    // Two row slots cover spare Vec capacity. Extra key/deadline/tree overhead
    // is deliberately conservative, including owned fingerprint copies.
    2 * std::mem::size_of::<PairCandidate>()
        + 512
        + c.turn_id.capacity()
        + 3 * c.session_id.capacity()
        + 3 * c.agent_kind.capacity()
        + c.wire_api.capacity()
        + c.network_view.capacity()
        + c.final_finish_reason.as_ref().map_or(0, String::capacity)
        + c.primary_model.as_ref().map_or(0, String::capacity)
}
pub(crate) fn calls_bytes(calls: &[PairCandidate]) -> usize {
    calls.iter().map(candidate_bytes).sum()
}
struct Cluster {
    calls: Vec<PairCandidate>,
    bytes: usize,
    last: i64,
}
pub(crate) struct Clusters {
    open: BTreeMap<Fingerprint, Cluster>,
    deadlines: BTreeSet<(i64, Fingerprint)>,
    members: usize,
    bytes: usize,
    limits: Limits,
}
impl Clusters {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            open: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            members: 0,
            bytes: 0,
            limits,
        }
    }
    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes
    }
    pub(crate) fn push(&mut self, c: PairCandidate) -> Result<Vec<Vec<PairCandidate>>> {
        let mut closed = Vec::new();
        while self
            .deadlines
            .first()
            .is_some_and(|(deadline, _)| *deadline < c.start_time_us)
        {
            let (_, key) = self.deadlines.pop_first().unwrap();
            let cluster = self.open.remove(&key).unwrap();
            self.members -= cluster.calls.len();
            self.bytes -= cluster.bytes;
            closed.push(cluster.calls);
        }
        let bytes = candidate_bytes(&c);
        if self.members >= self.limits.open_members
            || self.bytes.saturating_add(bytes) > self.limits.retained_bytes
        {
            return Err(budget("open fingerprint clusters"));
        }
        let key = fingerprint(&c);
        let cluster = self.open.entry(key.clone()).or_insert_with(|| Cluster {
            calls: Vec::new(),
            bytes: 0,
            last: c.start_time_us,
        });
        self.deadlines.remove(&(
            cluster.last.saturating_add(MAX_REQ_TIME_GAP_US),
            key.clone(),
        ));
        cluster.last = c.start_time_us;
        cluster.bytes += bytes;
        cluster.calls.push(c);
        self.deadlines
            .insert((cluster.last.saturating_add(MAX_REQ_TIME_GAP_US), key));
        self.members += 1;
        self.bytes += bytes;
        Ok(closed)
    }
    pub(crate) fn finish(self) -> Vec<Vec<PairCandidate>> {
        self.open.into_values().map(|c| c.calls).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h_turn::proxy_pair::{group_all, ProxyGroup};
    fn c(id: &str, session: &str, start: i64, end: i64, view: &str) -> PairCandidate {
        PairCandidate {
            turn_id: id.into(),
            session_id: session.into(),
            agent_kind: "synthetic".into(),
            wire_api: "translated".into(),
            start_time_us: start,
            end_time_us: end,
            call_count: 1,
            total_input_tokens: 3,
            total_output_tokens: 4,
            final_finish_reason: None,
            primary_model: Some(id.into()),
            network_view: view.into(),
        }
    }
    fn roles(groups: Vec<ProxyGroup>) -> Vec<Vec<(String, String)>> {
        let mut groups: Vec<_> = groups
            .into_iter()
            .map(|g| {
                let mut members: Vec<_> = g
                    .members
                    .into_iter()
                    .map(|m| (m.turn_id, m.role.as_str().to_owned()))
                    .collect();
                members.sort();
                members
            })
            .collect();
        groups.sort();
        groups
    }
    // @scenario CLICKHOUSE-PAIR-PAGING-001 unit
    #[test]
    fn paged_complete_clusters_match_the_existing_classifier() {
        let mut calls = vec![
            c("a", "S", 0, 1_000_000, "outer"),
            c("b", "S", 90_000, 900_000, "middle"),
            c("c", "S", 180_000, 800_000, "inner"),
            c("same", "S", 180_000, 800_000, "outer"),
            c("x", "T", 50_000, 60_000, "X"),
            c("y", "T", 50_000, 60_000, "Y"),
            c("ambiguous", "S", 180_000, 2_000_000, "else"),
            c("next", "S", 400_001, 500_000, "next"),
        ];
        calls.sort_by(|a, b| {
            a.start_time_us
                .cmp(&b.start_time_us)
                .then_with(|| a.turn_id.cmp(&b.turn_id))
        });
        let expected = roles(group_all(&calls));
        assert!(expected.iter().any(|g| g
            == &vec![
                ("a".into(), "proxy_in".into()),
                ("b".into(), "proxy_out".into()),
                ("c".into(), "proxy_out".into())
            ]));
        for page_size in [1, 2, 3] {
            let mut state = Clusters::new(Limits::default());
            let mut groups = Vec::new();
            for page in calls.chunks(page_size) {
                for call in page {
                    for cluster in state.push(call.clone()).unwrap() {
                        groups.extend(group_all(&cluster));
                    }
                }
            }
            for cluster in state.finish() {
                groups.extend(group_all(&cluster));
            }
            assert_eq!(roles(groups), expected, "page size {page_size}");
        }
    }
    // @scenario CLICKHOUSE-PAIR-PAGING-001 unit
    #[test]
    fn an_unclosed_transitive_cluster_fails_explicitly_at_budget() {
        let mut limits = Limits::default();
        limits.open_members = 2;
        let mut state = Clusters::new(limits);
        assert!(state
            .push(c("a", "S", 0, 1_000_000, "a"))
            .unwrap()
            .is_empty());
        assert!(state
            .push(c("b", "S", 90_000, 900_000, "b"))
            .unwrap()
            .is_empty());
        assert!(state
            .push(c("c", "S", 180_000, 800_000, "c"))
            .unwrap_err()
            .to_string()
            .contains("aggregation budget exceeded"));
    }
}
