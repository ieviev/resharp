use resharp_algebra::{NodeId, RegexBuilder};

fn dot(b: &mut RegexBuilder) -> NodeId {
    let lo = b.mk_range_u8(0, 9);
    let hi = b.mk_range_u8(11, 255);
    b.mk_union(lo, hi)
}

#[test]
fn byte_inter_nullable_suffix_reduces_to_byte() {
    let mut b = RegexBuilder::new();
    let a = b.mk_u8(b'a');
    let d = dot(&mut b);
    let star = b.mk_star(d);
    let word = b.mk_range_u8(b'a', b'z');
    let tail = b.mk_concat(star, word);
    let x = b.mk_union(NodeId::EPS, tail);
    assert_eq!(b.mk_inter(a, x), a);
}

#[test]
fn byte_inter_disjoint_suffix_is_bot() {
    let mut b = RegexBuilder::new();
    let a = b.mk_u8(b'a');
    let d = dot(&mut b);
    let star = b.mk_star(d);
    let digit = b.mk_range_u8(b'0', b'9');
    let x = b.mk_concat(star, digit);
    assert_eq!(b.mk_inter(a, x), NodeId::BOT);
}

#[test]
fn literal_inter_wildcard_suffix_reduces_to_literal() {
    let mut b = RegexBuilder::new();
    let bb = b.mk_u8(b'b');
    let aa = b.mk_u8(b'a');
    let lit = b.mk_concat(bb, aa);
    let d = dot(&mut b);
    let star = b.mk_star(d);
    let word = b.mk_range_u8(b'a', b'z');
    let x = b.mk_concat(star, word);
    assert_eq!(b.mk_inter(lit, x), lit);
}

#[test]
fn literal_inter_wildcard_suffix_outside_is_bot() {
    let mut b = RegexBuilder::new();
    let bb = b.mk_u8(b'b');
    let aa = b.mk_u8(b'a');
    let lit = b.mk_concat(bb, aa);
    let d = dot(&mut b);
    let star = b.mk_star(d);
    let digit = b.mk_range_u8(b'0', b'9');
    let x = b.mk_concat(star, digit);
    assert_eq!(b.mk_inter(lit, x), NodeId::BOT);
}
