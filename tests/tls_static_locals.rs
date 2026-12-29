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
fn fp_address_taking_and_compound_updates_runtime_isolation() {
    check_fixture("m14_fp_address_compound");
}

#[test]
fn unsupported_fp_address_and_compound_storage_fails_closed() {
    for name in [
        "m14_fp_address_compound_bad_volatile.c",
        "m14_fp_address_compound_bad_alias.c",
        "m14_fp_address_compound_bad_offset.c",
        "m14_fp_address_compound_bad_uninit.c",
    ] {
        let source = fixture(name);
        let compiled = compile(&["edgcpfe", "--c11", &source])
            .expect("EDG bridge accepts unsupported FP memory fixture source");
        assert_eq!(compiled.status, 0, "EDG compilation status for {name}");
        let error = emit_edg_object(&compiled.il)
            .expect_err("unsupported FP address/compound storage must reject");
        assert!(!format!("{error:?}").is_empty(), "missing diagnostic for {name}");
    }

    let guard_source = fixture("m14_fp_guard_static_local.cpp");
    let guarded = compile(&["edgcpfe", "--c++17", &guard_source])
        .expect("EDG bridge accepts parseable C++ guarded static fixture");
    assert_eq!(guarded.status, 0, "EDG compilation status for guarded static fixture");
    assert!(emit_edg_object(&guarded.il).is_err(),
        "C++ guard-based static-local initialization must fail closed");
}

#[test]
fn fp_address_and_compound_metadata_mutations_fail_closed() {
    let source = fixture("m14_fp_address_compound.c");
    let base = compile(&["edgcpfe", "--c11", &source])
        .expect("EDG bridge accepts supported FP address/compound fixture");
    assert_eq!(base.status, 0);
    assert!(!base.il.constant_addresses.is_empty(),
        "fixture must exercise native constant address proofs");
    assert!(!base.il.static_local_owners.is_empty(),
        "fixture must exercise static-local ownership");

    let mut missing_address = base.il.clone();
    missing_address.constant_addresses.clear();
    let error = emit_edg_object(&missing_address)
        .expect_err("missing native address proof must fail closed");
    assert!(format!("{error:?}").contains("constant address"),
        "unexpected diagnostic: {error:?}");

    let mut ambiguous_address = base.il.clone();
    let duplicates = ambiguous_address.constant_addresses.clone();
    ambiguous_address.constant_addresses.extend(duplicates);
    let error = emit_edg_object(&ambiguous_address)
        .expect_err("ambiguous native address proof must fail closed");
    assert!(format!("{error:?}").contains("ambiguous"),
        "unexpected diagnostic: {error:?}");

    let mut offset_address = base.il.clone();
    for address in &mut offset_address.constant_addresses {
        address.byte_offset = 8;
    }
    let error = emit_edg_object(&offset_address)
        .expect_err("nonzero address offset must fail closed");
    assert!(format!("{error:?}").contains("byte offset"),
        "unexpected diagnostic: {error:?}");

    let mut no_owner = base.il.clone();
    no_owner.static_local_owners.clear();
    let error = emit_edg_object(&no_owner)
        .expect_err("function-local static without owner must fail closed");
    assert!(format!("{error:?}").contains("static"),
        "unexpected diagnostic: {error:?}");

    let mut duplicate_owner = base.il.clone();
    let owner = duplicate_owner.static_local_owners[0].clone();
    duplicate_owner.static_local_owners.push(owner);
    assert!(emit_edg_object(&duplicate_owner).is_err(),
        "ambiguous function-local static owner must fail closed");

    let mut guarded = base.il.clone();
    let attribute = guarded.statement_attributes.iter_mut()
        .find(|attribute| attribute.function == "m14_fp_ac_addr_read" &&
                          attribute.statement_path == "0.block.1")
        .expect("fixture statement attribute");
    attribute.initialization_guard = true;
    let error = emit_edg_object(&guarded)
        .expect_err("guard-flagged static initialization must fail closed");
    assert!(format!("{error:?}").contains("guarded dynamic static-local initialization"),
        "unexpected diagnostic: {error:?}");
}

#[test]
fn static_local_array_storage_matches_gcc() {
    // The bridge exports exact initk_static constant images for
    // function-local static aggregates, so static arrays lower with the
    // same runtime behavior as GCC instead of failing closed.
    let source = fixture("m14_static_local_array.c");
    let driver = fixture("m14_static_local_array_driver.c");
    let compiled = compile(&["edgcpfe", "--c11", &source])
        .expect("EDG bridge accepts static array fixture");
    assert_eq!(compiled.status, 0, "EDG compilation status");
    let object = emit_edg_object(&compiled.il).expect("emit ELF object");
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "edgcpp-static-array-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let object_path = dir.join("fixture.o");
    fs::write(&object_path, &object).unwrap();
    let oracle = dir.join("oracle");
    let generated = dir.join("generated");
    run_command(Command::new("gcc").args([
        "-std=c11", "-O2", &source, &driver, "-o",
    ]).arg(&oracle), "GCC oracle build");
    run_command(Command::new("gcc").args([
        "-std=c11", "-O2",
    ]).arg(&object_path).args([&driver, "-o"]).arg(&generated), "EDG object link");
    let baseline = Command::new(&oracle).output().expect("GCC oracle run");
    let observed = Command::new(&generated).output().expect("EDG object run");
    assert!(baseline.status.success() && observed.status.success());
    assert_eq!(baseline.stdout, observed.stdout,
        "static local array differential mismatch");
    assert!(!baseline.stdout.is_empty(), "differential oracle produced no output");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_static_local_storage_fails_before_object_emission() {
    // Removing native owner metadata for a function-local static must fail
    // closed before any ELF bytes are produced, never treat it as automatic.
    let good_source = fixture("m14_tls_static_locals.c");
    let mut il = compile(&["edgcpfe", "--c11", &good_source])
        .expect("EDG bridge accepts supported fixture").il;
    il.static_local_owners.pop();
    assert!(emit_edg_object(&il).is_err(),
        "function-local static without native ownership must fail closed");
}
