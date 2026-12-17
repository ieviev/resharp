use resharp::{Regex, RegexOptions};

fn nested(open: &str, close: &str, n: usize) -> String {
    format!("{}a{}", open.repeat(n), close.repeat(n))
}

fn shapes(n: usize) -> Vec<(&'static str, String, usize)> {
    vec![
        ("group", nested("(", ")", n), 1),
        ("concat", nested("(a", ")", n), n + 1),
        ("repetition", nested("(a{1}", ")", n), n + 1),
        ("non_capturing", nested("(?:", ")", n), 1),
        ("union", nested("(a|", ")", n), 1),
        ("intersection", nested("(a&", ")", n), 1),
        (
            "complement",
            nested("~(", ")", n),
            if n % 2 == 0 { 1 } else { n + 1 },
        ),
        (
            "lookahead",
            format!("{}a{}a", "(?=a".repeat(n), ")".repeat(n)),
            1,
        ),
    ]
}

fn is_two_frame(name: &str) -> bool {
    matches!(name, "union" | "intersection")
}

fn shapes_where(n: usize, keep: impl Fn(&str) -> bool) -> Vec<(&'static str, String, usize)> {
    shapes(n)
        .into_iter()
        .filter(|(name, _, _)| keep(name))
        .collect()
}

fn lookahead_room(n: usize, mut opts: RegexOptions) -> RegexOptions {
    opts.lookahead_context_max = (n + 2) as u32;
    opts
}

fn on_large_stack<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

fn assert_first_match(re: &Regex, name: &str, n: usize, end: usize) {
    let input = "a".repeat(n + 1);
    let first = re
        .find_all(input.as_bytes())
        .unwrap()
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{name} depth {n} must match"));
    assert_eq!((first.start, first.end), (0, end), "{name} depth {n}");
}

fn assert_compiles_and_matches(
    opts: &RegexOptions,
    n: usize,
    cases: Vec<(&'static str, String, usize)>,
) {
    for (name, pattern, end) in cases {
        let re = Regex::with_options(&pattern, opts.clone())
            .unwrap_or_else(|e| panic!("{name} depth {n} must compile: {e:?}"));
        assert_first_match(&re, name, n, end);
    }
}

fn assert_all_rejected(opts: &RegexOptions, n: usize, cases: Vec<(&'static str, String, usize)>) {
    for (name, pattern, _) in cases {
        assert!(
            Regex::with_options(&pattern, opts.clone()).is_err(),
            "{name} depth {n} must be rejected"
        );
    }
}

#[test]
fn default_depth_limit_compiles_and_matches_at_999() {
    on_large_stack(|| {
        let opts = RegexOptions::default();
        assert_compiles_and_matches(
            &opts,
            999,
            shapes_where(999, |s| s != "lookahead" && !is_two_frame(s)),
        );
        assert_compiles_and_matches(&opts, 500, shapes_where(500, is_two_frame));
    });
}

#[test]
fn default_depth_limit_rejects_1001() {
    on_large_stack(|| {
        assert_all_rejected(
            &RegexOptions::default(),
            1001,
            shapes_where(1001, |s| s != "lookahead"),
        );
    });
}

#[test]
fn default_depth_limit_rejects_501_for_union_and_intersection() {
    on_large_stack(|| {
        assert_all_rejected(
            &RegexOptions::default(),
            501,
            shapes_where(501, is_two_frame),
        );
    });
}

#[test]
fn unbounded_size_compiles_and_matches_at_999() {
    on_large_stack(|| {
        let opts = RegexOptions::default().unbounded_size(true);
        assert_compiles_and_matches(
            &lookahead_room(999, opts.clone()),
            999,
            shapes_where(999, |s| !is_two_frame(s)),
        );
        assert_compiles_and_matches(
            &lookahead_room(500, opts),
            500,
            shapes_where(500, is_two_frame),
        );
    });
}

#[test]
fn unbounded_size_rejects_1001() {
    on_large_stack(|| {
        let opts = lookahead_room(1001, RegexOptions::default().unbounded_size(true));
        assert_all_rejected(&opts, 1001, shapes(1001));
    });
}

#[test]
fn unbounded_size_rejects_501_for_union_and_intersection() {
    on_large_stack(|| {
        let opts = lookahead_room(501, RegexOptions::default().unbounded_size(true));
        assert_all_rejected(&opts, 501, shapes_where(501, is_two_frame));
    });
}
