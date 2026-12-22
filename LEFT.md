# Left out

What the adapters deliberately leave unsupported or lossy, why, and what supporting it
would need.

- **PostgreSQL `LockRows`, `ModifyTable` (DML), `Custom Scan`, `Named Tuplestore Scan`,
  foreign join/aggregate pushdown** (`Foreign Scan` without `Relation Name`): the IR covers
  read-only queries, and these nodes' semantics are extension- or side-effect-specific.
  Needs: IR operators for row locking, writes and remote subplans.
- **DuckDB `POSITIONAL JOIN`**: it zips tables by physical position, which isn't a logical
  property and isn't clearly defined in the engine. Needs: an engine-defined row order the
  IR could reference.
- **Recursion modes** (`UNION` vs `UNION ALL`, DuckDB's `USING KEY`): neither engine prints
  them, so `RecursiveUnion.mode` is `None`. Needs: engines reporting the mode.
- **PostgreSQL ≤ 16**: older JSON formats print parameters (`$0`) instead of
  `(InitPlan 1).col1` and differ in node details. Needs: a `FormatSpec` per version and
  fixtures.
- **PostgreSQL `Limit` counts and offsets**: `EXPLAIN` doesn't print them. Needs: the
  engine reporting them.
- **Index-implied ordering**: an `ORDER BY` satisfied by an index scan isn't represented,
  because the plan doesn't say whether the order was relied on. Needs: an ordering property
  in the IR, plus the engine reporting required orderings.
- **Rounded rescan totals**: PostgreSQL reports per-loop averages (rounded to integers in
  17, two decimals in 18), so `actual_rows` is approximate when `Actual Loops > 1`. Needs:
  the engine reporting totals.
- **PostgreSQL 17 window definitions**: 17 prints `OVER (?)`, so window expressions are
  `Opaque`. Needs: 18's `Window` definitions (or a newer 17 minor reporting them).
