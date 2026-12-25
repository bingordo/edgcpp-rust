//! EDG structured statements -> Cranelift CFG with typed C integer SSA locals.
// Shared defensive resource policy; these are not language or ABI limits.
use crate::limits::{
    native_object_size_fits,
    bounded_array_bytes,
};

fn valid_aggregate_image_len(size: usize) -> bool {
    size > 0 && u32::try_from(size).is_ok()
}

fn valid_zero_aggregate_bytes(size: u64) -> bool {
    size > 0 && u32::try_from(size).is_ok()
}

use super::*;
use std::collections::{HashSet,HashMap};
use std::cell::Cell;
use cranelift_codegen::ir::{Block,StackSlot,StackSlotData,StackSlotKind,MemFlags};
use cranelift_frontend::Variable;

mod atomic_builtin;

/// Source-owned statement-expression body. Evaluating it runs the complete
/// structured CFG and then evaluates the final scalar value in the resulting
/// block. The inner type stays private to the CFG lowering module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockBody {
    statements: Vec<Stmt>,
    result: Expr,
    locals: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stmt {
    Store(usize, Expr),
    /// EDG-confirmed complete zero initialization of a fixed-size aggregate.
    ZeroAggregate(usize, u32),
    /// Complete native byte image of a constant local aggregate.
    InitializeAggregate(usize, Vec<u8>),
    Eval(Expr),
    Return(Expr),
    /// Return a native 9-16-byte INTEGER aggregate in RAX/RDX. The argument
    /// evaluates to the address of an existing C object, not its first word.
    ReturnAggregate(u8, Expr),
    ReturnVoid,
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    While(Expr, Vec<Stmt>),
    /// Condition is checked before the body; increment runs after the body.
    For { init: Vec<Stmt>, condition: Option<Expr>, increment: Vec<Stmt>, body: Vec<Stmt> },
    /// Test is at the bottom, so the body runs at least once.
    DoWhile(Vec<Stmt>, Expr),
    Break,
    Continue,
    /// User-visible C goto label, addressed by the owned EDG symbol identity.
    Goto(crate::SymbolId),
    /// A destination in the current function, not a separate frontend CFG.
    Label(crate::SymbolId),
    /// Integer-switch arms use EDG's original C case constants.
    Switch(Expr,Vec<Stmt>,CAbiInt),
    Case(Option<(i64,i64)>),
    BreakSwitch,
}
struct Routine {
    name: String, parameters: usize, locals: usize, body: Vec<Stmt>,
    /// None on existing standalone unit-test routines (signed-i64 ABI).
    abi: Option<CAbi>,
    /// None only for legacy signed-i64 unit-test routines.
    local_types: Option<Vec<CAbiInt>>,
    /// Exact storage sizes for address-taken locals and local arrays.
    local_storage: Option<Vec<u32>>,
    /// Cranelift stack-slot alignment shifts, one per local/parameter.
    local_alignments: Option<Vec<u8>>,
    /// Qualified function parameters have automatic C storage semantics.
    parameter_accesses: Vec<MemoryAccess>,
}
fn invalid(msg: impl Into<String>) -> CodegenError { CodegenError::InvalidFunction(msg.into()) }

/// Preserve source slot order while indexing native symbol identities once.
/// The first slot for a duplicate identity matches the previous slice search.
struct SymbolSlots<T> {
    ordered:Vec<T>,
    by_symbol:HashMap<crate::SymbolId,usize>,
}
impl<T> SymbolSlots<T> {
    fn new(ordered:Vec<T>,symbol:impl Fn(&T)->crate::SymbolId)->Self {
        let mut by_symbol=HashMap::with_capacity(ordered.len());
        for (index,value) in ordered.iter().enumerate() {
            by_symbol.entry(symbol(value)).or_insert(index);
        }
        Self {ordered,by_symbol}
    }
    fn slot(&self,symbol:crate::SymbolId)->Option<usize> {
        self.by_symbol.get(&symbol).copied()
    }
}
impl<T> std::ops::Deref for SymbolSlots<T> {
    type Target=[T];
    fn deref(&self)->&Self::Target {&self.ordered}
}

/// Allow compiler-generated scalar locals only in the *specific* lowered
/// EDG VLA runtime path, where the source frontend has already inserted
/// allocation and deallocation calls. Do not reinterpret arbitrary C++
/// compiler temporaries as scalar values.
fn has_lowered_vla_runtime(il:&Il,routine:crate::SymbolId) -> bool {
    let Some(function)=il.routine_identities.iter()
        .find(|r|r.routine==routine).map(|r|r.function.as_str()) else {return false;};
    let mut alloc=false;
    let mut dealloc=false;
    for expr in &il.expressions {
        if expr.function!=function {continue;}
        match expr.reference.as_deref() {
            Some("__vla_alloc") => alloc=true,
            Some("__vla_dealloc") => dealloc=true,
            _=>{},
        }
    }
    alloc && dealloc
}
// A compilation-local cache of successful immutable source validations.
// Errors are not cached: diagnostics still refer to the actual use site.
fn cached_cfg_value<K:Copy+Eq+std::hash::Hash,V:Copy>(
    cache:&std::cell::RefCell<HashMap<K,V>>,key:K,
    validate:impl FnOnce()->Result<V,CodegenError>,
)->Result<V,CodegenError> {
    if let Some(value)=cache.borrow().get(&key).copied() {return Ok(value);}
    let value=validate()?;
    cache.borrow_mut().insert(key,value);
    Ok(value)
}
struct LoweringCatalog<'a> {
    calls:&'a HashMap<crate::SymbolId,CallDeclaration>,
    integer_types:std::cell::RefCell<HashMap<crate::TypeId,CAbiInt>>,
    canonical_types:std::cell::RefCell<HashMap<crate::TypeId,crate::TypeId>>,
    accesses:std::cell::RefCell<HashMap<crate::TypeId,MemoryAccess>>,
    parameter_accesses:std::cell::RefCell<HashMap<crate::SymbolId,MemoryAccess>>,
    global_types:std::cell::RefCell<HashMap<crate::SymbolId,Option<CAbiInt>>>,
    global_scalars:std::cell::RefCell<HashMap<crate::SymbolId,CAbiInt>>,
    record_sizes:std::cell::RefCell<HashMap<crate::TypeId,Option<u32>>>,
    /// Owner + path + native kind -> unique statement-owned variant. A
    /// duplicate metadata record maps to None and is rejected on use.
    statement_variants:HashMap<(&'a str,&'a str,&'a str,u32),Option<&'a crate::NativeExpressionVariant>>,
    parameter_symbols:HashSet<crate::SymbolId>,
}
impl<'a> LoweringCatalog<'a> {
    fn new(il:&'a Il,calls:&'a HashMap<crate::SymbolId,CallDeclaration>)->Self {
        let mut statement_variants=HashMap::with_capacity(il.native_expression_variants.len());
        for variant in &il.native_expression_variants {
            if let crate::NativeExpressionOwner::Statement{function,statement_path}=&variant.owner {
                let key=(function.as_str(),statement_path.as_str(),variant.path.as_str(),
                         variant.expression_kind);
                statement_variants.entry(key)
                    .and_modify(|slot| *slot=None)
                    .or_insert(Some(variant));
            }
        }
        Self {calls,integer_types:Default::default(),canonical_types:Default::default(),
            accesses:Default::default(),parameter_accesses:Default::default(),
            global_types:Default::default(),global_scalars:Default::default(),
            record_sizes:Default::default(),
            statement_variants,
            parameter_symbols:il.function_parameters.iter().map(|p|p.symbol).collect()}
    }
    fn statement_variant(&self,node:&crate::graph::ExpressionNode)
        ->Result<Option<&'a crate::NativeExpressionVariant>,CodegenError> {
        let key=(node.data.function.as_str(),node.data.statement_path.as_str(),
                 node.data.path.as_str(),node.data.kind);
        match self.statement_variants.get(&key) {
            Some(Some(variant))=>Ok(Some(*variant)),
            Some(None)=>Err(invalid("duplicate native expression variant metadata")),
            None=>Ok(None),
        }
    }
    fn integer_expression(&self,il:&Il,graph:&Graph,id:ExpressionId)->Result<CAbiInt,CodegenError> {
        let Some(ty)=graph.expression(id).and_then(|n|n.data.type_id) else {
            return integer_expression_type(il,graph,id);
        };
        cached_cfg_value(&self.integer_types,ty,||integer_expression_type(il,graph,id))
    }
    fn canonical(&self,il:&Il,ty:crate::TypeId)->Result<crate::TypeId,CodegenError> {
        cached_cfg_value(&self.canonical_types,ty,||canonical_abi_type(il,ty))
    }
    fn access(&self,il:&Il,ty:crate::TypeId)->Result<MemoryAccess,CodegenError> {
        cached_cfg_value(&self.accesses,ty,||scalar_memory_access(il,ty))
    }
    fn parameter_access(&self,il:&Il,symbol:crate::SymbolId)->Result<MemoryAccess,CodegenError> {
        cached_cfg_value(&self.parameter_accesses,symbol,||parameter_memory_access(il,symbol))
    }
    fn global_type(&self,il:&Il,symbol:crate::SymbolId)->Result<Option<CAbiInt>,CodegenError> {
        cached_cfg_value(&self.global_types,symbol,||global_value_type(il,symbol).map(|(_,ty)|ty))
    }
    fn global_scalar(&self,il:&Il,symbol:crate::SymbolId)->Result<CAbiInt,CodegenError> {
        cached_cfg_value(&self.global_scalars,symbol,||scalar_global(il,symbol).map(|(_,ty)|ty))
    }
    /// Native complete-object width of a C struct/union value. Only successful
    /// layout/copy validation is cached; malformed types remain errors.
    fn record_size(&self,il:&Il,ty:crate::TypeId)->Result<Option<u32>,CodegenError> {
        let canonical=self.canonical(il,ty)?;
        let def=il.types.iter().find(|t|t.id==canonical)
            .ok_or_else(||invalid("missing aggregate value type"))?;
        if !matches!(semantic(4,def.kind),7|9) {
            self.record_sizes.borrow_mut().insert(canonical,None);
            return Ok(None);
        }
        // Check the original wrapper chain on every use; a cached canonical
        // struct must not hide a volatile/atomic/const or reference alias.
        check_plain_storage_type(il,ty)?;
        if let Some(value)=self.record_sizes.borrow().get(&canonical).copied() {
            return Ok(value);
        }
        let value=Some(checked_aggregate_copy_size(il,canonical)?);
        self.record_sizes.borrow_mut().insert(canonical,value);
        Ok(value)
    }
}
impl std::ops::Deref for LoweringCatalog<'_> {
    type Target=HashMap<crate::SymbolId,CallDeclaration>;
    fn deref(&self)->&Self::Target {self.calls}
}
/// CFG-only scalar local validation. Ordinary C++ generated temporaries
/// still need explicit lifetime and value-category handling.
/// Reject scalar widths the Cranelift reference backend cannot represent.
fn checked_integer_abi(info:&crate::CIntegerType) -> Result<CAbiInt,CodegenError> {
    if !matches!(info.bits,8|16|32|64) {
        return Err(invalid(format!("unsupported C scalar integer width {}",info.bits)));
    }
    Ok(CAbiInt {bits:info.bits,signed:info.signed,is_bool:info.is_bool})
}
fn cfg_local_type(il: &Il, local: &crate::LocalVariable) -> Result<CAbiInt, CodegenError> {
    // Only generated locals need the VLA runtime witness. Ordinary source
    // locals must not scan the complete module expression table.
    let lowered_vla=local.compiler_generated && has_lowered_vla_runtime(il,local.routine);
    if local.cleanup.is_some() {
        return Err(invalid("GNU cleanup attribute on automatic local unsupported"));
    }
    if local.static_storage || local.structured_binding || local.handler_parameter ||
        (local.compiler_generated && !lowered_vla) {
        return Err(invalid(format!(
            "unsupported local storage for {} (routine={}, static={}, generated={}, structured={}, handler={}, vla_helpers={})",
            local.symbol.0,local.routine.0,local.static_storage,
            local.compiler_generated,local.structured_binding,
            local.handler_parameter,lowered_vla)));
    }
    // Scalar qualifiers hidden by typedefs are authoritative: volatile and
    // C11 atomic automatic locals must live in addressable storage, never SSA.
    let access=scalar_memory_access(il,local.ty)?;
    let ty = canonical_abi_type(il, local.ty)?;
    if access!=MemoryAccess::Ordinary {
        let kind=il.types.iter().find(|t|t.id==ty)
            .map(|t|semantic(4,t.kind))
            .ok_or_else(||invalid("qualified local has no canonical type"))?;
        let bytes=byte_size(il,local.ty)?;
        let align=storage_alignment(il,local.ty)?;
        if kind!=1 || !matches!(bytes,1|2|4|8) || align<bytes {
            return Err(invalid("qualified automatic local needs naturally aligned integer scalar"));
        }
    }
    // Lowered VLA helpers introduce integer dimension temporaries and pointer
    // storage. Compiler-generated aggregates are never accepted here.
    if local.compiler_generated && !il.types.iter().any(|d| d.id == ty &&
        matches!(semantic(4,d.kind),1|5)) {
        return Err(invalid("unsupported generated VLA temporary type"));
    }
    if il.types.iter().any(|d| d.id == ty && matches!(semantic(4,d.kind),5|6|7|9)) {
        // Records are stack-addressed aggregates, never scalar SSA values.
        // Keep the placeholder ABI type solely for local slot bookkeeping.
        if il.types.iter().any(|d| d.id == ty && matches!(semantic(4,d.kind),7|9)) {
            byte_size(il,ty)?;
        }
        return Ok(CAbiInt { bits:64, signed:false, is_bool:false });
    }
    let info = il.c_integer_types.iter().find(|t| t.id == ty)
        .ok_or_else(|| invalid(format!("local {} has unsupported scalar type",local.symbol.0)))?;
    checked_integer_abi(info)
}
/// The ABI erases top-level parameter qualifiers, but their automatic
/// object reads/writes must still obey the source declaration.
fn parameter_memory_access(
    il:&Il,symbol:crate::SymbolId,
) -> Result<MemoryAccess,CodegenError> {
    let arg=il.function_parameters.iter().find(|p|p.symbol==symbol)
        .ok_or_else(||invalid("function parameter missing native declaration type"))?;
    let access=scalar_memory_access(il,arg.ty)?;
    if access!=MemoryAccess::Ordinary {
        let base=canonical_abi_type(il,arg.ty)?;
        let kind=il.types.iter().find(|t|t.id==base)
            .map(|t|semantic(4,t.kind))
            .ok_or_else(||invalid("missing qualified parameter type"))?;
        let bytes=byte_size(il,arg.ty)?;
        let alignment=storage_alignment(il,arg.ty)?;
        if kind!=1 || !matches!(bytes,1|2|4|8) || alignment<bytes {
            return Err(invalid("qualified formal requires naturally aligned integer scalar"));
        }
    }
    Ok(access)
}
fn cfg_checked_local(
    il: &Il, locals:&SymbolSlots<&crate::LocalVariable>, symbol: crate::SymbolId,
) -> Result<usize, CodegenError> {
    let index = locals.slot(symbol)
        .ok_or_else(|| invalid(format!("unsupported/nonlocal variable {}",symbol.0)))?;
    cfg_local_type(il, locals[index])?;
    Ok(index)
}
pub(super) fn normalize_c_value(
    fb: &mut FunctionBuilder<'_>, value: cranelift_codegen::ir::Value, ty: CAbiInt,
) -> cranelift_codegen::ir::Value {
    if ty.is_bool {
        // A C _Bool/C++ bool stores 0 or 1, not arbitrary nonzero bytes.
        let condition = fb.ins().icmp_imm(IntCC::NotEqual, value, 0);
        let one = fb.ins().iconst(types::I64, 1);
        let zero = fb.ins().iconst(types::I64, 0);
        return fb.ins().select(condition, one, zero);
    }
    if ty.bits == 64 { return value; }
    let small = fb.ins().ireduce(ty.cranelift(), value);
    if ty.signed { fb.ins().sextend(types::I64, small) }
    else { fb.ins().uextend(types::I64, small) }
}

fn is_gnu_child(graph:&Graph,id:crate::graph::StatementId,parent:&str) -> bool {
    graph.statement(id).is_some_and(|n|n.data.path.starts_with(
        &format!("{parent}.gnu")))
}

fn required_expression_variant<'a>(
    catalog:&LoweringCatalog<'a>, node:&crate::graph::ExpressionNode,
) -> Result<&'a crate::NativeExpressionVariant,CodegenError> {
    catalog.statement_variant(node)?.ok_or_else(||invalid(format!(
        "missing native expression variant metadata at {}:{}:{}",
        node.data.function,node.data.statement_path,node.data.path)))
}

/// Select an authoritative generic/choose operand. Unselected operands are
/// never lowered or evaluated; only their declared scalar types are checked
/// for completeness.
fn selected_choice_operand(
    graph:&Graph, id:ExpressionId, il:&Il, catalog:&LoweringCatalog<'_>,
) -> Result<ExpressionId,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing choice expression"))?;
    let kind=semantic(2,node.data.kind);
    if !matches!(kind,12|13) {
        return Err(invalid("expression is not a selected generic/choose"));
    }
    let variant=required_expression_variant(catalog,node)?;
    let index=match (kind,&variant.payload) {
        (13,crate::NativeExpressionPayload::BuiltinChooseFirst(first))=>{
            if node.operands.len()!=3 {
                return Err(invalid("builtin choose requires exactly three operands"));
            }
            if *first {1} else {2}
        }
        (12,crate::NativeExpressionPayload::GenericSelectedOperand(ordinal))=>{
            let index=usize::try_from(*ordinal)
                .map_err(|_|invalid("generic selected operand ordinal overflow"))?;
            if index==0 || index>=node.operands.len() {
                return Err(invalid("generic selected operand index out of range"));
            }
            index
        }
        _=>return Err(invalid("choice expression has wrong native variant payload")),
    };
    let selected=node.operands[index];
    for &child in &node.operands {
        let child_node=graph.expression(child)
            .ok_or_else(||invalid("choice expression operand missing"))?;
        if semantic(2,child_node.data.kind)==10 {continue;} // typed operand metadata
        let ty=expression_type_id(graph,child)?;
        catalog.canonical(il,ty)?;
    }
    let selected_node=graph.expression(selected)
        .ok_or_else(||invalid("selected choice operand missing"))?;
    if semantic(2,selected_node.data.kind)==10 {
        return Err(invalid("selected choice operand cannot be a type operand"));
    }
    let selected_ty=catalog.canonical(il,expression_type_id(graph,selected)?)?;
    let expected_ty=catalog.canonical(il,expression_type_id(graph,id)?)?;
    if selected_ty!=expected_ty {
        return Err(invalid("selected choice operand type disagrees with expression type"));
    }
    Ok(selected)
}

/// Exact Clang `__datasizeof`-style data extent for a complete native C type.
/// Only top-level records have tail padding to remove; nested field extents
/// retain the field type's complete size, as required by the object model.
fn data_size(il:&Il,ty:crate::TypeId)->Result<u64,CodegenError> {
    let root=canonical_abi_type(il,ty)?;
    let def=il.types.iter().find(|t|t.id==root)
        .ok_or_else(||invalid("missing data-size type"))?;
    if !matches!(semantic(4,def.kind),7|9) {
        return byte_size(il,root);
    }
    validated_layout_sizes(il,root)?;
    let mut fields:Vec<_>=il.record_fields.iter().filter(|f|f.owner==root).collect();
    fields.sort_by_key(|f|f.position);
    if fields.is_empty() {
        return Err(invalid("record data size has no native fields"));
    }
    let mut max_bits:u128=0;
    for field in fields {
        let end=match field.bit_width {
            0=>{
                let width=byte_size(il,field.ty)?;
                u128::from(field.byte_offset).checked_mul(8)
                    .and_then(|base|u128::from(width).checked_mul(8)
                        .and_then(|bits|base.checked_add(bits)))
                    .ok_or_else(||invalid("record field data end overflows"))?
            }
            width=>{
                let base=u128::from(field.byte_offset).checked_mul(8)
                    .and_then(|base|base.checked_add(u128::from(field.bit_offset)))
                    .ok_or_else(||invalid("bitfield data start overflows"))?;
                base.checked_add(u128::from(width))
                    .ok_or_else(||invalid("bitfield data end overflows"))?
            }
        };
        max_bits=max_bits.max(end);
    }
    let bytes=max_bits.div_ceil(8);
    u64::try_from(bytes).map_err(|_|invalid("record data size exceeds u64"))
}

fn lower_size_like_expression(
    graph:&Graph,id:ExpressionId,il:&Il,catalog:&LoweringCatalog<'_>,
)->Result<Expr,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing size expression"))?;
    let kind=semantic(2,node.data.kind);
    let variant=required_expression_variant(catalog,node)?;
    let crate::NativeExpressionPayload::SizeOrAlignmentType(type_operand)=&variant.payload else {
        return Err(invalid("size/alignment expression has wrong native variant payload"));
    };
    let ty=match *type_operand {
        Some(ty)=>{
            if !node.operands.is_empty() {
                return Err(invalid("type-operand size/alignment cannot have expression operands"));
            }
            ty
        }
        None=>{
            if node.operands.len()!=1 {
                return Err(invalid("expression size/alignment requires exactly one operand"));
            }
            let operand=node.operands[0];
            let operand_node=graph.expression(operand)
                .ok_or_else(||invalid("size/alignment operand missing"))?;
            if semantic(2,operand_node.data.kind)==10 {
                return Err(invalid("type operand must be encoded in sizeof metadata"));
            }
            expression_type_id(graph,operand)?
        }
    };
    let result=catalog.integer_expression(il,graph,id)?;
    if result.bits!=64 || result.is_bool {
        return Err(invalid("size/alignment result must be a 64-bit size_t scalar"));
    }
    let value=match kind {
        7=>byte_size(il,ty)?,
        8=>data_size(il,ty)?,
        9=>storage_alignment(il,ty)?,
        _=>return Err(invalid("not a size/alignment expression")),
    };
    let value=i64::try_from(value)
        .map_err(|_|invalid("size/alignment value exceeds signed 64-bit carrier"))?;
    Ok(Expr::Constant(value))
}

fn lower_temp_init_expression(
    graph:&Graph,id:ExpressionId,params:&SymbolSlots<crate::SymbolId>,
    locals:&SymbolSlots<&crate::LocalVariable>,il:&Il,catalog:&LoweringCatalog<'_>,
)->Result<Expr,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing temp_init expression"))?;
    let variant=required_expression_variant(catalog,node)?;
    let crate::NativeExpressionPayload::DynamicInitializer{kind,flags}=&variant.payload else {
        return Err(invalid("temporary/initializer has wrong native variant payload"));
    };
    if semantic(5,*kind)!=3 {
        return Err(invalid("native temporary initializer kind is not a scalar expression"));
    }
    // Accept an ordinary expression-initialized temporary/compound literal.
    // Static storage, partial initialization, destructors and lifetime-bearing
    // entries require executable lifetime lowering and must fail closed.
    if *flags & !2 !=0 {
        return Err(invalid("native temporary has unsupported storage/lifetime flags"));
    }
    if node.operands.len()!=1 {
        return Err(invalid("native temporary requires exactly one initializer expression"));
    }
    let child=node.operands[0];
    let child_node=graph.expression(child)
        .ok_or_else(||invalid("native temporary initializer expression missing"))?;
    if semantic(2,child_node.data.kind)==10 {
        return Err(invalid("native temporary initializer cannot be a type operand"));
    }
    let expected=catalog.canonical(il,expression_type_id(graph,id)?)?;
    let actual=catalog.canonical(il,expression_type_id(graph,child)?)?;
    if expected!=actual {
        return Err(invalid("native temporary initializer type disagrees with temporary type"));
    }
    lower_c_expression(graph,child,params,locals,il,catalog)
}

/// Validate one GNU statement-expression block and lower its complete source
/// CFG. The final result statement must be unique, last and scalar.
fn lower_gnu_block(
    graph:&Graph, id:crate::graph::StatementId, expected_type:crate::TypeId,
    params:&SymbolSlots<crate::SymbolId>, locals:&SymbolSlots<&crate::LocalVariable>,
    il:&Il, catalog:&LoweringCatalog<'_>,
) -> Result<Expr,CodegenError> {
    let root=graph.statement(id).ok_or_else(||invalid("missing GNU block"))?;
    if semantic(1,root.data.kind)!=2 {
        return Err(invalid("GNU expression does not own a statement block"));
    }
    let prefix=format!("{}.",root.data.path);
    for identity in &il.native_dynamic_init_identities {
        if identity.context!=1 ||
           !identity.path.as_deref().is_some_and(|p|p==root.data.path ||
               p.starts_with(&prefix)) {
            continue;
        }
        if identity.flags != 0 {
            return Err(invalid("GNU block contains nontrivial object lifetime/destructor"));
        }
    }
    for lifetime in &il.initialization_lifetimes {
        if lifetime.function==root.data.function &&
           (lifetime.statement_path==root.data.path ||
            lifetime.statement_path.starts_with(&prefix)) &&
           (lifetime.lifetime.is_some() || lifetime.destructor.is_some()) {
            return Err(invalid("GNU block contains nontrivial initialization lifetime"));
        }
    }
    if let Some(routine)=graph.routine_for_function(&root.data.function) {
        if il.lifetime_destructions.iter().any(|d|d.routine==routine) {
            return Err(invalid("GNU block routine has nontrivial destruction lifetime"));
        }
    }
    let mut body=Vec::new();
    let mut result:Option<Expr>=None;
    // EDG may append synthetic .gnu descendants after the result statement.
    // Only semantic children count when enforcing the final-value position.
    let semantic_children:Vec<_>=root.children.iter().copied()
        .filter(|&child|!is_gnu_child(graph,child,&root.data.path)).collect();
    if semantic_children.is_empty() {
        return Err(invalid("GNU statement-expression has no result statement"));
    }
    for (position,&child) in semantic_children.iter().enumerate() {
        let node=graph.statement(child).ok_or_else(||invalid("missing GNU statement"))?;
        if semantic(1,node.data.kind)==12 {
            if result.is_some() {
                return Err(invalid("multiple GNU statement-expression result statements"));
            }
            if position+1!=semantic_children.len() {
                return Err(invalid("GNU result is not last statement"));
            }
            if node.children.iter().any(|&c|!is_gnu_child(graph,c,&node.data.path)) {
                return Err(invalid("GNU statement-expression result has nested statements"));
            }
            let expr=node.expression.ok_or_else(||invalid(
                "GNU statement-expression result is not scalar"))?;
            let actual=catalog.canonical(il,expression_type_id(graph,expr)?)?;
            let expected=catalog.canonical(il,expected_type)?;
            if actual!=expected {
                return Err(invalid("GNU result type disagrees with statement-expression type"));
            }
            result=Some(lower_c_expression(graph,expr,params,locals,il,catalog)?);
        } else {
            if result.is_some() {
                return Err(invalid("GNU block statements after result"));
            }
            body.extend(lower(graph,child,params,locals,il,catalog)?);
        }
    }
    let result=result.ok_or_else(||invalid(
        "GNU statement-expression missing final value"))?;
    Ok(Expr::CfgBlock(Box::new(BlockValue::new(BlockBody{
        statements:body,result,locals:locals.len()+params.len(),
    }))))
}
fn lower(
    graph: &Graph, id: crate::graph::StatementId,
    params:&SymbolSlots<crate::SymbolId>, locals:&SymbolSlots<&crate::LocalVariable>, il: &Il, catalog: &LoweringCatalog<'_>
) -> Result<Vec<Stmt>, CodegenError> {
    let node = graph.statement(id).ok_or_else(|| invalid("missing statement"))?;
    let path = &node.data.path;
    let function = &node.data.function;
    let expr = |id| lower_c_expression(graph, id, params, locals, il, catalog);
    match semantic(1, node.data.kind) {
        1 => {
            if node.children.iter().any(|&c|!is_gnu_child(graph,c,path)) {
                return Err(invalid("return with nested statements"));
            }
            if let Some(id) = node.expression {
                if let Some(size)=target::ABI.classify_aggregate(il,expression_type_id(graph,id)?)? {
                    // Graph::from_il already validated the exact call-site
                    // identity and indexed it by ExpressionId. Do not scan all
                    // native calls once for each returned aggregate expression.
                    let direct_call=graph.call_at(id).is_some();
                    if direct_call {
                        // A small aggregate call yields an INTEGER scalar;
                        // a two-eightbyte call yields a temporary object
                        // address after materializing both return registers.
                        let returned=expr(id)?;
                        if size>8 {
                            Ok(vec![Stmt::ReturnAggregate(size,returned)])
                        } else {
                            Ok(vec![Stmt::Return(returned)])
                        }
                    } else {
                        let (_,address)=lower_aggregate_value(
                            graph,id,params,locals,il, catalog)?;
                        if size>8 {
                            Ok(vec![Stmt::ReturnAggregate(size,address)])
                        } else {
                            Ok(vec![Stmt::Return(Expr::PackAggregate(size,Box::new(address)))])
                        }
                    }
                } else {
                    Ok(vec![Stmt::Return(expr(id)?)])
                }
            } else {
                Ok(vec![Stmt::ReturnVoid])
            }
        }
        2 => {
            if node.expression.is_some() { return Err(invalid("block has an expression")); }
            let mut body = Vec::new();
            for &child in &node.children {
                if is_gnu_child(graph,child,path) {continue;}
                body.extend(lower(graph, child, params, locals, il, catalog)?);
            }
            Ok(body)
        }
        3 => {
            let condition = expr(node.expression.ok_or_else(|| invalid("if has no condition"))?)?;
            let mut yes = None;
            let mut no = None;
            for &child in &node.children {
                if is_gnu_child(graph,child,path) {continue;}
                let nested = graph.statement(child).ok_or_else(|| invalid("missing if child"))?;
                if nested.data.path.starts_with(&format!("{path}.then.")) {
                    if yes.replace(child).is_some() { return Err(invalid("duplicate then")); }
                } else if nested.data.path.starts_with(&format!("{path}.else.")) {
                    if no.replace(child).is_some() { return Err(invalid("duplicate else")); }
                } else { return Err(invalid("unknown if child")); }
            }
            let yes = yes.ok_or_else(|| invalid("if has no then branch"))?;
            let yes = lower(graph, yes, params, locals, il, catalog)?;
            let no = match no { Some(id) => lower(graph, id, params, locals, il, catalog)?,
                None => Vec::new() };
            Ok(vec![Stmt::If(condition, yes, no)])
        }
        4 => {
            if node.expression.is_some() ||
               node.children.iter().any(|&c|!is_gnu_child(graph,c,path)) {
                return Err(invalid("executable declaration unsupported"));
            }
            let mut found = false;
            for decl in graph.declarations_at(function, path) {
                found = true;
                if decl.is_vla { return Err(invalid("VLA unsupported")); }
                if locals.slot(decl.symbol).is_some() {
                    cfg_checked_local(il, locals, decl.symbol)?;
                } else {
                    let storage=super::checked_global_storage(il,decl.symbol)?;
                    if !storage.local_static {
                        return Err(invalid("declaration is not a checked local or static object"));
                    }
                }
            }
            if !found { return Err(invalid("non-variable declaration unsupported")); }
            Ok(Vec::new())
        }
        5 => {
            let init = graph.statement_initialization(function, path)
                .ok_or_else(|| invalid("missing local initializer metadata"))?;
            if init.role != 0 ||
               node.children.iter().any(|&c|!is_gnu_child(graph,c,path)) {
                return Err(invalid("unsupported initializer"));
            }
            let init_kind=semantic(5,init.kind);
            if init_kind==0 || matches!(init_kind,5|6|7|8) {
                return Err(invalid("initializer requires unsupported constructor/lifetime lowering"));
            }
            if matches!(init_kind,3|4)!=node.expression.is_some() {
                return Err(invalid("initializer native kind disagrees with expression ownership"));
            }
            let symbol = init.symbol.ok_or_else(|| invalid("initializer has no target"))?;
            let index=cfg_checked_local(il,locals,symbol)?;
            let local_ty=catalog.canonical(il,locals[index].ty)?;
            let local_kind=semantic(4,il.types.iter()
                .find(|t|t.id==local_ty).ok_or_else(||
                    invalid("initializer has no local type definition"))?.kind);
            if matches!(local_kind,6|7|9) {
                let matching=il.statement_aggregate_initializers.iter()
                    .filter(|v|v.function==*function &&
                        v.statement_path==*path && v.symbol==symbol)
                    .collect::<Vec<_>>();
                if matching.len()>1 {
                    return Err(invalid("duplicate native aggregate initializer"));
                }
                if let Some(image)=matching.first() {
                    if catalog.canonical(il,image.ty)?!=local_ty ||
                       image.bytes.len()!=byte_size(il,local_ty)? as usize ||
                       !valid_aggregate_image_len(image.bytes.len()) {
                        return Err(invalid("aggregate native image/type size mismatch"));
                    }
                    return Ok(vec![Stmt::InitializeAggregate(index,image.bytes.clone())]);
                }
                let init_kind=semantic(5,init.kind);
                if matches!(init_kind,2|6) {
                    let target_bytes=byte_size(il,local_ty)?;
                    let target_bytes_u32=u32::try_from(target_bytes)
                        .map_err(|_|invalid("aggregate initializer size is not representable"))?;
                    if let Some((image,relocations))=structured_constant_initializer(
                        il,graph,function,path,local_ty,target_bytes_u32 as usize)? {
                        return emit_structured_aggregate_initializer(
                            index,image,&relocations,params,locals,il,catalog);
                    }
                }
                if matches!(init_kind,3|4) {
                    if !matches!(local_kind,7|9) {
                        return Err(invalid("aggregate expression initializer needs a struct/union target"));
                    }
                    let initializer=node.expression.ok_or_else(||
                        invalid("aggregate expression initializer has no expression"))?;
                    if catalog.canonical(il,expression_type_id(graph,initializer)?)?!=local_ty {
                        return Err(invalid("aggregate initializer expression type mismatch"));
                    }
                    let (bytes,source)=lower_aggregate_value(
                        graph,initializer,params,locals,il,catalog)?;
                    let expected=u32::try_from(byte_size(il,local_ty)?)
                        .map_err(|_|invalid("aggregate initializer size is not representable"))?;
                    if bytes!=expected {
                        return Err(invalid("aggregate initializer expression size mismatch"));
                    }
                    return Ok(vec![Stmt::Eval(Expr::CopyBytes(bytes,
                        Box::new(Expr::AddressLocal(index)),Box::new(source)))]);
                }
                // The scalar initialization path must never write just one
                // word into a larger array/struct. Only the exact native
                // full-object zero-init kind is safe without an initializer
                // tree. Partial/braced constant aggregates remain rejected.
                if init_kind!=1 || node.expression.is_some() {
                    return Err(invalid(format!("{function}:{path}: aggregate initializer requires structured lowering (native kind={}, braced={}, image_present={})", init.kind, init.braced, !matching.is_empty())));
                }
                let bytes=byte_size(il,local_ty)?;
                if !valid_zero_aggregate_bytes(bytes) {
                    return Err(invalid("aggregate zero initializer cannot be represented by a Cranelift stack slot"));
                }
                return Ok(vec![Stmt::ZeroAggregate(index,bytes as u32)]);
            }
            let value = if let Some(id) = node.expression {
                expr(id)?
            } else if let Some(reference) = {
                let matches:Vec<_>=il.statement_routine_initializers.iter()
                    .filter(|v|v.function==*function && v.statement_path==*path)
                    .collect();
                if matches.len()>1 {
                    return Err(invalid("multiple native routine initializers"));
                }
                matches.into_iter().next()
            } {
                if local_kind != 5 {
                    return Err(invalid("routine address initializer on non-pointer local"));
                }
                let target=cached_call_decl(catalog,reference.symbol)?;
                let declared=callable_type_abi(il,local_ty)?;
                if target.abi!=declared {
                    return Err(invalid("function pointer initializer has incompatible ABI"));
                }
                Expr::AddressFunction(reference.symbol)
            } else {
                let scalars: Vec<_> = il.statement_integer_initializers.iter()
                    .filter(|v| v.function == *function && v.statement_path == *path)
                    .collect();
                if scalars.len() != 1 {
                    return Err(invalid(format!(
                        "{function}:{path}: initializer has no supported integer expression or constant")));
                }
                Expr::Constant(scalars[0].value)
            };
            Ok(vec![Stmt::Store(index, value)])
        }
        6 => {
            if node.children.iter().any(|&c|!is_gnu_child(graph,c,path)) {
                return Err(invalid("expression statement has children"));
            }
            let root = node.expression.ok_or_else(|| invalid("missing expression"))?;
            Ok(vec![Stmt::Eval(expr(root)?)])
        }
        7 | 8 => {
            let condition = expr(node.expression.ok_or_else(|| invalid("while has no condition"))?)?;
            let body_children:Vec<_>=node.children.iter().copied()
                .filter(|&child|!is_gnu_child(graph,child,path)).collect();
            if body_children.len()!=1 {return Err(invalid("while body not unique"));}
            let child=body_children[0];
            let body = graph.statement(child).ok_or_else(|| invalid("missing while body"))?;
            if !body.data.path.starts_with(&format!("{path}.body.")) {
                return Err(invalid("unexpected while body"));
            }
            let body = lower(graph, child, params, locals, il, catalog)?;
            Ok(vec![if semantic(1, node.data.kind) == 8 {
                Stmt::DoWhile(body, condition)
            } else {
                Stmt::While(condition, body)
            }])
        }
        9 => {
            // An increment is emitted as a synthetic stmk_expr child of the
            // for node, preserving its executable tree (including constants).
            // The original control-role-1 snapshot is also retained.
            // In C, a missing for-condition is an unconditional true test.
            // Keep the absence explicit so reachability recognizes a loop
            // with no exit, rather than introducing an artificial false edge.
            let condition = node.expression.map(expr).transpose()?;
            let mut init = None;
            let mut body = None;
            let mut increment = None;
            for &child in &node.children {
                if is_gnu_child(graph,child,path) {continue;}
                let child_node = graph.statement(child).ok_or_else(|| invalid("missing for child"))?;
                let child_path = &child_node.data.path;
                if child_path.starts_with(&format!("{path}.init.")) {
                    if init.replace(child).is_some() { return Err(invalid("multiple for init statements")); }
                } else if child_path.starts_with(&format!("{path}.body.")) {
                    if body.replace(child).is_some() { return Err(invalid("multiple for bodies")); }
                } else if child_path == &format!("{path}.increment.0") {
                    if increment.replace(child).is_some() { return Err(invalid("duplicate for increment")); }
                } else { return Err(invalid("unexpected for child")); }
            }
            let init = match init { Some(id) => lower(graph, id, params, locals, il, catalog)?,
                None => Vec::new() };
            let body = lower(graph, body.ok_or_else(|| invalid("for body missing"))?,
                params, locals, il, catalog)?;
            let increment = match increment { Some(id) => lower(graph, id, params, locals, il, catalog)?,
                None => Vec::new() };
            Ok(vec![Stmt::For { init, condition, increment, body }])
        }
        13 => {
            let selector_id=node.expression.ok_or_else(|| invalid("switch has no selector expression"))?;
            let selector_ty=promoted_integer_type(integer_expression_type(il,graph,selector_id)?);
            let selector=expr(selector_id)?;
            let children:Vec<_>=node.children.iter().copied()
                .filter(|&child|!is_gnu_child(graph,child,path)).collect();
            if children.len()!=1 ||
                !graph.statement(children[0]).is_some_and(|s|
                    s.data.path.starts_with(&format!("{path}.body."))) {
                return Err(invalid("switch body is not unique"));
            }
            let body=lower(graph,children[0],params,locals,il, catalog)?;
            // Initial scope: flat case/default labels of a compound body;
            // every other layout must fail clearly until its CFG entry
            // semantics have been checked.
            check_switch_segments(&body,selector_ty)?;
            Ok(vec![Stmt::Switch(selector,body,selector_ty)])
        }
        12 => {
            return Err(invalid("GNU statement-expression result outside block"));
        }
        14 => {
            let cases:Vec<_>=il.statement_switch_cases.iter()
                .filter(|c|c.function==*function && c.statement_path==*path)
                .collect();
            if cases.len()!=1 || cases[0].status==2 {
                return Err(invalid("unsupported switch case value/range"));
            }
            Ok(vec![Stmt::Case(cases[0].value.map(|low|(low,cases[0].high.unwrap_or(low))))])
        }
        22 => {
            if node.expression.is_some() || !node.children.is_empty() {
                return Err(invalid("empty statement has an expression or nested statement"));
            }
            Ok(Vec::new())
        }
        10 | 11 => {
            let sem = semantic(1, node.data.kind);
            let matching: Vec<_> = il.loop_transfers.iter()
                .filter(|t| t.function == *function && t.statement_path == *path)
                .collect();
            let label=graph.statement_label(id)
                .ok_or_else(||invalid("goto/label lacks EDG target identity"))?;
            if !matching.is_empty() {
                // Keep compiler-generated structured-loop transfers separate
                // from source-level gotos. No guessed target based on spelling.
                if matching.len()!=1 {
                    return Err(invalid("duplicate EDG loop-transfer metadata"));
                }
                return match (sem, matching[0].kind) {
                    (10, 1) => Ok(vec![Stmt::Break]),
                    (10, 2) => Ok(vec![Stmt::Continue]),
                    (10, 5) => Ok(vec![Stmt::BreakSwitch]),
                    (11, 3 | 4 | 6) => Ok(Vec::new()),
                    _ => Err(invalid("inconsistent EDG loop-label classification")),
                };
            }
            if node.expression.is_some() ||
                node.children.iter().any(|&c|!is_gnu_child(graph,c,path)) {
                return Err(invalid("source goto/label has unexpected nested statement"));
            }
            match (sem,label.definition) {
                (10,false) if graph.goto_target(id).is_some() =>
                    Ok(vec![Stmt::Goto(label.label)]),
                (11,true) => Ok(vec![Stmt::Label(label.label)]),
                (10,false) => Err(invalid("goto has unresolved label in function")),
                _ => Err(invalid("invalid source goto/label definition metadata")),
            }
        }
        _ => Err(invalid(format!("unsupported EDG statement {}", node.data.kind))),
    }
}
fn check_expr(e: &Expr, vars: &mut HashSet<usize>, params: usize) -> Result<(), CodegenError> {
    match e {
        Expr::Constant(_) => Ok(()),
        Expr::Parameter(i) => if *i < params { Ok(()) } else { Err(invalid("invalid parameter")) },
        Expr::Local(i) => if vars.contains(i) { Ok(()) }
            else { Err(invalid(format!("local {i} read before initialization"))) },
        Expr::Global(_) | Expr::AddressGlobal(_) | Expr::AddressFunction(_) | Expr::AddressLocal(_) => Ok(()),
        Expr::BlockValue(effects,result) => {
            for effect in effects {check_expr(effect,vars,params)?;}
            check_expr(result,vars,params)
        }
        Expr::CfgBlock(block) => {
            let _=check(&block.inner.statements,vars,params,block.inner.locals,0)?;
            check_expr(&block.inner.result,vars,params)
        }
        Expr::Call(_,abi,args) => {
            if abi.parameters.len()!=args.len() {return Err(invalid("invalid call arity"));}
            for arg in args {check_expr(arg,vars,params)?;}
            Ok(())
        },
        Expr::CallIndirect(callee,abi,args) => {
            if abi.parameters.len()!=args.len() {return Err(invalid("invalid indirect-call arity"));}
            check_expr(callee,vars,params)?;
            for arg in args {check_expr(arg,vars,params)?;}
            Ok(())
        },
        Expr::VlaAlloc(index,call) => {
            // The EDG lowering performs *(&local) = malloc(bytes) through
            // its proven runtime helper. This is a definite write, unlike an
            // arbitrary external call with an address argument.
            check_expr(call,vars,params)?;
            vars.insert(*index);
            Ok(())
        },
        Expr::AtomicCompareExchange{object,expected,desired,..} => {
            check_expr(object,vars,params)?;
            check_expr(expected,vars,params)?;
            check_expr(desired,vars,params)
        }
        Expr::AtomicFence(_) => Ok(()),
        Expr::AtomicLoad(_,_,a) => check_expr(a,vars,params),
        Expr::AtomicStore(_,_,a,b) | Expr::AtomicFetch(_,_,_,a,b) => {
            check_expr(a,vars,params)?;
            check_expr(b,vars,params)
        },
        Expr::LoadAddress(_,a) | Expr::LoadQualified(_,_,a) |
        Expr::LoadBitField(_,a) |
        Expr::PackAggregate(_,a) =>
            check_expr(a,vars,params),
        Expr::MaterializeAggregate(bytes,a) => {
            if !(1..=8).contains(bytes) {
                return Err(invalid("invalid packed aggregate materialization width"));
            }
            check_expr(a,vars,params)
        },
        Expr::StoreAddress(_,a,b) | Expr::StoreQualified(_,_,a,b) |
        Expr::CompoundQualified(_,_,_,_,a,b) |
        Expr::StoreBitField(_,a,b) |
        Expr::CompoundBitField(_,_,_,a,b) |
        Expr::CompoundAddress(_,_,_,a,b) |
        Expr::CopyBytes(_,a,b) |
        Expr::PointerOffset(a,b,_) => {
            check_expr(a,vars,params)?;
            check_expr(b,vars,params)
        }
        Expr::PostAddress(_,_,a) | Expr::PostQualified(_,_,_,a) |
        Expr::PostBitField(_,_,a) =>
            check_expr(a,vars,params),
        Expr::AssignGlobal(_,_,e) => check_expr(e,vars,params),
        Expr::CompoundGlobal(_,_,_,_,e) => check_expr(e,vars,params),
        Expr::PostGlobal(..) => Ok(()),
        Expr::Neg(a) | Expr::Normalize(_, a) => check_expr(a, vars, params),
        Expr::Add(a,b) | Expr::Sub(a,b) | Expr::Mul(a,b) |
        Expr::BitAnd(a,b) | Expr::BitOr(a,b) | Expr::BitXor(a,b) |
        Expr::Compare(_,a,b) | Expr::UnsignedCompare(_,a,b) |
        Expr::IntegerBinary(_,a,b) => {
            check_expr(a, vars, params)?;
            check_expr(b, vars, params)
        }
        Expr::Sequence(a,b) => {
            check_expr(a, vars, params)?;
            check_expr(b, vars, params)
        }
        Expr::AssignLocal(i,_,e) => {
            check_expr(e, vars, params)?;
            vars.insert(*i);
            Ok(())
        }
        Expr::CompoundLocal(i,_,_,_,e) => {
            if !vars.contains(i) { return Err(invalid("compound use of uninitialized local")); }
            check_expr(e, vars, params)
        }
        Expr::PostLocal(i,..) => {
            if vars.contains(i) { Ok(()) }
            else { Err(invalid("postincrement of uninitialized local")) }
        }
        Expr::Conditional(a,b,c) => {
            check_expr(a, vars, params)?;
            let mut yes = vars.clone();
            let mut no = vars.clone();
            check_expr(b, &mut yes, params)?;
            check_expr(c, &mut no, params)?;
            *vars = yes.intersection(&no).copied().collect();
            Ok(())
        }
        Expr::Select(a,b,c) => {
            check_expr(a, vars, params)?;
            check_expr(b, vars, params)?;
            check_expr(c, vars, params)
        }
        Expr::StoreLocal(..) => Err(invalid("legacy local assignment unsupported in CFG")),
    }
}
/// Extract cases from a flat switch body. Do not accidentally treat case
/// labels within nested if/loops as ordinary sequential statements.
fn case_bits(value:i64,ty:CAbiInt)->i64 {
    let shift=64-u32::from(ty.bits);
    if ty.signed { (value << shift) >> shift }
    else { (((value as u64) << shift) >> shift) as i64 }
}
fn case_order(value:i64,ty:CAbiInt)->i128 {
    let value=case_bits(value,ty);
    if ty.signed {i128::from(value)} else {i128::from(value as u64)}
}
fn check_switch_segments(body:&[Stmt],ty:CAbiInt) -> Result<Vec<(Option<(i64,i64)>,Vec<Stmt>)>,CodegenError> {
    let mut segments=Vec::new();
    let mut intervals=Vec::new();
    let mut has_default=false;
    for stmt in body {
        match stmt {
            Stmt::Case(value) => {
                if let Some((low,high))=value {
                    let low=case_order(*low,ty);
                    let high=case_order(*high,ty);
                    if low>high {return Err(invalid("reversed switch case interval"));}
                    intervals.push((low,high));
                } else if has_default {
                    return Err(invalid("duplicate switch default"));
                } else {has_default=true;}
                segments.push((value.map(|(low,high)|(case_bits(low,ty),case_bits(high,ty))),Vec::new()));
            }
            // Nested switches have their own case tables and break targets;
            // their internal case labels must never be confused with the
            // surrounding switch's flat source-order entries.
            Stmt::Switch(..) => {
                if let Some((_,chunk))=segments.last_mut() {
                    chunk.push(stmt.clone());
                } else {
                    return Err(invalid("switch has executable pre-case statements"));
                }
            },
            Stmt::If(_,a,b) if a.iter().any(|s|matches!(s,Stmt::Case(_))) ||
                b.iter().any(|s|matches!(s,Stmt::Case(_))) =>
                    return Err(invalid("case label nested in if unsupported")),
            Stmt::While(_,a) | Stmt::DoWhile(a,_) if
                a.iter().any(|s|matches!(s,Stmt::Case(_))) =>
                    return Err(invalid("case label nested in loop unsupported")),
            Stmt::For{body:a,..} if a.iter().any(|s|matches!(s,Stmt::Case(_))) =>
                return Err(invalid("case label nested in for unsupported")),
            _ => {
                if let Some((_,chunk))=segments.last_mut() {
                    chunk.push(stmt.clone());
                } else {
                    // Statements lexically preceding the first case are not
                    // entered by selection. They must not be executed.
                    // Declarations already lower to no-op; reject effects.
                    return Err(invalid("switch has executable pre-case statements"));
                }
            }
        }
    }
    intervals.sort_unstable();
    if intervals.windows(2).any(|pair|pair[0].1>=pair[1].0) {
        return Err(invalid("overlapping switch cases"));
    }
    Ok(segments)
}

/// A break targets this switch only if it is not consumed by an enclosed
/// switch. Branches inside an if can reach it; nested switches cannot.
fn may_break_current_switch(body:&[Stmt]) -> bool {
    body.iter().any(|stmt|match stmt {
        Stmt::BreakSwitch => true,
        Stmt::If(_,yes,no) =>
            may_break_current_switch(yes) || may_break_current_switch(no),
        Stmt::While(_,body) | Stmt::DoWhile(body,_) =>
            may_break_current_switch(body),
        Stmt::For{init,increment,body,..} =>
            may_break_current_switch(init) ||
            may_break_current_switch(increment) ||
            may_break_current_switch(body),
        Stmt::Switch(..) => false,
        _ => false,
    })
}

// Does this body contain a break aimed at the surrounding loop?
// Nested loops consume their own breaks. Over-approximation is safe here:
// this is only used to avoid inventing a fallthrough from for (;;).
fn may_break_current_loop(body: &[Stmt]) -> bool {
    body.iter().any(|stmt| match stmt {
        Stmt::Break => true,
        Stmt::If(_, yes, no) =>
            may_break_current_loop(yes) || may_break_current_loop(no),
        Stmt::While(..) | Stmt::DoWhile(..) | Stmt::For {..} => false,
        _ => false,
    })
}

/// Predeclare source labels and reject unsupported jumps through structured
/// loops. Labels are accepted at block level; a goto in an if-arm may target
/// any such label in the same function. This is a *scope validator*, not a CFG.
fn source_labels(body:&[Stmt]) -> Result<Vec<crate::SymbolId>,CodegenError> {
    let mut definitions=HashSet::new();
    let mut references=HashSet::new();
    fn visit_expr(expr:&Expr,defs:&mut HashSet<crate::SymbolId>,
                  refs:&mut HashSet<crate::SymbolId>) -> Result<(),CodegenError> {
        match expr {
            Expr::CfgBlock(block) => {
                // GNU statement expressions own their own block scope; labels
                // inside are still function-scoped for native goto targets.
                visit(&block.inner.statements,defs,refs,false,false)?;
                visit_expr(&block.inner.result,defs,refs)?;
            }
            Expr::BlockValue(effects,result) => {
                for effect in effects {visit_expr(effect,defs,refs)?;}
                visit_expr(result,defs,refs)?;
            }
            Expr::Call(_,_,args) => {
                for arg in args {visit_expr(arg,defs,refs)?;}
            }
            Expr::CallIndirect(callee,_,args) => {
                visit_expr(callee,defs,refs)?;
                for arg in args {visit_expr(arg,defs,refs)?;}
            }
            Expr::VlaAlloc(_,call) => visit_expr(call,defs,refs)?,
            Expr::StoreAddress(_,a,b) | Expr::StoreQualified(_,_,a,b) |
            Expr::AtomicStore(_,_,a,b) | Expr::AtomicFetch(_,_,_,a,b) |
            Expr::StoreBitField(_,a,b) | Expr::CompoundBitField(_,_,_,a,b) |
            Expr::CopyBytes(_,a,b) | Expr::CompoundAddress(_,_,_,a,b) |
            Expr::PointerOffset(a,b,_) | Expr::StoreLocal(_,a,b) |
            Expr::Add(a,b) | Expr::Sub(a,b) | Expr::Mul(a,b) |
            Expr::IntegerBinary(_,a,b) | Expr::BitAnd(a,b) | Expr::BitOr(a,b) |
            Expr::BitXor(a,b) | Expr::Compare(_,a,b) | Expr::UnsignedCompare(_,a,b) |
            Expr::Sequence(a,b) => {
                visit_expr(a,defs,refs)?;
                visit_expr(b,defs,refs)?;
            }
            Expr::AtomicCompareExchange{object,expected,desired,..} => {
                visit_expr(object,defs,refs)?;
                visit_expr(expected,defs,refs)?;
                visit_expr(desired,defs,refs)?;
            }
            Expr::Conditional(a,b,c) | Expr::Select(a,b,c) => {
                visit_expr(a,defs,refs)?;
                visit_expr(b,defs,refs)?;
                visit_expr(c,defs,refs)?;
            }
            Expr::LoadAddress(_,a) | Expr::LoadQualified(_,_,a) |
            Expr::AtomicLoad(_,_,a) | Expr::PostQualified(_,_,_,a) |
            Expr::CompoundQualified(_,_,_,_,a,_) | Expr::PackAggregate(_,a) |
            Expr::MaterializeAggregate(_,a) |
            Expr::LoadBitField(_,a) | Expr::PostBitField(_,_,a) |
            Expr::PostAddress(_,_,a) | Expr::AssignGlobal(_,_,a) |
            Expr::CompoundGlobal(_,_,_,_,a) | Expr::Neg(a) |
            Expr::Normalize(_,a) | Expr::AssignLocal(_,_,a) |
            Expr::CompoundLocal(_,_,_,_,a) => visit_expr(a,defs,refs)?,
            Expr::PostGlobal(..) | Expr::Constant(_) | Expr::Parameter(_) |
            Expr::Local(_) | Expr::Global(_) | Expr::AddressGlobal(_) |
            Expr::AddressFunction(_) | Expr::AddressLocal(_) | Expr::AtomicFence(_) |
            Expr::PostLocal(..) => {}
        }
        Ok(())
    }
    fn visit(body:&[Stmt],defs:&mut HashSet<crate::SymbolId>,
             refs:&mut HashSet<crate::SymbolId>, nested:bool,
             in_loop:bool) -> Result<(),CodegenError> {
        for stmt in body {
            match stmt {
                Stmt::Label(label) => {
                    if nested || in_loop {
                        return Err(invalid("label inside structured control unsupported"));
                    }
                    if !defs.insert(*label) {
                        return Err(invalid("duplicate source label"));
                    }
                }
                Stmt::Goto(label) => {
                    // A branch *out* of a loop is legal: the destination
                    // remains unsealed until the complete function is built.
                    // Jumping *into* an interior loop label is still rejected.
                    refs.insert(*label);
                }
                Stmt::If(condition,yes,no) => {
                    visit_expr(condition,defs,refs)?;
                    visit(yes,defs,refs,true,in_loop)?;
                    visit(no,defs,refs,true,in_loop)?;
                }
                Stmt::While(condition,body) => {
                    visit_expr(condition,defs,refs)?;
                    visit(body,defs,refs,true,true)?;
                }
                Stmt::DoWhile(body,condition) => {
                    visit(body,defs,refs,true,true)?;
                    visit_expr(condition,defs,refs)?;
                }
                Stmt::Switch(selector,body,_) => {
                    visit_expr(selector,defs,refs)?;
                    visit(body,defs,refs,true,in_loop)?;
                }
                Stmt::For{init,condition,increment,body} => {
                    visit(init,defs,refs,true,true)?;
                    if let Some(condition)=condition {visit_expr(condition,defs,refs)?;}
                    visit(increment,defs,refs,true,true)?;
                    visit(body,defs,refs,true,true)?;
                }
                Stmt::Store(_,e) | Stmt::Eval(e) | Stmt::Return(e) |
                Stmt::ReturnAggregate(_,e) => visit_expr(e,defs,refs)?,
                _ => ()
            }
        }
        Ok(())
    }
    visit(body,&mut definitions,&mut references,false,false)?;
    if !references.is_subset(&definitions) {
        return Err(invalid("unresolved user goto target"));
    }
    Ok(definitions.into_iter().collect())
}

// Returns true if execution can reach the end of this sequence.
fn check(
    body: &[Stmt], vars: &mut HashSet<usize>, params: usize,
    locals: usize, loop_depth: usize,
) -> Result<bool, CodegenError> {
    let mut live = true;
    for stmt in body {
        // A label can be entered through a forward jump even if the lexical
        // predecessor returned or jumped away. Avoid phantom fallthrough.
        // C permits arbitrary dead statements after a return or goto.
        // No execution edge enters them unless a source label starts a new
        // block; do not interpret their reads or writes as reachable.
        if !live && !matches!(stmt, Stmt::Label(_)) {continue;}
        match stmt {
            Stmt::Label(_) => live=true,
            Stmt::Goto(_) => live=false,
            Stmt::Case(_) => return Err(invalid("switch case outside switch")),
            Stmt::BreakSwitch => {live=false;}
            Stmt::Switch(selector,body,selector_ty) => {
                check_expr(selector,vars,params)?;
                let segments=check_switch_segments(body,*selector_ty)?;
                let has_default=segments.iter().any(|(value,_)|value.is_none());
                let mut last_fallthrough=false;
                for (_,chunk) in &segments {
                    let mut state=vars.clone();
                    last_fallthrough=check(chunk,&mut state,params,locals,loop_depth)?;
                }
                // All dispatch targets terminate when a default is present,
                // no arm can break out, and the last arm cannot fall through.
                // This recognizes C functions whose final switch returns
                // from every case without requiring a synthetic return.
                if has_default && !may_break_current_switch(body) &&
                    !last_fallthrough {
                    live=false;
                }
                // Do not infer definite assignments across switch arms.
            }
            Stmt::Break | Stmt::Continue => {
                if loop_depth == 0 { return Err(invalid("break/continue outside loop")); }
                live = false;
            }
            Stmt::InitializeAggregate(index,bytes) => {
                if *index>=locals || !valid_aggregate_image_len(bytes.len()) {
                    return Err(invalid("invalid aggregate initializer image"));
                }
                vars.insert(*index);
            }
            Stmt::ZeroAggregate(i,bytes) => {
                if *i >= locals || !valid_zero_aggregate_bytes(u64::from(*bytes)) {
                    return Err(invalid("invalid aggregate zero initialization"));
                }
                vars.insert(*i);
            }
            Stmt::Store(i,e) => {
                if *i >= locals { return Err(invalid("invalid local index")); }
                check_expr(e, vars, params)?;
                vars.insert(*i);
            }
            Stmt::Eval(e) => { check_expr(e, vars, params)?; }
            Stmt::Return(e) => { check_expr(e, vars, params)?; live = false; }
            Stmt::ReturnAggregate(bytes,address) => {
                if !(9..=16).contains(bytes) {
                    return Err(invalid("invalid two-GPR C aggregate return size"));
                }
                check_expr(address,vars,params)?;
                live = false;
            }
            Stmt::ReturnVoid => { live = false; }
            Stmt::If(e, yes, no) => {
                check_expr(e, vars, params)?;
                let mut a = vars.clone();
                let mut b = vars.clone();
                let ra = check(yes, &mut a, params, locals, loop_depth)?;
                let rb = check(no, &mut b, params, locals, loop_depth)?;
                match (ra, rb) {
                    (true, true) => *vars = a.intersection(&b).copied().collect(),
                    (true, false) => *vars = a,
                    (false, true) => *vars = b,
                    (false, false) => live = false,
                }
            }
            Stmt::While(e, inner) => {
                check_expr(e, vars, params)?;
                let mut nested = vars.clone();
                check(inner, &mut nested, params, locals, loop_depth + 1)?;
                // A while may execute zero times. Do not propagate updates.
            }
            Stmt::For { init, condition, increment, body } => {
                if !check(init, vars, params, locals, loop_depth)? {
                    live = false;
                    continue;
                }
                if let Some(condition) = condition {
                    check_expr(condition, vars, params)?;
                }
                let mut nested = vars.clone();
                check(body, &mut nested, params, locals, loop_depth + 1)?;
                // Continue paths can execute the increment. Require that all
                // its reads are safe even without any body-local writes.
                let mut increment_state = vars.clone();
                check(increment, &mut increment_state, params, locals, loop_depth + 1)?;
                // A missing condition and no break aimed at this loop means
                // there is no outgoing normal edge, even if the body returns.
                if condition.is_none() && !may_break_current_loop(body) {
                    live = false;
                }
            }
            Stmt::DoWhile(body, condition) => {
                let mut nested = vars.clone();
                check(body, &mut nested, params, locals, loop_depth + 1)?;
                // Conservative: a continue path can reach the test without
                // writes made only by other paths of the body.
                check_expr(condition, vars, params)?;
                // A break can reach the successor, so keep only entry facts.
            }
        }
    }
    Ok(live)
}

/// C integer promotions and usual arithmetic conversions for ordinary
/// IL scalar types supported by the reference backend. EDG exposes widths
/// and signedness, so rank is unambiguous for 8/16/32/64-bit builtins on
/// our LP64 target. Values smaller than int always promote to signed int.
fn promoted_integer_type(t: CAbiInt) -> CAbiInt {
    if t.bits < 32 {
        CAbiInt { bits: 32, signed: true, is_bool: false }
    } else {
        CAbiInt { is_bool: false, ..t }
    }
}
fn common_integer_type(lhs: CAbiInt, rhs: CAbiInt) -> CAbiInt {
    let a = promoted_integer_type(lhs);
    let b = promoted_integer_type(rhs);
    let bits = a.bits.max(b.bits);
    let signed = if a.signed == b.signed {
        a.signed
    } else if a.bits == b.bits {
        false
    } else if a.bits > b.bits {
        a.signed
    } else {
        b.signed
    };
    CAbiInt { bits, signed, is_bool: false }
}

/// Retrieve native, non-enum integer type information for a C expression.
/// EDG already inserts the usual arithmetic conversion nodes. Never guess
/// signedness from the result of a comparison (which is boolean).
fn integer_expression_type(il: &Il, graph: &Graph, id: ExpressionId)
    -> Result<CAbiInt, CodegenError>
{
    let node = graph.expression(id).ok_or_else(|| invalid("missing typed expression"))?;
    let ty = node.data.type_id.ok_or_else(|| invalid(format!(
        "missing EDG expression type at {}:{}:{}",
        node.data.function, node.data.statement_path, node.data.path)))?;
    let canonical = canonical_abi_type(il, ty)?;
    if il.types.iter().any(|v| v.id == canonical &&
                             matches!(semantic(4,v.kind),5|6)) {
        return Ok(CAbiInt { bits:64, signed:false, is_bool:false });
    }
    let ty = il.c_integer_types.iter().find(|v| v.id == canonical)
        .ok_or_else(|| invalid(format!(
            "unsupported C expression type at {}:{}:{}",
            node.data.function, node.data.statement_path, node.data.path)))?;
    checked_integer_abi(ty)
}

/// Every EDG operation has a result type, and each operand already carries
/// explicit integer promotions and usual arithmetic conversions. Track
/// those conversions rather than evaluating all expressions as signed i64.
/// Resolve a scalar local lvalue. No address-taken, pointer or field writes.
#[derive(Clone, Copy)]
enum ScalarPlace {
    Ssa(usize),
    Memory(crate::SymbolId),
}

/// Global symbols are resolved by their EDG identities, not guessed from a
/// variable's spelling. Qualified, thread-local, and function-local static
/// declarations require a different storage model and are refused.
/// Access class of a C scalar lvalue. Native EDG qualifier bits are
/// TQ_VOLATILE (2) and TQ_C11_ATOMIC (8); ordinary and qualified memory
/// accesses must never accidentally share non-atomic optimizations.
fn scalar_memory_access(il:&Il,ty:crate::TypeId)
    -> Result<MemoryAccess,CodegenError> {
    let mut current=ty;
    let mut access=MemoryAccess::Ordinary;
    for _ in 0..=il.types.len() {
        if let Some(d)=il.type_details.iter().find(|d|d.owner==current) {
            if d.is_reference || d.is_rvalue_reference {
                return Err(invalid("qualified reference access unsupported"));
            }
            let flags=d.qualifiers.unwrap_or(0);
            // Reject const, restrict, address-space and other qualifiers in
            // this initial M12 subset until their exact semantics are modeled.
            if flags & !10 != 0 || flags == 10 {
                return Err(invalid("unsupported/mixed C scalar qualifiers"));
            }
            let found=match flags {
                0=>MemoryAccess::Ordinary,
                2=>MemoryAccess::Volatile,
                8=>MemoryAccess::Atomic,
                _=>return Err(invalid("unsupported scalar qualifier combination")),
            };
            if found!=MemoryAccess::Ordinary {
                if access!=MemoryAccess::Ordinary && access!=found {
                    return Err(invalid("conflicting scalar memory access qualifiers"));
                }
                access=found;
            }
        }
        let def=il.types.iter().find(|t|t.id==current)
            .ok_or_else(||invalid("missing qualified type"))?;
        if semantic(4,def.kind)!=3 {return Ok(access);}
        current=def.related.ok_or_else(||invalid("unresolved qualified typeref"))?;
    }
    Err(invalid("recursive qualified type"))
}
/// EDG may normalize the *result* type of a dereference to an
/// unqualified rvalue type. The pointee's native qualifier is authoritative
/// for the memory access, so never inspect only the result expression.
fn pointee_memory_access(il:&Il,pointer_ty:crate::TypeId)
    -> Result<MemoryAccess,CodegenError> {
    // Retain the raw native element TypeId while inspecting qualifiers:
    // canonicalization would erase volatile/atomic typeref metadata.
    let element=checked_native_pointer_element(il,pointer_ty)?;
    let access=scalar_memory_access(il,element)?;
    if access!=MemoryAccess::Ordinary {
        let size=byte_size(il,element)?;
        let align=storage_alignment(il,element)?;
        if !matches!(size,1|2|4|8) || align<size {
            return Err(invalid("qualified indirect access needs naturally aligned scalar storage"));
        }
        let base=canonical_abi_type(il,element)?;
        if !il.types.iter().any(|t|t.id==base && semantic(4,t.kind)==1) {
            return Err(invalid("qualified indirect aggregates/pointers unsupported"));
        }
    }
    Ok(access)
}
/// The native pointee carries qualifiers, not necessarily the EDG rvalue.
fn indirect_lvalue_access(graph:&Graph,id:ExpressionId,il:&Il)
    -> Result<MemoryAccess,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing qualified lvalue"))?;
    if semantic(2,node.data.kind)!=3 {return Ok(MemoryAccess::Ordinary);}
    let op=node.data.operator.map(|x|semantic(3,x)).unwrap_or(0);
    match op {
        44 if node.operands.len()==1 =>
            pointee_memory_access(il,expression_type_id(graph,node.operands[0])?),
        45 if node.operands.len()==2 => {
            let a=node.operands[0];let b=node.operands[1];
            let pointer=if is_pointer_like(il,expression_type_id(graph,a)?)? {a}
                else if is_pointer_like(il,expression_type_id(graph,b)?)? {b}
                else {return Err(invalid("subscript has no pointer operand"));};
            pointee_memory_access(il,expression_type_id(graph,pointer)?)
        }
        _=>Ok(MemoryAccess::Ordinary),
    }
}
/// Recover a field's source qualifiers by EDG field-symbol identity;
/// the expression's converted rvalue type is not authoritative. This
/// supports only direct, naturally aligned scalar fields. Qualified aggregate
/// bases and bitfield updates have different effective-lvalue rules.
fn selected_field_access(
    graph:&Graph,id:ExpressionId,il:&Il,
) -> Result<MemoryAccess,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing field access"))?;
    if semantic(2,node.data.kind)!=3 || node.operands.len()!=2 {
        return Ok(MemoryAccess::Ordinary);
    }
    let op=node.data.operator.map(|v|semantic(3,v)).unwrap_or(0);
    if !matches!(op,52|53) {return Ok(MemoryAccess::Ordinary);}
    let member=graph.expression(node.operands[1])
        .ok_or_else(||invalid("missing native member symbol"))?;
    if semantic(2,member.data.kind)!=5 {
        return Err(invalid("member operand is not native EDG field"));
    }
    let symbol=member.data.symbol_id
        .ok_or_else(||invalid("native member lacks symbol identity"))?;
    let base=canonical_abi_type(il,expression_type_id(graph,node.operands[0])?)?;
    let owner=if op==52 {base} else {
        let ptr=il.types.iter().find(|t|t.id==base && semantic(4,t.kind)==5)
            .ok_or_else(||invalid("qualified member arrow needs record pointer"))?;
        let source=ptr.related.ok_or_else(||invalid("qualified member pointer lacks target"))?;
        if scalar_memory_access(il,source)?!=MemoryAccess::Ordinary {
            return Err(invalid("qualified aggregate base propagation unsupported"));
        }
        canonical_abi_type(il,source)?
    };
    let fields=checked_record_fields(il,owner)?;
    let field=fields.into_iter().find(|f|f.symbol==symbol)
        .ok_or_else(||invalid("member identity not in native record"))?;
    if field.name.is_empty() {
        return Err(invalid("unnamed EDG record field is not selectable"));
    }
    scalar_memory_access(il,field.ty)
}
/// Preserve a direct automatic object's declared qualifiers even when
/// EDG converts its expression type to an unqualified rvalue type.
fn lvalue_memory_access(
    graph:&Graph,id:ExpressionId,locals:&SymbolSlots<&crate::LocalVariable>,il:&Il,catalog:&LoweringCatalog<'_>,
) -> Result<MemoryAccess,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing lvalue access"))?;
    if matches!(semantic(2,node.data.kind),12|13) {
        let selected=selected_choice_operand(graph,id,il,catalog)?;
        return lvalue_memory_access(graph,selected,locals,il,catalog);
    }
    if semantic(2,node.data.kind)==2 {
        if let Some(sym)=node.data.symbol_id {
            if let Some(local)=locals.slot(sym).and_then(|index|locals.get(index)) {
                cfg_local_type(il,local)?;
                return catalog.access(il,local.ty);
            }
        }
    }
    if semantic(2,node.data.kind)==2 {
        if let Some(sym)=node.data.symbol_id {
            if catalog.parameter_symbols.contains(&sym) {
                return catalog.parameter_access(il,sym);
            }
        }
    }
    if semantic(2,node.data.kind)==3 {
        let op=node.data.operator.map(|o|semantic(3,o)).unwrap_or(0);
        if matches!(op,52|53) {return selected_field_access(graph,id,il);}
    }
    indirect_lvalue_access(graph,id,il)
}
fn scalar_global(
    il: &Il, symbol: crate::SymbolId,
) -> Result<(String, CAbiInt), CodegenError> {
    let storage = super::checked_global_storage(il, symbol)?;
    let name = storage.name;
    if name.is_empty() ||
       !name.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') ||
       !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Err(invalid(format!("non-C or ambiguous global linkage name: {name}")));
    }
    let ty = il.symbol_types.iter().find(|s| s.symbol == symbol)
        .ok_or_else(|| invalid("global has no declared type"))?.ty;
    let scalar=scalar_global_type(il,ty,&name)?;
    Ok((name,scalar))
}
fn scalar_global_type(il:&Il,ty:crate::TypeId,name:&str)->Result<CAbiInt,CodegenError> {
    let access=scalar_memory_access(il,ty)?;
    let ty = canonical_abi_type(il,ty)?;
    if access==MemoryAccess::Atomic &&
        il.types.iter().any(|d|d.id==ty && semantic(4,d.kind)==5) {
        return Err(invalid("atomic pointer globals need typed pointer RMW semantics"));
    }
    if access!=MemoryAccess::Ordinary {
        let alignment=storage_alignment(il,ty)?;
        let bytes=byte_size(il,ty)?;
        if !matches!(bytes,1|2|4|8) || alignment<bytes {
            return Err(invalid("qualified scalar requires naturally aligned 1/2/4/8-byte storage"));
        }
    }
    if il.types.iter().any(|d|d.id==ty && semantic(4,d.kind)==5) {
        return Ok(CAbiInt { bits:64,signed:false,is_bool:false });
    }
    let integer = il.c_integer_types.iter().find(|x| x.id == ty)
        .ok_or_else(|| invalid(format!("unsupported global scalar type: {name}")))?;
    checked_integer_abi(integer)
}
/// Validate a global's linkage and return either a scalar layout or
/// the size of a fixed array. Array expressions decay to an address rather
/// than loading eight bytes of their first element.
fn global_value_type(il:&Il,symbol:crate::SymbolId)
    -> Result<(String,Option<CAbiInt>),CodegenError> {
    let storage=super::checked_global_storage(il,symbol)?;
    let name=storage.name;
    if name.is_empty() || !name.bytes().next().is_some_and(|c|c.is_ascii_alphabetic()||c==b'_') ||
       !name.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_') {
        return Err(invalid("global has non-C/ambiguous linkage name"));
    }
    let ty=il.symbol_types.iter().find(|t|t.symbol==symbol)
        .ok_or_else(||invalid("global missing declared type"))?.ty;
    let ty=canonical_abi_type(il,ty)?;
    if il.types.iter().any(|t|t.id==ty && matches!(semantic(4,t.kind),6|7|9)) {
        byte_size(il,ty)?;
        Ok((name,None))
    } else {
        let scalar=scalar_global_type(il,ty,&name)?;
        Ok((name,Some(scalar)))
    }
}
fn scalar_lvalue(
    graph: &Graph, id: ExpressionId, params:&SymbolSlots<crate::SymbolId>,
    locals:&SymbolSlots<&crate::LocalVariable>, il: &Il,catalog:&LoweringCatalog<'_>,
) -> Result<(ScalarPlace,CAbiInt), CodegenError> {
    let n = graph.expression(id).ok_or_else(|| invalid("missing scalar lvalue"))?;
    if semantic(2,n.data.kind) != 2 || !n.operands.is_empty() {
        return Err(invalid("assignment target must be direct scalar variable"));
    }
    let symbol = n.data.symbol_id.ok_or_else(|| invalid("missing assignment symbol"))?;
    if let Some(i) = params.slot(symbol) {
        if catalog.parameter_access(il,symbol)?!=MemoryAccess::Ordinary {
            return Err(invalid("qualified formal must use memory lvalue"));
        }
        return Ok((ScalarPlace::Ssa(locals.len()+i),catalog.integer_expression(il,graph,id)?));
    }
    if let Some(index) = locals.slot(symbol) {
        let ty = cfg_local_type(il,locals[index])?;
        if catalog.access(il,locals[index].ty)?!=MemoryAccess::Ordinary {
            // A qualified automatic local is an addressable object. Route
            // writes and RMW through the shared qualified lvalue operations.
            return Err(invalid("qualified automatic local must use memory lvalue"));
        }
        return Ok((ScalarPlace::Ssa(index),ty));
    }
    let ty = catalog.global_scalar(il,symbol)?;
    Ok((ScalarPlace::Memory(symbol),ty))
}
/// Byte size of a complete EDG C type, bounded before multiplication.
/// Aggregate record/union/vector types remain unsupported. An array size
/// must come from the native EDG bound, not inferred from C source tokens.
fn byte_size(il: &Il, ty: crate::TypeId) -> Result<u64,CodegenError> {
    let root=canonical_abi_type(il,ty)?;
    // Keep the common scalar/pointer path allocation-free.
    if let Some(bytes)=scalar_layout_bytes(il,root)? {return Ok(bytes);}
    let sizes=validated_layout_sizes(il,root)?;
    sizes.get(&root).copied().ok_or_else(||invalid("missing validated layout"))
}

/// Exact standard binary32/binary64 C float leaves. Extended floating
/// kinds have no standard float record/proof and stay rejected.
fn standard_float_bytes(il:&Il,ty:crate::TypeId)
    ->Result<Option<u8>,CodegenError> {
    let canonical=canonical_abi_type(il,ty)?;
    let def=il.types.iter().find(|t|t.id==canonical)
        .ok_or_else(||invalid("missing standard float type"))?;
    if semantic(4,def.kind)!=0 {return Ok(None);}
    let Some(info)=il.c_float_types.iter().find(|f|f.id==canonical) else {
        return Ok(None);
    };
    if !matches!(info.bits,32|64) {
        return Err(invalid("unsupported standard float width"));
    }
    let proof=il.native_scalar_proofs.iter()
        .find(|p|p.owner==canonical)
        .ok_or_else(||invalid("standard float type lacks native proof"))?;
    if !proof.standard_float_abi || proof.integer_abi || proof.signed_i64 {
        return Err(invalid("standard float type native proof mismatch"));
    }
    Ok(Some(info.bits/8))
}
fn scalar_layout_bytes(il:&Il,ty:crate::TypeId)->Result<Option<u64>,CodegenError> {
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("missing memory type"))?;
    match semantic(4,def.kind) {
        0=>match standard_float_bytes(il,ty)? {
            Some(bytes)=>Ok(Some(u64::from(bytes))),
            None=>Err(invalid("unsupported aggregate/element size")),
        },
        1=>{
            let info=il.c_integer_types.iter().find(|t|t.id==ty)
                .ok_or_else(||invalid("unsupported integer memory layout"))?;
            if info.bits==0 || info.bits%8!=0 {
                return Err(invalid("integer memory layout must be nonzero and byte-aligned"));
            }
            Ok(Some(u64::from(info.bits/8)))
        }
        5=>{checked_pointer_element_type(il,ty)?;Ok(Some(8))}
        6|7|9=>Ok(None),
        _=>Err(invalid("unsupported aggregate/element size")),
    }
}

// Postorder traversal of the by-value layout graph. Pointer edges are
// leaves; only a repeated active by-value type is a cycle. Each completed
// layout is cached, so shared nested types and large array extents never
// cause repeated subtree validation or per-element work.
fn validated_layout_sizes(il:&Il,root:crate::TypeId)
    ->Result<HashMap<crate::TypeId,u64>,CodegenError> {
    use crate::TypeId;
    enum Work { Enter(TypeId), Finish(TypeId) }
    let mut fields_by_owner:HashMap<TypeId,Vec<&crate::RecordField>>=HashMap::new();
    for field in &il.record_fields {
        fields_by_owner.entry(field.owner).or_default().push(field);
    }
    let types:HashMap<_,_>=il.types.iter().map(|t|(t.id,t)).collect();
    let mut sizes=HashMap::new();
    let mut active=HashSet::new();
    let mut pending=vec![Work::Enter(root)];
    while let Some(work)=pending.pop() {
        let (ty,finish)=match work {
            Work::Enter(ty)=>(canonical_abi_type(il,ty)?,false),
            Work::Finish(ty)=>(ty,true),
        };
        let def=types.get(&ty).ok_or_else(||invalid("missing memory type"))?;
        let kind=semantic(4,def.kind);
        if !finish {
            if sizes.contains_key(&ty) {continue;}
            if let Some(bytes)=scalar_layout_bytes(il,ty)? {
                sizes.insert(ty,bytes);
                continue;
            }
            if !active.insert(ty) {return Err(invalid("cyclic native by-value layout"));}
            pending.push(Work::Finish(ty));
            match kind {
                6=>pending.push(Work::Enter(checked_native_pointer_element(il,ty)?)),
                7|9=>{
                    let fields=fields_by_owner.get(&ty)
                        .ok_or_else(||invalid("record has no fields"))?;
                    for field in fields.iter().rev() {
                        pending.push(Work::Enter(field.ty));
                    }
                }
                _=>return Err(invalid("unsupported aggregate/element size")),
            }
            continue;
        }
        let bytes=match kind {
            6=>{
                let element=checked_pointer_element_type(il,ty)?;
                let stride=*sizes.get(&element)
                    .ok_or_else(||invalid("missing validated array element"))?;
                let count=il.array_bounds.iter().find(|b|b.array==ty)
                    .ok_or_else(||invalid("array has no fixed bound"))?.elements;
                bounded_array_bytes(stride,count)
                    .ok_or_else(||invalid("array object too large"))?
            }
            7|9=>{
                let mut fields=fields_by_owner.get(&ty)
                    .ok_or_else(||invalid("record has no fields"))?.clone();
                validate_record_fields(il,ty,&mut fields,&sizes)?
            }
            _=>return Err(invalid("invalid aggregate layout continuation")),
        };
        active.remove(&ty);
        sizes.insert(ty,bytes);
    }
    Ok(sizes)
}

/// Resolve an object's native EDG alignment before exposing its address to
/// Cranelift or the ELF linker. Under-aligned storage is not a valid C object.
fn storage_alignment(il:&Il,ty:crate::TypeId)->Result<u64,CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    let size=byte_size(il,ty)?;
    let layout=il.type_object_sizes.iter().find(|item|item.owner==ty)
        .ok_or_else(||invalid("object missing native EDG size/alignment"))?;
    if layout.bytes!=size || layout.alignment==0 ||
        !layout.alignment.is_power_of_two() ||
        size%layout.alignment!=0 {
        return Err(invalid("object size/alignment disagrees with native EDG layout"));
    }
    Ok(layout.alignment)
}
/// Reject qualified and reference types until volatile/atomic/reference
/// memory semantics are implemented (M12). Qualifiers may hide in typerefs.
fn check_plain_storage_type(il:&Il,ty:crate::TypeId)->Result<(),CodegenError> {
    let mut current=ty;
    for _ in 0..=il.types.len() {
        if let Some(detail)=il.type_details.iter().find(|d|d.owner==current) {
            if detail.is_reference || detail.is_rvalue_reference ||
                detail.qualifiers.unwrap_or(0)!=0 {
                return Err(invalid("qualified/reference aggregate field unsupported"));
            }
        }
        let def=il.types.iter().find(|t|t.id==current)
            .ok_or_else(||invalid("missing aggregate field type"))?;
        if semantic(4,def.kind)!=3 {return Ok(());}
        current=def.related.ok_or_else(||invalid("unresolved aggregate field typeref"))?;
    }
    Err(invalid("cyclic aggregate field typeref"))
}
/// Validate the EDG field offsets before any record lvalue is emitted.
/// This deliberately does not infer padding, total size, or union layout.
fn checked_record_fields<'a>(
    il: &'a Il, owner: crate::TypeId,
) -> Result<Vec<&'a crate::RecordField>, CodegenError> {
    let owner=canonical_abi_type(il,owner)?;
    validated_layout_sizes(il,owner)?;
    let mut fields:Vec<_>=il.record_fields.iter().filter(|f|f.owner==owner).collect();
    fields.sort_by_key(|f|f.position);
    Ok(fields)
}
/// A native bitfield is either a nonzero-width/offset bitfield (including
/// unnamed padding fields) or an unnamed integer field with zero width, which
/// is the layout barrier emitted for `T : 0;`. Anonymous record members also
/// have empty names but are not bitfields.
fn is_native_bitfield(field:&crate::RecordField, field_kind:u32)->bool {
    field.bit_width!=0 || field.bit_offset!=0 ||
        (field.name.is_empty() && field_kind==1)
}
/// Build the exact access layout for one validated native bitfield.
/// Ordinary fields touch only their occupied byte span. Volatile fields use
/// the full declared integer storage unit so the effectful memory operation
/// has native width and natural alignment; anything else fails closed.
fn checked_bitfield_layout(
    il:&Il, field:&crate::RecordField, owner_alignment:u64,
    owner_size:u64, access:MemoryAccess,
)->Result<BitFieldLayout,CodegenError> {
    let ty=canonical_abi_type(il,field.ty)?;
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("bitfield type missing"))?;
    if semantic(4,def.kind)!=1 {
        return Err(invalid("bitfield must have an integer type"));
    }
    let info=il.c_integer_types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("bitfield lacks EDG integer type"))?;
    if field.bit_width==0 {
        return Err(invalid("zero-width bitfield has no access layout"));
    }
    if !matches!(info.bits,8|16|32|64) ||
        field.bit_width>u32::from(info.bits) ||
        field.bit_offset>=8 || field.bit_offset+field.bit_width>64 {
        return Err(invalid("unsupported native bitfield width/position"));
    }
    match access {
        MemoryAccess::Ordinary => {
            let bytes=u8::try_from((field.bit_offset+field.bit_width).div_ceil(8))
                .map_err(|_|invalid("native bitfield span not representable"))?;
            Ok(BitFieldLayout {
                shift:field.bit_offset as u8,
                width:field.bit_width as u8,
                bytes,
                signed:info.signed,
                access:MemoryAccess::Ordinary,
                unit_back:0,
            })
        }
        MemoryAccess::Volatile => {
            if field.name.is_empty() {
                return Err(invalid("qualified unnamed bitfield unsupported"));
            }
            let unit_bytes=u64::from(info.bits/8);
            if owner_alignment<unit_bytes {
                return Err(invalid(
                    "volatile bitfield storage unit is not naturally aligned"));
            }
            let start_bit=u128::from(field.byte_offset)*8+u128::from(field.bit_offset);
            let unit_bits=u128::from(info.bits);
            let unit_start_bits=(start_bit/unit_bits)*unit_bits;
            let unit_start=u64::try_from(unit_start_bits/8)
                .map_err(|_|invalid("volatile bitfield unit offset overflows"))?;
            let shift=u8::try_from(start_bit-unit_start_bits)
                .map_err(|_|invalid("volatile bitfield shift not representable"))?;
            if u32::from(shift)+field.bit_width>u32::from(info.bits) {
                return Err(invalid("volatile bitfield crosses its storage unit"));
            }
            if unit_start.checked_add(unit_bytes)
                .is_none_or(|end| end>owner_size) {
                return Err(invalid("volatile bitfield storage unit exceeds record"));
            }
            if unit_start>field.byte_offset ||
                field.byte_offset-unit_start>=unit_bytes {
                return Err(invalid("volatile bitfield unit offset not representable"));
            }
            Ok(BitFieldLayout {
                shift,
                width:u8::try_from(field.bit_width)
                    .map_err(|_|invalid("native bitfield width not representable"))?,
                bytes:u8::try_from(unit_bytes)
                    .map_err(|_|invalid("volatile bitfield unit width not representable"))?,
                signed:info.signed,
                access:MemoryAccess::Volatile,
                unit_back:u8::try_from(field.byte_offset-unit_start)
                    .map_err(|_|invalid("volatile bitfield unit offset not representable"))?,
            })
        }
        MemoryAccess::Atomic => Err(invalid("atomic bitfield access unsupported")),
    }
}
fn validate_record_fields(
    il:&Il, owner:crate::TypeId, fields:&mut [&crate::RecordField],
    sizes:&HashMap<crate::TypeId,u64>,
)->Result<u64,CodegenError> {
    let kind=il.types.iter().find(|t|t.id==owner)
        .map(|t|semantic(4,t.kind)).ok_or_else(||invalid("missing record type"))?;
    if !matches!(kind,7|9) {return Err(invalid("unsupported record/union type"));}
    let is_union=kind==9;
    fields.sort_by_key(|field| field.position);
    let native_size = il.type_object_sizes.iter()
        .find(|layout| layout.owner == owner)
        .ok_or_else(|| invalid("record has no native EDG object size"))?.bytes;
    if !native_object_size_fits(native_size) {
        return Err(invalid("record has invalid native EDG object size"));
    }
    let native_alignment = il.type_object_sizes.iter()
        .find(|layout| layout.owner == owner)
        .ok_or_else(|| invalid("record has no native EDG alignment"))?.alignment;
    if native_alignment == 0 || !native_alignment.is_power_of_two() {
        return Err(invalid("record has invalid native EDG alignment"));
    }
    if native_size % native_alignment != 0 {
        return Err(invalid("record size is not a multiple of native alignment"));
    }
    let mut previous_end_bit = 0u128;
    for (index, field) in fields.iter().enumerate() {
        if field.position != index as u32 {
            return Err(invalid("record field positions are not contiguous"));
        }
        let access=scalar_memory_access(il,field.ty)?;
        let field_type=canonical_abi_type(il,field.ty)?;
        let def=il.types.iter().find(|t|t.id==field_type)
            .ok_or_else(||invalid("record field type missing"))?;
        let field_kind=semantic(4,def.kind);
        let is_bitfield=is_native_bitfield(field,field_kind);
        if field.name.is_empty() && !is_bitfield {
            return Err(invalid("anonymous/unnamed non-bitfield record member unsupported"));
        }
        if access==MemoryAccess::Ordinary {
            check_plain_storage_type(il,field.ty)?;
        } else {
            if is_bitfield {
                if access==MemoryAccess::Atomic {
                    return Err(invalid("atomic bitfield access unsupported"));
                }
                if field.bit_width!=0 && field.name.is_empty() {
                    return Err(invalid("qualified unnamed bitfield unsupported"));
                }
            } else {
                // Qualified scalar fields require the exact declared integer
                // storage to be naturally aligned.
                let size=*sizes.get(&field_type).ok_or_else(||invalid("missing validated field size"))?;
                if field_kind!=1 || !matches!(size,1|2|4|8) ||
                    native_alignment<size || field.byte_offset%size!=0 ||
                    il.type_object_sizes.iter().find(|l|l.owner==field_type)
                        .is_none_or(|l|l.bytes!=size || l.alignment==0 ||
                            !l.alignment.is_power_of_two() || l.alignment<size ||
                            size%l.alignment!=0) {
                    return Err(invalid("qualified field needs naturally aligned integer storage"));
                }
            }
        }
        let (end,bit_start,bit_end)=if is_bitfield {
            if field_kind!=1 {
                return Err(invalid("bitfield must have an integer type"));
            }
            let info=il.c_integer_types.iter().find(|t|t.id==field_type)
                .ok_or_else(||invalid("bitfield lacks EDG integer type"))?;
            if !matches!(info.bits,8|16|32|64) {
                return Err(invalid("unsupported native bitfield width/position"));
            }
            if field.bit_width==0 {
                if !field.name.is_empty() {
                    return Err(invalid("named zero-width bitfield unsupported"));
                }
                let bit_start=u128::from(field.byte_offset)*8+u128::from(field.bit_offset);
                (field.byte_offset,bit_start,bit_start)
            } else {
                // Validate the exact native layout, including volatile
                // storage-unit representability, before any lvalue is used.
                let _=checked_bitfield_layout(
                    il,field,native_alignment,native_size,access)?;
                let byte_count=u64::from((field.bit_offset+field.bit_width).div_ceil(8));
                let end=field.byte_offset.checked_add(byte_count)
                    .ok_or_else(||invalid("bitfield byte range overflows"))?;
                let bit_start=u128::from(field.byte_offset)*8+u128::from(field.bit_offset);
                let bit_end=bit_start+u128::from(field.bit_width);
                (end,bit_start,bit_end)
            }
        } else {
            if !matches!(field_kind,1|5|6|7|9) &&
                standard_float_bytes(il,field_type)?.is_none() {
                return Err(invalid("unsupported record field kind"));
            }
            let width=*sizes.get(&field_type).ok_or_else(||invalid("missing validated field size"))?;
            let end=field.byte_offset.checked_add(width)
                .ok_or_else(||invalid("record field offset overflows"))?;
            let start_bit=u128::from(field.byte_offset)*8;
            let end_bit=u128::from(end)*8;
            (end,start_bit,end_bit)
        };
        if is_union {
            // C unions share offset zero, including native bitfield members.
            if field.byte_offset!=0 {
                return Err(invalid("nonzero union member offset unsupported"));
            }
        } else {
            if bit_start<previous_end_bit {
                return Err(invalid("record fields overlap outside union"));
            }
            previous_end_bit=bit_end;
        }
        if end>native_size || bit_end>u128::from(native_size)*8 {
            return Err(invalid("record field exceeds native EDG object size"));
        }
    }
    Ok(native_size)
}
/// C aggregate assignment may copy padding and bitfield storage units as
/// bytes. Never copy a bitfield by reloading its *declared* integer type:
/// that would clobber adjacent fields and could overread a packed record.
fn checked_aggregate_copy_size(il:&Il,ty:crate::TypeId)->Result<u32,CodegenError> {
    // Validate every distinct by-value type, not every array occurrence.
    // A qualified typeref is checked before canonical identity deduplication.
    let root=canonical_abi_type(il,ty)?;
    let sizes=validated_layout_sizes(il,root)?;
    let bytes=u32::try_from(*sizes.get(&root).ok_or_else(||invalid("missing copy layout"))?)
        .map_err(|_|invalid("aggregate copy size is not representable"))?;
    if bytes==0 {return Err(invalid("empty aggregate copy"));}
    let mut fields_by_owner:HashMap<_,Vec<_>>=HashMap::new();
    for field in &il.record_fields {fields_by_owner.entry(field.owner).or_default().push(field);}
    let mut seen=HashSet::new();
    let mut work=vec![ty];
    while let Some(raw)=work.pop() {
        check_plain_storage_type(il,raw)?;
        let ty=canonical_abi_type(il,raw)?;
        if !seen.insert(ty) {continue;}
        let def=il.types.iter().find(|d|d.id==ty)
            .ok_or_else(||invalid("missing aggregate copy type"))?;
        match semantic(4,def.kind) {
            1|5=>{
                let abi=call_type_abi(il,ty)?;
                if !matches!(abi.bits,8|16|32|64) {
                    return Err(invalid("unsupported aggregate copy element width"));
                }
            }
            0=>{
                if standard_float_bytes(il,ty)?.is_none() {
                    return Err(invalid("unsupported aggregate copy element type"));
                }
            }
            6=>work.push(checked_native_pointer_element(il,ty)?),
            7|9=>{
                for field in fields_by_owner.get(&ty).ok_or_else(||invalid("missing copy fields"))? {
                    work.push(field.ty);
                }
            }
            _=>return Err(invalid("unsupported aggregate copy element type")),
        }
    }
    Ok(bytes)
}
#[cfg(test)]
fn has_native_bitfield(il:&Il,ty:crate::TypeId,depth:usize)
    ->Result<bool,CodegenError> {
    // Test oracle: traverse the validated aggregate graph for bitfields.
    enum Work { Visit(crate::TypeId,usize), Exit(crate::TypeId) }
    let mut active=HashSet::new();
    let mut work=vec![Work::Visit(ty,depth)];
    while let Some(frame)=work.pop() {
        let (ty,depth)=match frame {
            Work::Exit(ty)=>{active.remove(&ty);continue;}
            Work::Visit(ty,depth)=>(canonical_abi_type(il,ty)?,depth),
        };
        let def=il.types.iter().find(|t|t.id==ty)
            .ok_or_else(||invalid("missing aggregate type"))?;
        let kind=semantic(4,def.kind);
        if matches!(kind,6|7|9) && !active.insert(ty) {
            return Err(invalid("cyclic aggregate bitfield layout"));
        }
        match kind {
            6=>{
                let element=checked_native_pointer_element(il,ty)?;
                work.push(Work::Exit(ty));
                work.push(Work::Visit(element,depth));
            }
            7|9=>{
                let fields=checked_record_fields(il,ty)?;
                for field in &fields {
                    let field_ty=canonical_abi_type(il,field.ty)?;
                    let field_kind=il.types.iter().find(|t|t.id==field_ty)
                        .map(|t|semantic(4,t.kind)).unwrap_or(0);
                    if is_native_bitfield(field,field_kind) {
                        return Ok(true);
                    }
                }
                work.push(Work::Exit(ty));
                for field in fields.into_iter().rev() {
                    work.push(Work::Visit(field.ty,depth+1));
                }
            }
            _=>{}
        }
    }
    Ok(false)
}
/// Expand a supported value-semantic aggregate into scalar fields at native
/// byte offsets. This copies array elements and nested records without
/// touching indeterminate C struct padding. Test oracle only; production
/// copies use the complete validated object representation.
#[cfg(test)]
fn flattened_copy_fields(il:&Il,ty:crate::TypeId)
    ->Result<Vec<(CAbiInt,i64)>,CodegenError> {
    byte_size(il,ty)?;
    let mut out=Vec::new();
    flatten_copy_type(il,ty,0,0,&mut out)?;
    if out.is_empty() {return Err(invalid("aggregate has no copyable fields"));}
    Ok(out)
}
#[cfg(test)]
fn flatten_copy_type(
    il:&Il,ty:crate::TypeId,offset:u64,depth:usize,
    out:&mut Vec<(CAbiInt,i64)>,
) -> Result<(),CodegenError> {
    // Expand source-order scalar offsets only for small test fixtures.
    enum Work {
        Visit(crate::TypeId,u64,usize),
        Exit(crate::TypeId),
    }
    let mut active=HashSet::new();
    let mut work=vec![Work::Visit(ty,offset,depth)];
    while let Some(frame)=work.pop() {
        let (ty,offset,depth)=match frame {
            Work::Exit(ty)=>{active.remove(&ty);continue;}
            Work::Visit(ty,offset,depth)=>(ty,offset,depth),
        };
        check_plain_storage_type(il,ty)?;
        let ty=canonical_abi_type(il,ty)?;
        let def=il.types.iter().find(|d|d.id==ty)
            .ok_or_else(||invalid("missing aggregate copy type"))?;
        let kind=semantic(4,def.kind);
        if matches!(kind,6|7) && !active.insert(ty) {
            return Err(invalid("cyclic aggregate copy type"));
        }
        match kind {
            1|5=>{
                let field_offset=i64::try_from(offset)
                    .map_err(|_|invalid("aggregate copy offset overflow"))?;
                let abi=call_type_abi(il,ty)?;
                if !matches!(abi.bits,8|16|32|64) {
                    return Err(invalid("unsupported aggregate copy element width"));
                }
                out.push((abi,field_offset));
            }
            6=>{
                let element=checked_native_pointer_element(il,ty)?;
                let count=il.array_bounds.iter().find(|b|b.array==ty)
                    .ok_or_else(||invalid("aggregate array lacks fixed bound"))?.elements;
                if count==0 {
                    return Err(invalid("aggregate copy array bound unsupported"));
                }
                let stride=byte_size(il,element)?;
                work.push(Work::Exit(ty));
                for i in (0..count).rev() {
                    let delta=i.checked_mul(stride)
                        .ok_or_else(||invalid("aggregate copy stride overflow"))?;
                    let member=offset.checked_add(delta)
                        .ok_or_else(||invalid("aggregate copy address overflow"))?;
                    work.push(Work::Visit(element,member,depth));
                }
            }
            7=>{
                let fields=checked_record_fields(il,ty)?;
                work.push(Work::Exit(ty));
                for field in fields.into_iter().rev() {
                    let member=offset.checked_add(field.byte_offset)
                        .ok_or_else(||invalid("nested record field offset overflow"))?;
                    work.push(Work::Visit(field.ty,member,depth+1));
                }
            }
            _=>return Err(invalid("unsupported aggregate copy element type")),
        }
    }
    Ok(())
}
/// The native EDG bridge uses role 1 for pointer pointees and role 2
/// for array elements. Return the *raw* element TypeId so users that care
/// about qualifiers can inspect native typeref metadata before stripping it.
fn checked_native_pointer_element(
    il:&Il, ty:crate::TypeId,
) -> Result<crate::TypeId,CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("missing pointer/array type"))?;
    let expected_role=match semantic(4,def.kind) {
        5=>1, // tk_pointer
        6=>2, // tk_array
        _=>return Err(invalid("expected pointer/array type")),
    };
    if def.related_role!=Some(expected_role) {
        return Err(invalid("pointer/array lacks native pointee/element relation"));
    }
    def.related.ok_or_else(||invalid("missing pointed-to/array element type"))
}
fn checked_pointer_element_type(
    il:&Il, ty:crate::TypeId,
) -> Result<crate::TypeId,CodegenError> {
    canonical_abi_type(il,checked_native_pointer_element(il,ty)?)
}
fn pointer_stride(il:&Il, ty:crate::TypeId) -> Result<u64,CodegenError> {
    byte_size(il,checked_pointer_element_type(il,ty)?)
}
/// A pointer difference is measured in elements of one compatible complete
/// object type. Comparing only stride would also accept incompatible C
/// pointers (e.g. int* minus unsigned*), yielding a plausible wrong value.
/// C pointer equality permits a void* and an object pointer; ordering
/// comparisons require matching object pointee types.  Do not turn
/// incompatible pointer types into plausible raw unsigned comparisons.
fn checked_pointer_comparison(
    il:&Il,lhs:crate::TypeId,rhs:crate::TypeId,op:u32,
) -> Result<(),CodegenError> {
    if !matches!(op,5..=10) {
        return Err(invalid("unsupported pointer comparison operator"));
    }
    let pointee=|ty| -> Result<(crate::TypeId,u32),CodegenError> {
        let element=checked_pointer_element_type(il,ty)?;
        let kind=il.types.iter().find(|d|d.id==element)
            .map(|d|semantic(4,d.kind))
            .ok_or_else(||invalid("pointer comparison pointee type missing"))?;
        Ok((element,kind))
    };
    let (left,left_kind)=pointee(lhs)?;
    let (right,right_kind)=pointee(rhs)?;
    let equality=matches!(op,5|6);
    if left==right {
        if !equality && matches!(left_kind,2|4) {
            return Err(invalid("relational comparison of function/void pointers unsupported"));
        }
        return Ok(());
    }
    // ISO C permits equality between void* and any object pointer.
    // A function pointer cannot be converted to/from void* by this rule.
    if equality && ((left_kind==4 && right_kind!=2) ||
                    (right_kind==4 && left_kind!=2)) {
        return Ok(());
    }
    Err(invalid("incompatible pointer comparison pointee types"))
}
fn pointer_difference_stride(
    il:&Il,lhs:crate::TypeId,rhs:crate::TypeId,
) -> Result<u64,CodegenError> {
    let lhs_element=checked_pointer_element_type(il,lhs)?;
    let rhs_element=checked_pointer_element_type(il,rhs)?;
    if lhs_element!=rhs_element {
        return Err(invalid("pointer difference has incompatible pointee types"));
    }
    pointer_stride(il,lhs)
}
/// This reference backend uses LP64, where ptrdiff_t is a signed 64-bit
/// integer; fail closed if imported native EDG expression metadata disagrees.
fn checked_ptrdiff_result(ty:CAbiInt) -> Result<(),CodegenError> {
    if ty.bits!=64 || !ty.signed || ty.is_bool {
        return Err(invalid("pointer difference result is not signed LP64 ptrdiff_t"));
    }
    Ok(())
}
fn expression_type_id(graph:&Graph,id:ExpressionId) -> Result<crate::TypeId,CodegenError> {
    graph.expression(id).and_then(|n| n.data.type_id)
        .ok_or_else(|| invalid("missing typed pointer expression"))
}
fn is_pointer_like(il:&Il,ty:crate::TypeId) -> Result<bool,CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    Ok(il.types.iter().any(|t|t.id==ty && matches!(semantic(4,t.kind),5|6)))
}
/// Resolve a native named bitfield by field symbol identity. The address
/// used by the resulting IR is the first occupied byte, not a C address-of
/// operation (C prohibits taking the address of a bitfield).
fn selected_bitfield(
    graph:&Graph,id:ExpressionId,il:&Il,catalog:&LoweringCatalog<'_>,
)->Result<Option<BitFieldLayout>,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing bitfield expression"))?;
    if matches!(semantic(2,node.data.kind),12|13) {
        let selected=selected_choice_operand(graph,id,il,catalog)?;
        return selected_bitfield(graph,selected,il,catalog);
    }
    if semantic(2,node.data.kind)!=3 {return Ok(None);}
    let op=node.data.operator.map(|v|semantic(3,v)).unwrap_or(0);
    if !matches!(op,52|53) || node.operands.len()!=2 {return Ok(None);}
    let field_node=graph.expression(node.operands[1])
        .ok_or_else(||invalid("missing EDG bitfield identity"))?;
    if semantic(2,field_node.data.kind)!=5 || !field_node.operands.is_empty() {
        return Err(invalid("invalid EDG field designator"));
    }
    let symbol=field_node.data.symbol_id
        .ok_or_else(||invalid("missing EDG bitfield symbol"))?;
    let base_type=canonical_abi_type(il,expression_type_id(graph,node.operands[0])?)?;
    let owner=if op==52 {base_type} else {
        let pointer=il.types.iter().find(|t|t.id==base_type &&
            semantic(4,t.kind)==5).ok_or_else(||invalid("bitfield arrow needs pointer"))?;
        canonical_abi_type(il,pointer.related
            .ok_or_else(||invalid("bitfield pointer missing target"))?)?
    };
    if !il.types.iter().any(|t|t.id==owner &&
        matches!(semantic(4,t.kind),7|9)) {
        return Err(invalid("bitfield owner is not a record/union"));
    }
    let fields=checked_record_fields(il,owner)?;
    let field=fields.into_iter().find(|f|f.symbol==symbol)
        .ok_or_else(||invalid("unknown EDG record field identity"))?;
    let ty=canonical_abi_type(il,field.ty)?;
    let field_kind=il.types.iter().find(|t|t.id==ty)
        .map(|t|semantic(4,t.kind))
        .ok_or_else(||invalid("bitfield field type missing"))?;
    if !is_native_bitfield(field,field_kind) {return Ok(None);}
    if field.name.is_empty() {
        return Err(invalid("anonymous bitfield is not addressable"));
    }
    if field.bit_width==0 {
        return Err(invalid("zero-width bitfield is not addressable"));
    }
    if ty!=canonical_abi_type(il,expression_type_id(graph,id)?)? {
        return Err(invalid("bitfield expression/field types disagree"));
    }
    let info=il.c_integer_types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("bitfield integer type is missing"))?;
    if info.is_bool {return Err(invalid("boolean bitfield unsupported"));}
    let total=field.bit_offset+field.bit_width;
    if total==0 || total>64 || field.bit_width>64 {
        return Err(invalid("native bitfield exceeds supported width"));
    }
    let access=scalar_memory_access(il,field.ty)?;
    if access==MemoryAccess::Atomic {
        return Err(invalid("atomic bitfield access unsupported"));
    }
    let layout=il.type_object_sizes.iter().find(|l|l.owner==owner)
        .ok_or_else(||invalid("bitfield owner lacks native layout"))?;
    Ok(Some(checked_bitfield_layout(
        il,field,layout.alignment,layout.bytes,access)?))
}
/// Narrow unsigned bitfields promote to signed int when the value range
/// fits in int. Using the underlying unsigned C type would give the wrong
/// division/remainder and signed shifts for expressions such as b /= -2.
fn bitfield_promoted_type(layout:BitFieldLayout,base:CAbiInt)->CAbiInt {
    if layout.width<32 {
        CAbiInt {bits:32,signed:true,is_bool:false}
    } else {promoted_integer_type(base)}
}
/// True for C struct/union expressions that designate storage rather than
/// producing a new rvalue object. Parentheses preserve lvalue-ness; casts
/// and other aggregate-valued operators are handled as values.
fn record_lvalue_expression(graph:&Graph,id:ExpressionId)->bool {
    let Some(node)=graph.expression(id) else {return false;};
    match semantic(2,node.data.kind) {
        2=>true,
        3=>{
            let op=node.data.operator.map(|op|semantic(3,op)).unwrap_or(0);
            match op {
                11 if node.operands.len()==1 =>
                    record_lvalue_expression(graph,node.operands[0]),
                44|45|52|53=>true,
                _=>false,
            }
        }
        _=>false,
    }
}
/// Lower an aggregate-valued expression to the address of an object holding
/// its exact value. Struct/union assignment copies the complete representation
/// (including padding) with overlap-safe semantics and yields the assigned
/// object's address. Conditional arms are evaluated lazily; comma operands are
/// evaluated left-to-right. Small packed aggregate call results are unpacked
/// into exact-size temporary storage so they remain addressable C values.
fn lower_aggregate_value(
    graph:&Graph,id:ExpressionId,params:&SymbolSlots<crate::SymbolId>,
    locals:&SymbolSlots<&crate::LocalVariable>,il:&Il,catalog:&LoweringCatalog<'_>,
) -> Result<(u32,Expr),CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing aggregate value"))?;
    let ty=expression_type_id(graph,id)?;
    let bytes=catalog.record_size(il,ty)?.ok_or_else(||
        invalid("aggregate value expression has non-struct/union type"))?;
    let canonical=catalog.canonical(il,ty)?;
    let value=match semantic(2,node.data.kind) {
        2=>lower_address(graph,id,params,locals,il,catalog)?,
        3=>{
            let op=node.data.operator.map(|op|semantic(3,op)).unwrap_or(0);
            match op {
                11|16|57 if node.operands.len()==1 => {
                    let operand=node.operands[0];
                    let operand_ty=catalog.canonical(il,
                        expression_type_id(graph,operand)?)?;
                    if operand_ty!=canonical {
                        return Err(invalid("aggregate conversion changes record type"));
                    }
                    return lower_aggregate_value(graph,operand,params,locals,il,catalog);
                }
                18 if node.operands.len()==2 => {
                    let left=node.operands[0];
                    let right=node.operands[1];
                    for &operand in &[left,right] {
                        if catalog.canonical(il,expression_type_id(graph,operand)?)?!=canonical {
                            return Err(invalid("aggregate assignment operands have different types"));
                        }
                    }
                    let dst=lower_address(graph,left,params,locals,il,catalog)?;
                    let (src_bytes,src)=lower_aggregate_value(
                        graph,right,params,locals,il,catalog)?;
                    if src_bytes!=bytes {
                        return Err(invalid("aggregate assignment source size mismatch"));
                    }
                    Expr::CopyBytes(bytes,Box::new(dst),Box::new(src))
                }
                25 if node.operands.len()==3 => {
                    for &arm in &node.operands[1..] {
                        if catalog.canonical(il,expression_type_id(graph,arm)?)?!=canonical {
                            return Err(invalid("aggregate conditional arms have different types"));
                        }
                    }
                    let condition=lower_c_expression(
                        graph,node.operands[0],params,locals,il,catalog)?;
                    let (_,yes)=lower_aggregate_value(
                        graph,node.operands[1],params,locals,il,catalog)?;
                    let (_,no)=lower_aggregate_value(
                        graph,node.operands[2],params,locals,il,catalog)?;
                    Expr::Conditional(Box::new(condition),Box::new(yes),Box::new(no))
                }
                26 if node.operands.len()==2 => {
                    let left=node.operands[0];
                    let right=node.operands[1];
                    if catalog.canonical(il,expression_type_id(graph,right)?)?!=canonical {
                        return Err(invalid("aggregate comma result type mismatch"));
                    }
                    let left_expr=if catalog.record_size(il,
                        expression_type_id(graph,left)?)?.is_some() {
                        lower_aggregate_value(graph,left,params,locals,il,catalog)?.1
                    } else {
                        lower_c_expression(graph,left,params,locals,il,catalog)?
                    };
                    let (_,right_expr)=lower_aggregate_value(
                        graph,right,params,locals,il,catalog)?;
                    Expr::Sequence(Box::new(left_expr),Box::new(right_expr))
                }
                44|45|52|53 => {
                    lower_address(graph,id,params,locals,il,catalog)?
                }
                54 => {
                    let aggregate=target::ABI.classify_aggregate(il,ty)?;
                    if aggregate.map(u32::from)!=Some(bytes) {
                        return Err(invalid("aggregate call result ABI type/size mismatch"));
                    }
                    let call=lower_c_expression(graph,id,params,locals,il,catalog)?;
                    if bytes>8 {
                        call
                    } else {
                        let width=u8::try_from(bytes)
                            .map_err(|_|invalid("packed aggregate width overflow"))?;
                        Expr::MaterializeAggregate(width,Box::new(call))
                    }
                }
                _=>return Err(invalid(format!(
                    "unsupported aggregate value operator {op} at {}:{}:{}",
                    node.data.function,node.data.statement_path,node.data.path))),
            }
        }
        _=>return Err(invalid(format!(
            "unsupported aggregate value expression kind {} at {}:{}:{}",
            node.data.kind,node.data.function,node.data.statement_path,node.data.path))),
    };
    Ok((bytes,value))
}
#[derive(Clone)]
struct NativeAggregateInitReloc {
    offset:usize,
    target:crate::SymbolId,
    addend:i64,
    routine:bool,
}
struct NativeConstantWalk<'a> {
    il:&'a Il,
    function:&'a str,
    statement:&'a str,
    nodes:HashMap<&'a str,&'a crate::NativeCtorConstantNode>,
    addresses:&'a [crate::ConstantAddress],
    routines:&'a [crate::ConstantRoutineAddress],
    bytes:Vec<u8>,
    relocations:Vec<NativeAggregateInitReloc>,
}
struct ResolvedNativeValue<'a> {
    node:&'a crate::NativeCtorConstantNode,
    ty:crate::TypeId,
    offset:usize,
    next:usize,
}
fn native_payload_bits(payload:Option<crate::NativeCtorConstantPayload>)->Option<u64> {
    match payload? {
        crate::NativeCtorConstantPayload::Unsigned(v)=>Some(v),
        crate::NativeCtorConstantPayload::Signed(v)=>Some(v as u64),
    }
}
fn native_payload_unsigned(payload:Option<crate::NativeCtorConstantPayload>)->Option<u64> {
    match payload? {
        crate::NativeCtorConstantPayload::Unsigned(v)=>Some(v),
        crate::NativeCtorConstantPayload::Signed(v)=>u64::try_from(v).ok(),
    }
}
impl<'a> NativeConstantWalk<'a> {
    fn canonical_kind(&self,ty:crate::TypeId)->Result<(crate::TypeId,u32),CodegenError> {
        let canonical=canonical_abi_type(self.il,ty)?;
        let kind=self.il.types.iter().find(|t|t.id==canonical)
            .map(|t|semantic(4,t.kind))
            .ok_or_else(||invalid("missing native constant subobject type"))?;
        Ok((canonical,kind))
    }
    fn children(&self,node:&'a crate::NativeCtorConstantNode)
        ->Result<Vec<&'a crate::NativeCtorConstantNode>,CodegenError> {
        let mut children=Vec::new();
        for i in 0..node.child_count {
            let path=format!("{}.{}",node.path,i);
            children.push(*self.nodes.get(path.as_str())
                .ok_or_else(||invalid("incomplete native constant aggregate tree"))?);
        }
        Ok(children)
    }
    fn array_layout(&self,canonical:crate::TypeId)
        ->Result<(crate::TypeId,u64,u64),CodegenError> {
        let (_,kind)=self.canonical_kind(canonical)?;
        if kind!=6 {return Err(invalid("native constant array designator on non-array"));}
        let element=checked_native_pointer_element(self.il,canonical)?;
        let count=self.il.array_bounds.iter().find(|b|b.array==canonical)
            .ok_or_else(||invalid("native constant array lacks bound"))?.elements;
        let stride=byte_size(self.il,element)?;
        Ok((element,u64::from(count),stride))
    }
    fn field_of(&self,canonical:crate::TypeId,symbol:crate::SymbolId)
        ->Result<(usize,&'a crate::RecordField),CodegenError> {
        let (_,kind)=self.canonical_kind(canonical)?;
        if !matches!(kind,7|9) {
            return Err(invalid("native constant field designator on non-record"));
        }
        let fields=checked_record_fields(self.il,canonical)?;
        for (index,field) in fields.iter().enumerate() {
            if field.symbol==symbol {return Ok((index,*field));}
        }
        Err(invalid("native constant designator names unknown field"))
    }
    fn write_bytes(&mut self,offset:usize,bits:u64,width:usize)
        ->Result<(),CodegenError> {
        let end=offset.checked_add(width)
            .ok_or_else(||invalid("native constant leaf offset overflow"))?;
        if width==0 || end>self.bytes.len() {
            return Err(invalid("native constant leaf exceeds object bounds"));
        }
        for i in 0..width {
            self.bytes[offset+i]=(bits>>(8*i)) as u8;
        }
        Ok(())
    }
    fn resolve_designators(&self,children:&[&'a crate::NativeCtorConstantNode],
        mut next:usize,mut ty:crate::TypeId,mut offset:usize)
        ->Result<ResolvedNativeValue<'a>,CodegenError> {
        while let Some(node)=children.get(next).copied() {
            if node.family!=3 {break;}
            if node.flags&!3!=0 || node.flags&1!=0 {
                return Err(invalid("unsupported native constant designator"));
            }
            let value=native_payload_unsigned(node.payload)
                .ok_or_else(||invalid("native constant designator lacks target"))?;
            if node.flags&2!=0 {
                let symbol=crate::SymbolId(u32::try_from(value)
                    .map_err(|_|invalid("native field designator id overflow"))?);
                let (canonical,_)=self.canonical_kind(ty)?;
                let (_,field)=self.field_of(canonical,symbol)?;
                if field.bit_width!=0 || field.bit_offset!=0 {
                    return Err(invalid("structured bitfield aggregate initializer unsupported"));
                }
                let field_offset=usize::try_from(field.byte_offset)
                    .map_err(|_|invalid("native field designator offset overflow"))?;
                offset=offset.checked_add(field_offset)
                    .ok_or_else(||invalid("native field designator offset overflow"))?;
                ty=field.ty;
            } else {
                let (canonical,kind)=self.canonical_kind(ty)?;
                if kind!=6 {return Err(invalid("native array designator on non-array"));}
                let (element,count,stride)=self.array_layout(canonical)?;
                if value>=count {return Err(invalid("native array designator out of bounds"));}
                let delta=value.checked_mul(stride)
                    .ok_or_else(||invalid("native array designator offset overflow"))?;
                let delta=usize::try_from(delta)
                    .map_err(|_|invalid("native array designator offset overflow"))?;
                offset=offset.checked_add(delta)
                    .ok_or_else(||invalid("native array designator offset overflow"))?;
                ty=element;
            }
            next=next.checked_add(1)
                .ok_or_else(||invalid("native designator chain overflow"))?;
        }
        let node=children.get(next).copied()
            .ok_or_else(||invalid("native designator lacks value"))?;
        let next=next.checked_add(1)
            .ok_or_else(||invalid("native initializer index overflow"))?;
        Ok(ResolvedNativeValue{node,ty,offset,next})
    }
    fn apply_value(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,offset:usize)->Result<(),CodegenError> {
        match node.family {
            0=>self.apply_address_leaf(node,ty,offset),
            1=>self.apply_aggregate(node,ty,offset),
            2=>self.apply_repeat(node,ty,offset),
            3=>Err(invalid("unconsumed native constant designator")),
            4=>self.apply_integer_leaf(node,ty,offset),
            5=>Err(invalid("dynamic leaf in native constant aggregate tree unsupported")),
            6=>self.apply_float_leaf(node,ty,offset),
            _=>Err(invalid("unsupported native constant leaf family")),
        }
    }
    fn apply_address_leaf(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,offset:usize)->Result<(),CodegenError> {
        let (canonical,kind)=self.canonical_kind(ty)?;
        let valid_target=if kind==5 {
            byte_size(self.il,canonical)?==8
        } else if kind==1 {
            self.il.c_integer_types.iter().find(|i|i.id==canonical)
                .is_some_and(|i|i.bits==64) && byte_size(self.il,canonical)?==8
        } else {false};
        if !valid_target {
            return Err(invalid("native address leaf target must be 8-byte pointer/integer"));
        }
        let path=format!("aggregate:{}",node.path);
        let key=|function:&str,statement:&str,address_path:&str|
            function==self.function && statement==self.statement &&
            address_path==path.as_str();
        let relocation=if let Some(address)=self.addresses.iter()
            .find(|a|key(&a.function,&a.statement_path,&a.path)) {
            NativeAggregateInitReloc {offset,target:address.symbol,
                addend:address.byte_offset,routine:false}
        } else if let Some(routine)=self.routines.iter()
            .find(|a|key(&a.function,&a.statement_path,&a.path)) {
            NativeAggregateInitReloc {offset,target:routine.symbol,
                addend:0,routine:true}
        } else {
            return Err(invalid("native aggregate address leaf lacks source identity"));
        };
        let end=offset.checked_add(8)
            .ok_or_else(||invalid("native address leaf offset overflow"))?;
        if end>self.bytes.len() {
            return Err(invalid("native address leaf exceeds object bounds"));
        }
        if self.relocations.iter().any(|r| {
            let r_end=r.offset.saturating_add(8);
            offset<r_end && r.offset<end
        }) {
            return Err(invalid("overlapping native aggregate address relocations"));
        }
        if self.bytes[offset..end].iter().any(|&b|b!=0) {
            return Err(invalid("native address leaf overwrites nonzero object bytes"));
        }
        self.relocations.push(relocation);
        Ok(())
    }
    fn apply_bitfield_leaf(&mut self,node:&'a crate::NativeCtorConstantNode,
        field:&crate::RecordField,ty:crate::TypeId,base:usize)
        ->Result<(),CodegenError> {
        let canonical=self.canonical_kind(ty)?.0;
        let info=self.il.c_integer_types.iter().find(|i|i.id==canonical)
            .ok_or_else(||invalid("native bitfield leaf lacks integer type"))?;
        if !matches!(info.bits,8|16|32|64) {
            return Err(invalid("unsupported native bitfield integer width"));
        }
        if let Some(source)=node.ty {
            if self.canonical_kind(source)?.0!=canonical {
                return Err(invalid("native bitfield leaf disagrees with field type"));
            }
        }
        if node.family!=4 || node.child_count!=0 {
            return Err(invalid("native bitfield leaf is not a constant integer"));
        }
        let bits=native_payload_bits(node.payload)
            .ok_or_else(||invalid("native bitfield leaf lacks payload"))?;
        let width=usize::try_from(field.bit_width)
            .map_err(|_|invalid("native bitfield width overflow"))?;
        let remainder=usize::try_from(field.bit_offset)
            .map_err(|_|invalid("native bitfield offset overflow"))?;
        if width==0 || width>64 || remainder>=8 {
            return Err(invalid("unsupported native bitfield width/offset"));
        }
        let byte_offset=base.checked_add(usize::try_from(field.byte_offset)
            .map_err(|_|invalid("native bitfield byte offset overflow"))?)
            .ok_or_else(||invalid("native bitfield byte offset overflow"))?;
        let count=(remainder.checked_add(width)
            .ok_or_else(||invalid("native bitfield extent overflow"))?+7)/8;
        let end=byte_offset.checked_add(count)
            .ok_or_else(||invalid("native bitfield extent overflow"))?;
        if end>self.bytes.len() {
            return Err(invalid("native bitfield exceeds object bounds"));
        }
        for i in 0..width {
            let bit=remainder+i;
            let index=byte_offset+bit/8;
            let mask=1u8<<(bit%8);
            if (bits>>i)&1!=0 {self.bytes[index]|=mask;}
            else {self.bytes[index]&=!mask;}
        }
        Ok(())
    }
    fn apply_integer_leaf(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,offset:usize)->Result<(),CodegenError> {
        let (canonical,kind)=self.canonical_kind(ty)?;
        if let Some(source)=node.ty {
            if self.canonical_kind(source)?.0!=canonical {
                return Err(invalid("native constant integer leaf disagrees with subobject type"));
            }
        }
        let bits=native_payload_bits(node.payload)
            .ok_or_else(||invalid("native constant integer leaf lacks payload"))?;
        if kind==1 {
            let info=self.il.c_integer_types.iter().find(|i|i.id==canonical)
                .ok_or_else(||invalid("native constant integer leaf lacks C integer type"))?;
            if !matches!(info.bits,8|16|32|64) {
                return Err(invalid("unsupported native constant integer width"));
            }
            let width=usize::from(info.bits/8);
            let mask=if info.bits==64 {u64::MAX} else {(1u64<<info.bits)-1};
            self.write_bytes(offset,bits&mask,width)
        } else if kind==5 {
            if bits!=0 {return Err(invalid("nonzero integer pointer constant leaf unsupported"));}
            self.write_bytes(offset,0,8)
        } else {
            Err(invalid("native constant integer leaf targets unsupported type"))
        }
    }
    fn apply_float_leaf(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,offset:usize)->Result<(),CodegenError> {
        let (canonical,kind)=self.canonical_kind(ty)?;
        if kind!=0 {
            return Err(invalid("native float leaf targets non-float type"));
        }
        let width=standard_float_bytes(self.il,canonical)?
            .ok_or_else(||invalid("native float leaf targets unsupported float type"))?;
        if node.family!=6 || node.child_count!=0 {
            return Err(invalid("native float leaf is not a constant float"));
        }
        if node.flags!=0 {
            return Err(invalid("native float leaf lacks exact IEEE image"));
        }
        if let Some(source)=node.ty {
            if self.canonical_kind(source)?.0!=canonical {
                return Err(invalid("native float leaf disagrees with subobject type"));
            }
        }
        let bits=native_payload_bits(node.payload)
            .ok_or_else(||invalid("native float leaf lacks payload"))?;
        if width<8 && bits>>(u32::from(width)*8)!=0 {
            return Err(invalid("native float leaf payload exceeds width"));
        }
        self.write_bytes(offset,bits,usize::from(width))
    }
    fn apply_repeat(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,offset:usize)->Result<(),CodegenError> {
        if node.child_count!=1 || node.flags!=0 {
            return Err(invalid("unsupported native constant repetition shape"));
        }
        let (canonical,kind)=self.canonical_kind(ty)?;
        if kind!=6 {return Err(invalid("native constant repetition on non-array"));}
        let count=native_payload_unsigned(node.payload)
            .ok_or_else(||invalid("native constant repetition lacks count"))?;
        let (element,array_count,stride)=self.array_layout(canonical)?;
        if count==0 || count>array_count {
            return Err(invalid("native constant repetition exceeds array bound"));
        }
        let child_path=format!("{}.0",node.path);
        let child=*self.nodes.get(child_path.as_str())
            .ok_or_else(||invalid("native constant repetition lacks value"))?;
        for index in 0..count {
            let delta=index.checked_mul(stride)
                .ok_or_else(||invalid("native repeat offset overflow"))?;
            let delta=usize::try_from(delta)
                .map_err(|_|invalid("native repeat offset overflow"))?;
            let member=offset.checked_add(delta)
                .ok_or_else(||invalid("native repeat offset overflow"))?;
            self.apply_value(child,element,member)?;
        }
        Ok(())
    }
    fn apply_aggregate(&mut self,node:&'a crate::NativeCtorConstantNode,
        ty:crate::TypeId,base:usize)->Result<(),CodegenError> {
        let (canonical,kind)=self.canonical_kind(ty)?;
        let children=self.children(node)?;
        if kind==6 {
            let (element,count,stride)=self.array_layout(canonical)?;
            let mut index=0u64;
            let mut cursor=0usize;
            while cursor<children.len() {
                let child=children[cursor];
                if child.family==2 {
                    if child.child_count!=1 || child.flags!=0 {
                        return Err(invalid("unsupported native constant array repetition"));
                    }
                    let repeat=native_payload_unsigned(child.payload)
                        .ok_or_else(||invalid("native array repetition lacks count"))?;
                    let end=index.checked_add(repeat)
                        .ok_or_else(||invalid("native array repetition overflow"))?;
                    if repeat==0 || end>count {
                        return Err(invalid("native array repetition exceeds array bound"));
                    }
                    let child_path=format!("{}.0",child.path);
                    let value=*self.nodes.get(child_path.as_str())
                        .ok_or_else(||invalid("native array repetition lacks value"))?;
                    for position in index..end {
                        let delta=position.checked_mul(stride)
                            .ok_or_else(||invalid("native array item offset overflow"))?;
                        let delta=usize::try_from(delta)
                            .map_err(|_|invalid("native array item offset overflow"))?;
                        let offset=base.checked_add(delta)
                            .ok_or_else(||invalid("native array item offset overflow"))?;
                        self.apply_value(value,element,offset)?;
                    }
                    index=end;
                    cursor+=1;
                } else if child.family==3 {
                    if child.flags&!3!=0 || child.flags&1!=0 || child.flags&2!=0 {
                        return Err(invalid("unsupported native array designator"));
                    }
                    let selected=native_payload_unsigned(child.payload)
                        .ok_or_else(||invalid("native array designator lacks index"))?;
                    if selected>=count {
                        return Err(invalid("native array designator out of bounds"));
                    }
                    let delta=selected.checked_mul(stride)
                        .ok_or_else(||invalid("native array designator offset overflow"))?;
                    let delta=usize::try_from(delta)
                        .map_err(|_|invalid("native array designator offset overflow"))?;
                    let offset=base.checked_add(delta)
                        .ok_or_else(||invalid("native array designator offset overflow"))?;
                    let resolved=self.resolve_designators(&children,cursor+1,
                        element,offset)?;
                    self.apply_value(resolved.node,resolved.ty,resolved.offset)?;
                    index=selected+1;
                    cursor=resolved.next;
                } else {
                    if index>=count {
                        return Err(invalid("too many native constant array items"));
                    }
                    let delta=index.checked_mul(stride)
                        .ok_or_else(||invalid("native array item offset overflow"))?;
                    let delta=usize::try_from(delta)
                        .map_err(|_|invalid("native array item offset overflow"))?;
                    let offset=base.checked_add(delta)
                        .ok_or_else(||invalid("native array item offset overflow"))?;
                    self.apply_value(child,element,offset)?;
                    index+=1;
                    cursor+=1;
                }
            }
            return Ok(());
        }
        if !matches!(kind,7|9) {
            return Err(invalid("native constant aggregate targets non-aggregate type"));
        }
        let fields=checked_record_fields(self.il,canonical)?;
        let is_union=kind==9;
        let mut field_index=0usize;
        let mut cursor=0usize;
        while cursor<children.len() {
            let child=children[cursor];
            if child.family==3 {
                if child.flags&!3!=0 || child.flags&1!=0 || child.flags&2==0 {
                    return Err(invalid("unsupported native record designator"));
                }
                let value=native_payload_unsigned(child.payload)
                    .ok_or_else(||invalid("native field designator lacks field"))?;
                let symbol=crate::SymbolId(u32::try_from(value)
                    .map_err(|_|invalid("native field designator overflow"))?);
                let first=fields.iter().position(|f|f.symbol==symbol)
                    .ok_or_else(||invalid("native field designator out of scope"))?;
                let field=fields[first];
                if field.bit_width!=0 || field.bit_offset!=0 {
                    let value=*children.get(cursor+1)
                        .ok_or_else(||invalid("native bitfield designator lacks value"))?;
                    self.apply_bitfield_leaf(value,field,field.ty,base)?;
                    field_index=first+1;
                    cursor+=2;
                    continue;
                }
                let offset=base.checked_add(usize::try_from(field.byte_offset)
                    .map_err(|_|invalid("native field offset overflow"))?)
                    .ok_or_else(||invalid("native field offset overflow"))?;
                let resolved=self.resolve_designators(&children,cursor+1,
                    field.ty,offset)?;
                self.apply_value(resolved.node,resolved.ty,resolved.offset)?;
                field_index=first+1;
                cursor=resolved.next;
            } else {
                if is_union && field_index!=0 {
                    return Err(invalid("positional union structured initializer unsupported"));
                }
                let field=*fields.get(field_index)
                    .ok_or_else(||invalid("too many native constant record items"))?;
                if field.bit_width!=0 || field.bit_offset!=0 {
                    self.apply_bitfield_leaf(child,field,field.ty,base)?;
                    field_index+=1;
                    cursor+=1;
                    continue;
                }
                let offset=base.checked_add(usize::try_from(field.byte_offset)
                    .map_err(|_|invalid("native field offset overflow"))?)
                    .ok_or_else(||invalid("native field offset overflow"))?;
                self.apply_value(child,field.ty,offset)?;
                field_index+=1;
                cursor+=1;
            }
        }
        Ok(())
    }
}
fn structured_constant_initializer(
    il:&Il, graph:&Graph, function:&str, statement:&str,
    target_ty:crate::TypeId, size:usize,
) -> Result<Option<(Vec<u8>,Vec<NativeAggregateInitReloc>)>,CodegenError> {
    let routine=graph.routine_for_function(function)
        .ok_or_else(||invalid("missing routine for native constant initializer"))?;
    let mut nodes=HashMap::new();
    for node in &il.native_ctor_constant_nodes {
        if node.routine!=routine || node.position!=0 || node.context!=1 ||
           node.owner_statement.as_deref()!=Some(statement) ||
           node.owner_expression.is_some() {continue;}
        if nodes.insert(node.path.as_str(),node).is_some() {
            return Err(invalid("duplicate native constant aggregate node"));
        }
    }
    if !nodes.contains_key("0") {return Ok(None);}
    let mut walk=NativeConstantWalk{
        il,function,statement,nodes,addresses:&il.constant_addresses,
        routines:&il.constant_routine_addresses,
        bytes:vec![0u8;size],relocations:Vec::new(),
    };
    let root=*walk.nodes.get("0").expect("checked root presence");
    walk.apply_value(root,target_ty,0)?;
    // Relocation slots must remain zero in the base image and disjoint; the
    // runtime stores are emitted immediately after the base image copy.
    let mut occupied:Vec<(usize,usize)>=Vec::new();
    for relocation in &walk.relocations {
        let end=relocation.offset.checked_add(8)
            .ok_or_else(||invalid("native aggregate relocation offset overflow"))?;
        if end>walk.bytes.len() ||
           walk.bytes[relocation.offset..end].iter().any(|&b|b!=0) {
            return Err(invalid("native aggregate relocation does not own zeroed bytes"));
        }
        if occupied.iter().any(|&(start,other_end)|
            relocation.offset<other_end && start<end) {
            return Err(invalid("overlapping native aggregate relocations"));
        }
        occupied.push((relocation.offset,end));
    }
    Ok(Some((walk.bytes,walk.relocations)))
}
fn emit_structured_aggregate_initializer(
    index:usize,bytes:Vec<u8>,relocations:&[NativeAggregateInitReloc],
    params:&SymbolSlots<crate::SymbolId>,locals:&SymbolSlots<&crate::LocalVariable>,
    il:&Il,catalog:&LoweringCatalog<'_>,
) -> Result<Vec<Stmt>,CodegenError> {
    if !valid_aggregate_image_len(bytes.len()) {
        return Err(invalid("structured aggregate initializer cannot be represented by a stack slot"));
    }
    let mut body=vec![Stmt::InitializeAggregate(index,bytes)];
    for relocation in relocations {
        let address=if relocation.offset==0 {
            Expr::AddressLocal(index)
        } else {
            let offset=i64::try_from(relocation.offset)
                .map_err(|_|invalid("aggregate relocation offset exceeds host int"))?;
            Expr::Add(Box::new(Expr::AddressLocal(index)),Box::new(Expr::Constant(offset)))
        };
        let target=if relocation.routine {
            cached_call_decl(catalog,relocation.target)?;
            Expr::AddressFunction(relocation.target)
        } else if let Some(slot)=params.slot(relocation.target) {
            Expr::AddressLocal(locals.len()+slot)
        } else if let Some(slot)=locals.slot(relocation.target) {
            Expr::AddressLocal(slot)
        } else {
            catalog.global_type(il,relocation.target)?;
            Expr::AddressGlobal(relocation.target)
        };
        let target=if relocation.addend==0 {target} else {
            Expr::Add(Box::new(target),Box::new(Expr::Constant(relocation.addend)))
        };
        body.push(Stmt::Eval(Expr::StoreAddress(
            CAbiInt{bits:64,signed:false,is_bool:false},
            Box::new(address),Box::new(target))));
    }
    Ok(body)
}
/// Decode an addressable scalar or array designator; no implicit load.
/// For subscript, EDG specifies that pointer and index may appear in either
/// operand position. The stride is the size of the pointer's element type.
fn lower_address(
    graph:&Graph,id:ExpressionId,params:&SymbolSlots<crate::SymbolId>,
    locals:&SymbolSlots<&crate::LocalVariable>,il:&Il, catalog: &LoweringCatalog<'_>
) -> Result<Expr,CodegenError> {
    let node=graph.expression(id).ok_or_else(||invalid("missing lvalue"))?;
    match semantic(2,node.data.kind) {
        12 | 13 => {
            let selected=selected_choice_operand(graph,id,il,catalog)?;
            lower_address(graph,selected,params,locals,il,catalog)
        }
        2 => {
            let sym=node.data.symbol_id.ok_or_else(||invalid("lvalue without symbol"))?;
            if let Some(i)=params.slot(sym) {
                return Ok(Expr::AddressLocal(locals.len()+i));
            }
            if let Some(i)=locals.slot(sym) {
                return Ok(Expr::AddressLocal(i));
            }
            // Globals, TLS objects and function-local statics all use the
            // checked EDG storage identity and addressable ELF data symbols.
            catalog.global_type(il,sym)?;
            Ok(Expr::AddressGlobal(sym))
        }
        6 => {
            let symbol=node.data.symbol_id.ok_or_else(||invalid("routine address without symbol"))?;
            cached_call_decl(catalog,symbol)?;
            Ok(Expr::AddressFunction(symbol))
        }
        3 => {
            let op=node.data.operator.map(|o|semantic(3,o)).unwrap_or(0);
            match op {
                44 if node.operands.len()==1 => {
                    let _=pointee_memory_access(il,
                        expression_type_id(graph,node.operands[0])?)?;
                    lower_c_expression(graph,node.operands[0],params,locals,il, catalog)
                }
                45 if node.operands.len()==2 => {
                    let a=node.operands[0]; let b=node.operands[1];
                    let (pointer,index)=if is_pointer_like(il,expression_type_id(graph,a)?)? {(a,b)}
                        else if is_pointer_like(il,expression_type_id(graph,b)?)? {(b,a)}
                        else { return Err(invalid("subscript has no pointer operand")); };
                    let _=pointee_memory_access(il,expression_type_id(graph,pointer)?)?;
                    let stride=pointer_stride(il,expression_type_id(graph,pointer)?)?;
                    let base=lower_c_expression(graph,pointer,params,locals,il, catalog)?;
                    let index=lower_c_expression(graph,index,params,locals,il, catalog)?;
                    Ok(Expr::PointerOffset(Box::new(base),Box::new(index),stride))
                }
                46 if node.operands.len()==1 =>
                    lower_address(graph,node.operands[0],params,locals,il, catalog),
                52 | 53 if node.operands.len()==2 => {
                    // EDG: dot_field(base, enk_field) or
                    // points_to_field(pointer, enk_field). The field identity
                    // is native and never reconstructed from its spelling.
                    let field_node=graph.expression(node.operands[1])
                        .ok_or_else(||invalid("missing field selection operand"))?;
                    if semantic(2,field_node.data.kind)!=5 || !field_node.operands.is_empty() {
                        return Err(invalid("field selection requires an EDG field reference"));
                    }
                    let symbol=field_node.data.symbol_id
                        .ok_or_else(||invalid("field reference missing native symbol"))?;
                    let base_type=catalog.canonical(il,
                        expression_type_id(graph,node.operands[0])?)?;
                    let owner=if op==52 {base_type} else {
                        let pointer=il.types.iter().find(|t|t.id==base_type
                            && semantic(4,t.kind)==5)
                            .ok_or_else(||invalid("arrow selection requires struct pointer"))?;
                        catalog.canonical(il,pointer.related
                            .ok_or_else(||invalid("arrow pointer has no target type"))?)?
                    };
                    if !il.types.iter().any(|t|t.id==owner &&
                            matches!(semantic(4,t.kind),7|9)) {
                        return Err(invalid("only C struct/union field selection supported"));
                    }
                    let fields=checked_record_fields(il,owner)?;
                    let field=fields.into_iter().find(|f|f.symbol==symbol)
                        .ok_or_else(||invalid("field does not belong to selected struct"))?;
                    if field.name.is_empty() {
                        return Err(invalid("unnamed EDG record field is not selectable"));
                    }
                    if catalog.access(il,field.ty)?==MemoryAccess::Ordinary {
                        check_plain_storage_type(il,expression_type_id(graph,id)?)?;
                    }
                    if catalog.canonical(il,field.ty)? !=
                        catalog.canonical(il,expression_type_id(graph,id)?)? {
                        return Err(invalid("field reference type disagrees with EDG record layout"));
                    }
                    let offset=i64::try_from(field.byte_offset)
                        .map_err(|_|invalid("field offset exceeds address range"))?;
                    let base=if op==52 {
                        let member=node.operands[0];
                        if record_lvalue_expression(graph,member) {
                            lower_address(graph,member,params,locals,il, catalog)?
                        } else {
                            lower_aggregate_value(graph,member,params,locals,il, catalog)?.1
                        }
                    } else {
                        lower_c_expression(graph,node.operands[0],params,locals,il, catalog)?
                    };
                    Ok(if offset==0 {base} else {
                        Expr::Add(Box::new(base),Box::new(Expr::Constant(offset)))
                    })
                }
                11 if node.operands.len()==1 =>
                    lower_address(graph,node.operands[0],params,locals,il, catalog),
                _ => Err(invalid("unsupported addressable expression")),
            }
        }
        _ => Err(invalid("unsupported non-variable lvalue")),
    }
}
#[derive(Debug,Clone)]
struct CallDeclaration {
    symbol: crate::SymbolId,
    name: String,
    /// Source declaration type and validated, ordered formal type list.
    /// All of these belong to the same immutable EDG IL snapshot.
    source_type: crate::TypeId,
    formal_types: Vec<crate::TypeId>,
    abi: CAbi,
}
fn cached_call_decl<'a>(
    catalog: &'a HashMap<crate::SymbolId,CallDeclaration>,
    symbol: crate::SymbolId,
) -> Result<&'a CallDeclaration,CodegenError> {
    // compile_calls validates each native routine designator once. A call
    // that was not in the catalog is malformed or intentionally unsupported.
    catalog.get(&symbol).ok_or_else(||
        invalid(format!("missing validated direct-call declaration {}",symbol.0)))
}
fn call_type_abi(il:&Il, ty:crate::TypeId) -> Result<CAbiInt,CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    if il.types.iter().any(|t|t.id==ty && semantic(4,t.kind)==5) {
        // A 64-bit machine representation does not establish a valid C
        // pointer. Require the native pointee relationship even for a
        // pointer return, which has no call-argument shape check.
        checked_pointer_element_type(il,ty)?;
        // SysV LP64 data pointers (not aggregate/function-pointer ABI).
        return Ok(CAbiInt {bits:64,signed:false,is_bool:false});
    }
    let t=il.c_integer_types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("unsupported C direct-call scalar/pointer type"))?;
    if !matches!(t.bits,8|16|32|64) {
        return Err(invalid("unsupported direct-call integer width"));
    }
    Ok(CAbiInt {bits:t.bits,signed:t.signed,is_bool:t.is_bool})
}
fn validate_direct_call_name(name: &str) -> Result<(), CodegenError> {
    // Pinned EDG recognizes GCC __atomic_* builtins, but currently exports
    // them as calls to libatomic-style symbols. Silently emitting undefined
    // externals loses our source memory-order validation and can make an ELF
    // appear supported even if it cannot link correctly. Reject until the
    // checked builtin semantics are represented and the backend implements
    // or explicitly selects a verified runtime fallback.
    if name.starts_with("__atomic_") || name.starts_with("__sync_") {
        return Err(invalid(format!(
            "source atomic builtin {name} requires checked memory-order lowering")));
    }
    if name.is_empty() ||
       !name.bytes().next().is_some_and(|c|c.is_ascii_alphabetic()||c==b'_') ||
       !name.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_') {
        return Err(invalid(format!("non-C/ambiguous direct-call symbol {name}")));
    }
    Ok(())
}

/// Per-immutable-IL direct-call indexes. Unlike a persistent Graph cache,
/// every entry is built and discarded with one native compilation snapshot.
/// The existing ABI/type validator remains authoritative on first use.
struct DirectCallIndex<'a> {
    il: &'a Il,
    symbols: HashMap<crate::SymbolId, &'a crate::Symbol>,
    symbol_types: HashMap<crate::SymbolId, crate::TypeId>,
    types: HashMap<crate::TypeId, &'a crate::TypeDef>,
    canonical: HashMap<crate::TypeId, crate::TypeId>,
    abis: HashMap<crate::TypeId, (CAbi, Vec<crate::TypeId>)>,
    native_atomic_symbols: HashSet<crate::SymbolId>,
}

impl<'a> DirectCallIndex<'a> {
    fn new(il: &'a Il) -> Self {
        let mut symbols=HashMap::with_capacity(il.symbols.len());
        let mut symbol_types=HashMap::with_capacity(il.symbol_types.len());
        let mut types=HashMap::with_capacity(il.types.len());
        let mut native_atomic_symbols=HashSet::new();
        // Match the first symbol with this ID AND routine kind, as the
        // original direct_call_decl() scan did. Preserve its separate
        // any()-based atomic exclusion even for duplicate malformed IDs.
        for sym in &il.symbols {
            if sym.kind==1 {symbols.entry(sym.id).or_insert(sym);}
            if sym.name.starts_with("__atomic_") {
                native_atomic_symbols.insert(sym.id);
            }
        }
        for edge in &il.symbol_types {symbol_types.entry(edge.symbol).or_insert(edge.ty);}
        for ty in &il.types {types.entry(ty.id).or_insert(ty);}
        Self {
            il,symbols,symbol_types,types,canonical:HashMap::new(),
            abis:HashMap::new(),native_atomic_symbols,
        }
    }

    fn is_native_atomic(&self, symbol: crate::SymbolId) -> bool {
        self.native_atomic_symbols.contains(&symbol)
    }

    fn canonical_type(&mut self, source: crate::TypeId) -> Result<crate::TypeId,CodegenError> {
        if let Some(&cached)=self.canonical.get(&source) {return Ok(cached);}
        let mut ty=source;
        let mut traversed=Vec::new();
        for _ in 0..=self.il.types.len() {
            let def=self.types.get(&ty).ok_or_else(||invalid(format!(
                "missing EDG type {}",ty.0)))?;
            if semantic(4,def.kind)!=3 {
                for alias in traversed {self.canonical.insert(alias,ty);}
                self.canonical.insert(source,ty);
                return Ok(ty);
            }
            if def.related_role!=Some(4) {
                return Err(invalid(format!("malformed EDG typeref {}",ty.0)));
            }
            traversed.push(ty);
            ty=def.related.ok_or_else(||invalid(format!(
                "unresolved EDG typeref {}",ty.0)))?;
        }
        Err(invalid("cyclic EDG typeref"))
    }

    fn declaration(&mut self, symbol: crate::SymbolId) -> Result<CallDeclaration,CodegenError> {
        let sym=self.symbols.get(&symbol)
            .ok_or_else(||invalid("call callee is not a direct named routine"))?;
        let name=sym.name.clone();
        validate_direct_call_name(&name)?;
        let raw=*self.symbol_types.get(&symbol)
            .ok_or_else(||invalid("call has no routine type"))?;
        let ty=self.canonical_type(raw)?;
        let def=self.types.get(&ty)
            .ok_or_else(||invalid("missing called function type"))?;
        if semantic(4,def.kind)!=2 || def.related_role!=Some(3) {
            return Err(invalid("indirect/function-pointer calls not implemented"));
        }
        let (abi,formal_types)=if let Some(cached)=self.abis.get(&ty) {
            cached.clone()
        } else {
            // Both the ABI and source parameter list are validated once per
            // function TypeId. Neither may be reconstructed per call site.
            let checked=function_type_abi_with_formals(self.il,ty)?;
            self.abis.insert(ty,checked.clone());
            checked
        };
        Ok(CallDeclaration{symbol,name,source_type:raw,formal_types,abi})
    }
}
fn direct_call_decl(il:&Il,symbol:crate::SymbolId) -> Result<CallDeclaration,CodegenError> {
    let sym=il.symbols.iter().find(|s|s.id==symbol && s.kind==1)
        .ok_or_else(||invalid("call callee is not a direct named routine"))?;
    let name=sym.name.clone();
    validate_direct_call_name(&name)?;
    let source_type=il.symbol_types.iter().find(|t|t.symbol==symbol)
        .ok_or_else(||invalid("call has no routine type"))?.ty;
    let ty=canonical_abi_type(il,source_type)?;
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("missing called function type"))?;
    if semantic(4,def.kind)!=2 || def.related_role!=Some(3) {
        return Err(invalid("indirect/function-pointer calls not implemented"));
    }
    let (abi,formal_types)=function_type_abi_with_formals(il,ty)?;
    Ok(CallDeclaration {symbol,name,source_type,formal_types,abi})
}

/// Validate a C function prototype independently of whether the callee is a
/// named symbol or a function-pointer expression. ABI placement remains owned
/// by the selected target and is never inferred from the callee's spelling.
fn function_type_abi(il:&Il,ty:crate::TypeId) -> Result<CAbi,CodegenError> {
    Ok(function_type_abi_with_formals(il,ty)?.0)
}
/// Validate the C source prototype and machine ABI in one pass so a direct
/// call cannot accidentally reuse a different ordered parameter signature.
fn function_type_abi_with_formals(
    il:&Il,ty:crate::TypeId,
) -> Result<(CAbi,Vec<crate::TypeId>),CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("missing called function type"))?;
    if semantic(4,def.kind)!=2 || def.related_role!=Some(3) {
        return Err(invalid("callee type is not a C function prototype"));
    }
    let proto=il.function_signatures.iter().find(|s|s.owner==ty)
        .ok_or_else(||invalid("called function missing prototype metadata"))?;
    if proto.variadic { return Err(invalid("variadic C calls unsupported")); }
    let mut declared:Vec<_>=il.type_parameters.iter().filter(|p|p.owner==ty).collect();
    declared.sort_by_key(|p|p.position);
    if declared.iter().enumerate().any(|(i,p)|p.position!=i as u32) {
        return Err(invalid("noncontiguous call parameters"));
    }
    if !proto.prototyped && !declared.is_empty() {
        return Err(invalid("unprototyped C calls with arguments unsupported"));
    }
    let formal_types=declared.iter().map(|p|p.ty).collect();
    let mut parameters=Vec::with_capacity(declared.len());
    let mut aggregate_parameters=Vec::with_capacity(declared.len());
    for p in declared {
        let aggregate=target::ABI.classify_aggregate(il,p.ty)?;
        parameters.push(if aggregate.is_some() {
            CAbiInt{bits:64,signed:false,is_bool:false}
        } else {call_type_abi(il,p.ty)?});
        aggregate_parameters.push(aggregate);
    }
    let ret=canonical_abi_type(il,def.related.ok_or_else(||invalid("call return type missing"))?)?;
    let aggregate_result=target::ABI.classify_aggregate(il,ret)?;
    target::ABI.validate_aggregate_return(aggregate_result)?;
    let result=if il.types.iter().any(|t|t.id==ret && semantic(4,t.kind)==4) {
        None
    } else if aggregate_result.is_some() {
        Some(CAbiInt{bits:64,signed:false,is_bool:false})
    } else {Some(call_type_abi(il,ret)?)};
    let abi=CAbi{aggregate_parameters,aggregate_result,parameters,result};
    abi.passing_plan()?;
    Ok((abi,formal_types))
}
/// Accept only a real function type or a pointer to a function. Do not
/// reinterpret an arbitrary data pointer as a callable C prototype.
fn callable_function_type(il:&Il,ty:crate::TypeId) -> Result<crate::TypeId,CodegenError> {
    let ty=canonical_abi_type(il,ty)?;
    let def=il.types.iter().find(|t|t.id==ty)
        .ok_or_else(||invalid("missing call target type"))?;
    let function_ty=match semantic(4,def.kind) {
        2 => ty,
        5 if def.related_role==Some(1) => canonical_abi_type(il,
            def.related.ok_or_else(||invalid("function pointer without target"))?)?,
        _ => return Err(invalid("call target is not a function/function pointer")),
    };
    Ok(function_ty)
}
fn callable_type_abi(il:&Il,ty:crate::TypeId) -> Result<CAbi,CodegenError> {
    function_type_abi(il,callable_function_type(il,ty)?)
}
/// The actual type on a native call expression must be the type returned
/// by the callee's declared function, including signedness/pointee identity.
/// An arbitrary call-result type must not be interpreted as though the call
/// had a different C return type. EDG typeref/typedef aliases are permitted.
fn checked_call_result_type(
    il:&Il,callee_ty:crate::TypeId,call_result_ty:crate::TypeId,
) -> Result<(),CodegenError> {
    let fn_ty=callable_function_type(il,callee_ty)?;
    let def=il.types.iter().find(|t|t.id==fn_ty)
        .ok_or_else(||invalid("missing called function type"))?;
    if semantic(4,def.kind)!=2 || def.related_role!=Some(3) {
        return Err(invalid("call target has no function return type"));
    }
    let declared=canonical_abi_type(il,def.related
        .ok_or_else(||invalid("missing declared call result type"))?)?;
    let actual=canonical_abi_type(il,call_result_ty)?;
    if declared!=actual {
        return Err(invalid("call result type differs from declared function return type"));
    }
    Ok(())
}
/// Validate different native function TypeIds by their full prototypes.
/// Distinct EDG function types may still be C-compatible; matching the
/// 64-bit address representation alone is not sufficient.
fn compatible_call_function_types(
    il:&Il, lhs:crate::TypeId, rhs:crate::TypeId, depth:usize,
) -> Result<bool,CodegenError> {
    if depth>16 {return Err(invalid("nested function pointer signature exceeds audit limit"));}
    let definition=|ty| -> Result<&crate::TypeDef,CodegenError> {
        il.types.iter().find(|d|d.id==ty)
            .ok_or_else(||invalid("missing function pointer prototype type"))
    };
    let lhs_def=definition(lhs)?;
    let rhs_def=definition(rhs)?;
    if semantic(4,lhs_def.kind)!=2 || semantic(4,rhs_def.kind)!=2 ||
        lhs_def.related_role!=Some(3) || rhs_def.related_role!=Some(3) {
        return Err(invalid("function pointer does not designate a function prototype"));
    }
    let lhs_ret=lhs_def.related.ok_or_else(||invalid("function pointer return type missing"))?;
    let rhs_ret=rhs_def.related.ok_or_else(||invalid("function pointer return type missing"))?;
    let lhs_sig=il.function_signatures.iter().find(|s|s.owner==lhs)
        .ok_or_else(||invalid("function pointer signature metadata missing"))?;
    let rhs_sig=il.function_signatures.iter().find(|s|s.owner==rhs)
        .ok_or_else(||invalid("function pointer signature metadata missing"))?;
    if lhs_sig.variadic!=rhs_sig.variadic ||
        lhs_sig.prototyped!=rhs_sig.prototyped ||
        !compatible_call_nested_types(il,
            call_cv_qualified_type(il,lhs_ret)?.0,
            call_cv_qualified_type(il,rhs_ret)?.0,depth+1)? {
        return Ok(false);
    }
    let parameters=|owner| {
        let mut entries:Vec<_>=il.type_parameters.iter()
            .filter(|p|p.owner==owner).collect();
        entries.sort_by_key(|p|p.position);
        entries
    };
    let a=parameters(lhs);
    let b=parameters(rhs);
    if a.len()!=b.len() {return Ok(false);}
    for (position,(a,b)) in a.iter().zip(&b).enumerate() {
        if a.position!=position as u32 || b.position!=position as u32 {
            return Err(invalid("noncontiguous function pointer parameters"));
        }
        // Top-level qualifiers on function parameter *values* do not
        // participate in C function type compatibility; qualifiers under
        // pointer indirection still do.
        let lhs=call_cv_qualified_type(il,a.ty)?.0;
        let rhs=call_cv_qualified_type(il,b.ty)?.0;
        if !compatible_call_nested_types(il,lhs,rhs,depth+1)? {return Ok(false);}
    }
    Ok(true)
}

/// Compare nested pointer and function types without applying top-level
/// object-pointer/void* conversions recursively (void** != int**).
fn compatible_call_nested_types(
    il:&Il, lhs:crate::TypeId, rhs:crate::TypeId, depth:usize,
) -> Result<bool,CodegenError> {
    if depth>16 {return Err(invalid("nested call pointer type exceeds audit limit"));}
    let (lhs,lhs_cv)=call_cv_qualified_type(il,lhs)?;
    let (rhs,rhs_cv)=call_cv_qualified_type(il,rhs)?;
    // Deeper indirection levels require exact qualification; allowing
    // int** -> const int** would be unsound even though adding const to
    // a direct int* argument is permitted.
    if lhs_cv!=rhs_cv {return Ok(false);}
    // TypeId equality is not proof that a malformed nested pointer or a
    // truncated function signature is usable. Walk these structured types
    // even when both sides designate precisely the same native TypeId.
    let identical=lhs==rhs;
    let definition=|ty|->Result<&crate::TypeDef,CodegenError> {
        il.types.iter().find(|d|d.id==ty)
            .ok_or_else(||invalid("missing nested call pointer type"))
    };
    let left=definition(lhs)?;
    let right=definition(rhs)?;
    match (semantic(4,left.kind),semantic(4,right.kind)) {
        (2,2)=>compatible_call_function_types(il,lhs,rhs,depth+1),
        (5,5) => {
            if left.related_role!=Some(1) || right.related_role!=Some(1) {
                return Err(invalid("nested C pointer lacks native pointee relation"));
            }
            let lhs=left.related.ok_or_else(||invalid("left pointer pointee missing"))?;
            let rhs=right.related.ok_or_else(||invalid("right pointer pointee missing"))?;
            compatible_call_nested_types(il,lhs,rhs,depth+1)
        }
        _=>Ok(identical),
    }
}

/// Collect native C const/volatile qualifications from a typedef/qualified
/// wrapper *before* ABI canonicalization erases them. Flags are EDG-native:
/// 1 = const, 2 = volatile; other flags need independent semantics.
fn call_cv_qualified_type(
    il:&Il,mut ty:crate::TypeId,
) -> Result<(crate::TypeId,u32),CodegenError> {
    let mut cv=0;
    for _ in 0..=il.types.len() {
        let definition=il.types.iter().find(|t|t.id==ty)
            .ok_or_else(||invalid("missing qualified call C type"))?;
        if semantic(4,definition.kind)!=3 {return Ok((ty,cv));}
        if definition.related_role!=Some(4) {
            return Err(invalid("malformed qualified call typeref relationship"));
        }
        // The native bridge emits event 11 for every typeref, including
        // unqualified typedef aliases (qualifiers=0). If the event is lost,
        // treating its absence as zero silently discards const/volatile.
        let detail=il.type_details.iter().find(|d|d.owner==ty)
            .ok_or_else(||invalid("C call typeref lacks native qualifier detail"))?;
        if detail.is_reference || detail.is_rvalue_reference {
            return Err(invalid("C call qualification contains a reference"));
        }
        let flags=detail.qualifiers.ok_or_else(||
            invalid("qualified typeref lacks native C qualifiers"))?;
        if flags & !3 != 0 {
            return Err(invalid("unsupported C call pointer qualifier flags"));
        }
        cv|=flags;
        ty=definition.related.ok_or_else(||
            invalid("qualified C call typeref has no underlying type"))?;
    }
    Err(invalid("cyclic qualified C call type"))
}

/// Even a null-pointer constant needs a valid pointer *formal*. Without this
/// check malformed native pointer metadata could be accepted by skipping the
/// ordinary pointer-to-pointer compatibility path.
fn checked_call_pointer_formal_target(
    il:&Il,formal:crate::TypeId,
) -> Result<crate::TypeId,CodegenError> {
    let formal=canonical_abi_type(il,formal)?;
    let expected=il.types.iter().find(|t|t.id==formal)
        .ok_or_else(||invalid("missing call pointer formal type"))?;
    if semantic(4,expected.kind)!=5 || expected.related_role!=Some(1) {
        return Err(invalid("call pointer formal lacks pointer-to-type metadata"));
    }
    let target=expected.related
        .ok_or_else(||invalid("call pointer formal pointee missing"))?;
    // Check the underlying TypeId without throwing away the raw qualified
    // type needed by the subsequent C source compatibility checks.
    call_cv_qualified_type(il,target)?;
    Ok(target)
}
/// The explicit argument has been lowered by EDG, including any cast. For
/// uncast pointer/array/function expressions validate pointee compatibility
/// instead of treating all 64-bit pointers as interchangeable.
fn checked_call_pointer_argument(
    il:&Il, formal:crate::TypeId, actual:crate::TypeId,
) -> Result<(),CodegenError> {
    let formal=canonical_abi_type(il,formal)?;
    let actual=canonical_abi_type(il,actual)?;
    let lookup=|id| -> Result<&crate::TypeDef,CodegenError> {
        il.types.iter().find(|t|t.id==id)
            .ok_or_else(||invalid("call pointer argument references unknown type"))
    };
    let expected_pointee=checked_call_pointer_formal_target(il,formal)?;
    let provided=lookup(actual)?;
    let actual_pointee=match semantic(4,provided.kind) {
        5|6=>checked_native_pointer_element(il,actual)?,
        2=>actual,  // function designator decays to function pointer
        _=>return Err(invalid("call pointer actual is not a pointer/array/function")),
    };
    let (expected_target,expected_cv)=call_cv_qualified_type(il,expected_pointee)?;
    let (actual_target,actual_cv)=call_cv_qualified_type(il,actual_pointee)?;
    // C permits adding const/volatile to the immediate object pointee,
    // never silently dropping them. This applies to void* conversions too.
    if actual_cv & !expected_cv != 0 {
        return Err(invalid("C pointer argument discards const/volatile qualifier"));
    }
    let expected_kind=semantic(4,lookup(expected_target)?.kind);
    let actual_kind=semantic(4,lookup(actual_target)?.kind);
    if expected_kind==4 || actual_kind==4 {
        // ISO C permits first-level object-pointer <-> void* conversion
        // with qualifiers preserved, but not function pointers or void**.
        if expected_kind!=2 && actual_kind!=2 {return Ok(());}
        return Err(invalid("function pointer passed as void object pointer"));
    }
    if compatible_call_nested_types(il,expected_target,actual_target,0)? {
        Ok(())
    } else {
        Err(invalid("call pointer argument pointee/signature mismatch"))
    }
}

/// Atomic pointee qualification is handled by the existing atomic
/// lowering path, not by ordinary implicit C object-pointer conversions.
/// Detect it before calling the CV-only compatibility checker. Do not treat
/// missing/malformed type edges or a cyclic native type graph as permission
/// to skip validation.
fn pointer_type_contains_atomic_qualification(
    il:&Il,ty:crate::TypeId,
) -> Result<bool,CodegenError> {
    let mut seen=HashSet::new();
    let mut pending=vec![ty];
    while let Some(id)=pending.pop() {
        if !seen.insert(id) {
            return Err(invalid("cyclic native pointer qualification relation"));
        }
        let def=il.types.iter().find(|t|t.id==id)
            .ok_or_else(||invalid("missing native pointer qualification type"))?;
        match semantic(4,def.kind) {
            3 => {
                if def.related_role!=Some(4) {
                    return Err(invalid("invalid native qualified typeref role"));
                }
                let detail=il.type_details.iter().find(|d|d.owner==id)
                    .ok_or_else(||invalid("missing native qualified type detail"))?;
                let flags=detail.qualifiers
                    .ok_or_else(||invalid("missing native qualifier flags"))?;
                if flags & 8 != 0 {return Ok(true);}
                pending.push(def.related.ok_or_else(||
                    invalid("qualified native type is missing underlying type"))?);
            }
            5 => {
                if def.related_role!=Some(1) {
                    return Err(invalid("invalid native pointer pointee role"));
                }
                pending.push(def.related.ok_or_else(||
                    invalid("native pointer missing pointee type"))?);
            }
            6 => {
                if def.related_role!=Some(2) {
                    return Err(invalid("invalid native array element role"));
                }
                pending.push(def.related.ok_or_else(||
                    invalid("native array missing element type"))?);
            }
            _ => {},
        }
    }
    Ok(false)
}

/// Check the *source* argument category independently of the machine ABI.
///
/// An equal-size but unrelated C struct is not an interchangeable by-value
/// argument. Conversely, C array/function designators decay when passed to
/// pointer formals, and any scalar/pointer value can convert to C _Bool.
/// Keep those implicit conversions legal rather than comparing scalar TypeIds.
fn checked_call_argument_shape(
    il:&Il, formal_ty:crate::TypeId, actual_ty:crate::TypeId,
    literal_null_pointer:bool,
) -> Result<(),CodegenError> {
    let formal=canonical_abi_type(il,formal_ty)?;
    let actual=canonical_abi_type(il,actual_ty)?;
    let kind=|ty| -> Result<u32,CodegenError> {
        il.types.iter().find(|d|d.id==ty)
            .map(|d|semantic(4,d.kind))
            .ok_or_else(||invalid("missing call argument C type"))
    };
    let expected=kind(formal)?;
    let provided=kind(actual)?;
    // A void call may be evaluated for side effects, but never supplies a
    // C argument value. The expression emitter uses an internal i64 zero
    // for void results; allowing this case would silently pass that zero.
    if expected==4 || provided==4 {
        return Err(invalid("void expression cannot be a C call argument"));
    }
    let bool_formal=expected==1 && il.c_integer_types.iter()
        .any(|info|info.id==formal && info.is_bool);
    if expected==7 {
        if actual!=formal || provided!=7 {
            return Err(invalid("call argument aggregate type differs from declared parameter"));
        }
    } else if matches!(provided,7|9) {
        return Err(invalid("aggregate argument passed to scalar/pointer parameter"));
    } else if expected==5 && matches!(provided,5|6|2) {
        checked_call_pointer_argument(il,formal,actual)?;
    } else if expected==5 && provided==1 && literal_null_pointer {
        // An EDG literal integer zero is a C null-pointer constant, but a
        // malformed pointer declaration still cannot pass through this path.
        checked_call_pointer_formal_target(il,formal)?;
    } else if expected==5 {
        return Err(invalid("nonpointer/non-null argument passed to C pointer parameter"));
    } else if bool_formal && matches!(provided,5|6) {
        // C permits implicit pointer/array-to-_Bool conversion. That does
        // not turn a malformed native pointer or array relationship into a
        // valid value: validate the source type before lowering its bits.
        checked_pointer_element_type(il,actual)?;
    } else if matches!(provided,5|6|2) && !bool_formal {
        return Err(invalid("pointer/array/function passed to nonpointer C parameter"));
    }
    Ok(())
}
/// Build one compilation-local call catalog with the cheapest lookup path
/// for this immutable IL. Repeated/small target sets do not pay for indexing
/// the entire source symbol/type tables; large distinct sets do.
fn direct_call_catalog(
    il:&Il, symbols:&[crate::SymbolId],
) -> Result<HashMap<crate::SymbolId,CallDeclaration>,CodegenError> {
    let mut seen=HashSet::new();
    let unique:Vec<_>=symbols.iter().copied()
        .filter(|sym|seen.insert(*sym)).collect();
    const INDEX_MIN_DISTINCT_ROUTINES:usize=64;
    let mut index=(unique.len()>=INDEX_MIN_DISTINCT_ROUTINES)
        .then(||DirectCallIndex::new(il));
    let mut found=HashMap::with_capacity(unique.len());
    for symbol in unique {
        if let Some(lookup)=index.as_mut() {
            if lookup.is_native_atomic(symbol) {continue;}
            found.insert(symbol,lookup.declaration(symbol)?);
        } else {
            // Preserve the old low-overhead path for one or a few call
            // targets, including the original any()-based atomic exclusion.
            if il.symbols.iter().any(|s|s.id==symbol &&
                s.name.starts_with("__atomic_")) {continue;}
            found.insert(symbol,direct_call_decl(il,symbol)?);
        }
    }
    Ok(found)
}
fn compile_calls(il:&Il) -> Result<Vec<CallDeclaration>,CodegenError> {
    // Member calls remain a separate C++ ABI/lifetime feature.
    for site in &il.calls {
        if site.first_argument!=1 { return Err(invalid("member call ABI unsupported")); }
    }
    // Include ordinary calls AND function designators whose addresses are
    // taken but never directly called. Both need FuncRefs and ELF relocations.
    let mut symbols:Vec<_>=il.expressions.iter()
        .filter(|expr|semantic(2,expr.kind)==6)
        .map(|expr|expr.symbol_id.ok_or_else(||
            invalid("routine expression without symbol")))
        .collect::<Result<Vec<_>,_>>()?;
    symbols.extend(il.statement_routine_initializers.iter().map(|r|r.symbol));
    symbols.extend(il.constant_routine_addresses.iter().map(|r|r.symbol));
    let found=direct_call_catalog(il,&symbols)?;
    let mut result:Vec<CallDeclaration>=found.into_values().collect();
    result.sort_by(|a,b|a.name.cmp(&b.name));
    Ok(result)
}
/// Accept exactly the address of one stack-backed C pointer local.
/// Arbitrary pointer casts or pointer arithmetic do not prove a written slot.
fn lowered_vla_slot(arg:&Expr) -> Option<usize> {
    match arg {
        Expr::AddressLocal(index) => Some(*index),
        Expr::Normalize(_,inner) => lowered_vla_slot(inner),
        _ => None,
    }
}
/// A byte offset relative to the dummy null base inside a retained
/// `__builtin_offsetof` selection. Field and constant-element offsets stay
/// exact and compile-time; a runtime array subscript lowers its evaluated
/// index expression exactly once, in source selection order.
struct OffsetValue {
    constant: i64,
    dynamic: Option<Expr>,
}
impl OffsetValue {
    fn zero() -> Self { Self { constant: 0, dynamic: None } }
    fn add_constant(&mut self, delta: i64) {
        self.constant = self.constant.wrapping_add(delta);
    }
    fn add_term(&mut self, term: Expr) {
        self.dynamic = Some(match self.dynamic.take() {
            None => term,
            Some(previous) => Expr::Add(Box::new(previous), Box::new(term)),
        });
    }
    fn into_expr(self) -> Expr {
        match (self.dynamic, self.constant) {
            (None, constant) => Expr::Constant(constant),
            (Some(dynamic), 0) => dynamic,
            (Some(dynamic), constant) => Expr::Add(
                Box::new(dynamic), Box::new(Expr::Constant(constant))),
        }
    }
}

pub(super) fn offsetof_pointer_element_type(
    il: &Il, ty: crate::TypeId,
) -> Result<crate::TypeId, CodegenError> {
    let ty = canonical_abi_type(il, ty)?;
    let def = il.types.iter().find(|t| t.id == ty)
        .ok_or_else(|| invalid("offsetof pointer type missing definition"))?;
    if semantic(4, def.kind) != 5 || def.related_role != Some(1) {
        return Err(invalid("offsetof selection requires a pointer type"));
    }
    let element = def.related
        .ok_or_else(|| invalid("offsetof pointer type lacks pointee target"))?;
    canonical_abi_type(il, element)
}

pub(super) fn offsetof_field_designator(
    graph: &Graph, member: ExpressionId,
) -> Result<crate::SymbolId, CodegenError> {
    let node = graph.expression(member)
        .ok_or_else(|| invalid("offsetof field designator missing"))?;
    if semantic(2, node.data.kind) != 5 || !node.operands.is_empty() {
        return Err(invalid("offsetof selector requires an EDG field designator"));
    }
    node.data.symbol_id
        .ok_or_else(|| invalid("offsetof field designator lacks symbol"))
}

pub(super) fn offsetof_record_field<'a>(
    fields: Vec<&'a crate::RecordField>, symbol: crate::SymbolId,
) -> Result<(&'a crate::RecordField, i64), CodegenError> {
    let field = fields.into_iter().find(|field| field.symbol == symbol)
        .ok_or_else(|| invalid("offsetof field is not in the selected record"))?;
    if field.name.is_empty() {
        return Err(invalid("offsetof cannot select an unnamed field"));
    }
    if field.bit_width != 0 || field.bit_offset != 0 {
        return Err(invalid("offsetof cannot select a bitfield"));
    }
    let offset = i64::try_from(field.byte_offset)
        .map_err(|_| invalid("offsetof field offset exceeds signed 64-bit"))?;
    Ok((field, offset))
}

fn offsetof_field<'a>(
    il: &'a Il, owner: crate::TypeId, member: ExpressionId, graph: &Graph,
) -> Result<(&'a crate::RecordField, i64), CodegenError> {
    let symbol = offsetof_field_designator(graph, member)?;
    let owner = canonical_abi_type(il, owner)?;
    let fields = checked_record_fields(il, owner)?;
    offsetof_record_field(fields, symbol)
}

fn offsetof_lvalue(
    graph: &Graph, id: ExpressionId, root: crate::TypeId, il: &Il,
    params: &SymbolSlots<crate::SymbolId>,
    locals: &SymbolSlots<&crate::LocalVariable>,
    catalog: &LoweringCatalog<'_>,
) -> Result<(OffsetValue, crate::TypeId), CodegenError> {
    let node = graph.expression(id)
        .ok_or_else(|| invalid("missing offsetof selector lvalue"))?;
    let result_ty = canonical_abi_type(il, expression_type_id(graph, id)?)?;
    if semantic(2, node.data.kind) != 3 {
        return Err(invalid("offsetof selector must be a field/subscript lvalue"));
    }
    let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
    match op {
        11 | 57 if node.operands.len() == 1 => {
            let (value, ty) = offsetof_lvalue(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            if canonical_abi_type(il, ty)? != result_ty {
                return Err(invalid("offsetof lvalue adjustment changes its type"));
            }
            Ok((value, ty))
        }
        44 if node.operands.len() == 1 => {
            let (value, ty) = offsetof_pointer(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            if canonical_abi_type(il, ty)? != result_ty {
                return Err(invalid("offsetof indirection disagrees with its selection type"));
            }
            Ok((value, ty))
        }
        52 if node.operands.len() == 2 => {
            let (mut value, base_ty) = offsetof_lvalue(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            let (field, delta) = offsetof_field(il, base_ty, node.operands[1], graph)?;
            if canonical_abi_type(il, field.ty)? != result_ty {
                return Err(invalid("offsetof field selection disagrees with record layout"));
            }
            value.add_constant(delta);
            Ok((value, field.ty))
        }
        53 if node.operands.len() == 2 => {
            let (mut value, base_ty) = offsetof_pointer(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            let (field, delta) = offsetof_field(il, base_ty, node.operands[1], graph)?;
            if canonical_abi_type(il, field.ty)? != result_ty {
                return Err(invalid("offsetof field selection disagrees with record layout"));
            }
            value.add_constant(delta);
            Ok((value, field.ty))
        }
        45 if node.operands.len() == 2 => {
            let (mut value, element_ty) = offsetof_pointer(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            if canonical_abi_type(il, element_ty)? != result_ty {
                return Err(invalid("offsetof subscript disagrees with its element type"));
            }
            let stride = i64::try_from(byte_size(il, element_ty)?)
                .map_err(|_| invalid("offsetof element stride exceeds signed 64-bit"))?;
            let index = node.operands[1];
            let index_node = graph.expression(index)
                .ok_or_else(|| invalid("offsetof subscript index missing"))?;
            let index_ty = canonical_abi_type(il, expression_type_id(graph, index)?)?;
            if !il.types.iter().any(|def| def.id == index_ty &&
                    semantic(4, def.kind) == 1) {
                return Err(invalid("offsetof subscript index is not an integer"));
            }
            let _ = catalog.integer_expression(il, graph, index)?;
            if semantic(2, index_node.data.kind) == 1 &&
                index_node.operands.is_empty() && index_node.data.operator.is_none() {
                if let Some(raw) = index_node.data.constant_integer {
                    value.add_constant(raw.wrapping_mul(stride));
                    return Ok((value, element_ty));
                }
            }
            let index_expr = lower_c_expression(graph, index, params, locals, il, catalog)?;
            let term = if stride == 1 { index_expr } else {
                Expr::Mul(Box::new(index_expr), Box::new(Expr::Constant(stride)))
            };
            value.add_term(term);
            Ok((value, element_ty))
        }
        _ => Err(invalid("unsupported offsetof selector lvalue")),
    }
}

fn offsetof_pointer(
    graph: &Graph, id: ExpressionId, root: crate::TypeId, il: &Il,
    params: &SymbolSlots<crate::SymbolId>,
    locals: &SymbolSlots<&crate::LocalVariable>,
    catalog: &LoweringCatalog<'_>,
) -> Result<(OffsetValue, crate::TypeId), CodegenError> {
    let node = graph.expression(id)
        .ok_or_else(|| invalid("missing offsetof pointer expression"))?;
    let result_ty = canonical_abi_type(il, expression_type_id(graph, id)?)?;
    if semantic(2, node.data.kind) == 1 {
        if !node.operands.is_empty() || node.data.operator.is_some() ||
            node.data.constant_integer != Some(0) {
            return Err(invalid("offsetof base requires a null pointer constant"));
        }
        let pointee = offsetof_pointer_element_type(il, result_ty)?;
        if pointee != canonical_abi_type(il, root)? {
            return Err(invalid("offsetof dummy base pointer disagrees with type operand"));
        }
        return Ok((OffsetValue::zero(), pointee));
    }
    if semantic(2, node.data.kind) != 3 {
        return Err(invalid("offsetof selection requires a pointer or lvalue"));
    }
    let op = node.data.operator.map(|op| semantic(3, op)).unwrap_or(0);
    match op {
        11 | 57 if node.operands.len() == 1 => {
            let (value, ty) = offsetof_pointer(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            if canonical_abi_type(il, ty)? != result_ty {
                return Err(invalid("offsetof pointer adjustment type disagrees"));
            }
            Ok((value, ty))
        }
        46 if node.operands.len() == 1 => {
            let (value, array_ty) = offsetof_lvalue(
                graph, node.operands[0], root, il, params, locals, catalog)?;
            let array_ty = canonical_abi_type(il, array_ty)?;
            let def = il.types.iter().find(|t| t.id == array_ty)
                .ok_or_else(|| invalid("offsetof array type missing definition"))?;
            if semantic(4, def.kind) != 6 || def.related_role != Some(2) {
                return Err(invalid("offsetof array-to-pointer requires an array lvalue"));
            }
            let element = canonical_abi_type(il, def.related
                .ok_or_else(|| invalid("offsetof array lacks element type"))?)?;
            let pointee = offsetof_pointer_element_type(il, result_ty)?;
            if pointee != element {
                return Err(invalid("offsetof array-to-pointer target disagrees"));
            }
            Ok((value, element))
        }
        _ => Err(invalid("unsupported offsetof pointer expression")),
    }
}

fn lower_offsetof_expression(
    graph: &Graph, id: ExpressionId,
    params: &SymbolSlots<crate::SymbolId>,
    locals: &SymbolSlots<&crate::LocalVariable>,
    il: &Il, catalog: &LoweringCatalog<'_>,
) -> Result<Expr, CodegenError> {
    let node = graph.expression(id)
        .ok_or_else(|| invalid("missing retained offsetof expression"))?;
    if node.operands.len() != 2 {
        return Err(invalid("retained offsetof requires exactly two operands"));
    }
    let type_operand = node.operands[0];
    let type_node = graph.expression(type_operand)
        .ok_or_else(|| invalid("retained offsetof type operand missing"))?;
    if semantic(2, type_node.data.kind) != 10 || !type_node.operands.is_empty() {
        return Err(invalid("retained offsetof first operand must be a type operand"));
    }
    let variant = required_expression_variant(catalog, type_node)?;
    let crate::NativeExpressionPayload::TypeOperand(Some(base)) = &variant.payload else {
        return Err(invalid("retained offsetof type operand lacks a native type"));
    };
    let base = canonical_abi_type(il, *base)?;
    let def = il.types.iter().find(|t| t.id == base)
        .ok_or_else(|| invalid("retained offsetof base type missing definition"))?;
    if !matches!(semantic(4, def.kind), 7 | 9) {
        return Err(invalid("retained offsetof base is not a struct or union"));
    }
    let output = catalog.integer_expression(il, graph, id)?;
    if output.bits != 64 || output.is_bool {
        return Err(invalid("retained offsetof result is not a 64-bit integer"));
    }
    let (offset, _) = offsetof_lvalue(
        graph, node.operands[1], base, il, params, locals, catalog)?;
    Ok(offset.into_expr())
}

fn lower_c_expression(
    graph: &Graph, id: ExpressionId, params:&SymbolSlots<crate::SymbolId>,
    locals:&SymbolSlots<&crate::LocalVariable>, il: &Il, catalog: &LoweringCatalog<'_>
) -> Result<Expr, CodegenError> {
    let node = graph.expression(id).ok_or_else(|| invalid("missing expression"))?;
    // Struct/union values are addressable temporary/lvalue objects in this
    // backend. Calls keep their existing ABI lowering (packed register or
    // materialized result address); every other aggregate value expression
    // lowers to the address holding its exact complete object representation.
    if let Some(ty)=node.data.type_id {
        let call=semantic(2,node.data.kind)==3 &&
            node.data.operator.is_some_and(|op|semantic(3,op)==54);
        if !call && catalog.record_size(il,ty)?.is_some() {
            let (_,value)=lower_aggregate_value(graph,id,params,locals,il,catalog)?;
            return Ok(value);
        }
    }
    // An EDG-generated pointer cast may already have erased the source type
    // before it reaches an assignment or return (not just a call). Validate
    // the original C conversion for *every* such expression, while leaving
    // explicit source casts to their intentionally different C rules.
    if let Some(source)=graph.implicit_pointer_cast_source(id) {
        let target=expression_type_id(graph,id)?;
        // C11 _Atomic pointer types use a separate checked lowering path.
        // Preserve it rather than incorrectly interpreting atomic qualifiers
        // as CV-only call compatibility. All ordinary C pointer casts still
        // receive the original source-type validation here.
        if !pointer_type_contains_atomic_qualification(il,source)?
            && !pointer_type_contains_atomic_qualification(il,target)? {
            checked_call_pointer_argument(il,target,source)?;
        }
    }
    if let Some(site)=graph.call_at(id) {
        if site.first_argument!=1 || node.operands.is_empty() {
            return Err(invalid("member call unsupported or missing callee"));
        }
        let callee=graph.expression(node.operands[0])
            .ok_or_else(||invalid("call missing callee expression"))?;
        let direct=semantic(2,callee.data.kind)==6;
        if direct {
            let symbol=callee.data.symbol_id
                .ok_or_else(||invalid("direct atomic callee without native symbol"))?;
            // Non-atomic routines have already passed name and ABI validation
            // while populating the catalog. Only excluded intrinsic identities
            // need the native symbol fallback and checked atomic lowering.
            if !catalog.contains_key(&symbol) {
                if let Some(name)=il.symbols.iter().find(|s|s.id==symbol)
                    .map(|s|s.name.as_str()) {
                    if name.starts_with("__atomic_") {
                        return atomic_builtin::lower(graph,name,&node.operands[1..],params,locals,il,catalog);
                    }
                }
            }
        }
        let (declaration,abi)=if direct {
            let symbol=callee.data.symbol_id
                .ok_or_else(||invalid("direct routine without symbol"))?;
            let decl=cached_call_decl(catalog,symbol)?;
            let abi=decl.abi.clone();
            (Some(decl),abi)
        } else {
            (None,callable_type_abi(il,expression_type_id(graph,node.operands[0])?)?)
        };
        if abi.parameters.len()!=node.operands.len()-1 {
            return Err(invalid("call argument count disagrees with EDG prototype"));
        }
        let callee_ty=if let Some(decl)=declaration {
            decl.source_type
        } else {
            expression_type_id(graph,node.operands[0])?
        };
        checked_call_result_type(il,callee_ty,
            node.data.type_id.ok_or_else(||invalid("call expression has no result type"))?)?;
        // The ABI erases C type identity. Check it against the canonical
        // parameter types before converting or copying any actual argument.
        let formal_types:std::borrow::Cow<'_,[crate::TypeId]>=if let Some(decl)=declaration {
            std::borrow::Cow::Borrowed(decl.formal_types.as_slice())
        } else {
            // Indirect calls still independently validate their source type.
            let function_ty=callable_function_type(il,callee_ty)?;
            let mut entries:Vec<_>=il.type_parameters.iter()
                .filter(|p|p.owner==function_ty).collect();
            entries.sort_by_key(|p|p.position);
            std::borrow::Cow::Owned(entries.into_iter().map(|p|p.ty).collect())
        };
        if formal_types.len()!=abi.parameters.len() {
            return Err(invalid("call prototype parameter metadata disagrees with ABI"));
        }
        let mut args=Vec::with_capacity(abi.parameters.len());
        for ((&operand,aggregate),&formal_ty) in node.operands[1..].iter()
            .zip(&abi.aggregate_parameters).zip(formal_types.iter()) {
            let actual_ty=expression_type_id(graph,operand)?;
            // EDG inserts compiler-generated eok_cast nodes for some implicit
            // pointer conversions. Validate the original operand C type,
            // never the already-converted wrapper type; preserve the wrapper
            // itself when lowering the machine argument. Explicit source C
            // casts do not carry this native provenance and remain legal.
            let source_ty=graph.implicit_pointer_cast_source(operand)
                .unwrap_or(actual_ty);
            // A type-only check cannot distinguish a C null-pointer constant
            // from an arbitrary integer. Accept only a literal zero, never a
            // nonzero integer or a runtime integer-valued expression.
            let literal_null_pointer=graph.expression(operand).is_some_and(|n|
                semantic(2,n.data.kind)==1 && n.data.constant_integer==Some(0)
                && n.operands.is_empty());
            checked_call_argument_shape(il,formal_ty,source_ty,literal_null_pointer)?;
            if let Some(size)=aggregate {
                let actual=target::ABI.classify_aggregate(il,actual_ty)?;
                if actual!=Some(*size) {
                    return Err(invalid("aggregate call argument ABI type/size mismatch"));
                }
                let (_,address)=lower_aggregate_value(graph,operand,params,locals,il, catalog)?;
                args.push(target::ABI.lower_aggregate_argument(*size,address));
            } else {
                args.push(lower_c_expression(graph,operand,params,locals,il, catalog)?);
            }
        }
        return Ok(if let Some(decl)=declaration {
            let symbol=decl.symbol;
            if decl.name=="__vla_alloc" {
                let caller=graph.routine_for_function(&node.data.function)
                    .ok_or_else(||invalid("VLA helper call has no owning function"))?;
                if !has_lowered_vla_runtime(il,caller) || abi.result.is_some() ||
                    abi.parameters.len()!=2 || args.len()!=2 {
                    return Err(invalid("unsupported VLA allocation helper signature/lifetime"));
                }
                let target=lowered_vla_slot(&args[0]).ok_or_else(||
                    invalid("VLA allocator must receive address of an automatic pointer"))?;
                Expr::VlaAlloc(target,Box::new(Expr::Call(symbol,abi,args)))
            } else {
                Expr::Call(symbol,abi,args)
            }
        } else {
            // Evaluate the function pointer exactly once at the call site.
            let pointer=lower_c_expression(graph,node.operands[0],params,locals,il, catalog)?;
            Expr::CallIndirect(Box::new(pointer),abi,args)
        });
    }
    // A routine designator decays to a function pointer; it is never a load
    // from a scalar data symbol.
    if semantic(2,node.data.kind)==6 {
        let symbol=node.data.symbol_id
            .ok_or_else(||invalid("routine designator has no symbol"))?;
        cached_call_decl(catalog,symbol)?;
        return Ok(Expr::AddressFunction(symbol));
    }
    // The result of *function_pointer is itself a function designator.
    // There is no load from executable memory: use the pointer value.
    if semantic(2,node.data.kind)==3 && node.operands.len()==1 &&
        node.data.operator.is_some_and(|op|semantic(3,op)==44) {
        let ty=catalog.canonical(il,expression_type_id(graph,id)?)?;
        if il.types.iter().any(|t|t.id==ty && semantic(4,t.kind)==2) {
            callable_type_abi(il,ty)?;
            return lower_c_expression(graph,node.operands[0],params,locals,il, catalog);
        }
    }
    let output = catalog.integer_expression(il,graph,id)?;
    let wrap = |e| Expr::Normalize(output, Box::new(e));
    // Intercept bitfield ++/-- and compound writes before generic lvalue
    // lowering. A bitfield is not a separately addressable C scalar.
    if semantic(2,node.data.kind)==3 {
        let op=node.data.operator.map(|v|semantic(3,v)).unwrap_or(0);
        let unary=matches!(op,29|30|41|42) && node.operands.len()==1;
        let compound=(31..=40).contains(&op) && node.operands.len()==2;
        if unary || compound {
            let left=node.operands[0];
            if let Some(layout)=selected_bitfield(graph,left,il,catalog)? {
                let address=Box::new(lower_address(graph,left,params,locals,il, catalog)?);
                let ty=catalog.integer_expression(il,graph,left)?;
                let promotion=bitfield_promoted_type(layout,ty);
                let updated=if op==29 || op==30 {
                    Expr::PostBitField(layout,if op==29 {1} else {-1},address)
                } else {
                    let kind=match op {
                        31|41=>CCompoundOp::Add,32|42=>CCompoundOp::Sub,
                        33=>CCompoundOp::Mul,34=>CCompoundOp::Div,
                        35=>CCompoundOp::Rem,36=>CCompoundOp::Shl,
                        37=>CCompoundOp::Shr,38=>CCompoundOp::And,
                        39=>CCompoundOp::Or,40=>CCompoundOp::Xor,
                        _=>return Err(invalid("unsupported native bitfield operator")),
                    };
                    let (compute_ty,amount)=if unary {
                        (promotion,Box::new(Expr::Constant(1)))
                    } else {
                        let rhs=node.operands[1];
                        let rhs_ty=catalog.integer_expression(il,graph,rhs)?;
                        let compute_ty=if matches!(kind,CCompoundOp::Shl|CCompoundOp::Shr) {
                            promotion
                        } else {common_integer_type(promotion,rhs_ty)};
                        (compute_ty,Box::new(lower_c_expression(graph,rhs,params,locals,il, catalog)?))
                    };
                    Expr::CompoundBitField(layout,compute_ty,kind,address,amount)
                };
                return Ok(wrap(updated));
            }
        }
    }
    let inner = match semantic(2, node.data.kind) {
        4 => {
            let path=format!("{}.gnu{}.0",node.data.statement_path,
                             node.data.path.replace('.',"_"));
            let stmt=graph.statements.iter().position(|entry|
                entry.data.function==node.data.function && entry.data.path==path)
                .ok_or_else(||invalid("GNU expression missing native statement block"))?;
            let expected=expression_type_id(graph,id)?;
            return Ok(wrap(lower_gnu_block(graph,crate::graph::StatementId(stmt),
                expected,params,locals,il, catalog)?));
        },
        7 | 8 | 9 => lower_size_like_expression(graph,id,il,catalog)?,
        10 => return Err(invalid("EDG type operand is not an executable expression")),
        11 => {
            let variant=required_expression_variant(catalog,node)?;
            let crate::NativeExpressionPayload::BuiltinOperation(raw)=&variant.payload else {
                return Err(invalid("builtin operation has wrong native variant payload"));
            };
            match semantic(12,*raw) {
                1 => {
                    if node.operands.len()!=1 {
                        return Err(invalid("builtin addressof requires exactly one operand"));
                    }
                    if !is_pointer_like(il,expression_type_id(graph,id)?)? {
                        return Err(invalid("builtin addressof result is not a pointer"));
                    }
                    let operand=node.operands[0];
                    let operand_node=graph.expression(operand)
                        .ok_or_else(||invalid("builtin addressof operand missing"))?;
                    if semantic(2,operand_node.data.kind)==10 {
                        return Err(invalid("builtin addressof cannot take a type operand"));
                    }
                    let _=catalog.canonical(il,expression_type_id(graph,operand)?)?;
                    lower_address(graph,operand,params,locals,il,catalog)?
                }
                2 => return Ok(wrap(lower_offsetof_expression(
                    graph,id,params,locals,il,catalog)?)),
                _ => return Err(invalid(format!("unsupported native builtin operation {raw}"))),
            }
        }
        12 | 13 => {
            let selected=selected_choice_operand(graph,id,il,catalog)?;
            return lower_c_expression(graph,selected,params,locals,il,catalog);
        }
        14 | 15 => return lower_temp_init_expression(graph,id,params,locals,il,catalog),
        16 => return Err(invalid("C++ lambda expression unsupported in C CFG")),
        1 => {
            if let Some(value)=node.data.constant_integer {
                Expr::Constant(value)
            } else if let Some(address)=il.constant_routine_addresses.iter().find(|a|
                a.function==node.data.function &&
                a.statement_path==node.data.statement_path && a.path==node.data.path) {
                let decl=cached_call_decl(catalog,address.symbol)?;
                let actual=callable_type_abi(il,expression_type_id(graph,id)?)?;
                if actual!=decl.abi {
                    return Err(invalid("folded function-pointer constant type mismatch"));
                }
                Expr::AddressFunction(address.symbol)
            } else if let Some(address)=il.constant_addresses.iter().find(|a|
                a.function==node.data.function &&
                a.statement_path==node.data.statement_path && a.path==node.data.path) {
                let base=if let Some(index)=params.slot(address.symbol) {
                    Expr::AddressLocal(locals.len()+index)
                } else if let Some(index)=locals.slot(address.symbol) {
                    Expr::AddressLocal(index)
                } else {
                    catalog.global_type(il,address.symbol)?;
                    Expr::AddressGlobal(address.symbol)
                };
                if address.byte_offset==0 {base} else {
                    Expr::Add(Box::new(base),Box::new(Expr::Constant(address.byte_offset)))
                }
            } else {
                return Err(invalid(format!(
                    "unsupported/non-i64-representable constant: kind={:?}, type_kind={:?}, type_id={:?} at {}:{}:{}",
                    node.data.constant_kind,node.data.type_kind,node.data.type_id,
                    node.data.function,node.data.statement_path,node.data.path)));
            }
        },
        2 => {
            let symbol = node.data.symbol_id.ok_or_else(|| invalid("unresolved scalar variable"))?;
            if let Some(i) = params.slot(symbol) {
                let access=catalog.parameter_access(il,symbol)?;
                if access==MemoryAccess::Ordinary {Expr::Local(locals.len()+i)}
                else {Expr::LoadQualified(output,access,
                    Box::new(Expr::AddressLocal(locals.len()+i)))}
            } else {
                if let Some(i) = locals.slot(symbol) {
                    let local_ty=cfg_local_type(il,locals[i])?;
                    let canonical=catalog.canonical(il,locals[i].ty)?;
                    if il.types.iter().any(|d|d.id==canonical
                           && semantic(4,d.kind)==6) {
                        Expr::AddressLocal(i)
                    } else {
                        let access=catalog.access(il,locals[i].ty)?;
                        if access==MemoryAccess::Ordinary {Expr::Local(i)}
                        else {Expr::LoadQualified(local_ty,access,
                            Box::new(Expr::AddressLocal(i)))}
                    }
                } else {
                    let ty=catalog.global_type(il,symbol)?;
                    if ty.is_none() { Expr::AddressGlobal(symbol) }
                    else { Expr::Global(symbol) }
                }
            }
        }
        3 => {
            let op = node.data.operator.map(|v| semantic(3, v)).unwrap_or(0);
            let operands = &node.operands;
            if matches!(op,43|44|45|46|52|53) {
                match op {
                    52 | 53 if operands.len()==2 => {
                        let address=lower_address(graph,id,params,locals,il, catalog)?;
                        let canonical=catalog.canonical(il,expression_type_id(graph,id)?)?;
                        if let Some(layout)=selected_bitfield(graph,id,il,catalog)? {
                            Expr::LoadBitField(layout,Box::new(address))
                        } else if il.types.iter().any(|d|d.id==canonical &&
                                semantic(4,d.kind)==6) {
                            // C array member designators decay to an address.
                            address
                        } else {
                            let access=selected_field_access(graph,id,il)?;
                            if access==MemoryAccess::Ordinary {
                                Expr::LoadAddress(output,Box::new(address))
                            } else {
                                Expr::LoadQualified(output,access,Box::new(address))
                            }
                        }
                    }
                    43 if operands.len()==1 => {
                        if selected_bitfield(graph,operands[0],il,catalog)?.is_some() {
                            return Err(invalid("C bitfield address-of is forbidden"));
                        }
                        lower_address(graph,operands[0],params,locals,il, catalog)?
                    },
                    44 if operands.len()==1 => {
                        let address=lower_address(graph,id,params,locals,il, catalog)?;
                        let canonical=catalog.canonical(il,expression_type_id(graph,id)?)?;
                        if il.types.iter().any(|d|d.id==canonical && semantic(4,d.kind)==6) {
                            address
                        } else {
                            let access=indirect_lvalue_access(graph,id,il)?;
                            if access==MemoryAccess::Ordinary {
                                Expr::LoadAddress(output,Box::new(address))
                            } else {
                                Expr::LoadQualified(output,access,Box::new(address))
                            }
                        }
                    }
                    45 if operands.len()==2 => {
                        let address=lower_address(graph,id,params,locals,il, catalog)?;
                        let canonical=catalog.canonical(il,expression_type_id(graph,id)?)?;
                        if il.types.iter().any(|d|d.id==canonical && semantic(4,d.kind)==6) {
                            address
                        } else {
                            let access=indirect_lvalue_access(graph,id,il)?;
                            if access==MemoryAccess::Ordinary {
                                Expr::LoadAddress(output,Box::new(address))
                            } else {
                                Expr::LoadQualified(output,access,Box::new(address))
                            }
                        }
                    }
                    46 if operands.len()==1 => lower_address(
                        graph,operands[0],params,locals,il, catalog)?,
                    _ => return Err(invalid("invalid pointer expression arity")),
                }
            } else if matches!(op,47|48|49|50|51) {
                if operands.len()!=2 {return Err(invalid("pointer arithmetic arity"));}
                let a=operands[0];let b=operands[1];
                if matches!(op,47|48|49) {
                    let lhs_ptr=is_pointer_like(il,expression_type_id(graph,a)?)?;
                    let rhs_ptr=is_pointer_like(il,expression_type_id(graph,b)?)?;
                    if op==49 {
                        if !lhs_ptr || !rhs_ptr {return Err(invalid("pointer difference types"));}
                        checked_ptrdiff_result(output)?;
                        let stride=pointer_difference_stride(
                            il,expression_type_id(graph,a)?,expression_type_id(graph,b)?)?;
                        let left=lower_c_expression(graph,a,params,locals,il, catalog)?;
                        let right=lower_c_expression(graph,b,params,locals,il, catalog)?;
                        Expr::IntegerBinary(CIntBinaryOp::SignedDivide,
                            Box::new(Expr::Sub(Box::new(left),Box::new(right))),
                            Box::new(Expr::Constant(stride as i64)))
                    } else {
                        let (ptr,idx)=if lhs_ptr {(a,b)}
                            else if op==47 && rhs_ptr {(b,a)}
                            else {return Err(invalid("pointer arithmetic pointer missing"));};
                        let stride=pointer_stride(il,expression_type_id(graph,ptr)?)?;
                        let base=lower_c_expression(graph,ptr,params,locals,il, catalog)?;
                        let index=lower_c_expression(graph,idx,params,locals,il, catalog)?;
                        let index=if op==48 {Expr::Neg(Box::new(index))} else {index};
                        Expr::PointerOffset(Box::new(base),Box::new(index),stride)
                    }
                } else {
                    let (place,ty)=scalar_lvalue(graph,a,params,locals,il,catalog)?;
                    if !is_pointer_like(il,expression_type_id(graph,a)?)? {
                        return Err(invalid("pointer compound assignment on nonpointer"));
                    }
                    let stride=pointer_stride(il,expression_type_id(graph,a)?)?;
                    let base=match place {
                        ScalarPlace::Ssa(i)=>Expr::Local(i),
                        ScalarPlace::Memory(s)=>Expr::Global(s),
                    };
                    let idx=lower_c_expression(graph,b,params,locals,il, catalog)?;
                    let idx=if op==51 {Expr::Neg(Box::new(idx))} else {idx};
                    let next=Box::new(Expr::PointerOffset(Box::new(base),Box::new(idx),stride));
                    match place {
                        ScalarPlace::Ssa(i)=>Expr::AssignLocal(i,ty,next),
                        ScalarPlace::Memory(s)=>Expr::AssignGlobal(s,ty,next),
                    }
                }
            } else if matches!(op, 4 | 11 | 12 | 16 | 17 | 27 | 28 | 29 | 30 | 41 | 42) {
                if operands.len() != 1 {
                    return Err(invalid("unary expression requires exactly one operand"));
                }
                if matches!(op,29|30|41|42) {
                    let direct=scalar_lvalue(graph,operands[0],params,locals,il,catalog).ok();
                    let (place,ty)=match direct {
                        Some((place,ty)) => (Some(place),ty),
                        None => {
                            let ty=catalog.integer_expression(il,graph,operands[0])?;
                            // The expression must designate addressable storage.
                            let _=lower_address(graph,operands[0],params,locals,il, catalog)?;
                            (None,ty)
                        }
                    };
                    let stride=if is_pointer_like(il,expression_type_id(graph,operands[0])?)? {
                        pointer_stride(il,expression_type_id(graph,operands[0])?)? as i64
                    } else {1};
                    let address=if place.is_none() {
                        Some(Box::new(lower_address(graph,operands[0],params,locals,il, catalog)?))
                    } else {None};
                    if matches!(op,29|30) {
                        let delta=if op==29 {stride} else {-stride};
                        match place {
                            Some(ScalarPlace::Ssa(i)) => Expr::PostLocal(i,ty,delta),
                            Some(ScalarPlace::Memory(s)) => Expr::PostGlobal(s,ty,delta),
                            None => {
                                let access=lvalue_memory_access(graph,operands[0],locals,il,catalog)?;
                                if access==MemoryAccess::Ordinary {
                                    Expr::PostAddress(ty,delta,address.unwrap())
                                } else {
                                    if ty.is_bool {return Err(invalid("qualified bool increment unsupported"));}
                                    Expr::PostQualified(ty,access,delta,address.unwrap())
                                }
                            },
                        }
                    } else {
                        let op=if op==41 {CCompoundOp::Add} else {CCompoundOp::Sub};
                        let amount=Box::new(Expr::Constant(stride));
                        match place {
                            Some(ScalarPlace::Ssa(i)) => Expr::CompoundLocal(i,ty,
                                promoted_integer_type(ty),op,amount),
                            Some(ScalarPlace::Memory(s)) => Expr::CompoundGlobal(s,ty,
                                promoted_integer_type(ty),op,amount),
                            None => {
                                let access=lvalue_memory_access(graph,operands[0],locals,il,catalog)?;
                                if access==MemoryAccess::Ordinary {
                                    Expr::CompoundAddress(ty,promoted_integer_type(ty),
                                        op,address.unwrap(),amount)
                                } else if is_pointer_like(il,
                                    expression_type_id(graph,operands[0])?)? {
                                    // Atomics on pointer *objects* require a
                                    // different representation and scaled arithmetic.
                                    return Err(invalid("qualified indirect pointer update unsupported"));
                                } else {
                                    // ++(*p) updates an integer pointee. This is
                                    // not the pointer-arithmetic case above.
                                    Expr::CompoundQualified(ty,promoted_integer_type(ty),
                                        access,op,address.unwrap(),amount)
                                }
                            },
                        }
                    }
                } else {
                let a = lower_c_expression(graph, operands[0], params, locals, il, catalog)?;
                match op {
                    4 => Expr::Neg(Box::new(a)),
                    11 | 12 | 16 => a,
                    17 => Expr::Compare(CompareOp::NotEqual,
                        Box::new(a), Box::new(Expr::Constant(0))),
                    27 => Expr::BitXor(Box::new(a), Box::new(Expr::Constant(-1))),
                    28 => Expr::Compare(CompareOp::Equal,
                        Box::new(a), Box::new(Expr::Constant(0))),
                    _ => unreachable!(),
                }
                }
            } else if op == 25 {
                if operands.len() != 3 {
                    return Err(invalid("conditional expression needs three operands"));
                }
                Expr::Conditional(
                    Box::new(lower_c_expression(graph, operands[0], params, locals, il, catalog)?),
                    Box::new(lower_c_expression(graph, operands[1], params, locals, il, catalog)?),
                    Box::new(lower_c_expression(graph, operands[2], params, locals, il, catalog)?),
                )
            } else if op == 18 || (31..=40).contains(&op) {
                if operands.len() != 2 {
                    return Err(invalid("assignment expression requires 2 operands"));
                }
                let direct=scalar_lvalue(graph,operands[0],params,locals,il,catalog);
                let (place,ty) = match direct {
                    Ok((place,ty)) => (Some(place),ty),
                    Err(_) => {
                        let ty=catalog.integer_expression(il,graph,operands[0])?;
                        // Require a structurally valid dereference/subscript
                        // rather than turning arbitrary expressions into lvalues.
                        let _=lower_address(graph,operands[0],params,locals,il, catalog)?;
                        (None,ty)
                    }
                };
                let rhs = Box::new(lower_c_expression(graph,operands[1],params,locals,il, catalog)?);
                let address=if place.is_none() {
                    Some(Box::new(lower_address(graph,operands[0],params,locals,il, catalog)?))
                } else {None};
                if op==18 {
                    match place {
                        Some(ScalarPlace::Ssa(i)) => Expr::AssignLocal(i,ty,rhs),
                        Some(ScalarPlace::Memory(s)) => Expr::AssignGlobal(s,ty,rhs),
                        None => {
                            if let Some(layout)=selected_bitfield(graph,operands[0],il,catalog)? {
                                Expr::StoreBitField(layout,address.unwrap(),rhs)
                            } else {
                                let access=lvalue_memory_access(graph,operands[0],locals,il,catalog)?;
                                if access==MemoryAccess::Ordinary {
                                    Expr::StoreAddress(ty,address.unwrap(),rhs)
                                } else {
                                    Expr::StoreQualified(ty,access,address.unwrap(),rhs)
                                }
                            }
                        }
                    }
                } else {
                    let kind = match op {
                        31 => CCompoundOp::Add, 32 => CCompoundOp::Sub,
                        33 => CCompoundOp::Mul, 34 => CCompoundOp::Div,
                        35 => CCompoundOp::Rem, 36 => CCompoundOp::Shl,
                        37 => CCompoundOp::Shr, 38 => CCompoundOp::And,
                        39 => CCompoundOp::Or, 40 => CCompoundOp::Xor,
                        _ => unreachable!(),
                    };
                    let rhs_ty=catalog.integer_expression(il,graph,operands[1])?;
                    let compute_ty=if matches!(kind,CCompoundOp::Shl|CCompoundOp::Shr) {
                        promoted_integer_type(ty)
                    } else {
                        common_integer_type(ty,rhs_ty)
                    };
                    match place {
                        Some(ScalarPlace::Ssa(i)) => Expr::CompoundLocal(i,ty,compute_ty,kind,rhs),
                        Some(ScalarPlace::Memory(s)) => Expr::CompoundGlobal(s,ty,compute_ty,kind,rhs),
                        None => {
                            let access=lvalue_memory_access(graph,operands[0],locals,il,catalog)?;
                            if access==MemoryAccess::Ordinary {
                                Expr::CompoundAddress(ty,compute_ty,kind,address.unwrap(),rhs)
                            } else {
                                if ty.is_bool {return Err(invalid("qualified bool RMW unsupported"));}
                                Expr::CompoundQualified(ty,compute_ty,access,kind,address.unwrap(),rhs)
                            }
                        },
                    }
                }
            } else if matches!(op, 23 | 24 | 26) {
                if operands.len() != 2 {
                    return Err(invalid("logical/comma expression needs two operands"));
                }
                let a = Box::new(lower_c_expression(graph, operands[0], params, locals, il, catalog)?);
                let b = Box::new(lower_c_expression(graph, operands[1], params, locals, il, catalog)?);
                match op {
                    23 => Expr::Conditional(a,
                        Box::new(Expr::Compare(CompareOp::NotEqual, b,
                            Box::new(Expr::Constant(0)))),
                        Box::new(Expr::Constant(0))),
                    24 => Expr::Conditional(a,
                        Box::new(Expr::Constant(1)),
                        Box::new(Expr::Compare(CompareOp::NotEqual, b,
                            Box::new(Expr::Constant(0))))),
                    26 => Expr::Sequence(a,b),
                    _ => unreachable!(),
                }
            } else {
                // Reject unknown operators before checking conversions.
                // Shifts promote both operands independently; the right
                // operand's promoted type need not match the left one.
                if !matches!(op, 1 | 2 | 3 | 5..=10 | 13 | 14 | 15 | 19..=22) {
                    return Err(invalid(format!(
                        "unsupported EDG operation at {}:{}:{}",
                        node.data.function, node.data.statement_path, node.data.path)));
                }
                if operands.len() != 2 {
                    return Err(invalid("binary expression requires two operands"));
                }
                let lhs_ty = catalog.integer_expression(il,graph,operands[0])?;
                let rhs_ty = catalog.integer_expression(il,graph,operands[1])?;
                let lhs_ptr=is_pointer_like(il,expression_type_id(graph,operands[0])?)?;
                let rhs_ptr=is_pointer_like(il,expression_type_id(graph,operands[1])?)?;
                if matches!(op,1|2) && (lhs_ptr ^ rhs_ptr) {
                    let (ptr,offset,ptr_ty) = if lhs_ptr {
                        (operands[0],operands[1],expression_type_id(graph,operands[0])?)
                    } else if op==1 {
                        (operands[1],operands[0],expression_type_id(graph,operands[1])?)
                    } else { return Err(invalid("integer minus pointer unsupported")); };
                    let stride=pointer_stride(il,ptr_ty)?;
                    let base=lower_c_expression(graph,ptr,params,locals,il, catalog)?;
                    let offset=lower_c_expression(graph,offset,params,locals,il, catalog)?;
                    let offset=if op==2 {Expr::Neg(Box::new(offset))} else {offset};
                    return Ok(wrap(Expr::PointerOffset(Box::new(base),
                        Box::new(offset),stride)));
                }
                if lhs_ptr || rhs_ptr {
                    // A null-pointer constant is the only integer we
                    // accept in an equality comparison with a pointer.
                    let literal_zero = |id: ExpressionId| graph.expression(id)
                        .is_some_and(|n| semantic(2,n.data.kind)==1
                            && n.data.constant_integer == Some(0));
                    let null_compare = matches!(op,5|6) &&
                        ((lhs_ptr && literal_zero(operands[1])) ||
                         (rhs_ptr && literal_zero(operands[0])));
                    if lhs_ptr && rhs_ptr && matches!(op,5..=10) {
                        checked_pointer_comparison(
                            il,expression_type_id(graph,operands[0])?,
                            expression_type_id(graph,operands[1])?,op)?;
                    }
                    if (lhs_ptr && rhs_ptr && matches!(op,5..=10)) || null_compare {
                        let cmp=match op {
                            5=>CompareOp::Equal,6=>CompareOp::NotEqual,
                            7=>CompareOp::Less,8=>CompareOp::LessEqual,
                            9=>CompareOp::Greater,10=>CompareOp::GreaterEqual,
                            _=>unreachable!(),
                        };
                        let a=lower_c_expression(graph,operands[0],params,locals,il, catalog)?;
                        let b=lower_c_expression(graph,operands[1],params,locals,il, catalog)?;
                        return Ok(wrap(Expr::UnsignedCompare(cmp,Box::new(a),Box::new(b))));
                    }
                    return Err(invalid("unsupported pointer operation"));
                }
                // Arithmetic operations and comparisons are defined over a
                // common promoted integer type in EDG's typed expression IL.
                // Refuse missing conversions rather than silently comparing
                // signed and unsigned or using the wrong intermediate width.
                if !matches!(op, 21 | 22) && lhs_ty != rhs_ty {
                    return Err(invalid(format!(
                        "unconverted operand types at {}:{}:{} ({lhs_ty:?}, {rhs_ty:?})",
                        node.data.function, node.data.statement_path, node.data.path)));
                }
                if matches!(op, 1 | 2 | 3 | 13 | 14 | 15 | 19..=22)
                    && output != lhs_ty {
                    return Err(invalid("arithmetic result/operand types disagree"));
                }
                let a = Box::new(lower_c_expression(graph, operands[0], params, locals, il, catalog)?);
                let b = Box::new(lower_c_expression(graph, operands[1], params, locals, il, catalog)?);
                match op {
                    1 => Expr::Add(a,b),
                    2 => Expr::Sub(a,b),
                    3 => Expr::Mul(a,b),
                    19 => Expr::IntegerBinary(
                        if lhs_ty.signed { CIntBinaryOp::SignedDivide }
                        else { CIntBinaryOp::UnsignedDivide }, a, b),
                    20 => Expr::IntegerBinary(
                        if lhs_ty.signed { CIntBinaryOp::SignedRemainder }
                        else { CIntBinaryOp::UnsignedRemainder }, a, b),
                    21 => Expr::IntegerBinary(CIntBinaryOp::ShiftLeft, a, b),
                    22 => Expr::IntegerBinary(
                        if lhs_ty.signed { CIntBinaryOp::SignedShiftRight }
                        else { CIntBinaryOp::UnsignedShiftRight }, a, b),
                    5..=10 => {
                        let cmp = match op {
                            5 => CompareOp::Equal, 6 => CompareOp::NotEqual,
                            7 => CompareOp::Less, 8 => CompareOp::LessEqual,
                            9 => CompareOp::Greater, 10 => CompareOp::GreaterEqual,
                            _ => unreachable!(),
                        };
                        if lhs_ty.signed { Expr::Compare(cmp,a,b) }
                        else { Expr::UnsignedCompare(cmp,a,b) }
                    }
                    13 => Expr::BitAnd(a,b),
                    14 => Expr::BitOr(a,b),
                    15 => Expr::BitXor(a,b),
                    _ => return Err(invalid(format!(
                        "unsupported EDG operation at {}:{}:{}",
                        node.data.function, node.data.statement_path, node.data.path))),
                }
            }
        }
        _ => return Err(invalid(format!("unsupported typed EDG expression kind {}",
                                        node.data.kind))),
    };
    Ok(wrap(inner))
}

/// Initialization statements are checked with their original local-store
/// definite-assignment semantics, then lowered to effectful qualified memory
/// accesses. This retains observable initialization without treating a
/// volatile/atomic local as an ordinary Cranelift SSA variable.
fn lower_qualified_initializers(
    body:&mut [Stmt],locals:&SymbolSlots<&crate::LocalVariable>,il:&Il,
) -> Result<(),CodegenError> {
    for stmt in body {
        match stmt {
            Stmt::Store(index,value) if *index<locals.len() => {
                let index=*index;
                let access=scalar_memory_access(il,locals[index].ty)?;
                if access!=MemoryAccess::Ordinary {
                    let ty=cfg_local_type(il,locals[index])?;
                    *stmt=Stmt::Eval(Expr::StoreQualified(
                        ty,access,Box::new(Expr::AddressLocal(index)),
                        Box::new(value.clone())));
                }
            }
            Stmt::If(_,yes,no) => {
                lower_qualified_initializers(yes,locals,il)?;
                lower_qualified_initializers(no,locals,il)?;
            }
            Stmt::While(_,inner) | Stmt::DoWhile(inner,_) |
            Stmt::Switch(_,inner,_) =>
                lower_qualified_initializers(inner,locals,il)?,
            Stmt::For {init,increment,body,..} => {
                lower_qualified_initializers(init,locals,il)?;
                lower_qualified_initializers(increment,locals,il)?;
                lower_qualified_initializers(body,locals,il)?;
            }
            _ => {}
        }
    }
    Ok(())
}
fn compile_il(il: &Il, catalog: &HashMap<crate::SymbolId,CallDeclaration>) -> Result<Vec<Routine>, CodegenError> {
    let graph = Graph::from_il(il).map_err(|e| invalid(format!("EDG graph: {e:?}")))?;
    if !graph.supplemental_execution_admitted() {
        return Err(invalid("detached statement-expression execution is unsupported"));
    }
    let catalog=LoweringCatalog::new(il,catalog);
    let mut out = Vec::new();
    let mut parameters_by_routine=HashMap::<_,Vec<_>>::new();
    for p in &il.function_parameters {parameters_by_routine.entry(p.routine).or_default().push(p);}
    let mut locals_by_routine=HashMap::<_,Vec<_>>::new();
    for v in &il.local_variables {
        if v.static_storage {
            let storage=super::checked_global_storage(il,v.symbol)?;
            if !storage.local_static || v.structured_binding ||
               v.handler_parameter || v.compiler_generated {
                return Err(invalid(format!(
                    "unsupported function-local static storage for {}",v.symbol.0)));
            }
            continue;
        }
        locals_by_routine.entry(v.routine).or_default().push(v);
    }
    let mut storage_sizes=HashMap::new();
    let mut storage_alignments=HashMap::new();
    for entity in &il.entities {
        let crate::Entity::Routine { name, has_definition: true } = entity else { continue };
        let roots: Vec<_> = graph.roots(name).map(|(id,_)| id).collect();
        if roots.len() != 1 { return Err(invalid(format!("{name}: expected one root"))); }
        let routine = graph.routine_for_function(name).ok_or_else(|| invalid("missing routine id"))?;
        let mut args=parameters_by_routine.get(&routine).cloned().unwrap_or_default();
        if args.iter().any(|p|p.implicit_this) {
            return Err(invalid("implicit this parameter unsupported"));
        }
        args.sort_by_key(|p| p.position);
        if args.iter().enumerate().any(|(i,p)| p.position != Some(i as u32)) {
            return Err(invalid("non-contiguous function parameters"));
        }
        let abi = cfg_routine_abi(il, name, routine, &args)?;
        let ids=SymbolSlots::new(args.iter().map(|p|p.symbol).collect(),|symbol|*symbol);
        let parameter_accesses=ids.iter().map(|sym|
            catalog.parameter_access(il,*sym)).collect::<Result<Vec<_>,_>>()?;
        let locals=SymbolSlots::new(locals_by_routine.get(&routine).cloned().unwrap_or_default(),|v|v.symbol);
        if locals.len().checked_add(ids.len()).is_none_or(|n|u32::try_from(n).is_err()) {
            return Err(invalid("local/parameter variable IDs not representable"));
        }
        let mut local_types = locals.iter().map(|v| cfg_local_type(il,v))
            .collect::<Result<Vec<_>,_>>()?;
        let mut local_storage=locals.iter().map(|v| {
            match storage_sizes.entry(v.ty) {
                std::collections::hash_map::Entry::Occupied(e)=>Ok(*e.get()),
                std::collections::hash_map::Entry::Vacant(e)=>{
                    let bytes=u32::try_from(byte_size(il,v.ty)?)
                        .map_err(|_|invalid("oversized local storage"))?;
                    Ok(*e.insert(bytes))
                }
            }
        }).collect::<Result<Vec<_>,_>>()?;
        local_storage.extend(abi.parameters.iter().zip(&abi.aggregate_parameters)
            .map(|(t,aggregate)|u32::from(aggregate.unwrap_or(t.bits/8))));
        let mut local_alignments=Vec::with_capacity(locals.len()+args.len());
        for ty in locals.iter().map(|v|v.ty).chain(args.iter().map(|p|p.ty)) {
            let alignment=match storage_alignments.entry(ty) {
                std::collections::hash_map::Entry::Occupied(e)=>*e.get(),
                std::collections::hash_map::Entry::Vacant(e)=>
                    *e.insert(storage_alignment(il,ty)?.trailing_zeros() as u8),
            };
            local_alignments.push(alignment);
        }
        local_types.extend(abi.parameters.iter().copied());
        let mut body = lower(&graph, roots[0], &ids, &locals, il, &catalog)?;
        let labels=source_labels(&body)?;
        let initialized: HashSet<usize> =
            (locals.len()..(locals.len()+ids.len())).collect();
        let mut checked=initialized.clone();
        // Across user gotos, lexical statement order is not a reliable
        // definite-assignment analysis. Conservatively let Cranelift model
        // all scalar locals as addressable storage and validate the selected
        // target labels separately. Reading a skipped C initializer is UB.
        if !labels.is_empty() { checked.extend(0..locals.len()); }
        let has_fallthrough = check(&body, &mut checked,
            ids.len(), local_types.len(), 0)?;
        if has_fallthrough && abi.result.is_some() {
            return Err(invalid(format!("{name}: some path has no return")));
        }
        lower_qualified_initializers(&mut body,&locals,il)?;
        out.push(Routine { name: name.clone(), parameters: ids.len(),
            locals: locals.len(), body, abi: Some(abi),
            local_types: Some(local_types),local_storage:Some(local_storage),
            local_alignments:Some(local_alignments),parameter_accesses });
    }
    Ok(out)
}
/// Collect addressable named locals and every aggregate-return temporary.
/// These are the explicit Cranelift slots whose conservative upper bound is
/// checked before any FunctionBuilder::create_sized_stack_slot call.
#[derive(Default)]
struct AddressedStorage {
    locals: HashSet<usize>,
    temporary_bytes: u64,
    routines: HashSet<crate::SymbolId>,
    globals: HashSet<crate::SymbolId>,
}
impl AddressedStorage {
    /// Include one 8-byte-aligned result slot for each 9–16 byte call value.
    fn record_call(&mut self, abi:&CAbi) {
        if let Some(bytes)=abi.aggregate_result.filter(|&bytes|bytes>8) {
            self.temporary_bytes=self.temporary_bytes.saturating_add(
                u64::from(bytes)+7);
        }
    }
}
/// SSA locals remain cheap virtual registers; only addressed locals take slots.
fn addressed_expr(expr:&Expr,found:&mut AddressedStorage) {
    match expr {
        Expr::AddressLocal(i) => {found.locals.insert(*i);}
        Expr::Call(symbol,abi,args) => {
            found.routines.insert(*symbol);
            found.record_call(abi);
            for arg in args {addressed_expr(arg,found);}
        },
        Expr::VlaAlloc(_,call) => addressed_expr(call,found),
        Expr::CallIndirect(callee,abi,args) => {
            found.record_call(abi);
            addressed_expr(callee,found);
            for arg in args {addressed_expr(arg,found);}
        },
        Expr::BlockValue(effects,result) => {
            for effect in effects {addressed_expr(effect,found);}
            addressed_expr(result,found);
        },
        Expr::CfgBlock(block) => {
            addressed_stmt(&block.inner.statements,found);
            addressed_expr(&block.inner.result,found);
        },
        Expr::AtomicCompareExchange{object,expected,desired,..} => {
            addressed_expr(object,found);
            addressed_expr(expected,found);
            addressed_expr(desired,found);
        },
        Expr::AtomicFence(_) => {},
        Expr::AtomicLoad(_,_,address) => addressed_expr(address,found),
        Expr::AtomicStore(_,_,address,value) |
        Expr::AtomicFetch(_,_,_,address,value) => {
            addressed_expr(address,found);
            addressed_expr(value,found);
        },
        Expr::StoreAddress(_,a,b) | Expr::StoreQualified(_,_,a,b) |
        Expr::CompoundQualified(_,_,_,_,a,b) |
        Expr::StoreBitField(_,a,b) |
        Expr::CompoundBitField(_,_,_,a,b) |
        Expr::CompoundAddress(_,_,_,a,b) |
        Expr::CopyBytes(_,a,b) |
        Expr::PointerOffset(a,b,_) | Expr::Add(a,b) | Expr::Sub(a,b) |
        Expr::Mul(a,b) | Expr::BitAnd(a,b) | Expr::BitOr(a,b) |
        Expr::BitXor(a,b) | Expr::Compare(_,a,b) | Expr::UnsignedCompare(_,a,b) |
        Expr::IntegerBinary(_,a,b) | Expr::Sequence(a,b) |
        Expr::StoreLocal(_,a,b) => {addressed_expr(a,found);addressed_expr(b,found);}
        Expr::Conditional(a,b,c) | Expr::Select(a,b,c) => {
            addressed_expr(a,found);addressed_expr(b,found);addressed_expr(c,found);
        }
        Expr::Normalize(_,a) | Expr::LoadAddress(_,a) |
        Expr::LoadQualified(_,_,a) |
        Expr::PackAggregate(_,a) |
        Expr::LoadBitField(_,a) | Expr::Neg(a) |
        Expr::AssignLocal(_,_,a) | Expr::CompoundLocal(_,_,_,_,a) |
        Expr::PostAddress(_,_,a) | Expr::PostQualified(_,_,_,a) |
        Expr::PostBitField(_,_,a) =>
            addressed_expr(a,found),
        Expr::MaterializeAggregate(bytes,a) => {
            found.temporary_bytes=found.temporary_bytes
                .saturating_add(u64::from(*bytes)+7);
            addressed_expr(a,found);
        }
        Expr::AssignGlobal(symbol,_,a) | Expr::CompoundGlobal(symbol,_,_,_,a) => {
            found.globals.insert(*symbol);
            addressed_expr(a,found);
        }
        Expr::Global(symbol) | Expr::AddressGlobal(symbol) | Expr::PostGlobal(symbol,..) => {
            found.globals.insert(*symbol);
        }
        Expr::AddressFunction(symbol) => {found.routines.insert(*symbol);}
        Expr::PostLocal(..) | Expr::Constant(_) |
        Expr::Parameter(_) | Expr::Local(_) => {}
    }
}
fn addressed_stmt(body:&[Stmt],found:&mut AddressedStorage) {
    for statement in body {
        match statement {
            Stmt::ZeroAggregate(index,_) |
            Stmt::InitializeAggregate(index,_) => {found.locals.insert(*index);}
            Stmt::Store(_,e) | Stmt::Eval(e) | Stmt::Return(e) |
            Stmt::ReturnAggregate(_,e) => addressed_expr(e,found),
            Stmt::If(c,a,b) => { addressed_expr(c,found);
                addressed_stmt(a,found); addressed_stmt(b,found); },
            Stmt::While(c,body) | Stmt::DoWhile(body,c) =>
                { addressed_expr(c,found); addressed_stmt(body,found); },
            Stmt::Switch(selector,body,selector_ty) => {
                let _=selector_ty;
                addressed_expr(selector,found);
                addressed_stmt(body,found);
            }
            Stmt::For{init,condition,increment,body} => {
                addressed_stmt(init,found);
                if let Some(condition)=condition {addressed_expr(condition,found);}
                addressed_stmt(body,found); addressed_stmt(increment,found);
            }
            Stmt::ReturnVoid | Stmt::Break | Stmt::Continue |
            Stmt::Goto(_) | Stmt::Label(_) | Stmt::Case(_) |
            Stmt::BreakSwitch => {}
        }
    }
}
fn local_address(fb:&mut FunctionBuilder<'_>,stack:&HashMap<usize,StackSlot>,
                 index:usize) -> Result<cranelift_codegen::ir::Value,CodegenError> {
    let slot=stack.get(&index).ok_or_else(||invalid("local lacks an addressable stack slot"))?;
    Ok(fb.ins().stack_addr(types::I64,*slot,0))
}
fn local_read(fb:&mut FunctionBuilder<'_>,vars:&[Variable],
              stack:&HashMap<usize,StackSlot>, local_types:&[CAbiInt],
              index:usize) -> Result<cranelift_codegen::ir::Value,CodegenError> {
    if stack.contains_key(&index) {
        let addr=local_address(fb,stack,index)?;
        Ok(super::memory::load_integer(fb,addr,*local_types.get(index)
            .ok_or_else(||invalid("missing addressable local type"))?))
    } else {
        Ok(fb.use_var(*vars.get(index).ok_or_else(||invalid("invalid local index"))?))
    }
}
fn local_write(fb:&mut FunctionBuilder<'_>,vars:&[Variable],
               stack:&HashMap<usize,StackSlot>,local_types:&[CAbiInt],
               index:usize,value:cranelift_codegen::ir::Value
) -> Result<cranelift_codegen::ir::Value,CodegenError> {
    let ty=*local_types.get(index).ok_or_else(||invalid("invalid local type"))?;
    let normalized=normalize_c_value(fb,value,ty);
    if stack.contains_key(&index) {
        let addr=local_address(fb,stack,index)?;
        super::memory::store_integer(fb,addr,normalized,ty);
    } else {
        fb.def_var(*vars.get(index).ok_or_else(||invalid("invalid local"))?,normalized);
    }
    Ok(normalized)
}
struct CallValues<'a> {
    map:HashMap<crate::SymbolId,(cranelift_codegen::ir::FuncRef,CAbi)>,
    labels:HashMap<crate::SymbolId,Block>,
    images:LocalImageValues<'a>,
    result:Option<CAbiInt>,
    next_temp:Cell<u32>,
}
impl std::ops::Deref for CallValues<'_> {
    type Target=HashMap<crate::SymbolId,(cranelift_codegen::ir::FuncRef,CAbi)>;
    fn deref(&self)->&Self::Target {&self.map}
}
type GlobalValues = HashMap<crate::SymbolId,
    (cranelift_codegen::ir::GlobalValue, CAbiInt, MemoryAccess)>;
fn global_address(
    fb: &mut FunctionBuilder<'_>, globals: &GlobalValues, symbol: crate::SymbolId,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    let (value, _, _) = globals.get(&symbol).ok_or_else(|| invalid(
        format!("unresolved external data symbol {}",symbol.0)))?;
    Ok(fb.ins().global_value(types::I64, *value))
}

/// Shared C compound operation semantics for SSA or memory-backed lvalues.
fn compound_value(
    fb: &mut FunctionBuilder<'_>, before: cranelift_codegen::ir::Value,
    after: cranelift_codegen::ir::Value, ty: CAbiInt, op: CCompoundOp,
) -> cranelift_codegen::ir::Value {
    match op {
        CCompoundOp::Add => fb.ins().iadd(before,after),
        CCompoundOp::Sub => fb.ins().isub(before,after),
        CCompoundOp::Mul => fb.ins().imul(before,after),
        CCompoundOp::And => fb.ins().band(before,after),
        CCompoundOp::Or => fb.ins().bor(before,after),
        CCompoundOp::Xor => fb.ins().bxor(before,after),
        CCompoundOp::Div => emit_integer_binary(
            if ty.signed {CIntBinaryOp::SignedDivide}
            else {CIntBinaryOp::UnsignedDivide},fb,before,after),
        CCompoundOp::Rem => emit_integer_binary(
            if ty.signed {CIntBinaryOp::SignedRemainder}
            else {CIntBinaryOp::UnsignedRemainder},fb,before,after),
        CCompoundOp::Shl => fb.ins().ishl(before,after),
        CCompoundOp::Shr => emit_integer_binary(
            if ty.signed {CIntBinaryOp::SignedShiftRight}
            else {CIntBinaryOp::UnsignedShiftRight},fb,before,after),
    }
}
/// C qualified scalar increment: an atomic update must be indivisible,
/// whereas a volatile update is one observable load followed by one store.
/// The caller evaluates the lvalue address exactly once.
fn emit_qualified_post(
    fb:&mut FunctionBuilder<'_>,ty:CAbiInt,access:MemoryAccess,
    address:cranelift_codegen::ir::Value,delta:i64,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    if ty.is_bool {return Err(invalid("qualified bool increment unsupported"));}
    if access==MemoryAccess::Atomic {
        let value=fb.ins().iconst(types::I64,delta);
        let narrow=if ty.bits==64 {value}
            else {fb.ins().ireduce(ty.cranelift(),value)};
        let old=fb.ins().atomic_rmw(
            ty.cranelift(),MemFlags::new(),
            cranelift_codegen::ir::AtomicRmwOp::Add,address,narrow);
        let old=if ty.bits==64 {old}
            else if ty.signed {fb.ins().sextend(types::I64,old)}
            else {fb.ins().uextend(types::I64,old)};
        return Ok(normalize_c_value(fb,old,ty));
    }
    let old=super::memory::load_integer_access(fb,address,ty,access);
    let amount=fb.ins().iconst(types::I64,delta);
    let next=fb.ins().iadd(old,amount);
    super::memory::store_integer_access(fb,address,next,ty,access);
    Ok(old)
}

/// A C11 qualified compound update uses a native RMW for simple integer
/// operators; multiplying or dividing would need an atomic CAS loop.
/// Volatile operators use the same integer promotions as normal C, with
/// each memory effect retained by the backend.
/// C11 compound arithmetic without a native atomic_rmw opcode must
/// retry with compare-exchange. The RHS and lvalue address are evaluated by
/// the caller *before* entering this loop, so a CAS failure never replays
/// user-visible effects. All operations are sequentially consistent.
fn emit_atomic_cas_compound(
    fb:&mut FunctionBuilder<'_>,ty:CAbiInt,compute_ty:CAbiInt,
    op:CCompoundOp,address:cranelift_codegen::ir::Value,
    rhs:cranelift_codegen::ir::Value,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    if ty.is_bool {return Err(invalid("atomic bool CAS arithmetic unsupported"));}
    if !matches!(op,CCompoundOp::Mul|CCompoundOp::Div|CCompoundOp::Rem|
                 CCompoundOp::Shl|CCompoundOp::Shr) {
        return Err(invalid("unsupported atomic CAS arithmetic operator"));
    }
    let rhs=if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {rhs}
        else {normalize_c_value(fb,rhs,compute_ty)};
    let retry=fb.create_block();
    let done=fb.create_block();
    fb.append_block_param(done,types::I64);
    fb.ins().jump(retry,&[]);
    fb.switch_to_block(retry);
    let old_raw=fb.ins().atomic_load(ty.cranelift(),MemFlags::new(),address);
    let old=if ty.bits==64 {old_raw}
        else if ty.signed {fb.ins().sextend(types::I64,old_raw)}
        else {fb.ins().uextend(types::I64,old_raw)};
    let old=normalize_c_value(fb,old,compute_ty);
    let result=compound_value(fb,old,rhs,compute_ty,op);
    let new=normalize_c_value(fb,result,ty);
    let new_raw=if ty.bits==64 {new}
        else {fb.ins().ireduce(ty.cranelift(),new)};
    let observed=fb.ins().atomic_cas(MemFlags::new(),address,old_raw,new_raw);
    let success=fb.ins().icmp(IntCC::Equal,observed,old_raw);
    fb.ins().brif(success,done,&[new.into()],retry,&[]);
    fb.seal_block(retry);
    fb.seal_block(done);
    fb.switch_to_block(done);
    Ok(fb.block_params(done)[0])
}
fn emit_qualified_compound(
    fb:&mut FunctionBuilder<'_>,ty:CAbiInt,compute_ty:CAbiInt,
    access:MemoryAccess,op:CCompoundOp,address:cranelift_codegen::ir::Value,
    rhs:cranelift_codegen::ir::Value,
)->Result<cranelift_codegen::ir::Value,CodegenError> {
    if ty.is_bool && access==MemoryAccess::Atomic {
        return Err(invalid("atomic bool RMW unsupported"));
    }
    if access==MemoryAccess::Atomic {
        use cranelift_codegen::ir::AtomicRmwOp;
        let atomic_op=match op {
            CCompoundOp::Add=>AtomicRmwOp::Add,
            CCompoundOp::Sub=>AtomicRmwOp::Sub,
            CCompoundOp::And=>AtomicRmwOp::And,
            CCompoundOp::Or=>AtomicRmwOp::Or,
            CCompoundOp::Xor=>AtomicRmwOp::Xor,
            _=>return emit_atomic_cas_compound(fb,ty,compute_ty,op,address,rhs),
        };
        let rhs=normalize_c_value(fb,rhs,ty);
        let narrow=if ty.bits==64 {rhs}
            else {fb.ins().ireduce(ty.cranelift(),rhs)};
        let old=fb.ins().atomic_rmw(ty.cranelift(),MemFlags::new(),atomic_op,address,narrow);
        let old=if ty.bits==64 {old}
            else if ty.signed {fb.ins().sextend(types::I64,old)}
            else {fb.ins().uextend(types::I64,old)};
        let result=match op {
            CCompoundOp::Add=>fb.ins().iadd(old,rhs),
            CCompoundOp::Sub=>fb.ins().isub(old,rhs),
            CCompoundOp::And=>fb.ins().band(old,rhs),
            CCompoundOp::Or=>fb.ins().bor(old,rhs),
            CCompoundOp::Xor=>fb.ins().bxor(old,rhs),
            _=>unreachable!(),
        };
        return Ok(normalize_c_value(fb,result,ty));
    }
    let before=super::memory::load_integer_access(fb,address,ty,access);
    let before=normalize_c_value(fb,before,compute_ty);
    let after=if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {
        rhs
    } else {normalize_c_value(fb,rhs,compute_ty)};
    let result=compound_value(fb,before,after,compute_ty,op);
    Ok(super::memory::store_integer_access(fb,address,result,ty,access))
}
fn emit_expr(
    e: &Expr, fb: &mut FunctionBuilder<'_>,
    params: &[cranelift_codegen::ir::Value], vars: &[Variable],
    globals: &GlobalValues, stack: &HashMap<usize,StackSlot>,
    local_types: &[CAbiInt], calls: &CallValues<'_>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    Ok(match e {
        Expr::Constant(v) => fb.ins().iconst(types::I64, *v),
        Expr::Parameter(i) => *params.get(*i).ok_or_else(|| invalid("invalid parameter"))?,
        Expr::Local(i) => local_read(fb,vars,stack,local_types,*i)?,
        Expr::BlockValue(effects,result) => {
            for effect in effects {
                let _=emit_expr(effect,fb,params,vars,globals,stack,local_types,calls)?;
            }
            emit_expr(result,fb,params,vars,globals,stack,local_types,calls)?
        }
        Expr::CfgBlock(block) => {
            let id=calls.next_temp.get();
            let next=id.checked_add(1).ok_or_else(||invalid("CFG temporary variable overflow"))?;
            calls.next_temp.set(next);
            let result_var=Variable::from_u32(id);
            fb.declare_var(result_var,types::I64);
            let zero=fb.ins().iconst(types::I64,0);
            fb.def_var(result_var,zero);
            let join=fb.create_block();
            let live=emit_body(&block.inner.statements,fb,params,vars,None,
                local_types,calls.result,globals,stack,calls,
                &calls.labels,None,&calls.images)?;
            if live {
                let value=emit_expr(&block.inner.result,fb,params,vars,
                    globals,stack,local_types,calls)?;
                fb.def_var(result_var,value);
                fb.ins().jump(join,&[]);
            }
            fb.seal_block(join);
            fb.switch_to_block(join);
            fb.use_var(result_var)
        }
        Expr::VlaAlloc(_,call) => {
            // Lowered EDG call remains the single source of side effects.
            emit_expr(call,fb,params,vars,globals,stack,local_types,calls)?
        }
        Expr::AddressFunction(symbol) => {
            let (reference,_)=calls.get(symbol)
                .ok_or_else(||invalid("routine address has no declared function"))?;
            fb.ins().func_addr(types::I64,*reference)
        }
        Expr::Call(..) | Expr::CallIndirect(..) => {
            let (abi,arguments)=match e {
                Expr::Call(_,abi,args) | Expr::CallIndirect(_,abi,args) => (abi,args),
                _ => unreachable!(),
            };
            if arguments.len()!=abi.parameters.len() {
                return Err(invalid("call argument count/ABI mismatch"));
            }
            // C and C++ require the function designator to be evaluated
            // before entering the called function. Evaluate it once here.
            let indirect_target=if let Expr::CallIndirect(callee,_,_)=e {
                Some(emit_expr(callee,fb,params,vars,globals,stack,local_types,calls)?)
            } else {None};
            let direct_ref=if let Expr::Call(symbol,_,_)=e {
                let (reference,declared)=calls.get(symbol)
                    .ok_or_else(||invalid("direct call has no declared function"))?;
                if abi!=declared {return Err(invalid("direct call ABI mismatch"));}
                Some(*reference)
            } else {None};
            let plan=abi.passing_plan()?;
            let mut values=Vec::with_capacity(plan.machine_parameters().len());
            for (arg,entry) in arguments.iter().zip(&plan.parameters) {
                let value=emit_expr(arg,fb,params,vars,globals,stack,local_types,calls)?;
                match entry.mode {
                    target::PassingMode::AggregateByValue{bytes} if bytes>8 => {
                        // Evaluated once; the target ABI plan owns its pieces.
                        values.extend(target::ABI.pack_argument(fb,value,bytes)?);
                    }
                    target::PassingMode::Indirect =>
                        return Err(invalid("indirect ABI argument lowering unavailable")),
                    _ => {
                        let ty=entry.pieces.first().ok_or_else(||
                            invalid("missing scalar ABI piece"))?.ty;
                        // C _Bool converts every nonzero source integer or
                        // pointer to 1 *before* ABI narrowing to i8. Merely
                        // reducing the low byte turns values like 256 and
                        // -256 into false, unlike the C implicit conversion.
                        let value=if ty.is_bool {
                            normalize_c_value(fb,value,ty)
                        } else {value};
                        values.push(if ty.bits==64 {value}
                            else {fb.ins().ireduce(ty.cranelift(),value)});
                    }
                }
            }
            let inst=if let Some(target)=indirect_target {
                // Signatures are target-call-convention descriptors. They
                // intentionally share the same passing plan as direct calls.
                let mut signature=cranelift_codegen::ir::Signature::new(
                    fb.func.signature.call_conv);
                for ty in plan.machine_parameters() {
                    signature.params.push(AbiParam::new(ty.cranelift()));
                }
                for ty in plan.machine_returns() {
                    signature.returns.push(AbiParam::new(ty.cranelift()));
                }
                let reference=fb.import_signature(signature);
                fb.ins().call_indirect(reference,target,&values)
            } else {
                fb.ins().call(direct_ref.ok_or_else(||invalid("missing direct callee"))?,&values)
            };
            if let Some(bytes)=abi.aggregate_result.filter(|bytes|*bytes>8) {
                let returned=fb.inst_results(inst).to_vec();
                if returned.len()!=2 {
                    return Err(invalid("two-register aggregate call result mismatch"));
                }
                let slot=fb.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,u32::from(bytes),3));
                let address=fb.ins().stack_addr(types::I64,slot,0);
                target::ABI.materialize_aggregate(fb,address,bytes,&returned)?;
                address
            } else if let Some(ty)=abi.result {
                let result=*fb.inst_results(inst).first()
                    .ok_or_else(||invalid("non-void call has no result"))?;
                if ty.bits==64 {result}
                else if ty.signed {fb.ins().sextend(types::I64,result)}
                else {fb.ins().uextend(types::I64,result)}
            } else {fb.ins().iconst(types::I64,0)}
        },
        Expr::AddressLocal(i) => local_address(fb,stack,*i)?,
        Expr::AddressGlobal(symbol) => global_address(fb,globals,*symbol)?,
        Expr::LoadAddress(ty,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::load_integer(fb,address,*ty)
        }
        Expr::LoadQualified(ty,access,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::load_integer_access(fb,address,*ty,*access)
        }
        Expr::AtomicLoad(ty,order,address) => {
            crate::memory_order::validate_order(
                crate::memory_order::AtomicOperation::Load,*order)
                .map_err(|e|invalid(format!("atomic load order: {e}")))?;
            let address=emit_expr(address,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::load_integer_access(fb,address,*ty,MemoryAccess::Atomic)
        }
        Expr::AtomicStore(ty,order,address,value) => {
            crate::memory_order::validate_order(
                crate::memory_order::AtomicOperation::Store,*order)
                .map_err(|e|invalid(format!("atomic store order: {e}")))?;
            let address=emit_expr(address,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::store_integer_access(fb,address,value,*ty,MemoryAccess::Atomic);
            fb.ins().iconst(types::I64,0)
        }
        Expr::AtomicFetch(ty,order,operation,address,value) => {
            crate::memory_order::validate_order(
                crate::memory_order::AtomicOperation::ReadModifyWrite,*order)
                .map_err(|e|invalid(format!("atomic fetch order: {e}")))?;
            let address=emit_expr(address,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            let value=normalize_c_value(fb,value,*ty);
            let narrow=if ty.bits==64 {value} else {fb.ins().ireduce(ty.cranelift(),value)};
            let op=match operation {
                AtomicFetchOp::Exchange=>cranelift_codegen::ir::AtomicRmwOp::Xchg,
                AtomicFetchOp::Add=>cranelift_codegen::ir::AtomicRmwOp::Add,
                AtomicFetchOp::Sub=>cranelift_codegen::ir::AtomicRmwOp::Sub,
                AtomicFetchOp::And=>cranelift_codegen::ir::AtomicRmwOp::And,
                AtomicFetchOp::Or=>cranelift_codegen::ir::AtomicRmwOp::Or,
                AtomicFetchOp::Xor=>cranelift_codegen::ir::AtomicRmwOp::Xor,
            };
            let old=fb.ins().atomic_rmw(ty.cranelift(),MemFlags::new(),op,address,narrow);
            let old=if ty.bits==64 {old}
                else if ty.signed {fb.ins().sextend(types::I64,old)}
                else {fb.ins().uextend(types::I64,old)};
            normalize_c_value(fb,old,*ty)
        }
        Expr::AtomicFence(order) => {
            crate::memory_order::validate_order(
                crate::memory_order::AtomicOperation::Fence,*order)
                .map_err(|e|invalid(format!("atomic fence order: {e}")))?;
            fb.ins().fence();
            fb.ins().iconst(types::I64,0)
        }
        Expr::PackAggregate(bytes,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            target::ABI.pack_result(fb,address,*bytes)?
        }
        Expr::MaterializeAggregate(bytes,packed) => {
            if !(1..=8).contains(bytes) {
                return Err(invalid("invalid packed aggregate materialization width"));
            }
            let value=emit_expr(packed,fb,params,vars,globals,stack,local_types,calls)?;
            let slot=fb.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,u32::from(*bytes),3));
            let address=fb.ins().stack_addr(types::I64,slot,0);
            target::ABI.materialize_aggregate(fb,address,*bytes,&[value])?;
            address
        }
        Expr::AtomicCompareExchange{ty,success,failure,weak,object,expected,desired} => {
            // The checked source expression supplies evaluated object, expected
            // and desired in source order; compare-exchange never reevaluates
            // any of them while performing the machine CAS.
            let object=emit_expr(object,fb,params,vars,globals,stack,local_types,calls)?;
            let expected=emit_expr(expected,fb,params,vars,globals,stack,local_types,calls)?;
            let desired=emit_expr(desired,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::atomic_compare_exchange_integer(
                fb,object,expected,desired,*ty,*success,*failure,*weak)?
        }
        Expr::LoadBitField(layout,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::load_bitfield(fb,address,*layout)?
        }
        Expr::StoreAddress(ty,pointer,value) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::store_integer(fb,address,value,*ty)
        }
        Expr::StoreQualified(ty,access,pointer,value) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::store_integer_access(fb,address,value,*ty,*access)
        }
        Expr::StoreBitField(layout,pointer,value) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            super::memory::store_bitfield(fb,address,value,*layout)?
        }
        Expr::CompoundBitField(layout,compute_ty,op,pointer,rhs) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let (original,before)=super::memory::load_bitfield_with_raw(
                fb,address,*layout)?;
            let after=emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            let before=normalize_c_value(fb,before,*compute_ty);
            let after=if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {
                after
            } else {normalize_c_value(fb,after,*compute_ty)};
            let computed=compound_value(fb,before,after,*compute_ty,*op);
            if layout.access==MemoryAccess::Ordinary {
                // Ordinary C bitfield stores reload the occupied span after
                // RHS evaluation so aliasing side effects are preserved.
                super::memory::store_bitfield(fb,address,computed,*layout)?
            } else {
                super::memory::store_bitfield_with_raw(
                    fb,address,*layout,original,computed)?
            }
        }
        Expr::PostBitField(layout,delta,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let (original,before)=super::memory::load_bitfield_with_raw(
                fb,address,*layout)?;
            let delta=fb.ins().iconst(types::I64,*delta);
            let next=fb.ins().iadd(before,delta);
            super::memory::store_bitfield_with_raw(
                fb,address,*layout,original,next)?;
            before
        }
        Expr::CopyBytes(bytes,destination,source) => {
            if *bytes==0 {return Err(invalid("empty aggregate byte copy"));}
            let dst=emit_expr(destination,fb,params,vars,globals,stack,local_types,calls)?;
            let src=emit_expr(source,fb,params,vars,globals,stack,local_types,calls)?;
            emit_object_copy(fb,dst,src,*bytes as usize);
            dst
        }
        Expr::CompoundAddress(ty,compute_ty,op,pointer,rhs) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let before=super::memory::load_integer(fb,address,*ty);
            let after=emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            let before=normalize_c_value(fb,before,*compute_ty);
            let after=if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {
                after
            } else {
                normalize_c_value(fb,after,*compute_ty)
            };
            let result=compound_value(fb,before,after,*compute_ty,*op);
            super::memory::store_integer(fb,address,result,*ty)
        }
        Expr::PostAddress(ty,delta,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let old=super::memory::load_integer(fb,address,*ty);
            let delta=fb.ins().iconst(types::I64,*delta);
            let value=fb.ins().iadd(old,delta);
            super::memory::store_integer(fb,address,value,*ty);
            old
        }
        Expr::PostQualified(ty,access,delta,pointer) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            emit_qualified_post(fb,*ty,*access,address,*delta)?
        }
        Expr::CompoundQualified(ty,compute_ty,access,op,pointer,rhs) => {
            let address=emit_expr(pointer,fb,params,vars,globals,stack,local_types,calls)?;
            let value=emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            emit_qualified_compound(fb,*ty,*compute_ty,*access,*op,address,value)?
        }
        Expr::PointerOffset(base,index,stride) => {
            let base=emit_expr(base,fb,params,vars,globals,stack,local_types,calls)?;
            let index=emit_expr(index,fb,params,vars,globals,stack,local_types,calls)?;
            let stride=fb.ins().iconst(types::I64,*stride as i64);
            let offset=fb.ins().imul(index,stride);
            fb.ins().iadd(base,offset)
        },
        Expr::Global(symbol) => {
            let (_,ty,access) = globals.get(symbol).ok_or_else(|| invalid("unknown global"))?;
            let address = global_address(fb,globals,*symbol)?;
            super::memory::load_integer_access(fb,address,*ty,*access)
        }
        Expr::AssignGlobal(symbol,ty,rhs) => {
            let value = emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            let address = global_address(fb,globals,*symbol)?;
            let (_,_,access)=globals.get(symbol)
                .ok_or_else(||invalid("global assignment access missing"))?;
            super::memory::store_integer_access(fb,address,value,*ty,*access)
        }
        Expr::PostGlobal(symbol,ty,delta) => {
            let (_,_,access)=globals.get(symbol)
                .ok_or_else(||invalid("global increment access missing"))?;
            if *access==MemoryAccess::Atomic {
                if ty.is_bool {return Err(invalid("atomic bool increment unsupported"));}
                let address=global_address(fb,globals,*symbol)?;
                let value=fb.ins().iconst(types::I64,*delta);
                let value=if ty.bits==64 {value}
                    else {fb.ins().ireduce(ty.cranelift(),value)};
                let old=fb.ins().atomic_rmw(
                    ty.cranelift(),MemFlags::new(),
                    cranelift_codegen::ir::AtomicRmwOp::Add,address,value);
                let old=if ty.bits==64 {old}
                    else if ty.signed {fb.ins().sextend(types::I64,old)}
                    else {fb.ins().uextend(types::I64,old)};
                return Ok(normalize_c_value(fb,old,*ty));
            }
            let address = global_address(fb,globals,*symbol)?;
            let old = super::memory::load_integer_access(fb,address,*ty,*access);
            let delta = fb.ins().iconst(types::I64,*delta);
            let value = fb.ins().iadd(old,delta);
            super::memory::store_integer_access(fb,address,value,*ty,*access);
            old
        }
        Expr::CompoundGlobal(symbol,ty,compute_ty,op,rhs) => {
            // Evaluate destination once, then RHS, then perform one store.
            let (_,_,access)=globals.get(symbol)
                .ok_or_else(||invalid("global compound access missing"))?;
            if *access==MemoryAccess::Atomic {
                // Reuse the same integer RMW/CAS implementation for global
                // storage and qualified pointer lvalues, keeping the
                // target-owned memory-order semantics in one place.
                let address=global_address(fb,globals,*symbol)?;
                let operand=emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
                return emit_qualified_compound(
                    fb,*ty,*compute_ty,*access,*op,address,operand);
            }
            let address = global_address(fb,globals,*symbol)?;
            let old = super::memory::load_integer_access(fb,address,*ty,*access);
            let after = emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            let before = normalize_c_value(fb,old,*compute_ty);
            let after = if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {
                after
            } else {
                normalize_c_value(fb,after,*compute_ty)
            };
            let result = compound_value(fb,before,after,*compute_ty,*op);
            super::memory::store_integer_access(fb,address,result,*ty,*access)
        },
        Expr::StoreLocal(..) => return Err(invalid("nested assignment unsupported")),
        Expr::Normalize(ty, a) => {
            let value = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            normalize_c_value(fb, value, *ty)
        }
        Expr::Neg(a) => {
            let v = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            fb.ins().ineg(v)
        }
        Expr::IntegerBinary(op,a,b) => {
            let lhs = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            let rhs = emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?;
            emit_integer_binary(*op, fb, lhs, rhs)
        }
        Expr::Sequence(a,b) => {
            let _ = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?
        }
        Expr::AssignLocal(index,_ty,value) => {
            let raw = emit_expr(value,fb,params,vars,globals,stack,local_types,calls)?;
            local_write(fb,vars,stack,local_types,*index,raw)?
        }
        Expr::PostLocal(index,_ty,delta) => {
            let old = local_read(fb,vars,stack,local_types,*index)?;
            let amount = fb.ins().iconst(types::I64,*delta);
            let next = fb.ins().iadd(old,amount);
            local_write(fb,vars,stack,local_types,*index,next)?;
            old
        }
        Expr::CompoundLocal(index,_ty,compute_ty,op,rhs) => {
            let before = local_read(fb,vars,stack,local_types,*index)?;
            let after = emit_expr(rhs,fb,params,vars,globals,stack,local_types,calls)?;
            let before = normalize_c_value(fb,before,*compute_ty);
            let after = if matches!(op,CCompoundOp::Shl|CCompoundOp::Shr) {
                after
            } else {
                normalize_c_value(fb,after,*compute_ty)
            };
            let result = compound_value(fb,before,after,*compute_ty,*op);
            local_write(fb,vars,stack,local_types,*index,result)?
        }
        Expr::Conditional(c,a,b) => {
            let test = emit_expr(c,fb,params,vars,globals,stack,local_types,calls)?;
            let flag = fb.ins().icmp_imm(IntCC::NotEqual,test,0);
            let yes = fb.create_block();
            let no = fb.create_block();
            let merge = fb.create_block();
            fb.append_block_param(merge, types::I64);
            fb.ins().brif(flag, yes, &[], no, &[]);
            fb.seal_block(yes);
            fb.seal_block(no);
            fb.switch_to_block(yes);
            let yes_value = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            fb.ins().jump(merge, &[yes_value.into()]);
            fb.switch_to_block(no);
            let no_value = emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?;
            fb.ins().jump(merge, &[no_value.into()]);
            fb.seal_block(merge);
            fb.switch_to_block(merge);
            fb.block_params(merge)[0]
        }
        Expr::Add(a,b) | Expr::Sub(a,b) | Expr::Mul(a,b) |
        Expr::BitAnd(a,b) | Expr::BitOr(a,b) | Expr::BitXor(a,b) => {
            let a = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            let b = emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?;
            match e {
                Expr::Add(..) => fb.ins().iadd(a,b),
                Expr::Sub(..) => fb.ins().isub(a,b),
                Expr::Mul(..) => fb.ins().imul(a,b),
                Expr::BitAnd(..) => fb.ins().band(a,b),
                Expr::BitOr(..) => fb.ins().bor(a,b),
                Expr::BitXor(..) => fb.ins().bxor(a,b),
                _ => unreachable!(),
            }
        }
        Expr::Compare(op,a,b) | Expr::UnsignedCompare(op,a,b) => {
            let unsigned = matches!(e, Expr::UnsignedCompare(..));
            let a = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            let b = emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?;
            let cc = match (op, unsigned) {
                (CompareOp::Equal, _) => IntCC::Equal,
                (CompareOp::NotEqual, _) => IntCC::NotEqual,
                (CompareOp::Less, false) => IntCC::SignedLessThan,
                (CompareOp::LessEqual, false) => IntCC::SignedLessThanOrEqual,
                (CompareOp::Greater, false) => IntCC::SignedGreaterThan,
                (CompareOp::GreaterEqual, false) => IntCC::SignedGreaterThanOrEqual,
                (CompareOp::Less, true) => IntCC::UnsignedLessThan,
                (CompareOp::LessEqual, true) => IntCC::UnsignedLessThanOrEqual,
                (CompareOp::Greater, true) => IntCC::UnsignedGreaterThan,
                (CompareOp::GreaterEqual, true) => IntCC::UnsignedGreaterThanOrEqual,
            };
            let test = fb.ins().icmp(cc,a,b);
            let one = fb.ins().iconst(types::I64,1);
            let zero = fb.ins().iconst(types::I64,0);
            fb.ins().select(test,one,zero)
        }
        Expr::Select(c,a,b) => {
            let test = emit_expr(c,fb,params,vars,globals,stack,local_types,calls)?;
            let a = emit_expr(a,fb,params,vars,globals,stack,local_types,calls)?;
            let b = emit_expr(b,fb,params,vars,globals,stack,local_types,calls)?;
            let nonzero = fb.ins().icmp_imm(IntCC::NotEqual,test,0);
            fb.ins().select(nonzero,a,b)
        }
    })
}
#[derive(Clone, Copy)]
struct LoopTargets<'a> {
    break_to: Block,
    continue_to: Block,
    saw_break: &'a Cell<bool>,
    saw_continue: &'a Cell<bool>,
}
// A code-size heuristic, not an admission limit. Small objects use
// straight-line stores; larger objects use one counted word-copy/fill
// loop and a constant-sized tail. No dependency on libc is introduced.
fn use_bulk_initializer(bytes:usize)->bool { bytes>=64 }

type LocalImageValues<'a> = HashMap<&'a [u8],cranelift_codegen::ir::GlobalValue>;

fn local_constant_images(body:&[Stmt])->HashSet<&[u8]> {
    enum Work<'a> { Stmts(&'a [Stmt]), Expr(&'a Expr) }
    let mut images=HashSet::new();
    let mut pending=vec![Work::Stmts(body)];
    while let Some(work)=pending.pop() {
        match work {
            Work::Stmts(chunk)=>{
                for stmt in chunk {
                    match stmt {
                        Stmt::InitializeAggregate(_,bytes) if use_bulk_initializer(bytes.len()) => {
                            images.insert(bytes.as_slice());
                        }
                        Stmt::Store(_,e) | Stmt::Eval(e) | Stmt::Return(e) |
                        Stmt::ReturnAggregate(_,e) => pending.push(Work::Expr(e)),
                        Stmt::If(condition,yes,no)=>{
                            pending.push(Work::Expr(condition));
                            pending.push(Work::Stmts(yes));
                            pending.push(Work::Stmts(no));
                        }
                        Stmt::While(condition,body)=>{
                            pending.push(Work::Expr(condition));
                            pending.push(Work::Stmts(body));
                        }
                        Stmt::DoWhile(body,condition)=>{
                            pending.push(Work::Stmts(body));
                            pending.push(Work::Expr(condition));
                        }
                        Stmt::Switch(selector,body,_)=>{
                            pending.push(Work::Expr(selector));
                            pending.push(Work::Stmts(body));
                        }
                        Stmt::For{init,condition,increment,body}=>{
                            pending.push(Work::Stmts(init));
                            if let Some(condition)=condition {pending.push(Work::Expr(condition));}
                            pending.push(Work::Stmts(increment));
                            pending.push(Work::Stmts(body));
                        }
                        _=>{}
                    }
                }
            }
            Work::Expr(expr)=>match expr {
                Expr::CfgBlock(block)=>{
                    pending.push(Work::Stmts(&block.inner.statements));
                    pending.push(Work::Expr(&block.inner.result));
                }
                Expr::BlockValue(effects,result)=>{
                    for effect in effects {pending.push(Work::Expr(effect));}
                    pending.push(Work::Expr(result));
                }
                Expr::Call(_,_,args)=>{
                    for arg in args {pending.push(Work::Expr(arg));}
                }
                Expr::CallIndirect(callee,_,args)=>{
                    pending.push(Work::Expr(callee));
                    for arg in args {pending.push(Work::Expr(arg));}
                }
                Expr::StoreAddress(_,a,b) | Expr::StoreQualified(_,_,a,b) |
                Expr::AtomicStore(_,_,a,b) | Expr::AtomicFetch(_,_,_,a,b) |
                Expr::StoreBitField(_,a,b) | Expr::CompoundBitField(_,_,_,a,b) |
                Expr::CopyBytes(_,a,b) | Expr::CompoundAddress(_,_,_,a,b) |
                Expr::PointerOffset(a,b,_) | Expr::StoreLocal(_,a,b) |
                Expr::Add(a,b) | Expr::Sub(a,b) | Expr::Mul(a,b) |
                Expr::IntegerBinary(_,a,b) | Expr::BitAnd(a,b) | Expr::BitOr(a,b) |
                Expr::BitXor(a,b) | Expr::Compare(_,a,b) | Expr::UnsignedCompare(_,a,b) |
                Expr::Sequence(a,b)=>{
                    pending.push(Work::Expr(a));
                    pending.push(Work::Expr(b));
                }
                Expr::AtomicCompareExchange{object,expected,desired,..}=>{
                    pending.push(Work::Expr(object));
                    pending.push(Work::Expr(expected));
                    pending.push(Work::Expr(desired));
                }
                Expr::Conditional(a,b,c) | Expr::Select(a,b,c)=>{
                    pending.push(Work::Expr(a));
                    pending.push(Work::Expr(b));
                    pending.push(Work::Expr(c));
                }
                Expr::LoadAddress(_,a) | Expr::LoadQualified(_,_,a) |
                Expr::AtomicLoad(_,_,a) | Expr::PostQualified(_,_,_,a) |
                Expr::CompoundQualified(_,_,_,_,a,_) | Expr::PackAggregate(_,a) |
                Expr::MaterializeAggregate(_,a) |
                Expr::LoadBitField(_,a) | Expr::PostBitField(_,_,a) |
                Expr::PostAddress(_,_,a) | Expr::AssignGlobal(_,_,a) |
                Expr::CompoundGlobal(_,_,_,_,a) | Expr::Neg(a) |
                Expr::Normalize(_,a) | Expr::AssignLocal(_,_,a) |
                Expr::CompoundLocal(_,_,_,_,a) | Expr::VlaAlloc(_,a) =>
                    pending.push(Work::Expr(a)),
                Expr::PostGlobal(..) | Expr::Constant(_) | Expr::Parameter(_) |
                Expr::Local(_) | Expr::Global(_) | Expr::AddressGlobal(_) |
                Expr::AddressFunction(_) | Expr::AddressLocal(_) | Expr::AtomicFence(_) |
                Expr::PostLocal(..) => {}
            }
        }
    }
    images
}

// Copy an object representation without touching bytes outside its extent.
// A small copy loads all chunks before any store; a large copy chooses
// direction as memmove would, including overlapping and identical objects.
fn emit_object_copy(
    fb:&mut FunctionBuilder<'_>,dst:cranelift_codegen::ir::Value,
    src:cranelift_codegen::ir::Value,size:usize,
) {
    if !use_bulk_initializer(size) {
        let mut values=Vec::new();
        let mut offset=0;
        while offset<size {
            let ty=copy_chunk_type(size-offset);
            let value=fb.ins().load(ty,MemFlags::new(),src,offset as i32);
            values.push((offset,value));
            offset+=ty.bytes() as usize;
        }
        for (offset,value) in values {
            fb.ins().store(MemFlags::new(),value,dst,offset as i32);
        }
        return;
    }
    let reverse=fb.create_block();
    let forward=fb.create_block();
    let done=fb.create_block();
    let higher=fb.ins().icmp(IntCC::UnsignedGreaterThan,dst,src);
    let distance=fb.ins().isub(dst,src);
    let overlaps=fb.ins().icmp_imm(IntCC::UnsignedLessThan,distance,size as i64);
    let backward=fb.ins().band(higher,overlaps);
    fb.ins().brif(backward,reverse,&[],forward,&[]);
    let bulk=size & !7;
    fb.switch_to_block(forward);
    fb.seal_block(forward);
    emit_copy_words(fb,dst,src,bulk,false);
    let mut offset=bulk;
    while offset<size {
        let ty=copy_chunk_type(size-offset);
        let from=fb.ins().iadd_imm(src,offset as i64);
        let to=fb.ins().iadd_imm(dst,offset as i64);
        let value=fb.ins().load(ty,MemFlags::new(),from,0);
        fb.ins().store(MemFlags::new(),value,to,0);
        offset+=ty.bytes() as usize;
    }
    fb.ins().jump(done,&[]);
    fb.switch_to_block(reverse);
    fb.seal_block(reverse);
    // Copy the high partial word first, in descending address order.
    let mut offset=size;
    while offset>bulk {
        let ty=copy_chunk_type(offset-bulk);
        offset-=ty.bytes() as usize;
        let from=fb.ins().iadd_imm(src,offset as i64);
        let to=fb.ins().iadd_imm(dst,offset as i64);
        let value=fb.ins().load(ty,MemFlags::new(),from,0);
        fb.ins().store(MemFlags::new(),value,to,0);
    }
    emit_copy_words(fb,dst,src,bulk,true);
    fb.ins().jump(done,&[]);
    fb.switch_to_block(done);
    fb.seal_block(done);
}
fn copy_chunk_type(remaining:usize)->cranelift_codegen::ir::Type {
    if remaining>=8 {types::I64} else if remaining>=4 {types::I32}
    else if remaining>=2 {types::I16} else {types::I8}
}
fn emit_copy_words(
    fb:&mut FunctionBuilder<'_>,dst:cranelift_codegen::ir::Value,
    src:cranelift_codegen::ir::Value,bulk:usize,reverse:bool,
) {
    if bulk==0 {return;}
    let head=fb.create_block();
    let done=fb.create_block();
    fb.append_block_param(head,types::I64);
    let start=fb.ins().iconst(types::I64,if reverse {bulk as i64} else {0});
    fb.ins().jump(head,&[start.into()]);
    fb.switch_to_block(head);
    let index=fb.block_params(head)[0];
    let offset=if reverse {fb.ins().iadd_imm(index,-8)} else {index};
    let from=fb.ins().iadd(src,offset);
    let to=fb.ins().iadd(dst,offset);
    let value=fb.ins().load(types::I64,MemFlags::new(),from,0);
    fb.ins().store(MemFlags::new(),value,to,0);
    let next=if reverse {offset} else {fb.ins().iadd_imm(offset,8)};
    let more=if reverse {fb.ins().icmp_imm(IntCC::NotEqual,next,0)}
        else {fb.ins().icmp_imm(IntCC::UnsignedLessThan,next,bulk as i64)};
    fb.ins().brif(more,head,&[next.into()],done,&[]);
    fb.seal_block(head);
    fb.switch_to_block(done);
    fb.seal_block(done);
}

fn emit_local_image(
    fb:&mut FunctionBuilder<'_>,base:cranelift_codegen::ir::Value,
    size:usize,bytes:Option<&[u8]>,source:Option<cranelift_codegen::ir::Value>,
) {
    let mut offset=0;
    if use_bulk_initializer(size) {
        let bulk=size & !7;
        let loop_block=fb.create_block();
        let done=fb.create_block();
        fb.append_block_param(loop_block,types::I64);
        let start=fb.ins().iconst(types::I64,0);
        fb.ins().jump(loop_block,&[start.into()]);
        fb.switch_to_block(loop_block);
        let index=fb.block_params(loop_block)[0];
        let dest=fb.ins().iadd(base,index);
        let value=if let Some(src)=source {
            let addr=fb.ins().iadd(src,index);
            fb.ins().load(types::I64,MemFlags::new(),addr,0)
        } else {fb.ins().iconst(types::I64,0)};
        fb.ins().store(MemFlags::new(),value,dest,0);
        let next=fb.ins().iadd_imm(index,8);
        let more=fb.ins().icmp_imm(IntCC::UnsignedLessThan,next,bulk as i64);
        fb.ins().brif(more,loop_block,&[next.into()],done,&[]);
        fb.seal_block(loop_block);
        fb.switch_to_block(done);
        fb.seal_block(done);
        offset=bulk;
    }
    while offset<size {
        let remaining=size-offset;
        let width=if remaining>=8 {8} else if remaining>=4 {4}
            else if remaining>=2 {2} else {1};
        let mut raw=[0u8;8];
        if let Some(bytes)=bytes {
            raw[..width].copy_from_slice(&bytes[offset..offset+width]);
        }
        let value=fb.ins().iconst(types::I64,u64::from_le_bytes(raw) as i64);
        let addr=if offset==0 {base} else {fb.ins().iadd_imm(base,offset as i64)};
        let ty=CAbiInt{bits:(width*8) as u8,signed:false,is_bool:false};
        super::memory::store_integer(fb,addr,value,ty);
        offset+=width;
    }
}

fn emit_body(
    stmts: &[Stmt], fb: &mut FunctionBuilder<'_>,
    args: &[cranelift_codegen::ir::Value], vars: &[Variable],
    outer: Option<LoopTargets<'_>>,
    local_types: &[CAbiInt], result: Option<CAbiInt>,
    globals: &GlobalValues,stack:&HashMap<usize,StackSlot>,
    calls: &CallValues<'_>, labels:&HashMap<crate::SymbolId,Block>,
    switch_break:Option<Block>,
    images:&LocalImageValues,
) -> Result<bool, CodegenError> {
    let mut live = true;
    for stmt in stmts {
        if !live && !matches!(stmt,Stmt::Label(_)) {continue;}
        match stmt {
            Stmt::BreakSwitch => {
                let dest=switch_break.ok_or_else(||
                    invalid("switch break outside switch"))?;
                fb.ins().jump(dest,&[]);
                live=false;
            }
            Stmt::Case(_) => return Err(invalid("case label outside switch dispatcher")),
            Stmt::Switch(selector,body,selector_ty) => {
                let cases=check_switch_segments(body,*selector_ty)?;
                let exit=fb.create_block();
                let blocks:Vec<Block>=(0..cases.len()).map(|_|
                    fb.create_block()).collect();
                // Evaluate C's switch selector exactly once.
                let selector=emit_expr(selector,fb,args,vars,globals,stack,local_types,calls)?;
                let selector=normalize_c_value(fb,selector,*selector_ty);
                let default=cases.iter().position(|(v,_)|v.is_none());
                for (idx,(value,_)) in cases.iter().enumerate() {
                    let Some((low,high))=value else {continue;};
                    let next=fb.create_block();
                    let match_case=if low==high {
                        fb.ins().icmp_imm(IntCC::Equal,selector,*low)
                    } else {
                        let (ge,le)=if selector_ty.signed {
                            (IntCC::SignedGreaterThanOrEqual,IntCC::SignedLessThanOrEqual)
                        } else {
                            (IntCC::UnsignedGreaterThanOrEqual,IntCC::UnsignedLessThanOrEqual)
                        };
                        let a=fb.ins().icmp_imm(ge,selector,*low);
                        let b=fb.ins().icmp_imm(le,selector,*high);
                        fb.ins().band(a,b)
                    };
                    fb.ins().brif(match_case,blocks[idx],&[],next,&[]);
                    fb.switch_to_block(next);
                    fb.seal_block(next);
                }
                fb.ins().jump(default.map(|i|blocks[i]).unwrap_or(exit),&[]);
                let mut final_fallthrough=false;
                for (i,(_,chunk)) in cases.iter().enumerate() {
                    fb.switch_to_block(blocks[i]);
                    let arm_live=emit_body(chunk,fb,args,vars,outer,local_types,
                        result,globals,stack,calls,labels,Some(exit),images)?;
                    if arm_live {
                        let target=blocks.get(i+1).copied().unwrap_or(exit);
                        fb.ins().jump(target,&[]);
                    }
                    final_fallthrough=arm_live;
                }
                for block in blocks {fb.seal_block(block);}
                fb.seal_block(exit);
                if default.is_none() || may_break_current_switch(body) ||
                    final_fallthrough {
                    fb.switch_to_block(exit);
                } else {
                    // No path reaches the switch successor; Cranelift must
                    // not invent an outgoing branch or demand another return.
                    live=false;
                }
            }
            Stmt::Goto(symbol) => {
                let target=*labels.get(symbol).ok_or_else(||
                    invalid("source goto has no predeclared block"))?;
                fb.ins().jump(target,&[]);
                live=false;
            }
            Stmt::Label(symbol) => {
                let target=*labels.get(symbol).ok_or_else(||
                    invalid("source label has no predeclared block"))?;
                if live {fb.ins().jump(target,&[]);}
                fb.switch_to_block(target);
                live=true;
            }
            Stmt::Break => {
                let dest = outer.ok_or_else(|| invalid("break outside loop"))?;
                fb.ins().jump(dest.break_to, &[]);
                dest.saw_break.set(true);
                live = false;
            }
            Stmt::Continue => {
                let dest = outer.ok_or_else(|| invalid("continue outside loop"))?;
                fb.ins().jump(dest.continue_to, &[]);
                dest.saw_continue.set(true);
                live = false;
            }
            Stmt::InitializeAggregate(index,bytes) => {
                if !valid_aggregate_image_len(bytes.len()) {
                    return Err(invalid("aggregate native image cannot be represented by a Cranelift stack slot"));
                }
                let base=local_address(fb,stack,*index)?;
                let source=if use_bulk_initializer(bytes.len()) {
                    let image=images.get(bytes.as_slice())
                        .ok_or_else(||invalid("missing local constant image"))?;
                    Some(fb.ins().global_value(types::I64,*image))
                } else {None};
                emit_local_image(fb,base,bytes.len(),Some(bytes),source);
            }
            Stmt::ZeroAggregate(index,bytes) => {
                if !valid_zero_aggregate_bytes(u64::from(*bytes)) {
                    return Err(invalid("aggregate zero initialization too large"));
                }
                let base=local_address(fb,stack,*index)?;
                emit_local_image(fb,base,*bytes as usize,None,None);
            }
            Stmt::Store(i,e) => {
                let v = emit_expr(e,fb,args,vars,globals,stack,local_types,calls)?;
                local_write(fb,vars,stack,local_types,*i,v)?;
            }
            Stmt::Eval(e) => { let _ = emit_expr(e,fb,args,vars,globals,stack,local_types,calls)?; }
            Stmt::Return(e) => {
                let ty = result.ok_or_else(|| invalid("value returned from void routine"))?;
                if fb.func.signature.returns.len()!=1 {
                    return Err(invalid("scalar C return incompatible with machine signature"));
                }
                let v = emit_expr(e,fb,args,vars,globals,stack,local_types,calls)?;
                let v = if ty.bits == 64 { v }
                    else { fb.ins().ireduce(ty.cranelift(), v) };
                fb.ins().return_(&[v]);
                live = false;
            }
            Stmt::ReturnAggregate(bytes,address) => {
                if result.is_none() || !(9..=16).contains(bytes) ||
                   fb.func.signature.returns.len()!=2 {
                    return Err(invalid("two-GPR return ABI/signature mismatch"));
                }
                let address=emit_expr(address,fb,args,vars,globals,stack,local_types,calls)?;
                let pieces=target::ABI.pack_argument(fb,address,*bytes)?;
                if pieces.len()!=2 {
                    return Err(invalid("two-GPR return must produce exactly two values"));
                }
                fb.ins().return_(&pieces);
                live=false;
            }
            Stmt::ReturnVoid => {
                if result.is_some() { return Err(invalid("missing non-void return value")); }
                fb.ins().return_(&[]);
                live = false;
            }
            Stmt::If(cond, yes, no) => {
                let c = emit_expr(cond,fb,args,vars,globals,stack,local_types,calls)?;
                let flag = fb.ins().icmp_imm(IntCC::NotEqual,c,0);
                let t = fb.create_block();
                let f = fb.create_block();
                fb.ins().brif(flag,t,&[],f,&[]);
                fb.seal_block(t);
                fb.seal_block(f);
                fb.switch_to_block(t);
                let t_live = emit_body(yes,fb,args,vars,outer,local_types,result,globals,stack,calls,labels,switch_break,images)?;
                let mut merge = None;
                if t_live {
                    let m = fb.create_block();
                    fb.ins().jump(m,&[]);
                    merge = Some(m);
                }
                fb.switch_to_block(f);
                let f_live = emit_body(no,fb,args,vars,outer,local_types,result,globals,stack,calls,labels,switch_break,images)?;
                if f_live {
                    let m = if let Some(m) = merge { m } else {
                        let m = fb.create_block();
                        merge = Some(m);
                        m
                    };
                    fb.ins().jump(m,&[]);
                }
                if let Some(m) = merge {
                    fb.seal_block(m);
                    fb.switch_to_block(m);
                } else { live = false; }
            }
            Stmt::While(cond, body) => {
                let head = fb.create_block();
                let body_block = fb.create_block();
                let exit = fb.create_block();
                fb.ins().jump(head,&[]);
                fb.switch_to_block(head);
                let c = emit_expr(cond,fb,args,vars,globals,stack,local_types,calls)?;
                let flag = fb.ins().icmp_imm(IntCC::NotEqual,c,0);
                fb.ins().brif(flag,body_block,&[],exit,&[]);
                fb.seal_block(body_block);
                fb.switch_to_block(body_block);
                let saw_break = Cell::new(false);
                let saw_continue = Cell::new(false);
                let targets = LoopTargets {
                    break_to: exit, continue_to: head,
                    saw_break: &saw_break, saw_continue: &saw_continue,
                };
                if emit_body(body,fb,args,vars,Some(targets),local_types,result,globals,stack,calls,labels,switch_break,images)? {
                    fb.ins().jump(head,&[]);
                }
                // Backedges and break edges are complete.
                fb.seal_block(head);
                fb.seal_block(exit);
                fb.switch_to_block(exit);
            }
            Stmt::For { init, condition, increment, body } => {
                if !emit_body(init,fb,args,vars,outer,local_types,result,globals,stack,calls,labels,switch_break,images)? {
                    live = false;
                    continue;
                }
                let head = fb.create_block();
                let body_block = fb.create_block();
                let step = fb.create_block();
                let exit = fb.create_block();
                fb.ins().jump(head, &[]);
                fb.switch_to_block(head);
                if let Some(condition)=condition {
                    let c = emit_expr(condition,fb,args,vars,globals,stack,local_types,calls)?;
                    let flag = fb.ins().icmp_imm(IntCC::NotEqual, c, 0);
                    fb.ins().brif(flag, body_block, &[], exit, &[]);
                } else {
                    fb.ins().jump(body_block, &[]);
                }
                fb.seal_block(body_block);
                fb.switch_to_block(body_block);
                let saw_break = Cell::new(false);
                let saw_continue = Cell::new(false);
                let targets = LoopTargets {
                    break_to: exit, continue_to: step,
                    saw_break: &saw_break, saw_continue: &saw_continue,
                };
                let body_live = emit_body(body,fb,args,vars,Some(targets),local_types,result,globals,stack,calls,labels,switch_break,images)?;
                if body_live { fb.ins().jump(step, &[]); }
                fb.seal_block(step);
                if body_live || saw_continue.get() {
                    fb.switch_to_block(step);
                    if emit_body(increment,fb,args,vars,Some(targets),local_types,result,globals,stack,calls,labels,switch_break,images)? {
                        fb.ins().jump(head, &[]);
                    }
                }
                fb.seal_block(head);
                fb.seal_block(exit);
                if condition.is_some() || saw_break.get() {
                    fb.switch_to_block(exit);
                } else {
                    live=false;
                }
            }
            Stmt::DoWhile(body, cond) => {
                let body_block = fb.create_block();
                let test_block = fb.create_block();
                let exit = fb.create_block();
                fb.ins().jump(body_block, &[]);
                fb.switch_to_block(body_block);
                let saw_break = Cell::new(false);
                let saw_continue = Cell::new(false);
                let targets = LoopTargets {
                    break_to: exit, continue_to: test_block,
                    saw_break: &saw_break, saw_continue: &saw_continue,
                };
                let body_live = emit_body(body,fb,args,vars,Some(targets),local_types,result,globals,stack,calls,labels,switch_break,images)?;
                if body_live { fb.ins().jump(test_block, &[]); }
                fb.seal_block(test_block);
                if body_live || saw_continue.get() {
                    fb.switch_to_block(test_block);
                    let test = emit_expr(cond,fb,args,vars,globals,stack,local_types,calls)?;
                    let flag = fb.ins().icmp_imm(IntCC::NotEqual, test, 0);
                    fb.ins().brif(flag, body_block, &[], exit, &[]);
                }
                fb.seal_block(body_block);
                fb.seal_block(exit);
                if body_live || saw_continue.get() || saw_break.get() {
                    fb.switch_to_block(exit);
                } else {
                    live = false;
                }
            }
        }
    }
    Ok(live)
}
#[derive(Clone, Copy)]
enum ScalarRelocationTarget {
    Symbol(crate::SymbolId),
    Literal(u32),
}

#[derive(Clone, Copy)]
struct ScalarRelocation {
    offset: usize,
    target: ScalarRelocationTarget,
    addend: i64,
}

#[derive(Clone)]
struct ScalarLiteral {
    id: u32,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct ScalarGlobal {
    symbol: crate::SymbolId,
    name: String,
    ty: CAbiInt,
    access: MemoryAccess,
    linkage: Linkage,
    tls: bool,
    initializer: Option<Vec<u8>>,
    relocations: Vec<ScalarRelocation>,
    storage_bytes: usize,
    alignment: u64,
}

/// A C external definition must exist in the object even when only a
/// *different* translation unit references it. A declaration alone does not
/// define storage. Unreferenced file-scope statics can still be eliminated,
/// and unrelated C++ globals retain the previous referenced-only policy.
fn requires_c_global_definition(meta: &crate::GlobalVariable, cpp: Option<bool>) -> bool {
    cpp == Some(false) && !meta.local_to_function &&
        (meta.linkage == 3 || (meta.linkage == 1 && meta.explicit_initializer))
}

/// An x86-64 data relocation occupies eight bytes, not just its first
/// byte. Reject any intersection with a previously accepted relocation:
/// packed or malformed native layouts must not create overlapping writes.
/// All operations are checked before passing offsets to the ELF backend.
#[cfg(test)]
fn validate_aggregate_relocations(
    relocations:&mut [(usize,crate::SymbolId,i64)],storage_bytes:usize,
)->Result<(),CodegenError> {
    super::validate_pointer_relocation_ranges(
        relocations,storage_bytes,|relocation|relocation.0)
}

/// Index exact source identities, retaining ambiguity rather than accepting
/// the first of multiple initializer records.
fn index_global_initializer<T>(
    map:&mut HashMap<crate::SymbolId,Option<T>>,symbol:crate::SymbolId,value:T,
) {
    map.entry(symbol).and_modify(|entry|*entry=None).or_insert(Some(value));
}
#[derive(Default)]
struct GlobalInitializerIndex<'a> {
    integers:HashMap<crate::SymbolId,Option<i64>>,
    aggregates:HashMap<crate::SymbolId,Option<&'a crate::GlobalAggregateInitializer>>,
    relocations:HashMap<crate::SymbolId,Vec<&'a crate::GlobalAggregateRelocation>>,
}
impl<'a> GlobalInitializerIndex<'a> {
    fn new(il:&'a Il)->Self {
        let mut index=Self::default();
        for v in &il.initializer_integers {
            index_global_initializer(&mut index.integers,v.symbol,v.value);
        }
        for v in &il.global_aggregate_initializers {
            index_global_initializer(&mut index.aggregates,v.symbol,v);
        }
        for v in &il.global_aggregate_relocations {
            index.relocations.entry(v.symbol).or_default().push(v);
        }
        index
    }
    fn integer(&self,symbol:crate::SymbolId)->Result<Option<i64>,CodegenError> {
        match self.integers.get(&symbol) {
            None=>Ok(None),
            Some(Some(value))=>Ok(Some(*value)),
            Some(None)=>Err(invalid("duplicate native integer global initializer")),
        }
    }
}
#[derive(Clone,Copy)]
struct CfgGlobalLayout {
    scalar:Option<CAbiInt>,
    bytes:usize,
    alignment:u64,
    access:MemoryAccess,
}
fn cfg_global_layout(il:&Il,declared:crate::TypeId,name:&str)
    ->Result<CfgGlobalLayout,CodegenError> {
    let canonical=canonical_abi_type(il,declared)?;
    let scalar=if il.types.iter().any(|t|t.id==canonical && matches!(semantic(4,t.kind),6|7|9)) {
        None
    } else {
        Some(scalar_global_type(il,declared,name)?)
    };
    let alignment=storage_alignment(il,declared)?;
    let bytes=if let Some(ty)=scalar {
        let bytes=usize::from(ty.bits/8);
        if bytes==0 || ty.bits%8!=0 {
            return Err(invalid("global scalar has invalid storage width"));
        }
        bytes
    } else {
        usize::try_from(byte_size(il,declared)?)
            .map_err(|_|invalid("global layout exceeds host size representation"))?
    };
    let access=scalar_memory_access(il,declared)?;
    if access!=MemoryAccess::Ordinary && scalar.is_none() {
        return Err(invalid("qualified aggregate globals unsupported"));
    }
    Ok(CfgGlobalLayout {scalar,bytes,alignment,access})
}
/// Resolve referenced globals, plus externally visible C definitions.
/// Omit unsupported unrelated C++ types until full C++ global lowering exists.
fn compile_globals(il: &Il)
    -> Result<(Vec<ScalarGlobal>, Vec<ScalarLiteral>), CodegenError>
{
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    let initializers=GlobalInitializerIndex::new(il);
    let literals=super::checked_static_literals(il)?;
    let mut metadata=HashMap::new();
    for g in &il.global_variables {metadata.entry(g.symbol).or_insert(g);}
    for relocation in &il.global_literal_relocations {
        if !metadata.contains_key(&relocation.symbol) {
            return Err(invalid("literal relocation owner is not a native global"));
        }
    }
    for relocation in &il.global_routine_relocations {
        if !metadata.contains_key(&relocation.symbol) {
            return Err(invalid("routine relocation owner is not a native global"));
        }
    }
    let mut declared_types=HashMap::new();
    for t in &il.symbol_types {declared_types.entry(t.symbol).or_insert(t.ty);}
    let mut layouts=HashMap::<crate::TypeId,CfgGlobalLayout>::new();
    // A referenced FP object still needs typed FP expression lowering; do
    // not accidentally expose its bytes through the integer CFG backend.
    let source_references: HashSet<_> = il.expressions.iter()
        .filter(|expr|semantic(2,expr.kind)==2).filter_map(|expr|expr.symbol_id)
        .chain(il.constant_addresses.iter().map(|a|a.symbol))
        .chain(il.global_aggregate_relocations.iter().flat_map(|r|[r.symbol,r.target]))
        .collect();
    let references=il.expressions.iter()
        .filter(|expr|semantic(2,expr.kind)==2).filter_map(|expr|expr.symbol_id)
        .chain(il.constant_addresses.iter().map(|a|a.symbol))
        .chain(il.global_aggregate_relocations.iter().flat_map(|r|[r.symbol,r.target]))
        .chain(il.global_variables.iter()
            .filter(|meta| requires_c_global_definition(meta,il.cpp_language))
            .map(|meta|meta.symbol));
    for id in references {
        if !metadata.contains_key(&id) || !seen.insert(id) {continue;}
        // The FP-only routine backend and the integer CFG must agree on
        // exact IEEE global data images. An unreferenced external C float
        // definition is still required by independently linked objects,
        // even if no FP routine selects the FP backend for this module.
        if il.cpp_language==Some(false) &&
            !source_references.contains(&id) &&
            super::fp::is_standard_fp_global_type(il,id) {
            let (name,fp_ty,linkage,tls,initializer)=
                super::fp::source_fp_global(il,id)?;
            let storage_bytes=match fp_ty {
                super::fp::FloatType::F32=>4usize,
                super::fp::FloatType::F64=>8usize,
            };
            result.push(ScalarGlobal {
                symbol:id,name,
                // No CFG expression may reference this native FP object.
                // Keep a correctly sized placeholder machine descriptor
                // solely for the ELF symbol declaration bookkeeping.
                ty:CAbiInt{bits:(storage_bytes*8) as u8,signed:false,is_bool:false},
                access:MemoryAccess::Ordinary,linkage,tls,initializer,
                relocations:Vec::new(),storage_bytes,
                alignment:storage_bytes as u64,
            });
            continue;
        }
        let storage=super::checked_global_storage(il,id)?;
        let name=storage.name;
        if name.is_empty() || !name.bytes().next().is_some_and(|c|c.is_ascii_alphabetic()||c==b'_') ||
           !name.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_') {
            return Err(invalid("global has non-C/ambiguous linkage name"));
        }
        let declared=*declared_types.get(&id)
            .ok_or_else(||invalid("global missing declared type"))?;
        // Native record 51 images leave an exact zero slot for routine
        // relocations; the CFG does not materialize those routine target
        // objects yet, so never silently emit the zero slot.
        if il.global_routine_relocations.iter().any(|r|r.symbol==id) {
            return Err(invalid(format!(
                "global {name} has unsupported routine initializer relocation")));
        }
        let layout=match layouts.entry(declared) {
            std::collections::hash_map::Entry::Occupied(e)=>*e.get(),
            std::collections::hash_map::Entry::Vacant(e)=>*e.insert(cfg_global_layout(il,declared,&name)?),
        };
        let CfgGlobalLayout {scalar,bytes:storage_bytes,alignment,access}=layout;
        let ty=scalar.unwrap_or(CAbiInt{bits:64,signed:false,is_bool:false});
        let defined = storage.linkage != 1 || storage.explicit_initializer;
        let linkage = if !defined { Linkage::Import }
            else if storage.linkage == 2 || storage.local_static { Linkage::Local }
            else { Linkage::Export };
        let initializer = if storage.explicit_initializer {
            if scalar.is_none() {
                let image=initializers.aggregates.get(&id).copied().flatten()
                    .ok_or_else(||invalid(format!(
                        "global {name} has no single supported aggregate initializer")))?;
                if canonical_abi_type(il,image.ty)?!=
                    canonical_abi_type(il,declared)? ||
                    image.bytes.len()!=storage_bytes {
                    return Err(invalid("global native aggregate image/type size mismatch"));
                }
                Some(image.bytes.clone())
            } else {
                let value=initializers.integer(id)?
                    .ok_or_else(|| invalid(format!(
                        "global {name} has unsupported non-integer initializer")))?;
                let bytes = value.to_le_bytes();
                Some(bytes[..(ty.bits/8) as usize].to_vec())
            }
        } else { None };
        let mut relocations=Vec::new();
        if let Some(records)=initializers.relocations.get(&id) {
            if scalar.is_some() || !storage.explicit_initializer {
                return Err(invalid("unsupported aggregate pointer relocation"));
            }
            relocations.reserve(records.len());
            for reloc in records {
                let start=usize::try_from(reloc.offset)
                    .map_err(|_|invalid("aggregate relocation offset out of range"))?;
                if super::checked_global_storage(il,reloc.target)?.tls {
                    return Err(invalid("unsupported data relocation to TLS object"));
                }
                relocations.push(ScalarRelocation {
                    offset:start,
                    target:ScalarRelocationTarget::Symbol(reloc.target),
                    addend:reloc.addend,
                });
            }
            if storage.tls {
                return Err(invalid("unsupported aggregate relocation in TLS object"));
            }
        }
        if let Some(records)=literals.relocations.get(&id) {
            if scalar.is_some() || !storage.explicit_initializer {
                return Err(invalid("unsupported static literal pointer relocation"));
            }
            if storage.tls {
                return Err(invalid("unsupported static literal relocation in TLS object"));
            }
            relocations.reserve(records.len());
            for reloc in records {
                let start=usize::try_from(reloc.offset)
                    .map_err(|_|invalid("literal relocation offset out of range"))?;
                relocations.push(ScalarRelocation {
                    offset:start,
                    target:ScalarRelocationTarget::Literal(reloc.literal_id),
                    addend:reloc.addend,
                });
            }
        }
        if !relocations.is_empty() {
            super::validate_pointer_relocation_ranges(
                &mut relocations,storage_bytes,|relocation|relocation.offset)?;
        }
        result.push(ScalarGlobal {
            symbol:id,name,ty,access,linkage,tls:storage.tls,initializer,relocations,storage_bytes,alignment
        });
    }
    let mut literal_ids=Vec::new();
    for global in &result {
        for relocation in &global.relocations {
            if let ScalarRelocationTarget::Literal(id)=relocation.target {
                literal_ids.push(id);
            }
        }
    }
    literal_ids.sort_unstable();
    literal_ids.dedup();
    let mut literal_objects=Vec::with_capacity(literal_ids.len());
    for id in literal_ids {
        let object=literals.objects.get(&id)
            .ok_or_else(||invalid("missing checked static literal object"))?;
        literal_objects.push(ScalarLiteral { id, bytes:object.bytes.clone() });
    }
    Ok((result,literal_objects))
}
#[cfg(test)]
fn emit_routines(functions: &[Routine]) -> Result<Vec<u8>, CodegenError> {
    emit_routines_with_globals(functions,&[],&[],&[])
}
fn emit_routines_with_globals(
    functions: &[Routine], globals: &[ScalarGlobal], literals: &[ScalarLiteral],
    calls: &[CallDeclaration],
) -> Result<Vec<u8>, CodegenError> {
    let mut flags = settings::builder();
    flags.set("opt_level","speed").map_err(|e| CodegenError::Backend(e.to_string()))?;
    flags.set("tls_model","elf_gd").map_err(|e| CodegenError::Backend(e.to_string()))?;
    let isa = cranelift_codegen::isa::lookup_by_name(target::ABI.isa_name())
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?
        .finish(settings::Flags::new(flags))
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?;
    let builder = ObjectBuilder::new(isa,"edgcpp",cranelift_module::default_libcall_names())
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let mut module = ObjectModule::new(builder);
    // Immutable EDG string-literal objects own exact source bytes in
    // read-only data; global pointer slots reference them by literal identity.
    let mut literal_ids = HashMap::new();
    for literal in literals {
        if literal.bytes.is_empty() || literal.bytes.last() != Some(&0) ||
            literal_ids.contains_key(&literal.id) {
            return Err(invalid("invalid or duplicate scalar literal object"));
        }
        let id = module.declare_anonymous_data(false, false)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        let mut data = cranelift_module::DataDescription::new();
        data.set_align(1);
        data.define(literal.bytes.clone().into_boxed_slice());
        module.define_data(id, &data)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        literal_ids.insert(literal.id, id);
    }
    // Declare every global before defining any initializer, since data
    // relocations may reference a later-defined variable.
    let mut declared = HashMap::new();
    for g in globals {
        let id = module.declare_data(&g.name,g.linkage,true,g.tls)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        if declared.insert(g.symbol,(id,g.ty,g.access)).is_some() {
            return Err(invalid("duplicate global identity"));
        }
    }
    for g in globals {
        if g.linkage == Linkage::Import {continue;}
        let id = declared.get(&g.symbol).ok_or_else(||invalid("missing global identity"))?.0;
        let mut data = cranelift_module::DataDescription::new();
        data.set_align(g.alignment);
        if let Some(bytes) = &g.initializer {
            data.define(bytes.clone().into_boxed_slice());
        } else {
            data.define_zeroinit(g.storage_bytes);
        }
        for relocation in &g.relocations {
            if relocation.offset>u32::MAX as usize {
                return Err(invalid("aggregate relocation offset exceeds ELF bound"));
            }
            let target_id=match relocation.target {
                ScalarRelocationTarget::Symbol(target)=>declared.get(&target)
                    .ok_or_else(||invalid("aggregate relocation target not declared"))?.0,
                ScalarRelocationTarget::Literal(id)=>*literal_ids.get(&id)
                    .ok_or_else(||invalid("literal relocation target not declared"))?,
            };
            let global=module.declare_data_in_data(target_id,&mut data);
            data.write_data_addr(relocation.offset as u32,global,relocation.addend);
        }
        module.define_data(id,&data)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
    }
    // Predeclare defined and external functions before compiling any body:
    // forward references and mutual recursion use one Module symbol table.
    let mut by_name: HashMap<String,(cranelift_module::FuncId,CAbi)> = HashMap::new();
    for func in functions {
        let abi=func.abi.clone().unwrap_or_else(|| CAbi {
            parameters: vec![CAbiInt{bits:64,signed:true,is_bool:false};func.parameters],
            aggregate_parameters:vec![None;func.parameters],aggregate_result:None,
            result: Some(CAbiInt{bits:64,signed:true,is_bool:false}),
        });
        if abi.parameters.len()!=func.parameters {
            return Err(invalid("defined function parameter count mismatch"));
        }
        let mut signature=module.make_signature();
        let plan=abi.passing_plan()?;
        for ty in plan.machine_parameters() {signature.params.push(AbiParam::new(ty.cranelift()));}
        for ty in plan.machine_returns() {signature.returns.push(AbiParam::new(ty.cranelift()));}
        let id=module.declare_function(&func.name,Linkage::Export,&signature)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        if by_name.insert(func.name.clone(),(id,abi)).is_some() {
            return Err(invalid("duplicate function export"));
        }
    }
    for callee in calls {
        if let Some((_,abi))=by_name.get(&callee.name) {
            if abi!=&callee.abi { return Err(invalid("direct-call declaration ABI mismatch")); }
            continue;
        }
        let mut signature=module.make_signature();
        let plan=callee.abi.passing_plan()?;
        for ty in plan.machine_parameters() {
            signature.params.push(AbiParam::new(ty.cranelift()));
        }
        for ty in plan.machine_returns() {
            signature.returns.push(AbiParam::new(ty.cranelift()));
        }
        let id=module.declare_function(&callee.name,Linkage::Import,&signature)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        by_name.insert(callee.name.clone(),(id,callee.abi.clone()));
    }
    let call_catalog:HashMap<_,_>=calls.iter().map(|call|(call.symbol,call)).collect();
    for func in functions {
        if func.name.is_empty() || func.name.as_bytes().contains(&0) {
            return Err(invalid("invalid export name"));
        }
        let mut context = module.make_context();
        let abi = func.abi.clone().unwrap_or_else(|| CAbi {
            parameters: vec![CAbiInt { bits: 64, signed: true, is_bool: false }; func.parameters],
            aggregate_parameters:vec![None;func.parameters],aggregate_result:None,
            result: Some(CAbiInt { bits: 64, signed: true, is_bool: false }),
        });
        if abi.parameters.len() != func.parameters {
            return Err(invalid("ABI parameter count mismatch"));
        }
        let plan=abi.passing_plan()?;
        for param in plan.machine_parameters() {
            context.func.signature.params.push(AbiParam::new(param.cranelift()));
        }
        for result in plan.machine_returns() {
            context.func.signature.returns.push(AbiParam::new(result.cranelift()));
        }
        let id=by_name.get(&func.name)
            .ok_or_else(||invalid("undeclared function export"))?.0;
        // Reuse the existing storage analysis to collect only symbols
        // referenced by this function. Module declarations remain complete,
        // including external definitions and data relocation targets.
        let mut addressed=AddressedStorage::default();
        addressed_stmt(&func.body,&mut addressed);
        let mut symbols:Vec<_>=addressed.routines.iter().copied().collect();
        symbols.sort_unstable_by_key(|s|s.0);
        let call_map: HashMap<_,_> = symbols.into_iter().map(|symbol| {
            let call=call_catalog.get(&symbol)
                .ok_or_else(||invalid("undeclared direct call target"))?;
            let (id,abi)=by_name.get(&call.name)
                .ok_or_else(||invalid("undeclared direct call target"))?;
            let reference=module.declare_func_in_func(*id,&mut context.func);
            Ok((symbol,(reference,abi.clone())))
        }).collect::<Result<HashMap<_,_>,CodegenError>>()?;
        let mut symbols:Vec<_>=addressed.globals.iter().copied().collect();
        symbols.sort_unstable_by_key(|s|s.0);
        let global_values: GlobalValues = symbols.into_iter().map(|symbol| {
            let (id,ty,access)=declared.get(&symbol)
                .ok_or_else(||invalid("undeclared global reference"))?;
            Ok((symbol,(module.declare_data_in_func(*id,&mut context.func),*ty,*access)))
        }).collect::<Result<HashMap<_,_>,CodegenError>>()?;
        let mut image_values=LocalImageValues::new();
        // Sort content before assigning anonymous object identities to keep
        // the generated object deterministic across randomized hash seeds.
        let mut images:Vec<_>=local_constant_images(&func.body).into_iter().collect();
        images.sort_unstable();
        for bytes in images {
            let id=module.declare_anonymous_data(false,false)
                .map_err(|e|CodegenError::Backend(e.to_string()))?;
            let mut data=cranelift_module::DataDescription::new();
            data.set_align(8);
            data.define(bytes.to_vec().into_boxed_slice());
            module.define_data(id,&data)
                .map_err(|e|CodegenError::Backend(e.to_string()))?;
            let value=module.declare_data_in_func(id,&mut context.func);
            image_values.insert(bytes,value);
        }
        let mut fb_context = FunctionBuilderContext::new();
        {
            let mut fb = FunctionBuilder::new(&mut context.func,&mut fb_context);
            let entry = fb.create_block();
            fb.append_block_params_for_function_params(entry);
            fb.switch_to_block(entry);
            fb.seal_block(entry);
            let machine_values=fb.block_params(entry).to_vec();
            let decoded=target::ABI.decode_parameters(
                &mut fb,&plan,&machine_values)?;
            let params:Vec<_>=decoded.iter().map(|pieces|
                pieces.first().copied().ok_or_else(||
                    invalid("missing decoded source argument")))
                .collect::<Result<_,_>>()?;
            let local_types = func.local_types.clone().unwrap_or_else(|| {
                vec![CAbiInt { bits: 64, signed: true, is_bool: false }; func.locals]
            });
            if local_types.len() != func.locals + if func.abi.is_some() {
                func.parameters
            } else { 0 } {
                return Err(invalid("local/parameter SSA slot count mismatch"));
            }
            if u32::try_from(local_types.len()).is_err() {
                return Err(invalid("local/parameter variable IDs not representable"));
            }
            let vars: Vec<_> = (0..local_types.len()).map(|i| {
                let v = Variable::from_u32(i as u32);
                fb.declare_var(v,types::I64);
                v
            }).collect();
            let label_ids=source_labels(&func.body)?;
            // A source goto may bypass lexical SSA initialization; address
            // all local/parameter slots so stores and reads preserve C memory
            // semantics irrespective of the predecessor edge.
            if !label_ids.is_empty() {addressed.locals.extend(0..local_types.len());}
            let labels:HashMap<_,_>=label_ids.into_iter()
                .map(|id|(id,fb.create_block())).collect();
            let next_temp=u32::try_from(local_types.len())
                .map_err(|_|invalid("too many locals for CFG temporary identity"))?;
            let call_values=CallValues {
                map:call_map,
                labels,
                images:image_values,
                result:abi.result,
                next_temp:Cell::new(next_temp),
            };
            // Aggregate formal parameters are addressable C objects,
            // not SSA scalar values. Materialize exactly the native object
            // width from the incoming INTEGER-class register.
            for (index,aggregate) in abi.aggregate_parameters.iter().enumerate() {
                if aggregate.is_some() {addressed.locals.insert(func.locals+index);}
            }
            if !func.parameter_accesses.is_empty() &&
               func.parameter_accesses.len()!=func.parameters {
                return Err(invalid("qualified formal access metadata count mismatch"));
            }
            for (index,access) in func.parameter_accesses.iter().enumerate() {
                if *access!=MemoryAccess::Ordinary {
                    addressed.locals.insert(func.locals+index);
                }
            }
            let storage=func.local_storage.clone().unwrap_or_else(||
                local_types.iter().map(|t|u32::from(t.bits/8)).collect());
            if storage.len()!=local_types.len() {
                return Err(invalid("stack storage/type count mismatch"));
            }
            let alignments=func.local_alignments.clone()
                .unwrap_or_else(||vec![0;local_types.len()]);
            if alignments.len()!=storage.len() {
                return Err(invalid("stack alignment/type count mismatch"));
            }
            // Every explicit slot, including transient aggregate-valued
            // call results, participates in one per-function budget. Check
            // before emitting any Cranelift slot to avoid oversized frames
            // or silent u32/offset wrap in later lowering.
            let slots=addressed.locals.iter().map(|&index| {
                let bytes=*storage.get(index)
                    .ok_or_else(||invalid("invalid stack local"))?;
                let alignment=*alignments.get(index)
                    .ok_or_else(||invalid("invalid stack local alignment"))?;
                Ok((bytes,alignment))
            }).collect::<Result<Vec<_>,CodegenError>>()?;
            crate::limits::bounded_explicit_stack_bytes(
                slots.into_iter(),addressed.temporary_bytes)
                .ok_or_else(||invalid("explicit stack slots exceed x86-64 displacement representation"))?;
            let mut stack=HashMap::new();
            for index in addressed.locals {
                let bytes=storage[index];
                let slot=fb.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot,bytes,alignments[index]));
                stack.insert(index,slot);
            }
            if func.abi.is_some() {
                for (i,values) in decoded.iter().enumerate() {
                    let first=params[i];
                    if let Some(bytes)=abi.aggregate_parameters[i] {
                        let address=local_address(&mut fb,&stack,func.locals+i)?;
                        target::ABI.materialize_aggregate(
                            &mut fb,address,bytes,values)?;
                    } else {
                        let access=func.parameter_accesses.get(i).copied()
                            .unwrap_or(MemoryAccess::Ordinary);
                        if access==MemoryAccess::Ordinary {
                            local_write(&mut fb,&vars,&stack,&local_types,
                                func.locals+i,first)?;
                        } else {
                            let index=func.locals+i;
                            let address=local_address(&mut fb,&stack,index)?;
                            super::memory::store_integer_access(
                                &mut fb,address,first,local_types[index],access);
                        }
                    }
                }
            }
            let body = emit_body(
                &func.body, &mut fb, &params, &vars, None, &local_types, abi.result,
                &global_values,&stack,&call_values,&call_values.labels,None,&call_values.images)?;
            if body {
                if abi.result.is_none() {
                    fb.ins().return_(&[]);
                } else {
                    return Err(invalid("fallthrough in code generation"));
                }
            }
            // Source labels can receive forward and backward edges, including
            // branches from inside an if-arm. Seal only after emission is done.
            for block in call_values.labels.values() {fb.seal_block(*block);}
            fb.finalize();
        }
        module.define_function(id,&mut context).map_err(|e| CodegenError::Backend(e.to_string()))?;
        module.clear_context(&mut context);
    }
    module.finish().emit().map_err(|e| CodegenError::Backend(e.to_string()))
}
pub(super) fn emit_edg_cfg_object(il: &Il) -> Result<Vec<u8>, CodegenError> {
    // Use one validated declaration/ABI per direct-call target across
    // every routine in this immutable native IL snapshot.
    let calls = compile_calls(il)?;
    let catalog: HashMap<crate::SymbolId,CallDeclaration> = calls.iter()
        .map(|decl| (decl.symbol, decl.clone())).collect();
    let routines = compile_il(il,&catalog)?;
    let (globals,literals) = compile_globals(il)?;
    emit_routines_with_globals(&routines,&globals,&literals,&calls)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_cfg_cached_global_layouts() {
        let dir=std::env::temp_dir().join(format!("edg-cfg-global-layouts-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("globals.c");
        let mut text=String::new();
        for i in 0..256 {
            text.push_str(&format!("long g{i} = {i};\n"));
        }
        text.push_str("long global_sum(long x) { g127 = x; return g0 + g127 + g255; }\n");
        std::fs::write(&source,text).unwrap();
        let compiled=crate::compile(&["edgcpfe","--c11",source.to_str().unwrap()]).unwrap();
        assert_eq!(compiled.status,0);
        assert_eq!(compiled.il.cpp_language,Some(false));
        let (globals,_)=compile_globals(&compiled.il).unwrap();
        assert_eq!(globals.len(),256);
        for g in &globals {
            let (name,scalar)=global_value_type(&compiled.il,g.symbol).unwrap();
            assert_eq!(g.name,name);
            assert_eq!(Some(g.ty),scalar);
            assert_eq!(g.storage_bytes,8);
            assert_eq!(g.alignment,8);
        }
        let object=emit_edg_cfg_object(&compiled.il).unwrap();
        if let Some(path)=std::env::var_os("EDG_CFG_GLOBAL_LAYOUT_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cfg_successful_validation_cache_reuses_values_and_not_errors() {
        let cache=std::cell::RefCell::new(HashMap::new());
        let count=Cell::new(0);
        for _ in 0..4096 {
            assert_eq!(cached_cfg_value(&cache,crate::TypeId(1),||{
                count.set(count.get()+1);Ok(64)
            }).unwrap(),64);
        }
        assert_eq!(count.get(),1);
        assert!(cached_cfg_value(&cache,crate::TypeId(2),||Err(invalid("bad type"))).is_err());
        assert!(!cache.borrow().contains_key(&crate::TypeId(2)));
    }

    #[test]
    fn indexed_symbol_slots_preserve_order_and_first_identity() {
        let slots=SymbolSlots::new((0..4096).rev().map(crate::SymbolId).collect(),|s|*s);
        for id in 0..4096 {
            assert_eq!(slots.slot(crate::SymbolId(id)),Some((4095-id) as usize));
        }
        assert_eq!(slots.slot(crate::SymbolId(4096)),None);
        let duplicate=SymbolSlots::new(vec![crate::SymbolId(9),crate::SymbolId(1),crate::SymbolId(9)],|s|*s);
        assert_eq!(duplicate.slot(crate::SymbolId(9)),Some(0));
        assert_eq!(duplicate[2],crate::SymbolId(9));
    }

    #[test]
    fn cfg_storage_analysis_collects_sparse_symbol_references() {
        let ty=CAbiInt{bits:64,signed:true,is_bool:false};
        let abi=CAbi {parameters:vec![ty],aggregate_parameters:vec![None],
            aggregate_result:None,result:Some(ty)};
        let call=crate::SymbolId(1);
        let address=crate::SymbolId(2);
        let read=crate::SymbolId(3);
        let write=crate::SymbolId(4);
        let update=crate::SymbolId(5);
        let data=crate::SymbolId(6);
        let body=vec![Stmt::If(Expr::Global(read),vec![
            Stmt::Eval(Expr::AssignGlobal(write,ty,Box::new(Expr::Call(
                call,abi,vec![Expr::AddressFunction(address)])))),
            Stmt::Eval(Expr::PostGlobal(update,ty,1)),
        ],vec![Stmt::Eval(Expr::CompoundGlobal(update,ty,ty,CCompoundOp::Add,
            Box::new(Expr::AddressGlobal(data))))]),
            Stmt::Return(Expr::AddressLocal(7))];
        let mut found=AddressedStorage::default();
        addressed_stmt(&body,&mut found);
        assert_eq!(found.routines,HashSet::from([call,address]));
        assert_eq!(found.globals,HashSet::from([read,write,update,data]));
        assert_eq!(found.locals,HashSet::from([7]));
        assert_eq!(found.temporary_bytes,0);
    }

    /// Reproduce the pre-#152/#155 routine-declaration rescans against
    /// the current validated, compilation-local ABI declaration catalog.
    /// Snapshot setup is outside the timed region; the indexed timings
    /// INCLUDE building the catalog with direct_call_decl once per target.
    #[test]
    #[ignore = "opt-in direct-call declaration scaling measurement"]
    fn audit_direct_call_catalog_scaling() {
        let kind=|semantic_kind| (0..4096).find(|&value|
            semantic(4,value)==semantic_kind).expect("pinned EDG type kind");
        for count in [256_u32,1024,4096] {
            let mut il=Il::default();
            il.types.push(crate::TypeDef {
                id:crate::TypeId(1), kind:kind(4),
                related_role:None, related:None,
            });
            il.types.push(crate::TypeDef {
                id:crate::TypeId(2), kind:kind(2),
                related_role:Some(3),related:Some(crate::TypeId(1)),
            });
            il.function_signatures.push(crate::FunctionSignature {
                owner:crate::TypeId(2),prototyped:true,variadic:false,
            });
            for id in 1..=count {
                il.symbols.push(crate::Symbol {
                    id:crate::SymbolId(id),kind:1,name:format!("bench_{id}"),
                });
                il.symbol_types.push(crate::SymbolType {
                    symbol:crate::SymbolId(id),ty:crate::TypeId(2),
                });
            }
            let repeated=vec![crate::SymbolId(count);count as usize];
            let distinct:Vec<_>=(1..=count).map(crate::SymbolId).collect();
            for (label, targets) in [("repeated", &repeated),("distinct", &distinct)] {
                let mut old_times=Vec::new();
                let mut indexed_times=Vec::new();
                let mut distinct_index_times=Vec::new();
                for _ in 0..3 {
                    let started=std::time::Instant::now();
                    let old:Vec<_>=targets.iter()
                        .map(|&symbol|direct_call_decl(&il,symbol).unwrap())
                        .collect();
                    old_times.push(started.elapsed());
                    let started=std::time::Instant::now();
                    let mut catalog=HashMap::new();
                    for &symbol in targets {
                        if !catalog.contains_key(&symbol) {
                            catalog.insert(symbol,direct_call_decl(&il,symbol).unwrap());
                        }
                    }
                    let indexed:Vec<_>=targets.iter()
                        .map(|&symbol|cached_call_decl(&catalog,symbol).unwrap())
                        .collect();
                    indexed_times.push(started.elapsed());
                    let started=std::time::Instant::now();
                    let optimized=direct_call_catalog(&il,targets).unwrap();
                    let optimized_calls:Vec<_>=targets.iter()
                        .map(|&symbol|cached_call_decl(&optimized,symbol).unwrap()).collect();
                    distinct_index_times.push(started.elapsed());
                    assert_eq!(old.len(),indexed.len());
                    for (a,b) in old.iter().zip(optimized_calls) {
                        assert_eq!(a.symbol,b.symbol);
                        assert_eq!(a.name,b.name);
                        assert_eq!(a.abi,b.abi);
                    }
                    for (a,b) in old.iter().zip(indexed) {
                        assert_eq!(a.symbol,b.symbol);
                        assert_eq!(a.name,b.name);
                        assert_eq!(a.abi,b.abi);
                    }
                    std::hint::black_box(&old);
                    std::hint::black_box(&catalog);
                    std::hint::black_box(&optimized);
                }
                old_times.sort_unstable();
                indexed_times.sort_unstable();
                distinct_index_times.sort_unstable();
                let before=old_times[1].as_secs_f64()*1000.0;
                let after=indexed_times[1].as_secs_f64()*1000.0;
                let fast=distinct_index_times[1].as_secs_f64()*1000.0;
                println!("call-abi kind={label} symbols={count} old_ms={before:.3} indexed_ms={after:.3} speedup={:.2}x",before/after);
                println!("call-abi-new kind={label} symbols={count} old_ms={before:.3} prior_cached_ms={after:.3} new_index_ms={fast:.3} speedup_vs_old={:.2}x speedup_vs_prior={:.2}x",before/fast,after/fast);
            }
        }
    }

    #[test]
    fn audit_adaptive_call_catalog_preserves_few_and_many_target_semantics() {
        let kind=|semantic_kind| (0..4096).find(|&value|
            semantic(4,value)==semantic_kind).expect("native EDG type kind");
        for count in [1_u32, 63, 64, 128] {
            let mut il=Il::default();
            il.types.extend([
                crate::TypeDef {id:crate::TypeId(1),kind:kind(4),
                    related_role:None,related:None},
                crate::TypeDef {id:crate::TypeId(2),kind:kind(2),
                    related_role:Some(3),related:Some(crate::TypeId(1))},
            ]);
            il.function_signatures.push(crate::FunctionSignature {
                owner:crate::TypeId(2),prototyped:true,variadic:false,
            });
            let mut symbols=Vec::new();
            for id in 1..=count {
                let sym=crate::SymbolId(id);
                il.symbols.push(crate::Symbol {
                    id:sym,kind:1,name:format!("callee_{id}"),
                });
                il.symbol_types.push(crate::SymbolType {
                    symbol:sym,ty:crate::TypeId(2),
                });
                symbols.extend([sym,sym]);
            }
            let catalog=direct_call_catalog(&il,&symbols).unwrap();
            assert_eq!(catalog.len(),count as usize);
            for id in 1..=count {
                let sym=crate::SymbolId(id);
                let legacy=direct_call_decl(&il,sym).unwrap();
                let indexed=catalog.get(&sym).unwrap();
                assert_eq!(legacy.symbol,indexed.symbol);
                assert_eq!(legacy.name,indexed.name);
                assert_eq!(legacy.source_type,indexed.source_type);
                assert_eq!(legacy.formal_types,indexed.formal_types);
                assert_eq!(legacy.abi,indexed.abi);
            }
            let nothing=direct_call_catalog(&il,&[]).unwrap();
            assert!(nothing.is_empty());
        }
        assert!(compile_calls(&Il::default()).unwrap().is_empty());
    }

    #[test]
    fn audit_indexed_direct_call_preserves_legacy_validation_and_typerefs() {
        let kind=|semantic_kind| (0..4096).find(|&value|
            semantic(4,value)==semantic_kind).expect("pinned native EDG kind");
        let mut il=Il::default();
        il.types.extend([
            crate::TypeDef {id:crate::TypeId(1),kind:kind(4),
                related_role:None,related:None},
            crate::TypeDef {id:crate::TypeId(2),kind:kind(2),
                related_role:Some(3),related:Some(crate::TypeId(1))},
            crate::TypeDef {id:crate::TypeId(3),kind:kind(2),
                related_role:Some(3),related:Some(crate::TypeId(1))},
            crate::TypeDef {id:crate::TypeId(4),kind:kind(3),
                related_role:Some(4),related:Some(crate::TypeId(2))},
        ]);
        il.function_signatures.push(crate::FunctionSignature {
            owner:crate::TypeId(2),prototyped:true,variadic:false,
        });
        for (id,sym_kind,name,ty) in [
            (1,1,"ordinary",2),(2,1,"aliased",4),
            (3,1,"not.valid",2),(4,2,"local_not_routine",2),
            (5,1,"no_prototype",3),(6,1,"__sync_probe",2),
            (7,1,"__atomic_probe",2),
        ] {
            il.symbols.push(crate::Symbol {
                id:crate::SymbolId(id),kind:sym_kind,name:name.into(),
            });
            il.symbol_types.push(crate::SymbolType {
                symbol:crate::SymbolId(id),ty:crate::TypeId(ty),
            });
        }
        let mut index=DirectCallIndex::new(&il);
        for id in [1,2] {
            let symbol=crate::SymbolId(id);
            let before=direct_call_decl(&il,symbol).unwrap();
            let after=index.declaration(symbol).unwrap();
            assert_eq!(before.name,after.name);
            assert_eq!(before.symbol,after.symbol);
            assert_eq!(before.source_type,after.source_type);
            assert_eq!(before.formal_types,after.formal_types);
            assert_eq!(before.abi,after.abi);
        }
        assert_eq!(index.abis.len(),1,"typedef-equivalent routines reuse one checked ABI");
        for id in [3,4,5,6,7,999] {
            let symbol=crate::SymbolId(id);
            let old=format!("{:?}",direct_call_decl(&il,symbol).unwrap_err());
            let new=format!("{:?}",index.declaration(symbol).unwrap_err());
            assert_eq!(old,new,"different validation error for symbol {id}");
        }
        assert!(index.is_native_atomic(crate::SymbolId(7)));
        assert!(!index.is_native_atomic(crate::SymbolId(6)));

        // Old compile_calls() used any() over all duplicate symbol records
        // for the native atomic exclusion; index construction must preserve
        // that behavior until the Graph rejects malformed duplicate IDs.
        let mut malformed=Il::default();
        malformed.symbols.push(crate::Symbol {
            id:crate::SymbolId(8),kind:1,name:"ordinary".into(),
        });
        malformed.symbols.push(crate::Symbol {
            id:crate::SymbolId(8),kind:1,name:"__atomic_add".into(),
        });
        assert!(DirectCallIndex::new(&malformed)
            .is_native_atomic(crate::SymbolId(8)));
        malformed.symbols.clear();
        malformed.symbols.push(crate::Symbol {
            id:crate::SymbolId(9),kind:2,name:"variable".into(),
        });
        malformed.symbols.push(crate::Symbol {
            id:crate::SymbolId(9),kind:1,name:"later_routine".into(),
        });
        let mut indexed=DirectCallIndex::new(&malformed);
        let old=format!("{:?}",direct_call_decl(&malformed,crate::SymbolId(9)).unwrap_err());
        let new=format!("{:?}",indexed.declaration(crate::SymbolId(9)).unwrap_err());
        assert_eq!(old,new,"select the first matching routine, not first ID of any kind");
    }

    #[test]
    fn audit_cached_direct_call_declarations_are_snapshot_local() {
        let word=CAbiInt {bits:64,signed:true,is_bool:false};
        let first=CallDeclaration {
            symbol:crate::SymbolId(7),name:"repeated_target".into(),
            source_type:crate::TypeId(17),formal_types:vec![crate::TypeId(21)],
            abi:CAbi {
                parameters:vec![word],result:Some(word),
                aggregate_parameters:vec![None],aggregate_result:None,
            },
        };
        let second=CallDeclaration {
            symbol:crate::SymbolId(7),name:"changed_target".into(),
            source_type:crate::TypeId(33),formal_types:vec![],
            abi:CAbi {
                parameters:vec![],result:None,
                aggregate_parameters:vec![],aggregate_result:None,
            },
        };
        let catalog=HashMap::from([(first.symbol,first)]);
        let alternate=HashMap::from([(second.symbol,second)]);
        let original=cached_call_decl(&catalog,crate::SymbolId(7)).unwrap();
        for _ in 0..1024 {
            assert!(std::ptr::eq(
                cached_call_decl(&catalog,crate::SymbolId(7)).unwrap(),original));
        }
        assert_eq!(original.name,"repeated_target");
        assert_eq!(original.source_type,crate::TypeId(17));
        assert_eq!(original.formal_types,vec![crate::TypeId(21)]);
        assert_eq!(original.abi.parameters.len(),1);
        assert_eq!(
            cached_call_decl(&alternate,crate::SymbolId(7)).unwrap().name,
            "changed_target",
        );
        assert!(cached_call_decl(&catalog,crate::SymbolId(999)).is_err());
    }
    #[test]
    fn m12_atomic_compare_exchange_returns_status_and_updates_expected_on_failure() {
        use crate::memory_order::MemoryOrder;
        let ty=CAbiInt{bits:32,signed:true,is_bool:false};
        let make=|failure| Routine {
            name:"m12_cas_native_test".to_owned(),
            parameters:3,locals:0,
            body:vec![Stmt::Return(Expr::AtomicCompareExchange {
                ty,success:MemoryOrder::SeqCst,failure,weak:false,
                object:Box::new(Expr::Parameter(0)),
                expected:Box::new(Expr::Parameter(1)),
                desired:Box::new(Expr::Parameter(2)),
            })],
            abi:None,local_types:None,local_storage:None,
            local_alignments:None,parameter_accesses:vec![],
        };
        // Reject an invalid source failure order before emitting an ELF object.
        assert!(emit_routines(&[make(MemoryOrder::Release)]).is_err());
        let object=emit_routines(&[make(MemoryOrder::Acquire)]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        // This native GCC caller verifies BOTH CAS paths. On failure, C11
        // writes the observed value into *expected, not into the object.
        let dir=std::env::temp_dir().join(format!(
            "edg-m12-cas-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj=dir.join("m12_cas.o");
        let driver=dir.join("driver.c");
        let executable=dir.join("cas-test");
        std::fs::write(&obj,&object).unwrap();
        std::fs::write(&driver,r#"
            #include <stdlib.h>
            extern long long m12_cas_native_test(int *, int *, long long);
            int main(void) {
                int object=4, expected=4;
                if(m12_cas_native_test(&object,&expected,7)!=1 ||
                   object!=7 || expected!=4) abort();
                expected=4;
                if(m12_cas_native_test(&object,&expected,9)!=0 ||
                   object!=7 || expected!=7) abort();
                expected=7;
                if(m12_cas_native_test(&object,&expected,9)!=1 ||
                   object!=9 || expected!=7) abort();
                return 0;
            }
        "#).unwrap();
        let compile=std::process::Command::new("gcc")
            .arg("-std=c11").arg("-O2")
            .arg(&obj).arg(&driver).arg("-o").arg(&executable)
            .output().unwrap();
        assert!(compile.status.success(),"GCC link: {}",
            String::from_utf8_lossy(&compile.stderr));
        let run=std::process::Command::new(&executable).output().unwrap();
        assert!(run.status.success(),"native CAS: {}",
            String::from_utf8_lossy(&run.stderr));
        let _=std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn m10_indirect_callback_object_has_native_call_signature() {
        let word=CAbiInt{bits:64,signed:true,is_bool:false};
        let callback_abi=CAbi {
            parameters:vec![word],result:Some(word),
            aggregate_parameters:vec![None],aggregate_result:None,
        };
        let routine=Routine {
            name:"m10_test_forward".to_string(),parameters:2,locals:0,
            body:vec![Stmt::Return(Expr::CallIndirect(
                Box::new(Expr::Parameter(0)),callback_abi,
                vec![Expr::Parameter(1)]))],
            abi:None,local_types:None,local_storage:None,local_alignments:None,parameter_accesses:vec![],
        };
        assert!(!emit_routines(&[routine]).unwrap().is_empty());
    }
    #[test]
    fn emits_loop_and_merges_mutable_local() {
        let body = vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::While(
                Expr::Compare(CompareOp::Less,Box::new(Expr::Local(0)),
                    Box::new(Expr::Parameter(1))),
                vec![
                    Stmt::If(Expr::Local(0),
                        vec![Stmt::Store(0,Expr::Add(
                            Box::new(Expr::Local(0)),Box::new(Expr::Constant(1))))],
                        vec![Stmt::Store(0,Expr::Add(
                            Box::new(Expr::Local(0)),Box::new(Expr::Constant(2))))]),
                ],
            ),
            Stmt::Return(Expr::Local(0)),
        ];
        assert!(!check(&body,&mut HashSet::new(),2,1,0).unwrap());
        let object = emit_routines(&[Routine {
            name: "cfg_unit".into(), parameters: 2, locals: 1, body, abi: None, local_types: None, local_storage: None, local_alignments: None,parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
    }
    #[test]
    fn emits_pre_and_post_test_loops_with_ssa() {
        let condition = Expr::Compare(
            CompareOp::Less, Box::new(Expr::Local(0)), Box::new(Expr::Parameter(1)));
        let increment = vec![Stmt::Store(0, Expr::Add(
            Box::new(Expr::Local(0)), Box::new(Expr::Constant(1))))];
        let body = vec![
            Stmt::Store(0, Expr::Parameter(0)),
            Stmt::Store(1, Expr::Constant(0)),
            Stmt::For { init: vec![], condition: Some(condition.clone()),
                increment: increment.clone(),
                body: vec![Stmt::Store(1, Expr::Add(
                    Box::new(Expr::Local(1)), Box::new(Expr::Local(0))))] },
            Stmt::DoWhile(vec![Stmt::Store(1, Expr::Add(
                Box::new(Expr::Local(1)), Box::new(Expr::Constant(1))))],
                Expr::Compare(CompareOp::Less, Box::new(Expr::Local(1)),
                    Box::new(Expr::Constant(5)))),
            Stmt::Return(Expr::Local(1)),
        ];
        assert!(!check(&body, &mut HashSet::new(), 2, 2, 0).unwrap());
        assert_eq!(&emit_routines(&[Routine {
            name: "for_and_do".into(), parameters: 2, locals: 2, body, abi: None, local_types: None, local_storage: None, local_alignments: None,parameter_accesses:vec![],
        }]).unwrap()[..4], b"\x7fELF");
    }
    #[test]
    fn rejects_break_outside_loop_and_emits_continue_break() {
        assert!(check(&[Stmt::Break], &mut HashSet::new(), 0, 0, 0).is_err());
        let body = vec![
            Stmt::Store(0, Expr::Parameter(0)),
            Stmt::For {
                init: vec![],
                condition: Some(Expr::Compare(CompareOp::Less,
                    Box::new(Expr::Local(0)), Box::new(Expr::Parameter(1)))),
                increment: vec![Stmt::Store(0, Expr::Add(
                    Box::new(Expr::Local(0)), Box::new(Expr::Constant(1))))],
                body: vec![
                    Stmt::If(Expr::Compare(CompareOp::Equal,
                        Box::new(Expr::Local(0)), Box::new(Expr::Constant(0))),
                        vec![Stmt::Continue], vec![]),
                    Stmt::If(Expr::Compare(CompareOp::Greater,
                        Box::new(Expr::Local(0)), Box::new(Expr::Constant(5))),
                        vec![Stmt::Break], vec![]),
                ],
            },
            Stmt::Return(Expr::Local(0)),
        ];
        assert!(!check(&body, &mut HashSet::new(), 2, 1, 0).unwrap());
        assert_eq!(&emit_routines(&[Routine {
            name: "loop_jumps".into(), parameters: 2, locals: 1, body, abi: None, local_types: None, local_storage: None, local_alignments: None,parameter_accesses:vec![],
        }]).unwrap()[..4], b"\x7fELF");
    }

    #[test]
    fn emits_complete_zero_initialized_aggregate_slot() {
        let body=vec![Stmt::ZeroAggregate(0,14),Stmt::Return(Expr::Constant(3))];
        assert!(!check(&body,&mut HashSet::new(),0,1,0).unwrap());
        let obj=emit_routines(&[Routine {
            name:"zero_aggregate_unit".into(),parameters:0,locals:1,body,
            abi:None,local_types:None,local_storage:Some(vec![14]),
            local_alignments:Some(vec![1]),parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&obj[..4],b"\x7fELF");
        assert!(check(&[Stmt::ZeroAggregate(0,4097)],
            &mut HashSet::new(),0,1,0).is_ok());
    }
    #[test]
    fn bulk_local_images_have_small_code_and_exact_tail() {
        let size=65_541usize;
        let bytes:Vec<u8>=(0..size).map(|i|((i%251)+1) as u8).collect();
        let load=|index:usize| Expr::LoadAddress(
            CAbiInt{bits:8,signed:false,is_bool:false},
            Box::new(Expr::Add(Box::new(Expr::AddressLocal(0)),
                               Box::new(Expr::Constant(index as i64)))));
        let positions=[0,7,8,64,size/2,size-6,size-5,size-2,size-1];
        let sum=||positions.iter().copied().map(load).reduce(|a,b|
            Expr::Add(Box::new(a),Box::new(b))).unwrap();
        let routine=|name:&str,body:Vec<Stmt>| Routine {
            name:name.into(),parameters:0,locals:1,body,abi:None,
            local_types:None,local_storage:Some(vec![size as u32]),
            local_alignments:Some(vec![1]),parameter_accesses:vec![],
        };
        let obj=emit_routines(&[
            routine("bulk_copy",vec![Stmt::InitializeAggregate(0,bytes.clone()),Stmt::Return(sum())]),
            routine("bulk_zero",vec![Stmt::InitializeAggregate(0,bytes),
                Stmt::ZeroAggregate(0,size as u32),Stmt::Return(sum())]),
        ]).unwrap();
        assert_eq!(&obj[..4],b"\x7fELF");
        // Two data blobs plus ordinary object overhead are sufficient.
        assert!(obj.len()<2*size+16_384,"unexpected object size {}",obj.len());
        if let Some(path)=std::env::var_os("EDG_BULK_IMAGE_TEST_OBJECT") {
            std::fs::write(path,obj).unwrap();
        }
    }
    #[test]
    fn bulk_aggregate_copy_has_compact_code_and_overlap_semantics() {
        let mut routines=Vec::new();
        for bytes in [7,63,64,65,65_541] {
            routines.push(Routine {
                name:format!("copy_{bytes}"),parameters:2,locals:0,
                body:vec![Stmt::Eval(Expr::CopyBytes(bytes,
                    Box::new(Expr::Parameter(0)),Box::new(Expr::Parameter(1)))),
                    Stmt::Return(Expr::Constant(0))],
                abi:None,local_types:None,local_storage:None,
                local_alignments:None,parameter_accesses:vec![],
            });
        }
        let obj=emit_routines(&routines).unwrap();
        assert_eq!(&obj[..4],b"\x7fELF");
        assert!(obj.len()<16_384,"unexpected copy object size {}",obj.len());
        if let Some(path)=std::env::var_os("EDG_BULK_COPY_TEST_OBJECT") {
            std::fs::write(path,obj).unwrap();
        }
    }

    #[test]
    fn large_integer_signature_and_locals_emit() {
        let count=10_001;
        let body=vec![Stmt::Store(count-1,Expr::Parameter(299)),
            Stmt::Return(Expr::Local(count-1))];
        assert!(!check(&body,&mut HashSet::new(),300,count,0).unwrap());
        let obj=emit_routines(&[Routine {
            name:"large_integer_body".into(),parameters:300,locals:count,
            body,abi:None,local_types:None,local_storage:None,
            local_alignments:None,parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&obj[..4],b"\x7fELF");
        if let Some(path)=std::env::var_os("EDG_LARGE_INTEGER_TEST_OBJECT") {
            std::fs::write(path,obj).unwrap();
        }
    }

    #[test]
    fn rejects_nondefinite_local_initialization() {
        let mut vars = HashSet::new();
        let body = vec![
            Stmt::If(Expr::Parameter(0),
                vec![Stmt::Store(0,Expr::Constant(1))],vec![]),
            Stmt::Return(Expr::Local(0)),
        ];
        assert!(check(&body,&mut vars,1,1,0).is_err());
    }
    #[test]
    fn unconditional_for_requires_no_fabricated_exit_edge() {
        let returns = vec![Stmt::For {
            init:vec![], condition:None, increment:vec![],
            body:vec![Stmt::Return(Expr::Parameter(0))],
        }];
        assert!(!check(&returns,&mut HashSet::new(),1,0,0).unwrap());
        let object=emit_routines(&[Routine {
            name:"forever_return_unit".into(),parameters:1,locals:0,body:returns,
            abi:None,local_types:None,local_storage:None,local_alignments:None,parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");

        let with_break=vec![
            Stmt::For {
                init:vec![],condition:None,increment:vec![],
                body:vec![Stmt::If(Expr::Parameter(0),
                    vec![Stmt::Break],vec![Stmt::Return(Expr::Constant(12))])],
            },
            Stmt::Return(Expr::Constant(77)),
        ];
        assert!(!check(&with_break,&mut HashSet::new(),1,0,0).unwrap());
        let object=emit_routines(&[Routine {
            name:"forever_break_unit".into(),parameters:1,locals:0,
            body:with_break,abi:None,local_types:None,
            local_storage:None,local_alignments:None,parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
    }

    #[test]
    fn breaks_inside_nested_loops_do_not_exit_the_outer_unconditional_for() {
        let outer=vec![Stmt::For {
            init:vec![],condition:None,increment:vec![],
            body:vec![Stmt::While(Expr::Parameter(0),vec![Stmt::Break])],
        }];
        if let Stmt::For{body,..}=&outer[0] {
            assert!(!may_break_current_loop(body));
        } else {panic!("expected for loop");}
        assert!(!check(&outer,&mut HashSet::new(),1,0,0).unwrap());
    }

    #[test]
    fn user_label_map_validates_forward_backward_and_scoped_gotos() {
        let label=crate::SymbolId(91);
        let stmts=vec![
            Stmt::If(Expr::Parameter(0),
                vec![Stmt::Goto(label)],vec![]),
            Stmt::Label(label),
            Stmt::Store(0,Expr::Constant(3)),
            Stmt::Goto(label),
        ];
        assert_eq!(source_labels(&stmts).unwrap(),vec![label]);
        let unresolved=vec![Stmt::Goto(crate::SymbolId(92))];
        assert!(source_labels(&unresolved).is_err());
        let duplicate=vec![Stmt::Label(label),Stmt::Label(label)];
        assert!(source_labels(&duplicate).is_err());
        let nested=vec![Stmt::While(Expr::Parameter(0),
            vec![Stmt::Goto(label)]),Stmt::Label(label)];
        assert!(source_labels(&nested).is_ok());
        let interior_label=vec![Stmt::While(Expr::Parameter(0),
            vec![Stmt::Label(label)])];
        assert!(source_labels(&interior_label).is_err());
    }

    #[test]
    fn user_goto_returns_to_a_labeled_block_without_lexical_fallthrough() {
        let label=crate::SymbolId(100);
        let body=vec![
            Stmt::Store(0,Expr::Constant(0)),
            Stmt::Goto(label),
            Stmt::Label(label),
            Stmt::Store(0,Expr::Add(Box::new(Expr::Local(0)),
                Box::new(Expr::Constant(7)))),
            Stmt::Return(Expr::Local(0)),
        ];
        assert!(source_labels(&body).is_ok());
        let object=emit_routines(&[Routine {
            name:"test_source_label_jump".into(),parameters:0,locals:1,
            body,abi:None,local_types:None,
            local_storage:None,local_alignments:None,parameter_accesses:vec![],
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
    }

}

#[cfg(test)]
mod audit_resource_limits_tests {
    use super::*;

    /// Ensure nested direct and indirect aggregate calls reserve one slot each.
    #[test]
    fn aggregate_call_temporary_stack_slots_are_counted_even_when_nested() {
        let aggregate=CAbi {
            parameters:vec![],aggregate_parameters:vec![],
            result:None,aggregate_result:Some(16),
        };
        let scalar=CAbi {
            parameters:vec![],aggregate_parameters:vec![],
            result:Some(CAbiInt{bits:64,signed:true,is_bool:false}),
            aggregate_result:None,
        };
        let body=vec![
            Stmt::Eval(Expr::Call(
                crate::SymbolId(1),aggregate.clone(),vec![
                    Expr::CallIndirect(
                        Box::new(Expr::AddressFunction(crate::SymbolId(2))),
                        aggregate.clone(),vec![],
                    )
                ],
            )),
            Stmt::Eval(Expr::Call(crate::SymbolId(3),scalar,vec![])),
            Stmt::Eval(Expr::AddressLocal(2)),
            Stmt::Return(Expr::Constant(0)),
        ];
        let mut collected=AddressedStorage::default();
        addressed_stmt(&body,&mut collected);
        assert_eq!(collected.locals,HashSet::from([2]));
        assert_eq!(collected.temporary_bytes,2*(16+7));
        assert_eq!(crate::limits::bounded_explicit_stack_bytes(
            [(8,0)],collected.temporary_bytes),Some(8+2*(16+7)));
    }

    /// Admit large frames and reject unrepresentable explicit stack displacements.
    #[test]
    fn aggregate_stack_budget_rejects_sum_of_individually_valid_objects() {
        let half=16*1024*1024u32;
        let make=|second:u32|Routine {
            name:"stack_budget_unit".into(),parameters:0,locals:2,
            body:vec![
                Stmt::Eval(Expr::AddressLocal(0)),
                Stmt::Eval(Expr::AddressLocal(1)),
                Stmt::Return(Expr::Constant(0)),
            ],
            abi:None,local_types:None,
            local_storage:Some(vec![half,second]),
            local_alignments:Some(vec![0,0]),
            parameter_accesses:vec![],
        };
        let obj=emit_routines(&[make(half+1)]).unwrap();
        assert_eq!(&obj[..4],b"\x7fELF");
        let err=emit_routines(&[make(i32::MAX as u32)]).unwrap_err();
        assert!(matches!(err,CodegenError::InvalidFunction(msg)
            if msg.contains("explicit stack slots exceed x86-64 displacement representation")));
        // An unused, unaddressed local is SSA-only and does not reserve
        // the supplied source object's entire storage as an explicit slot.
        let mut only_one=make(half+1);
        only_one.body.remove(1);
        assert!(&emit_routines(&[only_one]).unwrap()[..4]==b"\x7fELF");
    }

    #[test]
    fn aggregate_image_boundaries_are_checked() {
        assert!(!valid_aggregate_image_len(0));
        assert!(valid_aggregate_image_len(4097));
        assert!(valid_aggregate_image_len(u32::MAX as usize));
        if usize::BITS > 32 {
            assert!(!valid_aggregate_image_len((u64::from(u32::MAX)+1) as usize));
        }
        assert!(!valid_zero_aggregate_bytes(0));
        assert!(valid_zero_aggregate_bytes(4097));
        assert!(valid_zero_aggregate_bytes(u64::from(u32::MAX)));
        assert!(!valid_zero_aggregate_bytes(u64::from(u32::MAX)+1));
    }
}

#[cfg(test)]
mod audit_deep_native_array_layout_tests {
    use super::*;

    fn native_kind(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(4,k)==semantic_id)
            .expect("pinned EDG native type kind")
    }

    /// Construct 48 one-element dimensions. Each type is independently
    /// source-owned with a native array relation and bound, not a fabricated
    /// larger flattened byte array.
    fn nested_arrays(dimensions:u32)->(Il,crate::TypeId) {
        let mut il=Il::default();
        il.types.push(crate::TypeDef {
            id:crate::TypeId(1),kind:native_kind(1),
            related_role:None,related:None,
        });
        il.c_integer_types.push(crate::CIntegerType {
            id:crate::TypeId(1),bits:32,signed:true,is_bool:false,
        });
        let mut child=crate::TypeId(1);
        for n in 0..dimensions {
            let array=crate::TypeId(n+2);
            il.types.push(crate::TypeDef {
                id:array,kind:native_kind(6),
                related_role:Some(2),related:Some(child),
            });
            il.array_bounds.push(crate::ArrayBound {
                array,elements:1,
            });
            child=array;
        }
        (il,child)
    }

    #[test]
    fn iterative_layout_bitfield_and_copy_support_deep_native_array_chains() {
        for count in [0_u32,31,32,33,40,48,60] {
            let (il,outer)=nested_arrays(count);
            assert_eq!(byte_size(&il,outer).unwrap(),4,
                "valid 4-byte array layout at {count} dimensions");
            assert!(!has_native_bitfield(&il,outer,0).unwrap());
            let fields=flattened_copy_fields(&il,outer).unwrap();
            assert_eq!(fields.len(),1);
            assert_eq!(fields[0].1,0);
            assert_eq!(fields[0].0.bits,32);
        }

        // Nested arrays still produce every leaf in source order.
        let (mut il,outer)=nested_arrays(40);
        il.array_bounds.last_mut().unwrap().elements=3;
        assert_eq!(byte_size(&il,outer).unwrap(),12);
        let fields=flattened_copy_fields(&il,outer).unwrap();
        assert_eq!(fields.iter().map(|(_,offset)|*offset).collect::<Vec<_>>(),
                   vec![0,4,8]);
    }

    #[test]
    fn iterative_array_walkers_reject_cycles_malformed_edges_and_oversize() {
        let (il,outer)=nested_arrays(40);
        let mut cyclic=il.clone();
        cyclic.types.last_mut().unwrap().related=Some(outer);
        assert!(byte_size(&cyclic,outer).is_err());
        assert!(has_native_bitfield(&cyclic,outer,0).is_err());
        assert!(flattened_copy_fields(&cyclic,outer).is_err());

        let mut malformed=il.clone();
        malformed.types.last_mut().unwrap().related_role=Some(1);
        assert!(byte_size(&malformed,outer).is_err());
        assert!(has_native_bitfield(&malformed,outer,0).is_err());
        assert!(flattened_copy_fields(&malformed,outer).is_err());

        let mut missing=il.clone();
        missing.array_bounds.pop();
        assert!(byte_size(&missing,outer).is_err());
        assert!(flattened_copy_fields(&missing,outer).is_err());

        for count in [0,u64::MAX] {
            let mut oversized=il.clone();
            oversized.array_bounds.last_mut().unwrap().elements=count;
            assert!(byte_size(&oversized,outer).is_err());
            assert!(flattened_copy_fields(&oversized,outer).is_err());
        }
    }
}

#[cfg(test)]
mod audit_integer_width_tests {
    use super::*;

    #[test]
    fn only_cranelift_supported_scalar_integer_widths_are_accepted() {
        for bits in [8,16,32,64] {
            let info=crate::CIntegerType{
                id:crate::TypeId(1),bits,signed:true,is_bool:false,
            };
            assert_eq!(checked_integer_abi(&info).unwrap().bits,bits);
        }
        for bits in [0,1,7,24,65,128,255] {
            let info=crate::CIntegerType{
                id:crate::TypeId(1),bits,signed:true,is_bool:false,
            };
            assert!(matches!(
                checked_integer_abi(&info),
                Err(CodegenError::InvalidFunction(msg)) if msg.contains("integer width")
            ),"invalid width {bits} must fail closed");
        }
    }

    #[test]
    fn typed_expression_rejects_unsupported_width_before_codegen() {
        let int_kind=(0..4096).find(|&kind|semantic(4,kind)==1)
            .expect("EDG integer kind is exposed by bridge");
        let mut il=Il::default();
        il.types.push(crate::TypeDef{
            id:crate::TypeId(1),kind:int_kind,related_role:None,related:None,
        });
        let mut graph=Graph::default();
        graph.expressions.push(crate::graph::ExpressionNode{
            data:crate::Expression{
                function:"f".into(),statement_path:"0".into(),path:"0".into(),
                parent:None,kind:0,operator:None,type_kind:None,reference:None,
                type_size:None,type_alignment:None,constant_kind:None,
                constant_integer:Some(1),related_type_role:None,
                related_type_kind:None,type_id:Some(crate::TypeId(1)),symbol_id:None,
            },
            parent:None,operands:vec![],statement:crate::graph::StatementId(0),
        });
        for bits in [8,16,32,64] {
            il.c_integer_types=vec![crate::CIntegerType{
                id:crate::TypeId(1),bits,signed:false,is_bool:false,
            }];
            assert_eq!(integer_expression_type(&il,&graph,ExpressionId(0))
                .unwrap().bits,bits);
        }
        for bits in [0,7,128] {
            il.c_integer_types=vec![crate::CIntegerType{
                id:crate::TypeId(1),bits,signed:false,is_bool:false,
            }];
            assert!(integer_expression_type(&il,&graph,ExpressionId(0)).is_err());
        }
    }
}

#[cfg(test)]
mod audit_pointer_difference_tests {
    use super::*;

    fn native_kind(semantic_id:u32) -> u32 {
        (0..4096).find(|&kind|semantic(4,kind)==semantic_id)
            .expect("EDG native type kind is exposed by bridge")
    }

    fn pointer_types() -> Il {
        let mut il=Il::default();
        let integer=native_kind(1);
        let pointer=native_kind(5);
        let alias=native_kind(3);
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(1),kind:integer,related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(2),kind:integer,related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(3),kind:pointer,related_role:Some(1),
                related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(4),kind:pointer,related_role:Some(1),
                related:Some(crate::TypeId(2))},
            // A typedef/qualified alias to the same integer type is compatible.
            crate::TypeDef{id:crate::TypeId(5),kind:alias,related_role:Some(4),
                related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(6),kind:pointer,related_role:Some(1),
                related:Some(crate::TypeId(5))},
        ]);
        il.c_integer_types.extend([
            crate::CIntegerType{id:crate::TypeId(1),bits:32,signed:true,is_bool:false},
            crate::CIntegerType{id:crate::TypeId(2),bits:32,signed:false,is_bool:false},
        ]);
        il
    }

    #[test]
    fn malformed_native_pointer_edges_fail_closed_for_arithmetic_and_comparisons() {
        let mut il=pointer_types();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(20),kind:native_kind(5),
                related_role:Some(3),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(21),kind:native_kind(6),
                related_role:None,related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(22),kind:native_kind(5),
                related_role:Some(1),related:Some(crate::TypeId(999))},
            // Wrong native array role: role 1 is for pointers, not arrays.
            crate::TypeDef{id:crate::TypeId(23),kind:native_kind(6),
                related_role:Some(1),related:Some(crate::TypeId(1))},
        ]);
        // Without the discriminator check, comparing/subtracting the same
        // malformed pointer type incorrectly succeeded by TypeId equality.
        for malformed in [20,21,22,23] {
            let ty=crate::TypeId(malformed);
            assert!(pointer_stride(&il,ty).is_err());
            assert!(byte_size(&il,ty).is_err(),
                "malformed native pointer/array cannot have an accepted layout");
            assert!(call_type_abi(&il,ty).is_err(),
                "malformed native pointer/array cannot become a scalar ABI slot");
            assert!(pointer_difference_stride(&il,ty,ty).is_err());
            for op in 5..=10 {
                assert!(checked_pointer_comparison(&il,ty,ty,op).is_err());
            }
        }
        assert_eq!(byte_size(&il,crate::TypeId(3)).unwrap(),8);
        assert_eq!(call_type_abi(&il,crate::TypeId(3)).unwrap().bits,64);
        assert!(pointer_difference_stride(
            &il,crate::TypeId(3),crate::TypeId(6)).is_ok());
        assert!(checked_pointer_comparison(
            &il,crate::TypeId(3),crate::TypeId(6),5).is_ok());
    }

    #[test]
    fn native_arrays_decay_and_compare_with_matching_object_pointers() {
        let mut il=pointer_types();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(7),kind:native_kind(6),
                related_role:Some(2),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(8),kind:native_kind(6),
                related_role:Some(2),related:Some(crate::TypeId(5))},
        ]);
        il.array_bounds.extend([
            crate::ArrayBound{array:crate::TypeId(7),elements:4},
            crate::ArrayBound{array:crate::TypeId(8),elements:4},
        ]);
        assert_eq!(pointer_stride(&il,crate::TypeId(7)).unwrap(),4);
        assert_eq!(byte_size(&il,crate::TypeId(7)).unwrap(),16);
        assert_eq!(pointer_difference_stride(
            &il,crate::TypeId(7),crate::TypeId(3)).unwrap(),4);
        assert_eq!(pointer_difference_stride(
            &il,crate::TypeId(8),crate::TypeId(3)).unwrap(),4);
        for op in 5..=10 {
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(7),crate::TypeId(3),op).is_ok());
        }
        assert_eq!(pointee_memory_access(
            &il,crate::TypeId(7)).unwrap(),MemoryAccess::Ordinary);
        // Graph::from_il also admits the native array-element relationship.
        assert!(Graph::from_il(&il).is_ok());
    }

    #[test]
    fn pointer_subtraction_uses_same_canonical_element_type() {
        let il=pointer_types();
        assert_eq!(pointer_difference_stride(
            &il,crate::TypeId(3),crate::TypeId(3)).unwrap(),4);
        assert_eq!(pointer_difference_stride(
            &il,crate::TypeId(3),crate::TypeId(6)).unwrap(),4);
        // Both element types occupy four bytes: equal stride alone is NOT
        // sufficient to admit this malformed subtraction.
        assert!(pointer_difference_stride(
            &il,crate::TypeId(3),crate::TypeId(4)).is_err());
    }


    #[test]
    fn pointer_comparison_requires_compatible_pointees() {
        let il=pointer_types();
        // Signed and unsigned int objects have the same sizeof; their
        // pointers are not interchangeable for source comparisons.
        for op in 5..=10 {
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(3),crate::TypeId(4),op).is_err());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(3),crate::TypeId(6),op).is_ok());
        }
        assert!(checked_pointer_comparison(
            &il,crate::TypeId(1),crate::TypeId(3),5).is_err());
        assert!(checked_pointer_comparison(
            &il,crate::TypeId(3),crate::TypeId(3),99).is_err());
    }

    #[test]
    fn equality_allows_void_object_pointer_not_relational_or_function() {
        let mut il=pointer_types();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(7),kind:native_kind(4),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(8),kind:native_kind(5),
                related_role:Some(1),related:Some(crate::TypeId(7))},
            crate::TypeDef{id:crate::TypeId(9),kind:native_kind(2),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(10),kind:native_kind(5),
                related_role:Some(1),related:Some(crate::TypeId(9))},
        ]);
        for op in [5,6] {
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(8),crate::TypeId(3),op).is_ok());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(3),crate::TypeId(8),op).is_ok());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(8),crate::TypeId(8),op).is_ok());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(10),crate::TypeId(10),op).is_ok());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(8),crate::TypeId(10),op).is_err());
        }
        for op in 7..=10 {
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(8),crate::TypeId(3),op).is_err());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(8),crate::TypeId(8),op).is_err());
            assert!(checked_pointer_comparison(
                &il,crate::TypeId(10),crate::TypeId(10),op).is_err());
        }
    }

    #[test]
    fn pointer_subtraction_checks_operand_types_and_result_abi() {
        let il=pointer_types();
        assert!(pointer_difference_stride(
            &il,crate::TypeId(1),crate::TypeId(3)).is_err());
        let good=CAbiInt{bits:64,signed:true,is_bool:false};
        assert!(checked_ptrdiff_result(good).is_ok());
        for bad in [
            CAbiInt{bits:32,signed:true,is_bool:false},
            CAbiInt{bits:64,signed:false,is_bool:false},
            CAbiInt{bits:64,signed:true,is_bool:true},
        ] {
            assert!(checked_ptrdiff_result(bad).is_err());
        }
    }
}

#[cfg(test)]
mod audit_c_external_global_definition_tests {
    use super::*;

    #[test]
    fn exports_c_file_scope_definitions_but_not_declarations_or_unreferenced_statics() {
        let meta=|linkage,explicit_initializer| crate::GlobalVariable {
            symbol:crate::SymbolId(1),linkage,explicit_initializer,
            thread_local:false,local_to_function:false,
        };
        assert!(requires_c_global_definition(&meta(3,false),Some(false)));
        assert!(requires_c_global_definition(&meta(3,true),Some(false)));
        assert!(requires_c_global_definition(&meta(1,true),Some(false)));
        assert!(!requires_c_global_definition(&meta(1,false),Some(false)));
        assert!(!requires_c_global_definition(&meta(2,true),Some(false)));
        assert!(!requires_c_global_definition(&meta(3,true),Some(true)));
        assert!(!requires_c_global_definition(&meta(3,true),None));
        let mut tls=meta(3,true);
        tls.thread_local=true;
        assert!(requires_c_global_definition(&tls,Some(false)));
        let mut local=meta(3,true);
        local.local_to_function=true;
        assert!(!requires_c_global_definition(&local,Some(false)));
    }
}

#[cfg(test)]
mod audit_aggregate_relocation_range_tests {
    use super::*;

    #[test]
    fn data_relocations_reject_all_overlaps_not_only_duplicate_starts() {
        let id=crate::SymbolId(1);
        let check=|start,bytes| {
            validate_aggregate_relocations(&mut [(8usize,id,0i64),(start,id,0)],bytes).is_ok()
        };
        assert!(check(0,24));
        assert!(check(16,24));
        for start in [1,7,8,9,15] {
            assert!(!check(start,24),"overlapping relocation accepted at offset {start}");
        }
        assert!(!check(17,24));
        assert!(validate_aggregate_relocations(&mut [(usize::MAX,id,0)],usize::MAX).is_err());
        assert!(validate_aggregate_relocations(&mut [(0,id,0)],7).is_err());
        assert!(validate_aggregate_relocations(&mut [(0,id,0)],8).is_ok());
        let mut many:Vec<_>=(0..10000).rev().map(|n|(n*8,id,0)).collect();
        validate_aggregate_relocations(&mut many,80000).unwrap();
        assert_eq!(many[0].0,0);
        assert_eq!(many[9999].0,79992);
        many[5000].0-=1;
        assert!(validate_aggregate_relocations(&mut many,80000).is_err());
    }
}

#[cfg(test)]
mod audit_conditional_integer_tests {
    use super::*;

    fn word(bits:u8,signed:bool,is_bool:bool)->CAbiInt {
        CAbiInt{bits,signed,is_bool}
    }
    fn assign(value:i64)->Expr {
        Expr::AssignLocal(0,word(64,true,false),Box::new(Expr::Constant(value)))
    }
    fn watched(result:Expr)->Expr {
        // The selected arm writes local[0].  Reading it after the conditional
        // distinguishes lazy evaluation from incorrectly evaluating both arms.
        Expr::Add(
            Box::new(Expr::Mul(Box::new(result),Box::new(Expr::Constant(100)))),
            Box::new(Expr::Local(0)),
        )
    }
    fn routine(name:&str,result:Expr,uses_local:bool)->Routine {
        let mut body=Vec::new();
        if uses_local {
            body.push(Stmt::Store(0,Expr::Constant(0)));
        }
        body.push(Stmt::Return(result));
        Routine{
            name:name.into(),parameters:1,locals:usize::from(uses_local),
            body,abi:None,local_types:None,local_storage:None,
            local_alignments:None,parameter_accesses:vec![],
        }
    }

    #[test]
    fn c_promotions_obey_lp64_mixed_signedness() {
        let i8=word(8,true,false);
        let u8=word(8,false,false);
        let u16=word(16,false,false);
        let i32=word(32,true,false);
        let u32=word(32,false,false);
        let i64=word(64,true,false);
        let u64=word(64,false,false);
        assert_eq!(common_integer_type(i8,u8),i32);
        assert_eq!(common_integer_type(u16,i32),i32);
        assert_eq!(common_integer_type(i32,u32),u32);
        assert_eq!(common_integer_type(u32,i64),i64);
        assert_eq!(common_integer_type(i64,u64),u64);
        assert_eq!(common_integer_type(word(8,false,true),u8),i32);
    }

    #[test]
    fn native_conditional_and_logical_paths_preserve_lazy_effects_and_casts() {
        let is_true=|value:Expr|Expr::Compare(
            CompareOp::NotEqual,Box::new(value),Box::new(Expr::Constant(0)));
        let conditional=routine("audit_ternary",watched(Expr::Conditional(
            Box::new(Expr::Parameter(0)),Box::new(assign(5)),Box::new(assign(9)))),true);
        let land=routine("audit_logical_and",watched(Expr::Conditional(
            Box::new(Expr::Parameter(0)),
            Box::new(is_true(assign(7))),Box::new(Expr::Constant(0)))),true);
        let lor=routine("audit_logical_or",watched(Expr::Conditional(
            Box::new(Expr::Parameter(0)),Box::new(Expr::Constant(1)),
            Box::new(is_true(assign(7))))),true);
        let cast=routine("audit_unsigned_conditional",Expr::Normalize(
            word(32,false,false),Box::new(Expr::Conditional(
                Box::new(Expr::Parameter(0)),Box::new(Expr::Constant(-1)),
                Box::new(Expr::Constant(2))))),false);
        let sign= routine("audit_signed_cast",Expr::Normalize(
            word(32,true,false),Box::new(Expr::Constant(0x8000_0000))),false);
        let boolcast=routine("audit_bool_cast",Expr::Normalize(
            word(8,false,true),Box::new(Expr::Parameter(0))),false);
        let routines=[conditional,land,lor,cast,sign,boolcast];
        for fun in &routines {
            assert!(!check(&fun.body,&mut HashSet::new(),1,fun.locals,0).unwrap(),
                "{}",fun.name);
        }
        let object=emit_routines(&routines).expect("CFG should emit lazy C conditional expressions");
        assert_eq!(&object[..4],b"\x7fELF");
        let dir=std::env::temp_dir().join(format!(
            "edg-audit-conditional-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj=dir.join("conditional.o");
        let driver=dir.join("driver.c");
        let executable=dir.join("conditional-test");
        std::fs::write(&obj,object).unwrap();
        std::fs::write(&driver,r#"
            #include <stdint.h>
            #include <stdlib.h>
            extern long long audit_ternary(long long);
            extern long long audit_logical_and(long long);
            extern long long audit_logical_or(long long);
            extern long long audit_unsigned_conditional(long long);
            extern long long audit_signed_cast(long long);
            extern long long audit_bool_cast(long long);
            int main(void) {
                if (audit_ternary(0) != 909 || audit_ternary(1) != 505) abort();
                if (audit_logical_and(0) != 0 || audit_logical_and(1) != 107) abort();
                if (audit_logical_or(0) != 107 || audit_logical_or(1) != 100) abort();
                if (audit_unsigned_conditional(0) != 2 ||
                    audit_unsigned_conditional(1) != UINT32_MAX) abort();
                if (audit_signed_cast(0) != INT32_MIN) abort();
                if (audit_bool_cast(0) != 0 || audit_bool_cast(-1) != 1 ||
                    audit_bool_cast(42) != 1) abort();
                return 0;
            }
        "#).unwrap();
        let cc=std::process::Command::new("gcc")
            .arg("-std=c11").arg("-O2").arg(&obj).arg(&driver)
            .arg("-o").arg(&executable).output().unwrap();
        assert!(cc.status.success(),"C link: {}",String::from_utf8_lossy(&cc.stderr));
        let run=std::process::Command::new(&executable).output().unwrap();
        assert!(run.status.success(),"C conditional differential: {}",
            String::from_utf8_lossy(&run.stderr));
        let _=std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit_compound_narrow_integer_tests {
    use super::*;

    fn int(bits:u8,signed:bool)->CAbiInt {
        CAbiInt{bits,signed,is_bool:false}
    }
    fn routine(name:&str,types:Vec<CAbiInt>,body:Vec<Stmt>)->Routine {
        Routine {
            name:name.into(),parameters:1,locals:types.len(),body,
            abi:None,local_types:Some(types),local_storage:None,
            local_alignments:None,parameter_accesses:vec![],
        }
    }
    fn local_compound(
        name:&str,dest:CAbiInt,compute:CAbiInt,op:CCompoundOp,rhs:i64,
    )->Routine {
        routine(name,vec![dest],vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::Return(Expr::CompoundLocal(
                0,dest,compute,op,Box::new(Expr::Constant(rhs)))),
        ])
    }
    fn local_post(name:&str,dest:CAbiInt)->Routine {
        let before=Expr::PostLocal(0,dest,1);
        let result=Expr::Add(
            Box::new(Expr::Mul(Box::new(before),Box::new(Expr::Constant(1000)))),
            Box::new(Expr::Local(0)),
        );
        routine(name,vec![dest],vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::Return(result),
        ])
    }

    #[test]
    fn narrow_compound_uses_promoted_intermediate_types() {
        let i8=int(8,true);
        let u8=int(8,false);
        let u16=int(16,false);
        let i32=int(32,true);
        let u32=int(32,false);
        let i64=int(64,true);
        assert_eq!(common_integer_type(u16,i32),i32);
        assert_eq!(common_integer_type(u32,i64),i64);
        assert_eq!(common_integer_type(i8,u8),i32);
    }

    #[test]
    fn native_compound_updates_match_gcc_and_evaluate_lvalues_once() {
        let i8=int(8,true);
        let u8=int(8,false);
        let u16=int(16,false);
        let i32=int(32,true);
        let u32=int(32,false);
        let i64=int(64,true);
        let address=Expr::Sequence(
            Box::new(Expr::PostLocal(1,i64,1)),
            Box::new(Expr::AddressLocal(0)),
        );
        let addressed=routine("audit_address_once",vec![u8,i64],vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::Store(1,Expr::Constant(0)),
            Stmt::Eval(Expr::CompoundAddress(
                u8,i32,CCompoundOp::Add,
                Box::new(address),Box::new(Expr::Constant(10)))),
            Stmt::Return(Expr::Add(
                Box::new(Expr::Mul(
                    Box::new(Expr::Local(0)),Box::new(Expr::Constant(100)))),
                Box::new(Expr::Local(1)))),
        ]);
        let rhs_effect=Expr::Sequence(
            Box::new(Expr::PostLocal(1,i64,1)),
            Box::new(Expr::Constant(10)),
        );
        let rhs_once=routine("audit_rhs_once",vec![u8,i64],vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::Store(1,Expr::Constant(0)),
            Stmt::Eval(Expr::CompoundAddress(
                u8,i32,CCompoundOp::Add,Box::new(Expr::AddressLocal(0)),
                Box::new(rhs_effect))),
            Stmt::Return(Expr::Add(
                Box::new(Expr::Mul(
                    Box::new(Expr::Local(0)),Box::new(Expr::Constant(100)))),
                Box::new(Expr::Local(1)))),
        ]);
        let layout=BitFieldLayout{shift:0,width:5,bytes:1,signed:false,
            access:MemoryAccess::Ordinary,unit_back:0};
        let bitfield=routine("audit_bitfield_div",vec![u8],vec![
            Stmt::Store(0,Expr::Constant(31)),
            Stmt::Eval(Expr::CompoundBitField(
                layout,i32,CCompoundOp::Div,
                Box::new(Expr::AddressLocal(0)),
                Box::new(Expr::Constant(-2)))),
            Stmt::Return(Expr::LoadBitField(
                layout,Box::new(Expr::AddressLocal(0)))),
        ]);
        let volatile=routine("audit_volatile_u16_div",vec![u16],vec![
            Stmt::Store(0,Expr::Parameter(0)),
            Stmt::Return(Expr::CompoundQualified(
                u16,i32,MemoryAccess::Volatile,CCompoundOp::Div,
                Box::new(Expr::AddressLocal(0)),
                Box::new(Expr::Constant(-2)))),
        ]);
        let funcs=vec![
            local_compound("audit_u8_add",u8,i32,CCompoundOp::Add,10),
            local_compound("audit_u16_div_neg",u16,i32,CCompoundOp::Div,-2),
            local_compound("audit_u32_div_i64neg",u32,i64,CCompoundOp::Div,-2),
            local_compound("audit_i8_div",i8,i32,CCompoundOp::Div,-3),
            local_compound("audit_i8_shr",i8,i32,CCompoundOp::Shr,2),
            local_compound("audit_u32_shr",u32,u32,CCompoundOp::Shr,1),
            local_compound("audit_u16_rem_neg",u16,i32,CCompoundOp::Rem,-7),
            local_post("audit_u8_post",u8),
            local_post("audit_i8_post",i8),
            addressed,rhs_once,bitfield,volatile,
        ];
        for fun in &funcs {
            assert!(!check(&fun.body,&mut HashSet::new(),1,fun.locals,0).unwrap(),
                "invalid function {}",fun.name);
        }
        let object=emit_routines(&funcs).expect("emit narrow and promoted C compound updates");
        assert_eq!(&object[..4],b"\x7fELF");
        let dir=std::env::temp_dir().join(format!(
            "edg-audit-compound-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj=dir.join("compound.o");
        let driver=dir.join("driver.c");
        let executable=dir.join("compound-test");
        std::fs::write(&obj,object).unwrap();
        std::fs::write(&driver,r#"
            #include <stdint.h>
            #include <stdlib.h>
            #define DECL(name) extern long long name(long long)
            DECL(audit_u8_add);
            DECL(audit_u16_div_neg);
            DECL(audit_u32_div_i64neg);
            DECL(audit_i8_div);
            DECL(audit_i8_shr);
            DECL(audit_u32_shr);
            DECL(audit_u16_rem_neg);
            DECL(audit_u8_post);
            DECL(audit_i8_post);
            DECL(audit_address_once);
            DECL(audit_rhs_once);
            DECL(audit_bitfield_div);
            DECL(audit_volatile_u16_div);

            static long long gcc_u8_add(long long a) {
                unsigned char x=(unsigned char)a; return (x+=10);
            }
            static long long gcc_u16_div_neg(long long a) {
                unsigned short x=(unsigned short)a; return (x/=-2);
            }
            static long long gcc_u32_div_i64neg(long long a) {
                unsigned int x=(unsigned int)a; return (x/=-2LL);
            }
            static long long gcc_i8_div(long long a) {
                signed char x=(signed char)a; return (x/=-3);
            }
            static long long gcc_i8_shr(long long a) {
                signed char x=(signed char)a; return (x>>=2);
            }
            static long long gcc_u32_shr(long long a) {
                unsigned int x=(unsigned int)a; return (x>>=1);
            }
            static long long gcc_u16_rem_neg(long long a) {
                unsigned short x=(unsigned short)a; return (x%=-7);
            }
            static long long gcc_u8_post(long long a) {
                unsigned char x=(unsigned char)a; unsigned char old=x++;
                return (long long)old*1000+x;
            }
            static long long gcc_i8_post(long long a) {
                signed char x=(signed char)a; signed char old=x++;
                return (long long)old*1000+x;
            }
            static unsigned char *tick_address(unsigned char *p,long long *count) {
                ++*count; return p;
            }
            static long long gcc_address_once(long long a) {
                unsigned char x=(unsigned char)a; long long count=0;
                *tick_address(&x,&count)+=10;
                return (long long)x*100+count;
            }
            static long long tick_rhs(long long *count) {
                ++*count; return 10;
            }
            static long long gcc_rhs_once(long long a) {
                unsigned char x=(unsigned char)a; long long count=0;
                x+=tick_rhs(&count);
                return (long long)x*100+count;
            }
            static long long gcc_bitfield_div(long long a) {
                (void)a;
                struct {unsigned value:5;} bits={31};
                bits.value/=-2; return bits.value;
            }
            static long long gcc_volatile_u16_div(long long a) {
                volatile unsigned short x=(unsigned short)a;
                return (x/=-2);
            }
            typedef long long (*test_fn)(long long);
            static const struct {
                test_fn generated, reference;
                long long inputs[5];
            } tests[] = {
                {audit_u8_add,gcc_u8_add,{0,1,250,254,255}},
                {audit_u16_div_neg,gcc_u16_div_neg,{0,1,255,32768,65000}},
                {audit_u32_div_i64neg,gcc_u32_div_i64neg,{0,1,65535,2147483648LL,4294967295LL}},
                {audit_i8_div,gcc_i8_div,{-100,-12,0,12,100}},
                {audit_i8_shr,gcc_i8_shr,{-64,-1,0,32,127}},
                {audit_u32_shr,gcc_u32_shr,{0,1,65535,2147483648LL,4294967295LL}},
                {audit_u16_rem_neg,gcc_u16_rem_neg,{0,1,1234,32768,65530}},
                {audit_u8_post,gcc_u8_post,{0,1,127,254,255}},
                {audit_i8_post,gcc_i8_post,{-120,-1,0,1,126}},
                {audit_address_once,gcc_address_once,{0,1,127,250,255}},
                {audit_rhs_once,gcc_rhs_once,{0,1,127,250,255}},
                {audit_bitfield_div,gcc_bitfield_div,{0,1,127,250,255}},
                {audit_volatile_u16_div,gcc_volatile_u16_div,{0,1,255,32768,65000}}
            };
            int main(void) {
                for (unsigned i=0;i<sizeof(tests)/sizeof(tests[0]);i++)
                    for (unsigned j=0;j<5;j++) {
                        long long input=tests[i].inputs[j];
                        if (tests[i].generated(input)!=tests[i].reference(input))
                            abort();
                    }
                return 0;
            }
        "#).unwrap();
        let cc=std::process::Command::new("gcc")
            .arg("-std=c11").arg("-O2").arg(&obj).arg(&driver)
            .arg("-o").arg(&executable).output().unwrap();
        assert!(cc.status.success(),"GCC link: {}",String::from_utf8_lossy(&cc.stderr));
        let run=std::process::Command::new(&executable).output().unwrap();
        assert!(run.status.success(),"compound GCC differential: {}",
            String::from_utf8_lossy(&run.stderr));
        let _=std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit_unique_scalar_global_initializer_tests {
    use super::*;

    #[test]
    fn scalar_native_initializer_must_have_unambiguous_identity() {
        let id=crate::SymbolId(71);
        let mut il=Il::default();
        assert_eq!(GlobalInitializerIndex::new(&il).integer(id).unwrap(),None);
        il.initializer_integers.push(crate::InitializerInteger{symbol:id,value:-19});
        assert_eq!(GlobalInitializerIndex::new(&il).integer(id).unwrap(),Some(-19));
        il.initializer_integers.push(crate::InitializerInteger{
            symbol:crate::SymbolId(72),value:33,
        });
        assert_eq!(GlobalInitializerIndex::new(&il).integer(id).unwrap(),Some(-19));
        il.initializer_integers.push(crate::InitializerInteger{symbol:id,value:91});
        assert!(GlobalInitializerIndex::new(&il).integer(id).is_err());
        assert_eq!(GlobalInitializerIndex::new(&il).integer(crate::SymbolId(72)).unwrap(),Some(33));
    }
}

#[cfg(test)]
mod audit_call_result_type_tests {
    use super::*;

    fn native_kind(category:u32)->u32 {
        (0..4096).find(|&kind|semantic(4,kind)==category)
            .expect("native EDG type kind")
    }

    fn call_types() -> Il {
        let mut il=Il::default();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(1),kind:native_kind(1),related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(2),kind:native_kind(1),related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(3),kind:native_kind(2),related_role:Some(3),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(4),kind:native_kind(5),related_role:Some(1),related:Some(crate::TypeId(3))},
            crate::TypeDef{id:crate::TypeId(5),kind:native_kind(3),related_role:Some(4),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(6),kind:native_kind(4),related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(7),kind:native_kind(2),related_role:Some(3),related:Some(crate::TypeId(6))},
            crate::TypeDef{id:crate::TypeId(8),kind:native_kind(5),related_role:Some(1),related:Some(crate::TypeId(2))},
            crate::TypeDef{id:crate::TypeId(9),kind:native_kind(5),related_role:Some(1),related:Some(crate::TypeId(1))},
        ]);
        il.c_integer_types.extend([
            crate::CIntegerType{id:crate::TypeId(1),bits:32,signed:true,is_bool:false},
            crate::CIntegerType{id:crate::TypeId(2),bits:32,signed:false,is_bool:false},
        ]);
        il
    }

    #[test]
    fn audit_call_result_type_direct_and_indirect_agree_with_declared_result() {
        let il=call_types();
        // A function pointer and an actual function designator use the same
        // return contract, and a typedef alias is not a type mismatch.
        for callee in [crate::TypeId(3),crate::TypeId(4)] {
            for result in [crate::TypeId(1),crate::TypeId(5)] {
                assert!(checked_call_result_type(&il,callee,result).is_ok());
            }
            // Same machine width, *different* C signedness.
            assert!(checked_call_result_type(&il,callee,crate::TypeId(2)).is_err());
            assert!(checked_call_result_type(&il,callee,crate::TypeId(6)).is_err());
        }
        assert!(checked_call_result_type(&il,crate::TypeId(7),crate::TypeId(6)).is_ok());
        assert!(checked_call_result_type(&il,crate::TypeId(7),crate::TypeId(1)).is_err());
    }

    #[test]
    fn audit_call_result_type_rejects_noncallable_and_unrelated_pointer_results() {
        let il=call_types();
        assert!(checked_call_result_type(&il,crate::TypeId(1),crate::TypeId(1)).is_err());
        assert!(checked_call_result_type(&il,crate::TypeId(8),crate::TypeId(1)).is_err());
        assert!(checked_call_result_type(&il,crate::TypeId(9),crate::TypeId(1)).is_err());
        assert!(checked_call_result_type(&il,crate::TypeId(4),crate::TypeId(999)).is_err());
    }
}

#[cfg(test)]
mod audit_call_argument_abi_tests {
    use super::*;

    fn integer(bits:u8,signed:bool,is_bool:bool)->CAbiInt {
        CAbiInt{bits,signed,is_bool}
    }
    fn call_abi(param:CAbiInt)->CAbi {
        CAbi {
            parameters:vec![param],
            aggregate_parameters:vec![None],
            result:Some(integer(64,true,false)),
            aggregate_result:None,
        }
    }
    fn wrapper(name:&str,parameter_count:usize,expr:Expr)->Routine {
        Routine {
            name:name.into(),parameters:parameter_count,locals:0,
            body:vec![Stmt::Return(expr)],
            abi:None,local_types:None,local_storage:None,
            local_alignments:None,parameter_accesses:vec![],
        }
    }
    fn native_call_object()->Vec<u8> {
        let sinks=[
            ("audit_sink_bool",1001,integer(8,false,true)),
            ("audit_sink_i8",1002,integer(8,true,false)),
            ("audit_sink_u16",1003,integer(16,false,false)),
            ("audit_sink_ptr",1004,integer(64,false,false)),
        ];
        let calls:Vec<_>=sinks.iter().map(|&(name,sym,ty)|CallDeclaration {
            symbol:crate::SymbolId(sym),name:name.into(),
            source_type:crate::TypeId(0),formal_types:vec![],
            abi:call_abi(ty),
        }).collect();
        let mut routines:Vec<_>=sinks.iter().map(|&(name,sym,ty)|wrapper(
            &format!("audit_call_{}",name.strip_prefix("audit_sink_").unwrap()),
            1,Expr::Call(crate::SymbolId(sym),call_abi(ty),
                vec![Expr::Parameter(0)])
        )).collect();
        routines.push(wrapper("audit_call_bool_indirect",2,Expr::CallIndirect(
            Box::new(Expr::Parameter(1)),call_abi(integer(8,false,true)),
            vec![Expr::Parameter(0)])));
        emit_routines_with_globals(&routines,&[],&[],&calls)
            .expect("x86 SysV scalar ABI call object")
    }
    const C_SINKS:&str=r#"
        #include <stdint.h>
        #include <limits.h>
        #include <stdlib.h>
        long long audit_sink_bool(_Bool v) {return v ? 341 : -97;}
        long long audit_sink_i8(signed char v) {return (long long)v * 17;}
        long long audit_sink_u16(unsigned short v) {return (long long)v * 13;}
        long long audit_sink_ptr(const long long *p) {return *p ^ 0x1234LL;}
        extern long long audit_call_bool(long long);
        extern long long audit_call_bool_indirect(long long,long long (*)(_Bool));
        extern long long audit_call_i8(long long);
        extern long long audit_call_u16(long long);
        extern long long audit_call_ptr(const long long *);
    "#;
    fn gcc_link_and_run(test:&str,main:&str) {
        let dir=std::env::temp_dir().join(format!(
            "edg-audit-call-args-{}-{}",test,std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let obj=dir.join("generated.o");
        let driver=dir.join("driver.c");
        let executable=dir.join("call-args");
        let object=native_call_object();
        assert_eq!(&object[..4],b"\x7fELF");
        std::fs::write(&obj,object).unwrap();
        std::fs::write(&driver,format!("{C_SINKS}\n{main}")).unwrap();
        let cc=std::process::Command::new("gcc")
            .args(["-std=c11","-O2"])
            .arg(&obj).arg(&driver).arg("-o").arg(&executable)
            .output().unwrap();
        assert!(cc.status.success(),"native C linker: {}",
            String::from_utf8_lossy(&cc.stderr));
        let run=std::process::Command::new(&executable).output().unwrap();
        assert!(run.status.success(),"native call ABI mismatch for {test}: {}",
            String::from_utf8_lossy(&run.stderr));
        let _=std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_call_argument_bool_direct_and_indirect_converts_before_narrowing() {
        gcc_link_and_run("bool",r#"
            int main(void) {
                const long long inputs[] = {
                    0,1,-1,255,256,-256,512,65536,-65536,
                    0x100000000LL,-0x100000000LL,LLONG_MAX,LLONG_MIN
                };
                for (unsigned i=0;i<sizeof inputs/sizeof inputs[0];i++) {
                    long long x=inputs[i];
                    long long reference=audit_sink_bool((_Bool)x);
                    if (audit_call_bool(x)!=reference) abort();
                    if (audit_call_bool_indirect(x,audit_sink_bool)!=reference) abort();
                }
                return 0;
            }
        "#);
    }

    #[test]
    fn audit_call_argument_narrow_scalars_and_pointer_keep_sysv_values() {
        gcc_link_and_run("scalar-pointer",r#"
            int main(void) {
                const long long inputs[] = {
                    0,1,-1,255,256,-256,512,65536,-65536,
                    0x100000000LL,-0x100000000LL,LLONG_MAX,LLONG_MIN
                };
                for (unsigned i=0;i<sizeof inputs/sizeof inputs[0];i++) {
                    long long x=inputs[i];
                    if (audit_call_i8(x)!=audit_sink_i8((signed char)x)) abort();
                    if (audit_call_u16(x)!=audit_sink_u16((unsigned short)x)) abort();
                }
                long long value=0x123456789ABCDEFLL;
                if (audit_call_ptr(&value)!=audit_sink_ptr(&value)) abort();
                return 0;
            }
        "#);
    }
}

#[cfg(test)]
mod audit_call_argument_shape_tests {
    use super::*;

    fn native_type_kind(kind:u32)->u32 {
        (0..4096).find(|&value|semantic(4,value)==kind)
            .expect("native EDG type kind")
    }
    fn types() -> Il {
        let mut il=Il::default();
        let ty=|id:u32,kind:u32,role:Option<u32>,related:Option<u32>| crate::TypeDef {
            id:crate::TypeId(id),kind:native_type_kind(kind),
            related_role:role,related:related.map(crate::TypeId),
        };
        il.types.extend([
            ty(1,1,None,None),            // 32-bit signed int
            ty(2,7,None,None),            // struct A { int value; }
            ty(3,7,None,None),            // distinct struct B, same layout
            ty(4,3,Some(4),Some(2)),      // typedef struct A Alias
            ty(5,5,Some(1),Some(1)),      // int*
            ty(6,6,Some(2),Some(1)),      // int[4], native array-element role
            ty(7,2,Some(3),Some(1)),      // int function(void)
            ty(8,5,Some(1),Some(7)),      // int (*)(void)
            ty(9,1,None,None),            // C _Bool
            ty(10,4,None,None),           // void
            ty(11,5,Some(1),Some(10)),    // void*
            ty(12,9,None,None),           // union
        ]);
        // Native EDG emits qualifier records even for plain typedef aliases.
        il.type_details.push(crate::TypeDetail {
            owner:crate::TypeId(4),qualifiers:Some(0),
            is_reference:false,is_rvalue_reference:false,
        });
        il.c_integer_types.extend([
            crate::CIntegerType{id:crate::TypeId(1),bits:32,signed:true,is_bool:false},
            crate::CIntegerType{id:crate::TypeId(9),bits:8,signed:false,is_bool:true},
        ]);
        for owner in [2,3] {
            il.type_object_sizes.push(crate::TypeObjectSize {
                owner:crate::TypeId(owner),bytes:4,alignment:4,
            });
            il.record_fields.push(crate::RecordField {
                owner:crate::TypeId(owner),position:0,ty:crate::TypeId(1),
                symbol:crate::SymbolId(owner),name:"value".into(),
                byte_offset:0,bit_offset:0,bit_width:0,
            });
        }
        il.array_bounds.push(crate::ArrayBound {
            array:crate::TypeId(6),elements:4,
        });
        // A native function type is not valid without its signature record.
        // The earlier test fixture omitted this and accidentally relied on
        // the premature TypeId identity shortcut for function-pointer decay.
        il.function_signatures.push(crate::FunctionSignature {
            owner:crate::TypeId(7),prototyped:true,variadic:false,
        });
        il
    }
    fn checked(il:&Il,expected:u32,actual:u32)->bool {
        checked_call_argument_shape(il,crate::TypeId(expected),crate::TypeId(actual),false).is_ok()
    }

    #[test]
    fn audit_call_argument_shape_rejects_distinct_equal_size_structs() {
        let il=types();
        // Both are classified as the same four-byte SysV INTEGER aggregate.
        assert_eq!(target::ABI.classify_aggregate(&il,crate::TypeId(2)).unwrap(),Some(4));
        assert_eq!(target::ABI.classify_aggregate(&il,crate::TypeId(3)).unwrap(),Some(4));
        assert!(!checked(&il,2,3),"different struct tags are not compatible by value");
        assert!(!checked(&il,3,2));
        assert!(checked(&il,2,2));
        assert!(checked(&il,2,4),"typedef of exactly the same struct is compatible");
        assert!(checked(&il,4,2));
        assert!(!checked(&il,2,1));
        assert!(!checked(&il,2,5));
        assert!(!checked(&il,2,6));
    }

    #[test]
    fn audit_call_argument_shape_rejects_records_in_scalar_abi_slots() {
        let il=types();
        for formal in [1,5,8,9,11] {
            for actual in [2,3,4,12] {
                assert!(!checked(&il,formal,actual),
                    "aggregate {actual} cannot silently become scalar {formal}");
            }
        }
        assert!(checked(&il,1,1));
        assert!(checked(&il,9,1),"scalar integer converts to _Bool");
        assert!(checked(&il,9,5),"object pointer converts to _Bool");
        assert!(!checked(&il,1,6),"an array does not convert to int");
        assert!(!checked(&il,1,7),"a function designator does not convert to int");
        assert!(!checked(&il,1,99),"missing actual type is invalid");
        assert!(!checked(&il,99,1),"missing formal type is invalid");
        assert!(!checked(&il,1,10),"void call result is not an integer argument");
        assert!(!checked(&il,9,10),"void call result is not a _Bool argument");
        assert!(!checked(&il,10,1),"void is not a by-value parameter");
        assert!(checked(&il,1,1),"ordinary integer arguments remain supported");
        assert!(checked(&il,9,1),"integer to _Bool conversion remains supported");
    }


    fn pointer_signature_types() -> Il {
        let mut il=types();
        let kind=|semantic_id|native_type_kind(semantic_id);
        let def=|id:u32,category,related:Option<u32>,role:Option<u32>| crate::TypeDef {
            id:crate::TypeId(id),kind:kind(category),
            related_role:role,related:related.map(crate::TypeId),
        };
        il.types.extend([
            def(13,1,None,None),          // unsigned int (not int)
            def(14,5,Some(13),Some(1)),  // unsigned int*
            def(15,5,Some(2),Some(1)),   // struct A*
            def(16,5,Some(3),Some(1)),   // struct B*
            def(17,2,Some(1),Some(3)),   // int function(void), distinct TypeId
            def(18,5,Some(17),Some(1)),  // int (*)(void), distinct TypeId
            def(19,2,Some(13),Some(3)),  // unsigned int function(void)
            def(20,5,Some(19),Some(1)),
            def(21,2,Some(1),Some(3)),   // int function(int)
            def(22,5,Some(21),Some(1)),
            def(23,5,Some(5),Some(1)),   // int**
            def(24,5,Some(11),Some(1)),  // void**
            def(25,5,Some(4),Some(1)),   // struct A typedef alias*
            def(26,5,Some(7),None),      // malformed function pointer
            def(27,5,None,Some(1)),      // malformed no-pointee pointer
        ]);
        il.c_integer_types.push(crate::CIntegerType {
            id:crate::TypeId(13),bits:32,signed:false,is_bool:false,
        });
        for owner in [17,19,21] {
            il.function_signatures.push(crate::FunctionSignature {
                owner:crate::TypeId(owner),prototyped:true,variadic:false,
            });
        }
        il.type_parameters.push(crate::TypeParameter {
            owner:crate::TypeId(21),position:0,ty:crate::TypeId(1),
        });
        il
    }

    #[test]
    fn audit_direct_call_metadata_rejects_bad_prototypes_and_keeps_distinct_signatures() {
        let mut il=pointer_signature_types();
        il.symbols.extend([
            crate::Symbol{id:crate::SymbolId(200),kind:1,name:"audit_callee_a".into()},
            crate::Symbol{id:crate::SymbolId(201),kind:1,name:"audit_callee_b".into()},
        ]);
        il.symbol_types.extend([
            crate::SymbolType{symbol:crate::SymbolId(200),ty:crate::TypeId(21)},
            crate::SymbolType{symbol:crate::SymbolId(201),ty:crate::TypeId(17)},
        ]);
        let mut index=DirectCallIndex::new(&il);
        for sym in [crate::SymbolId(200),crate::SymbolId(201)] {
            let legacy=direct_call_decl(&il,sym).unwrap();
            let checked=index.declaration(sym).unwrap();
            assert_eq!(legacy.source_type,checked.source_type);
            assert_eq!(legacy.formal_types,checked.formal_types);
            assert_eq!(legacy.abi,checked.abi);
        }
        assert_eq!(index.declaration(crate::SymbolId(200)).unwrap()
            .formal_types,vec![crate::TypeId(1)]);
        assert!(index.declaration(crate::SymbolId(201)).unwrap()
            .formal_types.is_empty());
        let mut sparse=il.clone();
        sparse.type_parameters.push(crate::TypeParameter {
            owner:crate::TypeId(21),position:3,ty:crate::TypeId(1),
        });
        assert!(direct_call_decl(&sparse,crate::SymbolId(200)).is_err());
        assert!(DirectCallIndex::new(&sparse).declaration(crate::SymbolId(200)).is_err());
        let mut missing=il;
        missing.function_signatures.retain(|s|s.owner!=crate::TypeId(17));
        assert!(direct_call_decl(&missing,crate::SymbolId(201)).is_err());
        assert!(DirectCallIndex::new(&missing).declaration(crate::SymbolId(201)).is_err());
    }

    #[test]
    fn audit_call_pointer_rejects_incompatible_object_pointees() {
        let il=pointer_signature_types();
        assert!(checked(&il,5,5));
        assert!(checked(&il,5,6),"int[4] decays to int*");
        assert!(checked(&il,11,5),"int* converts to void*");
        assert!(checked(&il,5,11),"void* converts to int*");
        assert!(checked(&il,11,6),"int[4] decays to void*");
        assert!(checked(&il,15,25),"struct typedef alias pointer is compatible");
        assert!(!checked(&il,5,14),"signed int* != unsigned int*");
        assert!(!checked(&il,14,5),"unsigned int* != signed int*");
        assert!(!checked(&il,15,16),"unrelated struct pointer types");
        assert!(!checked(&il,23,24),"int** cannot be converted to void**");
        assert!(!checked(&il,24,23),"void** cannot be converted to int**");
        assert!(!checked(&il,11,8),"function pointer cannot convert to void*");
        assert!(!checked(&il,8,11),"void* cannot convert to function pointer");
        assert!(!checked(&il,1,5),"raw pointer cannot implicitly become int");
        assert!(!checked(&il,5,26),"pointer actual with malformed related role");
        assert!(!checked(&il,5,27),"pointer actual with missing pointee");
    }

    #[test]
    fn audit_array_argument_decay_uses_native_array_element_role() {
        let il=types(); // native int[4] has related_role=2.
        assert!(checked(&il,5,6),"int[4] must decay to int*");
        assert!(checked(&il,11,6),"int[4] must convert to void*");
        let mut malformed=il;
        malformed.types.iter_mut()
            .find(|t|t.id==crate::TypeId(6)).unwrap().related_role=Some(1);
        assert!(!checked(&malformed,5,6),"array with pointer-only role cannot decay");
        assert!(!checked(&malformed,11,6),"bad array role cannot become void*");
    }

    #[test]
    fn audit_pointer_const_volatile_arguments_keep_qualification() {
        let mut il=pointer_signature_types();
        let def=|id:u32,kind,related:u32,role|crate::TypeDef {
            id:crate::TypeId(id),kind:native_type_kind(kind),
            related_role:Some(role),related:Some(crate::TypeId(related)),
        };
        il.types.extend([
            def(29,3,1,4), // const int
            def(30,3,1,4), // volatile int
            def(31,3,10,4),// const void
            def(32,5,29,1),// const int*
            def(33,5,30,1),// volatile int*
            def(34,5,31,1),// const void*
            def(35,5,32,1),// const int**
            def(36,3,5,4), // int* const (top-level const pointer)
            def(37,2,1,3), // int f(int*)
            def(38,2,1,3), // int f(const int*)
            def(39,5,37,1),// pointer to f(int*)
            def(40,5,38,1),// pointer to f(const int*)
            def(41,2,1,3), // int f(int* const)
            def(42,5,41,1),
            def(43,6,29,2),// const int[4]
            def(44,3,1,4), // unsupported atomic-qualified int
            def(45,5,44,1),
        ]);
        il.type_details.extend([
            crate::TypeDetail{owner:crate::TypeId(29),qualifiers:Some(1),
                is_reference:false,is_rvalue_reference:false},
            crate::TypeDetail{owner:crate::TypeId(30),qualifiers:Some(2),
                is_reference:false,is_rvalue_reference:false},
            crate::TypeDetail{owner:crate::TypeId(31),qualifiers:Some(1),
                is_reference:false,is_rvalue_reference:false},
            crate::TypeDetail{owner:crate::TypeId(36),qualifiers:Some(1),
                is_reference:false,is_rvalue_reference:false},
            crate::TypeDetail{owner:crate::TypeId(44),qualifiers:Some(8),
                is_reference:false,is_rvalue_reference:false},
        ]);
        for ty in [37,38,41] {
            il.function_signatures.push(crate::FunctionSignature {
                owner:crate::TypeId(ty),prototyped:true,variadic:false,
            });
        }
        for (owner,ty) in [(37,5),(38,32),(41,36)] {
            il.type_parameters.push(crate::TypeParameter {
                owner:crate::TypeId(owner),position:0,ty:crate::TypeId(ty),
            });
        }
        il.array_bounds.push(crate::ArrayBound {
            array:crate::TypeId(43),elements:4,
        });
        assert!(checked(&il,32,5),"int* -> const int* adds const");
        assert!(!checked(&il,5,32),"const int* -> int* drops const");
        assert!(checked(&il,33,5),"int* -> volatile int* adds volatile");
        assert!(!checked(&il,5,33),"volatile int* -> int* drops volatile");
        assert!(checked(&il,34,32),"const int* -> const void* retains const");
        assert!(checked(&il,34,5),"int* -> const void* adds const");
        assert!(!checked(&il,11,32),"const int* -> void* drops const");
        assert!(!checked(&il,5,34),"const void* -> int* drops const");
        assert!(checked(&il,32,43),"const int[] decays to const int*");
        assert!(!checked(&il,5,43),"const int[] cannot decay to mutable int*");
        assert!(!checked(&il,35,23),"int** -> const int** is not implicit");
        assert!(!checked(&il,23,35),"const int** -> int** is not implicit");
        assert!(!checked(&il,39,40),"different nested parameter pointee qualifiers");
        assert!(!checked(&il,40,39),"function prototypes cannot discard nested const");
        assert!(checked(&il,39,42),
            "top-level const on function pointer parameter is ignored");
        assert!(checked(&il,42,39));
        assert!(!checked(&il,45,45),"unsupported qualifier fails closed");
        assert!(checked(&il,23,23),"ordinary valid nested pointers still work");
        let mut missing=il.clone();
        missing.type_details.retain(|d|d.owner!=crate::TypeId(29));
        assert!(!checked(&missing,5,32),
            "missing const typeref detail must not erase source const");
        assert!(!checked(&missing,32,5),
            "missing native C qualifier detail must fail closed even if conversion adds const");
        let mut missing=il;
        missing.type_details.retain(|d|d.owner!=crate::TypeId(4));
        assert!(!checked(&missing,15,25),
            "missing unqualified typedef detail also indicates a truncated snapshot");
    }

    #[test]
    fn audit_call_function_pointer_checks_complete_prototypes() {
        let il=pointer_signature_types();
        assert!(checked(&il,8,7),"native function designator decay");
        assert!(checked(&il,8,8),"exact function pointer");
        assert!(checked(&il,8,18),"distinct native TypeIds with identical prototype");
        assert!(checked(&il,18,8),"compatible signatures are symmetric");
        assert!(!checked(&il,8,20),"return type signedness differs");
        assert!(!checked(&il,8,22),"parameter count differs");
        assert!(!checked(&il,8,5),"data pointer cannot pass as function pointer");
        assert!(!checked(&il,5,8),"function pointer cannot pass as object pointer");
        let mut il=pointer_signature_types();
        il.function_signatures.retain(|s|s.owner!=crate::TypeId(17));
        assert!(!checked(&il,8,18),"missing second prototype must fail closed");
        let mut il=pointer_signature_types();
        il.function_signatures.retain(|s|s.owner!=crate::TypeId(7));
        assert!(!checked(&il,8,8),
            "even identical function-pointer TypeIds need signature metadata");
        let mut il=pointer_signature_types();
        il.types.push(crate::TypeDef {
            id:crate::TypeId(28),kind:native_type_kind(5),
            related_role:Some(1),related:Some(crate::TypeId(26)),
        });
        assert!(!checked(&il,28,28),
            "identical nested pointer TypeIds cannot bypass missing pointee role");
        assert!(checked(&il,23,23),"valid nested int** remains accepted");
        let mut il=pointer_signature_types();
        il.type_parameters.push(crate::TypeParameter {
            owner:crate::TypeId(17),position:2,ty:crate::TypeId(1),
        });
        assert!(!checked(&il,8,18),"malformed function pointer parameters");
    }

    #[test]
    fn audit_call_integer_to_pointer_requires_literal_zero() {
        let il=types();
        assert!(!checked(&il,5,1),"integer argument must not silently pass as int*");
        assert!(!checked(&il,11,1),"integer argument must not silently pass as void*");
        assert!(!checked(&il,5,9),"runtime _Bool is not a null pointer constant");
        assert!(!checked(&il,5,10),"void argument is not a pointer");
        assert!(checked_call_argument_shape(
            &il,crate::TypeId(5),crate::TypeId(1),true).is_ok(),
            "literal zero remains a C null-pointer constant");
        assert!(checked_call_argument_shape(
            &il,crate::TypeId(11),crate::TypeId(1),true).is_ok(),
            "literal zero converts to void*");
        assert!(checked(&il,9,1),"integer-to-bool conversion remains supported");
        let malformed=pointer_signature_types();
        for bad_formal in [26,27] {
            assert!(checked_call_argument_shape(&malformed,crate::TypeId(bad_formal),
                crate::TypeId(1),true).is_err(),
                "literal zero cannot bypass malformed pointer-formal metadata");
        }
        let mut missing=malformed;
        missing.types.push(crate::TypeDef{
            id:crate::TypeId(28),kind:native_type_kind(5),
            related_role:Some(1),related:Some(crate::TypeId(777)),
        });
        assert!(checked_call_argument_shape(&missing,crate::TypeId(28),
            crate::TypeId(1),true).is_err(),
            "literal zero cannot bypass a missing pointee type");
    }

    #[test]
    fn audit_call_argument_shape_keeps_c_pointer_and_bool_decays() {
        let il=types();
        assert!(checked(&il,5,6),"int array-to-int pointer decay");
        assert!(checked(&il,11,6),"int array-to-void pointer decay");
        assert!(checked(&il,8,7),"function designator-to-function pointer decay");
        assert!(checked(&il,8,8),"function pointer parameter");
        assert!(checked(&il,11,5),"object pointer-to-void pointer conversion");
        assert!(checked(&il,9,6),"array-to-pointer-to-bool conversion");
        assert!(checked(&il,9,7),"function-to-pointer-to-bool conversion");
        let mut il=pointer_signature_types();
        assert!(checked(&il,9,14),"well-formed pointer still converts to _Bool");
        for malformed in [26,27] {
            assert!(!checked(&il,9,malformed),
                "malformed native pointer must not convert to _Bool");
        }
        il.types.push(crate::TypeDef {
            id:crate::TypeId(28),kind:native_type_kind(5),
            related_role:Some(1),related:Some(crate::TypeId(777)),
        });
        assert!(!checked(&il,9,28),"dangling pointer pointee must fail closed");
    }
}

#[cfg(test)]
mod audit_implicit_pointer_cast_qualification_tests {
    use super::*;

    fn kind(semantic_kind:u32)->u32 {
        (0..128).find(|&candidate|semantic(4,candidate)==semantic_kind)
            .expect("native EDG C type kind")
    }

    #[test]
    fn differentiates_native_atomic_and_cv_pointer_cast_types() {
        let mut il=Il::default();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(1),kind:kind(1),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(2),kind:kind(3),
                related_role:Some(4),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(3),kind:kind(5),
                related_role:Some(1),related:Some(crate::TypeId(2))},
        ]);
        il.type_details.push(crate::TypeDetail {
            owner:crate::TypeId(2),is_reference:false,
            is_rvalue_reference:false,qualifiers:Some(8),
        });
        assert!(pointer_type_contains_atomic_qualification(&il,crate::TypeId(3)).unwrap());
        il.type_details[0].qualifiers=Some(1 | 2);
        assert!(!pointer_type_contains_atomic_qualification(&il,crate::TypeId(3)).unwrap(),
            "ordinary const+volatile must not bypass C pointer checking");
        il.type_details[0].qualifiers=Some(0);
        assert!(!pointer_type_contains_atomic_qualification(&il,crate::TypeId(3)).unwrap());
        il.type_details.clear();
        assert!(pointer_type_contains_atomic_qualification(&il,crate::TypeId(3)).is_err(),
            "missing typeref qualifier records cannot bypass validation");
        il.type_details.push(crate::TypeDetail{
            owner:crate::TypeId(2),is_reference:false,
            is_rvalue_reference:false,qualifiers:Some(0),
        });
        il.types[1].related=Some(crate::TypeId(2));
        assert!(pointer_type_contains_atomic_qualification(&il,crate::TypeId(3)).is_err(),
            "cyclic typeref chain cannot bypass validation");
    }
}

#[cfg(test)]
mod audit_native_bitfield_layout_tests {
    use super::*;
    use crate::graph::{ExpressionId, ExpressionNode, StatementId};

    fn native_kind(semantic_id:u32)->u32 {
        (0..4096).find(|&kind|semantic(4,kind)==semantic_id)
            .expect("EDG native type kind")
    }
    fn expression_kind(semantic_id:u32)->u32 {
        (0..4096).find(|&kind|semantic(2,kind)==semantic_id)
            .expect("EDG native expression kind")
    }
    fn expression_operator(semantic_id:u32)->u32 {
        (0..4096).find(|&kind|semantic(3,kind)==semantic_id)
            .expect("EDG native expression operator")
    }
    fn base_il()->Il {
        let mut il=Il::default();
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(1),kind:native_kind(1),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(2),kind:native_kind(1),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(3),kind:native_kind(7),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(4),kind:native_kind(9),
                related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(5),kind:native_kind(3),
                related_role:Some(4),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(6),kind:native_kind(3),
                related_role:Some(4),related:Some(crate::TypeId(1))},
            crate::TypeDef{id:crate::TypeId(7),kind:native_kind(5),
                related_role:Some(1),related:Some(crate::TypeId(1))},
        ]);
        il.c_integer_types.extend([
            crate::CIntegerType{id:crate::TypeId(1),bits:32,signed:false,is_bool:false},
            crate::CIntegerType{id:crate::TypeId(2),bits:32,signed:true,is_bool:false},
        ]);
        il.type_details.extend([
            crate::TypeDetail{owner:crate::TypeId(5),is_reference:false,
                is_rvalue_reference:false,qualifiers:Some(2)},
            crate::TypeDetail{owner:crate::TypeId(6),is_reference:false,
                is_rvalue_reference:false,qualifiers:Some(8)},
        ]);
        il
    }
    fn record(
        il:&mut Il,owner:crate::TypeId,bytes:u64,alignment:u64,
        fields:Vec<crate::RecordField>,
    ) {
        il.type_object_sizes.push(crate::TypeObjectSize {owner,bytes,alignment});
        il.record_fields.extend(fields);
    }
    fn field(
        symbol:u32,position:u32,ty:crate::TypeId,name:&str,
        byte_offset:u64,bit_offset:u32,bit_width:u32,
    )->crate::RecordField {
        crate::RecordField{
            owner:crate::TypeId(3),position,ty,symbol:crate::SymbolId(symbol),
            name:name.into(),byte_offset,bit_offset,bit_width,
        }
    }
    fn union_field(
        symbol:u32,position:u32,ty:crate::TypeId,name:&str,
        bit_offset:u32,bit_width:u32,
    )->crate::RecordField {
        crate::RecordField{
            owner:crate::TypeId(4),position,ty,symbol:crate::SymbolId(symbol),
            name:name.into(),byte_offset:0,bit_offset,bit_width,
        }
    }
    fn expression_node(
        kind:u32,operator:Option<u32>,path:&str,type_id:Option<crate::TypeId>,
        symbol:Option<crate::SymbolId>,operands:Vec<ExpressionId>,
    )->ExpressionNode {
        ExpressionNode {
            data:crate::Expression {
                function:"f".into(),statement_path:"0".into(),path:path.into(),
                parent:None,kind,operator,type_kind:None,reference:None,
                type_size:None,type_alignment:None,constant_kind:None,
                constant_integer:None,related_type_role:None,
                related_type_kind:None,type_id,symbol_id:symbol,
            },
            parent:None,operands,statement:StatementId(0),
        }
    }
    fn dot_graph(
        owner:crate::TypeId,result_ty:crate::TypeId,symbol:crate::SymbolId,
    )->Graph {
        let mut graph=Graph::default();
        graph.expressions.push(expression_node(
            expression_kind(3),Some(expression_operator(52)),"0",
            Some(result_ty),None,vec![ExpressionId(1),ExpressionId(2)]));
        graph.expressions.push(expression_node(
            expression_kind(2),None,"0.0",Some(owner),None,vec![]));
        graph.expressions.push(expression_node(
            expression_kind(5),None,"0.1",None,Some(symbol),vec![]));
        graph
    }

    #[test]
    fn named_unnamed_volatile_and_zero_width_barriers_validate_exactly() {
        let mut il=base_il();
        record(&mut il,crate::TypeId(3),8,4,vec![
            field(1,0,crate::TypeId(1),"a",0,0,3),
            field(2,1,crate::TypeId(1),"",0,3,5),
            field(3,2,crate::TypeId(5),"",4,0,0),
            field(4,3,crate::TypeId(1),"b",4,0,4),
            field(5,4,crate::TypeId(5),"c",4,4,12),
        ]);
        assert_eq!(byte_size(&il,crate::TypeId(3)).unwrap(),8);
        let fields=checked_record_fields(&il,crate::TypeId(3)).unwrap();
        assert_eq!(fields.len(),5);
        let volatile=fields.into_iter().find(|f|f.symbol==crate::SymbolId(5)).unwrap();
        assert_eq!(checked_bitfield_layout(
            &il,volatile,4,8,MemoryAccess::Volatile).unwrap(),
            BitFieldLayout{
                shift:4,width:12,bytes:4,signed:false,
                access:MemoryAccess::Volatile,unit_back:0,
            });
    }

    #[test]
    fn malformed_anonymous_and_qualified_bitfield_layouts_fail_closed() {
        let cases:Vec<(&str,Box<dyn Fn()->Il>)>=vec![
            ("anonymous/unnamed non-bitfield",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),8,8,vec![
                    field(1,0,crate::TypeId(7),"",0,0,0),
                ]);
                il
            })),
            ("named zero-width",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,4,vec![
                    field(1,0,crate::TypeId(1),"zero",0,3,0),
                ]);
                il
            })),
            ("record fields overlap",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,4,vec![
                    field(1,0,crate::TypeId(1),"a",0,0,3),
                    field(2,1,crate::TypeId(1),"",0,0,0),
                ]);
                il
            })),
            ("record field exceeds",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,4,vec![
                    field(1,0,crate::TypeId(1),"a",0,0,3),
                    field(2,1,crate::TypeId(1),"",4,1,0),
                ]);
                il
            })),
            ("volatile bitfield storage unit is not naturally aligned",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,1,vec![
                    field(1,0,crate::TypeId(5),"v",0,0,3),
                ]);
                il
            })),
            ("volatile bitfield crosses its storage unit",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),8,4,vec![
                    field(1,0,crate::TypeId(5),"v",3,4,8),
                ]);
                il
            })),
            ("atomic bitfield access unsupported",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,4,vec![
                    field(1,0,crate::TypeId(6),"a",0,0,3),
                ]);
                il
            })),
            ("qualified unnamed bitfield unsupported",Box::new(||{
                let mut il=base_il();
                record(&mut il,crate::TypeId(3),4,4,vec![
                    field(1,0,crate::TypeId(5),"",0,0,3),
                ]);
                il
            })),
        ];
        for (expected,build) in cases {
            let il=build();
            let err=byte_size(&il,crate::TypeId(3))
                .expect_err("malformed bitfield layout must fail closed");
            assert!(matches!(err,CodegenError::InvalidFunction(msg)
                if msg.contains(expected)),
                "expected diagnostic containing {expected:?}");
        }
    }

    #[test]
    fn selected_bitfield_uses_exact_span_or_volatile_storage_unit() {
        let mut il=base_il();
        record(&mut il,crate::TypeId(3),4,4,vec![
            field(10,0,crate::TypeId(1),"a",0,0,5),
            field(11,1,crate::TypeId(5),"b",2,4,12),
        ]);
        let calls=HashMap::new();
        let catalog=LoweringCatalog::new(&il,&calls);
        let ordinary=dot_graph(
            crate::TypeId(3),crate::TypeId(1),crate::SymbolId(10));
        assert_eq!(selected_bitfield(&ordinary,ExpressionId(0),&il,&catalog).unwrap(),
            Some(BitFieldLayout{
                shift:0,width:5,bytes:1,signed:false,
                access:MemoryAccess::Ordinary,unit_back:0,
            }));
        let volatile=dot_graph(
            crate::TypeId(3),crate::TypeId(1),crate::SymbolId(11));
        assert_eq!(selected_bitfield(&volatile,ExpressionId(0),&il,&catalog).unwrap(),
            Some(BitFieldLayout{
                shift:20,width:12,bytes:4,signed:false,
                access:MemoryAccess::Volatile,unit_back:2,
            }));

        let mut anonymous_il=base_il();
        anonymous_il.type_object_sizes.push(crate::TypeObjectSize{
            owner:crate::TypeId(4),bytes:4,alignment:4,
        });
        anonymous_il.record_fields.push(union_field(
            20,0,crate::TypeId(1),"",0,3));
        let anonymous_calls=HashMap::new();
        let anonymous_catalog=LoweringCatalog::new(&anonymous_il,&anonymous_calls);
        let anonymous=dot_graph(
            crate::TypeId(4),crate::TypeId(1),crate::SymbolId(20));
        let err=selected_bitfield(&anonymous,ExpressionId(0),&anonymous_il,&anonymous_catalog)
            .expect_err("anonymous bitfield must not be addressable");
        assert!(matches!(err,CodegenError::InvalidFunction(msg)
            if msg.contains("anonymous bitfield is not addressable")));
    }
}

#[cfg(test)]
mod audit_deep_singleton_record_layout_tests {
    use super::*;

    fn native_kind(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(4,k)==semantic_id).unwrap()
    }

    /// Real EDG supplies distinct record and field IDs; simulate their
    /// structural relations and exact target-owned layouts independently
    /// of the existing array-chain fixtures.
    fn singleton_records(count:u32)->(Il,crate::TypeId) {
        let mut il=Il::default();
        il.types.push(crate::TypeDef {
            id:crate::TypeId(1),kind:native_kind(1),
            related_role:None,related:None,
        });
        il.c_integer_types.push(crate::CIntegerType {
            id:crate::TypeId(1),bits:32,signed:true,is_bool:false,
        });
        let mut child=crate::TypeId(1);
        for n in 0..count {
            let record=crate::TypeId(n+2);
            il.types.push(crate::TypeDef {
                id:record,kind:native_kind(7),
                related_role:None,related:None,
            });
            il.type_object_sizes.push(crate::TypeObjectSize {
                owner:record,bytes:4,alignment:4,
            });
            il.record_fields.push(crate::RecordField {
                owner:record,position:0,ty:child,
                symbol:crate::SymbolId(n+1000),
                name:"inner".into(),byte_offset:0,
                bit_offset:0,bit_width:0,
            });
            child=record;
        }
        (il,child)
    }

    #[test]
    fn deeply_nested_single_member_records_keep_exact_layout_and_copy() {
        for count in [1_u32,31,32,33,40,60,128] {
            let (il,outer)=singleton_records(count);
            assert_eq!(byte_size(&il,outer).unwrap(),4,
                       "valid native {count}-record chain");
            assert_eq!(checked_record_fields(&il,outer).unwrap().len(),1);
            assert!(!has_native_bitfield(&il,outer,0).unwrap());
            let copies=flattened_copy_fields(&il,outer).unwrap();
            assert_eq!(copies.len(),1);
            assert_eq!((copies[0].0.bits,copies[0].1),(32,0));
        }
    }

    #[test]
    fn singleton_record_leaf_offset_preserves_native_padding() {
        let (mut il,outer)=singleton_records(40);
        il.type_object_sizes.last_mut().unwrap().bytes=8;
        il.record_fields.last_mut().unwrap().byte_offset=4;
        assert_eq!(byte_size(&il,outer).unwrap(),8);
        let copies=flattened_copy_fields(&il,outer).unwrap();
        assert_eq!(copies.len(),1);
        assert_eq!(copies[0].1,4);
    }

    #[test]
    fn singleton_record_spines_fail_closed_on_cycles_and_bad_layouts() {
        let (il,outer)=singleton_records(40);
        let mut cycle=il.clone();
        cycle.record_fields.last_mut().unwrap().ty=outer;
        assert!(byte_size(&cycle,outer).is_err());
        assert!(has_native_bitfield(&cycle,outer,0).is_err());
        assert!(flattened_copy_fields(&cycle,outer).is_err());

        let mut bad_offset=il.clone();
        bad_offset.record_fields.last_mut().unwrap().byte_offset=u64::MAX;
        assert!(byte_size(&bad_offset,outer).is_err());
        assert!(flattened_copy_fields(&bad_offset,outer).is_err());

        let mut bad_align=il.clone();
        bad_align.type_object_sizes.last_mut().unwrap().alignment=3;
        assert!(byte_size(&bad_align,outer).is_err());

        let mut missing=il.clone();
        missing.record_fields.last_mut().unwrap().ty=crate::TypeId(99999);
        assert!(byte_size(&missing,outer).is_err());

        let mut missing_layout=il.clone();
        missing_layout.type_object_sizes.pop();
        assert!(byte_size(&missing_layout,outer).is_err());
    }

    #[test]
    fn shared_by_value_layouts_are_memoized_and_cycles_rejected() {
        let (mut il,outer)=singleton_records(18);
        for n in 0..18_u32 {
            let record=crate::TypeId(n+2);
            let child=crate::TypeId(n+1);
            let width=4u64<<n;
            il.type_object_sizes.iter_mut().find(|l|l.owner==record).unwrap().bytes=width*2;
            il.record_fields.push(crate::RecordField {
                owner:record,position:1,ty:child,
                symbol:crate::SymbolId(n+9000),name:"second".into(),
                byte_offset:width,bit_offset:0,bit_width:0,
            });
        }
        let sizes=validated_layout_sizes(&il,outer).unwrap();
        assert_eq!(sizes.len(),19);
        assert_eq!(sizes[&outer],4<<18);
        assert_eq!(checked_aggregate_copy_size(&il,outer).unwrap(),4<<18);
        il.record_fields.last_mut().unwrap().ty=outer;
        assert!(byte_size(&il,outer).is_err());
    }

    #[test]
    fn branching_records_have_no_artificial_depth_limit() {
        // Make every record have TWO valid scalar-or-record members.
        // Branching record chains use the same postorder layout validator.
        let (mut il,outer)=singleton_records(40);
        for n in 0..40_u32 {
            let record=crate::TypeId(n+2);
            let child_size=4*(u64::from(n)+1);
            let layout=il.type_object_sizes.iter_mut()
                .find(|x|x.owner==record).unwrap();
            layout.bytes=child_size+4;
            il.record_fields.push(crate::RecordField {
                owner:record,position:1,ty:crate::TypeId(1),
                symbol:crate::SymbolId(n+9000),
                name:"other".into(),byte_offset:child_size,
                bit_offset:0,bit_width:0,
            });
        }
        assert_eq!(byte_size(&il,outer).unwrap(),164);
        assert!(!has_native_bitfield(&il,outer,0).unwrap());
        assert_eq!(flattened_copy_fields(&il,outer).unwrap().len(),41);
    }
}

#[cfg(test)]
mod switch_interval_tests {
    use super::*;
    #[test]
    fn intervals_keep_source_order_and_check_unsigned_overlap() {
        let ty=CAbiInt{bits:64,signed:false,is_bool:false};
        let body=[Stmt::Case(Some((-4,-1))),Stmt::Case(Some((1,5))),Stmt::Case(None)];
        let segments=check_switch_segments(&body,ty).unwrap();
        assert_eq!(segments[0].0,Some((-4,-1)));
        assert_eq!(segments[1].0,Some((1,5)));
        assert!(check_switch_segments(&[Stmt::Case(Some((-4,-1))),Stmt::Case(Some((-2,-2)))],ty).is_err());
        assert!(check_switch_segments(&[Stmt::Case(Some((-1,0)))],ty).is_err());
        let signed=CAbiInt{signed:true,..ty};
        assert!(check_switch_segments(&[Stmt::Case(Some((-1,0)))],signed).is_ok());
    }
}

#[cfg(test)]
mod audit_retained_expression_tests {
    use super::*;
    use crate::graph::ExpressionNode;

    fn raw_expr(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(2,k)==semantic_id)
            .expect("native expression kind")
    }
    fn raw_type(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(4,k)==semantic_id)
            .expect("native type kind")
    }
    fn raw_stmt(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(1,k)==semantic_id)
            .expect("native statement kind")
    }
    fn raw_dynamic(semantic_id:u32)->u32 {
        (0..256).find(|&k|semantic(5,k)==semantic_id)
            .expect("native dynamic-init kind")
    }
    fn raw_builtin(semantic_id:u32)->u32 {
        (0..256).find(|&k|semantic(12,k)==semantic_id)
            .expect("native builtin-operation kind")
    }
    fn raw_op(semantic_id:u32)->u32 {
        (0..4096).find(|&k|semantic(3,k)==semantic_id)
            .expect("native operator kind")
    }
    fn base_il()->Il {
        let mut il=Il::default();
        let integer=raw_type(1);
        il.types.extend([
            crate::TypeDef{id:crate::TypeId(1),kind:integer,related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(2),kind:integer,related_role:None,related:None},
            crate::TypeDef{id:crate::TypeId(4),kind:raw_type(5),
                related_role:Some(1),related:Some(crate::TypeId(1))},
        ]);
        il.c_integer_types.extend([
            crate::CIntegerType{id:crate::TypeId(1),bits:64,signed:false,is_bool:false},
            crate::CIntegerType{id:crate::TypeId(2),bits:32,signed:true,is_bool:false},
        ]);
        il.type_object_sizes.extend([
            crate::TypeObjectSize{owner:crate::TypeId(1),bytes:8,alignment:8},
            crate::TypeObjectSize{owner:crate::TypeId(2),bytes:4,alignment:4},
        ]);
        il
    }
    fn data(path:&str,kind:u32,ty:crate::TypeId)->crate::Expression {
        crate::Expression {
            function:"f".into(),statement_path:"s".into(),path:path.into(),
            parent:(path!="0").then(|| "0".into()),kind,operator:None,
            type_kind:None,reference:None,type_size:None,type_alignment:None,
            constant_kind:None,constant_integer:None,related_type_role:None,
            related_type_kind:None,type_id:Some(ty),symbol_id:None,
        }
    }
    fn constant(value:i64,ty:crate::TypeId)->ExpressionNode {
        let mut node=ExpressionNode{data:data("0.0",raw_expr(1),ty),parent:None,
            operands:vec![],statement:crate::graph::StatementId(0)};
        node.data.constant_integer=Some(value);
        node
    }
    fn node(kind:u32,ty:crate::TypeId,name:&str)->ExpressionNode {
        let mut n=ExpressionNode{data:data(name,kind,ty),parent:None,
            operands:vec![],statement:crate::graph::StatementId(0)};
        n.data.constant_integer=Some(0);
        n
    }
    fn variant(il:&mut Il,kind:u32,payload:crate::NativeExpressionPayload) {
        il.native_expression_variants.push(crate::NativeExpressionVariant{
            owner:crate::NativeExpressionOwner::Statement{
                function:"f".into(),statement_path:"s".into(),
            },
            path:"0".into(),expression_kind:kind,payload,
        });
    }
    fn variant_at(il:&mut Il,path:&str,kind:u32,
                  payload:crate::NativeExpressionPayload) {
        il.native_expression_variants.push(crate::NativeExpressionVariant{
            owner:crate::NativeExpressionOwner::Statement{
                function:"f".into(),statement_path:"s".into(),
            },
            path:path.into(),expression_kind:kind,payload,
        });
    }
    fn expr_node(path:&str,kind:u32,ty:crate::TypeId,operator:Option<u32>,
                 constant:Option<i64>,symbol:Option<crate::SymbolId>,
                 operands:Vec<usize>) -> ExpressionNode {
        let parent=if path=="0" {None} else {
            Some(path.rsplit_once('.').map(|(parent,_)|parent.to_string())
                .unwrap_or_default())
        };
        ExpressionNode {
            data:crate::Expression {
                function:"f".into(),statement_path:"s".into(),path:path.into(),
                parent:parent.clone(),kind,operator,type_kind:None,reference:None,
                type_size:None,type_alignment:None,constant_kind:None,
                constant_integer:constant,related_type_role:None,
                related_type_kind:None,type_id:Some(ty),symbol_id:symbol,
            },
            parent:None,
            operands:operands.into_iter().map(ExpressionId).collect(),
            statement:crate::graph::StatementId(0),
        }
    }
    fn lower_offsetof_nodes(il:&Il,nodes:Vec<ExpressionNode>,
                            params:SymbolSlots<crate::SymbolId>)
        -> Result<Expr,CodegenError> {
        let mut graph=Graph::default();
        graph.expressions=nodes;
        let calls=HashMap::new();
        let catalog=LoweringCatalog::new(il,&calls);
        let locals=SymbolSlots::new(Vec::<&crate::LocalVariable>::new(),|v|v.symbol);
        lower_c_expression(&graph,ExpressionId(0),&params,&locals,il,&catalog)
    }
    fn offsetof_il()->Il {
        let mut il=base_il();
        let record=crate::TypeId(20);
        let array=crate::TypeId(21);
        let rec_ptr=crate::TypeId(22);
        let elem_ptr=crate::TypeId(23);
        il.types.extend([
            crate::TypeDef{id:record,kind:raw_type(7),related_role:None,related:None},
            crate::TypeDef{id:array,kind:raw_type(6),related_role:Some(2),
                related:Some(crate::TypeId(2))},
            crate::TypeDef{id:rec_ptr,kind:raw_type(5),related_role:Some(1),
                related:Some(record)},
            crate::TypeDef{id:elem_ptr,kind:raw_type(5),related_role:Some(1),
                related:Some(crate::TypeId(2))},
        ]);
        il.type_object_sizes.extend([
            crate::TypeObjectSize{owner:record,bytes:20,alignment:4},
            crate::TypeObjectSize{owner:array,bytes:16,alignment:4},
            crate::TypeObjectSize{owner:rec_ptr,bytes:8,alignment:8},
            crate::TypeObjectSize{owner:elem_ptr,bytes:8,alignment:8},
        ]);
        il.array_bounds.push(crate::ArrayBound{array, elements:4});
        il.record_fields.extend([
            crate::RecordField{owner:record,position:0,ty:crate::TypeId(2),
                symbol:crate::SymbolId(100),name:"x".into(),
                byte_offset:0,bit_offset:0,bit_width:0},
            crate::RecordField{owner:record,position:1,ty:array,
                symbol:crate::SymbolId(101),name:"arr".into(),
                byte_offset:4,bit_offset:0,bit_width:0},
        ]);
        il
    }
    fn no_params()->SymbolSlots<crate::SymbolId> {
        SymbolSlots::new(Vec::<crate::SymbolId>::new(),|s|*s)
    }
    fn offsetof_variants(il:&mut Il,root_kind:u32,type_kind:u32,
                         base:Option<crate::TypeId>)->(u32,u32) {
        let root=raw_expr(11);
        let type_operand=type_kind;
        variant_at(il,"0",root,
            crate::NativeExpressionPayload::BuiltinOperation(root_kind));
        variant_at(il,"0.0",type_operand,
            crate::NativeExpressionPayload::TypeOperand(base));
        (root,type_operand)
    }
    fn static_field_nodes()->Vec<ExpressionNode> {
        vec![
            expr_node("0",raw_expr(11),crate::TypeId(1),None,None,None,vec![1,2]),
            expr_node("0.0",raw_expr(10),crate::TypeId(1),None,None,None,vec![]),
            expr_node("0.1",raw_expr(3),crate::TypeId(21),Some(raw_op(52)),
                None,None,vec![3,4]),
            expr_node("0.1.0",raw_expr(3),crate::TypeId(20),Some(raw_op(44)),
                None,None,vec![5]),
            expr_node("0.1.1",raw_expr(5),crate::TypeId(21),None,None,
                Some(crate::SymbolId(101)),vec![]),
            expr_node("0.1.0.0",raw_expr(1),crate::TypeId(22),None,Some(0),
                None,vec![]),
        ]
    }
    fn subscript_nodes(index:ExpressionNode)->Vec<ExpressionNode> {
        vec![
            expr_node("0",raw_expr(11),crate::TypeId(1),None,None,None,vec![1,2]),
            expr_node("0.0",raw_expr(10),crate::TypeId(1),None,None,None,vec![]),
            expr_node("0.1",raw_expr(3),crate::TypeId(2),Some(raw_op(45)),
                None,None,vec![3,4]),
            expr_node("0.1.0",raw_expr(3),crate::TypeId(23),Some(raw_op(46)),
                None,None,vec![5]),
            index,
            expr_node("0.1.0.0",raw_expr(3),crate::TypeId(21),Some(raw_op(52)),
                None,None,vec![6,7]),
            expr_node("0.1.0.0.0",raw_expr(3),crate::TypeId(20),
                Some(raw_op(44)),None,None,vec![8]),
            expr_node("0.1.0.0.1",raw_expr(5),crate::TypeId(21),None,None,
                Some(crate::SymbolId(101)),vec![]),
            expr_node("0.1.0.0.0.0",raw_expr(1),crate::TypeId(22),None,
                Some(0),None,vec![]),
        ]
    }
    fn lower_one(il:Il, mut root:ExpressionNode,
                 children:Vec<ExpressionNode>) -> Result<Expr,CodegenError> {
        root.parent=None;
        root.operands=(1..=children.len()).map(ExpressionId).collect();
        let mut graph=Graph::default();
        graph.expressions.push(root);
        for (index,child) in children.into_iter().enumerate() {
            let mut child=child;
            child.parent=Some(ExpressionId(0));
            child.data.path=format!("0.{index}");
            graph.expressions.push(child);
        }
        let calls=HashMap::new();
        let catalog=LoweringCatalog::new(&il,&calls);
        let params=SymbolSlots::new(Vec::<crate::SymbolId>::new(),|s|*s);
        let locals=SymbolSlots::new(Vec::<&crate::LocalVariable>::new(),|v|v.symbol);
        lower_c_expression(&graph,ExpressionId(0),&params,&locals,&il,&catalog)
    }
    fn constant_value(expr:&Expr)->Option<i64> {
        match expr {
            Expr::Constant(v)=>Some(*v),
            Expr::Normalize(_,inner)=>match inner.as_ref() {
                Expr::Constant(v)=>Some(*v),
                _=>None,
            },
            _=>None,
        }
    }

    #[test]
    fn retained_size_align_and_datasizeof_keep_distinct_layout_values() {
        let mut il=base_il();
        let kind=raw_expr(7);
        variant(&mut il,kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(crate::TypeId(2))));
        let result=lower_one(il.clone(),node(kind,crate::TypeId(1),"0"),vec![]).unwrap();
        assert_eq!(constant_value(&result),Some(4));

        let mut il=base_il();
        let kind=raw_expr(9);
        variant(&mut il,kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(crate::TypeId(1))));
        let result=lower_one(il,node(kind,crate::TypeId(1),"0"),vec![]).unwrap();
        assert_eq!(constant_value(&result),Some(8));

        // sizeof(expr) uses the operand's type but never lowers the operand.
        let mut il=base_il();
        let kind=raw_expr(7);
        variant(&mut il,kind,crate::NativeExpressionPayload::SizeOrAlignmentType(None));
        let mut child=node(9999,crate::TypeId(2),"0.0");
        child.data.constant_integer=None;
        let result=lower_one(il,node(kind,crate::TypeId(1),"0"),vec![child]).unwrap();
        assert_eq!(constant_value(&result),Some(4));

        // A record with trailing padding: sizeof=12, datasizeof=9.
        let mut il=base_il();
        let char_ty=crate::TypeId(11);
        let record=crate::TypeId(10);
        il.types.extend([
            crate::TypeDef{id:char_ty,kind:raw_type(1),related_role:None,related:None},
            crate::TypeDef{id:record,kind:raw_type(7),related_role:None,related:None},
        ]);
        il.c_integer_types.push(crate::CIntegerType{
            id:char_ty,bits:8,signed:true,is_bool:false,
        });
        il.type_object_sizes.extend([
            crate::TypeObjectSize{owner:char_ty,bytes:1,alignment:1},
            crate::TypeObjectSize{owner:record,bytes:12,alignment:4},
        ]);
        il.record_fields.extend([
            crate::RecordField{owner:record,position:0,ty:char_ty,
                symbol:crate::SymbolId(100),name:"c".into(),
                byte_offset:0,bit_offset:0,bit_width:0},
            crate::RecordField{owner:record,position:1,ty:crate::TypeId(2),
                symbol:crate::SymbolId(101),name:"i".into(),
                byte_offset:4,bit_offset:0,bit_width:0},
            crate::RecordField{owner:record,position:2,ty:char_ty,
                symbol:crate::SymbolId(102),name:"d".into(),
                byte_offset:8,bit_offset:0,bit_width:0},
        ]);
        let data_kind=raw_expr(8);
        variant(&mut il,data_kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(record)));
        let data=lower_one(il.clone(),node(data_kind,crate::TypeId(1),"0"),vec![]).unwrap();
        assert_eq!(constant_value(&data),Some(9));
        let mut il2=il;
        il2.native_expression_variants.clear();
        let size_kind=raw_expr(7);
        variant(&mut il2,size_kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(record)));
        let size=lower_one(il2,node(size_kind,crate::TypeId(1),"0"),vec![]).unwrap();
        assert_eq!(constant_value(&size),Some(12));
        assert_ne!(raw_expr(7),raw_expr(8));
        assert_ne!(raw_expr(8),raw_expr(9));

        // Missing/wrong metadata and malformed operand arity fail closed.
        let mut missing=base_il();
        assert!(lower_one(missing.clone(),node(raw_expr(7),crate::TypeId(1),"0"),vec![]).is_err());
        let kind=raw_expr(7);
        variant(&mut missing,kind,crate::NativeExpressionPayload::TypeOperand(
            Some(crate::TypeId(2))));
        assert!(lower_one(missing,node(kind,crate::TypeId(1),"0"),vec![]).is_err());
        let mut wrong=base_il();
        variant(&mut wrong,kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(crate::TypeId(2))));
        assert!(lower_one(wrong,node(kind,crate::TypeId(1),"0"),
            vec![constant(1,crate::TypeId(2))]).is_err());
        assert!(lower_one(base_il(),node(raw_expr(10),crate::TypeId(1),"0"),vec![]).is_err());
        let mut narrow=base_il();
        variant(&mut narrow,size_kind,crate::NativeExpressionPayload::SizeOrAlignmentType(
            Some(crate::TypeId(2))));
        assert!(lower_one(narrow,node(size_kind,crate::TypeId(2),"0"),vec![]).is_err());
    }

    #[test]
    fn retained_choose_and_generic_select_without_lowering_unselected_arms() {
        let cond=constant(1,crate::TypeId(2));
        let selected=constant(42,crate::TypeId(1));
        let mut unsupported=node(9999,crate::TypeId(1),"0.2");
        unsupported.data.constant_integer=None;
        let mut il=base_il();
        let kind=raw_expr(13);
        variant(&mut il,kind,crate::NativeExpressionPayload::BuiltinChooseFirst(true));
        let result=lower_one(il.clone(),node(kind,crate::TypeId(1),"0"),
            vec![cond,selected,unsupported]).unwrap();
        assert_eq!(constant_value(&result),Some(42));
        assert!(lower_one(il.clone(),node(kind,crate::TypeId(1),"0"),
            vec![constant(0,crate::TypeId(2)),constant(1,crate::TypeId(1))]).is_err());
        let mut wrong_payload=base_il();
        variant(&mut wrong_payload,kind,crate::NativeExpressionPayload::TypeOperand(None));
        assert!(lower_one(wrong_payload,node(kind,crate::TypeId(1),"0"),
            vec![constant(1,crate::TypeId(2)),constant(2,crate::TypeId(1)),
                 constant(3,crate::TypeId(1))]).is_err());
        let mut mismatch=base_il();
        variant(&mut mismatch,kind,crate::NativeExpressionPayload::BuiltinChooseFirst(true));
        assert!(lower_one(mismatch,node(kind,crate::TypeId(1),"0"),
            vec![constant(1,crate::TypeId(2)),constant(2,crate::TypeId(2)),
                 constant(3,crate::TypeId(1))]).is_err());

        // Generic selected operand ordinal is the direct owned child index.
        let mut unsupported_generic=node(9999,crate::TypeId(1),"0.3");
        unsupported_generic.data.constant_integer=None;
        let type_operand=ExpressionNode{data:data("0.1",raw_expr(10),crate::TypeId(2)),
            parent:None,operands:vec![],statement:crate::graph::StatementId(0)};
        let mut il=base_il();
        let kind=raw_expr(12);
        variant(&mut il,kind,crate::NativeExpressionPayload::GenericSelectedOperand(2));
        let result=lower_one(il.clone(),node(kind,crate::TypeId(1),"0"),
            vec![constant(0,crate::TypeId(2)),type_operand.clone(),
                 constant(7,crate::TypeId(1)),unsupported_generic]).unwrap();
        assert_eq!(constant_value(&result),Some(7));
        for ordinal in [0u32,3,9] {
            let mut bad=base_il();
            variant(&mut bad,kind,
                crate::NativeExpressionPayload::GenericSelectedOperand(ordinal));
            assert!(lower_one(bad,node(kind,crate::TypeId(1),"0"),
                vec![constant(0,crate::TypeId(2)),constant(7,crate::TypeId(1)),
                     constant(8,crate::TypeId(1))]).is_err());
        }
        let mut bad_selected=base_il();
        variant(&mut bad_selected,kind,
            crate::NativeExpressionPayload::GenericSelectedOperand(1));
        assert!(lower_one(bad_selected,node(kind,crate::TypeId(1),"0"),
            vec![constant(0,crate::TypeId(2)),type_operand,
                 constant(7,crate::TypeId(1))]).is_err());
        let mut duplicate=base_il();
        variant(&mut duplicate,kind,crate::NativeExpressionPayload::GenericSelectedOperand(1));
        variant(&mut duplicate,kind,crate::NativeExpressionPayload::GenericSelectedOperand(2));
        assert!(lower_one(duplicate,node(kind,crate::TypeId(1),"0"),
            vec![constant(0,crate::TypeId(2)),constant(7,crate::TypeId(1))]).is_err());
    }

    #[test]
    fn retained_temp_init_requires_a_safe_scalar_expression() {
        let temp_kind=raw_expr(14);
        let expression_kind=raw_dynamic(3);
        let mut il=base_il();
        variant(&mut il,temp_kind,
            crate::NativeExpressionPayload::DynamicInitializer{kind:expression_kind,flags:2});
        let result=lower_one(il,node(temp_kind,crate::TypeId(1),"0"),
            vec![constant(9,crate::TypeId(1))]).unwrap();
        assert_eq!(constant_value(&result),Some(9));

        for flags in [1u32,4,8,16,32,64] {
            let mut il=base_il();
            variant(&mut il,temp_kind,
                crate::NativeExpressionPayload::DynamicInitializer{kind:expression_kind,flags});
            assert!(lower_one(il,node(temp_kind,crate::TypeId(1),"0"),
                vec![constant(9,crate::TypeId(1))]).is_err());
        }
        let mut il=base_il();
        variant(&mut il,temp_kind,
            crate::NativeExpressionPayload::DynamicInitializer{
                kind:raw_dynamic(1),flags:0,
            });
        assert!(lower_one(il,node(temp_kind,crate::TypeId(1),"0"),
            vec![constant(9,crate::TypeId(1))]).is_err());
        let mut il=base_il();
        variant(&mut il,temp_kind,
            crate::NativeExpressionPayload::DynamicInitializer{kind:expression_kind,flags:0});
        assert!(lower_one(il.clone(),node(temp_kind,crate::TypeId(1),"0"),vec![]).is_err());
        assert!(lower_one(il,node(temp_kind,crate::TypeId(1),"0"),
            vec![constant(9,crate::TypeId(2))]).is_err());
    }

    #[test]
    fn retained_builtin_addressof_lowers_lvalue_but_other_operations_fail_closed() {
        let mut il=base_il();
        il.symbols.push(crate::Symbol{id:crate::SymbolId(7),kind:2,name:"g".into()});
        il.global_variables.push(crate::GlobalVariable{
            symbol:crate::SymbolId(7),linkage:3,explicit_initializer:false,
            thread_local:false,local_to_function:false,
        });
        il.symbol_types.push(crate::SymbolType{
            symbol:crate::SymbolId(7),ty:crate::TypeId(1),
        });
        let kind=raw_expr(11);
        let addressof=raw_builtin(1);
        variant(&mut il,kind,crate::NativeExpressionPayload::BuiltinOperation(addressof));
        let mut child=node(raw_expr(2),crate::TypeId(1),"0.0");
        child.data.constant_integer=None;
        child.data.symbol_id=Some(crate::SymbolId(7));
        let result=lower_one(il.clone(),node(kind,crate::TypeId(4),"0"),vec![child]).unwrap();
        assert!(matches!(&result,Expr::Normalize(_,inner) if
            matches!(inner.as_ref(),Expr::AddressGlobal(crate::SymbolId(7)))));

        for raw in [raw_builtin(2),0u32] {
            let mut bad=base_il();
            variant(&mut bad,kind,crate::NativeExpressionPayload::BuiltinOperation(raw));
            assert!(lower_one(bad,node(kind,crate::TypeId(4),"0"),
                vec![constant(1,crate::TypeId(1))]).is_err());
        }
        let mut bad=base_il();
        variant(&mut bad,kind,crate::NativeExpressionPayload::BuiltinOperation(addressof));
        assert!(lower_one(bad,node(kind,crate::TypeId(4),"0"),
            vec![constant(1,crate::TypeId(1)),constant(2,crate::TypeId(1))]).is_err());
    }

    #[test]
    fn retained_gnu_block_requires_unique_terminal_result_and_safe_lifetimes() {
        let make_il=|| {
            let mut il=base_il();
            il.symbols.push(crate::Symbol{id:crate::SymbolId(1),kind:1,name:"f".into()});
            il
        };
        let result_expr=ExpressionNode{
            data:{
                let mut d=data("0",raw_expr(1),crate::TypeId(1));
                d.statement_path="0.block.0".into();
                d.constant_integer=Some(11);
                d
            },
            parent:None,operands:vec![],statement:crate::graph::StatementId(1),
        };
        let make_graph=|| {
            let mut graph=Graph::default();
            graph.statements.extend([
                crate::graph::StatementNode{
                    data:crate::Statement{function:"f".into(),path:"0".into(),
                        parent:None,kind:raw_stmt(2)},
                    parent:None,children:vec![crate::graph::StatementId(1)],
                    expression:None,
                },
                crate::graph::StatementNode{
                    data:crate::Statement{function:"f".into(),path:"0.block.0".into(),
                        parent:Some("0".into()),kind:raw_stmt(12)},
                    parent:Some(crate::graph::StatementId(0)),children:vec![],
                    expression:Some(ExpressionId(0)),
                },
            ]);
            graph.expressions.push(result_expr.clone());
            graph
        };
        let il=make_il();
        let graph=make_graph();
        let calls=HashMap::new();
        let catalog=LoweringCatalog::new(&il,&calls);
        let params=SymbolSlots::new(Vec::<crate::SymbolId>::new(),|s|*s);
        let locals=SymbolSlots::new(Vec::<&crate::LocalVariable>::new(),|v|v.symbol);
        let expr=lower_gnu_block(&graph,crate::graph::StatementId(0),
            crate::TypeId(1),&params,&locals,&il,&catalog).unwrap();
        assert!(matches!(&expr,Expr::CfgBlock(block) if block.inner.statements.is_empty()));

        let mut empty=make_graph();
        empty.statements[0].children.clear();
        assert!(lower_gnu_block(&empty,crate::graph::StatementId(0),
            crate::TypeId(1),&params,&locals,&il,&catalog).is_err());

        let mut duplicate=make_graph();
        let mut second=duplicate.statements[1].clone();
        second.data.path="0.block.1".into();
        duplicate.statements.push(second);
        duplicate.statements[0].children.push(crate::graph::StatementId(2));
        assert!(lower_gnu_block(&duplicate,crate::graph::StatementId(0),
            crate::TypeId(1),&params,&locals,&il,&catalog).is_err());

        assert!(lower_gnu_block(&graph,crate::graph::StatementId(0),
            crate::TypeId(2),&params,&locals,&il,&catalog).is_err());

        let mut lifetime=il.clone();
        lifetime.native_dynamic_init_identities.push(crate::NativeDynamicInitIdentity{
            routine:crate::SymbolId(1),context:1,position:0,
            path:Some("0.block.0".into()),destruction_region:None,id:1,
            kind:3,flags:8,lifetime:None,expression_lifetime:None,has_variable:false,
        });
        let catalog=LoweringCatalog::new(&lifetime,&calls);
        assert!(lower_gnu_block(&graph,crate::graph::StatementId(0),
            crate::TypeId(1),&params,&locals,&lifetime,&catalog).is_err());

        let mut cleanup=base_il();
        cleanup.local_variables.push(crate::LocalVariable{
            routine:crate::SymbolId(1),scope:0,symbol:crate::SymbolId(9),
            ty:crate::TypeId(1),storage_class:3,compiler_generated:false,
            static_storage:false,structured_binding:false,handler_parameter:false,
            cleanup:Some(crate::SymbolId(2)),
        });
        assert!(cfg_local_type(&cleanup,&cleanup.local_variables[0]).is_err());
    }

    #[test]
    fn retained_offsetof_lowers_exact_field_and_subscript_offsets() {
        let record=crate::TypeId(20);
        let mut il=offsetof_il();
        offsetof_variants(&mut il, raw_builtin(2), raw_expr(10), Some(record));
        let value=lower_offsetof_nodes(&il,static_field_nodes(),no_params()).unwrap();
        assert_eq!(constant_value(&value),Some(4));

        let index=expr_node("0.1.1",raw_expr(1),crate::TypeId(2),
            None,Some(2),None,vec![]);
        let value=lower_offsetof_nodes(&il,subscript_nodes(index),no_params()).unwrap();
        assert_eq!(constant_value(&value),Some(12));

        let mut dynamic=il.clone();
        dynamic.function_parameters.push(crate::FunctionParameter{
            routine:crate::SymbolId(1),position:Some(0),
            symbol:crate::SymbolId(42),ty:crate::TypeId(2),
            implicit_this:false,compiler_generated:false,
        });
        let index=expr_node("0.1.1",raw_expr(2),crate::TypeId(2),
            None,None,Some(crate::SymbolId(42)),vec![]);
        let params=SymbolSlots::new(vec![crate::SymbolId(42)],|s|*s);
        let value=lower_offsetof_nodes(&dynamic,subscript_nodes(index),params).unwrap();
        assert_eq!(value,Expr::Normalize(
            CAbiInt{bits:64,signed:false,is_bool:false},
            Box::new(Expr::Add(
                Box::new(Expr::Mul(
                    Box::new(Expr::Normalize(
                        CAbiInt{bits:32,signed:true,is_bool:false},
                        Box::new(Expr::Local(0)),
                    )),
                    Box::new(Expr::Constant(4)),
                )),
                Box::new(Expr::Constant(4)),
            )),
        ));
    }

    #[test]
    fn retained_offsetof_rejects_malformed_metadata_and_operands() {
        let record=crate::TypeId(20);
        let build_variants=|| {
            let mut il=offsetof_il();
            offsetof_variants(&mut il, raw_builtin(2), raw_expr(10), Some(record));
            il
        };
        let mut il=build_variants();
        let mut nodes=static_field_nodes();
        nodes[0].operands.pop();
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        il.native_expression_variants.retain(|variant|
            variant.path!="0.0");
        assert!(lower_offsetof_nodes(&il,static_field_nodes(),no_params()).is_err());

        il=build_variants();
        il.native_expression_variants.iter_mut()
            .find(|variant| variant.path=="0.0").unwrap().payload=
            crate::NativeExpressionPayload::TypeOperand(None);
        assert!(lower_offsetof_nodes(&il,static_field_nodes(),no_params()).is_err());

        il=offsetof_il();
        offsetof_variants(&mut il, raw_builtin(2), raw_expr(10), Some(crate::TypeId(2)));
        assert!(lower_offsetof_nodes(&il,static_field_nodes(),no_params()).is_err());

        il=offsetof_il();
        offsetof_variants(&mut il, raw_builtin(0), raw_expr(10), Some(record));
        assert!(lower_offsetof_nodes(&il,static_field_nodes(),no_params()).is_err());

        il=build_variants();
        nodes=static_field_nodes();
        nodes[5].data.constant_integer=Some(8);
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        nodes=static_field_nodes();
        nodes[5].data.type_id=Some(crate::TypeId(4));
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        nodes=static_field_nodes();
        nodes[5]=expr_node("0.1.0.0",raw_expr(2),crate::TypeId(22),
            None,None,Some(crate::SymbolId(42)),vec![]);
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        nodes=static_field_nodes();
        nodes[4].data.symbol_id=Some(crate::SymbolId(999));
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        il.record_fields[1].ty=crate::TypeId(2);
        il.record_fields[1].bit_width=1;
        assert!(lower_offsetof_nodes(&il,static_field_nodes(),no_params()).is_err());

        il=build_variants();
        nodes=static_field_nodes();
        nodes[2]=expr_node("0.1",raw_expr(2),crate::TypeId(2),None,None,
            Some(crate::SymbolId(42)),vec![]);
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());

        il=build_variants();
        let bad_index=expr_node("0.1.1",raw_expr(1),crate::TypeId(4),
            None,Some(0),None,vec![]);
        assert!(lower_offsetof_nodes(&il,subscript_nodes(bad_index),no_params()).is_err());

        il=offsetof_il();
        offsetof_variants(&mut il, raw_builtin(2), raw_expr(10), Some(record));
        let mut nodes=static_field_nodes();
        nodes[2].operands.push(ExpressionId(4));
        assert!(lower_offsetof_nodes(&il,nodes,no_params()).is_err());
    }
}

#[cfg(test)]
mod audit_retained_empty_statement_tests {
    use super::*;

    fn raw_stmt(semantic_id:u32)->u32 {
        (0..4096).find(|&kind| semantic(1,kind)==semantic_id)
            .expect("native statement kind")
    }
    fn raw_expr(semantic_id:u32)->u32 {
        (0..4096).find(|&kind| semantic(2,kind)==semantic_id)
            .expect("native expression kind")
    }
    fn expression_node(kind:u32,operands:Vec<ExpressionId>)->crate::graph::ExpressionNode {
        crate::graph::ExpressionNode{
            data:crate::Expression{function:"f".into(),statement_path:"0".into(),
                path:"0".into(),parent:None,kind,operator:None,type_kind:None,
                reference:None,type_size:None,type_alignment:None,constant_kind:None,
                constant_integer:None,related_type_role:None,related_type_kind:None,
                type_id:None,symbol_id:None},
            parent:None,operands,statement:crate::graph::StatementId(0),
        }
    }
    fn empty_graph(children:Vec<crate::graph::StatementId>,
                   expression:Option<ExpressionId>)->Graph {
        let mut graph=Graph::default();
        graph.statements.push(crate::graph::StatementNode{
            data:crate::Statement{function:"f".into(),path:"0".into(),parent:None,
                kind:raw_stmt(22)},
            parent:None,children,expression,
        });
        graph
    }
    fn lower_root(graph:&Graph,il:&Il)->Result<Vec<Stmt>,CodegenError> {
        let calls=HashMap::new();
        let catalog=LoweringCatalog::new(il,&calls);
        let params=SymbolSlots::new(Vec::<crate::SymbolId>::new(),|s|*s);
        let locals=SymbolSlots::new(Vec::<&crate::LocalVariable>::new(),|v|v.symbol);
        lower(graph,crate::graph::StatementId(0),&params,&locals,il,&catalog)
    }

    #[test]
    fn retained_empty_statement_is_noop_only_when_truly_empty() {
        let il=Il::default();
        assert!(lower_root(&empty_graph(vec![],None),&il)
            .expect("verified empty statement").is_empty());

        let mut expression=empty_graph(vec![],Some(ExpressionId(0)));
        expression.expressions.push(expression_node(raw_expr(1),vec![]));
        let error=lower_root(&expression,&il).expect_err("expression must reject");
        assert!(format!("{error:?}").contains("empty statement"),
            "unexpected expression diagnostic: {error:?}");

        let children=empty_graph(vec![crate::graph::StatementId(0)],None);
        let error=lower_root(&children,&il).expect_err("nested statement must reject");
        assert!(format!("{error:?}").contains("empty statement"),
            "unexpected children diagnostic: {error:?}");

        // An expression statement with a missing operand must not be
        // projected to the empty-statement no-op either.
        let mut malformed_expression=Graph::default();
        malformed_expression.statements.push(crate::graph::StatementNode{
            data:crate::Statement{function:"f".into(),path:"0".into(),parent:None,
                kind:raw_stmt(6)},
            parent:None,children:vec![],expression:Some(ExpressionId(0)),
        });
        malformed_expression.expressions.push(
            expression_node(raw_expr(3),vec![]));
        assert!(lower_root(&malformed_expression,&il).is_err(),
            "expression with missing operands must not become empty");

        let mut unknown=empty_graph(vec![],None);
        unknown.statements[0].data.kind=255;
        assert_eq!(semantic(1,255),0);
        let error=lower_root(&unknown,&il).expect_err("unknown kind must reject");
        assert!(format!("{error:?}").contains("unsupported EDG statement"),
            "unexpected unknown-kind diagnostic: {error:?}");
    }

    #[test]
    fn retained_empty_statement_keeps_adjacent_label_target() {
        let mut il=Il::default();
        il.symbols.push(crate::Symbol{
            id:crate::SymbolId(4),kind:4,name:"done".into(),
        });
        for (path,parent,kind) in [
            ("0",None,raw_stmt(2)),
            ("0.block.0",Some("0"),raw_stmt(11)),
            ("0.block.1",Some("0"),raw_stmt(22)),
        ] {
            il.statements.push(crate::Statement{
                function:"f".into(),path:path.into(),
                parent:parent.map(str::to_owned),kind,
            });
        }
        il.statement_labels.push(crate::StatementLabel{
            function:"f".into(),statement_path:"0.block.0".into(),
            label:crate::SymbolId(4),definition:true,
        });
        let graph=Graph::from_il(&il).expect("valid label and empty sibling");
        assert_eq!(graph.label_target(crate::SymbolId(4)),
            Some(crate::graph::StatementId(1)));
        let lowered=lower_root(&graph,&il).expect("label and empty lower");
        assert_eq!(lowered.len(),1);
        assert!(matches!(lowered[0],Stmt::Label(label)
            if label==crate::SymbolId(4)),
            "label target must survive the retained empty statement");
    }
}

#[cfg(test)]
mod audit_retained_expression_oracle_tests {
    use std::process::Command;

    #[test]
    fn gcc_execution_oracle_covers_retained_expressions_and_gnu_blocks() {
        let dir=std::env::temp_dir().join(format!(
            "edg-retained-expressions-{}-{:?}",
            std::process::id(),std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("retained.c");
        std::fs::write(&source,r#"
extern long side(void);
long choose_side(long x){ return __builtin_choose_expr(1, x+10, side()); }
long choose_false(long x){ return __builtin_choose_expr(0, side(), x+20); }
long choose_lvalue(long x){ long y=0; __builtin_choose_expr(1, y, x)=7; return y; }
long se_branch(long x){
  return ({ long y=x; if (y>3) y+=2; else y-=1; while (y<10) y++; y; });
}
long se_loop(long x){
  return ({ long i=0,s=0; for(i=0;i<x;i++){
    if(i==2) continue; if(i==5) break; s+=i; } s; });
}
long se_goto(long x){ return ({ long y=x; if(y) goto done; y=7; done: y; }); }
long se_switch(long x){
  return ({ long r=0; switch(x){ case 1: r=10; break; case 2: r=20; break;
    default: r=30; } r; });
}
long se_return(long x){ return ({ if(x) return 3; x+1; }); }
struct S { long a; long b; };
long cl_struct(void){ struct S *p=&(struct S){3,4}; return p->a+p->b; }
long cl_arr(long x){ return ((long[]){x, x+1})[1]; }
long gen(long x){ return _Generic(x, long: x+1, default: side()); }
long sizes(long x){ return sizeof(x)+sizeof(int)+__alignof__(long)+_Alignof(short); }
"#).unwrap();
        let compiled=crate::compile(&[
            "edgcpfe","--gcc","--c11","--no_strict_gnu",
            "--gnu_version","150300",source.to_str().unwrap(),
        ]).expect("EDG snapshot for retained C expressions");
        assert_eq!(compiled.status,0);
        let object=crate::codegen::emit_edg_object(&compiled.il)
            .expect("retained C expressions must lower through Cranelift CFG");
        let object_path=dir.join("retained.o");
        let driver=dir.join("driver.c");
        let executable=dir.join("retained-test");
        std::fs::write(&object_path,&object).unwrap();
        std::fs::write(&driver,r#"
#include <stdlib.h>
extern long side(void);
long side(void){ abort(); }
long choose_side(long); long choose_false(long); long choose_lvalue(long);
long se_branch(long); long se_loop(long); long se_goto(long);
long se_switch(long); long se_return(long); long cl_struct(void);
long cl_arr(long); long gen(long); long sizes(long);
int main(void){
  if(choose_side(1)!=11) abort();
  if(choose_false(1)!=21) abort();
  if(choose_lvalue(99)!=7) abort();
  if(se_branch(1)!=10 || se_branch(5)!=10 || se_branch(100)!=102) abort();
  if(se_loop(10)!=8 || se_loop(3)!=1) abort();
  if(se_goto(0)!=7 || se_goto(2)!=2) abort();
  if(se_switch(1)!=10 || se_switch(2)!=20 || se_switch(3)!=30) abort();
  if(se_return(0)!=1 || se_return(5)!=3) abort();
  if(cl_struct()!=7 || cl_arr(7)!=8) abort();
  if(gen(7)!=8) abort();
  if(sizes(0)!=22) abort();
  return 0;
}
"#).unwrap();
        let cc=Command::new("gcc").arg("-std=c11").arg(&object_path)
            .arg(&driver).arg("-o").arg(&executable).output().unwrap();
        assert!(cc.status.success(),"GCC link failed: {}",
            String::from_utf8_lossy(&cc.stderr));
        let run=Command::new(&executable).output().unwrap();
        assert!(run.status.success(),"retained expression oracle failed");
        let _=std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_initializer_statement_expression_is_admitted() {
        let dir=std::env::temp_dir().join(format!(
            "edg-owned-statement-expression-{}-{:?}",
            std::process::id(),std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("owned.c");
        std::fs::write(&source,
            "long f(long x){ long y = ({ x + 1; }); return y; }\n").unwrap();
        let result=crate::compile(&[
            "edgcpfe","--gcc","--c11","--no_strict_gnu",
            "--gnu_version","150300",source.to_str().unwrap(),
        ]).expect("source-owned supplemental block must be admitted");
        assert!(!result.il.native_supplemental_block_nodes.is_empty());
        let object=crate::codegen::emit_edg_object(&result.il)
            .expect("source-owned supplemental initializer must lower");
        assert_eq!(&object[..4],b"\x7fELF");
        let _=std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gcc_execution_oracle_covers_lowered_offsetof_forms() {
        let dir=std::env::temp_dir().join(format!(
            "edg-offsetof-oracle-{}-{:?}",
            std::process::id(),std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("offsetof.c");
        std::fs::write(&source,r#"
struct OfArr { long x; long arr[4]; };
struct OfInner { int a; int b; };
struct OfOuter { char pad; struct OfInner in; };
long of_static(void) { return (long)__builtin_offsetof(struct OfArr, arr); }
long of_index(int i) { return (long)__builtin_offsetof(struct OfArr, arr[i]); }
long of_nested(void) { return (long)__builtin_offsetof(struct OfOuter, in.b); }
"#).unwrap();
        let driver=dir.join("driver.c");
        std::fs::write(&driver,r#"
#include <stdio.h>
extern long of_static(void);
extern long of_index(int);
extern long of_nested(void);
int main(void) {
    printf("static=%ld\n", of_static());
    for (int i = 0; i < 4; i++) printf("index[%d]=%ld\n", i, of_index(i));
    printf("nested=%ld\n", of_nested());
    return 0;
}
"#).unwrap();
        let compiled=crate::compile(&[
            "edgcpfe","--gcc","--c11","--no_strict_gnu",
            "--gnu_version","150300",source.to_str().unwrap(),
        ]).expect("EDG snapshot for offsetof");
        assert_eq!(compiled.status,0);
        let object=crate::codegen::emit_edg_object(&compiled.il)
            .expect("offsetof must lower through reference CFG");
        let object_path=dir.join("offsetof.o");
        std::fs::write(&object_path,object).unwrap();
        let gcc_program=dir.join("gcc_offsetof");
        let edg_program=dir.join("edg_offsetof");
        let baseline_build=Command::new("gcc")
            .args(["-std=gnu11","-O2"]).arg(&source).arg(&driver)
            .arg("-o").arg(&gcc_program).output().unwrap();
        assert!(baseline_build.status.success(),
            "GCC baseline build failed: {}",
            String::from_utf8_lossy(&baseline_build.stderr));
        let edg_build=Command::new("gcc")
            .args(["-std=gnu11","-O2"]).arg(&object_path).arg(&driver)
            .arg("-o").arg(&edg_program).output().unwrap();
        assert!(edg_build.status.success(),
            "EDG/GCC link failed: {}",
            String::from_utf8_lossy(&edg_build.stderr));
        let baseline=Command::new(&gcc_program).output().unwrap();
        assert!(baseline.status.success());
        let generated=Command::new(&edg_program).output().unwrap();
        assert!(generated.status.success());
        assert!(!baseline.stdout.is_empty());
        assert_eq!(baseline.stdout,generated.stdout,
            "offsetof GCC differential mismatch");
        let _=std::fs::remove_dir_all(&dir);
    }
}
