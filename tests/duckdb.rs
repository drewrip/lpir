use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use lpir::duckdb::{self, Error, Version};
use lpir::{
    BinaryOp, Expr, Fetch, Grouping, Literal, NodeId, Operator, Origin, Plan, Rows, Stats,
    VerifyErrorKind, verify,
};

fn dir(version: Version) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/duckdb")
        .join(version.to_string())
}

/// Fixtures that are expected to fail: `POSITIONAL_SCAN` is unsupported.
const EXPECTED_FAILURES: &str = "positional_join.";

/// Every fixture file with its version, except expected failures.
fn fixtures() -> Vec<(PathBuf, Version)> {
    let mut all = Vec::new();
    for &version in Version::ALL {
        let mut files: Vec<_> = fs::read_dir(dir(version))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .filter(|p| !p.to_string_lossy().contains(EXPECTED_FAILURES))
            .collect();
        files.sort();
        all.extend(files.into_iter().map(|f| (f, version)));
    }
    assert!(all.len() > 100, "fixtures missing");
    all
}

fn fixture(version: Version, name: &str) -> Plan {
    let json = fs::read_to_string(dir(version).join(format!("{name}.json"))).unwrap();
    duckdb::parse(&json, version).unwrap()
}

fn non_output_rows(version: Version) -> &'static [&'static str] {
    match version {
        Version::V1_5 => &["LEFT_DELIM_JOIN", "RIGHT_DELIM_JOIN", "DELIM_SCAN", "CTE"],
        Version::V2_0 => &["UNION", "CTE"],
    }
}

fn parents(plan: &Plan) -> Vec<Vec<usize>> {
    let mut parents = vec![Vec::new(); plan.nodes.len()];
    for (i, node) in plan.nodes.iter().enumerate() {
        for input in &node.inputs {
            parents[input.0].push(i);
        }
    }
    parents
}

/// The node's producing engine operators and their own figures. For a synthesized node,
/// the operator it was expanded from: found below it in an expansion chain, or above it
/// for a synthesized `Cte`.
fn producers(plan: &Plan, id: usize, parents: &[Vec<usize>]) -> Vec<(String, Stats)> {
    let node = &plan.nodes[id];
    let expanded_from = match &node.origin {
        Origin::Engine { sources, .. } => {
            return sources
                .iter()
                .filter(|s| !s.elided)
                .map(|s| (s.name.clone(), s.stats))
                .collect();
        }
        Origin::Synthesized { expanded_from } => expanded_from,
    };
    let upward = matches!(node.op, Operator::Cte { .. });
    let mut queue = VecDeque::from([id]);
    while let Some(i) = queue.pop_front() {
        if let Origin::Engine { sources, .. } = &plan.nodes[i].origin
            && let Some(s) = sources
                .iter()
                .find(|s| !s.elided && s.name == *expanded_from)
        {
            return vec![(s.name.clone(), s.stats)];
        }
        if upward {
            queue.extend(&parents[i]);
        } else {
            queue.extend(plan.nodes[i].inputs.iter().map(|n| n.0));
        }
    }
    panic!("no producer for @{id}");
}

#[test]
fn version_from_str() {
    for (s, v) in [
        ("1.5", Version::V1_5),
        ("1.5.0", Version::V1_5),
        ("v1.5.3", Version::V1_5),
        ("2.0", Version::V2_0),
        ("v2.0.1", Version::V2_0),
    ] {
        assert_eq!(s.parse::<Version>().unwrap(), v, "{s}");
    }
    for s in ["1.4", "2.1", "1", "v1.5.x", "", "1.50", "1.5."] {
        let err = s.parse::<Version>().unwrap_err();
        assert!(
            matches!(&err, Error::UnsupportedVersion(v) if v == s),
            "{s}: {err}"
        );
    }
    for &v in Version::ALL {
        assert_eq!(v.to_string().parse::<Version>().unwrap(), v);
    }
}

#[test]
fn every_fixture_parses_and_holds_invariants() {
    for (path, version) in fixtures() {
        let name = path.display();
        let json = fs::read_to_string(&path).unwrap();
        let plan = duckdb::parse(&json, version).unwrap_or_else(|e| panic!("{name}: {e}"));

        let errors = verify(&plan).expect_err("names-only plans fail schema checks");
        let bad: Vec<_> = errors
            .iter()
            .filter(|e| e.kind != VerifyErrorKind::Schema)
            .collect();
        assert!(bad.is_empty(), "{name}: {bad:?}");

        let analyze = path.to_string_lossy().ends_with(".analyze.json");
        let parents = parents(&plan);
        for (id, node) in plan.nodes.iter().enumerate() {
            let producers = producers(&plan, id, &parents);
            if producers.iter().any(|(_, s)| s.estimated_rows.is_some()) {
                assert!(
                    node.stats.estimated_rows.is_some(),
                    "{name}: @{id} lost its estimate"
                );
            }
            let reports_output = producers
                .iter()
                .any(|(op, _)| !non_output_rows(version).contains(&op.as_str()));
            if analyze && reports_output {
                assert!(
                    node.stats.actual_rows.is_some(),
                    "{name}: @{id} lost its rows"
                );
            }
        }

        if analyze {
            let other = match version {
                Version::V1_5 => Version::V2_0,
                Version::V2_0 => Version::V1_5,
            };
            let err = duckdb::parse(&json, other).unwrap_err();
            assert!(matches!(err, Error::Format { .. }), "{name}: {err}");
        }
    }
}

#[test]
fn serde_round_trip() {
    for (path, version) in fixtures() {
        let plan = duckdb::parse(&fs::read_to_string(&path).unwrap(), version).unwrap();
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
        for name in [
            "tpch_q03.explain",
            "tpch_q03.analyze",
            "cte_materialized.analyze",
            "correlated_exists.analyze",
        ] {
            let expected =
                fs::read_to_string(dir(version).join(format!("{name}.expected"))).unwrap();
            let actual = fixture(version, name).to_string();
            assert_eq!(actual, expected, "{version}/{name}");
        }
    }
}

#[test]
fn unsupported_operators() {
    let json = fs::read_to_string(dir(Version::V1_5).join("tpch_q03.explain.json")).unwrap();
    let json = json.replace("\"name\": \"FILTER\"", "\"name\": \"FANCY_FILTER\"");
    let err = duckdb::parse(&json, Version::V1_5).unwrap_err();
    assert!(
        matches!(&err, Error::UnsupportedOperator { name, .. } if name == "FANCY_FILTER"),
        "{err}"
    );

    for &version in Version::ALL {
        for kind in ["explain", "analyze"] {
            let path = dir(version).join(format!("{EXPECTED_FAILURES}{kind}.json"));
            let err = duckdb::parse(&fs::read_to_string(path).unwrap(), version).unwrap_err();
            assert!(
                matches!(&err, Error::UnsupportedOperator { name, .. } if name == "POSITIONAL_SCAN"),
                "{err}"
            );
        }
    }

    // A REC_CTE_SCAN without its REC_CTE, and a REC_CTE without a REC_CTE_SCAN.
    let scan = r#"{"name": "REC_CTE_SCAN", "children": [], "extra_info": {"CTE Index": "0"}}"#;
    let dummy = r#"{"name": "DUMMY_SCAN", "children": [], "extra_info": {}}"#;
    let rec_cte = |step: &str| {
        format!(
            r#"[{{"name": "REC_CTE", "extra_info": {{"CTE Name": "r", "Table Index": "0"}},
                "children": [{dummy}, {step}]}}]"#
        )
    };
    for json in [format!("[{scan}]"), rec_cte(dummy)] {
        let err = duckdb::parse(&json, Version::V2_0).unwrap_err();
        assert!(matches!(err, Error::Format { .. }), "{err}");
    }
    assert!(duckdb::parse(&rec_cte(scan), Version::V2_0).is_ok());
}

#[test]
fn recursive_ctes() {
    for &version in Version::ALL {
        for name in [
            "recursive_union_all.analyze",
            "recursive_union.analyze",
            "recursive_twice.analyze",
        ] {
            let plan = fixture(version, name);
            let union = find(&plan, |op| matches!(op, Operator::RecursiveUnion { .. }));
            let node = plan.node(union);
            let Operator::RecursiveUnion { id, mode: None } = node.op else {
                panic!("{version}/{name}: mode reported")
            };
            let base = plan.node(node.inputs[0]);
            assert!(
                matches!(base.op, Operator::Projection { .. }),
                "{version}/{name}"
            );
            let (Some(Rows::Known(rows)), Some(Rows::Known(base_rows))) =
                (node.stats.actual_rows, base.stats.actual_rows)
            else {
                panic!("{version}/{name}: rows missing")
            };
            assert!(rows >= base_rows, "{version}/{name}");

            // Exactly one WorkTable, in the step.
            let tables: Vec<_> = (0..plan.nodes.len())
                .filter(|&i| plan.nodes[i].op == Operator::WorkTable { id })
                .collect();
            assert_eq!(tables.len(), 1, "{version}/{name}");
            let mut step = vec![node.inputs[1]];
            let mut found = false;
            while let Some(i) = step.pop() {
                found |= i.0 == tables[0];
                step.extend(&plan.node(i).inputs);
            }
            assert!(found, "{version}/{name}");
        }
        // Read twice: the union is under a shared Cte.
        let plan = fixture(version, "recursive_twice.analyze");
        let union = find(&plan, |op| matches!(op, Operator::RecursiveUnion { .. }));
        let cte = parents(&plan)[union.0][0];
        assert!(matches!(plan.nodes[cte].op, Operator::Cte { .. }));
        assert_eq!(parents(&plan)[cte].len(), 2);
    }
}

fn aggregates(plan: &Plan) -> Vec<(&str, &Grouping, bool)> {
    plan.nodes
        .iter()
        .filter_map(|n| {
            let Operator::Aggregate { grouping, .. } = &n.op else {
                return None;
            };
            let Origin::Engine { sources, .. } = &n.origin else {
                return None;
            };
            let name = sources.iter().find(|s| !s.elided).unwrap().name.as_str();
            Some((name, grouping, n.schema.is_some()))
        })
        .collect()
}

#[test]
fn duckdb_1_5_grouping_sets() {
    let v = Version::V1_5;
    // Printed like GROUP BY a, b: the sets and GROUPING() columns are unknown.
    for name in ["grouping_sets", "grouping_rollup", "grouping_cube"] {
        let plan = fixture(v, &format!("{name}.analyze"));
        assert_eq!(
            aggregates(&plan),
            [("HASH_GROUP_BY", &Grouping::Unknown, false)],
            "{name}"
        );
    }
    // Proven single: perfect hash, compressed materialization, the delim join's D.
    let plan = fixture(v, "tpch_q01.analyze");
    assert_eq!(
        aggregates(&plan),
        [("PERFECT_HASH_GROUP_BY", &Grouping::Single, true)]
    );
    let plan = fixture(v, "tpch_q03.analyze");
    assert_eq!(
        aggregates(&plan),
        [("HASH_GROUP_BY", &Grouping::Single, true)]
    );
    let plan = fixture(v, "correlated_exists.analyze");
    assert_eq!(
        aggregates(&plan),
        [("HASH_GROUP_BY", &Grouping::Single, true)]
    );

    // 2.0 spells grouping sets out as CTEs and a UNION.
    for (path, version) in fixtures() {
        if version == Version::V2_0 {
            let plan = duckdb::parse(&fs::read_to_string(&path).unwrap(), version).unwrap();
            for (_, grouping, _) in aggregates(&plan) {
                assert_eq!(grouping, &Grouping::Single, "{}", path.display());
            }
        }
    }
}

#[test]
fn materialized_cte_is_shared() {
    for &version in Version::ALL {
        let plan = fixture(version, "cte_materialized.analyze");
        let id = plan
            .nodes
            .iter()
            .position(|n| matches!(&n.op, Operator::Cte { name: Some(c) } if c == "c"))
            .unwrap();
        assert_eq!(parents(&plan)[id].len(), 2);
        let cte = &plan.nodes[id];
        let Origin::Engine { sources, .. } = &cte.origin else {
            panic!("engine origin expected")
        };
        let sources: Vec<_> = sources
            .iter()
            .map(|s| (s.name.as_str(), s.elided))
            .collect();
        assert_eq!(
            sources,
            [("CTE", false), ("CTE_SCAN", true), ("CTE_SCAN", true)]
        );
        assert_eq!(cte.stats, plan.node(cte.inputs[0]).stats);
        assert_eq!(cte.stats.actual_rows, Some(Rows::Known(10)));
    }
}

#[test]
fn duckdb_1_5_delim_join_becomes_dag() {
    let plan = fixture(Version::V1_5, "correlated_exists.analyze");
    let parents = parents(&plan);
    let join = plan.node(plan.root);
    let Origin::Engine { sources, .. } = &join.origin else {
        panic!("engine origin expected")
    };
    let producers: Vec<_> = sources.iter().filter(|s| !s.elided).collect();
    assert_eq!(
        producers
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["LEFT_DELIM_JOIN", "HASH_JOIN"]
    );
    assert_eq!(join.stats.actual_rows, producers[1].stats.actual_rows);
    assert_eq!(join.stats.actual_rows, Some(Rows::Known(366)));

    // O is wrapped in a synthesized Cte read by the join and the distinct aggregate.
    let cte = join.inputs[0];
    assert!(matches!(plan.node(cte).op, Operator::Cte { name: None }));
    assert!(matches!(
        &plan.node(cte).origin,
        Origin::Synthesized { expanded_from } if expanded_from == "LEFT_DELIM_JOIN"
    ));
    let aggregate = plan
        .nodes
        .iter()
        .position(|n| matches!(n.op, Operator::Aggregate { .. }))
        .unwrap();
    let mut readers = parents[cte.0].clone();
    readers.sort();
    assert_eq!(readers, [aggregate, plan.root.0]);

    // The DELIM_SCAN is an edge to the aggregate, recorded on it as elided.
    let Origin::Engine { sources, .. } = &plan.nodes[aggregate].origin else {
        panic!("engine origin expected")
    };
    assert!(sources.iter().any(|s| s.name == "DELIM_SCAN" && s.elided));
    let reader = parents[aggregate][0];
    assert!(matches!(plan.nodes[reader].op, Operator::Join { .. }));
}

fn find(plan: &Plan, pred: impl Fn(&Operator) -> bool) -> NodeId {
    NodeId(plan.nodes.iter().position(|n| pred(&n.op)).unwrap())
}

fn unresolved(name: &str) -> Expr {
    Expr::UnresolvedColumn(name.to_string())
}

#[test]
fn binding() {
    // An alias collision keeps the projection, with unresolved items.
    let plan = fixture(Version::V1_5, "alias_collision.explain");
    let root = plan.node(plan.root);
    assert_eq!(
        root.op,
        Operator::Projection {
            exprs: vec![unresolved("a"), unresolved("b")]
        }
    );

    // A name matching two fields stays unresolved.
    let json = r##"[{"name": "FILTER", "extra_info": {"Expression": "(a > 1)"}, "children": [
        {"name": "PROJECTION", "extra_info": {"Projections": ["#0", "#0"]}, "children": [
            {"name": "SEQ_SCAN", "children": [], "extra_info": {"Table": "t", "Projections": "a"}}]}]}]"##;
    let plan = duckdb::parse(json, Version::V1_5).unwrap();
    let gt = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(unresolved("a")),
        right: Box::new(Expr::Literal(Literal::Number("1".into()))),
    };
    assert_eq!(plan.node(plan.root).op, Operator::Filter { predicate: gt });

    // Text with `#N` is relative to its own input: it never names a field upstream.
    let json = r##"[{"name": "PROJECTION", "extra_info": {"Projections": ["CAST(#0 AS INTEGER)"]}, "children": [
        {"name": "PROJECTION", "extra_info": {"Projections": ["CAST(#0 AS INTEGER)"]}, "children": [
            {"name": "SEQ_SCAN", "children": [], "extra_info": {"Table": "t", "Projections": "a"}}]}]}]"##;
    let plan = duckdb::parse(json, Version::V1_5).unwrap();
    let Operator::Projection { exprs } = &plan.node(plan.root).op else {
        panic!("expected a projection")
    };
    assert!(matches!(&exprs[..], [Expr::Cast { expr, .. }] if **expr == Expr::Column(0)));

    // A whole-text match binds to the aggregate output.
    let json = r##"[{"name": "ORDER_BY", "extra_info": {"Order By": "count_star() DESC"}, "children": [
        {"name": "PERFECT_HASH_GROUP_BY", "extra_info": {"Groups": "#0", "Aggregates": "count_star()"}, "children": [
            {"name": "SEQ_SCAN", "children": [], "extra_info": {"Table": "t", "Projections": "a"}}]}]}]"##;
    let plan = duckdb::parse(json, Version::V1_5).unwrap();
    let Operator::Sort { order_by } = &plan.node(plan.root).op else {
        panic!("expected a sort")
    };
    assert_eq!(order_by[0].expr, Expr::Column(1));
    assert!(!order_by[0].ascending);
}

#[test]
fn rewrites() {
    // An identity projection over a join (unknown schema) is kept, with bound ordinals.
    let plan = fixture(Version::V1_5, "tpch_q03.explain");
    let projection = plan
        .nodes
        .iter()
        .find(|n| {
            matches!(n.op, Operator::Projection { .. })
                && matches!(plan.node(n.inputs[0]).op, Operator::Join { .. })
        })
        .unwrap();
    assert_eq!(
        projection.op,
        Operator::Projection {
            exprs: (0..5).map(Expr::Column).collect()
        }
    );
    assert_eq!(projection.schema, None);

    // TOP_N with Offset: Limit (reported rows) over a primary Sort (its input's rows).
    let plan = fixture(Version::V2_0, "order_limit_offset.analyze");
    let limit = find(&plan, |op| matches!(op, Operator::Limit { .. }));
    let limit = plan.node(limit);
    assert_eq!(
        limit.op,
        Operator::Limit {
            offset: Some(3),
            fetch: Some(Fetch::Rows(10))
        }
    );
    assert_eq!(
        limit.origin,
        Origin::Synthesized {
            expanded_from: "TOP_N".into()
        }
    );
    let known = |e, a| Stats {
        estimated_rows: Some(Rows::Known(e)),
        actual_rows: Some(Rows::Known(a)),
    };
    assert_eq!(limit.stats, known(10, 10));
    let sort = plan.node(limit.inputs[0]);
    assert!(matches!(sort.op, Operator::Sort { .. }));
    assert!(matches!(sort.origin, Origin::Engine { expanded: true, .. }));
    assert_eq!(sort.stats, known(1000, 1000));

    // A mixed optional scan filter: InexactFilter over a Scan keeping the exact filter.
    for &version in Version::ALL {
        let plan = fixture(version, "mixed_filter.analyze");
        let inexact = find(&plan, |op| matches!(op, Operator::InexactFilter { .. }));
        let scan = plan.node(plan.node(inexact).inputs[0]);
        let gt = Expr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(Expr::Column(0)),
            right: Box::new(Expr::Literal(Literal::Number("3".into()))),
        };
        assert!(matches!(&scan.op, Operator::Scan { filters, .. } if *filters == [gt]));
        let unknown = Stats {
            estimated_rows: Some(Rows::Unknown),
            actual_rows: Some(Rows::Unknown),
        };
        assert_eq!(scan.stats, unknown, "{version}");
        assert_eq!(plan.node(inexact).stats, known(200, 996));
    }
}
