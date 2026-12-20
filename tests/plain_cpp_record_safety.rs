//! Regression tests for bridge SIGSEGVs in the POD/trivial class proof
//! (`plain_cpp_record`) found by the EH campaign: 22 invocations over 20
//! files ended as `direct_failure` with `reason=None` (returncode -11)
//! because the bridge queried EDG's semantic POD predicates at output
//! time on class symbols that are unsafe to introspect there. Each test
//! drives `compile()` directly; pre-fix, the first fixture segfaulted
//! the test process deterministically, and the template/nested shapes
//! segfaulted nondeterministically (uninitialized supplement pointers
//! in EDG's pooled memory) on the sanitized GNU headers used by the
//! campaign. Post-fix every shape must compile to a well-formed
//! snapshot and the unsafe variable types must carry no plain-object
//! proof: the bridge fails closed instead of dereferencing the
//! supplement or calling is_pod_class()/is_trivial_class() on it.
//! Requires the pinned native EDG library/environment used by
//! integration CI.
use edgcpp::{compile, Compilation};
use std::path::PathBuf;

fn parse_fixture(filename: &str) -> Compilation {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests").join("fixtures").join(filename);
    assert!(path.is_file(), "missing test fixture: {}", path.display());
    let args = vec![
        String::from("edgcpfe"),
        String::from("--g++"),
        String::from("--c++17"),
        String::from("--no_strict_gnu"),
        String::from("--gnu_version"),
        String::from("150300"),
        path.to_string_lossy().into_owned(),
    ];
    // Reaching the assertions at all is the regression check for the
    // segfault classes: a crash inside compile() aborts the test binary.
    let result = compile(&args).expect("bridge must return a snapshot, never crash");
    assert_eq!(result.status, 0, "EDG must accept the header-free fixture");
    result
}

/// The record admission for the type of the named local variable must
/// exist and must not claim a POD/trivial plain-object proof.
fn assert_not_plain(result: &Compilation, variable: &str) {
    let symbol = result.il.symbols.iter()
        .find(|s| s.kind == 2 && s.name == variable)
        .unwrap_or_else(|| panic!("variable {variable} must be exported"));
    let ty = result.il.symbol_types.iter()
        .find(|st| st.symbol == symbol.id)
        .unwrap_or_else(|| panic!("variable {variable} must have a type"))
        .ty;
    let admission = result.il.cxx_record_admissions.iter()
        .find(|proof| proof.owner == ty);
    assert!(
        matches!(admission, Some(proof) if !proof.plain_object),
        "type of {variable} ({ty:?}) must fail closed without a plain-object proof"
    );
}

#[test]
fn nontrivial_assignment_operator_fails_closed_not_crash() {
    let result = parse_fixture("plain_cpp_nontrivial_assign.cpp");
    assert!(!result.il.cxx_record_admissions.is_empty(),
            "the record proof checks must be exercised");
    // Locals a and b have type B<int>; its base A carries the
    // user-provided move assignment operator whose parent-class
    // assoc_type is NULL after IL lowering.
    assert_not_plain(&result, "a");
    assert_not_plain(&result, "b");
}

#[test]
fn template_class_types_fail_closed_not_crash() {
    let result = parse_fixture("plain_cpp_template_types.cpp");
    assert!(!result.il.cxx_record_admissions.is_empty(),
            "the record proof checks must be exercised");
    // x has the __numeric_traits_integer<long> specialization type.
    assert_not_plain(&result, "x");
}

#[test]
fn nested_in_template_types_fail_closed_not_crash() {
    let result = parse_fixture("plain_cpp_nested_template_types.cpp");
    assert!(!result.il.cxx_record_admissions.is_empty(),
            "the record proof checks must be exercised");
    assert_not_plain(&result, "x");
    assert_not_plain(&result, "y");
}
