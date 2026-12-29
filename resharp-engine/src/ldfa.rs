use std::collections::{HashMap, HashSet};

use rustc_hash::FxHashMap;

pub(crate) use resharp_algebra::nulls::has_any_null;
use resharp_algebra::nulls::{
    collect_nulls, NullState, Nullability, NullsId, StartPositions, EID_ALWAYS0, EID_BEGIN0,
    EID_CENTER0, EID_END0, EID_NONE,
};
use resharp_algebra::solver::TSetId;
use resharp_algebra::{NodeId, RegexBuilder};

use crate::accel::{MintermSearchValue, Skipper};
use crate::minterms::{collect_sets, collect_tregex_leaves, transition_term, PartitionTree};
pub(crate) use crate::scan::{collect_max_fwd, collect_max_rev};
use crate::scan::{
    collect_rev, collect_rev_complex, fwd_update, register_state, reserved_effects, scan_fwd,
    scan_fwd_first_null, scan_fwd_verify, ScanTables,
};
use crate::{Error, Match};

pub const NO_MATCH: usize = usize::MAX;
#[cfg(not(feature = "wide_state"))]
pub type Sid = u16;
#[cfg(feature = "wide_state")]
pub type Sid = u32;
pub const MAX_STATES: usize = Sid::MAX as usize;
#[cfg(not(feature = "wide_state"))]
pub const DEFAULT_MAX_STATES: usize = MAX_STATES;
#[cfg(feature = "wide_state")]
pub const DEFAULT_MAX_STATES: usize = 1 << 20;
pub const DFA_MISSING: Sid = 0;
pub const DFA_DEAD: Sid = 1;
pub const DFA_INITIAL: Sid = 2;

pub(crate) fn checked_capacity(n: usize) -> Result<usize, Error> {
    if n > MAX_STATES {
        return Err(Error::CapacityTooLarge(n));
    }
    Ok(n)
}

#[inline(always)]
fn as_sid(s: u32) -> Result<Sid, Error> {
    Sid::try_from(s).map_err(|_| Error::CapacityExceeded)
}

#[inline(always)]
fn found(pos: usize) -> Option<usize> {
    (pos != NO_MATCH).then_some(pos)
}

#[inline(always)]
pub(crate) fn context_at(pos: usize, len: usize) -> Nullability {
    if len == 0 {
        Nullability::EMPTYSTRING
    } else if pos == 0 {
        Nullability::BEGIN
    } else if pos == len {
        Nullability::END
    } else {
        Nullability::CENTER
    }
}

pub(crate) fn center_or_end(at_end: bool) -> Nullability {
    if at_end {
        Nullability::END
    } else {
        Nullability::CENTER
    }
}

fn advancing_branches(b: &mut RegexBuilder, node: NodeId) -> Vec<(TSetId, NodeId)> {
    let sder = match b.der(node, Nullability::CENTER) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut branches: Vec<(NodeId, TSetId)> = Vec::new();
    let mut stack = vec![(sder, TSetId::FULL)];
    b.iter_sat(
        &mut stack,
        &mut (|b, next, set| {
            if next != node {
                if let Some(e) = branches.iter_mut().find(|(n, _)| *n == next) {
                    e.1 = b.solver().or_id(e.1, set);
                } else {
                    branches.push((next, set));
                }
            }
        }),
    );
    branches.into_iter().map(|(n, s)| (s, n)).collect()
}

fn node_self_loop(b: &mut RegexBuilder, node: NodeId) -> TSetId {
    let sder = match b.der(node, Nullability::CENTER) {
        Ok(d) => d,
        Err(_) => return TSetId::EMPTY,
    };
    let mut sl = TSetId::EMPTY;
    let mut stack = vec![(sder, TSetId::FULL)];
    b.iter_sat(
        &mut stack,
        &mut (|b, next, set| {
            if next == node {
                sl = b.solver().or_id(sl, set);
            }
        }),
    );
    sl
}

fn extend_chain(
    b: &mut RegexBuilder,
    node_l: NodeId,
    start_set: TSetId,
    start_target: NodeId,
    bound: TSetId,
    max_depth: usize,
) -> Option<Vec<TSetId>> {
    let mut chain = vec![start_set];
    let mut cur = start_target;
    let mut visited = vec![node_l, start_target];
    loop {
        if b.get_nulls_id(cur) != NullsId::EMPTY {
            return Some(chain);
        }
        if chain.len() >= max_depth {
            return None;
        }
        let not_bound = b.solver().not_id(bound);
        let not_s0 = b.solver().not_id(start_set);
        let sl = node_self_loop(b, cur);
        let sl_nb = b.solver().and_id(sl, not_bound);
        let sl_extra = b.solver().and_id(sl_nb, not_s0);
        if sl_extra != TSetId::EMPTY {
            return None;
        }
        let mut cont: Vec<(TSetId, NodeId)> = Vec::new();
        for (s, m) in advancing_branches(b, cur) {
            if m == node_l {
                continue;
            }
            let s_nb = b.solver().and_id(s, not_bound);
            if s_nb == TSetId::EMPTY {
                continue;
            }
            if visited.contains(&m) {
                let extra = b.solver().and_id(s_nb, not_s0);
                if extra != TSetId::EMPTY {
                    return None;
                }
                continue;
            }
            if b.get_nulls_id(m) != NullsId::EMPTY {
                let s_bound = b.solver().and_id(s, bound);
                if s_bound != TSetId::EMPTY {
                    return None;
                }
            }
            cont.push((s_nb, m));
        }
        if cont.len() != 1 {
            return None;
        }
        chain.push(cont[0].0);
        cur = cont[0].1;
        visited.push(cur);
    }
}

#[inline(always)]
pub(crate) fn dfa_delta(state: u32, mt: u32, mt_log: u32) -> usize {
    (state << mt_log | mt) as usize
}

const SKIP_FREQ_THRESHOLD: u32 = 75_000;

fn skip_is_profitable(bytes: &[u8]) -> bool {
    if bytes.len() >= 256 {
        return false;
    }
    let freq_sum: u32 = bytes
        .iter()
        .filter(|&&b| b < 0x80)
        .map(|&b| crate::simd::BYTE_FREQ[b as usize] as u32)
        .sum();
    freq_sum < SKIP_FREQ_THRESHOLD
}

fn profitable_skip_ranges(bytes: &[u8]) -> Option<Vec<(u8, u8)>> {
    let ranges = crate::accel::byte_ranges(bytes);
    if ranges.is_empty() || ranges.len() > 4 {
        return None;
    }
    if !skip_is_profitable(bytes) {
        return None;
    }
    if bytes.len() > 128 && (256 - bytes.len()) < 16 {
        return None;
    }
    Some(ranges)
}

fn build_offset_skip(b: &mut RegexBuilder, node: NodeId) -> Option<crate::accel::SeqOffsetSearch> {
    const MAX_DEPTH: usize = 3;
    if b.get_nulls_id(node) != NullsId::EMPTY {
        return None;
    }
    let branches = advancing_branches(b, node);
    if branches.is_empty() {
        return None;
    }
    let all_adv = branches
        .iter()
        .fold(TSetId::EMPTY, |acc, &(s, _)| b.solver().or_id(acc, s));
    let mut best: Option<Vec<TSetId>> = None;
    let self_loop = node_self_loop(b, node);
    for &(s0, m0) in &branches {
        let not_s0 = b.solver().not_id(s0);
        if b.solver().and_id(self_loop, not_s0) != TSetId::EMPTY {
            continue;
        }
        let bound = b.solver().and_id(all_adv, not_s0);
        if let Some(chain) = extend_chain(b, node, s0, m0, bound, MAX_DEPTH) {
            let take = match &best {
                None => true,
                Some(prev) => chain.len() > prev.len(),
            };
            if chain.len() >= 2 && take {
                best = Some(chain);
            }
        }
    }
    let chain = best?;
    let byte_sets_raw: Vec<Vec<u8>> = chain.iter().map(|&s| b.solver().collect_bytes(s)).collect();
    if byte_sets_raw
        .iter()
        .any(|bs| bs.is_empty() || bs.len() > 64)
    {
        return None;
    }
    let not_s0 = b.solver().not_id(chain[0]);
    let bound_set = b.solver().and_id(all_adv, not_s0);
    let bound_bytes = b.solver().collect_bytes(bound_set);
    let bound = if bound_bytes.is_empty() {
        None
    } else if bound_bytes.len() <= 3 {
        Some(crate::accel::SeqBound::Bytes(
            crate::simd::RevSearchBytes::new(bound_bytes),
        ))
    } else {
        let ranges = crate::accel::byte_ranges(&bound_bytes);
        if ranges.is_empty() || ranges.len() > 4 {
            return None;
        }
        Some(crate::accel::SeqBound::Ranges(
            crate::simd::RevSearchRanges::new(ranges),
        ))
    };
    let all_sets: Vec<crate::accel::TSet> = byte_sets_raw
        .iter()
        .map(|bs| crate::accel::TSet::from_bytes(bs))
        .collect();
    let seq = crate::accel::RevTeddySearch::new(chain.len(), &byte_sets_raw, all_sets, 0);
    Some(crate::accel::SeqOffsetSearch {
        seq,
        seq_len: chain.len(),
        bound,
    })
}
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serialize", allow(missing_docs))]
pub struct LDFA {
    pub pruned: Sid,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub dead_skip: bool,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub prune_memo: FxHashMap<(NodeId, bool), NodeId>,
    pub begin_table: Vec<Sid>,
    pub center_table: Vec<Sid>,
    pub effects_id: Vec<Sid>,
    pub effects: Vec<Vec<NullState>>,
    pub center_effect_id: Vec<Sid>,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub effect_ids: FxHashMap<u32, Sid>,
    pub mt_log: u32,
    #[cfg_attr(feature = "serialize", serde(with = "crate::dump::array256"))]
    pub mt_lookup: [u8; 256],
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub minterms: Vec<TSetId>,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub state_nodes: Vec<NodeId>,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub node_to_state: HashMap<NodeId, Sid>,
    pub skip_ids: Vec<u8>,
    pub skip_searchers: Vec<Skipper>,
    pub max_capacity: usize,
    pub is_forward: bool,
    pub has_anchors: bool,
    pub initial_nullability: Nullability,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub ver: Vec<bool>,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub node_to_state_ver: HashMap<NodeId, Sid>,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub ver_initial: Sid,
    #[cfg_attr(feature = "serialize", serde(skip))]
    pub ver_begin: Vec<Sid>,
}

#[cfg_attr(feature = "serialize", allow(missing_docs))]
impl LDFA {
    pub fn new_rev(
        b: &mut RegexBuilder,
        initial: NodeId,
        max_capacity: usize,
    ) -> Result<LDFA, Error> {
        Self::new_inner(b, initial, max_capacity, false)
    }

    pub fn new_fwd(
        b: &mut RegexBuilder,
        initial: NodeId,
        max_capacity: usize,
    ) -> Result<LDFA, Error> {
        Self::new_inner(b, initial, max_capacity, true)
    }

    fn new_inner(
        b: &mut RegexBuilder,
        initial: NodeId,
        max_capacity: usize,
        is_forward: bool,
    ) -> Result<LDFA, Error> {
        let sets = collect_sets(b, initial);
        let minterms = PartitionTree::generate_minterms(sets, b.solver());
        let u8_lookup = PartitionTree::minterms_lookup(&minterms, b.solver());
        let max_capacity = checked_capacity(max_capacity)?;

        // state 0 = uncomputed, state 1 = dead
        let mut state_nodes: Vec<NodeId> = vec![NodeId::MISSING, NodeId::BOT];
        let mut node_to_state: HashMap<NodeId, Sid> = HashMap::new();
        node_to_state.insert(NodeId::BOT, DFA_DEAD);

        let mut effects_id: Vec<Sid> = vec![EID_NONE as Sid; 2]; // slots 0,1 (MISSING, DEAD)
        let mut center_effect_id: Vec<Sid> = vec![EID_NONE as Sid; 2];
        let (mut effect_ids, mut effects) = reserved_effects(b)?;

        let mut prune_memo: FxHashMap<(NodeId, bool), NodeId> = FxHashMap::default();

        // state 2
        register_state(
            &mut state_nodes,
            &mut node_to_state,
            &mut effects_id,
            &mut center_effect_id,
            &mut effect_ids,
            &mut effects,
            b,
            initial,
            true,
        )?;

        // state 3
        let bshape = crate::prefix::rev_boundary_shape(b, initial);
        let initial_pruned = match (is_forward, bshape) {
            (false, Some((rc, _, _))) => rc,
            _ => b.prune_begin(initial),
        };

        let pruned_sid = register_state(
            &mut state_nodes,
            &mut node_to_state,
            &mut effects_id,
            &mut center_effect_id,
            &mut effect_ids,
            &mut effects,
            b,
            initial_pruned,
            false,
        )?;

        let der0 = b.der(initial, Nullability::BEGIN)?;
        let mut begin_table = vec![DFA_DEAD; minterms.len()];
        for (idx, mt) in minterms.iter().enumerate() {
            let mut t = transition_term(b, der0, *mt);
            #[cfg(feature = "debug")]
            eprintln!("[begin_table] mt_idx={idx} pre_prune={}", b.pp(t));
            if is_forward {
                t = b.prune_fwd(t, &mut prune_memo);
            } else {
                t = b.prune_rev(t, &mut prune_memo);
            }
            #[cfg(feature = "debug")]
            eprintln!("[begin_table] mt_idx={idx} post_prune={}", b.pp(t));
            let sid = register_state(
                &mut state_nodes,
                &mut node_to_state,
                &mut effects_id,
                &mut center_effect_id,
                &mut effect_ids,
                &mut effects,
                b,
                t,
                false,
            )?;
            if state_nodes.len() > max_capacity {
                return Err(Error::CapacityExceeded);
            }
            if b.over_node_capacity() {
                return Err(Error::NodeCapacityExceeded(b.max_node_capacity));
            }
            begin_table[idx] = sid;
        }
        let num_minterms = minterms.len() as u32;
        let mt_log = (num_minterms as usize).next_power_of_two().trailing_zeros();
        let stride = 1usize << mt_log;
        let center_table_size = state_nodes.len() * stride;
        let mut center_table = vec![DFA_MISSING; center_table_size];
        for mt_idx in 0..minterms.len() {
            center_table[dfa_delta(DFA_DEAD as u32, mt_idx as u32, mt_log)] = DFA_DEAD;
        }

        let skip_ids = vec![0u8; state_nodes.len()];
        let mut dfa = LDFA {
            pruned: pruned_sid,
            dead_skip: false,
            prune_memo,
            begin_table,
            center_table,
            effects_id,
            effects,
            center_effect_id,
            effect_ids,
            mt_log,
            mt_lookup: u8_lookup,
            minterms,
            state_nodes,
            node_to_state,
            skip_ids,
            skip_searchers: Vec::new(),
            max_capacity,
            is_forward,
            has_anchors: b.contains_anchors(initial),
            initial_nullability: b.nullability(initial),
            ver: Vec::new(),
            node_to_state_ver: HashMap::new(),
            ver_initial: DFA_MISSING,
            ver_begin: Vec::new(),
        };
        dfa.ensure_capacity(pruned_sid);

        Ok(dfa)
    }

    #[inline(always)]
    pub fn dfa_delta(&self, state_id: Sid, mt: u32) -> usize {
        dfa_delta(state_id as u32, mt, self.mt_log)
    }

    pub fn ensure_capacity(&mut self, state_id: Sid) {
        let cap = state_id as usize + 1;
        if cap > self.effects_id.len() {
            let new_len = self.effects_id.len().max(4) * 2;
            let new_len = new_len.max(cap);
            self.effects_id.resize(new_len, EID_NONE as Sid);
            self.center_effect_id.resize(new_len, EID_NONE as Sid);
        }
        let stride = 1usize << self.mt_log;
        let needed = cap * stride;
        if needed > self.center_table.len() {
            let new_len = self.center_table.len().max(4) * 2;
            let new_len = new_len.max(needed);
            self.center_table.resize(new_len, DFA_MISSING);
        }
        if cap > self.skip_ids.len() {
            let new_len = self.skip_ids.len().max(4) * 2;
            let new_len = new_len.max(cap);
            self.skip_ids.resize(new_len, 0u8);
        }
        debug_assert!(self.center_table.len() >= cap * stride);
    }

    pub fn get_or_register(&mut self, b: &mut RegexBuilder, node: NodeId) -> Result<Sid, Error> {
        let sid = register_state(
            &mut self.state_nodes,
            &mut self.node_to_state,
            &mut self.effects_id,
            &mut self.center_effect_id,
            &mut self.effect_ids,
            &mut self.effects,
            b,
            node,
            false,
        )?;
        self.ensure_capacity(sid);
        Ok(sid)
    }

    fn get_or_register_ver(&mut self, b: &mut RegexBuilder, node: NodeId) -> Result<Sid, Error> {
        let known = self.state_nodes.len();
        let sid = register_state(
            &mut self.state_nodes,
            &mut self.node_to_state_ver,
            &mut self.effects_id,
            &mut self.center_effect_id,
            &mut self.effect_ids,
            &mut self.effects,
            b,
            node,
            false,
        )?;
        if sid as usize >= known {
            if self.ver.len() <= sid as usize {
                self.ver.resize(sid as usize + 1, false);
            }
            self.ver[sid as usize] = true;
        }
        self.ensure_capacity(sid);
        Ok(sid)
    }

    pub fn enable_verified(&mut self, b: &mut RegexBuilder) -> Result<(), Error> {
        if self.ver_initial != DFA_MISSING
            || self.state_nodes.is_empty()
            || !self.is_forward
            || self.initial_nullability != Nullability::NEVER
        {
            return Ok(());
        }
        self.node_to_state_ver.insert(NodeId::BOT, DFA_DEAD);
        let initial = self.state_nodes[DFA_INITIAL as usize];
        let der0 = b.der(initial, Nullability::BEGIN)?;
        let mut begin = Vec::with_capacity(self.minterms.len());
        for idx in 0..self.minterms.len() {
            let mut t = transition_term(b, der0, self.minterms[idx]);
            t = b.prune_fwd(t, &mut self.prune_memo);
            t = b.accept_lone_lookahead(t);
            begin.push(self.get_or_register_ver(b, t)?);
        }
        self.ver_initial = self.get_or_register_ver(b, initial)?;
        self.ver_begin = begin;
        Ok(())
    }

    fn try_create(&mut self, b: &mut RegexBuilder, curr: u32) {
        if let Ok(sid) = as_sid(curr) {
            self.create_state(b, sid).ok();
        }
    }

    #[inline(always)]
    pub fn lazy_transition(
        &mut self,
        b: &mut RegexBuilder,
        state_id: Sid,
        minterm_idx: u32,
    ) -> Result<Sid, Error> {
        let delta = self.dfa_delta(state_id, minterm_idx);
        if self.center_table[delta] != DFA_MISSING {
            return Ok(self.center_table[delta]);
        }
        self.lazy_transition_slow(b, state_id, minterm_idx)
    }

    #[cold]
    #[inline(never)]
    fn lazy_transition_slow(
        &mut self,
        b: &mut RegexBuilder,
        state_id: Sid,
        minterm_idx: u32,
    ) -> Result<Sid, Error> {
        if state_id == DFA_DEAD {
            return Ok(DFA_DEAD);
        }
        self.ensure_capacity(state_id);
        self.create_state(b, state_id)?;
        let delta = self.dfa_delta(state_id, minterm_idx);
        Ok(self.center_table[delta])
    }

    #[allow(dead_code)]
    pub fn precompile(&mut self, b: &mut RegexBuilder, threshold: usize) -> bool {
        use std::collections::VecDeque;
        let mut worklist: VecDeque<Sid> = VecDeque::new();
        let mut visited = HashSet::new();

        for &sid in &self.begin_table {
            if sid > DFA_DEAD {
                worklist.push_back(sid);
            }
        }

        let stride = 1usize << self.mt_log;
        while let Some(sid) = worklist.pop_front() {
            if !visited.insert(sid) {
                continue;
            }
            if visited.len() > threshold {
                return false;
            }
            self.ensure_capacity(sid);
            if self.create_state(b, sid).is_err() {
                return false;
            }
            let base = (sid as usize) * stride;
            for mt_idx in 0..self.minterms.len() {
                let next_sid = self.center_table[base | mt_idx];
                if next_sid > DFA_DEAD && !visited.contains(&next_sid) {
                    worklist.push_back(next_sid);
                }
            }
        }

        true
    }

    pub fn has_nonnullable_cycle(&self, b: &mut RegexBuilder, budget: usize) -> bool {
        use std::collections::VecDeque;

        let mut seed_nodes: Vec<NodeId> = Vec::new();
        for &sid in &self.begin_table {
            if sid > DFA_DEAD {
                let node = self.state_nodes[sid as usize];
                if node.0 > NodeId::BOT.0 {
                    seed_nodes.push(node);
                }
            }
        }

        let mut visited = HashSet::new();
        let mut worklist: VecDeque<NodeId> = VecDeque::new();
        let mut successors: HashMap<NodeId, Vec<NodeId>> = HashMap::new();

        for &node in &seed_nodes {
            if visited.insert(node) {
                worklist.push_back(node);
            }
        }

        while let Some(node) = worklist.pop_front() {
            if visited.len() > budget {
                return true;
            }
            let sder = match b.der(node, Nullability::CENTER) {
                Ok(d) => d,
                Err(_) => return true,
            };
            let mut leaves = Vec::new();
            collect_tregex_leaves(b, sder, &mut leaves);
            let mut succs = Vec::new();
            for next in leaves {
                if next.0 > NodeId::BOT.0 {
                    succs.push(next);
                    if visited.insert(next) {
                        worklist.push_back(next);
                    }
                }
            }
            successors.insert(node, succs);
        }

        let nonnull: HashSet<NodeId> = visited
            .iter()
            .copied()
            .filter(|&node| b.get_nulls_id(node) == NullsId::EMPTY)
            .collect();

        if nonnull.is_empty() {
            return false;
        }

        let mut color: HashMap<NodeId, u8> = HashMap::new();
        let mut stack: Vec<(NodeId, usize)> = Vec::new();
        for &start in &nonnull {
            if color.get(&start).copied().unwrap_or(0) != 0 {
                continue;
            }
            stack.push((start, 0));
            color.insert(start, 1);
            while let Some((node, idx)) = stack.last_mut() {
                let succs = successors.get(node).map(|v| v.as_slice()).unwrap_or(&[]);
                if *idx >= succs.len() {
                    color.insert(*node, 2);
                    stack.pop();
                    continue;
                }
                let next = succs[*idx];
                *idx += 1;
                if !nonnull.contains(&next) {
                    continue;
                }
                match color.get(&next).copied().unwrap_or(0) {
                    1 => return true,
                    0 => {
                        color.insert(next, 1);
                        stack.push((next, 0));
                    }
                    _ => {}
                }
            }
        }
        false
    }

    pub(crate) fn create_state(
        &mut self,
        b: &mut RegexBuilder,
        state_id: Sid,
    ) -> Result<(), Error> {
        let node = self.state_nodes[state_id as usize];
        if node == NodeId::MISSING {
            return Ok(());
        }
        self.ensure_capacity(state_id);
        if crate::simd::has_simd() {
            self.try_build_skip_simd(b, state_id as usize)?;
        }
        let sder = b.der(node, Nullability::CENTER).map_err(Error::Algebra)?;
        let src_ver = self.ver.get(state_id as usize).copied().unwrap_or(false)
            && self.center_effect_id[state_id as usize] == EID_NONE as Sid;
        for mt_idx in 0..self.minterms.len() {
            let delta = self.dfa_delta(state_id, mt_idx as u32);
            if self.center_table[delta] != DFA_MISSING {
                continue;
            }
            let mt = self.minterms[mt_idx];
            let mut next_node = transition_term(b, sder, mt);
            if self.is_forward {
                next_node = b.prune_fwd(next_node, &mut self.prune_memo);
                if src_ver {
                    next_node = b.accept_lone_lookahead(next_node);
                }
            } else {
                next_node = b.prune_rev(next_node, &mut self.prune_memo);
            }
            if self.state_nodes.len() >= self.max_capacity {
                return Err(Error::CapacityExceeded);
            }
            if b.over_node_capacity() {
                return Err(Error::NodeCapacityExceeded(b.max_node_capacity));
            }
            let next_sid = if src_ver {
                self.get_or_register_ver(b, next_node)?
            } else {
                self.get_or_register(b, next_node)?
            };
            self.ensure_capacity(next_sid);
            if next_sid == DFA_DEAD && self.dead_skip {
                self.ensure_dead_skip()?;
            }
            let delta = self.dfa_delta(state_id, mt_idx as u32);
            self.center_table[delta] = next_sid;
        }
        Ok(())
    }

    fn try_build_skip_simd(&mut self, b: &mut RegexBuilder, state: usize) -> Result<(), Error> {
        if self.skip_ids[state] != 0 {
            return Ok(());
        }
        let node = self.state_nodes[state];
        if node == NodeId::MISSING || node == NodeId::BOT {
            return Ok(());
        }

        let sder = b.der(node, Nullability::CENTER)?;

        let mut notany = TSetId::EMPTY;
        let mut stack = vec![(sder, TSetId::FULL)];
        b.iter_sat(
            &mut stack,
            &mut (|b, next, set| {
                if next == node {
                    notany = b.solver().or_id(notany, set)
                }
            }),
        );
        let any = b.solver().not_id(notany);

        let bytes = b.solver().collect_bytes(any);
        if bytes.len() == 256 {
            return Ok(());
        }
        if bytes.is_empty() {
            self.skip_ids[state] = self.get_or_create_skip_all()?;
            return Ok(());
        }
        if bytes.len() <= 3 {
            self.skip_ids[state] = self.get_or_create_skip_exact(bytes)?;
            return Ok(());
        }
        if let Some(ranges) = profitable_skip_ranges(&bytes) {
            self.skip_ids[state] = self.get_or_create_skip_range(ranges)?;
            return Ok(());
        }
        if !self.is_forward {
            if let Some(search) = build_offset_skip(b, node) {
                self.skip_ids[state] =
                    self.push_skip(Skipper::State(MintermSearchValue::SeqOffset(search)))?;
            }
        }
        Ok(())
    }

    pub(crate) fn enable_dead_skip(&mut self) -> Result<(), Error> {
        self.dead_skip = true;
        let first = (DFA_DEAD as usize + 1) << self.mt_log;
        if self.center_table[first..].contains(&DFA_DEAD) {
            self.ensure_dead_skip()?;
        }
        Ok(())
    }

    fn ensure_dead_skip(&mut self) -> Result<(), Error> {
        if self.skip_ids.len() > DFA_DEAD as usize && self.skip_ids[DFA_DEAD as usize] == 0 {
            self.skip_ids[DFA_DEAD as usize] = self.get_or_create_skip_all()?;
        }
        Ok(())
    }

    pub(crate) fn install_fwd_prefix(
        &mut self,
        b: &mut RegexBuilder,
        search: crate::accel::FwdPrefixSearch,
    ) -> Result<(), Error> {
        self.create_state(b, self.pruned)?;
        self.skip_ids[self.pruned as usize] =
            self.push_skip(Skipper::State(MintermSearchValue::FwdPrefix(search)))?;
        Ok(())
    }

    pub(crate) fn install_prefix(
        &mut self,
        b: &mut RegexBuilder,
        search: crate::accel::RevTeddySearch,
        resume: u32,
        window: u32,
    ) -> Result<(), Error> {
        self.create_state(b, self.pruned)?;
        let skipper = if resume == 0 {
            Skipper::Prefix(search)
        } else {
            self.create_state(b, resume as Sid)?;
            Skipper::Inner {
                search,
                resume,
                pruned: self.pruned as u32,
                window,
            }
        };
        let sid = self.push_skip(skipper)?;
        let p = self.pruned as usize;
        if p >= self.skip_ids.len() {
            self.skip_ids.resize(p + 1, 0);
        }
        self.skip_ids[p] = sid;
        Ok(())
    }

    fn prefix_kind(&self) -> (bool, bool) {
        let p = self.pruned as usize;
        let sid = self.skip_ids.get(p).copied().unwrap_or(0) as usize;
        if sid == 0 {
            return (false, false);
        }
        match self.skip_searchers.get(sid - 1) {
            Some(Skipper::Prefix(_)) => (true, false),
            Some(Skipper::Inner { .. }) => (true, true),
            _ => (false, false),
        }
    }

    fn push_skip(&mut self, skipper: Skipper) -> Result<u8, Error> {
        let sid = u8::try_from(self.skip_searchers.len() + 1)
            .map_err(|_| Error::LimitReached("more than 255 skip searchers in one DFA"))?;
        self.skip_searchers.push(skipper);
        Ok(sid)
    }

    fn get_or_create_skip(
        &mut self,
        eq: impl Fn(&MintermSearchValue) -> bool,
        make: impl FnOnce() -> MintermSearchValue,
    ) -> Result<u8, Error> {
        for (i, s) in self.skip_searchers.iter().enumerate() {
            if let Skipper::State(v) = s {
                if eq(v) {
                    return Ok((i + 1) as u8);
                }
            }
        }
        self.push_skip(Skipper::State(make()))
    }

    fn get_or_create_skip_all(&mut self) -> Result<u8, Error> {
        self.get_or_create_skip(
            |v| matches!(v, MintermSearchValue::All),
            || MintermSearchValue::All,
        )
    }

    fn get_or_create_skip_exact(&mut self, mut bytes: Vec<u8>) -> Result<u8, Error> {
        bytes.sort();
        self.get_or_create_skip(
            |v| matches!(v, MintermSearchValue::Exact(e) if e.bytes() == bytes),
            || MintermSearchValue::Exact(crate::simd::RevSearchBytes::new(bytes.clone())),
        )
    }

    fn get_or_create_skip_range(&mut self, mut ranges: Vec<(u8, u8)>) -> Result<u8, Error> {
        ranges.sort();
        self.get_or_create_skip(
            |v| matches!(v, MintermSearchValue::Range(r) if r.ranges() == ranges),
            || MintermSearchValue::Range(crate::simd::RevSearchRanges::new(ranges.clone())),
        )
    }

    #[inline(always)]
    fn scan_tables(&self, data: &[u8]) -> ScanTables {
        ScanTables {
            center_table: self.center_table.as_ptr(),
            effects: self.effects.as_ptr(),
            center_effect_id: self.center_effect_id.as_ptr(),
            data: data.as_ptr(),
            minterms_lookup: self.mt_lookup.as_ptr(),
            mt_log: self.mt_log,
        }
    }

    #[inline(always)]
    fn dispatch_scan_fwd(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
        max_end: usize,
    ) -> (u32, usize, usize, bool) {
        self.dispatch_scan_fwd_raw(tables, curr, pos, end, max_end)
    }

    #[inline(always)]
    fn dispatch_scan_fwd_raw(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
        max_end: usize,
    ) -> (u32, usize, usize, bool) {
        if self.can_skip() {
            scan_fwd::<true>(
                tables,
                self.effects_id.as_ptr(),
                &self.skip_ids,
                &self.skip_searchers,
                curr,
                pos,
                end,
                max_end,
            )
        } else {
            scan_fwd::<false>(
                tables,
                self.effects_id.as_ptr(),
                &[],
                &[],
                curr,
                pos,
                end,
                max_end,
            )
        }
    }

    #[inline(always)]
    fn dispatch_scan_fwd_verify(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
        max_end: usize,
    ) -> (u32, usize, usize, bool) {
        self.dispatch_scan_fwd_verify_raw(tables, curr, pos, end, max_end)
    }

    #[inline(always)]
    fn dispatch_scan_fwd_verify_raw(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
        max_end: usize,
    ) -> (u32, usize, usize, bool) {
        if self.can_skip() {
            scan_fwd_verify::<true>(
                tables,
                self.effects_id.as_ptr(),
                &self.skip_ids,
                &self.skip_searchers,
                curr,
                pos,
                end,
                max_end,
            )
        } else {
            scan_fwd_verify::<false>(
                tables,
                self.effects_id.as_ptr(),
                &[],
                &[],
                curr,
                pos,
                end,
                max_end,
            )
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn dispatch_collect_rev<const EARLY_EXIT: bool>(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        data: &[u8],
        nulls: &mut StartPositions,
        b: &mut RegexBuilder,
        conv_b: Option<&mut LDFA>,
        prev_entry: &mut usize,
        pending_entry: &mut usize,
    ) -> Result<(u32, usize, bool), Error> {
        let r = self.dispatch_collect_rev_raw::<EARLY_EXIT>(
            tables,
            curr,
            pos,
            data,
            nulls,
            b,
            conv_b,
            prev_entry,
            pending_entry,
        )?;
        Ok(r)
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn dispatch_collect_rev_raw<const EARLY_EXIT: bool>(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        data: &[u8],
        nulls: &mut StartPositions,
        b: &mut RegexBuilder,
        conv_b: Option<&mut LDFA>,
        prev_entry: &mut usize,
        pending_entry: &mut usize,
    ) -> Result<(u32, usize, bool), Error> {
        if self.can_skip() {
            collect_rev::<EARLY_EXIT, true>(
                tables,
                &self.skip_ids,
                &self.skip_searchers,
                curr,
                pos,
                data,
                nulls,
                b,
                conv_b,
                prev_entry,
                pending_entry,
            )
        } else {
            collect_rev::<EARLY_EXIT, false>(
                tables,
                &[],
                &[],
                curr,
                pos,
                data,
                nulls,
                b,
                None,
                prev_entry,
                pending_entry,
            )
        }
    }

    /// attempt to scan from this pos: may return non-match
    pub(crate) fn scan_fwd_optional(
        &mut self,
        b: &mut RegexBuilder,
        pos_begin: usize,
        data: &[u8],
    ) -> Result<Option<usize>, Error> {
        if pos_begin >= data.len() {
            let query = if pos_begin == 0 {
                Nullability::EMPTYSTRING
            } else {
                Nullability::END
            };
            let max_end = if self.initial_nullability.has(query) {
                pos_begin
            } else {
                NO_MATCH
            };
            return Ok(found(max_end));
        }

        let mut max_end: usize = if self.initial_nullability.has(if pos_begin == 0 {
            Nullability::BEGIN
        } else {
            Nullability::CENTER
        }) {
            pos_begin
        } else {
            NO_MATCH
        };

        let mt = self.mt_lookup[data[pos_begin] as usize];
        let mut curr = if pos_begin == 0 {
            self.begin_table[mt as usize] as u32
        } else {
            self.lazy_transition(b, self.pruned, mt as u32)? as u32
        };
        #[cfg(feature = "debug")]
        eprintln!("[sfo] begin curr={curr} max_end={max_end}");
        if curr <= DFA_DEAD as u32 {
            return Ok(found(max_end));
        }
        let end = data.len();
        let mut pos = pos_begin + 1;

        collect_max_fwd(
            &self.effects_id,
            &self.effects,
            curr,
            pos,
            center_or_end(pos == end),
            &mut max_end,
        );

        if pos == end {
            return Ok(found(max_end));
        }

        loop {
            let tables = self.scan_tables(data);
            let (state, new_pos, new_max, cache_miss) =
                self.dispatch_scan_fwd(&tables, curr, pos, end, max_end);
            max_end = new_max;
            #[cfg(feature = "debug")]
            eprintln!("[sfo] dispatch state={state} new_pos={new_pos} new_max={new_max} miss={cache_miss}");

            if !cache_miss {
                break;
            }

            let sid = as_sid(state)?;
            self.create_state(b, sid)?;

            let mt = self.mt_lookup[data[new_pos] as usize] as u32;
            // build a MISSING target instead of reading center_table directly:
            // DFA_MISSING (0) <= DFA_DEAD (1), so an uncreated final state would
            // otherwise break before the END-context collect below.
            curr = self.lazy_transition(b, sid, mt)? as u32;
            pos = new_pos + 1;
            if curr <= DFA_DEAD as u32 {
                break;
            }

            self.create_state(b, as_sid(curr)?)?;

            collect_max_fwd(
                &self.effects_id,
                &self.effects,
                curr,
                pos,
                center_or_end(pos == end),
                &mut max_end,
            );
            #[cfg(feature = "debug")]
            eprintln!("[sfo] miss-step curr={curr} pos={pos} end={end} max_end={max_end}");

            if pos == end {
                break;
            }
        }
        #[cfg(feature = "debug")]
        eprintln!("[sfo] return max_end={max_end}");

        Ok(found(max_end))
    }

    fn collect_fwd_ends(&self, state: u32, pos: usize, len: usize, out: &mut Vec<usize>) {
        let eid = self.effects_id[state as usize] as u32;
        match eid {
            EID_NONE => {}
            EID_CENTER0 => {
                if pos < len {
                    out.push(pos);
                }
            }
            EID_ALWAYS0 => out.push(pos),
            EID_BEGIN0 => {
                if pos == 0 {
                    out.push(pos);
                }
            }
            EID_END0 => {
                if pos == len {
                    out.push(pos);
                }
            }
            _ => {
                let ctx = center_or_end(pos == len);
                for n in &self.effects[eid as usize] {
                    let Some(e) = pos.checked_sub(n.rel as usize) else {
                        continue;
                    };
                    if n.mask.has(ctx) {
                        out.push(e);
                    }
                }
            }
        }
    }

    fn rev_ctx_at(pos: usize, len: usize) -> Nullability {
        if len == 0 {
            Nullability::EMPTYSTRING
        } else if pos == len {
            Nullability::BEGIN
        } else if pos == 0 {
            Nullability::END
        } else {
            Nullability::CENTER
        }
    }

    pub(crate) fn nullable_now(&self, state: Sid, ctx: Nullability) -> bool {
        let eid = self.effects_id[state as usize] as u32;
        match eid {
            EID_NONE => false,
            EID_ALWAYS0 => true,
            EID_CENTER0 => ctx.has(Nullability::CENTER),
            EID_BEGIN0 => ctx.has(Nullability::BEGIN),
            EID_END0 => ctx.has(Nullability::END),
            _ => self.effects[eid as usize]
                .iter()
                .any(|n| n.rel == 0 && n.mask.has(ctx)),
        }
    }

    fn collect_initial_nulls(&self, pos: usize, ctx: Nullability, out: &mut Vec<usize>) {
        if self.nullable_now(DFA_INITIAL, ctx) {
            out.push(pos);
        }
    }

    fn collect_rev_starts(&self, state: u32, pos: usize, len: usize, out: &mut Vec<usize>) {
        let eid = self.effects_id[state as usize] as u32;
        match eid {
            EID_NONE => {}
            EID_CENTER0 => {
                if pos > 0 && pos < len {
                    out.push(pos);
                }
            }
            EID_ALWAYS0 => out.push(pos),
            EID_BEGIN0 => {
                if pos == len {
                    out.push(pos);
                }
            }
            EID_END0 => {
                if pos == 0 {
                    out.push(pos);
                }
            }
            _ => {
                for n in &self.effects[eid as usize] {
                    let resolved = pos + n.rel as usize;
                    if resolved > len {
                        continue;
                    }
                    if n.mask.has(Self::rev_ctx_at(resolved, len)) {
                        out.push(resolved);
                    }
                }
            }
        }
    }

    pub fn scan_rev_all_nulls_from(
        &mut self,
        b: &mut RegexBuilder,
        from: usize,
        data: &[u8],
        out: &mut Vec<usize>,
    ) -> Result<(), Error> {
        debug_assert!(from <= data.len());
        let len = data.len();
        self.collect_initial_nulls(from, Self::rev_ctx_at(from, len), out);
        if from == 0 {
            return Ok(());
        }
        let mt = self.mt_lookup[data[from - 1] as usize];
        let mut curr = if from == len {
            self.begin_table[mt as usize] as u32
        } else {
            self.lazy_transition(b, self.pruned, mt as u32)? as u32
        };
        if curr <= DFA_DEAD as u32 {
            return Ok(());
        }
        let mut pos = from - 1;
        self.collect_rev_starts(curr, pos, len, out);
        while pos > 0 && curr > DFA_DEAD as u32 {
            let mt = self.mt_lookup[data[pos - 1] as usize] as u32;
            curr = self.lazy_transition(b, as_sid(curr)?, mt)? as u32;
            pos -= 1;
            if curr <= DFA_DEAD as u32 {
                break;
            }
            self.collect_rev_starts(curr, pos, len, out);
        }
        Ok(())
    }

    pub fn scan_fwd_all_nulls_to(
        &mut self,
        b: &mut RegexBuilder,
        pos_begin: usize,
        hi: usize,
        data: &[u8],
        out: &mut Vec<usize>,
    ) -> Result<(), Error> {
        debug_assert!(hi <= data.len());
        debug_assert!(pos_begin <= hi);
        let len = data.len();
        self.collect_initial_nulls(pos_begin, context_at(pos_begin, len), out);
        if pos_begin >= hi || pos_begin >= len {
            return Ok(());
        }

        let mt = self.mt_lookup[data[pos_begin] as usize];
        let mut curr = if pos_begin == 0 {
            self.begin_table[mt as usize] as u32
        } else {
            self.lazy_transition(b, self.pruned, mt as u32)? as u32
        };
        if curr <= DFA_DEAD as u32 {
            return Ok(());
        }
        let end = data.len();
        let mut pos = pos_begin + 1;

        self.collect_fwd_ends(curr, pos, end, out);
        while pos < hi && curr > DFA_DEAD as u32 {
            let mt = self.mt_lookup[data[pos] as usize] as u32;
            curr = self.lazy_transition(b, as_sid(curr)?, mt)? as u32;
            pos += 1;
            if curr <= DFA_DEAD as u32 {
                break;
            }
            self.collect_fwd_ends(curr, pos, end, out);
        }

        Ok(())
    }

    /// scan_fwd_all is guaranteed to find a match, given a valid, pre-checked start position
    #[inline(never)]
    pub fn scan_fwd_all(
        &mut self,
        b: &mut RegexBuilder,
        nulls: &StartPositions,
        data: &[u8],
        matches: &mut Vec<Match>,
    ) -> Result<(), Error> {
        if nulls.is_empty() {
            return Ok(());
        }
        let data_end = data.len();

        let mut next_start = 0usize;

        let runs = nulls.runs();
        let n_runs = runs.len();
        let starts_at_zero = runs[n_runs - 1].0 == 0;

        if starts_at_zero {
            let mut l_pos = 0usize;
            let mut l_max_end: usize = if self.initial_nullability.has(Nullability::BEGIN) {
                0
            } else {
                NO_MATCH
            };

            // manually take first step
            let mt = self.mt_lookup[data[l_pos] as usize] as u32;
            let mut l_state = if self.ver_initial != DFA_MISSING {
                self.ver_begin[mt as usize]
            } else {
                self.begin_table[mt as usize]
            } as _;
            l_pos = 1;

            loop {
                let tables = self.scan_tables(data);
                let (state, new_pos, new_max, cache_miss) =
                    self.dispatch_scan_fwd(&tables, l_state, l_pos, data_end, l_max_end);
                l_max_end = new_max;
                if cache_miss {
                    let (flush_state, flush_pos) = if new_pos >= data_end {
                        (state, new_pos)
                    } else {
                        let mt = self.mt_lookup[data[new_pos] as usize] as u32;
                        let new_state = self.lazy_transition(b, as_sid(state)?, mt)? as u32;
                        l_pos = new_pos + 1;
                        l_state = new_state;
                        if l_pos != data_end {
                            continue;
                        }
                        (new_state, l_pos)
                    };
                    l_max_end = unsafe {
                        fwd_update::<true>(
                            self.effects_id.as_ptr(),
                            self.effects.as_ptr(),
                            flush_state,
                            flush_pos,
                            l_max_end,
                        )
                    };
                }
                debug_assert_ne!(
                    NO_MATCH, l_max_end,
                    "find_all: forward scan found no end for reverse-proposed start 0"
                );
                if l_max_end != NO_MATCH {
                    matches.push(Match {
                        start: 0,
                        end: l_max_end,
                    });
                    next_start = l_max_end;
                }
                break;
            }
        }

        let mut ri = n_runs;
        while ri != 0 {
            ri -= 1;
            let (lo, hi) = runs[ri];
            if hi <= next_start {
                continue;
            }
            let mut start = lo.max(next_start);
            if starts_at_zero && start == 0 {
                start = 1;
            }
            while start < hi {
                if start == data_end {
                    matches.push(Match { start, end: start });
                    return Ok(());
                }

                let mut l_pos = start;
                let mut l_state = if self.ver_initial != DFA_MISSING {
                    self.ver_initial
                } else {
                    DFA_INITIAL
                } as u32;
                let mut l_max_end = NO_MATCH;
                loop {
                    let tables = self.scan_tables(data);
                    let (state, new_pos, new_max, cache_miss) =
                        self.dispatch_scan_fwd(&tables, l_state, l_pos, data_end, l_max_end);
                    l_max_end = new_max;
                    if cache_miss {
                        debug_assert!(new_pos >= l_pos, "backwards");
                        let mt = self.mt_lookup[data[new_pos] as usize] as u32;
                        let next_state = self.lazy_transition(b, as_sid(state)?, mt)? as u32;
                        l_pos = new_pos + 1;
                        l_state = next_state;
                        if l_pos != data_end {
                            continue;
                        }
                        l_max_end = unsafe {
                            fwd_update::<true>(
                                self.effects_id.as_ptr(),
                                self.effects.as_ptr(),
                                l_state,
                                l_pos,
                                l_max_end,
                            )
                        };
                        debug_assert_ne!(
                            NO_MATCH, l_max_end,
                            "find_all: forward scan found no end for reverse-proposed start"
                        );
                        if l_max_end != NO_MATCH {
                            matches.push(Match {
                                start,
                                end: l_max_end,
                            });
                            next_start = l_max_end;
                        }
                        break;
                    }
                    debug_assert!(
                        l_max_end >= start,
                        "unexpected end {} > {}",
                        l_max_end,
                        start
                    );
                    debug_assert_ne!(
                        NO_MATCH, l_max_end,
                        "find_all: forward scan found no end for reverse-proposed start"
                    );
                    if l_max_end != NO_MATCH {
                        matches.push(Match {
                            start,
                            end: l_max_end,
                        });
                        next_start = l_max_end;
                    }
                    break;
                }
                start = (start + 1).max(next_start);
            }
        }

        Ok(())
    }

    pub fn walk_input(
        &mut self,
        b: &mut RegexBuilder,
        pos: usize,
        len: usize,
        data: &[u8],
    ) -> Result<u32, Error> {
        let (mut state, start_i) = if pos == 0 {
            let mt = self.mt_lookup[data[pos] as usize];
            (self.begin_table[mt as usize], 1usize)
        } else {
            (self.pruned, 0usize)
        };
        if state <= DFA_DEAD {
            return Ok(0);
        }
        for i in start_i..len {
            let mt = self.mt_lookup[data[pos + i] as usize] as u32;
            state = self.lazy_transition(b, state, mt)?;
            if state <= DFA_DEAD {
                return Ok(0);
            }
        }
        Ok(state as u32)
    }

    /// Advance the DFA from `state`/`pos_begin` until a CENTER-nullable state or end of input.
    /// Returns `(state, pos, hit_null)`: `hit_null=true` means CENTER-nullable (verify with
    /// `has_any_null`); `hit_null=false` means either DFA_DEAD or input exhausted.
    #[cfg_attr(not(feature = "stream"), allow(dead_code))]
    pub(crate) fn scan_fwd_first_null_from(
        &mut self,
        b: &mut RegexBuilder,
        state: u32,
        pos_begin: usize,
        data: &[u8],
    ) -> Result<(u32, usize, bool), Error> {
        if state <= DFA_DEAD as u32 {
            return Ok((state, pos_begin, false));
        }
        if has_any_null(&self.effects_id, &self.effects, state, Nullability::CENTER) {
            return Ok((state, pos_begin, true));
        }
        let end = data.len();
        let mut pos = pos_begin;
        let mut curr = state;
        if pos >= end {
            return Ok((curr, pos, false));
        }
        loop {
            let tables = self.scan_tables(data);
            let (state_out, new_pos, hit_null, cache_miss) =
                self.dispatch_scan_fwd_first_null(&tables, curr, pos, end);
            if hit_null {
                return Ok((state_out, new_pos, true));
            }
            if !cache_miss {
                return Ok((state_out, new_pos, false));
            }
            let mt = self.mt_lookup[data[new_pos] as usize] as u32;
            curr = self.lazy_transition(b, as_sid(state_out)?, mt)? as u32;
            pos = new_pos + 1;
            if curr <= DFA_DEAD as u32 {
                return Ok((curr, pos, false));
            }
            self.try_create(b, curr);
            if has_any_null(&self.effects_id, &self.effects, curr, Nullability::CENTER) {
                return Ok((curr, pos, true));
            }
            if pos >= end {
                return Ok((curr, pos, false));
            }
        }
    }

    pub(crate) fn matches_from(
        &mut self,
        b: &mut RegexBuilder,
        pos_begin: usize,
        data: &[u8],
    ) -> Result<bool, Error> {
        let end = data.len();
        let (curr, pos) = if pos_begin == 0 {
            if self.initial_nullability.has(Nullability::BEGIN) {
                return Ok(true);
            }
            let mt = self.mt_lookup[data[0] as usize];
            (self.begin_table[mt as usize] as u32, 1usize)
        } else {
            (DFA_INITIAL as u32, pos_begin)
        };
        if curr <= DFA_DEAD as u32 {
            return Ok(false);
        }
        let (state, fpos, hit) = self.scan_fwd_first_null_from(b, curr, pos, data)?;
        if hit && fpos < end {
            return Ok(true);
        }
        Ok(fpos >= end
            && state > DFA_DEAD as u32
            && has_any_null(&self.effects_id, &self.effects, state, Nullability::END))
    }

    #[inline(always)]
    #[cfg_attr(not(feature = "stream"), allow(dead_code))]
    fn dispatch_scan_fwd_first_null(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
    ) -> (u32, usize, bool, bool) {
        self.dispatch_scan_fwd_first_null_raw(tables, curr, pos, end)
    }

    #[inline(always)]
    #[cfg_attr(not(feature = "stream"), allow(dead_code))]
    fn dispatch_scan_fwd_first_null_raw(
        &self,
        tables: &ScanTables,
        curr: u32,
        pos: usize,
        end: usize,
    ) -> (u32, usize, bool, bool) {
        if self.can_skip() {
            scan_fwd_first_null::<true>(
                tables,
                self.effects_id.as_ptr(),
                &self.skip_ids,
                &self.skip_searchers,
                curr,
                pos,
                end,
            )
        } else {
            scan_fwd_first_null::<false>(tables, self.effects_id.as_ptr(), &[], &[], curr, pos, end)
        }
    }

    /// scan forward from a state and pos
    pub fn scan_fwd_from(
        &mut self,
        b: &mut RegexBuilder,
        state: u32,
        pos_begin: usize,
        data: &[u8],
    ) -> Result<Option<usize>, Error> {
        if state <= DFA_DEAD as u32 {
            return Ok(None);
        }
        let end = data.len();
        let mut pos = pos_begin;
        let mut curr = state;
        let mut max_end: usize = NO_MATCH;

        collect_max_fwd(
            &self.effects_id,
            &self.effects,
            curr,
            pos,
            center_or_end(pos >= end),
            &mut max_end,
        );

        if pos >= end {
            return Ok(found(max_end));
        }

        loop {
            let tables = self.scan_tables(data);
            let (state_out, new_pos, new_max, cache_miss) =
                self.dispatch_scan_fwd_verify(&tables, curr, pos, end, max_end);
            max_end = new_max;

            if !cache_miss {
                break;
            }

            let mt = self.mt_lookup[data[new_pos] as usize] as u32;
            curr = self.lazy_transition(b, as_sid(state_out)?, mt)? as u32;
            pos = new_pos + 1;
            if curr <= DFA_DEAD as u32 {
                break;
            }

            self.try_create(b, curr);

            collect_max_fwd(
                &self.effects_id,
                &self.effects,
                curr,
                pos,
                center_or_end(pos >= end),
                &mut max_end,
            );

            if pos >= end {
                break;
            }
        }

        Ok(found(max_end))
    }

    pub fn scan_rev_from(
        &mut self,
        b: &mut RegexBuilder,
        end: usize,
        begin: usize,
        data: &[u8],
    ) -> Result<Option<usize>, Error> {
        self.scan_rev_from_inner::<false>(b, end, begin, data)
    }

    pub(crate) fn matches_rev_from(
        &mut self,
        b: &mut RegexBuilder,
        end: usize,
        begin: usize,
        data: &[u8],
    ) -> Result<bool, Error> {
        Ok(self
            .scan_rev_from_inner::<true>(b, end, begin, data)?
            .is_some())
    }

    fn scan_rev_from_inner<const FIRST: bool>(
        &mut self,
        b: &mut RegexBuilder,
        end: usize,
        begin: usize,
        data: &[u8],
    ) -> Result<Option<usize>, Error> {
        if end == 0 || end > data.len() || end <= begin {
            return Ok(None);
        }
        let start_pos = end - 1;
        let mt = self.mt_lookup[data[start_pos] as usize] as u32;
        let mut curr = self.begin_table[mt as usize] as u32;
        if curr <= DFA_DEAD as u32 {
            return Ok(None);
        }

        let mut min_start = NO_MATCH;
        collect_max_rev(
            &self.effects_id,
            &self.effects,
            curr,
            start_pos,
            center_or_end(start_pos == begin),
            &mut min_start,
        );
        if FIRST && min_start != NO_MATCH {
            return Ok(found(min_start));
        }

        let mut pos = start_pos;
        while pos > begin {
            pos -= 1;
            let mt = self.mt_lookup[data[pos] as usize] as u32;
            let delta = dfa_delta(curr, mt, self.mt_log);
            let next = self.center_table[delta];
            if next == DFA_MISSING {
                curr = self.lazy_transition(b, as_sid(curr)?, mt)? as u32;
                self.try_create(b, curr);
            } else {
                curr = next as u32;
            }
            if curr <= DFA_DEAD as u32 {
                break;
            }
            collect_max_rev(
                &self.effects_id,
                &self.effects,
                curr,
                pos,
                center_or_end(pos == begin),
                &mut min_start,
            );
            if FIRST && min_start != NO_MATCH {
                return Ok(found(min_start));
            }
        }

        Ok(found(min_start))
    }

    pub(crate) fn can_skip(&self) -> bool {
        !self.skip_searchers.is_empty()
    }

    pub fn collect_rev(
        &mut self,
        b: &mut RegexBuilder,
        start_pos: usize,
        data: &[u8],
        nulls: &mut StartPositions,
        conv_b: Option<&mut LDFA>,
    ) -> Result<(), Error> {
        self.collect_rev_inner::<false>(b, start_pos, data, nulls, conv_b)
    }

    pub fn collect_rev_first(
        &mut self,
        b: &mut RegexBuilder,
        start_pos: usize,
        data: &[u8],
        nulls: &mut StartPositions,
        conv_b: Option<&mut LDFA>,
    ) -> Result<(), Error> {
        self.collect_rev_inner::<true>(b, start_pos, data, nulls, conv_b)
    }

    #[cold]
    pub fn len_1_rev(&mut self, curr: u32, nulls: &mut StartPositions) -> Result<(), Error> {
        collect_nulls(
            &self.effects_id,
            &self.effects,
            curr,
            0,
            Nullability::END,
            nulls,
        );
        Ok(())
    }

    /// whole input rev to pos 0
    fn collect_rev_inner<const EARLY_EXIT: bool>(
        &mut self,
        b: &mut RegexBuilder,
        start_pos: usize,
        data: &[u8],
        nulls: &mut StartPositions,
        conv_b: Option<&mut LDFA>,
    ) -> Result<(), Error> {
        let mut curr = self.begin_table[self.mt_lookup[data[start_pos] as usize] as usize] as u32;
        if data.len() == 1 {
            return self.len_1_rev(curr, nulls);
        }

        let (has_prefix, is_conv) = self.prefix_kind();
        if is_conv {
            let conv_b = conv_b.expect("convergence prefix requires a forward `b` verifier");
            collect_nulls(
                &self.effects_id,
                &self.effects,
                curr,
                start_pos,
                Nullability::CENTER,
                nulls,
            );
            if EARLY_EXIT && !nulls.is_empty() {
                return Ok(());
            }
            return self.collect_rev_prefix::<EARLY_EXIT>(
                b,
                start_pos,
                curr,
                data,
                nulls,
                Some(conv_b),
            );
        }

        collect_nulls(
            &self.effects_id,
            &self.effects,
            curr,
            start_pos,
            Nullability::CENTER,
            nulls,
        );

        #[cfg(feature = "debug")]
        {
            let node = self.trace_node(curr);
            let eid = self.effects_id[curr as usize];
            eprintln!(
                "[rev pos={start_pos}] state={curr} eid={eid} node={:.80} nulls={nulls:?}",
                b.pp(node)
            );
        }

        if has_prefix {
            return self.collect_rev_prefix::<EARLY_EXIT>(b, start_pos, curr, data, nulls, None);
        }

        if EARLY_EXIT && !nulls.is_empty() {
            return Ok(());
        }

        if curr == DFA_DEAD as u32 {
            return Ok(());
        }

        let mut pos = start_pos;
        let mut prev_entry = usize::MAX;
        let mut pending_entry = usize::MAX;

        loop {
            let tables = self.scan_tables(data);
            let (state, new_pos, cache_miss) = self.dispatch_collect_rev::<EARLY_EXIT>(
                &tables,
                curr,
                pos,
                data,
                nulls,
                b,
                None,
                &mut prev_entry,
                &mut pending_entry,
            )?;

            if EARLY_EXIT && !nulls.is_empty() {
                return Ok(());
            }

            if !cache_miss {
                let _ = self.handle_rev_end(b, as_sid(state)?, data, nulls)?;
                break;
            }

            let sid = as_sid(state)?;
            self.create_state(b, sid)?;

            let mt = self.mt_lookup[data[new_pos] as usize] as u32;
            let delta = self.dfa_delta(sid, mt);
            curr = self.center_table[delta] as u32;
            pos = new_pos;

            if curr <= DFA_DEAD as u32 {
                break;
            }

            collect_nulls(
                &self.effects_id,
                &self.effects,
                curr,
                pos,
                center_or_end(pos == 0),
                nulls,
            );
            #[cfg(feature = "debug")]
            {
                let node = self.trace_node(curr);
                let eid = self.effects_id[curr as usize];
                eprintln!(
                    "[rev pos={pos}] state={curr} eid={eid} node={} nulls={nulls:?}",
                    b.pp(node)
                );
            }
            if EARLY_EXIT && !nulls.is_empty() {
                return Ok(());
            }
        }

        Ok(())
    }

    fn collect_rev_prefix<const EARLY_EXIT: bool>(
        &mut self,
        b: &mut RegexBuilder,
        start_pos: usize,
        start_state: u32,
        data: &[u8],
        nulls: &mut StartPositions,
        mut conv_b: Option<&mut LDFA>,
    ) -> Result<(), Error> {
        let mut curr = start_state;
        let mut pos = start_pos;
        if EARLY_EXIT && !nulls.is_empty() {
            return Ok(());
        }

        if !self.has_anchors {
            pos = data.len();
            curr = self.pruned as u32;
        }

        let mut prev_entry = usize::MAX;
        let mut pending_entry = usize::MAX;

        loop {
            let tables = self.scan_tables(data);
            let (state, new_pos, cache_miss) = self.dispatch_collect_rev::<EARLY_EXIT>(
                &tables,
                curr,
                pos,
                data,
                nulls,
                b,
                conv_b.as_deref_mut(),
                &mut prev_entry,
                &mut pending_entry,
            )?;

            if EARLY_EXIT && !nulls.is_empty() {
                return Ok(());
            }

            if cache_miss {
                let sid = as_sid(state)?;
                self.create_state(b, sid)?;
                curr = sid as u32;
                pos = new_pos + 1;
                continue;
            } else {
                let _ = self.handle_rev_end(b, as_sid(state)?, data, nulls)?;
                break;
            }
        }
        Ok(())
    }

    /// `MISSING` on a loaded DFA, dumps carry no nodes
    #[cfg(feature = "debug")]
    fn trace_node(&self, sid: u32) -> NodeId {
        self.state_nodes
            .get(sid as usize)
            .copied()
            .unwrap_or(NodeId::MISSING)
    }

    #[cfg_attr(not(feature = "debug"), allow(unused_variables))]
    fn handle_rev_end(
        &mut self,
        b: &mut RegexBuilder,
        sid: Sid,
        data: &[u8],
        nulls: &mut StartPositions,
    ) -> Result<Sid, Error> {
        let mt = self.mt_lookup[data[0] as usize] as u32;
        #[cfg(feature = "debug")]
        {
            let delta = self.dfa_delta(sid, mt);
            let cached = if delta < self.center_table.len() {
                self.center_table[delta]
            } else {
                DFA_MISSING
            };
            eprintln!("[handle_rev_end] sid={sid} mt={mt} delta={delta} center_cached={cached}");
        }
        let new_state = self.lazy_transition(b, sid, mt)?;
        #[cfg(feature = "debug")]
        {
            let node = self.trace_node(sid as u32);
            let eid = self.effects_id[sid as usize];
            eprintln!(
                "[pre end] sid={sid} new_state={new_state} eid={eid} node={:.80} nulls={nulls:?}",
                b.pp(node)
            );
        }
        #[cfg(feature = "debug")]
        {
            let node = self.trace_node(new_state as u32);
            let eid = self.effects_id[new_state as usize];
            eprintln!(
                "[rev end] state={new_state} eid={eid} node={:.80} nulls={nulls:?}",
                b.pp(node)
            );
        }

        let effect = self.effects_id[new_state as usize] as u32;
        collect_rev_complex(self.effects.as_ptr(), effect, 0, Nullability::END, nulls);
        Ok(new_state)
    }
}
