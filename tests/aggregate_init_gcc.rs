//! Focused GCC/ELF differential checks for C aggregate initialization and
//! aggregate value semantics in the EDG Cranelift backend.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::compile;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "edgcpp-agg-{label}-{}-{id}",
            std::process::id(),
        ));
        std::fs::create_dir_all(&path).expect("create temporary test directory");
        Self(path)
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TempDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn fixture(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests").join("fixtures").join(name);
    assert!(path.is_file(), "missing fixture: {}", path.display());
    path
}

fn compiler() -> String {
    std::env::var("CC").unwrap_or_else(|_| "cc".to_owned())
}

fn run(command: &mut Command, label: &str) -> Vec<u8> {
    let output = command.output().unwrap_or_else(|e| panic!("{label} spawn: {e}"));
    assert!(output.status.success(), "{label} failed: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr));
    output.stdout
}

fn differential(fixture_name: &str, driver_name: &str,
                edg_flags: &[&str], gcc_std: &str) {
    let dir = TempDir::new(fixture_name.trim_end_matches(".c"));
    let source = fixture(fixture_name);
    let driver = fixture(driver_name);
    let mut args = vec!["edgcpfe".to_owned()];
    args.extend(edg_flags.iter().map(|flag| (*flag).to_owned()));
    args.push(source.to_string_lossy().into_owned());
    let compiled = compile(&args).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG must accept {fixture_name}");
    let object = emit_edg_object(&compiled.il)
        .unwrap_or_else(|e| panic!("Cranelift lowering failed for {fixture_name}: {e:?}"));
    assert_eq!(&object[..4], b"\x7fELF", "aggregate fixture must emit ELF");
    let object_path = dir.path().join("fixture.o");
    std::fs::write(&object_path, &object).expect("write generated object");

    let gcc_program = dir.path().join("gcc_program");
    let edg_program = dir.path().join("edg_program");
    let cc = compiler();
    run(Command::new(&cc)
        .arg(format!("-std={gcc_std}")).arg("-O2")
        .arg(&source).arg(&driver).arg("-o").arg(&gcc_program),
        "GCC baseline build");
    run(Command::new(&cc)
        .arg(format!("-std={gcc_std}")).arg("-O2")
        .arg(&object_path).arg(&driver).arg("-o").arg(&edg_program),
        "EDG/GCC link");

    let baseline = run(&mut Command::new(&gcc_program), "GCC baseline run");
    let generated = run(&mut Command::new(&edg_program), "EDG/Cranelift run");
    assert_eq!(baseline, generated,
        "aggregate differential mismatch for {fixture_name}");
    assert!(!baseline.is_empty(), "differential oracle produced no output");
}

#[test]
fn aggregate_initializers_and_values_match_gcc() {
    differential(
        "m8_aggregate_values.c", "m8_aggregate_values_driver.c",
        &["--c11"], "c11",
    );
}

#[test]
fn aggregate_repetition_initializers_match_gcc() {
    differential(
        "m8_aggregate_repetition.c", "m8_aggregate_repetition_driver.c",
        &["--gcc", "--c11", "--no_strict_gnu", "--gnu_version", "150300"],
        "gnu11",
    );
}

#[test]
fn fp_aggregate_initializers_and_values_match_gcc() {
    differential(
        "m8_fp_aggregates.c", "m8_fp_aggregates_driver.c",
        &["--c11"], "c11",
    );
}

fn fp_fail_closed(fixture_name: &str, expected: &str) {
    let source = fixture(fixture_name);
    let args = vec![
        "edgcpfe".to_owned(), "--c11".to_owned(),
        source.to_string_lossy().into_owned(),
    ];
    let compiled = compile(&args).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG parses {fixture_name}");
    let error = emit_edg_object(&compiled.il)
        .expect_err("negative fixture must fail closed");
    let message = format!("{error:?}");
    assert!(message.contains(expected),
        "unexpected fail-closed diagnostic for {fixture_name}: {message}");
}

#[test]
fn fp_aggregate_abi_remains_fail_closed() {
    fp_fail_closed(
        "m8_fp_aggregate_bad_abi.c",
        "non-INTEGER SysV aggregate member unsupported",
    );
}

#[test]
fn fp_aggregate_string_literal_pointer_remains_fail_closed() {
    fp_fail_closed(
        "m8_fp_aggregate_bad_string_pointer.c",
        "native aggregate address leaf lacks source identity",
    );
}

#[test]
fn fp_aggregate_global_string_literal_lowers() {
    let source = fixture("m8_fp_aggregate_bad_global_string_pointer.c");
    let args = vec![
        "edgcpfe".to_owned(), "--c11".to_owned(),
        source.to_string_lossy().into_owned(),
    ];
    let compiled = compile(&args).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG parses {source:?}");
    let object = emit_edg_object(&compiled.il)
        .expect("bounded global string literal relocation must lower");
    assert_eq!(&object[..4], b"\x7fELF");
}

#[test]
fn static_local_aggregates_match_gcc() {
    // The bridge exports exact initk_static constant images for
    // function-local static aggregates (event 51 plus their literal
    // relocations), so the CFG global image path lowers them with the same
    // runtime behavior as GCC instead of failing closed.
    differential(
        "m14_static_local_aggregates.c", "m14_static_local_aggregates_driver.c",
        &["--c11"], "c11",
    );
}

#[test]
fn fp_aggregate_extended_leaf_remains_fail_closed() {
    fp_fail_closed(
        "m8_fp_aggregate_bad_extended_leaf.c",
        "unsupported aggregate/element size",
    );
}

#[test]
fn fp_aggregate_dynamic_leaf_remains_fail_closed() {
    fp_fail_closed(
        "m8_fp_aggregate_bad_dynamic_leaf.c",
        "unsupported C expression type",
    );
}

#[test]
fn malformed_nonzero_pointer_aggregate_initializer_fails_closed() {
    let source = fixture("m8_aggregate_bad_nonzero_pointer.c");
    let args = vec![
        "edgcpfe".to_owned(), "--c11".to_owned(),
        source.to_string_lossy().into_owned(),
    ];
    let compiled = compile(&args).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG parses the negative fixture");
    let error = emit_edg_object(&compiled.il)
        .expect_err("nonzero integer pointer constant must not be emitted");
    let message = format!("{error:?}");
    assert!(message.contains("nonzero integer pointer constant leaf unsupported"),
        "unexpected fail-closed diagnostic: {message}");
}
