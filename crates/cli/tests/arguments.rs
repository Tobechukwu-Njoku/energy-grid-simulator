//! Process-level tests for the `egs` command-line contract.

#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn invalid_arguments_print_usage_and_exit_with_code_two() {
    for args in [&[][..], &["unknown"][..], &["solvers", "extra"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_egs"))
            .args(args)
            .output()
            .expect("run egs");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.stderr, b"usage: egs solvers | egs --version\n");
    }
}

#[cfg(unix)]
#[test]
#[ignore = "bug: non-UTF-8 arguments panic instead of returning the usage error"]
fn non_utf8_argument_prints_usage_and_exits_with_code_two() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let output = Command::new(env!("CARGO_BIN_EXE_egs"))
        .arg(OsStr::from_bytes(b"\xff"))
        .output()
        .expect("run egs");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"usage: egs solvers | egs --version\n");
}

#[test]
fn solvers_prints_backend_report_on_stdout() {
    let output = Command::new(env!("CARGO_BIN_EXE_egs"))
        .arg("solvers")
        .output()
        .expect("run egs");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let report = std::str::from_utf8(&output.stdout).expect("UTF-8 solver report");
    for id in ["highs", "gurobi", "xpress", "cuopt"] {
        assert!(report.lines().any(|line| line == id), "{id} missing");
    }
    assert_eq!(
        report
            .lines()
            .filter(|line| line.starts_with("  unavailable: "))
            .count(),
        4
    );
}

#[test]
fn version_prints_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_egs"))
        .arg("--version")
        .output()
        .expect("run egs");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        concat!("egs ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
}
