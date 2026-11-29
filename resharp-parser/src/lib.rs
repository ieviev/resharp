//! Parser for resharp regex patterns.
//!
//! Converts regex pattern strings into the node representation used by resharp-algebra.

#![warn(dead_code)]
pub mod ast;
pub mod translate;
mod unicode_tables;
use std::cell::{Cell, RefCell};

use ast::{Ast, Concat, ErrorKind, GroupKind, LookaroundKind, RepetitionKind};
use regex_syntax::{
    ast::{
        ClassAscii, ClassBracketed, ClassPerl, ClassSet, ClassSetBinaryOpKind, ClassSetItem,
        ClassSetRange, ClassSetUnion, ClassUnicode, ClassUnicodeKind, ClassUnicodeOpKind,
        HexLiteralKind, Literal, LiteralKind, Position, Span, SpecialLiteralKind,
    },
    hir,
    utf8::Utf8Sequences,
};
use resharp_algebra::{Kind, NodeId};
use translate::{TranslateError, Translator, TranslatorBuilder};

type TB<'s> = resharp_algebra::RegexBuilder;
type WbBranches = Vec<(NodeId, Option<NodeId>)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Uni {
    Ascii = 0,
    Default = 1,
    Full = 2,
    Javascript = 3,
}

/// global pattern-level flags, set from `RegexOptions`.
pub struct PatternFlags {
    /// `\w`/`\d`/`\s` match full Unicode (true) or ASCII only (false).
    pub unicode: bool,
    /// `\w` covers all Unicode word chars including 3- and 4-byte sequences.
    pub full_unicode: bool,
    /// global case-insensitive matching.
    pub case_insensitive: bool,
    /// `.` matches `\n` (behaves like `_`).
    pub dot_matches_new_line: bool,
    /// `^` and `$` match at line boundaries (`\n`) in addition to text boundaries.
    pub multiline: bool,
    /// allow whitespace and `#` comments in the pattern.
    pub ignore_whitespace: bool,
    /// ASCII `\w`/`\d`/`\s` tables, but
    /// negated perl classes (`\W`/`\D`/`\S`) and `.` match a full codepoint
    pub ascii_perl_classes: bool,
    /// max upper bound on `expanded_ast_size` before parser rejects the
    /// pattern as too complex. default 50_000.
    pub expanded_ast_limit: u64,
    /// max children allowed in any single `Concat`/`Union`/
    /// `Intersection` node. default 4_000.
    pub max_list_len: usize,
    /// max upper bound on bounded repetition `{n,m}`. default 500.
    pub max_repeat: u32,
    pub max_depth: usize,
    /// bare `(...)` groups capture, unnamed and auto-indexed, as if written
    /// `(??...)`. default false.
    pub implicit_captures: bool,
}

// arbitrary safeguards, these will not prevent intentional DoS patterns
// more to protect you from shooting yourself in the foot
pub const DEFAULT_MAX_REPEAT: u32 = 500;
pub const DEFAULT_EXPANDED_AST_LIMIT: u64 = 50_000;
pub const DEFAULT_MAX_LIST_LEN: usize = 4_000;
pub const DEFAULT_MAX_DEPTH: usize = 1_000;

impl Default for PatternFlags {
    fn default() -> Self {
        Self {
            unicode: true,
            full_unicode: false,
            case_insensitive: false,
            dot_matches_new_line: false,
            multiline: true,
            ignore_whitespace: false,
            ascii_perl_classes: false,
            expanded_ast_limit: DEFAULT_EXPANDED_AST_LIMIT,
            max_list_len: DEFAULT_MAX_LIST_LEN,
            max_repeat: DEFAULT_MAX_REPEAT,
            max_depth: DEFAULT_MAX_DEPTH,
            implicit_captures: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum WordCharKind {
    Word,
    NonWord,
    MaybeWord,
    MaybeNonWord,
    Unknown,
    Edge,
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn literal_word_kind(c: char) -> WordCharKind {
    if !c.is_ascii() {
        WordCharKind::Unknown
    } else if is_word_byte(c as u8) {
        WordCharKind::Word
    } else {
        WordCharKind::NonWord
    }
}

fn class_set_item_word_kind(item: &regex_syntax::ast::ClassSetItem) -> WordCharKind {
    use regex_syntax::ast::{ClassPerlKind, ClassSetItem};
    use WordCharKind::*;
    match item {
        ClassSetItem::Empty(_) => Unknown,
        ClassSetItem::Literal(l) => literal_word_kind(l.c),
        ClassSetItem::Range(r) => {
            if !r.start.c.is_ascii() || !r.end.c.is_ascii() {
                return Unknown;
            }
            let all_word = (r.start.c as u8..=r.end.c as u8).all(is_word_byte);
            let all_non = (r.start.c as u8..=r.end.c as u8).all(|b| !is_word_byte(b));
            if all_word {
                Word
            } else if all_non {
                NonWord
            } else {
                Unknown
            }
        }
        ClassSetItem::Perl(p) => match (&p.kind, p.negated) {
            (ClassPerlKind::Word, false) => Word,
            (ClassPerlKind::Word, true) => NonWord,
            (ClassPerlKind::Space, false) => NonWord,
            (ClassPerlKind::Digit, false) => Word,
            _ => Unknown,
        },
        ClassSetItem::Bracketed(b) => class_bracketed_word_kind(b),
        ClassSetItem::Union(u) => {
            let mut kind = Unknown;
            for item in &u.items {
                let k = class_set_item_word_kind(item);
                kind = match (kind, k) {
                    (_, Unknown) => return Unknown,
                    (Unknown, _) => k,
                    (Word, Word) => Word,
                    (NonWord, NonWord) => NonWord,
                    _ => return Unknown,
                };
            }
            kind
        }
        _ => Unknown,
    }
}

fn utf8_codepoint_node(tb: &mut TB<'_>) -> NodeId {
    let ascii = tb.mk_range_u8(0, 127);
    let beta = tb.mk_range_u8(0x80, 0xBF);
    let c0 = tb.mk_range_u8(0xC0, 0xDF);
    let c0s = tb.mk_concats([c0, beta].into_iter());
    let e0 = tb.mk_range_u8(0xE0, 0xEF);
    let e0s = tb.mk_concats([e0, beta, beta].into_iter());
    let f0 = tb.mk_range_u8(0xF0, 0xF7);
    let f0s = tb.mk_concats([f0, beta, beta, beta].into_iter());
    tb.mk_unions([ascii, c0s, e0s, f0s].into_iter())
}

fn unicode_ranges_to_node(ranges: &[hir::ClassUnicodeRange], tb: &mut TB<'_>) -> NodeId {
    let mut chains: Vec<Vec<(u8, u8)>> = Vec::new();
    for range in ranges {
        for seq in Utf8Sequences::new(range.start(), range.end()) {
            let sl = seq.as_slice();
            chains.push(sl.iter().map(|s| (s.start, s.end)).collect());
        }
    }
    build_utf8_chain_trie(&chains, tb)
}

fn build_utf8_chain_trie(chains: &[Vec<(u8, u8)>], tb: &mut TB<'_>) -> NodeId {
    if chains.is_empty() {
        return NodeId::BOT;
    }
    let mut leaf_set_id: Option<resharp_algebra::solver::TSetId> = None;
    let mut rest: Vec<&Vec<(u8, u8)>> = Vec::new();
    for c in chains {
        if c.len() == 1 {
            let rid = tb.solver().range_to_set_id(c[0].0, c[0].1);
            leaf_set_id = Some(match leaf_set_id {
                None => rid,
                Some(acc) => tb.solver().or_id(acc, rid),
            });
        } else {
            rest.push(c);
        }
    }
    let mut groups: Vec<((u8, u8), Vec<Vec<(u8, u8)>>)> = Vec::new();
    for c in &rest {
        match groups.last_mut() {
            Some((head, tails)) if *head == c[0] => tails.push(c[1..].to_vec()),
            _ => groups.push((c[0], vec![c[1..].to_vec()])),
        }
    }
    let mut nodes = Vec::with_capacity(groups.len() + 1);
    if let Some(set_id) = leaf_set_id {
        nodes.push(tb.mk_pred_from_set(set_id));
    }
    for (head, tails) in &groups {
        let tail_node = build_utf8_chain_trie(tails, tb);
        let head_node = tb.mk_range_u8(head.0, head.1);
        nodes.push(tb.mk_concat(head_node, tail_node));
    }
    tb.mk_unions(nodes.into_iter())
}

fn class_bracketed_word_kind(c: &regex_syntax::ast::ClassBracketed) -> WordCharKind {
    use regex_syntax::ast::{ClassPerlKind, ClassSet, ClassSetItem};
    use WordCharKind::*;
    if c.negated {
        return match &c.kind {
            ClassSet::Item(ClassSetItem::Perl(p)) if p.kind == ClassPerlKind::Word => {
                if p.negated {
                    Word
                } else {
                    NonWord
                }
            }
            _ => Unknown,
        };
    }
    match &c.kind {
        ClassSet::Item(item) => class_set_item_word_kind(item),
        ClassSet::BinaryOp(_) => Unknown,
    }
}

fn ascii_class_lit(span: Span, c: char) -> regex_syntax::ast::Literal {
    regex_syntax::ast::Literal {
        span,
        kind: regex_syntax::ast::LiteralKind::Verbatim,
        c,
    }
}

fn ascii_class_range(span: Span, a: char, b: char) -> regex_syntax::ast::ClassSetItem {
    regex_syntax::ast::ClassSetItem::Range(regex_syntax::ast::ClassSetRange {
        span,
        start: ascii_class_lit(span, a),
        end: ascii_class_lit(span, b),
    })
}

fn ascii_perl_positive(
    span: Span,
    kind: &regex_syntax::ast::ClassPerlKind,
) -> regex_syntax::ast::ClassSetItem {
    use regex_syntax::ast::{ClassPerlKind, ClassSetItem, ClassSetUnion};
    match kind {
        ClassPerlKind::Digit => ascii_class_range(span, '0', '9'),
        ClassPerlKind::Word => ClassSetItem::Union(ClassSetUnion {
            span,
            items: vec![
                ascii_class_range(span, 'a', 'z'),
                ascii_class_range(span, 'A', 'Z'),
                ascii_class_range(span, '0', '9'),
                ClassSetItem::Literal(ascii_class_lit(span, '_')),
            ],
        }),
        ClassPerlKind::Space => ClassSetItem::Union(ClassSetUnion {
            span,
            items: ['\t', '\n', '\x0B', '\x0C', '\r', ' ']
                .into_iter()
                .map(|c| ClassSetItem::Literal(ascii_class_lit(span, c)))
                .collect(),
        }),
    }
}

fn ascii_perl_set_item(
    span: Span,
    kind: &regex_syntax::ast::ClassPerlKind,
    negated: bool,
) -> regex_syntax::ast::ClassSetItem {
    use regex_syntax::ast::{ClassBracketed, ClassSet, ClassSetItem};
    let positive = ascii_perl_positive(span, kind);
    if negated {
        ClassSetItem::Bracketed(Box::new(ClassBracketed {
            span,
            negated: true,
            kind: ClassSet::Item(positive),
        }))
    } else {
        positive
    }
}

fn rewrite_ascii_perl_set(set: &regex_syntax::ast::ClassSet) -> regex_syntax::ast::ClassSet {
    use regex_syntax::ast::{ClassSet, ClassSetBinaryOp};
    match set {
        ClassSet::Item(item) => ClassSet::Item(rewrite_ascii_perl_item(item)),
        ClassSet::BinaryOp(op) => ClassSet::BinaryOp(ClassSetBinaryOp {
            span: op.span,
            kind: op.kind,
            lhs: Box::new(rewrite_ascii_perl_set(&op.lhs)),
            rhs: Box::new(rewrite_ascii_perl_set(&op.rhs)),
        }),
    }
}

fn rewrite_ascii_perl_item(
    item: &regex_syntax::ast::ClassSetItem,
) -> regex_syntax::ast::ClassSetItem {
    use regex_syntax::ast::{ClassBracketed, ClassSetItem, ClassSetUnion};
    match item {
        ClassSetItem::Perl(p) => ascii_perl_set_item(p.span, &p.kind, p.negated),
        ClassSetItem::Union(u) => ClassSetItem::Union(ClassSetUnion {
            span: u.span,
            items: u.items.iter().map(rewrite_ascii_perl_item).collect(),
        }),
        ClassSetItem::Bracketed(b) => ClassSetItem::Bracketed(Box::new(ClassBracketed {
            span: b.span,
            negated: b.negated,
            kind: rewrite_ascii_perl_set(&b.kind),
        })),
        other => other.clone(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Primitive {
    Literal(Literal),
    Assertion(ast::Assertion),
    Dot(Span),
    Top(Span),
    Perl(ClassPerl),
    Unicode(ClassUnicode),
}

impl Primitive {
    fn span(&self) -> &Span {
        match *self {
            Primitive::Literal(ref x) => &x.span,
            Primitive::Assertion(ref x) => &x.span,
            Primitive::Dot(ref span) => span,
            Primitive::Top(ref span) => span,
            Primitive::Perl(ref x) => &x.span,
            Primitive::Unicode(ref x) => &x.span,
        }
    }

    fn into_ast(self) -> Ast {
        match self {
            Primitive::Literal(lit) => Ast::literal(lit),
            Primitive::Assertion(assert) => Ast::assertion(assert),
            Primitive::Dot(span) => Ast::dot(span),
            Primitive::Top(span) => Ast::top(span),
            Primitive::Perl(cls) => Ast::class_perl(cls),
            Primitive::Unicode(cls) => Ast::class_unicode(cls),
        }
    }

    fn into_class_set_item(self, p: &ResharpParser) -> Result<regex_syntax::ast::ClassSetItem> {
        use self::Primitive::*;
        use regex_syntax::ast::ClassSetItem;

        match self {
            Literal(lit) => Ok(ClassSetItem::Literal(lit)),
            Perl(cls) => Ok(ClassSetItem::Perl(cls)),
            Unicode(cls) => Ok(ClassSetItem::Unicode(cls)),
            x => Err(p.error(*x.span(), ast::ErrorKind::ClassEscapeInvalid)),
        }
    }

    fn into_class_literal(self, p: &ResharpParser) -> Result<Literal> {
        use self::Primitive::*;

        match self {
            Literal(lit) => Ok(lit),
            x => Err(p.error(*x.span(), ast::ErrorKind::ClassRangeLiteral)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Either<Left, Right> {
    Left(Left),
    Right(Right),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseError {
    /// The kind of error.
    pub kind: ErrorKind,
    /// The original pattern that the parser generated the error from. Every
    /// span in an error is a valid range into this string.
    pattern: String,
    /// The span of this error.
    pub span: Span,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (start, end) = (self.span.start.offset, self.span.end.offset);
        match self.pattern.get(start..end).filter(|s| !s.is_empty()) {
            Some(text) => {
                let shown: String = text.chars().take(40).collect();
                let dots = if shown.len() < text.len() { "..." } else { "" };
                write!(f, "{} (at offset {start}: `{shown}{dots}`)", self.kind)
            }
            None => write!(f, "{} (at offset {start})", self.kind),
        }
    }
}
impl std::error::Error for ParseError {}

type Result<T> = core::result::Result<T, ParseError>;

#[derive(Clone, Debug)]
enum GroupState {
    /// This state is pushed whenever an opening group is found.
    Group {
        /// The concatenation immediately preceding the opening group.
        concat: Concat,
        /// The group that has been opened. Its sub-AST is always empty.
        group: ast::Group,
        /// Whether this group has the `x` flag enabled or not.
        ignore_whitespace: bool,
    },
    Union(ast::Union),
    Intersection(ast::Intersection),
}

#[derive(Clone, Debug)]
enum ClassState {
    /// This state is pushed whenever an opening bracket is found.
    Open {
        /// The union of class items immediately preceding this class.
        union: regex_syntax::ast::ClassSetUnion,
        set: regex_syntax::ast::ClassBracketed,
    },
    /// This state is pushed when a operator is seen. When popped, the stored
    /// set becomes the left hand side of the operator.
    Op {
        /// The type of the operation, i.e., &&, -- or ~~.
        kind: regex_syntax::ast::ClassSetBinaryOpKind,
        /// The left-hand side of the operator.
        lhs: regex_syntax::ast::ClassSet,
    },
}

/// RE# syntax parser based on the regex-syntax crate.
pub struct ResharpParser<'s> {
    perl_classes: Vec<(Uni, bool, regex_syntax::ast::ClassPerlKind, NodeId)>,
    unicode_classes: [resharp_algebra::UnicodeClassCache; 4],
    uni: Cell<Uni>,
    pub translator: Translator,
    pub pattern: &'s str,
    pos: Cell<Position>,
    capture_index: Cell<u32>,
    lookaround_depth: Cell<u32>,
    octal: bool,
    empty_min_range: bool,
    ignore_whitespace: Cell<bool>,
    dot_all: Cell<bool>,
    multiline: Cell<bool>,
    global_unicode: bool,
    global_case_insensitive: bool,
    expanded_ast_limit: u64,
    max_list_len: usize,
    max_repeat: u32,
    max_depth: usize,
    implicit_captures: bool,
    comments: RefCell<Vec<ast::Comment>>,
    stack_group: RefCell<Vec<GroupState>>,
    stack_class: RefCell<Vec<ClassState>>,
    capture_names: RefCell<Vec<ast::CaptureName>>,
    scratch: RefCell<String>,
}

fn specialize_err<T>(result: Result<T>, from: ast::ErrorKind, to: ast::ErrorKind) -> Result<T> {
    result.map_err(|e| {
        if e.kind == from {
            ParseError {
                kind: to,
                pattern: e.pattern,
                span: e.span,
            }
        } else {
            e
        }
    })
}

fn is_capture_char(c: char, first: bool) -> bool {
    if first {
        c == '_' || c.is_alphabetic()
    } else {
        c == '_' || c == '.' || c == '[' || c == ']' || c.is_alphanumeric()
    }
}

pub fn is_meta_character(c: char) -> bool {
    matches!(
        c,
        '\\' | '.'
            | '+'
            | '*'
            | '?'
            | '('
            | ')'
            | '|'
            | '['
            | ']'
            | '{'
            | '}'
            | '^'
            | '$'
            | '#'
            | '&'
            | '-'
            | '~'
            | '_'
    )
}

/// escapes all resharp meta characters in `text`.
pub fn escape(text: &str) -> String {
    let mut buf = String::new();
    escape_into(text, &mut buf);
    buf
}

/// escapes all resharp meta characters in `text` and appends to `buf`.
pub fn escape_into(text: &str, buf: &mut String) {
    buf.reserve(text.len());
    for c in text.chars() {
        if is_meta_character(c) {
            buf.push('\\');
        }
        buf.push(c);
    }
}

pub fn is_escapeable_character(c: char) -> bool {
    if is_meta_character(c) {
        return true;
    }
    if !c.is_ascii() {
        return false;
    }
    !matches!(c, '0'..='9' | 'A'..='Z' | 'a'..='z' | '<' | '>')
}

fn is_hex(c: char) -> bool {
    c.is_ascii_digit() || ('a'..='f').contains(&c) || ('A'..='F').contains(&c)
}

fn ensure_lookbehind_at_start(ast: &Ast, at_start: bool) -> core::result::Result<(), Span> {
    match ast {
        Ast::Concat(c) => {
            let mut child_at_start = at_start;
            for child in &c.asts {
                ensure_lookbehind_at_start(child, child_at_start)?;
                if ast_may_consume(child) {
                    child_at_start = false;
                }
            }
            Ok(())
        }
        Ast::Union(a) => {
            for child in &a.asts {
                ensure_lookbehind_at_start(child, at_start)?;
            }
            Ok(())
        }
        Ast::Intersection(i) => {
            for child in &i.asts {
                ensure_lookbehind_at_start(child, at_start)?;
            }
            Ok(())
        }
        Ast::Complement(c) => ensure_lookbehind_at_start(&c.ast, at_start),
        Ast::Group(g) => ensure_lookbehind_at_start(&g.ast, at_start),
        Ast::Repetition(r) => {
            let repeats = match &r.op.kind {
                RepetitionKind::ZeroOrOne => false,
                RepetitionKind::ZeroOrMore | RepetitionKind::OneOrMore => true,
                RepetitionKind::Range(ast::RepetitionRange::Exactly(n)) => *n >= 2,
                RepetitionKind::Range(ast::RepetitionRange::AtLeast(_)) => true,
                RepetitionKind::Range(ast::RepetitionRange::Bounded(_, m)) => *m >= 2,
            };
            let body_at_start = at_start && !(repeats && ast_may_consume(&r.ast));
            ensure_lookbehind_at_start(&r.ast, body_at_start)
        }
        Ast::Lookaround(g) => {
            match g.kind {
                LookaroundKind::PositiveLookbehind | LookaroundKind::NegativeLookbehind => {
                    if !at_start {
                        return Err(g.span);
                    }
                }
                LookaroundKind::PositiveLookahead | LookaroundKind::NegativeLookahead => {}
            }
            ensure_lookbehind_at_start(&g.ast, true)
        }
        Ast::Empty(_)
        | Ast::Flags(_)
        | Ast::Literal(_)
        | Ast::Dot(_)
        | Ast::Top(_)
        | Ast::Assertion(_)
        | Ast::ClassUnicode(_)
        | Ast::ClassPerl(_)
        | Ast::ClassBracketed(_) => Ok(()),
    }
}

fn opt_wrapper_loses_tag_conditionality(tb: &mut TB<'_>, body: NodeId) -> bool {
    if !body.contains_tags(tb) {
        return false;
    }
    tb.mk_opt(body) == body
}

fn ast_may_consume(ast: &Ast) -> bool {
    match ast {
        Ast::Empty(_) | Ast::Flags(_) | Ast::Assertion(_) | Ast::Lookaround(_) => false,
        Ast::Literal(_)
        | Ast::Dot(_)
        | Ast::Top(_)
        | Ast::ClassUnicode(_)
        | Ast::ClassPerl(_)
        | Ast::ClassBracketed(_) => true,
        Ast::Group(g) => ast_may_consume(&g.ast),
        Ast::Repetition(r) => {
            if !ast_may_consume(&r.ast) {
                return false;
            }
            match r.op.kind {
                RepetitionKind::ZeroOrOne
                | RepetitionKind::ZeroOrMore
                | RepetitionKind::OneOrMore => true,
                RepetitionKind::Range(ast::RepetitionRange::Exactly(0)) => false,
                RepetitionKind::Range(ast::RepetitionRange::Bounded(_, 0)) => false,
                RepetitionKind::Range(_) => true,
            }
        }
        Ast::Union(a) => a.asts.iter().any(ast_may_consume),
        Ast::Intersection(i) => i.asts.iter().any(ast_may_consume),
        Ast::Complement(_) => true,
        Ast::Concat(c) => c.asts.iter().any(ast_may_consume),
    }
}

impl<'s> ResharpParser<'s> {
    fn default_translator_builder(&self) -> TranslatorBuilder {
        let mut trb = TranslatorBuilder::new();
        trb.unicode(self.global_unicode);
        trb.case_insensitive(self.global_case_insensitive);
        trb
    }

    pub fn new(pattern: &'s str) -> Self {
        Self::with_flags(pattern, &PatternFlags::default())
    }

    pub fn with_flags(pattern: &'s str, flags: &PatternFlags) -> Self {
        let mut trb = TranslatorBuilder::new();
        trb.unicode(flags.unicode);
        trb.case_insensitive(flags.case_insensitive);
        Self {
            translator: trb.build(),
            pattern,
            perl_classes: vec![],
            unicode_classes: std::array::from_fn(|_| resharp_algebra::UnicodeClassCache::default()),
            uni: Cell::new(if flags.ascii_perl_classes {
                Uni::Javascript
            } else if flags.full_unicode {
                Uni::Full
            } else if flags.unicode {
                Uni::Default
            } else {
                Uni::Ascii
            }),
            pos: Cell::new(Position::new(0, 0, 0)),
            capture_index: Cell::new(0),
            lookaround_depth: Cell::new(0),
            octal: false,
            empty_min_range: false,
            ignore_whitespace: Cell::new(flags.ignore_whitespace),
            dot_all: Cell::new(flags.dot_matches_new_line),
            multiline: Cell::new(flags.multiline),
            global_unicode: flags.unicode || flags.full_unicode || flags.ascii_perl_classes,
            global_case_insensitive: flags.case_insensitive,
            expanded_ast_limit: flags.expanded_ast_limit,
            max_list_len: flags.max_list_len,
            max_repeat: flags.max_repeat,
            max_depth: flags.max_depth,
            implicit_captures: flags.implicit_captures,
            comments: RefCell::new(vec![]),
            stack_group: RefCell::new(vec![]),
            stack_class: RefCell::new(vec![]),
            capture_names: RefCell::new(vec![]),
            scratch: RefCell::new(String::new()),
        }
    }

    fn uc(&mut self) -> &mut resharp_algebra::UnicodeClassCache {
        &mut self.unicode_classes[self.uni.get() as usize]
    }

    fn ascii_perl(&self) -> bool {
        self.uni.get() == Uni::Javascript
    }

    fn full_unicode(&self) -> bool {
        self.uni.get() == Uni::Full
    }

    fn parser(&'_ self) -> &'_ ResharpParser<'_> {
        self
    }

    fn pattern(&self) -> &str {
        self.pattern
    }

    fn error(&self, span: Span, kind: ast::ErrorKind) -> ParseError {
        ParseError {
            kind,
            pattern: self.pattern().to_string(),
            span,
        }
    }

    fn unsupported_error(&self, e: TranslateError) -> ParseError {
        self.error(self.span(), ast::ErrorKind::Unsupported(e.0))
    }

    fn offset(&self) -> usize {
        self.parser().pos.get().offset
    }

    fn line(&self) -> usize {
        self.parser().pos.get().line
    }

    fn column(&self) -> usize {
        self.parser().pos.get().column
    }

    fn next_capture_index(&self, span: Span) -> Result<u32> {
        let current = self.parser().capture_index.get();
        let i = current
            .checked_add(1)
            .ok_or_else(|| self.error(span, ast::ErrorKind::CaptureLimitExceeded))?;
        self.parser().capture_index.set(i);
        Ok(i)
    }

    fn add_capture_name(&self, cap: &ast::CaptureName) -> Result<()> {
        let mut names = self.parser().capture_names.borrow_mut();
        match names.binary_search_by_key(&cap.name.as_str(), |c| c.name.as_str()) {
            Err(i) => {
                names.insert(i, cap.clone());
                Ok(())
            }
            Ok(i) => Err(self.error(
                cap.span,
                ast::ErrorKind::GroupNameDuplicate {
                    original: names[i].span,
                },
            )),
        }
    }

    fn ignore_whitespace(&self) -> bool {
        self.parser().ignore_whitespace.get()
    }

    fn capture_group_names(&self) -> Vec<Option<String>> {
        let parser = self.parser();
        let count = parser.capture_index.get() as usize;
        let mut out: Vec<Option<String>> = vec![None; count];
        for cap in parser.capture_names.borrow().iter() {
            out[cap.index as usize - 1] = Some(cap.name.clone());
        }
        out
    }

    fn char(&self) -> char {
        self.char_at(self.offset())
    }

    fn char_at(&self, i: usize) -> char {
        self.pattern()[i..]
            .chars()
            .next()
            .unwrap_or_else(|| panic!("expected char at offset {}", i))
    }

    fn bump(&self) -> bool {
        if self.is_eof() {
            return false;
        }
        let Position {
            mut offset,
            mut line,
            mut column,
        } = self.pos();
        if self.char() == '\n' {
            line = line.checked_add(1).unwrap();
            column = 1;
        } else {
            column = column.checked_add(1).unwrap();
        }
        offset += self.char().len_utf8();
        self.parser().pos.set(Position {
            offset,
            line,
            column,
        });
        self.pattern()[self.offset()..].chars().next().is_some()
    }

    fn bump_if(&self, prefix: &str) -> bool {
        if self.pattern()[self.offset()..].starts_with(prefix) {
            for _ in 0..prefix.chars().count() {
                self.bump();
            }
            true
        } else {
            false
        }
    }

    fn is_lookaround_prefix(&self) -> Option<(bool, bool)> {
        if self.bump_if("?=") {
            return Some((true, true));
        }
        if self.bump_if("?!") {
            return Some((true, false));
        }
        if self.bump_if("?<=") {
            return Some((false, true));
        }
        if self.bump_if("?<!") {
            return Some((false, false));
        }
        None
    }

    fn bump_and_bump_space(&self) -> bool {
        if !self.bump() {
            return false;
        }
        self.bump_space();
        !self.is_eof()
    }

    fn bump_space(&self) {
        if !self.ignore_whitespace() {
            return;
        }
        while !self.is_eof() {
            if self.char().is_whitespace() {
                self.bump();
            } else if self.char() == '#' {
                let start = self.pos();
                let mut comment_text = String::new();
                self.bump();
                while !self.is_eof() {
                    let c = self.char();
                    self.bump();
                    if c == '\n' {
                        break;
                    }
                    comment_text.push(c);
                }
                let comment = ast::Comment {
                    span: Span::new(start, self.pos()),
                    comment: comment_text,
                };
                self.parser().comments.borrow_mut().push(comment);
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<char> {
        if self.is_eof() {
            return None;
        }
        self.pattern()[self.offset() + self.char().len_utf8()..]
            .chars()
            .next()
    }

    /// Like peek, but will ignore spaces when the parser is in whitespace
    /// insensitive mode.
    fn peek_space(&self) -> Option<char> {
        if !self.ignore_whitespace() {
            return self.peek();
        }
        if self.is_eof() {
            return None;
        }
        let mut start = self.offset() + self.char().len_utf8();
        let mut in_comment = false;
        for (i, c) in self.pattern()[start..].char_indices() {
            if c.is_whitespace() {
                continue;
            } else if !in_comment && c == '#' {
                in_comment = true;
            } else if in_comment && c == '\n' {
                in_comment = false;
            } else {
                start += i;
                break;
            }
        }
        self.pattern()[start..].chars().next()
    }

    fn is_eof(&self) -> bool {
        self.offset() == self.pattern().len()
    }

    fn pos(&self) -> Position {
        self.parser().pos.get()
    }

    fn span(&self) -> Span {
        Span::splat(self.pos())
    }

    fn span_char(&self) -> Span {
        let mut next = Position {
            offset: self.offset().checked_add(self.char().len_utf8()).unwrap(),
            line: self.line(),
            column: self.column().checked_add(1).unwrap(),
        };
        if self.char() == '\n' {
            next.line += 1;
            next.column = 1;
        }
        Span::new(self.pos(), next)
    }

    #[inline(never)]
    fn push_union(&self, mut concat: ast::Concat) -> Result<ast::Concat> {
        assert_eq!(self.char(), '|');
        concat.span.end = self.pos();
        self.push_or_add_union(concat);
        self.bump();
        Ok(ast::Concat {
            span: self.span(),
            asts: vec![],
        })
    }

    fn close_intersection(&self, concat: Concat) -> (Ast, Position) {
        use self::GroupState::*;

        let start = concat.span.start;
        let mut stack = self.parser().stack_group.borrow_mut();
        if let Some(&Intersection(_)) = stack.last() {
            let Some(Intersection(mut int)) = stack.pop() else {
                unreachable!()
            };
            let start = int.span.start;
            int.span.end = self.pos();
            int.asts.push(concat.into_ast());
            return (Ast::intersection(int), start);
        }
        (concat.into_ast(), start)
    }

    fn push_or_add_union(&self, concat: Concat) {
        use self::GroupState::*;

        let (arm, start) = self.close_intersection(concat);
        let mut stack = self.parser().stack_group.borrow_mut();
        if let Some(&mut Union(ref mut union)) = stack.last_mut() {
            union.asts.push(arm);
            return;
        }
        stack.push(Union(ast::Union {
            span: Span::new(start, self.pos()),
            asts: vec![arm],
        }));
    }

    fn close_ops(&self, concat: Concat) -> Ast {
        use self::GroupState::*;

        let mut ast = concat.into_ast();
        let mut stack = self.parser().stack_group.borrow_mut();
        loop {
            match stack.last() {
                Some(Intersection(_)) => {
                    let Some(Intersection(mut int)) = stack.pop() else {
                        unreachable!()
                    };
                    int.span.end = self.pos();
                    int.asts.push(ast);
                    ast = Ast::intersection(int);
                }
                Some(Union(_)) => {
                    let Some(Union(mut union)) = stack.pop() else {
                        unreachable!()
                    };
                    union.span.end = self.pos();
                    union.asts.push(ast);
                    ast = Ast::union(union);
                }
                _ => break,
            }
        }
        ast
    }

    #[inline(never)]
    fn push_intersect(&self, mut concat: Concat) -> Result<Concat> {
        assert_eq!(self.char(), '&');
        concat.span.end = self.pos();
        self.push_or_add_intersect(concat);
        self.bump();
        Ok(Concat {
            span: self.span(),
            asts: vec![],
        })
    }

    fn push_or_add_intersect(&self, concat: Concat) {
        use self::GroupState::*;

        let mut stack = self.parser().stack_group.borrow_mut();
        if let Some(&mut Intersection(ref mut arms)) = stack.last_mut() {
            arms.asts.push(concat.into_ast());
            return;
        }
        stack.push(Intersection(ast::Intersection {
            span: Span::new(concat.span.start, self.pos()),
            asts: vec![concat.into_ast()],
        }));
    }

    #[inline(never)]
    fn push_group(&self, mut concat: Concat) -> Result<Concat> {
        assert_eq!(self.char(), '(');
        match self.parse_group()? {
            Either::Left(set) => {
                let ignore = set.flags.flag_state(ast::Flag::IgnoreWhitespace);
                if let Some(v) = ignore {
                    self.parser().ignore_whitespace.set(v);
                }

                concat.asts.push(Ast::flags(set));
                Ok(concat)
            }
            Either::Right(group) => {
                let old_ignore_whitespace = self.ignore_whitespace();
                let new_ignore_whitespace = group
                    .flags()
                    .and_then(|f| f.flag_state(ast::Flag::IgnoreWhitespace))
                    .unwrap_or(old_ignore_whitespace);
                self.parser()
                    .stack_group
                    .borrow_mut()
                    .push(GroupState::Group {
                        concat,
                        group,
                        ignore_whitespace: old_ignore_whitespace,
                    });
                self.parser().ignore_whitespace.set(new_ignore_whitespace);
                Ok(Concat {
                    span: self.span(),
                    asts: vec![],
                })
            }
        }
    }

    #[inline(never)]
    fn push_compl_group(&self, concat: Concat) -> Result<Concat> {
        assert_eq!(self.char(), '~');
        self.bump();
        if self.is_eof() || self.char() != '(' {
            return Err(self.error(self.span(), ast::ErrorKind::ComplementGroupExpected));
        }
        let open_span = self.span_char();
        self.bump();
        let group = ast::Group {
            span: open_span,
            kind: ast::GroupKind::Complement,
            ast: Box::new(Ast::empty(self.span())),
        };

        let old_ignore_whitespace = self.ignore_whitespace();
        let new_ignore_whitespace = group
            .flags()
            .and_then(|f| f.flag_state(ast::Flag::IgnoreWhitespace))
            .unwrap_or(old_ignore_whitespace);
        self.parser()
            .stack_group
            .borrow_mut()
            .push(GroupState::Group {
                concat,
                group,
                ignore_whitespace: old_ignore_whitespace,
            });
        self.parser().ignore_whitespace.set(new_ignore_whitespace);
        Ok(Concat {
            span: self.span(),
            asts: vec![],
        })
    }

    #[inline(never)]
    fn pop_group(&self, mut group_concat: Concat) -> Result<Concat> {
        use self::GroupState::*;
        assert_eq!(self.char(), ')');
        group_concat.span.end = self.pos();
        let inner_ast = self.close_ops(group_concat);
        let mut stack = self.parser().stack_group.borrow_mut();
        let (mut prior_concat, mut group, ignore_whitespace) = match stack.pop() {
            Some(Group {
                concat,
                group,
                ignore_whitespace,
            }) => (concat, group, ignore_whitespace),
            None | Some(Union(_)) | Some(Intersection(_)) => {
                return Err(self.error(self.span_char(), ast::ErrorKind::GroupUnopened));
            }
        };
        drop(stack);
        self.parser().ignore_whitespace.set(ignore_whitespace);
        self.bump();
        group.span.end = self.pos();
        group.ast = Box::new(inner_ast);

        if group.kind == GroupKind::Complement {
            let complement = ast::Complement {
                span: self.span(),
                ast: group.ast,
            };
            prior_concat.asts.push(Ast::complement(complement));
        }
        // ignore groups for now
        else {
            prior_concat.asts.push(Ast::group(group));
        }
        Ok(prior_concat)
    }

    #[inline(never)]
    fn pop_group_end(&self, mut concat: ast::Concat) -> Result<Ast> {
        concat.span.end = self.pos();
        let ast = self.close_ops(concat);
        let mut stack = self.parser().stack_group.borrow_mut();
        match stack.pop() {
            None => Ok(ast),
            Some(GroupState::Group { group, .. }) => {
                Err(self.error(group.span, ast::ErrorKind::GroupUnclosed))
            }
            Some(GroupState::Union(_)) | Some(GroupState::Intersection(_)) => {
                unreachable!("close_ops must consume every pending Union/Intersection")
            }
        }
    }

    #[inline(never)]
    fn push_class_open(
        &self,
        parent_union: regex_syntax::ast::ClassSetUnion,
    ) -> Result<regex_syntax::ast::ClassSetUnion> {
        assert_eq!(self.char(), '[');

        let (nested_set, nested_union) = self.parse_set_class_open()?;
        self.parser()
            .stack_class
            .borrow_mut()
            .push(ClassState::Open {
                union: parent_union,
                set: nested_set,
            });
        Ok(nested_union)
    }

    #[inline(never)]
    fn pop_class(
        &self,
        nested_union: regex_syntax::ast::ClassSetUnion,
    ) -> Result<Either<regex_syntax::ast::ClassSetUnion, regex_syntax::ast::ClassBracketed>> {
        assert_eq!(self.char(), ']');

        let item = regex_syntax::ast::ClassSet::Item(nested_union.into_item());
        let prevset = self.pop_class_op(item);
        let mut stack = self.parser().stack_class.borrow_mut();
        match stack.pop() {
            None => panic!("unexpected empty character class stack"),
            Some(ClassState::Op { .. }) => panic!("unexpected ClassState::Op"),
            Some(ClassState::Open { mut union, mut set }) => {
                self.bump();
                set.span.end = self.pos();
                set.kind = prevset;
                if stack.is_empty() {
                    Ok(Either::Right(set))
                } else {
                    union.push(regex_syntax::ast::ClassSetItem::Bracketed(Box::new(set)));
                    Ok(Either::Left(union))
                }
            }
        }
    }

    #[inline(never)]
    fn unclosed_class_error(&self) -> ParseError {
        for state in self.parser().stack_class.borrow().iter().rev() {
            if let ClassState::Open { ref set, .. } = *state {
                return self.error(set.span, ast::ErrorKind::ClassUnclosed);
            }
        }
        panic!("no open character class found")
    }

    #[inline(never)]
    fn push_class_op(
        &self,
        next_kind: regex_syntax::ast::ClassSetBinaryOpKind,
        next_union: regex_syntax::ast::ClassSetUnion,
    ) -> regex_syntax::ast::ClassSetUnion {
        let item = regex_syntax::ast::ClassSet::Item(next_union.into_item());
        let new_lhs = self.pop_class_op(item);
        self.parser().stack_class.borrow_mut().push(ClassState::Op {
            kind: next_kind,
            lhs: new_lhs,
        });
        regex_syntax::ast::ClassSetUnion {
            span: self.span(),
            items: vec![],
        }
    }

    #[inline(never)]
    fn pop_class_op(&self, rhs: regex_syntax::ast::ClassSet) -> regex_syntax::ast::ClassSet {
        let mut stack = self.parser().stack_class.borrow_mut();
        let (kind, lhs) = match stack.pop() {
            Some(ClassState::Op { kind, lhs }) => (kind, lhs),
            Some(state @ ClassState::Open { .. }) => {
                stack.push(state);
                return rhs;
            }
            None => unreachable!(),
        };
        let span = Span::new(lhs.span().start, rhs.span().end);
        regex_syntax::ast::ClassSet::BinaryOp(regex_syntax::ast::ClassSetBinaryOp {
            span,
            kind,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        })
    }

    fn any_codepoint_node(&self, tb: &mut TB<'_>) -> NodeId {
        utf8_codepoint_node(tb)
    }

    fn hir_to_node_id(&self, hir: &hir::Hir, tb: &mut TB<'s>) -> Result<NodeId> {
        match hir.kind() {
            hir::HirKind::Empty => Ok(NodeId::EPS),
            hir::HirKind::Literal(l) => {
                if l.0.len() == 1 {
                    let node = tb.mk_u8(l.0[0]);
                    Ok(node)
                } else {
                    let ws: Vec<_> = l.0.iter().map(|l| tb.mk_u8(*l)).collect();
                    let conc = tb.mk_concats(ws.iter().copied());
                    Ok(conc)
                }
            }
            hir::HirKind::Class(class) => match class {
                hir::Class::Unicode(class_unicode) => {
                    Ok(unicode_ranges_to_node(class_unicode.ranges(), tb))
                }
                hir::Class::Bytes(class_bytes) => {
                    let ranges = class_bytes.ranges();
                    let mut result = NodeId::BOT;
                    for range in ranges {
                        let start = range.start();
                        let end = range.end();
                        let node = tb.mk_range_u8(start, end);
                        result = tb.mk_union(result, node);
                    }
                    Ok(result)
                }
            },
            hir::HirKind::Look(_)
            | hir::HirKind::Repetition(_)
            | hir::HirKind::Capture(_)
            | hir::HirKind::Alternation(_) => {
                unreachable!("translator only produces literals and classes")
            }
            hir::HirKind::Concat(body) => {
                let mut result = NodeId::EPS;
                for child in body {
                    let node = self.hir_to_node_id(child, tb)?;
                    result = tb.mk_concat(result, node);
                }
                Ok(result)
            }
        }
    }

    fn translate_ast_to_hir(
        &mut self,
        orig_ast: &regex_syntax::ast::Ast,
        tb: &mut TB<'s>,
    ) -> Result<NodeId> {
        match self.translator.translate(orig_ast) {
            Err(e) => Err(self.unsupported_error(e)),
            Ok(hir) => self.hir_to_node_id(&hir, tb),
        }
    }

    fn translator_to_node_id(
        &mut self,
        orig_ast: &regex_syntax::ast::Ast,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
    ) -> Result<NodeId> {
        match translator {
            Some(tr) => {
                let hir = tr
                    .translate(orig_ast)
                    .map_err(|e| self.unsupported_error(e))?;
                self.hir_to_node_id(&hir, tb)
            }
            None => self.translate_ast_to_hir(orig_ast, tb),
        }
    }

    fn get_class(
        &mut self,
        negated: bool,
        kind: regex_syntax::ast::ClassPerlKind,
        tb: &mut TB<'s>,
    ) -> Result<NodeId> {
        let w = self.perl_classes.iter().find(|(c_uni, c_neg, c_kind, _)| {
            *c_uni == self.uni.get() && *c_kind == kind && *c_neg == negated
        });
        match w {
            Some((_, _, _, value)) => Ok(*value),
            None => {
                let translated = if self.ascii_perl() {
                    let pos = match kind {
                        regex_syntax::ast::ClassPerlKind::Word => {
                            let az = tb.mk_range_u8(b'a', b'z');
                            let big = tb.mk_range_u8(b'A', b'Z');
                            let dig = tb.mk_range_u8(b'0', b'9');
                            let us = tb.mk_u8(b'_');
                            tb.mk_unions([az, big, dig, us].into_iter())
                        }
                        regex_syntax::ast::ClassPerlKind::Digit => tb.mk_range_u8(b'0', b'9'),
                        regex_syntax::ast::ClassPerlKind::Space => {
                            let sp = tb.mk_u8(b' ');
                            let tab = tb.mk_u8(b'\t');
                            let nl = tb.mk_u8(b'\n');
                            let cr = tb.mk_u8(b'\r');
                            let ff = tb.mk_u8(0x0C);
                            let vt = tb.mk_u8(0x0B);
                            tb.mk_unions([sp, tab, nl, cr, ff, vt].into_iter())
                        }
                    };
                    if negated {
                        resharp_algebra::neg_class(tb, pos)
                    } else {
                        pos
                    }
                } else if self.uni.get() != Uni::Ascii {
                    match kind {
                        regex_syntax::ast::ClassPerlKind::Word => {
                            if self.full_unicode() {
                                self.uc().ensure_word_full(tb);
                            } else {
                                self.uc().ensure_word(tb);
                            }
                            if negated {
                                self.uc().non_word
                            } else {
                                self.uc().word
                            }
                        }
                        regex_syntax::ast::ClassPerlKind::Digit => {
                            if self.full_unicode() {
                                self.uc().ensure_digit_full(tb);
                            } else {
                                self.uc().ensure_digit(tb);
                            }
                            if negated {
                                self.uc().non_digit
                            } else {
                                self.uc().digit
                            }
                        }
                        regex_syntax::ast::ClassPerlKind::Space => {
                            if self.full_unicode() {
                                self.uc().ensure_space_full(tb);
                            } else {
                                self.uc().ensure_space(tb);
                            }
                            if negated {
                                self.uc().non_space
                            } else {
                                self.uc().space
                            }
                        }
                    }
                } else {
                    let pos = match kind {
                        regex_syntax::ast::ClassPerlKind::Word => {
                            let az = tb.mk_range_u8(b'a', b'z');
                            let big = tb.mk_range_u8(b'A', b'Z');
                            let dig = tb.mk_range_u8(b'0', b'9');
                            let us = tb.mk_u8(b'_');
                            tb.mk_unions([az, big, dig, us].into_iter())
                        }
                        regex_syntax::ast::ClassPerlKind::Digit => tb.mk_range_u8(b'0', b'9'),
                        regex_syntax::ast::ClassPerlKind::Space => {
                            let sp = tb.mk_u8(b' ');
                            let tab = tb.mk_u8(b'\t');
                            let nl = tb.mk_u8(b'\n');
                            let cr = tb.mk_u8(b'\r');
                            let ff = tb.mk_u8(0x0C);
                            let vt = tb.mk_u8(0x0B);
                            tb.mk_unions([sp, tab, nl, cr, ff, vt].into_iter())
                        }
                    };
                    if negated {
                        // negate within the byte, not the language, or `\D`/`\S`/`\W` wrongly match "".
                        resharp_algebra::neg_class(tb, pos)
                    } else {
                        pos
                    }
                };
                self.perl_classes
                    .push((self.uni.get(), negated, kind, translated));
                Ok(translated)
            }
        }
    }

    fn word_char_kind(ast: &Ast, left: bool) -> WordCharKind {
        use WordCharKind::*;
        match ast {
            Ast::Literal(lit) => literal_word_kind(lit.c),
            Ast::ClassPerl(c) => match (&c.kind, c.negated) {
                (&regex_syntax::ast::ClassPerlKind::Word, false) => Word,
                (&regex_syntax::ast::ClassPerlKind::Word, true) => NonWord,
                (&regex_syntax::ast::ClassPerlKind::Space, false) => NonWord,
                (&regex_syntax::ast::ClassPerlKind::Space, true) => Unknown,
                (&regex_syntax::ast::ClassPerlKind::Digit, false) => Word,
                (&regex_syntax::ast::ClassPerlKind::Digit, true) => Unknown,
            },
            Ast::ClassBracketed(c) => class_bracketed_word_kind(c),
            Ast::Dot(_) | Ast::Top(_) => Unknown,
            Ast::Group(g) => Self::word_char_kind(&g.ast, left),
            Ast::Concat(c) if !c.asts.is_empty() => {
                let dir: isize = if left { -1 } else { 1 };
                let edge = match Self::concat_edge_index(&c.asts, left) {
                    Some(e) => e,
                    None => return Unknown,
                };
                let kind = Self::word_char_kind(&c.asts[edge], left);
                match kind {
                    MaybeWord => match Self::concat_neighbor_kind(&c.asts, edge, dir) {
                        Word => Word,
                        Edge => MaybeWord,
                        _ => Unknown,
                    },
                    MaybeNonWord => match Self::concat_neighbor_kind(&c.asts, edge, dir) {
                        NonWord => NonWord,
                        Edge => MaybeNonWord,
                        _ => Unknown,
                    },
                    other => other,
                }
            }
            Ast::Union(union) if !union.asts.is_empty() => {
                let first = Self::word_char_kind(&union.asts[0], left);
                if union.asts[1..]
                    .iter()
                    .all(|a| Self::word_char_kind(a, left) == first)
                {
                    first
                } else {
                    Unknown
                }
            }
            Ast::Repetition(r) => {
                let inner = Self::word_char_kind(&r.ast, left);
                let nullable = matches!(
                    &r.op.kind,
                    ast::RepetitionKind::ZeroOrMore
                        | ast::RepetitionKind::ZeroOrOne
                        | ast::RepetitionKind::Range(
                            ast::RepetitionRange::Bounded(0, _) | ast::RepetitionRange::Exactly(0)
                        )
                );
                if nullable {
                    match inner {
                        Word => MaybeWord,
                        NonWord => MaybeNonWord,
                        _ => Unknown,
                    }
                } else {
                    inner
                }
            }
            Ast::Lookaround(la) => match (&la.kind, left) {
                (ast::LookaroundKind::PositiveLookahead, false) => {
                    Self::word_char_kind(&la.ast, left)
                }
                (ast::LookaroundKind::PositiveLookbehind, true) => {
                    Self::word_char_kind(&la.ast, left)
                }
                _ => Unknown,
            },
            Ast::Assertion(a) => match (&a.kind, left) {
                (ast::AssertionKind::EndText, false) => NonWord,
                (ast::AssertionKind::StartText, true) => NonWord,
                _ => Unknown,
            },
            _ => Unknown,
        }
    }

    // ok to return None here, it's only an optimization
    fn edge_class_ast(ast: &Ast, left: bool) -> Option<&Ast> {
        match ast {
            Ast::Literal(_)
            | Ast::ClassPerl(_)
            | Ast::ClassBracketed(_)
            | Ast::ClassUnicode(_)
            | Ast::Dot(_)
            | Ast::Top(_) => Some(ast),
            Ast::Group(g) => Self::edge_class_ast(&g.ast, left),
            Ast::Concat(c) if !c.asts.is_empty() => Self::concat_edge_index(&c.asts, left)
                .and_then(|e| Self::edge_class_ast(&c.asts[e], left)),
            Ast::Repetition(r) => {
                let nullable = matches!(
                    &r.op.kind,
                    ast::RepetitionKind::ZeroOrMore
                        | ast::RepetitionKind::ZeroOrOne
                        | ast::RepetitionKind::Range(
                            ast::RepetitionRange::Bounded(0, _) | ast::RepetitionRange::Exactly(0)
                        )
                );
                if nullable {
                    None
                } else {
                    Self::edge_class_ast(&r.ast, left)
                }
            }
            _ => None,
        }
    }

    fn resolve_word_kind(
        &mut self,
        asts: &[Ast],
        idx: usize,
        dir: isize,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
    ) -> Result<WordCharKind> {
        use WordCharKind::*;
        let word_id = self.uc().word;
        let not_word_id = self.uc().non_word;
        let fast = Self::concat_neighbor_kind(asts, idx, dir);
        if fast != Unknown {
            return Ok(fast);
        }
        let neighbor_idx = (idx as isize + dir) as usize;
        if !Self::is_transparent_for_dir(&asts[neighbor_idx], dir) {
            match Self::word_char_kind(&asts[neighbor_idx], dir < 0) {
                MaybeWord => {
                    let beyond = self.resolve_word_kind(asts, neighbor_idx, dir, translator, tb)?;
                    return Ok(if beyond == Word { Word } else { Unknown });
                }
                MaybeNonWord => {
                    let beyond = self.resolve_word_kind(asts, neighbor_idx, dir, translator, tb)?;
                    return Ok(if beyond == NonWord { NonWord } else { Unknown });
                }
                _ => {}
            }
        }
        let node = if let Some(edge) = Self::edge_class_ast(&asts[neighbor_idx], dir < 0) {
            self.ast_to_node_id(edge, translator, tb)?
        } else if dir > 0 {
            let mut bodies: Vec<NodeId> = vec![];
            let mut j = neighbor_idx;
            while j < asts.len() {
                match &asts[j] {
                    Ast::Lookaround(la) => {
                        let kind = la.kind.clone();
                        let lookbehind = matches!(
                            kind,
                            ast::LookaroundKind::PositiveLookbehind
                                | ast::LookaroundKind::NegativeLookbehind
                        );
                        if lookbehind {
                            j += 1;
                            continue;
                        }
                        let body = self.ast_to_node_id(&la.ast, translator, tb)?;
                        let body = tb.try_elim_lookarounds(body).ok_or_else(|| {
                            self.error(self.span(), ast::ErrorKind::Unsupported("`\\b` next to a lookaround it cannot be combined with is not supported"))
                        })?;
                        let body_ts = tb.mk_concat(body, NodeId::TS);
                        let constraint = match kind {
                            ast::LookaroundKind::PositiveLookahead => body_ts,
                            ast::LookaroundKind::NegativeLookahead => tb.mk_compl(body_ts),
                            _ => unreachable!(),
                        };
                        bodies.push(constraint);
                        j += 1;
                    }
                    other => {
                        let n = self.ast_to_node_id(other, translator, tb)?;
                        let n = tb.try_elim_lookarounds(n).ok_or_else(|| {
                            self.error(self.span(), ast::ErrorKind::Unsupported("`\\b` next to a lookaround it cannot be combined with is not supported"))
                        })?;
                        if tb.get_min_max_length(n) == (0, 0) {
                            // bare zero-width assertion (e.g. `\z`): Concat(n, TS) would need a next byte
                            return Ok(Unknown);
                        }
                        bodies.push(tb.mk_concat(n, NodeId::TS));
                        break;
                    }
                }
            }
            if bodies.is_empty() {
                return Ok(Unknown);
            }
            let combined = tb.mk_inters(bodies.into_iter());
            let word_prefix = tb.mk_concat(word_id, NodeId::TS);
            let non_word_prefix = tb.mk_concat(not_word_id, NodeId::TS);
            return if tb.subsumes(word_prefix, combined) == Some(true) {
                Ok(Word)
            } else if tb.subsumes(non_word_prefix, combined) == Some(true) {
                Ok(NonWord)
            } else {
                Ok(Unknown)
            };
        } else {
            let neighbor_node = self.ast_to_node_id(&asts[neighbor_idx], translator, tb)?;
            let neighbor_node = Self::strip_trailing_lookahead(tb, neighbor_node);
            let mut neighbor_node = tb.try_elim_lookarounds(neighbor_node).ok_or_else(|| {
                self.error(
                    self.span(),
                    ast::ErrorKind::Unsupported(
                        "`\\b` next to a lookaround it cannot be combined with is not supported",
                    ),
                )
            })?;
            neighbor_node = tb.reverse(neighbor_node).map_err(|_| {
                self.error(
                    self.span(),
                    ast::ErrorKind::Unsupported(
                        "`\\b` next to a lookaround it cannot be combined with is not supported",
                    ),
                )
            })?;
            let rev_word = tb.reverse(word_id).map_err(|_| {
                self.error(
                    self.span(),
                    ast::ErrorKind::Unsupported(
                        "`\\b` next to a lookaround it cannot be combined with is not supported",
                    ),
                )
            })?;
            let rev_not_word = tb.reverse(not_word_id).map_err(|_| {
                self.error(
                    self.span(),
                    ast::ErrorKind::Unsupported(
                        "`\\b` next to a lookaround it cannot be combined with is not supported",
                    ),
                )
            })?;
            let word_prefix = tb.mk_concat(rev_word, NodeId::TS);
            let non_word_prefix = tb.mk_concat(rev_not_word, NodeId::TS);
            return if tb.subsumes(word_prefix, neighbor_node) == Some(true) {
                Ok(Word)
            } else if tb.subsumes(non_word_prefix, neighbor_node) == Some(true) {
                Ok(NonWord)
            } else {
                Ok(Unknown)
            };
        };
        if tb.subsumes(word_id, node) == Some(true) {
            Ok(Word)
        } else if tb.subsumes(not_word_id, node) == Some(true) {
            Ok(NonWord)
        } else {
            Ok(Unknown)
        }
    }

    fn strip_trailing_lookahead(tb: &mut TB<'s>, node: NodeId) -> NodeId {
        match tb.get_kind(node) {
            Kind::Lookahead if tb.get_min_max_length(node).1 == 0 => NodeId::EPS,
            Kind::Concat => {
                let l = node.left(tb);
                let r = node.right(tb);
                let stripped_r = Self::strip_trailing_lookahead(tb, r);
                if stripped_r == NodeId::EPS {
                    Self::strip_trailing_lookahead(tb, l)
                } else if stripped_r == r {
                    node
                } else {
                    tb.mk_concat(l, stripped_r)
                }
            }
            _ => node,
        }
    }

    fn concat_edge_index(asts: &[Ast], left: bool) -> Option<usize> {
        let dir: isize = if left { -1 } else { 1 };
        let mut e = if left { asts.len() as isize - 1 } else { 0 };
        while e >= 0
            && (e as usize) < asts.len()
            && Self::is_transparent_for_dir(&asts[e as usize], dir)
        {
            e += dir;
        }
        if e < 0 || e as usize >= asts.len() {
            None
        } else {
            Some(e as usize)
        }
    }

    fn is_transparent_for_dir(ast: &Ast, dir: isize) -> bool {
        match ast {
            Ast::Lookaround(la) => match la.kind {
                ast::LookaroundKind::PositiveLookahead | ast::LookaroundKind::NegativeLookahead => {
                    dir < 0
                }
                ast::LookaroundKind::PositiveLookbehind
                | ast::LookaroundKind::NegativeLookbehind => dir > 0,
            },
            Ast::Repetition(r) => matches!(
                &r.op.kind,
                ast::RepetitionKind::Range(ast::RepetitionRange::Exactly(0))
            ),
            // transparent only when scanning away from the edge it anchors
            Ast::Assertion(a) => {
                matches!(
                    a.kind,
                    ast::AssertionKind::StartLine | ast::AssertionKind::EndLine
                ) || matches!(a.kind, ast::AssertionKind::StartText if dir > 0)
                    || matches!(a.kind, ast::AssertionKind::EndText if dir < 0)
            }
            _ => false,
        }
    }

    fn concat_neighbor_kind(asts: &[Ast], idx: usize, dir: isize) -> WordCharKind {
        use WordCharKind::*;
        let next = idx as isize + dir;
        if next < 0 || next >= asts.len() as isize {
            return Edge;
        }
        if Self::is_transparent_for_dir(&asts[next as usize], dir) {
            return Self::concat_neighbor_kind(asts, next as usize, dir);
        }
        let kind = Self::word_char_kind(&asts[next as usize], dir < 0);
        match kind {
            MaybeWord => match Self::concat_neighbor_kind(asts, next as usize, dir) {
                Word => Word,
                _ => Unknown,
            },
            MaybeNonWord => match Self::concat_neighbor_kind(asts, next as usize, dir) {
                NonWord => NonWord,
                _ => Unknown,
            },
            other => other,
        }
    }

    fn specialize_word_boundaries(
        &mut self,
        children: &mut [NodeId],
        tb: &mut TB<'s>,
    ) -> Result<()> {
        let wb = self.uc().wb;
        let non_wb = self.uc().non_wb;
        if wb == NodeId::MISSING {
            return Ok(());
        }
        let word = self.uc().word;
        let non_word = self.uc().non_word;
        if word == NodeId::MISSING {
            return Ok(());
        }
        // narrow check, could be done over the whole regex instead of one node
        // but i need to make sure the cost isnt too large
        let word_pref = tb.mk_concat(word, NodeId::TS);
        let non_word_pref = tb.mk_concat(non_word, NodeId::TS);
        let word_suf = tb.mk_concat(NodeId::TS, word);
        let non_word_suf = tb.mk_concat(NodeId::TS, non_word);
        let len = children.len();
        for k in 0..len {
            let l = if k == 0 {
                WordCharKind::Edge
            } else {
                use resharp_algebra::Kind;
                if tb.get_kind(children[k - 1]) == Kind::End
                    && (children[k] == wb || children[k] == non_wb)
                {
                    return Err(self.error(
                        self.span(),
                        ast::ErrorKind::Unsupported(
                            "`\\b` directly after an end anchor is not supported",
                        ),
                    ));
                }
                Self::classify(tb, children[k - 1], word_suf, non_word_suf)
            };
            let r = if k + 1 >= len {
                WordCharKind::Edge
            } else {
                Self::classify(tb, children[k + 1], word_pref, non_word_pref)
            };
            children[k] = Self::rewrite_wb_in_node(tb, children[k], wb, non_wb, word, l, r)
                .ok_or_else(|| self.error(self.span(), ast::ErrorKind::Unsupported("`\\b` next to a lookaround it cannot be combined with is not supported")))?;
        }
        Ok(())
    }

    fn rewrite_wb_in_node(
        b: &mut TB<'s>,
        node: NodeId,
        wb: NodeId,
        non_wb: NodeId,
        word: NodeId,
        left: WordCharKind,
        right: WordCharKind,
    ) -> Option<NodeId> {
        let boundary_match = if node == wb {
            true
        } else if node == non_wb {
            false
        } else if b.get_kind(node) == Kind::Union {
            let l = Self::rewrite_wb_in_node(b, node.left(b), wb, non_wb, word, left, right)?;
            let r = Self::rewrite_wb_in_node(b, node.right(b), wb, non_wb, word, left, right)?;
            return Some(b.mk_union(l, r));
        } else {
            return Some(node);
        };
        use WordCharKind::*;
        let result = match (left, right) {
            (NonWord, Word) | (Word, NonWord) => {
                if boundary_match {
                    NodeId::EPS
                } else {
                    NodeId::BOT
                }
            }
            (Word, Word) | (NonWord, NonWord) => {
                if boundary_match {
                    NodeId::BOT
                } else {
                    NodeId::EPS
                }
            }
            (Word, _) => {
                if boundary_match {
                    b.mk_neg_lookahead(word, 0)
                } else {
                    let tail = b.mk_concat(word, NodeId::TS);
                    b.mk_lookahead(tail, NodeId::MISSING, 0)
                }
            }
            (NonWord, _) => {
                if boundary_match {
                    let tail = b.mk_concat(word, NodeId::TS);
                    b.mk_lookahead(tail, NodeId::MISSING, 0)
                } else {
                    b.mk_neg_lookahead(word, 0)
                }
            }
            (_, Word) => {
                if boundary_match {
                    b.mk_neg_lookbehind(word)
                } else {
                    b.mk_lookbehind(word, NodeId::MISSING)
                }
            }
            (_, NonWord) => {
                if boundary_match {
                    b.mk_lookbehind(word, NodeId::MISSING)
                } else {
                    b.mk_neg_lookbehind(word)
                }
            }
            _ => return Some(node),
        };
        Some(result)
    }

    fn classify(
        b: &mut TB<'s>,
        node: NodeId,
        word_dir: NodeId,
        non_word_dir: NodeId,
    ) -> WordCharKind {
        if b.contains_look(node) || b.contains_anchors(node) {
            return WordCharKind::Unknown;
        }
        if b.subsumes(word_dir, node) == Some(true) {
            WordCharKind::Word
        } else if b.subsumes(non_word_dir, node) == Some(true) {
            WordCharKind::NonWord
        } else {
            WordCharKind::Unknown
        }
    }

    fn ensure_word_class(&mut self, tb: &mut TB<'s>) -> NodeId {
        match self.uni.get() {
            Uni::Full => self.uc().ensure_word_full(tb),
            Uni::Default => self.uc().ensure_word(tb),
            Uni::Ascii | Uni::Javascript => self.uc().ensure_word_ascii(tb),
        }
        self.uc().word
    }

    fn absorb_word_boundary_into_left(
        &mut self,
        asts: &[Ast],
        idx: usize,
        left_node: NodeId,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
        negated: bool,
    ) -> Result<Option<WbBranches>> {
        use WordCharKind::*;
        if tb.contains_look(left_node) || tb.contains_anchors(left_node) {
            return Ok(None);
        }
        let word_id = self.ensure_word_class(tb);
        if self.resolve_word_kind(asts, idx, -1, translator, tb)? != Unknown {
            return Ok(None);
        }
        let cont = tb.mk_range_u8(0x80, 0xBF);
        let cont_plus = tb.mk_plus(cont);
        let inside_codepoint = tb.mk_inter(left_node, cont_plus);
        if tb.is_empty_lang(inside_codepoint) != Some(true) {
            return Ok(None);
        }
        let right = self.resolve_word_kind(asts, idx, 1, translator, tb)?;
        let ends_word = tb.mk_concat(NodeId::TS, word_id);
        let not_ends_word = tb.mk_compl(ends_word);
        let (word_side, non_word_side) = if negated {
            (ends_word, not_ends_word)
        } else {
            (not_ends_word, ends_word)
        };
        let branches = match right {
            Word => vec![(word_side, None)],
            NonWord => vec![(non_word_side, None)],
            _ => {
                let word_ts = tb.mk_concat(word_id, NodeId::TS);
                let next_word = tb.mk_lookahead(word_ts, NodeId::MISSING, 0);
                let next_non_word = tb.mk_neg_lookahead(word_id, 0);
                vec![
                    (word_side, Some(next_word)),
                    (non_word_side, Some(next_non_word)),
                ]
            }
        };
        Ok(Some(branches))
    }

    fn non_nullable_suffix(tb: &mut TB<'s>, nodes: &[NodeId]) -> Option<(usize, NodeId)> {
        let mut acc = NodeId::EPS;
        for k in (0..nodes.len()).rev() {
            acc = tb.mk_concat(nodes[k], acc);
            if tb.nullability(acc) == resharp_algebra::nulls::Nullability::NEVER {
                return Some((k, acc));
            }
        }
        None
    }

    fn absorbed_node(
        tb: &mut TB<'s>,
        left: NodeId,
        branches: &[(NodeId, Option<NodeId>)],
    ) -> NodeId {
        let arms: Vec<NodeId> = branches
            .iter()
            .map(|&(cond, la)| {
                let restricted = tb.mk_inter(left, cond);
                match la {
                    Some(la) => tb.mk_concat(restricted, la),
                    None => restricted,
                }
            })
            .collect();
        tb.mk_unions(arms.into_iter())
    }

    fn absorbed_sk(
        tb: &mut TB<'s>,
        out: &mut Vec<(SkNode, NodeId)>,
        suffix: &[u32],
        left: NodeId,
        branches: &[(NodeId, Option<NodeId>)],
    ) -> u32 {
        let push = |out: &mut Vec<(SkNode, NodeId)>, sk: SkNode, n: NodeId| {
            out.push((sk, n));
            out.len() as u32 - 1
        };
        let left_sk = match suffix {
            [only] => *only,
            _ => push(out, SkNode::Concat(suffix.to_vec()), left),
        };
        let mut arms = Vec::new();
        let mut arm_nodes = Vec::new();
        for &(cond, la) in branches {
            let cond_sk = push(out, SkNode::Leaf, cond);
            let restricted = tb.mk_inter(left, cond);
            let mut arm = push(out, SkNode::Inter(vec![left_sk, cond_sk]), restricted);
            let mut node = restricted;
            if let Some(la) = la {
                let la_sk = push(out, SkNode::Leaf, la);
                node = tb.mk_concat(restricted, la);
                arm = push(out, SkNode::Concat(vec![arm, la_sk]), node);
            }
            arms.push(arm);
            arm_nodes.push(node);
        }
        match arms[..] {
            [only] => only,
            _ => {
                let n = tb.mk_unions(arm_nodes.into_iter());
                push(out, SkNode::Union(arms), n)
            }
        }
    }

    fn rewrite_word_boundary_in_concat(
        &mut self,
        asts: &[Ast],
        idx: usize,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
        negated: bool,
    ) -> Result<(NodeId, usize)> {
        use WordCharKind::*;
        let word_id = self.ensure_word_class(tb);
        let left = self.resolve_word_kind(asts, idx, -1, translator, tb)?;
        let right = self.resolve_word_kind(asts, idx, 1, translator, tb)?;
        let boundary_match = !negated;
        match (left, right) {
            (NonWord, Word) | (Word, NonWord) => Ok((
                if boundary_match {
                    NodeId::EPS
                } else {
                    NodeId::BOT
                },
                idx + 1,
            )),
            (Word, Word) | (NonWord, NonWord) => Ok((
                if boundary_match {
                    NodeId::BOT
                } else {
                    NodeId::EPS
                },
                idx + 1,
            )),
            (Word, _) => {
                if boundary_match {
                    Ok((tb.mk_neg_lookahead(word_id, 0), idx + 1))
                } else {
                    let tail = tb.mk_concat(word_id, NodeId::TS);
                    self.merge_boundary_with_following_lookaheads(asts, idx, tail, translator, tb)
                }
            }
            (NonWord, _) => {
                if boundary_match {
                    let tail = tb.mk_concat(word_id, NodeId::TS);
                    self.merge_boundary_with_following_lookaheads(asts, idx, tail, translator, tb)
                } else {
                    Ok((tb.mk_neg_lookahead(word_id, 0), idx + 1))
                }
            }
            (_, Word) => {
                if boundary_match {
                    Ok((tb.mk_neg_lookbehind(word_id), idx + 1))
                } else {
                    Ok((tb.mk_lookbehind(word_id, NodeId::MISSING), idx + 1))
                }
            }
            (_, NonWord) => {
                if boundary_match {
                    Ok((tb.mk_lookbehind(word_id, NodeId::MISSING), idx + 1))
                } else {
                    Ok((tb.mk_neg_lookbehind(word_id), idx + 1))
                }
            }
            //   \b = (?<=\w)(?!\w) | (?<!\w)(?=\w)
            //   \B = (?<=\w)(?=\w)  | (?<!\w)(?!\w)
            //   TODO: expensive and the cost could be reduced further
            _ => {
                self.uc().ensure_wb(tb);
                let node = if boundary_match {
                    self.uc().wb
                } else {
                    self.uc().non_wb
                };
                Ok((node, idx + 1))
            }
        }
    }

    fn merge_boundary_with_following_lookaheads(
        &mut self,
        asts: &[Ast],
        wb_idx: usize,
        boundary_tail: NodeId,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
    ) -> Result<(NodeId, usize)> {
        let mut next = wb_idx + 1;
        let mut la_bodies = vec![boundary_tail];
        while next < asts.len() {
            match &asts[next] {
                Ast::Lookaround(la) if la.kind == ast::LookaroundKind::PositiveLookahead => {
                    let body = self.ast_to_node_id(&la.ast, translator, tb)?;
                    la_bodies.push(tb.mk_concat(body, NodeId::TS));
                    next += 1;
                }
                _ => break,
            }
        }
        let merged = tb.mk_inters(la_bodies.into_iter());
        Ok((tb.mk_lookahead(merged, NodeId::MISSING, 0), next))
    }

    fn ast_to_node_id(
        &mut self,
        ast: &Ast,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
    ) -> Result<NodeId> {
        match ast {
            Ast::Empty(_) => Ok(NodeId::EPS),
            Ast::Flags(f) => {
                if f.flags.flag_state(ast::Flag::SwapGreed).is_some() {
                    return Err(self.error(f.span, ast::ErrorKind::Unsupported("the swap-greed flag `(?U)` is not supported")));
                }
                let mut translator_builder = self.default_translator_builder();
                if let Some(state) = f.flags.flag_state(ast::Flag::CaseInsensitive) {
                    translator_builder.case_insensitive(state);
                }
                if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                    translator_builder.unicode(state);
                }
                if let Some(state) = f.flags.flag_state(ast::Flag::DotMatchesNewLine) {
                    self.dot_all.set(state);
                }
                if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                    self.uni.set(if state { Uni::Full } else { Uni::Ascii });
                }
                if let Some(state) = f.flags.flag_state(ast::Flag::MultiLine) {
                    self.multiline.set(state);
                }
                let concat_translator = Some(translator_builder.build());
                *translator = concat_translator;
                Ok(NodeId::EPS)
            }
            Ast::Literal(l) => {
                let ast_lit = regex_syntax::ast::Ast::literal(*l.to_owned());
                self.translator_to_node_id(&ast_lit, translator, tb)
            }
            Ast::Top(_) => Ok(NodeId::TOP),
            Ast::Dot(_) => {
                let codepoint_dot = self.ascii_perl() || self.full_unicode();
                let hirv = match (codepoint_dot, self.dot_all.get()) {
                    (true, true) => hir::Hir::dot(hir::Dot::AnyChar),
                    (true, false) => hir::Hir::dot(hir::Dot::AnyCharExceptLF),
                    (false, true) => return Ok(NodeId::TOP),
                    (false, false) => hir::Hir::dot(hir::Dot::AnyByteExceptLF),
                };
                self.hir_to_node_id(&hirv, tb)
            }
            Ast::Assertion(a) => match &a.kind {
                ast::AssertionKind::StartText => Ok(NodeId::BEGIN),
                ast::AssertionKind::EndText => Ok(NodeId::END),
                ast::AssertionKind::WordBoundary => {
                    let only = Ast::Assertion(a.clone());
                    let asts = std::slice::from_ref(&only);
                    let (node, _) =
                        self.rewrite_word_boundary_in_concat(asts, 0, translator, tb, false)?;
                    Ok(node)
                }
                ast::AssertionKind::NotWordBoundary => {
                    // bare \B with no surrounding concat: treat as singleton.
                    let only = Ast::Assertion(a.clone());
                    let asts = std::slice::from_ref(&only);
                    let (node, _) =
                        self.rewrite_word_boundary_in_concat(asts, 0, translator, tb, true)?;
                    Ok(node)
                }
                ast::AssertionKind::StartLine => {
                    if !self.multiline.get() {
                        return Ok(NodeId::BEGIN);
                    }
                    let left = NodeId::BEGIN;
                    let right = tb.mk_u8(b'\n');
                    let union = tb.mk_union(left, right);
                    Ok(tb.mk_lookbehind(union, NodeId::MISSING))
                }
                ast::AssertionKind::EndLine => {
                    if !self.multiline.get() {
                        return Ok(NodeId::END);
                    }
                    let left = NodeId::END;
                    let right = tb.mk_u8(b'\n');
                    let union = tb.mk_union(left, right);
                    Ok(tb.mk_lookahead(union, NodeId::MISSING, 0))
                }
                ast::AssertionKind::WordBoundaryStart => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\b{start}` is not supported")))
                }
                ast::AssertionKind::WordBoundaryEnd => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\b{end}` is not supported")))
                }
                ast::AssertionKind::WordBoundaryStartAngle => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\<` is not supported")))
                }
                ast::AssertionKind::WordBoundaryEndAngle => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\>` is not supported")))
                }
                ast::AssertionKind::WordBoundaryStartHalf => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\b{start-half}` is not supported")))
                }
                ast::AssertionKind::WordBoundaryEndHalf => {
                    Err(self.error(a.span, ast::ErrorKind::Unsupported("`\\b{end-half}` is not supported")))
                }
            },
            Ast::ClassUnicode(c) => {
                let tmp = regex_syntax::ast::ClassUnicode {
                    span: c.span,
                    negated: c.negated,
                    kind: c.kind.clone(),
                };
                if !c.negated {
                    if let regex_syntax::ast::ClassUnicodeKind::Named(s) = &c.kind {
                        match s.as_str() {
                            // \p{ascii} for ascii, \p{ascii}&\p{Letter} => [A-Za-z]
                            "ascii" => return Ok(tb.mk_range_u8(0, 127)),
                            // a single valid utf8 codepoint; \p{utf8}*&~(a) => non a, but valid utf8
                            "utf8" => return Ok(utf8_codepoint_node(tb)),
                            "hex" => {
                                let nums = tb.mk_range_u8(b'0', b'9');
                                let lets = tb.mk_range_u8(b'a', b'f');
                                let lets2 = tb.mk_range_u8(b'A', b'F');
                                let merged = tb.mk_unions([nums, lets, lets2].into_iter());
                                return Ok(merged);
                            }
                            _ => {}
                        }
                    };
                }

                let orig_ast = regex_syntax::ast::Ast::class_unicode(tmp);
                self.translator_to_node_id(&orig_ast, translator, tb)
            }
            Ast::ClassPerl(c) => self.get_class(c.negated, c.kind.clone(), tb),
            Ast::ClassBracketed(c) => match &c.kind {
                regex_syntax::ast::ClassSet::Item(item) => {
                    if !c.negated && is_universal_perl_pair(item) {
                        if self.ascii_perl() || self.full_unicode() {
                            return Ok(self.any_codepoint_node(tb));
                        }
                        return Ok(NodeId::TOP);
                    }
                    if let regex_syntax::ast::ClassSetItem::Perl(p) = item {
                        return self.get_class(c.negated ^ p.negated, p.kind.clone(), tb);
                    }
                    let kind = if self.ascii_perl() {
                        rewrite_ascii_perl_set(&c.kind)
                    } else {
                        c.kind.clone()
                    };
                    let tmp = regex_syntax::ast::ClassBracketed {
                        span: c.span,
                        negated: c.negated,
                        kind,
                    };
                    let orig_ast = regex_syntax::ast::Ast::class_bracketed(tmp);
                    self.translator_to_node_id(&orig_ast, translator, tb)
                }
                regex_syntax::ast::ClassSet::BinaryOp(_) => {
                    Err(self.error(c.span, ast::ErrorKind::Unsupported("`&&`, `--`, `~~` in a character class are not supported; use `&`, `|`, `~(...)`")))
                }
            },
            Ast::Repetition(r) => {
                let rep_span = r.span;
                if Self::rep_hi(&r.op.kind) >= 2 && self.ast_has_capture(&r.ast) {
                    return Err(self.error(rep_span, ast::ErrorKind::CaptureGroupInRepetition));
                }
                let body = self.ast_to_node_id(&r.ast, translator, tb);
                match body {
                    Ok(body) => match &r.op.kind {
                        ast::RepetitionKind::ZeroOrOne => {
                            if opt_wrapper_loses_tag_conditionality(tb, body) {
                                return Err(
                                    self.error(rep_span, ast::ErrorKind::Unsupported("`?` on a capture group that can match empty is not supported"))
                                );
                            }
                            Ok(tb.mk_opt(body))
                        }
                        ast::RepetitionKind::ZeroOrMore => Ok(tb.mk_star(body)),
                        ast::RepetitionKind::OneOrMore => Ok(tb.mk_plus(body)),
                        ast::RepetitionKind::Range(r) => match r {
                            ast::RepetitionRange::Exactly(n) => {
                                if *n == 0 && body.contains_tags(tb) {
                                    return Err(self
                                        .error(rep_span, ast::ErrorKind::Unsupported("capture group repeated zero times never participates")));
                                }
                                Ok(tb.mk_repeat(body, *n, *n))
                            }
                            ast::RepetitionRange::AtLeast(n) => {
                                if body.is_lookahead(tb) && body.right(tb) == NodeId::MISSING {
                                    Ok(if *n == 0 { tb.mk_opt(body) } else { body })
                                } else {
                                    let rep = tb.mk_repeat(body, *n, *n);
                                    let st = tb.mk_star(body);
                                    Ok(tb.mk_concat(rep, st))
                                }
                            }

                            ast::RepetitionRange::Bounded(n, m) => {
                                if *m == 0 && body.contains_tags(tb) {
                                    return Err(self
                                        .error(rep_span, ast::ErrorKind::Unsupported("capture group repeated zero times never participates")));
                                }
                                if *n == 0
                                    && *m > 0
                                    && opt_wrapper_loses_tag_conditionality(tb, body)
                                {
                                    return Err(self
                                        .error(rep_span, ast::ErrorKind::Unsupported("`?` on a capture group that can match empty is not supported")));
                                }
                                let variance = m.saturating_sub(*n);
                                let has_fused_tail = (body.is_lookahead(tb)
                                    && body.right(tb) != NodeId::MISSING)
                                    || (body.is_lookbehind(tb)
                                        && body.right(tb) != NodeId::MISSING);
                                if (variance >= 2
                                    && (body.is_lookahead(tb) || body.is_lookbehind(tb)))
                                    || (variance >= 1 && has_fused_tail)
                                {
                                    return Err(self
                                        .error(rep_span, ast::ErrorKind::Unsupported("a variable-count repeat of a lookaround is not supported")));
                                }
                                Ok(tb.mk_repeat(body, *n, *m))
                            }
                        },
                    },
                    Err(_) => body,
                }
            }
            Ast::Lookaround(g) => {
                let depth = self.parser().lookaround_depth.get();
                self.parser().lookaround_depth.set(depth + 1);
                let body = self.ast_to_node_id(&g.ast, translator, tb);
                self.parser().lookaround_depth.set(depth);
                let body = body?;
                match g.kind {
                    ast::LookaroundKind::PositiveLookahead if body.contains_lookbehind(tb) => {
                        let mut prefix = NodeId::EPS;
                        let mut rest = body;
                        // `(?=^)`: bare lookbehind body has no Concat for the loop below
                        if tb.get_kind(rest) == Kind::Lookbehind
                            && rest.right(tb) == NodeId::MISSING
                        {
                            prefix = rest;
                            rest = NodeId::EPS;
                        }
                        while tb.get_kind(rest) == Kind::Concat
                            && tb.get_kind(rest.left(tb)) == Kind::Lookbehind
                            && rest.left(tb).right(tb) == NodeId::MISSING
                        {
                            prefix = tb.mk_concat(prefix, rest.left(tb));
                            rest = rest.right(tb);
                        }
                        if prefix == NodeId::EPS || rest.contains_lookbehind(tb) {
                            return Err(self.error(g.span, ast::ErrorKind::Unsupported("lookbehind in a lookahead must come first")));
                        }
                        let la = tb.mk_lookahead(rest, NodeId::MISSING, 0);
                        Ok(tb.mk_concat(prefix, la))
                    }
                    ast::LookaroundKind::NegativeLookahead if body.contains_lookbehind(tb) => {
                        Err(self.error(g.span, ast::ErrorKind::Unsupported("lookbehind inside a negative lookahead is not supported")))
                    }
                    ast::LookaroundKind::PositiveLookahead => {
                        Ok(tb.mk_lookahead(body, NodeId::MISSING, 0))
                    }
                    ast::LookaroundKind::PositiveLookbehind
                    | ast::LookaroundKind::NegativeLookbehind
                        if body.contains_lookahead(tb) =>
                    {
                        Err(self.error(g.span, ast::ErrorKind::Unsupported("a lookahead inside a lookbehind is not supported")))
                    }
                    ast::LookaroundKind::PositiveLookbehind => {
                        Ok(tb.mk_lookbehind(body, NodeId::MISSING))
                    }
                    ast::LookaroundKind::NegativeLookahead => Ok(tb.mk_neg_lookahead(body, 0)),
                    ast::LookaroundKind::NegativeLookbehind => Ok(tb.mk_neg_lookbehind(body)),
                }
            }
            Ast::Group(g) => {
                if let ast::GroupKind::NonCapturing(ref flags) = g.kind {
                    if !flags.items.is_empty() {
                        let mut translator_builder = self.default_translator_builder();
                        if let Some(state) = flags.flag_state(ast::Flag::CaseInsensitive) {
                            translator_builder.case_insensitive(state);
                        }
                        if let Some(state) = flags.flag_state(ast::Flag::Unicode) {
                            translator_builder.unicode(state);
                        }
                        let saved_dot_all = self.dot_all.get();
                        let saved_uni = self.uni.get();
                        if let Some(state) = flags.flag_state(ast::Flag::DotMatchesNewLine) {
                            self.dot_all.set(state);
                        }
                        if let Some(state) = flags.flag_state(ast::Flag::Unicode) {
                            self.uni.set(if state { Uni::Full } else { Uni::Ascii });
                        }
                        let saved_multiline = self.multiline.get();
                        if let Some(state) = flags.flag_state(ast::Flag::MultiLine) {
                            self.multiline.set(state);
                        }
                        let mut scoped = Some(translator_builder.build());
                        let result = self.ast_to_node_id(&g.ast, &mut scoped, tb);
                        self.dot_all.set(saved_dot_all);
                        self.uni.set(saved_uni);
                        self.multiline.set(saved_multiline);
                        return result;
                    }
                }
                let captures = match g.kind {
                    ast::GroupKind::CaptureName { .. } | ast::GroupKind::CaptureAnonymous(_) => {
                        true
                    }
                    ast::GroupKind::CaptureIndex(_) => self.parser().implicit_captures,
                    _ => false,
                };
                if captures && self.parser().lookaround_depth.get() > 0 {
                    return Err(self.error(g.span, ast::ErrorKind::CaptureGroupInLookaround));
                }
                let saved_dot_all = self.dot_all.get();
                let saved_uni = self.uni.get();
                let saved_multiline = self.multiline.get();
                let mut scoped = translator.clone();
                let body = self.ast_to_node_id(&g.ast, &mut scoped, tb);
                self.dot_all.set(saved_dot_all);
                self.uni.set(saved_uni);
                self.multiline.set(saved_multiline);
                let body = body?;
                if captures {
                    let index = g.capture_index_or_plain().unwrap();
                    let open = tb.mk_tag(2 * index);
                    let close = tb.mk_tag(2 * index + 1);
                    let wrapped = tb.mk_concat(open, body);
                    Ok(tb.mk_concat(wrapped, close))
                } else {
                    Ok(body)
                }
            }
            Ast::Union(a) => {
                let mut children = vec![];
                for ast in &a.asts {
                    {
                        let node_id = self.ast_to_node_id(ast, translator, tb)?;
                        children.push(node_id)
                    }
                }
                Ok(tb.mk_unions(children.iter().copied()))
            }
            Ast::Concat(c) => {
                let mut concat_translator: Option<Translator> = None;
                let mut children = vec![];
                let mut prev_boundary_child: Option<usize> = None;
                let mut i = 0;
                while i < c.asts.len() {
                    let ast = &c.asts[i];
                    match ast {
                        Ast::Flags(f) => {
                            if f.flags.flag_state(ast::Flag::SwapGreed).is_some() {
                                return Err(
                                    self.error(f.span, ast::ErrorKind::Unsupported("the swap-greed flag `(?U)` is not supported"))
                                );
                            }
                            let mut translator_builder = self.default_translator_builder();
                            if let Some(state) = f.flags.flag_state(ast::Flag::CaseInsensitive) {
                                translator_builder.case_insensitive(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                                translator_builder.unicode(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::DotMatchesNewLine) {
                                self.dot_all.set(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                                self.uni.set(if state { Uni::Full } else { Uni::Ascii });
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::MultiLine) {
                                self.multiline.set(state);
                            }
                            concat_translator = Some(translator_builder.build());
                            *translator = concat_translator.clone();
                            i += 1;
                            continue;
                        }
                        Ast::Assertion(a)
                            if a.kind == ast::AssertionKind::WordBoundary
                                || a.kind == ast::AssertionKind::NotWordBoundary =>
                        {
                            let negated = a.kind == ast::AssertionKind::NotWordBoundary;
                            if prev_boundary_child.is_none() {
                                if let Some((k, left)) = Self::non_nullable_suffix(tb, &children) {
                                    if let Some(br) = self.absorb_word_boundary_into_left(
                                        &c.asts, i, left, translator, tb, negated,
                                    )? {
                                        children.truncate(k);
                                        children.push(Self::absorbed_node(tb, left, &br));
                                        i += 1;
                                        continue;
                                    }
                                }
                            }
                            let node = self.rewrite_word_boundary_in_concat(
                                &c.asts, i, translator, tb, negated,
                            )?;
                            match prev_boundary_child {
                                Some(idx) => children[idx] = tb.mk_inter(children[idx], node.0),
                                None => {
                                    children.push(node.0);
                                    prev_boundary_child = Some(children.len() - 1);
                                }
                            }
                            i = node.1; // skip consumed lookaheads
                            continue;
                        }
                        _ => {}
                    }
                    match concat_translator {
                        Some(_) => {
                            let node_id = self.ast_to_node_id(ast, &mut concat_translator, tb)?;
                            if node_id != resharp_algebra::NodeId::EPS {
                                prev_boundary_child = None;
                                children.push(node_id);
                            }
                        }
                        None => {
                            let node_id = self.ast_to_node_id(ast, translator, tb)?;
                            if node_id != resharp_algebra::NodeId::EPS {
                                prev_boundary_child = None;
                                children.push(node_id);
                            }
                        }
                    }
                    i += 1;
                }
                self.specialize_word_boundaries(&mut children, tb)?;
                Ok(tb.mk_concats(children.iter().cloned()))
            }
            Ast::Intersection(intersection) => {
                let mut children = vec![];
                for ast in &intersection.asts {
                    {
                        let node_id = self.ast_to_node_id(ast, translator, tb)?;
                        children.push(node_id)
                    }
                }
                Ok(tb.mk_inters(children.into_iter()))
            }
            Ast::Complement(complement) => {
                if self.ast_has_capture(&complement.ast) {
                    return Err(self.error(complement.span, ast::ErrorKind::CaptureGroupInComplement));
                }
                if self.ast_contains_lookaround(&complement.ast) {
                    return Err(
                        self.error(complement.span, ast::ErrorKind::Unsupported("lookaround inside `~(...)` is not supported"))
                    );
                }
                let body = self.ast_to_node_id(&complement.ast, translator, tb)?;
                Ok(tb.mk_compl(body))
            }
        }
    }

    fn parse_inner(&mut self) -> Result<Ast> {
        let mut concat = Concat {
            span: self.span(),
            asts: vec![],
        };
        loop {
            self.bump_space();
            if self.is_eof() {
                break;
            }
            match self.char() {
                '(' => concat = self.push_group(concat)?,
                ')' => concat = self.pop_group(concat)?,
                '|' => concat = self.push_union(concat)?,
                '&' => concat = self.push_intersect(concat)?,
                '~' => concat = self.push_compl_group(concat)?,
                '[' => {
                    let class = self.parse_set_class()?;
                    concat.asts.push(Ast::class_bracketed(class));
                }
                '?' => {
                    concat =
                        self.parse_uncounted_repetition(concat, ast::RepetitionKind::ZeroOrOne)?;
                }
                '*' => {
                    concat =
                        self.parse_uncounted_repetition(concat, ast::RepetitionKind::ZeroOrMore)?;
                }
                '+' => {
                    concat =
                        self.parse_uncounted_repetition(concat, ast::RepetitionKind::OneOrMore)?;
                }
                '{' => {
                    concat = self.parse_counted_repetition(concat)?;
                }
                _ => concat.asts.push(self.parse_primitive()?.into_ast()),
            }
            if self.stack_group.borrow().len() > self.max_depth {
                return Err(self.error(
                    self.span(),
                    ast::ErrorKind::Unsupported("pattern nesting is too deep"),
                ));
            }
        }
        let ast = self.pop_group_end(concat)?;
        if expanded_ast_size(&ast, self.expanded_ast_limit) >= self.expanded_ast_limit
            || max_concat_length(&ast) >= self.max_list_len
        {
            return Err(self.error(
                *ast.span(),
                ast::ErrorKind::Unsupported("pattern is too large after expanding repetitions"),
            ));
        }
        Ok(Self::drop_repeated_word_boundaries(ast))
    }

    fn parse(&mut self, tb: &mut TB<'s>) -> Result<NodeId> {
        let ast = self.parse_inner()?;
        if let Err(span) = ensure_lookbehind_at_start(&ast, true) {
            return Err(self.error(
                span,
                ast::ErrorKind::Unsupported(
                    "lookbehind is only supported at the start of the pattern or alternative",
                ),
            ));
        }
        self.ast_to_node_id(&ast, &mut None, tb)
    }

    fn parse_with_skeleton(&mut self, tb: &mut TB<'s>) -> Result<(NodeId, Option<Skeleton>)> {
        let ast = self.parse_inner()?;
        if let Err(span) = ensure_lookbehind_at_start(&ast, true) {
            return Err(self.error(
                span,
                ast::ErrorKind::Unsupported(
                    "lookbehind is only supported at the start of the pattern or alternative",
                ),
            ));
        }
        let saved_dot_all = self.dot_all.get();
        let saved_uni = self.uni.get();
        let saved_multiline = self.multiline.get();
        let node = self.ast_to_node_id(&ast, &mut None, tb)?;
        let sk = if self.ast_has_capture(&ast) {
            self.dot_all.set(saved_dot_all);
            self.uni.set(saved_uni);
            self.multiline.set(saved_multiline);
            let mut nodes = Vec::new();
            let root = self.ast_to_sk(&ast, &mut None, tb, &mut nodes)?;
            Some(Skeleton { nodes, root })
        } else {
            None
        };
        Ok((node, sk))
    }

    fn run_rank(ast: &Ast) -> Option<u8> {
        match ast {
            Ast::Assertion(a) => match a.kind {
                ast::AssertionKind::WordBoundary => Some(0),
                ast::AssertionKind::NotWordBoundary => Some(1),
                ast::AssertionKind::EndText => Some(2),
                _ => None,
            },
            _ => None,
        }
    }

    fn flush_run(run: &mut Vec<(u8, Ast)>, out: &mut Vec<Ast>) {
        run.sort_by_key(|(rank, _)| *rank);
        run.dedup_by_key(|(rank, _)| *rank);
        out.extend(run.drain(..).map(|(_, ast)| ast));
    }

    fn is_plain_group(g: &ast::Group) -> bool {
        matches!(&g.kind, ast::GroupKind::NonCapturing(f) if f.items.is_empty())
    }

    fn is_plain_boundary(ast: &Ast) -> bool {
        match ast {
            Ast::Group(g) => Self::is_plain_group(g) && Self::is_plain_boundary(&g.ast),
            _ => Self::is_word_boundary(ast),
        }
    }

    fn unwrap_plain_group(ast: Ast) -> Ast {
        match ast {
            Ast::Group(g) if Self::is_plain_group(&g) => Self::unwrap_plain_group(*g.ast),
            other => other,
        }
    }

    fn is_word_boundary(ast: &Ast) -> bool {
        matches!(ast, Ast::Assertion(a) if a.kind == ast::AssertionKind::WordBoundary || a.kind == ast::AssertionKind::NotWordBoundary)
    }

    fn drop_repeated_word_boundaries(ast: Ast) -> Ast {
        match ast {
            Ast::Repetition(mut r) => {
                r.ast = Box::new(Self::drop_repeated_word_boundaries(*r.ast));
                if Self::rep_lo(&r.op.kind) >= 1 && Self::is_plain_boundary(&r.ast) {
                    Self::unwrap_plain_group(*r.ast)
                } else {
                    Ast::Repetition(r)
                }
            }
            Ast::Concat(mut c) => {
                let mut kept: Vec<Ast> = Vec::with_capacity(c.asts.len());
                let mut run: Vec<(u8, Ast)> = Vec::new();
                for child in std::mem::take(&mut c.asts) {
                    let child = Self::drop_repeated_word_boundaries(child);
                    let child = if Self::is_plain_boundary(&child) {
                        Self::unwrap_plain_group(child)
                    } else {
                        child
                    };
                    match Self::run_rank(&child) {
                        Some(rank) => run.push((rank, child)),
                        None => {
                            Self::flush_run(&mut run, &mut kept);
                            kept.push(child);
                        }
                    }
                }
                Self::flush_run(&mut run, &mut kept);
                c.asts = kept;
                c.into_ast()
            }
            Ast::Union(mut a) => {
                a.asts = a
                    .asts
                    .into_iter()
                    .map(Self::drop_repeated_word_boundaries)
                    .collect();
                Ast::Union(a)
            }
            Ast::Group(mut g) => {
                g.ast = Box::new(Self::drop_repeated_word_boundaries(*g.ast));
                Ast::Group(g)
            }
            Ast::Lookaround(mut l) => {
                l.ast = Box::new(Self::drop_repeated_word_boundaries(*l.ast));
                Ast::Lookaround(l)
            }
            Ast::Complement(mut c) => {
                c.ast = Box::new(Self::drop_repeated_word_boundaries(*c.ast));
                Ast::Complement(c)
            }
            other => other,
        }
    }

    fn rep_lo(kind: &ast::RepetitionKind) -> u32 {
        match kind {
            ast::RepetitionKind::ZeroOrOne | ast::RepetitionKind::ZeroOrMore => 0,
            ast::RepetitionKind::OneOrMore => 1,
            ast::RepetitionKind::Range(ast::RepetitionRange::Exactly(n)) => *n,
            ast::RepetitionKind::Range(ast::RepetitionRange::AtLeast(n)) => *n,
            ast::RepetitionKind::Range(ast::RepetitionRange::Bounded(n, _)) => *n,
        }
    }

    fn rep_hi(kind: &ast::RepetitionKind) -> u32 {
        match kind {
            ast::RepetitionKind::ZeroOrOne => 1,
            ast::RepetitionKind::ZeroOrMore | ast::RepetitionKind::OneOrMore => u32::MAX,
            ast::RepetitionKind::Range(ast::RepetitionRange::Exactly(n)) => *n,
            ast::RepetitionKind::Range(ast::RepetitionRange::AtLeast(_)) => u32::MAX,
            ast::RepetitionKind::Range(ast::RepetitionRange::Bounded(_, m)) => *m,
        }
    }

    fn ast_ambiguous_body(ast: &Ast) -> bool {
        match ast {
            Ast::Union(_) | Ast::Concat(_) | Ast::Repetition(_) => true,
            Ast::Group(g) => Self::ast_ambiguous_body(&g.ast),
            _ => false,
        }
    }

    fn ast_needs_repeat_model(ast: &Ast) -> bool {
        match ast {
            Ast::Repetition(r) => {
                (Self::rep_hi(&r.op.kind) >= 2 && Self::ast_ambiguous_body(&r.ast))
                    || Self::ast_needs_repeat_model(&r.ast)
            }
            Ast::Group(g) => Self::ast_needs_repeat_model(&g.ast),
            Ast::Union(a) => a.asts.iter().any(Self::ast_needs_repeat_model),
            Ast::Concat(c) => c.asts.iter().any(Self::ast_needs_repeat_model),
            Ast::Intersection(x) => x.asts.iter().any(Self::ast_needs_repeat_model),
            _ => false,
        }
    }

    fn ast_has_capture(&self, ast: &Ast) -> bool {
        match ast {
            Ast::Group(g) => {
                let cap = match g.kind {
                    ast::GroupKind::CaptureName { .. } | ast::GroupKind::CaptureAnonymous(_) => {
                        true
                    }
                    ast::GroupKind::CaptureIndex(_) => self.parser().implicit_captures,
                    _ => false,
                };
                cap || self.ast_has_capture(&g.ast)
            }
            Ast::Union(a) => a.asts.iter().any(|x| self.ast_has_capture(x)),
            Ast::Concat(c) => c.asts.iter().any(|x| self.ast_has_capture(x)),
            Ast::Intersection(x) => x.asts.iter().any(|a| self.ast_has_capture(a)),
            Ast::Complement(x) => self.ast_has_capture(&x.ast),
            Ast::Repetition(r) => self.ast_has_capture(&r.ast),
            Ast::Lookaround(l) => self.ast_has_capture(&l.ast),
            _ => false,
        }
    }

    fn ast_contains_lookaround(&self, ast: &Ast) -> bool {
        match ast {
            Ast::Lookaround(_) => true,
            Ast::Group(g) => self.ast_contains_lookaround(&g.ast),
            Ast::Union(a) => a.asts.iter().any(|x| self.ast_contains_lookaround(x)),
            Ast::Concat(c) => c.asts.iter().any(|x| self.ast_contains_lookaround(x)),
            Ast::Intersection(x) => x.asts.iter().any(|a| self.ast_contains_lookaround(a)),
            Ast::Complement(x) => self.ast_contains_lookaround(&x.ast),
            Ast::Repetition(r) => self.ast_contains_lookaround(&r.ast),
            _ => false,
        }
    }

    fn sk_leaf(
        &mut self,
        ast: &Ast,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
        out: &mut Vec<(SkNode, NodeId)>,
    ) -> Result<u32> {
        let node = self.ast_to_node_id(ast, translator, tb)?;
        out.push((SkNode::Leaf, node));
        Ok(out.len() as u32 - 1)
    }

    fn ast_to_sk(
        &mut self,
        ast: &Ast,
        translator: &mut Option<Translator>,
        tb: &mut TB<'s>,
        out: &mut Vec<(SkNode, NodeId)>,
    ) -> Result<u32> {
        if !self.ast_has_capture(ast) && !Self::ast_needs_repeat_model(ast) {
            return self.sk_leaf(ast, translator, tb, out);
        }
        match ast {
            Ast::Group(g) => {
                if let ast::GroupKind::NonCapturing(ref flags) = g.kind {
                    if !flags.items.is_empty() {
                        let mut translator_builder = self.default_translator_builder();
                        if let Some(state) = flags.flag_state(ast::Flag::CaseInsensitive) {
                            translator_builder.case_insensitive(state);
                        }
                        if let Some(state) = flags.flag_state(ast::Flag::Unicode) {
                            translator_builder.unicode(state);
                        }
                        let saved_dot_all = self.dot_all.get();
                        let saved_uni = self.uni.get();
                        if let Some(state) = flags.flag_state(ast::Flag::DotMatchesNewLine) {
                            self.dot_all.set(state);
                        }
                        if let Some(state) = flags.flag_state(ast::Flag::Unicode) {
                            self.uni.set(if state { Uni::Full } else { Uni::Ascii });
                        }
                        let saved_multiline = self.multiline.get();
                        if let Some(state) = flags.flag_state(ast::Flag::MultiLine) {
                            self.multiline.set(state);
                        }
                        let mut scoped = Some(translator_builder.build());
                        let result = self.ast_to_sk(&g.ast, &mut scoped, tb, out);
                        self.dot_all.set(saved_dot_all);
                        self.uni.set(saved_uni);
                        self.multiline.set(saved_multiline);
                        return result;
                    }
                }
                let captures = match g.kind {
                    ast::GroupKind::CaptureName { .. } | ast::GroupKind::CaptureAnonymous(_) => {
                        true
                    }
                    ast::GroupKind::CaptureIndex(_) => self.parser().implicit_captures,
                    _ => false,
                };
                if captures && self.parser().lookaround_depth.get() > 0 {
                    return Err(self.error(g.span, ast::ErrorKind::CaptureGroupInLookaround));
                }
                let saved_dot_all = self.dot_all.get();
                let saved_uni = self.uni.get();
                let saved_multiline = self.multiline.get();
                let mut scoped = translator.clone();
                let child = self.ast_to_sk(&g.ast, &mut scoped, tb, out);
                self.dot_all.set(saved_dot_all);
                self.uni.set(saved_uni);
                self.multiline.set(saved_multiline);
                let child = child?;
                if captures {
                    let index = g.capture_index_or_plain().unwrap();
                    let body = out[child as usize].1;
                    let open = tb.mk_tag(2 * index);
                    let close = tb.mk_tag(2 * index + 1);
                    let wrapped = tb.mk_concat(open, body);
                    let node = tb.mk_concat(wrapped, close);
                    out.push((SkNode::Group(index, child), node));
                    Ok(out.len() as u32 - 1)
                } else {
                    Ok(child)
                }
            }
            Ast::Union(a) => {
                let mut children = Vec::with_capacity(a.asts.len());
                for x in &a.asts {
                    let c = self.ast_to_sk(x, translator, tb, out)?;
                    let spliced = match &out[c as usize].0 {
                        SkNode::Union(inner) => Some(inner.clone()),
                        _ => None,
                    };
                    match spliced {
                        Some(inner) => children.extend(inner),
                        None => children.push(c),
                    }
                }
                let node = tb.mk_unions(children.iter().map(|&c| out[c as usize].1));
                out.push((SkNode::Union(children), node));
                Ok(out.len() as u32 - 1)
            }
            Ast::Intersection(x) => {
                let mut children = Vec::with_capacity(x.asts.len());
                for a in &x.asts {
                    children.push(self.ast_to_sk(a, translator, tb, out)?);
                }
                let node = tb.mk_inters(children.iter().map(|&c| out[c as usize].1));
                out.push((SkNode::Inter(children), node));
                Ok(out.len() as u32 - 1)
            }
            Ast::Concat(c) => {
                let mut concat_translator: Option<Translator> = None;
                let mut children: Vec<u32> = Vec::new();
                let mut i = 0;
                while i < c.asts.len() {
                    let element = &c.asts[i];
                    match element {
                        Ast::Flags(f) => {
                            if f.flags.flag_state(ast::Flag::SwapGreed).is_some() {
                                return Err(self.error(
                                    f.span,
                                    ast::ErrorKind::Unsupported(
                                        "the swap-greed flag `(?U)` is not supported",
                                    ),
                                ));
                            }
                            let mut translator_builder = self.default_translator_builder();
                            if let Some(state) = f.flags.flag_state(ast::Flag::CaseInsensitive) {
                                translator_builder.case_insensitive(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                                translator_builder.unicode(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::DotMatchesNewLine) {
                                self.dot_all.set(state);
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::Unicode) {
                                self.uni.set(if state { Uni::Full } else { Uni::Ascii });
                            }
                            if let Some(state) = f.flags.flag_state(ast::Flag::MultiLine) {
                                self.multiline.set(state);
                            }
                            concat_translator = Some(translator_builder.build());
                            *translator = concat_translator.clone();
                            i += 1;
                            continue;
                        }
                        Ast::Assertion(a)
                            if a.kind == ast::AssertionKind::WordBoundary
                                || a.kind == ast::AssertionKind::NotWordBoundary =>
                        {
                            let negated = a.kind == ast::AssertionKind::NotWordBoundary;
                            let nodes: Vec<NodeId> =
                                children.iter().map(|&c| out[c as usize].1).collect();
                            if let Some((k, left)) = Self::non_nullable_suffix(tb, &nodes) {
                                if let Some(br) = self.absorb_word_boundary_into_left(
                                    &c.asts, i, left, translator, tb, negated,
                                )? {
                                    let sk = Self::absorbed_sk(tb, out, &children[k..], left, &br);
                                    children.truncate(k);
                                    children.push(sk);
                                    i += 1;
                                    continue;
                                }
                            }
                            let (node, next) = self.rewrite_word_boundary_in_concat(
                                &c.asts, i, translator, tb, negated,
                            )?;
                            out.push((SkNode::Leaf, node));
                            children.push(out.len() as u32 - 1);
                            i = next;
                            continue;
                        }
                        _ => {}
                    }
                    let child = match concat_translator {
                        Some(_) => self.ast_to_sk(element, &mut concat_translator, tb, out)?,
                        None => self.ast_to_sk(element, translator, tb, out)?,
                    };
                    children.push(child);
                    i += 1;
                }
                let node = tb.mk_concats(children.iter().map(|&c| out[c as usize].1));
                out.push((SkNode::Concat(children), node));
                Ok(out.len() as u32 - 1)
            }
            Ast::Repetition(r) => {
                let one = matches!(
                    r.op.kind,
                    RepetitionKind::Range(ast::RepetitionRange::Exactly(1))
                        | RepetitionKind::Range(ast::RepetitionRange::Bounded(1, 1))
                );
                if one {
                    return self.ast_to_sk(&r.ast, translator, tb, out);
                }
                let opt = matches!(
                    r.op.kind,
                    RepetitionKind::ZeroOrOne
                        | RepetitionKind::Range(ast::RepetitionRange::Bounded(0, 1))
                );
                if opt {
                    let child = self.ast_to_sk(&r.ast, translator, tb, out)?;
                    let node = tb.mk_union(NodeId::EPS, out[child as usize].1);
                    out.push((SkNode::Optional(child), node));
                    return Ok(out.len() as u32 - 1);
                }
                let hi = Self::rep_hi(&r.op.kind);
                if hi >= 2 && Self::ast_ambiguous_body(&r.ast) {
                    let node = self.ast_to_node_id(ast, translator, tb)?;
                    let child = self.ast_to_sk(&r.ast, translator, tb, out)?;
                    let lo = Self::rep_lo(&r.op.kind);
                    out.push((SkNode::Repeat(child, lo, hi), node));
                    return Ok(out.len() as u32 - 1);
                }
                self.sk_leaf(ast, translator, tb, out)
            }
            _ => self.sk_leaf(ast, translator, tb, out),
        }
    }

    #[inline(never)]
    fn parse_uncounted_repetition(
        &self,
        mut concat: ast::Concat,
        kind: ast::RepetitionKind,
    ) -> Result<ast::Concat> {
        // assert!(self.char() == '?' || self.char() == '*' || self.char() == '+');
        let op_start = self.pos();
        let ast = match concat.asts.pop() {
            Some(ast) => ast,
            None => return Err(self.error(self.span(), ast::ErrorKind::RepetitionMissing)),
        };
        match ast {
            Ast::Empty(_) | Ast::Flags(_) => {
                return Err(self.error(self.span(), ast::ErrorKind::RepetitionMissing))
            }
            _ => {}
        }
        if self.bump() && self.char() == '?' {
            return Err(self.error(
                Span::new(op_start, self.pos()),
                ast::ErrorKind::UnsupportedLazyQuantifier,
            ));
        }
        concat.asts.push(Ast::repetition(ast::Repetition {
            span: ast.span().with_end(self.pos()),
            op: ast::RepetitionOp {
                span: Span::new(op_start, self.pos()),
                kind,
            },
            greedy: true,
            ast: Box::new(ast),
        }));
        Ok(concat)
    }

    #[inline(never)]
    fn parse_counted_repetition(&self, mut concat: ast::Concat) -> Result<ast::Concat> {
        assert!(self.char() == '{');
        let start = self.pos();
        let ast = match concat.asts.pop() {
            Some(ast) => ast,
            None => return Err(self.error(self.span(), ast::ErrorKind::RepetitionMissing)),
        };
        match ast {
            Ast::Empty(_) | Ast::Flags(_) => {
                return Err(self.error(self.span(), ast::ErrorKind::RepetitionMissing))
            }
            _ => {}
        }
        if !self.bump_and_bump_space() {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::RepetitionCountUnclosed,
            ));
        }
        let count_start = specialize_err(
            self.parse_decimal(),
            ast::ErrorKind::DecimalEmpty,
            ast::ErrorKind::RepetitionCountDecimalEmpty,
        );
        if self.is_eof() {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::RepetitionCountUnclosed,
            ));
        }
        let range = if self.char() == ',' {
            if !self.bump_and_bump_space() {
                return Err(self.error(
                    Span::new(start, self.pos()),
                    ast::ErrorKind::RepetitionCountUnclosed,
                ));
            }
            if self.char() != '}' {
                let count_start = match count_start {
                    Ok(c) => c,
                    Err(err) if err.kind == ast::ErrorKind::RepetitionCountDecimalEmpty => {
                        if self.parser().empty_min_range {
                            0
                        } else {
                            return Err(err);
                        }
                    }
                    err => err?,
                };
                let count_end = specialize_err(
                    self.parse_decimal(),
                    ast::ErrorKind::DecimalEmpty,
                    ast::ErrorKind::RepetitionCountDecimalEmpty,
                )?;
                ast::RepetitionRange::Bounded(count_start, count_end)
            } else {
                ast::RepetitionRange::AtLeast(count_start?)
            }
        } else {
            ast::RepetitionRange::Exactly(count_start?)
        };

        if self.is_eof() || self.char() != '}' {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::RepetitionCountUnclosed,
            ));
        }

        if self.bump_and_bump_space() && self.char() == '?' {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::UnsupportedLazyQuantifier,
            ));
        }

        let op_span = Span::new(start, self.pos());
        if !range.is_valid() {
            return Err(self.error(op_span, ast::ErrorKind::RepetitionCountInvalid));
        }

        let over_limit = match &range {
            ast::RepetitionRange::Exactly(n) => *n > self.max_repeat,
            ast::RepetitionRange::AtLeast(n) => *n > self.max_repeat,
            ast::RepetitionRange::Bounded(n, m) => *n > self.max_repeat || *m > self.max_repeat,
        };
        if over_limit {
            return Err(self.error(
                op_span,
                ast::ErrorKind::Unsupported("repetition count is too large"),
            ));
        }
        concat.asts.push(Ast::repetition(ast::Repetition {
            span: ast.span().with_end(self.pos()),
            op: ast::RepetitionOp {
                span: op_span,
                kind: ast::RepetitionKind::Range(range),
            },
            greedy: true,
            ast: Box::new(ast),
        }));
        Ok(concat)
    }

    #[inline(never)]
    fn parse_group(&self) -> Result<Either<ast::SetFlags, ast::Group>> {
        assert_eq!(self.char(), '(');
        let open_span = self.span_char();
        self.bump();
        self.bump_space();
        if let Some((ahead, pos)) = self.is_lookaround_prefix() {
            let kind = match (pos, ahead) {
                (true, true) => LookaroundKind::PositiveLookahead,
                (true, false) => LookaroundKind::PositiveLookbehind,
                (false, true) => LookaroundKind::NegativeLookahead,
                (false, false) => LookaroundKind::NegativeLookbehind,
            };
            return Ok(Either::Right(ast::Group {
                span: open_span,
                kind: ast::GroupKind::Lookaround(kind),
                ast: Box::new(Ast::empty(self.span())),
            }));
        }
        let inner_span = self.span();
        let mut starts_with_p = true;
        if self.bump_if("?P<") || {
            starts_with_p = false;
            self.bump_if("?<")
        } {
            let capture_index = self.next_capture_index(open_span)?;
            let name = self.parse_capture_name(capture_index)?;
            Ok(Either::Right(ast::Group {
                span: open_span,
                kind: ast::GroupKind::CaptureName {
                    starts_with_p,
                    name,
                },
                ast: Box::new(Ast::empty(self.span())),
            }))
        } else if self.bump_if("??") {
            let capture_index = self.next_capture_index(open_span)?;
            Ok(Either::Right(ast::Group {
                span: open_span,
                kind: ast::GroupKind::CaptureAnonymous(capture_index),
                ast: Box::new(Ast::empty(self.span())),
            }))
        } else if self.bump_if("?") {
            if self.is_eof() {
                return Err(self.error(open_span, ast::ErrorKind::GroupUnclosed));
            }
            let flags = self.parse_flags()?;
            let char_end = self.char();
            self.bump();
            if char_end == ')' {
                // We don't allow empty flags, e.g., `(?)`. We instead
                // interpret it as a repetition operator missing its argument.
                if flags.items.is_empty() {
                    return Err(self.error(inner_span, ast::ErrorKind::RepetitionMissing));
                }
                Ok(Either::Left(ast::SetFlags {
                    span: Span {
                        end: self.pos(),
                        ..open_span
                    },
                    flags,
                }))
            } else {
                assert_eq!(char_end, ':');
                Ok(Either::Right(ast::Group {
                    span: open_span,
                    kind: ast::GroupKind::NonCapturing(flags),
                    ast: Box::new(Ast::empty(self.span())),
                }))
            }
        } else {
            let capture_index = if self.parser().implicit_captures {
                self.next_capture_index(open_span)?
            } else {
                0
            };
            Ok(Either::Right(ast::Group {
                span: open_span,
                kind: ast::GroupKind::CaptureIndex(capture_index),
                ast: Box::new(Ast::empty(self.span())),
            }))
        }
    }

    #[inline(never)]
    fn parse_capture_name(&self, capture_index: u32) -> Result<ast::CaptureName> {
        if self.is_eof() {
            return Err(self.error(self.span(), ast::ErrorKind::GroupNameUnexpectedEof));
        }
        let start = self.pos();
        loop {
            if self.char() == '>' {
                break;
            }
            if !is_capture_char(self.char(), self.pos() == start) {
                return Err(self.error(self.span_char(), ast::ErrorKind::GroupNameInvalid));
            }
            if !self.bump() {
                break;
            }
        }
        let end = self.pos();
        if self.is_eof() {
            return Err(self.error(self.span(), ast::ErrorKind::GroupNameUnexpectedEof));
        }
        assert_eq!(self.char(), '>');
        self.bump();
        let name = &self.pattern()[start.offset..end.offset];
        if name.is_empty() {
            return Err(self.error(Span::new(start, start), ast::ErrorKind::GroupNameEmpty));
        }
        let capname = ast::CaptureName {
            span: Span::new(start, end),
            name: name.to_string(),
            index: capture_index,
        };
        self.add_capture_name(&capname)?;
        Ok(capname)
    }

    #[inline(never)]
    fn parse_flags(&self) -> Result<ast::Flags> {
        let mut flags = ast::Flags {
            span: self.span(),
            items: vec![],
        };
        let mut last_was_negation = None;
        while self.char() != ':' && self.char() != ')' {
            if self.char() == '-' {
                last_was_negation = Some(self.span_char());
                let item = ast::FlagsItem {
                    span: self.span_char(),
                    kind: ast::FlagsItemKind::Negation,
                };
                if let Some(i) = flags.add_item(item) {
                    return Err(self.error(
                        self.span_char(),
                        ast::ErrorKind::FlagRepeatedNegation {
                            original: flags.items[i].span,
                        },
                    ));
                }
            } else {
                last_was_negation = None;
                let item = ast::FlagsItem {
                    span: self.span_char(),
                    kind: ast::FlagsItemKind::Flag(self.parse_flag()?),
                };
                if let Some(i) = flags.add_item(item) {
                    return Err(self.error(
                        self.span_char(),
                        ast::ErrorKind::FlagDuplicate {
                            original: flags.items[i].span,
                        },
                    ));
                }
            }
            if !self.bump() {
                return Err(self.error(self.span(), ast::ErrorKind::FlagUnexpectedEof));
            }
        }
        if let Some(span) = last_was_negation {
            return Err(self.error(span, ast::ErrorKind::FlagDanglingNegation));
        }
        flags.span.end = self.pos();
        Ok(flags)
    }

    #[inline(never)]
    fn parse_flag(&self) -> Result<ast::Flag> {
        match self.char() {
            'i' => Ok(ast::Flag::CaseInsensitive),
            'm' => Ok(ast::Flag::MultiLine),
            's' => Ok(ast::Flag::DotMatchesNewLine),
            'U' => Ok(ast::Flag::SwapGreed),
            'u' => Ok(ast::Flag::Unicode),
            'R' => Ok(ast::Flag::CRLF),
            'x' => Ok(ast::Flag::IgnoreWhitespace),
            _ => Err(self.error(self.span_char(), ast::ErrorKind::FlagUnrecognized)),
        }
    }

    fn parse_primitive(&self) -> Result<Primitive> {
        match self.char() {
            '\\' => self.parse_escape(),
            '_' => {
                let ast = Primitive::Top(self.span_char());
                self.bump();
                Ok(ast)
            }
            '.' => {
                let ast = Primitive::Dot(self.span_char());
                self.bump();
                Ok(ast)
            }
            '^' => {
                let ast = Primitive::Assertion(ast::Assertion {
                    span: self.span_char(),
                    kind: ast::AssertionKind::StartLine,
                });
                self.bump();
                Ok(ast)
            }
            '$' => {
                let ast = Primitive::Assertion(ast::Assertion {
                    span: self.span_char(),
                    kind: ast::AssertionKind::EndLine,
                });
                self.bump();
                Ok(ast)
            }
            c => {
                let ast = Primitive::Literal(Literal {
                    span: self.span_char(),
                    kind: LiteralKind::Verbatim,
                    c,
                });
                self.bump();
                Ok(ast)
            }
        }
    }

    #[inline(never)]
    fn parse_escape(&self) -> Result<Primitive> {
        assert_eq!(self.char(), '\\');
        let start = self.pos();
        if !self.bump() {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::EscapeUnexpectedEof,
            ));
        }
        let c = self.char();
        // Put some of the more complicated routines into helpers.
        match c {
            '0'..='9' => {
                if !self.parser().octal {
                    return Err(self.error(
                        Span::new(start, self.span_char().end),
                        ast::ErrorKind::UnsupportedBackreference,
                    ));
                }
                let mut lit = self.parse_octal();
                lit.span.start = start;
                return Ok(Primitive::Literal(lit));
            }
            'x' | 'u' | 'U' => {
                let mut lit = self.parse_hex()?;
                lit.span.start = start;
                return Ok(Primitive::Literal(lit));
            }
            'p' | 'P' => {
                let mut cls = self.parse_unicode_class()?;
                cls.span.start = start;
                return Ok(Primitive::Unicode(cls));
            }
            'd' | 's' | 'w' | 'D' | 'S' | 'W' => {
                let mut cls = self.parse_perl_class();
                cls.span.start = start;
                return Ok(Primitive::Perl(cls));
            }
            _ => {}
        }

        // Handle all of the one letter sequences inline.
        self.bump();
        let span = Span::new(start, self.pos());
        if is_meta_character(c) {
            return Ok(Primitive::Literal(Literal {
                span,
                kind: LiteralKind::Meta,
                c,
            }));
        }
        if is_escapeable_character(c) {
            return Ok(Primitive::Literal(Literal {
                span,
                kind: LiteralKind::Superfluous,
                c,
            }));
        }
        let special = |kind, c| {
            Ok(Primitive::Literal(Literal {
                span,
                kind: LiteralKind::Special(kind),
                c,
            }))
        };
        match c {
            'a' => special(SpecialLiteralKind::Bell, '\x07'),
            'f' => special(SpecialLiteralKind::FormFeed, '\x0C'),
            't' => special(SpecialLiteralKind::Tab, '\t'),
            'n' => special(SpecialLiteralKind::LineFeed, '\n'),
            'r' => special(SpecialLiteralKind::CarriageReturn, '\r'),
            'v' => special(SpecialLiteralKind::VerticalTab, '\x0B'),
            'A' => Ok(Primitive::Assertion(ast::Assertion {
                span,
                kind: ast::AssertionKind::StartText,
            })),
            'z' => Ok(Primitive::Assertion(ast::Assertion {
                span,
                kind: ast::AssertionKind::EndText,
            })),
            'b' => {
                let mut wb = ast::Assertion {
                    span,
                    kind: ast::AssertionKind::WordBoundary,
                };
                // After a \b, we "try" to parse things like \b{start} for
                // special word boundary assertions.
                if !self.is_eof() && self.char() == '{' {
                    if let Some(kind) = self.maybe_parse_special_word_boundary(start)? {
                        wb.kind = kind;
                        wb.span.end = self.pos();
                    }
                }
                Ok(Primitive::Assertion(wb))
            }
            'B' => Ok(Primitive::Assertion(ast::Assertion {
                span,
                kind: ast::AssertionKind::NotWordBoundary,
            })),
            '<' => Ok(Primitive::Assertion(ast::Assertion {
                span,
                kind: ast::AssertionKind::WordBoundaryStartAngle,
            })),
            '>' => Ok(Primitive::Assertion(ast::Assertion {
                span,
                kind: ast::AssertionKind::WordBoundaryEndAngle,
            })),
            _ => Err(self.error(span, ast::ErrorKind::EscapeUnrecognized)),
        }
    }

    fn maybe_parse_special_word_boundary(
        &self,
        wb_start: Position,
    ) -> Result<Option<ast::AssertionKind>> {
        assert_eq!(self.char(), '{');

        let is_valid_char = |c| matches!(c, 'A'..='Z' | 'a'..='z' | '-');
        let start = self.pos();
        if !self.bump_and_bump_space() {
            return Err(self.error(
                Span::new(wb_start, self.pos()),
                ast::ErrorKind::SpecialWordOrRepetitionUnexpectedEof,
            ));
        }
        let start_contents = self.pos();
        if !is_valid_char(self.char()) {
            self.parser().pos.set(start);
            return Ok(None);
        }

        // Now collect up our chars until we see a '}'.
        let mut scratch = self.parser().scratch.borrow_mut();
        scratch.clear();
        while !self.is_eof() && is_valid_char(self.char()) {
            scratch.push(self.char());
            self.bump_and_bump_space();
        }
        if self.is_eof() || self.char() != '}' {
            return Err(self.error(
                Span::new(start, self.pos()),
                ast::ErrorKind::SpecialWordBoundaryUnclosed,
            ));
        }
        let end = self.pos();
        self.bump();
        let kind = match scratch.as_str() {
            "start" => ast::AssertionKind::WordBoundaryStart,
            "end" => ast::AssertionKind::WordBoundaryEnd,
            "start-half" => ast::AssertionKind::WordBoundaryStartHalf,
            "end-half" => ast::AssertionKind::WordBoundaryEndHalf,
            _ => {
                return Err(self.error(
                    Span::new(start_contents, end),
                    ast::ErrorKind::SpecialWordBoundaryUnrecognized,
                ))
            }
        };
        Ok(Some(kind))
    }

    #[inline(never)]
    fn parse_octal(&self) -> Literal {
        assert!(self.parser().octal);
        assert!('0' <= self.char() && self.char() <= '7');
        let start = self.pos();
        // Parse up to two more digits.
        while self.bump()
            && '0' <= self.char()
            && self.char() <= '7'
            && self.pos().offset - start.offset <= 2
        {}
        let end = self.pos();
        let octal = &self.pattern()[start.offset..end.offset];
        // Parsing the octal should never fail since the above guarantees a
        // valid number.
        let codepoint = u32::from_str_radix(octal, 8).expect("valid octal number");
        // The max value for 3 digit octal is 0777 = 511 and [0, 511] has no
        // invalid Unicode scalar values.
        let c = char::from_u32(codepoint).expect("Unicode scalar value");
        Literal {
            span: Span::new(start, end),
            kind: LiteralKind::Octal,
            c,
        }
    }

    #[inline(never)]
    fn parse_hex(&self) -> Result<Literal> {
        assert!(self.char() == 'x' || self.char() == 'u' || self.char() == 'U');

        let hex_kind = match self.char() {
            'x' => HexLiteralKind::X,
            'u' => HexLiteralKind::UnicodeShort,
            _ => HexLiteralKind::UnicodeLong,
        };
        if !self.bump_and_bump_space() {
            return Err(self.error(self.span(), ast::ErrorKind::EscapeUnexpectedEof));
        }
        if self.char() == '{' {
            self.parse_hex_brace(hex_kind)
        } else {
            self.parse_hex_digits(hex_kind)
        }
    }

    #[inline(never)]
    fn parse_hex_digits(&self, kind: HexLiteralKind) -> Result<Literal> {
        let mut scratch = self.parser().scratch.borrow_mut();
        scratch.clear();

        let start = self.pos();
        for i in 0..kind.digits() {
            if i > 0 && !self.bump_and_bump_space() {
                return Err(self.error(self.span(), ast::ErrorKind::EscapeUnexpectedEof));
            }
            if !is_hex(self.char()) {
                return Err(self.error(self.span_char(), ast::ErrorKind::EscapeHexInvalidDigit));
            }
            scratch.push(self.char());
        }
        self.bump_and_bump_space();
        let end = self.pos();
        let hex = scratch.as_str();
        match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
            None => Err(self.error(Span::new(start, end), ast::ErrorKind::EscapeHexInvalid)),
            Some(c) => Ok(Literal {
                span: Span::new(start, end),
                kind: LiteralKind::HexFixed(kind),
                c,
            }),
        }
    }

    #[inline(never)]
    fn parse_hex_brace(&self, kind: HexLiteralKind) -> Result<Literal> {
        let mut scratch = self.parser().scratch.borrow_mut();
        scratch.clear();

        let brace_pos = self.pos();
        let start = self.span_char().end;
        while self.bump_and_bump_space() && self.char() != '}' {
            if !is_hex(self.char()) {
                return Err(self.error(self.span_char(), ast::ErrorKind::EscapeHexInvalidDigit));
            }
            scratch.push(self.char());
        }
        if self.is_eof() {
            return Err(self.error(
                Span::new(brace_pos, self.pos()),
                ast::ErrorKind::EscapeUnexpectedEof,
            ));
        }
        let end = self.pos();
        let hex = scratch.as_str();
        assert_eq!(self.char(), '}');
        self.bump_and_bump_space();

        if hex.is_empty() {
            return Err(self.error(
                Span::new(brace_pos, self.pos()),
                ast::ErrorKind::EscapeHexEmpty,
            ));
        }
        match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
            None => Err(self.error(Span::new(start, end), ast::ErrorKind::EscapeHexInvalid)),
            Some(c) => Ok(Literal {
                span: Span::new(start, self.pos()),
                kind: LiteralKind::HexBrace(kind),
                c,
            }),
        }
    }

    fn parse_decimal(&self) -> Result<u32> {
        let mut scratch = self.parser().scratch.borrow_mut();
        scratch.clear();

        while !self.is_eof() && self.char().is_whitespace() {
            self.bump();
        }
        let start = self.pos();
        while !self.is_eof() && '0' <= self.char() && self.char() <= '9' {
            scratch.push(self.char());
            self.bump_and_bump_space();
        }
        let span = Span::new(start, self.pos());
        while !self.is_eof() && self.char().is_whitespace() {
            self.bump_and_bump_space();
        }
        let digits = scratch.as_str();
        if digits.is_empty() {
            return Err(self.error(span, ast::ErrorKind::DecimalEmpty));
        }
        match digits.parse::<u32>().ok() {
            Some(n) => Ok(n),
            None => Err(self.error(span, ast::ErrorKind::DecimalInvalid)),
        }
    }

    #[inline(never)]
    fn parse_set_class(&self) -> Result<ClassBracketed> {
        assert_eq!(self.char(), '[');

        let mut union = ClassSetUnion {
            span: self.span(),
            items: vec![],
        };
        loop {
            self.bump_space();
            if self.is_eof() {
                return Err(self.unclosed_class_error());
            }
            match self.char() {
                '[' => {
                    if !self.parser().stack_class.borrow().is_empty() {
                        if let Some(cls) = self.maybe_parse_ascii_class() {
                            union.push(ClassSetItem::Ascii(cls));
                            continue;
                        }
                    }
                    union = self.push_class_open(union)?;
                }
                ']' => match self.pop_class(union)? {
                    Either::Left(nested_union) => {
                        union = nested_union;
                    }
                    Either::Right(class) => return Ok(class),
                },
                '&' if self.peek() == Some('&') => {
                    assert!(self.bump_if("&&"));
                    union = self.push_class_op(ClassSetBinaryOpKind::Intersection, union);
                }
                '-' if self.peek() == Some('-') => {
                    assert!(self.bump_if("--"));
                    union = self.push_class_op(ClassSetBinaryOpKind::Difference, union);
                }
                '~' if self.peek() == Some('~') => {
                    assert!(self.bump_if("~~"));
                    union = self.push_class_op(ClassSetBinaryOpKind::SymmetricDifference, union);
                }
                _ => {
                    union.push(self.parse_set_class_range()?);
                }
            }
        }
    }

    #[inline(never)]
    fn parse_set_class_range(&self) -> Result<ClassSetItem> {
        let prim1 = self.parse_set_class_item()?;
        self.bump_space();
        if self.is_eof() {
            return Err(self.unclosed_class_error());
        }
        if self.char() != '-' || self.peek_space() == Some(']') || self.peek_space() == Some('-') {
            return prim1.into_class_set_item(self);
        }
        if !self.bump_and_bump_space() {
            return Err(self.unclosed_class_error());
        }
        let prim2 = self.parse_set_class_item()?;
        let range = ClassSetRange {
            span: Span::new(prim1.span().start, prim2.span().end),
            start: prim1.into_class_literal(self)?,
            end: prim2.into_class_literal(self)?,
        };
        if !range.is_valid() {
            return Err(self.error(range.span, ast::ErrorKind::ClassRangeInvalid));
        }
        Ok(ClassSetItem::Range(range))
    }

    #[inline(never)]
    fn parse_set_class_item(&self) -> Result<Primitive> {
        if self.char() == '\\' {
            self.parse_escape()
        } else {
            let x = Primitive::Literal(Literal {
                span: self.span_char(),
                kind: LiteralKind::Verbatim,
                c: self.char(),
            });
            self.bump();
            Ok(x)
        }
    }

    #[inline(never)]
    fn parse_set_class_open(&self) -> Result<(ClassBracketed, ClassSetUnion)> {
        assert_eq!(self.char(), '[');
        let start = self.pos();
        if !self.bump_and_bump_space() {
            return Err(self.error(Span::new(start, self.pos()), ast::ErrorKind::ClassUnclosed));
        }

        let negated = if self.char() != '^' {
            false
        } else {
            if !self.bump_and_bump_space() {
                return Err(self.error(Span::new(start, self.pos()), ast::ErrorKind::ClassUnclosed));
            }
            true
        };
        // Accept any number of `-` as literal `-`.
        let mut union = ClassSetUnion {
            span: self.span(),
            items: vec![],
        };
        while self.char() == '-' {
            union.push(ClassSetItem::Literal(Literal {
                span: self.span_char(),
                kind: LiteralKind::Verbatim,
                c: '-',
            }));
            if !self.bump_and_bump_space() {
                return Err(self.error(Span::new(start, start), ast::ErrorKind::ClassUnclosed));
            }
        }
        // If `]` is the *first* char in a set, then interpret it as a literal
        // `]`. That is, an empty class is impossible to write.
        if union.items.is_empty() && self.char() == ']' {
            union.push(ClassSetItem::Literal(Literal {
                span: self.span_char(),
                kind: LiteralKind::Verbatim,
                c: ']',
            }));
            if !self.bump_and_bump_space() {
                return Err(self.error(Span::new(start, self.pos()), ast::ErrorKind::ClassUnclosed));
            }
        }
        let set = ClassBracketed {
            span: Span::new(start, self.pos()),
            negated,
            kind: ClassSet::union(ClassSetUnion {
                span: Span::new(union.span.start, union.span.start),
                items: vec![],
            }),
        };
        Ok((set, union))
    }

    #[inline(never)]
    fn maybe_parse_ascii_class(&self) -> Option<ClassAscii> {
        assert_eq!(self.char(), '[');
        // If parsing fails, then we back up the parser to this starting point.
        let start = self.pos();
        let mut negated = false;
        if !self.bump() || self.char() != ':' {
            self.parser().pos.set(start);
            return None;
        }
        if !self.bump() {
            self.parser().pos.set(start);
            return None;
        }
        if self.char() == '^' {
            negated = true;
            if !self.bump() {
                self.parser().pos.set(start);
                return None;
            }
        }
        let name_start = self.offset();
        while self.char() != ':' && self.bump() {}
        if self.is_eof() {
            self.parser().pos.set(start);
            return None;
        }
        let name = &self.pattern()[name_start..self.offset()];
        if !self.bump_if(":]") {
            self.parser().pos.set(start);
            return None;
        }
        let kind = match regex_syntax::ast::ClassAsciiKind::from_name(name) {
            Some(kind) => kind,
            None => {
                self.parser().pos.set(start);
                return None;
            }
        };
        Some(ClassAscii {
            span: Span::new(start, self.pos()),
            kind,
            negated,
        })
    }

    #[inline(never)]
    fn parse_unicode_class(&self) -> Result<ClassUnicode> {
        assert!(self.char() == 'p' || self.char() == 'P');

        let mut scratch = self.parser().scratch.borrow_mut();
        scratch.clear();

        let negated = self.char() == 'P';
        if !self.bump_and_bump_space() {
            return Err(self.error(self.span(), ast::ErrorKind::EscapeUnexpectedEof));
        }
        let (start, kind) = if self.char() == '{' {
            let start = self.span_char().end;
            while self.bump_and_bump_space() && self.char() != '}' {
                scratch.push(self.char());
            }
            if self.is_eof() {
                return Err(self.error(self.span(), ast::ErrorKind::EscapeUnexpectedEof));
            }
            assert_eq!(self.char(), '}');
            self.bump();

            let name = scratch.as_str();
            if let Some(i) = name.find("!=") {
                (
                    start,
                    ClassUnicodeKind::NamedValue {
                        op: ClassUnicodeOpKind::NotEqual,
                        name: name[..i].to_string(),
                        value: name[i + 2..].to_string(),
                    },
                )
            } else if let Some(i) = name.find(':') {
                (
                    start,
                    ClassUnicodeKind::NamedValue {
                        op: ClassUnicodeOpKind::Colon,
                        name: name[..i].to_string(),
                        value: name[i + 1..].to_string(),
                    },
                )
            } else if let Some(i) = name.find('=') {
                (
                    start,
                    ClassUnicodeKind::NamedValue {
                        op: ClassUnicodeOpKind::Equal,
                        name: name[..i].to_string(),
                        value: name[i + 1..].to_string(),
                    },
                )
            } else {
                (start, ClassUnicodeKind::Named(name.to_string()))
            }
        } else {
            let start = self.pos();
            let c = self.char();
            if c == '\\' {
                return Err(self.error(self.span_char(), ast::ErrorKind::UnicodeClassInvalid));
            }
            self.bump_and_bump_space();
            let kind = ClassUnicodeKind::OneLetter(c);
            (start, kind)
        };
        Ok(ClassUnicode {
            span: Span::new(start, self.pos()),
            negated,
            kind,
        })
    }

    #[inline(never)]
    fn parse_perl_class(&self) -> ClassPerl {
        let c = self.char();
        let span = self.span_char();
        self.bump();
        let (negated, kind) = match c {
            'd' => (false, regex_syntax::ast::ClassPerlKind::Digit),
            'D' => (true, regex_syntax::ast::ClassPerlKind::Digit),
            's' => (false, regex_syntax::ast::ClassPerlKind::Space),
            'S' => (true, regex_syntax::ast::ClassPerlKind::Space),
            'w' => (false, regex_syntax::ast::ClassPerlKind::Word),
            'W' => (true, regex_syntax::ast::ClassPerlKind::Word),
            c => panic!("expected valid Perl class but got '{}'", c),
        };
        ClassPerl {
            span,
            kind,
            negated,
        }
    }
}

fn is_universal_perl_pair(item: &regex_syntax::ast::ClassSetItem) -> bool {
    use regex_syntax::ast::ClassSetItem;
    let items = match item {
        ClassSetItem::Union(u) => &u.items,
        _ => return false,
    };
    if items.len() != 2 {
        return false;
    }
    match (&items[0], &items[1]) {
        (ClassSetItem::Perl(a), ClassSetItem::Perl(b)) => {
            a.kind == b.kind && a.negated != b.negated
        }
        _ => false,
    }
}

pub fn max_concat_length(ast: &ast::Ast) -> usize {
    match ast {
        ast::Ast::Empty(_)
        | ast::Ast::Flags(_)
        | ast::Ast::Literal(_)
        | ast::Ast::Dot(_)
        | ast::Ast::Top(_)
        | ast::Ast::Assertion(_)
        | ast::Ast::ClassUnicode(_)
        | ast::Ast::ClassPerl(_)
        | ast::Ast::ClassBracketed(_) => 0,
        ast::Ast::Group(g) => max_concat_length(&g.ast),
        ast::Ast::Complement(c) => max_concat_length(&c.ast),
        ast::Ast::Lookaround(l) => max_concat_length(&l.ast),
        ast::Ast::Repetition(r) => max_concat_length(&r.ast),
        ast::Ast::Concat(c) => c
            .asts
            .len()
            .max(c.asts.iter().map(max_concat_length).max().unwrap_or(0)),
        ast::Ast::Union(a) => a.asts.iter().map(max_concat_length).max().unwrap_or(0),
        ast::Ast::Intersection(i) => i.asts.iter().map(max_concat_length).max().unwrap_or(0),
    }
}

pub fn expanded_ast_size(ast: &ast::Ast, limit: u64) -> u64 {
    fn go(ast: &ast::Ast, limit: u64) -> u64 {
        match ast {
            ast::Ast::Empty(_) | ast::Ast::Flags(_) => 1,
            ast::Ast::Literal(_) | ast::Ast::Dot(_) | ast::Ast::Top(_) => 1,
            ast::Ast::Assertion(_) => 1,
            ast::Ast::ClassUnicode(_) | ast::Ast::ClassPerl(_) | ast::Ast::ClassBracketed(_) => 1,
            ast::Ast::Group(g) => go(&g.ast, limit).saturating_add(1).min(limit),
            ast::Ast::Complement(c) => go(&c.ast, limit).saturating_add(1).min(limit),
            ast::Ast::Lookaround(l) => go(&l.ast, limit).saturating_add(1).min(limit),
            ast::Ast::Concat(c) => sum_children(&c.asts, limit),
            ast::Ast::Union(a) => sum_children(&a.asts, limit),
            ast::Ast::Intersection(i) => sum_children(&i.asts, limit),
            ast::Ast::Repetition(r) => {
                let body = go(&r.ast, limit);
                let factor: u64 = match &r.op.kind {
                    ast::RepetitionKind::ZeroOrOne => 2,
                    ast::RepetitionKind::ZeroOrMore | ast::RepetitionKind::OneOrMore => 2,
                    ast::RepetitionKind::Range(ast::RepetitionRange::Exactly(n)) => {
                        (*n as u64).max(1)
                    }
                    ast::RepetitionKind::Range(ast::RepetitionRange::AtLeast(n)) => {
                        (*n as u64).max(1).saturating_add(1)
                    }
                    ast::RepetitionKind::Range(ast::RepetitionRange::Bounded(_, m)) => {
                        (*m as u64).max(1)
                    }
                };
                body.saturating_mul(factor).min(limit)
            }
        }
    }
    fn sum_children(children: &[ast::Ast], limit: u64) -> u64 {
        let mut total: u64 = 0;
        for c in children {
            total = total.saturating_add(go(c, limit));
            if total >= limit {
                return limit;
            }
        }
        total
    }
    go(ast, limit)
}

pub fn parse_ast<'s>(tb: &mut TB<'s>, pattern: &'s str) -> std::result::Result<NodeId, ParseError> {
    let mut p: ResharpParser<'s> = ResharpParser::new(pattern);
    p.parse(tb)
}

pub fn parse_ast_with<'s>(
    tb: &mut TB<'s>,
    pattern: &'s str,
    flags: &PatternFlags,
) -> std::result::Result<NodeId, ParseError> {
    let mut p: ResharpParser<'s> = ResharpParser::with_flags(pattern, flags);
    p.parse(tb)
}

/// Same as [`parse_ast_with`], but also returns the name of every capture
/// group (`(?P<name>...)`/`(?<name>...)`), indexed by capture group number
/// (i.e. `names[0]` is the name of capture group 1). RE# only supports named
/// captures, so every entry is `Some`.
#[derive(Clone, Debug)]
pub enum SkNode {
    Leaf,
    Concat(Vec<u32>),
    Union(Vec<u32>),
    Inter(Vec<u32>),
    Group(u32, u32),
    Optional(u32),
    Repeat(u32, u32, u32),
}

#[derive(Clone, Debug)]
pub struct Skeleton {
    pub nodes: Vec<(SkNode, NodeId)>,
    pub root: u32,
}

pub fn parse_ast_with_names_and_skeleton<'s>(
    tb: &mut TB<'s>,
    pattern: &'s str,
    flags: &PatternFlags,
) -> std::result::Result<(NodeId, Vec<Option<String>>, Option<Skeleton>), ParseError> {
    let mut p: ResharpParser<'s> = ResharpParser::with_flags(pattern, flags);
    let (node, sk) = p.parse_with_skeleton(tb)?;
    let names = p.capture_group_names();
    Ok((node, names, sk))
}

pub fn parse_ast_with_names<'s>(
    tb: &mut TB<'s>,
    pattern: &'s str,
    flags: &PatternFlags,
) -> std::result::Result<(NodeId, Vec<Option<String>>), ParseError> {
    let mut p: ResharpParser<'s> = ResharpParser::with_flags(pattern, flags);
    let node = p.parse(tb)?;
    let names = p.capture_group_names();
    Ok((node, names))
}

/// Parse a pattern into the raw AST without converting to algebra nodes.
pub fn parse_to_ast(pattern: &str) -> std::result::Result<ast::Ast, ParseError> {
    let mut p: ResharpParser = ResharpParser::new(pattern);
    p.parse_inner()
}
