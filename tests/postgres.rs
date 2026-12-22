use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use lpir::postgres::{self, Error, Version};
use lpir::{
    Expr, Grouping, NodeId, Operator, Origin, Plan, Quantifier, Rows, ScanSource, Stats,
    VerifyErrorKind, verify,
};

fn dir(version: Version) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/postgres")
        .join(version.to_string())
}

/// Every fixture file with its version.
fn fixtures() -> Vec<(PathBuf, Version)> {
    let mut all = Vec::new();
    for &version in Version::ALL {
        let mut files: Vec<_> = fs::read_dir(dir(version))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        all.extend(files.into_iter().map(|f| (f, version)));
    }
    assert!(all.len() > 500, "fixtures missing");
    all
}

fn fixture(version: Version, name: &str) -> Plan {
    let json = fs::read_to_string(dir(version).join(format!("{name}.json"))).unwrap();
    postgres::parse(&json, version).unwrap_or_else(|e| panic!("{version}/{name}: {e}"))
}

fn find(plan: &Plan, pred: impl Fn(&Operator) -> bool) -> NodeId {
    NodeId(plan.nodes.iter().position(|n| pred(&n.op)).unwrap())
}

fn parents(plan: &Plan) -> Vec<Vec<usize>> {
    let mut parents = vec![Vec::new(); plan.nodes.len()];
    for (i, node) in plan.nodes.iter().enumerate() {
        for input in node
            .inputs
            .iter()
            .chain(node.subqueries.iter().map(|s| &s.input))
        {
            parents[input.0].push(i);
        }
    }
    parents
}

/// The node's non-elided engine sources.
fn producers(plan: &Plan, id: NodeId) -> Vec<(&str, Stats)> {
    match &plan.node(id).origin {
        Origin::Engine { sources, .. } => sources
            .iter()
            .filter(|s| !s.elided)
            .map(|s| (s.name.as_str(), s.stats))
            .collect(),
        Origin::Synthesized { .. } => Vec::new(),
    }
}

fn elided(plan: &Plan, id: NodeId) -> Vec<&str> {
    match &plan.node(id).origin {
        Origin::Engine { sources, .. } => sources
            .iter()
            .filter(|s| s.elided)
            .map(|s| s.name.as_str())
            .collect(),
        Origin::Synthesized { .. } => Vec::new(),
    }
}

/// Nodes whose `Plan Rows` is per execution: below a `Gather`, inside a correlated scope or
/// a recursive step. Uncorrelated subqueries run once.
fn per_execution(plan: &Plan) -> HashSet<usize> {
    let mut roots = Vec::new();
    for (i, node) in plan.nodes.iter().enumerate() {
        match node.op {
            Operator::Join {
                correlation: Some(_),
                ..
            }
            | Operator::RecursiveUnion { .. } => roots.push(node.inputs[1]),
            _ => {}
        }
        roots.extend(
            node.subqueries
                .iter()
                .filter(|s| s.correlation.is_some())
                .map(|s| s.input),
        );
        if elided(plan, NodeId(i))
            .iter()
            .any(|s| s.starts_with("Gather"))
        {
            let finalize = matches!(node.op, Operator::Aggregate { .. })
                && producers(plan, NodeId(i)).len() > 1;
            if finalize {
                roots.extend(&node.inputs);
            } else {
                roots.push(NodeId(i));
            }
        }
    }
    let mut set = HashSet::new();
    while let Some(id) = roots.pop() {
        if set.insert(id.0) {
            let node = plan.node(id);
            roots.extend(&node.inputs);
            roots.extend(
                node.subqueries
                    .iter()
                    .filter(|s| s.correlation.is_some())
                    .map(|s| s.input),
            );
        }
    }
    set
}

fn unresolved(name: &str) -> Expr {
    Expr::UnresolvedColumn(name.to_string())
}

/// Whether `e` contains an expression matching `pred`.
fn contains(e: &Expr, pred: &impl Fn(&Expr) -> bool) -> bool {
    if pred(e) {
        return true;
    }
    match e {
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => contains(expr, pred),
        Expr::Binary { left, right, .. } => contains(left, pred) || contains(right, pred),
        Expr::Function { args, .. } => args.iter().any(|a| contains(a, pred)),
        Expr::Quantified { left, .. } => contains(left, pred),
        _ => false,
    }
}

fn filters(plan: &Plan, id: NodeId) -> &[Expr] {
    match &plan.node(id).op {
        Operator::Scan { filters, .. } => filters,
        op => panic!("expected a scan, found {op:?}"),
    }
}

fn known(n: u64) -> Option<Rows> {
    Some(Rows::Known(n))
}

#[test]
fn version_from_str() {
    for (s, v) in [
        ("17", Version::V17),
        ("17.6", Version::V17),
        ("v18", Version::V18),
        ("18.1", Version::V18),
    ] {
        assert_eq!(s.parse::<Version>().unwrap(), v, "{s}");
    }
    for s in ["16", "19", "1", "v17.x", "", "170", "17.", "18.1.2"] {
        let err = s.parse::<Version>().unwrap_err();
        assert!(
            matches!(&err, Error::UnsupportedVersion(v) if v == s),
            "{s}: {err}"
        );
    }
}

#[test]
fn every_fixture_parses_and_holds_invariants() {
    for (path, version) in fixtures() {
        let name = path.display();
        let json = fs::read_to_string(&path).unwrap();
        let plan = postgres::parse(&json, version).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(plan.engine, "postgres");

        let errors = verify(&plan).expect_err("names-only plans fail schema checks");
        let bad: Vec<_> = errors
            .iter()
            .filter(|e| e.kind != VerifyErrorKind::Schema)
            .collect();
        assert!(bad.is_empty(), "{name}: {bad:?}");

        let analyze = path.to_string_lossy().contains(".analyze");
        let per_execution = per_execution(&plan);
        for (id, node) in plan.nodes.iter().enumerate() {
            if analyze {
                assert!(
                    node.stats.actual_rows.is_some(),
                    "{name}: @{id} has no rows"
                );
            }
            let reported = producers(&plan, NodeId(id))
                .iter()
                .any(|(_, s)| s.estimated_rows.is_some());
            if reported && !per_execution.contains(&id) {
                assert!(
                    node.stats.estimated_rows.is_some(),
                    "{name}: @{id} lost its estimate"
                );
            }
        }
    }
}

#[test]
fn version_specific_set_operations() {
    let json = fs::read_to_string(dir(Version::V17).join("except_all.verbose.json")).unwrap();
    let err = postgres::parse(&json, Version::V18).unwrap_err();
    assert!(matches!(err, Error::Format { .. }), "{err}");

    for &version in Version::ALL {
        for kind in ["explain", "verbose", "analyze", "analyze_verbose"] {
            let plan = fixture(version, &format!("except_all.{kind}"));
            let node = plan.node(plan.root);
            assert_eq!(node.op, Operator::Except { all: true });
            if kind.contains("verbose") {
                // 17's flag column is dropped.
                let fields: Vec<_> = node.schema.as_ref().unwrap().fields().iter().collect();
                assert_eq!(fields.len(), 1, "{version}/{kind}");
            }
        }
    }
}

#[test]
fn serde_round_trip() {
    for (path, version) in fixtures() {
        let plan = postgres::parse(&fs::read_to_string(&path).unwrap(), version).unwrap();
        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(
            serde_json::from_str::<Plan>(&json).unwrap(),
            plan,
            "{}",
            path.display()
        );
    }
}

#[test]
fn golden_display() {
    for &version in Version::ALL {
        for query in [
            "tpch_q03",
            "nestloop_param",
            "lateral_limit",
            "scalar_subplan",
            "cte_materialized",
        ] {
            for kind in ["verbose", "analyze_verbose"] {
                let name = format!("{query}.{kind}");
                let expected =
                    fs::read_to_string(dir(version).join(format!("{name}.expected"))).unwrap();
                assert_eq!(
                    fixture(version, &name).to_string(),
                    expected,
                    "{version}/{name}"
                );
            }
        }
    }
}

#[test]
fn unsupported_operators() {
    let json = r#"[{"Plan": {"Node Type": "LockRows", "Plans": [
        {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "t", "Alias": "t"}]}}]"#;
    let err = postgres::parse(json, Version::V18).unwrap_err();
    assert!(
        matches!(&err, Error::UnsupportedOperator { name, .. } if name == "LockRows"),
        "{err}"
    );
    for json in [
        "[]",
        r#"[{"Plan": {"Node Type": "Result"}}, {}]"#,
        r#"[{}]"#,
    ] {
        let err = postgres::parse(json, Version::V18).unwrap_err();
        assert!(matches!(err, Error::Format { .. }), "{json}: {err}");
    }
}

#[test]
fn dependent_joins() {
    for &version in Version::ALL {
        for kind in ["verbose", "analyze_verbose"] {
            let plan = fixture(version, &format!("nestloop_param.{kind}"));
            let join = plan.node(plan.root);
            let Operator::Join {
                on,
                correlation: Some(c),
                ..
            } = &join.op
            else {
                panic!("expected a dependent join")
            };
            assert!(on.is_empty());
            let inner = join.inputs[1];
            let outer_ref =
                |e: &Expr| matches!(e, Expr::OuterColumn { correlation, .. } if correlation == c);
            assert!(
                filters(&plan, inner)
                    .iter()
                    .any(|f| contains(f, &outer_ref))
            );
            assert_eq!(plan.node(inner).stats.estimated_rows, None);
            if kind == "analyze_verbose" {
                // 0.43 × 7 rows (18) or 0 × 7 (17), the scan's own figure.
                let (_, reported) = producers(&plan, inner)[0];
                assert_eq!(plan.node(inner).stats.actual_rows, reported.actual_rows);
                assert!(reported.estimated_rows.is_some());
            }
        }

        // Memoize is elided; the inner scan keeps its rows.
        let plan = fixture(version, "nestloop_memoize.analyze_verbose");
        let join = find(&plan, |op| matches!(op, Operator::Join { .. }));
        let inner = plan.node(join).inputs[1];
        assert_eq!(elided(&plan, inner), ["Memoize"]);
        assert_eq!(plan.node(inner).stats.actual_rows, known(65));

        // Lateral LIMIT 1: the reference is below the Limit.
        let plan = fixture(version, "lateral_limit.verbose");
        let limit = plan.node(plan.root).inputs[1];
        assert!(matches!(plan.node(limit).op, Operator::Limit { .. }));
        let scan = find(
            &plan,
            |op| matches!(op, Operator::Scan { source: ScanSource::Table(t), .. } if t == "public.u"),
        );
        assert!(scan < limit);
        let outer = |e: &Expr| matches!(e, Expr::OuterColumn { .. });
        assert!(filters(&plan, scan).iter().any(|f| contains(f, &outer)));

        // Two levels: t1.b refers to the enclosing loop's scope, not the nearest one's.
        for kind in ["verbose", "explain"] {
            let plan = fixture(version, &format!("two_level.{kind}"));
            let joins: Vec<_> = plan
                .nodes
                .iter()
                .enumerate()
                .filter_map(|(i, n)| match n.op {
                    Operator::Join {
                        correlation: Some(c),
                        ..
                    } => Some((i, c)),
                    _ => None,
                })
                .collect();
            // Ancestors have larger ids.
            let [(inner, _), (_, enclosing)] = joins[..] else {
                panic!("expected two dependent joins")
            };
            let inner = NodeId(inner);
            let t2 = plan.node(plan.node(inner).inputs[1]).inputs[0];
            let refs: Vec<_> = filters(&plan, t2).iter().collect();
            if kind == "verbose" {
                let expected = Expr::OuterColumn {
                    correlation: enclosing,
                    index: 1,
                };
                assert!(
                    refs.iter().any(|f| contains(f, &|e| *e == expected)),
                    "{refs:?}"
                );
            } else {
                // Without VERBOSE the correlations are found, the references unresolved.
                assert!(
                    refs.iter()
                        .any(|f| contains(f, &|e| *e == unresolved("t1.b")))
                );
            }
        }

        // Without parameters, a nested loop is an ordinary join.
        let plan = fixture(version, "cross_join.analyze_verbose");
        let join = find(&plan, |op| matches!(op, Operator::Join { .. }));
        assert!(matches!(
            plan.node(join).op,
            Operator::Join {
                correlation: None,
                ..
            }
        ));
    }
}

#[test]
fn subqueries() {
    for &version in Version::ALL {
        // Attached to the projection evaluating it, not to the Sort forwarding it.
        let plan = fixture(version, "scalar_subplan.analyze_verbose");
        let sort = plan.node(plan.root);
        assert!(matches!(sort.op, Operator::Sort { .. }) && sort.subqueries.is_empty());
        let projection = plan.node(sort.inputs[0]);
        assert!(matches!(projection.op, Operator::Projection { .. }));
        let [sub] = projection.subqueries.as_slice() else {
            panic!("expected one subquery")
        };
        assert!(sub.correlation.is_some());
        let mut stack = vec![sub.input];
        while let Some(id) = stack.pop() {
            assert_eq!(plan.node(id).stats.estimated_rows, None, "{version}");
            stack.extend(&plan.node(id).inputs);
        }

        // An InitPlan used by every partition scan is shared through a Cte.
        let plan = fixture(version, "initplan_partitions.verbose");
        let cte = find(&plan, |op| matches!(op, Operator::Cte { name: None }));
        assert_eq!(parents(&plan)[cte.0].len(), 3);

        // A hashed NOT IN SubPlan is uncorrelated and quantified.
        let plan = fixture(version, "not_in.verbose");
        let scan = plan.node(plan.root);
        assert_eq!(scan.subqueries[0].correlation, None);
        let quantified = |e: &Expr| {
            matches!(
                e,
                Expr::Quantified {
                    quantifier: Quantifier::Any,
                    subquery: 0,
                    column: 0,
                    ..
                }
            )
        };
        assert!(
            filters(&plan, plan.root)
                .iter()
                .any(|f| contains(f, &quantified))
        );
        assert!(
            plan.node(scan.subqueries[0].input)
                .stats
                .estimated_rows
                .is_some()
        );
    }
}

#[test]
fn rows() {
    let plan = |rows: &str| {
        format!(
            r#"[{{"Plan": {{"Node Type": "Nested Loop", "Join Type": "Inner", "Plan Rows": 3,
                "Actual Rows": 4.5, "Actual Loops": 1, "Plans": [
                {{"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "t",
                  "Alias": "t", "Plan Rows": 3, "Actual Rows": 3, "Actual Loops": 1}},
                {{"Node Type": "Seq Scan", "Parent Relationship": "Inner", "Relation Name": "u",
                  "Alias": "u", "Plan Rows": 2, "Actual Rows": {rows}, "Actual Loops": 3}}]}}}}]"#
        )
    };
    for (rows, total) in [("1.50", 5), ("1.49", 4), ("2", 6), ("0.33", 1)] {
        let p = postgres::parse(&plan(rows), Version::V18).unwrap();
        assert_eq!(p.nodes[1].stats.actual_rows, known(total), "{rows}");
        // A non-parameterized rescan keeps its estimate.
        assert_eq!(p.nodes[1].stats.estimated_rows, known(2));
    }

    // Rounded totals under rescans don't add up; verify skips them.
    let json = r#"[{"Plan": {"Node Type": "Nested Loop", "Join Type": "Inner", "Plan Rows": 6,
        "Actual Rows": 6, "Actual Loops": 1, "Plans": [
        {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "t",
         "Alias": "t", "Plan Rows": 2, "Actual Rows": 2, "Actual Loops": 1},
        {"Node Type": "Append", "Parent Relationship": "Inner", "Plan Rows": 3,
         "Actual Rows": 3, "Actual Loops": 2, "Plans": [
          {"Node Type": "Seq Scan", "Parent Relationship": "Member", "Relation Name": "u",
           "Alias": "u", "Plan Rows": 2, "Actual Rows": 2, "Actual Loops": 2},
          {"Node Type": "Seq Scan", "Parent Relationship": "Member", "Relation Name": "v",
           "Alias": "v", "Plan Rows": 2, "Actual Rows": 2, "Actual Loops": 2}]}]}}]"#;
    let p = postgres::parse(json, Version::V17).unwrap();
    let union = find(&p, |op| matches!(op, Operator::Union { .. }));
    assert_eq!(p.node(union).stats.actual_rows, known(6));
    let errors = verify(&p).unwrap_err();
    assert!(
        errors.iter().all(|e| e.kind == VerifyErrorKind::Schema),
        "{errors:?}"
    );

    for &version in Version::ALL {
        // A SubPlan that never ran.
        let plan = fixture(version, "tpch_q17.analyze_verbose");
        let join = find(&plan, |op| matches!(op, Operator::Join { .. }));
        let sub = plan.node(join).subqueries[0].input;
        assert_eq!(plan.node(sub).stats.actual_rows, known(0));

        // HAVING: the Aggregate gets Rows + Rows Removed by Filter.
        for kind in ["analyze", "analyze_verbose"] {
            let plan = fixture(version, &format!("group_having.{kind}"));
            let aggregate = find(&plan, |op| matches!(op, Operator::Aggregate { .. }));
            let node = plan.node(aggregate);
            assert_eq!(node.stats.actual_rows, known(7), "{version}/{kind}");
            assert_eq!(node.stats.estimated_rows, Some(Rows::Unknown));
            let filter = find(&plan, |op| matches!(op, Operator::Filter { .. }));
            assert_eq!(plan.node(filter).stats.actual_rows, known(6));
        }

        // A Sort under a Limit takes its input's rows; the reported ones stay in the source.
        let plan = fixture(version, "tpch_q03.analyze");
        let sort = find(&plan, |op| matches!(op, Operator::Sort { .. }));
        assert_eq!(plan.node(sort).stats.actual_rows, known(138));
        assert_eq!(producers(&plan, sort)[0].1.actual_rows, known(10));
    }
}

#[test]
fn alias_scans() {
    for &version in Version::ALL {
        // Projection [x.b] over Filter over the rename [x.b, x.c] over the Cte edge.
        let plan = fixture(version, "cte_filter.analyze_verbose");
        let projection = plan.node(plan.root);
        assert_eq!(
            projection.op,
            Operator::Projection {
                exprs: vec![Expr::Column(0)]
            }
        );
        let filter = plan.node(projection.inputs[0]);
        let Operator::Filter { predicate } = &filter.op else {
            panic!("expected a filter")
        };
        assert!(contains(predicate, &|e| *e == Expr::Column(1)));
        let rename = plan.node(filter.inputs[0]);
        assert_eq!(
            rename.op,
            Operator::Projection {
                exprs: vec![unresolved("x.b"), unresolved("x.c")]
            }
        );
        assert!(matches!(
            rename.origin,
            Origin::Engine { expanded: true, .. }
        ));
        assert!(matches!(
            plan.node(rename.inputs[0]).op,
            Operator::Cte { .. }
        ));
        // Rows + Rows Removed by Filter.
        assert_eq!(rename.stats.actual_rows, known(1000));
        assert_eq!(filter.stats.actual_rows, known(714));

        // A bare-column Output with no Filter: just the rename.
        let plan = fixture(version, "cte_bare.verbose");
        let rename = plan.node(plan.root);
        assert_eq!(
            rename.op,
            Operator::Projection {
                exprs: vec![unresolved("x.b"), unresolved("x.c")]
            }
        );
        assert!(matches!(
            plan.node(rename.inputs[0]).op,
            Operator::Cte { .. }
        ));

        // Without VERBOSE, the CTE Scan is an elided edge.
        let plan = fixture(version, "cte_bare.explain");
        let cte = plan.node(plan.root);
        assert!(matches!(cte.op, Operator::Cte { .. }));
        assert_eq!(elided(&plan, plan.root), ["CTE Scan"]);

        // A WorkTable Scan: the same chain over a WorkTable leaf.
        let plan = fixture(version, "recursive_union_all.analyze_verbose");
        let union = find(&plan, |op| matches!(op, Operator::RecursiveUnion { .. }));
        let projection = plan.node(plan.node(union).inputs[1]);
        let filter = plan.node(projection.inputs[0]);
        let rename = plan.node(filter.inputs[0]);
        assert_eq!(
            rename.op,
            Operator::Projection {
                exprs: vec![unresolved("r_1.n")]
            }
        );
        let leaf = plan.node(rename.inputs[0]);
        assert!(matches!(leaf.op, Operator::WorkTable { .. }));
        assert_eq!(leaf.stats, rename.stats);
    }
}

#[test]
fn projections() {
    for &version in Version::ALL {
        // An identity Output adds no projection.
        let plan = fixture(version, "nestloop_param.analyze_verbose");
        assert!(
            plan.nodes
                .iter()
                .all(|n| !matches!(n.op, Operator::Projection { .. }))
        );

        // A computed Output adds one; the primary gets the same figures.
        let plan = fixture(version, "lateral_select.analyze_verbose");
        let scan = find(
            &plan,
            |op| matches!(op, Operator::Scan { source: ScanSource::Table(t), .. } if t == "public.u"),
        );
        let parent = parents(&plan)[scan.0][0];
        let projection = plan.node(NodeId(parent));
        assert!(matches!(projection.op, Operator::Projection { .. }));
        assert!(matches!(projection.origin, Origin::Synthesized { .. }));
        assert_eq!(projection.stats, plan.node(scan).stats);
        assert!(matches!(
            plan.node(scan).stats.actual_rows,
            Some(Rows::Known(_))
        ));
        assert!(matches!(
            plan.node(scan).origin,
            Origin::Engine { expanded: true, .. }
        ));
    }
}

#[test]
fn grouping_sets() {
    for &version in Version::ALL {
        let plan = fixture(version, "grouping_rollup.verbose");
        let Operator::Aggregate {
            group_by,
            aggregates: Some(aggregates),
            grouping,
        } = &plan.node(plan.root).op
        else {
            panic!("expected an aggregate")
        };
        assert_eq!(group_by.len(), 2);
        assert_eq!(*grouping, Grouping::Sets(vec![vec![0, 1], vec![0], vec![]]));
        assert!(
            aggregates
                .iter()
                .any(|a| matches!(a, Expr::Function { name, .. } if name == "grouping"))
        );

        // Sorted: several sets per entry.
        let plan = fixture(version, "grouping_sets_sorted.verbose");
        let Operator::Aggregate { grouping, .. } = &plan.node(plan.root).op else {
            panic!("expected an aggregate")
        };
        assert_eq!(*grouping, Grouping::Sets(vec![vec![0], vec![], vec![1]]));
    }
}

#[test]
fn partitionwise_aggregation() {
    for &version in Version::ALL {
        for name in ["partitionwise_agg", "partitionwise_agg_parallel"] {
            let plan = fixture(version, &format!("{name}.analyze_verbose"));
            let aggregate = plan.node(plan.root);
            assert!(matches!(aggregate.op, Operator::Aggregate { .. }));
            let partials = producers(&plan, plan.root)
                .iter()
                .filter(|(n, _)| *n == "Aggregate")
                .count();
            assert_eq!(partials, 4, "{version}/{name}: finalize and 3 partials");
            let union = plan.node(aggregate.inputs[0]);
            assert_eq!(union.op, Operator::Union { all: true });
            let sum: u64 = union
                .inputs
                .iter()
                .map(|&i| {
                    assert!(matches!(plan.node(i).op, Operator::Scan { .. }));
                    match plan.node(i).stats.actual_rows {
                        Some(Rows::Known(n)) => n,
                        other => panic!("{other:?}"),
                    }
                })
                .sum();
            assert_eq!(union.stats.actual_rows, known(sum));
            // The Append counted partial groups.
            let (source, stats) = producers(&plan, aggregate.inputs[0])[0];
            assert_eq!(source, "Append");
            assert_ne!(stats.actual_rows, known(sum));
        }
    }
}

#[test]
fn recursive_ctes() {
    for &version in Version::ALL {
        for name in ["recursive_union_all", "recursive_union", "recursive_twice"] {
            for kind in ["explain", "analyze_verbose"] {
                let plan = fixture(version, &format!("{name}.{kind}"));
                let union = find(&plan, |op| matches!(op, Operator::RecursiveUnion { .. }));
                let node = plan.node(union);
                let Operator::RecursiveUnion { id, mode: None } = node.op else {
                    panic!("mode reported")
                };
                let cte = parents(&plan)[union.0][0];
                assert!(matches!(
                    plan.nodes[cte].op,
                    Operator::Cte { name: Some(_) }
                ));
                assert!(matches!(plan.node(node.inputs[0]).op, Operator::Values));
                let tables: Vec<_> = (0..plan.nodes.len())
                    .filter(|&i| plan.nodes[i].op == Operator::WorkTable { id })
                    .collect();
                assert_eq!(tables.len(), 1);
                assert!(tables[0] <= node.inputs[1].0);
                if kind.starts_with("analyze") {
                    let rows = |id: NodeId| match plan.node(id).stats.actual_rows {
                        Some(Rows::Known(n)) => n,
                        other => panic!("{other:?}"),
                    };
                    assert!(rows(union) >= rows(node.inputs[0]));
                }
            }
        }
        let plan = fixture(version, "recursive_twice.verbose");
        let cte = find(&plan, |op| matches!(op, Operator::Cte { .. }));
        assert_eq!(parents(&plan)[cte.0].len(), 2);
    }
}

#[test]
fn rows_from() {
    for &version in Version::ALL {
        let plan = fixture(version, "rows_from.analyze_verbose");
        let scan = plan.node(plan.root);
        assert_eq!(
            filters(&plan, plan.root),
            &[] as &[Expr],
            "{version}: no filters"
        );
        assert!(matches!(
            &scan.op,
            Operator::Scan { source: ScanSource::RowsFrom(names), .. }
                if names == &["generate_series", "json_to_record"]
        ));
        assert_eq!(scan.stats.actual_rows, known(3));

        let plan = fixture(version, "rows_from.explain");
        assert!(matches!(
            &plan.node(plan.root).op,
            Operator::Scan { source: ScanSource::RowsFrom(names), .. } if names.is_empty()
        ));
    }
}

#[test]
fn join_conditions() {
    // A reversed condition is mirrored to the sides; one that doesn't split goes to
    // `filter`.
    let json = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Inner",
        "Hash Cond": "((u.a > t.a) AND ((t.a + u.a) = 1))", "Output": ["t.a", "u.a"], "Plans": [
        {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "t",
         "Alias": "t", "Output": ["t.a"]},
        {"Node Type": "Hash", "Parent Relationship": "Inner", "Output": ["u.a"], "Plans": [
            {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "u",
             "Alias": "u", "Output": ["u.a"]}]}]}}]"#;
    let plan = postgres::parse(json, Version::V18).unwrap();
    let Operator::Join { on, filter, .. } = &plan.node(plan.root).op else {
        panic!("expected a join")
    };
    assert_eq!(on.len(), 1);
    assert_eq!(
        (&on[0].left, on[0].op, &on[0].right),
        (&Expr::Column(0), lpir::BinaryOp::Lt, &Expr::Column(0))
    );
    assert_eq!(filter.len(), 1);
    assert_eq!(elided(&plan, plan.node(plan.root).inputs[1]), ["Hash"]);

    // An unknown join type is a format error.
    let json = json.replace("\"Inner\"", "\"Sideways\"");
    let err = postgres::parse(&json, Version::V18).unwrap_err();
    assert!(matches!(err, Error::Format { .. }), "{err}");
}

#[test]
fn index_order_by() {
    // A KNN index scan expands into a synthesized Sort over the primary Scan.
    let json = r#"[{"Plan": {"Node Type": "Limit", "Plan Rows": 5, "Output": ["t.a"], "Plans": [
        {"Node Type": "Index Scan", "Parent Relationship": "Outer", "Relation Name": "t",
         "Alias": "t", "Plan Rows": 100, "Output": ["t.a"],
         "Order By": "(t.p <-> '(0,0)'::point)"}]}}]"#;
    let plan = postgres::parse(json, Version::V18).unwrap();
    let sort = plan.node(plan.node(plan.root).inputs[0]);
    let Operator::Sort { order_by } = &sort.op else {
        panic!("expected a sort")
    };
    assert!(matches!(&order_by[0].expr, Expr::Function { name, .. } if name == "<->"));
    assert!(matches!(sort.origin, Origin::Synthesized { .. }));
    let scan = plan.node(sort.inputs[0]);
    assert!(matches!(scan.origin, Origin::Engine { expanded: true, .. }));
    assert_eq!(
        (sort.stats, scan.stats),
        (
            scan.stats,
            Stats {
                estimated_rows: known(100),
                actual_rows: None
            }
        )
    );
}
