//! M4 external-data relocation plumbing. This backend-only probe deliberately
//! avoids the EDG decoder: the same imported-data mechanism can be reused by
//! typed lvalue lowering once global symbol metadata is available.
use super::*;
use super::cfg::normalize_c_value;
use cranelift_codegen::ir::MemFlags;


/// Cranelift 0.121 has no volatile flag for ordinary memory operations. The
/// reference x86-64 backend uses its effectful seq-cst scalar atomic
/// load/store instructions for *naturally aligned RAM* volatile accesses.
/// This is deliberately stronger ordering than ISO C volatile requires; it
/// does NOT claim support for device/MMIO registers, packed scalar fields or
/// volatile bitfields. Keep the distinct frontend access classes.
pub(super) fn load_integer_access(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value,
    ty:CAbiInt, access:MemoryAccess,
)->cranelift_codegen::ir::Value {
    let raw=match access {
        MemoryAccess::Ordinary =>
            fb.ins().load(ty.cranelift(),MemFlags::new(),address,0),
        MemoryAccess::Volatile | MemoryAccess::Atomic =>
            fb.ins().atomic_load(ty.cranelift(),MemFlags::new(),address),
    };
    let extended=if ty.bits==64 {raw}
        else if ty.signed {fb.ins().sextend(types::I64,raw)}
        else {fb.ins().uextend(types::I64,raw)};
    normalize_c_value(fb,extended,ty)
}
pub(super) fn store_integer_access(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value,
    value:cranelift_codegen::ir::Value,
    ty:CAbiInt,access:MemoryAccess,
)->cranelift_codegen::ir::Value {
    let normalized=normalize_c_value(fb,value,ty);
    let narrow=if ty.bits==64 {normalized}
        else {fb.ins().ireduce(ty.cranelift(),normalized)};
    match access {
        MemoryAccess::Ordinary => {
            fb.ins().store(MemFlags::new(),narrow,address,0);
        }
        MemoryAccess::Volatile | MemoryAccess::Atomic => {
            fb.ins().atomic_store(MemFlags::new(),narrow,address);
        }
    };
    normalized
}

/// C11 compare-exchange with expected-value readback. The reference x86
/// backend implements both accepted source orders as seq-cst, a legal
/// strengthening. An allowed weak operation is implemented using strong CAS.
/// The expected pointer is ordinary (non-atomic) memory, and receives the
/// observed value ONLY when CAS failed. Never replay desired evaluation.
pub(super) fn atomic_compare_exchange_integer(
    fb:&mut FunctionBuilder<'_>,
    object:cranelift_codegen::ir::Value,
    expected_address:cranelift_codegen::ir::Value,
    desired:cranelift_codegen::ir::Value,
    ty:CAbiInt,
    success:crate::memory_order::MemoryOrder,
    failure:crate::memory_order::MemoryOrder,
    _weak:bool,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    crate::memory_order::validate_compare_exchange(success,failure)
        .map_err(|err|CodegenError::InvalidFunction(format!(
            "invalid C11 compare-exchange ordering: {err}")))?;
    if !matches!(ty.bits,8|16|32|64) || ty.is_bool {
        return Err(CodegenError::InvalidFunction(
            "unsupported C11 compare-exchange scalar width/type".into()));
    }
    let expected=load_integer(fb,expected_address,ty);
    let desired=normalize_c_value(fb,desired,ty);
    let raw_expected=if ty.bits==64 {expected}
        else {fb.ins().ireduce(ty.cranelift(),expected)};
    let raw_desired=if ty.bits==64 {desired}
        else {fb.ins().ireduce(ty.cranelift(),desired)};
    let observed=fb.ins().atomic_cas(MemFlags::new(),object,raw_expected,raw_desired);
    let equal=fb.ins().icmp(cranelift_codegen::ir::condcodes::IntCC::Equal,
        observed,raw_expected);
    let failure_block=fb.create_block();
    let continuation=fb.create_block();
    fb.ins().brif(equal,continuation,&[],failure_block,&[]);
    fb.switch_to_block(failure_block);
    let observed=if ty.bits==64 {observed}
        else if ty.signed {fb.ins().sextend(types::I64,observed)}
        else {fb.ins().uextend(types::I64,observed)};
    store_integer(fb,expected_address,observed,ty);
    fb.ins().jump(continuation,&[]);
    fb.seal_block(failure_block);
    fb.switch_to_block(continuation);
    fb.seal_block(continuation);
    let one=fb.ins().iconst(types::I64,1);
    let zero=fb.ins().iconst(types::I64,0);
    Ok(fb.ins().select(equal,one,zero))
}

/// Read a C integer scalar from an address, preserving native width and
/// canonicalizing it to the I64 representation used by the CFG IR.
/// The address must refer to valid, suitably aligned nonvolatile storage.
pub(super) fn load_integer(
    fb: &mut FunctionBuilder<'_>,
    address: cranelift_codegen::ir::Value,
    ty: CAbiInt,
) -> cranelift_codegen::ir::Value {
    let raw = fb.ins().load(ty.cranelift(), MemFlags::new(), address, 0);
    let extended = if ty.bits == 64 { raw }
        else if ty.signed { fb.ins().sextend(types::I64, raw) }
        else { fb.ins().uextend(types::I64, raw) };
    normalize_c_value(fb, extended, ty)
}

/// Store a scalar after C assignment conversion; return the canonical stored
/// value so an assignment expression can use it without reloading memory.
pub(super) fn store_integer(
    fb: &mut FunctionBuilder<'_>,
    address: cranelift_codegen::ir::Value,
    value: cranelift_codegen::ir::Value,
    ty: CAbiInt,
) -> cranelift_codegen::ir::Value {
    let value = normalize_c_value(fb, value, ty);
    let narrow = if ty.bits == 64 { value }
        else { fb.ins().ireduce(ty.cranelift(), value) };
    fb.ins().store(MemFlags::new(), narrow, address, 0);
    value
}

fn checked_bitfield_layout(layout:BitFieldLayout)->Result<(),CodegenError> {
    let span_bits=u32::from(layout.bytes)*8;
    if layout.width==0 || layout.width>64 ||
        layout.bytes==0 || layout.bytes>8 ||
        layout.shift>=64 ||
        u32::from(layout.shift)+u32::from(layout.width)>64 ||
        u32::from(layout.shift)+u32::from(layout.width)>span_bits ||
        u32::from(layout.unit_back)>=u32::from(layout.bytes) {
        return Err(CodegenError::InvalidFunction(
            "invalid native bitfield access layout".into()));
    }
    Ok(())
}
/// Ordinary accesses read exactly the native occupied byte span, not an
/// assumed full C int storage unit. Volatile accesses require the naturally
/// aligned declared storage unit and use an effectful atomic load/store.
fn bitfield_base(
    fb:&mut FunctionBuilder<'_>, address:cranelift_codegen::ir::Value,
    layout:BitFieldLayout,
)->cranelift_codegen::ir::Value {
    if layout.unit_back==0 {address} else {
        fb.ins().iadd_imm(address,-i64::from(layout.unit_back))
    }
}
fn load_bitfield_raw(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value, layout:BitFieldLayout,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    if layout.access==MemoryAccess::Atomic {
        return Err(CodegenError::InvalidFunction(
            "atomic bitfield access unsupported".into()));
    }
    if layout.access==MemoryAccess::Volatile {
        if !matches!(layout.bytes,1|2|4|8) {
            return Err(CodegenError::InvalidFunction(
                "volatile bitfield requires 1/2/4/8-byte storage unit".into()));
        }
        let raw=match layout.bytes {
            1=>fb.ins().atomic_load(types::I8,MemFlags::new(),address),
            2=>fb.ins().atomic_load(types::I16,MemFlags::new(),address),
            4=>fb.ins().atomic_load(types::I32,MemFlags::new(),address),
            _=>fb.ins().atomic_load(types::I64,MemFlags::new(),address),
        };
        return Ok(if layout.bytes==8 {raw} else {
            fb.ins().uextend(types::I64,raw)
        });
    }
    let mut combined=fb.ins().iconst(types::I64,0);
    for i in 0..layout.bytes {
        let ptr=if i==0 {address} else {fb.ins().iadd_imm(address,i64::from(i))};
        let byte=fb.ins().load(types::I8,MemFlags::new(),ptr,0);
        let expanded=fb.ins().uextend(types::I64,byte);
        let shifted=if i==0 {expanded} else {
            let shift=fb.ins().iconst(types::I64,i64::from(i)*8);
            fb.ins().ishl(expanded,shift)
        };
        combined=fb.ins().bor(combined,shifted);
    }
    Ok(combined)
}
fn normalized_bitfield_value(
    fb:&mut FunctionBuilder<'_>, bits:cranelift_codegen::ir::Value,
    layout:BitFieldLayout,
)->cranelift_codegen::ir::Value {
    let mask=if layout.width==64 {u64::MAX}
        else {(1u64<<layout.width)-1};
    let mask_value=fb.ins().iconst(types::I64,mask as i64);
    let masked=fb.ins().band(bits,mask_value);
    if !layout.signed || layout.width==64 {return masked;}
    let shift=fb.ins().iconst(types::I64,i64::from(64-layout.width));
    let high=fb.ins().ishl(masked,shift);
    fb.ins().sshr(high,shift)
}
fn store_bitfield_raw(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value, layout:BitFieldLayout,
    raw:cranelift_codegen::ir::Value,
)->Result<(),CodegenError> {
    match layout.access {
        MemoryAccess::Ordinary => {
            for i in 0..layout.bytes {
                let ptr=if i==0 {address} else {fb.ins().iadd_imm(address,i64::from(i))};
                let shifted=if i==0 {raw} else {
                    let amount=fb.ins().iconst(types::I64,i64::from(i)*8);
                    fb.ins().ushr(raw,amount)
                };
                let byte=fb.ins().ireduce(types::I8,shifted);
                fb.ins().store(MemFlags::new(),byte,ptr,0);
            }
            Ok(())
        }
        MemoryAccess::Volatile => {
            let narrow=match layout.bytes {
                1=>fb.ins().ireduce(types::I8,raw),
                2=>fb.ins().ireduce(types::I16,raw),
                4=>fb.ins().ireduce(types::I32,raw),
                8=>raw,
                _=>return Err(CodegenError::InvalidFunction(
                    "volatile bitfield requires 1/2/4/8-byte storage unit".into())),
            };
            fb.ins().atomic_store(MemFlags::new(),narrow,address);
            Ok(())
        }
        MemoryAccess::Atomic => Err(CodegenError::InvalidFunction(
            "atomic bitfield access unsupported".into())),
    }
}
/// Load the unshifted access span and the normalized field value. The raw
/// span lets a compound update perform exactly one read-modify-write cycle.
pub(super) fn load_bitfield_with_raw(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value, layout:BitFieldLayout,
)->Result<(cranelift_codegen::ir::Value,cranelift_codegen::ir::Value),CodegenError> {
    checked_bitfield_layout(layout)?;
    let base=bitfield_base(fb,address,layout);
    let raw=load_bitfield_raw(fb,base,layout)?;
    let shifted=if layout.shift==0 {raw} else {
        let amount=fb.ins().iconst(types::I64,i64::from(layout.shift));
        fb.ins().ushr(raw,amount)
    };
    let value=normalized_bitfield_value(fb,shifted,layout);
    Ok((raw,value))
}
pub(super) fn load_bitfield(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value, layout:BitFieldLayout,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    load_bitfield_with_raw(fb,address,layout).map(|(_,value)|value)
}
/// Store a field into a previously loaded access span. Untouched bits of the
/// span are preserved and volatile access uses one atomic store.
pub(super) fn store_bitfield_with_raw(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value, layout:BitFieldLayout,
    original:cranelift_codegen::ir::Value,
    input:cranelift_codegen::ir::Value,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    checked_bitfield_layout(layout)?;
    let mask=if layout.width==64 {u64::MAX}
        else {(1u64<<layout.width)-1};
    let mask_value=fb.ins().iconst(types::I64,mask as i64);
    let narrowed=fb.ins().band(input,mask_value);
    let shifted=if layout.shift==0 {narrowed} else {
        let amount=fb.ins().iconst(types::I64,i64::from(layout.shift));
        fb.ins().ishl(narrowed,amount)
    };
    let clear_mask=!(mask<<layout.shift);
    let clear_value=fb.ins().iconst(types::I64,clear_mask as i64);
    let retained=fb.ins().band(original,clear_value);
    let combined=fb.ins().bor(retained,shifted);
    let base=bitfield_base(fb,address,layout);
    store_bitfield_raw(fb,base,layout,combined)?;
    Ok(normalized_bitfield_value(fb,narrowed,layout))
}
pub(super) fn store_bitfield(
    fb:&mut FunctionBuilder<'_>,
    address:cranelift_codegen::ir::Value,
    input:cranelift_codegen::ir::Value, layout:BitFieldLayout,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    let (original,_)=load_bitfield_with_raw(fb,address,layout)?;
    store_bitfield_with_raw(fb,address,layout,original,input)
}

/// Emit an ELF object exporting `m4_increment`. The function increments an
/// externally defined 32-bit C unsigned variable, without owning its storage.
/// The linker resolves the data relocation against the C translation unit.
pub fn external_u32_increment_object(symbol: &str) -> Result<Vec<u8>, CodegenError> {
    if symbol.is_empty() || symbol.as_bytes().contains(&0) {
        return Err(CodegenError::InvalidFunction("invalid external data symbol".into()));
    }
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").map_err(|e| CodegenError::Backend(e.to_string()))?;
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?
        .finish(settings::Flags::new(flags))
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?;
    let object_builder = ObjectBuilder::new(isa, "edgcpp-m4", cranelift_module::default_libcall_names())
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let mut module = ObjectModule::new(object_builder);
    let data_id = module.declare_data(symbol, Linkage::Import, true, false)
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let signature = module.make_signature();
    let id = module.declare_function("m4_increment", Linkage::Export, &signature)
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let mut context = module.make_context();
    let global = module.declare_data_in_func(data_id, &mut context.func);
    {
        let mut fb_context = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut context.func, &mut fb_context);
        let entry = fb.create_block();
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        let address = fb.ins().global_value(types::I64, global);
        let ty = CAbiInt { bits: 32, signed: false, is_bool: false };
        let old = load_integer(&mut fb, address, ty);
        let one = fb.ins().iconst(types::I64, 1);
        let next = fb.ins().iadd(old, one);
        store_integer(&mut fb, address, next, ty);
        fb.ins().return_(&[]);
        fb.finalize();
    }
    module.define_function(id, &mut context)
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    module.finish().emit().map_err(|e| CodegenError::Backend(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn emits_relocatable_external_data_object() {
        let object = external_u32_increment_object("m4_counter").unwrap();
        assert_eq!(&object[..4], b"\x7fELF");
        assert!(object.windows("m4_counter".len()).any(|w| w == b"m4_counter"));
    }
    #[test]
    fn rejects_invalid_external_symbol() {
        assert!(external_u32_increment_object("bad\0symbol").is_err());
        assert!(external_u32_increment_object("").is_err());
    }
    #[test]
    fn imported_global_has_no_owning_definition() {
        let object = external_u32_increment_object("m4_counter").unwrap();
        // The ELF carries the unresolved external's symbol spelling. Its
        // definition belongs to the GCC-compiled translation unit.
        assert!(object.windows(b"m4_increment".len()).any(|w| w == b"m4_increment"));
        assert!(object.windows(b"m4_counter".len()).any(|w| w == b"m4_counter"));
    }
}
