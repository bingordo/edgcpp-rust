//! GCC execution and fail-closed checks for source-owned GNU
//! statement-expression blocks in initializer and side-effect contexts.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::graph::Graph;
use edgcpp::{
    compile, InitializerExpression, NativeCtorConstantPayload, NativeInitializerExecOwner,
    NativeSupplementalBlockOwner,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "edgcpp-gnu-init-{label}-{}-{id}",
            std::process::id(),
        ));
        std::fs::create_dir_all(&path).expect("create temporary test directory");
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests").join("fixtures").join(name);
    assert!(path.is_file(), "missing fixture: {}", path.display());
    path
}

fn run(command: &mut Command, label: &str) -> Result<Vec<u8>, String> {
    let output = command.output().map_err(|error| format!("{label}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{label} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        ));
    }
    Ok(output.stdout)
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

#[test]
fn initializer_and_side_effect_statement_expressions_match_gcc() -> Result<(), String> {
    let fixture_path = fixture("m6_gnu_initializer_oracle.c");
    let driver = fixture("m6_gnu_initializer_oracle_driver.c");
    let dir = TempDir::new("oracle");
    let args = gnu_args(&fixture_path);
    let compiled = compile(&args)
        .map_err(|error| format!("EDG bridge snapshot: {error:?}"))?;
    if compiled.status != 0 {
        return Err(format!("EDG compile failed with status {}", compiled.status));
    }
    if compiled.il.native_supplemental_block_nodes.is_empty() {
        return Err("fixture did not retain native supplemental blocks".into());
    }
    let object = emit_edg_object(&compiled.il)
        .map_err(|error| format!("Cranelift lowering failed: {error:?}"))?;
    let object_path = dir.0.join("fixture.o");
    std::fs::write(&object_path, object).map_err(|error| error.to_string())?;
    let gcc_program = dir.0.join("gcc_oracle");
    let edg_program = dir.0.join("edg_oracle");
    run(
        Command::new("gcc")
            .args(["-std=gnu11", "-O0"])
            .arg(&fixture_path).arg(&driver)
            .arg("-o").arg(&gcc_program),
        "GCC reference build",
    )?;
    run(
        Command::new("gcc")
            .args(["-std=gnu11", "-O0"])
            .arg(&object_path).arg(&driver)
            .arg("-o").arg(&edg_program),
        "generated object link",
    )?;
    let reference = run(&mut Command::new(&gcc_program), "GCC reference run")?;
    let generated = run(&mut Command::new(&edg_program), "generated object run")?;
    if reference.is_empty() || reference != generated {
        return Err(format!(
            "statement-expression initializer output differs\nGCC:\n{}\nEDG:\n{}",
            String::from_utf8_lossy(&reference),
            String::from_utf8_lossy(&generated),
        ));
    }
    Ok(())
}

#[test]
fn cleanup_initializer_statement_expression_fails_closed() -> Result<(), String> {
    let source = fixture("m6_gnu_initializer_cleanup_bad.c");
    let compiled = compile(&gnu_args(&source))
        .map_err(|error| format!("EDG bridge snapshot: {error:?}"))?;
    if compiled.status != 0 {
        return Err(format!("EDG compile failed with status {}", compiled.status));
    }
    let error = emit_edg_object(&compiled.il)
        .expect_err("cleanup automatic inside statement expression must not lower");
    let message = format!("{error:?}");
    if !message.contains("cleanup") {
        return Err(format!("unexpected fail-closed diagnostic: {message}"));
    }
    Ok(())
}

#[test]
fn malformed_and_mutated_supplemental_blocks_fail_closed() -> Result<(), String> {
    let dir = TempDir::new("mutation");
    let source = dir.0.join("local_init.c");
    std::fs::write(
        &source,
        "long f(long x){ long y = ({ x + 1; }); return y; }\n",
    ).map_err(|error| error.to_string())?;
    let compiled = compile(&gnu_args(&source))
        .map_err(|error| format!("EDG bridge snapshot: {error:?}"))?;
    if compiled.status != 0 || compiled.il.native_supplemental_block_nodes.is_empty() {
        return Err("EDG did not retain the local-initializer supplemental block".into());
    }
    let baseline = &compiled.il;

    let mut missing = baseline.clone();
    missing.native_supplemental_block_nodes.pop()
        .ok_or("missing supplemental nodes")?;
    if emit_edg_object(&missing).is_ok() {
        return Err("missing supplemental subtree was accepted".into());
    }

    let mut wrong_value = baseline.clone();
    let leaf = wrong_value.native_supplemental_block_nodes.iter_mut()
        .find(|node| node.category == 2 && node.integer.is_some())
        .ok_or("fixture has no constant supplemental leaf")?;
    match leaf.integer.as_mut().ok_or("missing integer payload")? {
        NativeCtorConstantPayload::Signed(value) => *value += 1,
        NativeCtorConstantPayload::Unsigned(value) => *value += 1,
    }
    if emit_edg_object(&wrong_value).is_ok() {
        return Err("mutated supplemental expression value was accepted".into());
    }

    let mut wrong_owner = baseline.clone();
    wrong_owner.native_supplemental_block_nodes[0].owner.initializer.position += 1;
    if emit_edg_object(&wrong_owner).is_ok() {
        return Err("mutated supplemental owner was accepted".into());
    }
    Ok(())
}

#[test]
fn detached_initializer_style_supplemental_owner_fails_closed() -> Result<(), String> {
    let dir = TempDir::new("detached");
    let source = dir.0.join("local_init.c");
    std::fs::write(
        &source,
        "long f(long x){ long y = ({ x + 1; }); return y; }\n",
    ).map_err(|error| error.to_string())?;
    let compiled = compile(&gnu_args(&source))
        .map_err(|error| format!("EDG bridge snapshot: {error:?}"))?;
    if compiled.status != 0 || compiled.il.native_supplemental_block_nodes.is_empty() {
        return Err("EDG did not retain the local-initializer supplemental block".into());
    }
    let mut detached = compiled.il.clone();
    let statement_kind = detached.control_expressions.iter()
        .find(|expr| expr.role == 4)
        .map(|expr| expr.kind)
        .ok_or("missing initializer control expression")?;
    let variable = detached.symbols.iter()
        .find(|symbol| symbol.kind == 2)
        .map(|symbol| symbol.id)
        .ok_or("missing variable symbol")?;
    let original_owner = detached.native_supplemental_block_nodes[0].owner.clone();
    let nodes: Vec<_> = detached.native_supplemental_block_nodes.iter()
        .filter(|node| node.owner == original_owner)
        .cloned().collect();
    if nodes.is_empty() {
        return Err("missing supplemental owner tree".into());
    }
    let owner = NativeSupplementalBlockOwner {
        initializer: NativeInitializerExecOwner {
            symbol: variable,
            position: 0,
            context: 5,
            statement: None,
            expression: Some("0".into()),
            nested: None,
        },
        from_exec: false,
        expression_path: "0".into(),
    };
    detached.control_expressions.clear();
    detached.expression_sources.clear();
    for node in &mut detached.native_initializer_exec_nodes {
        node.embedded_statement = false;
    }
    detached.initializer_expressions.clear();
    detached.initializer_expressions.push(InitializerExpression {
        owner: variable,
        path: "0".into(),
        parent: None,
        kind: statement_kind,
        operator: None,
        type_id: None,
        symbol_id: None,
    });
    detached.constructor_initializer_expressions.clear();
    detached.native_supplemental_block_nodes = nodes.into_iter()
        .map(|mut node| {
            node.owner = owner.clone();
            node
        })
        .collect();
    Graph::from_il(&detached)
        .map_err(|error| format!("detached structural graph unexpectedly failed: {error:?}"))?;
    if emit_edg_object(&detached).is_ok() {
        return Err("detached initializer-owner supplemental block was accepted".into());
    }
    Ok(())
}
