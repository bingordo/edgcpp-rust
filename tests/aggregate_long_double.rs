//! Native EDG regression: file-scope aggregate initializers containing
//! SysV x86-64 long double leaves must carry exact 80-bit x87 images in
//! 16-byte slots (ten value bytes plus six zero padding bytes), matching
//! the scalar long-double global records for the same constants.
use edgcpp::SymbolId;
use std::path::PathBuf;

fn symbol_named(il: &edgcpp::Il, name: &str) -> SymbolId {
    il.symbols
        .iter()
        .find(|s| s.kind == 2 && s.name == name)
        .unwrap_or_else(|| panic!("missing variable {name}"))
        .id
}

#[test]
fn aggregate_long_double_leaves_carry_exact_x87_images() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("aggregate_long_double.c");
    let result = edgcpp::compile(&[
        "edgcpfe",
        "--gcc",
        "--c11",
        "--no_strict_gnu",
        path.to_str().expect("fixture path must be UTF-8"),
    ])
    .expect("native EDG bridge must produce a well-formed snapshot");
    assert_eq!(result.status, 0, "EDG must accept the fixture");
    let il = &result.il;

    let scalar_bits = |name: &str| -> Vec<u8> {
        let symbol = symbol_named(il, name);
        let record = il
            .long_double_global_initializers
            .iter()
            .find(|v| v.symbol == symbol)
            .unwrap_or_else(|| panic!("missing scalar long double image for {name}"));
        record.bits.to_le_bytes()[..10].to_vec()
    };
    let bits_1p5 = scalar_bits("scalar_1p5");
    let bits_2p5 = scalar_bits("scalar_2p5");

    let image = |name: &str| {
        let symbol = symbol_named(il, name);
        il.global_aggregate_initializers
            .iter()
            .find(|v| v.symbol == symbol)
            .unwrap_or_else(|| panic!("missing aggregate image for {name}"))
            .bytes
            .clone()
    };

    let g = image("g");
    assert_eq!(g.len(), 32, "struct S is 16-byte long double + int, padded to 32");
    assert_eq!(&g[0..10], bits_1p5.as_slice(), "g.x must be the exact x87 image");
    assert_eq!(&g[10..16], &[0u8; 6], "g.x padding must be zero");
    assert_eq!(&g[16..20], &42i32.to_le_bytes(), "g.y must follow at offset 16");

    let a = image("a");
    assert_eq!(a.len(), 32, "two 16-byte long double slots");
    assert_eq!(&a[0..10], bits_1p5.as_slice());
    assert_eq!(&a[10..16], &[0u8; 6]);
    assert_eq!(&a[16..26], bits_2p5.as_slice(), "a[1] exact x87 image");
    assert_eq!(&a[26..32], &[0u8; 6], "a[1] padding must be zero");
}
