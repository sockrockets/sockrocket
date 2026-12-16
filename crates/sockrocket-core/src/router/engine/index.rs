//! Static, compressed prefix trees over the compiled rules. Names are
//! ordered from the TLD inward and networks by masked address then prefix
//! length. Only terminals need storage. A binary search locates the last
//! key <= the query, then parent links visit all its enclosing prefixes.
//! Every matching prefix also contains that predecessor because its subtree
//! is contiguous. Keep duplicates for different sources and priorities.
use super::*;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Lookup<'a> {
    DomainOnly,
    /// Stop at the first applicable IP rule, before doing any DNS I/O.
    Unresolved,
    Addresses(&'a [IpAddr]),
}

// Eight bytes per terminal on ARM64. The rules own the actual keys.
#[derive(Clone, Copy, Debug)]
struct Terminal {
    position: u32,
    // Exclusive end of the slice up to and including the parent. Zero at root.
    parent_end: u32,
}

#[derive(Default, Debug, Clone)]
struct PrefixTree(Vec<Terminal>);

impl PrefixTree {
    fn push(&mut self, position: u32) {
        self.0.push(Terminal {
            position,
            parent_end: 0,
        });
    }

    fn build(
        &mut self,
        compare: impl Fn(usize, usize) -> std::cmp::Ordering,
        contains: impl Fn(usize, usize) -> bool,
    ) {
        self.0
            .sort_unstable_by(|a, b| compare(a.position as usize, b.position as usize));
        for i in 0..self.0.len() {
            let mut end = i;
            while end > 0 {
                let parent = self.0[end - 1];
                if contains(parent.position as usize, self.0[i].position as usize) {
                    break;
                }
                end = parent.parent_end as usize;
            }
            self.0[i].parent_end = end as u32;
        }
    }

    fn visit(&self, before_or_equal: impl Fn(usize) -> bool, mut visit: impl FnMut(usize)) {
        let mut end = self
            .0
            .partition_point(|node| before_or_equal(node.position as usize));
        while end > 0 {
            let node = self.0[end - 1];
            visit(node.position as usize);
            end = node.parent_end as usize;
        }
    }
}

#[derive(Default, Debug, Clone)]
pub(super) struct RuleIndex {
    names: PrefixTree,
    networks: PrefixTree,
    // CIDRs in evaluation order, for the initial pass before DNS.
    pending: Vec<u32>,
    other: Vec<u32>,
}

fn name(entry: &RuleEntry) -> &str {
    match &entry.rule {
        MatchRule::Domain(s) => s,
        MatchRule::DomainSuffix(s) => &s[1..],
        _ => unreachable!(),
    }
}

fn network(entry: &RuleEntry) -> (IpAddr, u8) {
    let MatchRule::IpCidr { addr, prefix_len } = entry.rule else {
        unreachable!()
    };
    (
        ipnet::IpNet::new(addr, prefix_len).unwrap().network(),
        prefix_len,
    )
}

impl RuleIndex {
    pub(super) fn new(rules: &[RuleEntry]) -> Self {
        let mut index = Self::default();
        for (i, entry) in rules.iter().enumerate() {
            let i = u32::try_from(i).expect("too many routing rules");
            match &entry.rule {
                MatchRule::Domain(_) => index.names.push(i),
                // Public add_rule also accepts noncanonical raw suffixes.
                MatchRule::DomainSuffix(s) if s.starts_with('.') && !s.starts_with("..") => {
                    index.names.push(i);
                }
                MatchRule::IpCidr { addr, prefix_len } => {
                    if ipnet::IpNet::new(*addr, *prefix_len).is_ok() {
                        index.networks.push(i);
                        index.pending.push(i);
                    }
                }
                _ => index.other.push(i),
            }
        }
        let domain = |i: usize| name(&rules[i]);
        index.names.build(
            |a, b| domain(a).bytes().rev().cmp(domain(b).bytes().rev()),
            |a, b| domain(b).ends_with(domain(a)),
        );
        let net = |i: usize| network(&rules[i]);
        index.networks.build(
            |a, b| net(a).cmp(&net(b)),
            |a, b| {
                let (addr, bits) = net(a);
                cidr_match(net(b).0, addr, bits)
            },
        );
        index
    }

    /// Select the earliest eligible compiled position. Recheck candidates
    /// for label boundaries, exact names, source scopes and address family.
    pub(super) fn first(
        &self,
        rules: &[RuleEntry],
        range: Range<usize>,
        host: &str,
        lookup: Lookup<'_>,
        matches: &dyn Fn(&RuleEntry, Lookup<'_>) -> bool,
    ) -> Option<usize> {
        if range.is_empty() {
            return None;
        }
        let mut best = range.end;
        let mut consider = |i: usize, mode: Lookup<'_>| {
            if i >= range.start && i < best && matches(&rules[i], mode) {
                best = i;
            }
        };
        let host = host.trim_end_matches('.');
        self.names.visit(
            |i| {
                name(&rules[i])
                    .bytes()
                    .rev()
                    .cmp(host.bytes().rev())
                    .is_le()
            },
            |i| consider(i, lookup),
        );
        let first_in = |positions: &[u32], end| {
            let start = positions.partition_point(|&i| (i as usize) < range.start);
            positions[start..]
                .iter()
                .map(|&i| i as usize)
                .take_while(|&i| i < end)
                .find(|&i| matches(&rules[i], lookup))
        };
        match lookup {
            Lookup::Addresses(ips) => {
                // A candidate only needs checking against the address that
                // found it. The winning direct rule later pins all its hits.
                for ip in ips {
                    self.networks.visit(
                        |i| network(&rules[i]).0 <= *ip,
                        |i| consider(i, Lookup::Addresses(std::slice::from_ref(ip))),
                    );
                }
            }
            Lookup::Unresolved => {
                if let Some(i) = first_in(&self.pending, best) {
                    best = i;
                }
            }
            Lookup::DomainOnly => {}
        }
        first_in(&self.other, best).or_else(|| (best < range.end).then_some(best))
    }
}
