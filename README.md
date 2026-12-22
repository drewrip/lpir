# lpir

```rust
use lpir::{duckdb, postgres};

// JSON from `EXPLAIN (FORMAT JSON) ...` or `EXPLAIN (ANALYZE, FORMAT JSON) ...`.
let plan = duckdb::parse(&json, "2.0".parse()?)?;
// JSON from `EXPLAIN ([ANALYZE, ][VERBOSE, ]FORMAT JSON) ...`.
let plan = postgres::parse(&json, "18".parse()?)?;
println!("{plan}");
let result = lpir::verify(&plan);
```

## CLI

```sh
cargo build --release -p lpir-cli
lpir-cli convert duckdb --list-versions
lpir-cli convert duckdb --engine-version 1.5 plan.json [-o plan.lpir.json] [--emit pretty|json] [--compact] [--verify]
lpir-cli convert postgres --list-versions
lpir-cli convert postgres --engine-version 18 plan.json [-o plan.lpir.json] [--emit pretty|json] [--compact] [--verify]
```
