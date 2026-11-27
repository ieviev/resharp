use resharp::{Regex, RegexOptions, UnicodeMode};
use std::collections::BTreeMap;

const MODES: [UnicodeMode; 4] = [
    UnicodeMode::Ascii,
    UnicodeMode::Default,
    UnicodeMode::Full,
    UnicodeMode::Javascript,
];

type Span = Option<(usize, usize)>;
type Snapshot = Vec<BTreeMap<String, Span>>;

fn snapshot(pat: &str, mode: UnicodeMode, hay: &str) -> Snapshot {
    let re = Regex::with_options(pat, RegexOptions::default().unicode(mode))
        .unwrap_or_else(|e| panic!("{mode:?} {pat:?}: compile error {e:?}"));
    let named: Vec<(usize, String)> = re
        .capture_names()
        .iter()
        .enumerate()
        .filter_map(|(i, n)| n.clone().map(|n| (i, n)))
        .collect();
    re.captures_all(hay.as_bytes())
        .unwrap()
        .iter()
        .map(|caps| {
            let span = |i: usize| caps.get(i).map(|m| (m.start, m.end));
            let mut out = BTreeMap::new();
            out.insert("match".to_string(), span(0));
            for (i, n) in &named {
                out.insert(n.clone(), span(*i));
            }
            out
        })
        .collect()
}

fn orders<'a>(arms: &[&'a str]) -> Vec<Vec<&'a str>> {
    if arms.len() <= 1 {
        return vec![arms.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..arms.len() {
        let mut rest = arms.to_vec();
        let head = rest.remove(i);
        for mut tail in orders(&rest) {
            tail.insert(0, head);
            out.push(tail);
        }
    }
    out
}

fn assert_all_orders_agree(arms: &[&str], inputs: &[&str]) {
    for mode in MODES {
        for hay in inputs {
            let mut reference: Option<(String, Snapshot)> = None;
            for order in orders(arms) {
                let pat = order
                    .iter()
                    .map(|a| format!("(?:{a})"))
                    .collect::<Vec<_>>()
                    .join("|");
                let snap = snapshot(&pat, mode, hay);
                assert!(
                    !snap.is_empty(),
                    "{mode:?} {pat} on {hay:?}: no match, pick a matching input"
                );
                match &reference {
                    None => reference = Some((pat, snap)),
                    Some((ref_pat, ref_snap)) => assert_eq!(
                        &snap, ref_snap,
                        "{mode:?}: {pat} vs {ref_pat} on {hay:?} differ; union must be commutative"
                    ),
                }
            }
        }
    }
}

fn assert_commutes(a: &str, b: &str, inputs: &[&str]) {
    assert_all_orders_agree(&[a, b], inputs);
}

fn assert_same_captures(a: &str, b: &str, inputs: &[&str]) {
    for mode in MODES {
        for hay in inputs {
            let sa = snapshot(a, mode, hay);
            assert!(
                !sa.is_empty(),
                "{mode:?} {a} on {hay:?}: no match, pick a matching input"
            );
            assert_eq!(
                sa,
                snapshot(b, mode, hay),
                "{mode:?}: {a} vs {b} on {hay:?} differ; swapping a union's arms must not change captures"
            );
        }
    }
}

#[test]
fn snapshot_records_groups_from_both_arms() {
    let want = BTreeMap::from([
        ("match".to_string(), Some((0, 2))),
        ("g1".to_string(), Some((0, 1))),
        ("g2".to_string(), Some((0, 2))),
    ]);
    for mode in MODES {
        assert_eq!(
            snapshot("(?<g1>x)|(?<g2>xy)", mode, "xy"),
            vec![want.clone()],
            "{mode:?}"
        );
        assert_eq!(
            snapshot("(?<g2>xy)|(?<g1>x)", mode, "xy"),
            vec![want.clone()],
            "{mode:?}"
        );
    }
}

#[test]
fn same_language_arms_with_different_groups() {
    assert_commutes("(?<g1>ab)", "(?<g2>ab)", &["ab"]);
}

#[test]
fn same_single_char_arms_with_different_groups() {
    assert_commutes("(?<g1>a)", "(?<g2>a)", &["a"]);
}

#[test]
fn arm_with_one_group_vs_arm_with_two_groups() {
    assert_commutes("(?<g1>ab)", "(?<g2>a)(?<g3>b)", &["ab"]);
}

#[test]
fn prefix_arms_with_different_lengths() {
    assert_commutes("(?<g1>x)", "(?<g2>xy)", &["xy"]);
}

#[test]
fn prefix_arms_three_way_all_orders() {
    assert_all_orders_agree(&["(?<g1>x)", "(?<g2>xy)", "(?<g3>xyz)"], &["xyz"]);
}

#[test]
fn three_same_language_arms_all_orders() {
    assert_all_orders_agree(&["(?<g1>a)", "(?<g2>a)", "(?<g3>a)"], &["a"]);
}

#[test]
fn three_arms_mixed_overlap_all_orders() {
    assert_all_orders_agree(
        &["(?<g1>ab)", "(?<g2>a)(?<g3>b)", "(?<g4>a)(?<g5>b*)"],
        &["ab"],
    );
}

#[test]
fn rust_documented_leftmost_first_case() {
    assert_commutes(".*(?<g1>ab).*", ".*(?<g2>ba).*", &["abba", "ab"]);
}

#[test]
fn ab_or_ba_with_groups() {
    assert_commutes("(?<g1>ab)", "(?<g2>ba)", &["ab", "ba"]);
}

#[test]
fn worksheet_split_with_overlapping_arm() {
    assert_commutes("(?<g1>a|ab)(?<g2>c|bc)", "(?<g3>abc)", &["abc"]);
}

#[test]
fn nested_union_inside_repetition_without_inner_capture() {
    assert_same_captures(
        "(?<g1>(?:a|ab)*)(?<g2>b?)",
        "(?<g1>(?:ab|a)*)(?<g2>b?)",
        &["abba", "ab", ""],
    );
}

#[test]
fn nested_union_inside_concatenation() {
    assert_same_captures("((?<g1>x)|(?<g2>xy))z", "((?<g2>xy)|(?<g1>x))z", &["xyz"]);
}

#[test]
fn zero_width_arms_both_participate() {
    assert_commutes("(?<g1>(?=a))", "(?<g2>(?=.))", &["a"]);
}

#[test]
fn optional_arm_matches_empty_input() {
    assert_commutes("(?<g1>a)?", "(?<g2>a)", &["", "a"]);
}

#[test]
fn greedy_and_star_arms_with_groups() {
    assert_commutes("(?<g1>a+)", "(?<g2>a*)", &["aaa"]);
}

#[test]
fn star_arms_with_outer_group_commute() {
    assert_commutes("(?<g1>(?:a|aa)*)", "(?<g2>(?:aa|a)*)", &["aaaa"]);
}

#[test]
fn greedy_prefix_with_empty_optional_group_arm() {
    assert_same_captures(
        "(?<g1>.+)(?:(?<g2>y*)|(?<g3>)z)",
        "(?<g1>.+)(?:(?<g3>)z|(?<g2>y*))",
        &["xz", "xyz"],
    );
}

#[test]
fn arm_whose_group_is_declined_by_dead_end_still_commutes() {
    assert_commutes("(?<a>ab)c", "abd", &["abd", "abc"]);
}

#[test]
fn positive_lookahead_inside_arm_commutes() {
    assert_commutes("(?<g1>a)(?=b)", "(?<g2>ab)", &["ab"]);
}

#[test]
fn negative_lookahead_inside_arm_commutes() {
    assert_commutes("(?<g1>a+)(?!b)", "(?<g2>a)", &["aa"]);
}
