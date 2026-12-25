//! GCC/ELF differential checks for explicit GNU vector representation casts
//! whose total byte size matches while lane counts differ.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::compile;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    assert!(path.is_file(), "missing fixture: {}", path.display());
    path
}

fn gnu_args(source: &Path) -> Vec<String> {
    vec![
        "edgcpfe".to_owned(),
        "--gcc".to_owned(),
        "--c11".to_owned(),
        "--no_strict_gnu".to_owned(),
        "--gnu_version".to_owned(),
        "150300".to_owned(),
        source.to_string_lossy().into_owned(),
    ]
}

fn run(command: &mut Command, label: &str) {
    let output = command.output().unwrap_or_else(|e| panic!("{label} spawn: {e}"));
    assert!(
        output.status.success(),
        "{label} failed: status {:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn explicit_equal_size_vector_casts_match_gcc() {
    let source = fixture("m15_vector_cast.c");
    let driver = fixture("m15_vector_cast_driver.c");
    let compiled = compile(&gnu_args(&source)).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG must accept equal-size vector casts");
    let object = emit_edg_object(&compiled.il)
        .expect("explicit equal-size vector casts must lower through the SIMD CFG");
    assert_eq!(&object[..4], b"\x7fELF", "vector cast fixture must emit ELF");

    let dir = std::env::temp_dir().join(format!(
        "edgcpp-vector-cast-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).expect("create temporary test directory");
    let result = (|| {
        let object_path = dir.join("vector_cast.o");
        std::fs::write(&object_path, &object).expect("write generated object");
        let gcc_program = dir.join("gcc_vector_cast");
        let edg_program = dir.join("edg_vector_cast");
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
        run(
            Command::new(&cc)
                .args(["-std=gnu11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&source)
                .arg(&driver)
                .arg("-o")
                .arg(&gcc_program),
            "GCC baseline build",
        );
        run(
            Command::new(&cc)
                .args(["-std=gnu11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&object_path)
                .arg(&driver)
                .arg("-o")
                .arg(&edg_program),
            "EDG/GCC link",
        );
        let baseline = Command::new(&gcc_program).output().expect("run GCC baseline");
        assert!(baseline.status.success(), "GCC baseline run failed");
        let generated = Command::new(&edg_program).output().expect("run EDG object");
        assert!(generated.status.success(), "EDG object run failed");
        assert!(!baseline.stdout.is_empty());
        assert_eq!(
            baseline.stdout, generated.stdout,
            "vector cast GCC differential mismatch"
        );
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[test]
fn different_size_vector_cast_fails_closed() {
    let source = fixture("m15_vector_cast_bad_size.c");
    let compiled = compile(&gnu_args(&source)).expect("EDG bridge snapshot");
    assert_ne!(
        compiled.status, 0,
        "EDG must reject explicit casts between different-size vectors"
    );
}

#[test]
fn unsupported_vector_cast_forms_fail_without_object_emission() {
    for (name, expected) in [
        ("m15_vector_cast_bad_width.c", "128-bit GNU vectors"),
        ("m15_vector_cast_bad_elem.c", "unsupported GNU vector element type"),
        ("m15_vector_cast_bad_implicit.c", "unsupported implicit vector conversion"),
    ] {
        let source = fixture(name);
        let compiled = compile(&gnu_args(&source)).expect("EDG bridge snapshot");
        assert_eq!(compiled.status, 0, "{name} must reach native lowering");
        let error = emit_edg_object(&compiled.il)
            .expect_err("unsupported vector cast form must fail closed");
        let message = format!("{error:?}");
        assert!(
            message.contains(expected),
            "unexpected diagnostic for {name}: {message}"
        );
    }
}
