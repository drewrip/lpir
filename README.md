# lpir

```rust
use lpir::duckdb::{self, FormatVersion};

// JSON from `EXPLAIN (FORMAT JSON) ...` or `EXPLAIN (ANALYZE, FORMAT JSON) ...`.
let plan = duckdb::parse(&json, FormatVersion::V2)?;
println!("{plan}");
let result = lpir::verify(&plan);
```
