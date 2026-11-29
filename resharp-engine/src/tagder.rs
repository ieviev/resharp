use std::sync::Arc;

use resharp_algebra::nulls::Nullability;
use resharp_algebra::{Kind, NodeId, RegexBuilder};
use resharp_parser::{SkNode, Skeleton};
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;

use crate::ldfa::{context_at, LDFA};
use crate::pparse::UNSET;
use crate::Error;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Guard {
    Begin,
    End,
    Null(NodeId),
    Ahead(NodeId),
    Behind(NodeId),
}

#[derive(Clone)]
struct Alt {
    tags: Vec<u32>,
    guards: Vec<Guard>,
    node: NodeId,
}

impl Alt {
    fn plain(node: NodeId) -> Alt {
        Alt {
            tags: Vec::new(),
            guards: Vec::new(),
            node,
        }
    }

    fn guarded(guard: Guard) -> Alt {
        Alt {
            tags: Vec::new(),
            guards: vec![guard],
            node: NodeId::EPS,
        }
    }
}

type Closure = Arc<Vec<Alt>>;
type Regs = Vec<usize>;

const MAX_RUNS: usize = 4096;

pub(crate) struct TagDer {
    root: NodeId,
    rank: Vec<u16>,
    num_groups: usize,
    no_fill: Vec<usize>,
    forgive: Tol,
    clears: Vec<Vec<usize>>,
    closures: FxHashMap<NodeId, Option<Closure>>,
    steps: FxHashMap<(NodeId, u8, bool), NodeId>,
    states: Vec<DState>,
    state_ids: FxHashMap<Vec<(NodeId, Vec<Ranks>)>, u32>,
    fast: Vec<u32>,
    slow: FxHashMap<(u32, u8, u64, u8, bool), u32>,
    transes: Vec<Trans>,
    hot: Vec<Hot>,
    op_seqs: Vec<Vec<u8>>,
    op_seq_ids: FxHashMap<Vec<u8>, u32>,
    max_cap: usize,
    ldfas: FxHashMap<NodeId, LDFA>,
    guard_ids: FxHashMap<Guard, usize>,
    looks: Vec<Option<Vec<bool>>>,
    nulls: Vec<usize>,
    init: Option<u32>,
    accepts: FxHashMap<(u32, u64, u8), usize>,
    accept_sets: Vec<Vec<Prog>>,
    needs_shorter: bool,
    bufs: Option<Box<Bufs>>,
    nt: usize,
    pub(crate) out: Regs,
}

fn nested_tags(sk: &Skeleton, id: u32, out: &mut Vec<usize>) {
    match &sk.nodes[id as usize].0 {
        SkNode::Group(i, c) => {
            out.push(2 * *i as usize);
            out.push(2 * *i as usize + 1);
            nested_tags(sk, *c, out);
        }
        SkNode::Concat(cs) | SkNode::Union(cs) | SkNode::Inter(cs) => {
            cs.iter().for_each(|&c| nested_tags(sk, c, out))
        }
        SkNode::Optional(c) | SkNode::Repeat(c, _, _) => nested_tags(sk, *c, out),
        SkNode::Leaf => {}
    }
}

fn clear_table(sk: &Skeleton, nt: usize) -> Vec<Vec<usize>> {
    let mut table = vec![Vec::new(); nt];
    for (node, _) in &sk.nodes {
        if let SkNode::Group(i, c) = node {
            nested_tags(sk, *c, &mut table[2 * *i as usize]);
        }
    }
    table
}

fn untagged(b: &mut RegexBuilder, sk: &Skeleton, id: u32) -> NodeId {
    match &sk.nodes[id as usize].0 {
        SkNode::Leaf => sk.nodes[id as usize].1,
        SkNode::Group(_, c) => untagged(b, sk, *c),
        SkNode::Concat(cs) => {
            let parts: Vec<_> = cs.iter().map(|&c| untagged(b, sk, c)).collect();
            b.mk_concats(parts.into_iter())
        }
        SkNode::Union(cs) => {
            let parts: Vec<_> = cs.iter().map(|&c| untagged(b, sk, c)).collect();
            b.mk_unions(parts.into_iter())
        }
        SkNode::Inter(cs) => {
            let parts: Vec<_> = cs.iter().map(|&c| untagged(b, sk, c)).collect();
            b.mk_inters(parts.into_iter())
        }
        SkNode::Optional(c) => {
            let body = untagged(b, sk, *c);
            b.mk_opt(body)
        }
        SkNode::Repeat(c, lo, hi) => {
            let body = untagged(b, sk, *c);
            if *hi == u32::MAX {
                let star = b.mk_star(body);
                let head = b.mk_repeat(body, *lo, *lo);
                b.mk_concat(head, star)
            } else {
                b.mk_repeat(body, *lo, *hi)
            }
        }
    }
}

type Rank = u16;
type Ranks = Vec<Rank>;

const POS: Rank = Rank::MAX;
const DEAD: u32 = u32::MAX;
const NO_TRANS: u32 = u32::MAX;
const MAX_STATES: usize = 1 << 16;

#[derive(Clone)]
struct Prog {
    src: u32,
    ops: Vec<(u8, bool)>,
}

#[derive(Clone)]
struct Sym {
    vals: Ranks,
    prog: Prog,
}

type SymRuns = Vec<Sym>;

struct Trans {
    accept: Vec<Prog>,
    next: u32,
    progs: Vec<Prog>,
    in_place: bool,
}

#[derive(Clone, Copy)]
struct Hot {
    next: u32,
    seq: u32,
    general: bool,
}

const CLEAR: u8 = 128;
const GENERAL: u32 = 1 << 31;
const MAX_SEQS: usize = 1 << 15;

struct DState {
    nodes: Vec<(NodeId, Vec<Ranks>)>,
    guards: Vec<Guard>,
    gids: Vec<usize>,
    phys: Vec<u32>,
    center_static: bool,
}

fn better_sym(rank: &[u16], a: &[Rank], b: &[Rank]) -> bool {
    for &t in rank {
        let (x, y) = (a[t as usize], b[t as usize]);
        if x != y {
            return x > y;
        }
    }
    false
}

fn merge_sym(rank: &[u16], mut a: SymRuns, b: SymRuns) -> SymRuns {
    a.extend(b);
    a.sort_by(|x, y| {
        if better_sym(rank, &x.vals, &y.vals) {
            std::cmp::Ordering::Less
        } else if better_sym(rank, &y.vals, &x.vals) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });
    a.dedup_by(|x, y| x.vals == y.vals);
    a
}

fn insert_sym(
    rank: &[u16],
    map: &mut FxHashMap<NodeId, SymRuns>,
    order: &mut Vec<NodeId>,
    node: NodeId,
    runs: SymRuns,
) {
    match map.remove(&node) {
        Some(old) => {
            map.insert(node, merge_sym(rank, old, runs));
        }
        None => {
            order.push(node);
            map.insert(node, runs);
        }
    }
}

#[derive(Default)]
struct Bufs {
    regs: Vec<usize>,
    next_regs: Vec<usize>,
    shorter: Vec<usize>,
    scratch: Vec<usize>,
    acc: Vec<usize>,
}

struct Tol {
    forgive: Vec<bool>,
    pos: Vec<usize>,
}

impl Tol {
    fn compatible(&self, a: &[usize], b: &[usize]) -> bool {
        a.iter()
            .zip(b)
            .enumerate()
            .all(|(t, (&x, &y))| self.forgive[t] || x == UNSET || y == UNSET || x == y)
    }

    fn limit(&self, a: &[usize], b: &[usize]) -> usize {
        (0..a.len())
            .filter(|&t| self.forgive[t] && a[t] != UNSET && b[t] != UNSET && a[t] != b[t])
            .map(|t| self.pos[t])
            .min()
            .unwrap_or(usize::MAX)
    }
}

fn resolve_flat(tol: &Tol, runs: &[usize], nt: usize, acc: &mut Vec<usize>) {
    acc.clear();
    acc.extend_from_slice(&runs[..nt]);
    for f in runs[nt..].chunks_exact(nt) {
        if tol.compatible(acc, f) {
            let lim = tol.limit(acc, f);
            for (t, (l, &v)) in acc.iter_mut().zip(f).enumerate() {
                if *l == UNSET && tol.pos[t] < lim {
                    *l = v;
                }
            }
        }
    }
}

struct Builder<'a> {
    sk: &'a Skeleton,
    next: u32,
    rank: Vec<u16>,
    no_fill: Vec<usize>,
    forgive: Vec<u32>,
}

impl Builder<'_> {
    fn aux(&mut self, b: &mut RegexBuilder) -> NodeId {
        let t = b.mk_tag(self.next);
        self.rank.push(self.next as u16);
        self.next += 1;
        t
    }

    fn mark_no_fill(&mut self, id: u32) {
        match &self.sk.nodes[id as usize].0 {
            SkNode::Group(i, c) => {
                self.no_fill.push(*i as usize);
                self.mark_no_fill(*c);
            }
            SkNode::Concat(cs) | SkNode::Union(cs) | SkNode::Inter(cs) => {
                cs.iter().for_each(|&c| self.mark_no_fill(c))
            }
            SkNode::Optional(c) | SkNode::Repeat(c, _, _) => self.mark_no_fill(*c),
            SkNode::Leaf => {}
        }
    }

    fn arm_extent(&self, id: u32) -> bool {
        match &self.sk.nodes[id as usize].0 {
            SkNode::Union(_) => true,
            SkNode::Optional(c) | SkNode::Group(_, c) => self.arm_extent(*c),
            _ => false,
        }
    }

    fn is_group(&self, id: u32) -> bool {
        matches!(self.sk.nodes[id as usize].0, SkNode::Group(..))
    }

    fn build(&mut self, b: &mut RegexBuilder, id: u32) -> Option<NodeId> {
        let node = self.sk.nodes[id as usize].1;
        if !node.contains_tags(b) {
            return Some(node);
        }
        match &self.sk.nodes[id as usize].0 {
            SkNode::Leaf => None,
            SkNode::Group(i, c) => {
                let (open, close) = (b.mk_tag(2 * i), b.mk_tag(2 * i + 1));
                self.rank.push(2 * *i as u16);
                let body = self.build(b, *c)?;
                self.rank.push(2 * *i as u16 + 1);
                let head = b.mk_concat(open, body);
                Some(b.mk_concat(head, close))
            }
            SkNode::Concat(cs) => {
                let mut parts = Vec::new();
                for (i, &c) in cs.iter().enumerate() {
                    parts.push(self.build(b, c)?);
                    if i + 1 < cs.len() && !self.is_group(c) && !self.is_group(cs[i + 1]) {
                        let t = self.aux(b);
                        if self.arm_extent(c) {
                            self.forgive.push(self.next - 1);
                        }
                        parts.push(t);
                    }
                }
                Some(b.mk_concats(parts.into_iter()))
            }
            SkNode::Union(cs) => {
                let mut parts = Vec::new();
                for (i, &c) in cs.iter().enumerate() {
                    let ni = untagged(b, self.sk, c);
                    let mut dominated = false;
                    for (j, &d) in cs.iter().enumerate() {
                        if i != j {
                            let nj = untagged(b, self.sk, d);
                            dominated |= b.subsumes(nj, ni) == Some(true)
                                && b.subsumes(ni, nj) == Some(false);
                        }
                    }
                    if dominated {
                        self.mark_no_fill(c);
                    }
                    parts.push(self.build(b, c)?);
                }
                Some(parts.into_iter().reduce(|x, y| b.mk_union(x, y)).unwrap())
            }
            SkNode::Inter(cs) => {
                let parts: Option<Vec<_>> = cs.iter().map(|&c| self.build(b, c)).collect();
                Some(b.mk_inters(parts?.into_iter()))
            }
            SkNode::Optional(c) => {
                let body = self.build(b, *c)?;
                Some(b.mk_opt(body))
            }
            SkNode::Repeat(c, lo, hi) => {
                let (lo, hi) = (*lo, *hi);
                if hi == u32::MAX {
                    let body = self.build(b, *c)?;
                    let star = b.mk_star(body);
                    let head = b.mk_repeat(body, lo, lo);
                    return Some(b.mk_concat(head, star));
                }
                let mut parts = Vec::new();
                let mark = self.next;
                for _ in 0..hi {
                    self.next += 1;
                }
                for k in 0..hi {
                    self.rank.push((mark + k) as u16);
                }
                for k in 0..hi {
                    let body = self.build(b, *c)?;
                    let t = b.mk_tag(mark + k);
                    let item = b.mk_concat(body, t);
                    parts.push(if k < lo { item } else { b.mk_opt(item) });
                }
                Some(b.mk_concats(parts.into_iter()))
            }
        }
    }
}

impl TagDer {
    pub(crate) fn compile(
        b: &mut RegexBuilder,
        sk: &Skeleton,
        num_groups: usize,
        max_cap: usize,
    ) -> Result<TagDer, Error> {
        let mut bl = Builder {
            sk,
            next: 2 * (num_groups as u32 + 1),
            rank: Vec::new(),
            no_fill: Vec::new(),
            forgive: Vec::new(),
        };
        let Some(tagged) = bl.build(b, sk.root) else {
            return Err(Error::InternalError("tagder: untaggable node"));
        };
        if bl.next >= 127 {
            return Err(Error::CaptureTooComplex("too many capture tags"));
        }
        Ok(TagDer {
            max_cap,
            ldfas: FxHashMap::default(),
            guard_ids: FxHashMap::default(),
            looks: Vec::new(),
            nulls: Vec::new(),
            root: tagged,
            rank: bl.rank.clone(),
            num_groups,
            no_fill: bl.no_fill,
            clears: clear_table(sk, bl.next as usize),
            forgive: Tol {
                forgive: (0..bl.next).map(|t| bl.forgive.contains(&t)).collect(),
                pos: (0..bl.next)
                    .map(|t| {
                        bl.rank
                            .iter()
                            .position(|&r| r as u32 == t)
                            .unwrap_or(usize::MAX)
                    })
                    .collect(),
            },
            closures: FxHashMap::default(),
            steps: FxHashMap::default(),
            states: Vec::new(),
            state_ids: FxHashMap::default(),
            fast: Vec::new(),
            slow: FxHashMap::default(),
            transes: Vec::new(),
            hot: Vec::new(),
            op_seqs: vec![Vec::new()],
            op_seq_ids: FxHashMap::from_iter([(Vec::new(), 0)]),
            init: None,
            needs_shorter: b.has_declinable_tags(tagged),
            bufs: None,
            accepts: FxHashMap::default(),
            accept_sets: Vec::new(),
            out: Vec::new(),
            nt: bl.next as usize,
        })
    }

    fn closure(&mut self, b: &mut RegexBuilder, n: NodeId) -> Option<Closure> {
        if let Some(c) = self.closures.get(&n) {
            return c.clone();
        }
        let c = Self::closure_of(self, b, n).map(Arc::new);
        self.closures.insert(n, c.clone());
        c
    }

    fn closure_of(&mut self, b: &mut RegexBuilder, n: NodeId) -> Option<Vec<Alt>> {
        match b.get_kind(n) {
            Kind::Begin => return Some(vec![Alt::guarded(Guard::Begin)]),
            Kind::End => return Some(vec![Alt::guarded(Guard::End)]),
            Kind::Lookbehind => {
                let prev = b.get_lookbehind_prev(n);
                let bare = b.mk_lookbehind(n.left(b), NodeId::MISSING);
                let guard = Guard::Behind(bare);
                if prev == NodeId::MISSING {
                    return Some(vec![Alt::guarded(guard)]);
                }
                let mut out = Vec::new();
                for alt in self.closure(b, prev)?.iter() {
                    let mut alt = alt.clone();
                    alt.guards.insert(0, guard);
                    out.push(alt);
                }
                return Some(out);
            }
            Kind::Lookahead => {
                let guard = Guard::Ahead(n.left(b));
                let tail = b.get_lookahead_tail(n);
                if tail == NodeId::MISSING {
                    return Some(vec![Alt::guarded(guard)]);
                }
                let mut out = Vec::new();
                for alt in self.closure(b, tail)?.iter() {
                    let mut alt = alt.clone();
                    alt.guards.insert(0, guard);
                    out.push(alt);
                }
                return Some(out);
            }
            _ => {}
        }
        if !n.contains_tags(b) && !b.contains_look(n) {
            return Some(vec![Alt::plain(n)]);
        }
        match b.get_kind(n) {
            Kind::Tag => Some(vec![Alt {
                tags: vec![b.get_extra(n)],
                guards: Vec::new(),
                node: NodeId::EPS,
            }]),
            Kind::Union => {
                let mut out = self.closure(b, n.left(b))?.to_vec();
                out.extend(self.closure(b, n.right(b))?.iter().cloned());
                Some(out)
            }
            Kind::Inter => {
                let (l, r) = (self.closure(b, n.left(b))?, self.closure(b, n.right(b))?);
                let mut out = Vec::new();
                for x in l.iter() {
                    for y in r.iter() {
                        let node = b.mk_inter(x.node, y.node);
                        if node != NodeId::BOT {
                            out.push(Alt {
                                tags: [x.tags.as_slice(), y.tags.as_slice()].concat(),
                                guards: [x.guards.as_slice(), y.guards.as_slice()].concat(),
                                node,
                            });
                        }
                    }
                }
                Some(out)
            }
            Kind::Concat => {
                let (l, r) = (n.left(b), n.right(b));
                let heads = self.closure(b, l)?;
                let mut out = Vec::new();
                for x in heads.iter() {
                    let r_tagged = r.contains_tags(b);
                    let nullable = b.nullability(x.node) != Nullability::NEVER;
                    if x.node == NodeId::EPS || (nullable && r_tagged) {
                        let mut guards = x.guards.clone();
                        if x.node != NodeId::EPS
                            && (b.contains_anchors(x.node) || b.contains_look(x.node))
                        {
                            guards.push(Guard::Null(x.node));
                        }
                        for y in self.closure(b, r)?.iter() {
                            out.push(Alt {
                                tags: [x.tags.as_slice(), y.tags.as_slice()].concat(),
                                guards: [guards.as_slice(), y.guards.as_slice()].concat(),
                                node: y.node,
                            });
                        }
                    }
                    if x.node != NodeId::EPS {
                        let head = if nullable && r_tagged {
                            b.mk_inter(x.node, NodeId::TOPPLUS)
                        } else {
                            x.node
                        };
                        let node = b.mk_concat(head, r);
                        if node != NodeId::BOT {
                            out.push(Alt {
                                tags: x.tags.clone(),
                                guards: x.guards.clone(),
                                node,
                            });
                        }
                    }
                }
                Some(out)
            }
            Kind::Star => {
                let body = n.left(b);
                if b.nullability(body) != Nullability::NEVER {
                    return None;
                }
                let mut out = vec![Alt::plain(NodeId::EPS)];
                for x in self.closure(b, body)?.iter() {
                    out.push(Alt {
                        tags: x.tags.clone(),
                        guards: x.guards.clone(),
                        node: b.mk_concat(x.node, n),
                    });
                }
                Some(out)
            }
            _ => None,
        }
    }

    fn step(
        &mut self,
        b: &mut RegexBuilder,
        n: NodeId,
        byte: u8,
        at_begin: bool,
    ) -> Result<NodeId, Error> {
        if let Some(&s) = self.steps.get(&(n, byte, at_begin)) {
            return Ok(s);
        }
        let mask = if at_begin {
            Nullability::BEGIN
        } else {
            Nullability::CENTER
        };
        let d = b.der(n, mask).map_err(Error::Algebra)?;
        let set = b.solver().u8_to_set_id(byte);
        let next = b.transition_term(d, set);
        self.steps.insert((n, byte, at_begin), next);
        Ok(next)
    }

    fn guards_of(
        &mut self,
        b: &mut RegexBuilder,
        nodes: &[(NodeId, Vec<Ranks>)],
    ) -> Result<Vec<Guard>, Error> {
        let mut guards: Vec<Guard> = Vec::new();
        for (n, _) in nodes {
            let Some(cl) = self.closure(b, *n) else {
                return Err(Error::InternalError("tagder: closure unsupported"));
            };
            for g in cl.iter().flat_map(|a| a.guards.iter()) {
                if !guards.contains(g) {
                    guards.push(*g);
                }
            }
        }
        if guards.len() > 64 {
            return Err(Error::CaptureTooComplex("too many lookaround guards"));
        }
        Ok(guards)
    }

    fn intern(
        &mut self,
        b: &mut RegexBuilder,
        mut nodes: Vec<(NodeId, SymRuns)>,
    ) -> Result<(u32, Vec<Prog>), Error> {
        nodes.sort_by_key(|(n, _)| *n);
        let mut maps: Vec<Vec<Rank>> = vec![Vec::new(); self.nt];
        for (_, runs) in &nodes {
            for r in runs {
                for (t, &v) in r.vals.iter().enumerate() {
                    if v != 0 {
                        maps[t].push(v);
                    }
                }
            }
        }
        for m in maps.iter_mut() {
            m.sort_unstable();
            m.dedup();
        }
        let mut flat_progs = Vec::new();
        let mut key: Vec<(NodeId, Vec<Ranks>)> = Vec::new();
        for (n, runs) in nodes {
            let mut rs = Vec::new();
            for r in runs {
                let vals = r.vals.iter().enumerate().map(|(t, &v)| {
                    if v == 0 {
                        0
                    } else {
                        maps[t].binary_search(&v).unwrap() as Rank + 1
                    }
                });
                rs.push(vals.collect());
                flat_progs.push(r.prog);
            }
            key.push((n, rs));
        }
        let mut seen: FxHashMap<&Ranks, u32> = FxHashMap::default();
        let mut phys = Vec::with_capacity(flat_progs.len());
        let mut progs = Vec::new();
        for (_, rs) in key.iter() {
            for vals in rs {
                let next = seen.len() as u32;
                let idx = *seen.entry(vals).or_insert(next);
                if idx == next {
                    progs.push(flat_progs[phys.len()].clone());
                }
                phys.push(idx);
            }
        }
        drop(seen);
        if let Some(&id) = self.state_ids.get(&key) {
            return Ok((id, progs));
        }
        if self.states.len() >= MAX_STATES {
            return Err(Error::CaptureTooComplex("too many capture states"));
        }
        let guards = self.guards_of(b, &key)?;
        let gids = guards.iter().map(|&g| self.guard_id(g)).collect();
        let center_static = guards
            .iter()
            .all(|g| matches!(g, Guard::Begin | Guard::End | Guard::Null(_)));
        let id = self.states.len() as u32;
        self.states.push(DState {
            nodes: key.clone(),
            guards,
            gids,
            phys,
            center_static,
        });
        self.state_ids.insert(key, id);
        self.fast.extend(std::iter::repeat(NO_TRANS).take(256));
        Ok((id, progs))
    }

    fn initial(&mut self, b: &mut RegexBuilder) -> Result<u32, Error> {
        if let Some(i) = self.init {
            return Ok(i);
        }
        let run = Sym {
            vals: vec![0; self.nt],
            prog: Prog {
                src: 0,
                ops: Vec::new(),
            },
        };
        let (id, _) = self.intern(b, vec![(self.root, vec![run])])?;
        self.init = Some(id);
        Ok(id)
    }

    fn close(
        &mut self,
        b: &mut RegexBuilder,
        s: u32,
        mask: u64,
    ) -> Result<Vec<(NodeId, SymRuns)>, Error> {
        let rank = self.rank.clone();
        let nodes = self.states[s as usize].nodes.clone();
        let guards = self.states[s as usize].guards.clone();
        let phys = self.states[s as usize].phys.clone();
        let mut closed: FxHashMap<NodeId, SymRuns> = FxHashMap::default();
        let mut order = Vec::new();
        let mut slot = 0u32;
        for (n, runs) in nodes.iter() {
            let Some(cl) = self.closure(b, *n) else {
                return Err(Error::InternalError("tagder: closure unsupported"));
            };
            for alt in cl.iter() {
                let ok = alt
                    .guards
                    .iter()
                    .all(|g| mask >> guards.iter().position(|x| x == g).unwrap() & 1 == 1);
                if !ok {
                    continue;
                }
                let mut ops = Vec::new();
                for &t in &alt.tags {
                    ops.extend(self.clears[t as usize].iter().map(|&c| (c as u8, false)));
                    ops.push((t as u8, true));
                }
                let moved: SymRuns = runs
                    .iter()
                    .enumerate()
                    .map(|(k, r)| {
                        let mut vals = r.clone();
                        for &(t, set) in &ops {
                            vals[t as usize] = if set { POS } else { 0 };
                        }
                        Sym {
                            vals,
                            prog: Prog {
                                src: phys[slot as usize + k],
                                ops: ops.clone(),
                            },
                        }
                    })
                    .collect();
                insert_sym(&rank, &mut closed, &mut order, alt.node, moved);
            }
            slot += runs.len() as u32;
        }
        if closed.values().any(|r| r.len() > MAX_RUNS) {
            return Err(Error::CaptureTooComplex("too many ambiguous parses"));
        }
        Ok(order
            .into_iter()
            .map(|n| (n, closed.remove(&n).unwrap()))
            .collect())
    }

    fn accept_of(
        &self,
        b: &RegexBuilder,
        closed: &[(NodeId, SymRuns)],
        ctx: Nullability,
    ) -> Vec<Prog> {
        let mut acc: SymRuns = Vec::new();
        for (n, runs) in closed {
            if b.nullability(*n).has(ctx) {
                acc = merge_sym(&self.rank, acc, runs.clone());
            }
        }
        acc.into_iter().map(|r| r.prog).collect()
    }

    fn accept_progs(
        &mut self,
        b: &mut RegexBuilder,
        s: u32,
        mask: u64,
        ctx: Nullability,
    ) -> Result<usize, Error> {
        let key = (s, mask, ctx.0);
        if let Some(&i) = self.accepts.get(&key) {
            return Ok(i);
        }
        let closed = self.close(b, s, mask)?;
        self.accept_sets.push(self.accept_of(b, &closed, ctx));
        self.accepts.insert(key, self.accept_sets.len() - 1);
        Ok(self.accept_sets.len() - 1)
    }

    fn compile_step(
        &mut self,
        b: &mut RegexBuilder,
        s: u32,
        mask: u64,
        ctx: Nullability,
        byte: u8,
        at_begin: bool,
    ) -> Result<u32, Error> {
        let closed = self.close(b, s, mask)?;
        let accept = self.accept_of(b, &closed, ctx);
        let rank = self.rank.clone();
        let mut next: FxHashMap<NodeId, SymRuns> = FxHashMap::default();
        let mut order = Vec::new();
        for (n, runs) in closed {
            let nx = self.step(b, n, byte, at_begin)?;
            if nx != NodeId::BOT {
                insert_sym(&rank, &mut next, &mut order, nx, runs);
            }
        }
        let (target, progs) = if order.is_empty() {
            (DEAD, Vec::new())
        } else {
            let nodes = order
                .into_iter()
                .map(|n| (n, next.remove(&n).unwrap()))
                .collect();
            self.intern(b, nodes)?
        };
        let in_place = progs.windows(2).all(|w| w[0].src < w[1].src);
        let simple = target != DEAD
            && !(self.needs_shorter && !accept.is_empty())
            && progs.len() == 1
            && progs[0].src == 0
            && progs[0].ops.len() < 256;
        let mut seq = 0;
        let mut simple = simple;
        if simple {
            let ops: Vec<u8> = progs[0]
                .ops
                .iter()
                .map(|&(t, set)| if set { t } else { t | CLEAR })
                .collect();
            match self.op_seq_ids.get(&ops) {
                Some(&id) => seq = id,
                None if self.op_seqs.len() < MAX_SEQS => {
                    seq = self.op_seqs.len() as u32;
                    self.op_seqs.push(ops.clone());
                    self.op_seq_ids.insert(ops, seq);
                }
                None => simple = false,
            }
        }
        self.hot.push(Hot {
            next: target,
            seq,
            general: !simple,
        });
        self.transes.push(Trans {
            accept,
            next: target,
            progs,
            in_place,
        });
        Ok(self.transes.len() as u32 - 1)
    }

    fn trans(
        &mut self,
        b: &mut RegexBuilder,
        s: u32,
        mask: u64,
        ctx: Nullability,
        byte: u8,
        at_begin: bool,
    ) -> Result<u32, Error> {
        let fast = self.states[s as usize].center_static && ctx == Nullability::CENTER;
        if !fast {
            if let Some(&t) = self.slow.get(&(s, byte, mask, ctx.0, at_begin)) {
                return Ok(t);
            }
        }
        let t = self.compile_step(b, s, mask, ctx, byte, at_begin)?;
        if fast {
            let h = self.hot[t as usize];
            self.fast[s as usize * 256 + byte as usize] = if h.general || h.next > 0xFFFF {
                GENERAL | t
            } else {
                h.seq << 16 | h.next
            };
        } else {
            self.slow.insert((s, byte, mask, ctx.0, at_begin), t);
        }
        Ok(t)
    }

    fn guard_id(&mut self, g: Guard) -> usize {
        let next = self.guard_ids.len();
        let id = *self.guard_ids.entry(g).or_insert(next);
        if id == self.looks.len() {
            self.looks.push(None);
        }
        id
    }

    pub(crate) fn begin_input(&mut self) {
        self.looks.iter_mut().for_each(|l| *l = None);
    }

    fn look_set(
        &mut self,
        b: &mut RegexBuilder,
        g: Guard,
        input: &[u8],
    ) -> Result<Vec<bool>, Error> {
        let (plain, fwd) = match g {
            Guard::Ahead(body) => (b.mk_concat(body, NodeId::TS), false),
            Guard::Behind(bare) => (b.mk_concat(NodeId::TS, bare.left(b)), true),
            _ => return Err(Error::InternalError("tagder: look_set on a pure guard")),
        };
        if input.is_empty() {
            return Ok(vec![b
                .nullability_emptystring(plain)
                .has(Nullability::EMPTYSTRING)]);
        }
        let node = if fwd {
            plain
        } else {
            b.reverse(plain).map_err(Error::Algebra)?
        };
        let ldfa = match self.ldfas.entry(node) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(if fwd {
                LDFA::new_fwd(b, node, self.max_cap)?
            } else {
                LDFA::new_rev(b, node, self.max_cap)?
            }),
        };
        self.nulls.clear();
        if fwd {
            ldfa.scan_fwd_all_nulls_to(b, 0, input.len(), input, &mut self.nulls)?;
        } else {
            ldfa.scan_rev_all_nulls_from(b, input.len(), input, &mut self.nulls)?;
        }
        let mut set = vec![false; input.len() + 1];
        for &k in &self.nulls {
            set[k] = true;
        }
        Ok(set)
    }

    fn guard_mask(
        &mut self,
        b: &mut RegexBuilder,
        s: u32,
        pos: usize,
        input: &[u8],
    ) -> Result<u64, Error> {
        let mut mask = 0u64;
        for i in 0..self.states[s as usize].guards.len() {
            let g = self.states[s as usize].guards[i];
            let held = match g {
                Guard::Begin => pos == 0,
                Guard::End => pos == input.len(),
                Guard::Null(n) => b.nullability(n).has(context_at(pos, input.len())),
                Guard::Ahead(_) | Guard::Behind(_) => {
                    let gid = self.states[s as usize].gids[i];
                    if self.looks[gid].is_none() {
                        self.looks[gid] = Some(self.look_set(b, g, input)?);
                    }
                    self.looks[gid].as_ref().is_some_and(|v| v[pos])
                }
            };
            if held {
                mask |= 1 << i;
            }
        }
        Ok(mask)
    }

    fn finish(&mut self, runs: &[usize], shorter: &[usize]) {
        let nt = self.nt;
        let mut r = std::mem::take(&mut self.out);
        resolve_flat(&self.forgive, runs, nt, &mut r);
        for s in shorter.chunks_exact(nt).rev() {
            if !self.forgive.compatible(&r, s) {
                continue;
            }
            let lim = self.forgive.limit(&r, s);
            for g in 1..=self.num_groups {
                if self.forgive.pos[2 * g + 1] < lim
                    && r[2 * g] == UNSET
                    && r[2 * g + 1] == UNSET
                    && !self.no_fill.contains(&g)
                {
                    r[2 * g] = s[2 * g];
                    r[2 * g + 1] = s[2 * g + 1];
                }
            }
        }
        self.out = r;
    }

    pub(crate) fn run(
        &mut self,
        b: &mut RegexBuilder,
        input: &[u8],
        begin: usize,
        end: usize,
    ) -> Result<bool, Error> {
        let mut bufs = self.bufs.take().unwrap_or_default();
        let res = self.run_with(b, input, begin, end, &mut bufs);
        self.bufs = Some(bufs);
        res
    }

    fn run_with(
        &mut self,
        b: &mut RegexBuilder,
        input: &[u8],
        begin: usize,
        end: usize,
        bufs: &mut Bufs,
    ) -> Result<bool, Error> {
        let nt = self.nt;
        let mut s = self.initial(b)?;
        let Bufs {
            regs,
            next_regs,
            shorter,
            scratch,
            acc,
        } = bufs;
        regs.clear();
        regs.resize(nt, UNSET);
        shorter.clear();
        let mut pos = begin;
        while pos < end {
            if pos != 0 {
                let (np, ns) = run_simple(
                    &self.fast,
                    &self.op_seqs,
                    input,
                    pos,
                    end,
                    s,
                    &mut regs[..nt],
                );
                if np != pos {
                    regs.truncate(nt);
                    (pos, s) = (np, ns);
                    if pos == end {
                        break;
                    }
                }
            }
            let byte = input[pos];
            let e = if pos != 0 {
                self.fast[s as usize * 256 + byte as usize]
            } else {
                NO_TRANS
            };
            let ti = if e != NO_TRANS {
                e & !GENERAL
            } else {
                let ctx = context_at(pos, input.len());
                let mask = self.guard_mask(b, s, pos, input)?;
                self.trans(b, s, mask, ctx, byte, pos == 0)?
            } as usize;
            let h = self.hot[ti];
            if !h.general {
                regs.truncate(nt);
                for &op in &self.op_seqs[h.seq as usize] {
                    regs[(op & !CLEAR) as usize] = if op & CLEAR == 0 { pos } else { UNSET };
                }
                s = h.next;
                pos += 1;
                continue;
            }
            let tr = &self.transes[ti];
            if self.needs_shorter && !tr.accept.is_empty() {
                materialize(&tr.accept, regs, nt, pos, scratch);
                resolve_flat(&self.forgive, scratch, nt, acc);
                shorter.extend_from_slice(acc);
            }
            if tr.next == DEAD {
                return Ok(false);
            }
            if tr.in_place {
                for (i, p) in tr.progs.iter().enumerate() {
                    if p.src as usize != i {
                        regs.copy_within(p.src as usize * nt..(p.src as usize + 1) * nt, i * nt);
                    }
                    for &(t, set) in &p.ops {
                        regs[i * nt + t as usize] = if set { pos } else { UNSET };
                    }
                }
                regs.truncate(tr.progs.len() * nt);
            } else {
                materialize(&tr.progs, regs, nt, pos, next_regs);
                std::mem::swap(regs, next_regs);
            }
            s = tr.next;
            pos += 1;
        }
        let ctx = context_at(end, input.len());
        let mask = self.guard_mask(b, s, end, input)?;
        let ai = self.accept_progs(b, s, mask, ctx)?;
        let progs = &self.accept_sets[ai];
        if progs.is_empty() {
            return Ok(false);
        }
        if shorter.is_empty() && progs.len() == 1 {
            let p = &progs[0];
            if p.src != 0 {
                regs.copy_within(p.src as usize * nt..(p.src as usize + 1) * nt, 0);
            }
            regs.truncate(nt);
            for &(t, set) in &p.ops {
                regs[t as usize] = if set { end } else { UNSET };
            }
            std::mem::swap(&mut self.out, regs);
            return Ok(true);
        }
        materialize(progs, regs, nt, end, scratch);
        self.finish(scratch, shorter);
        Ok(true)
    }
}

fn run_simple(
    fast: &[u32],
    op_seqs: &[Vec<u8>],
    input: &[u8],
    mut pos: usize,
    end: usize,
    mut s: u32,
    regs: &mut [usize],
) -> (usize, u32) {
    while pos < end {
        let e = fast[(s as usize) << 8 | input[pos] as usize];
        if e >= GENERAL {
            break;
        }
        let seq = (e >> 16) as usize;
        if seq != 0 {
            for &op in &op_seqs[seq] {
                regs[(op & !CLEAR) as usize] = if op & CLEAR == 0 { pos } else { UNSET };
            }
        }
        s = e & 0xFFFF;
        pos += 1;
    }
    (pos, s)
}

fn materialize(progs: &[Prog], regs: &[usize], nt: usize, pos: usize, out: &mut Vec<usize>) {
    out.clear();
    for p in progs {
        let at = out.len();
        out.extend_from_slice(&regs[p.src as usize * nt..(p.src as usize + 1) * nt]);
        for &(t, set) in &p.ops {
            out[at + t as usize] = if set { pos } else { UNSET };
        }
    }
}
