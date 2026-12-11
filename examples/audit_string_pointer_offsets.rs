//! Verify interior and one-past string literal relocations.
use edgcpp::compile;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args=vec!["edgcpfe".to_owned()];
    args.extend(std::env::args().skip(1));
    let output=compile(&args).map_err(|e|format!("EDG compilation: {e:?}"))?;
    assert_eq!(output.status,0);
    let id=output.il.symbols.iter().find(|s|s.name=="literal_pointer_offsets")
        .ok_or("missing literal_pointer_offsets")?.id;
    let image=output.il.global_aggregate_initializers.iter()
        .find(|x|x.symbol==id).ok_or("missing pointer image")?;
    assert_eq!(image.bytes.len(),16);
    assert!(image.bytes.iter().all(|b|*b==0));
    let mut refs=output.il.global_literal_relocations.iter()
        .filter(|r|r.symbol==id).collect::<Vec<_>>();
    refs.sort_by_key(|r|r.offset);
    assert_eq!(refs.len(),2);
    assert_eq!(refs[0].offset,0);
    println!("REF0 addend={}", refs[0].addend);
    println!("REF1 addend={}", refs[1].addend);
    assert_eq!(refs[0].addend,7);
    assert_eq!(refs[1].offset,8);
    assert_eq!(refs[1].addend,15);
    for r in refs {
        let literal=output.il.global_literal_objects.iter()
            .find(|x|x.id==r.literal_id).ok_or("missing literal bytes")?;
        assert_eq!(literal.bytes,b"pointer-offset\0");
    }
    Ok(())
}
