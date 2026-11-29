//! binary dump/load for fully precompiled regex.
//! assumes same architecture
//! builder is not needed at all so it may save some memory for large regexes

use std::collections::HashSet;
use std::sync::Mutex;

use resharp_algebra::NodeId;
use resharp_algebra::RegexBuilder;
use serde::{Deserialize, Serialize};

use crate::bdfa::BDFA;
use crate::captures::CaptureDispatch;
use crate::ismatch::IsMatchDfa;
use crate::ldfa::{Sid, DFA_DEAD, DFA_INITIAL, LDFA};
use crate::prefix::PrefixKind;
#[cfg(feature = "stream")]
use crate::stream::{StreamCache, StreamInit};
use crate::{Error, FindAll, Match, Regex, RegexInner, StartPositions};

pub(crate) mod array256 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(a: &[u8; 256], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(a)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 256], D::Error> {
        let v = <Vec<u8>>::deserialize(d)?;
        if v.len() != 256 {
            return Err(serde::de::Error::custom("array256: wrong length"));
        }
        let mut out = [0u8; 256];
        out.copy_from_slice(&v);
        Ok(out)
    }
}

#[derive(Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct RegexDump {
    pub fixed_length: Option<u32>,
    pub min_length: u32,
    pub empty_nullable: bool,
    pub always_nullable: bool,
    pub star_loop: bool,
    pub is_empty_lang: bool,
    pub initial_nullability: resharp_algebra::nulls::Nullability,
    pub fwd_end_nullable: bool,
    pub rev_end_nullable: bool,
    pub fwd_begin_anchored: bool,
    pub fwd_lb_stripped: bool,
    pub full_anchored: bool,
    pub rev_end_anchored: bool,
    pub has_bounded: bool,
    pub fwd_lb_body_nullable: bool,
    pub is_match_prefix: Option<crate::accel::FwdPrefixSearch>,
    pub is_match_extra: Vec<crate::accel::FwdPrefixSearch>,
    pub is_match_fwd: Option<crate::accel::FwdPrefixSearch>,
    pub has_lb: bool,
    pub has_la: bool,
    pub neg_lb: Option<crate::prefix::NegLb>,
    pub find_all: FindAll,
    pub class_plus: Option<[u64; 4]>,
    pub lb_check_bytes: u8,
    pub fwd_lb_begin_nullable: bool,
    pub fwd_lb_begin_len: u8,
    pub fwd_lb_begin_classes: Vec<crate::accel::TSet>,
    pub has_anchors: bool,
    pub prefix: Option<PrefixKind>,
    pub fwd: Option<LDFA>,
    pub lb_verify: Option<LDFA>,
    pub rev_ts: Option<LDFA>,
    pub bounded: Option<BDFA>,
    pub rev_anchored: Option<LDFA>,
    pub is_match_dfa: Option<LDFA>,
    pub is_match_begin_dfa: Option<LDFA>,
    #[cfg(feature = "convergence_prefix")]
    pub conv_prefix: bool,
    #[cfg(feature = "convergence_prefix")]
    pub conv_b: Option<LDFA>,
    pub group_names: Vec<Option<String>>,
    pub captures_dispatch: CaptureDispatch,
}

fn precompile_ldfa(ldfa: &mut LDFA, b: &mut RegexBuilder) -> Result<(), Error> {
    let mut visited: HashSet<Sid> = HashSet::new();
    let mut work: Vec<Sid> = vec![DFA_INITIAL];
    if ldfa.pruned > DFA_DEAD {
        work.push(ldfa.pruned);
    }
    for &s in &ldfa.begin_table {
        if s > DFA_DEAD {
            work.push(s);
        }
    }
    while let Some(sid) = work.pop() {
        if !visited.insert(sid) {
            continue;
        }
        ldfa.ensure_capacity(sid);
        ldfa.create_state(b, sid)?;
        let stride = 1usize << ldfa.mt_log;
        let base = (sid as usize) * stride;
        for mt in 0..ldfa.minterms.len() {
            let n = ldfa.center_table[base + mt];
            if n > DFA_DEAD && !visited.contains(&n) {
                work.push(n);
            }
        }
    }
    Ok(())
}

fn precompile_bdfa(bdfa: &mut BDFA, b: &mut RegexBuilder) -> Result<(), Error> {
    let n_mt = bdfa.minterms_lookup.iter().copied().max().unwrap_or(0) as usize + 1;
    let mut visited: HashSet<u16> = HashSet::new();
    let mut work: Vec<u16> = vec![bdfa.initial, bdfa.after_prefix];
    while let Some(sid) = work.pop() {
        if !visited.insert(sid) {
            continue;
        }
        if bdfa.match_rel[sid as usize] > 0 {
            continue;
        }
        for mt in 0..n_mt {
            let entry = bdfa.transition(b, sid, mt)?;
            let next = crate::bdfa::entry_state(entry, bdfa.mt_log);
            if next != 0 && !visited.contains(&next) {
                work.push(next);
            }
        }
    }
    Ok(())
}

fn empty_ldfa() -> LDFA {
    LDFA {
        pruned: DFA_DEAD,
        dead_skip: false,
        prune_memo: Default::default(),
        begin_table: Vec::new(),
        center_table: Vec::new(),
        effects_id: Vec::new(),
        effects: Vec::new(),
        center_effect_id: Vec::new(),
        mt_log: 0,
        mt_lookup: [0u8; 256],
        minterms: Vec::new(),
        state_nodes: Vec::new(),
        node_to_state: Default::default(),
        skip_ids: Vec::new(),
        skip_searchers: Vec::new(),
        max_capacity: 0,
        is_forward: true,
        has_anchors: false,
        initial_nullability: resharp_algebra::nulls::Nullability::NEVER,
        ver: Vec::new(),
        node_to_state_ver: Default::default(),
        ver_initial: crate::ldfa::DFA_MISSING,
        ver_begin: Vec::new(),
    }
}

fn bincode_cfg() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_little_endian()
}

impl Regex {
    /// fully precompile and serialize the regex, may fail if the regex has unsupported features.
    /// hardened regexes are unsupported, and `HardeningMode::Auto` can select hardened mode.
    pub fn dump(&self) -> Result<Vec<u8>, Error> {
        use bincode::Options;
        if self.hardened {
            return Err(Error::Serialize("hardened mode not supported".into()));
        }
        if matches!(self.captures_dispatch, CaptureDispatch::Dfa) {
            return Err(Error::Serialize(
                "capture groups requiring the general tag-tracking DFA are not supported".into(),
            ));
        }
        let bounded_only = self.has_bounded && !matches!(self.find_all, FindAll::Dfa);
        let uses_fwd = !bounded_only;
        let uses_lb_verify = matches!(&self.prefix, Some(PrefixKind::AnchoredFwdLb(_)));
        let inner = &mut *self.inner.lock().unwrap();
        self.prepare_is_match_for_dump(inner)?;
        #[cfg(feature = "regex_set")]
        if inner.set.is_some() {
            return Err(Error::Serialize(
                "a RegexSet member's tag state is not supported by dump/load".into(),
            ));
        }
        if uses_fwd {
            precompile_ldfa(&mut inner.fwd, &mut inner.b)?;
        }
        if uses_lb_verify {
            precompile_ldfa(inner.lb_verify.as_mut().unwrap(), &mut inner.b)?;
        }
        if let Some(rev_ts) = inner.rev_ts.as_mut() {
            precompile_ldfa(rev_ts, &mut inner.b)?;
        }
        let uses_rev_anchored = matches!(self.find_all, FindAll::EndAnchored);
        if uses_rev_anchored {
            precompile_ldfa(inner.rev.as_mut().unwrap(), &mut inner.b)?;
        }
        match &mut inner.is_match_dfa {
            IsMatchDfa::Fwd(dfa) | IsMatchDfa::Rev(dfa) => precompile_ldfa(dfa, &mut inner.b)?,
            IsMatchDfa::Split(begin, rest) => {
                precompile_ldfa(begin, &mut inner.b)?;
                precompile_ldfa(rest, &mut inner.b)?;
            }
            _ => {}
        }
        if self.has_bounded {
            precompile_bdfa(inner.bounded.as_mut().unwrap(), &mut inner.b)?;
        }
        #[cfg(feature = "convergence_prefix")]
        if self.conv_prefix {
            if let Some(cb) = inner.conv_b.as_mut() {
                precompile_ldfa(cb, &mut inner.b)?;
            }
        }

        let (is_match_dfa, is_match_begin_dfa, pending) =
            match std::mem::replace(&mut inner.is_match_dfa, IsMatchDfa::Unneeded) {
                IsMatchDfa::Fwd(d) | IsMatchDfa::Rev(d) => (Some(d), None, None),
                IsMatchDfa::Split(begin, rest) => (Some(rest), Some(begin), None),
                IsMatchDfa::Unneeded => (None, None, None),
                IsMatchDfa::Pending(n) => (None, None, Some(n)),
            };
        let dump = RegexDump {
            fixed_length: self.fixed_length,
            min_length: self.min_length,
            empty_nullable: self.empty_nullable,
            always_nullable: self.always_nullable,
            star_loop: self.star_loop,
            is_empty_lang: self.is_empty_lang,
            initial_nullability: self.initial_nullability,
            fwd_end_nullable: self.fwd_end_nullable,
            rev_end_nullable: self.rev_end_nullable,
            rev_end_anchored: self.rev_end_anchored,
            has_bounded: self.has_bounded,
            fwd_lb_body_nullable: self.fwd_lb_body_nullable,
            is_match_prefix: self.is_match_prefix.clone(),
            is_match_extra: self.is_match_extra.clone(),
            is_match_fwd: self.is_match_fwd.clone(),
            has_lb: self.init_flags.has_lb(),
            has_la: self.init_flags.has_la(),
            neg_lb: self.neg_lb.clone(),
            lb_check_bytes: self.lb_check_bytes,
            fwd_lb_begin_nullable: self.fwd_lb_begin_nullable,
            fwd_lb_begin_len: self.fwd_lb_begin_len,
            fwd_lb_begin_classes: self.fwd_lb_begin_classes.clone(),
            has_anchors: self.init_flags.has_anchors(),
            prefix: self.prefix.clone(),
            fwd_begin_anchored: self.fwd_begin_anchored,
            fwd_lb_stripped: self.fwd_lb_stripped,
            full_anchored: self.full_anchored,
            find_all: self.find_all,
            class_plus: self.class_plus,
            fwd: if uses_fwd {
                Some(std::mem::replace(&mut inner.fwd, empty_ldfa()))
            } else {
                None
            },
            lb_verify: if uses_lb_verify {
                inner.lb_verify.take()
            } else {
                None
            },
            rev_ts: inner.rev_ts.take(),
            bounded: if self.has_bounded {
                inner.bounded.take()
            } else {
                None
            },
            rev_anchored: if uses_rev_anchored {
                inner.rev.take()
            } else {
                None
            },
            is_match_dfa,
            is_match_begin_dfa,
            #[cfg(feature = "convergence_prefix")]
            conv_prefix: self.conv_prefix,
            #[cfg(feature = "convergence_prefix")]
            conv_b: if self.conv_prefix {
                inner.conv_b.take()
            } else {
                None
            },
            group_names: self.group_names.clone(),
            captures_dispatch: self.captures_dispatch.clone(),
        };

        let out = bincode_cfg()
            .serialize(&dump)
            .map_err(|e| Error::Serialize(format!("bincode: {e}")))?;

        // restore moved-out fields so the source regex stays usable
        if let Some(fwd) = dump.fwd {
            inner.fwd = fwd;
        }
        if let Some(lb_verify) = dump.lb_verify {
            inner.lb_verify = Some(lb_verify);
        }
        if let Some(rev_ts) = dump.rev_ts {
            inner.rev_ts = Some(rev_ts);
        }
        if let Some(rev) = dump.rev_anchored {
            inner.rev = Some(rev);
        }
        inner.is_match_dfa = match pending {
            Some(n) => IsMatchDfa::Pending(n),
            None => IsMatchDfa::from_dump(dump.is_match_dfa, dump.is_match_begin_dfa),
        };
        if let Some(b) = dump.bounded {
            inner.bounded = Some(b);
        }
        #[cfg(feature = "convergence_prefix")]
        if let Some(cb) = dump.conv_b {
            inner.conv_b = Some(cb);
        }
        Ok(out)
    }

    /// reconstruct a regex from bytes produced by [`Regex::dump`].
    pub fn load(bytes: &[u8]) -> Result<Regex, Error> {
        use bincode::Options;
        let dump: RegexDump = bincode_cfg()
            .deserialize(bytes)
            .map_err(|e| Error::Serialize(format!("bincode: {e}")))?;

        let fwd = dump.fwd.unwrap_or_else(empty_ldfa);
        let lin =
            (dump.always_nullable && !dump.star_loop).then(|| crate::linear::Linear::new(&fwd));
        Ok(Regex {
            inner: Mutex::new(RegexInner {
                b: RegexBuilder::new(),
                fwd,
                #[cfg(feature = "stream")]
                fwd_ts: empty_ldfa(),
                rev: dump.rev_anchored,
                rev_ts: dump.rev_ts,
                is_match_dfa: IsMatchDfa::from_dump(dump.is_match_dfa, dump.is_match_begin_dfa),
                ism_elim: None,
                ism_elim_fwd: None,
                max_cap: 0,
                #[cfg(feature = "convergence_prefix")]
                conv_b: dump.conv_b,
                #[cfg(feature = "stream")]
                stream: StreamInit {
                    start_node: NodeId::MISSING,
                    seek_fwd: 0,
                    seek_rev: 0,
                },
                nulls: StartPositions::new(),
                matches: Vec::<Match>::new(),
                bounded: dump.bounded,
                lin,
                lb_verify: dump.lb_verify,
                #[cfg(feature = "regex_set")]
                set: None,
                capture_root: NodeId::MISSING,
                skeleton: None,
                capture_dfa: crate::pparse::CaptureParser::new(0),
            }),
            prefix: dump.prefix,
            fixed_length: dump.fixed_length,
            min_length: dump.min_length,
            empty_nullable: dump.empty_nullable,
            always_nullable: dump.always_nullable,
            star_loop: dump.star_loop,
            is_empty_lang: dump.is_empty_lang,
            fwd_begin_anchored: dump.fwd_begin_anchored,
            fwd_lb_stripped: dump.fwd_lb_stripped,
            full_anchored: dump.full_anchored,
            find_all: dump.find_all,
            class_plus: dump.class_plus,
            initial_nullability: dump.initial_nullability,
            fwd_end_nullable: dump.fwd_end_nullable,
            rev_end_nullable: dump.rev_end_nullable,
            hardened: false,
            rev_end_anchored: dump.rev_end_anchored,
            has_bounded: dump.has_bounded,
            fwd_lb_body_nullable: dump.fwd_lb_body_nullable,
            fwd_lb_begin_len: dump.fwd_lb_begin_len,
            is_match_prefix: dump.is_match_prefix,
            is_match_extra: dump.is_match_extra,
            is_match_fwd: dump.is_match_fwd,
            fwd_lb_begin_classes: dump.fwd_lb_begin_classes,
            init_flags: crate::InitialNodeFlags::new(dump.has_anchors, dump.has_lb, dump.has_la),
            #[cfg(feature = "convergence_prefix")]
            conv_prefix: dump.conv_prefix,
            neg_lb: dump.neg_lb,
            lb_check_bytes: dump.lb_check_bytes,
            fwd_lb_begin_nullable: dump.fwd_lb_begin_nullable,
            group_names: dump.group_names,
            captures_dispatch: dump.captures_dispatch,
            #[cfg(feature = "stream")]
            stream_cache: StreamCache::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Regex;

    #[test]
    fn load_preserves_full_anchored() {
        for (pattern, expected) in [
            (r"\Aabc\z", true),
            (r"\A[a-c]+\z", true),
            (r"\Aabc", false),
            (r"abc\z", false),
            (r"\Aabc(?!x)\z", false),
        ] {
            let re = Regex::new(pattern).unwrap();
            assert_eq!(re.full_anchored, expected, "{pattern}");
            let loaded = Regex::load(&re.dump().unwrap()).unwrap();
            assert_eq!(loaded.full_anchored, re.full_anchored, "{pattern}");
        }
    }
}
