//! Native EDG regression for C variadic operators exposed through the
//! normalized expression-operator contract. Requires the pinned EDG frontend.
use edgcpp::{compile, graph::Graph, TypeId};
use std::collections::HashSet;
use std::path::PathBuf;

extern "C" {
    fn edgcpp_codegen_kind(category: u32, value: u32) -> u32;
}

fn semantic(category: u32, value: u32) -> u32 {
    unsafe { edgcpp_codegen_kind(category, value) }
}

fn normalized_operator(node: &edgcpp::graph::ExpressionNode) -> Option<u32> {
    node.data.operator.map(|op| semantic(3, op))
}

#[test]
fn bridge_normalizes_all_native_variadic_operator_codes() {
    for code in 58..=62 {
        assert!(
            (0..4096).any(|raw| semantic(3, raw) == code),
            "native bridge does not expose normalized variadic operator code {code}"
        );
    }
}

#[test]
fn c_varargs_preserve_normalized_operators_operand_and_long_double_type() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("va_arg_operators.c");
    let result = compile(&[
        "edgcpfe",
        "--c11",
        path.to_str().expect("fixture path must be UTF-8"),
    ])
    .expect("native EDG bridge must produce a well-formed snapshot");
    assert_eq!(result.status, 0, "EDG must accept the C variadic fixture");

    let graph = Graph::from_il(&result.il).expect("valid native expression graph");
    let operators: HashSet<u32> = graph
        .expressions
        .iter()
        .filter_map(normalized_operator)
        .collect();
    for required in [58, 59, 60, 61] {
        assert!(
            operators.contains(&required),
            "exported graph lacks normalized variadic operator {required}"
        );
    }

    let va_arg = graph
        .expressions
        .iter()
        .find(|node| normalized_operator(node) == Some(59))
        .expect("exported graph must contain eok_va_arg");
    // va_arg has one operand: the va_list expression. Its result type is the
    // expression node type, never a synthesized second operand.
    assert_eq!(va_arg.operands.len(), 1);
    let result_type = va_arg.data.type_id.expect("va_arg result TypeId");
    assert_eq!(va_arg.data.type_size, Some(16));

    let layout = result
        .il
        .type_object_sizes
        .iter()
        .find(|layout| layout.owner == result_type)
        .expect("va_arg result type must have a native layout");
    assert_eq!(layout.bytes, 16);
    let proof = result
        .il
        .native_scalar_proofs
        .iter()
        .find(|proof| proof.owner == result_type)
        .expect("va_arg result type must have a native scalar proof");
    assert!(
        !proof.standard_float_abi,
        "long double must not claim standard float/double ABI provenance"
    );
    assert!(
        !result
            .il
            .c_float_types
            .iter()
            .any(|float| float.id == result_type),
        "long double must not be exported as standard float/double"
    );

    let value_symbol = graph
        .local_variables
        .iter()
        .find_map(|variable| {
            let symbol = graph.symbol(variable.symbol)?;
            (symbol.name == "value").then_some(variable)
        })
        .expect("fixture long double local must be exported");
    assert_eq!(value_symbol.ty, result_type);

    let ap_symbol = graph
        .local_variables
        .iter()
        .find_map(|variable| {
            let symbol = graph.symbol(variable.symbol)?;
            (symbol.name == "ap").then_some(variable.symbol)
        })
        .expect("fixture va_list local must be exported");
    let mut operand_id = va_arg.operands[0];
    let leaf = loop {
        let node = graph
            .expression(operand_id)
            .expect("va_arg operand expression must exist");
        // On x86-64 C, va_list is an array type, so EDG inserts one native
        // array-to-pointer decay before the lvalue variable expression.
        if normalized_operator(node) == Some(46) && node.operands.len() == 1 {
            operand_id = node.operands[0];
            continue;
        }
        break node;
    };
    assert_eq!(semantic(2, leaf.data.kind), 2, "operand leaf is a variable");
    assert_eq!(leaf.data.symbol_id, Some(ap_symbol));
    assert_eq!(leaf.data.reference.as_deref(), Some("ap"));
    assert_ne!(result_type, TypeId(0));
}
