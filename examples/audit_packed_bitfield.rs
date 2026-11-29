//! Compare EDG's native static image to the GCC object bytes.
use edgcpp::compile;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let expected = std::fs::read(std::env::var("GCC_BITFIELD_IMAGE")?)?;
    assert_eq!(expected.len(), 9);
    let mut args = vec!["edgcpfe".to_owned()];
    args.extend(std::env::args().skip(1));
    let output = compile(&args).map_err(|e| format!("EDG compilation: {e:?}"))?;
    assert_eq!(output.status, 0);
    let id = output.il.symbols.iter().find(|s| s.name == "packed_image")
        .ok_or("missing packed_image")?.id;
    let image = output.il.global_aggregate_initializers.iter()
        .find(|i| i.symbol == id).ok_or("missing packed bitfield image")?;
    assert_eq!(image.bytes, expected);
    println!("EDG_PACKED_BITFIELD_IMAGE bytes=9");
    Ok(())
}
