//! GCC-linked oracle for unnamed/zero-width bitfield layout barriers and
//! representable volatile bitfield access lowered by the Cranelift backend.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::{codegen::emit_edg_object, compile};
use std::{fs, path::PathBuf, process::Command};

fn run(command: &mut Command, what: &str) -> Result<std::process::Output, String> {
    let output = command.output().map_err(|error| format!("{what}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output)
}

#[test]
fn bitfield_layout_and_volatile_access_match_gcc() -> Result<(), String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = root.join("tests/fixtures/m12_bitfield_oracle.c");
    let driver = root.join("tests/fixtures/m12_bitfield_oracle_driver.c");
    let fixture_arg = fixture.to_string_lossy().into_owned();
    let compiled = compile(&[
        "edgcpfe",
        "--gcc",
        "--c11",
        "--no_strict_gnu",
        "--gnu_version",
        "150300",
        fixture_arg.as_str(),
    ])
    .map_err(|error| format!("EDG bridge: {error:?}"))?;
    if compiled.status != 0 {
        return Err(format!("EDG compilation failed: status {}", compiled.status));
    }
    let object = emit_edg_object(&compiled.il)
        .map_err(|error| format!("EDG lowering failed: {error:?}"))?;
    let unique = format!(
        "edgcpp-bitfield-oracle-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    let directory = std::env::temp_dir().join(unique);
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let result = (|| -> Result<(), String> {
        let generated_object = directory.join("oracle.o");
        fs::write(&generated_object, object).map_err(|error| error.to_string())?;
        let gcc_program = directory.join("gcc_oracle");
        let generated_program = directory.join("edg_oracle");
        run(
            Command::new("gcc")
                .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&fixture)
                .arg(&driver)
                .arg("-o")
                .arg(&gcc_program),
            "GCC reference build",
        )?;
        run(
            Command::new("gcc")
                .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-Werror"])
                .arg(&generated_object)
                .arg(&driver)
                .arg("-o")
                .arg(&generated_program),
            "generated object link",
        )?;
        let reference = Command::new(&gcc_program)
            .output()
            .map_err(|error| format!("GCC reference run: {error}"))?;
        if !reference.status.success() {
            return Err(format!(
                "GCC reference run failed: {}",
                String::from_utf8_lossy(&reference.stderr)
            ));
        }
        let generated = Command::new(&generated_program)
            .output()
            .map_err(|error| format!("generated object run: {error}"))?;
        if !generated.status.success() {
            return Err(format!(
                "generated object run failed: {}",
                String::from_utf8_lossy(&generated.stderr)
            ));
        }
        if reference.stdout.is_empty() || reference.stdout != generated.stdout {
            return Err(format!(
                "bitfield oracle output differs\nGCC:\n{}\nEDG:\n{}",
                String::from_utf8_lossy(&reference.stdout),
                String::from_utf8_lossy(&generated.stdout)
            ));
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&directory);
    result
}
