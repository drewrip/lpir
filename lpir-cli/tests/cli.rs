use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use lpir::Plan;
use lpir::duckdb::{self, Version};

fn fixture(version: &str, name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/fixtures/duckdb")
        .join(version)
        .join(name)
}

const Q03: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tests/fixtures/duckdb/1.5/tpch_q03.analyze.json"
);

/// A fresh, empty directory for one test's output files.
fn out_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lpir-cli"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.unwrap_or_default())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// Runs `convert duckdb` with `args`, expecting success; returns stdout.
fn convert(args: &[&str]) -> String {
    convert_stdin(args, None)
}

fn convert_stdin(args: &[&str], stdin: Option<&[u8]>) -> String {
    let out = run(&[&["convert", "duckdb"], args].concat(), stdin);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn code(args: &[&str]) -> (i32, String) {
    let out = run(&[&["convert", "duckdb"], args].concat(), None);
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn pretty_stdout_matches_expected() {
    for version in ["1.5", "2.0"] {
        for name in ["tpch_q03.explain", "cte_materialized.analyze"] {
            let input = fixture(version, &format!("{name}.json"));
            let expected = fs::read_to_string(fixture(version, &format!("{name}.expected")));
            let stdout = convert(&["--engine-version", version, path(&input)]);
            assert_eq!(stdout, expected.unwrap(), "{version}/{name}");
        }
    }
}

#[test]
fn json_output_round_trips() {
    let dir = out_dir("json_output_round_trips");
    let out = dir.join("out.json");
    let stdout = convert(&["--engine-version", "1.5", Q03, "-o", path(&out)]);
    assert_eq!(stdout, "");
    let written = fs::read_to_string(&out).unwrap();
    assert!(written.ends_with("}\n"));
    let expected = duckdb::parse(&fs::read_to_string(Q03).unwrap(), Version::V1_5).unwrap();
    assert_eq!(serde_json::from_str::<Plan>(&written).unwrap(), expected);
}

#[test]
fn emit_inferred_from_extension_unless_given() {
    let dir = out_dir("emit_inferred_from_extension_unless_given");
    let txt = dir.join("out.txt");
    let pretty = convert(&["--engine-version", "1.5", Q03]);
    convert(&["--engine-version", "1.5", Q03, "-o", path(&txt)]);
    assert_eq!(fs::read_to_string(&txt).unwrap(), pretty);

    let json = dir.join("out.json");
    convert(&["--engine-version", "1.5", Q03, "-o", path(&json)]);
    let args = ["--engine-version", "1.5", Q03, "--emit", "json"];
    convert(&[&args[..], &["-o", path(&txt)]].concat());
    assert_eq!(
        fs::read_to_string(&txt).unwrap(),
        fs::read_to_string(&json).unwrap()
    );
}

#[test]
fn compact() {
    let args = ["--engine-version", "1.5", Q03, "--compact"];
    let stdout = convert(&[&args[..], &["--emit", "json"]].concat());
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.ends_with('\n'));
    let plan: Plan = serde_json::from_str(&stdout).unwrap();
    assert_eq!(plan.engine, "duckdb");

    assert_eq!(code(&[&args[..], &["--emit", "pretty"]].concat()).0, 2);
    // Stdout defaults to pretty.
    assert_eq!(code(&args).0, 2);
}

#[test]
fn stdin_matches_file() {
    let file = convert(&[
        "--engine-version",
        "2.0",
        path(&fixture("2.0", "tpch_q03.explain.json")),
    ]);
    let json = fs::read(fixture("2.0", "tpch_q03.explain.json")).unwrap();
    assert_eq!(
        convert_stdin(&["--engine-version", "2.0", "-"], Some(&json)),
        file
    );
    assert_eq!(
        convert_stdin(&["--engine-version", "2.0"], Some(&json)),
        file
    );
}

#[test]
fn engine_versions() {
    let expected = convert(&["--engine-version", "1.5", Q03]);
    for v in ["1.5.0", "v1.5.0"] {
        assert_eq!(convert(&["--engine-version", v, Q03]), expected, "{v}");
    }
    let (code, stderr) = code(&["--engine-version", "1.4", Q03]);
    assert_eq!(code, 2);
    assert!(stderr.contains("1.5, 2.0"), "{stderr}");
    assert!(stderr.contains("--list-versions"), "{stderr}");
}

#[test]
fn list_versions() {
    let stdout = convert(&["--list-versions"]);
    assert_eq!(
        stdout,
        "1.5  (validated against 1.5.0)\n2.0  (validated against 2.0.1)\n"
    );
    for other in [
        &["--engine-version", "1.5"][..],
        &[Q03],
        &["--verify"],
        &["-o", "out.json"],
    ] {
        assert_eq!(
            code(&[&["--list-versions"], other].concat()).0,
            2,
            "{other:?}"
        );
    }
    let out = run(&["convert", "--verify", "duckdb", "--list-versions"], None);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn verify_warns_on_stderr() {
    let args = ["--engine-version", "1.5", Q03];
    let out = run(
        &[&["convert", "duckdb", "--verify"], &args[..]].concat(),
        None,
    );
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), convert(&args));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.is_empty());
    assert!(
        stderr
            .lines()
            .all(|l| l.starts_with("warning: @") && l.contains(" Schema: ")),
        "{stderr}"
    );
}

#[test]
fn malformed_json_fails_without_output() {
    let dir = out_dir("malformed_json_fails_without_output");
    let bad = dir.join("bad.json");
    fs::write(&bad, "[{").unwrap();
    let out = dir.join("out.json");
    let (code, stderr) = code(&["--engine-version", "1.5", path(&bad), "-o", path(&out)]);
    assert_eq!(code, 1);
    assert!(
        stderr.starts_with("error: ") && stderr.lines().count() == 1,
        "{stderr}"
    );
    assert!(!out.exists());
}

fn pg_fixture(version: &str, name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/fixtures/postgres")
        .join(version)
        .join(name)
}

/// Runs `convert postgres` with `args`; returns exit code, stdout and stderr.
fn postgres(args: &[&str]) -> (i32, String, String) {
    let out = run(&[&["convert", "postgres"], args].concat(), None);
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn postgres_pretty_and_versions() {
    for version in ["17", "18"] {
        let input = pg_fixture(version, "tpch_q03.analyze_verbose.json");
        let expected =
            fs::read_to_string(pg_fixture(version, "tpch_q03.analyze_verbose.expected")).unwrap();
        let (code, stdout, stderr) = postgres(&["--engine-version", version, path(&input)]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout, expected, "{version}");
        for alias in [format!("{version}.4"), format!("v{version}")] {
            assert_eq!(
                postgres(&["--engine-version", &alias, path(&input)]).1,
                expected
            );
        }
    }

    let (code, stdout, _) = postgres(&["--list-versions"]);
    assert_eq!(code, 0);
    assert_eq!(
        stdout,
        "17  (validated against 17.12)\n18  (validated against 18.1)\n"
    );
    assert_eq!(
        postgres(&["--list-versions", "--engine-version", "18"]).0,
        2
    );

    let (code, _, stderr) = postgres(&["--engine-version", "16", "plan.json"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("17, 18"), "{stderr}");
    assert!(stderr.contains("--list-versions"), "{stderr}");
}
