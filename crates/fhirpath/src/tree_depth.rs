//! Depth of a parsed FHIRPath tree, measured and released without recursion.
//!
//! `evaluate` and the other walkers recurse once per level of the tree, so
//! its depth is what [`MAX_EXPRESSION_DEPTH`](crate::MAX_EXPRESSION_DEPTH)
//! has to bound. The text scan that runs before the parser estimates that
//! depth from the source; the functions here read it off the tree the parser
//! built, with an explicit stack, so the bound holds however the two lex.
//!
//! The parser folds operator and postfix chains in a loop and therefore
//! builds a chain of any length. Such a tree must also be dropped without
//! recursing, both when it is refused and when the parser discards it after
//! a later syntax error, which is what the [`Drop`] impls here do.

use crate::parser::{
    ExprSpan, Expression, Invocation, Literal, SpannedExprKind, SpannedExpression,
    SpannedInvocation, SpannedTerm, Term,
};

/// Extra depth of a function call's arguments: the invocation frames between
/// the call and its arguments are deeper than one operator's. The same weight
/// the text scan gives an argument list.
const CALL_ARGUMENT_DEPTH: usize = 2;

/// How deep the walkers recurse into `root`: one level per binary operator,
/// postfix step, type operator, polarity sign and instance selector on the
/// deepest path, plus [`CALL_ARGUMENT_DEPTH`] for each function call whose
/// arguments the path enters. Parentheses add nothing. A lone term is `0`.
pub(crate) fn expression_depth(root: &Expression) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(root, 0usize)];
    while let Some((expr, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        match expr {
            Expression::Term(Term::Invocation(Invocation::Function(_, args))) => {
                pending.extend(args.iter().map(|arg| (arg, depth + CALL_ARGUMENT_DEPTH)));
            }
            Expression::Term(Term::Parenthesized(inner)) => pending.push((inner.as_ref(), depth)),
            Expression::Term(_) => {}
            Expression::Invocation(base, invocation) => {
                pending.push((base.as_ref(), depth + 1));
                if let Invocation::Function(_, args) = invocation {
                    pending.extend(
                        args.iter()
                            .map(|arg| (arg, depth + 1 + CALL_ARGUMENT_DEPTH)),
                    );
                }
            }
            Expression::Indexer(left, right)
            | Expression::Union(left, right)
            | Expression::And(left, right)
            | Expression::Implies(left, right)
            | Expression::Multiplicative(left, _, right)
            | Expression::Additive(left, _, right)
            | Expression::Inequality(left, _, right)
            | Expression::Equality(left, _, right)
            | Expression::Membership(left, _, right)
            | Expression::Or(left, _, right) => {
                pending.push((left.as_ref(), depth + 1));
                pending.push((right.as_ref(), depth + 1));
            }
            Expression::Polarity(_, inner)
            | Expression::Type(inner, _, _)
            | Expression::Lambda(_, inner) => pending.push((inner.as_ref(), depth + 1)),
            Expression::InstanceSelector(_, fields) => {
                pending.extend(fields.iter().map(|(_, value)| (value.as_ref(), depth + 1)));
            }
        }
    }
    deepest
}

/// [`expression_depth`] for a span-annotated tree. The two agree on the same
/// source text.
pub(crate) fn spanned_expression_depth(root: &SpannedExpression) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(root, 0usize)];
    while let Some((expr, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        match &expr.kind {
            SpannedExprKind::Term(SpannedTerm::Invocation(SpannedInvocation::Function(
                _,
                args,
            ))) => {
                pending.extend(args.iter().map(|arg| (arg, depth + CALL_ARGUMENT_DEPTH)));
            }
            SpannedExprKind::Term(SpannedTerm::Parenthesized(inner)) => {
                pending.push((inner.as_ref(), depth));
            }
            SpannedExprKind::Term(_) => {}
            SpannedExprKind::Invocation(base, invocation) => {
                pending.push((base.as_ref(), depth + 1));
                if let SpannedInvocation::Function(_, args) = invocation {
                    pending.extend(
                        args.iter()
                            .map(|arg| (arg, depth + 1 + CALL_ARGUMENT_DEPTH)),
                    );
                }
            }
            SpannedExprKind::Indexer(left, right)
            | SpannedExprKind::Union(left, right)
            | SpannedExprKind::And(left, right)
            | SpannedExprKind::Implies(left, right)
            | SpannedExprKind::Multiplicative(left, _, right)
            | SpannedExprKind::Additive(left, _, right)
            | SpannedExprKind::Inequality(left, _, right)
            | SpannedExprKind::Equality(left, _, right)
            | SpannedExprKind::Membership(left, _, right)
            | SpannedExprKind::Or(left, _, right) => {
                pending.push((left.as_ref(), depth + 1));
                pending.push((right.as_ref(), depth + 1));
            }
            SpannedExprKind::Polarity(_, inner)
            | SpannedExprKind::Type(inner, _, _)
            | SpannedExprKind::Lambda(_, inner) => pending.push((inner.as_ref(), depth + 1)),
            SpannedExprKind::InstanceSelector(_, fields) => {
                pending.extend(fields.iter().map(|(_, value)| (value.as_ref(), depth + 1)));
            }
        }
    }
    deepest
}

/// Whether `expr` has no sub-expressions.
fn is_leaf(expr: &Expression) -> bool {
    match expr {
        Expression::Term(Term::Invocation(Invocation::Function(_, args))) => args.is_empty(),
        Expression::Term(Term::Parenthesized(_)) => false,
        Expression::Term(_) => true,
        Expression::InstanceSelector(_, fields) => fields.is_empty(),
        _ => false,
    }
}

/// Moves `slot` onto `detached`, leaving a childless placeholder behind,
/// unless it is already childless.
fn detach(slot: &mut Expression, detached: &mut Vec<Expression>) {
    if !is_leaf(slot) {
        let placeholder = Expression::Term(Term::Literal(Literal::Null));
        detached.push(std::mem::replace(slot, placeholder));
    }
}

/// Moves every sub-expression of `expr` that has children of its own onto
/// `detached`.
fn detach_children(expr: &mut Expression, detached: &mut Vec<Expression>) {
    match expr {
        Expression::Term(Term::Invocation(Invocation::Function(_, args))) => {
            for arg in args {
                detach(arg, detached);
            }
        }
        Expression::Term(Term::Parenthesized(inner)) => detach(inner, detached),
        Expression::Term(_) => {}
        Expression::Invocation(base, invocation) => {
            detach(base, detached);
            if let Invocation::Function(_, args) = invocation {
                for arg in args {
                    detach(arg, detached);
                }
            }
        }
        Expression::Indexer(left, right)
        | Expression::Union(left, right)
        | Expression::And(left, right)
        | Expression::Implies(left, right)
        | Expression::Multiplicative(left, _, right)
        | Expression::Additive(left, _, right)
        | Expression::Inequality(left, _, right)
        | Expression::Equality(left, _, right)
        | Expression::Membership(left, _, right)
        | Expression::Or(left, _, right) => {
            detach(left, detached);
            detach(right, detached);
        }
        Expression::Polarity(_, inner)
        | Expression::Type(inner, _, _)
        | Expression::Lambda(_, inner) => detach(inner, detached),
        Expression::InstanceSelector(_, fields) => {
            for (_, value) in fields {
                detach(value, detached);
            }
        }
    }
}

/// Releases the tree level by level from a heap-allocated list instead of
/// recursing once per level, so a tree of any depth is dropped in constant
/// stack.
impl Drop for Expression {
    fn drop(&mut self) {
        let mut detached = Vec::new();
        detach_children(self, &mut detached);
        while let Some(mut expr) = detached.pop() {
            detach_children(&mut expr, &mut detached);
        }
    }
}

/// Whether `expr` has no sub-expressions.
fn is_spanned_leaf(expr: &SpannedExpression) -> bool {
    match &expr.kind {
        SpannedExprKind::Term(SpannedTerm::Invocation(SpannedInvocation::Function(_, args))) => {
            args.is_empty()
        }
        SpannedExprKind::Term(SpannedTerm::Parenthesized(_)) => false,
        SpannedExprKind::Term(_) => true,
        SpannedExprKind::InstanceSelector(_, fields) => fields.is_empty(),
        _ => false,
    }
}

/// [`detach`] for a span-annotated tree.
fn detach_spanned(slot: &mut SpannedExpression, detached: &mut Vec<SpannedExpression>) {
    if !is_spanned_leaf(slot) {
        let placeholder = SpannedExpression {
            kind: SpannedExprKind::Term(SpannedTerm::Literal(Literal::Null)),
            span: ExprSpan {
                position: 0,
                length: 0,
            },
        };
        detached.push(std::mem::replace(slot, placeholder));
    }
}

/// [`detach_children`] for a span-annotated tree.
fn detach_spanned_children(expr: &mut SpannedExpression, detached: &mut Vec<SpannedExpression>) {
    match &mut expr.kind {
        SpannedExprKind::Term(SpannedTerm::Invocation(SpannedInvocation::Function(_, args))) => {
            for arg in args {
                detach_spanned(arg, detached);
            }
        }
        SpannedExprKind::Term(SpannedTerm::Parenthesized(inner)) => {
            detach_spanned(inner, detached);
        }
        SpannedExprKind::Term(_) => {}
        SpannedExprKind::Invocation(base, invocation) => {
            detach_spanned(base, detached);
            if let SpannedInvocation::Function(_, args) = invocation {
                for arg in args {
                    detach_spanned(arg, detached);
                }
            }
        }
        SpannedExprKind::Indexer(left, right)
        | SpannedExprKind::Union(left, right)
        | SpannedExprKind::And(left, right)
        | SpannedExprKind::Implies(left, right)
        | SpannedExprKind::Multiplicative(left, _, right)
        | SpannedExprKind::Additive(left, _, right)
        | SpannedExprKind::Inequality(left, _, right)
        | SpannedExprKind::Equality(left, _, right)
        | SpannedExprKind::Membership(left, _, right)
        | SpannedExprKind::Or(left, _, right) => {
            detach_spanned(left, detached);
            detach_spanned(right, detached);
        }
        SpannedExprKind::Polarity(_, inner)
        | SpannedExprKind::Type(inner, _, _)
        | SpannedExprKind::Lambda(_, inner) => detach_spanned(inner, detached),
        SpannedExprKind::InstanceSelector(_, fields) => {
            for (_, value) in fields {
                detach_spanned(value, detached);
            }
        }
    }
}

/// Releases the tree in constant stack, like the [`Drop`] of [`Expression`].
impl Drop for SpannedExpression {
    fn drop(&mut self) {
        let mut detached = Vec::new();
        detach_spanned_children(self, &mut detached);
        while let Some(mut expr) = detached.pop() {
            detach_spanned_children(&mut expr, &mut detached);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MAX_EXPRESSION_DEPTH, MAX_NESTING_DEPTH, parse_expression, parse_expression_diagnostics,
        parse_expression_spanned, scan_depths,
    };
    use chumsky::Parser;

    /// Runs `test` on a thread with `stack_bytes` of stack and fails if it
    /// panics. A stack overflow aborts the test process instead.
    fn on_stack(stack_bytes: usize, test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(stack_bytes)
            .spawn(test)
            .expect("spawn test thread")
            .join()
            .expect("test thread panicked");
    }

    fn raw(expression: &str) -> Option<Expression> {
        crate::parser::parser().parse(expression).into_result().ok()
    }

    fn raw_spanned(expression: &str) -> Option<SpannedExpression> {
        crate::parser::spanned_parser()
            .parse(expression)
            .into_result()
            .ok()
    }

    /// A caller deep in an async handler has little of its thread's stack left.
    #[test]
    fn a_short_expression_parses_on_a_small_stack() {
        on_stack(512 * 1024, || {
            let expression = "name.where(use = 'official' and (given.exists() or family.exists()))";
            assert!(parse_expression(expression).is_ok());
            assert!(parse_expression_spanned(expression).is_ok());
            assert!(parse_expression_diagnostics(expression).is_ok());
        });
    }

    fn null() -> Expression {
        Expression::Term(Term::Literal(Literal::Null))
    }

    fn spanned(kind: SpannedExprKind) -> SpannedExpression {
        SpannedExpression {
            kind,
            span: ExprSpan {
                position: 0,
                length: 0,
            },
        }
    }

    #[test]
    fn depth_counts_one_level_per_operator_and_step() {
        let cases = [
            ("1", 0),
            ("a", 0),
            ("f()", 0),
            ("1 + 1", 1),
            ("1 + 2 * 3", 2),
            ("a.b.c", 2),
            ("-a", 1),
            ("a.b is Integer", 2),
            ("a.b.c + d is Integer", 4),
            ("a[1 + 1]", 2),
            ("(1 + 1)", 1),
            ("((a.b))", 1),
            ("f(1 + 1)", 3),
            ("a.f(1 + 1)", 4),
            ("a.b.c.f(1)", 3),
            ("X { a: 1 + 1 }", 2),
        ];
        for (expression, depth) in cases {
            let tree = raw(expression).unwrap_or_else(|| panic!("{expression} must parse"));
            assert_eq!(expression_depth(&tree), depth, "{expression}");
            let tree = raw_spanned(expression).unwrap_or_else(|| panic!("{expression} must parse"));
            assert_eq!(spanned_expression_depth(&tree), depth, "{expression}");
            assert_eq!(
                expression_depth(&tree.to_expression()),
                depth,
                "{expression}"
            );
        }
    }

    #[test]
    fn a_tree_of_any_depth_is_measured_and_dropped_in_constant_stack() {
        const LEVELS: usize = 200_000;
        on_stack(256 * 1024, || {
            let mut tree = null();
            for _ in 0..LEVELS {
                tree = Expression::Additive(Box::new(tree), "+".to_string(), Box::new(null()));
            }
            assert_eq!(expression_depth(&tree), LEVELS);
            drop(tree);

            let mut tree = null();
            for _ in 0..LEVELS {
                tree = Expression::Term(Term::Invocation(Invocation::Function(
                    "f".to_string(),
                    vec![null(), Expression::Polarity('-', Box::new(tree))],
                )));
            }
            assert_eq!(expression_depth(&tree), LEVELS * (CALL_ARGUMENT_DEPTH + 1));
            drop(tree);

            let leaf = || spanned(SpannedExprKind::Term(SpannedTerm::Literal(Literal::Null)));
            let mut tree = leaf();
            for _ in 0..LEVELS {
                tree = spanned(SpannedExprKind::Invocation(
                    Box::new(tree),
                    SpannedInvocation::Function("f".to_string(), vec![leaf()]),
                ));
            }
            assert_eq!(
                spanned_expression_depth(&tree),
                LEVELS + CALL_ARGUMENT_DEPTH
            );
            drop(tree);
        });
    }

    /// A request handler leaves a parse well under the 1.5 MiB that the `dom-3`
    /// invariant needs in an unoptimized build: the validator's first parse of
    /// it overflowed the 2 MiB thread of a `$meta-add` and aborted the process.
    #[test]
    fn an_inline_parse_does_not_need_the_callers_stack() {
        const DOM_3: &str = "contained.where((('#'+id in (%resource.descendants().reference \
            | %resource.descendants().as(canonical) | %resource.descendants().as(uri) \
            | %resource.descendants().as(url))) or descendants().where(reference = '#').exists() \
            or descendants().where(as(canonical) = '#').exists() \
            or descendants().where(as(canonical) = '#').exists()).not())\
            .trace('unmatched', id).empty()";
        on_stack(256 * 1024, || {
            let nested = (0..=crate::INLINE_PARSE_DEPTH)
                .map(|depth| format!("{}a.b = 1{}", "(".repeat(depth), ")".repeat(depth)));
            for expression in nested.chain([DOM_3.to_string()]) {
                assert!(scan_depths(&expression).0 <= crate::INLINE_PARSE_DEPTH);
                parse_expression(&expression).expect("valid FHIRPath");
                parse_expression_diagnostics(&expression).expect("valid FHIRPath");
                parse_expression_spanned(&expression).expect("valid FHIRPath");
            }
        });
    }

    #[test]
    fn a_long_chain_inside_an_index_or_an_argument_parses_in_constant_stack() {
        const CHAIN: usize = 50_000;
        on_stack(2 << 20, || {
            let chain = format!("1{}", " + 1".repeat(CHAIN));
            for (expression, depth) in [
                (format!("a[{chain}]"), CHAIN + 1),
                (format!("a.f({chain})"), CHAIN + 1 + CALL_ARGUMENT_DEPTH),
            ] {
                let tree = raw(&expression).expect("the grammar takes a chain of any length");
                assert_eq!(expression_depth(&tree), depth);
                drop(tree);
                let tree =
                    raw_spanned(&expression).expect("the grammar takes a chain of any length");
                assert_eq!(spanned_expression_depth(&tree), depth);
                drop(tree);
                // A syntax error after the chain makes the parser discard the
                // tree it built for it.
                assert!(raw(&format!("{expression} )")).is_none());
                assert!(raw_spanned(&format!("{expression} )")).is_none());
            }
        });
    }

    fn assert_refused_by_every_entry_point(expression: &str) {
        let error = parse_expression(expression).expect_err("parse_expression must refuse");
        assert!(error.contains("nesting"), "{error}");
        let diagnostics =
            parse_expression_diagnostics(expression).expect_err("diagnostics must refuse");
        assert!(diagnostics.iter().any(|d| d.message.contains("nesting")));
        let diagnostics = parse_expression_spanned(expression).expect_err("spanned must refuse");
        assert!(diagnostics.iter().any(|d| d.message.contains("nesting")));
    }

    #[test]
    fn a_tree_deeper_than_the_text_scan_counted_is_refused() {
        let expression = format!("a{} + d{}", ".a".repeat(200), " is X".repeat(200));
        on_stack(2 << 20, move || {
            let (_, counted) = scan_depths(&expression);
            assert!(
                counted <= MAX_EXPRESSION_DEPTH,
                "the scan counts {counted} for this form, so it no longer exercises the check \
                 on the tree: use a form the scan undercounts"
            );
            let tree = raw(&expression).expect("valid FHIRPath");
            assert_eq!(expression_depth(&tree), 401);
            drop(tree);
            assert_refused_by_every_entry_point(&expression);
        });
    }

    /// The lexical forms the text scan has to read exactly as the grammar
    /// does: every precision of date and time literal, comments ended by each
    /// line terminator, `//*` and `///` after operands that take no comment,
    /// keywords used as names, quantities, and escapes in strings and
    /// backtick identifiers.
    fn awkward_starts() -> Vec<String> {
        let mut starts: Vec<String> = [
            "1",
            "a",
            "1.5",
            "1 'mg'",
            "4 days",
            "%x",
            "$this",
            "@2020",
            "@2020-01",
            "@2020-01-01",
            "@2020-01-01T",
            "@2020-01-01T10",
            "@2020-01-01T10:00",
            "@2020-01-01T10:00:00",
            "@2020-01-01T10:00:00.123",
            "@2020-01-01T10:00:00.123Z",
            "@2020-01-01T10:00:00+01:00",
            "@T10",
            "@T10:30",
            "@T10:30:00.5",
            "1 /* c */",
            "1 /* 'c */",
            "a /* c */",
            "a //* c */ 1",
            "a /// c\n1",
            "1 //* c */ 1",
            "1.5 //* c */ 1",
            "'s' //* c */ 1",
            "and //* c */ 1",
            "a.and //* c */ 1",
            "- //* c\n1",
            "a is Integer //* c */",
            "a is System.Integer /* c */",
            "a as `as` //* c\n",
            "'a\\'b'",
            "'\\u0041\\\\'",
            "`a\\`b`",
            "`div`",
            "div",
            "contains",
            "a.div",
            "a.is",
            "X { a: and //* c */ 1 }",
            "f(1, 'b)')",
            "a[0]",
            "(a)",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for terminator in [
            '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
        ] {
            starts.push(format!("1 // c{terminator}"));
            starts.push(format!("a // c{terminator}"));
            starts.push(format!("@2020 // c{terminator}"));
        }
        starts
    }

    const LINKS: &[&str] = &[
        " + 1",
        "+1",
        "-1",
        " * a",
        " / 2",
        " div 1",
        " mod a",
        " & 's'",
        " | a",
        " = 1",
        " != a",
        " <= 1",
        " ~ a",
        " and a",
        " or a",
        " xor a",
        " implies a",
        " in a",
        " contains a",
        " is Integer",
        " as System.String",
        ".a",
        ".div",
        ".first()",
        ".where(a = 1)",
        ".f(1, 2)",
        "[0]",
        " //* c */ 1",
        " /// c\n1",
        " /* c */ + 1",
    ];

    const WRAPPERS: &[(&str, &str)] = &[
        ("", ""),
        ("(", ")"),
        ("iif(true, ", ", 1)"),
        ("a.where(", ")"),
        ("a[", "]"),
        ("X { a: ", " }"),
        ("-", ""),
        ("1 + (", ") + 1"),
        ("", " )"),
    ];

    /// Checks what the entry points do with `expression` against what the
    /// grammar behind each of them builds from it: `accepted` is what the
    /// entry points answered, `depth` the depth of the grammar's own tree, or
    /// `None` when the grammar refuses the text.
    fn check_entry_points(expression: &str, depth: Option<usize>, accepted: &[bool]) {
        let (nesting, counted) = scan_depths(expression);
        let within_the_scan = nesting <= MAX_NESTING_DEPTH && counted <= MAX_EXPRESSION_DEPTH;
        for &accepted in accepted {
            match depth {
                None => assert!(!accepted, "not FHIRPath: {expression:?}"),
                Some(depth) if depth > MAX_EXPRESSION_DEPTH => {
                    assert!(!accepted, "depth {depth}: {expression:?}");
                }
                Some(depth) if within_the_scan => {
                    assert!(accepted, "depth {depth}: {expression:?}");
                }
                Some(_) => {}
            }
        }
    }

    /// Runs [`check_entry_points`] for the plain and the span-tracking
    /// grammar. Returns the depth of the plain tree.
    fn check_against_the_grammar(expression: &str) -> Option<usize> {
        let depth = raw(expression).map(|tree| expression_depth(&tree));
        check_entry_points(
            expression,
            depth,
            &[
                parse_expression(expression).is_ok(),
                parse_expression_diagnostics(expression).is_ok(),
            ],
        );
        check_entry_points(
            expression,
            raw_spanned(expression).map(|tree| spanned_expression_depth(&tree)),
            &[parse_expression_spanned(expression).is_ok()],
        );
        depth
    }

    #[test]
    fn no_lexical_form_lets_a_deep_tree_through_any_entry_point() {
        on_stack(8 << 20, || {
            let starts = awkward_starts();
            let (mut deep, mut shallow) = (0usize, 0usize);
            let mut tally = |depth: Option<usize>| match depth {
                Some(depth) if depth > MAX_EXPRESSION_DEPTH => deep += 1,
                Some(_) => shallow += 1,
                None => {}
            };

            for start in &starts {
                for link in LINKS {
                    for repeats in [3, MAX_EXPRESSION_DEPTH + 50] {
                        let expression = format!("{start}{}", link.repeat(repeats));
                        tally(check_against_the_grammar(&expression));
                    }
                }
            }

            let mut state = 0x9E37_79B9_7F4A_7C15_u64;
            let mut next = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            for _ in 0..400 {
                let mut expression = starts[next(starts.len())].clone();
                for _ in 0..1 + next(4) {
                    expression.push_str(&LINKS[next(LINKS.len())].repeat(next(180)));
                }
                let (open, close) = WRAPPERS[next(WRAPPERS.len())];
                let expression = format!("{open}{expression}{close}");
                tally(check_against_the_grammar(&expression));
            }

            assert!(
                deep > 100,
                "only {deep} generated trees were over the limit"
            );
            assert!(
                shallow > 100,
                "only {shallow} generated trees were under it"
            );
        });
    }
}
