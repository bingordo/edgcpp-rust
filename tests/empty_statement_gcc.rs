//! GCC/ELF differential check for native C empty statements.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::compile;
use std::path::PathBuf;
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    assert!(path.is_file(), "missing fixture: {}", path.display());
    path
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
fn while_and_label_empty_statements_match_gcc() {
    let source = fixture("m6_empty_statement.c");
    let driver = fixture("m6_empty_statement_driver.c");
    let compiled = compile(&[
        "edgcpfe",
        "--c11",
        source.to_str().expect("fixture path must be UTF-8"),
    ])
    .expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG must accept the empty-statement fixture");
    let object = emit_edg_object(&compiled.il)
        .expect("empty statements must lower through the Cranelift CFG");
    assert_eq!(&object[..4], b"\x7fELF", "empty-statement fixture must emit ELF");

    let dir = std::env::temp_dir().join(format!(
        "edgcpp-empty-statement-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temporary test directory");
    let result = (|| {
        let object_path = dir.join("fixture.o");
        std::fs::write(&object_path, &object).expect("write generated object");
        let gcc_program = dir.join("gcc_program");
        let edg_program = dir.join("edg_program");
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
        run(
            Command::new(&cc)
                .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&source)
                .arg(&driver)
                .arg("-o")
                .arg(&gcc_program),
            "GCC baseline build",
        );
        run(
            Command::new(&cc)
                .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&object_path)
                .arg(&driver)
                .arg("-o")
                .arg(&edg_program),
            "EDG/GCC link",
        );
        run(&mut Command::new(&gcc_program), "GCC baseline run");
        run(&mut Command::new(&edg_program), "EDG/Cranelift run");
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}
