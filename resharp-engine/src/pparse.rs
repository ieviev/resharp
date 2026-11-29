use resharp_algebra::{NodeId, RegexBuilder};
use resharp_parser::Skeleton;

use crate::tagder::TagDer;
use crate::Error;

pub(crate) const UNSET: usize = usize::MAX;

pub(crate) struct CaptureParser {
    max_cap: usize,
    setup: Option<(usize, u32)>,
    input_scope: Option<(usize, usize)>,
    tder: Option<TagDer>,
}

impl CaptureParser {
    pub(crate) fn new(max_cap: usize) -> Self {
        CaptureParser {
            max_cap,
            setup: None,
            input_scope: None,
            tder: None,
        }
    }

    pub(crate) fn begin_input(&mut self, input: &[u8]) {
        if let Some(t) = self.tder.as_mut() {
            t.begin_input();
        }
        self.input_scope = Some((input.as_ptr() as usize, input.len()));
    }

    fn ensure_setup(&mut self, b: &mut RegexBuilder, root: NodeId) -> Result<(usize, u32), Error> {
        if let Some(s) = self.setup {
            return Ok(s);
        }
        let max_real_tag = crate::captures::max_capture_tag(b, root)?;
        let num_groups = (max_real_tag / 2) as usize;
        let num_tags = if max_real_tag == 0 {
            2
        } else {
            max_real_tag + 1
        };
        let s = (num_groups, num_tags);
        self.setup = Some(s);
        Ok(s)
    }
}

fn group_spans(
    v: &[usize],
    num_groups: usize,
) -> impl Iterator<Item = Option<(usize, usize)>> + '_ {
    v[2..2 * num_groups + 2]
        .chunks_exact(2)
        .map(|p| pair_span(p[0], p[1]))
}

fn pair_span(open: usize, close: usize) -> Option<(usize, usize)> {
    if open != UNSET && close != UNSET {
        Some((open, close))
    } else {
        None
    }
}

pub(crate) fn run_captures(
    b: &mut RegexBuilder,
    pp: &mut CaptureParser,
    root: NodeId,
    sk: Option<&Skeleton>,
    input: &[u8],
    begin: usize,
    end: usize,
    out: &mut Vec<Option<(usize, usize)>>,
) -> Result<bool, Error> {
    let (num_groups, _) = pp.ensure_setup(b, root)?;
    let Some(sk) = sk else {
        return Err(Error::InternalError("missing capture skeleton"));
    };
    if pp.input_scope != Some((input.as_ptr() as usize, input.len())) {
        return Err(Error::InternalError(
            "capture extraction outside a declared input scope",
        ));
    }
    if pp.tder.is_none() {
        pp.tder = Some(TagDer::compile(b, sk, num_groups, pp.max_cap)?);
    }
    let Some(t) = pp.tder.as_mut() else {
        return Err(Error::InternalError("tagder: missing"));
    };
    if !t.run(b, input, begin, end)? {
        return Ok(false);
    }
    out.extend(group_spans(&t.out, num_groups));
    Ok(true)
}

pub(crate) fn extract_captures(
    b: &mut RegexBuilder,
    pp: &mut CaptureParser,
    root: NodeId,
    sk: Option<&Skeleton>,
    input: &[u8],
    begin: usize,
    end: usize,
    out: &mut Vec<Option<(usize, usize)>>,
) -> Result<(), Error> {
    let (num_groups, _) = pp.ensure_setup(b, root)?;
    if num_groups == 0 {
        return Ok(());
    }
    if run_captures(b, pp, root, sk, input, begin, end, out)? {
        return Ok(());
    }
    Err(Error::InternalError("tagder: run failed"))
}
