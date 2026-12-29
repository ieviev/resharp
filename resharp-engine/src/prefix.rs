use resharp_algebra::nulls::Nullability;
use resharp_algebra::solver::TSetId;
use resharp_algebra::{Kind, NodeId, RegexBuilder};
use rustc_hash::FxHashSet;
use std::collections::{BTreeMap, BTreeSet};

use crate::Error;

#[cfg(feature = "debug")]
#[allow(dead_code)]
pub(crate) fn pp_sets(b: &RegexBuilder, sets: &[TSetId]) -> String {
    sets.iter()
        .map(|&s| b.solver_ref().pp(s))
        .collect::<Vec<_>>()
        .join(";")
}

pub(crate) fn calc_prefix_sets_inner(
    b: &mut RegexBuilder,
    start: NodeId,
    strip_prefix: bool,
) -> Result<Vec<TSetId>, crate::Error> {
    let mut result = Vec::new();
    let mut node = start;
    let mut redundant = BTreeSet::new();
    redundant.insert(NodeId::BOT);
    redundant.insert(start);
    let mut visited: BTreeSet<NodeId> = BTreeSet::new();

    loop {
        if !result.is_empty() && redundant.contains(&node) {
            break;
        }

        if !result.is_empty() && !visited.insert(node) {
            result.clear();
            break;
        }

        if b.any_nonbegin_nullable(node) {
            break;
        }

        let der = b
            .der(node, Nullability::CENTER)
            .map_err(crate::Error::Algebra)?;
        let mut targets: Vec<(NodeId, TSetId)> = Vec::new();
        b.collect_der_targets(der, TSetId::FULL, &mut targets);
        let full_union = if !strip_prefix {
            targets
                .iter()
                .filter(|(t, _)| *t != NodeId::BOT)
                .fold(TSetId::EMPTY, |acc, &(_, cs)| b.solver().or_id(acc, cs))
        } else {
            TSetId::EMPTY
        };

        targets.retain(|(t, _)| !redundant.contains(t));

        if targets.is_empty() {
            result.clear();
            break;
        }

        if targets.len() == 1 {
            let (target, char_set) = targets[0];
            if target == node {
                result.clear();
                break;
            }
            let set = if !strip_prefix && full_union != TSetId::EMPTY {
                full_union
            } else {
                char_set
            };
            result.push(set);
            if strip_prefix
                && result.len() >= 16
                && result[result.len() - 16..].iter().all(|&s| s == set)
            {
                let bytes = b.solver_ref().collect_bytes(set).len();
                let limit = if bytes >= 128 { 16 } else { 64 };
                if result.len() >= limit && result[result.len() - limit..].iter().all(|&s| s == set)
                {
                    break;
                }
            }
            if strip_prefix && result.len() >= 64 {
                let tail = &result[result.len() - 64..];
                if (2..=16).any(|period| tail[period..] == tail[..64 - period]) {
                    break;
                }
            }
            node = target;
        } else {
            break;
        }
    }

    Ok(result)
}

/// True (anchored) prefix sets from the reversed pattern.
pub fn calc_prefix_sets(
    b: &mut RegexBuilder,
    rev_start: NodeId,
) -> Result<Vec<TSetId>, crate::Error> {
    let rev_start = b.nonbegins(rev_start);
    let safe = b.strip_prefix_safe(rev_start);
    calc_prefix_sets_inner(b, safe, true)
}

/// potential start prefix, but does not guarantee the match starts here.
/// eg .*a.* -> a does guarantee there is a match, but not where it starts
pub fn calc_potential_start_prune(
    b: &mut RegexBuilder,
    node: NodeId,
    max_prefix_len: usize,
    max_frontier_size: usize,
    exclude_initial: bool,
) -> Result<Vec<TSetId>, crate::Error> {
    let node = b.prune_begin(node);
    let node = b.strip_prefix_safe(node);
    calc_potential_start(b, node, max_prefix_len, max_frontier_size, exclude_initial)
}

/// potential start prefix, may have false positives, but no false negatives.
pub fn calc_potential_start(
    b: &mut RegexBuilder,
    initial_node: NodeId,
    max_prefix_len: usize,
    max_frontier_size: usize,
    exclude_initial: bool,
) -> Result<Vec<TSetId>, crate::Error> {
    let mut nodes: BTreeSet<NodeId> = BTreeSet::new();
    nodes.insert(initial_node);
    let mut depth: BTreeMap<NodeId, usize> = BTreeMap::new();
    depth.insert(initial_node, 0);

    let mut result = Vec::new();
    let mut step: usize = 0;

    let mut sat_stack: Vec<(resharp_algebra::TRegexId, TSetId)> = Vec::new();

    loop {
        if nodes.is_empty() || nodes.len() > max_frontier_size || result.len() >= max_prefix_len {
            break;
        }

        if nodes.iter().any(|&n| b.any_nonbegin_nullable(n)) {
            break;
        }

        let mut union_set = TSetId::EMPTY;
        let mut next_nodes: BTreeSet<NodeId> = BTreeSet::new();
        let next_step = step + 1;

        for &node in &nodes.clone() {
            let der = b
                .der(node, Nullability::CENTER)
                .map_err(crate::Error::Algebra)?;
            sat_stack.push((der, TSetId::FULL));
            b.iter_sat(&mut sat_stack, &mut |b, target, char_set| {
                if exclude_initial && target == initial_node {
                    return;
                }
                if target == NodeId::BOT {
                    return;
                }
                union_set = b.solver().or_id(union_set, char_set);
                next_nodes.insert(target);
                depth.entry(target).or_insert(next_step);
            });
        }

        if next_nodes.is_empty() || union_set == TSetId::EMPTY {
            if next_nodes.is_empty() {
                result.clear();
            }
            break;
        }

        result.push(union_set);
        nodes = next_nodes;
        step = next_step;
    }

    Ok(result)
}

fn collect_loop_factored_bodies(b: &RegexBuilder, init: NodeId) -> Option<Vec<NodeId>> {
    let mut bodies = Vec::new();
    let mut stack = vec![init];
    while let Some(n) = stack.pop() {
        if n.is_inter(b) {
            stack.push(n.left(b));
            stack.push(n.right(b));
        } else if n.is_concat(b) && n.left(b) == NodeId::TS {
            bodies.push(n.right(b));
        } else {
            return None;
        }
    }
    Some(bodies)
}

fn synthesize_inter_constraint(b: &mut RegexBuilder, init: NodeId) -> Option<NodeId> {
    if !init.is_inter(b) {
        return None;
    }
    let bodies = collect_loop_factored_bodies(b, init)?;
    if bodies.is_empty() {
        return None;
    }
    Some(b.mk_unions(bodies.into_iter()))
}

/// Detect a reverse start `[_*] ~(_*X) tail`. Returns `(rc, boundary, tail)`
/// where `rc` is the begin-relaxed node `~(_*X) tail`, `boundary = [^X]`.
pub(crate) fn rev_boundary_shape(
    b: &mut RegexBuilder,
    rev_start: NodeId,
) -> Option<(NodeId, Option<TSetId>, NodeId)> {
    let stripped = if rev_start.is_concat(b) && rev_start.left(b) == NodeId::TS {
        rev_start.right(b)
    } else {
        rev_start
    };
    let rc = b.prune_begin_eps(stripped);
    if !rc.is_concat(b) {
        return None;
    }
    let lead = rc.left(b);
    let tail = rc.right(b);
    if !lead.is_compl(b) {
        return None;
    }
    let inner = lead.left(b);
    if !inner.is_concat(b) || inner.left(b) != NodeId::TS {
        return None;
    }
    let pred = inner.right(b);
    let boundary = pred.is_pred(b).then(|| {
        let cc = pred.pred_tset(b);
        b.solver().not_id(cc)
    });
    if boundary == Some(TSetId::EMPTY) {
        return None;
    }
    Some((rc, boundary, tail))
}

fn calc_rev_boundary_prefix(
    b: &mut RegexBuilder,
    rev_start: NodeId,
) -> Result<Option<Vec<TSetId>>, crate::Error> {
    let Some((_, Some(boundary), tail)) = rev_boundary_shape(b, rev_start) else {
        return Ok(None);
    };
    let tail_sets = calc_potential_start(b, tail, 16, 64, false)?;
    if tail_sets.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(tail_sets.len() + 1);
    out.push(boundary);
    out.extend(tail_sets);
    Ok(Some(out))
}

pub(crate) fn calc_combined_prefix(
    b: &mut RegexBuilder,
    init: NodeId,
    fingerprint_depth: usize,
    max_prefix_len: usize,
    max_frontier_size: usize,
) -> Result<Vec<TSetId>, crate::Error> {
    let potential = calc_potential_start(b, init, max_prefix_len, max_frontier_size, true)?;
    let head = if let Some(c) = synthesize_inter_constraint(b, init) {
        let constrained = b.mk_inter(init, c);
        let mut h =
            calc_potential_start(b, constrained, fingerprint_depth, max_frontier_size, false)?;
        h.truncate(fingerprint_depth);
        h
    } else {
        Vec::new()
    };
    if head.is_empty() {
        return Ok(potential);
    }
    let mut out = potential;
    if out.len() < head.len() {
        return Ok(head);
    }
    for (i, &h) in head.iter().enumerate() {
        out[i] = b.solver().and_id(out[i], h);
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct PrefixSet {
    pub sets: Vec<TSetId>,
    /// per-byte cost (lower = faster). `u64::MAX` for empty
    pub cost: u64,
}

/// Prefix sets for both directions.
#[cfg(feature = "diag")]
pub struct PrefixSets {
    /// Potential-start fwd sets (full node, self-loop bytes included).
    pub fwd_potential: PrefixSet,
    /// Potential-start fwd sets after stripping a leading `_*`.
    pub fwd_potential_stripped: PrefixSet,
    /// Tight anchored rev prefix (right-to-left).
    pub rev_anchored: PrefixSet,
    /// Fingerprint head intersected with potential-start tail; narrower than bare potential-start.
    pub rev_potential: PrefixSet,
    /// `rev_start` with the leading `_*`/begin pruned: the mandatory reverse
    /// body. This is the canonical node to search for an interior literal.
    pub rev_stripped: NodeId,
}

#[cfg(feature = "diag")]
impl PrefixSets {
    /// Compute all prefix sets for `node` (fwd) and `rev_start` (reversed, not yet stripped).
    pub fn compute(
        b: &mut RegexBuilder,
        node: NodeId,
        rev_start: NodeId,
    ) -> Result<Self, crate::Error> {
        let fwd = compute_fwd(b, node)?;
        let rev = compute_rev(b, rev_start)?;
        Ok(Self {
            fwd_potential: fwd.potential,
            fwd_potential_stripped: fwd.potential_stripped,
            rev_anchored: rev.anchored,
            rev_potential: rev.potential,
            rev_stripped: rev_stripped(b, rev_start),
        })
    }

    /// Lower is rarer and more profitable for SIMD skip. `u64::MAX` for an empty sequence.
    #[allow(dead_code)]
    pub fn rarity(b: &mut RegexBuilder, sets: &[TSetId]) -> u64 {
        rarest_freq(b, sets)
    }
}

struct FwdSets {
    potential: PrefixSet,
    potential_stripped: PrefixSet,
}

struct RevSets {
    anchored: PrefixSet,
    potential: PrefixSet,
}

pub(crate) fn rev_stripped(b: &mut RegexBuilder, rev_start: NodeId) -> NodeId {
    let n = b.prune_begin(rev_start);
    if n == NodeId::BOT {
        if let Some(p) = b.rev_prefix_no_begin(rev_start) {
            let pn = b.prune_begin(p);
            return b.strip_prefix_safe(pn);
        }
    }
    b.strip_prefix_safe(n)
}

fn compute_fwd(b: &mut RegexBuilder, node: NodeId) -> Result<FwdSets, crate::Error> {
    let fwd_body = strip_leading_lookbehind(b, node);
    let stripped_node = b.strip_prefix_safe(node);
    let fwd_body_stripped = strip_leading_lookbehind(b, stripped_node);
    let mut fwd_potential_sets = calc_potential_start(b, fwd_body, 16, 64, false)?;
    if fwd_potential_sets.len() == 16
        && fwd_potential_sets
            .iter()
            .all(|&s| b.solver_ref().single_byte(s).is_some())
    {
        fwd_potential_sets = calc_potential_start(b, fwd_body, 64, 64, false)?;
    }
    let fwd_potential_stripped_sets = calc_potential_start(b, fwd_body_stripped, 16, 64, false)?;
    let body_shape = classify_body_shape(b, fwd_body, &fwd_potential_sets);
    Ok(FwdSets {
        potential: mk_set(b, fwd_potential_sets, Direction::Fwd, body_shape),
        potential_stripped: mk_set(b, fwd_potential_stripped_sets, Direction::Fwd, body_shape),
    })
}

fn compute_rev(b: &mut RegexBuilder, rev_start: NodeId) -> Result<RevSets, crate::Error> {
    let rev_anchored_sets = calc_prefix_sets(b, rev_start)?;
    let rev_combined_init = rev_stripped(b, rev_start);
    let rev_potential_sets = if let Some(s) = calc_rev_boundary_prefix(b, rev_start)? {
        s
    } else {
        calc_combined_prefix(b, rev_combined_init, 3, 16, 64)?
    };
    Ok(RevSets {
        anchored: mk_set(b, rev_anchored_sets, Direction::Rev, NodeShape::Bounded),
        potential: mk_set(b, rev_potential_sets, Direction::Rev, NodeShape::Bounded),
    })
}

fn mk_set(
    b: &mut RegexBuilder,
    sets: Vec<TSetId>,
    dir: Direction,
    body_shape: NodeShape,
) -> PrefixSet {
    PrefixSet {
        cost: cost_for(b, &sets, dir, body_shape),
        sets,
    }
}

fn rev_summary(b: &mut RegexBuilder, rev_start: NodeId, rev: Option<&RevSets>) -> (bool, u64) {
    use resharp_algebra::nulls::NullsId;
    let Some(rev) = rev else {
        return (false, u64::MAX);
    };
    let usable = b.get_nulls_id(rev_start) == NullsId::EMPTY
        && (!rev.anchored.sets.is_empty() || !rev.potential.sets.is_empty());
    (usable, rev.anchored.cost.min(rev.potential.cost))
}

#[derive(Copy, Clone, Debug)]
pub enum Direction {
    Fwd,
    Rev,
}

/// Cost wrapper that handles the non-SIMD target stub.
fn cost_for(b: &mut RegexBuilder, sets: &[TSetId], dir: Direction, body_shape: NodeShape) -> u64 {
    scan_cost(b, sets, dir, body_shape)
}

/// Estimated per-byte scan cost: `scan_per_byte + fire_rate * verify_per_fire`.
fn scan_cost(b: &mut RegexBuilder, sets: &[TSetId], dir: Direction, body_shape: NodeShape) -> u64 {
    if sets.is_empty() {
        return u64::MAX;
    }
    let (counts, freqs): (Vec<usize>, Vec<u64>) = sets
        .iter()
        .map(|&s| {
            let bytes = b.solver().collect_bytes(s);
            let freq: u64 = bytes
                .iter()
                .map(|&byte| crate::simd::BYTE_FREQ[byte as usize] as u64)
                .sum();
            (bytes.len(), freq)
        })
        .unzip();
    let total = TOTAL_BYTE_FREQ as f64;
    let rarest = freqs
        .iter()
        .zip(counts.iter())
        .enumerate()
        .filter(|&(_, (&f, _))| f > 0)
        .min_by_key(|&(_, (&f, _))| f);
    let single_position =
        matches!(dir, Direction::Fwd) && rarest.is_some_and(|(_, (_, &c))| c > 16);
    let fire = if single_position {
        rarest.map(|(_, (&f, _))| f as f64).unwrap_or(total) / total
    } else {
        let mut nz: Vec<u64> = freqs.iter().copied().filter(|&f| f > 0).collect();
        if nz.is_empty() {
            return u64::MAX;
        }
        nz.sort_unstable();
        let num_simd = nz.len().min(3);
        let prod: f64 = nz[..num_simd].iter().map(|&f| f as f64).product();
        prod / total.powi(num_simd as i32)
    };

    let (scan_per_byte, verify_per_fire) = match dir {
        Direction::Rev => (SCAN_PER_BYTE, 20.0),
        Direction::Fwd => (
            SCAN_PER_BYTE,
            match body_shape {
                NodeShape::TrailingStar => 1.0,
                NodeShape::Bounded => 50.0,
                NodeShape::Unbounded => 5000.0,
            },
        ),
    };
    let cost = scan_per_byte + fire * verify_per_fire;
    (cost * 1e9) as u64
}

/// Shape of the node after prefix, controlling fwd-direction verify cost.
#[derive(Copy, Clone, Debug)]
pub enum NodeShape {
    TrailingStar,
    Bounded,
    Unbounded,
}

pub(crate) const SKIP_FREQ_THRESHOLD: u32 = 75_000;

const SCAN_PER_BYTE: f64 = 0.05;

/// Threshold above which a byte set is treated as wildcard-like.
const WIDE_SET_BYTES: u32 = 200;

fn is_pure_trailing_run(b: &mut RegexBuilder, node: NodeId) -> bool {
    let mut cur = node;
    loop {
        if cur.is_star(b) {
            return true;
        }
        if cur.is_lookahead(b) {
            cur = cur.right(b);
            continue;
        }
        if cur.is_inter(b) {
            let (l, r) = (cur.left(b), cur.right(b));
            cur = if l.is_compl(b) { r } else { l };
            continue;
        }
        if !cur.is_concat(b) {
            return false;
        }
        let left = cur.left(b);
        if b.get_min_max_length(left).1 == u32::MAX {
            return false;
        }
        cur = cur.right(b);
    }
}

/// Classify body shape past the fwd prefix to set verify cost.
fn classify_body_shape(
    b: &mut RegexBuilder,
    fwd_body: NodeId,
    fwd_potential: &[TSetId],
) -> NodeShape {
    let rarest_wide = !fwd_potential.is_empty()
        && fwd_potential
            .iter()
            .map(|&s| b.solver().byte_count(s))
            .min()
            .is_some_and(|c| c > 16);
    if is_pure_trailing_run(b, fwd_body) {
        return NodeShape::TrailingStar;
    }
    if rarest_wide && b.get_min_max_length(fwd_body).1 == u32::MAX {
        return NodeShape::Unbounded;
    }
    match fwd_potential.last() {
        Some(&last) if b.solver().byte_count(last) > WIDE_SET_BYTES => NodeShape::Unbounded,
        _ => NodeShape::Bounded,
    }
}
#[cfg(feature = "convergence_prefix")]
const CONV_WIDE_LOOP_BYTES: u32 = 128;
#[cfg(feature = "convergence_prefix")]
const CONV_BOUNDED_MAX: u32 = 12;

#[cfg(feature = "convergence_prefix")]
fn conv_b_interior_unbounded(b: &mut RegexBuilder, b_node: NodeId) -> bool {
    use resharp_algebra::nulls::Nullability;
    let mut seen_wide_unbounded = false;
    let mut curr = b_node;
    loop {
        let is_concat = curr.is_concat(b);
        let head = if is_concat { curr.left(b) } else { curr };
        let (hmin, hmax) = b.get_min_max_length(head);
        if seen_wide_unbounded && hmin > 0 {
            return true;
        }
        if hmax == u32::MAX {
            let lead = match b.der(head, Nullability::CENTER) {
                Ok(d) => {
                    let mut stack = vec![(d, TSetId::FULL)];
                    let mut acc = TSetId::EMPTY;
                    b.iter_sat(&mut stack, &mut |bb, _n, set| {
                        acc = bb.solver().or_id(acc, set);
                    });
                    acc
                }
                Err(_) => b.solver().not_id(TSetId::EMPTY),
            };
            if b.solver().byte_count(lead) >= CONV_WIDE_LOOP_BYTES {
                seen_wide_unbounded = true;
            }
        }
        if is_concat {
            curr = curr.right(b);
        } else {
            break;
        }
    }
    false
}
const TEDDY_MAX_FREQ_SUM: u64 = 25_000;
// sum of BYTE_FREQ[0..256] in the corpus
pub(crate) const TOTAL_BYTE_FREQ: u64 = 458317;
/// a position must be at least this rare to count as a selective Teddy lane;
/// a bare multi-class fingerprint with no rare anchor is rejected
const TEDDY_WEAK_POSITION_FREQ: u64 = 8_000;
// when to use memchr instead of a full prefix
const TEDDY_MEMCHR_MAX_FREQ: u64 = 2_500;
const TEDDY_MEMCHR_MAX_FREQ_F: u64 = 1_500;
#[cfg(feature = "convergence_prefix")]
const CONV_MEMCHR_MAX: u64 = 5_000;
pub(crate) const RARE_BYTE_FREQ_LIMIT: u16 = 25_000;

/// Forward literal prefix for patterns with no `_*` stripping.
/// Returns `Some` only when the pattern has a tight literal prefix and the
/// rarest byte in it is not too common.
pub fn build_strict_literal_prefix(
    b: &mut RegexBuilder,
    node: NodeId,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    {
        let sets = calc_prefix_sets_inner(b, node, false)?;
        if sets.is_empty() {
            return Ok(None);
        }
        let byte_sets: Vec<Vec<u8>> = sets.iter().map(|&s| b.solver().collect_bytes(s)).collect();
        if !byte_sets.iter().all(|bs| bs.len() == 1) {
            return Ok(None);
        }
        let needle: Vec<u8> = byte_sets.iter().map(|bs| bs[0]).collect();
        let lit = crate::simd::FwdLiteralSearch::new(&needle);
        if crate::simd::BYTE_FREQ[lit.rare_byte() as usize] >= RARE_BYTE_FREQ_LIMIT {
            return Ok(None);
        }
        Ok(Some(crate::accel::FwdPrefixSearch::Literal(lit)))
    }
}

pub fn build_fwd_prefix(
    b: &mut RegexBuilder,
    node: NodeId,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    if !crate::simd::has_simd() {
        return Ok(None);
    }
    build_fwd_prefix_simd(b, node)
}

fn try_build_fwd_search(
    b: &mut RegexBuilder,
    sets: &[TSetId],
    allow_common: bool,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    let byte_sets_raw: Vec<Vec<u8>> = sets
        .iter()
        .map(|&set| b.solver().collect_bytes(set))
        .collect();
    try_build_fwd_search_raw(&byte_sets_raw, allow_common)
}

fn try_build_fwd_search_raw(
    byte_sets_raw: &[Vec<u8>],
    allow_common: bool,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    let lit_len = byte_sets_raw.iter().take_while(|bs| bs.len() == 1).count();
    if lit_len >= 2 || (lit_len == 1 && byte_sets_raw.len() == 1) {
        let needle: Vec<u8> = byte_sets_raw[..lit_len].iter().map(|bs| bs[0]).collect();
        let lit = crate::simd::FwdLiteralSearch::new(&needle);
        let limit = if lit_len == 2 {
            TEDDY_WEAK_POSITION_FREQ as u16
        } else {
            RARE_BYTE_FREQ_LIMIT
        };
        if lit_len == byte_sets_raw.len()
            || crate::simd::BYTE_FREQ[lit.rare_byte() as usize] < limit
        {
            return Ok(Some(crate::accel::FwdPrefixSearch::Literal(lit)));
        }
    }

    let mut freqs: Vec<(usize, u64)> = byte_sets_raw
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let freq: u64 = bytes
                .iter()
                .map(|&b| crate::simd::BYTE_FREQ[b as usize] as u64)
                .sum();
            (i, freq)
        })
        .filter(|&(_, f)| f > 0)
        .collect();
    if freqs.is_empty() {
        return Ok(None);
    }
    freqs.sort_by_key(|&(_, f)| f);

    let rarest_idx = freqs[0].0;
    let rarest_freq_sum = freqs[0].1;
    let rarest_len = byte_sets_raw[rarest_idx].len();

    let narrow_positions = byte_sets_raw
        .iter()
        .map(|bs| {
            bs.iter()
                .map(|&b| crate::simd::BYTE_FREQ[b as usize] as u64)
                .sum::<u64>()
        })
        .filter(|&f| f <= TEDDY_WEAK_POSITION_FREQ)
        .count();
    let non_full_positions = byte_sets_raw.iter().filter(|bs| bs.len() < 256).count();
    if byte_sets_raw.len() > 1 && non_full_positions <= 1 {
        if cfg!(feature = "debug") {
            eprintln!(
                "  [fwd-prefix] reject: only {} discriminating position(s) in {}-byte prefix",
                non_full_positions,
                byte_sets_raw.len()
            );
        }
        return Ok(None);
    }
    let degenerate = byte_sets_raw.len() == 1;
    if degenerate && rarest_freq_sum > TEDDY_MEMCHR_MAX_FREQ_F {
        let _ = narrow_positions;
        if cfg!(feature = "debug") {
            eprintln!(
                "  [fwd-prefix] teddy-degenerate, trying range: rarest_freq={} > {} (narrow_positions={})",
                rarest_freq_sum, TEDDY_MEMCHR_MAX_FREQ_F, narrow_positions
            );
        }
        return try_build_fwd_range_prefix(byte_sets_raw, rarest_idx, allow_common).map(|r| r.0);
    }

    if byte_sets_raw.len() > 16 {
        return try_build_fwd_range_prefix(byte_sets_raw, rarest_idx, allow_common).map(|r| r.0);
    }

    if rarest_len > 16 {
        return try_build_fwd_range_prefix(byte_sets_raw, rarest_idx, false).map(|r| r.0);
    }

    // Reject Teddy when the rarest position is too common (high false-positive
    // rate). Try a range-based prefix first; if that also fails, skip entirely.
    if rarest_freq_sum > TEDDY_MAX_FREQ_SUM {
        return try_build_fwd_range_prefix(byte_sets_raw, rarest_idx, false).map(|r| r.0);
    }

    let freq_order: Vec<usize> = freqs.iter().map(|&(i, _)| i).collect();

    if cfg!(feature = "debug") {
        let _ = &freqs;
        eprintln!(
            "  [fwd-prefix] anchor=pos{} ({} bytes)",
            freq_order[0],
            byte_sets_raw[freq_order[0]].len()
        );
    }

    let all_sets: Vec<crate::accel::TSet> = byte_sets_raw
        .iter()
        .map(|bytes| crate::accel::TSet::from_bytes(bytes))
        .collect();

    Ok(Some(crate::accel::FwdPrefixSearch::Prefix(
        crate::simd::FwdPrefixSearch::new(
            byte_sets_raw.len(),
            &freq_order,
            byte_sets_raw,
            all_sets,
        ),
    )))
}

#[cfg(feature = "diag")]
fn rarest_freq(b: &mut RegexBuilder, sets: &[TSetId]) -> u64 {
    sets.iter()
        .map(|&s| {
            b.solver()
                .collect_bytes(s)
                .iter()
                .map(|&byte| crate::simd::BYTE_FREQ[byte as usize] as u64)
                .sum::<u64>()
        })
        .min()
        .unwrap_or(u64::MAX)
}

fn build_fwd_prefix_from_sets(
    b: &mut RegexBuilder,
    full_sets: &[TSetId],
    allow_common: bool,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    if !full_sets.is_empty() {
        return try_build_fwd_search(b, full_sets, allow_common);
    }
    Ok(None)
}

fn every_first_byte_is_full_match(b: &mut RegexBuilder, node: NodeId) -> bool {
    let der = match b.der(node, Nullability::CENTER) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let mut targets: Vec<(NodeId, TSetId)> = Vec::new();
    b.collect_der_targets(der, TSetId::FULL, &mut targets);
    let mut any = false;
    for (t, _) in targets {
        if t == NodeId::BOT {
            continue;
        }
        any = true;
        if !b.nullability(t).has(Nullability::CENTER) {
            return false;
        }
    }
    any
}

fn build_fwd_prefix_simd(
    b: &mut RegexBuilder,
    node: NodeId,
) -> Result<Option<crate::accel::FwdPrefixSearch>, crate::Error> {
    let full_sets = calc_potential_start(b, node, 16, 64, false)?;
    let allow_common = every_first_byte_is_full_match(b, node);
    build_fwd_prefix_from_sets(b, &full_sets, allow_common)
}

const MAX_RANGE_SETS: usize = 3;

fn try_build_fwd_range_prefix(
    byte_sets_raw: &[Vec<u8>],
    anchor_pos: usize,
    allow_common: bool,
) -> Result<(Option<crate::accel::FwdPrefixSearch>, bool), crate::Error> {
    let anchor_bytes = &byte_sets_raw[anchor_pos];
    let freq_sum: u32 = anchor_bytes
        .iter()
        .map(|&b| crate::simd::BYTE_FREQ[b as usize] as u32)
        .sum();
    // Space (0x20) is saturated at u16::MAX (65535); we want to reject it as
    // a sole anchor since it's the most common byte in typical text.
    const RANGE_FREQ_THRESHOLD: u32 = 65_535;
    if !allow_common && freq_sum >= RANGE_FREQ_THRESHOLD {
        if cfg!(feature = "debug") {
            eprintln!(
                "  [fwd-prefix-range] reject: {} bytes, freq_sum={} >= {}",
                anchor_bytes.len(),
                freq_sum,
                RANGE_FREQ_THRESHOLD
            );
        }
        return Ok((None, false));
    }
    let exact_ranges = crate::accel::byte_ranges(anchor_bytes);
    if exact_ranges.is_empty() {
        return Ok((None, false));
    }
    let ranges: Vec<(u8, u8)> = if exact_ranges.len() <= MAX_RANGE_SETS {
        exact_ranges
    } else {
        let ascii_only: Vec<u8> = anchor_bytes.iter().copied().filter(|&b| b < 0x80).collect();
        let has_high = anchor_bytes.iter().any(|&b| b >= 0x80);
        if !has_high {
            return Ok((None, false));
        }
        let mut coarse = crate::accel::byte_ranges(&ascii_only);
        coarse.push((0x80, 0xFF));
        if coarse.len() > MAX_RANGE_SETS {
            return Ok((None, false));
        }
        if cfg!(feature = "debug") {
            eprintln!(
                "  [fwd-prefix-range] coarsened {} ranges -> {} (high-byte fold)",
                exact_ranges.len(),
                coarse.len()
            );
        }
        coarse
    };
    let all_sets: Vec<crate::accel::TSet> = byte_sets_raw
        .iter()
        .map(|bytes| crate::accel::TSet::from_bytes(bytes))
        .collect();
    if cfg!(feature = "debug") {
        eprintln!(
            "  [fwd-prefix-range] anchor=pos{} ranges={:?} len={}",
            anchor_pos,
            ranges,
            byte_sets_raw.len()
        );
    }
    Ok((
        Some(crate::accel::FwdPrefixSearch::Range(
            crate::simd::FwdRangeSearch::new(byte_sets_raw.len(), anchor_pos, ranges, all_sets),
        )),
        false,
    ))
}

/// Build a `RevTeddySearch` from byte sets, or return `None` if the sets are
/// too wide to be useful.  `len >= 2` required (single-byte case is handled by
/// the DFA skip system).
pub(crate) fn build_rev_prefix_search(
    b: &mut RegexBuilder,
    sets: &[TSetId],
    memchr_max: u64,
) -> Option<crate::accel::RevTeddySearch> {
    if sets.is_empty() {
        return None;
    }
    let byte_sets_raw: Vec<Vec<u8>> = sets
        .iter()
        .map(|&set| b.solver().collect_bytes(set))
        .collect();
    let num_simd = sets.len().min(3);
    // per-position freq for every position in the full rev prefix
    let pos_freq: Vec<u64> = byte_sets_raw
        .iter()
        .map(|bs| {
            bs.iter()
                .map(|&b| crate::simd::BYTE_FREQ[b as usize] as u64)
                .sum::<u64>()
        })
        .collect();
    let mut tail_offset = 0usize;
    let mut best_prod = u128::MAX;
    for off in 0..=byte_sets_raw.len() - num_simd {
        let prod: u128 = pos_freq[off..off + num_simd]
            .iter()
            .map(|&f| f as u128)
            .product();
        if prod < best_prod {
            best_prod = prod;
            tail_offset = off;
        }
    }
    let freq_sums: Vec<u64> = pos_freq[tail_offset..tail_offset + num_simd].to_vec();
    let rarest_freq_sum = *freq_sums.iter().min().unwrap_or(&u64::MAX);
    if rarest_freq_sum > TEDDY_MAX_FREQ_SUM {
        return None;
    }
    let narrow = freq_sums
        .iter()
        .filter(|&&f| f <= TEDDY_WEAK_POSITION_FREQ)
        .count();
    let combined_freq: u128 = freq_sums.iter().map(|&f| f as u128).product();
    let effective_freq = combined_freq / (TOTAL_BYTE_FREQ as u128).pow(num_simd as u32 - 1);
    let literal_bytes = byte_sets_raw[tail_offset..tail_offset + num_simd]
        .iter()
        .filter(|bs| bs.len() == 1)
        .count();
    let rare_literal = literal_bytes >= 2 && effective_freq <= memchr_max as u128;
    if narrow < 2 && rarest_freq_sum > memchr_max && !rare_literal {
        return None;
    }
    let threshold: u128 = 12 * (TOTAL_BYTE_FREQ as u128).pow(num_simd as u32) / 256;
    if combined_freq > threshold {
        return None;
    }
    let window = &byte_sets_raw[tail_offset..tail_offset + num_simd];
    let all_sets: Vec<crate::accel::TSet> = window
        .iter()
        .map(|bytes| crate::accel::TSet::from_bytes(bytes))
        .collect();
    Some(crate::accel::RevTeddySearch::new(
        num_simd,
        window,
        all_sets,
        tail_offset,
    ))
}

/// Runtime prefix acceleration
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
#[cfg_attr(feature = "serialize", allow(missing_docs))]
pub enum PrefixKind {
    AnchoredRev,
    AnchoredFwd(crate::accel::FwdPrefixSearch),
    AnchoredFwdLb(crate::accel::FwdPrefixSearch),
    PotentialStart,
    #[cfg(feature = "convergence_prefix")]
    Convergence,
}

#[cfg_attr(feature = "serialize", allow(missing_docs))]
impl PrefixKind {
    pub(crate) fn is_fwd(&self) -> bool {
        matches!(
            self,
            PrefixKind::AnchoredFwd(_) | PrefixKind::AnchoredFwdLb(_)
        )
    }

    #[cfg(feature = "diag")]
    pub(crate) fn is_rev(&self) -> bool {
        #[cfg(feature = "convergence_prefix")]
        return matches!(
            self,
            PrefixKind::AnchoredRev | PrefixKind::PotentialStart | PrefixKind::Convergence
        );
        #[cfg(not(feature = "convergence_prefix"))]
        matches!(self, PrefixKind::AnchoredRev | PrefixKind::PotentialStart)
    }
}

pub(crate) fn try_rev_prefix(
    b: &mut RegexBuilder,
    rev_node: NodeId,
) -> Result<Option<(PrefixKind, crate::accel::RevTeddySearch)>, Error> {
    use resharp_algebra::nulls::NullsId;
    if b.get_nulls_id(rev_node) != NullsId::EMPTY {
        return Ok(None);
    }
    let anchored = calc_prefix_sets(b, rev_node)?;
    if !anchored.is_empty() {
        if let Some(s) = build_rev_prefix_search(b, &anchored, TEDDY_MEMCHR_MAX_FREQ) {
            return Ok(Some((PrefixKind::AnchoredRev, s)));
        }
    }
    let potential = calc_potential_start_prune(b, rev_node, 16, 64, true)?;
    if !potential.is_empty() {
        if let Some(s) = build_rev_prefix_search(b, &potential, TEDDY_MEMCHR_MAX_FREQ) {
            return Ok(Some((PrefixKind::PotentialStart, s)));
        }
    }
    Ok(None)
}

pub(crate) fn select_prefix(
    b: &mut RegexBuilder,
    node: NodeId,
    rev_start: NodeId,
    has_look: bool,
    min_len: u32,
    max_cap: usize,
    no_fwd_prefix: bool,
    hardened: bool,
    force_convergence: bool,
) -> Result<
    (
        Option<PrefixKind>,
        Option<(crate::accel::RevTeddySearch, Option<NodeId>, Option<NodeId>)>,
        Option<crate::accel::FwdPrefixSearch>,
    ),
    Error,
> {
    if !crate::simd::has_simd() {
        return Ok((None, None, None));
    }
    let _ = force_convergence;
    let (kind, skip, is_match_fwd, selected_cost, rev_stripped) = select_prefix_simd(
        b,
        node,
        rev_start,
        has_look,
        min_len,
        no_fwd_prefix,
        hardened,
    )?;
    #[cfg(not(feature = "convergence_prefix"))]
    let _ = (selected_cost, rev_stripped);
    #[cfg(feature = "convergence_prefix")]
    if force_convergence || matches!(kind, None | Some(PrefixKind::PotentialStart)) {
        if let Some((conv_kind, conv_skip, conv_node, b_node, conv_cost)) =
            try_convergence_prefix(b, node, rev_stripped, force_convergence)?
        {
            if force_convergence || kind.is_none() || conv_cost < selected_cost {
                return Ok((
                    Some(conv_kind),
                    Some((conv_skip, Some(conv_node), Some(b_node))),
                    None,
                ));
            }
        }
    }
    let _ = max_cap;
    Ok((kind, skip.map(|s| (s, None, None)), is_match_fwd))
}

#[cfg(feature = "convergence_prefix")]
const RESUME_STOPPER_MIN: u64 = 30_000;

#[cfg(feature = "convergence_prefix")]
fn loop_stopper_set(b: &mut RegexBuilder, body: NodeId) -> Result<TSetId, Error> {
    let der = b
        .der(body, resharp_algebra::nulls::Nullability::CENTER)
        .map_err(crate::Error::Algebra)?;
    let mut targets: Vec<(NodeId, TSetId)> = Vec::new();
    b.collect_der_targets(der, TSetId::FULL, &mut targets);
    let leading = targets
        .iter()
        .filter(|(t, _)| *t != NodeId::BOT)
        .fold(TSetId::EMPTY, |acc, &(_, cs)| b.solver().or_id(acc, cs));
    Ok(b.solver().not_id(leading))
}

#[cfg(feature = "convergence_prefix")]
fn set_byte_freq(b: &mut RegexBuilder, set: TSetId) -> u64 {
    b.solver()
        .collect_bytes(set)
        .iter()
        .map(|&c| crate::simd::BYTE_FREQ[c as usize] as u64)
        .sum()
}

#[cfg(feature = "convergence_prefix")]
fn resume_loops_die_fast(
    b: &mut RegexBuilder,
    conv_node: NodeId,
    run: &[TSetId],
) -> Result<bool, Error> {
    let run_union = run
        .iter()
        .fold(TSetId::EMPTY, |acc, &s| b.solver().or_id(acc, s));
    let mut spine: Vec<NodeId> = Vec::new();
    let mut curr = conv_node;
    loop {
        let is_concat = curr.is_concat(b);
        spine.push(if is_concat { curr.left(b) } else { curr });
        if is_concat {
            curr = curr.right(b);
        } else {
            break;
        }
    }
    let last_mandatory = spine.iter().rposition(|&h| b.get_min_max_length(h).0 > 0);
    for (idx, &head) in spine.iter().enumerate() {
        if !head.is_star(b) {
            continue;
        }
        if !last_mandatory.is_some_and(|m| idx <= m) {
            continue;
        }
        let stopper = loop_stopper_set(b, head.left(b))?;
        if b.solver().is_sat_id(stopper, run_union) {
            continue;
        }
        if set_byte_freq(b, stopper) < RESUME_STOPPER_MIN {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(feature = "convergence_prefix")]
fn conv_head_byte(b: &RegexBuilder, h: NodeId) -> Option<u8> {
    if !h.is_pred(b) {
        return None;
    }
    let bytes = b.solver_ref().collect_bytes(h.pred_tset(b));
    (bytes.len() == 1).then(|| bytes[0])
}

/// Counts occurrences of `lit` in `node`'s language, recursing into
/// unions and star/plus bodies; a star body containing `lit` counts as 2
/// since it's never exactly one occurrence.
#[cfg(feature = "convergence_prefix")]
fn count_literal_occurrences(b: &RegexBuilder, node: NodeId, lit: &[u8]) -> usize {
    if node.is_union(b) {
        return count_literal_occurrences(b, node.left(b), lit)
            + count_literal_occurrences(b, node.right(b), lit);
    }
    if node.is_star(b) {
        return if count_literal_occurrences(b, node.left(b), lit) > 0 {
            2
        } else {
            0
        };
    }
    let mut spine: Vec<(NodeId, NodeId)> = Vec::new();
    let mut curr = node;
    loop {
        let is_concat = curr.is_concat(b);
        let head = if is_concat { curr.left(b) } else { curr };
        spine.push((curr, head));
        if is_concat {
            curr = curr.right(b);
        } else {
            break;
        }
    }
    let n = spine.len();
    let mut count = 0;
    if !lit.is_empty() && lit.len() <= n {
        for start in 0..=(n - lit.len()) {
            if (0..lit.len()).all(|k| conv_head_byte(b, spine[start + k].1) == Some(lit[k])) {
                count += 1;
            }
        }
    }
    for &(_, head) in &spine {
        if head.is_union(b) || head.is_star(b) {
            count += count_literal_occurrences(b, head, lit);
        }
    }
    count
}

#[cfg(feature = "convergence_prefix")]
fn convergence_right_node(b: &RegexBuilder, fwd_node: NodeId, run: &[TSetId]) -> Option<NodeId> {
    let lit: Vec<u8> = run
        .iter()
        .rev()
        .map(|&s| {
            let bytes = b.solver_ref().collect_bytes(s);
            (bytes.len() == 1).then(|| bytes[0])
        })
        .collect::<Option<Vec<u8>>>()?;
    let mut spine: Vec<(NodeId, NodeId)> = Vec::new();
    let mut curr = fwd_node;
    loop {
        let is_concat = curr.is_concat(b);
        let head = if is_concat { curr.left(b) } else { curr };
        spine.push((curr, head));
        if is_concat {
            curr = curr.right(b);
        } else {
            break;
        }
    }
    let n = spine.len();
    if lit.is_empty() || lit.len() > n {
        return None;
    }
    let mut found: Option<usize> = None;
    for start in 0..=(n - lit.len()) {
        if (0..lit.len()).all(|k| conv_head_byte(b, spine[start + k].1) == Some(lit[k])) {
            if found.is_some() {
                return None;
            }
            found = Some(start);
        }
    }
    let start = found?;
    if count_literal_occurrences(b, fwd_node, &lit) != 1 {
        return None;
    }
    let end = start + lit.len();
    Some(if end >= n { NodeId::EPS } else { spine[end].0 })
}

#[cfg(feature = "convergence_prefix")]
fn conv_leading_set(b: &mut RegexBuilder, node: NodeId) -> Result<TSetId, Error> {
    let d = b.der(node, Nullability::CENTER)?;
    let mut stack = vec![(d, TSetId::FULL)];
    let mut lead = TSetId::EMPTY;
    b.iter_sat(&mut stack, &mut |bb, n, set| {
        if n != NodeId::BOT {
            lead = bb.solver().or_id(lead, set);
        }
    });
    Ok(lead)
}

#[cfg(feature = "convergence_prefix")]
fn conv_der_through_set(b: &mut RegexBuilder, node: NodeId, s: TSetId) -> Result<NodeId, Error> {
    let der = b.der(node, Nullability::CENTER)?;
    let mut targets: Vec<(NodeId, TSetId)> = Vec::new();
    b.collect_der_targets(der, TSetId::FULL, &mut targets);
    for (t, set) in targets {
        if t != NodeId::BOT && b.solver().and_id(set, s) != TSetId::EMPTY {
            return Ok(t);
        }
    }
    Ok(NodeId::BOT)
}

#[cfg(feature = "convergence_prefix")]
fn conv_left_after_run(
    b: &mut RegexBuilder,
    conv_node: NodeId,
    run: &[TSetId],
) -> Result<NodeId, Error> {
    let mut left = conv_node;
    for &s in run.iter().rev() {
        left = conv_der_through_set(b, left, s)?;
        if left == NodeId::BOT {
            break;
        }
    }
    Ok(left)
}

#[cfg(feature = "convergence_prefix")]
fn conv_left_is_bounded(
    b: &mut RegexBuilder,
    conv_node: NodeId,
    run: &[TSetId],
) -> Result<bool, Error> {
    let left = conv_left_after_run(b, conv_node, run)?;
    if left == NodeId::BOT {
        return Ok(true);
    }
    let (_, left_max) = b.get_min_max_length(left);
    Ok(left_max != u32::MAX)
}

#[cfg(feature = "convergence_prefix")]
fn conv_run_boundary_ambiguous(
    b: &mut RegexBuilder,
    conv_node: NodeId,
    run: &[TSetId],
    b_node: NodeId,
) -> Result<bool, Error> {
    if run.is_empty() {
        return Ok(false);
    }
    let mut run_core = TSetId::FULL;
    for &s in run {
        run_core = b.solver().and_id(run_core, s);
    }
    if run_core == TSetId::EMPTY {
        return Ok(false);
    }
    let b_lead = conv_leading_set(b, b_node)?;
    if b.solver().and_id(run_core, b_lead) == TSetId::EMPTY {
        return Ok(false);
    }
    let left = conv_left_after_run(b, conv_node, run)?;
    if left == NodeId::BOT {
        return Ok(true);
    }
    let left_lead = conv_leading_set(b, left)?;
    if b.solver().and_id(run_core, left_lead) == TSetId::EMPTY {
        return Ok(true);
    }
    let (_, left_max) = b.get_min_max_length(left);
    Ok(left_max != u32::MAX)
}

#[cfg(feature = "convergence_prefix")]
const CONV_VERIFY_STEPS_MAX: usize = 8;

#[cfg(feature = "convergence_prefix")]
const CONV_VERIFY_FRONTIER_MAX: usize = 1024;

#[cfg(feature = "convergence_prefix")]
fn conv_context_resolved(b: &RegexBuilder, n: NodeId) -> bool {
    if n == NodeId::BOT {
        return true;
    }
    if !n.is_lookahead(b) {
        return b.get_min_max_length(n) == (0, 0) && b.max_lookahead_body_len(n) == 0;
    }
    let body = n.left(b);
    let trivial = body == NodeId::EPS
        || (body.is_concat(b) && body.left(b) == NodeId::TS && body.right(b) == NodeId::END);
    trivial && conv_context_resolved(b, n.right(b))
}

#[cfg(feature = "convergence_prefix")]
fn conv_verify_resolved(b: &RegexBuilder, n: NodeId) -> bool {
    n.nullability(b).has(Nullability::CENTER) || conv_context_resolved(b, n)
}

#[cfg(feature = "convergence_prefix")]
fn conv_verify_is_bounded(b: &mut RegexBuilder, node: NodeId) -> bool {
    let mut frontier = vec![node];
    for _ in 0..CONV_VERIFY_STEPS_MAX {
        let mut next: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        for n in frontier {
            if conv_verify_resolved(b, n) {
                continue;
            }
            let Ok(d) = b.der(n, Nullability::CENTER) else {
                return false;
            };
            let mut stack = vec![(d, TSetId::FULL)];
            b.iter_sat(&mut stack, &mut |_, leaf, _| {
                next.insert(leaf);
            });
        }
        if next.is_empty() {
            return true;
        }
        if next.len() > CONV_VERIFY_FRONTIER_MAX {
            return false;
        }
        frontier = next.into_iter().collect();
    }
    false
}

#[cfg(feature = "convergence_prefix")]
fn try_convergence_prefix(
    b: &mut RegexBuilder,
    fwd_node: NodeId,
    rev_stripped: NodeId,
    force: bool,
) -> Result<
    Option<(
        PrefixKind,
        crate::accel::RevTeddySearch,
        NodeId,
        NodeId,
        u64,
    )>,
    Error,
> {
    let (fwd_min, fwd_max) = b.get_min_max_length(fwd_node);
    if fwd_min == 0 {
        return Ok(None);
    }
    if !force
        && fwd_max <= CONV_BOUNDED_MAX
        && !b.contains_anchors(fwd_node)
        && !fwd_node.contains_lookaround(b)
    {
        return Ok(None);
    }
    let Some((conv_node, run, l_rep)) = crate::find_inner_literal(b, rev_stripped) else {
        return Ok(None);
    };
    let Some(b_node) = convergence_right_node(b, fwd_node, &run) else {
        return Ok(None);
    };
    let b_node = if b.get_min_max_length(b_node) == (0, 0) && !b_node.contains_lookaround(b) {
        NodeId::EPS
    } else {
        b_node
    };
    let (b_min, b_max) = b.get_min_max_length(b_node);
    if b_max == u32::MAX {
        let needs_check = b_min >= 2
            || b_node.contains_lookaround(b)
            || conv_left_is_bounded(b, conv_node, &run)?;
        if needs_check && conv_run_boundary_ambiguous(b, conv_node, &run, b_node)? {
            return Ok(None);
        }
    } else if b_node.contains_lookaround(b)
        && conv_run_boundary_ambiguous(b, conv_node, &run, b_node)?
    {
        return Ok(None);
    }
    if b_max != u32::MAX && b_min != b_max && (b_min >= 2 || b_node.contains_lookaround(b)) {
        return Ok(None);
    }
    if !force && !resume_loops_die_fast(b, conv_node, &run)? {
        return Ok(None);
    }
    let avoid_l = {
        let any_non_l = b.mk_pred_not(l_rep);
        b.mk_star(any_non_l)
    };
    let without_l = b.mk_inter(fwd_node, avoid_l);
    if b.is_empty_lang(without_l) != Some(true) {
        return Ok(None);
    }
    let Some(search) = build_rev_prefix_search(b, &run, CONV_MEMCHR_MAX) else {
        return Ok(None);
    };
    if !force && conv_b_interior_unbounded(b, b_node) {
        return Ok(None);
    }
    let b_potential = calc_potential_start(b, b_node, 16, 64, false)?;
    let b_shape = classify_body_shape(b, b_node, &b_potential);
    let context_only = b_max == 0 && b_node.contains_lookaround(b);
    if !force
        && b_node != NodeId::EPS
        && !context_only
        && !matches!(b_shape, NodeShape::TrailingStar)
    {
        return Ok(None);
    }
    if !conv_verify_is_bounded(b, b_node) {
        return Ok(None);
    }
    let conv_cost = scan_cost(b, &run, Direction::Fwd, b_shape);
    Ok(Some((
        PrefixKind::Convergence,
        search,
        conv_node,
        b_node,
        conv_cost,
    )))
}

fn strip_leading_lookbehind(b: &RegexBuilder, mut node: NodeId) -> NodeId {
    loop {
        if !node.is_concat(b) {
            break;
        }
        if !node.left(b).is_lookbehind(b) {
            break;
        }
        node = node.right(b);
    }
    node
}

fn node_lead_bytes(b: &mut RegexBuilder, node: NodeId) -> TSetId {
    use resharp_algebra::nulls::Nullability;
    match b.der(node, Nullability::CENTER) {
        Ok(d) => {
            let mut stack = vec![(d, TSetId::FULL)];
            let mut acc = TSetId::EMPTY;
            b.iter_sat(&mut stack, &mut |bb, _n, set| {
                acc = bb.solver().or_id(acc, set);
            });
            acc
        }
        Err(_) => b.solver().not_id(TSetId::EMPTY),
    }
}

fn loop_body_class(b: &mut RegexBuilder, node: NodeId) -> Option<TSetId> {
    if node.is_star(b) {
        return Some(node_lead_bytes(b, node));
    }
    if node.is_lookahead(b) {
        let tail = node.right(b);
        if let Some(s) = loop_body_class(b, tail) {
            return Some(s);
        }
        return Some(node_lead_bytes(b, node));
    }
    if node.is_concat(b) {
        let left = node.left(b);
        return loop_body_class(b, left);
    }
    if node.is_inter(b) {
        let (l, r) = (node.left(b), node.right(b));
        if let Some(s) = loop_body_class(b, l) {
            return Some(s);
        }
        return loop_body_class(b, r);
    }
    None
}

fn fwd_interior_quadratic(b: &mut RegexBuilder, node: NodeId) -> bool {
    let mut seen_swallowing_loop = false;
    let mut prior_leads: Vec<TSetId> = Vec::new();
    let mut mandatory_prefix: Vec<TSetId> = Vec::new();
    let mut curr = node;
    loop {
        let is_concat = curr.is_concat(b);
        let head = if is_concat { curr.left(b) } else { curr };
        let (hmin, hmax) = b.get_min_max_length(head);
        let lead = node_lead_bytes(b, head);
        let single_position = hmin == 1 && hmax == 1;
        if seen_swallowing_loop && hmin > 0 {
            let absorbed = single_position
                && mandatory_prefix
                    .iter()
                    .any(|&m| b.solver().and_id(m, lead) == m);
            if !absorbed {
                return true;
            }
        }
        if hmax == u32::MAX && !prior_leads.is_empty() {
            let body = loop_body_class(b, head).unwrap_or(lead);
            let loop_chains_candidates = prior_leads.iter().all(|&p| b.solver().is_sat_id(p, body));
            if loop_chains_candidates {
                if !is_pure_trailing_run(b, head) {
                    return true;
                }
                seen_swallowing_loop = true;
            }
        }
        if single_position {
            mandatory_prefix.push(lead);
        }
        prior_leads.push(lead);
        if is_concat {
            curr = curr.right(b);
        } else {
            break;
        }
    }
    false
}

const FWD_STATES_LIMIT: u64 = 1024;
const FWD_STATES_MAX_LEN: usize = 128;

fn all_bytes(b: &mut RegexBuilder, node: NodeId) -> TSetId {
    let mut acc = TSetId::EMPTY;
    let mut seen = FxHashSet::default();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n == NodeId::EPS || !seen.insert(n) {
            continue;
        }
        if n.is_pred(b) {
            let set = n.pred_tset(b);
            acc = b.solver().or_id(acc, set);
        } else if n.is_star(b) {
            stack.push(n.left(b));
        } else if n.is_concat(b) || n.is_union(b) || n.is_inter(b) {
            stack.extend([n.left(b), n.right(b)]);
        } else {
            return TSetId::FULL;
        }
    }
    acc
}

fn spaced_subsets(slots: usize, spacing: usize) -> u64 {
    let mut counts = vec![1u64];
    for i in 1..=slots {
        let taken = counts[i.saturating_sub(spacing)];
        counts.push(counts[i - 1].saturating_add(taken));
    }
    counts[slots]
}

fn restart_states(b: &RegexBuilder, sets: &[TSetId]) -> u64 {
    let solver = b.solver_ref();
    let n = sets.len();
    let restarts: Vec<(usize, usize)> = (1..n)
        .filter_map(|shift| {
            let overlap = (0..n - shift)
                .take_while(|&i| solver.is_sat_id(sets[i], sets[i + shift]))
                .count();
            let can_diverge = (0..overlap).any(|i| !solver.contains_id(sets[i], sets[i + shift]));
            can_diverge.then_some((shift, shift + overlap))
        })
        .collect();
    (1..=n)
        .map(|pos| {
            let mut live = restarts
                .iter()
                .filter(|&&(shift, end)| shift < pos && pos <= end)
                .map(|&(shift, _)| shift)
                .peekable();
            let spacing = live.peek().copied().unwrap_or(1);
            spaced_subsets(live.count(), spacing)
        })
        .max()
        .unwrap_or(1)
}

pub(crate) fn fwd_states_explode(b: &mut RegexBuilder, node: NodeId) -> bool {
    let mut seen = FxHashSet::default();
    let mut stack = vec![node];
    while let Some(start) = stack.pop() {
        if !seen.insert(start) {
            continue;
        }
        let mut sets: Vec<TSetId> = Vec::new();
        let mut prev = (NodeId::MISSING, TSetId::EMPTY);
        let mut curr = start;
        loop {
            let is_concat = curr.is_concat(b);
            let head = if is_concat { curr.left(b) } else { curr };
            if head.is_star(b) {
                stack.push(head.left(b));
            } else if head.is_union(b) || head.is_inter(b) {
                stack.extend([head.left(b), head.right(b)]);
            }
            let (min, max) = b.get_min_max_length(head);
            if max == u32::MAX {
                if is_concat {
                    stack.push(curr.right(b));
                }
                break;
            }
            if min > 0 {
                if prev.0 != head {
                    prev = (head, all_bytes(b, head));
                }
                let room = FWD_STATES_MAX_LEN - sets.len();
                sets.extend(std::iter::repeat(prev.1).take(room.min(min as usize)));
            }
            if !is_concat || sets.len() == FWD_STATES_MAX_LEN {
                break;
            }
            curr = curr.right(b);
        }
        if restart_states(b, &sets) > FWD_STATES_LIMIT {
            return true;
        }
    }
    false
}

pub(crate) fn starts_with_neg_lookbehind(b: &RegexBuilder, node: NodeId) -> bool {
    if node.is_union(b) {
        return starts_with_neg_lookbehind(b, node.left(b))
            || starts_with_neg_lookbehind(b, node.right(b));
    }
    if !node.is_concat(b) {
        return false;
    }
    if node.left(b) != NodeId::BEGIN {
        return starts_with_neg_lookbehind(b, node.left(b));
    }
    let rest = node.right(b);
    let head = if rest.is_concat(b) {
        rest.left(b)
    } else {
        rest
    };
    head.is_compl(b) && b.starts_with_ts(head.left(b))
}

pub(crate) fn strip_leading_ts(b: &mut RegexBuilder, node: NodeId) -> NodeId {
    if node.is_union(b) {
        let left = strip_leading_ts(b, node.left(b));
        let right = strip_leading_ts(b, node.right(b));
        return b.mk_union(left, right);
    }
    if node.is_concat(b) && node.left(b) == NodeId::TS {
        return strip_leading_ts(b, node.right(b));
    }
    node
}

fn strip_nullable_heads(b: &mut RegexBuilder, node: NodeId) -> NodeId {
    if node.is_union(b) {
        let left = strip_nullable_heads(b, node.left(b));
        let right = strip_nullable_heads(b, node.right(b));
        return b.mk_union(left, right);
    }
    if node.is_concat(b) && b.nullability(node.left(b)).has(Nullability::CENTER) {
        return strip_nullable_heads(b, node.right(b));
    }
    node
}

pub(crate) fn select_contains_prefix(
    b: &mut RegexBuilder,
    plain: NodeId,
) -> Result<Option<crate::accel::FwdPrefixSearch>, Error> {
    let pruned = b.prune_begin(plain);
    let body = strip_nullable_heads(b, pruned);
    build_fwd_prefix(b, body)
}

fn select_prefix_simd(
    b: &mut RegexBuilder,
    node: NodeId,
    rev_start: NodeId,
    has_look: bool,
    min_len: u32,
    no_fwd_prefix: bool,
    hardened: bool,
) -> Result<
    (
        Option<PrefixKind>,
        Option<crate::accel::RevTeddySearch>,
        Option<crate::accel::FwdPrefixSearch>,
        u64,
        NodeId,
    ),
    Error,
> {
    if min_len == 0 {
        if !no_fwd_prefix && has_look && node.contains_lookbehind(b) {
            if let Some(fp) = try_build_fwd_lb(b, node)? {
                return Ok((
                    Some(PrefixKind::AnchoredFwdLb(fp)),
                    None,
                    None,
                    u64::MAX,
                    NodeId::BOT,
                ));
            }
        }
        return Ok((None, None, None, u64::MAX, NodeId::BOT));
    }
    let fwd = compute_fwd(b, node)?;
    let rev_stripped = rev_stripped(b, rev_start);

    let fwd_cost = fwd.potential.cost.min(fwd.potential_stripped.cost);
    let (min_len_node, max_len) = b.get_min_max_length(node);
    let bounded = max_len != u32::MAX;
    let fwd_quad = !bounded && fwd_interior_quadratic(b, node);
    let fwd_certain = bounded && !hardened && fwd_cost <= 2 * (SCAN_PER_BYTE * 1e9) as u64;
    let rev_opt = if fwd_certain {
        None
    } else {
        Some(compute_rev(b, rev_start)?)
    };
    let (rev_usable, rev_cost) = rev_summary(b, rev_start, rev_opt.as_ref());
    let fwd_wins = !fwd_quad
        && (if bounded {
            !rev_usable || fwd_cost <= rev_cost.saturating_mul(2)
        } else {
            fwd_cost < rev_cost
        });

    let fwd_candidate = if fwd_quad {
        None
    } else if no_fwd_prefix {
        if !hardened && fwd_wins {
            if has_look && node.contains_lookbehind(b) {
                match try_build_fwd_lb(b, node)? {
                    Some(fp) => Some(PrefixKind::AnchoredFwdLb(fp)),
                    None => {
                        try_build_fwd_neg_lb(b, node)?.map(|(fp, _)| PrefixKind::AnchoredFwd(fp))
                    }
                }
            } else {
                let allow_common = every_first_byte_is_full_match(b, node);
                build_fwd_prefix_from_sets(b, &fwd.potential.sets, allow_common)?
                    .map(PrefixKind::AnchoredFwd)
            }
        } else {
            None
        }
    } else if has_look && node.contains_lookbehind(b) {
        match try_build_fwd_lb(b, node)? {
            Some(fp) => Some(PrefixKind::AnchoredFwdLb(fp)),
            None => try_build_fwd_neg_lb(b, node)?.map(|(fp, _)| PrefixKind::AnchoredFwd(fp)),
        }
    } else {
        let allow_common = every_first_byte_is_full_match(b, node);
        let fp = build_fwd_prefix_from_sets(b, &fwd.potential.sets, allow_common)?;
        match fp {
            Some(fp) => Some(PrefixKind::AnchoredFwd(fp)),
            None if b.is_infinite(node) => {
                build_strict_literal_prefix(b, node)?.map(PrefixKind::AnchoredFwd)
            }
            None => None,
        }
    };
    if fwd_certain {
        if let Some(kind) = fwd_candidate {
            return Ok((Some(kind), None, None, fwd_cost, rev_stripped));
        }
    }
    let rev = match rev_opt {
        Some(rev) => rev,
        None => compute_rev(b, rev_start)?,
    };
    let (rev_usable, rev_cost) = rev_summary(b, rev_start, Some(&rev));
    let try_rev = |b: &mut RegexBuilder| -> Option<(PrefixKind, crate::accel::RevTeddySearch)> {
        if !rev_usable {
            return None;
        }
        if !rev.anchored.sets.is_empty() {
            if let Some(s) = build_rev_prefix_search(b, &rev.anchored.sets, TEDDY_MEMCHR_MAX_FREQ) {
                return Some((PrefixKind::AnchoredRev, s));
            }
        }
        if !rev.potential.sets.is_empty() {
            if let Some(s) = build_rev_prefix_search(b, &rev.potential.sets, TEDDY_MEMCHR_MAX_FREQ)
            {
                return Some((PrefixKind::PotentialStart, s));
            }
        }
        None
    };

    let exact_literal = !has_look
        && !hardened
        && bounded
        && min_len_node == max_len
        && matches!(&fwd_candidate, Some(PrefixKind::AnchoredFwd(fp)) if fp.is_literal() && fp.len() as u32 == max_len);
    if fwd_wins || no_fwd_prefix || exact_literal {
        if let Some(kind) = fwd_candidate {
            let skip = if hardened {
                try_rev(b).map(|(_, s)| s)
            } else {
                None
            };
            return Ok((Some(kind), skip, None, fwd_cost, rev_stripped));
        }
    }
    if let Some((kind, s)) = try_rev(b) {
        let im_candidate = match fwd_candidate {
            Some(PrefixKind::AnchoredFwd(fp)) => Some(fp),
            None if (fwd_quad || no_fwd_prefix) && !(has_look && node.contains_lookbehind(b)) => {
                let allow_common = every_first_byte_is_full_match(b, node);
                build_fwd_prefix_from_sets(b, &fwd.potential.sets, allow_common)?
            }
            _ => None,
        };
        let is_match_fwd = match im_candidate {
            Some(fp)
                if !hardened
                    && scan_cost(b, &fwd.potential.sets, Direction::Fwd, NodeShape::Bounded)
                        .min(scan_cost(
                            b,
                            &fwd.potential_stripped.sets,
                            Direction::Fwd,
                            NodeShape::Bounded,
                        ))
                        <= rev_cost =>
            {
                Some(fp)
            }
            _ => None,
        };
        return Ok((Some(kind), Some(s), is_match_fwd, rev_cost, rev_stripped));
    }
    if let Some(kind) = fwd_candidate {
        return Ok((Some(kind), None, None, fwd_cost, rev_stripped));
    }
    Ok((None, None, None, u64::MAX, rev_stripped))
}

fn begins(b: &mut RegexBuilder, node_id: NodeId) -> NodeId {
    if !b.contains_anchors(node_id) {
        return NodeId::BOT;
    }
    match b.get_kind(node_id) {
        Kind::Begin => NodeId::EPS,
        Kind::Concat => {
            let left = begins(b, node_id.left(b));
            if left == NodeId::BOT {
                return NodeId::BOT;
            }
            b.mk_concat(left, node_id.right(b))
        }
        Kind::Union => {
            let left = begins(b, node_id.left(b));
            let right = begins(b, node_id.right(b));
            b.mk_union(left, right)
        }
        _ => NodeId::BOT,
    }
}

fn contains_reachable_begin(b: &RegexBuilder, node_id: NodeId) -> bool {
    if !b.contains_anchors(node_id) {
        return false;
    }
    match b.get_kind(node_id) {
        Kind::Begin => true,
        Kind::Concat => contains_reachable_begin(b, node_id.left(b)),
        Kind::Union => {
            contains_reachable_begin(b, node_id.left(b))
                || contains_reachable_begin(b, node_id.right(b))
        }
        _ => false,
    }
}

fn peel_to_reachable_begin(b: &mut RegexBuilder, lb_inner: NodeId) -> Option<NodeId> {
    let mut node = lb_inner;
    while !contains_reachable_begin(b, node) {
        let stripped = b.strip_prefix_safe(node);
        if stripped == node {
            return None;
        }
        node = stripped;
    }
    Some(node)
}

fn has_reachable_begin(b: &mut RegexBuilder, lb_inner: NodeId) -> bool {
    peel_to_reachable_begin(b, lb_inner).is_some()
}

fn fwd_lb_begin_node(b: &mut RegexBuilder, lb_inner: NodeId) -> Option<(NodeId, u32)> {
    let node = peel_to_reachable_begin(b, lb_inner)?;
    let began = begins(b, node);
    if began == NodeId::BOT {
        return None;
    }
    let len = b.get_fixed_length(began).filter(|&len| len <= 64)?;
    Some((began, len))
}

pub(crate) enum BeginInfo {
    None,
    Node(NodeId, u32),
    Unrepresentable,
}

pub(crate) fn fwd_lb_begin_info(b: &mut RegexBuilder, lb_inner: NodeId) -> BeginInfo {
    // has_reachable_begin misses a \A nested in a look/Compl
    if b.contains_anchors(lb_inner) && !has_reachable_begin(b, lb_inner) {
        return BeginInfo::Unrepresentable;
    }
    if !has_reachable_begin(b, lb_inner) {
        return BeginInfo::None;
    }
    if b.nullability(lb_inner).has(Nullability::BEGIN) {
        return BeginInfo::Node(NodeId::EPS, 0);
    }
    match fwd_lb_begin_node(b, lb_inner) {
        Some((node, len)) => BeginInfo::Node(node, len),
        None => BeginInfo::Unrepresentable,
    }
}

pub(crate) fn fwd_lb_begin_classes(
    b: &mut RegexBuilder,
    began: NodeId,
    len: u32,
) -> Result<Option<Vec<crate::accel::TSet>>, crate::Error> {
    let sets = calc_prefix_sets_inner(b, began, false)?;
    if sets.len() != len as usize {
        return Ok(None);
    }
    Ok(Some(
        sets.iter()
            .map(|&s| crate::accel::TSet::from_bytes(&b.solver().collect_bytes(s)))
            .collect(),
    ))
}

/// The positive byte-class a leading lookbehind contributes to a fwd prefix,
/// plus the lb length consumed. None when there is no usable fixed-length class.
pub(crate) fn fwd_lb_class(b: &mut RegexBuilder, lb: NodeId) -> Option<(NodeId, u32)> {
    if let Some(pred) = b.neg_lookbehind_prev_pred(lb) {
        return Some((pred, 1));
    }
    if !lb.is_pure_lookbehind(b) {
        return None;
    }
    let lb_inner = b.get_lookbehind_inner(lb);
    if matches!(fwd_lb_begin_info(b, lb_inner), BeginInfo::Unrepresentable) {
        return None;
    }
    let mut lb_stripped = b.nonbegins(lb_inner);
    loop {
        let stripped = b.strip_prefix_safe(lb_stripped);
        let after = b.nonbegins(stripped);
        if after == lb_stripped {
            break;
        }
        lb_stripped = after;
    }
    if b.ends_with_end(lb_stripped) {
        return None;
    }
    match b.get_fixed_length(lb_stripped) {
        Some(len @ 1..=64) => Some((lb_stripped, len)),
        _ => None,
    }
}

fn try_build_fwd_lb(
    b: &mut RegexBuilder,
    node: NodeId,
) -> Result<Option<crate::accel::FwdPrefixSearch>, Error> {
    #[cfg(feature = "debug")]
    eprintln!("  [try_build_fwd_lb] node={:?}", b.pp(node));
    let body = strip_leading_lookbehind(b, node);
    if body == node || node.right(b) != body || body.contains_lookbehind(b) {
        return Ok(None);
    }
    let lb = node.left(b);
    if !lb.is_lookbehind(b) {
        return Ok(None);
    }
    let Some((lb_stripped, _)) = fwd_lb_class(b, lb) else {
        return Ok(None);
    };
    if body_absorbs_lb(b, body, lb_stripped)? {
        #[cfg(feature = "debug")]
        eprintln!("  [fwd-lb] reject: body's leading star absorbs lb byte(s)");
        return Ok(None);
    }
    let lb_body = b.mk_concat(lb_stripped, body);
    #[cfg(feature = "debug")]
    eprintln!(
        "  [try_build_fwd_lb] lb_stripped={:?}, body={:?}, lb_body={:?}",
        b.pp(lb_stripped),
        b.pp(body),
        b.pp(lb_body)
    );
    let result = build_fwd_prefix(b, lb_body);
    #[cfg(feature = "debug")]
    eprintln!(
        "  [try_build_fwd_lb] result={:?}",
        result.as_ref().map(|_| "Some")
    );
    result
}

/// One forbidden fixed-length suffix: a sequence of single-byte classes. A
/// candidate match start at `p` is matched (forbidden) iff `p >= len` and
/// `input[p-len+i]` is in `classes[i]` for all `i`.
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
#[cfg_attr(feature = "serialize", allow(missing_docs))]
pub struct NegLbTerm {
    pub len: usize,
    pub classes: Vec<[u64; 4]>,
}

#[cfg_attr(feature = "serialize", allow(missing_docs))]
impl NegLbTerm {
    #[inline]
    fn matches(&self, input: &[u8], start: usize) -> bool {
        if start < self.len {
            return false;
        }
        let base = start - self.len;
        for (i, set) in self.classes.iter().enumerate() {
            let byte = input[base + i];
            if set[(byte >> 6) as usize] & (1u64 << (byte & 63)) == 0 {
                return false;
            }
        }
        true
    }
}

/// Fixed-length negative lookbehind verifier: a candidate start at `p` is
/// rejected iff any forbidden term matches the bytes before `p`.
#[cfg_attr(debug_assertions, derive(Debug))]
#[cfg_attr(
    feature = "serialize",
    derive(serde::Serialize, serde::Deserialize, Clone)
)]
#[cfg_attr(feature = "serialize", allow(missing_docs))]
pub struct NegLb {
    pub terms: Vec<NegLbTerm>,
}

#[cfg_attr(feature = "serialize", allow(missing_docs))]
impl NegLb {
    #[inline]
    pub(crate) fn rejects(&self, input: &[u8], start: usize) -> bool {
        self.terms.iter().any(|t| t.matches(input, start))
    }
}

/// Parse a negative term `\A~(_*X)` into its single-byte class sequence, where
/// `X` is a `Pred` chain. Anything wider bails to `None`.
fn parse_neg_term(b: &mut RegexBuilder, term: NodeId) -> Option<Vec<TSetId>> {
    if !term.is_concat(b) || term.left(b) != NodeId::BEGIN {
        return None;
    }
    let compl = term.right(b);
    if !compl.is_compl(b) {
        return None;
    }
    let body_ts = compl.left(b);
    if !body_ts.is_concat(b) || body_ts.left(b) != NodeId::TS {
        return None;
    }
    let mut x = body_ts.right(b);
    let mut seq = Vec::new();
    loop {
        match b.get_kind(x) {
            Kind::Pred => {
                seq.push(x.pred_tset(b));
                break;
            }
            Kind::Concat if x.left(b).is_pred(b) => {
                seq.push(x.left(b).pred_tset(b));
                x = x.right(b);
            }
            _ => return None,
        }
    }
    if seq.is_empty() || seq.len() > 64 {
        return None;
    }
    Some(seq)
}

/// Detect a leading negative lookbehind `(?<!X)body`, where the lookbehind inner
/// is one negative term or an intersection `~(_*X1) & ~(_*X2) & ...` (e.g. a
/// hand-written guard merged with a `\b`). Returns `(body, per-term sequences)`.
/// Every term must be a single-byte-class chain; otherwise `None`.
fn neg_lb_body_and_seq(b: &mut RegexBuilder, node: NodeId) -> Option<(NodeId, Vec<Vec<TSetId>>)> {
    if !node.is_concat(b) {
        return None;
    }
    let lb = node.left(b);
    let body = node.right(b);
    if !lb.is_pure_lookbehind(b) {
        return None;
    }
    let inner = b.get_lookbehind_inner(lb);
    let mut terms = Vec::new();
    let mut cur = inner;
    while cur.is_inter(b) {
        terms.push(parse_neg_term(b, cur.left(b))?);
        cur = cur.right(b);
    }
    terms.push(parse_neg_term(b, cur)?);
    Some((body, terms))
}

/// Build a body-literal forward prefix for a leading fixed-length negative
/// lookbehind. The lookbehind is verified separately by [`NegLb`]; the literal
/// is a necessary condition on the consumed bytes so the prefilter is sound.
pub(crate) fn try_build_fwd_neg_lb(
    b: &mut RegexBuilder,
    node: NodeId,
) -> Result<Option<(crate::accel::FwdPrefixSearch, NegLb)>, Error> {
    let Some((body, terms)) = neg_lb_body_and_seq(b, node) else {
        return Ok(None);
    };
    let Some(search) = build_fwd_prefix(b, body)? else {
        return Ok(None);
    };
    let neg = build_neg_lb(b, &terms);
    Ok(Some((search, neg)))
}

fn build_neg_lb(b: &mut RegexBuilder, terms: &[Vec<TSetId>]) -> NegLb {
    let terms = terms
        .iter()
        .map(|seq| {
            let classes = seq
                .iter()
                .map(|&set| {
                    let mut bits = [0u64; 4];
                    for byte in b.solver().collect_bytes(set) {
                        bits[(byte >> 6) as usize] |= 1u64 << (byte & 63);
                    }
                    bits
                })
                .collect();
            NegLbTerm {
                len: seq.len(),
                classes,
            }
        })
        .collect();
    NegLb { terms }
}

/// Recompute the [`NegLb`] verifier for a node already selected for a body-only
/// forward prefix (used at construction to attach the reject test).
pub(crate) fn neg_lb_classes(b: &mut RegexBuilder, node: NodeId) -> Option<NegLb> {
    let (_, terms) = neg_lb_body_and_seq(b, node)?;
    Some(build_neg_lb(b, &terms))
}

fn body_absorbs_lb(b: &mut RegexBuilder, body: NodeId, lb: NodeId) -> Result<bool, crate::Error> {
    let body_first = calc_potential_start(b, body, 1, 64, false)?;
    let lb_first = calc_potential_start(b, lb, 1, 64, false)?;
    let (Some(&bf), Some(&lf)) = (body_first.first(), lb_first.first()) else {
        return Ok(false);
    };
    let body_bytes = b.solver().collect_bytes(bf);
    let lb_bytes = b.solver().collect_bytes(lf);
    if body_bytes.len() < 64 {
        return Ok(false);
    }
    let body_set: std::collections::BTreeSet<u8> = body_bytes.iter().copied().collect();
    Ok(lb_bytes.iter().all(|b| body_set.contains(b)))
}
