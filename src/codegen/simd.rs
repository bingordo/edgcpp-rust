//! Typed Cranelift lowering for source-proven C complex and fixed GNU vector
//! types. Complex values use EDG's lowered C99 struct representation and its
//! `__c99_complex_*` runtime helper ABI; GNU vectors use Cranelift's 128-bit
//! SIMD types. Unsupported forms fail closed before ELF emission.
use super::*;
use super::fp::FloatType;
use cranelift_codegen::ir::{
    types, AbiParam, Block, FuncRef, GlobalValue, InstBuilder, MemFlags, StackSlot,
    StackSlotData, StackSlotKind, Value,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_frontend::FunctionBuilder;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

fn reject(msg: impl Into<String>) -> CodegenError {
    CodegenError::InvalidFunction(msg.into())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct IntType {
    bits: u8,
    signed: bool,
    is_bool: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VectorElement {
    Int(IntType),
    Float(FloatType),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct VectorType {
    element: VectorElement,
    lanes: u32,
    bytes: u32,
    cranelift: cranelift_codegen::ir::Type,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ComplexType {
    Float,
    Double,
}

impl ComplexType {
    fn bytes(self) -> u32 {
        match self {
            Self::Float => 8,
            Self::Double => 16,
        }
    }
    fn alignment(self) -> u32 {
        match self {
            Self::Float => 4,
            Self::Double => 8,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum SimdType {
    Void,
    Int(IntType),
    Float(FloatType),
    Pointer(crate::TypeId),
    Vector(VectorType),
    Complex(ComplexType),
    Array { element: Box<SimdType>, count: u64 },
}

fn int_machine(bits: u8) -> cranelift_codegen::ir::Type {
    match bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        64 => types::I64,
        _ => unreachable!("validated integer width"),
    }
}

fn float_machine(ty: FloatType) -> cranelift_codegen::ir::Type {
    match ty {
        FloatType::F32 => types::F32,
        FloatType::F64 => types::F64,
    }
}

fn element_machine(element: VectorElement) -> cranelift_codegen::ir::Type {
    match element {
        VectorElement::Int(info) => int_machine(info.bits),
        VectorElement::Float(ty) => float_machine(ty),
    }
}

fn element_bytes(element: VectorElement) -> u32 {
    match element {
        VectorElement::Int(info) => u32::from(info.bits / 8),
        VectorElement::Float(FloatType::F32) => 4,
        VectorElement::Float(FloatType::F64) => 8,
    }
}

fn type_bytes(ty: &SimdType) -> Result<u32, CodegenError> {
    match ty {
        SimdType::Void => Ok(0),
        SimdType::Int(info) => Ok(u32::from(info.bits / 8)),
        SimdType::Float(FloatType::F32) => Ok(4),
        SimdType::Float(FloatType::F64) => Ok(8),
        SimdType::Pointer(_) => Ok(8),
        SimdType::Vector(v) => Ok(v.bytes),
        SimdType::Complex(c) => Ok(c.bytes()),
        SimdType::Array { element, count } => {
            let bytes = u64::from(type_bytes(element)?)
                .checked_mul(*count)
                .ok_or_else(|| reject("array size overflow"))?;
            u32::try_from(bytes).map_err(|_| reject("array size not representable"))
        }
    }
}

fn type_alignment(ty: &SimdType) -> Result<u32, CodegenError> {
    match ty {
        SimdType::Void => Ok(1),
        SimdType::Int(info) => Ok(u32::from(info.bits / 8)),
        SimdType::Float(FloatType::F32) => Ok(4),
        SimdType::Float(FloatType::F64) => Ok(8),
        SimdType::Pointer(_) => Ok(8),
        SimdType::Vector(v) => Ok(v.bytes),
        SimdType::Complex(c) => Ok(c.alignment()),
        SimdType::Array { element, .. } => type_alignment(element),
    }
}

struct TypeSystem<'a> {
    types: HashMap<crate::TypeId, &'a crate::TypeDef>,
    integers: HashMap<crate::TypeId, &'a crate::CIntegerType>,
    floats: HashMap<crate::TypeId, &'a crate::CFloatType>,
    layouts: HashMap<crate::TypeId, &'a crate::TypeObjectSize>,
    arrays: HashMap<crate::TypeId, u64>,
    fields: HashMap<crate::TypeId, Vec<&'a crate::RecordField>>,
    canonical: RefCell<HashMap<crate::TypeId, crate::TypeId>>,
    classified: RefCell<HashMap<crate::TypeId, SimdType>>,
    sizes: RefCell<HashMap<crate::TypeId, u32>>,
}

impl<'a> TypeSystem<'a> {
    fn new(il: &'a Il) -> Self {
        let mut types = HashMap::with_capacity(il.types.len());
        for ty in &il.types {
            types.entry(ty.id).or_insert(ty);
        }
        let mut integers = HashMap::with_capacity(il.c_integer_types.len());
        for ty in &il.c_integer_types {
            integers.entry(ty.id).or_insert(ty);
        }
        let mut floats = HashMap::with_capacity(il.c_float_types.len());
        for ty in &il.c_float_types {
            floats.entry(ty.id).or_insert(ty);
        }
        let mut layouts = HashMap::with_capacity(il.type_object_sizes.len());
        for ty in &il.type_object_sizes {
            layouts.entry(ty.owner).or_insert(ty);
        }
        let mut arrays = HashMap::with_capacity(il.array_bounds.len());
        for bound in &il.array_bounds {
            arrays.entry(bound.array).or_insert(bound.elements);
        }
        let mut fields: HashMap<_, Vec<&crate::RecordField>> = HashMap::new();
        for field in &il.record_fields {
            fields.entry(field.owner).or_default().push(field);
        }
        for list in fields.values_mut() {
            list.sort_by_key(|field| field.position);
        }
        Self {
            types,
            integers,
            floats,
            layouts,
            arrays,
            fields,
            canonical: RefCell::new(HashMap::new()),
            classified: RefCell::new(HashMap::new()),
            sizes: RefCell::new(HashMap::new()),
        }
    }

    fn canonical(&self, ty: crate::TypeId) -> Result<crate::TypeId, CodegenError> {
        if let Some(&cached) = self.canonical.borrow().get(&ty) {
            return Ok(cached);
        }
        let mut current = ty;
        let mut traversed = Vec::new();
        for _ in 0..=self.types.len() {
            let def = self.types.get(&current)
                .ok_or_else(|| reject(format!("missing EDG type {}", current.0)))?;
            if semantic(4, def.kind) != 3 {
                for alias in traversed {
                    self.canonical.borrow_mut().insert(alias, current);
                }
                self.canonical.borrow_mut().insert(ty, current);
                return Ok(current);
            }
            if def.related_role != Some(4) {
                return Err(reject(format!("malformed EDG typeref {}", current.0)));
            }
            traversed.push(current);
            current = def.related
                .ok_or_else(|| reject(format!("unresolved EDG typeref {}", current.0)))?;
        }
        Err(reject("cyclic EDG typeref"))
    }

    fn layout(&self, ty: crate::TypeId) -> Result<&'a crate::TypeObjectSize, CodegenError> {
        self.layouts.get(&ty).copied()
            .ok_or_else(|| reject(format!("missing native layout for type {}", ty.0)))
    }

    fn checked_size(&self, ty: crate::TypeId, visiting: &mut HashSet<crate::TypeId>)
        -> Result<u32, CodegenError>
    {
        let canonical = self.canonical(ty)?;
        if let Some(&size) = self.sizes.borrow().get(&canonical) {
            return Ok(size);
        }
        if !visiting.insert(canonical) {
            return Err(reject("cyclic by-value type layout"));
        }
        let def = self.types.get(&canonical)
            .ok_or_else(|| reject(format!("missing EDG type {}", canonical.0)))?;
        let kind = semantic(4, def.kind);
        if kind == 4 {
            visiting.remove(&canonical);
            self.sizes.borrow_mut().insert(canonical, 0);
            return Ok(0);
        }
        let layout = self.layout(canonical)?;
        let size = match kind {
            1 => {
                let info = self.integers.get(&canonical)
                    .ok_or_else(|| reject("integer type lacks native width metadata"))?;
                if !matches!(info.bits, 8 | 16 | 32 | 64) {
                    return Err(reject("unsupported integer width"));
                }
                let bytes = u64::from(info.bits / 8);
                if layout.bytes != bytes || layout.alignment != bytes {
                    return Err(reject("integer layout disagrees with native width"));
                }
                bytes as u32
            }
            0 if self.floats.contains_key(&canonical) => {
                let info = self.floats.get(&canonical)
                    .ok_or_else(|| reject("float type lacks standard IEEE metadata"))?;
                let bytes = match info.bits {
                    32 => 4,
                    64 => 8,
                    _ => return Err(reject("unsupported float width")),
                };
                if layout.bytes != bytes || layout.alignment != bytes {
                    return Err(reject("float layout disagrees with native width"));
                }
                bytes as u32
            }
            5 => {
                if def.related_role != Some(1) {
                    return Err(reject("pointer lacks native pointee relation"));
                }
                let pointee = def.related
                    .ok_or_else(|| reject("pointer lacks native pointee relation"))?;
                let _ = self.canonical(pointee)?;
                if layout.bytes != 8 || layout.alignment != 8 {
                    return Err(reject("pointer layout is not x86-64 SysV"));
                }
                8
            }
            10 => {
                let element = self.vector_element(def)?;
                let elem_bytes = element_bytes(element);
                if layout.bytes != 16 || layout.alignment != 16 {
                    return Err(reject("only naturally aligned 128-bit GNU vectors are supported"));
                }
                if layout.bytes % u64::from(elem_bytes) != 0 {
                    return Err(reject("vector size is not a multiple of element size"));
                }
                let lanes = layout.bytes / u64::from(elem_bytes);
                if !lanes.is_power_of_two() || !(2..=16).contains(&lanes) {
                    return Err(reject("unsupported GNU vector lane count"));
                }
                layout.bytes as u32
            }
            7 | 9 => {
                if kind == 7 {
                    if let Some(complex) = self.complex_type(canonical)? {
                        if layout.bytes != u64::from(complex.bytes()) ||
                            layout.alignment != u64::from(complex.alignment()) {
                            return Err(reject("lowered complex layout mismatch"));
                        }
                    }
                }
                self.checked_record_layout(canonical, kind, layout, visiting)?
            }
            6 => {
                if def.related_role != Some(2) {
                    return Err(reject("array lacks native element relation"));
                }
                let element = def.related
                    .ok_or_else(|| reject("array element type missing"))?;
                let element_size = self.checked_size(element, visiting)?;
                let count = *self.arrays.get(&canonical)
                    .ok_or_else(|| reject("array lacks fixed native bound"))?;
                let bytes = u64::from(element_size)
                    .checked_mul(count)
                    .ok_or_else(|| reject("array size overflow"))?;
                if layout.bytes != bytes {
                    return Err(reject("array layout disagrees with native bound"));
                }
                if layout.alignment == 0 || !layout.alignment.is_power_of_two() {
                    return Err(reject("array has invalid native alignment"));
                }
                u32::try_from(bytes).map_err(|_| reject("array size not representable"))?
            }
            11 => return Err(reject("unlowered complex type unsupported")),
            12 => return Err(reject("unlowered imaginary type unsupported")),
            13 => return Err(reject("scalable vector type unsupported")),
            2 => return Err(reject("function type is not a value type")),
            _ => return Err(reject("unsupported type in complex/vector module")),
        };
        visiting.remove(&canonical);
        self.sizes.borrow_mut().insert(canonical, size);
        Ok(size)
    }

    fn checked_record_layout(
        &self, canonical: crate::TypeId, kind: u32,
        layout: &crate::TypeObjectSize, visiting: &mut HashSet<crate::TypeId>,
    ) -> Result<u32, CodegenError> {
        let is_union = kind == 9;
        if !crate::limits::native_object_size_fits(layout.bytes) {
            return Err(reject("record has invalid native object size"));
        }
        if layout.alignment == 0 || !layout.alignment.is_power_of_two() {
            return Err(reject("record has invalid native alignment"));
        }
        if layout.bytes % layout.alignment != 0 {
            return Err(reject("record size is not a multiple of native alignment"));
        }
        let fields = self.fields.get(&canonical)
            .ok_or_else(|| reject("record has no native fields"))?;
        let mut previous_end_bit = 0u128;
        for (index, field) in fields.iter().enumerate() {
            if field.position != index as u32 {
                return Err(reject("record field positions are not contiguous"));
            }
            let field_ty = self.canonical(field.ty)?;
            let field_def = self.types.get(&field_ty)
                .ok_or_else(|| reject("record field type missing"))?;
            let field_kind = semantic(4, field_def.kind);
            let is_bitfield = field.bit_width != 0 || field.bit_offset != 0 ||
                (field.name.is_empty() && field_kind == 1);
            if field.name.is_empty() && !is_bitfield {
                return Err(reject("anonymous/unnamed non-bitfield record member unsupported"));
            }
            let width = self.checked_size(field_ty, visiting)?;
            let (end, bit_start, bit_end) = if is_bitfield {
                if field_kind != 1 {
                    return Err(reject("bitfield must have an integer type"));
                }
                let info = self.integers.get(&field_ty)
                    .ok_or_else(|| reject("bitfield lacks EDG integer type"))?;
                if !matches!(info.bits, 8 | 16 | 32 | 64) {
                    return Err(reject("unsupported native bitfield width"));
                }
                if field.bit_width == 0 {
                    if !field.name.is_empty() {
                        return Err(reject("named zero-width bitfield unsupported"));
                    }
                    let bit_start = u128::from(field.byte_offset) * 8
                        + u128::from(field.bit_offset);
                    (field.byte_offset, bit_start, bit_start)
                } else {
                    let total_bits = field.bit_offset.checked_add(field.bit_width)
                        .ok_or_else(|| reject("native bitfield width/position overflow"))?;
                    if field.bit_width > u32::from(info.bits) ||
                        field.bit_offset >= 8 || total_bits > 64 {
                        return Err(reject("unsupported native bitfield width/position"));
                    }
                    let byte_count = u64::from(total_bits.div_ceil(8));
                    let end = field.byte_offset.checked_add(byte_count)
                        .ok_or_else(|| reject("bitfield byte range overflows"))?;
                    let bit_start = u128::from(field.byte_offset) * 8
                        + u128::from(field.bit_offset);
                    let bit_end = bit_start + u128::from(field.bit_width);
                    (end, bit_start, bit_end)
                }
            } else {
                if !matches!(field_kind, 0 | 1 | 5 | 6 | 7 | 9 | 10) {
                    return Err(reject("unsupported record field kind"));
                }
                let end = field.byte_offset.checked_add(u64::from(width))
                    .ok_or_else(|| reject("record field offset overflows"))?;
                (end, u128::from(field.byte_offset) * 8, u128::from(end) * 8)
            };
            if is_union {
                if field.byte_offset != 0 {
                    return Err(reject("nonzero union member offset unsupported"));
                }
            } else {
                if bit_start < previous_end_bit {
                    return Err(reject("record fields overlap outside union"));
                }
                previous_end_bit = bit_end;
            }
            if end > layout.bytes || bit_end > u128::from(layout.bytes) * 8 {
                return Err(reject("record field exceeds native EDG object size"));
            }
        }
        u32::try_from(layout.bytes)
            .map_err(|_| reject("record size not representable"))
    }

    fn size(&self, ty: crate::TypeId) -> Result<u32, CodegenError> {
        self.checked_size(ty, &mut HashSet::new())
    }

    fn vector_element(&self, def: &crate::TypeDef) -> Result<VectorElement, CodegenError> {
        if def.related_role != Some(5) {
            return Err(reject("GNU vector lacks native element relation"));
        }
        let element = def.related
            .ok_or_else(|| reject("GNU vector element type missing"))?;
        let canonical = self.canonical(element)?;
        let element_def = self.types.get(&canonical)
            .ok_or_else(|| reject("GNU vector element type missing definition"))?;
        match semantic(4, element_def.kind) {
            1 => {
                let info = self.integers.get(&canonical)
                    .ok_or_else(|| reject("vector integer element lacks native width"))?;
                if !matches!(info.bits, 8 | 16 | 32 | 64) {
                    return Err(reject("unsupported vector integer element width"));
                }
                Ok(VectorElement::Int(IntType {
                    bits: info.bits,
                    signed: info.signed,
                    is_bool: info.is_bool,
                }))
            }
            0 if self.floats.contains_key(&canonical) => {
                let info = self.floats.get(&canonical)
                    .ok_or_else(|| reject("vector float element lacks standard IEEE metadata"))?;
                match info.bits {
                    32 => Ok(VectorElement::Float(FloatType::F32)),
                    64 => Ok(VectorElement::Float(FloatType::F64)),
                    _ => Err(reject("unsupported vector float element width")),
                }
            }
            _ => Err(reject("unsupported GNU vector element type")),
        }
    }

    fn complex_type(&self, canonical: crate::TypeId)
        -> Result<Option<ComplexType>, CodegenError>
    {
        let def = self.types.get(&canonical)
            .ok_or_else(|| reject("missing record type"))?;
        if semantic(4, def.kind) != 7 {
            return Ok(None);
        }
        let fields = self.fields.get(&canonical)
            .ok_or_else(|| reject("record has no native fields"))?;
        if fields.len() != 1 {
            return Ok(None);
        }
        let field = fields[0];
        if field.position != 0 || field.name != "_Vals" ||
            field.byte_offset != 0 || field.bit_offset != 0 || field.bit_width != 0 {
            return Ok(None);
        }
        let array_ty = self.canonical(field.ty)?;
        let array_def = self.types.get(&array_ty)
            .ok_or_else(|| reject("complex field type missing"))?;
        if semantic(4, array_def.kind) != 6 || array_def.related_role != Some(2) {
            return Ok(None);
        }
        let count = *self.arrays.get(&array_ty)
            .ok_or_else(|| reject("complex value array lacks native bound"))?;
        if count != 2 {
            return Ok(None);
        }
        let element = array_def.related
            .ok_or_else(|| reject("complex value array lacks element type"))?;
        let element = self.canonical(element)?;
        if !self.floats.contains_key(&element) {
            return Ok(None);
        }
        let info = self.floats.get(&element)
            .ok_or_else(|| reject("complex element lacks standard IEEE metadata"))?;
        match info.bits {
            32 => Ok(Some(ComplexType::Float)),
            64 => Ok(Some(ComplexType::Double)),
            _ => Err(reject("unsupported complex component width")),
        }
    }

    fn classify_inner(&self, ty: crate::TypeId, visiting: &mut HashSet<crate::TypeId>)
        -> Result<SimdType, CodegenError>
    {
        let canonical = self.canonical(ty)?;
        if let Some(cached) = self.classified.borrow().get(&canonical).cloned() {
            return Ok(cached);
        }
        if !visiting.insert(canonical) {
            return Err(reject("cyclic by-value type classification"));
        }
        let def = self.types.get(&canonical)
            .ok_or_else(|| reject(format!("missing EDG type {}", canonical.0)))?;
        let result = match semantic(4, def.kind) {
            4 => SimdType::Void,
            1 => {
                let info = self.integers.get(&canonical)
                    .ok_or_else(|| reject("integer type lacks native width metadata"))?;
                if !matches!(info.bits, 8 | 16 | 32 | 64) {
                    return Err(reject("unsupported integer width"));
                }
                SimdType::Int(IntType {
                    bits: info.bits,
                    signed: info.signed,
                    is_bool: info.is_bool,
                })
            }
            0 if self.floats.contains_key(&canonical) => {
                let info = self.floats.get(&canonical)
                    .ok_or_else(|| reject("float type lacks standard IEEE metadata"))?;
                match info.bits {
                    32 => SimdType::Float(FloatType::F32),
                    64 => SimdType::Float(FloatType::F64),
                    _ => return Err(reject("unsupported float width")),
                }
            }
            5 => {
                if def.related_role != Some(1) {
                    return Err(reject("pointer lacks native pointee relation"));
                }
                let pointee = def.related
                    .ok_or_else(|| reject("pointer pointee type missing"))?;
                SimdType::Pointer(pointee)
            }
            10 => {
                let element = self.vector_element(def)?;
                let elem_bytes = element_bytes(element);
                let layout = self.layout(canonical)?;
                if layout.bytes != 16 || layout.alignment != 16 {
                    return Err(reject("only naturally aligned 128-bit GNU vectors are supported"));
                }
                let lanes = layout.bytes / u64::from(elem_bytes);
                let lanes = u32::try_from(lanes)
                    .map_err(|_| reject("vector lane count not representable"))?;
                if !lanes.is_power_of_two() || !(2..=16).contains(&lanes) {
                    return Err(reject("unsupported GNU vector lane count"));
                }
                let cranelift = element_machine(element).by(lanes)
                    .ok_or_else(|| reject("Cranelift cannot represent vector lane count"))?;
                if cranelift.bytes() != 16 {
                    return Err(reject("Cranelift vector width mismatch"));
                }
                SimdType::Vector(VectorType {
                    element,
                    lanes,
                    bytes: 16,
                    cranelift,
                })
            }
            7 => {
                let complex = self.complex_type(canonical)?
                    .ok_or_else(|| reject("unsupported record type in complex/vector module"))?;
                SimdType::Complex(complex)
            }
            6 => {
                if def.related_role != Some(2) {
                    return Err(reject("array lacks native element relation"));
                }
                let element = def.related
                    .ok_or_else(|| reject("array element type missing"))?;
                let element = self.classify_inner(element, visiting)?;
                let count = *self.arrays.get(&canonical)
                    .ok_or_else(|| reject("array lacks fixed native bound"))?;
                SimdType::Array { element: Box::new(element), count }
            }
            11 => return Err(reject("unlowered complex type unsupported")),
            12 => return Err(reject("unlowered imaginary type unsupported")),
            13 => return Err(reject("scalable vector type unsupported")),
            2 => return Err(reject("function type is not a value type")),
            _ => return Err(reject("unsupported type in complex/vector module")),
        };
        // Validate the complete native layout before caching a value type.
        self.checked_size(canonical, &mut HashSet::new())?;
        visiting.remove(&canonical);
        self.classified.borrow_mut().insert(canonical, result.clone());
        Ok(result)
    }

    fn classify(&self, ty: crate::TypeId) -> Result<SimdType, CodegenError> {
        self.classify_inner(ty, &mut HashSet::new())
    }

    fn checked_record_fields(&self, owner: crate::TypeId)
        -> Result<Vec<&'a crate::RecordField>, CodegenError>
    {
        let canonical = self.canonical(owner)?;
        let def = self.types.get(&canonical)
            .ok_or_else(|| reject(format!("missing EDG type {}", canonical.0)))?;
        if !matches!(semantic(4, def.kind), 7 | 9) {
            return Err(reject("offsetof selection requires a record or union type"));
        }
        self.checked_size(canonical, &mut HashSet::new())?;
        let mut fields = self.fields.get(&canonical).cloned()
            .ok_or_else(|| reject("record has no native fields"))?;
        fields.sort_by_key(|field| field.position);
        Ok(fields)
    }

    fn field(&self, owner: crate::TypeId, symbol: crate::SymbolId)
        -> Result<&'a crate::RecordField, CodegenError>
    {
        let canonical = self.canonical(owner)?;
        self.fields.get(&canonical)
            .and_then(|fields| fields.iter().copied().find(|field| field.symbol == symbol))
            .ok_or_else(|| reject("field identity not in native record"))
    }
}

type StatementVariantMap<'a> =
    HashMap<(&'a str, &'a str, &'a str, u32), Option<&'a crate::NativeExpressionVariant>>;

fn collect_statement_variants(il: &Il) -> StatementVariantMap<'_> {
    let mut variants = HashMap::with_capacity(il.native_expression_variants.len());
    for variant in &il.native_expression_variants {
        if let crate::NativeExpressionOwner::Statement { function, statement_path } =
            &variant.owner
        {
            let key = (function.as_str(), statement_path.as_str(),
                       variant.path.as_str(), variant.expression_kind);
            variants.entry(key)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(variant));
        }
    }
    variants
}

/// Detect whether this translation unit contains source-proven complex or GNU
/// vector types. Ordinary integer/FP modules continue through the existing
/// backends unchanged.
fn has_complex_or_vector_types(il: &Il, ts: &TypeSystem<'_>) -> Result<bool, CodegenError> {
    for ty in &il.types {
        match semantic(4, ty.kind) {
            10..=13 => return Ok(true),
            7 => {
                let canonical = ts.canonical(ty.id)?;
                if ts.complex_type(canonical)?.is_some() {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

#[derive(Clone)]
struct FunctionSig {
    params: Vec<SimdType>,
    result: SimdType,
}

#[derive(Clone)]
struct CallInfo {
    name: String,
    sig: FunctionSig,
}

#[derive(Clone)]
struct GlobalInfo {
    symbol: crate::SymbolId,
    name: String,
    ty: SimdType,
    linkage: Linkage,
    initializer: Option<Vec<u8>>,
    literal_relocations: Vec<(usize,u32,i64)>,
    bytes: u32,
    alignment: u32,
}

#[derive(Clone)]
struct LocalSlot {
    ty: SimdType,
    slot: StackSlot,
    bytes: u32,
}

#[derive(Clone)]
struct LValue {
    address: Value,
    ty: SimdType,
}

#[derive(Clone, Copy)]
enum SimdValue {
    Void,
    Int { value: Value, ty: IntType },
    Float { value: Value, ty: FloatType },
    Pointer { value: Value },
    Vector { value: Value, ty: VectorType },
    Complex { real: Value, imag: Value, ty: ComplexType },
}

fn function_sig(ts: &TypeSystem<'_>, il: &Il, fn_ty: crate::TypeId)
    -> Result<FunctionSig, CodegenError>
{
    let canonical = ts.canonical(fn_ty)?;
    let def = ts.types.get(&canonical)
        .ok_or_else(|| reject("missing function type"))?;
    if semantic(4, def.kind) != 2 || def.related_role != Some(3) {
        return Err(reject("callee type is not a C function prototype"));
    }
    let proto = il.function_signatures.iter().find(|s| s.owner == canonical)
        .ok_or_else(|| reject("function type lacks prototype metadata"))?;
    if proto.variadic || !proto.prototyped {
        return Err(reject("variadic/unprototyped function ABI unsupported"));
    }
    let mut declared: Vec<_> = il.type_parameters.iter()
        .filter(|p| p.owner == canonical).collect();
    declared.sort_by_key(|p| p.position);
    if declared.iter().enumerate().any(|(i, p)| p.position != i as u32) {
        return Err(reject("noncontiguous function parameters"));
    }
    let params = declared.iter().map(|p| ts.classify(p.ty))
        .collect::<Result<Vec<_>, _>>()?;
    let result = ts.classify(def.related
        .ok_or_else(|| reject("function return type missing"))?)?;
    Ok(FunctionSig { params, result })
}

fn machine_types(ty: &SimdType) -> Result<Vec<cranelift_codegen::ir::Type>, CodegenError> {
    match ty {
        SimdType::Void => Ok(Vec::new()),
        SimdType::Int(info) => Ok(vec![int_machine(info.bits)]),
        SimdType::Float(ty) => Ok(vec![float_machine(*ty)]),
        SimdType::Pointer(_) => Ok(vec![types::I64]),
        SimdType::Vector(v) => Ok(vec![v.cranelift]),
        SimdType::Complex(ComplexType::Float) => Ok(vec![types::F64]),
        SimdType::Complex(ComplexType::Double) => Ok(vec![types::F64, types::F64]),
        SimdType::Array { .. } => Err(reject("array value ABI unsupported")),
    }
}

fn valid_c_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty() &&
        (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') &&
        bytes[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn collect_globals(
    il: &Il, ts: &TypeSystem<'_>, literals: &super::CheckedStaticLiterals<'_>,
) -> Result<HashMap<crate::SymbolId, GlobalInfo>, CodegenError>
{
    if !il.global_aggregate_relocations.is_empty() {
        return Err(reject("global aggregate pointer relocations unsupported"));
    }
    if !il.global_routine_relocations.is_empty() {
        return Err(reject("global routine initializer relocation unsupported"));
    }
    for relocation in &il.global_literal_relocations {
        if !il.global_variables.iter().any(|variable| variable.symbol == relocation.symbol) {
            return Err(reject("literal relocation owner is not a native global"));
        }
    }
    let mut names = HashMap::new();
    for sym in &il.symbols {
        if sym.kind == 2 {
            names.entry(sym.id).or_insert(sym.name.as_str());
        }
    }
    let mut declared_types = HashMap::new();
    for edge in &il.symbol_types {
        declared_types.entry(edge.symbol).or_insert(edge.ty);
    }
    let mut materializations = HashMap::new();
    for m in &il.global_materializations {
        materializations.entry(m.symbol).or_insert(m);
    }
    let mut images = HashMap::new();
    for image in &il.global_aggregate_initializers {
        if images.insert(image.symbol, image).is_some() {
            return Err(reject("duplicate native global aggregate initializer"));
        }
    }
    let mut float_images = HashMap::new();
    for image in &il.global_float_initializers {
        float_images.entry(image.symbol).or_insert(image);
    }
    let mut integer_images = HashMap::new();
    for image in &il.initializer_integers {
        integer_images.entry(image.symbol).or_insert(image);
    }
    let mut referenced = HashSet::new();
    for expr in &il.expressions {
        if semantic(2, expr.kind) == 2 {
            if let Some(symbol) = expr.symbol_id {
                referenced.insert(symbol);
            }
        }
    }
    for addr in &il.constant_addresses {
        referenced.insert(addr.symbol);
    }
    let mut result = HashMap::new();
    for meta in &il.global_variables {
        let symbol = meta.symbol;
        let defined_c = il.cpp_language == Some(false) &&
            !meta.thread_local && !meta.local_to_function &&
            (meta.linkage == 3 || (meta.linkage == 1 && meta.explicit_initializer));
        if !referenced.contains(&symbol) && !defined_c {
            continue;
        }
        if meta.thread_local || meta.local_to_function ||
            il.static_local_owners.iter().any(|o| o.symbol == symbol) {
            return Err(reject("TLS/static function global unsupported"));
        }
        let raw_name = names.get(&symbol).copied().unwrap_or("");
        let compiler_generated = materializations.get(&symbol)
            .is_some_and(|m| m.compiler_generated);
        let name = if valid_c_name(raw_name) {
            raw_name.to_owned()
        } else if compiler_generated {
            format!("__edg_tmp_{}", symbol.0)
        } else {
            return Err(reject(format!("non-C or ambiguous global linkage name: {raw_name}")));
        };
        let declared = *declared_types.get(&symbol)
            .ok_or_else(|| reject("global missing declared type"))?;
        let ty = ts.classify(declared)?;
        let bytes = ts.size(declared)?;
        let alignment = ts.layout(ts.canonical(declared)?)?.alignment;
        let alignment = u32::try_from(alignment)
            .map_err(|_| reject("global alignment not representable"))?;
        let defined = meta.linkage != 1 || meta.explicit_initializer;
        let linkage = if !defined {
            Linkage::Import
        } else if meta.linkage == 2 {
            Linkage::Local
        } else {
            Linkage::Export
        };
        let initializer = if let Some(image) = images.get(&symbol) {
            if image.bytes.len() != bytes as usize {
                return Err(reject("global native aggregate image/type size mismatch"));
            }
            Some(image.bytes.clone())
        } else if let Some(image) = float_images.get(&symbol) {
            let width = image.width as usize / 8;
            if width != bytes as usize {
                return Err(reject("global float image/type size mismatch"));
            }
            let mut bytes_vec = vec![0u8; width];
            bytes_vec.copy_from_slice(&image.bits.to_le_bytes()[..width]);
            Some(bytes_vec)
        } else if let Some(image) = integer_images.get(&symbol) {
            let width = bytes as usize;
            let mut bytes_vec = vec![0u8; width];
            let raw = image.value.to_le_bytes();
            let copy = width.min(raw.len());
            bytes_vec[..copy].copy_from_slice(&raw[..copy]);
            Some(bytes_vec)
        } else if meta.explicit_initializer {
            return Err(reject(format!("global {name} has unsupported initializer")));
        } else {
            None
        };
        let mut literal_relocations=Vec::new();
        if let Some(records)=literals.relocations.get(&symbol) {
            if !images.contains_key(&symbol) || !meta.explicit_initializer ||
                matches!(&ty,
                    SimdType::Int(_)|SimdType::Float(_)|SimdType::Pointer(_)) {
                return Err(reject(
                    "literal relocation requires explicit aggregate global image"));
            }
            literal_relocations.reserve(records.len());
            for relocation in records {
                let offset=usize::try_from(relocation.offset)
                    .map_err(|_|reject("literal relocation offset out of range"))?;
                literal_relocations.push((offset,relocation.literal_id,relocation.addend));
            }
            super::validate_pointer_relocation_ranges(
                &mut literal_relocations,bytes as usize,|relocation|relocation.0)?;
        }
        result.insert(symbol, GlobalInfo {
            symbol, name, ty, linkage, initializer, literal_relocations, bytes, alignment,
        });
    }
    Ok(result)
}

fn collect_calls(il: &Il, ts: &TypeSystem<'_>, graph: &Graph)
    -> Result<HashMap<crate::SymbolId, CallInfo>, CodegenError>
{
    let mut names = HashMap::new();
    for sym in &il.symbols {
        if sym.kind == 1 {
            names.entry(sym.id).or_insert(sym.name.as_str());
        }
    }
    let mut symbol_types = HashMap::new();
    for edge in &il.symbol_types {
        symbol_types.entry(edge.symbol).or_insert(edge.ty);
    }
    let mut defined = HashSet::new();
    for entity in &il.entities {
        if let crate::Entity::Routine { name, has_definition } = entity {
            if *has_definition {
                defined.insert(name.as_str());
            }
        }
    }
    let mut result = HashMap::new();
    for expr in &graph.expressions {
        if semantic(2, expr.data.kind) != 3 {
            continue;
        }
        if expr.data.operator.map(|op| semantic(3, op)) != Some(54) {
            continue;
        }
        let Some(callee) = expr.operands.first().copied() else { continue; };
        let Some(callee_node) = graph.expression(callee) else { continue; };
        if semantic(2, callee_node.data.kind) != 6 {
            return Err(reject("indirect calls unsupported in complex/vector module"));
        }
        let symbol = callee_node.data.symbol_id
            .ok_or_else(|| reject("direct callee lacks native symbol"))?;
        if result.contains_key(&symbol) {
            continue;
        }
        let name = names.get(&symbol).copied()
            .ok_or_else(|| reject("direct callee is not a named routine"))?;
        if !valid_c_name(name) {
            return Err(reject(format!("non-C/ambiguous direct-call symbol {name}")));
        }
        let fn_ty = *symbol_types.get(&symbol)
            .ok_or_else(|| reject("direct callee lacks native function type"))?;
        let sig = function_sig(ts, il, fn_ty)?;
        result.insert(symbol, CallInfo {
            name: name.to_owned(),
            sig,
        });
    }
    Ok(result)
}

fn emit_module(il: &Il, ts: &TypeSystem<'_>, graph: &Graph)
    -> Result<Vec<u8>, CodegenError>
{
    let variants = collect_statement_variants(il);
    let literals = super::checked_static_literals(il)?;
    let globals = collect_globals(il, ts, &literals)?;
    let calls = collect_calls(il, ts, graph)?;
    let mut flags = settings::builder();
    flags.set("opt_level", "speed")
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let isa = cranelift_codegen::isa::lookup_by_name(target::ABI.isa_name())
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?
        .finish(settings::Flags::new(flags))
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?;
    let builder = ObjectBuilder::new(isa, "edgcpp_simd",
        cranelift_module::default_libcall_names())
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let mut module = ObjectModule::new(builder);

    // Immutable EDG string-literal objects own exact source bytes in
    // read-only data; aggregate pointer slots reference them by identity.
    let mut used_literals=Vec::new();
    for global in globals.values() {
        for &(_,literal_id,_) in &global.literal_relocations {
            used_literals.push(literal_id);
        }
    }
    used_literals.sort_unstable();
    used_literals.dedup();
    let mut literal_ids=HashMap::new();
    for literal_id in used_literals {
        let literal=literals.objects.get(&literal_id)
            .ok_or_else(|| reject("missing checked static literal object"))?;
        let id=module.declare_anonymous_data(false,false)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        let mut data=cranelift_module::DataDescription::new();
        data.set_align(1);
        data.define(literal.bytes.clone().into_boxed_slice());
        module.define_data(id,&data)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        literal_ids.insert(literal_id,id);
    }

    // Declare globals before functions so data symbols are available.
    let mut global_ids = HashMap::new();
    for g in globals.values() {
        let id = module.declare_data(&g.name, g.linkage, true, false)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        global_ids.insert(g.symbol, id);
    }
    for g in globals.values() {
        if g.linkage == Linkage::Import {
            continue;
        }
        let id = *global_ids.get(&g.symbol)
            .ok_or_else(|| reject("missing global declaration"))?;
        let mut data = cranelift_module::DataDescription::new();
        data.set_align(u64::from(g.alignment));
        if let Some(bytes) = &g.initializer {
            data.define(bytes.clone().into_boxed_slice());
        } else {
            data.define_zeroinit(g.bytes as usize);
        }
        for &(offset,literal_id,addend) in &g.literal_relocations {
            if offset>u32::MAX as usize {
                return Err(reject("aggregate relocation offset exceeds ELF bound"));
            }
            let target_id=*literal_ids.get(&literal_id)
                .ok_or_else(|| reject("literal relocation target not declared"))?;
            let global=module.declare_data_in_data(target_id,&mut data);
            data.write_data_addr(offset as u32,global,addend);
        }
        module.define_data(id, &data)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
    }

    // Collect defined routines and their signatures.
    let mut defined_routines = Vec::new();
    let mut routine_sigs = HashMap::new();
    let mut symbol_types = HashMap::new();
    for edge in &il.symbol_types {
        symbol_types.entry(edge.symbol).or_insert(edge.ty);
    }
    for entity in &il.entities {
        let crate::Entity::Routine { name, has_definition: true } = entity else { continue; };
        let routine = graph.routine_for_function(name)
            .ok_or_else(|| reject("missing routine identity"))?;
        let fn_ty = *symbol_types.get(&routine)
            .ok_or_else(|| reject("routine lacks declared type"))?;
        let sig = function_sig(ts, il, fn_ty)?;
        routine_sigs.insert(routine, sig);
        defined_routines.push((name.as_str(), routine));
    }

    // Declare all defined and called functions before emitting bodies.
    let mut func_ids: HashMap<String, cranelift_module::FuncId> = HashMap::new();
    for (name, routine) in &defined_routines {
        let sig = routine_sigs.get(routine)
            .ok_or_else(|| reject("missing routine signature"))?;
        let mut signature = module.make_signature();
        for ty in &sig.params {
            for machine in machine_types(ty)? {
                signature.params.push(AbiParam::new(machine));
            }
        }
        for machine in machine_types(&sig.result)? {
            signature.returns.push(AbiParam::new(machine));
        }
        let id = module.declare_function(name, Linkage::Export, &signature)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        func_ids.insert((*name).to_owned(), id);
    }
    for call in calls.values() {
        if func_ids.contains_key(call.name.as_str()) {
            continue;
        }
        let mut signature = module.make_signature();
        for ty in &call.sig.params {
            for machine in machine_types(ty)? {
                signature.params.push(AbiParam::new(machine));
            }
        }
        for machine in machine_types(&call.sig.result)? {
            signature.returns.push(AbiParam::new(machine));
        }
        let id = module.declare_function(&call.name, Linkage::Import, &signature)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        func_ids.insert(call.name.clone(), id);
    }

    for (name, routine) in &defined_routines {
        let sig = routine_sigs.get(routine)
            .ok_or_else(|| reject("missing routine signature"))?;
        let id = *func_ids.get(*name)
            .ok_or_else(|| reject("missing declared routine"))?;
        emit_function(il, ts, graph, &variants, &mut module, id, name, *routine, sig,
            &globals, &global_ids, &calls, &func_ids)?;
    }
    module.finish().emit().map_err(|e| CodegenError::Backend(e.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn emit_function<'a>(
    il: &'a Il, ts: &'a TypeSystem<'a>, graph: &'a Graph,
    variants: &'a StatementVariantMap<'a>,
    module: &mut ObjectModule, id: cranelift_module::FuncId,
    name: &str, routine: crate::SymbolId, sig: &FunctionSig,
    globals: &HashMap<crate::SymbolId, GlobalInfo>,
    global_ids: &HashMap<crate::SymbolId, cranelift_module::DataId>,
    calls: &HashMap<crate::SymbolId, CallInfo>,
    func_ids: &HashMap<String, cranelift_module::FuncId>,
) -> Result<(), CodegenError> {
    let mut context = module.make_context();
    for ty in &sig.params {
        for machine in machine_types(ty)? {
            context.func.signature.params.push(AbiParam::new(machine));
        }
    }
    for machine in machine_types(&sig.result)? {
        context.func.signature.returns.push(AbiParam::new(machine));
    }
    let mut global_values = HashMap::new();
    for symbol in globals.keys() {
        let gid = *global_ids.get(symbol)
            .ok_or_else(|| reject("missing global declaration"))?;
        global_values.insert(*symbol,
            module.declare_data_in_func(gid, &mut context.func));
    }
    let mut call_values = HashMap::new();
    for (symbol, call) in calls {
        let fid = *func_ids.get(&call.name)
            .ok_or_else(|| reject("missing call declaration"))?;
        call_values.insert(*symbol,
            module.declare_func_in_func(fid, &mut context.func));
    }
    let mut fb_context = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut context.func, &mut fb_context);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        let machine_values = fb.block_params(entry).to_vec();

        // Build local and parameter slots.
        let mut locals = HashMap::new();
        let mut params = HashMap::new();
        let mut param_values = machine_values.iter().copied();
        let mut declared_params: Vec<_> = il.function_parameters.iter()
            .filter(|p| p.routine == routine).collect();
        declared_params.sort_by_key(|p| p.position);
        if declared_params.len() != sig.params.len() {
            return Err(reject("declared/defined parameter count mismatch"));
        }
        for (index, param) in declared_params.iter().enumerate() {
            if param.position != Some(index as u32) || param.implicit_this ||
                param.compiler_generated {
                return Err(reject("unsupported/misordered function parameter"));
            }
            let ty = ts.classify(param.ty)?;
            if ty != sig.params[index] {
                return Err(reject("declared/defined parameter type mismatch"));
            }
            let bytes = ts.size(param.ty)?;
            let alignment = ts.layout(ts.canonical(param.ty)?)?.alignment;
            let alignment = u32::try_from(alignment)
                .map_err(|_| reject("parameter alignment not representable"))?;
            let log2 = alignment.trailing_zeros() as u8;
            let slot = fb.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot, bytes, log2));
            let address = fb.ins().stack_addr(types::I64, slot, 0);
            let machine = machine_types(&ty)?;
            let mut incoming = Vec::with_capacity(machine.len());
            for _ in 0..machine.len() {
                incoming.push(param_values.next()
                    .ok_or_else(|| reject("missing physical function parameter"))?);
            }
            store_incoming(&mut fb, address, &ty, &incoming)?;
            let info = LocalSlot { ty, slot, bytes };
            params.insert(param.symbol, info);
        }
        if param_values.next().is_some() {
            return Err(reject("extra physical function parameters"));
        }

        let mut routine_locals: Vec<_> = il.local_variables.iter()
            .filter(|v| v.routine == routine).collect();
        routine_locals.sort_by_key(|v| v.symbol.0);
        for local in routine_locals {
            if local.static_storage || local.handler_parameter ||
                local.structured_binding {
                return Err(reject("unsupported local storage class"));
            }
            let ty = ts.classify(local.ty)?;
            let bytes = ts.size(local.ty)?;
            let alignment = ts.layout(ts.canonical(local.ty)?)?.alignment;
            let alignment = u32::try_from(alignment)
                .map_err(|_| reject("local alignment not representable"))?;
            let log2 = alignment.trailing_zeros() as u8;
            let slot = fb.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot, bytes, log2));
            locals.insert(local.symbol, LocalSlot { ty, slot, bytes });
        }

        let mut ctx = FnCtx {
            il, ts, graph, variants,
            locals, params, globals, calls,
            global_values, call_values,
            result: sig.result.clone(),
            loops: Vec::new(),
        };
        let roots: Vec<_> = graph.roots(name).map(|(id, _)| id).collect();
        if roots.len() != 1 {
            return Err(reject("expected one routine root statement"));
        }
        let live = emit_stmt(&mut ctx, &mut fb, roots[0])?;
        if live {
            if matches!(sig.result, SimdType::Void) {
                fb.ins().return_(&[]);
            } else {
                return Err(reject("some path has no return"));
            }
        }
        fb.finalize();
    }
    module.define_function(id, &mut context)
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    module.clear_context(&mut context);
    Ok(())
}

struct FnCtx<'a> {
    il: &'a Il,
    ts: &'a TypeSystem<'a>,
    graph: &'a Graph,
    variants: &'a StatementVariantMap<'a>,
    locals: HashMap<crate::SymbolId, LocalSlot>,
    params: HashMap<crate::SymbolId, LocalSlot>,
    globals: &'a HashMap<crate::SymbolId, GlobalInfo>,
    calls: &'a HashMap<crate::SymbolId, CallInfo>,
    global_values: HashMap<crate::SymbolId, GlobalValue>,
    call_values: HashMap<crate::SymbolId, FuncRef>,
    result: SimdType,
    loops: Vec<LoopTargets>,
}

#[derive(Clone, Copy)]
struct LoopTargets {
    break_to: Block,
    continue_to: Block,
}

fn store_incoming(
    fb: &mut FunctionBuilder<'_>, address: Value, ty: &SimdType,
    incoming: &[Value],
) -> Result<(), CodegenError> {
    match ty {
        SimdType::Void => Ok(()),
        SimdType::Int(info) => {
            let raw = incoming.first().copied()
                .ok_or_else(|| reject("missing integer parameter"))?;
            let extended = extend_int(fb, raw, *info);
            store_int(fb, address, extended, *info);
            Ok(())
        }
        SimdType::Float(ty) => {
            let raw = incoming.first().copied()
                .ok_or_else(|| reject("missing float parameter"))?;
            fb.ins().store(MemFlags::new(), raw, address, 0);
            let _ = ty;
            Ok(())
        }
        SimdType::Pointer(_) => {
            let raw = incoming.first().copied()
                .ok_or_else(|| reject("missing pointer parameter"))?;
            fb.ins().store(MemFlags::new(), raw, address, 0);
            Ok(())
        }
        SimdType::Vector(v) => {
            let raw = incoming.first().copied()
                .ok_or_else(|| reject("missing vector parameter"))?;
            fb.ins().store(MemFlags::new(), raw, address, 0);
            let _ = v;
            Ok(())
        }
        SimdType::Complex(ComplexType::Float) => {
            let raw = incoming.first().copied()
                .ok_or_else(|| reject("missing complex float parameter"))?;
            fb.ins().store(MemFlags::new(), raw, address, 0);
            Ok(())
        }
        SimdType::Complex(ComplexType::Double) => {
            if incoming.len() != 2 {
                return Err(reject("complex double parameter needs two pieces"));
            }
            fb.ins().store(MemFlags::new(), incoming[0], address, 0);
            fb.ins().store(MemFlags::new(), incoming[1], address, 8);
            Ok(())
        }
        SimdType::Array { .. } => Err(reject("array parameter ABI unsupported")),
    }
}

fn extend_int(fb: &mut FunctionBuilder<'_>, raw: Value, info: IntType) -> Value {
    let extended = match info.bits {
        64 => raw,
        32 => if info.signed { fb.ins().sextend(types::I64, raw) }
              else { fb.ins().uextend(types::I64, raw) },
        16 => if info.signed { fb.ins().sextend(types::I64, raw) }
              else { fb.ins().uextend(types::I64, raw) },
        8 => if info.signed { fb.ins().sextend(types::I64, raw) }
             else { fb.ins().uextend(types::I64, raw) },
        _ => raw,
    };
    normalize_int(fb, extended, info)
}

fn normalize_int(fb: &mut FunctionBuilder<'_>, value: Value, info: IntType) -> Value {
    if info.is_bool {
        let condition = fb.ins().icmp_imm(IntCC::NotEqual, value, 0);
        let one = fb.ins().iconst(types::I64, 1);
        let zero = fb.ins().iconst(types::I64, 0);
        return fb.ins().select(condition, one, zero);
    }
    if info.bits == 64 { return value; }
    let narrow = fb.ins().ireduce(int_machine(info.bits), value);
    if info.signed { fb.ins().sextend(types::I64, narrow) }
    else { fb.ins().uextend(types::I64, narrow) }
}

fn store_int(fb: &mut FunctionBuilder<'_>, address: Value, value: Value, info: IntType) -> Value {
    let normalized = normalize_int(fb, value, info);
    let narrow = if info.bits == 64 { normalized }
        else { fb.ins().ireduce(int_machine(info.bits), normalized) };
    fb.ins().store(MemFlags::new(), narrow, address, 0);
    normalized
}

fn load_int(fb: &mut FunctionBuilder<'_>, address: Value, info: IntType) -> Value {
    let raw = fb.ins().load(int_machine(info.bits), MemFlags::new(), address, 0);
    extend_int(fb, raw, info)
}

fn load_value(_ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, lv: &LValue)
    -> Result<SimdValue, CodegenError>
{
    match &lv.ty {
        SimdType::Int(info) => Ok(SimdValue::Int {
            value: load_int(fb, lv.address, *info), ty: *info,
        }),
        SimdType::Float(ty) => {
            let value = fb.ins().load(float_machine(*ty), MemFlags::new(), lv.address, 0);
            Ok(SimdValue::Float { value, ty: *ty })
        }
        SimdType::Pointer(_) => {
            let value = fb.ins().load(types::I64, MemFlags::new(), lv.address, 0);
            Ok(SimdValue::Pointer { value })
        }
        SimdType::Vector(v) => {
            let value = fb.ins().load(v.cranelift, MemFlags::new(), lv.address, 0);
            Ok(SimdValue::Vector { value, ty: *v })
        }
        SimdType::Complex(ComplexType::Float) => {
            let real = fb.ins().load(types::F32, MemFlags::new(), lv.address, 0);
            let imag = fb.ins().load(types::F32, MemFlags::new(), lv.address, 4);
            Ok(SimdValue::Complex { real, imag, ty: ComplexType::Float })
        }
        SimdType::Complex(ComplexType::Double) => {
            let real = fb.ins().load(types::F64, MemFlags::new(), lv.address, 0);
            let imag = fb.ins().load(types::F64, MemFlags::new(), lv.address, 8);
            Ok(SimdValue::Complex { real, imag, ty: ComplexType::Double })
        }
        SimdType::Array { .. } => Err(reject("array rvalue unsupported")),
        SimdType::Void => Ok(SimdValue::Void),
    }
}

fn store_value(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, lv: &LValue, value: SimdValue)
    -> Result<SimdValue, CodegenError>
{
    match &lv.ty {
        SimdType::Int(info) => {
            let converted = convert_to_int(ctx, fb, value, *info)?;
            let stored = store_int(fb, lv.address, converted, *info);
            Ok(SimdValue::Int { value: stored, ty: *info })
        }
        SimdType::Float(ty) => {
            let converted = convert_to_float(ctx, fb, value, *ty)?;
            fb.ins().store(MemFlags::new(), converted, lv.address, 0);
            Ok(SimdValue::Float { value: converted, ty: *ty })
        }
        SimdType::Pointer(_) => {
            let SimdValue::Pointer { value } = value else {
                return Err(reject("non-pointer value stored to pointer object"));
            };
            fb.ins().store(MemFlags::new(), value, lv.address, 0);
            Ok(SimdValue::Pointer { value })
        }
        SimdType::Vector(v) => {
            let SimdValue::Vector { value, ty } = value else {
                return Err(reject("non-vector value stored to vector object"));
            };
            if ty != *v {
                return Err(reject("vector assignment type mismatch"));
            }
            fb.ins().store(MemFlags::new(), value, lv.address, 0);
            Ok(SimdValue::Vector { value, ty })
        }
        SimdType::Complex(ComplexType::Float) => {
            let SimdValue::Complex { real, imag, ty } = value else {
                return Err(reject("non-complex value stored to complex object"));
            };
            if ty != ComplexType::Float {
                return Err(reject("complex assignment type mismatch"));
            }
            fb.ins().store(MemFlags::new(), real, lv.address, 0);
            fb.ins().store(MemFlags::new(), imag, lv.address, 4);
            Ok(SimdValue::Complex { real, imag, ty })
        }
        SimdType::Complex(ComplexType::Double) => {
            let SimdValue::Complex { real, imag, ty } = value else {
                return Err(reject("non-complex value stored to complex object"));
            };
            if ty != ComplexType::Double {
                return Err(reject("complex assignment type mismatch"));
            }
            fb.ins().store(MemFlags::new(), real, lv.address, 0);
            fb.ins().store(MemFlags::new(), imag, lv.address, 8);
            Ok(SimdValue::Complex { real, imag, ty })
        }
        SimdType::Array { .. } => Err(reject("array assignment unsupported")),
        SimdType::Void => Err(reject("cannot store void value")),
    }
}

fn convert_to_int(_ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: SimdValue, target: IntType)
    -> Result<Value, CodegenError>
{
    match value {
        SimdValue::Int { value, .. } => Ok(normalize_int(fb, value, target)),
        SimdValue::Float { value, ty } => {
            let converted = if target.signed {
                fb.ins().fcvt_to_sint(types::I64, value)
            } else {
                fb.ins().fcvt_to_uint(types::I64, value)
            };
            let _ = ty;
            Ok(normalize_int(fb, converted, target))
        }
        SimdValue::Pointer { value } => Ok(normalize_int(fb, value, target)),
        _ => Err(reject("unsupported conversion to integer")),
    }
}

fn convert_to_float(_ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: SimdValue, target: FloatType)
    -> Result<Value, CodegenError>
{
    match value {
        SimdValue::Float { value, ty } => {
            let converted = match (ty, target) {
                (FloatType::F32, FloatType::F64) => fb.ins().fpromote(types::F64, value),
                (FloatType::F64, FloatType::F32) => fb.ins().fdemote(types::F32, value),
                _ => value,
            };
            Ok(converted)
        }
        SimdValue::Int { value, ty } => {
            let converted = if ty.signed {
                fb.ins().fcvt_from_sint(float_machine(target), value)
            } else {
                fb.ins().fcvt_from_uint(float_machine(target), value)
            };
            Ok(converted)
        }
        _ => Err(reject("unsupported conversion to float")),
    }
}

fn convert_value(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: SimdValue, target: &SimdType)
    -> Result<SimdValue, CodegenError>
{
    match target {
        SimdType::Void => Ok(SimdValue::Void),
        SimdType::Int(info) => {
            let converted = convert_to_int(ctx, fb, value, *info)?;
            Ok(SimdValue::Int { value: converted, ty: *info })
        }
        SimdType::Float(ty) => {
            let converted = convert_to_float(ctx, fb, value, *ty)?;
            Ok(SimdValue::Float { value: converted, ty: *ty })
        }
        SimdType::Pointer(_) => match value {
            SimdValue::Pointer { .. } => Ok(value),
            SimdValue::Int { value, .. } => Ok(SimdValue::Pointer { value }),
            _ => Err(reject("unsupported conversion to pointer")),
        },
        SimdType::Vector(v) => match value {
            SimdValue::Vector { value, ty } if ty == *v => Ok(SimdValue::Vector { value, ty }),
            SimdValue::Vector { value, ty } if ty.bytes == v.bytes && ty.lanes == v.lanes => {
                let converted = fb.ins().bitcast(v.cranelift, MemFlags::new(), value);
                Ok(SimdValue::Vector { value: converted, ty: *v })
            }
            _ => Err(reject("unsupported vector conversion")),
        },
        SimdType::Complex(c) => match value {
            SimdValue::Complex { real, imag, ty } if ty == *c => {
                Ok(SimdValue::Complex { real, imag, ty })
            }
            _ => Err(reject("unsupported complex conversion")),
        },
        SimdType::Array { .. } => Err(reject("array value conversion unsupported")),
    }
}

fn convert_cast(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    value: SimdValue, target: &SimdType) -> Result<SimdValue, CodegenError>
{
    if let (SimdType::Vector(v), SimdValue::Vector { value: raw, ty }) = (target, &value) {
        if ty.bytes == v.bytes && ty.lanes != v.lanes {
            // An explicit GNU representation cast preserves the complete bit
            // pattern even when the lane interpretation changes. Implicit
            // assignment conversions marked by EDG stay rejected here.
            if ctx.graph.implicit_vector_cast_source(id).is_some() {
                return Err(reject("unsupported implicit vector conversion"));
            }
            let flags = MemFlags::new()
                .with_endianness(cranelift_codegen::ir::Endianness::Little);
            let converted = fb.ins().bitcast(v.cranelift, flags, *raw);
            return Ok(SimdValue::Vector { value: converted, ty: *v });
        }
    }
    convert_value(ctx, fb, value, target)
}

fn lvalue_address(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId)
    -> Result<LValue, CodegenError>
{
    let node = ctx.graph.expression(id)
        .ok_or_else(|| reject("missing lvalue expression"))?;
    match semantic(2, node.data.kind) {
        2 => {
            let symbol = node.data.symbol_id
                .ok_or_else(|| reject("variable lvalue lacks symbol"))?;
            if let Some(local) = ctx.params.get(&symbol) {
                let address = fb.ins().stack_addr(types::I64, local.slot, 0);
                return Ok(LValue { address, ty: local.ty.clone() });
            }
            if let Some(local) = ctx.locals.get(&symbol) {
                let address = fb.ins().stack_addr(types::I64, local.slot, 0);
                return Ok(LValue { address, ty: local.ty.clone() });
            }
            if let Some(global) = ctx.globals.get(&symbol) {
                let gv = *ctx.global_values.get(&symbol)
                    .ok_or_else(|| reject("global value not declared in function"))?;
                let address = fb.ins().global_value(types::I64, gv);
                return Ok(LValue { address, ty: global.ty.clone() });
            }
            Err(reject("unresolved variable lvalue"))
        }
        3 => {
            let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
            match op {
                11 | 57 if node.operands.len() == 1 =>
                    lvalue_address(ctx, fb, node.operands[0]),
                44 if node.operands.len() == 1 => {
                    let pointer = lower_expr(ctx, fb, node.operands[0])?;
                    let SimdValue::Pointer { value } = pointer else {
                        return Err(reject("indirection requires pointer value"));
                    };
                    let ty = ctx.ts.classify(node.data.type_id
                        .ok_or_else(|| reject("indirect lvalue lacks type"))?)?;
                    Ok(LValue { address: value, ty })
                }
                45 if node.operands.len() == 2 => {
                    let (pointer_id, index_id) = (node.operands[0], node.operands[1]);
                    let pointer = lower_expr(ctx, fb, pointer_id)?;
                    let SimdValue::Pointer { value: base } = pointer else {
                        return Err(reject("subscript base is not a pointer"));
                    };
                    let index = lower_expr(ctx, fb, index_id)?;
                    let index = match index {
                        SimdValue::Int { value, .. } => value,
                        _ => return Err(reject("subscript index is not an integer")),
                    };
                    let element_ty = ctx.ts.classify(node.data.type_id
                        .ok_or_else(|| reject("subscript lvalue lacks type"))?)?;
                    let stride = type_bytes(&element_ty)?;
                    let stride_value = fb.ins().iconst(types::I64, i64::from(stride));
                    let offset = fb.ins().imul(index, stride_value);
                    let address = fb.ins().iadd(base, offset);
                    Ok(LValue { address, ty: element_ty })
                }
                52 | 53 if node.operands.len() == 2 => {
                    let field_node = ctx.graph.expression(node.operands[1])
                        .ok_or_else(|| reject("missing field designator"))?;
                    if semantic(2, field_node.data.kind) != 5 {
                        return Err(reject("field selection requires native field designator"));
                    }
                    let symbol = field_node.data.symbol_id
                        .ok_or_else(|| reject("field designator lacks symbol"))?;
                    let (base_address, owner_id) = if op == 52 {
                        let base = lvalue_address(ctx, fb, node.operands[0])?;
                        let owner_id = match &base.ty {
                            SimdType::Complex(_) => ctx.ts.canonical(
                                expression_type_id(ctx.graph, node.operands[0])?)?,
                            _ => return Err(reject("field selection base is not a record")),
                        };
                        (base.address, owner_id)
                    } else {
                        let pointer = lower_expr(ctx, fb, node.operands[0])?;
                        let SimdValue::Pointer { value } = pointer else {
                            return Err(reject("arrow selection requires pointer"));
                        };
                        let pointer_ty = ctx.ts.classify(
                            expression_type_id(ctx.graph, node.operands[0])?)?;
                        let SimdType::Pointer(pointee) = pointer_ty else {
                            return Err(reject("arrow selection base is not a pointer"));
                        };
                        (value, ctx.ts.canonical(pointee)?)
                    };
                    let field = ctx.ts.field(owner_id, symbol)?;
                    let offset = i64::try_from(field.byte_offset)
                        .map_err(|_| reject("field offset not representable"))?;
                    let address = if offset == 0 { base_address } else {
                        fb.ins().iadd_imm(base_address, offset)
                    };
                    let ty = ctx.ts.classify(field.ty)?;
                    Ok(LValue { address, ty })
                }
                64 if node.operands.len() == 2 => {
                    let vector_id = node.operands[0];
                    let index_id = node.operands[1];
                    let vector_ty = ctx.ts.classify(expression_type_id(ctx.graph, vector_id)?)?;
                    let SimdType::Vector(v) = vector_ty else {
                        return Err(reject("vector subscript base is not a vector"));
                    };
                    let base = match lvalue_address(ctx, fb, vector_id) {
                        Ok(lv) => lv.address,
                        Err(_) => {
                            let value = lower_expr(ctx, fb, vector_id)?;
                            let SimdValue::Vector { value, ty } = value else {
                                return Err(reject("vector subscript base is not a vector value"));
                            };
                            let slot = fb.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot, ty.bytes, 4));
                            let address = fb.ins().stack_addr(types::I64, slot, 0);
                            fb.ins().store(MemFlags::new(), value, address, 0);
                            address
                        }
                    };
                    let index = lower_expr(ctx, fb, index_id)?;
                    let index = match index {
                        SimdValue::Int { value, .. } => value,
                        _ => return Err(reject("vector subscript index is not an integer")),
                    };
                    let stride = element_bytes(v.element);
                    let stride_value = fb.ins().iconst(types::I64, i64::from(stride));
                    let offset = fb.ins().imul(index, stride_value);
                    let address = fb.ins().iadd(base, offset);
                    let element_ty = ctx.ts.classify(node.data.type_id
                        .ok_or_else(|| reject("vector subscript lacks element type"))?)?;
                    Ok(LValue { address, ty: element_ty })
                }
                46 if node.operands.len() == 1 => {
                    // Array-to-pointer is an rvalue, not an lvalue.
                    Err(reject("array-to-pointer is not an lvalue"))
                }
                _ => Err(reject("unsupported lvalue expression")),
            }
        }
        _ => Err(reject("unsupported non-variable lvalue")),
    }
}

fn builtin_variant<'a>(
    variants: &'a StatementVariantMap<'a>,
    node: &crate::graph::ExpressionNode,
) -> Result<&'a crate::NativeExpressionVariant, CodegenError> {
    let key = (node.data.function.as_str(), node.data.statement_path.as_str(),
               node.data.path.as_str(), node.data.kind);
    match variants.get(&key) {
        Some(Some(variant)) => Ok(*variant),
        Some(None) => Err(reject("duplicate native expression variant metadata")),
        None => Err(reject(format!(
            "missing native expression variant metadata at {}:{}:{}",
            node.data.function, node.data.statement_path, node.data.path))),
    }
}

fn builtin_kind<'a>(
    variants: &'a StatementVariantMap<'a>,
    node: &crate::graph::ExpressionNode,
) -> Result<(u32, u32), CodegenError> {
    let variant = builtin_variant(variants, node)?;
    let crate::NativeExpressionPayload::BuiltinOperation(raw) = &variant.payload else {
        return Err(reject("builtin operation has wrong native variant payload"));
    };
    Ok((*raw, crate::graph::native_builtin_operation_kind(*raw)))
}

fn vector_type_of(ts: &TypeSystem<'_>, ty: crate::TypeId) -> Result<VectorType, CodegenError> {
    match ts.classify(ty)? {
        SimdType::Vector(v) => Ok(v),
        _ => Err(reject("builtin operation operand is not a vector type")),
    }
}

fn integral_vector_type_of(
    ts: &TypeSystem<'_>, ty: crate::TypeId,
) -> Result<VectorType, CodegenError> {
    let v = vector_type_of(ts, ty)?;
    if !matches!(v.element, VectorElement::Int(_)) {
        return Err(reject("vector shuffle mask must have integral elements"));
    }
    Ok(v)
}

fn result_vector_type(
    ts: &TypeSystem<'_>, node: &crate::graph::ExpressionNode,
) -> Result<VectorType, CodegenError> {
    let ty = node.data.type_id
        .ok_or_else(|| reject("builtin operation lacks result type"))?;
    vector_type_of(ts, ty)
}

enum VectorBuiltinPlan {
    Shuffle2 {
        source: ExpressionId, mask: ExpressionId,
        ty: VectorType, mask_ty: VectorType,
    },
    Shuffle3 {
        first: ExpressionId, second: ExpressionId, mask: ExpressionId,
        ty: VectorType, mask_ty: VectorType,
    },
    ShuffleVectorMask {
        source: ExpressionId, mask: ExpressionId,
        ty: VectorType, mask_ty: VectorType,
    },
    ShuffleVectorIndices {
        first: ExpressionId, second: ExpressionId,
        first_ty: VectorType, second_ty: VectorType, result_ty: VectorType,
        indices: Vec<i64>,
    },
    ConvertVector {
        source: ExpressionId, source_ty: VectorType, result_ty: VectorType,
    },
}

fn plan_vector_builtin(
    ts: &TypeSystem<'_>, graph: &Graph, variants: &StatementVariantMap<'_>,
    node: &crate::graph::ExpressionNode,
) -> Result<VectorBuiltinPlan, CodegenError> {
    let (raw, kind) = builtin_kind(variants, node)?;
    let operands = &node.operands;
    match kind {
        3 => {
            if !matches!(operands.len(), 2 | 3) {
                return Err(reject("__builtin_shuffle requires two or three operands"));
            }
            let source = operands[0];
            let ty = vector_type_of(ts, expression_type_id(graph, source)?)?;
            let result_ty = result_vector_type(ts, node)?;
            if result_ty != ty {
                return Err(reject("__builtin_shuffle result type disagrees with source"));
            }
            if operands.len() == 2 {
                let mask = operands[1];
                let mask_ty = integral_vector_type_of(ts,
                    expression_type_id(graph, mask)?)?;
                if mask_ty.lanes != ty.lanes {
                    return Err(reject("__builtin_shuffle mask lane count disagrees"));
                }
                Ok(VectorBuiltinPlan::Shuffle2 { source, mask, ty, mask_ty })
            } else {
                let second = operands[1];
                let second_ty = vector_type_of(ts, expression_type_id(graph, second)?)?;
                if second_ty != ty {
                    return Err(reject("__builtin_shuffle source vector types disagree"));
                }
                let mask = operands[2];
                let mask_ty = integral_vector_type_of(ts,
                    expression_type_id(graph, mask)?)?;
                if mask_ty.lanes != ty.lanes {
                    return Err(reject("__builtin_shuffle mask lane count disagrees"));
                }
                Ok(VectorBuiltinPlan::Shuffle3 {
                    first: source, second, mask, ty, mask_ty,
                })
            }
        }
        4 => {
            if operands.len() < 2 {
                return Err(reject("__builtin_shufflevector requires at least two operands"));
            }
            let first = operands[0];
            let first_ty = vector_type_of(ts, expression_type_id(graph, first)?)?;
            if operands.len() == 2 {
                let mask = operands[1];
                let mask_ty = integral_vector_type_of(ts,
                    expression_type_id(graph, mask)?)?;
                if mask_ty.lanes != first_ty.lanes {
                    return Err(reject("__builtin_shufflevector mask lane count disagrees"));
                }
                let result_ty = result_vector_type(ts, node)?;
                if result_ty != first_ty {
                    return Err(reject("__builtin_shufflevector mask result type disagrees"));
                }
                return Ok(VectorBuiltinPlan::ShuffleVectorMask {
                    source: first, mask, ty: first_ty, mask_ty,
                });
            }
            let second = operands[1];
            let second_ty = vector_type_of(ts, expression_type_id(graph, second)?)?;
            if second_ty.element != first_ty.element {
                return Err(reject("__builtin_shufflevector source element types disagree"));
            }
            let result_ty = result_vector_type(ts, node)?;
            if result_ty.element != first_ty.element {
                return Err(reject("__builtin_shufflevector result element type disagrees"));
            }
            let total_lanes = first_ty.lanes.checked_add(second_ty.lanes)
                .ok_or_else(|| reject("__builtin_shufflevector lane count overflow"))?;
            if total_lanes == 0 || total_lanes > 32 {
                return Err(reject("__builtin_shufflevector source lane count unsupported"));
            }
            let indices = &operands[2..];
            if result_ty.lanes as usize != indices.len() {
                return Err(reject("__builtin_shufflevector result lane count disagrees"));
            }
            let mut parsed = Vec::with_capacity(indices.len());
            for &index in indices {
                let index_node = graph.expression(index)
                    .ok_or_else(|| reject("__builtin_shufflevector index missing"))?;
                if semantic(2, index_node.data.kind) != 1 ||
                    !index_node.operands.is_empty() ||
                    index_node.data.operator.is_some() {
                    return Err(reject("__builtin_shufflevector index is not an integer constant"));
                }
                if !matches!(ts.classify(expression_type_id(graph, index)?)?, SimdType::Int(_)) {
                    return Err(reject("__builtin_shufflevector index is not an integer constant"));
                }
                let value = index_node.data.constant_integer
                    .ok_or_else(|| reject("__builtin_shufflevector index lacks value"))?;
                if value < 0 {
                    return Err(reject("__builtin_shufflevector undef/negative index unsupported"));
                }
                if u64::try_from(value).ok().is_none_or(|v| v >= u64::from(total_lanes)) {
                    return Err(reject("__builtin_shufflevector index out of range"));
                }
                parsed.push(value);
            }
            Ok(VectorBuiltinPlan::ShuffleVectorIndices {
                first, second, first_ty, second_ty, result_ty, indices: parsed,
            })
        }
        5 => {
            if operands.len() != 2 {
                return Err(reject("__builtin_convertvector requires exactly two operands"));
            }
            let source = operands[0];
            let source_ty = vector_type_of(ts, expression_type_id(graph, source)?)?;
            let dest = operands[1];
            let dest_node = graph.expression(dest)
                .ok_or_else(|| reject("__builtin_convertvector destination missing"))?;
            if semantic(2, dest_node.data.kind) != 10 || !dest_node.operands.is_empty() {
                return Err(reject("__builtin_convertvector destination must be a type operand"));
            }
            let variant = builtin_variant(variants, dest_node)?;
            let crate::NativeExpressionPayload::TypeOperand(Some(dest_ty)) = &variant.payload else {
                return Err(reject("__builtin_convertvector destination lacks a native type"));
            };
            let node_ty = node.data.type_id
                .ok_or_else(|| reject("__builtin_convertvector lacks result type"))?;
            if ts.canonical(node_ty)? != ts.canonical(*dest_ty)? {
                return Err(reject("__builtin_convertvector destination disagrees with result"));
            }
            let result_ty = vector_type_of(ts, node_ty)?;
            if result_ty.lanes != source_ty.lanes {
                return Err(reject("__builtin_convertvector lane count disagrees"));
            }
            Ok(VectorBuiltinPlan::ConvertVector { source, source_ty, result_ty })
        }
        _ => Err(reject(format!("unsupported native builtin operation {raw}"))),
    }
}

fn scalar_zero(fb: &mut FunctionBuilder<'_>, element: VectorElement) -> Value {
    match element {
        VectorElement::Int(info) => fb.ins().iconst(int_machine(info.bits), 0),
        VectorElement::Float(FloatType::F32) => fb.ins().f32const(0.0),
        VectorElement::Float(FloatType::F64) => fb.ins().f64const(0.0),
    }
}

fn extend_lane(fb: &mut FunctionBuilder<'_>, value: Value, info: IntType) -> Value {
    if info.bits == 64 {
        value
    } else if info.signed {
        fb.ins().sextend(types::I64, value)
    } else {
        fb.ins().uextend(types::I64, value)
    }
}

fn convert_lane(
    fb: &mut FunctionBuilder<'_>, raw: Value,
    from: VectorElement, to: VectorElement,
) -> Result<Value, CodegenError> {
    match (from, to) {
        (VectorElement::Int(source), VectorElement::Int(dest)) => {
            let wide = extend_lane(fb, raw, source);
            let normalized = normalize_int(fb, wide, dest);
            Ok(if dest.bits == 64 { normalized } else {
                fb.ins().ireduce(int_machine(dest.bits), normalized)
            })
        }
        (VectorElement::Float(_), VectorElement::Int(dest)) => {
            let wide = if dest.signed {
                fb.ins().fcvt_to_sint(types::I64, raw)
            } else {
                fb.ins().fcvt_to_uint(types::I64, raw)
            };
            let normalized = normalize_int(fb, wide, dest);
            Ok(if dest.bits == 64 { normalized } else {
                fb.ins().ireduce(int_machine(dest.bits), normalized)
            })
        }
        (VectorElement::Int(source), VectorElement::Float(dest)) => {
            let wide = extend_lane(fb, raw, source);
            Ok(if source.signed {
                fb.ins().fcvt_from_sint(float_machine(dest), wide)
            } else {
                fb.ins().fcvt_from_uint(float_machine(dest), wide)
            })
        }
        (VectorElement::Float(source), VectorElement::Float(dest)) => {
            match (source, dest) {
                (FloatType::F32, FloatType::F64) => Ok(fb.ins().fpromote(types::F64, raw)),
                (FloatType::F64, FloatType::F32) => Ok(fb.ins().fdemote(types::F32, raw)),
                _ => Ok(raw),
            }
        }
    }
}

fn dynamic_vector_shuffle(
    fb: &mut FunctionBuilder<'_>, sources: &[Value], ty: VectorType,
    mask: Value, mask_ty: VectorType,
) -> Result<Value, CodegenError> {
    if sources.is_empty() || sources.len() > 2 {
        return Err(reject("vector shuffle requires one or two source vectors"));
    }
    if mask_ty.lanes != ty.lanes {
        return Err(reject("vector shuffle mask lane count disagrees"));
    }
    let mask_info = match mask_ty.element {
        VectorElement::Int(info) => info,
        _ => return Err(reject("vector shuffle mask must have integral elements")),
    };
    let mut lanes = Vec::with_capacity(sources.len() * ty.lanes as usize);
    for source in sources {
        for lane in 0..ty.lanes {
            lanes.push(fb.ins().extractlane(*source, lane as u8));
        }
    }
    let total = u32::try_from(lanes.len())
        .map_err(|_| reject("vector shuffle lane count not representable"))?;
    if total == 0 || total > 32 || !total.is_power_of_two() {
        return Err(reject("vector shuffle lane count unsupported"));
    }
    let zero = scalar_zero(fb, ty.element);
    let mut result = fb.ins().splat(ty.cranelift, zero);
    for lane in 0..ty.lanes {
        let raw = fb.ins().extractlane(mask, lane as u8);
        let wide = if mask_info.bits == 64 { raw }
            else { fb.ins().uextend(types::I64, raw) };
        let index = fb.ins().band_imm(wide, i64::from(total - 1));
        let mut selected = lanes[0];
        for (candidate, value) in lanes.iter().enumerate().skip(1) {
            let condition = fb.ins().icmp_imm(IntCC::Equal, index, candidate as i64);
            selected = fb.ins().select(condition, *value, selected);
        }
        result = fb.ins().insertlane(result, selected, lane as u8);
    }
    Ok(result)
}

fn static_vector_shuffle(
    fb: &mut FunctionBuilder<'_>,
    first: Value, first_ty: VectorType,
    second: Value, second_ty: VectorType,
    indices: &[i64], result_ty: VectorType,
) -> Result<Value, CodegenError> {
    if indices.is_empty() || indices.len() != result_ty.lanes as usize {
        return Err(reject("vector shufflevector index/result lane count disagrees"));
    }
    let mut lanes = Vec::with_capacity((first_ty.lanes + second_ty.lanes) as usize);
    for lane in 0..first_ty.lanes {
        lanes.push(fb.ins().extractlane(first, lane as u8));
    }
    for lane in 0..second_ty.lanes {
        lanes.push(fb.ins().extractlane(second, lane as u8));
    }
    let zero = scalar_zero(fb, result_ty.element);
    let mut result = fb.ins().splat(result_ty.cranelift, zero);
    for (lane, &index) in indices.iter().enumerate() {
        let index = usize::try_from(index)
            .map_err(|_| reject("vector shufflevector negative index"))?;
        let value = *lanes.get(index)
            .ok_or_else(|| reject("vector shufflevector index out of range"))?;
        result = fb.ins().insertlane(result, value, lane as u8);
    }
    Ok(result)
}

fn lower_vector_operand(
    ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>,
    id: ExpressionId, expected: VectorType,
) -> Result<Value, CodegenError> {
    let value = lower_expr(ctx, fb, id)?;
    let SimdValue::Vector { value, ty } = value else {
        return Err(reject("vector builtin operand is not a vector value"));
    };
    if ty != expected {
        return Err(reject("vector builtin operand type disagrees with plan"));
    }
    Ok(value)
}

struct OffsetofPlan {
    constant: i64,
    terms: Vec<(ExpressionId, i64)>,
}

impl OffsetofPlan {
    fn new() -> Self {
        Self { constant: 0, terms: Vec::new() }
    }
    fn add_constant(&mut self, delta: i64) {
        self.constant = self.constant.wrapping_add(delta);
    }
    fn add_term(&mut self, index: ExpressionId, stride: i64) {
        self.terms.push((index, stride));
    }
}

fn offsetof_field(
    ts: &TypeSystem<'_>, graph: &Graph,
    owner: crate::TypeId, member: ExpressionId,
) -> Result<(crate::TypeId, i64), CodegenError> {
    let symbol = super::cfg::offsetof_field_designator(graph, member)?;
    let fields = ts.checked_record_fields(owner)?;
    let (field, offset) = super::cfg::offsetof_record_field(fields, symbol)?;
    Ok((field.ty, offset))
}

fn offsetof_lvalue(
    il: &Il, ts: &TypeSystem<'_>, graph: &Graph, id: ExpressionId,
    root: crate::TypeId, plan: &mut OffsetofPlan,
) -> Result<crate::TypeId, CodegenError> {
    let node = graph.expression(id)
        .ok_or_else(|| reject("missing offsetof selector lvalue"))?;
    let result_ty = ts.canonical(expression_type_id(graph, id)?)?;
    if semantic(2, node.data.kind) != 3 {
        return Err(reject("offsetof selector must be a field/subscript lvalue"));
    }
    let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
    match op {
        11 | 57 if node.operands.len() == 1 => {
            let ty = offsetof_lvalue(
                il, ts, graph, node.operands[0], root, plan)?;
            if ts.canonical(ty)? != result_ty {
                return Err(reject("offsetof lvalue adjustment changes its type"));
            }
            Ok(ty)
        }
        44 if node.operands.len() == 1 => {
            let ty = offsetof_pointer(il, ts, graph, node.operands[0], root, plan)?;
            if ts.canonical(ty)? != result_ty {
                return Err(reject("offsetof indirection disagrees with its selection type"));
            }
            Ok(ty)
        }
        52 if node.operands.len() == 2 => {
            let base_ty = offsetof_lvalue(
                il, ts, graph, node.operands[0], root, plan)?;
            let (field_ty, delta) = offsetof_field(
                ts, graph, base_ty, node.operands[1])?;
            if ts.canonical(field_ty)? != result_ty {
                return Err(reject("offsetof field selection disagrees with record layout"));
            }
            plan.add_constant(delta);
            Ok(field_ty)
        }
        53 if node.operands.len() == 2 => {
            let base_ty = offsetof_pointer(
                il, ts, graph, node.operands[0], root, plan)?;
            let (field_ty, delta) = offsetof_field(
                ts, graph, base_ty, node.operands[1])?;
            if ts.canonical(field_ty)? != result_ty {
                return Err(reject("offsetof field selection disagrees with record layout"));
            }
            plan.add_constant(delta);
            Ok(field_ty)
        }
        45 if node.operands.len() == 2 => {
            let element_ty = offsetof_pointer(
                il, ts, graph, node.operands[0], root, plan)?;
            if ts.canonical(element_ty)? != result_ty {
                return Err(reject("offsetof subscript disagrees with its element type"));
            }
            let stride = i64::from(ts.size(element_ty)?);
            let index = node.operands[1];
            let index_node = graph.expression(index)
                .ok_or_else(|| reject("offsetof subscript index missing"))?;
            let index_ty = ts.canonical(expression_type_id(graph, index)?)?;
            let index_def = ts.types.get(&index_ty)
                .ok_or_else(|| reject("offsetof subscript index type missing"))?;
            if semantic(4, index_def.kind) != 1 {
                return Err(reject("offsetof subscript index is not an integer"));
            }
            let index_info = ts.integers.get(&index_ty)
                .ok_or_else(|| reject(
                    "offsetof subscript index lacks native integer metadata"))?;
            if !matches!(index_info.bits, 8 | 16 | 32 | 64) {
                return Err(reject("offsetof subscript index has unsupported width"));
            }
            if semantic(2, index_node.data.kind) == 1 &&
                index_node.operands.is_empty() && index_node.data.operator.is_none() {
                if let Some(raw) = index_node.data.constant_integer {
                    plan.add_constant(raw.wrapping_mul(stride));
                    return Ok(element_ty);
                }
            }
            plan.add_term(index, stride);
            Ok(element_ty)
        }
        _ => Err(reject("unsupported offsetof selector lvalue")),
    }
}

fn offsetof_pointer(
    il: &Il, ts: &TypeSystem<'_>, graph: &Graph, id: ExpressionId,
    root: crate::TypeId, plan: &mut OffsetofPlan,
) -> Result<crate::TypeId, CodegenError> {
    let node = graph.expression(id)
        .ok_or_else(|| reject("missing offsetof pointer expression"))?;
    let result_ty = ts.canonical(expression_type_id(graph, id)?)?;
    if semantic(2, node.data.kind) == 1 {
        if !node.operands.is_empty() || node.data.operator.is_some() ||
            node.data.constant_integer != Some(0) {
            return Err(reject("offsetof base requires a null pointer constant"));
        }
        let pointee = super::cfg::offsetof_pointer_element_type(il, result_ty)?;
        if ts.canonical(pointee)? != ts.canonical(root)? {
            return Err(reject("offsetof dummy base pointer disagrees with type operand"));
        }
        return Ok(pointee);
    }
    if semantic(2, node.data.kind) != 3 {
        return Err(reject("offsetof selection requires a pointer or lvalue"));
    }
    let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
    match op {
        11 | 57 if node.operands.len() == 1 => {
            let ty = offsetof_pointer(il, ts, graph, node.operands[0], root, plan)?;
            if ts.canonical(ty)? != result_ty {
                return Err(reject("offsetof pointer adjustment type disagrees"));
            }
            Ok(ty)
        }
        46 if node.operands.len() == 1 => {
            let array_ty = offsetof_lvalue(
                il, ts, graph, node.operands[0], root, plan)?;
            let array_ty = ts.canonical(array_ty)?;
            let def = ts.types.get(&array_ty)
                .ok_or_else(|| reject("offsetof array type missing definition"))?;
            if semantic(4, def.kind) != 6 || def.related_role != Some(2) {
                return Err(reject("offsetof array-to-pointer requires an array lvalue"));
            }
            let element = ts.canonical(def.related
                .ok_or_else(|| reject("offsetof array lacks element type"))?)?;
            let pointee = super::cfg::offsetof_pointer_element_type(il, result_ty)?;
            if ts.canonical(pointee)? != element {
                return Err(reject("offsetof array-to-pointer target disagrees"));
            }
            Ok(element)
        }
        _ => Err(reject("unsupported offsetof pointer expression")),
    }
}

fn plan_offsetof_expression(
    il: &Il, ts: &TypeSystem<'_>, graph: &Graph,
    variants: &StatementVariantMap<'_>,
    node: &crate::graph::ExpressionNode,
) -> Result<(OffsetofPlan, IntType), CodegenError> {
    if node.operands.len() != 2 {
        return Err(reject("retained offsetof requires exactly two operands"));
    }
    let type_operand = node.operands[0];
    let type_node = graph.expression(type_operand)
        .ok_or_else(|| reject("retained offsetof type operand missing"))?;
    if semantic(2, type_node.data.kind) != 10 || !type_node.operands.is_empty() {
        return Err(reject("retained offsetof first operand must be a type operand"));
    }
    let variant = builtin_variant(variants, type_node)?;
    let crate::NativeExpressionPayload::TypeOperand(Some(base)) = &variant.payload else {
        return Err(reject("retained offsetof type operand lacks a native type"));
    };
    let base = ts.canonical(*base)?;
    let def = ts.types.get(&base)
        .ok_or_else(|| reject("retained offsetof base type missing definition"))?;
    if !matches!(semantic(4, def.kind), 7 | 9) {
        return Err(reject("retained offsetof base is not a struct or union"));
    }
    let result_ty = ts.classify(node.data.type_id
        .ok_or_else(|| reject("retained offsetof lacks result type"))?)?;
    let SimdType::Int(output) = result_ty else {
        return Err(reject("retained offsetof result is not an integer"));
    };
    if output.bits != 64 || output.is_bool {
        return Err(reject("retained offsetof result is not a 64-bit integer"));
    }
    let mut plan = OffsetofPlan::new();
    let _ = offsetof_lvalue(il, ts, graph, node.operands[1], base, &mut plan)?;
    Ok((plan, output))
}

fn lower_offsetof_expression(
    ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>,
    node: &crate::graph::ExpressionNode,
) -> Result<SimdValue, CodegenError> {
    let (plan, output) = plan_offsetof_expression(
        ctx.il, ctx.ts, ctx.graph, ctx.variants, node)?;
    let mut dynamic: Option<Value> = None;
    for (index, stride) in plan.terms {
        let index_value = lower_expr(ctx, fb, index)?;
        let SimdValue::Int { value: index_value, .. } = index_value else {
            return Err(reject("offsetof subscript index is not an integer"));
        };
        let term = if stride == 1 { index_value } else {
            let stride_value = fb.ins().iconst(types::I64, stride);
            fb.ins().imul(index_value, stride_value)
        };
        dynamic = Some(match dynamic {
            None => term,
            Some(previous) => fb.ins().iadd(previous, term),
        });
    }
    let value = match (dynamic, plan.constant) {
        (None, constant) => fb.ins().iconst(types::I64, constant),
        (Some(dynamic), 0) => dynamic,
        (Some(dynamic), constant) => {
            let constant = fb.ins().iconst(types::I64, constant);
            fb.ins().iadd(dynamic, constant)
        }
    };
    Ok(SimdValue::Int { value, ty: output })
}

fn lower_builtin_operation(
    ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, _id: ExpressionId,
    node: &crate::graph::ExpressionNode,
) -> Result<SimdValue, CodegenError> {
    let (raw, kind) = builtin_kind(ctx.variants, node)?;
    if kind == 1 {
        if node.operands.len() != 1 {
            return Err(reject("builtin addressof requires exactly one operand"));
        }
        let result_ty = ctx.ts.classify(node.data.type_id
            .ok_or_else(|| reject("builtin addressof lacks result type"))?)?;
        let SimdType::Pointer(pointee) = result_ty else {
            return Err(reject("builtin addressof result is not a pointer"));
        };
        let operand = node.operands[0];
        let operand_node = ctx.graph.expression(operand)
            .ok_or_else(|| reject("builtin addressof operand missing"))?;
        if semantic(2, operand_node.data.kind) == 10 {
            return Err(reject("builtin addressof cannot take a type operand"));
        }
        let operand_ty = ctx.ts.canonical(expression_type_id(ctx.graph, operand)?)?;
        if ctx.ts.canonical(pointee)? != operand_ty {
            return Err(reject("builtin addressof pointer target disagrees with operand"));
        }
        let lv = lvalue_address(ctx, fb, operand)?;
        return Ok(SimdValue::Pointer { value: lv.address });
    }
    if kind == 2 {
        return lower_offsetof_expression(ctx, fb, node);
    }
    if !matches!(kind, 3 | 4 | 5) {
        return Err(reject(format!("unsupported native builtin operation {raw}")));
    }
    let plan = plan_vector_builtin(ctx.ts, ctx.graph, ctx.variants, node)?;
    match plan {
        VectorBuiltinPlan::Shuffle2 { source, mask, ty, mask_ty } => {
            let source_value = lower_vector_operand(ctx, fb, source, ty)?;
            let mask_value = lower_vector_operand(ctx, fb, mask, mask_ty)?;
            let value = dynamic_vector_shuffle(
                fb, &[source_value], ty, mask_value, mask_ty)?;
            Ok(SimdValue::Vector { value, ty })
        }
        VectorBuiltinPlan::Shuffle3 { first, second, mask, ty, mask_ty } => {
            let first_value = lower_vector_operand(ctx, fb, first, ty)?;
            let second_value = lower_vector_operand(ctx, fb, second, ty)?;
            let mask_value = lower_vector_operand(ctx, fb, mask, mask_ty)?;
            let value = dynamic_vector_shuffle(
                fb, &[first_value, second_value], ty, mask_value, mask_ty)?;
            Ok(SimdValue::Vector { value, ty })
        }
        VectorBuiltinPlan::ShuffleVectorMask { source, mask, ty, mask_ty } => {
            let source_value = lower_vector_operand(ctx, fb, source, ty)?;
            let mask_value = lower_vector_operand(ctx, fb, mask, mask_ty)?;
            let value = dynamic_vector_shuffle(
                fb, &[source_value], ty, mask_value, mask_ty)?;
            Ok(SimdValue::Vector { value, ty })
        }
        VectorBuiltinPlan::ShuffleVectorIndices {
            first, second, first_ty, second_ty, result_ty, indices,
        } => {
            let first_value = lower_vector_operand(ctx, fb, first, first_ty)?;
            let second_value = lower_vector_operand(ctx, fb, second, second_ty)?;
            let value = static_vector_shuffle(
                fb, first_value, first_ty, second_value, second_ty,
                &indices, result_ty)?;
            Ok(SimdValue::Vector { value, ty: result_ty })
        }
        VectorBuiltinPlan::ConvertVector { source, source_ty, result_ty } => {
            let source_value = lower_vector_operand(ctx, fb, source, source_ty)?;
            let zero = scalar_zero(fb, result_ty.element);
            let mut result = fb.ins().splat(result_ty.cranelift, zero);
            for lane in 0..source_ty.lanes {
                let raw = fb.ins().extractlane(source_value, lane as u8);
                let converted = convert_lane(
                    fb, raw, source_ty.element, result_ty.element)?;
                result = fb.ins().insertlane(result, converted, lane as u8);
            }
            Ok(SimdValue::Vector { value: result, ty: result_ty })
        }
    }
}

fn lower_expr(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId)
    -> Result<SimdValue, CodegenError>
{
    let node = ctx.graph.expression(id)
        .ok_or_else(|| reject("missing expression"))?;
    match semantic(2, node.data.kind) {
        1 => lower_constant(ctx, fb, node),
        2 | 5 => {
            let lv = lvalue_address(ctx, fb, id)?;
            load_value(ctx, fb, &lv)
        }
        6 => {
            let symbol = node.data.symbol_id
                .ok_or_else(|| reject("routine designator lacks symbol"))?;
            let func = *ctx.call_values.get(&symbol)
                .ok_or_else(|| reject("routine address not declared"))?;
            let value = fb.ins().func_addr(types::I64, func);
            Ok(SimdValue::Pointer { value })
        }
        3 => lower_operation(ctx, fb, id, node),
        11 => lower_builtin_operation(ctx, fb, id, node),
        _ => Err(reject(format!("unsupported expression kind {}", node.data.kind))),
    }
}

fn lower_constant(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    let ty = ctx.ts.classify(node.data.type_id
        .ok_or_else(|| reject("constant lacks native type"))?)?;
    match ty {
        SimdType::Int(info) => {
            let value = node.data.constant_integer
                .ok_or_else(|| reject("integer constant lacks native value"))?;
            let raw = fb.ins().iconst(types::I64, value);
            Ok(SimdValue::Int { value: normalize_int(fb, raw, info), ty: info })
        }
        SimdType::Float(ty) => {
            let constant = ctx.il.float_constants.iter().find(|c|
                c.function == node.data.function &&
                c.statement_path == node.data.statement_path &&
                c.path == node.data.path)
                .ok_or_else(|| reject("float constant lacks exact native image"))?;
            let value = match (ty, constant.width) {
                (FloatType::F32, 32) => fb.ins().f32const(
                    cranelift_codegen::ir::immediates::Ieee32::with_bits(constant.bits as u32)),
                (FloatType::F64, 64) => fb.ins().f64const(
                    cranelift_codegen::ir::immediates::Ieee64::with_bits(constant.bits)),
                _ => return Err(reject("float constant width/type mismatch")),
            };
            Ok(SimdValue::Float { value, ty })
        }
        SimdType::Pointer(_) => {
            if node.data.constant_integer != Some(0) {
                return Err(reject("pointer constant is not a null pointer"));
            }
            let value = fb.ins().iconst(types::I64, 0);
            Ok(SimdValue::Pointer { value })
        }
        _ => Err(reject("unsupported constant type in complex/vector module")),
    }
}

fn lower_operation(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
    let operands = &node.operands;
    match op {
        11 | 12 | 57 if operands.len() == 1 =>
            lower_expr(ctx, fb, operands[0]),
        46 if operands.len() == 1 => {
            let lv = lvalue_address(ctx, fb, operands[0])?;
            Ok(SimdValue::Pointer { value: lv.address })
        }
        43 if operands.len() == 1 => {
            let lv = lvalue_address(ctx, fb, operands[0])?;
            Ok(SimdValue::Pointer { value: lv.address })
        }
        44 | 45 | 52 | 53 | 64 => {
            let lv = lvalue_address(ctx, fb, id)?;
            load_value(ctx, fb, &lv)
        }
        54 => lower_call(ctx, fb, id, node),
        18 => lower_assignment(ctx, fb, id, node),
        16 => {
            if operands.len() != 1 {
                return Err(reject("cast requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let target = ctx.ts.classify(node.data.type_id
                .ok_or_else(|| reject("cast lacks native result type"))?)?;
            convert_cast(ctx, fb, id, value, &target)
        }
        17 => {
            if operands.len() != 1 {
                return Err(reject("bool cast requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let truth = truthiness(ctx, fb, value)?;
            let target = ctx.ts.classify(node.data.type_id
                .ok_or_else(|| reject("bool cast lacks native result type"))?)?;
            let SimdType::Int(info) = target else {
                return Err(reject("bool cast result is not integer"));
            };
            Ok(SimdValue::Int { value: normalize_int(fb, truth, info), ty: info })
        }
        4 => {
            if operands.len() != 1 {
                return Err(reject("negation requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            match value {
                SimdValue::Int { value, ty } => {
                    let neg = fb.ins().ineg(value);
                    Ok(SimdValue::Int { value: normalize_int(fb, neg, ty), ty })
                }
                SimdValue::Float { value, ty } => {
                    Ok(SimdValue::Float { value: fb.ins().fneg(value), ty })
                }
                SimdValue::Vector { value, ty } => {
                    let neg = match ty.element {
                        VectorElement::Int(_) => fb.ins().ineg(value),
                        VectorElement::Float(_) => fb.ins().fneg(value),
                    };
                    Ok(SimdValue::Vector { value: neg, ty })
                }
                _ => Err(reject("unsupported negation operand")),
            }
        }
        27 => {
            if operands.len() != 1 {
                return Err(reject("complement requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            match value {
                SimdValue::Int { value, ty } => {
                    let result = fb.ins().bnot(value);
                    Ok(SimdValue::Int { value: normalize_int(fb, result, ty), ty })
                }
                SimdValue::Vector { value, ty } => {
                    if !matches!(ty.element, VectorElement::Int(_)) {
                        return Err(reject("complement requires integer vector"));
                    }
                    Ok(SimdValue::Vector { value: fb.ins().bnot(value), ty })
                }
                _ => Err(reject("unsupported complement operand")),
            }
        }
        28 => {
            if operands.len() != 1 {
                return Err(reject("logical not requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let truth = truthiness(ctx, fb, value)?;
            let one = fb.ins().iconst(types::I64, 1);
            let zero = fb.ins().iconst(types::I64, 0);
            let not = fb.ins().icmp_imm(IntCC::Equal, truth, 0);
            let result = fb.ins().select(not, one, zero);
            let target = ctx.ts.classify(node.data.type_id
                .ok_or_else(|| reject("logical not lacks result type"))?)?;
            let SimdType::Int(info) = target else {
                return Err(reject("logical not result is not integer"));
            };
            Ok(SimdValue::Int { value: normalize_int(fb, result, info), ty: info })
        }
        1 | 2 | 3 | 13 | 14 | 15 | 19 | 20 | 21 | 22 => {
            lower_binary(ctx, fb, id, node, op)
        }
        5..=10 => lower_compare(ctx, fb, id, node, op),
        23 | 24 => lower_logical(ctx, fb, id, node, op),
        25 => lower_conditional(ctx, fb, id, node),
        26 => {
            if operands.len() != 2 {
                return Err(reject("comma requires two operands"));
            }
            let _ = lower_expr(ctx, fb, operands[0])?;
            lower_expr(ctx, fb, operands[1])
        }
        29 | 30 | 41 | 42 => lower_incdec(ctx, fb, id, node, op),
        31..=40 => lower_compound(ctx, fb, id, node, op),
        47..=49 => lower_pointer_arith(ctx, fb, id, node, op),
        50 | 51 => lower_pointer_compound(ctx, fb, id, node, op),
        63 => lower_vector_fill(ctx, fb, id, node),
        65..=70 => lower_vector_compare(ctx, fb, id, node, op),
        75 => {
            if operands.len() != 1 {
                return Err(reject("real part requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let SimdValue::Complex { real, .. } = value else {
                return Err(reject("real part requires complex operand"));
            };
            let ty = match ctx.ts.classify(node.data.type_id
                .ok_or_else(|| reject("real part lacks result type"))?)? {
                SimdType::Float(ty) => ty,
                _ => return Err(reject("real part result is not float")),
            };
            Ok(SimdValue::Float { value: real, ty })
        }
        76 => {
            if operands.len() != 1 {
                return Err(reject("imag part requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let SimdValue::Complex { imag, .. } = value else {
                return Err(reject("imag part requires complex operand"));
            };
            let ty = match ctx.ts.classify(node.data.type_id
                .ok_or_else(|| reject("imag part lacks result type"))?)? {
                SimdType::Float(ty) => ty,
                _ => return Err(reject("imag part result is not float")),
            };
            Ok(SimdValue::Float { value: imag, ty })
        }
        77 => {
            if operands.len() != 1 {
                return Err(reject("complex conjugate requires one operand"));
            }
            let value = lower_expr(ctx, fb, operands[0])?;
            let SimdValue::Complex { real, imag, ty } = value else {
                return Err(reject("complex conjugate requires complex operand"));
            };
            Ok(SimdValue::Complex { real, imag: fb.ins().fneg(imag), ty })
        }
        _ => Err(reject(format!("unsupported EDG operation {op} in complex/vector module"))),
    }
}

fn truthiness(_ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: SimdValue)
    -> Result<Value, CodegenError>
{
    let one = fb.ins().iconst(types::I64, 1);
    let zero = fb.ins().iconst(types::I64, 0);
    match value {
        SimdValue::Int { value, .. } | SimdValue::Pointer { value } => {
            let test = fb.ins().icmp_imm(IntCC::NotEqual, value, 0);
            Ok(fb.ins().select(test, one, zero))
        }
        SimdValue::Float { value, ty } => {
            let zero_float = match ty {
                FloatType::F32 => fb.ins().f32const(0.0),
                FloatType::F64 => fb.ins().f64const(0.0),
            };
            let test = fb.ins().fcmp(FloatCC::NotEqual, value, zero_float);
            Ok(fb.ins().select(test, one, zero))
        }
        _ => Err(reject("unsupported scalar truthiness operand")),
    }
}

// The remaining lowering helpers are implemented below.

fn expression_type_id(graph: &Graph, id: ExpressionId) -> Result<crate::TypeId, CodegenError> {
    graph.expression(id).and_then(|n| n.data.type_id)
        .ok_or_else(|| reject("missing expression type"))
}

fn pack_complex_float(fb: &mut FunctionBuilder<'_>, real: Value, imag: Value) -> Value {
    let slot = fb.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, 8, 3));
    let address = fb.ins().stack_addr(types::I64, slot, 0);
    fb.ins().store(MemFlags::new(), real, address, 0);
    fb.ins().store(MemFlags::new(), imag, address, 4);
    fb.ins().load(types::F64, MemFlags::new(), address, 0)
}

fn unpack_complex_float(fb: &mut FunctionBuilder<'_>, carrier: Value) -> (Value, Value) {
    let slot = fb.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, 8, 3));
    let address = fb.ins().stack_addr(types::I64, slot, 0);
    fb.ins().store(MemFlags::new(), carrier, address, 0);
    let real = fb.ins().load(types::F32, MemFlags::new(), address, 0);
    let imag = fb.ins().load(types::F32, MemFlags::new(), address, 4);
    (real, imag)
}

fn machine_arg(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: SimdValue, ty: &SimdType)
    -> Result<Vec<Value>, CodegenError>
{
    match ty {
        SimdType::Int(info) => {
            let converted = convert_to_int(ctx, fb, value, *info)?;
            let narrow = if info.bits == 64 { converted }
                else { fb.ins().ireduce(int_machine(info.bits), converted) };
            Ok(vec![narrow])
        }
        SimdType::Float(ty) => {
            let converted = convert_to_float(ctx, fb, value, *ty)?;
            Ok(vec![converted])
        }
        SimdType::Pointer(_) => {
            let SimdValue::Pointer { value } = value else {
                return Err(reject("non-pointer call argument"));
            };
            Ok(vec![value])
        }
        SimdType::Vector(v) => {
            let SimdValue::Vector { value, ty } = value else {
                return Err(reject("non-vector call argument"));
            };
            if ty != *v {
                return Err(reject("vector call argument type mismatch"));
            }
            Ok(vec![value])
        }
        SimdType::Complex(ComplexType::Float) => {
            let SimdValue::Complex { real, imag, ty } = value else {
                return Err(reject("non-complex call argument"));
            };
            if ty != ComplexType::Float {
                return Err(reject("complex float call argument type mismatch"));
            }
            Ok(vec![pack_complex_float(fb, real, imag)])
        }
        SimdType::Complex(ComplexType::Double) => {
            let SimdValue::Complex { real, imag, ty } = value else {
                return Err(reject("non-complex call argument"));
            };
            if ty != ComplexType::Double {
                return Err(reject("complex double call argument type mismatch"));
            }
            Ok(vec![real, imag])
        }
        SimdType::Void | SimdType::Array { .. } => Err(reject("unsupported call argument type")),
    }
}

fn value_from_machine(_ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, ty: &SimdType,
    results: &[Value]) -> Result<SimdValue, CodegenError>
{
    match ty {
        SimdType::Void => Ok(SimdValue::Void),
        SimdType::Int(info) => {
            let raw = *results.first().ok_or_else(|| reject("missing integer call result"))?;
            Ok(SimdValue::Int { value: extend_int(fb, raw, *info), ty: *info })
        }
        SimdType::Float(ty) => {
            let raw = *results.first().ok_or_else(|| reject("missing float call result"))?;
            Ok(SimdValue::Float { value: raw, ty: *ty })
        }
        SimdType::Pointer(_) => {
            let raw = *results.first().ok_or_else(|| reject("missing pointer call result"))?;
            Ok(SimdValue::Pointer { value: raw })
        }
        SimdType::Vector(v) => {
            let raw = *results.first().ok_or_else(|| reject("missing vector call result"))?;
            Ok(SimdValue::Vector { value: raw, ty: *v })
        }
        SimdType::Complex(ComplexType::Float) => {
            let raw = *results.first().ok_or_else(|| reject("missing complex float call result"))?;
            let (real, imag) = unpack_complex_float(fb, raw);
            Ok(SimdValue::Complex { real, imag, ty: ComplexType::Float })
        }
        SimdType::Complex(ComplexType::Double) => {
            if results.len() != 2 {
                return Err(reject("complex double call result needs two pieces"));
            }
            Ok(SimdValue::Complex {
                real: results[0], imag: results[1], ty: ComplexType::Double,
            })
        }
        SimdType::Array { .. } => Err(reject("array call result unsupported")),
    }
}

fn lower_call(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, _id: ExpressionId,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    let callee = node.operands.first().copied()
        .ok_or_else(|| reject("call missing callee"))?;
    let callee_node = ctx.graph.expression(callee)
        .ok_or_else(|| reject("call callee expression missing"))?;
    if semantic(2, callee_node.data.kind) != 6 {
        return Err(reject("indirect calls unsupported in complex/vector module"));
    }
    let symbol = callee_node.data.symbol_id
        .ok_or_else(|| reject("direct callee lacks symbol"))?;
    let call = ctx.calls.get(&symbol)
        .ok_or_else(|| reject("direct callee not in validated call catalog"))?;
    let func = *ctx.call_values.get(&symbol)
        .ok_or_else(|| reject("direct callee not declared in function"))?;
    if node.operands.len() - 1 != call.sig.params.len() {
        return Err(reject("call argument count disagrees with prototype"));
    }
    let mut machine_values = Vec::new();
    for (operand, formal) in node.operands[1..].iter().zip(&call.sig.params) {
        let value = lower_expr(ctx, fb, *operand)?;
        machine_values.extend(machine_arg(ctx, fb, value, formal)?);
    }
    let inst = fb.ins().call(func, &machine_values);
    let results: Vec<Value> = fb.inst_results(inst).to_vec();
    value_from_machine(ctx, fb, &call.sig.result, &results)
}

fn lower_assignment(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, _id: ExpressionId,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("assignment requires two operands"));
    }
    let lv = lvalue_address(ctx, fb, node.operands[0])?;
    let rhs = lower_expr(ctx, fb, node.operands[1])?;
    let converted = convert_value(ctx, fb, rhs, &lv.ty)?;
    store_value(ctx, fb, &lv, converted)
}

fn vector_shift_lanes(
    fb: &mut FunctionBuilder<'_>, lhs: Value, rhs: Value,
    v: VectorType, op: u32, info: IntType,
) -> Value {
    let lane = int_machine(info.bits);
    let zero = fb.ins().iconst(lane, 0);
    let mut result = fb.ins().splat(v.cranelift, zero);
    for index in 0..v.lanes {
        let a = fb.ins().extractlane(lhs, index as u8);
        let b = fb.ins().extractlane(rhs, index as u8);
        let shifted = if info.bits == 64 || info.bits == 32 {
            if op == 21 { fb.ins().ishl(a, b) }
            else if info.signed { fb.ins().sshr(a, b) }
            else { fb.ins().ushr(a, b) }
        } else {
            let wide_a = if op == 22 && info.signed {
                fb.ins().sextend(types::I32, a)
            } else {
                fb.ins().uextend(types::I32, a)
            };
            let wide_b = fb.ins().uextend(types::I32, b);
            let wide = if op == 21 { fb.ins().ishl(wide_a, wide_b) }
                else if info.signed { fb.ins().sshr(wide_a, wide_b) }
                else { fb.ins().ushr(wide_a, wide_b) };
            fb.ins().ireduce(lane, wide)
        };
        result = fb.ins().insertlane(result, shifted, index as u8);
    }
    result
}

fn apply_binary(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, op: u32,
    lhs: SimdValue, rhs: SimdValue, result_ty: &SimdType) -> Result<SimdValue, CodegenError>
{
    match result_ty {
        SimdType::Int(info) => {
            let lhs = convert_to_int(ctx, fb, lhs, *info)?;
            let rhs = convert_to_int(ctx, fb, rhs, *info)?;
            let result = match op {
                1 => fb.ins().iadd(lhs, rhs),
                2 => fb.ins().isub(lhs, rhs),
                3 => fb.ins().imul(lhs, rhs),
                13 => fb.ins().band(lhs, rhs),
                14 => fb.ins().bor(lhs, rhs),
                15 => fb.ins().bxor(lhs, rhs),
                19 => if info.signed { fb.ins().sdiv(lhs, rhs) }
                      else { fb.ins().udiv(lhs, rhs) },
                20 => if info.signed { fb.ins().srem(lhs, rhs) }
                      else { fb.ins().urem(lhs, rhs) },
                21 => fb.ins().ishl(lhs, rhs),
                22 => if info.signed { fb.ins().sshr(lhs, rhs) }
                      else { fb.ins().ushr(lhs, rhs) },
                _ => return Err(reject("unsupported integer binary operator")),
            };
            Ok(SimdValue::Int { value: normalize_int(fb, result, *info), ty: *info })
        }
        SimdType::Float(ty) => {
            let lhs = convert_to_float(ctx, fb, lhs, *ty)?;
            let rhs = convert_to_float(ctx, fb, rhs, *ty)?;
            let result = match op {
                1 => fb.ins().fadd(lhs, rhs),
                2 => fb.ins().fsub(lhs, rhs),
                3 => fb.ins().fmul(lhs, rhs),
                19 => fb.ins().fdiv(lhs, rhs),
                _ => return Err(reject("unsupported float binary operator")),
            };
            Ok(SimdValue::Float { value: result, ty: *ty })
        }
        SimdType::Vector(v) => {
            let SimdValue::Vector { value: lhs, ty: lhs_ty } = lhs else {
                return Err(reject("vector binary lhs is not a vector"));
            };
            if lhs_ty != *v {
                return Err(reject("vector binary lhs type mismatch"));
            }
            if matches!(op, 21 | 22) {
                let VectorElement::Int(info) = v.element else {
                    return Err(reject("float vector shift unsupported"));
                };
                let result = match rhs {
                    SimdValue::Int { value, .. } => {
                        let lane = int_machine(info.bits);
                        let shift = if lane == types::I64 { value }
                            else { fb.ins().ireduce(lane, value) };
                        if op == 21 { fb.ins().ishl(lhs, shift) }
                        else if info.signed { fb.ins().sshr(lhs, shift) }
                        else { fb.ins().ushr(lhs, shift) }
                    }
                    SimdValue::Vector { value: rhs, ty: rhs_ty } => {
                        if rhs_ty != *v {
                            return Err(reject("vector shift rhs type mismatch"));
                        }
                        vector_shift_lanes(fb, lhs, rhs, *v, op, info)
                    }
                    _ => return Err(reject("vector shift amount is not integer")),
                };
                return Ok(SimdValue::Vector { value: result, ty: *v });
            }
            let SimdValue::Vector { value: rhs, ty: rhs_ty } = rhs else {
                return Err(reject("vector binary rhs is not a vector"));
            };
            if rhs_ty != *v {
                return Err(reject("vector binary rhs type mismatch"));
            }
            let result = match (op, v.element) {
                (1, VectorElement::Float(_)) => fb.ins().fadd(lhs, rhs),
                (2, VectorElement::Float(_)) => fb.ins().fsub(lhs, rhs),
                (3, VectorElement::Float(_)) => fb.ins().fmul(lhs, rhs),
                (19, VectorElement::Float(_)) => fb.ins().fdiv(lhs, rhs),
                (1, VectorElement::Int(_)) => fb.ins().iadd(lhs, rhs),
                (2, VectorElement::Int(_)) => fb.ins().isub(lhs, rhs),
                (3, VectorElement::Int(_)) => fb.ins().imul(lhs, rhs),
                (13, _) => fb.ins().band(lhs, rhs),
                (14, _) => fb.ins().bor(lhs, rhs),
                (15, _) => fb.ins().bxor(lhs, rhs),
                (19, VectorElement::Int(_)) =>
                    return Err(reject("vector integer division unsupported")),
                (20, _) => return Err(reject("vector remainder unsupported")),
                _ => return Err(reject("unsupported vector binary operator")),
            };
            Ok(SimdValue::Vector { value: result, ty: *v })
        }
        SimdType::Complex(_) => Err(reject("complex arithmetic must be lowered by EDG helpers")),
        _ => Err(reject("unsupported binary result type")),
    }
}

fn lower_binary(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("binary expression requires two operands"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let lhs = lower_expr(ctx, fb, node.operands[0])?;
    let rhs = lower_expr(ctx, fb, node.operands[1])?;
    apply_binary(ctx, fb, op, lhs, rhs, &result_ty)
}

fn lower_compare(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("comparison requires two operands"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let SimdType::Int(result_info) = result_ty else {
        return Err(reject("scalar comparison result is not integer"));
    };
    let lhs_ty = ctx.ts.classify(expression_type_id(ctx.graph, node.operands[0])?)?;
    let lhs = lower_expr(ctx, fb, node.operands[0])?;
    let rhs = lower_expr(ctx, fb, node.operands[1])?;
    let one = fb.ins().iconst(types::I64, 1);
    let zero = fb.ins().iconst(types::I64, 0);
    let test = match (lhs, rhs, lhs_ty) {
        (SimdValue::Int { value: a, ty }, SimdValue::Int { value: b, .. }, _) => {
            let cc = match (op, ty.signed) {
                (5, _) => IntCC::Equal,
                (6, _) => IntCC::NotEqual,
                (7, true) => IntCC::SignedLessThan,
                (8, true) => IntCC::SignedLessThanOrEqual,
                (9, true) => IntCC::SignedGreaterThan,
                (10, true) => IntCC::SignedGreaterThanOrEqual,
                (7, false) => IntCC::UnsignedLessThan,
                (8, false) => IntCC::UnsignedLessThanOrEqual,
                (9, false) => IntCC::UnsignedGreaterThan,
                (10, false) => IntCC::UnsignedGreaterThanOrEqual,
                _ => return Err(reject("unsupported integer comparison")),
            };
            fb.ins().icmp(cc, a, b)
        }
        (SimdValue::Float { value: a, ty }, SimdValue::Float { value: b, .. }, _) => {
            let cc = match op {
                5 => FloatCC::Equal,
                6 => FloatCC::NotEqual,
                7 => FloatCC::LessThan,
                8 => FloatCC::LessThanOrEqual,
                9 => FloatCC::GreaterThan,
                10 => FloatCC::GreaterThanOrEqual,
                _ => return Err(reject("unsupported float comparison")),
            };
            let _ = ty;
            fb.ins().fcmp(cc, a, b)
        }
        (SimdValue::Pointer { value: a }, SimdValue::Pointer { value: b }, _) => {
            let cc = match op {
                5 => IntCC::Equal,
                6 => IntCC::NotEqual,
                7 => IntCC::UnsignedLessThan,
                8 => IntCC::UnsignedLessThanOrEqual,
                9 => IntCC::UnsignedGreaterThan,
                10 => IntCC::UnsignedGreaterThanOrEqual,
                _ => return Err(reject("unsupported pointer comparison")),
            };
            fb.ins().icmp(cc, a, b)
        }
        _ => return Err(reject("unsupported comparison operand types")),
    };
    let result = fb.ins().select(test, one, zero);
    Ok(SimdValue::Int { value: normalize_int(fb, result, result_info), ty: result_info })
}

fn lower_logical(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("logical expression requires two operands"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let SimdType::Int(result_info) = result_ty else {
        return Err(reject("logical result is not integer"));
    };
    let lhs = lower_expr(ctx, fb, node.operands[0])?;
    let lhs_truth = truthiness(ctx, fb, lhs)?;
    let rhs_block = fb.create_block();
    let short_block = fb.create_block();
    let merge = fb.create_block();
    fb.append_block_param(merge, types::I64);
    let one = fb.ins().iconst(types::I64, 1);
    let zero = fb.ins().iconst(types::I64, 0);
    if op == 23 {
        // &&
        fb.ins().brif(lhs_truth, rhs_block, &[], short_block, &[]);
        fb.seal_block(rhs_block);
        fb.seal_block(short_block);
        fb.switch_to_block(short_block);
        fb.ins().jump(merge, &[zero.into()]);
        fb.switch_to_block(rhs_block);
        let rhs = lower_expr(ctx, fb, node.operands[1])?;
        let rhs_truth = truthiness(ctx, fb, rhs)?;
        fb.ins().jump(merge, &[rhs_truth.into()]);
    } else {
        // ||
        fb.ins().brif(lhs_truth, short_block, &[], rhs_block, &[]);
        fb.seal_block(rhs_block);
        fb.seal_block(short_block);
        fb.switch_to_block(short_block);
        fb.ins().jump(merge, &[one.into()]);
        fb.switch_to_block(rhs_block);
        let rhs = lower_expr(ctx, fb, node.operands[1])?;
        let rhs_truth = truthiness(ctx, fb, rhs)?;
        fb.ins().jump(merge, &[rhs_truth.into()]);
    }
    fb.seal_block(merge);
    fb.switch_to_block(merge);
    let result = fb.block_params(merge)[0];
    Ok(SimdValue::Int { value: normalize_int(fb, result, result_info), ty: result_info })
}

fn lower_conditional(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 3 {
        return Err(reject("conditional expression requires three operands"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    if matches!(result_ty, SimdType::Void | SimdType::Array { .. }) {
        return Err(reject("unsupported conditional result type"));
    }
    let bytes = type_bytes(&result_ty)?;
    let alignment = type_alignment(&result_ty)?;
    let log2 = alignment.trailing_zeros() as u8;
    let slot = fb.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, bytes, log2));
    let address = fb.ins().stack_addr(types::I64, slot, 0);
    let condition = lower_expr(ctx, fb, node.operands[0])?;
    let truth = truthiness(ctx, fb, condition)?;
    let yes_block = fb.create_block();
    let no_block = fb.create_block();
    let merge = fb.create_block();
    fb.ins().brif(truth, yes_block, &[], no_block, &[]);
    fb.seal_block(yes_block);
    fb.seal_block(no_block);
    let lv = LValue { address, ty: result_ty.clone() };
    fb.switch_to_block(yes_block);
    let yes = lower_expr(ctx, fb, node.operands[1])?;
    let yes = convert_value(ctx, fb, yes, &result_ty)?;
    store_value(ctx, fb, &lv, yes)?;
    fb.ins().jump(merge, &[]);
    fb.switch_to_block(no_block);
    let no = lower_expr(ctx, fb, node.operands[2])?;
    let no = convert_value(ctx, fb, no, &result_ty)?;
    store_value(ctx, fb, &lv, no)?;
    fb.ins().jump(merge, &[]);
    fb.seal_block(merge);
    fb.switch_to_block(merge);
    load_value(ctx, fb, &lv)
}

fn lower_incdec(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, _id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 1 {
        return Err(reject("increment/decrement requires one operand"));
    }
    let lv = lvalue_address(ctx, fb, node.operands[0])?;
    let old = load_value(ctx, fb, &lv)?;
    let delta: i64 = if matches!(op, 29 | 41) { 1 } else { -1 };
    let new_value = match old {
        SimdValue::Int { value, ty } => {
            let amount = fb.ins().iconst(types::I64, delta);
            let next = fb.ins().iadd(value, amount);
            SimdValue::Int { value: normalize_int(fb, next, ty), ty }
        }
        SimdValue::Float { value, ty } => {
            let amount = match ty {
                FloatType::F32 => fb.ins().f32const(delta as f32),
                FloatType::F64 => fb.ins().f64const(delta as f64),
            };
            SimdValue::Float { value: fb.ins().fadd(value, amount), ty }
        }
        SimdValue::Pointer { value } => {
            let SimdType::Pointer(pointee) = &lv.ty else {
                return Err(reject("pointer increment lvalue type mismatch"));
            };
            let stride = i64::from(type_bytes(&ctx.ts.classify(*pointee)?)?);
            let amount = fb.ins().iconst(types::I64, delta * stride);
            SimdValue::Pointer { value: fb.ins().iadd(value, amount) }
        }
        _ => return Err(reject("unsupported increment/decrement operand")),
    };
    let stored = store_value(ctx, fb, &lv, new_value)?;
    if matches!(op, 29 | 30) { Ok(old) } else { Ok(stored) }
}

fn lower_compound(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("compound assignment requires two operands"));
    }
    let lv = lvalue_address(ctx, fb, node.operands[0])?;
    let old = load_value(ctx, fb, &lv)?;
    let rhs = lower_expr(ctx, fb, node.operands[1])?;
    let binary_op = match op {
        31 => 1, 32 => 2, 33 => 3, 34 => 19, 35 => 20,
        36 => 21, 37 => 22, 38 => 13, 39 => 14, 40 => 15,
        _ => return Err(reject("unsupported compound assignment operator")),
    };
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let result = apply_binary(ctx, fb, binary_op, old, rhs, &result_ty)?;
    store_value(ctx, fb, &lv, result)
}

fn lower_pointer_arith(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("pointer arithmetic requires two operands"));
    }
    let lhs_ty = ctx.ts.classify(expression_type_id(ctx.graph, node.operands[0])?)?;
    let rhs_ty = ctx.ts.classify(expression_type_id(ctx.graph, node.operands[1])?)?;
    if op == 49 {
        let (SimdType::Pointer(lhs_pointee), SimdType::Pointer(rhs_pointee)) = (&lhs_ty, &rhs_ty) else {
            return Err(reject("pointer difference requires two pointers"));
        };
        if ctx.ts.canonical(*lhs_pointee)? != ctx.ts.canonical(*rhs_pointee)? {
            return Err(reject("pointer difference has incompatible pointee types"));
        }
        let stride = i64::from(type_bytes(&ctx.ts.classify(*lhs_pointee)?)?);
        let lhs = lower_expr(ctx, fb, node.operands[0])?;
        let rhs = lower_expr(ctx, fb, node.operands[1])?;
        let (SimdValue::Pointer { value: a }, SimdValue::Pointer { value: b }) = (lhs, rhs) else {
            return Err(reject("pointer difference operands are not pointers"));
        };
        let diff = fb.ins().isub(a, b);
        let stride_value = fb.ins().iconst(types::I64, stride);
        let result = fb.ins().sdiv(diff, stride_value);
        let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
        let SimdType::Int(info) = result_ty else {
            return Err(reject("pointer difference result is not integer"));
        };
        return Ok(SimdValue::Int { value: normalize_int(fb, result, info), ty: info });
    }
    let (pointer_id, index_id, pointer_ty) = match (&lhs_ty, &rhs_ty) {
        (SimdType::Pointer(_), _) => (node.operands[0], node.operands[1], lhs_ty.clone()),
        (_, SimdType::Pointer(_)) if op == 47 => (node.operands[1], node.operands[0], rhs_ty.clone()),
        _ => return Err(reject("pointer arithmetic requires one pointer operand")),
    };
    let SimdType::Pointer(pointee) = pointer_ty else {
        unreachable!("checked pointer type");
    };
    let stride = i64::from(type_bytes(&ctx.ts.classify(pointee)?)?);
    let pointer = lower_expr(ctx, fb, pointer_id)?;
    let index = lower_expr(ctx, fb, index_id)?;
    let (SimdValue::Pointer { value: base }, SimdValue::Int { value: index, .. }) = (pointer, index) else {
        return Err(reject("pointer arithmetic operand types invalid"));
    };
    let stride_value = fb.ins().iconst(types::I64, stride);
    let offset = fb.ins().imul(index, stride_value);
    let offset = if op == 48 { fb.ins().ineg(offset) } else { offset };
    Ok(SimdValue::Pointer { value: fb.ins().iadd(base, offset) })
}

fn lower_pointer_compound(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, _id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("pointer compound assignment requires two operands"));
    }
    let lv = lvalue_address(ctx, fb, node.operands[0])?;
    let SimdType::Pointer(pointee) = lv.ty.clone() else {
        return Err(reject("pointer compound assignment target is not a pointer"));
    };
    let stride = i64::from(type_bytes(&ctx.ts.classify(pointee)?)?);
    let old = load_value(ctx, fb, &lv)?;
    let index = lower_expr(ctx, fb, node.operands[1])?;
    let (SimdValue::Pointer { value: base }, SimdValue::Int { value: index, .. }) = (old, index) else {
        return Err(reject("pointer compound assignment operand types invalid"));
    };
    let stride_value = fb.ins().iconst(types::I64, stride);
    let offset = fb.ins().imul(index, stride_value);
    let offset = if op == 51 { fb.ins().ineg(offset) } else { offset };
    let next = SimdValue::Pointer { value: fb.ins().iadd(base, offset) };
    store_value(ctx, fb, &lv, next)
}

fn lower_vector_fill(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 1 {
        return Err(reject("vector fill requires one operand"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let SimdType::Vector(v) = result_ty else {
        return Err(reject("vector fill result is not a vector"));
    };
    let value = lower_expr(ctx, fb, node.operands[0])?;
    let scalar = match v.element {
        VectorElement::Int(info) => {
            let converted = convert_to_int(ctx, fb, value, info)?;
            if info.bits == 64 { converted }
            else { fb.ins().ireduce(int_machine(info.bits), converted) }
        }
        VectorElement::Float(ty) => convert_to_float(ctx, fb, value, ty)?,
    };
    let result = fb.ins().splat(v.cranelift, scalar);
    Ok(SimdValue::Vector { value: result, ty: v })
}

fn lower_vector_compare(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: ExpressionId,
    node: &crate::graph::ExpressionNode, op: u32) -> Result<SimdValue, CodegenError>
{
    if node.operands.len() != 2 {
        return Err(reject("vector comparison requires two operands"));
    }
    let result_ty = ctx.ts.classify(expression_type_id(ctx.graph, id)?)?;
    let SimdType::Vector(result_v) = result_ty else {
        return Err(reject("vector comparison result is not a vector"));
    };
    let lhs = lower_expr(ctx, fb, node.operands[0])?;
    let rhs = lower_expr(ctx, fb, node.operands[1])?;
    let (SimdValue::Vector { value: a, ty: lhs_v }, SimdValue::Vector { value: b, ty: rhs_v }) = (lhs, rhs) else {
        return Err(reject("vector comparison operands are not vectors"));
    };
    if lhs_v != rhs_v || lhs_v.lanes != result_v.lanes {
        return Err(reject("vector comparison operand/result lane mismatch"));
    }
    let cmp = match lhs_v.element {
        VectorElement::Int(info) => {
            let cc = match (op, info.signed) {
                (65, _) => IntCC::Equal,
                (66, _) => IntCC::NotEqual,
                (67, true) => IntCC::SignedGreaterThan,
                (68, true) => IntCC::SignedLessThan,
                (69, true) => IntCC::SignedGreaterThanOrEqual,
                (70, true) => IntCC::SignedLessThanOrEqual,
                (67, false) => IntCC::UnsignedGreaterThan,
                (68, false) => IntCC::UnsignedLessThan,
                (69, false) => IntCC::UnsignedGreaterThanOrEqual,
                (70, false) => IntCC::UnsignedLessThanOrEqual,
                _ => return Err(reject("unsupported vector integer comparison")),
            };
            fb.ins().icmp(cc, a, b)
        }
        VectorElement::Float(_) => {
            let cc = match op {
                65 => FloatCC::Equal,
                66 => FloatCC::NotEqual,
                67 => FloatCC::GreaterThan,
                68 => FloatCC::LessThan,
                69 => FloatCC::GreaterThanOrEqual,
                70 => FloatCC::LessThanOrEqual,
                _ => return Err(reject("unsupported vector float comparison")),
            };
            fb.ins().fcmp(cc, a, b)
        }
    };
    let result = if cmp_type_matches(fb, cmp, result_v.cranelift) {
        cmp
    } else {
        fb.ins().bitcast(result_v.cranelift, MemFlags::new(), cmp)
    };
    Ok(SimdValue::Vector { value: result, ty: result_v })
}

fn cmp_type_matches(fb: &FunctionBuilder<'_>, value: Value, expected: cranelift_codegen::ir::Type)
    -> bool
{
    fb.func.dfg.value_type(value) == expected
}

fn store_bytes(fb: &mut FunctionBuilder<'_>, address: Value, bytes: &[u8]) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        let width = if remaining >= 8 { 8 } else if remaining >= 4 { 4 }
            else if remaining >= 2 { 2 } else { 1 };
        let mut raw = [0u8; 8];
        raw[..width].copy_from_slice(&bytes[offset..offset + width]);
        let value = fb.ins().iconst(types::I64, u64::from_le_bytes(raw) as i64);
        let narrow = match width {
            8 => value,
            4 => fb.ins().ireduce(types::I32, value),
            2 => fb.ins().ireduce(types::I16, value),
            _ => fb.ins().ireduce(types::I8, value),
        };
        let ty = match width {
            8 => types::I64,
            4 => types::I32,
            2 => types::I16,
            _ => types::I8,
        };
        let addr = if offset == 0 { address } else {
            fb.ins().iadd_imm(address, offset as i64)
        };
        fb.ins().store(MemFlags::new(), narrow, addr, 0);
        let _ = ty;
        offset += width;
    }
}

fn zero_bytes(fb: &mut FunctionBuilder<'_>, address: Value, bytes: u32) {
    let zeros = vec![0u8; bytes as usize];
    store_bytes(fb, address, &zeros);
}

fn emit_return(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, value: Option<SimdValue>)
    -> Result<(), CodegenError>
{
    let result_ty = ctx.result.clone();
    match result_ty {
        SimdType::Void => {
            if value.is_some() {
                return Err(reject("value returned from void routine"));
            }
            fb.ins().return_(&[]);
        }
        _ => {
            let value = value.ok_or_else(|| reject("missing non-void return value"))?;
            let converted = convert_value(ctx, fb, value, &result_ty)?;
            let machine = match converted {
                SimdValue::Int { value, ty } => {
                    let narrow = if ty.bits == 64 { value }
                        else { fb.ins().ireduce(int_machine(ty.bits), value) };
                    vec![narrow]
                }
                SimdValue::Float { value, .. } => vec![value],
                SimdValue::Pointer { value } => vec![value],
                SimdValue::Vector { value, .. } => vec![value],
                SimdValue::Complex { real, imag, ty } => match ty {
                    ComplexType::Float => vec![pack_complex_float(fb, real, imag)],
                    ComplexType::Double => vec![real, imag],
                },
                SimdValue::Void => return Err(reject("void value returned from non-void routine")),
            };
            fb.ins().return_(&machine);
        }
    }
    Ok(())
}

fn emit_stmt(ctx: &mut FnCtx<'_>, fb: &mut FunctionBuilder<'_>, id: crate::graph::StatementId)
    -> Result<bool, CodegenError>
{
    let node = ctx.graph.statement(id)
        .ok_or_else(|| reject("missing statement"))?;
    let path = node.data.path.clone();
    let function = node.data.function.clone();
    match semantic(1, node.data.kind) {
        22 => {
            if node.expression.is_some() || !node.children.is_empty() {
                return Err(reject("empty statement has an expression or nested statement"));
            }
            Ok(true)
        }
        1 => {
            let value = match node.expression {
                Some(expr) => Some(lower_expr(ctx, fb, expr)?),
                None => None,
            };
            emit_return(ctx, fb, value)?;
            Ok(false)
        }
        2 => {
            if node.expression.is_some() {
                return Err(reject("block has an unexpected expression"));
            }
            for &child in &node.children {
                if !emit_stmt(ctx, fb, child)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        3 => {
            let condition = node.expression
                .ok_or_else(|| reject("if has no condition"))?;
            let condition = lower_expr(ctx, fb, condition)?;
            let truth = truthiness(ctx, fb, condition)?;
            let then_prefix = format!("{path}.then.");
            let else_prefix = format!("{path}.else.");
            let mut then_stmt = None;
            let mut else_stmt = None;
            for &child in &node.children {
                let child_node = ctx.graph.statement(child)
                    .ok_or_else(|| reject("missing if child"))?;
                if child_node.data.path.starts_with(&then_prefix) {
                    if then_stmt.replace(child).is_some() {
                        return Err(reject("duplicate then branch"));
                    }
                } else if child_node.data.path.starts_with(&else_prefix) {
                    if else_stmt.replace(child).is_some() {
                        return Err(reject("duplicate else branch"));
                    }
                } else {
                    return Err(reject("unknown if branch"));
                }
            }
            let then_stmt = then_stmt.ok_or_else(|| reject("if missing then branch"))?;
            let yes_block = fb.create_block();
            let no_block = fb.create_block();
            fb.ins().brif(truth, yes_block, &[], no_block, &[]);
            fb.seal_block(yes_block);
            fb.seal_block(no_block);
            fb.switch_to_block(yes_block);
            let yes_live = emit_stmt(ctx, fb, then_stmt)?;
            let mut merge = None;
            if yes_live {
                let block = fb.create_block();
                fb.ins().jump(block, &[]);
                merge = Some(block);
            }
            fb.switch_to_block(no_block);
            let no_live = match else_stmt {
                Some(stmt) => emit_stmt(ctx, fb, stmt)?,
                None => true,
            };
            if no_live {
                let block = if let Some(block) = merge {
                    block
                } else {
                    let block = fb.create_block();
                    merge = Some(block);
                    block
                };
                fb.ins().jump(block, &[]);
            }
            if let Some(block) = merge {
                fb.seal_block(block);
                fb.switch_to_block(block);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        4 => {
            for decl in ctx.graph.declarations_at(&function, &path) {
                if decl.is_vla {
                    return Err(reject("VLA unsupported"));
                }
                if !ctx.locals.contains_key(&decl.symbol) &&
                    !ctx.params.contains_key(&decl.symbol) {
                    return Err(reject("declaration symbol has no supported local slot"));
                }
            }
            Ok(true)
        }
        5 => {
            let init = ctx.graph.statement_initialization(&function, &path)
                .ok_or_else(|| reject("missing local initializer metadata"))?;
            if init.role != 0 {
                return Err(reject("unsupported initializer role"));
            }
            let symbol = init.symbol
                .ok_or_else(|| reject("initializer has no target"))?;
            let local = ctx.locals.get(&symbol).cloned()
                .ok_or_else(|| reject("initializer target is not a supported local"))?;
            let address = fb.ins().stack_addr(types::I64, local.slot, 0);
            let lv = LValue { address, ty: local.ty.clone() };
            if matches!(local.ty, SimdType::Complex(_) | SimdType::Vector(_) | SimdType::Array { .. }) {
                let matching: Vec<_> = ctx.il.statement_aggregate_initializers.iter()
                    .filter(|v| v.function == function &&
                        v.statement_path == path && v.symbol == symbol)
                    .collect();
                if matching.len() > 1 {
                    return Err(reject("duplicate native aggregate initializer"));
                }
                if let Some(image) = matching.first() {
                    if image.bytes.len() != local.bytes as usize {
                        return Err(reject("aggregate native image/type size mismatch"));
                    }
                    store_bytes(fb, address, &image.bytes);
                    return Ok(true);
                }
                if let Some(expr) = node.expression {
                    let value = lower_expr(ctx, fb, expr)?;
                    let converted = convert_value(ctx, fb, value, &local.ty)?;
                    store_value(ctx, fb, &lv, converted)?;
                    return Ok(true);
                }
                if semantic(5, init.kind) == 1 {
                    zero_bytes(fb, address, local.bytes);
                    return Ok(true);
                }
                return Err(reject("aggregate initializer requires native image or expression"));
            }
            let value = if let Some(expr) = node.expression {
                lower_expr(ctx, fb, expr)?
            } else if let Some(image) = ctx.il.statement_integer_initializers.iter()
                .find(|v| v.function == function && v.statement_path == path) {
                let raw = fb.ins().iconst(types::I64, image.value);
                match &local.ty {
                    SimdType::Int(info) => SimdValue::Int {
                        value: normalize_int(fb, raw, *info), ty: *info,
                    },
                    _ => return Err(reject("integer initializer on non-integer local")),
                }
            } else if let Some(image) = ctx.il.float_initializers.iter()
                .find(|v| v.function == function && v.statement_path == path) {
                let value = match (local.ty.clone(), image.width) {
                    (SimdType::Float(FloatType::F32), 32) => fb.ins().f32const(
                        cranelift_codegen::ir::immediates::Ieee32::with_bits(image.bits as u32)),
                    (SimdType::Float(FloatType::F64), 64) => fb.ins().f64const(
                        cranelift_codegen::ir::immediates::Ieee64::with_bits(image.bits)),
                    _ => return Err(reject("float initializer width/type mismatch")),
                };
                SimdValue::Float { value, ty: match local.ty {
                    SimdType::Float(ty) => ty,
                    _ => return Err(reject("float initializer on non-float local")),
                }}
            } else if semantic(5, init.kind) == 1 {
                match &local.ty {
                    SimdType::Int(info) => {
                        let zero = fb.ins().iconst(types::I64, 0);
                        SimdValue::Int { value: zero, ty: *info }
                    }
                    SimdType::Float(ty) => {
                        let zero = match ty {
                            FloatType::F32 => fb.ins().f32const(0.0),
                            FloatType::F64 => fb.ins().f64const(0.0),
                        };
                        SimdValue::Float { value: zero, ty: *ty }
                    }
                    SimdType::Pointer(_) => {
                        SimdValue::Pointer { value: fb.ins().iconst(types::I64, 0) }
                    }
                    _ => return Err(reject("unsupported zero initializer type")),
                }
            } else {
                return Err(reject("initializer has no supported expression or constant"));
            };
            let converted = convert_value(ctx, fb, value, &local.ty)?;
            store_value(ctx, fb, &lv, converted)?;
            Ok(true)
        }
        6 => {
            let expr = node.expression
                .ok_or_else(|| reject("expression statement missing expression"))?;
            let _ = lower_expr(ctx, fb, expr)?;
            Ok(true)
        }
        7 | 8 => {
            let condition = node.expression
                .ok_or_else(|| reject("loop missing condition"))?;
            let body_children: Vec<_> = node.children.iter().copied()
                .filter(|&child| {
                    ctx.graph.statement(child).is_some_and(|s|
                        s.data.path.starts_with(&format!("{path}.body.")))
                }).collect();
            if body_children.len() != 1 {
                return Err(reject("loop body not unique"));
            }
            let body = body_children[0];
            let head = fb.create_block();
            let body_block = fb.create_block();
            let exit = fb.create_block();
            if semantic(1, node.data.kind) == 8 {
                // do-while
                fb.ins().jump(body_block, &[]);
                fb.switch_to_block(body_block);
                ctx.loops.push(LoopTargets { break_to: exit, continue_to: head });
                let body_live = emit_stmt(ctx, fb, body)?;
                ctx.loops.pop();
                if body_live { fb.ins().jump(head, &[]); }
                fb.seal_block(head);
                fb.switch_to_block(head);
                let condition = lower_expr(ctx, fb, condition)?;
                let truth = truthiness(ctx, fb, condition)?;
                fb.ins().brif(truth, body_block, &[], exit, &[]);
                fb.seal_block(body_block);
                fb.seal_block(exit);
                fb.switch_to_block(exit);
                Ok(true)
            } else {
                fb.ins().jump(head, &[]);
                fb.switch_to_block(head);
                let condition = lower_expr(ctx, fb, condition)?;
                let truth = truthiness(ctx, fb, condition)?;
                fb.ins().brif(truth, body_block, &[], exit, &[]);
                fb.seal_block(body_block);
                fb.switch_to_block(body_block);
                ctx.loops.push(LoopTargets { break_to: exit, continue_to: head });
                let body_live = emit_stmt(ctx, fb, body)?;
                ctx.loops.pop();
                if body_live { fb.ins().jump(head, &[]); }
                fb.seal_block(head);
                fb.seal_block(exit);
                fb.switch_to_block(exit);
                Ok(true)
            }
        }
        9 => {
            let mut init = None;
            let mut body = None;
            let mut increment = None;
            let init_prefix = format!("{path}.init.");
            let body_prefix = format!("{path}.body.");
            let increment_path = format!("{path}.increment.0");
            for &child in &node.children {
                let child_node = ctx.graph.statement(child)
                    .ok_or_else(|| reject("missing for child"))?;
                let child_path = &child_node.data.path;
                if child_path.starts_with(&init_prefix) {
                    if init.replace(child).is_some() {
                        return Err(reject("duplicate for initializer"));
                    }
                } else if child_path.starts_with(&body_prefix) {
                    if body.replace(child).is_some() {
                        return Err(reject("duplicate for body"));
                    }
                } else if child_path == &increment_path {
                    if increment.replace(child).is_some() {
                        return Err(reject("duplicate for increment"));
                    }
                } else {
                    return Err(reject("unexpected for child"));
                }
            }
            if let Some(init) = init {
                if !emit_stmt(ctx, fb, init)? {
                    return Ok(false);
                }
            }
            let head = fb.create_block();
            let body_block = fb.create_block();
            let step = fb.create_block();
            let exit = fb.create_block();
            fb.ins().jump(head, &[]);
            fb.switch_to_block(head);
            if let Some(condition) = node.expression {
                let condition = lower_expr(ctx, fb, condition)?;
                let truth = truthiness(ctx, fb, condition)?;
                fb.ins().brif(truth, body_block, &[], exit, &[]);
            } else {
                fb.ins().jump(body_block, &[]);
            }
            fb.seal_block(body_block);
            fb.switch_to_block(body_block);
            let body = body.ok_or_else(|| reject("for body missing"))?;
            ctx.loops.push(LoopTargets { break_to: exit, continue_to: step });
            let body_live = emit_stmt(ctx, fb, body)?;
            ctx.loops.pop();
            if body_live { fb.ins().jump(step, &[]); }
            fb.seal_block(step);
            fb.switch_to_block(step);
            if let Some(increment) = increment {
                if !emit_stmt(ctx, fb, increment)? {
                    return Ok(false);
                }
            }
            fb.ins().jump(head, &[]);
            fb.seal_block(head);
            fb.seal_block(exit);
            fb.switch_to_block(exit);
            Ok(true)
        }
        10 => {
            let transfers: Vec<_> = ctx.il.loop_transfers.iter()
                .filter(|t| t.function == function && t.statement_path == path)
                .collect();
            if transfers.len() != 1 {
                return Err(reject("goto/loop transfer lacks unique native classification"));
            }
            match transfers[0].kind {
                1 => {
                    let target = ctx.loops.last().copied()
                        .ok_or_else(|| reject("break outside loop"))?;
                    fb.ins().jump(target.break_to, &[]);
                    Ok(false)
                }
                2 => {
                    let target = ctx.loops.last().copied()
                        .ok_or_else(|| reject("continue outside loop"))?;
                    fb.ins().jump(target.continue_to, &[]);
                    Ok(false)
                }
                3 | 4 | 6 => Ok(true),
                _ => Err(reject("unsupported loop transfer classification")),
            }
        }
        11 => {
            let transfers: Vec<_> = ctx.il.loop_transfers.iter()
                .filter(|t| t.function == function && t.statement_path == path)
                .collect();
            if transfers.len() == 1 && matches!(transfers[0].kind, 3 | 4 | 6) {
                Ok(true)
            } else {
                Err(reject("source labels/goto unsupported in complex/vector module"))
            }
        }
        _ => Err(reject(format!("unsupported statement kind {} in complex/vector module",
            node.data.kind))),
    }
}

pub(super) fn maybe_emit_edg_simd_object(il: &Il)
    -> Result<Option<Vec<u8>>, CodegenError>
{
    let ts = TypeSystem::new(il);
    if !has_complex_or_vector_types(il, &ts)? {
        return Ok(None);
    }
    let graph = Graph::from_il(il)
        .map_err(|e| reject(format!("invalid EDG graph: {e:?}")))?;
    if !graph.supplemental_execution_admitted() {
        return Err(reject("detached statement-expression execution is unsupported"));
    }
    Ok(Some(emit_module(il, &ts, &graph)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArrayBound, CFloatType, CIntegerType, Il, RecordField, SymbolId,
                TypeDef, TypeId, TypeObjectSize};

    fn kind(semantic_kind: u32) -> u32 {
        (0..128).find(|&value| semantic(4, value) == semantic_kind)
            .expect("native EDG type kind")
    }

    fn raw_expr(semantic_id: u32) -> u32 {
        (0..4096).find(|&k| semantic(2, k) == semantic_id)
            .expect("native expression kind")
    }
    fn raw_builtin(semantic_id: u32) -> u32 {
        (0..256).find(|&k| semantic(12, k) == semantic_id)
            .expect("native builtin-operation kind")
    }
    fn raw_op(semantic_id: u32) -> u32 {
        (0..4096).find(|&k| semantic(3, k) == semantic_id)
            .expect("native operator kind")
    }
    fn vector_builtin_il() -> Il {
        let mut il = sample_il();
        il.types.extend([
            TypeDef { id: TypeId(7), kind: kind(10), related_role: Some(5),
                related: Some(TypeId(2)) },
            TypeDef { id: TypeId(8), kind: kind(10), related_role: Some(5),
                related: Some(TypeId(9)) },
            TypeDef { id: TypeId(9), kind: kind(0), related_role: None, related: None },
            TypeDef { id: TypeId(10), kind: kind(1), related_role: None, related: None },
            TypeDef { id: TypeId(11), kind: kind(10), related_role: Some(5),
                related: Some(TypeId(10)) },
        ]);
        il.c_float_types.push(CFloatType { id: TypeId(9), bits: 32 });
        il.c_integer_types.push(CIntegerType {
            id: TypeId(10), bits: 64, signed: true, is_bool: false,
        });
        il.type_object_sizes.extend([
            TypeObjectSize { owner: TypeId(7), bytes: 16, alignment: 16 },
            TypeObjectSize { owner: TypeId(8), bytes: 16, alignment: 16 },
            TypeObjectSize { owner: TypeId(9), bytes: 4, alignment: 4 },
            TypeObjectSize { owner: TypeId(10), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(11), bytes: 16, alignment: 16 },
        ]);
        il
    }
    fn variant_at(il: &mut Il, path: &str, kind: u32,
                  payload: crate::NativeExpressionPayload) {
        il.native_expression_variants.push(crate::NativeExpressionVariant {
            owner: crate::NativeExpressionOwner::Statement {
                function: "f".into(), statement_path: "s".into(),
            },
            path: path.into(), expression_kind: kind, payload,
        });
    }
    fn expression(path: &str, kind: u32, ty: TypeId, constant: Option<i64>)
        -> crate::Expression {
        let parent = if path == "0" { None }
            else { Some(path.rsplit_once('.').map(|(p, _)| p.to_string())
                .unwrap_or_default()) };
        crate::Expression {
            function: "f".into(), statement_path: "s".into(), path: path.into(),
            parent, kind, operator: None, type_kind: None, reference: None,
            type_size: None, type_alignment: None, constant_kind: None,
            constant_integer: constant, related_type_role: None,
            related_type_kind: None, type_id: Some(ty), symbol_id: None,
        }
    }
    fn node(path: &str, kind: u32, ty: TypeId, constant: Option<i64>,
            operands: Vec<usize>) -> crate::graph::ExpressionNode {
        crate::graph::ExpressionNode {
            data: expression(path, kind, ty, constant),
            parent: None,
            operands: operands.into_iter().map(ExpressionId).collect(),
            statement: crate::graph::StatementId(0),
        }
    }
    fn graph(nodes: Vec<crate::graph::ExpressionNode>) -> Graph {
        let mut graph = Graph::default();
        graph.expressions = nodes;
        graph
    }
    fn plan_builtin(il: &Il, graph: &Graph)
        -> Result<VectorBuiltinPlan, CodegenError> {
        let ts = TypeSystem::new(il);
        let variants = collect_statement_variants(il);
        plan_vector_builtin(&ts, graph, &variants, &graph.expressions[0])
    }
    fn shuffle_nodes(kind: &str, result: TypeId, operand_types: &[TypeId])
        -> (Il, Graph) {
        let mut il = vector_builtin_il();
        let variant_kind = raw_expr(11);
        let builtin = match kind {
            "shuffle" => raw_builtin(3),
            "shufflevector" => raw_builtin(4),
            "convertvector" => raw_builtin(5),
            _ => unreachable!(),
        };
        variant_at(&mut il, "0", variant_kind,
            crate::NativeExpressionPayload::BuiltinOperation(builtin));
        let mut nodes = vec![node("0", variant_kind, result, None,
            (1..=operand_types.len()).collect())];
        for (index, &ty) in operand_types.iter().enumerate() {
            nodes.push(node(&format!("0.{index}"), raw_expr(1), ty, Some(0), vec![]));
        }
        (il, graph(nodes))
    }
    fn sample_il() -> Il {
        let mut il = Il::default();
        il.types.extend([
            TypeDef { id: TypeId(1), kind: kind(1), related_role: None, related: None },
            TypeDef { id: TypeId(2), kind: kind(0), related_role: None, related: None },
            TypeDef { id: TypeId(3), kind: kind(10), related_role: Some(5), related: Some(TypeId(1)) },
            TypeDef { id: TypeId(4), kind: kind(7), related_role: None, related: None },
            TypeDef { id: TypeId(5), kind: kind(6), related_role: Some(2), related: Some(TypeId(2)) },
            TypeDef { id: TypeId(6), kind: kind(3), related_role: Some(4), related: Some(TypeId(3)) },
        ]);
        il.c_integer_types.push(CIntegerType {
            id: TypeId(1), bits: 32, signed: true, is_bool: false,
        });
        il.c_float_types.push(CFloatType { id: TypeId(2), bits: 64 });
        il.type_object_sizes.extend([
            TypeObjectSize { owner: TypeId(1), bytes: 4, alignment: 4 },
            TypeObjectSize { owner: TypeId(2), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(3), bytes: 16, alignment: 16 },
            TypeObjectSize { owner: TypeId(4), bytes: 16, alignment: 8 },
            TypeObjectSize { owner: TypeId(5), bytes: 16, alignment: 8 },
        ]);
        il.array_bounds.push(ArrayBound { array: TypeId(5), elements: 2 });
        il.record_fields.push(RecordField {
            owner: TypeId(4), position: 0, ty: TypeId(5), name: "_Vals".into(),
            symbol: SymbolId(1), byte_offset: 0, bit_offset: 0, bit_width: 0,
        });
        il
    }

    #[test]
    fn classifies_fixed_vector_and_lowered_complex_abi() {
        let il = sample_il();
        let ts = TypeSystem::new(&il);
        let vector = ts.classify(TypeId(3)).unwrap();
        let SimdType::Vector(v) = vector else { panic!("expected vector"); };
        assert_eq!(v.lanes, 4);
        assert_eq!(v.cranelift, types::I32X4);
        assert_eq!(ts.classify(TypeId(6)).unwrap(), SimdType::Vector(v));
        assert_eq!(machine_types(&SimdType::Vector(v)).unwrap(), vec![types::I32X4]);
        let complex = ts.classify(TypeId(4)).unwrap();
        assert_eq!(complex, SimdType::Complex(ComplexType::Double));
        assert_eq!(machine_types(&complex).unwrap(), vec![types::F64, types::F64]);
        assert_eq!(machine_types(&SimdType::Complex(ComplexType::Float)).unwrap(),
                   vec![types::F64]);
    }

    #[test]
    fn retained_vector_builtin_plans_accept_supported_forms() {
        let (il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::Shuffle2 { .. }));

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(3)));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(3), None, vec![1, 2, 3]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(1), TypeId(6), Some(0), vec![]),
            node("0.2", raw_expr(1), TypeId(3), Some(0), vec![]),
        ]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::Shuffle3 { .. }));

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(4)));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(3), None, vec![1, 2]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(1), TypeId(3), Some(0), vec![]),
        ]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::ShuffleVectorMask { .. }));

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(4)));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(3), None, vec![1, 2, 3, 4, 5, 6]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(1), TypeId(6), Some(0), vec![]),
            node("0.2", raw_expr(1), TypeId(1), Some(0), vec![]),
            node("0.3", raw_expr(1), TypeId(1), Some(4), vec![]),
            node("0.4", raw_expr(1), TypeId(1), Some(1), vec![]),
            node("0.5", raw_expr(1), TypeId(1), Some(7), vec![]),
        ]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::ShuffleVectorIndices { .. }));

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(5)));
        variant_at(&mut il, "0.1", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(8))));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(8), None, vec![1, 2]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(10), TypeId(4), None, vec![]),
        ]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::ConvertVector { .. }));
    }

    #[test]
    fn retained_vector_builtins_reject_malformed_nodes_and_operands() {
        let (_, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        assert!(plan_builtin(&vector_builtin_il(), &g).is_err());

        let (mut il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        il.native_expression_variants.clear();
        assert!(plan_builtin(&il, &g).is_err());

        let (mut il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        il.native_expression_variants[0].payload =
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(3)));
        assert!(plan_builtin(&il, &g).is_err());

        let (mut il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        il.native_expression_variants[0].payload =
            crate::NativeExpressionPayload::BuiltinOperation(999);
        assert!(plan_builtin(&il, &g).is_err());

        let (mut il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        il.native_expression_variants[0].payload =
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(2));
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(1), TypeId(3)]);
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3)]);
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(7)]);
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(11)]);
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shuffle", TypeId(3),
            &[TypeId(3), TypeId(3), TypeId(3), TypeId(3)]);
        assert!(plan_builtin(&il, &g).is_err());

        let (il, g) = shuffle_nodes("shufflevector", TypeId(3), &[TypeId(3), TypeId(3)]);
        assert!(matches!(plan_builtin(&il, &g).unwrap(),
            VectorBuiltinPlan::ShuffleVectorMask { .. }));

        let (il, g) = shuffle_nodes("shufflevector", TypeId(3),
            &[TypeId(3), TypeId(3), TypeId(1)]);
        assert!(plan_builtin(&il, &g).is_err());
        let (il, g) = shuffle_nodes("shufflevector", TypeId(3),
            &[TypeId(3), TypeId(3), TypeId(1), TypeId(1), TypeId(1), TypeId(1), TypeId(1)]);
        assert!(plan_builtin(&il, &g).is_err());
        let (il, g) = shuffle_nodes("shufflevector", TypeId(3),
            &[TypeId(3), TypeId(7), TypeId(1), TypeId(1), TypeId(1), TypeId(1)]);
        assert!(plan_builtin(&il, &g).is_err());

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(4)));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(3), None, vec![1, 2, 3, 4, 5, 6]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.2", raw_expr(1), TypeId(1), Some(0), vec![]),
            node("0.3", raw_expr(1), TypeId(1), Some(-1), vec![]),
            node("0.4", raw_expr(1), TypeId(1), Some(1), vec![]),
            node("0.5", raw_expr(1), TypeId(1), Some(7), vec![]),
        ]);
        assert!(plan_builtin(&il, &g).is_err());
        let mut g2 = g.clone();
        g2.expressions[3] = node("0.2", raw_expr(2), TypeId(1), None, vec![]);
        assert!(plan_builtin(&il, &g2).is_err());
        let mut g3 = g.clone();
        g3.expressions[3] = node("0.2", raw_expr(1), TypeId(1), Some(8), vec![]);
        assert!(plan_builtin(&il, &g3).is_err());
        let mut g4 = g.clone();
        g4.expressions[0].operands.pop();
        assert!(plan_builtin(&il, &g4).is_err());

        let mut il = vector_builtin_il();
        variant_at(&mut il, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(5)));
        let g = graph(vec![
            node("0", raw_expr(11), TypeId(8), None, vec![1, 2]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(10), TypeId(4), None, vec![]),
        ]);
        assert!(plan_builtin(&il, &g).is_err());
        variant_at(&mut il, "0.1", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(7))));
        assert!(plan_builtin(&il, &g).is_err());
        let mut il2 = vector_builtin_il();
        variant_at(&mut il2, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(5)));
        variant_at(&mut il2, "0.1", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(8))));
        assert!(matches!(plan_builtin(&il2, &g).unwrap(),
            VectorBuiltinPlan::ConvertVector { .. }));
        il2.native_expression_variants[1].payload =
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(3)));
        assert!(plan_builtin(&il2, &g).is_err());
        il2.native_expression_variants[1].payload =
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(8)));
        let mut bad_dest = g.clone();
        bad_dest.expressions[0].operands[1] = ExpressionId(1);
        assert!(plan_builtin(&il2, &bad_dest).is_err());
        let mut il3 = vector_builtin_il();
        variant_at(&mut il3, "0", raw_expr(11),
            crate::NativeExpressionPayload::BuiltinOperation(raw_builtin(5)));
        variant_at(&mut il3, "0.1", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(7))));
        let lanes_mismatch = graph(vec![
            node("0", raw_expr(11), TypeId(7), None, vec![1, 2]),
            node("0.0", raw_expr(1), TypeId(3), Some(0), vec![]),
            node("0.1", raw_expr(10), TypeId(4), None, vec![]),
        ]);
        assert!(plan_builtin(&il3, &lanes_mismatch).is_err(),
            "__builtin_convertvector must still require equal lane counts");

        let (mut il, g) = shuffle_nodes("shuffle", TypeId(3), &[TypeId(3), TypeId(3)]);
        let extra = il.native_expression_variants[0].clone();
        il.native_expression_variants.push(extra);
        assert!(plan_builtin(&il, &g).is_err());
    }

    fn vector_record_il() -> Il {
        let mut il = vector_builtin_il();
        il.types.push(TypeDef {
            id: TypeId(20), kind: kind(7), related_role: None, related: None,
        });
        il.type_object_sizes.push(TypeObjectSize {
            owner: TypeId(20), bytes: 32, alignment: 16,
        });
        il.record_fields.extend([
            RecordField {
                owner: TypeId(20), position: 0, ty: TypeId(10), name: "x".into(),
                symbol: SymbolId(100), byte_offset: 0, bit_offset: 0, bit_width: 0,
            },
            RecordField {
                owner: TypeId(20), position: 1, ty: TypeId(7), name: "v".into(),
                symbol: SymbolId(101), byte_offset: 16, bit_offset: 0, bit_width: 0,
            },
        ]);
        il
    }

    #[test]
    fn checked_record_layouts_cover_vector_union_and_complex_fields() {
        let il = sample_il();
        let ts = TypeSystem::new(&il);
        let complex = ts.checked_record_fields(TypeId(4)).unwrap();
        assert_eq!(complex.len(), 1);
        assert_eq!(complex[0].name, "_Vals");
        assert_eq!(ts.size(TypeId(4)).unwrap(), 16);

        let il = vector_record_il();
        let ts = TypeSystem::new(&il);
        let fields = ts.checked_record_fields(TypeId(20)).unwrap();
        assert_eq!(fields.iter().map(|f| (f.symbol, f.byte_offset)).collect::<Vec<_>>(),
                   vec![(SymbolId(100), 0), (SymbolId(101), 16)]);
        assert_eq!(ts.size(TypeId(20)).unwrap(), 32);
        let (field, offset) = super::super::cfg::offsetof_record_field(
            fields, SymbolId(101)).unwrap();
        assert_eq!(field.ty, TypeId(7));
        assert_eq!(offset, 16);

        let mut union_il = il.clone();
        union_il.types.push(TypeDef {
            id: TypeId(21), kind: kind(9), related_role: None, related: None,
        });
        union_il.type_object_sizes.push(TypeObjectSize {
            owner: TypeId(21), bytes: 16, alignment: 16,
        });
        union_il.record_fields.extend([
            RecordField {
                owner: TypeId(21), position: 0, ty: TypeId(10), name: "x".into(),
                symbol: SymbolId(200), byte_offset: 0, bit_offset: 0, bit_width: 0,
            },
            RecordField {
                owner: TypeId(21), position: 1, ty: TypeId(7), name: "v".into(),
                symbol: SymbolId(201), byte_offset: 0, bit_offset: 0, bit_width: 0,
            },
        ]);
        let ts = TypeSystem::new(&union_il);
        assert_eq!(ts.checked_record_fields(TypeId(21)).unwrap().len(), 2);
        assert_eq!(ts.size(TypeId(21)).unwrap(), 16);
    }

    #[test]
    fn checked_record_layouts_reject_invalid_layouts_and_bitfields() {
        let il = vector_record_il();
        let mut overflow = il.clone();
        overflow.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(101))
            .unwrap().byte_offset = 24;
        assert!(TypeSystem::new(&overflow).checked_record_fields(TypeId(20)).is_err());

        let mut overlap = il.clone();
        overlap.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(101))
            .unwrap().byte_offset = 4;
        assert!(TypeSystem::new(&overlap).checked_record_fields(TypeId(20)).is_err());

        let mut gap = il.clone();
        gap.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(101))
            .unwrap().position = 2;
        assert!(TypeSystem::new(&gap).checked_record_fields(TypeId(20)).is_err());

        let mut missing_layout = il.clone();
        missing_layout.type_object_sizes.retain(|layout| layout.owner != TypeId(20));
        assert!(TypeSystem::new(&missing_layout)
            .checked_record_fields(TypeId(20)).is_err());

        let mut bad_vector_layout = il.clone();
        bad_vector_layout.type_object_sizes.iter_mut()
            .find(|layout| layout.owner == TypeId(7)).unwrap().alignment = 8;
        assert!(TypeSystem::new(&bad_vector_layout)
            .checked_record_fields(TypeId(20)).is_err());

        let mut bad_union = il.clone();
        bad_union.types.push(TypeDef {
            id: TypeId(21), kind: kind(9), related_role: None, related: None,
        });
        bad_union.type_object_sizes.push(TypeObjectSize {
            owner: TypeId(21), bytes: 16, alignment: 8,
        });
        bad_union.record_fields.extend([
            RecordField {
                owner: TypeId(21), position: 0, ty: TypeId(10), name: "x".into(),
                symbol: SymbolId(200), byte_offset: 0, bit_offset: 0, bit_width: 0,
            },
            RecordField {
                owner: TypeId(21), position: 1, ty: TypeId(7), name: "v".into(),
                symbol: SymbolId(201), byte_offset: 0, bit_offset: 0, bit_width: 0,
            },
        ]);
        let shifted = {
            let mut shifted = bad_union.clone();
            shifted.record_fields.last_mut().unwrap().byte_offset = 8;
            shifted
        };
        assert!(TypeSystem::new(&shifted).checked_record_fields(TypeId(21)).is_err());

        let mut bitfield = il.clone();
        bitfield.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(100))
            .unwrap().bit_width = 1;
        let ts = TypeSystem::new(&bitfield);
        let fields = ts.checked_record_fields(TypeId(20)).unwrap();
        assert!(super::super::cfg::offsetof_record_field(fields, SymbolId(100)).is_err());

        let mut unnamed = il.clone();
        unnamed.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(100))
            .unwrap().name.clear();
        let ts = TypeSystem::new(&unnamed);
        let fields = ts.checked_record_fields(TypeId(20)).unwrap();
        assert!(super::super::cfg::offsetof_record_field(fields, SymbolId(100)).is_err());
    }

    fn offsetof_il() -> Il {
        let mut il = vector_builtin_il();
        il.types.extend([
            TypeDef { id: TypeId(20), kind: kind(7), related_role: None, related: None },
            TypeDef { id: TypeId(21), kind: kind(7), related_role: None, related: None },
            TypeDef { id: TypeId(22), kind: kind(9), related_role: None, related: None },
            TypeDef { id: TypeId(23), kind: kind(7), related_role: None, related: None },
            TypeDef { id: TypeId(30), kind: kind(6), related_role: Some(2),
                related: Some(TypeId(1)) },
            TypeDef { id: TypeId(31), kind: kind(6), related_role: Some(2),
                related: Some(TypeId(7)) },
            TypeDef { id: TypeId(32), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(20)) },
            TypeDef { id: TypeId(33), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(1)) },
            TypeDef { id: TypeId(34), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(21)) },
            TypeDef { id: TypeId(35), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(22)) },
            TypeDef { id: TypeId(36), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(7)) },
            TypeDef { id: TypeId(37), kind: kind(5), related_role: Some(1),
                related: Some(TypeId(23)) },
        ]);
        il.type_object_sizes.extend([
            TypeObjectSize { owner: TypeId(20), bytes: 80, alignment: 16 },
            TypeObjectSize { owner: TypeId(21), bytes: 96, alignment: 16 },
            TypeObjectSize { owner: TypeId(22), bytes: 16, alignment: 16 },
            TypeObjectSize { owner: TypeId(23), bytes: 24, alignment: 8 },
            TypeObjectSize { owner: TypeId(30), bytes: 16, alignment: 4 },
            TypeObjectSize { owner: TypeId(31), bytes: 32, alignment: 16 },
            TypeObjectSize { owner: TypeId(32), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(33), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(34), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(35), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(36), bytes: 8, alignment: 8 },
            TypeObjectSize { owner: TypeId(37), bytes: 8, alignment: 8 },
        ]);
        il.array_bounds.extend([
            ArrayBound { array: TypeId(30), elements: 4 },
            ArrayBound { array: TypeId(31), elements: 2 },
        ]);
        il.record_fields.extend([
            RecordField { owner: TypeId(20), position: 0, ty: TypeId(10),
                name: "x".into(), symbol: SymbolId(100),
                byte_offset: 0, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(20), position: 1, ty: TypeId(7),
                name: "v".into(), symbol: SymbolId(101),
                byte_offset: 16, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(20), position: 2, ty: TypeId(30),
                name: "arr".into(), symbol: SymbolId(102),
                byte_offset: 32, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(20), position: 3, ty: TypeId(31),
                name: "varr".into(), symbol: SymbolId(103),
                byte_offset: 48, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(21), position: 0, ty: TypeId(9),
                name: "pad".into(), symbol: SymbolId(200),
                byte_offset: 0, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(21), position: 1, ty: TypeId(20),
                name: "inner".into(), symbol: SymbolId(201),
                byte_offset: 16, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(22), position: 0, ty: TypeId(10),
                name: "l".into(), symbol: SymbolId(300),
                byte_offset: 0, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(22), position: 1, ty: TypeId(7),
                name: "v".into(), symbol: SymbolId(301),
                byte_offset: 0, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(23), position: 0, ty: TypeId(9),
                name: "pad".into(), symbol: SymbolId(400),
                byte_offset: 0, bit_offset: 0, bit_width: 0 },
            RecordField { owner: TypeId(23), position: 1, ty: TypeId(4),
                name: "z".into(), symbol: SymbolId(401),
                byte_offset: 8, bit_offset: 0, bit_width: 0 },
        ]);
        il
    }

    fn lvalue_node(
        path: &str, ty: TypeId, op: u32, operands: Vec<usize>,
    ) -> crate::graph::ExpressionNode {
        let mut n = node(path, raw_expr(3), ty, None, operands);
        n.data.operator = Some(raw_op(op));
        n
    }

    fn field_designator(
        path: &str, ty: TypeId, symbol: u32,
    ) -> crate::graph::ExpressionNode {
        let mut n = node(path, raw_expr(5), ty, None, vec![]);
        n.data.symbol_id = Some(SymbolId(symbol));
        n
    }

    fn null_pointer(path: &str, ty: TypeId) -> crate::graph::ExpressionNode {
        node(path, raw_expr(1), ty, Some(0), vec![])
    }

    fn index_variable(
        path: &str, ty: TypeId, symbol: u32,
    ) -> crate::graph::ExpressionNode {
        let mut n = node(path, raw_expr(2), ty, None, vec![]);
        n.data.symbol_id = Some(SymbolId(symbol));
        n
    }

    fn retained_offsetof_graph(
        mut selector: Vec<crate::graph::ExpressionNode>,
    ) -> Graph {
        for child in &mut selector {
            for operand in &mut child.operands {
                operand.0 += 2;
            }
        }
        let mut nodes = vec![
            node("0", raw_expr(11), TypeId(10), None, vec![1, 2]),
            node("0.0", raw_expr(10), TypeId(1), None, vec![]),
        ];
        nodes.extend(selector);
        graph(nodes)
    }

    fn plan_retained_offsetof(
        il: &Il, base: TypeId, selector: Vec<crate::graph::ExpressionNode>,
    ) -> Result<(OffsetofPlan, IntType), CodegenError> {
        let mut il = il.clone();
        variant_at(&mut il, "0.0", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(base)));
        let graph = retained_offsetof_graph(selector);
        let ts = TypeSystem::new(&il);
        let variants = collect_statement_variants(&il);
        plan_offsetof_expression(&il, &ts, &graph, &variants, &graph.expressions[0])
    }

    fn simple_field_selector(
        owner_ty: TypeId, field_ty: TypeId, field_symbol: u32,
        base_ptr_ty: TypeId,
    ) -> Vec<crate::graph::ExpressionNode> {
        vec![
            lvalue_node("0.1", field_ty, 52, vec![1, 2]),
            lvalue_node("0.1.0", owner_ty, 44, vec![3]),
            field_designator("0.1.1", field_ty, field_symbol),
            null_pointer("0.1.0.0", base_ptr_ty),
        ]
    }

    fn arrow_field_selector(
        field_ty: TypeId, field_symbol: u32, base_ptr_ty: TypeId,
    ) -> Vec<crate::graph::ExpressionNode> {
        vec![
            lvalue_node("0.1", field_ty, 53, vec![1, 2]),
            null_pointer("0.1.0", base_ptr_ty),
            field_designator("0.1.1", field_ty, field_symbol),
        ]
    }

    fn subscript_selector(
        owner_ty: TypeId, base_ptr_ty: TypeId, array_ty: TypeId,
        array_ptr_ty: TypeId, element_ty: TypeId, field_symbol: u32,
        index: crate::graph::ExpressionNode,
    ) -> Vec<crate::graph::ExpressionNode> {
        vec![
            lvalue_node("0.1", element_ty, 45, vec![1, 5]),
            lvalue_node("0.1.0", array_ptr_ty, 46, vec![2]),
            lvalue_node("0.1.0.0", array_ty, 52, vec![3, 4]),
            lvalue_node("0.1.0.0.0", owner_ty, 44, vec![6]),
            field_designator("0.1.0.0.1", array_ty, field_symbol),
            index,
            null_pointer("0.1.0.0.0.0", base_ptr_ty),
        ]
    }

    fn nested_field_selector(
        outer_ty: TypeId, outer_field_ty: TypeId, outer_symbol: u32,
        inner_ty: TypeId, inner_symbol: u32, base_ptr_ty: TypeId,
    ) -> Vec<crate::graph::ExpressionNode> {
        vec![
            lvalue_node("0.1", inner_ty, 52, vec![1, 4]),
            lvalue_node("0.1.0", outer_field_ty, 52, vec![2, 5]),
            lvalue_node("0.1.0.0", outer_ty, 44, vec![3]),
            null_pointer("0.1.0.0.0", base_ptr_ty),
            field_designator("0.1.1", inner_ty, inner_symbol),
            field_designator("0.1.0.1", outer_field_ty, outer_symbol),
        ]
    }

    #[test]
    fn retained_offsetof_plan_resolves_field_array_and_subobject_paths() {
        let il = offsetof_il();
        let (plan, output) = plan_retained_offsetof(
            &il, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)),
        ).unwrap();
        assert_eq!(plan.constant, 16);
        assert!(plan.terms.is_empty());
        assert_eq!(output.bits, 64);
        assert!(output.signed);
        assert!(!output.is_bool);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(20),
            arrow_field_selector(TypeId(7), 101, TypeId(32)),
        ).unwrap();
        assert_eq!(plan.constant, 16);
        assert!(plan.terms.is_empty());

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(20),
            vec![
                lvalue_node("0.1", TypeId(7), 57, vec![1]),
                lvalue_node("0.1.0", TypeId(7), 52, vec![2, 3]),
                lvalue_node("0.1.0.0", TypeId(20), 44, vec![4]),
                field_designator("0.1.0.1", TypeId(7), 101),
                null_pointer("0.1.0.0.0", TypeId(32)),
            ],
        ).unwrap();
        assert_eq!(plan.constant, 16);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(21),
            nested_field_selector(
                TypeId(21), TypeId(20), 201, TypeId(7), 101, TypeId(34)),
        ).unwrap();
        assert_eq!(plan.constant, 32);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(22),
            simple_field_selector(TypeId(22), TypeId(7), 301, TypeId(35)),
        ).unwrap();
        assert_eq!(plan.constant, 0);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(23),
            simple_field_selector(TypeId(23), TypeId(4), 401, TypeId(37)),
        ).unwrap();
        assert_eq!(plan.constant, 8);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(20),
            subscript_selector(
                TypeId(20), TypeId(32), TypeId(30), TypeId(33),
                TypeId(1), 102,
                node("0.1.1", raw_expr(1), TypeId(1), Some(2), vec![])),
        ).unwrap();
        assert_eq!(plan.constant, 40);
        assert!(plan.terms.is_empty());

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(20),
            subscript_selector(
                TypeId(20), TypeId(32), TypeId(30), TypeId(33),
                TypeId(1), 102, index_variable("0.1.1", TypeId(1), 42)),
        ).unwrap();
        assert_eq!(plan.constant, 32);
        assert_eq!(plan.terms, vec![(ExpressionId(7), 4)]);

        let (plan, _) = plan_retained_offsetof(
            &il, TypeId(20),
            subscript_selector(
                TypeId(20), TypeId(32), TypeId(31), TypeId(36),
                TypeId(7), 103, index_variable("0.1.1", TypeId(1), 42)),
        ).unwrap();
        assert_eq!(plan.constant, 48);
        assert_eq!(plan.terms, vec![(ExpressionId(7), 16)]);
    }

    #[test]
    fn retained_offsetof_plan_rejects_invalid_fields_layouts_and_indices() {
        let il = offsetof_il();
        assert!(plan_retained_offsetof(
            &il, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(7), 999, TypeId(32)),
        ).is_err());

        let mut unnamed = il.clone();
        unnamed.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(100))
            .unwrap().name.clear();
        assert!(plan_retained_offsetof(
            &unnamed, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(10), 100, TypeId(32)),
        ).is_err());

        let mut bitfield = il.clone();
        bitfield.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(100))
            .unwrap().bit_width = 2;
        assert!(plan_retained_offsetof(
            &bitfield, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(10), 100, TypeId(32)),
        ).is_err());

        let mut overflow = il.clone();
        overflow.record_fields.iter_mut()
            .find(|f| f.owner == TypeId(20) && f.symbol == SymbolId(101))
            .unwrap().byte_offset = 96;
        assert!(plan_retained_offsetof(
            &overflow, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)),
        ).is_err());

        let mut missing_layout = il.clone();
        missing_layout.type_object_sizes.retain(|l| l.owner != TypeId(20));
        assert!(plan_retained_offsetof(
            &missing_layout, TypeId(20),
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)),
        ).is_err());

        assert!(plan_retained_offsetof(
            &il, TypeId(20),
            subscript_selector(
                TypeId(20), TypeId(32), TypeId(30), TypeId(33),
                TypeId(1), 102, index_variable("0.1.1", TypeId(7), 42)),
        ).is_err());

        let mut bad_base = simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32));
        bad_base[3].data.constant_integer = Some(1);
        assert!(plan_retained_offsetof(&il, TypeId(20), bad_base).is_err());

        assert!(plan_retained_offsetof(
            &il, TypeId(1),
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)),
        ).is_err());

        let graph = retained_offsetof_graph(
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)));
        let ts = TypeSystem::new(&il);
        let variants = collect_statement_variants(&il);
        assert!(plan_offsetof_expression(
            &il, &ts, &graph, &variants, &graph.expressions[0]).is_err());

        let mut good_il = il.clone();
        variant_at(&mut good_il, "0.0", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(20))));
        let ts = TypeSystem::new(&good_il);
        let variants = collect_statement_variants(&good_il);
        let (plan, _) = plan_offsetof_expression(
            &good_il, &ts, &graph, &variants, &graph.expressions[0]).unwrap();
        assert_eq!(plan.constant, 16);
        assert!(plan.terms.is_empty());
        let mut wrong_result = graph.clone();
        wrong_result.expressions[0].data.type_id = Some(TypeId(1));
        assert!(plan_offsetof_expression(
            &good_il, &ts, &wrong_result, &variants,
            &wrong_result.expressions[0]).is_err());
    }

    #[test]
    fn retained_offsetof_lowers_constant_and_dynamic_subscript_terms() {
        let mut il = offsetof_il();
        variant_at(&mut il, "0.0", raw_expr(10),
            crate::NativeExpressionPayload::TypeOperand(Some(TypeId(20))));
        let constant_graph = retained_offsetof_graph(
            simple_field_selector(TypeId(20), TypeId(7), 101, TypeId(32)));
        let dynamic_graph = retained_offsetof_graph(
            subscript_selector(
                TypeId(20), TypeId(32), TypeId(30), TypeId(33),
                TypeId(1), 102, index_variable("0.1.1", TypeId(1), 42)));
        let ts = TypeSystem::new(&il);
        let variants = collect_statement_variants(&il);
        let globals = HashMap::new();
        let calls = HashMap::new();
        let mut context =
            cranelift_codegen::ir::Function::new();
        let mut fb_context =
            cranelift_frontend::FunctionBuilderContext::new();
        let mut fb = cranelift_frontend::FunctionBuilder::new(
            &mut context, &mut fb_context);
        let entry = fb.create_block();
        fb.switch_to_block(entry);
        fb.seal_block(entry);
        let integer = SimdType::Int(IntType {
            bits: 32, signed: true, is_bool: false,
        });
        let slot = fb.create_sized_stack_slot(
            StackSlotData::new(StackSlotKind::ExplicitSlot, 4, 2));
        let mut params = HashMap::new();
        params.insert(SymbolId(42), LocalSlot {
            ty: integer,
            slot,
            bytes: 4,
        });
        let mut ctx = FnCtx {
            il: &il,
            ts: &ts,
            graph: &constant_graph,
            variants: &variants,
            locals: HashMap::new(),
            params,
            globals: &globals,
            calls: &calls,
            global_values: HashMap::new(),
            call_values: HashMap::new(),
            result: SimdType::Int(IntType {
                bits: 64, signed: true, is_bool: false,
            }),
            loops: Vec::new(),
        };
        let constant = lower_offsetof_expression(
            &mut ctx, &mut fb, &constant_graph.expressions[0]).unwrap();
        let SimdValue::Int { value, ty } = constant else {
            panic!("offsetof result is not an integer");
        };
        assert_eq!(ty.bits, 64);
        assert_eq!(fb.func.dfg.value_type(value), types::I64);

        ctx.graph = &dynamic_graph;
        let dynamic = lower_offsetof_expression(
            &mut ctx, &mut fb, &dynamic_graph.expressions[0]).unwrap();
        let SimdValue::Int { value, ty } = dynamic else {
            panic!("dynamic offsetof result is not an integer");
        };
        assert_eq!(ty.bits, 64);
        assert_eq!(fb.func.dfg.value_type(value), types::I64);
    }
}

#[cfg(test)]
mod audit_vector_builtin_oracle_tests {
    use std::process::Command;

    #[test]
    fn gcc_execution_oracle_covers_retained_vector_builtins() {
        let dir = std::env::temp_dir().join(format!(
            "edg-vector-builtins-{}-{:?}",
            std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("vector_builtins.c");
        std::fs::write(&source, r#"
typedef int v4si __attribute__((vector_size(16)));
typedef unsigned v4ui __attribute__((vector_size(16)));
typedef float v4sf __attribute__((vector_size(16)));
typedef long v2di __attribute__((vector_size(16)));
typedef unsigned long v2dui __attribute__((vector_size(16)));
typedef double v2df __attribute__((vector_size(16)));
v4si sh2(v4si a, v4si m) { return __builtin_shuffle(a, m); }
v4sf sh2f(v4sf a, v4ui m) { return __builtin_shuffle(a, m); }
v4si sh3(v4si a, v4si b, v4si m) { return __builtin_shuffle(a, b, m); }
v4sf sh3f(v4sf a, v4sf b, v4ui m) { return __builtin_shuffle(a, b, m); }
v4si sv(v4si a, v4si b) { return __builtin_shufflevector(a, b, 3, 4, 0, 7); }
v2di sv2(v2di a, v2di b) { return __builtin_shufflevector(a, b, 1, 2); }
#ifdef BASELINE_GCC
v4si svm(v4si a, v4ui m) { return __builtin_shuffle(a, m); }
#else
v4si svm(v4si a, v4ui m) { return __builtin_shufflevector(a, m); }
#endif
v4sf cvif(v4si a) { return __builtin_convertvector(a, v4sf); }
v4si cvfi(v4sf a) { return __builtin_convertvector(a, v4si); }
v4sf cvuf(v4ui a) { return __builtin_convertvector(a, v4sf); }
v4ui cvfu(v4sf a) { return __builtin_convertvector(a, v4ui); }
v2df cvld(v2di a) { return __builtin_convertvector(a, v2df); }
v2di cvdl(v2df a) { return __builtin_convertvector(a, v2di); }
v2df cvud(v2dui a) { return __builtin_convertvector(a, v2df); }
v2dui cvdu(v2df a) { return __builtin_convertvector(a, v2dui); }
"#).unwrap();
        let driver = dir.join("driver.c");
        std::fs::write(&driver, r#"
#include <stdio.h>
typedef int v4si __attribute__((vector_size(16)));
typedef unsigned v4ui __attribute__((vector_size(16)));
typedef float v4sf __attribute__((vector_size(16)));
typedef long v2di __attribute__((vector_size(16)));
typedef unsigned long v2dui __attribute__((vector_size(16)));
typedef double v2df __attribute__((vector_size(16)));
extern v4si sh2(v4si, v4si); extern v4sf sh2f(v4sf, v4ui);
extern v4si sh3(v4si, v4si, v4si); extern v4sf sh3f(v4sf, v4sf, v4ui);
extern v4si sv(v4si, v4si); extern v2di sv2(v2di, v2di);
extern v4si svm(v4si, v4ui);
extern v4sf cvif(v4si); extern v4si cvfi(v4sf);
extern v4sf cvuf(v4ui); extern v4ui cvfu(v4sf);
extern v2df cvld(v2di); extern v2di cvdl(v2df);
extern v2df cvud(v2dui); extern v2dui cvdu(v2df);
static void pi(const char *n, v4si v) {
    printf("%s %d %d %d %d\n", n, v[0], v[1], v[2], v[3]);
}
static void pui(const char *n, v4ui v) {
    printf("%s %u %u %u %u\n", n, v[0], v[1], v[2], v[3]);
}
static void pf(const char *n, v4sf v) {
    printf("%s %a %a %a %a\n", n, v[0], v[1], v[2], v[3]);
}
static void pl(const char *n, v2di v) { printf("%s %ld %ld\n", n, v[0], v[1]); }
static void pul(const char *n, v2dui v) { printf("%s %lu %lu\n", n, v[0], v[1]); }
static void pd(const char *n, v2df v) { printf("%s %a %a\n", n, v[0], v[1]); }
int main(void) {
    v4si a = {10,20,30,40}, b = {100,200,300,400};
    v4si m0 = {-1,4,5,7}, m1 = {100,12,8,3}, m2 = {0,1,2,3}, m3 = {4,5,6,7};
    v4ui um = {3,100,4,1};
    v4sf fa = {1.5f,2.5f,3.5f,4.5f}, fb = {2.5f,3.5f,4.5f,5.5f};
    v4si masks[4] = {m0, m1, m2, m3};
    for (int i = 0; i < 4; i++) {
        pi("sh2", sh2(a, masks[i]));
        pi("sh3", sh3(a, b, masks[i]));
        pi("sh3r", sh3(a, b, masks[3 - i]));
    }
    pf("sh2f", sh2f(fa, um));
    pf("sh3f", sh3f(fa, fb, um));
    pi("sv", sv(a, b));
    v2di da = {11,22}, db = {33,44};
    pl("sv2", sv2(da, db));
    pi("svm", svm(a, um));
    v4si ia = {-7,0,42,100000};
    pf("cvif", cvif(ia));
    v4sf fv = {-3.75f,0.25f,7.0f,1000.0f};
    pi("cvfi", cvfi(fv));
    v4ui ua = {7u,1000u,3000000u,4000000000u};
    pf("cvuf", cvuf(ua));
    v4sf ufv = {0.0f,7.0f,1000.0f,3000000.0f};
    pui("cvfu", cvfu(ufv));
    v2di ld = {-9007199254740992L,9007199254740992L};
    pd("cvld", cvld(ld));
    v2df dv = {-3.0,9007199254740992.0};
    pl("cvdl", cvdl(dv));
    v2dui lu = {0ul,18446744073709549568ul};
    pd("cvud", cvud(lu));
    v2df dv2 = {0.0,18446744073709549568.0};
    pul("cvdu", cvdu(dv2));
    return 0;
}
"#).unwrap();
        let compiled = crate::compile(&[
            "edgcpfe", "--gcc", "--c11", "--no_strict_gnu",
            "--gnu_version", "150300", source.to_str().unwrap(),
        ]).expect("EDG snapshot for vector builtins");
        assert_eq!(compiled.status, 0);
        let object = crate::codegen::emit_edg_object(&compiled.il)
            .expect("retained vector builtins must lower through SIMD CFG");
        let object_path = dir.join("vector_builtins.o");
        std::fs::write(&object_path, object).unwrap();
        let gcc_program = dir.join("gcc_vector_builtins");
        let edg_program = dir.join("edg_vector_builtins");
        let gcc = Command::new("gcc")
            .args(["-std=gnu11", "-O2", "-DBASELINE_GCC"])
            .arg(&source).arg(&driver).arg("-o").arg(&gcc_program)
            .output().unwrap();
        assert!(gcc.status.success(), "GCC baseline build failed: {}",
            String::from_utf8_lossy(&gcc.stderr));
        let link = Command::new("gcc")
            .args(["-std=gnu11", "-O2"])
            .arg(&object_path).arg(&driver).arg("-o").arg(&edg_program)
            .output().unwrap();
        assert!(link.status.success(), "generated object link failed: {}",
            String::from_utf8_lossy(&link.stderr));
        let baseline = Command::new(&gcc_program).output().unwrap();
        assert!(baseline.status.success());
        let generated = Command::new(&edg_program).output().unwrap();
        assert!(generated.status.success());
        assert!(!baseline.stdout.is_empty());
        assert_eq!(baseline.stdout, generated.stdout,
            "vector builtin GCC differential mismatch");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gcc_execution_oracle_covers_retained_offsetof_with_vector_types() {
        let dir = std::env::temp_dir().join(format!(
            "edg-vector-offsetof-{}-{:?}",
            std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("offsetof_vector.c");
        std::fs::write(&source, r#"
typedef int v4si __attribute__((vector_size(16)));
struct OfVec { char pad; long x; v4si v; int arr[3]; };
struct OfNested { int a; struct OfVec inner; v4si tail[2]; };
struct OfUnion { char pad; union OfU { long l; v4si v; } u; long tail; };
struct OfComplex { char pad; double _Complex z; };
long of_vec_field(void) { return (long)__builtin_offsetof(struct OfVec, v); }
long of_arr_field(void) { return (long)__builtin_offsetof(struct OfVec, arr); }
long of_arr_index(int i) { return (long)__builtin_offsetof(struct OfVec, arr[i]); }
long of_arr_const(void) { return (long)__builtin_offsetof(struct OfVec, arr[2]); }
long of_nested(void) { return (long)__builtin_offsetof(struct OfNested, inner.v); }
long of_tail_index(int i) { return (long)__builtin_offsetof(struct OfNested, tail[i]); }
long of_union_tail(void) { return (long)__builtin_offsetof(struct OfUnion, tail); }
long of_union_member(void) { return (long)__builtin_offsetof(struct OfUnion, u.v); }
long of_complex_field(void) { return (long)__builtin_offsetof(struct OfComplex, z); }
"#).unwrap();
        let driver = dir.join("driver.c");
        std::fs::write(&driver, r#"
#include <stdio.h>
extern long of_vec_field(void);
extern long of_arr_field(void);
extern long of_arr_index(int);
extern long of_arr_const(void);
extern long of_nested(void);
extern long of_tail_index(int);
extern long of_union_tail(void);
extern long of_union_member(void);
extern long of_complex_field(void);
int main(void) {
    printf("vec=%ld arr=%ld arr2=%ld nested=%ld union_tail=%ld union_v=%ld complex=%ld\n",
           of_vec_field(), of_arr_field(), of_arr_const(), of_nested(),
           of_union_tail(), of_union_member(), of_complex_field());
    for (int i = 0; i < 4; i++)
        printf("arr[%d]=%ld tail[%d]=%ld\n", i, of_arr_index(i),
               i, of_tail_index(i));
    return 0;
}
"#).unwrap();
        let compiled = crate::compile(&[
            "edgcpfe", "--gcc", "--c11", "--no_strict_gnu",
            "--gnu_version", "150300", source.to_str().unwrap(),
        ]).expect("EDG snapshot for vector offsetof");
        assert_eq!(compiled.status, 0);
        let object = crate::codegen::emit_edg_object(&compiled.il)
            .expect("offsetof must lower through SIMD CFG");
        let object_path = dir.join("offsetof_vector.o");
        std::fs::write(&object_path, object).unwrap();
        let gcc_program = dir.join("gcc_offsetof_vector");
        let edg_program = dir.join("edg_offsetof_vector");
        let gcc = Command::new("gcc")
            .args(["-std=gnu11", "-O2"])
            .arg(&source).arg(&driver).arg("-o").arg(&gcc_program)
            .output().unwrap();
        assert!(gcc.status.success(), "GCC baseline build failed: {}",
            String::from_utf8_lossy(&gcc.stderr));
        let link = Command::new("gcc")
            .args(["-std=gnu11", "-O2"])
            .arg(&object_path).arg(&driver).arg("-o").arg(&edg_program)
            .output().unwrap();
        assert!(link.status.success(), "generated object link failed: {}",
            String::from_utf8_lossy(&link.stderr));
        let baseline = Command::new(&gcc_program).output().unwrap();
        assert!(baseline.status.success());
        let generated = Command::new(&edg_program).output().unwrap();
        assert!(generated.status.success());
        assert!(!baseline.stdout.is_empty());
        assert_eq!(baseline.stdout, generated.stdout,
            "vector offsetof GCC differential mismatch");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
