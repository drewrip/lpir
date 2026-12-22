#!/usr/bin/env bash
# Captures DuckDB EXPLAIN / EXPLAIN ANALYZE JSON fixtures.
# Usage: generate.sh <duckdb-binary> <1.5|2.0>
set -euo pipefail

if [ $# -ne 2 ]; then
    echo "usage: $0 <duckdb-binary> <1.5|2.0>" >&2
    exit 1
fi
duckdb=$1
version=$2
case $version in
    1.5) flags="" ;;
    2.0) flags="-no-agent" ;;
    *) echo "unknown version: $version" >&2; exit 1 ;;
esac

out="$(cd "$(dirname "$0")" && pwd)/$version"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"

run() {
    # shellcheck disable=SC2086
    "$duckdb" $flags -list -noheader db.duckdb -c "$1"
}

# Keeps only the JSON value: from the first line opening at column 0 to the matching close.
strip() {
    awk '/^[[{]/ { p = 1 } p { print } p && /^[]}]$/ { exit }'
}

# capture <name> <sql> [explain-only]
capture() {
    run "EXPLAIN (FORMAT JSON) $2" | strip > "$out/$1.explain.json"
    if [ "${3:-}" != explain-only ]; then
        run "EXPLAIN (ANALYZE, FORMAT JSON) $2" | strip > "$out/$1.analyze.json"
    fi
}

run "
CALL dbgen(sf = 0.01);
CREATE TABLE t (a INT, b VARCHAR);
INSERT INTO t SELECT i, 'b' || (i % 7) FROM range(1000) r(i);
CREATE TABLE u (a INT, c DOUBLE);
INSERT INTO u SELECT i * 2, i FROM range(1000) r(i);
COPY t TO 't.parquet' (FORMAT parquet);
" > /dev/null

for q in 1 2 3 4 5 6 10 18 21; do
    sql=$(run "SELECT query FROM tpch_queries() WHERE query_nr = $q")
    capture "$(printf 'tpch_q%02d' "$q")" "$sql"
done

capture window "SELECT a, b, row_number() OVER (PARTITION BY b ORDER BY a) FROM t"
capture union_all "SELECT a FROM t UNION ALL SELECT a FROM u"
capture union "SELECT a FROM t UNION SELECT a FROM u"
capture except "SELECT a FROM t EXCEPT SELECT a FROM u"
capture left_join_filter "SELECT * FROM t LEFT JOIN u ON t.a = u.a AND u.c > 400"
capture full_join "SELECT * FROM t FULL JOIN u ON t.a = u.a"
capture cross_product "SELECT count(*) FROM t, u"
capture correlated_in "SELECT * FROM t WHERE a IN (SELECT a FROM u WHERE u.c > t.a)"
# The extra conjunct makes 1.5 plan a LEFT_DELIM_JOIN; the plain form gives a RIGHT_DELIM_JOIN.
capture correlated_exists "SELECT * FROM t WHERE EXISTS (SELECT * FROM u WHERE u.a = t.a AND u.c + t.a > 400)"
capture order_limit_offset "SELECT * FROM t ORDER BY a DESC LIMIT 10 OFFSET 3"
capture limit "SELECT * FROM t LIMIT 7"
capture limit_percent "SELECT * FROM t LIMIT 10 PERCENT"
capture order_drops_columns "SELECT c FROM u WHERE c > 2 ORDER BY a + 1"
capture alias_collision "SELECT a + 1 AS a, b FROM t"
capture mixed_filter "SELECT * FROM t WHERE a > 3 AND a IN (5, 7, 9, 11)"
capture cte_materialized "WITH c AS MATERIALIZED (SELECT a, b FROM t WHERE a < 10) SELECT * FROM c x JOIN c y ON x.a = y.a"
capture cte_inlined "WITH c AS (SELECT a FROM t WHERE a < 10) SELECT * FROM c x, c y WHERE x.a = y.a"
capture grouping_sets "SELECT a, b, count(*) FROM t GROUP BY GROUPING SETS ((a), (b))"
capture range "SELECT * FROM range(10)"
capture read_parquet "SELECT * FROM read_parquet('t.parquet') WHERE a > 5"
capture unnest "SELECT unnest([1, 2, 3])"
capture unnest_lateral "SELECT * FROM t, unnest([t.a, t.a + 1]) x(v)"
capture sample_reservoir "SELECT * FROM t USING SAMPLE 10"
capture sample_bernoulli "SELECT * FROM t USING SAMPLE 10% (bernoulli)"
capture tablesample "SELECT * FROM t TABLESAMPLE 10%"
capture asof_join "SELECT * FROM t ASOF JOIN u ON t.a >= u.a"
capture positional_join "SELECT * FROM t POSITIONAL JOIN u"
capture values "VALUES (1, 'x'), (2, 'y')" explain-only
capture cast_alias "SELECT CAST(a AS BIGINT) AS x, b::VARCHAR AS y, a * 2 FROM t"
capture grouping_rollup "SELECT a, b, count(*) FROM t GROUP BY ROLLUP (a, b)"
capture grouping_cube "SELECT a, b, count(*), GROUPING(a, b) FROM t GROUP BY CUBE (a, b)"
capture recursive_union_all "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT * FROM r"
capture recursive_union "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT (n + 1) % 4 FROM r) SELECT * FROM r"
capture recursive_twice "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT * FROM r r1 JOIN r r2 ON r1.n = r2.n + 1"
