//! Focused native runtime checks for source-owned ELF TLS and function-local
//! static storage. Both GCC-compiled and EDG/Cranelift objects are linked with
//! the same GCC driver and required to pass the same runtime observations.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::compile;
use std::{fs, path::PathBuf, process::Command};

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests").join("fixtures").join(name)
        .to_string_lossy().into_owned()
}

fn run_command(command: &mut Command, label: &str) {
    let output = command.output().expect("execute native test command");
    assert!(output.status.success(), "{label}: status {:?}\nstdout: {}\nstderr: {}",
        output.status, String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr));
}

fn check_fixture(stem: &str) {
    let source = fixture(&format!("{stem}.c"));
    let driver = fixture(&format!("{stem}_driver.c"));
    let compiled = compile(&["edgcpfe", "--c11", &source])
        .expect("EDG bridge accepts TLS/static-local fixture");
    assert_eq!(compiled.status, 0, "EDG compilation status");

    assert!(compiled.il.global_variables.iter().any(|g| g.thread_local),
        "fixture must export source-owned TLS storage");
    assert!(compiled.il.global_variables.iter().any(|g| g.local_to_function),
        "fixture must export function-local static storage");
    assert!(!compiled.il.static_local_owners.is_empty(),
        "function-local static ownership must be explicitly exported");

    let object = emit_edg_object(&compiled.il).expect("emit ELF object");
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "edgcpp-tls-static-{}-{stem}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let object_path = dir.join(format!("{stem}.o"));
    fs::write(&object_path, &object).unwrap();
    let oracle = dir.join("oracle");
    let generated = dir.join("generated");
    run_command(Command::new("gcc").args([
        "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-pthread",
        &source, &driver, "-lm", "-o",
    ]).arg(&oracle), "GCC oracle build");
    run_command(Command::new("gcc").args([
        "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-pthread",
    ]).arg(&object_path).args([&driver, "-lm", "-o"])
        .arg(&generated), "EDG object link");
    run_command(&mut Command::new(&oracle), "GCC oracle run");
    run_command(&mut Command::new(&generated), "EDG object run");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tls_and_static_local_integer_storage_runtime_isolation() {
    check_fixture("m14_tls_static_locals");
}

#[test]
fn tls_and_static_local_fp_storage_runtime_isolation() {
    check_fixture("m14_fp_tls_static_locals");
}

#[test]
fn unsupported_static_local_storage_fails_before_object_emission() {
    let source = fixture("m14_tls_static_locals_bad_aggregate.c");
    let compiled = compile(&["edgcpfe", "--c11", &source])
        .expect("EDG bridge accepts parseable unsupported static initializer");
    assert_eq!(compiled.status, 0);
    let error = emit_edg_object(&compiled.il)
        .expect_err("unsupported static aggregate initializer must reject");
    let message = format!("{error:?}");
    assert!(message.contains("aggregate initializer") ||
            message.contains("static"), "unexpected diagnostic: {message}");

    // Removing native owner metadata for a function-local static must fail
    // closed before any ELF bytes are produced, never treat it as automatic.
    let good_source = fixture("m14_tls_static_locals.c");
    let mut il = compile(&["edgcpfe", "--c11", &good_source])
        .expect("EDG bridge accepts supported fixture").il;
    il.static_local_owners.pop();
    assert!(emit_edg_object(&il).is_err(),
        "function-local static without native ownership must fail closed");
}
