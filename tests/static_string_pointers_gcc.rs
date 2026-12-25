//! Focused GCC/ELF checks for bounded native static pointer relocations
//! into immutable string literals, including exact byte extents and padding.
#![cfg(all(feature = "codegen", target_os = "linux", target_arch = "x86_64"))]

use edgcpp::codegen::emit_edg_object;
use edgcpp::{
    compile, GlobalAggregateRelocation, GlobalLiteralRelocation, GlobalRoutineRelocation, Il,
    SymbolId, TypeDef, TypeId,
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
            "edgcpp-string-reloc-{label}-{}-{id}",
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

fn compile_fixture(name: &str, flags: &[&str]) -> Il {
    let source = fixture(name);
    let mut args = vec!["edgcpfe".to_owned()];
    args.extend(flags.iter().map(|flag| (*flag).to_owned()));
    args.push(source.to_string_lossy().into_owned());
    let compiled = compile(&args).expect("EDG bridge snapshot");
    assert_eq!(compiled.status, 0, "EDG must accept {name}");
    compiled.il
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
    let il = compile_fixture(fixture_name, edg_flags);
    let object = emit_edg_object(&il)
        .unwrap_or_else(|e| panic!("Cranelift lowering failed for {fixture_name}: {e:?}"));
    assert_eq!(&object[..4], b"\x7fELF", "fixture must emit ELF");
    let object_path = dir.path().join("fixture.o");
    std::fs::write(&object_path, &object).expect("write generated object");

    let gcc_program = dir.path().join("gcc_program");
    let edg_program = dir.path().join("edg_program");
    run(Command::new("gcc")
        .arg(format!("-std={gcc_std}")).arg("-O2")
        .arg(&source).arg(&driver).arg("-o").arg(&gcc_program),
        "GCC baseline build");
    run(Command::new("gcc")
        .arg(format!("-std={gcc_std}")).arg("-O2")
        .arg(&object_path).arg(&driver).arg("-o").arg(&edg_program),
        "EDG/GCC link");

    let baseline = run(&mut Command::new(&gcc_program), "GCC baseline run");
    let generated = run(&mut Command::new(&edg_program), "EDG/Cranelift run");
    assert_eq!(baseline, generated,
        "static string pointer differential mismatch for {fixture_name}");
    assert!(!baseline.is_empty(), "differential oracle produced no output");
}

fn owner(il: &Il, name: &str) -> SymbolId {
    il.symbols.iter().find(|symbol| symbol.name == name)
        .unwrap_or_else(|| panic!("missing symbol {name}")).id
}

fn literal_bytes<'a>(il: &'a Il, relocation: &GlobalLiteralRelocation) -> &'a [u8] {
    let object = il.global_literal_objects.iter()
        .find(|object| object.id == relocation.literal_id)
        .unwrap_or_else(|| panic!("missing literal object {}", relocation.literal_id));
    &object.bytes
}

fn sorted_relocations(il: &Il, symbol: SymbolId) -> Vec<&GlobalLiteralRelocation> {
    let mut relocations: Vec<_> = il.global_literal_relocations.iter()
        .filter(|relocation| relocation.symbol == symbol).collect();
    relocations.sort_by_key(|relocation| relocation.offset);
    relocations
}

#[test]
fn bounded_static_string_pointer_relocations_match_gcc() {
    let flags = ["--c11"];
    let il = compile_fixture("m8_static_string_pointers.c", &flags);

    let pointers = owner(&il, "m8_literal_pointers");
    let image = il.global_aggregate_initializers.iter()
        .filter(|image| image.symbol == pointers).collect::<Vec<_>>();
    assert_eq!(image.len(), 1, "one exact pointer aggregate image");
    let mut expected = vec![0u8; 88];
    expected[72..80].copy_from_slice(&0x1122334455667788u64.to_le_bytes());
    expected[80..83].copy_from_slice(&[1, 2, 3]);
    assert_eq!(image[0].bytes, expected,
        "pointer slots and trailing padding must stay exact bytes");

    let expected_ptr = b"pointer-offset\0";
    let expected_empty = b"\0";
    let expected_embedded = b"a\0b\0";
    let relocations = sorted_relocations(&il, pointers);
    assert_eq!(relocations.len(), 9);
    let expected_slots: [(u64, i64, &[u8]); 9] = [
        (0, 0, expected_ptr),
        (8, 7, expected_ptr),
        (16, 15, expected_ptr),
        (24, 14, expected_ptr),
        (32, 0, expected_empty),
        (40, 1, expected_empty),
        (48, 0, expected_embedded),
        (56, 2, expected_embedded),
        (64, 4, expected_embedded),
    ];
    for (slot, (offset, addend, bytes)) in relocations.iter().zip(expected_slots) {
        assert_eq!(slot.offset, offset);
        assert_eq!(slot.addend, addend);
        assert_eq!(literal_bytes(&il, slot), bytes);
    }

    let partial = owner(&il, "m8_literal_partial");
    let partial_image = il.global_aggregate_initializers.iter()
        .filter(|image| image.symbol == partial).collect::<Vec<_>>();
    assert_eq!(partial_image.len(), 1);
    assert_eq!(partial_image[0].bytes, vec![0u8; 32]);
    let partial_relocations = sorted_relocations(&il, partial);
    assert_eq!(partial_relocations.len(), 1);
    assert_eq!((partial_relocations[0].offset, partial_relocations[0].addend), (16, 7));
    assert_eq!(literal_bytes(&il, partial_relocations[0]), expected_ptr);

    for (name, addend) in [
        ("m8_literal_word", 7i64),
        ("m8_literal_word_past", 15i64),
    ] {
        let word = owner(&il, name);
        let word_image = il.global_aggregate_initializers.iter()
            .filter(|image| image.symbol == word).collect::<Vec<_>>();
        assert_eq!(word_image.len(), 1);
        assert_eq!(word_image[0].bytes, vec![0u8; 8]);
        let word_relocations = sorted_relocations(&il, word);
        assert_eq!(word_relocations.len(), 1);
        assert_eq!(word_relocations[0].offset, 0);
        assert_eq!(word_relocations[0].addend, addend);
        assert_eq!(literal_bytes(&il, word_relocations[0]), expected_ptr);
    }
    let mixed = owner(&il, "m8_literal_mixed");
    let mixed_image = il.global_aggregate_initializers.iter()
        .filter(|image| image.symbol == mixed).collect::<Vec<_>>();
    assert_eq!(mixed_image.len(), 1);
    assert_eq!(mixed_image[0].bytes, vec![0u8; 16]);
    let mixed_literals = sorted_relocations(&il, mixed);
    assert_eq!(mixed_literals.len(), 1);
    assert_eq!((mixed_literals[0].offset, mixed_literals[0].addend), (0, 7));
    assert_eq!(literal_bytes(&il, mixed_literals[0]), expected_ptr);
    let mixed_variables: Vec<_> = il.global_aggregate_relocations.iter()
        .filter(|relocation| relocation.symbol == mixed).collect();
    assert_eq!(mixed_variables.len(), 1);
    assert_eq!(mixed_variables[0].offset, 8);
    assert_eq!(mixed_variables[0].target, owner(&il, "m8_literal_target"));
    assert_eq!(mixed_variables[0].addend, 0);
    assert_eq!(il.global_literal_relocations.len(), 13);

    differential("m8_static_string_pointers.c", "m8_static_string_pointers_driver.c",
                 &flags, "c11");
}

#[test]
fn unbounded_and_opaque_string_pointer_leaves_fail_closed() {
    for name in [
        "m8_static_string_pointer_bad_bounds.c",
        "m8_static_string_pointer_bad_opaque.c",
    ] {
        let il = compile_fixture(name, &["--c11"]);
        let error = emit_edg_object(&il)
            .expect_err("invalid string pointer leaf must fail closed");
        let message = format!("{error:?}");
        assert!(message.contains("aggregate initializer"),
            "unexpected fail-closed diagnostic for {name}: {message}");
    }
}

#[test]
fn malformed_literal_relocation_metadata_fails_closed() {
    let baseline = compile_fixture("m8_static_string_pointers.c", &["--c11"]);
    let pointers = owner(&baseline, "m8_literal_pointers");
    let first = baseline.global_literal_relocations.iter()
        .find(|relocation| relocation.symbol == pointers)
        .expect("fixture literal relocation").clone();
    let literal_len = baseline.global_literal_objects.iter()
        .find(|object| object.id == first.literal_id)
        .expect("fixture literal object").bytes.len() as i64;

    let mut missing = baseline.clone();
    missing.global_literal_objects.clear();
    assert!(emit_edg_object(&missing).is_err(), "missing literal object");

    let mut duplicate = baseline.clone();
    let object = duplicate.global_literal_objects[0].clone();
    duplicate.global_literal_objects.push(object);
    assert!(emit_edg_object(&duplicate).is_err(), "duplicate literal identity");

    let mut truncated = baseline.clone();
    let object = truncated.global_literal_objects.iter_mut()
        .find(|object| object.id == first.literal_id).expect("literal");
    object.bytes.pop();
    assert!(emit_edg_object(&truncated).is_err(), "literal bytes lose NUL sentinel");

    let mut bad_type = baseline.clone();
    let object = bad_type.global_literal_objects.iter_mut()
        .find(|object| object.id == first.literal_id).expect("literal");
    object.ty = TypeId(999_999);
    assert!(emit_edg_object(&bad_type).is_err(), "literal array type missing");

    let mut cyclic_type = baseline.clone();
    let typeref_kind = cyclic_type.types.iter()
        .find(|definition| definition.related_role == Some(4))
        .expect("fixture typedef typeref").kind;
    let cyclic_id = TypeId(999_998);
    cyclic_type.types.push(TypeDef {
        id: cyclic_id, kind: typeref_kind,
        related_role: Some(4), related: Some(cyclic_id),
    });
    cyclic_type.global_literal_objects.iter_mut()
        .find(|object| object.id == first.literal_id).expect("literal")
        .ty = cyclic_id;
    assert!(emit_edg_object(&cyclic_type).is_err(), "cyclic literal array type");

    let mut beyond = baseline.clone();
    beyond.global_literal_relocations.iter_mut()
        .find(|relocation| relocation.symbol == first.symbol &&
              relocation.offset == first.offset)
        .expect("relocation").addend = literal_len + 1;
    assert!(emit_edg_object(&beyond).is_err(), "addend past literal extent");

    let mut negative = baseline.clone();
    negative.global_literal_relocations.iter_mut()
        .find(|relocation| relocation.symbol == first.symbol &&
              relocation.offset == first.offset)
        .expect("relocation").addend = -1;
    assert!(emit_edg_object(&negative).is_err(), "negative literal addend");

    let mut unknown_owner = baseline.clone();
    unknown_owner.global_literal_relocations.push(GlobalLiteralRelocation {
        symbol: SymbolId(999_999), offset: 0,
        literal_id: first.literal_id, addend: 0,
    });
    assert!(emit_edg_object(&unknown_owner).is_err(),
        "literal relocation owner must be a native global");

    let mut scalar_owner = baseline.clone();
    scalar_owner.global_literal_relocations.push(GlobalLiteralRelocation {
        symbol: owner(&baseline, "m8_literal_target"), offset: 0,
        literal_id: first.literal_id, addend: 0,
    });
    assert!(emit_edg_object(&scalar_owner).is_err(),
        "literal relocation requires an aggregate global image");

    let mut overlap = baseline.clone();
    overlap.global_aggregate_relocations.push(GlobalAggregateRelocation {
        symbol: first.symbol, offset: first.offset,
        target: pointers, addend: 0,
    });
    assert!(emit_edg_object(&overlap).is_err(),
        "literal and variable relocations must not overlap");

    let mut routine = baseline.clone();
    let routine_symbol = baseline.symbols.iter()
        .find(|symbol| symbol.kind != 2 && symbol.id.0 != 0)
        .map(|symbol| symbol.id).unwrap_or(SymbolId(1));
    routine.global_routine_relocations.push(GlobalRoutineRelocation {
        symbol: first.symbol, offset: 0, routine: routine_symbol, addend: 0,
    });
    assert!(emit_edg_object(&routine).is_err(),
        "routine relocation remains fail-closed");
}

#[test]
fn simd_static_string_pointer_relocations_match_gcc() {
    let flags = ["--gcc", "--c11", "--no_strict_gnu", "--gnu_version", "150300"];
    let il = compile_fixture("m15_static_string_pointers.c", &flags);
    let array = owner(&il, "m15_literal_array");
    let image = il.global_aggregate_initializers.iter()
        .filter(|image| image.symbol == array).collect::<Vec<_>>();
    assert_eq!(image.len(), 1);
    assert_eq!(image[0].bytes, vec![0u8; 32]);
    let relocations = sorted_relocations(&il, array);
    assert_eq!(relocations.len(), 4);
    let expected = [
        (0u64, 0i64, b"pointer-offset\0".as_slice()),
        (8, 7, b"pointer-offset\0".as_slice()),
        (16, 15, b"pointer-offset\0".as_slice()),
        (24, 1, b"\0".as_slice()),
    ];
    for (relocation, (offset, addend, bytes)) in relocations.iter().zip(expected) {
        assert_eq!(relocation.offset, offset);
        assert_eq!(relocation.addend, addend);
        assert_eq!(literal_bytes(&il, relocation), bytes);
    }

    differential("m15_static_string_pointers.c",
                 "m15_static_string_pointers_driver.c", &flags, "gnu11");

    let bad = compile_fixture("m15_static_string_pointers_bad_routine.c", &flags);
    let error = emit_edg_object(&bad)
        .expect_err("simd routine relocation must not emit zero bytes");
    assert!(format!("{error:?}").contains("routine"),
        "unexpected simd fail-closed diagnostic: {error:?}");
}
