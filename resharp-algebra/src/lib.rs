//! Boolean algebra and symbolic rewriting engine for resharp regex.
//!
//! Provides regex node construction, symbolic derivatives, nullability analysis,
//! and algebraic simplification via rewrite rules.

#![warn(dead_code)]

pub mod unicode_classes;
pub(crate) mod union_find;
use rustc_hash::FxHashMap;
#[cfg(feature = "reentrant-assert")]
use rustc_hash::FxHashSet;
use solver::{Solver, TSet, TSetId};
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Debug;
use std::fmt::Write;
use std::hash::Hash;
pub use unicode_classes::{neg_class, utf8_char, UnicodeClassCache};

use crate::nulls::{NullState, Nullability, NullsBuilder, NullsId};
pub mod nulls;
pub mod solver;

const IS_EMPTY_LANG_NODE_BUDGET: usize = 10_000;
const IS_EMPTY_LANG_CREATION_BUDGET: u32 = 100_000;
const SIMPLIFY_UNION_SUBSUME_MAX: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResharpError {
    AnchorLimit,
    StateSpaceExplosion,
    UnsupportedPattern,
}

impl std::fmt::Display for ResharpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResharpError::AnchorLimit => write!(f, "lookaround context too large (anchor limit exceeded)"),
            ResharpError::StateSpaceExplosion => {
                write!(f, "pattern needs too many DFA states (state space explosion)")
            }
            ResharpError::UnsupportedPattern => write!(
                f,
                "unsupported pattern: lookaround, `\\b`, `^`/`$` or capture in an unsupported position (e.g. inside `~(...)` or `*`)"
            ),
        }
    }
}

impl std::error::Error for ResharpError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinState {
    pub repr: NodeId,
    pub accepting: bool,
    pub accepting_at_end: bool,
    pub edges: Vec<(usize, TSetId)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinDfa {
    pub reachable: usize,
    pub states: Vec<MinState>,
}

impl MinDfa {
    pub fn minimal(&self) -> usize {
        self.states.len()
    }
}

mod id {
    pub const MISSING: u32 = 0;
    pub const BOT: u32 = 1;
    pub const EPS: u32 = 2;
    pub const TOP: u32 = 3;
    pub const TOPSTAR: u32 = 4;
    pub const TOPPLUS: u32 = 5;
    pub const BEGIN: u32 = 6;
    pub const END: u32 = 7;
}

#[derive(Clone, Copy, PartialEq, Hash, Eq, Debug)]
pub(crate) struct MetadataId(u32);
impl MetadataId {
    pub(crate) const MISSING: MetadataId = MetadataId(id::MISSING);
}

#[derive(Clone, Copy, PartialEq, Hash, Eq, PartialOrd, Ord, Default)]
#[cfg_attr(feature = "serialize", derive(serde::Serialize, serde::Deserialize))]
pub struct NodeId(pub u32);
impl NodeId {
    pub const MISSING: NodeId = NodeId(id::MISSING);
    pub const BOT: NodeId = NodeId(id::BOT);
    pub const EPS: NodeId = NodeId(id::EPS);
    pub const TOP: NodeId = NodeId(id::TOP);
    pub const TS: NodeId = NodeId(id::TOPSTAR);
    pub const TOPPLUS: NodeId = NodeId(id::TOPPLUS);
    pub const BEGIN: NodeId = NodeId(id::BEGIN);
    pub const END: NodeId = NodeId(id::END);

    #[inline]
    pub fn as_u32(self) -> u32 {
        self.0
    }

    #[inline]
    pub fn from_u32(v: u32) -> NodeId {
        NodeId(v)
    }
}
impl Debug for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let num = &self.0;
        f.write_str(format!("{num}").as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Hash, Eq, Debug, PartialOrd, Ord)]
pub struct TRegexId(u32);
impl TRegexId {
    pub const MISSING: TRegexId = TRegexId(id::MISSING);
    pub const EPS: TRegexId = TRegexId(id::EPS);
    pub const BOT: TRegexId = TRegexId(id::BOT);
    pub const TOP: TRegexId = TRegexId(id::TOP);
    pub const TOPSTAR: TRegexId = TRegexId(id::TOPSTAR);
}

#[derive(Eq, Hash, PartialEq, Clone, Copy, Debug)]
pub(crate) struct MetaFlags(u16);
impl MetaFlags {
    const NULL_MASK: u16 = 0b111;

    pub(crate) const ZERO: MetaFlags = MetaFlags(0);
    pub(crate) const INFINITE_LENGTH: MetaFlags = MetaFlags(1 << 3);
    pub(crate) const CONTAINS_INTER: MetaFlags = MetaFlags(1 << 4);
    pub(crate) const CONTAINS_ANCHORS: MetaFlags = MetaFlags(1 << 5);
    pub(crate) const CONTAINS_LOOKBEHIND: MetaFlags = MetaFlags(1 << 6);
    pub(crate) const CONTAINS_LOOKAHEAD: MetaFlags = MetaFlags(1 << 7);
    pub(crate) const CONTAINS_TAGS: MetaFlags = MetaFlags(1 << 8);

    #[inline]
    pub(crate) fn nullability(self) -> Nullability {
        Nullability((self.0 & Self::NULL_MASK) as u8)
    }

    #[inline]
    pub(crate) const fn with_nullability(n: Nullability, flags: MetaFlags) -> MetaFlags {
        MetaFlags((flags.0 & !Self::NULL_MASK) | n.0 as u16)
    }

    #[inline]
    pub(crate) fn has(self, flag: MetaFlags) -> bool {
        self.0 & flag.0 != 0
    }
    #[inline]
    const fn and(self, other: MetaFlags) -> MetaFlags {
        MetaFlags(self.0 & other.0)
    }
    #[inline]
    const fn or(self, other: MetaFlags) -> MetaFlags {
        MetaFlags(self.0 | other.0)
    }

    pub(crate) fn contains_inter(self) -> bool {
        self.has(MetaFlags::CONTAINS_INTER)
    }

    pub(crate) fn contains_tags(self) -> bool {
        self.has(MetaFlags::CONTAINS_TAGS)
    }

    pub(crate) fn all_contains_flags(self) -> MetaFlags {
        self.and(
            MetaFlags::CONTAINS_ANCHORS
                .or(MetaFlags::CONTAINS_INTER)
                .or(MetaFlags::CONTAINS_LOOKBEHIND)
                .or(MetaFlags::CONTAINS_LOOKAHEAD)
                .or(MetaFlags::CONTAINS_TAGS),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Kind {
    #[default]
    Pred,
    Star,
    Begin,
    End,
    Concat,
    Union,
    Compl,
    Lookbehind,
    Lookahead,
    Inter,
    Ordered,
    Tag,
}

#[derive(Clone, Copy)]
struct NodeLen {
    mml_min: u32,
    mml_max: u32,
    es_null: Nullability,
}

impl Default for NodeLen {
    fn default() -> Self {
        NodeLen {
            mml_min: 0,
            mml_max: 0,
            es_null: Nullability::NEVER,
        }
    }
}

#[derive(Eq, Hash, PartialEq, Clone)]
struct Metadata {
    flags: MetaFlags,
    nulls: NullsId,
}

#[derive(Clone)]
struct MetadataBuilder {
    num_created: u32,
    solver: Solver,
    nb: NullsBuilder,
    index: FxHashMap<Metadata, MetadataId>,
    pub array: Vec<Metadata>,
}

impl MetadataBuilder {
    fn new() -> MetadataBuilder {
        Self {
            index: FxHashMap::default(),
            array: vec![Metadata {
                flags: MetaFlags::ZERO,
                nulls: NullsId::EMPTY,
            }],
            solver: Solver::new(),
            num_created: 0,
            nb: NullsBuilder::new(),
        }
    }

    fn init(&mut self, inst: Metadata) -> MetadataId {
        self.num_created += 1;
        let new_id = MetadataId(self.num_created);
        self.index.insert(inst.clone(), new_id);
        self.array.push(inst);
        new_id
    }

    fn get_meta_id(&mut self, inst: Metadata) -> MetadataId {
        match self.index.get(&inst) {
            Some(&id) => id,
            None => self.init(inst),
        }
    }

    fn get_meta_ref(&mut self, inst: MetadataId) -> &Metadata {
        &self.array[inst.0 as usize]
    }

    fn get_contains(&self, setflags: MetaFlags) -> MetaFlags {
        setflags.all_contains_flags()
    }

    fn flags_star(&self, body: MetadataId, body_id: NodeId) -> MetaFlags {
        let left = &self.array[body.0 as usize].flags;
        let contains = self.get_contains(*left);
        // BOT* = EPS (empty string only), not infinite
        let inf = if body_id == NodeId::BOT {
            MetaFlags::ZERO
        } else {
            MetaFlags::INFINITE_LENGTH
        };
        MetaFlags::with_nullability(Nullability::ALWAYS, contains.or(inf))
    }

    fn flags_compl(&self, left_id: MetadataId) -> MetaFlags {
        let left = &self.array[left_id.0 as usize].flags;
        let null = left.nullability().not().and(Nullability::ALWAYS);
        let contains = self.get_contains(*left);
        MetaFlags::with_nullability(
            null,
            contains
                .or(MetaFlags::CONTAINS_INTER)
                .or(MetaFlags::INFINITE_LENGTH),
        )
    }

    fn flags_concat(&self, left_id: MetadataId, right_id: MetadataId) -> MetaFlags {
        let left = &self.array[left_id.0 as usize].flags;
        let right = &self.array[right_id.0 as usize].flags;
        let null = left.nullability().and(right.nullability());
        let contains = self.get_contains(left.or(*right));
        let len = (left.or(*right)).and(MetaFlags::INFINITE_LENGTH);
        MetaFlags::with_nullability(null, contains.or(len))
    }

    fn flags_inter(&self, left_id: MetadataId, right_id: MetadataId) -> MetaFlags {
        let left = &self.array[left_id.0 as usize].flags;
        let right = &self.array[right_id.0 as usize].flags;
        let null = left.nullability().and(right.nullability());
        let contains = self
            .get_contains(left.or(*right))
            .or(MetaFlags::CONTAINS_INTER);
        let len = (left.and(*right)).and(MetaFlags::INFINITE_LENGTH);
        MetaFlags::with_nullability(null, contains.or(len))
    }

    fn flags_union(&self, left_id: MetadataId, right_id: MetadataId) -> MetaFlags {
        let left = &self.array[left_id.0 as usize].flags;
        let right = &self.array[right_id.0 as usize].flags;
        let null = left.nullability().or(right.nullability());
        let contains = self.get_contains(left.or(*right));
        let len = (left.or(*right)).and(MetaFlags::INFINITE_LENGTH);
        MetaFlags::with_nullability(null, contains.or(len))
    }
}

#[derive(Eq, Hash, PartialEq, Clone, Debug, Default)]
pub struct NodeKey {
    pub(crate) kind: Kind,
    pub(crate) left: NodeId,
    pub(crate) right: NodeId,
    pub(crate) extra: u32,
}

#[derive(Eq, Hash, PartialEq, Clone, Debug)]
pub enum TRegex<TSet> {
    Leaf(NodeId),
    ITE(TSet, TRegexId, TRegexId),
}

#[derive(Eq, Hash, PartialEq, Clone, Copy)]
pub(crate) struct NodeFlags(u8);
impl NodeFlags {
    pub(crate) const ZERO: NodeFlags = NodeFlags(0);
    pub(crate) const IS_CHECKED: NodeFlags = NodeFlags(1);
    pub(crate) const IS_EMPTY: NodeFlags = NodeFlags(1 << 1);

    fn is_checked(self) -> bool {
        self.0 >= NodeFlags::IS_CHECKED.0
    }
    fn is_empty(self) -> bool {
        self.0 & NodeFlags::IS_EMPTY.0 == NodeFlags::IS_EMPTY.0
    }
}

#[derive(Eq, Hash, PartialEq, Clone, Copy)]
pub(crate) struct BuilderFlags(u8);
impl BuilderFlags {
    pub(crate) const ZERO: BuilderFlags = BuilderFlags(0);
    pub(crate) const SUBSUME: BuilderFlags = BuilderFlags(1);
}

#[derive(Clone, Default)]
struct DerAnalysis {
    written: Vec<(NodeId, Nullability)>,
    violated: bool,
    nodes_start: usize,
    node_limit: usize,
}

#[derive(Clone)]
pub struct RegexBuilder {
    mb: MetadataBuilder,
    temp_vec: Vec<NodeId>,
    num_created: u32,
    index: FxHashMap<NodeKey, NodeId>,
    array: Vec<NodeKey>,
    metadata: Vec<MetadataId>,
    reversed: Vec<NodeId>,
    cache_empty: FxHashMap<NodeId, NodeFlags>,
    lengths: Vec<NodeLen>,
    tr_cache: FxHashMap<TRegex<TSetId>, TRegexId>,
    tr_array: Vec<TRegex<TSetId>>,
    tr_der_center: Vec<TRegexId>,
    tr_der_begin: Vec<TRegexId>,
    flags: BuilderFlags,
    /// maximum lookahead context distance before returning `AnchorLimit`.
    pub lookahead_context_max: u32,
    /// maximum total nodes before matcher construction returns `NodeCapacityExceeded`.
    pub max_node_capacity: usize,
    der_analysis: Option<DerAnalysis>,
    mk_binary_memo: FxHashMap<(TRegexId, TRegexId), (u32, TRegexId)>,
    mk_binary_epoch: u32,
    run_suffix_memo: FxHashMap<(NodeId, NodeId), Vec<NodeId>>,
    clean_cache: FxHashMap<(TSet, TRegexId), TRegexId>,
    union_terms_cache: FxHashMap<(TSetId, Vec<TRegexId>), TRegexId>,
    #[cfg(feature = "reentrant-assert")]
    rw_active: FxHashSet<(Kind, NodeId, NodeId)>,
    hit_unsupported_lb_fusion: bool,
    building_reverse_depth: u32,
    final_ts_depth: u32,
    merged_optional_prefix_heads: FxHashSet<NodeId>,
    nsub_stamp: Vec<u32>,
    nsub_epoch: u32,
    nsub_stack: Vec<NodeId>,
}

impl NodeId {
    fn is_missing(&self) -> bool {
        *self == NodeId::MISSING
    }
    fn is_eps(&self) -> bool {
        *self == NodeId::EPS
    }
    #[inline]
    fn flags_contains(self, b: &RegexBuilder) -> MetaFlags {
        b.get_flags_contains(self)
    }
    pub(crate) fn has_concat_tail(self, b: &RegexBuilder, tail: NodeId) -> bool {
        if self == tail {
            true
        } else if self.is_kind(b, Kind::Concat) {
            self.right(b).has_concat_tail(b, tail)
        } else {
            false
        }
    }
    fn missing_to_eps(&self) -> NodeId {
        if *self == NodeId::MISSING {
            NodeId::EPS
        } else {
            *self
        }
    }

    #[inline]
    fn kind(self, b: &RegexBuilder) -> Kind {
        b.get_kind(self)
    }
    #[inline]
    fn is_kind(self, b: &RegexBuilder, k: Kind) -> bool {
        b.get_kind(self) == k
    }
    #[inline]
    pub fn nullability(self, b: &RegexBuilder) -> Nullability {
        b.nullability(self)
    }

    #[inline]
    pub fn is_center_nullable(self, b: &RegexBuilder) -> bool {
        b.nullability(self).and(Nullability::CENTER) != Nullability::NEVER
    }
    #[inline]
    pub fn is_begin_nullable(self, b: &RegexBuilder) -> bool {
        b.nullability(self).has(Nullability::BEGIN)
    }
    #[inline]
    pub fn left(self, b: &RegexBuilder) -> NodeId {
        b.get_left(self)
    }

    #[inline]
    pub fn right(self, b: &RegexBuilder) -> NodeId {
        b.get_right(self)
    }

    #[inline]
    pub fn lookahead_tail(self, b: &RegexBuilder) -> NodeId {
        debug_assert!(self.is_lookahead(b));
        self.right(b)
    }

    #[inline]
    fn der(self, b: &mut RegexBuilder, mask: Nullability) -> Result<TRegexId, ResharpError> {
        b.der(self, mask)
    }

    #[inline]
    fn extra(self, b: &RegexBuilder) -> u32 {
        b.get_extra(self)
    }

    #[inline]
    pub fn is_pred(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Pred
    }

    #[inline]
    pub fn pred_tset(self, b: &RegexBuilder) -> TSetId {
        debug_assert!(self.is_pred(b));
        TSetId(b.get_extra(self))
    }
    #[inline]
    pub fn is_star(self, b: &RegexBuilder) -> bool {
        if NodeId::EPS == self {
            return false;
        }
        b.get_kind(self) == Kind::Star
    }

    pub fn contains_lookbehind(self, b: &RegexBuilder) -> bool {
        b.get_meta_flags(self).has(MetaFlags::CONTAINS_LOOKBEHIND)
    }

    pub fn contains_lookahead(self, b: &RegexBuilder) -> bool {
        b.get_meta_flags(self).has(MetaFlags::CONTAINS_LOOKAHEAD)
    }

    pub fn contains_lookaround(self, b: &RegexBuilder) -> bool {
        b.get_meta_flags(self)
            .has(MetaFlags::CONTAINS_LOOKBEHIND.or(MetaFlags::CONTAINS_LOOKAHEAD))
    }

    pub fn contains_tags(self, b: &RegexBuilder) -> bool {
        b.get_meta_flags(self).contains_tags()
    }

    #[inline]
    pub fn is_inter(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Inter
    }

    #[inline]
    pub fn is_compl(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Compl
    }

    #[inline]
    pub(crate) fn is_plus(self, b: &RegexBuilder) -> bool {
        if self.is_concat(b) {
            let r = self.right(b);
            return r.is_star(b) && r.left(b) == self.left(b);
        }
        false
    }

    #[inline]
    fn is_begin(self) -> bool {
        self == NodeId::BEGIN
    }

    #[inline]
    fn is_end(self) -> bool {
        self == NodeId::END
    }

    #[inline]
    pub fn is_union(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Union
    }

    #[inline]
    pub fn is_concat(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Concat
    }

    #[inline]
    pub fn is_lookahead(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Lookahead
    }

    #[inline]
    pub fn is_lookbehind(self, b: &RegexBuilder) -> bool {
        b.get_kind(self) == Kind::Lookbehind
    }

    #[inline]
    pub fn is_pure_lookahead(self, b: &RegexBuilder) -> bool {
        self.is_lookahead(b) && b.get_lookahead_tail(self) == NodeId::MISSING
    }

    #[inline]
    pub fn is_pure_lookbehind(self, b: &RegexBuilder) -> bool {
        self.is_lookbehind(b) && b.get_lookbehind_prev(self) == NodeId::MISSING
    }

    #[inline]
    fn is_opt_v(self, b: &RegexBuilder) -> Option<NodeId> {
        if b.get_kind(self) == Kind::Union && b.get_left(self).is_eps() {
            Some(b.get_right(self))
        } else {
            None
        }
    }

    #[inline]
    fn is_compl_plus_end(self, b: &RegexBuilder) -> bool {
        if self.is_concat(b) {
            let left = self.left(b);
            let right = self.right(b);
            if left.is_kind(b, Kind::Compl) && left.left(b) == NodeId::TOPPLUS {
                return right == NodeId::END;
            }
        }
        false
    }

    #[inline]
    #[allow(dead_code)]
    fn is_ts(self) -> bool {
        NodeId::TS == self
    }

    #[inline]
    fn is_pred_star(self, b: &RegexBuilder) -> Option<NodeId> {
        if NodeId::EPS == self {
            return None;
        }
        if self.is_star(b) && self.left(b).is_pred(b) {
            Some(self.left(b))
        } else {
            None
        }
    }

    #[inline]
    fn is_contains(self, b: &RegexBuilder) -> Option<NodeId> {
        if self.is_concat(b) && self.left(b) == NodeId::TS {
            let middle = self.right(b);
            if middle.kind(b) == Kind::Concat && middle.right(b) == NodeId::TS {
                return Some(middle.left(b));
            }
        }
        None
    }

    #[inline]
    pub(crate) fn iter_union(
        self,
        b: &mut RegexBuilder,
        f: &mut impl FnMut(&mut RegexBuilder, NodeId),
    ) {
        let mut curr: NodeId = self;
        while curr.kind(b) == Kind::Union {
            f(b, curr.left(b));
            curr = curr.right(b);
        }
        f(b, curr);
    }

    #[inline]
    pub(crate) fn iter_inter(
        self,
        b: &mut RegexBuilder,
        f: &mut impl FnMut(&mut RegexBuilder, NodeId),
    ) {
        let mut curr: NodeId = self;
        while curr.kind(b) == Kind::Inter {
            f(b, curr.left(b));
            curr = curr.right(b);
        }
        f(b, curr);
    }

    #[inline]
    pub fn iter_union_while(
        self,
        b: &mut RegexBuilder,
        f: &mut impl FnMut(&mut RegexBuilder, NodeId) -> bool,
    ) {
        let mut curr: NodeId = self;
        let mut continue_loop = true;
        while continue_loop && curr.kind(b) == Kind::Union {
            continue_loop = f(b, curr.left(b));
            curr = curr.right(b);
        }
        if continue_loop {
            f(b, curr);
        }
    }

    #[inline]
    pub(crate) fn any_inter_component(
        self,
        b: &RegexBuilder,
        mut f: impl FnMut(NodeId) -> bool,
    ) -> bool {
        debug_assert!(self.kind(b) == Kind::Inter);
        let mut cur = self;
        while cur.kind(b) == Kind::Inter {
            if f(cur.left(b)) {
                return true;
            }
            cur = cur.right(b);
        }
        f(cur)
    }

    #[inline]
    pub(crate) fn any_union_component(
        self,
        b: &RegexBuilder,
        mut f: impl FnMut(NodeId) -> bool,
    ) -> bool {
        let mut cur = self;
        while cur.kind(b) == Kind::Union {
            if f(cur.left(b)) {
                return true;
            }
            cur = cur.right(b);
        }
        f(cur)
    }
}

impl Default for RegexBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct ElimTerm {
    pre: NodeId,
    body: NodeId,
    post: NodeId,
    opaque: bool,
}

impl RegexBuilder {
    pub fn new() -> RegexBuilder {
        let mut inst = Self {
            mb: MetadataBuilder::new(),
            array: Vec::new(),
            index: FxHashMap::default(),
            cache_empty: FxHashMap::default(),
            lengths: vec![NodeLen::default()],
            tr_array: Vec::new(),
            tr_cache: FxHashMap::default(),
            flags: BuilderFlags::ZERO,
            lookahead_context_max: 800,
            max_node_capacity: usize::MAX,
            num_created: 0,
            metadata: Vec::new(),
            reversed: Vec::new(),
            tr_der_center: Vec::new(),
            tr_der_begin: Vec::new(),
            der_analysis: None,
            temp_vec: Vec::new(),
            nsub_stamp: Vec::new(),
            nsub_epoch: 0,
            nsub_stack: Vec::new(),
            mk_binary_memo: FxHashMap::default(),
            mk_binary_epoch: 0,
            run_suffix_memo: FxHashMap::default(),
            clean_cache: FxHashMap::default(),
            union_terms_cache: FxHashMap::default(),
            #[cfg(feature = "reentrant-assert")]
            rw_active: FxHashSet::default(),
            hit_unsupported_lb_fusion: false,
            building_reverse_depth: 0,
            final_ts_depth: 0,
            merged_optional_prefix_heads: FxHashSet::default(),
        };
        inst.array.push(NodeKey::default());
        inst.mk_pred(TSetId::EMPTY);
        inst.mk_star(NodeId::BOT);
        inst.mk_pred(TSetId::FULL);
        inst.mk_star(NodeId::TOP);
        let top_plus_id = inst.mk_plus(NodeId::TOP);
        inst.mk_unset(Kind::Begin);
        inst.mk_unset(Kind::End);
        debug_assert!(top_plus_id == NodeId::TOPPLUS);

        inst.tr_array.push(TRegex::Leaf(NodeId::MISSING));
        inst.mk_leaf(NodeId::BOT);
        inst.mk_leaf(NodeId::EPS);
        inst.mk_leaf(NodeId::TOP);
        inst.mk_leaf(NodeId::TS);

        inst.flags = BuilderFlags::SUBSUME;
        inst
    }

    #[inline]
    pub fn solver_ref(&self) -> &Solver {
        &self.mb.solver
    }

    #[inline]
    pub fn solver(&mut self) -> &mut Solver {
        &mut self.mb.solver
    }

    fn tr_init(&mut self, inst: TRegex<TSetId>) -> TRegexId {
        let new_id = TRegexId(self.tr_cache.len() as u32 + 1);
        self.tr_cache.insert(inst.clone(), new_id);
        self.tr_array.push(inst);
        new_id
    }

    fn get_tregex_id(&mut self, inst: TRegex<TSetId>) -> TRegexId {
        match self.tr_cache.get(&inst) {
            Some(&id) => id,
            None => self.tr_init(inst),
        }
    }

    pub fn get_tregex(&self, inst: TRegexId) -> &TRegex<TSetId> {
        &self.tr_array[inst.0 as usize]
    }

    pub(crate) fn mk_leaf(&mut self, node_id: NodeId) -> TRegexId {
        let term = TRegex::<TSetId>::Leaf(node_id);
        self.get_tregex_id(term)
    }

    fn mk_ite(&mut self, cond: TSetId, _then: TRegexId, _else: TRegexId) -> TRegexId {
        let tmp_inst = TRegex::ITE(cond, _then, _else);
        if let Some(cached) = self.tr_cache.get(&tmp_inst) {
            return *cached;
        }
        if _then == _else {
            return _then;
        }
        if self.solver().is_full_id(cond) {
            return _then;
        }
        if self.solver().is_empty_id(cond) {
            return _else;
        }
        let _clean_then = match self.tr_array[_then.0 as usize] {
            TRegex::Leaf(_) => _then,
            _ => self.clean(cond, _then),
        };
        let notcond = self.solver().not_id(cond);
        let _clean_else = match self.tr_array[_else.0 as usize] {
            TRegex::Leaf(_) => _else,
            _ => self.clean(notcond, _else),
        };

        if _clean_then == _clean_else {
            return _clean_then;
        }
        // attempt left side flattening: ITE(.,ITE(a,ε,⊥),⊥) -> ITE(a,ε,⊥)
        match self.get_tregex(_clean_then) {
            TRegex::ITE(leftcond, _inner_then, leftg) if *leftg == _clean_else => {
                let _cond_then = *leftcond;
                let new_then = *_inner_then;
                let sand = self.solver().and_id(cond, _cond_then);
                return self.mk_ite(sand, new_then, _clean_else);
            }
            _ => {}
        }
        // attempt right side flattening:
        match self.get_tregex(_clean_else) {
            // ITE(a,ε,ITE(b,ε,⊥)) -> ITE([ab],ε,⊥)
            TRegex::ITE(_c2, _t2, _e2) if *_t2 == _clean_then => {
                let e2clone = *_e2;
                let new_cond = self.mb.solver.or_id(cond, *_c2);
                return self.mk_ite(new_cond, _clean_then, e2clone);
            }
            _ => {}
        }

        if _clean_then == TRegexId::BOT {
            let flip_cond = self.solver().not_id(cond);
            let cleaned_id = self.get_tregex_id(TRegex::ITE(flip_cond, _clean_else, _clean_then));
            return cleaned_id;
        }

        self.get_tregex_id(TRegex::ITE(cond, _clean_then, _clean_else))
    }

    fn clean(&mut self, beta: TSetId, tterm: TRegexId) -> TRegexId {
        let beta = self.mb.solver.get_set(beta);
        self.clean_set(beta, tterm)
    }

    fn clean_set(&mut self, beta: TSet, tterm: TRegexId) -> TRegexId {
        let TRegex::ITE(alpha_id, _then_id, _else_id) = self.tr_array[tterm.0 as usize] else {
            return tterm;
        };
        let alpha = self.mb.solver.get_set(alpha_id);
        if (0..4).all(|i| beta[i] & alpha[i] == 0) {
            return self.clean_set(beta, _else_id);
        }
        if (0..4).all(|i| beta[i] & !alpha[i] == 0) {
            return self.clean_set(beta, _then_id);
        }
        let branching = matches!(self.tr_array[_then_id.0 as usize], TRegex::ITE(..))
            && matches!(self.tr_array[_else_id.0 as usize], TRegex::ITE(..));
        if branching {
            if let Some(&cached) = self.clean_cache.get(&(beta, tterm)) {
                return cached;
            }
        }
        let new_then = self.clean_set(beta & alpha, _then_id);
        let new_else = self.clean_set(beta & !alpha, _else_id);
        let result = if new_then == _then_id && new_else == _else_id {
            tterm
        } else {
            self.mk_ite(alpha_id, new_then, new_else)
        };
        if branching {
            self.clean_cache.insert((beta, tterm), result);
        }
        result
    }

    fn mk_unary(
        &mut self,
        term: TRegexId,
        apply: &mut impl FnMut(&mut RegexBuilder, NodeId) -> NodeId,
    ) -> TRegexId {
        match self.tr_array[term.0 as usize] {
            TRegex::Leaf(node_id) => {
                let applied = apply(self, node_id);
                self.mk_leaf(applied)
            }
            TRegex::ITE(c1, _then, _else) => {
                let _then1 = self.mk_unary(_then, apply);
                let _else1 = self.mk_unary(_else, apply);
                self.mk_ite(c1, _then1, _else1)
            }
        }
    }

    fn mk_binary_result(
        &mut self,
        left: TRegexId,
        right: TRegexId,
        apply: &mut impl FnMut(&mut RegexBuilder, NodeId, NodeId) -> Result<NodeId, ResharpError>,
    ) -> Result<TRegexId, ResharpError> {
        match self.tr_array[left.0 as usize] {
            TRegex::Leaf(left_node_id) => match self.tr_array[right.0 as usize] {
                TRegex::Leaf(right_node_id) => {
                    let applied = apply(self, left_node_id, right_node_id)?;
                    Ok(self.mk_leaf(applied))
                }
                TRegex::ITE(c2, _then, _else) => {
                    let then2 = self.mk_binary_result(left, _then, apply)?;
                    let else2 = self.mk_binary_result(left, _else, apply)?;
                    Ok(self.mk_ite(c2, then2, else2))
                }
            },
            TRegex::ITE(c1, _then1, _else1) => match self.tr_array[right.0 as usize] {
                TRegex::Leaf(_) => {
                    let then2 = self.mk_binary_result(_then1, right, apply)?;
                    let else2 = self.mk_binary_result(_else1, right, apply)?;
                    Ok(self.mk_ite(c1, then2, else2))
                }
                TRegex::ITE(c2, _then2, _else2) => {
                    if c1 == c2 {
                        let _then = self.mk_binary_result(_then1, _then2, apply)?;
                        let _else = self.mk_binary_result(_else1, _else2, apply)?;
                        return Ok(self.mk_ite(c1, _then, _else));
                    }
                    if c1.0 > c2.0 {
                        let _then = self.mk_binary_result(_then1, right, apply)?;
                        let _else = self.mk_binary_result(_else1, right, apply)?;
                        Ok(self.mk_ite(c1, _then, _else))
                    } else {
                        let _then = self.mk_binary_result(left, _then2, apply)?;
                        let _else = self.mk_binary_result(left, _else2, apply)?;
                        Ok(self.mk_ite(c2, _then, _else))
                    }
                }
            },
        }
    }

    fn union_terms(&mut self, terms: Vec<TRegexId>, beta: TSetId) -> TRegexId {
        let mut terms: Vec<TRegexId> = terms
            .into_iter()
            .map(|mut t| {
                if beta != TSetId::FULL {
                    while let TRegex::ITE(c, a, b) = self.tr_array[t.0 as usize] {
                        if self.mb.solver.unsat_id(beta, c) {
                            t = b;
                        } else if self.mb.solver.contains_id(c, beta) {
                            t = a;
                        } else {
                            break;
                        }
                    }
                }
                t
            })
            .collect();
        terms.sort();
        terms.dedup();
        if terms.len() == 1 {
            return terms[0];
        }
        let key = (beta, terms);
        if let Some(&r) = self.union_terms_cache.get(&key) {
            return r;
        }
        let terms = key.1;
        let mut top: Option<TSetId> = None;
        for &t in &terms {
            if let TRegex::ITE(c, _, _) = self.tr_array[t.0 as usize] {
                if top.map_or(true, |x| c.0 > x.0) {
                    top = Some(c);
                }
            }
        }
        let result = match top {
            None => {
                let nodes: Vec<NodeId> = terms
                    .iter()
                    .map(|&t| match self.tr_array[t.0 as usize] {
                        TRegex::Leaf(n) => n,
                        TRegex::ITE(..) => unreachable!(),
                    })
                    .collect();
                let u = self.mk_unions(nodes.into_iter());
                self.mk_leaf(u)
            }
            Some(c) => {
                let mut th = Vec::with_capacity(terms.len());
                let mut el = Vec::with_capacity(terms.len());
                for &t in &terms {
                    match self.tr_array[t.0 as usize] {
                        TRegex::ITE(c2, a, b) if c2 == c => {
                            th.push(a);
                            el.push(b);
                        }
                        _ => {
                            th.push(t);
                            el.push(t);
                        }
                    }
                }
                let nc = self.mb.solver.not_id(c);
                let bt = self.mb.solver.and_id(beta, c);
                let be = self.mb.solver.and_id(beta, nc);
                let t = self.union_terms(th, bt);
                let e = self.union_terms(el, be);
                self.mk_ite(c, t, e)
            }
        };
        self.union_terms_cache.insert((beta, terms), result);
        result
    }

    fn mk_binary(
        &mut self,
        left: TRegexId,
        right: TRegexId,
        apply: &mut impl FnMut(&mut RegexBuilder, NodeId, NodeId) -> NodeId,
    ) -> TRegexId {
        self.mk_binary_epoch = self.mk_binary_epoch.wrapping_add(1);
        if self.mk_binary_epoch == 0 {
            self.mk_binary_memo.clear();
            self.mk_binary_epoch = 1;
        }
        let epoch = self.mk_binary_epoch;
        self.mk_binary_inner(left, right, apply, epoch)
    }

    fn mk_binary_inner(
        &mut self,
        left: TRegexId,
        right: TRegexId,
        apply: &mut impl FnMut(&mut RegexBuilder, NodeId, NodeId) -> NodeId,
        epoch: u32,
    ) -> TRegexId {
        if left == right {
            return self.mk_unary(left, &mut |b, n| apply(b, n, n));
        }
        if let Some(&(_, cached)) = self
            .mk_binary_memo
            .get(&(left, right))
            .filter(|e| e.0 == epoch)
        {
            return cached;
        }
        let result = match self.tr_array[left.0 as usize] {
            TRegex::Leaf(left_node_id) => match self.tr_array[right.0 as usize] {
                TRegex::Leaf(right_node_id) => {
                    let applied = apply(self, left_node_id, right_node_id);
                    self.mk_leaf(applied)
                }
                TRegex::ITE(c2, _then, _else) => {
                    let then2 = self.mk_binary_inner(left, _then, apply, epoch);
                    let else2 = self.mk_binary_inner(left, _else, apply, epoch);
                    self.mk_ite(c2, then2, else2)
                }
            },
            TRegex::ITE(c1, _then1, _else1) => match self.tr_array[right.0 as usize] {
                TRegex::Leaf(_) => {
                    let then2 = self.mk_binary_inner(_then1, right, apply, epoch);
                    let else2 = self.mk_binary_inner(_else1, right, apply, epoch);
                    self.mk_ite(c1, then2, else2)
                }
                TRegex::ITE(c2, _then2, _else2) => {
                    if c1 == c2 {
                        let _then = self.mk_binary_inner(_then1, _then2, apply, epoch);
                        let _else = self.mk_binary_inner(_else1, _else2, apply, epoch);
                        self.mk_ite(c1, _then, _else)
                    } else if c1.0 > c2.0 {
                        let _then = self.mk_binary_inner(_then1, right, apply, epoch);
                        let _else = self.mk_binary_inner(_else1, right, apply, epoch);
                        self.mk_ite(c1, _then, _else)
                    } else {
                        let _then = self.mk_binary_inner(left, _then2, apply, epoch);
                        let _else = self.mk_binary_inner(left, _else2, apply, epoch);
                        self.mk_ite(c2, _then, _else)
                    }
                }
            },
        };
        self.mk_binary_memo.insert((left, right), (epoch, result));
        result
    }

    pub fn get_nulls(
        &mut self,
        pending_rel: u32,
        mask: Nullability,
        acc: &mut BTreeSet<NullState>,
        node_id: NodeId,
    ) {
        debug_assert!(node_id != NodeId::MISSING);
        if !self.is_nullable(node_id, mask) {
            return;
        }
        match self.get_kind(node_id) {
            Kind::Pred | Kind::Tag => {}
            Kind::End => {
                if mask.has(Nullability::END) {
                    acc.insert(NullState::new(mask.and(Nullability::END), pending_rel));
                }
            }
            Kind::Begin => {
                if mask.has(Nullability::BEGIN) {
                    acc.insert(NullState::new(mask.and(Nullability::BEGIN), pending_rel));
                }
            }
            Kind::Concat => {
                let new_mask = self.nullability(node_id).and(mask);
                self.get_nulls(pending_rel, new_mask, acc, node_id.left(self));
                if self.is_nullable(node_id.left(self), mask) {
                    self.get_nulls(pending_rel, new_mask, acc, node_id.right(self));
                }
            }
            Kind::Union => {
                self.get_nulls(pending_rel, mask, acc, node_id.left(self));
                self.get_nulls(pending_rel, mask, acc, node_id.right(self));
            }
            Kind::Inter => {
                let new_mask = self.nullability(node_id).and(mask);
                self.get_nulls(pending_rel, new_mask, acc, node_id.left(self));
                self.get_nulls(pending_rel, new_mask, acc, node_id.right(self));
            }
            Kind::Star => {
                acc.insert(NullState::new(mask, pending_rel));
                self.get_nulls(pending_rel, mask, acc, node_id.left(self));
            }
            Kind::Compl => {
                if !self.is_nullable(node_id.left(self), mask) {
                    acc.insert(NullState::new(mask, 0));
                }
            }
            Kind::Lookbehind => {
                let new_mask = self.nullability(node_id).and(mask);
                self.get_nulls(pending_rel, new_mask, acc, node_id.left(self));
                if node_id.right(self) != NodeId::MISSING {
                    self.get_nulls(pending_rel, new_mask, acc, node_id.right(self));
                }
            }
            Kind::Lookahead => {
                let la_inner = self.get_lookahead_inner(node_id);
                if self.is_nullable(la_inner, mask) {
                    let lo = self.get_lookahead_rel_lo(node_id);
                    let hi = self.get_lookahead_rel(node_id);
                    if hi != u32::MAX {
                        for rel in lo..=hi {
                            self.get_nulls(pending_rel + rel, mask, acc, la_inner);
                        }
                    }
                    let la_tail = self.get_lookahead_tail(node_id);
                    if la_tail != NodeId::MISSING {
                        self.get_nulls(pending_rel, mask, acc, la_tail);
                    }
                }
            }
            Kind::Ordered => {
                let packed = self.get_extra(node_id);
                let best = packed >> 16;
                if best > 0 {
                    acc.insert(NullState::new(mask, pending_rel + best));
                }
            }
        }
    }

    pub fn contains_look(&mut self, node_id: NodeId) -> bool {
        self.get_meta_flags(node_id)
            .has(MetaFlags::CONTAINS_LOOKBEHIND.or(MetaFlags::CONTAINS_LOOKAHEAD))
    }

    pub fn contains_lookbehind(&mut self, node_id: NodeId) -> bool {
        self.get_meta_flags(node_id)
            .has(MetaFlags::CONTAINS_LOOKBEHIND)
    }

    pub fn contains_anchors(&self, node_id: NodeId) -> bool {
        self.get_meta_flags(node_id)
            .has(MetaFlags::CONTAINS_ANCHORS)
    }

    pub fn is_infinite(&self, node_id: NodeId) -> bool {
        self.get_meta_flags(node_id).has(MetaFlags::INFINITE_LENGTH)
    }

    /// max body length over all lookaheads reachable from `node_id`, bounding the
    /// rel an action can produce. 0 if none, `u32::MAX` if any body is unbounded.
    pub fn max_lookahead_body_len(&self, node_id: NodeId) -> u32 {
        let mut visited: FxHashMap<NodeId, ()> = FxHashMap::default();
        let mut stack = vec![node_id];
        let mut best: u32 = 0;
        while let Some(n) = stack.pop() {
            if n == NodeId::MISSING || visited.insert(n, ()).is_some() {
                continue;
            }
            let kind = self.get_kind(n);
            if kind == Kind::Lookahead {
                let mut body = self.get_lookahead_inner(n);
                if body.is_concat(self) && body.right(self) == NodeId::TS {
                    body = body.left(self);
                }
                let (_, mx) = self.get_min_max_length(body);
                if mx > best {
                    best = mx;
                }
            }
            match kind {
                Kind::Pred | Kind::Begin | Kind::End => {}
                Kind::Star | Kind::Compl => stack.push(n.left(self)),
                _ => {
                    stack.push(n.left(self));
                    stack.push(n.right(self));
                }
            }
        }
        best
    }

    pub fn get_min_max_length(&self, node_id: NodeId) -> (u32, u32) {
        let nl = &self.lengths[node_id.0 as usize];
        (nl.mml_min, nl.mml_max)
    }

    #[inline]
    fn mml_of(&self, node_id: NodeId) -> (u32, u32) {
        let nl = &self.lengths[node_id.0 as usize];
        (nl.mml_min, nl.mml_max)
    }

    fn compute_node_len(&self, node_id: NodeId) -> NodeLen {
        let es_null = self.compute_es_null(node_id);
        if node_id == NodeId::EPS {
            return NodeLen {
                mml_min: 0,
                mml_max: 0,
                es_null,
            };
        }
        let kind = self.get_kind(node_id);
        let l = node_id.left(self);
        let r = node_id.right(self);
        let min_of = |n: NodeId| self.lengths[n.0 as usize].mml_min;

        let mml_min = match kind {
            Kind::End | Kind::Begin | Kind::Tag => 0,
            Kind::Pred => 1,
            Kind::Concat => min_of(l) + min_of(r),
            Kind::Union => min_of(l).min(min_of(r)),
            Kind::Inter => min_of(l).max(min_of(r)),
            Kind::Star => 0,
            Kind::Lookbehind | Kind::Lookahead => min_of(r.missing_to_eps()),
            Kind::Ordered => min_of(l),
            Kind::Compl => {
                if self.nullability(l) == Nullability::ALWAYS {
                    1
                } else {
                    0
                }
            }
        };

        let bounded_max = match kind {
            Kind::End | Kind::Begin | Kind::Tag => 0,
            Kind::Pred => 1,
            Kind::Concat => self.mml_of(l).1.saturating_add(self.mml_of(r).1),
            Kind::Union => self.mml_of(l).1.max(self.mml_of(r).1),
            Kind::Inter => self.mml_of(l).1.min(self.mml_of(r).1),
            Kind::Lookahead => self.mml_of(r.missing_to_eps()).1,
            Kind::Ordered => self.mml_of(l).1,
            Kind::Star | Kind::Compl => u32::MAX,
            Kind::Lookbehind => self.mml_of(r.missing_to_eps()).1,
        };

        let mml_max = if self.is_infinite(node_id) && kind != Kind::Inter {
            u32::MAX
        } else {
            bounded_max
        };

        NodeLen {
            mml_min,
            mml_max,
            es_null,
        }
    }

    fn compute_es_null(&self, node_id: NodeId) -> Nullability {
        let es = |n: NodeId| self.lengths[n.0 as usize].es_null;
        match self.get_kind(node_id) {
            Kind::End | Kind::Begin => Nullability::EMPTYSTRING,
            Kind::Tag => Nullability::ALWAYS,
            Kind::Pred => Nullability::NEVER,
            Kind::Star => Nullability::ALWAYS,
            Kind::Inter | Kind::Concat => es(node_id.left(self)).and(es(node_id.right(self))),
            Kind::Union => es(node_id.left(self)).or(es(node_id.right(self))),
            Kind::Compl => es(node_id.left(self)).not(),
            Kind::Lookbehind => {
                let body_null = es(node_id.left(self));
                let prev = node_id.right(self);
                if prev == NodeId::MISSING {
                    body_null
                } else {
                    body_null.and(es(prev))
                }
            }
            Kind::Lookahead => {
                let body_null = es(node_id.left(self));
                let la_tail = self.get_lookahead_tail(node_id);
                if la_tail == NodeId::MISSING {
                    body_null
                } else {
                    body_null.and(es(la_tail))
                }
            }
            Kind::Ordered => es(node_id.left(self)),
        }
    }

    pub fn get_fixed_length(&self, node_id: NodeId) -> Option<u32> {
        if node_id == NodeId::EPS {
            return Some(0);
        }
        match self.get_kind(node_id) {
            Kind::End | Kind::Begin | Kind::Tag => Some(0),
            Kind::Pred if node_id.pred_tset(self) == crate::solver::TSetId::EMPTY => None,
            Kind::Pred => Some(1),
            Kind::Concat => {
                let mut total = 0u32;
                let mut cur = node_id;
                while self.get_kind(cur) == Kind::Concat {
                    total += self.get_fixed_length(cur.left(self))?;
                    cur = cur.right(self);
                }
                Some(total + self.get_fixed_length(cur)?)
            }
            Kind::Union => {
                let l = self.get_fixed_length(node_id.left(self))?;
                let r = self.get_fixed_length(node_id.right(self))?;
                if l == r {
                    Some(l)
                } else {
                    None
                }
            }
            Kind::Inter => {
                let l = self.get_fixed_length(node_id.left(self));
                let r = self.get_fixed_length(node_id.right(self));
                match (l, r) {
                    (Some(a), Some(b)) if a == b => Some(a),
                    (Some(_), Some(_)) => None,
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            }
            Kind::Lookahead | Kind::Lookbehind => {
                let prev = node_id.right(self).missing_to_eps();
                self.get_fixed_length(prev)
            }
            Kind::Ordered => self.get_fixed_length(node_id.left(self)),
            Kind::Star | Kind::Compl => None,
        }
    }

    #[inline]
    pub fn get_min_length_only(&self, node_id: NodeId) -> u32 {
        self.lengths[node_id.0 as usize].mml_min
    }

    #[inline]
    pub fn get_max_length_only(&self, node_id: NodeId) -> u32 {
        self.lengths[node_id.0 as usize].mml_max
    }

    pub fn starts_with_ts(&self, node_id: NodeId) -> bool {
        if node_id == NodeId::TS {
            return true;
        }
        match self.get_kind(node_id) {
            Kind::Inter => {
                self.starts_with_ts(node_id.left(self)) && self.starts_with_ts(node_id.right(self))
            }
            Kind::Union => {
                self.starts_with_ts(node_id.left(self)) && self.starts_with_ts(node_id.right(self))
            }
            Kind::Concat => self.starts_with_ts(node_id.left(self)),
            _ => false,
        }
    }

    #[inline]
    pub fn ends_with_ts(&self, node_id: NodeId) -> bool {
        let mut cur = node_id;
        loop {
            if cur.is_concat(self) {
                cur = cur.right(self);
                continue;
            }
            if cur.is_lookahead(self) {
                let tail = self.get_lookahead_tail(cur);
                if !tail.is_missing() {
                    cur = tail;
                    continue;
                }
            }
            return cur == NodeId::TS;
        }
    }

    pub fn ends_with_end(&self, node_id: NodeId) -> bool {
        if node_id.is_concat(self) {
            return self.ends_with_end(node_id.right(self));
        }
        node_id.is_end()
    }

    fn never_reaches_end(&self, node_id: NodeId) -> bool {
        if !node_id.is_compl(self) {
            return false;
        }
        let inner = node_id.left(self);
        inner.is_concat(self) && inner.left(self) == NodeId::TS && inner.right(self) == NodeId::END
    }

    fn starts_with_begin_past_tags(&self, node_id: NodeId) -> bool {
        let mut cur = node_id;
        loop {
            if cur == NodeId::BEGIN {
                return true;
            }
            if !cur.is_concat(self) {
                return false;
            }
            let l = cur.left(self);
            if l == NodeId::BEGIN {
                return true;
            }
            if self.get_kind(l) != Kind::Tag {
                return false;
            }
            cur = cur.right(self);
        }
    }

    pub fn is_begin_only_shape(&self, node_id: NodeId) -> bool {
        if node_id == NodeId::BEGIN || node_id == NodeId::EPS {
            return true;
        }
        match self.get_kind(node_id) {
            Kind::Concat | Kind::Union => {
                self.is_begin_only_shape(node_id.left(self))
                    && self.is_begin_only_shape(node_id.right(self))
            }
            _ => false,
        }
    }

    pub fn is_begin_anchored(&self, node_id: NodeId) -> bool {
        let mut memo = FxHashMap::default();
        self.is_begin_anchored_memo(node_id, &mut memo)
    }

    fn is_begin_anchored_memo(&self, node_id: NodeId, memo: &mut FxHashMap<NodeId, bool>) -> bool {
        if node_id == NodeId::BEGIN {
            return true;
        }
        if let Some(&v) = memo.get(&node_id) {
            return v;
        }
        if !self.contains_anchors(node_id) {
            memo.insert(node_id, false);
            return false;
        }
        let out = match self.get_kind(node_id) {
            Kind::Concat => {
                let left = node_id.left(self);
                let right = node_id.right(self);
                let left_anchored = self.is_begin_anchored_memo(left, memo);
                let right_condition_met = (left.is_lookahead(self) || left.is_lookbehind(self))
                    || self.get_min_max_length(left).0 == 0
                    || self.is_begin_only_shape(right);
                if left_anchored
                    || (right_condition_met && self.is_begin_anchored_memo(right, memo))
                {
                    true
                } else {
                    left.is_star(self)
                        && self.is_begin_anchored_memo(left.left(self), memo)
                        && self.is_begin_anchored_memo(right, memo)
                }
            }
            Kind::Union => {
                self.is_begin_anchored_memo(node_id.left(self), memo)
                    && self.is_begin_anchored_memo(node_id.right(self), memo)
            }
            Kind::Inter => {
                self.is_begin_anchored_memo(node_id.left(self), memo)
                    || self.is_begin_anchored_memo(node_id.right(self), memo)
            }
            Kind::Lookahead => {
                if self.is_begin_anchored_memo(self.get_lookahead_inner(node_id), memo) {
                    true
                } else {
                    let tail = self.get_lookahead_tail(node_id);
                    !tail.is_missing() && self.is_begin_anchored_memo(tail, memo)
                }
            }
            Kind::Lookbehind => {
                let inner = self.get_lookbehind_inner(node_id);
                if self.get_min_max_length(inner).1 == 0 && self.is_begin_anchored_memo(inner, memo)
                {
                    true
                } else {
                    let prev = self.get_lookbehind_prev(node_id);
                    !prev.is_missing() && self.is_begin_anchored_memo(prev, memo)
                }
            }
            _ => false,
        };
        memo.insert(node_id, out);
        out
    }

    pub fn ends_with_ts_any_branch(&self, node_id: NodeId) -> bool {
        if node_id == NodeId::TS {
            return true;
        }
        match self.get_kind(node_id) {
            Kind::Concat => self.ends_with_ts_any_branch(node_id.right(self)),
            Kind::Union => {
                self.ends_with_ts_any_branch(node_id.left(self))
                    || self.ends_with_ts_any_branch(node_id.right(self))
            }
            Kind::Lookahead => {
                let tail = self.get_lookahead_tail(node_id);
                !tail.is_missing() && self.ends_with_ts_any_branch(tail)
            }
            _ => false,
        }
    }

    pub(crate) fn is_nullable(&mut self, node_id: NodeId, mask: Nullability) -> bool {
        debug_assert!(node_id != NodeId::MISSING);
        self.nullability(node_id).0 & mask.0 != Nullability::NEVER.0
    }

    pub fn analyze<T>(&mut self, node_limit: usize, f: impl FnOnce(&mut Self) -> T) -> T {
        debug_assert!(self.der_analysis.is_none(), "nested analysis");
        self.der_analysis = Some(DerAnalysis {
            written: Vec::new(),
            violated: false,
            nodes_start: self.num_nodes() as usize,
            node_limit,
        });
        let out = f(self);
        let scope = self.der_analysis.take().expect("analysis scope");
        if scope.violated {
            for (node, mask) in scope.written {
                let cache = if mask == Nullability::CENTER {
                    &mut self.tr_der_center
                } else {
                    &mut self.tr_der_begin
                };
                cache[node.0 as usize] = TRegexId::MISSING;
            }
        }
        out
    }

    pub(crate) fn cache_der(
        &mut self,
        node_id: NodeId,
        result: TRegexId,
        mask: Nullability,
    ) -> TRegexId {
        if let Some(scope) = self.der_analysis.as_mut() {
            scope.written.push((node_id, mask));
        }
        if mask == Nullability::CENTER {
            self.tr_der_center[node_id.0 as usize] = result
        } else {
            self.tr_der_begin[node_id.0 as usize] = result
        };
        result
    }

    pub(crate) fn try_cached_der(
        &mut self,
        node_id: NodeId,
        mask: Nullability,
    ) -> Option<TRegexId> {
        let cache = if mask == Nullability::CENTER {
            &mut self.tr_der_center
        } else {
            &mut self.tr_der_begin
        };
        match cache.get(node_id.0 as usize) {
            Some(&TRegexId::MISSING) => {}
            Some(&result) => {
                return Some(result);
            }
            None => {
                cache.resize(node_id.0 as usize + 1, TRegexId::MISSING);
            }
        }
        None
    }

    pub fn transition_term(&mut self, der: TRegexId, set: TSetId) -> NodeId {
        let mut term = self.get_tregex(der);
        loop {
            match *term {
                TRegex::Leaf(node_id) => return node_id,
                TRegex::ITE(cond, _then, _else) => {
                    if self.solver().is_sat_id(set, cond) {
                        term = self.get_tregex(_then);
                    } else {
                        term = self.get_tregex(_else);
                    }
                }
            }
        }
    }

    pub fn transition_term_uniform(&mut self, der: TRegexId, set: TSetId) -> Option<NodeId> {
        let mut term = self.get_tregex(der);
        loop {
            match *term {
                TRegex::Leaf(node_id) => return Some(node_id),
                TRegex::ITE(cond, _then, _else) => {
                    let solver = self.solver();
                    let hits_then = solver.is_sat_id(set, cond);
                    let fully_in_then = solver.contains_id(cond, set);
                    if fully_in_then {
                        term = self.get_tregex(_then);
                    } else if !hits_then {
                        term = self.get_tregex(_else);
                    } else {
                        return None;
                    }
                }
            }
        }
    }

    fn block_edges(
        &mut self,
        edges: &[(usize, TSetId)],
        block_of: &[usize],
    ) -> Vec<(usize, TSetId)> {
        let mut by_block: FxHashMap<usize, TSetId> = FxHashMap::default();
        for &(t, set) in edges {
            let merged = match by_block.get(&block_of[t]) {
                Some(&old) => self.solver().or_id(old, set),
                None => set,
            };
            by_block.insert(block_of[t], merged);
        }
        let mut out: Vec<(usize, TSetId)> = by_block.into_iter().collect();
        out.sort();
        out
    }

    fn der_edges(&mut self, der: TRegexId) -> Vec<(NodeId, TSetId)> {
        let full = self.solver().get_id(Solver::full());
        let mut out: FxHashMap<NodeId, TSetId> = FxHashMap::default();
        let mut stack = vec![(der, full)];
        while let Some((t, path)) = stack.pop() {
            match *self.get_tregex(t) {
                TRegex::Leaf(n) => {
                    assert_ne!(n, NodeId::MISSING, "derivative leaf is missing");
                    let set = match out.get(&n) {
                        Some(&old) => self.solver().or_id(old, path),
                        None => path,
                    };
                    out.insert(n, set);
                }
                TRegex::ITE(cond, th, el) => {
                    let s = self.solver();
                    let yes = s.and_id(path, cond);
                    let not_cond = s.not_id(cond);
                    let no = s.and_id(path, not_cond);
                    if !s.is_empty_id(yes) {
                        stack.push((th, yes));
                    }
                    if !s.is_empty_id(no) {
                        stack.push((el, no));
                    }
                }
            }
        }
        out.into_iter().collect()
    }

    pub fn minimize_dfa(
        &mut self,
        initial: NodeId,
        max_states: usize,
    ) -> Result<MinDfa, ResharpError> {
        if initial.contains_lookaround(self) || initial.contains_tags(self) {
            return Err(ResharpError::UnsupportedPattern);
        }
        let sig = |b: &RegexBuilder, n: NodeId, at_begin: bool| -> u8 {
            if at_begin {
                let es = b.nullability_emptystring(n);
                b.nullability(n).has(Nullability::BEGIN) as u8
                    | ((es.has(Nullability::BEGIN) || es.has(Nullability::END)) as u8) << 1
            } else {
                let nl = b.nullability(n);
                nl.has(Nullability::CENTER) as u8 | (nl.has(Nullability::END) as u8) << 1
            }
        };
        let start_is_special = initial != NodeId::BOT && {
            let d_begin = self.der(initial, Nullability::BEGIN)?;
            let d_center = self.der(initial, Nullability::CENTER)?;
            d_begin != d_center || sig(self, initial, true) != sig(self, initial, false)
        };

        let mut index: FxHashMap<(NodeId, bool), usize> = FxHashMap::default();
        let mut nodes = vec![(initial, start_is_special)];
        index.insert((initial, start_is_special), 0);
        let mut edges: Vec<Vec<(usize, TSetId)>> = Vec::new();
        let mut i = 0;
        while i < nodes.len() {
            let (node, at_begin) = nodes[i];
            let mut row = Vec::new();
            let mask = if at_begin {
                Nullability::BEGIN
            } else {
                Nullability::CENTER
            };
            let der = self.der(node, mask)?;
            for (next, set) in self.der_edges(der) {
                let id = match index.get(&(next, false)) {
                    Some(&id) => id,
                    None => {
                        if nodes.len() >= max_states {
                            return Err(ResharpError::StateSpaceExplosion);
                        }
                        nodes.push((next, false));
                        index.insert((next, false), nodes.len() - 1);
                        nodes.len() - 1
                    }
                };
                row.push((id, set));
            }
            edges.push(row);
            i += 1;
        }
        let n = nodes.len();

        let mut sig_block: FxHashMap<u8, usize> = FxHashMap::default();
        let mut block_of: Vec<usize> = nodes
            .iter()
            .map(|&(node, at_begin)| {
                let next = sig_block.len();
                *sig_block.entry(sig(self, node, at_begin)).or_insert(next)
            })
            .collect();
        let mut count = sig_block.len();
        loop {
            let mut seen: FxHashMap<(usize, Vec<(usize, TSetId)>), usize> = FxHashMap::default();
            let mut next_block = vec![0usize; n];
            for s in 0..n {
                let key = (block_of[s], self.block_edges(&edges[s], &block_of));
                let next = seen.len();
                next_block[s] = *seen.entry(key).or_insert(next);
            }
            block_of = next_block;
            if seen.len() == count {
                break;
            }
            count = seen.len();
        }
        let mut states: Vec<MinState> = Vec::with_capacity(count);
        for s in 0..n {
            if block_of[s] < states.len() {
                continue;
            }
            assert_eq!(block_of[s], states.len());
            let (node, at_begin) = nodes[s];
            let bits = sig(self, node, at_begin);
            let es = self.block_edges(&edges[s], &block_of);
            states.push(MinState {
                repr: node,
                accepting: bits & 1 != 0,
                accepting_at_end: bits & 2 != 0,
                edges: es,
            });
        }
        assert_eq!(states.len(), count);
        Ok(MinDfa {
            reachable: n,
            states,
        })
    }

    fn star_then_body(&self, node_id: NodeId) -> Option<(NodeId, NodeId)> {
        let head = node_id.left(self);
        let tail = node_id.right(self);
        if !head.is_star(self) || !tail.is_concat(self) {
            return None;
        }
        let body = head.left(self);
        if tail.left(self) != body
            || self.get_min_length_only(body) == 0
            || self.contains_anchors(body)
            || body.contains_tags(self)
            || body.contains_lookaround(self)
            || tail.contains_tags(self)
            || tail.contains_lookaround(self)
        {
            return None;
        }
        Some((body, tail.right(self)))
    }

    pub fn der(&mut self, node_id: NodeId, mask: Nullability) -> Result<TRegexId, ResharpError> {
        debug_assert!(mask != Nullability::ALWAYS, "attempting to derive w always");
        debug_assert!(
            node_id != NodeId::MISSING,
            "attempting to derive missing node"
        );
        if let Some(result) = self.try_cached_der(node_id, mask) {
            return Ok(result);
        }
        if let Some(scope) = self.der_analysis.as_ref() {
            if self.num_nodes() as usize - scope.nodes_start > scope.node_limit {
                self.der_analysis.as_mut().expect("analysis scope").violated = true;
                return Err(ResharpError::AnchorLimit);
            }
        }
        let result = match node_id.kind(self) {
            Kind::Compl => {
                let leftd = node_id.left(self).der(self, mask)?;
                self.mk_unary(leftd, &mut (|b, v| b.mk_compl(v)))
            }
            Kind::Inter => {
                let leftd = node_id.left(self).der(self, mask)?;
                let rightd = node_id.right(self).der(self, mask)?;
                {
                    let this = &mut *self;
                    this.mk_binary(
                        leftd,
                        rightd,
                        &mut (|b, left, right| b.mk_inter(left, right)),
                    )
                }
            }
            Kind::Union => {
                let mut terms = Vec::new();
                let mut cur = node_id;
                while cur.kind(self) == Kind::Union {
                    terms.push(self.der(cur.left(self), mask)?);
                    cur = cur.right(self);
                }
                terms.push(self.der(cur, mask)?);
                self.union_terms(terms, TSetId::FULL)
            }
            Kind::Concat if self.star_then_body(node_id).is_some() => {
                let (body, rest) = self.star_then_body(node_id).expect("star_then_body");
                let body_der = self.der(body, mask)?;
                let star_rest = self.mk_concat(node_id.left(self), rest);
                let leaf = self.mk_leaf(star_rest);
                let ldr = self.mk_binary(
                    body_der,
                    leaf,
                    &mut (|b, left, right| b.mk_concat(left, right)),
                );
                self.cache_der(node_id, ldr, mask)
            }
            Kind::Concat => {
                let mut nullable_heads: Vec<(NodeId, NodeId, TRegexId)> = Vec::new();
                let mut cur = node_id;
                let mut acc = loop {
                    if cur.kind(self) != Kind::Concat {
                        break self.der(cur, mask)?;
                    }
                    if let Some(cached) = self.try_cached_der(cur, mask) {
                        break cached;
                    }
                    let head = cur.left(self);
                    let tail = cur.right(self);
                    let head_der = self.der(head, mask)?;
                    if self.is_nullable(head, mask) {
                        nullable_heads.push((head, cur, head_der));
                        cur = tail;
                        continue;
                    }
                    let tail_leaf = self.mk_leaf(tail);
                    let ldr = self.mk_binary(
                        head_der,
                        tail_leaf,
                        &mut (|b, left, right| b.mk_concat(left, right)),
                    );
                    break self.cache_der(cur, ldr, mask);
                };
                let mut end = nullable_heads.len();
                while end > 0 {
                    let (head, _, head_der) = nullable_heads[end - 1];
                    let zed = nullable_heads[end - 1].1.right(self);
                    let mut start = end - 1;
                    while start > 0 && nullable_heads[start - 1].0 == head {
                        start -= 1;
                    }
                    let run = end - start;
                    let mut chain = self
                        .run_suffix_memo
                        .remove(&(head, zed))
                        .unwrap_or_else(|| vec![zed]);
                    while chain.len() < run {
                        let last = *chain.last().expect("suffix chain");
                        let headed = self.mk_concat(head, last);
                        chain.push(self.mk_union(zed, headed));
                    }
                    let suffixes = chain[run - 1];
                    self.run_suffix_memo.insert((head, zed), chain);
                    let suffixes_leaf = self.mk_leaf(suffixes);
                    let ldr = self.mk_binary(
                        head_der,
                        suffixes_leaf,
                        &mut (|b, left, right| b.mk_concat(left, right)),
                    );
                    let united =
                        self.mk_binary(ldr, acc, &mut (|b, left, right| b.mk_union(left, right)));
                    acc = self.cache_der(nullable_heads[start].1, united, mask);
                    end = start;
                }
                acc
            }
            Kind::Star => {
                if node_id == NodeId::EPS {
                    TRegexId::BOT
                } else {
                    let left = node_id.left(self);
                    let r_decr_leaf = self.mk_leaf(node_id);
                    let r_der = self.der(left, mask)?;
                    let this = &mut *self;
                    this.mk_binary(
                        r_der,
                        r_decr_leaf,
                        &mut (|b, left, right| b.mk_concat(left, right)),
                    )
                }
            }
            Kind::Lookbehind => {
                let lb_prev_der = {
                    let lb_prev = self.get_lookbehind_prev(node_id);
                    if lb_prev == NodeId::MISSING {
                        TRegexId::MISSING
                    } else {
                        self.der(lb_prev, mask)?
                    }
                };
                let lb_inner = self.get_lookbehind_inner(node_id);
                let lb_inner_der = self.der(lb_inner, mask)?;
                {
                    let this = &mut *self;
                    this.mk_binary_result(
                        lb_inner_der,
                        lb_prev_der,
                        &mut (|b, left, right| b.mk_lookbehind_internal(left, right)),
                    )?
                }
            }
            Kind::Lookahead => {
                let la_tail = self.get_lookahead_tail(node_id);
                let la_body = node_id.left(self);
                let rel = self.get_lookahead_rel(node_id);
                let cur_rels = if rel == u32::MAX {
                    NullsId(u32::MAX)
                } else {
                    NullsId(self.get_extra(node_id))
                };

                #[cfg(feature = "debug")]
                eprintln!(
                    "[der Lookahead] node={} la_body={} mask={:?} rel={} is_nullable={}",
                    self.pp(node_id),
                    self.pp(la_body),
                    mask,
                    rel,
                    self.is_nullable(la_body, mask),
                );
                if self.is_nullable(la_body, mask) && !la_body.contains_tags(self) {
                    let right = node_id.right(self).missing_to_eps();
                    let rder = self.der(right, mask).clone();
                    #[cfg(feature = "debug")]
                    eprintln!(
                        "[der Lookahead already-nullable] node={} right={} rder={:?}",
                        self.pp(node_id),
                        self.pp(right),
                        rder
                    );
                    return rder;
                }

                if rel == u32::MAX {
                    let la_body_der = self.der(la_body, mask)?;
                    if la_tail.is_kind(self, Kind::Pred) {
                        if let Some(transitioned) =
                            self.transition_term_uniform(la_body_der, la_tail.pred_tset(self))
                        {
                            let new_la =
                                self.mk_lookahead_internal(transitioned, NodeId::MISSING, 0);
                            let concated = self.mk_concat(la_tail, new_la);
                            return self.der(concated, mask);
                        }
                    }
                    if la_tail.is_kind(self, Kind::Concat) && la_tail.left(self).is_pred(self) {
                        let left = la_tail.left(self);
                        let tset = left.pred_tset(self);
                        if let Some(transitioned) = self.transition_term_uniform(la_body_der, tset)
                        {
                            let new_la =
                                self.mk_lookahead_internal(transitioned, NodeId::MISSING, 0);
                            let tail_right = la_tail.right(self);
                            let concated = self.mk_concat(new_la, tail_right);
                            let concated = self.mk_concat(left, concated);
                            return self.der(concated, mask);
                        }
                    }
                }

                let la_split_applies = la_tail != NodeId::MISSING
                    && self.is_nullable(la_tail, mask)
                    && self.mk_non_nullable_safe(la_tail, mask) != la_tail;
                if la_split_applies {
                    let nulls_id = self.get_nulls_id(la_tail);
                    let nref = self.mb.nb.nulls_entry_states(nulls_id.0);
                    let mut nulls_rels = NullsId::EMPTY;
                    for n in nref.iter() {
                        if !n.is_mask_nullable(mask) {
                            continue;
                        }
                        let real_mask = n.mask.and(Nullability::ALWAYS);
                        let single = if n.is_tail() {
                            self.mb.nb.single_run(real_mask, n.rel, u32::MAX)
                        } else {
                            let base = self.mb.nb.single_run(real_mask, 0, 0);
                            self.mb.nb.add_rel(base, n.rel)
                        };
                        nulls_rels = self.mb.nb.or_id(nulls_rels, single);
                    }
                    debug_assert_ne!(
                        nulls_rels,
                        NullsId::EMPTY,
                        "la_tail is_nullable but no nulls entries matched mask"
                    );
                    let nulls_rels = if cur_rels.0 == u32::MAX {
                        nulls_rels
                    } else {
                        self.mb.nb.union_shifted(nulls_rels, cur_rels)
                    };
                    let lo = self.mb.nb.min_rel(nulls_rels);
                    let hi = self.mb.nb.max_rel(nulls_rels);
                    let concated_look =
                        if lo == hi && self.mb.nb.contains_rel_unconditionally(nulls_rels, hi) {
                            self.mk_lookahead_internal(la_body, NodeId::MISSING, hi)
                        } else {
                            self.mk_lookahead_nid(la_body, NodeId::MISSING, nulls_rels)
                        };
                    let non_nulled = self.mk_non_nullable_safe(la_tail, mask);
                    let new_look = self.mk_lookahead_internal(la_body, non_nulled, rel);
                    let new_union = self.mk_union(concated_look, new_look);
                    #[cfg(feature = "debug")]
                    eprintln!("[la split] la_body={} la_tail={} rel={rel} nulls_rels={:?} concated_look={} new_look={} new_union={}", self.pp(la_body), self.pp(la_tail), nulls_rels, self.pp(concated_look), self.pp(new_look), self.pp(new_union));
                    return self.der(new_union, mask);
                }

                let ambiguous_tail_rel = if la_tail != NodeId::MISSING
                    && la_tail.is_pure_lookahead(self)
                    && self.is_always_nullable(self.get_lookahead_inner(la_tail))
                {
                    let r = self.get_lookahead_rel(la_tail);
                    if r != 0 && r != u32::MAX {
                        Some(r)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let pinned_tail = la_tail != NodeId::MISSING
                    && self.get_min_max_length(la_tail) == (0, 0)
                    && self.contains_lookbehind(la_tail)
                    && !la_tail.contains_lookahead(self);
                let la_tail_der = if la_tail == NodeId::MISSING || ambiguous_tail_rel.is_some() {
                    TRegexId::MISSING
                } else if pinned_tail {
                    if self.is_nullable(la_tail, mask) {
                        let nulls_mask = self.extract_nulls_mask(la_tail, mask);
                        let nulls_la = self.mk_lookahead_internal(nulls_mask, NodeId::MISSING, 0);
                        self.der(nulls_la, mask)?
                    } else {
                        TRegexId::BOT
                    }
                } else {
                    if self.is_nullable(la_tail, mask) {
                        let nulls_mask = self.extract_nulls_mask(la_tail, mask);
                        let nulls_la = self.mk_lookahead_internal(nulls_mask, NodeId::MISSING, 0);
                        let la_union = self.mk_union(la_tail, nulls_la);
                        self.der(la_union, mask)?
                    } else {
                        self.der(la_tail, mask)?
                    }
                };

                let la_body_der = self.der(la_body, mask)?;

                if rel != u32::MAX && rel > self.lookahead_context_max {
                    match self.der_analysis.as_mut() {
                        Some(scope) => scope.violated = true,
                        None => return Err(ResharpError::AnchorLimit),
                    }
                }

                let new_rels = if cur_rels.0 == u32::MAX {
                    NullsId(u32::MAX)
                } else {
                    self.mb.nb.add_rel(cur_rels, 1)
                };
                let single_rel = if let Some(r) = ambiguous_tail_rel {
                    Some(r + 1)
                } else if new_rels.0 == u32::MAX {
                    Some(u32::MAX)
                } else {
                    let lo = self.mb.nb.min_rel(new_rels);
                    let hi = self.mb.nb.max_rel(new_rels);
                    if lo == hi && self.mb.nb.contains_rel_unconditionally(new_rels, hi) {
                        Some(hi)
                    } else {
                        None
                    }
                };

                let la = {
                    let this = &mut *self;
                    this.mk_binary(
                        la_body_der,
                        la_tail_der,
                        &mut (|b, left, right| match single_rel {
                            Some(r) => b.mk_lookahead_internal(left, right, r),
                            None => b.mk_lookahead_nid(left, right, new_rels),
                        }),
                    )
                };

                if rel != u32::MAX
                    && la_tail_der != TRegexId::MISSING
                    && self.is_nullable(la_tail, mask)
                {
                    let look_only = {
                        let this = &mut *self;
                        let right = TRegexId::MISSING;
                        this.mk_binary(
                            la_body_der,
                            right,
                            &mut (|b, left, right| match single_rel {
                                Some(r) => b.mk_lookahead_internal(left, right, r),
                                None => b.mk_lookahead_nid(left, right, new_rels),
                            }),
                        )
                    };
                    {
                        let this = &mut *self;
                        this.mk_binary(
                            look_only,
                            la,
                            &mut (|b, left, right| b.mk_union(left, right)),
                        )
                    }
                } else {
                    la
                }
            }
            Kind::Ordered => {
                let body = node_id.left(self);
                let chain = node_id.right(self);
                let packed = self.get_extra(node_id);
                let step = (packed & 0xFFFF) as u16;
                let best = (packed >> 16) as u16;

                let mid_best = if self.is_nullable(body, mask) && step >= best {
                    step
                } else {
                    best
                };

                let body_der = self.der(body, mask)?;
                let new_step = step.saturating_add(1);
                self.mk_unary(body_der, &mut |b, new_body| {
                    let final_best = if b.is_nullable(new_body, mask) && new_step >= mid_best {
                        new_step
                    } else {
                        mid_best
                    };
                    let packed = (final_best as u32) << 16 | new_step as u32;
                    b.mk_ordered(new_body, chain, packed)
                })
            }
            Kind::Begin | Kind::End | Kind::Tag => TRegexId::BOT,
            Kind::Pred => {
                let psi = node_id.pred_tset(self);
                if psi == TSetId::EMPTY {
                    TRegexId::BOT
                } else {
                    self.mk_ite(psi, TRegexId::EPS, TRegexId::BOT)
                }
            }
        };

        self.cache_der(node_id, result, mask);
        Ok(result)
    }

    fn init_metadata(&mut self, node_id: NodeId, meta_id: MetadataId) {
        debug_assert!(meta_id != MetadataId::MISSING);
        match self.metadata.get_mut(node_id.0 as usize) {
            Some(v) => *v = meta_id,
            None => {
                self.metadata
                    .resize(node_id.0 as usize + 1, MetadataId::MISSING);
                self.metadata[node_id.0 as usize] = meta_id;
            }
        }
    }

    fn cache_reversed(&mut self, node_id: NodeId, reversed_id: NodeId) -> NodeId {
        debug_assert!(reversed_id != NodeId::MISSING);
        match self.reversed.get_mut(node_id.0 as usize) {
            Some(v) => *v = reversed_id,
            None => {
                self.reversed
                    .resize(node_id.0 as usize + 1, NodeId::MISSING);
                self.reversed[node_id.0 as usize] = reversed_id;
            }
        }
        reversed_id
    }

    fn init(&mut self, inst: NodeKey) -> NodeId {
        self.num_created += 1;
        let node_id = NodeId(self.num_created);
        self.index.insert(inst.clone(), node_id);
        match inst.kind {
            Kind::Pred => {
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::ZERO,
                    nulls: NullsId::EMPTY,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Tag => {
                let nulls = self.mb.nb.tag_run(inst.extra);
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(
                        Nullability::ALWAYS,
                        MetaFlags::CONTAINS_TAGS,
                    ),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Begin => {
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(
                        Nullability::BEGIN,
                        MetaFlags::CONTAINS_ANCHORS,
                    ),
                    nulls: NullsId::BEGIN0,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::End => {
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(
                        Nullability::END,
                        MetaFlags::CONTAINS_ANCHORS,
                    ),
                    nulls: NullsId::END0,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Inter => {
                let m1 = self.get_node_meta_id(inst.left);
                let m2 = self.get_node_meta_id(inst.right);
                let meta_id = {
                    let left_nulls = self.mb.get_meta_ref(m1).nulls;
                    let right_nulls = self.mb.get_meta_ref(m2).nulls;
                    let nulls = self.mb.nb.and_id(left_nulls, right_nulls);
                    let new_meta = Metadata {
                        flags: self.mb.flags_inter(m1, m2),
                        nulls,
                    };
                    self.mb.get_meta_id(new_meta)
                };
                self.init_metadata(node_id, meta_id);
            }
            Kind::Union => {
                let m1 = self.get_node_meta_id(inst.left);
                let m2 = self.get_node_meta_id(inst.right);
                let meta_id = {
                    let left_nulls = self.mb.get_meta_ref(m1).nulls;
                    let right_nulls = self.mb.get_meta_ref(m2).nulls;
                    let nulls = self.mb.nb.or_id(left_nulls, right_nulls);
                    let new_meta = Metadata {
                        flags: self.mb.flags_union(m1, m2),
                        nulls,
                    };
                    self.mb.get_meta_id(new_meta)
                };
                self.init_metadata(node_id, meta_id);
            }
            Kind::Concat => {
                let flags = self.mb.flags_concat(
                    self.get_node_meta_id(inst.left),
                    self.get_node_meta_id(inst.right),
                );

                let right_nullability = inst.right.nullability(self);
                let left_nullability = inst.left.nullability(self);
                let nulls_left = self.get_nulls_id(inst.left);
                let nulls_right_raw = self.get_nulls_id(inst.right);
                let nulls_right =
                    if nulls_left != NullsId::EMPTY && self.mb.nb.min_rel(nulls_left) == 0 {
                        nulls_right_raw
                    } else {
                        NullsId::EMPTY
                    };
                let mut nulls = self.mb.nb.or_id(nulls_left, nulls_right);
                let mask = right_nullability.and(left_nullability);
                nulls = self.mb.nb.and_mask(nulls, mask);

                let new_id = self.mb.get_meta_id(Metadata { flags, nulls });
                self.init_metadata(node_id, new_id);
            }
            Kind::Star => {
                let left_nulls = self.get_nulls_id(inst.left);
                let nulls = self.mb.nb.or_id(left_nulls, NullsId::ALWAYS0);
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: self
                        .mb
                        .flags_star(self.get_node_meta_id(inst.left), inst.left),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Compl => {
                let nulls = self.mb.nb.not_id(self.get_nulls_id(inst.left));
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: self.mb.flags_compl(self.get_node_meta_id(inst.left)),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Lookbehind => {
                let mut left_nullability = self.nullability(inst.left);
                let mut contains_flags = self.get_flags_contains(inst.left);
                #[cfg(feature = "debug")]
                eprintln!(
                    "[dbgLB] inner={} inner_null={:?} inner_nulls={:?} prev={} prev_null={:?}",
                    self.pp(inst.left),
                    left_nullability,
                    self.mb
                        .nb
                        .nulls_entry_states(self.get_nulls_id(inst.left).0),
                    if inst.right.is_missing() {
                        "MISSING".to_string()
                    } else {
                        self.pp(inst.right)
                    },
                    if inst.right.is_missing() {
                        Nullability::NEVER
                    } else {
                        self.nullability(inst.right)
                    },
                );
                let nulls = if inst.right.is_missing() {
                    self.get_nulls_id(inst.left)
                } else {
                    let right_nullability = self.nullability(inst.right);
                    let nulls_left = self.get_nulls_id_w_mask(inst.left, right_nullability);
                    let nulls_right = self.get_nulls_id_w_mask(inst.right, left_nullability);
                    left_nullability = left_nullability.and(right_nullability);
                    contains_flags = contains_flags.or(self.get_flags_contains(inst.right));
                    self.mb.nb.and_id(nulls_left, nulls_right)
                };

                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(
                        left_nullability,
                        contains_flags.or(MetaFlags::CONTAINS_LOOKBEHIND),
                    ),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Lookahead => {
                let left_nullability = inst.left.nullability(self);
                let nulls = if inst.extra == u32::MAX {
                    let body_nulls = self.get_nulls_id(inst.left);
                    let tail_nulls_raw = self.get_nulls_id(inst.right);
                    let tail_nulls =
                        if body_nulls != NullsId::EMPTY && self.mb.nb.min_rel(body_nulls) == 0 {
                            tail_nulls_raw
                        } else {
                            NullsId::EMPTY
                        };
                    let combined = if inst.right.is_missing() {
                        self.mb.nb.or_id(body_nulls, tail_nulls)
                    } else {
                        tail_nulls
                    };
                    let null_flag = left_nullability.and(
                        self.get_meta_flags(inst.right.missing_to_eps())
                            .nullability(),
                    );
                    self.mb.nb.and_mask(combined, null_flag)
                } else {
                    let rels = NullsId(inst.extra);
                    let body_nulls = self.get_nulls_id(inst.left);
                    let shifted = if inst.left.is_lookahead(self)
                        && self.get_lookahead_rel(inst.left) == self.mb.nb.max_rel(rels)
                    {
                        body_nulls
                    } else {
                        self.mb.nb.union_shifted(body_nulls, rels)
                    };
                    #[cfg(feature = "debug")]
                    eprintln!(
                        "[la nulls] la_body={} body_nulls={:?} rels={:?} shifted={:?}",
                        self.pp(inst.left),
                        self.mb.nb.nulls_entry_states(body_nulls.0),
                        self.mb.nb.nulls_entry_states(rels.0),
                        self.mb.nb.nulls_entry_states(shifted.0),
                    );
                    let nulls_right = self.get_nulls_id_w_mask(inst.right, left_nullability);
                    let nulls_right_shifted = self.mb.nb.union_shifted(nulls_right, rels);
                    self.mb.nb.or_id(shifted, nulls_right_shifted)
                };

                let la_inner = inst.left;
                let la_tail = inst.right;
                let null = self
                    .get_meta_flags(la_inner)
                    .nullability()
                    .and(self.get_meta_flags(la_tail.missing_to_eps()).nullability());
                let contains_flags = self
                    .get_flags_contains(la_inner)
                    .or(self.get_flags_contains(la_tail));

                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(
                        null,
                        contains_flags.or(MetaFlags::CONTAINS_LOOKAHEAD),
                    ),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
            Kind::Ordered => {
                let best = inst.extra >> 16;
                let (null, nulls) = if best > 0 {
                    let mut ns = BTreeSet::new();
                    ns.insert(NullState::new(Nullability::CENTER, best));
                    (Nullability::CENTER, self.mb.nb.get_id(ns))
                } else {
                    (Nullability::NEVER, NullsId::EMPTY)
                };
                let meta_id = self.mb.get_meta_id(Metadata {
                    flags: MetaFlags::with_nullability(null, MetaFlags::ZERO),
                    nulls,
                });
                self.init_metadata(node_id, meta_id);
            }
        }

        self.array.push(inst);

        let nl = self.compute_node_len(node_id);
        debug_assert!(self.lengths.len() == node_id.0 as usize);
        self.lengths.push(nl);

        if let Some(rw) = self.post_init_simplify(node_id) {
            self.override_as(node_id, rw)
        } else {
            node_id
        }
    }

    fn lang_subset_pred_star(&mut self, c: TSetId, node: NodeId) -> bool {
        let mut memo: FxHashMap<NodeId, bool> = FxHashMap::default();
        self.lang_subset_pred_star_rec(c, node, &mut memo)
    }

    fn lang_subset_pred_star_rec(
        &mut self,
        c: TSetId,
        node: NodeId,
        memo: &mut FxHashMap<NodeId, bool>,
    ) -> bool {
        if node == NodeId::EPS || node == NodeId::BOT {
            return true;
        }
        if node == NodeId::TS {
            return self.solver().is_full_id(c);
        }
        if let Some(&v) = memo.get(&node) {
            return v;
        }
        let result = match self.get_kind(node) {
            Kind::Pred => {
                let p = node.pred_tset(self);
                let nc = self.solver().not_id(c);
                let d = self.solver().and_id(p, nc);
                self.solver().is_empty_id(d)
            }
            Kind::Star => {
                let body = node.left(self);
                self.lang_subset_pred_star_rec(c, body, memo)
            }
            Kind::Concat | Kind::Union => {
                let l = node.left(self);
                let r = node.right(self);
                self.lang_subset_pred_star_rec(c, l, memo)
                    && self.lang_subset_pred_star_rec(c, r, memo)
            }
            Kind::Inter => {
                let l = node.left(self);
                let r = node.right(self);
                self.lang_subset_pred_star_rec(c, l, memo)
                    || self.lang_subset_pred_star_rec(c, r, memo)
            }
            Kind::Begin
            | Kind::End
            | Kind::Compl
            | Kind::Lookbehind
            | Kind::Lookahead
            | Kind::Tag
            | Kind::Ordered => false,
        };
        memo.insert(node, result);
        result
    }

    fn post_init_simplify(&mut self, node_id: NodeId) -> Option<NodeId> {
        match self.get_kind(node_id) {
            Kind::Concat => {
                let lhs = node_id.left(self);
                let rhs = node_id.right(self);
                if let Some(pred) = lhs.is_pred_star(self) {
                    if let Some(opttail) = rhs.is_opt_v(self) {
                        let c = pred.pred_tset(self);
                        if self.lang_subset_pred_star(c, opttail) {
                            return Some(lhs);
                        }
                    }
                }
            }
            Kind::Union => {
                let lhs = node_id.left(self);
                let rhs = node_id.right(self);
                if self.nullable_subsumes(rhs, lhs) {
                    return Some(rhs);
                }
                if lhs != rhs && self.union_branches_subset(lhs, rhs) {
                    return Some(rhs);
                }
            }
            _ => {}
        }

        None
    }

    /// checks if every branch of `lhs` (as a union tree) appears in `rhs` (as a union tree).
    fn union_branches_subset(&self, lhs: NodeId, rhs: NodeId) -> bool {
        if !lhs.is_union(self) {
            return false; // single branch already checked by nullable_subsumes
        }
        let mut rhs_branches = Vec::new();
        let mut curr = rhs;
        while curr.is_union(self) {
            rhs_branches.push(self.get_left(curr));
            curr = self.get_right(curr);
        }
        rhs_branches.push(curr);

        curr = lhs;
        while curr.is_union(self) {
            if !rhs_branches.contains(&self.get_left(curr)) {
                return false;
            }
            curr = self.get_right(curr);
        }
        rhs_branches.contains(&curr)
    }

    /// checks if `node` structurally subsumes `target` via nullable concat chains and union branches
    fn nullable_subsumes(&mut self, node: NodeId, target: NodeId) -> bool {
        self.nsub_epoch += 1;
        let epoch = self.nsub_epoch;
        self.nsub_stamp.resize(self.num_created as usize + 1, 0);
        let mut stack = std::mem::take(&mut self.nsub_stack);
        stack.clear();
        stack.push(node);
        let mut found = false;
        while let Some(n) = stack.pop() {
            if n == target {
                found = true;
                break;
            }
            let slot = &mut self.nsub_stamp[n.0 as usize];
            if *slot == epoch {
                continue;
            }
            *slot = epoch;
            match self.get_kind(n) {
                Kind::Union => {
                    stack.push(self.get_left(n));
                    stack.push(self.get_right(n));
                }
                Kind::Concat if self.is_always_nullable(self.get_left(n)) => {
                    stack.push(self.get_right(n))
                }
                _ => {}
            }
        }
        self.nsub_stack = stack;
        found
    }

    pub fn num_nodes(&self) -> u32 {
        self.num_created
    }

    pub fn compact(&self, roots: &[NodeId]) -> (RegexBuilder, Vec<NodeId>) {
        debug_assert!(self.der_analysis.is_none());
        debug_assert!(self.building_reverse_depth == 0 && self.final_ts_depth == 0);
        let mut nb = RegexBuilder::new();
        nb.mb = self.mb.clone();
        nb.flags = self.flags;
        nb.lookahead_context_max = self.lookahead_context_max;
        nb.max_node_capacity = self.max_node_capacity;
        nb.hit_unsupported_lb_fusion = self.hit_unsupported_lb_fusion;
        let mut map: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        map.insert(NodeId::MISSING, NodeId::MISSING);
        let mut stack: Vec<(NodeId, bool)> = roots.iter().map(|&r| (r, false)).collect();
        while let Some((n, expanded)) = stack.pop() {
            if map.contains_key(&n) {
                continue;
            }
            let key = &self.array[n.0 as usize];
            if expanded {
                let new_key = NodeKey {
                    kind: key.kind,
                    left: map[&key.left],
                    right: map[&key.right],
                    extra: key.extra,
                };
                let id = nb.get_node_id(new_key);
                map.insert(n, id);
            } else {
                stack.push((n, true));
                stack.push((key.right, false));
                stack.push((key.left, false));
            }
        }
        let new_roots = roots.iter().map(|r| map[r]).collect();
        (nb, new_roots)
    }

    pub fn over_node_capacity(&self) -> bool {
        self.num_created as usize > self.max_node_capacity
    }

    pub fn tree_size(&self, root: NodeId, limit: usize) -> usize {
        let mut seen: FxHashMap<NodeId, ()> = FxHashMap::default();
        let mut stack: Vec<NodeId> = vec![root];
        while let Some(n) = stack.pop() {
            if n == NodeId::MISSING
                || n == NodeId::BOT
                || n == NodeId::EPS
                || n == NodeId::TS
                || n == NodeId::BEGIN
                || n == NodeId::END
            {
                continue;
            }
            if seen.insert(n, ()).is_some() {
                continue;
            }
            if seen.len() >= limit {
                return limit;
            }
            stack.push(self.get_left(n));
            stack.push(self.get_right(n));
        }
        seen.len()
    }
    fn get_node_id(&mut self, inst: NodeKey) -> NodeId {
        match self.index.get(&inst) {
            Some(&id) => id,
            None => self.init(inst),
        }
    }
    #[inline]
    fn key_is_created(&self, inst: &NodeKey) -> Option<&NodeId> {
        self.index.get(inst)
    }

    fn init_as(&mut self, key: NodeKey, subsumed: NodeId) -> NodeId {
        self.index.insert(key, subsumed);
        subsumed
    }

    pub(crate) fn override_as(&mut self, key: NodeId, subsumed: NodeId) -> NodeId {
        let key = &self.array[key.0 as usize];
        let entry = self.index.get_mut(key).unwrap();
        *entry = subsumed;
        subsumed
    }

    #[inline]
    pub(crate) fn get_left(&self, node_id: NodeId) -> NodeId {
        self.array[node_id.0 as usize].left
    }

    #[inline]
    pub(crate) fn get_right(&self, node_id: NodeId) -> NodeId {
        self.array[node_id.0 as usize].right
    }

    #[inline]
    pub fn get_extra(&self, node_id: NodeId) -> u32 {
        self.array[node_id.0 as usize].extra
    }

    #[inline]
    pub(crate) fn get_concat_end(&self, node_id: NodeId) -> NodeId {
        debug_assert!(node_id.is_concat(self));
        let mut curr = node_id;
        while curr.is_concat(self) {
            curr = curr.right(self);
        }
        curr
    }

    fn has_trailing_la(&self, node: NodeId) -> bool {
        let end = match self.get_kind(node) {
            Kind::Concat => self.get_concat_end(node),
            Kind::Lookahead => node,
            _ => return false,
        };
        end.is_lookahead(self)
            && end.right(self).is_missing()
            && (self.get_lookahead_rel(end) == 0 || !self.is_always_nullable(end.left(self)))
    }

    fn has_nullable_tail_la(&mut self, node: NodeId) -> bool {
        let end = match self.get_kind(node) {
            Kind::Concat => self.get_concat_end(node),
            Kind::Lookahead => node,
            _ => return false,
        };
        if !end.is_lookahead(self) {
            return false;
        }
        let tail = end.right(self);
        let rel = self.get_lookahead_rel(end);
        !tail.is_missing()
            && (rel == 0 || rel == u32::MAX)
            && !self.contains_look(tail)
            && !self.contains_anchors(tail)
            && self.is_always_nullable(tail)
    }

    fn strip_trailing_la(&mut self, node: NodeId) -> (NodeId, NodeId) {
        if node.is_lookahead(self) {
            return (NodeId::EPS, node);
        }
        debug_assert!(node.is_concat(self));
        let right = node.right(self);
        if !right.is_concat(self) {
            return (node.left(self), right);
        }
        let (stripped, la) = self.strip_trailing_la(right);
        (self.mk_concat(node.left(self), stripped), la)
    }
    #[inline]
    pub(crate) fn get_lookahead_inner(&self, lookahead_node_id: NodeId) -> NodeId {
        debug_assert!(matches!(
            self.get_kind(lookahead_node_id),
            Kind::Lookahead | Kind::Ordered
        ));
        lookahead_node_id.left(self)
    }
    #[inline]
    pub fn get_lookahead_tail(&self, lookahead_node_id: NodeId) -> NodeId {
        debug_assert!(lookahead_node_id.is_lookahead(self));
        lookahead_node_id.right(self)
    }
    #[inline]
    pub fn get_lookahead_rel(&self, lookahead_node_id: NodeId) -> u32 {
        debug_assert!(
            matches!(
                self.get_kind(lookahead_node_id),
                Kind::Lookahead | Kind::Ordered
            ),
            "not lookahead/counted: {:?}",
            self.pp(lookahead_node_id)
        );
        let extra = self.get_extra(lookahead_node_id);
        if extra == u32::MAX {
            u32::MAX
        } else {
            self.mb.nb.max_rel(NullsId(extra))
        }
    }
    #[inline]
    pub fn get_lookahead_rel_lo(&self, lookahead_node_id: NodeId) -> u32 {
        debug_assert!(lookahead_node_id.is_lookahead(self));
        let extra = self.get_extra(lookahead_node_id);
        if extra == u32::MAX {
            u32::MAX
        } else {
            self.mb.nb.min_rel(NullsId(extra))
        }
    }
    #[inline]
    pub fn get_lookbehind_inner(&self, lookbehind_node_id: NodeId) -> NodeId {
        debug_assert!(lookbehind_node_id.is_lookbehind(self));
        lookbehind_node_id.left(self)
    }

    /// For a one-byte negative lookbehind `(?<!P)`, return the predicate node for
    /// the allowed preceding-byte class `~P`.
    pub fn neg_lookbehind_prev_pred(&mut self, lb: NodeId) -> Option<NodeId> {
        if !lb.is_lookbehind(self) {
            return None;
        }
        if !self.get_lookbehind_prev(lb).is_missing() {
            return None;
        }
        let inner = self.get_lookbehind_inner(lb);
        if !inner.is_concat(self) || inner.left(self) != NodeId::BEGIN {
            return None;
        }
        let compl = inner.right(self);
        if !compl.is_compl(self) {
            return None;
        }
        let body_ts = compl.left(self);
        if !body_ts.is_concat(self) || body_ts.left(self) != NodeId::TS {
            return None;
        }
        let pred = body_ts.right(self);
        if !pred.is_pred(self) {
            return None;
        }
        let p = pred.pred_tset(self);
        let notp = self.solver().not_id(p);
        Some(self.mk_pred(notp))
    }
    #[inline]
    pub fn get_lookbehind_prev(&self, lookbehind_node_id: NodeId) -> NodeId {
        debug_assert!(lookbehind_node_id.is_lookbehind(self));
        lookbehind_node_id.right(self)
    }

    #[inline]
    pub fn get_kind(&self, node_id: NodeId) -> Kind {
        debug_assert!(
            self.array.len() > node_id.0 as usize,
            "array len: {:?}",
            node_id
        );
        self.array[node_id.0 as usize].kind
    }

    #[inline]
    pub fn get_node(&self, node_id: NodeId) -> &NodeKey {
        &self.array[node_id.0 as usize]
    }

    #[inline]
    fn get_node_meta_id(&self, node_id: NodeId) -> MetadataId {
        self.metadata[node_id.0 as usize]
    }

    #[inline]
    fn get_meta(&self, node_id: NodeId) -> &Metadata {
        debug_assert!(node_id.0 != u32::MAX);
        let meta_id = self.get_node_meta_id(node_id);
        debug_assert!(meta_id != MetadataId::MISSING);
        &self.mb.array[meta_id.0 as usize]
    }

    #[inline]
    pub fn get_nulls_id(&self, node_id: NodeId) -> NullsId {
        if node_id == NodeId::MISSING {
            NullsId::EMPTY
        } else {
            self.get_meta(node_id).nulls
        }
    }

    fn nulls_subsumed_by_ts(&mut self, node_id: NodeId) -> bool {
        let id = self.get_nulls_id(node_id);
        id == NullsId::EMPTY
            || id == NullsId::ALWAYS0
            || self.mb.nb.or_id(id, NullsId::ALWAYS0) == NullsId::ALWAYS0
    }

    pub fn nulls_as_vecs(&mut self) -> Vec<Vec<NullState>> {
        self.mb.nb.nulls_as_vecs()
    }

    pub fn nulls_count(&self) -> usize {
        self.mb.nb.nulls_count()
    }

    pub fn nulls_entry_vec(&mut self, id: u32) -> Vec<NullState> {
        self.mb.nb.nulls_entry_states(id)
    }

    pub fn center_nulls_id(&mut self, nid: NullsId) -> NullsId {
        self.mb.nb.and_mask(nid, Nullability::CENTER)
    }

    #[inline]
    pub(crate) fn get_nulls_id_w_mask(&mut self, node_id: NodeId, mask: Nullability) -> NullsId {
        if node_id == NodeId::MISSING {
            NullsId::EMPTY
        } else {
            let nulls = self.get_meta(node_id).nulls;
            self.mb.nb.and_mask(nulls, mask)
        }
    }

    #[inline]
    pub(crate) fn get_meta_flags(&self, node_id: NodeId) -> MetaFlags {
        let meta_id = self.get_node_meta_id(node_id);
        let meta = &self.mb.array[meta_id.0 as usize];
        meta.flags
    }

    #[inline]
    pub(crate) fn get_only_nullability(&self, node_id: NodeId) -> Nullability {
        self.get_meta(node_id).flags.nullability()
    }

    #[inline]
    pub(crate) fn get_flags_contains(&self, node_id: NodeId) -> MetaFlags {
        let meta_id = self.get_node_meta_id(node_id);
        let meta = &self.mb.array[meta_id.0 as usize];
        meta.flags.all_contains_flags()
    }

    pub fn drop_covered_branches(&mut self, node_id: NodeId) -> NodeId {
        self.drop_covered_inner(node_id, &mut FxHashMap::default())
    }

    fn drop_covered_inner(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        if !node_id.contains_lookaround(self)
            && !node_id.contains_tags(self)
            && !self.contains_anchors(node_id)
        {
            return node_id;
        }
        if let Some(&r) = memo.get(&node_id) {
            return r;
        }
        let r = match self.get_kind(node_id) {
            Kind::Union => self.drop_covered_union(node_id, memo),
            Kind::Concat | Kind::Inter => {
                let (left, right) = (node_id.left(self), node_id.right(self));
                let new_left = self.drop_covered_inner(left, memo);
                let new_right = self.drop_covered_inner(right, memo);
                if (new_left, new_right) == (left, right) {
                    node_id
                } else if self.get_kind(node_id) == Kind::Concat {
                    self.mk_concat(new_left, new_right)
                } else {
                    self.mk_inter(new_left, new_right)
                }
            }
            Kind::Star | Kind::Compl => {
                let body = node_id.left(self);
                let new_body = self.drop_covered_inner(body, memo);
                if new_body == body {
                    node_id
                } else if self.get_kind(node_id) == Kind::Star {
                    self.mk_star(new_body)
                } else {
                    self.mk_compl(new_body)
                }
            }
            _ => node_id,
        };
        memo.insert(node_id, r);
        r
    }

    fn drop_covered_union(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        let mut spine = Vec::new();
        self.union_spine(node_id, &mut spine);
        let branches: Vec<NodeId> = spine
            .iter()
            .map(|&br| self.drop_covered_inner(br, memo))
            .collect();
        let plain: Vec<NodeId> = branches
            .iter()
            .copied()
            .filter(|&x| self.is_plain_branch(x))
            .collect();
        let mut kept = Vec::with_capacity(branches.len());
        for &br in &branches {
            if self.is_plain_branch(br) || !self.branch_covered(br, &plain) {
                kept.push(br);
            }
        }
        if kept == spine {
            return node_id;
        }
        kept.into_iter()
            .reduce(|acc, x| self.mk_union(acc, x))
            .expect("a plain branch is never dropped, so the union stays non-empty")
    }

    fn union_spine(&self, node_id: NodeId, out: &mut Vec<NodeId>) {
        if node_id.is_union(self) {
            self.union_spine(node_id.left(self), out);
            self.union_spine(node_id.right(self), out);
        } else {
            out.push(node_id);
        }
    }

    fn is_plain_branch(&self, node_id: NodeId) -> bool {
        !node_id.contains_lookaround(self)
            && !node_id.contains_tags(self)
            && !self.contains_anchors(node_id)
    }

    fn branch_covered(&mut self, branch: NodeId, plain: &[NodeId]) -> bool {
        if plain.is_empty() || branch.contains_tags(self) {
            return false;
        }
        let Some(relaxed) = self.relax_lookarounds(branch, &mut FxHashMap::default()) else {
            return false;
        };
        for &x in plain {
            let not_x = self.mk_compl(x);
            let diff = self.mk_inter(relaxed, not_x);
            if self.is_empty_lang(diff) == Some(true) {
                return true;
            }
        }
        false
    }

    fn relax_lookarounds(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> Option<NodeId> {
        if let Some(&r) = memo.get(&node_id) {
            return Some(r);
        }
        let r = match self.get_kind(node_id) {
            Kind::Pred => node_id,
            Kind::Begin | Kind::End => NodeId::EPS,
            Kind::Lookahead | Kind::Lookbehind => {
                let tail = node_id.right(self);
                if tail.is_missing() {
                    NodeId::EPS
                } else {
                    self.relax_lookarounds(tail, memo)?
                }
            }
            Kind::Concat | Kind::Union | Kind::Inter => {
                let (left, right) = (node_id.left(self), node_id.right(self));
                let new_left = self.relax_lookarounds(left, memo)?;
                let new_right = self.relax_lookarounds(right, memo)?;
                match self.get_kind(node_id) {
                    Kind::Concat => self.mk_concat(new_left, new_right),
                    Kind::Union => self.mk_union(new_left, new_right),
                    _ => self.mk_inter(new_left, new_right),
                }
            }
            Kind::Star => {
                let body = self.relax_lookarounds(node_id.left(self), memo)?;
                self.mk_star(body)
            }
            Kind::Compl => {
                let body = node_id.left(self);
                if body.contains_lookaround(self) || self.contains_anchors(body) {
                    return None;
                }
                node_id
            }
            Kind::Tag | Kind::Ordered => return None,
        };
        memo.insert(node_id, r);
        Some(r)
    }

    pub fn strip_lb(&mut self, node_id: NodeId) -> Result<NodeId, ResharpError> {
        if node_id.is_concat(self) && self.is_begin_only_shape(node_id.left(self)) {
            return self.strip_lb(node_id.right(self));
        }
        let result = self.strip_lb_inner(true, node_id, &mut FxHashMap::default())?;
        if self.contains_lookbehind(result) {
            return Err(ResharpError::UnsupportedPattern);
        }
        Ok(result)
    }

    fn strip_lb_inner(
        &mut self,
        allowed: bool,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> Result<NodeId, ResharpError> {
        if !self.contains_lookbehind(node_id) {
            return Ok(node_id);
        }
        if !allowed {
            return Result::Err(ResharpError::UnsupportedPattern);
        }
        if let Some(&r) = memo.get(&node_id) {
            return Ok(r);
        }
        let r = self.strip_lb_node(allowed, node_id, memo)?;
        memo.insert(node_id, r);
        Ok(r)
    }

    fn strip_lb_node(
        &mut self,
        allowed: bool,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> Result<NodeId, ResharpError> {
        if node_id.is_inter(self) {
            let left = self.strip_lb_inner(allowed, node_id.left(self), memo)?;
            let right = self.strip_lb_inner(allowed, node_id.right(self), memo)?;
            return Ok(self.mk_inter(left, right));
        }
        if node_id.is_union(self) {
            let left = self.strip_lb_inner(allowed, node_id.left(self), memo)?;
            let right = self.strip_lb_inner(allowed, node_id.right(self), memo)?;
            return Ok(self.mk_union(left, right));
        }
        match self.get_kind(node_id) {
            Kind::Compl => Result::Err(ResharpError::UnsupportedPattern),
            Kind::Concat => {
                let left = self.strip_lb_inner(allowed, node_id.left(self), memo)?;
                let right = self.strip_lb_inner(allowed, node_id.right(self), memo)?;
                Ok(self.mk_concat(left, right))
            }
            Kind::Lookbehind => {
                let prev = self.get_lookbehind_prev(node_id);
                if prev != NodeId::MISSING {
                    self.strip_lb_inner(allowed, prev, memo)
                } else {
                    Ok(NodeId::EPS)
                }
            }
            Kind::Lookahead if self.get_lookahead_tail(node_id).is_missing() => Ok(node_id),
            Kind::Lookahead => {
                let tail = self.get_lookahead_tail(node_id);
                let (lb, rest) = if tail.is_lookbehind(self) {
                    (tail, NodeId::EPS)
                } else if tail.is_concat(self) && tail.left(self).is_lookbehind(self) {
                    (tail.left(self), tail.right(self))
                } else {
                    return Ok(node_id);
                };
                let prev = self.get_lookbehind_prev(lb);
                if prev == NodeId::MISSING {
                    return Ok(node_id);
                }
                let rest = self.strip_lb_inner(allowed, rest, memo)?;
                let la_body = self.get_lookahead_inner(node_id);
                let bare_la = self.mk_lookahead(la_body, NodeId::MISSING, 0);
                let new_tail = self.mk_concat(prev, rest);
                Ok(self.mk_concat(bare_la, new_tail))
            }
            _ => Ok(node_id),
        }
    }

    // for prefix purposes we prune any \A leading paths
    pub fn nonbegins(&mut self, node_id: NodeId) -> NodeId {
        if !self.contains_anchors(node_id) {
            return node_id;
        }
        match self.get_kind(node_id) {
            Kind::Begin => NodeId::BOT,
            Kind::Concat => {
                let left = self.nonbegins(node_id.left(self));
                if left == NodeId::BOT {
                    return NodeId::BOT;
                }
                self.mk_concat(left, node_id.right(self))
            }
            Kind::Union => {
                let left = self.nonbegins(node_id.left(self));
                let right = self.nonbegins(node_id.right(self));
                self.mk_union(left, right)
            }
            _ => node_id,
        }
    }

    pub fn strip_prefix_safe(&mut self, node_id: NodeId) -> NodeId {
        if self.get_kind(node_id) != Kind::Concat {
            return node_id;
        }
        let head = node_id.left(self);
        if self.any_nonbegin_nullable(head) {
            self.strip_prefix_safe(node_id.right(self))
        } else {
            node_id
        }
    }
    pub fn prune_begin(&mut self, node_id: NodeId) -> NodeId {
        let mut memo = FxHashMap::default();
        self.prune_begin_memo(node_id, NodeId::BOT, &mut memo)
    }
    pub fn prune_begin_eps(&mut self, node_id: NodeId) -> NodeId {
        let mut memo = FxHashMap::default();
        self.prune_begin_memo(node_id, NodeId::EPS, &mut memo)
    }
    fn concat_spine_fold(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
        mut rec: impl FnMut(&mut Self, NodeId, &mut FxHashMap<NodeId, NodeId>) -> NodeId,
        mut combine: impl FnMut(&mut Self, NodeId, NodeId) -> NodeId,
    ) -> NodeId {
        let mut spine: Vec<NodeId> = Vec::new();
        let mut bottom = node_id;
        while self.get_kind(bottom) == Kind::Concat && !memo.contains_key(&bottom) {
            spine.push(bottom);
            bottom = bottom.right(self);
        }
        let mut acc = rec(self, bottom, memo);
        for &n in spine.iter().rev() {
            let l = rec(self, n.left(self), memo);
            acc = combine(self, l, acc);
            memo.insert(n, acc);
        }
        acc
    }

    fn prune_begin_memo(
        &mut self,
        node_id: NodeId,
        begin_repl: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        if let Some(&cached) = memo.get(&node_id) {
            return cached;
        }
        if self.get_kind(node_id) == Kind::Concat {
            return self.concat_spine_fold(
                node_id,
                memo,
                |b, n, m| b.prune_begin_memo(n, begin_repl, m),
                |b, l, acc| b.mk_concat(l, acc),
            );
        }
        let result = match self.get_kind(node_id) {
            Kind::Begin => begin_repl,
            Kind::Lookbehind => {
                if !node_id.right(self).is_missing() {
                    node_id
                } else {
                    self.prune_begin_memo(node_id.left(self), begin_repl, memo)
                }
            }
            Kind::Union => {
                let left = self.prune_begin_memo(node_id.left(self), begin_repl, memo);
                let right = self.prune_begin_memo(node_id.right(self), begin_repl, memo);
                self.mk_union(left, right)
            }
            Kind::Inter => {
                let left = self.prune_begin_memo(node_id.left(self), begin_repl, memo);
                let right = self.prune_begin_memo(node_id.right(self), begin_repl, memo);
                self.mk_inter(left, right)
            }
            _ => node_id,
        };
        memo.insert(node_id, result);
        result
    }

    pub fn normalize_rev(&mut self, node_id: NodeId, depth: usize) -> Result<NodeId, ResharpError> {
        let mut memo = std::collections::HashMap::new();
        self.normalize_rev_memo(node_id, depth == 0, &mut memo)
    }

    fn normalize_rev_memo(
        &mut self,
        node_id: NodeId,
        at_zero: bool,
        memo: &mut std::collections::HashMap<(NodeId, bool), NodeId>,
    ) -> Result<NodeId, ResharpError> {
        if !self.contains_look(node_id) && !self.contains_anchors(node_id) {
            return Ok(node_id);
        }
        if let Some(&cached) = memo.get(&(node_id, at_zero)) {
            return Ok(cached);
        }
        let result = match self.get_kind(node_id) {
            Kind::Concat => {
                let left = self.normalize_rev_memo(node_id.left(self), at_zero, memo)?;
                let right = self.normalize_rev_memo(node_id.right(self), false, memo)?;
                self.mk_concat(left, right)
            }
            Kind::Inter => {
                let left = self.normalize_rev_memo(node_id.left(self), false, memo)?;
                let right = self.normalize_rev_memo(node_id.right(self), false, memo)?;
                if at_zero {
                    if let Some(folded) = self.fold_zero_lb_into_inter(left, right)? {
                        let r = self.normalize_rev_memo(folded, true, memo)?;
                        memo.insert((node_id, at_zero), r);
                        return Ok(r);
                    }
                }
                let l_dist = self.union_has_leading_la(left);
                let r_dist = !l_dist && self.union_has_leading_la(right);
                if l_dist || r_dist {
                    let (u, other) = if l_dist { (left, right) } else { (right, left) };
                    let mut arms: Vec<NodeId> = Vec::new();
                    u.iter_union(self, &mut |_, v| arms.push(v));
                    let mut acc = NodeId::BOT;
                    for &v in arms.iter().rev() {
                        let inter = self.mk_inter(v, other);
                        acc = self.mk_union(inter, acc);
                    }
                    acc
                } else {
                    self.mk_inter(left, right)
                }
            }
            Kind::Union => {
                let left = self.normalize_rev_memo(node_id.left(self), at_zero, memo)?;
                let right = self.normalize_rev_memo(node_id.right(self), at_zero, memo)?;
                self.mk_union(left, right)
            }
            Kind::Lookbehind if at_zero => {
                let left = self.normalize_rev_memo(node_id.left(self), at_zero, memo)?;
                let right =
                    self.normalize_rev_memo(node_id.right(self).missing_to_eps(), at_zero, memo)?;
                let lbody_ts = self.mk_concat(NodeId::TS, left);
                let ltail_ts = self.mk_concat(NodeId::TS, right);
                self.mk_inter(lbody_ts, ltail_ts)
            }
            Kind::Lookbehind => {
                let left = self.normalize_rev_memo(node_id.left(self), at_zero, memo)?;
                let right = self.normalize_rev_memo(node_id.right(self), at_zero, memo)?;
                self.mk_lookbehind(left, right)
            }
            Kind::Lookahead if !self.get_lookahead_tail(node_id).is_missing() => {
                let body = self.get_lookahead_inner(node_id);
                let tail = self.get_lookahead_tail(node_id);
                let ntail = self.normalize_rev_memo(tail, false, memo)?;
                let extra = self.get_extra(node_id);
                if extra == u32::MAX {
                    self.mk_lookahead_internal(body, ntail, u32::MAX)
                } else {
                    self.mk_lookahead_nid(body, ntail, NullsId(extra))
                }
            }
            _ => node_id,
        };
        memo.insert((node_id, at_zero), result);
        Ok(result)
    }

    fn split_tail_la_union_arms(&mut self, node: NodeId) -> Option<Vec<NodeId>> {
        if !node.is_concat(self) {
            return None;
        }
        let mut heads: Vec<NodeId> = Vec::new();
        let mut last = node;
        while last.is_concat(self) {
            heads.push(last.left(self));
            last = last.right(self);
        }
        let fresh_la = |b: &Self, v: NodeId| {
            v.is_lookahead(b) && matches!(b.get_lookahead_rel(v), 0 | u32::MAX)
        };
        let anchored_la = |b: &Self, v: NodeId| {
            v.is_concat(b) && b.is_pure_anchor_chain(v.left(b)) && fresh_la(b, v.right(b))
        };
        if !last.is_union(self)
            || !last.any_union_component(self, |v| fresh_la(self, v) || anchored_la(self, v))
        {
            return None;
        }
        let mut arms: Vec<NodeId> = Vec::new();
        last.iter_union(self, &mut |_, v| arms.push(v));
        for a in &mut arms {
            for &h in heads.iter().rev() {
                *a = self.mk_concat(h, *a);
            }
        }
        Some(arms)
    }

    fn split_leading_lb(&self, node: NodeId) -> Option<(NodeId, NodeId)> {
        if node.is_lookbehind(self) {
            return Some((node, NodeId::EPS));
        }
        if node.is_concat(self) && node.left(self).is_lookbehind(self) {
            return Some((node.left(self), node.right(self)));
        }
        None
    }

    fn fold_zero_lb_into_inter(
        &mut self,
        left: NodeId,
        right: NodeId,
    ) -> Result<Option<NodeId>, ResharpError> {
        let (lb, rest, other) = match (self.split_leading_lb(left), self.split_leading_lb(right)) {
            (Some((lb, rest)), _) => (lb, rest, right),
            (None, Some((lb, rest))) => (lb, rest, left),
            (None, None) => return Ok(None),
        };
        let inner = self.get_lookbehind_inner(lb);
        let prev = self.get_lookbehind_prev(lb).missing_to_eps();
        if self.get_fixed_length(rest).is_none() {
            let prev_plus = self.mk_inter(prev, NodeId::TOPPLUS);
            let ts_prev_plus = self.mk_concat(NodeId::TS, prev_plus);
            let ts_inner = self.mk_concat(NodeId::TS, inner);
            let clash = self.mk_inter(ts_inner, ts_prev_plus);
            if self.is_empty_lang(clash) != Some(true) {
                return Err(ResharpError::UnsupportedPattern);
            }
            return match self.nullability(prev) {
                Nullability::NEVER => Ok(Some(NodeId::BOT)),
                Nullability::ALWAYS => {
                    let zw = self.mk_lookbehind(inner, NodeId::MISSING);
                    let body = self.mk_inter(other, rest);
                    Ok(Some(self.mk_concat(zw, body)))
                }
                _ => Err(ResharpError::UnsupportedPattern),
            };
        }
        let inner = self.mk_concat(inner, rest);
        let prev = self.mk_concat(prev, rest);
        let prev = self.mk_inter(other, prev);
        Ok(Some(self.mk_lookbehind(inner, prev)))
    }

    pub fn collect_der_targets(
        &mut self,
        der: TRegexId,
        path_set: TSetId,
        out: &mut Vec<(NodeId, TSetId)>,
    ) {
        match *self.get_tregex(der) {
            TRegex::Leaf(target) => {
                if let Some(entry) = out.iter_mut().find(|(t, _)| *t == target) {
                    entry.1 = self.solver().or_id(entry.1, path_set);
                } else {
                    out.push((target, path_set));
                }
            }
            TRegex::ITE(cond, then_b, else_b) => {
                let then_path = self.solver().and_id(path_set, cond);
                self.collect_der_targets(then_b, then_path, out);
                let not_cond = self.solver().not_id(cond);
                let else_path = self.solver().and_id(path_set, not_cond);
                self.collect_der_targets(else_b, else_path, out);
            }
        }
    }

    pub fn prefix_ts(&mut self, node_id: NodeId) -> NodeId {
        if node_id.is_concat(self) && node_id.left(self) == NodeId::BEGIN {
            node_id
        } else {
            self.mk_concat(NodeId::TS, node_id)
        }
    }

    pub fn strip_trailing_redundant_lookahead(&mut self, node_id: NodeId) -> Option<NodeId> {
        if !node_id.is_concat(self) {
            return None;
        }
        let mut spine: Vec<NodeId> = Vec::new();
        let mut cur = node_id;
        while cur.is_concat(self) {
            spine.push(cur);
            cur = cur.right(self);
        }
        let mut stripped: Option<NodeId> = None;
        for &n in spine.iter().rev() {
            let l = n.left(self);
            match stripped {
                Some(nr) => stripped = Some(self.mk_concat(l, nr)),
                None => {
                    let r = n.right(self);
                    if l.is_star(self) && self.is_redundant_tail_la(l, r) {
                        stripped = Some(l);
                    }
                }
            }
        }
        stripped
    }

    fn is_redundant_tail_la(&mut self, star: NodeId, la: NodeId) -> bool {
        if !la.is_lookahead(self) {
            return false;
        }
        if self.get_lookahead_tail(la) != NodeId::MISSING {
            return false;
        }
        if self.get_lookahead_rel_lo(la) != 0 {
            return false;
        }
        let inner = self.get_lookahead_inner(la);
        if !inner.is_concat(self) || inner.right(self) != NodeId::END {
            return false;
        }
        let compl = inner.left(self);
        if !compl.is_compl(self) {
            return false;
        }
        let negated = compl.left(self);
        if !negated.is_concat(self) || negated.right(self) != NodeId::TS {
            return false;
        }
        let forbidden = negated.left(self);
        let run = star.left(self);
        let run_compl = self.mk_compl(run);
        let diff = self.mk_inter(forbidden, run_compl);
        self.is_empty_lang(diff) == Some(true)
    }

    pub fn ts_rev_start(&mut self, node_id: NodeId) -> Result<NodeId, ResharpError> {
        let rev = self.reverse(node_id)?;
        let rev = self.normalize_rev(rev, 0)?;
        let with_ts = self.prefix_ts(rev);
        Ok(self.simplify_rev_initial(with_ts))
    }

    fn cached_reversed(&self, node_id: NodeId) -> Option<NodeId> {
        match self.reversed.get(node_id.0 as usize) {
            Some(&rev) if rev != NodeId::MISSING => Some(rev),
            _ => None,
        }
    }

    fn mk_concat_final_ts(&mut self, node: NodeId) -> NodeId {
        self.final_ts_depth += 1;
        let r = self.mk_concat(node, NodeId::TS);
        self.final_ts_depth -= 1;
        r
    }

    pub fn reverse(&mut self, node_id: NodeId) -> Result<NodeId, ResharpError> {
        self.building_reverse_depth += 1;
        let r = self.reverse_inner(node_id);
        self.building_reverse_depth -= 1;
        r
    }

    fn reverse_inner(&mut self, node_id: NodeId) -> Result<NodeId, ResharpError> {
        debug_assert!(node_id != NodeId::MISSING);
        if let Some(rev) = self.cached_reversed(node_id) {
            return Ok(rev);
        }
        if self.get_kind(node_id) == Kind::Concat {
            let mut spine: Vec<NodeId> = Vec::new();
            let mut bottom = node_id;
            while self.get_kind(bottom) == Kind::Concat && self.cached_reversed(bottom).is_none() {
                spine.push(bottom);
                bottom = bottom.right(self);
            }
            let mut pending = vec![self.reverse(bottom)?];
            for &n in spine.iter().rev() {
                let new_right = self.reverse(n.left(self))?;
                if !self.reverse_concat_is_plain(n, new_right) {
                    let acc = self.mk_concats(pending.drain(..));
                    let acc = self.reverse_concat(n, new_right, acc)?;
                    self.cache_reversed(n, acc);
                    pending.push(acc);
                } else {
                    pending.push(new_right);
                }
            }
            let acc = self.mk_concats(pending.drain(..));
            self.cache_reversed(node_id, acc);
            return Ok(acc);
        }
        let rw = match self.get_kind(node_id) {
            Kind::End => NodeId::BEGIN,
            Kind::Begin => NodeId::END,
            Kind::Pred | Kind::Tag => node_id,
            Kind::Concat => {
                let new_right = self.reverse(node_id.left(self))?;
                let new_left = self.reverse(node_id.right(self))?;
                self.reverse_concat(node_id, new_right, new_left)?
            }
            Kind::Union => {
                let left = self.reverse(node_id.left(self))?;
                let right = self.reverse(node_id.right(self))?;
                self.mk_union(left, right)
            }
            Kind::Inter => {
                let left = self.reverse(node_id.left(self))?;
                let right = self.reverse(node_id.right(self))?;
                self.mk_inter(left, right)
            }
            Kind::Star => {
                let body = self.reverse(node_id.left(self))?;
                self.mk_star(body)
            }
            Kind::Compl => {
                if self.contains_look(node_id.left(self)) {
                    return Err(ResharpError::UnsupportedPattern);
                }
                let body = self.reverse(node_id.left(self))?;
                self.mk_compl(body)
            }
            Kind::Lookbehind => {
                let prev = self.get_lookbehind_prev(node_id);
                let inner_id = self.get_lookbehind_inner(node_id);
                let rev_inner = self.reverse(inner_id)?;
                let rev_prev = if prev != NodeId::MISSING {
                    self.reverse(prev)?
                } else {
                    NodeId::MISSING
                };
                self.mk_lookahead(rev_inner, rev_prev, 0)
            }
            Kind::Lookahead => {
                let rel = self.get_lookahead_rel(node_id);
                // no nullability, we can write as intersection
                if rel == u32::MAX {
                    let lbody = self.get_lookahead_inner(node_id);
                    let ltail = self.get_lookahead_tail(node_id).missing_to_eps();
                    let rbody = self.reverse(lbody);
                    let rtail = self.reverse(ltail);
                    let rev = self.mk_lookbehind(rbody?, rtail?);
                    return Ok(self.cache_reversed(node_id, rev));
                }
                if rel != 0 {
                    return Err(ResharpError::UnsupportedPattern);
                }
                let tail_node = self.get_lookahead_tail(node_id);
                let rev_tail = if tail_node != NodeId::MISSING {
                    self.reverse(tail_node)?
                } else {
                    NodeId::MISSING
                };
                let inner_id = self.get_lookahead_inner(node_id);
                let rev_inner = self.reverse(inner_id)?;
                self.mk_lookbehind(rev_inner, rev_tail)
            }
            Kind::Ordered => {
                return Err(ResharpError::UnsupportedPattern);
            }
        };
        self.cache_reversed(node_id, rw);
        Ok(rw)
    }

    fn distribute_concat_over_union(&mut self, head: NodeId, node: NodeId) -> NodeId {
        if node.is_union(self) {
            let l = self.distribute_concat_over_union(head, node.left(self));
            let r = self.distribute_concat_over_union(head, node.right(self));
            self.mk_union(l, r)
        } else {
            self.mk_concat(head, node)
        }
    }

    fn reverse_concat_is_plain(&self, node_id: NodeId, new_right: NodeId) -> bool {
        if new_right.is_union(self) {
            let orig_left = node_id.left(self);
            let orig_right = node_id.right(self);
            let is_repeat_duplicate = orig_left == orig_right
                || (orig_right.is_concat(self) && orig_right.left(self) == orig_left);
            !(new_right.contains_lookbehind(self)
                || (is_repeat_duplicate && new_right.contains_lookaround(self)))
        } else {
            let orig_right = node_id.right(self);
            !(orig_right.is_union(self) && orig_right.contains_lookbehind(self))
        }
    }

    fn reverse_concat(
        &mut self,
        node_id: NodeId,
        new_right: NodeId,
        new_left: NodeId,
    ) -> Result<NodeId, ResharpError> {
        if self.reverse_concat_is_plain(node_id, new_right) {
            return Ok(self.mk_concat(new_left, new_right));
        }
        if new_right.is_union(self) {
            if !(new_left.is_ts() || self.is_zero_width_context_free(new_left)) {
                return Err(ResharpError::UnsupportedPattern);
            }
            let (ul, ur) = (new_right.left(self), new_right.right(self));
            let l = self.distribute_concat_over_union(new_left, ul);
            let r = self.distribute_concat_over_union(new_left, ur);
            return Ok(self.mk_union(l, r));
        }
        let union = node_id.right(self);
        if Some(new_left) == self.cached_reversed(union) {
            return Ok(self.mk_concat(new_left, new_right));
        }
        if !new_left.is_ts() {
            return Err(ResharpError::UnsupportedPattern);
        }
        let ul = self.reverse(union.left(self))?;
        let ur = self.reverse(union.right(self))?;
        let l = self.distribute_concat_over_union(new_left, ul);
        let r = self.distribute_concat_over_union(new_left, ur);
        Ok(self.mk_union(l, r))
    }

    pub(crate) fn mk_pred(&mut self, pred: TSetId) -> NodeId {
        let node = NodeKey {
            kind: Kind::Pred,
            left: NodeId::MISSING,
            right: NodeId::MISSING,
            extra: pred.0,
        };
        self.get_node_id(node)
    }

    pub fn mk_tag(&mut self, tag: u32) -> NodeId {
        let node = NodeKey {
            kind: Kind::Tag,
            left: NodeId::MISSING,
            right: NodeId::MISSING,
            extra: tag,
        };
        self.get_node_id(node)
    }

    pub fn push_tag_trailing(&mut self, node: NodeId, tag: u32) -> NodeId {
        match self.get_kind(node) {
            Kind::Concat => {
                let r = self.push_tag_trailing(node.right(self), tag);
                self.mk_concat(node.left(self), r)
            }
            Kind::Union => {
                let l = self.push_tag_trailing(node.left(self), tag);
                let r = self.push_tag_trailing(node.right(self), tag);
                self.mk_union(l, r)
            }
            Kind::Lookahead => {
                let body = self.get_lookahead_inner(node);
                let tail = self.get_lookahead_tail(node);
                let (body, tail) = if tail.is_missing() {
                    let t = self.mk_tag(tag);
                    (self.mk_concat(body, t), tail)
                } else {
                    (body, self.push_tag_trailing(tail, tag))
                };
                self.remake_lookahead(node, body, tail)
            }
            _ => {
                let t = self.mk_tag(tag);
                self.mk_concat(node, t)
            }
        }
    }

    fn remake_lookahead(&mut self, like: NodeId, body: NodeId, tail: NodeId) -> NodeId {
        let extra = self.get_extra(like);
        if extra == u32::MAX {
            self.mk_lookahead_internal(body, tail, u32::MAX)
        } else {
            self.mk_lookahead_nid(body, tail, NullsId(extra))
        }
    }

    pub fn mk_compl(&mut self, body: NodeId) -> NodeId {
        let key = NodeKey {
            kind: Kind::Compl,
            left: body,
            right: NodeId::MISSING,
            extra: u32::MAX,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        if body == NodeId::BOT {
            return NodeId::TS;
        }
        if body == NodeId::TS {
            return NodeId::BOT;
        }

        if let Some(contains_body) = body.is_contains(self) {
            if contains_body.is_pred(self) {
                let pred = contains_body.pred_tset(self);
                let notpred = self.mk_pred_not(pred);
                let node = self.mk_star(notpred);
                return self.init_as(key, node);
            } else if contains_body == NodeId::END {
                return self.init_as(key, NodeId::BOT);
            }
        };

        if body.is_compl(self) {
            return self.get_node(body).left;
        }

        self.get_node_id(key)
    }

    pub(crate) fn extract_nulls_mask(&mut self, body: NodeId, mask: Nullability) -> NodeId {
        let nid = self.get_nulls_id(body);
        let nref = self.mb.nb.nulls_entry_states(nid.0);
        let mut futures = NodeId::BOT;
        for n in nref.iter() {
            if !n.is_mask_nullable(mask) {
                continue;
            }

            let eff = if n.is_tail() {
                let rels = self.mb.nb.single_run(Nullability::ALWAYS, n.rel, u32::MAX);
                self.mk_lookahead_nid(NodeId::EPS, NodeId::MISSING, rels)
            } else {
                let rels = self.mb.nb.single_run(n.mask, n.rel, n.rel);
                self.mk_lookahead_nid(NodeId::EPS, NodeId::MISSING, rels)
            };
            futures = self.mk_union(futures, eff)
        }
        futures
    }

    /// used to determine len of lookahead
    pub fn strip_ts_max_len(&self, node: NodeId) -> Option<u32> {
        let mut cur = node;
        let mut total: u32 = 0;
        loop {
            if !cur.is_concat(self) {
                return None;
            }
            let r = cur.right(self);
            let (_, lmax) = self.get_min_max_length(cur.left(self));
            if lmax == u32::MAX {
                return None;
            }
            total = total.saturating_add(lmax);
            if r == NodeId::TS {
                return Some(total);
            }
            cur = r;
        }
    }

    fn peel_neg_la_inter_rest(&self, node: NodeId) -> Option<NodeId> {
        let l = self.get_left(node);
        let r = self.get_right(node);
        let is_neg_la_shape =
            |n: NodeId| n.is_compl(self) && self.strip_ts_max_len(self.get_left(n)).is_some();
        if is_neg_la_shape(l) {
            Some(r)
        } else if is_neg_la_shape(r) {
            Some(l)
        } else {
            None
        }
    }

    fn peel_head_pred(&self, node: NodeId) -> Option<(TSetId, NodeId)> {
        if node.is_pred(self) {
            Some((node.pred_tset(self), NodeId::EPS))
        } else if node.is_concat(self) && node.left(self).is_pred(self) {
            Some((node.left(self).pred_tset(self), node.right(self)))
        } else {
            None
        }
    }

    fn first_pred_set(&mut self, node: NodeId) -> Option<TSetId> {
        if node.is_pred(self) {
            return Some(node.pred_tset(self));
        }
        if node.is_concat(self) && node.left(self).is_pred(self) {
            return Some(node.left(self).pred_tset(self));
        }
        if node.is_kind(self, Kind::Union) {
            let l = self.first_pred_set(node.left(self))?;
            let r = self.first_pred_set(node.right(self))?;
            return Some(self.solver().or_id(l, r));
        }
        None
    }

    fn strip_end_from_la_head(&mut self, node: NodeId) -> NodeId {
        let (head, rest) = if node.is_concat(self) {
            (node.left(self), node.right(self))
        } else {
            (node, NodeId::EPS)
        };
        if !head.is_kind(self, Kind::Union) {
            return node;
        }
        let l = head.left(self);
        if !l.is_end() {
            return node;
        }
        let r = head.right(self);
        self.mk_concat(r, rest)
    }

    fn is_zero_width_context_free(&mut self, node: NodeId) -> bool {
        self.get_min_max_length(node) == (0, 0) && !node.contains_lookaround(self)
    }

    fn union_has_pending_tail_lookahead(&self, node: NodeId) -> bool {
        node.is_union(self)
            && node.any_union_component(self, |v| {
                let mut v = v;
                while v.is_concat(self) {
                    v = v.right(self);
                }
                v.is_lookahead(self) && !self.get_lookahead_tail(v).is_missing()
            })
    }

    fn union_has_fresh_lookahead(&self, node: NodeId) -> bool {
        if !node.contains_lookahead(self) {
            return false;
        }
        if node.is_union(self) {
            return self.union_has_fresh_lookahead(node.left(self))
                || self.union_has_fresh_lookahead(node.right(self));
        }
        let mut node = node;
        while node.is_concat(self) && !node.contains_lookbehind(self) {
            node = node.right(self);
        }
        if !node.is_lookahead(self) || self.get_lookahead_rel(node) != 0 {
            return false;
        }
        let mut tail = self.get_lookahead_tail(node);
        while tail.is_concat(self) && self.get_kind(tail.left(self)) == Kind::Tag {
            tail = tail.right(self);
        }
        tail.is_missing() || self.get_kind(tail) == Kind::Tag
    }

    pub fn union_has_center_nullable_lookahead_tail(&self, node: NodeId) -> bool {
        if !node.contains_lookahead(self) {
            return false;
        }
        if node.is_union(self) {
            return self.union_has_center_nullable_lookahead_tail(node.left(self))
                || self.union_has_center_nullable_lookahead_tail(node.right(self));
        }
        if !node.is_lookahead(self) {
            return false;
        }
        let tail = self.get_lookahead_tail(node);
        !tail.is_missing() && tail.is_center_nullable(self)
    }

    fn attempt_rw_concat_2(&mut self, head: NodeId, tail: NodeId) -> Option<NodeId> {
        if cfg!(feature = "norewrite") {
            return None;
        }
        if tail.is_lookbehind(self) {
            let tail_prev = self.get_lookbehind_prev(tail);
            if head.is_end() && (tail_prev.is_missing()) {
                return Some(self.mk_concat(tail, head));
            }
            if head.is_lookahead(self)
                && self.get_lookahead_rel(head) == 0
                && self.get_min_max_length(head) == (0, 0)
            {
                return Some(self.mk_concat(tail, head));
            }
            // (?<=a)(?<=b)x into (?<=(_*a&_*b))x
            if head.is_lookbehind(self) {
                let head_prev = self.get_lookbehind_prev(head);
                if (head_prev.is_missing()) && (tail_prev.is_missing()) {
                    let head_inner = self.get_lookbehind_inner(head).missing_to_eps();
                    let tail_inner = self.get_lookbehind_inner(tail).missing_to_eps();
                    let merged = self.mk_inter(head_inner, tail_inner);
                    return self.mk_lookbehind_internal(merged, NodeId::MISSING).ok();
                }
            }
            if tail_prev.is_missing() {
                let inner = self.get_lookbehind_inner(tail);
                let raw = if inner.is_concat(self) && inner.left(self) == NodeId::TS {
                    inner.right(self)
                } else {
                    inner
                };
                if head == raw {
                    return Some(head);
                }
                if head.is_pred(self) && raw.is_pred(self) {
                    let hp = head.pred_tset(self);
                    let rp = raw.pred_tset(self);
                    let not_rp = self.solver().not_id(rp);
                    let uncovered = self.solver().and_id(hp, not_rp);
                    if uncovered == TSetId::EMPTY {
                        return Some(head);
                    }
                }
            }
            if head.contains_lookahead(self) && head.contains_lookbehind(self) {
                return None;
            }
            if head.is_union(self) {
                return None;
            }
            let lbleft = self.mk_concat(head, self.get_lookbehind_prev(tail).missing_to_eps());
            return self
                .mk_lookbehind_internal(self.get_lookbehind_inner(tail).missing_to_eps(), lbleft)
                .ok();
        }
        if head.is_lookahead(self) {
            if tail == self.mk_opt(head) {
                return Some(head);
            }
            if tail == NodeId::BEGIN && self.get_min_max_length(head) == (0, 0) {
                return Some(self.mk_concat(NodeId::BEGIN, head));
            }
            let la_tail = self.get_lookahead_tail(head);
            let new_la_tail = self.mk_concat(la_tail.missing_to_eps(), tail);
            let la_body = self.get_lookahead_inner(head);
            // `(?=pL·L_rest)·pB·B_rest` to `(pL∩pB)·(?=L_rest)·B_rest`.
            let la_body = if self.get_min_length_only(new_la_tail) >= 1 {
                self.strip_end_from_la_head(la_body)
            } else {
                la_body
            };
            if la_body == NodeId::BOT {
                return Some(NodeId::BOT);
            }
            if let (Some(p_l), Some(p_b)) = (
                self.first_pred_set(la_body),
                self.first_pred_set(new_la_tail),
            ) {
                if self.solver().and_id(p_l, p_b) == TSetId::EMPTY {
                    return Some(NodeId::BOT);
                }
            }
            if let (Some((p_l, body_rest)), Some((p_b, tail_rest))) = (
                self.peel_head_pred(la_body),
                self.peel_head_pred(new_la_tail),
            ) {
                let p = self.solver().and_id(p_l, p_b);
                let merged = self.mk_pred(p);
                if merged == NodeId::BOT {
                    return Some(NodeId::BOT);
                }
                let new_la = if body_rest == NodeId::EPS {
                    NodeId::EPS
                } else {
                    self.mk_lookahead(body_rest, NodeId::MISSING, 0)
                };
                let after = self.mk_concat(new_la, tail_rest);
                return Some(self.mk_concat(merged, after));
            }

            if la_body.is_concat(self)
                && la_body.right(self).is_end()
                && la_body.left(self).is_compl(self)
                && !new_la_tail.contains_lookahead(self)
            {
                let not_p_ts = la_body.left(self); // ~(P·_*)
                if let Some(p_max) = self.strip_ts_max_len(not_p_ts.left(self)) {
                    let (tail_min, _) = self.get_min_max_length(new_la_tail);
                    if p_max <= tail_min {
                        return Some(self.mk_inter(not_p_ts, new_la_tail));
                    }
                }
            }

            if new_la_tail.is_center_nullable(self) {
                let head_rel = self.get_lookahead_rel(head);
                let tail_zero_width = self.get_min_max_length(new_la_tail) == (0, 0)
                    && self.nullability(new_la_tail) == Nullability::ALWAYS;
                let keep_rels =
                    head_rel != u32::MAX && (self.is_always_nullable(la_body) || tail_zero_width);
                let la_new = if keep_rels {
                    let rels = NullsId(self.get_extra(head));
                    self.mk_lookahead_nid(la_body, new_la_tail, rels)
                } else {
                    self.mk_lookahead_internal(la_body, new_la_tail, u32::MAX)
                };
                return Some(la_new);
            }
            let la_rel = self.get_lookahead_rel(head);
            let la_rel = if new_la_tail.is_kind(self, Kind::Lookahead) {
                let tail_rel = self.get_lookahead_rel(new_la_tail);
                tail_rel.saturating_add(la_rel)
            } else {
                u32::MAX
            };

            return Some(self.mk_lookahead_internal(la_body, new_la_tail, la_rel));
        }

        if head.is_kind(self, Kind::End) && tail == NodeId::TS {
            return Some(head);
        }

        if head == NodeId::TS
            && !tail.contains_tags(self)
            && self.nullability(tail) == Nullability::ALWAYS
        {
            return Some(NodeId::TS);
        }

        if tail == NodeId::TS
            && !head.contains_tags(self)
            && self.nullability(head) == Nullability::ALWAYS
        {
            return Some(NodeId::TS);
        }

        if head.is_inter(self) && tail == NodeId::TS {
            let mut alltopstar = true;
            head.iter_inter(
                self,
                &mut (|b, v| {
                    alltopstar &= b.ends_with_ts(v);
                }),
            );

            if alltopstar {
                return Some(head);
            }
        }

        if head.is_star(self) && head == tail {
            return Some(head);
        }

        None
    }

    fn is_zero_width_lookaround(&self, node: NodeId) -> bool {
        let bare_la = node.is_lookahead(self)
            && self.get_lookahead_tail(node).is_missing()
            && self.get_lookahead_rel(node) == 0;
        let bare_lb = node.is_lookbehind(self) && self.get_lookbehind_prev(node).is_missing();
        (bare_la || bare_lb) && !node.contains_tags(self)
    }

    fn attempt_rw_union_2(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        self.attempt_rw_2_guarded(
            Kind::Union,
            "|",
            left,
            right,
            Self::attempt_rw_union_2_inner,
        )
    }

    fn star_absorbs_chain(&self, star: NodeId, chain: NodeId) -> bool {
        let body = self.get_left(star);
        if body.contains_lookaround(self) || body.contains_tags(self) {
            return false;
        }
        let mut cur = chain;
        loop {
            let (factor, rest) = if self.get_kind(cur) == Kind::Concat {
                (self.get_left(cur), Some(self.get_right(cur)))
            } else {
                (cur, None)
            };
            if !self.is_body_or_opt_body(factor, body) {
                return false;
            }
            match rest {
                Some(r) => cur = r,
                None => return true,
            }
        }
    }

    fn is_body_or_opt_body(&self, factor: NodeId, body: NodeId) -> bool {
        if factor == body {
            return true;
        }
        if self.get_kind(factor) != Kind::Union {
            return false;
        }
        let (l, r) = (self.get_left(factor), self.get_right(factor));
        (l == NodeId::EPS && r == body) || (r == NodeId::EPS && l == body)
    }

    fn attempt_rw_union_2_inner(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        use Kind::*;

        if cfg!(feature = "norewrite") {
            return None;
        }
        if left == right {
            return Some(left);
        }

        if left.is_star(self) && self.star_absorbs_chain(left, right) {
            return Some(left);
        }
        if right.is_star(self) && self.star_absorbs_chain(right, left) {
            return Some(right);
        }

        if right.is_inter(self) && right.any_inter_component(self, |v| v == left) {
            return Some(left);
        }
        if right.is_union(self) && right.any_union_component(self, |v| v == left) {
            return Some(right);
        }

        if left.is_pred(self) && right.is_pred(self) {
            let l = left.pred_tset(self);
            let r = right.pred_tset(self);
            let solver = self.solver();
            let psi = solver.or_id(l, r);
            let rewrite = self.mk_pred(psi);
            return Some(rewrite);
        }

        if left == NodeId::EPS && self.is_zero_width_lookaround(right) {
            return Some(left);
        }
        if right == NodeId::EPS && self.is_zero_width_lookaround(left) {
            return Some(right);
        }

        if left == NodeId::EPS && self.nullability(right) == Nullability::ALWAYS {
            let right_nulls_id = self.get_nulls_id(right);
            if self.mb.nb.contains_rel_unconditionally(right_nulls_id, 0) {
                return Some(right);
            }
        }

        if left.is_lookahead(self) && right.is_lookahead(self) {
            let lb = left.left(self);
            let lt = left.right(self);
            let lrel_extra = left.extra(self);

            let rb = right.left(self);
            let rt = right.right(self);
            let rrel_extra = right.extra(self);

            if lrel_extra == rrel_extra && lt.is_missing() && rt.is_missing() {
                let unioned = self.mk_union(lb, rb);
                let node = if lrel_extra == u32::MAX {
                    self.mk_lookahead_internal(unioned, NodeId::MISSING, u32::MAX)
                } else {
                    let rels = NullsId(lrel_extra);
                    let lo = self.mb.nb.min_rel(rels);
                    let hi = self.mb.nb.max_rel(rels);
                    if lo == hi {
                        self.mk_lookahead_internal(unioned, NodeId::MISSING, hi)
                    } else {
                        self.mk_lookahead_nid(unioned, NodeId::MISSING, rels)
                    }
                };
                return Some(node);
            }
        }

        if right.is_kind(self, Concat) {
            if left == NodeId::END
                && right.left(self) == NodeId::END
                && self.nullability(right).has(Nullability::END)
            {
                return Some(right);
            }
            // .*|.*a.* => .*(a.*|)
            if left == right.left(self) {
                let rhs = self.mk_union(NodeId::EPS, right.right(self));
                let rw = self.mk_concat(left, rhs);
                return Some(rw);
            }
            if left.is_kind(self, Concat) {
                let head1 = left.left(self);
                let head2 = right.left(self);

                if head1 == head2 {
                    let mut heads = Vec::new();
                    let (mut l, mut r) = (left, right);
                    let mut result = loop {
                        if l > r {
                            std::mem::swap(&mut l, &mut r);
                        }
                        if l == r {
                            break l;
                        }
                        let key = NodeKey {
                            kind: Union,
                            left: l,
                            right: r,
                            extra: u32::MAX,
                        };
                        if let Some(&cached) = self.key_is_created(&key) {
                            break cached;
                        }
                        if !l.is_kind(self, Concat)
                            || !r.is_kind(self, Concat)
                            || l.left(self) != r.left(self)
                        {
                            break self.mk_union(l, r);
                        }
                        let head = l.left(self);
                        let t1 = l.right(self);
                        let t2 = r.right(self);
                        if head == NodeId::TS {
                            if t2.has_concat_tail(self, t1) {
                                break l;
                            }
                            if t1.has_concat_tail(self, t2) {
                                break r;
                            }
                        }
                        heads.push((head, key));
                        l = t1;
                        r = t2;
                    };
                    for (head, key) in heads.into_iter().rev() {
                        result = self.mk_concat(head, result);
                        self.merged_optional_prefix_heads.insert(result);
                        self.init_as(key, result);
                    }
                    return Some(result);
                }

                // (\A)X | (?<=R)X => (?<=R|\A)X
                {
                    let t1 = left.right(self);
                    let t2 = right.right(self);
                    if t1 == t2 {
                        let begin_lb = (head1 == NodeId::BEGIN
                            && head2.is_kind(self, Kind::Lookbehind))
                            || (head2 == NodeId::BEGIN && head1.is_kind(self, Kind::Lookbehind));
                        if begin_lb {
                            let un = self.mk_union(head1, head2);
                            return Some(self.mk_concat(un, t1));
                        }
                    }
                }
            }
            if left.is_pred(self) && left == right.left(self) {
                let un = self.mk_opt(right.right(self));
                let conc = self.mk_concat(left, un);
                return Some(conc);
            }
        }

        if left == NodeId::EPS && right.is_plus(self) {
            let result = self.mk_star(right.left(self));
            return Some(result);
        }

        // (.*&X{19}_*&C) | (.*&X{20}_*&C) => (.*&X{19}_*&C)
        if left.is_inter(self) && right.is_inter(self) {
            if let Some(rw) = self.try_subsume_inter_union(left, right) {
                return Some(rw);
            }
        }

        None
    }

    fn collect_inter_components(&self, node: NodeId, out: &mut Vec<NodeId>) {
        let mut curr = node;
        while curr.is_inter(self) {
            out.push(self.get_left(curr));
            curr = self.get_right(curr);
        }
        out.push(curr);
    }

    fn as_pred_chain_star(&self, node: NodeId) -> Option<(bool, TSetId, NodeId, u32)> {
        let mut curr = node;
        let has_prefix = curr.is_concat(self) && self.get_left(curr) == NodeId::TS;
        if has_prefix {
            curr = self.get_right(curr);
        }
        let mut count = 0u32;
        let mut pred_set = None;
        while curr.is_concat(self) {
            let head = self.get_left(curr);
            if !head.is_pred(self) {
                return None;
            }
            let ps = head.pred_tset(self);
            match pred_set {
                None => pred_set = Some(ps),
                Some(existing) => {
                    if existing != ps {
                        return None;
                    }
                }
            }
            curr = self.get_right(curr);
            count += 1;
        }
        if count == 0 || !curr.is_star(self) {
            return None;
        }
        Some((has_prefix, pred_set.unwrap(), curr, count))
    }

    fn is_sorted_subset(sub: &[NodeId], sup: &[NodeId]) -> bool {
        let mut j = 0;
        for &s in sub {
            while j < sup.len() && sup[j] < s {
                j += 1;
            }
            if j >= sup.len() || sup[j] != s {
                return false;
            }
            j += 1;
        }
        true
    }

    fn try_subsume_inter_union(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        if !left.is_inter(self) || !right.is_inter(self) {
            return None;
        }

        let mut lc: Vec<NodeId> = Vec::new();
        let mut rc: Vec<NodeId> = Vec::new();
        self.collect_inter_components(left, &mut lc);
        self.collect_inter_components(right, &mut rc);

        if lc.len() <= rc.len() && Self::is_sorted_subset(&lc, &rc) {
            return Some(left);
        }
        if rc.len() <= lc.len() && Self::is_sorted_subset(&rc, &lc) {
            return Some(right);
        }

        if lc.len() == rc.len() {
            let mut diff_idx = None;
            for i in 0..lc.len() {
                if lc[i] != rc[i] {
                    if diff_idx.is_some() {
                        return None;
                    }
                    diff_idx = Some(i);
                }
            }
            if let Some(idx) = diff_idx {
                let a = lc[idx];
                let b = rc[idx];
                if let (Some((pfa, pa, sa, ca)), Some((pfb, pb, sb, cb))) =
                    (self.as_pred_chain_star(a), self.as_pred_chain_star(b))
                {
                    let star_body = sa.left(self);
                    let subset_ok = star_body.is_pred(self) && {
                        let star_pred = star_body.pred_tset(self);
                        self.solver().contains_id(star_pred, pa)
                    };
                    if pfa == pfb && pa == pb && sa == sb && ca != cb && subset_ok {
                        return if ca < cb { Some(left) } else { Some(right) };
                    }
                }
            }
        }

        None
    }

    fn attempt_rw_inter_2(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        self.attempt_rw_2_guarded(
            Kind::Inter,
            "&",
            left,
            right,
            Self::attempt_rw_inter_2_inner,
        )
    }

    fn attempt_rw_2_guarded(
        &mut self,
        kind: Kind,
        op_sym: &str,
        left: NodeId,
        right: NodeId,
        inner: fn(&mut Self, NodeId, NodeId) -> Option<NodeId>,
    ) -> Option<NodeId> {
        #[cfg(feature = "reentrant-assert")]
        if !self.rw_active.insert((kind, left, right)) {
            if cfg!(debug_assertions) {
                panic!(
                    "reentrant {kind:?} rewrite {:?} {op_sym} {:?}, this is a bug, please file an issue with the pattern",
                    self.pp(left),
                    self.pp(right)
                );
            }
            return None;
        }
        let r = inner(self, left, right);
        #[cfg(feature = "reentrant-assert")]
        self.rw_active.remove(&(kind, left, right));
        r
    }

    fn concat_elems(&self, node: NodeId) -> Vec<NodeId> {
        let mut elems = Vec::new();
        let mut cur = node;
        while self.get_kind(cur) == Kind::Concat {
            elems.push(cur.left(self));
            cur = cur.right(self);
        }
        elems.push(cur);
        elems
    }

    fn factor_common_fixed_suffix(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        if !left.is_concat(self) || !right.is_concat(self) {
            return None;
        }
        if left.contains_lookaround(self)
            || right.contains_lookaround(self)
            || left.contains_tags(self)
            || right.contains_tags(self)
        {
            return None;
        }
        let (ls, rs) = (self.concat_elems(left), self.concat_elems(right));
        let max = ls.len().min(rs.len());
        let mut k = 0;
        while k < max
            && ls[ls.len() - 1 - k] == rs[rs.len() - 1 - k]
            && self.get_fixed_length(ls[ls.len() - 1 - k]).is_some()
        {
            k += 1;
        }
        if k == 0 {
            return None;
        }
        let head_l = self.mk_concats(ls[..ls.len() - k].iter().copied());
        let head_r = self.mk_concats(rs[..rs.len() - k].iter().copied());
        let tail = self.mk_concats(ls[ls.len() - k..].iter().copied());
        let heads = self.mk_inter(head_l, head_r);
        Some(self.mk_concat(heads, tail))
    }

    fn pure_for_derivative(&self, node: NodeId) -> bool {
        !node.contains_lookaround(self) && !node.contains_tags(self) && !self.contains_anchors(node)
    }

    fn derivative_targets(&mut self, node: NodeId) -> Option<Vec<(NodeId, TSetId)>> {
        let der = self.der(node, Nullability::CENTER).ok()?;
        let mut targets = Vec::new();
        self.collect_der_targets(der, TSetId::FULL, &mut targets);
        Some(targets)
    }

    fn nullable_byte_set(&mut self, node: NodeId) -> Option<TSetId> {
        let targets = self.derivative_targets(node)?;
        let mut out = TSetId::EMPTY;
        for (t, set) in targets {
            if self.nullability(t).has(Nullability::CENTER) {
                out = self.solver().or_id(out, set);
            }
        }
        Some(out)
    }

    fn pred_inter_by_derivative(&mut self, p: NodeId, x: NodeId) -> Option<NodeId> {
        if !p.is_pred(self) || !self.pure_for_derivative(x) {
            return None;
        }
        let nullable = self.nullable_byte_set(x)?;
        let head = p.pred_tset(self);
        let psi = self.solver().and_id(head, nullable);
        if self.solver().is_empty_id(psi) {
            return Some(NodeId::BOT);
        }
        Some(self.mk_pred(psi))
    }

    fn chain_inter_by_derivative(&mut self, mut chain: NodeId, mut x: NodeId) -> Option<NodeId> {
        let mut heads = Vec::new();
        while let Some((head_node, tail, t)) = self.peel_chain_head(chain, x) {
            heads.push(head_node);
            chain = tail;
            x = t;
        }
        if heads.is_empty() {
            return None;
        }
        heads.push(self.mk_inter(chain, x));
        Some(self.mk_concats(heads.into_iter()))
    }

    fn peel_chain_head(&mut self, chain: NodeId, x: NodeId) -> Option<(NodeId, NodeId, NodeId)> {
        if !chain.is_concat(self) || !chain.left(self).is_pred(self) || !self.pure_for_derivative(x)
        {
            return None;
        }
        let head = chain.left(self).pred_tset(self);
        let tail = chain.right(self);
        let targets = self.derivative_targets(x)?;
        let mut hits = Vec::new();
        for (t, set) in targets {
            let part = self.solver().and_id(head, set);
            if !self.solver().is_empty_id(part) {
                hits.push((t, part));
            }
        }
        let &[(t, part)] = hits.as_slice() else {
            return None;
        };
        Some((self.mk_pred(part), tail, t))
    }

    fn attempt_rw_inter_2_inner(&mut self, left: NodeId, right: NodeId) -> Option<NodeId> {
        if cfg!(feature = "norewrite") {
            return None;
        }
        if left == right {
            return Some(left);
        }
        if right.is_inter(self) && right.any_inter_component(self, |v| v == left) {
            return Some(right);
        }
        if right.is_union(self) && right.any_union_component(self, |v| v == left) {
            return Some(left);
        }

        {
            let (l_min, l_max) = self.get_min_max_length(left);
            let (r_min, r_max) = self.get_min_max_length(right);
            if l_max < r_min || r_max < l_min {
                return Some(NodeId::BOT);
            }
        }

        for (e, other) in [(left, right), (right, left)] {
            if e.is_eps() {
                if let Some(rw) = self.eps_restrict(other) {
                    return Some(rw);
                }
            }
        }

        if left.is_pred(self) && right.is_pred(self) {
            let l = left.pred_tset(self);
            let r = right.pred_tset(self);
            let solver = self.solver();
            let psi = solver.and_id(l, r);
            let rewrite = self.mk_pred(psi);
            return Some(rewrite);
        }

        for (p, x) in [(left, right), (right, left)] {
            if let Some(rw) = self.pred_inter_by_derivative(p, x) {
                return Some(rw);
            }
            if let Some(rw) = self.chain_inter_by_derivative(p, x) {
                return Some(rw);
            }
        }

        for (a, b) in [(left, right), (right, left)] {
            if a.is_pred(self) && b.is_compl(self) {
                let cbody = b.left(self);
                if cbody.is_concat(self)
                    && cbody.right(self) == NodeId::TS
                    && cbody.left(self).is_pred(self)
                {
                    let q = a.pred_tset(self);
                    let p = cbody.left(self).pred_tset(self);
                    let solver = self.solver();
                    let notp = solver.not_id(p);
                    let anded = solver.and_id(q, notp);
                    return Some(self.mk_pred(anded));
                }
            }
        }

        if left.is_concat(self)
            && right.is_concat(self)
            && left.left(self) == right.left(self)
            && left.left(self).is_pred(self)
        {
            let new_right = self.mk_inter(left.right(self), right.right(self));
            return Some(self.mk_concat(left.left(self), new_right));
        }

        if let Some(rw) = self.factor_common_fixed_suffix(left, right) {
            return Some(rw);
        }

        if right.is_compl(self) && right.left(self) == left {
            return Some(NodeId::BOT);
        }

        if left.is_compl(self) && right.is_compl(self) {
            let bodies = self.mk_union(left.left(self), right.left(self));
            return Some(self.mk_compl(bodies));
        }

        if left == NodeId::TOPPLUS {
            if right.is_pred_star(self).is_some() {
                let newloop = self.mk_plus(right.left(self));
                return Some(newloop);
            }
            if self.get_min_max_length(right).0 >= 1 {
                return Some(right);
            }
            if right.is_kind(self, Kind::Lookahead) && self.get_lookahead_tail(right).is_missing() {
                return Some(NodeId::BOT);
            }
            if right.is_kind(self, Kind::Concat) {}
        }

        for (u, other) in [(left, right), (right, left)] {
            let fresh_la = |b: &Self, v: NodeId| {
                v.is_lookahead(b) && matches!(b.get_lookahead_rel(v), 0 | u32::MAX)
            };
            if !other.contains_lookahead(self)
                && u.is_union(self)
                && u.any_union_component(self, |v| {
                    fresh_la(self, v) || (v.is_concat(self) && fresh_la(self, v.left(self)))
                })
            {
                let mut acc = NodeId::BOT;
                u.iter_union(self, &mut |b, v| {
                    let inter = b.mk_inter(v, other);
                    acc = b.mk_union(inter, acc);
                });
                return Some(acc);
            }
        }

        for (c, other) in [(left, right), (right, left)] {
            if !other.contains_lookahead(self) {
                if let Some(arms) = self.split_tail_la_union_arms(c) {
                    let mut acc = NodeId::BOT;
                    for &arm in arms.iter().rev() {
                        let inter = self.mk_inter(arm, other);
                        acc = self.mk_union(inter, acc);
                    }
                    return Some(acc);
                }
            }
        }

        {
            let safe_la_rel = |b: &Self, la: NodeId| {
                let rel = b.get_lookahead_rel(la);
                rel == 0 || rel == u32::MAX
            };
            let l_is_la = left.is_lookahead(self) && safe_la_rel(self, left);
            let r_is_la = right.is_lookahead(self) && safe_la_rel(self, right);
            let l_is_cla = !l_is_la
                && left.is_concat(self)
                && left.left(self).is_lookahead(self)
                && safe_la_rel(self, left.left(self));
            let r_is_cla = !r_is_la
                && right.is_concat(self)
                && right.left(self).is_lookahead(self)
                && safe_la_rel(self, right.left(self));
            let anchor_la = |b: &Self, v: NodeId| {
                v.is_concat(b)
                    && b.is_pure_anchor_chain(v.left(b))
                    && v.right(b).is_lookahead(b)
                    && safe_la_rel(b, v.right(b))
            };
            let l_is_ala = !l_is_la && !l_is_cla && anchor_la(self, left);
            let r_is_ala = !r_is_la && !r_is_cla && anchor_la(self, right);
            if l_is_la || r_is_la || l_is_cla || r_is_cla || l_is_ala || r_is_ala {
                let (la_node, other, concat_body, anchors) = if r_is_la {
                    (right, left, NodeId::MISSING, NodeId::EPS)
                } else if l_is_la {
                    (left, right, NodeId::MISSING, NodeId::EPS)
                } else if r_is_cla {
                    (right.left(self), left, right.right(self), NodeId::EPS)
                } else if l_is_cla {
                    (left.left(self), right, left.right(self), NodeId::EPS)
                } else if r_is_ala {
                    (right.right(self), left, NodeId::MISSING, right.left(self))
                } else {
                    (left.right(self), right, NodeId::MISSING, left.left(self))
                };
                let la_body = la_node.left(self);
                let la_tail = self.get_lookahead_tail(la_node).missing_to_eps();
                let la_tail = self.mk_concat(anchors, la_tail);
                let inter_right = if concat_body.is_missing() {
                    la_tail
                } else {
                    self.mk_concat(la_tail, concat_body)
                };
                let new_body = self.mk_inter(other, inter_right);
                let la_rel = self.get_lookahead_rel(la_node);
                let new_rel = if la_rel == u32::MAX { 0 } else { la_rel };
                let la = self.mk_lookahead_internal(la_body, NodeId::MISSING, new_rel);
                return Some(self.mk_concat(la, new_body));
            }
        }

        if right.is_compl(self) {
            let compl_body = right.left(self);
            if left == compl_body {
                return Some(NodeId::BOT);
            }
            if compl_body.is_concat(self) {
                let compl_head = compl_body.left(self);
                if compl_body.right(self) == NodeId::TS && compl_head == left {
                    return Some(NodeId::BOT);
                }
            }
        }

        if let Some(pleft) = left.is_pred_star(self) {
            if let Some(pright) = right.is_pred_star(self) {
                let merged = self.mk_inter(pleft, pright);
                return Some(self.mk_star(merged));
            }
        }

        for (star, other) in [(left, right), (right, left)] {
            if star.is_pred_star(self).is_some()
                && other.is_union(self)
                && other.contains_lookahead(self)
            {
                let l = self.mk_inter(star, other.left(self));
                let r = self.mk_inter(star, other.right(self));
                return Some(self.mk_union(l, r));
            }
            if star.is_pred_star(self).is_some()
                && other.is_concat(self)
                && other.right(self).contains_lookahead(self)
            {
                let ol = other.left(self);
                let or = other.right(self);
                let nl = self.mk_inter(star, ol);
                let nr = self.mk_inter(star, or);
                return Some(self.mk_concat(nl, nr));
            }
        }

        for (star, lb) in [(left, right), (right, left)] {
            if star.is_star(self) && lb.is_lookbehind(self) {
                return Some(lb);
            }
        }

        for (star, pred) in [(left, right), (right, left)] {
            if let Some(star_pred) = star.is_pred_star(self) {
                if pred.is_pred(self) {
                    let sp = star_pred.pred_tset(self);
                    let op = pred.pred_tset(self);
                    if self.solver().and_id(sp, op) == TSetId::EMPTY {
                        return Some(NodeId::BOT);
                    }
                }
            }
        }

        {
            let l_union_lb = self.union_has_leading_lb(left);
            let r_union_lb = self.union_has_leading_lb(right);
            if l_union_lb || r_union_lb {
                let (u, other) = if l_union_lb {
                    (left, right)
                } else {
                    (right, left)
                };
                let mut acc = NodeId::BOT;
                u.iter_union(self, &mut |b, v| {
                    let inter = b.mk_inter(v, other);
                    acc = b.mk_union(inter, acc);
                });
                return Some(acc);
            }
        }

        {
            let l_is_clb = left.is_concat(self)
                && left.left(self).is_lookbehind(self)
                && self.lookbehind_prev_missing(left.left(self));
            let r_is_clb = right.is_concat(self)
                && right.left(self).is_lookbehind(self)
                && self.lookbehind_prev_missing(right.left(self));
            if l_is_clb || r_is_clb {
                let (lb, body) = if l_is_clb && r_is_clb {
                    let lb1 = left.left(self);
                    let lb2 = right.left(self);
                    let inner = self.mk_inter(
                        self.get_lookbehind_inner(lb1),
                        self.get_lookbehind_inner(lb2),
                    );
                    let lb = self.mk_lookbehind_internal(inner, NodeId::MISSING).unwrap();
                    let body = self.mk_inter(left.right(self), right.right(self));
                    (lb, body)
                } else if l_is_clb {
                    let lb = left.left(self);
                    let body = self.mk_inter(left.right(self), right);
                    (lb, body)
                } else {
                    let lb = right.left(self);
                    let body = self.mk_inter(left, right.right(self));
                    (lb, body)
                };
                return Some(self.mk_concat(lb, body));
            }
        }

        {
            let l_is_clb_star = right.is_star(self)
                && left.is_concat(self)
                && left.left(self).is_lookbehind(self)
                && !self.lookbehind_prev_missing(left.left(self));
            let r_is_clb_star = left.is_star(self)
                && right.is_concat(self)
                && right.left(self).is_lookbehind(self)
                && !self.lookbehind_prev_missing(right.left(self));
            if l_is_clb_star || r_is_clb_star {
                let (lb_side, star) = if l_is_clb_star {
                    (left, right)
                } else {
                    (right, left)
                };
                let lb = lb_side.left(self);
                let tail = lb_side.right(self);
                let prev = self.get_lookbehind_prev(lb);
                let body = self.get_lookbehind_inner(lb);
                let new_prev = self.mk_inter(prev, star);
                let new_lb = self.mk_lookbehind_internal(body, new_prev).unwrap();
                let new_tail = self.mk_inter(tail, star);
                return Some(self.mk_concat(new_lb, new_tail));
            }
        }

        for (side, other) in [(left, right), (right, left)] {
            if self.has_nullable_tail_la(side) {
                let (body, la) = self.strip_trailing_la(side);
                let la_body = self.get_lookahead_inner(la);
                let tail = self.get_lookahead_tail(la);
                let rel = self.get_lookahead_rel(la);
                let tail_plus = self.mk_inter(tail, NodeId::TOPPLUS);
                let la_now = self.mk_lookahead_internal(la_body, NodeId::MISSING, 0);
                let la_later = self.mk_lookahead_internal(la_body, tail_plus, rel);
                let now = self.mk_concat(body, la_now);
                let later = self.mk_concat(body, la_later);
                let now = self.mk_inter(other, now);
                let later = self.mk_inter(other, later);
                return Some(self.mk_union(now, later));
            }
        }

        {
            let l_has_la = self.has_trailing_la(left);
            let r_has_la = self.has_trailing_la(right);
            let l_rel = if l_has_la {
                self.trailing_la_rel(left)
            } else {
                0
            };
            let r_rel = if r_has_la {
                self.trailing_la_rel(right)
            } else {
                0
            };
            let rel_ok = if l_has_la && r_has_la {
                l_rel == r_rel
            } else {
                let rel = if l_has_la { l_rel } else { r_rel };
                rel == 0 || rel == u32::MAX
            };
            if (l_has_la || r_has_la) && rel_ok {
                let (body, la) = if l_has_la && r_has_la {
                    let (lbody, l_la) = self.strip_trailing_la(left);
                    let (rbody, r_la) = self.strip_trailing_la(right);
                    let inner = self.mk_inter(
                        self.get_lookahead_inner(l_la),
                        self.get_lookahead_inner(r_la),
                    );
                    let la = self.mk_lookahead_internal(inner, NodeId::MISSING, l_rel);
                    let body = self.mk_inter(lbody, rbody);
                    (body, la)
                } else if l_has_la {
                    let (lbody, la) = self.strip_trailing_la(left);
                    let body = self.mk_inter(lbody, right);
                    (body, la)
                } else {
                    let (rbody, la) = self.strip_trailing_la(right);
                    let body = self.mk_inter(left, rbody);
                    (body, la)
                };
                return Some(self.mk_concat(body, la));
            }
        }

        None
    }

    fn trailing_la_rel(&self, node: NodeId) -> u32 {
        let end = match self.get_kind(node) {
            Kind::Concat => self.get_concat_end(node),
            _ => node,
        };
        self.get_lookahead_rel(end)
    }

    fn has_delayed_la(&self, node: NodeId) -> bool {
        if !node.contains_lookahead(self) {
            return false;
        }
        match self.get_kind(node) {
            Kind::Lookahead => {
                let rel = self.get_lookahead_rel(node);
                if rel != 0 && rel != u32::MAX {
                    return true;
                }
                let tail = self.get_lookahead_tail(node);
                !tail.is_missing() && self.has_delayed_la(tail)
            }
            Kind::Concat | Kind::Union | Kind::Inter => {
                self.has_delayed_la(node.left(self)) || self.has_delayed_la(node.right(self))
            }
            Kind::Lookbehind => {
                let prev = self.get_lookbehind_prev(node);
                !prev.is_missing() && self.has_delayed_la(prev)
            }
            _ => false,
        }
    }

    fn eps_restrict(&mut self, node: NodeId) -> Option<NodeId> {
        let (min, max) = self.get_min_max_length(node);
        if min > 0 {
            return Some(NodeId::BOT);
        }
        if max == 0 {
            if self.has_delayed_la(node) {
                return None;
            }
            return Some(node);
        }
        match self.get_kind(node) {
            Kind::Star => {
                if node.left(self).contains_tags(self) {
                    None
                } else {
                    Some(NodeId::EPS)
                }
            }
            Kind::Union => {
                let l = self.eps_restrict(node.left(self))?;
                let r = self.eps_restrict(node.right(self))?;
                Some(self.mk_union(l, r))
            }
            Kind::Concat => {
                let l = self.eps_restrict(node.left(self))?;
                let r = self.eps_restrict(node.right(self))?;
                Some(self.mk_concat(l, r))
            }
            Kind::Inter => {
                let l = self.eps_restrict(node.left(self))?;
                let r = self.eps_restrict(node.right(self))?;
                Some(self.mk_inter(l, r))
            }
            Kind::Lookahead => {
                let tail = self.get_lookahead_tail(node);
                if tail.is_missing() {
                    return Some(node);
                }
                if self.eps_restrict(tail)? != NodeId::EPS {
                    return None;
                }
                let rel = self.get_lookahead_rel(node);
                if rel != 0 && rel != u32::MAX {
                    return None;
                }
                let body = self.get_lookahead_inner(node);
                Some(self.mk_lookahead_internal(body, NodeId::MISSING, 0))
            }
            _ => None,
        }
    }

    fn lookbehind_prev_missing(&self, lb: NodeId) -> bool {
        matches!(self.get_lookbehind_prev(lb), NodeId::MISSING)
    }

    fn union_has_leading_lb(&self, node: NodeId) -> bool {
        if !node.is_union(self) {
            return false;
        }
        node.any_union_component(self, |v| {
            v.is_lookbehind(self) || (v.is_concat(self) && v.left(self).is_lookbehind(self))
        })
    }

    fn union_has_leading_la(&self, node: NodeId) -> bool {
        if !node.is_union(self) {
            return false;
        }
        node.any_union_component(self, |v| {
            v.is_lookahead(self) || (v.is_concat(self) && v.left(self).is_lookahead(self))
        })
    }

    fn attempt_rw_unions(&mut self, left: NodeId, right_union: NodeId) -> Option<NodeId> {
        if cfg!(feature = "norewrite") {
            return None;
        }
        debug_assert!(right_union.is_union(self));

        let mut rewritten = None;
        right_union.iter_union_while(
            self,
            &mut (|b, v| {
                if let Some(rw) = b.attempt_rw_union_2(left, v) {
                    rewritten = Some((v, rw));
                    false
                } else {
                    true
                }
            }),
        );

        if let Some((victim, merged)) = rewritten {
            let rest = self.union_remove(right_union, victim);
            return Some(self.mk_union_insert(merged, rest));
        };

        None
    }

    fn union_remove(&mut self, chain: NodeId, victim: NodeId) -> NodeId {
        if chain == victim {
            return NodeId::BOT;
        }
        if !chain.is_union(self) {
            return chain;
        }
        let head = chain.left(self);
        let tail = chain.right(self);
        if head == victim {
            return tail;
        }
        let new_tail = self.union_remove(tail, victim);
        if new_tail == tail {
            return chain;
        }
        if new_tail == NodeId::BOT {
            return head;
        }
        self.mk_union_raw(head, new_tail)
    }

    pub fn mk_concat(&mut self, head: NodeId, tail: NodeId) -> NodeId {
        debug_assert!(head != NodeId::MISSING, "missing to {}", self.pp(tail));
        debug_assert!(tail != NodeId::MISSING);
        let (mut head, mut tail) = (head, tail);
        let mut pending: Vec<NodeKey> = Vec::new();
        let result = loop {
            let key = NodeKey {
                kind: Kind::Concat,
                left: head,
                right: tail,
                extra: u32::MAX,
            };
            if let Some(id) = self.key_is_created(&key) {
                break *id;
            }

            if head == NodeId::BOT || tail == NodeId::BOT {
                break NodeId::BOT;
            }
            if head == NodeId::EPS {
                break tail;
            }
            if tail == NodeId::EPS {
                break head;
            }

            if head.is_kind(self, Kind::Concat) {
                let mut heads: Vec<NodeId> = Vec::new();
                let mut bottom = head;
                while bottom.is_kind(self, Kind::Concat) {
                    heads.push(bottom.left(self));
                    bottom = bottom.right(self);
                }
                let mut updated = self.mk_concat(bottom, tail);
                for &h in heads.iter().rev() {
                    updated = self.mk_concat(h, updated);
                }
                break self.init_as(key, updated);
            }

            if head.is_union(self)
                && head.contains_lookahead(self)
                && (tail.is_lookahead(self)
                    || (tail.is_union(self)
                        && self.union_has_pending_tail_lookahead(head)
                        && self.union_has_pending_tail_lookahead(tail)))
            {
                let (hl, hr) = (head.left(self), head.right(self));
                let l = self.mk_concat(hl, tail);
                let r = self.mk_concat(hr, tail);
                let u = self.mk_union(l, r);
                break self.init_as(key, u);
            }

            if head.is_union(self)
                && head.contains_lookahead(self)
                && self.nullability(tail) == Nullability::NEVER
                && !self.contains_look(tail)
            {
                let (hl, hr) = (head.left(self), head.right(self));

                if (hl.is_eps()
                    && hr.is_lookahead(self)
                    && self.get_lookahead_tail(hr).is_missing())
                    || (hr.is_eps()
                        && hl.is_lookahead(self)
                        && self.get_lookahead_tail(hl).is_missing())
                {
                    break self.init_as(key, tail);
                }
                let l = self.mk_concat(hl, tail);
                let r = self.mk_concat(hr, tail);
                let u = self.mk_union(l, r);
                break self.init_as(key, u);
            }

            if head.is_union(self) && head.contains_lookahead(self) {
                let (hl, hr) = (head.left(self), head.right(self));
                let fresh =
                    self.union_has_fresh_lookahead(hl) || self.union_has_fresh_lookahead(hr);
                if tail.is_begin() || (self.building_reverse_depth == 0 && fresh) {
                    let l = self.mk_concat(hl, tail);
                    let r = self.mk_concat(hr, tail);
                    let u = self.mk_union(l, r);
                    break self.init_as(key, u);
                }
            }

            if head.is_union(self) && tail.is_lookbehind(self) {
                let (hl, hr) = (head.left(self), head.right(self));
                let l = self.mk_concat(hl, tail);
                let r = self.mk_concat(hr, tail);
                let u = self.mk_union(l, r);
                break self.init_as(key, u);
            }

            if self.building_reverse_depth > 0
                && head.is_union(self)
                && head.contains_lookaround(self)
                && self.get_min_max_length(tail) == (0, 0)
            {
                let (hl, hr) = (head.left(self), head.right(self));
                let l = self.mk_concat(hl, tail);
                let r = self.mk_concat(hr, tail);
                let u = self.mk_union(l, r);
                break self.init_as(key, u);
            }

            if self.get_kind(head) == Kind::End
                && !tail.contains_lookbehind(self)
                && !self.is_nullable(tail, Nullability::END)
                && !self
                    .nullability_emptystring(tail)
                    .has(Nullability::EMPTYSTRING)
            {
                break NodeId::BOT;
            }

            if head.is_lookahead(self)
                && self.get_lookahead_tail(head).is_missing()
                && self.get_kind(tail) == Kind::End
                && !self.is_nullable(head, Nullability::END)
                && !self
                    .nullability_emptystring(head)
                    .has(Nullability::EMPTYSTRING)
            {
                break NodeId::BOT;
            }

            if self.get_kind(tail) == Kind::End && self.never_reaches_end(head) {
                break NodeId::BOT;
            }

            if tail.is_begin() && self.get_min_length_only(head) >= 1 {
                break NodeId::BOT;
            }

            if head.is_lookbehind(self) {
                let tail_starts_begin = self.starts_with_begin_past_tags(tail);
                if tail_starts_begin {
                    let head_prev = self.get_lookbehind_prev(head);
                    if !head_prev.is_missing() && self.contains_look(head_prev) {
                        self.hit_unsupported_lb_fusion = true;
                    }
                    let nullable_len_ge1 = self.is_nullable(head, Nullability::BEGIN);
                    let nullable_len0 = self
                        .nullability_emptystring(head)
                        .has(Nullability::EMPTYSTRING);
                    match (nullable_len_ge1, nullable_len0) {
                        (true, true) => {
                            let result = if head_prev.is_missing() {
                                tail
                            } else {
                                self.mk_concat(head_prev, tail)
                            };
                            break self.init_as(key, result);
                        }
                        (false, false) => break NodeId::BOT,
                        (true, false)
                            if head_prev.is_missing()
                                && (tail.is_begin()
                                    || (tail.is_concat(self) && tail.left(self).is_begin())) =>
                        {
                            let shifted = if tail.is_begin() {
                                head
                            } else {
                                self.mk_concat(head, tail.right(self))
                            };
                            let commuted = self.mk_concat(NodeId::BEGIN, shifted);
                            break self.init_as(key, commuted);
                        }
                        (true, false) => {
                            let not_end = self.mk_compl(NodeId::END);
                            let restricted = self.mk_inter(tail, not_end);
                            let result = if head_prev.is_missing() {
                                restricted
                            } else {
                                self.mk_concat(head_prev, restricted)
                            };
                            break self.init_as(key, result);
                        }
                        (false, true) => {
                            let restricted = self.mk_inter(tail, NodeId::END);
                            let result = if head_prev.is_missing() {
                                restricted
                            } else {
                                self.mk_concat(head_prev, restricted)
                            };
                            break self.init_as(key, result);
                        }
                    }
                }
            }

            if tail.is_concat(self) && !head.is_lookahead(self) {
                if let Some(rw) = self.attempt_rw_concat_2(head, tail.left(self)) {
                    pending.push(key);
                    head = rw;
                    tail = tail.right(self);
                    continue;
                }
            }

            if let Some(rw) = self.attempt_rw_concat_2(head, tail) {
                break self.init_as(key, rw);
            }

            match (self.get_kind(head), self.get_kind(tail)) {
                (Kind::Star, Kind::Concat) if head.is_star(self) => {
                    let rl = tail.left(self);
                    if head == rl {
                        break self.init_as(key, tail);
                    }
                }
                (_, Kind::Concat) => {
                    let curr = head;
                    let h2 = self.mk_concat(curr, tail.left(self));
                    let tr = tail.right(self);
                    if let Some(new) = self.attempt_rw_concat_2(h2, tr) {
                        break self.init_as(key, new);
                    }
                }
                _ if head == NodeId::TS && self.starts_with_ts(tail) => {
                    break self.init_as(key, tail);
                }
                _ => {}
            }

            break self.init(key);
        };
        for key in pending {
            self.init_as(key, result);
        }
        result
    }

    pub fn mk_lookbehind(&mut self, lb_body: NodeId, lb_prev: NodeId) -> NodeId {
        if lb_prev == NodeId::MISSING && self.get_min_max_length(lb_body) == (0, 0) {
            return lb_body;
        }
        // LNF: lookbehind must start with ts
        let lb_body = {
            match self.starts_with_ts(lb_body) {
                true => lb_body,
                false => self.mk_concat(NodeId::TS, lb_body),
            }
        };
        self.mk_lookbehind_internal(lb_body, lb_prev).unwrap()
    }

    fn mk_lookbehind_internal(
        &mut self,
        lb_body: NodeId,
        lb_prev: NodeId,
    ) -> Result<NodeId, ResharpError> {
        debug_assert!(lb_body != NodeId::MISSING);
        debug_assert!(lb_prev.0 != u32::MAX, "pattern_left missing");
        if lb_body == NodeId::BOT || lb_prev == NodeId::BOT {
            return Ok(NodeId::BOT);
        }
        if lb_body == NodeId::TS {
            return Ok(if lb_prev == NodeId::MISSING {
                NodeId::EPS
            } else {
                lb_prev
            });
        }
        if lb_body == NodeId::EPS {
            match lb_prev {
                NodeId::MISSING => return Ok(NodeId::EPS),
                NodeId::EPS => return Ok(NodeId::EPS),
                _ => return Ok(lb_prev),
            }
        }

        let key = NodeKey {
            kind: Kind::Lookbehind,
            left: lb_body,
            right: lb_prev,
            extra: u32::MAX,
        };
        match self.key_is_created(&key) {
            Some(id) => Ok(*id),
            None => {
                if lb_prev == NodeId::TS {
                    return Ok(self.mk_concat(lb_prev, lb_body));
                }

                Ok(self.init(key))
            }
        }
    }

    pub fn mk_lookahead(&mut self, la_body: NodeId, la_tail: NodeId, rel: u32) -> NodeId {
        let la_body = if la_tail.is_missing() && rel == 0 {
            self.flatten_la_body(la_body)
        } else {
            la_body
        };
        let la_body = {
            match self.ends_with_ts(la_body) {
                true => la_body,
                false => self.mk_concat_final_ts(la_body),
            }
        };
        let rel = if NodeId::MISSING == la_tail {
            rel
        } else {
            match la_tail.is_center_nullable(self) {
                false => u32::MAX,
                true => rel,
            }
        };

        self.mk_lookahead_internal(la_body, la_tail, rel)
    }

    fn flatten_la_body(&mut self, node: NodeId) -> NodeId {
        if !self
            .get_meta_flags(node)
            .has(MetaFlags::CONTAINS_LOOKBEHIND.or(MetaFlags::CONTAINS_LOOKAHEAD))
        {
            return node;
        }
        match self.get_kind(node) {
            Kind::Lookahead
                if self.get_lookahead_tail(node).is_missing()
                    && self.get_lookahead_rel(node) == 0 =>
            {
                let inner = self.get_lookahead_inner(node);
                let inner = self.strip_trailing_ts(inner);
                self.flatten_la_body(inner)
            }
            Kind::Union => {
                let l = self.flatten_la_body(node.left(self));
                let r = self.flatten_la_body(node.right(self));
                self.mk_union(l, r)
            }
            _ => node,
        }
    }

    fn strip_trailing_ts(&self, node: NodeId) -> NodeId {
        if node.is_concat(self) && node.right(self) == NodeId::TS {
            node.left(self)
        } else {
            node
        }
    }

    pub fn is_resolved_ts_end(&mut self, body: NodeId) -> bool {
        if !(body.is_concat(self) && body.left(self) == NodeId::TS) {
            return false;
        }
        let right = body.right(self);
        if right == NodeId::END {
            return true;
        }
        if right.is_concat(self) && right.left(self) == NodeId::END {
            let x = right.right(self);
            return self.is_always_nullable(x);
        }
        false
    }

    fn ts_extend_for_fusion(&mut self, body: NodeId) -> NodeId {
        if self.is_resolved_ts_end(body) {
            NodeId::TS
        } else {
            self.mk_concat_final_ts(body)
        }
    }

    pub fn mk_lookahead_internal(&mut self, la_body: NodeId, la_tail: NodeId, rel: u32) -> NodeId {
        self.mk_lookahead_internal_inner(la_body, la_tail, rel)
    }

    fn mk_lookahead_internal_inner(
        &mut self,
        la_body: NodeId,
        la_tail: NodeId,
        rel: u32,
    ) -> NodeId {
        if self.final_ts_depth > 0
            && la_tail == NodeId::TS
            && (rel == 0 || rel == u32::MAX)
            && !self.ends_with_end(la_body)
        {
            return self.mk_concat(la_body, NodeId::TS);
        }
        if la_tail.is_missing()
            && rel == 0
            && la_body.is_lookahead(self)
            && self.get_lookahead_tail(la_body).is_missing()
        {
            return la_body;
        }
        let extra = if rel == u32::MAX {
            u32::MAX
        } else {
            self.mb.nb.add_rel(NullsId::ALWAYS0, rel).0
        };
        let key = NodeKey {
            kind: Kind::Lookahead,
            left: la_body,
            right: la_tail,
            extra,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        if la_body == NodeId::TS {
            if rel == 0 {
                return la_tail.missing_to_eps();
            } else {
                return self.mk_lookahead_internal(NodeId::EPS, la_tail, rel);
            }
        }
        if la_body == NodeId::BOT || la_tail == NodeId::BOT {
            return NodeId::BOT;
        }
        if la_tail.is_missing() && rel == u32::MAX {
            return NodeId::BOT;
        }

        if la_body == NodeId::EPS && la_tail.is_missing() && rel == 0 {
            return la_body;
        }

        if rel == u32::MAX {
            if la_tail.is_missing() {
                return NodeId::BOT;
            }

            if self.is_always_nullable(la_body) {
                return la_tail.missing_to_eps();
            }

            if la_tail != NodeId::MISSING
                && la_body.is_compl_plus_end(self)
                && self.get_min_length_only(la_tail) >= 1
            {
                return NodeId::BOT;
            }
        }

        if la_body.is_concat(self) && la_body.left(self) == NodeId::TS {
            let la_body_right = la_body.right(self);
            if self.is_always_nullable(la_body_right) {
                return self.mk_lookahead_internal(la_body_right, la_tail, rel);
            }
            let bodyright = la_body.right(self);
            if bodyright.is_concat(self) && bodyright.left(self) == NodeId::END {
                let x = bodyright.right(self);
                if self.is_always_nullable(x) {
                    if la_tail.is_missing()
                        && x.is_lookahead(self)
                        && self.get_lookahead_tail(x).is_missing()
                        && self.get_lookahead_rel(x) != u32::MAX
                    {
                        return x;
                    }
                    return self.mk_lookahead_internal(x, la_tail, rel);
                }
                let strippedanchor = self.mk_concat(NodeId::TS, x);
                return self.mk_lookahead_internal(strippedanchor, la_tail, rel);
            }
            if bodyright.is_end() && rel == u32::MAX {
                return self.mk_lookahead_internal(NodeId::EPS, la_tail, rel);
            }
        }

        if la_tail != NodeId::MISSING
            && la_tail.is_lookahead(self)
            && !(rel == u32::MAX && self.get_lookahead_rel(la_tail) != u32::MAX)
        {
            let la_body2 = self.get_lookahead_inner(la_tail);
            let body1_ts = self.ts_extend_for_fusion(la_body);
            let body2_ts = self.ts_extend_for_fusion(la_body2);
            let new_la_body = self.mk_inter(body1_ts, body2_ts);
            let tail_rel = self.get_lookahead_rel(la_tail);
            let new_la_rel = if rel == u32::MAX || tail_rel == u32::MAX {
                u32::MAX
            } else {
                rel.max(tail_rel)
            };
            let new_la_tail = self.get_lookahead_tail(la_tail);
            return self.mk_lookahead_internal(new_la_body, new_la_tail, new_la_rel);
        }

        if la_tail != NodeId::MISSING && la_tail.is_pred(self) {
            let union_head = if la_body.is_union(self) {
                Some((la_body, NodeId::EPS))
            } else if la_body.is_concat(self) && la_body.left(self).is_union(self) {
                Some((la_body.left(self), la_body.right(self)))
            } else {
                None
            };
            if let Some((head, rest)) = union_head {
                if !head.contains_tags(self) && !rest.contains_tags(self) {
                    let (a, b) = (head.left(self), head.right(self));
                    let body_a = self.mk_concat(a, rest);
                    let body_b = self.mk_concat(b, rest);
                    let la = self.mk_lookahead_internal(body_a, la_tail, rel);
                    let lb = self.mk_lookahead_internal(body_b, la_tail, rel);
                    return self.mk_union_no_rewrite(la, lb);
                }
            }
        }

        if la_tail != NodeId::MISSING {
            if let (Kind::Concat, Kind::Pred) = (self.get_kind(la_body), self.get_kind(la_tail)) {
                let lpred = la_body.left(self);
                if lpred.is_pred(self) {
                    let l = lpred.pred_tset(self);
                    let r = la_tail.pred_tset(self);
                    let psi_and = self.solver().and_id(l, r);
                    let rewrite = self.mk_pred(psi_and);
                    let new_rel = if rel == usize::MAX as u32 { 0 } else { rel + 1 };
                    let new_right =
                        self.mk_lookahead_internal(la_body.right(self), NodeId::MISSING, new_rel);
                    return self.mk_concat(rewrite, new_right);
                }
            }
        }

        self.get_node_id(key)
    }

    pub fn mk_lookahead_range(
        &mut self,
        la_body: NodeId,
        la_tail: NodeId,
        lo: u32,
        hi: u32,
    ) -> NodeId {
        if hi == u32::MAX {
            return self.mk_lookahead_internal(la_body, la_tail, u32::MAX);
        }
        debug_assert!(lo <= hi);
        let shifts = self.mb.nb.single_run(Nullability::ALWAYS, lo, hi);
        let rels = self.mb.nb.union_shifted(NullsId::ALWAYS0, shifts);
        self.mk_lookahead_nid(la_body, la_tail, rels)
    }

    pub fn mk_lookahead_nid(&mut self, la_body: NodeId, la_tail: NodeId, rels: NullsId) -> NodeId {
        if la_body == NodeId::BOT || la_tail == NodeId::BOT {
            return NodeId::BOT;
        }
        let key = NodeKey {
            kind: Kind::Lookahead,
            left: la_body,
            right: la_tail,
            extra: rels.0,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        self.get_node_id(key)
    }

    pub fn mk_ordered(&mut self, body: NodeId, chain: NodeId, packed: u32) -> NodeId {
        let has_match = (packed >> 16) > 0;
        if body == NodeId::BOT && chain == NodeId::MISSING && !has_match {
            return NodeId::BOT;
        }
        debug_assert!(
            body == NodeId::BOT || !self.is_infinite(body),
            "Counted body must have finite max length"
        );
        let chain = self.prune_counted_chain(body, chain, packed);
        let key = NodeKey {
            kind: Kind::Ordered,
            left: body,
            right: chain,
            extra: packed,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        self.get_node_id(key)
    }

    fn prune_counted_chain(&mut self, body: NodeId, chain: NodeId, packed: u32) -> NodeId {
        if chain == NodeId::MISSING || body == NodeId::BOT {
            return chain;
        }
        if self.nullability(body) != Nullability::NEVER {
            return NodeId::MISSING;
        }
        let chain_body = chain.left(self);
        if chain_body == NodeId::BOT {
            return chain;
        }
        let not_begins = self.mk_not_begins_with(body);
        let inter = self.mk_inter(chain_body, not_begins);
        if inter != NodeId::BOT {
            return chain;
        }
        let best_a = packed >> 16;
        let step_a = packed & 0xFFFF;
        let chain_extra = self.get_extra(chain);
        let best_b = chain_extra >> 16;
        let step_b = chain_extra & 0xFFFF;
        let gap = step_a.saturating_sub(step_b);
        if best_b > 0 && best_a <= gap {
            return chain;
        }
        self.prune_counted_chain(body, chain.right(self), packed)
    }

    pub fn mk_neg_lookahead(&mut self, body: NodeId, rel: u32) -> NodeId {
        let (_, p_max) = self.get_min_max_length(body);
        if p_max == 0 && !self.contains_anchors(body) && !body.contains_lookaround(self) {
            let not_body = self.mk_compl(body);
            return self.mk_inter(NodeId::EPS, not_body);
        }
        let neg_inner = self.mk_concat_final_ts(body);
        let neg_part = self.mk_compl(neg_inner);
        let conc = self.mk_concat(neg_part, NodeId::END);
        self.mk_lookahead(conc, NodeId::MISSING, rel)
    }

    pub fn neg_lookbehind_supported(&mut self, body: NodeId) -> bool {
        if body.is_center_nullable(self) {
            return true;
        }
        if self.get_node(body).kind == Kind::Pred {
            return true;
        }
        let uc = crate::unicode_classes::utf8_char(self);
        let allowed = self.mk_union(NodeId::BEGIN, uc);
        self.subsumes(allowed, body).unwrap_or(false)
    }

    pub fn mk_neg_lookbehind(&mut self, body: NodeId) -> NodeId {
        if self.nullability(body) == Nullability::ALWAYS {
            return NodeId::BOT;
        }
        let body_ts = self.mk_concat(NodeId::TS, body);
        let compl = self.mk_compl(body_ts);
        let not_begins = self.mk_concat(NodeId::BEGIN, compl);
        self.mk_lookbehind_internal(not_begins, NodeId::MISSING)
            .unwrap()
    }

    fn mk_union_no_rewrite(&mut self, left: NodeId, right: NodeId) -> NodeId {
        if left == right {
            return left;
        }
        if left == NodeId::BOT {
            return right;
        }
        if right == NodeId::BOT {
            return left;
        }
        let (l, r) = if left < right {
            (left, right)
        } else {
            (right, left)
        };
        let key = NodeKey {
            kind: Kind::Union,
            left: l,
            right: r,
            extra: u32::MAX,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        self.init(key)
    }

    pub fn mk_union(&mut self, left: NodeId, right: NodeId) -> NodeId {
        debug_assert!(left != NodeId::MISSING);
        debug_assert!(right != NodeId::MISSING);
        if left > right {
            return self.mk_union(right, left);
        }
        let key = NodeKey {
            kind: Kind::Union,
            left,
            right,
            extra: u32::MAX,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        if left == right {
            return self.init_as(key, left);
        }
        if left == NodeId::BOT {
            return self.init_as(key, right);
        }
        if right == NodeId::BOT {
            return self.init_as(key, left);
        }
        if right == NodeId::TS && self.nulls_subsumed_by_ts(left) {
            return self.init_as(key, right);
        }
        if left == NodeId::TS && self.nulls_subsumed_by_ts(right) {
            return self.init_as(key, left);
        }
        if left == NodeId::EPS && right == NodeId::END {
            return self.init_as(key, NodeId::EPS);
        }
        // \A | (?<=R) ==>  (?<=\A|R)
        if left == NodeId::BEGIN && right.is_lookbehind(self) {
            let lb_body = self.get_lookbehind_inner(right);
            let lb_prev = self.get_lookbehind_prev(right);
            let new_body = self.mk_union(NodeId::BEGIN, lb_body);
            let rewritten = self.mk_lookbehind(new_body, lb_prev);
            return self.init_as(key, rewritten);
        }
        match (self.get_kind(left), self.get_kind(right)) {
            (Kind::Union, _) | (_, Kind::Union) => {
                if let Some(rw) = self.attempt_rw_union_2(left, right) {
                    return self.init_as(key, rw);
                }
                let newnode = self.mk_union_merge(left, right);
                return self.init_as(key, newnode);
            }
            _ => {}
        }
        if let Some(rw) = self.attempt_rw_union_2(left, right) {
            return self.init_as(key, rw);
        }
        self.init(key)
    }

    fn mk_union_raw(&mut self, elem: NodeId, tail: NodeId) -> NodeId {
        let key = NodeKey {
            kind: Kind::Union,
            left: elem,
            right: tail,
            extra: u32::MAX,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        self.init(key)
    }

    fn mk_union_place(&mut self, elem: NodeId, chain: NodeId) -> NodeId {
        if !chain.is_union(self) {
            return if elem < chain {
                self.mk_union_raw(elem, chain)
            } else {
                self.mk_union_raw(chain, elem)
            };
        }
        let head = chain.left(self);
        if elem == head {
            return chain;
        }
        if elem < head {
            return self.mk_union_raw(elem, chain);
        }
        let tail = chain.right(self);
        let new_tail = self.mk_union_place(elem, tail);
        self.mk_union_raw(head, new_tail)
    }

    fn mk_union_insert(&mut self, elem: NodeId, chain: NodeId) -> NodeId {
        if elem == chain {
            return chain;
        }
        if elem == NodeId::BOT {
            return chain;
        }
        if chain == NodeId::BOT {
            return elem;
        }
        if !chain.is_union(self) {
            let (a, b) = if elem < chain {
                (elem, chain)
            } else {
                (chain, elem)
            };
            if let Some(rw) = self.attempt_rw_union_2(a, b) {
                return rw;
            }
            return self.mk_union_place(elem, chain);
        }
        if let Some(rw) = self.attempt_rw_unions(elem, chain) {
            return rw;
        }
        self.mk_union_place(elem, chain)
    }

    fn union_chain_len(&self, node: NodeId) -> usize {
        let mut n = 1;
        let mut curr = node;
        while curr.is_union(self) {
            n += 1;
            curr = curr.right(self);
        }
        n
    }

    fn mk_union_merge(&mut self, left: NodeId, right: NodeId) -> NodeId {
        if !right.is_union(self) {
            return self.mk_union_insert(right, left);
        }
        if !left.is_union(self) {
            return self.mk_union_insert(left, right);
        }
        let (small, big) = if self.union_chain_len(left) <= self.union_chain_len(right) {
            (left, right)
        } else {
            (right, left)
        };
        self.iter_unions_b(small, &mut |b, v| {
            b.temp_vec.push(v);
        });
        let elems = std::mem::take(&mut self.temp_vec);
        let mut acc = big;
        for e in elems {
            acc = self.mk_union_insert(e, acc);
        }
        acc
    }

    pub fn mk_inter(&mut self, left_id: NodeId, right_id: NodeId) -> NodeId {
        debug_assert!(left_id != NodeId::MISSING);
        debug_assert!(right_id != NodeId::MISSING);
        if left_id == right_id {
            return left_id;
        }
        if left_id == NodeId::BOT || right_id == NodeId::BOT {
            return NodeId::BOT;
        }
        if left_id == NodeId::TS {
            return right_id;
        }
        if right_id == NodeId::TS {
            return left_id;
        }
        if left_id > right_id {
            return self.mk_inter(right_id, left_id);
        }
        let key = NodeKey {
            kind: Kind::Inter,
            left: left_id,
            right: right_id,
            extra: u32::MAX,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }

        if let Some(rw) = self.attempt_rw_inter_2(left_id, right_id) {
            return self.init_as(key, rw);
        }

        self.init(key)
    }

    fn eps_inter_look(&self, left_id: NodeId, right_id: NodeId) -> Option<NodeId> {
        let other = if left_id.is_eps() {
            right_id
        } else if right_id.is_eps() {
            left_id
        } else {
            return None;
        };
        if other.is_lookbehind(self) {
            return Some(other);
        }
        if other.is_lookahead(self) && self.get_lookahead_rel(other) == 0 {
            return Some(other);
        }
        None
    }

    fn mk_unset(&mut self, kind: Kind) -> NodeId {
        let node = NodeKey {
            kind,
            left: NodeId::MISSING,
            right: NodeId::MISSING,
            extra: u32::MAX,
        };
        self.init(node)
    }

    pub fn mk_plus(&mut self, body_id: NodeId) -> NodeId {
        if body_id.is_pure_lookahead(self) {
            return body_id;
        }
        let star = self.mk_star(body_id);
        self.mk_concat(body_id, star)
    }
    pub fn mk_repeat(&mut self, body_id: NodeId, lower: u32, upper: u32) -> NodeId {
        if upper == 0 {
            return NodeId::EPS;
        }
        if body_id.is_pure_lookahead(self)
            || matches!(self.get_kind(body_id), Kind::Begin | Kind::End)
        {
            return if lower >= 1 {
                body_id
            } else {
                self.mk_opt(body_id)
            };
        }
        let opt = self.mk_opt(body_id);
        let mut nodes1 = vec![];
        for _ in 0..lower {
            nodes1.push(body_id);
        }
        for _ in lower..upper {
            nodes1.push(opt);
        }
        self.mk_concats(nodes1.into_iter())
    }
    pub fn mk_opt(&mut self, body_id: NodeId) -> NodeId {
        self.mk_union(NodeId::EPS, body_id)
    }

    fn all_tag_bits(&self, node: NodeId, memo: &mut FxHashMap<NodeId, u128>) -> u128 {
        if let Some(&v) = memo.get(&node) {
            return v;
        }
        let v = match self.get_kind(node) {
            Kind::Tag => 1u128 << self.get_extra(node),
            Kind::Union
            | Kind::Concat
            | Kind::Inter
            | Kind::Lookahead
            | Kind::Lookbehind
            | Kind::Ordered => {
                let r = self.get_right(node);
                let rv = if r == NodeId::MISSING {
                    0
                } else {
                    self.all_tag_bits(r, memo)
                };
                self.all_tag_bits(self.get_left(node), memo) | rv
            }
            Kind::Star | Kind::Compl => self.all_tag_bits(self.get_left(node), memo),
            _ => 0,
        };
        memo.insert(node, v);
        v
    }

    fn mandatory_tag_bits(&self, node: NodeId, memo: &mut FxHashMap<NodeId, u128>) -> u128 {
        if let Some(&v) = memo.get(&node) {
            return v;
        }
        let v = match self.get_kind(node) {
            Kind::Tag => 1u128 << self.get_extra(node),
            Kind::Concat | Kind::Inter | Kind::Lookahead | Kind::Lookbehind | Kind::Ordered => {
                let r = self.get_right(node);
                let rv = if r == NodeId::MISSING {
                    0
                } else {
                    self.mandatory_tag_bits(r, memo)
                };
                self.mandatory_tag_bits(self.get_left(node), memo) | rv
            }
            Kind::Union => {
                let r = self.get_right(node);
                let rv = if r == NodeId::MISSING {
                    0
                } else {
                    self.mandatory_tag_bits(r, memo)
                };
                self.mandatory_tag_bits(self.get_left(node), memo) & rv
            }
            Kind::Star | Kind::Compl => 0,
            _ => 0,
        };
        memo.insert(node, v);
        v
    }

    pub fn has_declinable_tags(&self, node: NodeId) -> bool {
        let mut memo = FxHashMap::default();
        let all = self.all_tag_bits(node, &mut memo);
        memo.clear();
        all != self.mandatory_tag_bits(node, &mut memo)
    }

    pub fn collect_zero_width_decline_bits(&mut self, root: NodeId) -> u128 {
        let mut bits_memo = FxHashMap::default();
        let mandatory = self.mandatory_tag_bits(root, &mut bits_memo);
        let mut visited = FxHashSet::default();
        let mut result = 0u128;
        self.collect_zero_width_decline_bits_rec(
            root,
            mandatory,
            &mut visited,
            &mut bits_memo,
            &mut result,
        );
        result
    }

    fn collect_union_arms(&self, node: NodeId, out: &mut Vec<NodeId>) {
        if self.get_kind(node) == Kind::Union {
            self.collect_union_arms(self.get_left(node), out);
            self.collect_union_arms(self.get_right(node), out);
        } else {
            out.push(node);
        }
    }

    fn peel_zero_width_tag_prefix(
        &self,
        node: NodeId,
        bits_memo: &mut FxHashMap<NodeId, u128>,
    ) -> (u128, NodeId) {
        match self.get_kind(node) {
            Kind::Tag => (self.all_tag_bits(node, bits_memo), NodeId::EPS),
            Kind::Concat => {
                let l = self.get_left(node);
                let r = self.get_right(node);
                match self.get_kind(l) {
                    Kind::Tag => {
                        let (bits, rem) = self.peel_zero_width_tag_prefix(r, bits_memo);
                        (bits | self.all_tag_bits(l, bits_memo), rem)
                    }
                    Kind::Lookahead | Kind::Lookbehind => {
                        let (lbits, lrem) = self.peel_zero_width_tag_prefix(l, bits_memo);
                        if lrem == NodeId::EPS {
                            let (rbits, rrem) = self.peel_zero_width_tag_prefix(r, bits_memo);
                            (lbits | rbits, rrem)
                        } else if r == NodeId::MISSING || r == NodeId::EPS {
                            (lbits, lrem)
                        } else {
                            (0, node)
                        }
                    }
                    _ => (0, node),
                }
            }
            Kind::Inter => {
                if let Some(rest) = self.peel_neg_la_inter_rest(node) {
                    self.peel_zero_width_tag_prefix(rest, bits_memo)
                } else {
                    (0, node)
                }
            }
            Kind::Lookahead => {
                let tail = self.get_lookahead_tail(node);
                if tail.is_missing() {
                    (0, NodeId::EPS)
                } else {
                    let (bits, rem) = self.peel_zero_width_tag_prefix(tail, bits_memo);
                    if bits == 0 {
                        (0, node)
                    } else {
                        (bits, rem)
                    }
                }
            }
            Kind::Lookbehind => {
                let prev = self.get_lookbehind_prev(node);
                if prev.is_missing() {
                    (0, NodeId::EPS)
                } else {
                    let (bits, rem) = self.peel_zero_width_tag_prefix(prev, bits_memo);
                    if bits == 0 {
                        (0, node)
                    } else {
                        (bits, rem)
                    }
                }
            }
            _ => (0, node),
        }
    }

    fn collect_zero_width_decline_bits_rec(
        &mut self,
        node: NodeId,
        mandatory: u128,
        visited: &mut FxHashSet<NodeId>,
        bits_memo: &mut FxHashMap<NodeId, u128>,
        out: &mut u128,
    ) {
        if !visited.insert(node) {
            return;
        }
        if self.get_kind(node) == Kind::Union {
            let mut arms = Vec::new();
            self.collect_union_arms(node, &mut arms);
            let peeled: Vec<(u128, NodeId)> = arms
                .iter()
                .map(|&a| self.peel_zero_width_tag_prefix(a, bits_memo))
                .collect();
            for i in 0..arms.len() {
                let (bits, rem) = peeled[i];
                if bits == 0 {
                    continue;
                }
                let mut redundant = peeled
                    .iter()
                    .enumerate()
                    .any(|(j, &(jbits, r))| j != i && jbits == 0 && r == rem);
                if !redundant {
                    let others = self.mk_unions(
                        arms.iter()
                            .enumerate()
                            .filter(|&(j, _)| j != i)
                            .map(|(_, &a)| a),
                    );
                    if self.all_tag_bits(others, bits_memo) == 0
                        && self.mk_union(rem, others) == others
                    {
                        redundant = true;
                    }
                }
                if !redundant {
                    let zero_bit_siblings: Vec<NodeId> = arms
                        .iter()
                        .enumerate()
                        .filter(|&(j, _)| j != i && peeled[j].0 == 0)
                        .map(|(_, &a)| a)
                        .collect();
                    if !zero_bit_siblings.is_empty() {
                        let others_zero = self.mk_unions(zero_bit_siblings.into_iter());
                        if self.mk_union(rem, others_zero) == others_zero {
                            redundant = true;
                        }
                    }
                }
                if redundant {
                    *out |= bits & !mandatory;
                }
            }
        }
        match self.get_kind(node) {
            Kind::Union
            | Kind::Concat
            | Kind::Inter
            | Kind::Lookahead
            | Kind::Lookbehind
            | Kind::Ordered => {
                self.collect_zero_width_decline_bits_rec(
                    self.get_left(node),
                    mandatory,
                    visited,
                    bits_memo,
                    out,
                );
                let r = self.get_right(node);
                if r != NodeId::MISSING {
                    self.collect_zero_width_decline_bits_rec(r, mandatory, visited, bits_memo, out);
                }
            }
            Kind::Star | Kind::Compl => self.collect_zero_width_decline_bits_rec(
                self.get_left(node),
                mandatory,
                visited,
                bits_memo,
                out,
            ),
            _ => {}
        }
    }

    pub fn mk_star(&mut self, body_id: NodeId) -> NodeId {
        let key = NodeKey {
            kind: Kind::Star,
            left: body_id,
            right: NodeId::MISSING,
            extra: 0,
        };
        if let Some(id) = self.key_is_created(&key) {
            return *id;
        }
        if body_id == NodeId::EPS || body_id.is_begin() || body_id.is_end() {
            return NodeId::EPS;
        }
        // _*{500} is still _*
        if body_id.is_star(self) {
            return body_id;
        }
        // (P+)* = P*
        if body_id.is_plus(self) {
            return body_id.right(self);
        }
        if body_id.is_pure_lookahead(self) {
            return self.mk_opt(body_id);
        }
        self.get_node_id(key)
    }

    /// it's cheaper to check this once as an edge-case
    /// than to compute a 4th nullability bit for every node
    pub fn nullability_emptystring(&self, node_id: NodeId) -> Nullability {
        self.lengths[node_id.0 as usize].es_null
    }

    pub fn take_unsupported_lb_fusion(&mut self) -> bool {
        std::mem::take(&mut self.hit_unsupported_lb_fusion)
    }

    /// true if `node` came from `attempt_rw_union_2_inner`'s `head1 == head2`
    /// factoring, so callers cannot tell an external predecessor from a
    /// coincidental hash-cons self-merge and should treat it conservatively.
    pub fn is_merged_optional_prefix_head(&self, node: NodeId) -> bool {
        self.merged_optional_prefix_heads.contains(&node)
    }

    #[inline(always)]
    pub fn any_nonbegin_nullable(&self, node_id: NodeId) -> bool {
        self.get_meta(node_id)
            .flags
            .nullability()
            .has(Nullability::CENTER.or(Nullability::END))
    }

    pub fn nullability(&self, node_id: NodeId) -> Nullability {
        self.get_only_nullability(node_id)
    }

    pub(crate) fn is_always_nullable(&self, node_id: NodeId) -> bool {
        self.get_only_nullability(node_id).and(Nullability::ALWAYS) == Nullability::ALWAYS
    }

    pub fn pp(&self, node_id: NodeId) -> String {
        let mut s = String::new();
        self.ppw(&mut s, node_id).unwrap();
        s
    }

    /// xa|ya => (x|y)a suffix factoring
    /// used only for pretty-printing in to_pattern
    pub fn factor_suffixes(&mut self, node: NodeId) -> Result<NodeId, ResharpError> {
        let mut memo = FxHashMap::default();
        self.factor_suffixes_rec(node, &mut memo)
    }

    fn factor_suffixes_rec(
        &mut self,
        node: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> Result<NodeId, ResharpError> {
        if let Some(&v) = memo.get(&node) {
            return Ok(v);
        }
        let result = match self.get_kind(node) {
            Kind::Pred | Kind::Begin | Kind::End | Kind::Tag => node,
            Kind::Star => {
                let inner = self.factor_suffixes_rec(node.left(self), memo)?;
                self.mk_star(inner)
            }
            Kind::Compl => {
                let inner = self.factor_suffixes_rec(node.left(self), memo)?;
                self.mk_compl(inner)
            }
            Kind::Concat => {
                let l = self.factor_suffixes_rec(node.left(self), memo)?;
                let r = self.factor_suffixes_rec(node.right(self), memo)?;
                self.mk_concat(l, r)
            }
            Kind::Inter => {
                let l = self.factor_suffixes_rec(node.left(self), memo)?;
                let r = self.factor_suffixes_rec(node.right(self), memo)?;
                self.mk_inter(l, r)
            }
            Kind::Union => {
                let mut comps: Vec<NodeId> = Vec::new();
                node.iter_union(self, &mut |_, c| comps.push(c));
                let mut factored: Vec<NodeId> = Vec::with_capacity(comps.len());
                let mut reversible = true;
                for c in &comps {
                    let f = self.factor_suffixes_rec(*c, memo)?;
                    if c.contains_lookaround(self)
                        || c.flags_contains(self).has(MetaFlags::CONTAINS_ANCHORS)
                    {
                        reversible = false;
                    }
                    factored.push(f);
                }
                if !reversible || factored.len() < 2 {
                    let mut acc = factored[0];
                    for c in factored.into_iter().skip(1) {
                        acc = self.mk_union(acc, c);
                    }
                    acc
                } else {
                    let mut rev_comps: Vec<NodeId> = Vec::with_capacity(factored.len());
                    for c in factored {
                        rev_comps.push(self.reverse(c)?);
                    }
                    let mut acc = rev_comps[0];
                    for c in rev_comps.into_iter().skip(1) {
                        acc = self.mk_union(acc, c);
                    }
                    self.reverse(acc)?
                }
            }
            Kind::Lookahead => {
                let inner = self.get_lookahead_inner(node);
                let tail = self.get_lookahead_tail(node);
                let rel = self.get_lookahead_rel(node);
                let ni = self.factor_suffixes_rec(inner, memo)?;
                let nt = self.factor_suffixes_rec(tail, memo)?;
                self.mk_lookahead(ni, nt, rel)
            }
            Kind::Lookbehind => {
                let inner = self.get_lookbehind_inner(node);
                let prev = self.get_lookbehind_prev(node);
                let ni = self.factor_suffixes_rec(inner, memo)?;
                let np = if prev != NodeId::MISSING {
                    self.factor_suffixes_rec(prev, memo)?
                } else {
                    prev
                };
                self.mk_lookbehind(ni, np)
            }
            Kind::Ordered => node,
        };
        memo.insert(node, result);
        Ok(result)
    }

    #[allow(dead_code)]
    pub fn pp_nulls(&mut self, node_id: NodeId) -> String {
        let nu = self.get_nulls_id(node_id);
        let nr = self.mb.nb.nulls_entry_states(nu.0);
        let s1 = format!("{:?}", nr);
        s1
    }

    #[allow(dead_code)]
    pub(crate) fn ppt(&self, term_id: TRegexId) -> String {
        match self.get_tregex(term_id) {
            TRegex::Leaf(node_id) => {
                let mut s = String::new();
                self.ppw(&mut s, *node_id).unwrap();
                s
            }
            TRegex::ITE(cond, then_id, else_id) => {
                format!(
                    "ITE({},{},{})",
                    self.solver_ref().pp(*cond),
                    self.ppt(*then_id),
                    self.ppt(*else_id)
                )
            }
        }
    }

    pub fn pp_top(&self, node_id: NodeId) -> String {
        let mut s = String::new();
        if node_id.is_inter(self) || node_id.is_union(self) {
            self.ppw_chain(&mut s, node_id, false).unwrap();
        } else {
            self.ppw(&mut s, node_id).unwrap();
        }
        s
    }

    fn ppw_chain(
        &self,
        s: &mut String,
        node_id: NodeId,
        paren: bool,
    ) -> Result<(), std::fmt::Error> {
        let is_inter = node_id.is_inter(self);
        let mut ops = Vec::new();
        let mut stack = vec![node_id];
        while let Some(n) = stack.pop() {
            if (is_inter && n.is_inter(self)) || (!is_inter && n.is_union(self)) {
                stack.push(n.right(self));
                stack.push(n.left(self));
            } else {
                ops.push(n);
            }
        }
        if paren {
            write!(s, "(")?;
        }
        for (i, &n) in ops.iter().enumerate() {
            if i > 0 {
                write!(s, "{}", if is_inter { "&" } else { "|" })?;
            }
            if !is_inter && n.is_inter(self) {
                self.ppw_chain(s, n, false)?;
            } else {
                self.ppw(s, n)?;
            }
        }
        if paren {
            write!(s, ")")?;
        }
        Ok(())
    }

    fn ppw(&self, s: &mut String, node_id: NodeId) -> Result<(), std::fmt::Error> {
        if cfg!(feature = "graphviz") {
            match node_id {
                NodeId::MISSING => return write!(s, "MISSING"),
                NodeId::BOT => return write!(s, "⊥"),
                NodeId::TS => return write!(s, "_*"),
                NodeId::TOP => return write!(s, "_"),
                NodeId::EPS => return write!(s, "ε"),
                _ => {}
            }
        }

        match node_id {
            NodeId::MISSING => return write!(s, "MISSING"),
            NodeId::BOT => return write!(s, "⊥"),
            NodeId::TS => return write!(s, "_*"),
            NodeId::TOP => return write!(s, "_"),
            NodeId::EPS => return write!(s, ""),
            _ => {}
        }

        match self.get_kind(node_id) {
            Kind::End => write!(s, r"\z"),
            Kind::Begin => write!(s, r"\A"),
            Kind::Tag => write!(s, r"\{}", self.get_extra(node_id)),
            Kind::Pred => {
                let psi = node_id.pred_tset(self);
                if psi == TSetId::EMPTY {
                    write!(s, r"⊥")
                } else if psi == TSetId::FULL {
                    write!(s, r"_")
                } else {
                    write!(s, "{}", self.solver_ref().pp(psi))
                }
            }
            Kind::Inter | Kind::Union => self.ppw_chain(s, node_id, true),
            Kind::Concat => {
                let left = node_id.left(self);
                let right = node_id.right(self);
                if right.is_star(self) && right.left(self) == left {
                    self.ppw(s, left)?;
                    write!(s, "+")?;
                    return Ok(());
                }
                if right.is_concat(self) {
                    let rl = right.left(self);
                    if rl.is_star(self) && rl.left(self) == left {
                        self.ppw(s, left)?;
                        write!(s, "+")?;
                        return self.ppw(s, right.right(self));
                    }
                }
                if (right.is_concat(self) && right.left(self) == left) || right == left {
                    let mut num = 1;
                    let mut right = right;
                    while right.is_concat(self) && right.left(self) == left {
                        num += 1;
                        right = right.right(self);
                    }
                    // (|X){n} followed by X{m} -> X{m,m+n}
                    if let Some(inner) = left.is_opt_v(self) {
                        let mut inner_count = 0;
                        let mut right2 = right;
                        while right2.is_concat(self) && right2.left(self) == inner {
                            inner_count += 1;
                            right2 = right2.right(self);
                        }
                        if right2 == inner {
                            inner_count += 1;
                            self.ppw(s, inner)?;
                            return write!(s, "{{{},{}}}", inner_count, inner_count + num);
                        }
                        if inner_count > 0 {
                            self.ppw(s, inner)?;
                            write!(s, "{{{},{}}}", inner_count, inner_count + num)?;
                            return self.ppw(s, right2);
                        }
                    }
                    self.ppw(s, left)?;
                    if right == left {
                        num += 1;
                        return write!(s, "{{{}}}", num);
                    }
                    if num <= 3 && left.is_pred(self) {
                        for _ in 1..num {
                            self.ppw(s, left)?;
                        }
                        return self.ppw(s, right);
                    } else {
                        write!(s, "{{{}}}", num)?;
                        return self.ppw(s, right);
                    }
                }
                self.ppw(s, left)?;
                self.ppw(s, right)
            }
            Kind::Star => {
                let left = node_id.left(self);
                let leftkind = self.get_kind(left);
                match leftkind {
                    Kind::Concat | Kind::Star => {
                        write!(s, "(")?;
                        self.ppw(s, left)?;
                        write!(s, ")")?;
                    }
                    _ => {
                        self.ppw(s, left)?;
                    }
                };
                write!(s, "*")
            }
            Kind::Compl => {
                write!(s, "~(")?;
                self.ppw(s, node_id.left(self))?;
                write!(s, ")")
            }
            Kind::Lookbehind => {
                let lbleft = self.get_lookbehind_prev(node_id);
                let lbinner = self.get_lookbehind_inner(node_id);
                debug_assert!(lbleft.0 != u32::MAX, "lookbehind right is not u32::MAX");
                if lbleft != NodeId::MISSING {
                    write!(s, "❮")?;
                    self.ppw(s, lbleft)?;
                    write!(s, "❯")?;
                }

                write!(s, "(?<=")?;
                self.ppw(s, lbinner)?;
                write!(s, ")")
            }
            Kind::Lookahead => {
                let inner = self.get_lookahead_inner(node_id);
                write!(s, "(?=")?;
                self.ppw(s, inner)?;
                write!(s, ")")?;
                let extra = self.get_extra(node_id);
                if extra == u32::MAX {
                    write!(s, "{{∅}}")?;
                } else {
                    let rels = NullsId(extra);
                    let hi = self.mb.nb.max_rel(rels);
                    let lo = self.mb.nb.min_rel(rels);
                    if hi != 0 {
                        write!(s, "{{")?;
                        if lo == hi {
                            write!(s, "{hi}")?;
                        } else {
                            write!(s, "{lo}..{hi}")?;
                        }
                        write!(s, "}}")?;
                    }
                }
                if node_id.right(self) == NodeId::MISSING {
                    Ok(())
                } else {
                    write!(s, "❮")?;
                    self.ppw(s, node_id.right(self))?;
                    write!(s, "❯")
                }
            }
            Kind::Ordered => {
                let body = node_id.left(self);
                let packed = self.get_extra(node_id);
                let step = packed & 0xFFFF;
                let best = packed >> 16;
                write!(s, "#(")?;
                self.ppw(s, body)?;
                write!(s, ")s{}b{}", step, best)
            }
        }
    }

    pub fn mk_not_begins_with(&mut self, node: NodeId) -> NodeId {
        let node_ts = self.mk_concat(node, NodeId::TS);
        self.mk_compl(node_ts)
    }

    pub fn mk_pred_not(&mut self, set: TSetId) -> NodeId {
        let notset = self.solver().not_id(set);
        self.mk_pred(notset)
    }

    pub fn mk_u8(&mut self, char: u8) -> NodeId {
        let set_id = self.solver().u8_to_set_id(char);
        self.mk_pred(set_id)
    }

    pub fn mk_range_u8(&mut self, start: u8, end_inclusive: u8) -> NodeId {
        let rangeset = self.solver().range_to_set_id(start, end_inclusive);
        self.mk_pred(rangeset)
    }

    pub fn mk_pred_from_set(&mut self, set: TSetId) -> NodeId {
        self.mk_pred(set)
    }

    pub fn mk_ranges_u8(&mut self, ranges: &[(u8, u8)]) -> NodeId {
        let mut node = self.mk_range_u8(ranges[0].0, ranges[0].1);
        for &(lo, hi) in &ranges[1..] {
            let r = self.mk_range_u8(lo, hi);
            node = self.mk_union(node, r);
        }
        node
    }

    pub fn extract_literal_prefix(&self, node: NodeId) -> (Vec<u8>, bool) {
        let mut prefix = Vec::new();
        let mut curr = node;
        loop {
            if curr == NodeId::EPS {
                let full = !prefix.is_empty();
                return (prefix, full);
            }
            if curr == NodeId::BOT {
                break;
            }
            if curr.is_pred(self) {
                match self.solver_ref().single_byte(TSetId(self.get_extra(curr))) {
                    Some(byte) => {
                        prefix.push(byte);
                        return (prefix, true);
                    }
                    None => break, // multi-byte pred: pattern not fully consumed
                }
            }
            if !curr.is_concat(self) {
                break;
            }
            let left = curr.left(self);
            if !left.is_pred(self) {
                break;
            }
            match self.solver_ref().single_byte(TSetId(self.get_extra(left))) {
                Some(byte) => prefix.push(byte),
                None => break,
            }
            curr = curr.right(self);
        }
        (prefix, false)
    }

    pub fn required_literal_runs(&self, node: NodeId) -> Vec<Vec<u8>> {
        let mut runs = Vec::new();
        let mut run = Vec::new();
        let mut stack = vec![node];
        while let Some(curr) = stack.pop() {
            if curr.is_concat(self) {
                stack.push(curr.right(self));
                stack.push(curr.left(self));
                continue;
            }
            let byte = if curr.is_pred(self) {
                self.solver_ref().single_byte(TSetId(self.get_extra(curr)))
            } else {
                None
            };
            match byte {
                Some(byte) => run.push(byte),
                None => {
                    if !run.is_empty() {
                        runs.push(std::mem::take(&mut run));
                    }
                }
            }
        }
        if !run.is_empty() {
            runs.push(run);
        }
        runs
    }

    #[allow(dead_code)]
    pub(crate) fn mk_bytestring(&mut self, raw_str: &[u8]) -> NodeId {
        let mut result = NodeId::EPS;
        for byte in raw_str.iter().rev() {
            let node = self.mk_u8(*byte);
            result = self.mk_concat(node, result);
        }
        result
    }

    pub fn mk_string(&mut self, raw_str: &str) -> NodeId {
        let mut result = NodeId::EPS;
        for byte in raw_str.bytes().rev() {
            let node = self.mk_u8(byte);
            result = self.mk_concat(node, result);
        }
        result
    }

    pub fn prune_fwd(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<(NodeId, bool), NodeId>,
    ) -> NodeId {
        self.prune_rec::<true>(node_id, memo, false)
    }

    pub fn accept_lone_lookahead(&mut self, node_id: NodeId) -> NodeId {
        if node_id.is_lookahead(self) && self.get_lookahead_tail(node_id).is_missing() {
            let rel = self.get_lookahead_rel(node_id);
            if rel != u32::MAX && rel == self.get_lookahead_rel_lo(node_id) {
                return self.mk_lookahead_internal(NodeId::TS, NodeId::MISSING, rel);
            }
        }
        node_id
    }

    pub fn prune_rev(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<(NodeId, bool), NodeId>,
    ) -> NodeId {
        self.prune_rec::<false>(node_id, memo, false)
    }

    pub fn simplify_fwd_initial(&mut self, node_id: NodeId) -> NodeId {
        let mut memo: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        if self.get_kind(node_id) == Kind::Concat {
            let l = self.simplify_fwd_initial_rec(node_id.left(self), &mut memo);
            let r = self.simplify_fwd_initial_rec(node_id.right(self), &mut memo);
            if r.is_concat(self)
                && r.left(self).is_ts()
                && !r.right(self).is_lookahead(self)
                && l.is_begin_nullable(self)
                && !l.contains_tags(self)
            {
                return r;
            }
        }

        self.simplify_fwd_initial_rec(node_id, &mut memo)
    }

    fn simplify_fwd_initial_rec(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        if let Some(&v) = memo.get(&node_id) {
            return v;
        }

        if self.get_kind(node_id) == Kind::Concat {
            return self.concat_spine_fold(
                node_id,
                memo,
                |b, n, m| b.simplify_fwd_initial_rec(n, m),
                |b, l, acc| b.simplify_fwd_concat(l, acc),
            );
        }

        let out = match self.get_kind(node_id) {
            Kind::Union => {
                let mut parts: Vec<NodeId> = Vec::new();
                self.iter_unions_b(node_id, &mut |_, v| parts.push(v));
                for p in &mut parts {
                    *p = self.simplify_fwd_initial_rec(*p, memo);
                }
                parts
                    .iter()
                    .rev()
                    .fold(NodeId::BOT, |acc, &p| self.mk_union(p, acc))
            }
            Kind::Inter => {
                let l = self.simplify_fwd_initial_rec(node_id.left(self), memo);
                let r = self.simplify_fwd_initial_rec(node_id.right(self), memo);
                let mut distributed = None;
                for (u, other) in [(l, r), (r, l)] {
                    if u.is_union(self) && u.contains_lookahead(self) {
                        let mut branches: Vec<NodeId> = Vec::new();
                        self.iter_unions_b(u, &mut |_, v| branches.push(v));
                        let mut acc = NodeId::BOT;
                        for &br in branches.iter().rev() {
                            let arm = self.mk_inter(br, other);
                            let arm = self.simplify_fwd_initial_rec(arm, memo);
                            acc = self.mk_union(arm, acc);
                        }
                        distributed = Some(acc);
                        break;
                    }
                }
                if let Some(acc) = distributed {
                    acc
                } else if let Some(look) = self.eps_inter_look(l, r) {
                    look
                } else {
                    self.mk_inter(l, r)
                }
            }
            _ => node_id,
        };
        memo.insert(node_id, out);
        out
    }

    fn simplify_fwd_concat(&mut self, l: NodeId, r: NodeId) -> NodeId {
        let tail_starts_begin = self.starts_with_begin_past_tags(r);
        if tail_starts_begin
            && !self.contains_anchors(l)
            && !self.contains_look(l)
            && !l.contains_tags(self)
        {
            return if self.is_nullable(l, Nullability::BEGIN) {
                r
            } else {
                NodeId::BOT
            };
        }
        if l == NodeId::TS
            && r.is_lookahead(self)
            && self.get_lookahead_tail(r).is_missing()
            && self.get_lookahead_rel(r) == 0
        {
            let body = self.get_lookahead_inner(r);
            if self.is_nullable(body, Nullability::END) {
                return NodeId::TS;
            }
        }
        if l != NodeId::TS {
            return self.mk_concat(l, r);
        }
        if let Some(rewritten) = self.try_begin_neg_pred_rewrite(r) {
            return rewritten;
        }
        let (head, tail) = if r.is_concat(self) {
            (r.left(self), r.right(self))
        } else {
            (r, NodeId::EPS)
        };
        self.try_covers_all_after_begin_union(head, tail)
            .unwrap_or_else(|| self.mk_concat(l, r))
    }

    fn try_covers_all_after_begin_union(&mut self, head: NodeId, tail: NodeId) -> Option<NodeId> {
        if !head.is_union(self) || !head.left(self).is_begin() {
            return None;
        }
        let y = head.right(self);
        if !y.is_pred(self) || !tail.is_concat(self) {
            return None;
        }
        let tl = tail.left(self);
        let tr = tail.right(self);
        let y_tset = y.pred_tset(self);
        let covers_all = if tl == NodeId::TS {
            self.solver().is_full_id(y_tset)
        } else if let Some(x_pred) = tl.is_pred_star(self) {
            let x_ts = x_pred.pred_tset(self);
            let combined = self.solver().or_id(x_ts, y_tset);
            self.solver().is_full_id(combined)
        } else {
            false
        };
        covers_all.then(|| self.mk_concat(NodeId::TS, tr))
    }

    pub fn simplify_rev_initial(&mut self, node_id: NodeId) -> NodeId {
        let mut memo: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        self.simplify_rev_initial_rec(node_id, &mut memo)
    }

    fn simplify_rev_initial_rec(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        if let Some(&v) = memo.get(&node_id) {
            return v;
        }
        if self.get_kind(node_id) == Kind::Concat {
            return self.concat_spine_fold(
                node_id,
                memo,
                |b, n, m| b.simplify_rev_initial_rec(n, m),
                |b, l, acc| b.simplify_rev_concat(l, acc),
            );
        }

        let out = match self.get_kind(node_id) {
            Kind::Union => {
                let mut parts: Vec<NodeId> = Vec::new();
                self.iter_unions_b(node_id, &mut |_, v| parts.push(v));
                for p in &mut parts {
                    *p = self.simplify_rev_initial_rec(*p, memo);
                }
                parts
                    .iter()
                    .rev()
                    .fold(NodeId::BOT, |acc, &p| self.mk_union(p, acc))
            }
            Kind::Inter => {
                let l = self.simplify_rev_initial_rec(node_id.left(self), memo);
                let r = self.simplify_rev_initial_rec(node_id.right(self), memo);
                self.mk_inter(l, r)
            }
            Kind::Lookbehind => {
                let inner = self.simplify_rev_initial_rec(node_id.left(self), memo);
                let prev = node_id.right(self);
                let prev = if prev == NodeId::MISSING {
                    prev
                } else {
                    self.simplify_rev_initial_rec(prev, memo)
                };
                self.mk_lookbehind(inner, prev)
            }
            _ => node_id,
        };
        memo.insert(node_id, out);
        out
    }

    fn simplify_rev_concat(&mut self, l: NodeId, r: NodeId) -> NodeId {
        if l != NodeId::TS {
            return self.mk_concat(l, r);
        }
        if let Some(rewritten) = self.try_begin_neg_pred_rewrite(r) {
            return rewritten;
        }
        let (tail1, tail2) = if r.is_concat(self) {
            (r.left(self), r.right(self))
        } else {
            (r, NodeId::EPS)
        };

        if tail1.is_begin() && tail2 == NodeId::EPS {
            return r;
        }
        if (tail1.is_begin() || tail1.is_end()) && self.nullability(r) == Nullability::NEVER {
            return r;
        }

        self.try_covers_all_after_begin_union(tail1, tail2)
            .unwrap_or_else(|| self.mk_concat(l, r))
    }

    pub fn rev_prefix_no_begin(&mut self, rev: NodeId) -> Option<NodeId> {
        if !rev.is_concat(self) || rev.left(self) != NodeId::BEGIN {
            return None;
        }
        let mid_tail = rev.right(self);
        let (neg, tail) = if mid_tail.is_concat(self) {
            (mid_tail.left(self), mid_tail.right(self))
        } else {
            (mid_tail, NodeId::EPS)
        };
        if !neg.is_compl(self) {
            return None;
        }
        let inside = neg.left(self);
        if !inside.is_concat(self) || inside.left(self) != NodeId::TS {
            return None;
        }
        let not_c = self.neg_single_char(inside.right(self))?;
        let not_c_tail = self.mk_concat(not_c, tail);
        Some(self.mk_concat(NodeId::TS, not_c_tail))
    }

    fn neg_single_char(&mut self, c: NodeId) -> Option<NodeId> {
        if c.is_pred(self) {
            let c_tset = c.pred_tset(self);
            return Some(self.mk_pred_not(c_tset));
        }
        let uc = crate::unicode_classes::utf8_char(self);
        let uc_rev = self.reverse(uc).ok()?;
        if self.subsumes(uc_rev, c) == Some(true) {
            let not_c = self.mk_compl(c);
            Some(self.mk_inter(not_c, uc_rev))
        } else {
            None
        }
    }

    fn try_begin_neg_pred_rewrite(&mut self, r: NodeId) -> Option<NodeId> {
        if !r.is_concat(self) {
            return None;
        }
        let begin = r.left(self);
        let mid_tail = r.right(self);
        if !begin.is_begin() {
            return None;
        }
        let (neg, tail) = if mid_tail.is_concat(self) {
            (mid_tail.left(self), mid_tail.right(self))
        } else {
            (mid_tail, NodeId::EPS)
        };
        if !neg.is_compl(self) {
            return None;
        }
        let inside = neg.left(self);
        if !inside.is_concat(self) {
            return None;
        }
        let ts_part = inside.left(self);
        let c_pred = inside.right(self);
        if ts_part != NodeId::TS || !c_pred.is_pred(self) {
            return None;
        }
        let c_tset = c_pred.pred_tset(self);
        let not_c = self.mk_pred_not(c_tset);
        let left_branch = self.mk_concat(NodeId::BEGIN, tail);
        let not_c_tail = self.mk_concat(not_c, tail);
        let right_branch = self.mk_concat(NodeId::TS, not_c_tail);
        Some(self.mk_union(left_branch, right_branch))
    }

    fn strip_la_body_end(&mut self, n: NodeId) -> NodeId {
        if !n.is_concat(self) {
            return n;
        }
        let l = n.left(self);
        let r = n.right(self);
        if l == NodeId::TS && r == NodeId::END {
            return NodeId::TS;
        }
        let new_r = self.strip_la_body_end(r);
        if new_r == r {
            n
        } else {
            self.mk_concat(l, new_r)
        }
    }

    fn prune_rec<const FWD: bool>(
        &mut self,
        node_id: NodeId,
        memo: &mut FxHashMap<(NodeId, bool), NodeId>,
        in_la: bool,
    ) -> NodeId {
        debug_assert!(node_id != NodeId::MISSING);
        if node_id == NodeId::MISSING {
            return node_id;
        }
        if let Some(&v) = memo.get(&(node_id, in_la)) {
            return v;
        }
        if node_id.kind(self) == Kind::Concat {
            let mut spine: Vec<NodeId> = Vec::new();
            let mut cur = node_id;
            let mut acc = loop {
                if cur.kind(self) != Kind::Concat {
                    break self.prune_rec::<FWD>(cur, memo, in_la);
                }
                if let Some(&v) = memo.get(&(cur, in_la)) {
                    break v;
                }
                let (cl, cr) = (cur.left(self), cur.right(self));
                if FWD
                    && cl.is_ts()
                    && cr.is_lookahead(self)
                    && self.get_lookahead_tail(cr).is_missing()
                    && self.get_lookahead_rel(cr) == 0
                    && self.is_nullable(self.get_lookahead_inner(cr), Nullability::END)
                {
                    break NodeId::TS;
                }
                spine.push(cur);
                cur = cr;
            };
            for &n in spine.iter().rev() {
                let l = self.prune_rec::<FWD>(n.left(self), memo, in_la);
                acc = self.mk_concat(l, acc);
                memo.insert((n, in_la), acc);
            }
            return acc;
        }
        let (l, r) = (node_id.left(self), node_id.right(self));
        let out = match node_id.kind(self) {
            Kind::Union => {
                let l = self.prune_rec::<FWD>(l, memo, in_la);
                let r = self.prune_rec::<FWD>(r, memo, in_la);
                let mut parts: Vec<NodeId> = Vec::new();
                parts.push(l);
                self.iter_unions_b(r, &mut |_, v| parts.push(v));
                for p in &mut parts {
                    *p = self.prune_rec::<FWD>(*p, memo, in_la);
                }

                if FWD && !in_la {
                    let mut best: FxHashMap<NodeId, u32> = FxHashMap::default();
                    for &p in &parts {
                        if p.is_pure_lookahead(self) {
                            let body = self.get_lookahead_inner(p);
                            let lo = self.get_lookahead_rel_lo(p);
                            best.entry(body)
                                .and_modify(|r| *r = (*r).min(lo))
                                .or_insert(lo);
                        }
                    }
                    parts.iter().rev().fold(NodeId::BOT, |acc, &p| {
                        if p.is_pure_lookahead(self) {
                            let body = self.get_lookahead_inner(p);
                            if self.get_lookahead_rel_lo(p) != best[&body] {
                                return acc;
                            }
                        }
                        self.mk_union(p, acc)
                    })
                } else if FWD {
                    parts
                        .iter()
                        .rev()
                        .fold(NodeId::BOT, |acc, &p| self.mk_union(p, acc))
                } else {
                    let mut rels_map: FxHashMap<(NodeId, NodeId), NullsId> = FxHashMap::default();
                    for &p in &parts {
                        if p.is_lookahead(self) && self.get_extra(p) != u32::MAX {
                            let body = self.get_lookahead_inner(p);
                            let tail = self.get_lookahead_tail(p);
                            let rels = NullsId(self.get_extra(p));
                            rels_map
                                .entry((body, tail))
                                .and_modify(|r| *r = self.mb.nb.or_id(*r, rels))
                                .or_insert(rels);
                        }
                    }
                    let mut la_acc = NodeId::BOT;
                    for ((body, tail), rels) in rels_map {
                        let lo = self.mb.nb.min_rel(rels);
                        let hi = self.mb.nb.max_rel(rels);
                        let node = if lo == hi {
                            self.mk_lookahead_internal(body, tail, hi)
                        } else {
                            self.mk_lookahead_nid(body, tail, rels)
                        };
                        la_acc = self.mk_union(node, la_acc);
                    }
                    parts.iter().rev().fold(la_acc, |acc, &p| {
                        if p.is_lookahead(self) && self.get_extra(p) != u32::MAX {
                            acc
                        } else {
                            self.mk_union(p, acc)
                        }
                    })
                }
            }
            Kind::Inter => {
                let l = self.prune_rec::<FWD>(l, memo, in_la);
                let r = self.prune_rec::<FWD>(r, memo, in_la);
                self.mk_inter(l, r)
            }
            Kind::Compl => {
                let l = self.prune_rec::<FWD>(l, memo, in_la);
                self.mk_compl(l)
            }
            Kind::Lookahead => {
                let extra = self.get_extra(node_id);
                let inner = self.get_lookahead_inner(node_id);
                let la_tail_missing = self.get_lookahead_tail(node_id).is_missing();
                let la_tail_anchor_free =
                    la_tail_missing || !self.contains_anchors(self.get_lookahead_tail(node_id));
                let body = if !in_la && la_tail_anchor_free {
                    self.strip_la_body_end(inner)
                } else {
                    inner
                };
                let body = self.prune_rec::<FWD>(body, memo, true);

                let tail = if la_tail_missing {
                    NodeId::MISSING
                } else {
                    self.prune_rec::<FWD>(self.get_lookahead_tail(node_id), memo, true)
                };
                if extra == u32::MAX {
                    self.mk_lookahead_internal(body, tail, u32::MAX)
                } else {
                    let rels = NullsId(extra);
                    let lo = self.mb.nb.min_rel(rels);
                    let hi = self.mb.nb.max_rel(rels);
                    if lo == hi {
                        self.mk_lookahead_internal(body, tail, hi)
                    } else {
                        self.mk_lookahead_nid(body, tail, rels)
                    }
                }
            }
            Kind::Begin => {
                if in_la {
                    node_id
                } else {
                    NodeId::BOT
                }
            }
            Kind::Ordered => {
                let body = self.prune_rec::<FWD>(l, memo, in_la);
                let chain = self.prune_rec::<FWD>(r, memo, in_la);
                self.mk_ordered(body, chain, self.get_extra(node_id))
            }
            Kind::End | Kind::Pred | Kind::Tag => node_id,
            Kind::Star => {
                let l = self.prune_rec::<FWD>(l, memo, in_la);
                self.mk_star(l)
            }
            Kind::Lookbehind => {
                let l = self.prune_rec::<FWD>(l, memo, in_la);
                if r.is_missing() {
                    l
                } else {
                    node_id
                }
            }
            Kind::Concat => unreachable!("concat is handled by the spine loop above"),
        };
        memo.insert((node_id, in_la), out);
        out
    }

    pub fn mk_unions(&mut self, nodes: impl DoubleEndedIterator<Item = NodeId>) -> NodeId {
        let mut sorted: Vec<NodeId> = nodes.collect();
        if sorted.len() <= 1 {
            return sorted.pop().unwrap_or(NodeId::BOT);
        }
        sorted.sort();
        sorted.dedup();
        sorted.retain(|&x| x != NodeId::BOT);
        if sorted.is_empty() {
            return NodeId::BOT;
        }
        if sorted.len() > 16 {
            let mut by_head: FxHashMap<NodeId, Vec<NodeId>> = FxHashMap::default();
            let mut non_concat: Vec<NodeId> = Vec::new();
            for &n in &sorted {
                if n.is_concat(self) {
                    by_head.entry(self.get_left(n)).or_default().push(n);
                } else {
                    non_concat.push(n);
                }
            }
            let mut absorbed: Vec<NodeId> = Vec::new();
            for &n in &non_concat {
                if by_head.contains_key(&n) {
                    absorbed.push(n);
                }
            }
            if !absorbed.is_empty() {
                non_concat.retain(|n| !absorbed.contains(n));
            }
            if by_head.len() < sorted.len() {
                let mut groups: Vec<NodeId> = non_concat;
                for (head, tails) in by_head {
                    let mut tail_nodes: Vec<NodeId> =
                        tails.iter().map(|&n| self.get_right(n)).collect();
                    if absorbed.contains(&head) {
                        tail_nodes.push(NodeId::EPS);
                    }
                    let tail_union = self.mk_unions(tail_nodes.into_iter());
                    let factored = self.mk_concat(head, tail_union);
                    groups.push(factored);
                }
                groups.sort();
                groups.dedup();
                return self.mk_unions_balanced(&groups);
            }
        }
        self.mk_unions_balanced(&sorted)
    }

    fn mk_unions_balanced(&mut self, nodes: &[NodeId]) -> NodeId {
        match nodes.len() {
            0 => NodeId::BOT,
            1 => nodes[0],
            n => {
                let mid = n / 2;
                let left = self.mk_unions_balanced(&nodes[..mid]);
                let right = self.mk_unions_balanced(&nodes[mid..]);
                self.mk_union(left, right)
            }
        }
    }

    pub fn mk_inters(&mut self, nodes: impl DoubleEndedIterator<Item = NodeId>) -> NodeId {
        nodes.rev().fold(NodeId::TS, |acc, v| self.mk_inter(acc, v))
    }

    pub fn mk_concats(&mut self, nodes: impl DoubleEndedIterator<Item = NodeId>) -> NodeId {
        nodes
            .rev()
            .fold(NodeId::EPS, |acc, x| self.mk_concat(x, acc))
    }
}

impl RegexBuilder {
    pub fn iter_sat(
        &mut self,
        stack: &mut Vec<(TRegexId, TSetId)>,
        f: &mut impl FnMut(&mut RegexBuilder, NodeId, TSetId),
    ) {
        debug_assert!(!stack.is_empty());
        loop {
            match stack.pop() {
                None => return,
                Some((curr, curr_set)) => match *self.get_tregex(curr) {
                    TRegex::Leaf(n) => {
                        if n != NodeId::BOT {
                            f(self, n, curr_set);
                        }
                    }
                    TRegex::ITE(cnd, then_id, else_id) => {
                        if else_id != TRegexId::BOT {
                            let notcnd = self.solver().not_id(cnd);
                            let interset1 = self.solver().and_id(curr_set, notcnd);
                            stack.push((else_id, interset1));
                        }
                        let interset2 = self.solver().and_id(curr_set, cnd);
                        stack.push((then_id, interset2));
                    }
                },
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn extract_sat(&self, term_id: TRegexId) -> Vec<NodeId> {
        match self.get_tregex(term_id).clone() {
            TRegex::Leaf(node_id) => {
                if NodeId::BOT == node_id {
                    vec![]
                } else {
                    vec![node_id]
                }
            }
            TRegex::ITE(_, then_id, else_id) => {
                let mut then_nodes = self.extract_sat(then_id);
                let mut else_nodes = self.extract_sat(else_id);
                then_nodes.append(&mut else_nodes);
                then_nodes
            }
        }
    }

    pub(crate) fn iter_unions_b(
        &mut self,
        curr: NodeId,
        f: &mut impl FnMut(&mut RegexBuilder, NodeId),
    ) {
        let mut curr = curr;
        while curr.is_union(self) {
            f(self, curr.left(self));
            curr = curr.right(self);
        }
        f(self, curr);
    }

    pub fn try_elim_lookarounds(&mut self, node_id: NodeId) -> Option<NodeId> {
        if !self.contains_look(node_id) {
            return Some(node_id);
        }
        let terms = self.elim_terms(node_id)?;
        let mut out = NodeId::BOT;
        for t in terms {
            let mut parts = Vec::new();
            if t.pre != NodeId::TS {
                parts.push(t.pre);
            }
            parts.push(t.body);
            if t.post != NodeId::TS {
                parts.push(t.post);
            }
            let n = self.mk_concats(parts.into_iter());
            out = self.mk_union(out, n);
        }
        Some(out)
    }

    fn elim_terms(&mut self, node_id: NodeId) -> Option<Vec<ElimTerm>> {
        const MAX_TERMS: usize = 64;
        let plain = |n| ElimTerm {
            pre: NodeId::TS,
            body: n,
            post: NodeId::TS,
            opaque: false,
        };
        if !self.contains_look(node_id) {
            return Some(vec![plain(node_id)]);
        }
        let terms = match self.get_kind(node_id) {
            Kind::Pred | Kind::Begin | Kind::End | Kind::Tag => vec![plain(node_id)],
            Kind::Union => {
                let mut t = self.elim_terms(node_id.left(self))?;
                t.extend(self.elim_terms(node_id.right(self))?);
                t
            }
            Kind::Inter => {
                let tl = self.elim_terms(node_id.left(self))?;
                let tr = self.elim_terms(node_id.right(self))?;
                let mut t = Vec::new();
                for l in &tl {
                    for r in &tr {
                        if l.opaque || r.opaque {
                            return None;
                        }
                        t.push(ElimTerm {
                            pre: self.mk_inter(l.pre, r.pre),
                            body: self.mk_inter(l.body, r.body),
                            post: self.mk_inter(l.post, r.post),
                            opaque: false,
                        });
                    }
                }
                t
            }
            Kind::Concat => {
                let tl = self.elim_terms(node_id.left(self))?;
                let tr = self.elim_terms(node_id.right(self))?;
                let mut t = Vec::new();
                for l in &tl {
                    for r in &tr {
                        if l.opaque || l.post != NodeId::TS {
                            return None;
                        }
                        let pre = if r.pre == NodeId::TS {
                            l.pre
                        } else if self.get_min_max_length(l.body).1 == 0 {
                            self.mk_inter(l.pre, r.pre)
                        } else {
                            return None;
                        };
                        t.push(ElimTerm {
                            pre,
                            body: self.mk_concat(l.body, r.body),
                            post: r.post,
                            opaque: r.opaque,
                        });
                    }
                }
                t
            }
            Kind::Lookahead => {
                let rel = self.get_lookahead_rel(node_id);
                if rel != 0 && rel != u32::MAX {
                    return None;
                }
                let inner = self.get_lookahead_inner(node_id);
                if self.contains_look(inner) {
                    return None;
                }
                let cond = self.mk_concat(inner, NodeId::TS);
                let tail = self.get_lookahead_tail(node_id).missing_to_eps();
                let tt = self.elim_terms(tail)?;
                let mut t = Vec::new();
                for r in &tt {
                    if r.pre != NodeId::TS || r.opaque {
                        return None;
                    }
                    if self.get_min_max_length(r.body).1 == 0 {
                        t.push(ElimTerm {
                            pre: NodeId::TS,
                            body: r.body,
                            post: self.mk_inter(cond, r.post),
                            opaque: false,
                        });
                    } else {
                        let rest = self.mk_concat(r.body, r.post);
                        let rest_ts = self.mk_concat(rest, NodeId::TS);
                        t.push(ElimTerm {
                            pre: NodeId::TS,
                            body: self.mk_inter(cond, rest_ts),
                            post: NodeId::TS,
                            opaque: true,
                        });
                    }
                }
                t
            }
            Kind::Lookbehind => {
                let inner = self.get_lookbehind_inner(node_id);
                if self.contains_look(inner) {
                    return None;
                }
                let ctx = self.mk_concat(NodeId::TS, inner);
                let prev = self.get_lookbehind_prev(node_id);
                let tp = if prev.is_missing() {
                    vec![ElimTerm {
                        pre: NodeId::TS,
                        body: NodeId::EPS,
                        post: NodeId::TS,
                        opaque: false,
                    }]
                } else {
                    self.elim_terms(prev)?
                };
                let mut t = Vec::new();
                for p in &tp {
                    if p.opaque || p.post != NodeId::TS || self.get_min_max_length(p.body).1 != 0 {
                        return None;
                    }
                    t.push(ElimTerm {
                        pre: self.mk_inter(p.pre, ctx),
                        body: p.body,
                        post: NodeId::TS,
                        opaque: false,
                    });
                }
                t
            }
            Kind::Star | Kind::Compl | Kind::Ordered => return None,
        };
        if terms.len() > MAX_TERMS {
            return None;
        }
        Some(terms)
    }

    pub(crate) fn mk_non_nullable_safe(&mut self, node: NodeId, mask: Nullability) -> NodeId {
        if self.nullability(node) == Nullability::NEVER {
            return node;
        }
        let (_, max_len) = self.get_min_max_length(node);
        if max_len == 0 {
            return self.drop_mask_nullable_disjuncts(node, mask);
        }
        self.mk_inter(NodeId::TOPPLUS, node)
    }

    fn is_pure_anchor_chain(&self, node: NodeId) -> bool {
        if node == NodeId::EPS {
            return true;
        }
        match self.get_kind(node) {
            Kind::Begin | Kind::End | Kind::Tag => true,
            Kind::Union | Kind::Concat => {
                self.is_pure_anchor_chain(node.left(self))
                    && self.is_pure_anchor_chain(node.right(self))
            }
            _ => false,
        }
    }

    fn drop_mask_nullable_disjuncts(&mut self, node: NodeId, mask: Nullability) -> NodeId {
        if self.get_kind(node) == Kind::Union {
            let l = node.left(self);
            let r = node.right(self);
            let nl = self.drop_mask_nullable_disjuncts(l, mask);
            let nr = self.drop_mask_nullable_disjuncts(r, mask);
            return self.mk_union(nl, nr);
        }
        if self.get_kind(node) == Kind::Inter {
            let l = node.left(self);
            let r = node.right(self);
            let nl = self.drop_mask_nullable_disjuncts(l, mask);
            if nl != l {
                return self.mk_inter(nl, r);
            }
            let nr = self.drop_mask_nullable_disjuncts(r, mask);
            if nr != r {
                return self.mk_inter(l, nr);
            }
            return node;
        }
        if self.get_kind(node) == Kind::Concat {
            let l = node.left(self);
            let r = node.right(self);
            if self.is_pure_anchor_chain(l) && self.is_nullable(l, mask) {
                return self.drop_mask_nullable_disjuncts(r, mask);
            }
            return node;
        }
        if self.get_kind(node) == Kind::Lookbehind {
            let inner = self.get_lookbehind_inner(node);
            let prev = self.get_lookbehind_prev(node);
            if prev == NodeId::MISSING {
                return node;
            }
            let nprev = self.drop_mask_nullable_disjuncts(prev, mask);
            if nprev == prev {
                return node;
            }
            return self
                .mk_lookbehind_internal(inner, nprev)
                .expect("drop_mask_nullable_disjuncts: mk_lookbehind_internal");
        }
        if self.is_pure_anchor_chain(node) && self.is_nullable(node, mask) {
            NodeId::BOT
        } else {
            node
        }
    }

    pub fn iter_find_stack(
        &self,
        stack: &mut Vec<TRegexId>,
        mut f: impl FnMut(NodeId) -> bool,
    ) -> bool {
        loop {
            match stack.pop() {
                None => return false,
                Some(curr) => match self.get_tregex(curr) {
                    TRegex::Leaf(n) => {
                        let mut curr = *n;
                        while curr != NodeId::BOT {
                            match self.get_kind(curr) {
                                Kind::Union => {
                                    if f(curr.left(self)) {
                                        return true;
                                    }
                                    curr = curr.right(self);
                                }
                                _ => {
                                    if f(*n) {
                                        return true;
                                    }
                                    curr = NodeId::BOT;
                                }
                            }
                        }
                    }
                    TRegex::ITE(_, then_id, else_id) => {
                        if *else_id != TRegexId::BOT {
                            stack.push(*else_id);
                        }
                        stack.push(*then_id);
                    }
                },
            }
        }
    }

    pub fn is_empty_lang(&mut self, node: NodeId) -> Option<bool> {
        if node == NodeId::BOT {
            return Some(true);
        }
        if self.nullability(node) != Nullability::NEVER {
            return Some(false);
        }
        if let Some(cached) = self.cache_empty.get(&node) {
            if cached.is_checked() {
                return Some(cached.is_empty());
            }
        }
        let node = if !self.contains_look(node) {
            node
        } else {
            self.try_elim_lookarounds(node)?
        };
        match self.is_empty_lang_internal(node) {
            Ok(flag) => Some(flag == NodeFlags::IS_EMPTY),
            Err(_) => None,
        }
    }

    fn is_empty_lang_internal(&mut self, initial_node: NodeId) -> Result<NodeFlags, ResharpError> {
        if !self.get_meta_flags(initial_node).contains_inter() {
            return Ok(NodeFlags::ZERO);
        }

        let mut visited: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        let mut worklist: VecDeque<NodeId> = VecDeque::new();
        let begin_der = self.der(initial_node, Nullability::BEGIN)?;
        let mut stack = Vec::new();
        stack.push(begin_der);
        let found_nullable_right_away = self.iter_find_stack(&mut stack, |node| {
            visited.insert(node, initial_node);
            if self.any_nonbegin_nullable(node) {
                true
            } else {
                worklist.push_back(node);
                false
            }
        });
        if found_nullable_right_away {
            return Ok(NodeFlags::ZERO);
        }

        worklist.push_back(initial_node);
        let isempty_flag: NodeFlags;
        let mut found_node = NodeId::BOT;
        let node_budget_start = self.num_created;

        loop {
            if visited.len() > IS_EMPTY_LANG_NODE_BUDGET
                || self.num_created.wrapping_sub(node_budget_start) as usize
                    > IS_EMPTY_LANG_CREATION_BUDGET as usize
            {
                return Err(ResharpError::StateSpaceExplosion);
            }
            match worklist.pop_front() {
                None => {
                    isempty_flag = NodeFlags::IS_EMPTY;
                    break;
                }
                Some(outer) => {
                    if let Some(cached) = self.cache_empty.get(&outer) {
                        if cached.is_checked() {
                            if cached.is_empty() {
                                continue;
                            } else {
                                return Ok(NodeFlags::ZERO);
                            }
                        }
                    }

                    let derivative = self.der(outer, Nullability::CENTER)?;

                    stack.push(derivative);

                    let found_null = self.iter_find_stack(&mut stack, |node| {
                        if let std::collections::hash_map::Entry::Vacant(e) = visited.entry(node) {
                            found_node = node;
                            if !self.get_meta_flags(node).contains_inter() {
                                true
                            } else {
                                e.insert(outer);
                                worklist.push_front(node);
                                self.any_nonbegin_nullable(node)
                            }
                        } else {
                            false
                        }
                    });
                    if found_null {
                        self.cache_empty.insert(outer, NodeFlags::IS_CHECKED);
                        isempty_flag = NodeFlags::ZERO;
                        break;
                    }
                }
            }
        }

        self.cache_empty.insert(
            initial_node,
            NodeFlags(isempty_flag.0 | NodeFlags::IS_CHECKED.0),
        );
        Ok(isempty_flag)
    }

    /// check if `larger_lang` subsumes `smaller_lang` (i.e. L(smaller) ⊆ L(larger)).
    pub fn subsumes(&mut self, larger_lang: NodeId, smaller_lang: NodeId) -> Option<bool> {
        if larger_lang == smaller_lang {
            return Some(true);
        }

        // assess initial nullability
        if self
            .nullability(larger_lang)
            .not()
            .and(self.nullability(smaller_lang))
            != Nullability::NEVER
        {
            return Some(false);
        }

        // check language nullability
        // if (B &~ A) ≡ ⊥ then B ⊆ A
        // this means  L(B) \ L(A) = {}
        // eg. (a &~ .*) = ⊥ means .* subsumes a
        let wrap = |b: &mut Self, n: NodeId| {
            if b.contains_look(n) {
                let tmp = b.mk_concat(n, NodeId::TS);
                b.mk_concat(NodeId::TS, tmp)
            } else {
                n
            }
        };
        let smaller_lang = wrap(self, smaller_lang);
        let larger_lang = wrap(self, larger_lang);

        let nota = self.mk_compl(larger_lang);
        let diff = self.mk_inter(smaller_lang, nota);
        self.is_empty_lang(diff)
    }

    /// `Some(true)` if `L(node)` === `L(_*)`, `None` when the check runs out of budget
    pub fn is_full_lang(&mut self, node: NodeId) -> Option<bool> {
        let compl = self.mk_compl(node);
        self.is_empty_lang(compl)
    }

    pub fn is_equiv(&mut self, left: NodeId, right: NodeId) -> Option<bool> {
        if self.nullability(left) != self.nullability(right) {
            return Some(false);
        }
        if left == right {
            return Some(true);
        }

        fn find(
            node: NodeId,
            uf_mapping: &mut FxHashMap<NodeId, usize>,
            uf: &mut union_find::UF,
        ) -> usize {
            if let Some(&id) = uf_mapping.get(&node) {
                uf.find(id)
            } else {
                let new_id = uf.new_key();
                uf_mapping.insert(node, new_id);
                new_id
            }
        }

        let mut uf_mapping: FxHashMap<NodeId, usize> = FxHashMap::default();
        let mut uf = union_find::UF::new();
        let uleft = find(left, &mut uf_mapping, &mut uf);
        let uright = find(right, &mut uf_mapping, &mut uf);
        uf.union(uleft, uright);

        let mut stack: Vec<(NodeId, NodeId)> = vec![(left, right)];
        let mut pairs: Vec<(NodeId, NodeId)> = Vec::new();

        while let Some((a, b)) = stack.pop() {
            let der_a = self.der(a, Nullability::CENTER).ok()?;
            let der_b = self.der(b, Nullability::CENTER).ok()?;
            pairs.clear();
            self.mk_binary(der_a, der_b, &mut |_, l, r| {
                pairs.push((l, r));
                NodeId::BOT
            });
            for &(l, r) in pairs.iter() {
                if l == r {
                    continue;
                }
                if self.nullability(l) != self.nullability(r) {
                    return Some(false);
                }
                if l == NodeId::BOT || r == NodeId::BOT {
                    let non_bot = if l == NodeId::BOT { r } else { l };
                    let u_bot = find(NodeId::BOT, &mut uf_mapping, &mut uf);
                    let u_other = find(non_bot, &mut uf_mapping, &mut uf);
                    if uf.union(u_bot, u_other) && !self.is_empty_lang(non_bot)? {
                        return Some(false);
                    }
                    continue;
                }
                let ul = find(l, &mut uf_mapping, &mut uf);
                let ur = find(r, &mut uf_mapping, &mut uf);
                if uf.union(ul, ur) {
                    stack.push((l, r));
                }
            }
        }
        Some(true)
    }

    /// Language-preserving simplification; expensive.
    pub fn simplify(&mut self, node_id: NodeId) -> NodeId {
        let mut memo: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        self.simplify_rec(node_id, &mut memo)
    }

    /// `aX|bX|Y` -> `(a|b)X|Y`
    fn factor_union_tails(
        &mut self,
        union: NodeId,
        memo: &mut FxHashMap<NodeId, NodeId>,
    ) -> NodeId {
        if !union.is_union(self) {
            return union;
        }
        let mut arms: Vec<NodeId> = Vec::new();
        self.iter_unions_b(union, &mut |_, arm| arms.push(arm));
        let mut by_tail: FxHashMap<NodeId, Vec<NodeId>> = FxHashMap::default();
        for &arm in &arms {
            if arm.is_concat(self) {
                by_tail
                    .entry(arm.right(self))
                    .or_default()
                    .push(arm.left(self));
            }
        }
        if by_tail.values().all(|heads| heads.len() < 2) {
            return union;
        }
        let mut out: Vec<NodeId> = Vec::new();
        for &arm in &arms {
            if arm.is_concat(self) {
                let tail = arm.right(self);
                let Some(heads) = by_tail.remove(&tail) else {
                    continue;
                };
                if heads.len() == 1 {
                    out.push(arm);
                } else {
                    let head = self.mk_unions(heads.into_iter());
                    let head = self.simplify_rec(head, memo);
                    out.push(self.mk_concat(head, tail));
                }
            } else {
                out.push(arm);
            }
        }
        let rw = self.mk_unions(out.into_iter());
        self.simplify_rec(rw, memo)
    }

    fn simplify_rec(&mut self, node_id: NodeId, memo: &mut FxHashMap<NodeId, NodeId>) -> NodeId {
        if let Some(&v) = memo.get(&node_id) {
            return v;
        }
        let rw = match self.get_kind(node_id) {
            Kind::Pred | Kind::Begin | Kind::End | Kind::Tag | Kind::Ordered => node_id,
            Kind::Lookahead | Kind::Lookbehind => node_id,
            Kind::Compl => {
                let body = self.simplify_rec(node_id.left(self), memo);
                self.mk_compl(body)
            }
            Kind::Concat => {
                let head = self.simplify_rec(node_id.left(self), memo);
                let tail = self.simplify_rec(node_id.right(self), memo);
                self.mk_concat(head, tail)
            }
            Kind::Star => {
                let body = self.simplify_rec(node_id.left(self), memo);
                self.mk_star(body)
            }
            Kind::Union => {
                let mut children: Vec<NodeId> = Vec::new();
                self.iter_unions_b(node_id, &mut |_, child| children.push(child));
                if children.len() > SIMPLIFY_UNION_SUBSUME_MAX {
                    let mut cleaned = NodeId::BOT;
                    for &child in &children {
                        let c = self.simplify_rec(child, memo);
                        cleaned = self.mk_union(cleaned, c);
                    }
                    self.factor_union_tails(cleaned, memo)
                } else if self.subsumes(node_id.left(self), node_id.right(self)) == Some(true) {
                    self.simplify_rec(node_id.left(self), memo)
                } else if self.subsumes(node_id.right(self), node_id.left(self)) == Some(true) {
                    self.simplify_rec(node_id.right(self), memo)
                } else {
                    let mut others: BTreeSet<NodeId> = children.iter().copied().collect();
                    let mut cleaned = NodeId::BOT;
                    for &child in &children {
                        let c = self.simplify_rec(child, memo);
                        if c == NodeId::BOT {
                            others.remove(&child);
                            continue;
                        }
                        others.remove(&child);
                        let rest = self.mk_unions(others.iter().copied());
                        if self.subsumes(rest, node_id) == Some(true) {
                            continue;
                        }
                        others.insert(c);
                        cleaned = self.mk_union(cleaned, c);
                    }
                    let cleaned = self.factor_union_tails(cleaned, memo);
                    if self.is_full_lang(cleaned) == Some(true) {
                        NodeId::TS
                    } else {
                        cleaned
                    }
                }
            }
            Kind::Inter => {
                let left = node_id.left(self);
                let right = node_id.right(self);
                if self.subsumes(left, right) == Some(true) {
                    self.simplify_rec(right, memo)
                } else if self.subsumes(right, left) == Some(true) {
                    self.simplify_rec(left, memo)
                } else if self.is_empty_lang(node_id) == Some(true) {
                    NodeId::BOT
                } else {
                    let mut children: Vec<NodeId> = Vec::new();
                    node_id.iter_inter(self, &mut |_, child| children.push(child));
                    let mut others: BTreeSet<NodeId> = children.iter().copied().collect();
                    let mut cleaned = NodeId::TS;
                    for &child in &children {
                        others.remove(&child);
                        let rest = self.mk_inters(others.iter().copied());
                        if self.subsumes(child, rest) == Some(true) {
                            continue;
                        }
                        let c = self.simplify_rec(child, memo);
                        others.insert(c);
                        cleaned = self.mk_inter(cleaned, c);
                    }
                    cleaned
                }
            }
        };
        memo.insert(node_id, rw);
        rw
    }
}
