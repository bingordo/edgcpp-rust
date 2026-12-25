//! M14: first checked SysV x86-64 scalar floating-point ABI slice.
//!
//! This independent reference path does not reinterpret floating values as
//! C integer machine pieces. F32/F64 use real Cranelift FP types, so SysV
//! assigns them to XMM registers (or overflow stack slots) in C ABI order.
//! The eventual full EDG adapter must share a typed scalar passing plan with
//! the integer CFG; do not weaken the older integer ABI checks in the meantime.
/// Check Cranelift variable index representability and nonempty function bodies.
fn checked_fp_function_resources(
    parameters: usize, locals: usize, statements: usize,
) -> Result<(), CodegenError> {
    if u32::try_from(parameters).is_err() || u32::try_from(locals).is_err() {
        return Err(reject("invalid FP function variable count"));
    }
    if statements == 0 {
        return Err(reject("FP function body is empty"));
    }
    Ok(())
}

use super::*;
use cranelift_codegen::ir::{condcodes::FloatCC,immediates::{Ieee32,Ieee64},Block,FuncRef,Value};
use std::collections::HashMap;
use cranelift_codegen::ir::{GlobalValue,MemFlags};
type FpGlobalRefs=HashMap<crate::SymbolId,(GlobalValue,FloatType)>;
#[derive(Debug,Clone,PartialEq,Eq)]
struct FpScalarGlobal {
    symbol:crate::SymbolId,
    name:String,
    ty:FloatType,
    linkage:Linkage,
    tls:bool,
    initializer:Option<Vec<u8>>,
}
use cranelift_frontend::Variable;

#[derive(Debug,Clone,Copy,PartialEq,Eq,Hash)]
pub enum FloatType { F32,F64 }
impl FloatType {
    fn machine(self)->cranelift_codegen::ir::Type {
        match self {Self::F32=>types::F32,Self::F64=>types::F64}
    }
}
/// Native scalar argument ABI classes; GPR and SSE registers are allocated
/// independently by Cranelift's x86-64 SysV call-convention lowering.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Hash)]
pub enum ScalarType {
    Float(FloatType),
    /// Only an automatic source-local whose address was actually taken.
    /// Its SSA variable contains a native stack address, never FP bits.
    StackFloat(FloatType),
    Int { bits:u8,signed:bool },
    /// An EDG-verified pointer to a prototyped nonvariadic C function.
    /// Its canonical native identity prevents casting ordinary data pointers.
    FunctionPointer(crate::TypeId),
    /// A source-verified unqualified pointer to standard C float/double.
    /// Its source pointee and native x86-64 layout are checked before use.
    DataPointer(FloatType),
}
impl ScalarType {
    fn machine(self)->cranelift_codegen::ir::Type {
        match self {
            Self::Float(t)=>t.machine(),
            Self::Int {bits:32,..}=>types::I32,
            Self::Int {bits:64,..}=>types::I64,
            Self::FunctionPointer(_)|Self::DataPointer(_)|
            Self::StackFloat(_)=>types::I64,
            _=>unreachable!("integer width was checked at source boundary"),
        }
    }
}
#[derive(Debug,Clone,PartialEq,Eq)]
struct ScalarFloatBody {
    name:String,
    parameters:Vec<ScalarType>,
    result:ScalarType,
    locals:Vec<ScalarType>,
    statements:Vec<FloatStmt>,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum PointerSource {
    Parameter(usize),
    Local(usize),
    /// Native &x for a checked, stack-backed FP local. Never a computed
    /// address, parameter address, or escaping pointer.
    AddressedLocal(usize),
    /// Native source-owned address of a checked file-scope, TLS, or
    /// function-local static F32/F64 object. The symbol is the native
    /// storage identity; no name-based or integer-derived address exists.
    AddressedGlobal {symbol:crate::SymbolId, ty:FloatType},
}
/// Signed/unsigned native integer source allowed as an FP pointer index.
/// Only direct INTEGER formals and exact EDG constants are authorized.
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FpIndex {
    Parameter {parameter:usize,ty:ScalarType},
    /// A definitely initialized, checked I32/I64 C automatic SSA index.
    Local {local:usize,ty:ScalarType},
    Constant {bits:u64,ty:ScalarType},
}
/// Checked scalar FP storage target of a compound or increment update.
/// Direct locals/globals and indirect pointer/indexed destinations are
/// resolved through native EDG symbol and expression provenance only.
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FloatPlace {
    Local(usize),
    Global(crate::SymbolId),
    Pointer(PointerSource),
    Indexed {pointer:PointerSource, index:FpIndex},
}
/// Side-effect-free, exact native INTEGER values allowed for automatic
/// 32/64-bit SSA locals, not general C integer expression trees.
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FpIntegerSource {
    Parameter(usize),
    Local(usize),
    Constant {bits:u64,ty:ScalarType},
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum ScalarCallArg {
    Float(FloatExpr),
    /// A native EDG direct INTEGER formal passed to the same scalar class.
    IntegerParameter(usize),
    /// Source-checked initialized INTEGER automatic SSA local.
    IntegerLocal(usize),
    /// A literal whose exact C integer width, signedness and bits were
    /// checked against the native EDG expression and callee prototype.
    IntegerConstant { bits:u64, ty:ScalarType },
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FloatExpr {
    Parameter(usize),
    /// Exact EDG integer formal converted to FP by a native cast node.
    /// Never reinterpret GPR argument bits as an XMM value.
    IntegerParameterCast {parameter:usize,to:FloatType},
    /// A native EDG integer constant converted numerically to float/double.
    /// Bits retain the full U64 range even though EDG's wire carrier is i64.
    IntegerConstantCast {bits:u64,source:ScalarType,to:FloatType},
    /// Numeric conversion from an initialized source-checked C INTEGER
    /// automatic SSA local. Signedness comes from the native local type.
    IntegerLocalCast {local:usize,to:FloatType},
    /// An EDG-verified direct call to a definition in this compilation unit.
    /// Indirect and external calls require a separate declaration contract.
    Call {
        callee:String,
        parameters:Vec<ScalarType>,
        return_type:FloatType,
        arguments:Vec<ScalarCallArg>,
    },
    /// A source-verified named C declaration with no definition in the
    /// current module. Emit a typed ELF undefined symbol for the linker.
    /// Public FP-only reference entry points must reject this variant.
    CallExternal {
        callee:String,
        parameters:Vec<ScalarType>,
        return_type:FloatType,
        arguments:Vec<ScalarCallArg>,
    },
    /// Direct use of a function-pointer *formal*, never a guessed memory
    /// address or an unchecked C cast. The native pointee prototype is
    /// validated during EDG lowering.
    CallIndirect {
        pointer:PointerSource,
        pointer_type:crate::TypeId,
        parameters:Vec<ScalarType>,
        return_type:FloatType,
        arguments:Vec<ScalarCallArg>,
    },
    Local(usize),
    /// A source-verified, ordinary external C F32/F64 global load. Memory
    /// effects are never folded into an SSA register or constant.
    ExternalGlobal {symbol:crate::SymbolId,ty:FloatType},
    /// Real ordinary memory access through a source-verified FP pointer formal.
    /// This is NOT an SSA alias or a guessed address.
    LoadPointerParameter {parameter:usize,ty:FloatType},
    /// A local scalar pointer copied only from another checked FP data pointer.
    /// Reads use real memory, and the local's pointer SSA value is defined
    /// only along reachable CFG paths.
    LoadPointerLocal {local:usize,ty:FloatType},
    /// Native C p[i] (or i[p]) through a verified FP pointer and a direct
    /// signed/unsigned I32/I64 index. Emit real memory, never an SSA alias.
    LoadIndexed {pointer:PointerSource,index:FpIndex,ty:FloatType},
    /// C `lvalue op= value` (or ++/--). The lvalue address is formed once,
    /// the old value is loaded through ordinary memory/SSA state, the RHS is
    /// evaluated once, and a converted typed store is emitted. Returns the
    /// new value converted to `ty`.
    CompoundStore {
        place:FloatPlace,
        ty:FloatType,
        op:super::CCompoundOp,
        value:Box<Self>,
    },
    /// C prefix/postfix ++/-- on checked scalar FP storage. Returns the old
    /// value for postfix and the updated value for prefix.
    UpdateStore {
        place:FloatPlace,
        ty:FloatType,
        delta:i8,
        postfix:bool,
    },
    Constant32(u32),
    Constant64(u64),
    Neg(Box<Self>),
    Add(Box<Self>,Box<Self>),
    Sub(Box<Self>,Box<Self>),
    Mul(Box<Self>,Box<Self>),
    Div(Box<Self>,Box<Self>),
    /// EDG-verified C conditional-value expression. Evaluate exactly one
    /// arm; a block-parameter SSA merge preserves signed zero and NaN bits.
    Conditional {
        condition:Box<FloatCondition>,
        yes:Box<Self>,
        no:Box<Self>,
    },
    /// The conversion is explicit and checked against its source type.
    Convert(FloatType,Box<Self>),
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct FloatFunction {
    pub name:String,
    pub parameters:Vec<FloatType>,
    pub result:FloatType,
    pub expression:FloatExpr,
}
/// C comparison truth tables: all except Ne are ordered. Ne also matches NaN.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum FloatPredicate { Eq,Ne,Lt,Le,Gt,Ge }
impl FloatPredicate {
    fn cranelift(self)->FloatCC {
        match self {
            Self::Eq=>FloatCC::Equal,
            Self::Ne=>FloatCC::NotEqual,
            Self::Lt=>FloatCC::LessThan,
            Self::Le=>FloatCC::LessThanOrEqual,
            Self::Gt=>FloatCC::GreaterThan,
            Self::Ge=>FloatCC::GreaterThanOrEqual,
        }
    }
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct FloatCondition {
    pub op:FloatPredicate,
    pub left:FloatExpr,
    pub right:FloatExpr,
}
/// Checked FP SSA statements. The same path-sensitive flow checker validates
/// straight-line assignments, branches, and loop-carried scalar SSA values.
/// Source expressions are restricted to checked, side-effect-free FP arithmetic.
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FloatStmt {
    Assign(usize,FloatExpr),
    /// Exact same-class I32/I64 SSA copy from formal, initialized local or
    /// bit-image constant. No arithmetic or implicit promotion is inferred.
    AssignInteger {local:usize,source:FpIntegerSource},
    /// Real source-verified ordinary F32/F64 data store (not SSA).
    StoreGlobal {symbol:crate::SymbolId,ty:FloatType,value:FloatExpr},
    /// A checked unqualified *p=FP-value store to memory, never an SSA write.
    StorePointerParameter {parameter:usize,ty:FloatType,value:FloatExpr},
    /// Ordinary source-verified write through a nonescaping pointer SSA local.
    StorePointerLocal {local:usize,ty:FloatType,value:FloatExpr},
    /// Native C p[i]=value with source-checked pointee, index and memory.
    StoreIndexed {
        pointer:PointerSource,index:FpIndex,ty:FloatType,value:FloatExpr,
    },
    /// Copy a checked data pointer formal/local into an automatic pointer SSA
    /// local, never create a pointer from integers, addresses or casts.
    AssignDataPointer {local:usize,ty:FloatType,source:PointerSource},
    /// A nonescaping, native EDG-verified callable pointer value in a
    /// typed automatic local. Definite assignment is tracked across CFG.
    AssignPointer {
        local:usize,
        pointer_type:crate::TypeId,
        source:PointerSource,
    },
    /// A source expression statement whose value is discarded. Only checked
    /// side-effectful forms (compound/update storage or calls) are lowered.
    Eval(FloatExpr),
    Return(FloatExpr),
    /// EDG-verified conversion of an FP expression to a native C INTEGER
    /// return class. Out-of-range/NaN are undefined in C and not normalized.
    ReturnInteger(FloatExpr,ScalarType),
    /// A verified direct return of a typed INTEGER-valued function-pointer
    /// call. Unlike FP-to-int conversion this preserves the callee's native
    /// INTEGER return register and exact 32/64-bit width/signature.
    ReturnIndirectInteger {
        pointer:PointerSource,
        pointer_type:crate::TypeId,
        parameters:Vec<ScalarType>,
        return_type:ScalarType,
        arguments:Vec<ScalarCallArg>,
    },
    IfReturn(FloatCondition,FloatExpr,FloatExpr),
    /// Straight-line conditional updates joined before a later return.
    /// Either arm may be empty; at least one must update a local.
    IfAssign(FloatCondition,Vec<(usize,FloatExpr)>,Vec<(usize,FloatExpr)>),
    /// General structured branch, including loop transfers and early returns.
    IfBlock(FloatCondition,Vec<FloatStmt>,Vec<FloatStmt>),
    While(FloatCondition,Vec<FloatStmt>),
    For {
        init:Vec<FloatStmt>,
        condition:Option<FloatCondition>,
        increment:Vec<FloatStmt>,
        body:Vec<FloatStmt>,
    },
    DoWhile(Vec<FloatStmt>,FloatCondition),
    Break,
    Continue,
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct FloatBodyFunction {
    pub name:String,
    pub parameters:Vec<FloatType>,
    pub result:FloatType,
    pub locals:Vec<FloatType>,
    pub statements:Vec<FloatStmt>,
}
fn reject(message:impl Into<String>)->CodegenError {
    CodegenError::InvalidFunction(message.into())
}
/// Resolve exact pointer ABI identity. A local is a register-sized,
/// nonescaping C automatic scalar and cannot be used until initialized.
fn pointer_source_type(
    src:PointerSource,params:&[ScalarType],locals:&[ScalarType],
)->Result<crate::TypeId,CodegenError> {
    match src {
        PointerSource::Parameter(n)=>match params.get(n) {
            Some(ScalarType::FunctionPointer(ty))=>Ok(*ty),
            _=>Err(reject("call target is not a checked pointer formal")),
        },
        PointerSource::Local(n)=>match locals.get(n) {
            Some(ScalarType::FunctionPointer(ty))=>Ok(*ty),
            _=>Err(reject("call target is not a checked pointer local")),
        },
        PointerSource::AddressedLocal(_)|
        PointerSource::AddressedGlobal {..}=>
            Err(reject("address of FP object is not a C callable pointer")),
    }
}
fn data_pointer_source_type(
    src:PointerSource,params:&[ScalarType],locals:&[ScalarType],
)->Result<FloatType,CodegenError> {
    match src {
        PointerSource::Parameter(n)=>match params.get(n) {
            Some(ScalarType::DataPointer(t))=>Ok(*t),
            _=>Err(reject("FP data pointer is not an exact typed formal")),
        },
        PointerSource::Local(n)=>match locals.get(n) {
            Some(ScalarType::DataPointer(t))=>Ok(*t),
            _=>Err(reject("FP data pointer is not an exact typed automatic local")),
        },
        PointerSource::AddressedLocal(n)=>match locals.get(n) {
            Some(ScalarType::StackFloat(t))=>Ok(*t),
            _=>Err(reject("address-of FP local has no checked stack object")),
        },
        PointerSource::AddressedGlobal {ty,..}=>Ok(ty),
    }
}
fn checked_fp_index(
    index:&FpIndex,params:&[ScalarType],locals:&[ScalarType],
)->Result<ScalarType,CodegenError> {
    match index {
        FpIndex::Parameter {parameter,ty}=>{
            if !matches!(ty,ScalarType::Int {bits:32|64,..}) ||
                params.get(*parameter)!=Some(ty) {
                return Err(reject("FP subscript index is not an exact 32/64-bit INTEGER formal"));
            }
            Ok(*ty)
        }
        FpIndex::Local {local,ty}=>{
            if !matches!(ty,ScalarType::Int {bits:32|64,..}) ||
                locals.get(*local)!=Some(ty) {
                return Err(reject("FP subscript index is not an exact I32/I64 automatic local"));
            }
            Ok(*ty)
        }
        FpIndex::Constant {bits,ty}=>{
            checked_integer_literal(*ty,*bits)?;
            Ok(*ty)
        }
    }
}
/// Real C pointer arithmetic: the source integer's signedness determines
/// I32 extension. I64 arithmetic is modulo at machine level, and C code
/// outside the pointed-to object remains undefined as in GCC.
fn emit_fp_index_address(
    pointer:PointerSource,index:&FpIndex,ty:FloatType,
    fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],
    locals:&[Variable],locals_ty:&[ScalarType],
    global_refs:&FpGlobalRefs,
)->Result<Value,CodegenError> {
    let src=checked_fp_index(index,params_ty,locals_ty)?;
    let base=emit_data_pointer_source(pointer,fb,params,params_ty,locals,locals_ty,ty,global_refs)?;
    let index_value=match index {
        FpIndex::Parameter {parameter,..}=>*params.get(*parameter)
            .ok_or_else(||reject("FP INTEGER index formal has no ABI value"))?,
        FpIndex::Local {local,..}=>fb.use_var(*locals.get(*local)
            .ok_or_else(||reject("FP INTEGER index local has no SSA slot"))?),
        FpIndex::Constant {bits,..}=>emit_integer_literal(fb,src,*bits)?,
    };
    let extended=match src {
        ScalarType::Int {bits:32,signed:true}=>
            fb.ins().sextend(types::I64,index_value),
        ScalarType::Int {bits:32,signed:false}=>
            fb.ins().uextend(types::I64,index_value),
        ScalarType::Int {bits:64,..}=>index_value,
        _=>return Err(reject("FP index is not signed/unsigned I32/I64")),
    };
    let stride=match ty {FloatType::F32=>4,FloatType::F64=>8};
    let offset=fb.ins().imul_imm(extended,stride);
    Ok(fb.ins().iadd(base,offset))
}
fn check_pointer_source_reads(
    src:PointerSource,defined:&[bool],
)->Result<(),CodegenError> {
    match src {
        PointerSource::Parameter(_)|PointerSource::AddressedGlobal {..}=>Ok(()),
        PointerSource::Local(n)|PointerSource::AddressedLocal(n)
            if defined.get(n).copied()==Some(true)=>Ok(()),
        PointerSource::Local(_)|PointerSource::AddressedLocal(_)=>
            Err(reject("pointer source or addressed FP object is uninitialized")),
    }
}
fn emit_data_pointer_source(
    src:PointerSource,fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],locals:&[Variable],
    locals_ty:&[ScalarType],required:FloatType,
    global_refs:&FpGlobalRefs,
)->Result<Value,CodegenError> {
    if data_pointer_source_type(src,params_ty,locals_ty)?!=required {
        return Err(reject("FP pointer SSA source has wrong native pointee"));
    }
    match src {
        PointerSource::Parameter(n)=>params.get(n).copied().ok_or_else(||
            reject("FP data pointer formal has no native ABI value")),
        PointerSource::Local(n)|PointerSource::AddressedLocal(n)=>
            locals.get(n).map(|var|fb.use_var(*var))
                .ok_or_else(||reject("FP data pointer local/addressed object has no slot")),
        PointerSource::AddressedGlobal {symbol,ty}=>{
            if ty!=required {
                return Err(reject("FP addressed global pointer type mismatch"));
            }
            let (data,actual)=*global_refs.get(&symbol).ok_or_else(||
                reject("FP addressed global has no verified data symbol"))?;
            if actual!=required {
                return Err(reject("FP addressed global native type mismatch"));
            }
            Ok(fb.ins().global_value(types::I64,data))
        }
    }
}
fn emit_pointer_source(
    src:PointerSource,fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],locals:&[Variable],
    locals_ty:&[ScalarType],required:crate::TypeId,
)->Result<Value,CodegenError> {
    if pointer_source_type(src,params_ty,locals_ty)?!=required {
        return Err(reject("call pointer source ABI identity mismatch"));
    }
    match src {
        PointerSource::Parameter(n)=>params.get(n).copied().ok_or_else(||
            reject("call pointer formal has no physical ABI value")),
        PointerSource::Local(n)=>locals.get(n).map(|var|fb.use_var(*var))
            .ok_or_else(||reject("call pointer local has no SSA variable")),
        PointerSource::AddressedLocal(_)|
        PointerSource::AddressedGlobal {..}=>
            Err(reject("addressed FP object cannot be a callable target")),
    }
}
/// Common source ABI plan shared by the FP Cranelift reference and the
/// integer CFG. All type identity/provenance checks occur before this step.
fn checked_scalar_passing_plan(
    parameters:&[ScalarType],result:ScalarType,
)->Result<crate::scalar_abi::PassingPlan,CodegenError> {
    use crate::scalar_abi::{ScalarKind as K,Signature};
    let convert=|ty:ScalarType|->Result<K,CodegenError> {
        match ty {
            ScalarType::Float(FloatType::F32)=>Ok(K::Float32),
            ScalarType::Float(FloatType::F64)=>Ok(K::Float64),
            ScalarType::Int {bits:32,signed:true}=>Ok(K::Signed32),
            ScalarType::Int {bits:32,signed:false}=>Ok(K::Unsigned32),
            ScalarType::Int {bits:64,signed:true}=>Ok(K::Signed64),
            ScalarType::Int {bits:64,signed:false}=>Ok(K::Unsigned64),
            ScalarType::FunctionPointer(_)=>Ok(K::CallablePointer),
            ScalarType::DataPointer(_)=>Ok(K::DataPointer),
            _=>Err(reject("scalar ABI requires source-verified native 32/64-bit types")),
        }
    };
    let parameters=parameters.iter().copied()
        .map(convert).collect::<Result<Vec<_>,_>>()?;
    Signature {parameters,result:convert(result)?,
        prototyped:true,variadic:false}.plan_sysv_x86_64()
        .map_err(|err|reject(format!("unsupported source-checked scalar ABI: {err:?}")))
}
/// Accept only exact representable bit images for source-verified C integer
/// literals. Reject forged/truncated 32-bit literals, narrow integers and bool.
fn checked_integer_literal(ty:ScalarType,bits:u64)->Result<(),CodegenError> {
    match ty {
        ScalarType::Int {bits:32,signed:true}
            if bits==(bits as i32 as i64 as u64)=>Ok(()),
        ScalarType::Int {bits:32,signed:false}
            if bits==(bits as u32 as u64)=>Ok(()),
        ScalarType::Int {bits:64,..}=>Ok(()),
        _=>Err(reject("integer literal width, sign or native bit image invalid")),
    }
}
fn emit_integer_literal(
    fb:&mut FunctionBuilder<'_>,ty:ScalarType,bits:u64,
)->Result<Value,CodegenError> {
    checked_integer_literal(ty,bits)?;
    let value=match ty {
        ScalarType::Int {bits:32,..}=>bits as u32 as i32 as i64,
        ScalarType::Int {bits:64,..}=>bits as i64,
        _=>return Err(reject("unsupported integer literal ABI class")),
    };
    Ok(fb.ins().iconst(ty.machine(),value))
}
fn checked_fp_integer_source(
    source:&FpIntegerSource,
    params:&[ScalarType],locals:&[ScalarType],
)->Result<ScalarType,CodegenError> {
    match source {
        FpIntegerSource::Parameter(n)=>match params.get(*n).copied() {
            Some(ty @ ScalarType::Int {bits:32|64,..})=>Ok(ty),
            _=>Err(reject("INTEGER SSA copy source is not a 32/64-bit formal")),
        },
        FpIntegerSource::Local(n)=>match locals.get(*n).copied() {
            Some(ty @ ScalarType::Int {bits:32|64,..})=>Ok(ty),
            _=>Err(reject("INTEGER SSA copy source is not a checked automatic local")),
        },
        FpIntegerSource::Constant {bits,ty}=>{
            checked_integer_literal(*ty,*bits)?;
            Ok(*ty)
        },
    }
}
fn check_fp_integer_source_reads(
    source:&FpIntegerSource,defined:&[bool],
)->Result<(),CodegenError> {
    match source {
        FpIntegerSource::Local(n) if !defined.get(*n).copied().unwrap_or(false)=>
            Err(reject("read of uninitialized INTEGER SSA local")),
        _=>Ok(()),
    }
}
fn emit_fp_integer_source(
    source:&FpIntegerSource,fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],
    locals:&[Variable],locals_ty:&[ScalarType],
)->Result<(Value,ScalarType),CodegenError> {
    let ty=checked_fp_integer_source(source,params_ty,locals_ty)?;
    let value=match source {
        FpIntegerSource::Parameter(n)=>*params.get(*n)
            .ok_or_else(||reject("missing INTEGER source formal ABI value"))?,
        FpIntegerSource::Local(n)=>fb.use_var(*locals.get(*n)
            .ok_or_else(||reject("missing INTEGER source SSA local"))?),
        FpIntegerSource::Constant {bits,..}=>emit_integer_literal(fb,ty,*bits)?,
    };
    Ok((value,ty))
}
fn integer_call_arg_type(
    arg:&ScalarCallArg,params:&[ScalarType],locals:&[ScalarType],
)->Result<ScalarType,CodegenError> {
    let ty=match arg {
        ScalarCallArg::Float(_)=>return Err(reject("expected INTEGER call argument")),
            ScalarCallArg::IntegerParameter(n)=>match params.get(*n) {
                Some(ScalarType::Int {bits:32|64,..})=>params[*n],
                _=>return Err(reject("call INTEGER argument is not a native formal")),
            },
            ScalarCallArg::IntegerLocal(n)=>match locals.get(*n) {
                Some(ScalarType::Int {bits:32|64,..})=>locals[*n],
                _=>return Err(reject("call INTEGER argument is not a checked automatic local")),
            },
            ScalarCallArg::IntegerConstant {bits,ty}=>{
                checked_integer_literal(*ty,*bits)?;
                *ty
            },
    };
    Ok(ty)
}
fn check_scalar_call_args(
    arguments:&[ScalarCallArg],target_types:&[ScalarType],
    params:&[ScalarType],locals:&[ScalarType],
)->Result<(),CodegenError> {
    if arguments.len()!=target_types.len() {
        return Err(reject("scalar call arity invalid"));
    }
    for (arg,target) in arguments.iter().zip(target_types) {
        let source=match arg {
            ScalarCallArg::Float(e)=>ScalarType::Float(expression_type(e,params,locals)?),
            _=>integer_call_arg_type(arg,params,locals)?,
        };
        if source!=*target {
            return Err(reject("scalar call argument type/class mismatch"));
        }
    }
    Ok(())
}
fn check_scalar_call_local_reads(
    arguments:&[ScalarCallArg],defined:&[bool],
)->Result<(),CodegenError> {
    for arg in arguments {
        match arg {
            ScalarCallArg::Float(expr)=>check_local_reads(expr,defined)?,
            ScalarCallArg::IntegerLocal(n) if
                !defined.get(*n).copied().unwrap_or(false)=>
                    return Err(reject("INTEGER call argument local is uninitialized")),
            _=>{},
        }
    }
    Ok(())
}
fn expression_type(
    expr:&FloatExpr,params:&[ScalarType],locals:&[ScalarType],
)->Result<FloatType,CodegenError> {
    use FloatExpr::*;
    enum Task<'a> {
        Visit(&'a FloatExpr),
        Match(&'static str),
        Discard,
        Convert(FloatType),
        Known(FloatType),
        Argument(&'a ScalarCallArg,ScalarType),
        Expect(ScalarType),
    }
    let mut pending=vec![Task::Visit(expr)];
    let mut types=Vec::new();
    while let Some(task)=pending.pop() {
        match task {
            Task::Known(ty)=>types.push(ty),
            Task::Convert(ty)=>{
                types.pop().expect("visited conversion operand");
                types.push(ty);
            }
            Task::Discard=>{types.pop().expect("visited condition operands");}
            Task::Match(message)=>{
                let right=types.pop().expect("visited right operand");
                let left=types.pop().expect("visited left operand");
                if left!=right {return Err(reject(message));}
                types.push(left);
            }
            Task::Expect(target)=>{
                let source=ScalarType::Float(types.pop().expect("visited call argument"));
                if source!=target {return Err(reject("scalar call argument type/class mismatch"));}
            }
            Task::Argument(arg,target)=>match arg {
                ScalarCallArg::Float(e)=>{
                    pending.push(Task::Expect(target));
                    pending.push(Task::Visit(e));
                }
                _=>{
                    if integer_call_arg_type(arg,params,locals)?!=target {
                        return Err(reject("scalar call argument type/class mismatch"));
                    }
                }
            },
            Task::Visit(expr)=>match expr {
                Call {parameters,return_type,arguments,..}|
                CallExternal {parameters,return_type,arguments,..}|
                CallIndirect {parameters,return_type,arguments,..}=>{
                    if let CallIndirect {pointer,pointer_type,..}=expr {
                        if pointer_source_type(*pointer,params,locals)?!=*pointer_type {
                            return Err(reject("FP indirect call requires exact native callable type"));
                        }
                    }
                    checked_scalar_passing_plan(parameters,ScalarType::Float(*return_type))?;
                    if arguments.len()!=parameters.len() {
                        return Err(reject("scalar call arity invalid"));
                    }
                    pending.push(Task::Known(*return_type));
                    for (arg,target) in arguments.iter().zip(parameters).rev() {
                        pending.push(Task::Argument(arg,*target));
                    }
                }
                Neg(e)=>pending.push(Task::Visit(e)),
                Add(a,b)|Sub(a,b)|Mul(a,b)|Div(a,b)=>{
                    pending.push(Task::Match("FP binary operation operands differ in type"));
                    pending.push(Task::Visit(b));
                    pending.push(Task::Visit(a));
                }
                Conditional {condition,yes,no}=>{
                    pending.push(Task::Match("C FP conditional value arms lack native conversion"));
                    pending.push(Task::Visit(no));
                    pending.push(Task::Visit(yes));
                    pending.push(Task::Discard);
                    pending.push(Task::Match("FP conditional operands have mismatched types"));
                    pending.push(Task::Visit(&condition.right));
                    pending.push(Task::Visit(&condition.left));
                }
                Convert(to,e)=>{
                    pending.push(Task::Convert(*to));
                    pending.push(Task::Visit(e));
                }
                _=>types.push(expression_leaf_type(expr,params,locals)?),
            }
        }
    }
    debug_assert_eq!(types.len(),1);
    Ok(types.pop().expect("visited root expression"))
}
fn checked_float_place_type(
    place:&FloatPlace,ty:FloatType,params:&[ScalarType],locals:&[ScalarType],
)->Result<(),CodegenError> {
    match place {
        FloatPlace::Local(n)=>match locals.get(*n) {
            Some(ScalarType::Float(t)|ScalarType::StackFloat(t)) if *t==ty=>Ok(()),
            _=>Err(reject("FP compound/update local storage type mismatch")),
        },
        FloatPlace::Global(_)=>Ok(()),
        FloatPlace::Pointer(pointer)=>{
            if data_pointer_source_type(*pointer,params,locals)?!=ty {
                Err(reject("FP compound/update pointer pointee mismatch"))
            } else {Ok(())}
        }
        FloatPlace::Indexed {pointer,index}=>{
            if data_pointer_source_type(*pointer,params,locals)?!=ty {
                return Err(reject("FP compound/update indexed pointee mismatch"));
            }
            checked_fp_index(index,params,locals)?;
            Ok(())
        }
    }
}
fn expression_leaf_type(
    expr:&FloatExpr,params:&[ScalarType],locals:&[ScalarType],
)->Result<FloatType,CodegenError> {
    use FloatExpr::*;
    match expr {
        Parameter(n)=>match params.get(*n).copied() {
            Some(ScalarType::Float(t))=>Ok(t),
            _=>Err(reject("FP parameter missing or has integer ABI class")),
        },
        IntegerParameterCast {parameter,to}=>{
            if matches!(params.get(*parameter),Some(ScalarType::Int {bits:32|64,..})) {
                Ok(*to)
            } else {
                Err(reject("FP integer cast source is not a checked integer formal"))
            }
        },
        IntegerConstantCast {bits,source,to}=>{
            checked_integer_literal(*source,*bits)?;
            Ok(*to)
        },
        IntegerLocalCast {local,to}=>{
            if matches!(locals.get(*local),
                Some(ScalarType::Int {bits:32|64,..})) {
                Ok(*to)
            } else {
                Err(reject("FP INTEGER cast local is not source-checked 32/64-bit"))
            }
        },
        Local(n)=>match locals.get(*n).copied() {
            Some(ScalarType::Float(t)|ScalarType::StackFloat(t))=>Ok(t),
            _=>Err(reject("FP local out of range or is a callable pointer")),
        },
        ExternalGlobal {ty,..}=>Ok(*ty),
        LoadPointerParameter {parameter,ty}=>{
            if params.get(*parameter)!=Some(&ScalarType::DataPointer(*ty)) {
                return Err(reject("FP load through nonmatching pointer formal"));
            }
            Ok(*ty)
        },
        LoadPointerLocal {local,ty}=>{
            if locals.get(*local)!=Some(&ScalarType::DataPointer(*ty)) {
                return Err(reject("FP load through nonmatching data-pointer local"));
            }
            Ok(*ty)
        },
        LoadIndexed {pointer,index,ty}=>{
            if data_pointer_source_type(*pointer,params,locals)?!=*ty {
                return Err(reject("FP indexed load pointee type mismatch"));
            }
            checked_fp_index(index,params,locals)?;
            Ok(*ty)
        },
        CompoundStore {place,ty,op,value}=>{
            checked_float_place_type(place,*ty,params,locals)?;
            if !matches!(op,
                super::CCompoundOp::Add|super::CCompoundOp::Sub|
                super::CCompoundOp::Mul|super::CCompoundOp::Div) {
                return Err(reject("unsupported compound operator for FP storage"));
            }
            expression_type(value,params,locals)?;
            Ok(*ty)
        }
        UpdateStore {place,ty,delta,..}=>{
            checked_float_place_type(place,*ty,params,locals)?;
            if !matches!(*delta,1|-1) {
                return Err(reject("FP increment/decrement delta must be +/-1"));
            }
            Ok(*ty)
        }
        Constant32(_)=>Ok(FloatType::F32),
        Constant64(_)=>Ok(FloatType::F64),
        Call {..}|CallExternal {..}|CallIndirect {..}|Neg(_)|Add(..)|
        Sub(..)|Mul(..)|Div(..)|Conditional {..}|Convert(..)=>unreachable!("non-leaf expression"),
    }
}
/// Evaluate typed scalar arguments exactly once and in source order.
/// Both direct and indirect calls use this function and the same ABI classes.
#[allow(clippy::too_many_arguments)]
fn emit_scalar_call_arguments(
    arguments:&[ScalarCallArg],parameters:&[ScalarType],
    fb:&mut FunctionBuilder<'_>,params:&[Value],params_ty:&[ScalarType],
    locals:&[Variable],locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
)->Result<Vec<Value>,CodegenError> {
    if arguments.len()!=parameters.len() {
        return Err(reject("FP call argument arity invalid"));
    }
    let mut values=Vec::with_capacity(arguments.len());
    for (arg,expected) in arguments.iter().zip(parameters) {
        let value=match (arg,expected) {
            (ScalarCallArg::Float(e),ScalarType::Float(t))=>{
                let (v,actual)=emit_expr(e,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                if actual!=*t {return Err(reject("FP call argument needs conversion"));}
                v
            }
            _=>emit_integer_call_argument(arg,expected,fb,params,params_ty,locals,locals_ty)?,
        };
        values.push(value);
    }
    Ok(values)
}
#[allow(clippy::too_many_arguments)]
fn emit_integer_call_argument(
    arg:&ScalarCallArg,expected:&ScalarType,fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],locals:&[Variable],locals_ty:&[ScalarType],
)->Result<Value,CodegenError> {
    let value=match (arg,expected) {
        (ScalarCallArg::IntegerParameter(n),ScalarType::Int {..})=>{
            if params_ty.get(*n)!=Some(expected) {
                return Err(reject("FP call INTEGER formal ABI mismatch"));
            }
            *params.get(*n).ok_or_else(||reject("FP call missing INTEGER formal"))?
        }
        (ScalarCallArg::IntegerLocal(n),ScalarType::Int {..})=>{
            if locals_ty.get(*n)!=Some(expected) {
                return Err(reject("FP call INTEGER automatic local source ABI mismatch"));
            }
            fb.use_var(*locals.get(*n)
                .ok_or_else(||reject("FP call missing INTEGER SSA local"))?)
        }
        (ScalarCallArg::IntegerConstant {bits,ty},ScalarType::Int {..})=>{
            if ty!=expected {
                return Err(reject("FP call INTEGER literal source type mismatch"));
            }
            emit_integer_literal(fb,*ty,*bits)?
        }
        _=>return Err(reject("FP call crosses incompatible argument classes")),
    };
    Ok(value)
}
fn emit_expr(
    expr:&FloatExpr,
    fb:&mut FunctionBuilder<'_>,
    params:&[Value],
    params_ty:&[ScalarType],
    locals:&[Variable],
    locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
) -> Result<(Value,FloatType),CodegenError> {
    use FloatExpr::*;
    enum Task<'a> {
        Visit(&'a FloatExpr),
        Negate,
        Convert(FloatType),
        Binary(&'a FloatExpr),
        Argument(&'a ScalarCallArg,&'a ScalarType),
        FloatArgument(FloatType),
        Direct(FuncRef,FloatType,usize),
        Indirect(cranelift_codegen::ir::Signature,Value,FloatType,usize),
        Branch(&'a FloatCondition,&'a FloatExpr,&'a FloatExpr),
        Then(Block,Block,&'a FloatExpr),
        Else(Block,FloatType),
    }
    let mut pending=vec![Task::Visit(expr)];
    let mut results=Vec::<(Value,FloatType)>::new();
    let mut call_values=Vec::<Value>::new();
    while let Some(task)=pending.pop() {
        match task {
            Task::Visit(expr)=>match expr {
                Call {callee,parameters,return_type,arguments}|
                CallExternal {callee,parameters,return_type,arguments}=>{
                    if arguments.len()!=parameters.len() {
                        return Err(reject("invalid direct call argument count"));
                    }
                    let reference=*refs.get(callee)
                        .ok_or_else(||reject("FP call target has no defined function ref"))?;
                    pending.push(Task::Direct(reference,*return_type,call_values.len()));
                    for (arg,ty) in arguments.iter().zip(parameters).rev() {
                        pending.push(Task::Argument(arg,ty));
                    }
                }
                CallIndirect {pointer,pointer_type,parameters,return_type,arguments}=>{
                    let pointer=emit_pointer_source(*pointer,fb,
                        params,params_ty,locals,locals_ty,*pointer_type)?;
                    let mut signature=cranelift_codegen::ir::Signature::new(
                        fb.func.signature.call_conv);
                    for ty in parameters {
                        if matches!(ty,ScalarType::FunctionPointer(_)) {
                            return Err(reject("passing function pointers to FP callees unavailable"));
                        }
                        signature.params.push(AbiParam::new(ty.machine()));
                    }
                    signature.returns.push(AbiParam::new(return_type.machine()));
                    if arguments.len()!=parameters.len() {
                        return Err(reject("FP call argument arity invalid"));
                    }
                    pending.push(Task::Indirect(signature,pointer,*return_type,call_values.len()));
                    for (arg,ty) in arguments.iter().zip(parameters).rev() {
                        pending.push(Task::Argument(arg,ty));
                    }
                }
                Neg(e)=>{
                    pending.push(Task::Negate);
                    pending.push(Task::Visit(e));
                }
                Convert(to,e)=>{
                    pending.push(Task::Convert(*to));
                    pending.push(Task::Visit(e));
                }
                Add(a,b)|Sub(a,b)|Mul(a,b)|Div(a,b)=>{
                    pending.push(Task::Binary(expr));
                    pending.push(Task::Visit(b));
                    pending.push(Task::Visit(a));
                }
                Conditional {condition,yes,no}=>{
                    pending.push(Task::Branch(condition,yes,no));
                    pending.push(Task::Visit(&condition.right));
                    pending.push(Task::Visit(&condition.left));
                }
                _=>results.push(emit_fp_leaf(expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?),
            },
            Task::Negate=>{
                let (v,t)=results.pop().expect("visited negation operand");
                results.push((fb.ins().fneg(v),t));
            }
            Task::Convert(to)=>{
                let (v,t)=results.pop().expect("visited conversion operand");
                let value=match (t,to) {
                    (FloatType::F32,FloatType::F64)=>fb.ins().fpromote(types::F64,v),
                    (FloatType::F64,FloatType::F32)=>fb.ins().fdemote(types::F32,v),
                    _=>v,
                };
                results.push((value,to));
            }
            Task::Binary(expr)=>{
                let (y,u)=results.pop().expect("visited right operand");
                let (x,t)=results.pop().expect("visited left operand");
                if t!=u {return Err(reject("unconverted mixed FP arithmetic"));}
                let value=match expr {
                    Add(..)=>fb.ins().fadd(x,y),
                    Sub(..)=>fb.ins().fsub(x,y),
                    Mul(..)=>fb.ins().fmul(x,y),
                    Div(..)=>fb.ins().fdiv(x,y),
                    _=>unreachable!(),
                };
                results.push((value,t));
            }
            Task::Argument(arg,ty)=>match (arg,ty) {
                (ScalarCallArg::Float(e),ScalarType::Float(t))=>{
                    pending.push(Task::FloatArgument(*t));
                    pending.push(Task::Visit(e));
                }
                _=>call_values.push(emit_integer_call_argument(arg,ty,fb,
                    params,params_ty,locals,locals_ty)?),
            },
            Task::FloatArgument(expected)=>{
                let (v,actual)=results.pop().expect("visited FP call argument");
                if actual!=expected {return Err(reject("FP call argument needs conversion"));}
                call_values.push(v);
            }
            Task::Direct(reference,ty,base)=>{
                let inst=fb.ins().call(reference,&call_values[base..]);
                call_values.truncate(base);
                let result=*fb.inst_results(inst).first()
                    .ok_or_else(||reject("FP direct call has no return value"))?;
                results.push((result,ty));
            }
            Task::Indirect(signature,pointer,ty,base)=>{
                let reference=fb.import_signature(signature);
                let call=fb.ins().call_indirect(reference,pointer,&call_values[base..]);
                call_values.truncate(base);
                let result=*fb.inst_results(call).first()
                    .ok_or_else(||reject("indirect FP call has no result"))?;
                results.push((result,ty));
            }
            Task::Branch(condition,yes,no)=>{
                let (y,u)=results.pop().expect("visited right comparison operand");
                let (x,t)=results.pop().expect("visited left comparison operand");
                if t!=u {return Err(reject("unconverted mixed FP comparison"));}
                let test=fb.ins().fcmp(condition.op.cranelift(),x,y);
                let then_block=fb.create_block();
                let else_block=fb.create_block();
                let merged=fb.create_block();
                fb.ins().brif(test,then_block,&[],else_block,&[]);
                fb.seal_block(then_block);
                fb.seal_block(else_block);
                fb.switch_to_block(then_block);
                pending.push(Task::Then(else_block,merged,no));
                pending.push(Task::Visit(yes));
            }
            Task::Then(else_block,merged,no)=>{
                let (selected,ty)=results.pop().expect("visited conditional then arm");
                // The merge has no predecessors yet. Use the already checked
                // emitted type instead of rescanning the entire then subtree.
                fb.append_block_param(merged,ty.machine());
                fb.ins().jump(merged,&[selected.into()]);
                fb.switch_to_block(else_block);
                pending.push(Task::Else(merged,ty));
                pending.push(Task::Visit(no));
            }
            Task::Else(merged,expected)=>{
                let (selected,actual)=results.pop().expect("visited conditional else arm");
                if actual!=expected {return Err(reject("FP conditional else arm type changed"));}
                fb.ins().jump(merged,&[selected.into()]);
                fb.seal_block(merged);
                fb.switch_to_block(merged);
                results.push((fb.block_params(merged)[0],expected));
            }
        }
    }
    debug_assert_eq!(results.len(),1);
    debug_assert!(call_values.is_empty());
    Ok(results.pop().expect("visited root expression"))
}
enum FpPlaceAccess {
    Ssa(Variable),
    Memory(Value),
}
fn emit_float_place(
    place:&FloatPlace,ty:FloatType,fb:&mut FunctionBuilder<'_>,
    params:&[Value],params_ty:&[ScalarType],
    locals:&[Variable],locals_ty:&[ScalarType],
    global_refs:&FpGlobalRefs,
)->Result<FpPlaceAccess,CodegenError> {
    match place {
        FloatPlace::Local(n)=>{
            let var=*locals.get(*n).ok_or_else(||
                reject("FP compound/update local missing SSA slot"))?;
            match locals_ty.get(*n) {
                Some(ScalarType::Float(t)) if *t==ty=>Ok(FpPlaceAccess::Ssa(var)),
                Some(ScalarType::StackFloat(t)) if *t==ty=>
                    Ok(FpPlaceAccess::Memory(fb.use_var(var))),
                _=>Err(reject("FP compound/update local storage type mismatch")),
            }
        }
        FloatPlace::Global(symbol)=>{
            let (data,actual)=*global_refs.get(symbol).ok_or_else(||
                reject("FP compound/update global lacks verified data symbol"))?;
            if actual!=ty {
                return Err(reject("FP compound/update global native type mismatch"));
            }
            Ok(FpPlaceAccess::Memory(fb.ins().global_value(types::I64,data)))
        }
        FloatPlace::Pointer(pointer)=>Ok(FpPlaceAccess::Memory(
            emit_data_pointer_source(*pointer,fb,params,params_ty,locals,locals_ty,
                ty,global_refs)?)),
        FloatPlace::Indexed {pointer,index}=>Ok(FpPlaceAccess::Memory(
            emit_fp_index_address(*pointer,index,ty,fb,params,params_ty,locals,locals_ty,
                global_refs)?)),
    }
}
fn load_fp_place(
    access:&FpPlaceAccess,ty:FloatType,fb:&mut FunctionBuilder<'_>,
)->Value {
    match access {
        FpPlaceAccess::Ssa(var)=>fb.use_var(*var),
        FpPlaceAccess::Memory(address)=>
            fb.ins().load(ty.machine(),MemFlags::new(),*address,0),
    }
}
fn store_fp_place(
    access:&FpPlaceAccess,fb:&mut FunctionBuilder<'_>,value:Value,
) {
    match access {
        FpPlaceAccess::Ssa(var)=>{fb.def_var(*var,value);},
        FpPlaceAccess::Memory(address)=>{
            fb.ins().store(MemFlags::new(),value,*address,0);
        }
    }
}
fn convert_fp_value(
    fb:&mut FunctionBuilder<'_>,value:Value,from:FloatType,to:FloatType,
)->Value {
    match (from,to) {
        (FloatType::F32,FloatType::F64)=>fb.ins().fpromote(types::F64,value),
        (FloatType::F64,FloatType::F32)=>fb.ins().fdemote(types::F32,value),
        _=>value,
    }
}
fn emit_fp_leaf(
    expr:&FloatExpr,fb:&mut FunctionBuilder<'_>,params:&[Value],
    params_ty:&[ScalarType],locals:&[Variable],locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
)->Result<(Value,FloatType),CodegenError> {
    use FloatExpr::*;
    let result=match expr {
        Parameter(n)=>{
            let value=*params.get(*n)
                .ok_or_else(||reject("missing physical FP parameter"))?;
            let ty=match params_ty.get(*n) {
                Some(ScalarType::Float(t))=>*t,
                _=>return Err(reject("FP value uses non-floating parameter")),
            };
            (value,ty)
        }
        IntegerParameterCast {parameter,to}=>{
            let input=match params_ty.get(*parameter) {
                Some(ScalarType::Int {bits:32|64,signed})=>*signed,
                _=>return Err(reject("invalid integer cast formal ABI")),
            };
            let value=*params.get(*parameter)
                .ok_or_else(||reject("missing integer formal ABI value"))?;
            let converted=if input {
                fb.ins().fcvt_from_sint(to.machine(),value)
            } else {
                fb.ins().fcvt_from_uint(to.machine(),value)
            };
            (converted,*to)
        }
        IntegerConstantCast {bits,source,to}=>{
            let value=emit_integer_literal(fb,*source,*bits)?;
            let signed=match source {
                ScalarType::Int {signed,..}=>*signed,
                _=>return Err(reject("invalid integer literal conversion source")),
            };
            let converted=if signed {
                fb.ins().fcvt_from_sint(to.machine(),value)
            } else {
                fb.ins().fcvt_from_uint(to.machine(),value)
            };
            (converted,*to)
        }
        IntegerLocalCast {local,to}=>{
            let source=match locals_ty.get(*local) {
                Some(ScalarType::Int {bits:32|64,signed})=>*signed,
                _=>return Err(reject("invalid INTEGER automatic local cast source")),
            };
            let value=fb.use_var(*locals.get(*local)
                .ok_or_else(||reject("INTEGER cast local has no SSA slot"))?);
            let converted=if source {
                fb.ins().fcvt_from_sint(to.machine(),value)
            } else {
                fb.ins().fcvt_from_uint(to.machine(),value)
            };
            (converted,*to)
        }
        Local(n)=>{
            let var=*locals.get(*n).ok_or_else(||reject("missing FP local"))?;
            let ty=match locals_ty.get(*n) {
                Some(ScalarType::Float(t)|ScalarType::StackFloat(t))=>*t,
                _=>return Err(reject("FP local is not a typed FP value")),
            };
            let value=fb.use_var(var);
            let value=if matches!(locals_ty.get(*n),Some(ScalarType::StackFloat(_))) {
                fb.ins().load(ty.machine(),MemFlags::new(),value,0)
            } else {value};
            (value,ty)
        }
        LoadPointerParameter {parameter,ty}=>{
            if params_ty.get(*parameter)!=Some(&ScalarType::DataPointer(*ty)) {
                return Err(reject("FP pointer memory load lacks verified formal"));
            }
            let ptr=*params.get(*parameter).ok_or_else(||
                reject("FP pointer load parameter has no ABI value"))?;
            (fb.ins().load(ty.machine(),MemFlags::new(),ptr,0),*ty)
        }
        LoadPointerLocal {local,ty}=>{
            let ptr=emit_data_pointer_source(PointerSource::Local(*local),fb,
                params,params_ty,locals,locals_ty,*ty,global_refs)?;
            (fb.ins().load(ty.machine(),MemFlags::new(),ptr,0),*ty)
        }
        LoadIndexed {pointer,index,ty}=>{
            let ptr=emit_fp_index_address(*pointer,index,*ty,fb,
                params,params_ty,locals,locals_ty,global_refs)?;
            (fb.ins().load(ty.machine(),MemFlags::new(),ptr,0),*ty)
        }
        ExternalGlobal {symbol,ty}=>{
            let (data,actual)=*global_refs.get(symbol).ok_or_else(||
                reject("FP external global has no verified data import"))?;
            if actual!=*ty {
                return Err(reject("FP external global typed load disagrees with source import"));
            }
            // Always emit a real ordinary memory load. Even nonvolatile
            // extern objects may change between calls and through other code.
            let address=fb.ins().global_value(types::I64,data);
            (fb.ins().load(ty.machine(),MemFlags::new(),address,0),*ty)
        }
        CompoundStore {place,ty,op,value}=>{
            let access=emit_float_place(place,*ty,fb,params,params_ty,locals,locals_ty,
                global_refs)?;
            let old=load_fp_place(&access,*ty,fb);
            let (rhs,rhs_ty)=emit_expr(value,fb,params,params_ty,locals,locals_ty,
                refs,global_refs)?;
            let compute_ty=match (*ty,rhs_ty) {
                (FloatType::F64,_)|(_,FloatType::F64)=>FloatType::F64,
                _=>FloatType::F32,
            };
            let old=convert_fp_value(fb,old,*ty,compute_ty);
            let rhs=convert_fp_value(fb,rhs,rhs_ty,compute_ty);
            let computed=match op {
                super::CCompoundOp::Add=>fb.ins().fadd(old,rhs),
                super::CCompoundOp::Sub=>fb.ins().fsub(old,rhs),
                super::CCompoundOp::Mul=>fb.ins().fmul(old,rhs),
                super::CCompoundOp::Div=>fb.ins().fdiv(old,rhs),
                _=>return Err(reject("unsupported compound operator for FP storage")),
            };
            let converted=convert_fp_value(fb,computed,compute_ty,*ty);
            store_fp_place(&access,fb,converted);
            (converted,*ty)
        }
        UpdateStore {place,ty,delta,postfix}=>{
            let access=emit_float_place(place,*ty,fb,params,params_ty,locals,locals_ty,
                global_refs)?;
            let old=load_fp_place(&access,*ty,fb);
            let one=match ty {
                FloatType::F32=>fb.ins().f32const(Ieee32::with_bits(1.0f32.to_bits())),
                FloatType::F64=>fb.ins().f64const(Ieee64::with_bits(1.0f64.to_bits())),
            };
            let next=match *delta {
                1=>fb.ins().fadd(old,one),
                -1=>fb.ins().fsub(old,one),
                _=>return Err(reject("FP increment/decrement delta must be +/-1")),
            };
            store_fp_place(&access,fb,next);
            (if *postfix {old} else {next},*ty)
        }
        Constant32(bits)=>(fb.ins().f32const(Ieee32::with_bits(*bits)),FloatType::F32),
        Constant64(bits)=>(fb.ins().f64const(Ieee64::with_bits(*bits)),FloatType::F64),
        Call {..}|CallExternal {..}|CallIndirect {..}|Neg(_)|Convert(..)|
        Add(..)|Sub(..)|Mul(..)|Div(..)|Conditional {..}=>unreachable!("non-leaf FP expression"),
    };
    Ok(result)
}
/// Reject uninitialized local reads before passing values to Cranelift.
/// No source expression may observe an undefined local, even speculatively.
fn check_float_place_reads(
    place:&FloatPlace,defined:&[bool],
)->Result<(),CodegenError> {
    let initialized=|n:usize|defined.get(n).copied().unwrap_or(false);
    match place {
        FloatPlace::Local(n) if !initialized(*n)=>
            Err(reject("FP compound/update reads uninitialized FP local")),
        FloatPlace::Global(_)|FloatPlace::Local(_)=>Ok(()),
        FloatPlace::Pointer(pointer)=>check_pointer_source_reads(*pointer,defined),
        FloatPlace::Indexed {pointer,index}=>{
            check_pointer_source_reads(*pointer,defined)?;
            if let FpIndex::Local {local,..}=index {
                if !initialized(*local) {
                    return Err(reject("FP compound/update reads uninitialized INTEGER local"));
                }
            }
            Ok(())
        }
    }
}
fn check_local_reads(expr:&FloatExpr,defined:&[bool])->Result<(),CodegenError> {
    use FloatExpr::*;
    enum Task<'a> {
        Expr(&'a FloatExpr),
        Arg(&'a ScalarCallArg,bool),
    }
    let mut pending=vec![Task::Expr(expr)];
    let initialized=|n:usize|defined.get(n).copied().unwrap_or(false);
    while let Some(task)=pending.pop() {
        match task {
            Task::Arg(arg,indirect)=>match arg {
                ScalarCallArg::Float(e)=>pending.push(Task::Expr(e)),
                ScalarCallArg::IntegerLocal(n) if !initialized(*n)=>
                    return Err(reject(if indirect {
                        "FP indirect call reads uninitialized INTEGER local"
                    } else {"FP call reads uninitialized INTEGER local"})),
                _=>{},
            },
            Task::Expr(expr)=>match expr {
                Local(i) if !initialized(*i)=>
                    return Err(reject("read of uninitialized or invalid FP local")),
                IntegerLocalCast {local,..} if !initialized(*local)=>
                    return Err(reject("read of uninitialized INTEGER cast local")),
                LoadPointerLocal {local,..} if !initialized(*local)=>
                    return Err(reject("FP load through uninitialized data pointer local")),
                LoadIndexed {pointer,index,..}=>{
                    check_pointer_source_reads(*pointer,defined)?;
                    if let FpIndex::Local {local,..}=index {
                        if !initialized(*local) {
                            return Err(reject("FP index reads uninitialized INTEGER local"));
                        }
                    }
                }
                CompoundStore {place,value,..}=>{
                    check_float_place_reads(place,defined)?;
                    pending.push(Task::Expr(value));
                }
                UpdateStore {place,..}=>check_float_place_reads(place,defined)?,
                Local(_)|Parameter(_)|IntegerParameterCast {..}|
                IntegerConstantCast {..}|IntegerLocalCast {..}|
                ExternalGlobal {..}|LoadPointerParameter {..}|LoadPointerLocal {..}|
                Constant32(_)|Constant64(_)=>{},
                Call {arguments,..}|CallExternal {arguments,..}=>{
                    for arg in arguments.iter().rev() {pending.push(Task::Arg(arg,false));}
                }
                CallIndirect {pointer,arguments,..}=>{
                    check_pointer_source_reads(*pointer,defined)?;
                    for arg in arguments.iter().rev() {pending.push(Task::Arg(arg,true));}
                }
                Conditional {condition,yes,no}=>{
                    pending.push(Task::Expr(no));
                    pending.push(Task::Expr(yes));
                    pending.push(Task::Expr(&condition.right));
                    pending.push(Task::Expr(&condition.left));
                }
                Neg(e)|Convert(_,e)=>pending.push(Task::Expr(e)),
                Add(a,b)|Sub(a,b)|Mul(a,b)|Div(a,b)=>{
                    pending.push(Task::Expr(b));
                    pending.push(Task::Expr(a));
                }
            },
        }
    }
    Ok(())
}
fn check_condition(
    cond:&FloatCondition,params:&[ScalarType],locals:&[ScalarType],
    defined:&[bool],
)->Result<(),CodegenError> {
    check_local_reads(&cond.left,defined)?;
    check_local_reads(&cond.right,defined)?;
    let left=expression_type(&cond.left,params,locals)?;
    let right=expression_type(&cond.right,params,locals)?;
    if left!=right {return Err(reject("unconverted mixed FP comparison"));}
    Ok(())
}
fn emit_condition(
    cond:&FloatCondition,fb:&mut FunctionBuilder<'_>,params:&[Value],
    params_ty:&[ScalarType],locals:&[Variable],locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
)->Result<Value,CodegenError> {
    let (x,t)=emit_expr(&cond.left,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
    let (y,u)=emit_expr(&cond.right,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
    if t!=u {return Err(reject("unconverted mixed FP comparison"));}
    Ok(fb.ins().fcmp(cond.op.cranelift(),x,y))
}
/// Validate one sequential assignment arm against a copy of the incoming
/// definitely-initialized set. Each RHS sees preceding assignments in its
/// own arm; the other arm's effects are never visible during verification.
fn validate_fp_arm(
    writes:&[(usize,FloatExpr)],f:&ScalarFloatBody,mut defined:Vec<bool>,
)->Result<Vec<bool>,CodegenError> {
    for (n,expr) in writes {
        let ty=*f.locals.get(*n)
            .ok_or_else(||reject("FP branch local index out of range"))?;
        check_local_reads(expr,&defined)?;
        let value_type=expression_type(expr,&f.parameters,&f.locals)?;
        if !matches!(ty,ScalarType::Float(t)|ScalarType::StackFloat(t) if t==value_type) {
            return Err(reject("FP branch assignment has an unconverted type"));
        }
        defined[*n]=true;
    }
    Ok(defined)
}


/// A control-flow join intersects only reachable predecessors. Never infer
/// initialization from an unreachable return/break/continue branch.
fn fp_join(a:Option<Vec<bool>>,b:Option<Vec<bool>>)->Option<Vec<bool>> {
    match (a,b) {
        (None,other)|(other,None)=>other,
        (Some(mut a),Some(b))=>{
            for (x,y) in a.iter_mut().zip(b) {*x &= y;}
            Some(a)
        }
    }
}
#[derive(Default)]
struct FpFlow {
    normal:Option<Vec<bool>>,
    breaks:Option<Vec<bool>>,
    continues:Option<Vec<bool>>,
}
/// Loop-header facts are those established before the first iteration.
/// Assignments cannot invalidate them, so they are also sound on backedges.
/// In particular, a while/for test may execute before *any* body assignment.
/// For do-while, the test can use the intersection of every normal/continue
/// path through the first body execution.
fn check_fp_statements(
    stmts:&[FloatStmt],f:&ScalarFloatBody,entry:Vec<bool>,
)->Result<FpFlow,CodegenError> {
    // Each continuation owns the exact predecessor facts until its child
    // finishes. A sequence retains only its unvisited slice, not a copy of
    // all sibling statements. Loop transfers are consumed at their own loop.
    struct Frame<'a> {
        tail:&'a [FloatStmt],
        flow:FpFlow,
        in_loop:bool,
    }
    impl<'a> Frame<'a> {
        fn new(tail:&'a [FloatStmt],entry:Vec<bool>,in_loop:bool)->Self {
            Self {tail,flow:FpFlow {normal:Some(entry),..FpFlow::default()},in_loop}
        }
    }
    enum Task<'a> {
        Run(Frame<'a>),
        IfYes(Frame<'a>,&'a [FloatStmt],Vec<bool>),
        IfNo(Frame<'a>,FpFlow),
        WhileBody(Frame<'a>,Vec<bool>),
        DoBody(Frame<'a>,&'a FloatCondition),
        ForInit(Frame<'a>,Option<&'a FloatCondition>,&'a [FloatStmt],&'a [FloatStmt]),
        ForBody(Frame<'a>,Option<Vec<bool>>,&'a [FloatStmt]),
        ForStep(Frame<'a>,Option<Vec<bool>>),
    }
    let mut pending=vec![Task::Run(Frame::new(stmts,entry,false))];
    let mut finished=Vec::<FpFlow>::new();
    while let Some(task)=pending.pop() {
        match task {
            Task::Run(mut frame)=>{
                let Some((stmt,tail))=frame.tail.split_first() else {
                    finished.push(frame.flow);
                    continue;
                };
                frame.tail=tail;
                let Some(mut defined)=frame.flow.normal.take() else {
                    return Err(reject("unreachable trailing FP statement"));
                };
                let next;
                match stmt {
                FloatStmt::AssignInteger {local,source}=>{
                    let ty=*f.locals.get(*local).ok_or_else(||
                        reject("INTEGER SSA assignment local is out of range"))?;
                    if !matches!(ty,ScalarType::Int {bits:32|64,..}) ||
                        checked_fp_integer_source(source,&f.parameters,&f.locals)?!=ty {
                        return Err(reject("INTEGER SSA assignment source class/sign differs"));
                    }
                    check_fp_integer_source_reads(source,&defined)?;
                    defined[*local]=true;
                    next=Some(defined);
                }
                FloatStmt::StoreIndexed {pointer,index,ty,value}=>{
                    if data_pointer_source_type(*pointer,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP indexed store pointee type mismatch"));
                    }
                    checked_fp_index(index,&f.parameters,&f.locals)?;
                    check_pointer_source_reads(*pointer,&defined)?;
                    if let FpIndex::Local {local,..}=index {
                        if !defined.get(*local).copied().unwrap_or(false) {
                            return Err(reject("FP indexed store uses uninitialized INTEGER local"));
                        }
                    }
                    check_local_reads(value,&defined)?;
                    if expression_type(value,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP indexed store RHS has unconverted type"));
                    }
                    next=Some(defined);
                }
                FloatStmt::AssignDataPointer {local,ty,source}=>{
                    if f.locals.get(*local)!=Some(&ScalarType::DataPointer(*ty)) ||
                        data_pointer_source_type(*source,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP data pointer SSA assignment pointee mismatch"));
                    }
                    check_pointer_source_reads(*source,&defined)?;
                    defined[*local]=true;
                    next=Some(defined);
                }
                FloatStmt::StorePointerLocal {local,ty,value}=>{
                    if f.locals.get(*local)!=Some(&ScalarType::DataPointer(*ty)) ||
                        !defined.get(*local).copied().unwrap_or(false) {
                        return Err(reject("FP store through uninitialized/wrong data pointer local"));
                    }
                    check_local_reads(value,&defined)?;
                    if expression_type(value,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP local pointer store RHS source type mismatch"));
                    }
                    next=Some(defined);
                }
                FloatStmt::AssignPointer {local,pointer_type,source}=>{
                    let actual=f.locals.get(*local).ok_or_else(||
                        reject("pointer assignment local out of range"))?;
                    if *actual!=ScalarType::FunctionPointer(*pointer_type) ||
                        pointer_source_type(*source,&f.parameters,&f.locals)?!=*pointer_type {
                        return Err(reject("pointer local assignment has incorrect native ABI type"));
                    }
                    check_pointer_source_reads(*source,&defined)?;
                    defined[*local]=true;
                    next=Some(defined);
                }
                FloatStmt::StorePointerParameter {parameter,ty,value}=>{
                    if f.parameters.get(*parameter)!=Some(&ScalarType::DataPointer(*ty)) {
                        return Err(reject("FP memory store pointer formal type mismatch"));
                    }
                    check_local_reads(value,&defined)?;
                    if expression_type(value,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP pointer store needs exact FP source type"));
                    }
                    next=Some(defined);
                }
                FloatStmt::StoreGlobal {ty,value,..}=>{
                    check_local_reads(value,&defined)?;
                    if expression_type(value,&f.parameters,&f.locals)?!=*ty {
                        return Err(reject("FP global store RHS native type mismatch"));
                    }
                    next=Some(defined);
                }
                FloatStmt::Assign(n,expr)=>{
                    let ty=*f.locals.get(*n)
                        .ok_or_else(||reject("FP local index out of range"))?;
                    check_local_reads(expr,&defined)?;
                    let value_type=expression_type(expr,&f.parameters,&f.locals)?;
                    if !matches!(ty,ScalarType::Float(t)|ScalarType::StackFloat(t) if t==value_type) {
                        return Err(reject("FP assignment has an unconverted type"));
                    }
                    defined[*n]=true;
                    next=Some(defined);
                }
                FloatStmt::Eval(expr)=>{
                    check_local_reads(expr,&defined)?;
                    expression_type(expr,&f.parameters,&f.locals)?;
                    next=Some(defined);
                }
                FloatStmt::Return(expr)=>{
                    check_local_reads(expr,&defined)?;
                    if f.result!=ScalarType::Float(
                        expression_type(expr,&f.parameters,&f.locals)?) {
                        return Err(reject("FP return has an unconverted type"));
                    }
                    next=None;
                }
                FloatStmt::ReturnInteger(expr,to)=>{
                    if !matches!(to,ScalarType::Int {bits:32|64,..}) ||
                        *to!=f.result {
                        return Err(reject("FP-to-integer return class/signature mismatch"));
                    }
                    check_local_reads(expr,&defined)?;
                    expression_type(expr,&f.parameters,&f.locals)?;
                    next=None;
                }
                FloatStmt::ReturnIndirectInteger {
                    pointer,pointer_type,parameters,return_type,arguments,
                }=>{
                    if !matches!(return_type,ScalarType::Int {bits:32|64,..}) ||
                       *return_type!=f.result ||
                       pointer_source_type(*pointer,&f.parameters,&f.locals)?!=*pointer_type ||
                       parameters.iter().any(|t|matches!(t,ScalarType::FunctionPointer(_))) {
                        return Err(reject("indirect INTEGER return ABI/formal mismatch"));
                    }
                    checked_scalar_passing_plan(parameters,*return_type)?;
                    check_scalar_call_args(arguments,parameters,
                        &f.parameters,&f.locals)?;
                    check_scalar_call_local_reads(arguments,&defined)?;
                    check_pointer_source_reads(*pointer,&defined)?;
                    next=None;
                }
                FloatStmt::IfReturn(cond,yes,no)=>{
                    check_condition(cond,&f.parameters,&f.locals,&defined)?;
                    for expr in [yes,no] {
                        check_local_reads(expr,&defined)?;
                        if ScalarType::Float(
                            expression_type(expr,&f.parameters,&f.locals)?)!=f.result {
                            return Err(reject("FP conditional return has an unconverted type"));
                        }
                    }
                    next=None;
                }
                FloatStmt::IfAssign(cond,yes,no)=>{
                    if yes.is_empty() && no.is_empty() {
                        return Err(reject("FP conditional has no assignment on either path"));
                    }
                    check_condition(cond,&f.parameters,&f.locals,&defined)?;
                    next=fp_join(
                        Some(validate_fp_arm(yes,f,defined.clone())?),
                        Some(validate_fp_arm(no,f,defined)?),
                    );
                }
                FloatStmt::IfBlock(cond,yes,no)=>{
                    if yes.is_empty() && no.is_empty() {
                        return Err(reject("FP conditional has no statements"));
                    }
                    check_condition(cond,&f.parameters,&f.locals,&defined)?;
                    let child=Frame::new(yes,defined.clone(),frame.in_loop);
                    pending.push(Task::IfYes(frame,no,defined));
                    pending.push(Task::Run(child));
                    continue;
                }
                FloatStmt::While(cond,body)=>{
                    check_condition(cond,&f.parameters,&f.locals,&defined)?;
                    let child=Frame::new(body,defined.clone(),true);
                    pending.push(Task::WhileBody(frame,defined));
                    pending.push(Task::Run(child));
                    continue;
                }
                FloatStmt::For {init,condition,increment,body}=>{
                    let child=Frame::new(init,defined,frame.in_loop);
                    pending.push(Task::ForInit(frame,condition.as_ref(),body,increment));
                    pending.push(Task::Run(child));
                    continue;
                }
                FloatStmt::DoWhile(body,cond)=>{
                    pending.push(Task::DoBody(frame,cond));
                    pending.push(Task::Run(Frame::new(body,defined,true)));
                    continue;
                }
                FloatStmt::Break=>{
                    if !frame.in_loop {return Err(reject("FP break outside loop"));}
                    frame.flow.breaks=fp_join(frame.flow.breaks,Some(defined));
                    next=None;
                }
                FloatStmt::Continue=>{
                    if !frame.in_loop {return Err(reject("FP continue outside loop"));}
                    frame.flow.continues=fp_join(frame.flow.continues,Some(defined));
                    next=None;
                }
                }
                frame.flow.normal=next;
                pending.push(Task::Run(frame));
            }
            Task::IfYes(frame,no,defined)=>{
                let yes=finished.pop().expect("completed then arm");
                let child=Frame::new(no,defined,frame.in_loop);
                pending.push(Task::IfNo(frame,yes));
                pending.push(Task::Run(child));
            }
            Task::IfNo(mut frame,yes)=>{
                let no=finished.pop().expect("completed else arm");
                frame.flow.normal=fp_join(yes.normal,no.normal);
                frame.flow.breaks=fp_join(frame.flow.breaks,fp_join(yes.breaks,no.breaks));
                frame.flow.continues=fp_join(frame.flow.continues,fp_join(yes.continues,no.continues));
                pending.push(Task::Run(frame));
            }
            Task::WhileBody(mut frame,header)=>{
                let exits=finished.pop().expect("completed while body");
                // The test can fail before the first iteration.
                frame.flow.normal=fp_join(Some(header),exits.breaks);
                pending.push(Task::Run(frame));
            }
            Task::DoBody(mut frame,cond)=>{
                let body=finished.pop().expect("completed do-while body");
                let at_test=fp_join(body.normal,body.continues);
                if let Some(state)=&at_test {
                    check_condition(cond,&f.parameters,&f.locals,state)?;
                }
                frame.flow.normal=fp_join(at_test,body.breaks);
                pending.push(Task::Run(frame));
            }
            Task::ForInit(frame,condition,body,increment)=>{
                let init=finished.pop().expect("completed for initializer");
                if init.breaks.is_some()||init.continues.is_some() {
                    return Err(reject("FP for initializer cannot transfer loop control"));
                }
                let Some(header)=init.normal else {
                    pending.push(Task::Run(frame));
                    continue;
                };
                if let Some(cond)=condition {
                    check_condition(cond,&f.parameters,&f.locals,&header)?;
                }
                // Retain the zero-iteration facts only if a test exists.
                let (child,test_exit)=if condition.is_some() {
                    (Frame::new(body,header.clone(),true),Some(header))
                } else {(Frame::new(body,header,true),None)};
                pending.push(Task::ForBody(frame,test_exit,increment));
                pending.push(Task::Run(child));
            }
            Task::ForBody(mut frame,test_exit,increment)=>{
                let body=finished.pop().expect("completed for body");
                let at_increment=fp_join(body.normal,body.continues);
                let exit=fp_join(test_exit,body.breaks);
                if let Some(state)=at_increment {
                    pending.push(Task::ForStep(frame,exit));
                    pending.push(Task::Run(Frame::new(increment,state,true)));
                } else {
                    frame.flow.normal=exit;
                    pending.push(Task::Run(frame));
                }
            }
            Task::ForStep(mut frame,exit)=>{
                let step=finished.pop().expect("completed for increment");
                if step.breaks.is_some()||step.continues.is_some() {
                    return Err(reject("FP for increment cannot transfer loop control"));
                }
                frame.flow.normal=exit;
                pending.push(Task::Run(frame));
            }
        }
    }
    debug_assert_eq!(finished.len(),1);
    Ok(finished.pop().expect("completed root statement sequence"))
}
#[allow(clippy::too_many_arguments)]
fn emit_fp_assignment(
    n:usize,expr:&FloatExpr,fb:&mut FunctionBuilder<'_>,params:&[Value],
    params_ty:&[ScalarType],locals:&[Variable],locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
)->Result<(),CodegenError> {
    let (v,actual)=emit_expr(expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
    match locals_ty.get(n) {
        Some(ScalarType::Float(ty)) if *ty==actual=>
            fb.def_var(locals[n],v),
        Some(ScalarType::StackFloat(ty)) if *ty==actual=>{
            // An address-taken automatic must never retain an
            // out-of-date SSA copy after an aliased pointer store.
            let address=fb.use_var(locals[n]);
            fb.ins().store(MemFlags::new(),v,address,0);
        }
        _=>return Err(reject("FP local store type differs from native source")),
    }
    Ok(())
}
struct FpLoopTargets {
    break_to:Block,
    continue_to:Block,
    saw_break:bool,
    saw_continue:bool,
}
/// Loops leave their headers unsealed until every continue/backedge exists.
/// Explicit continuations preserve the original block creation/sealing order
/// without recursive native-stack use. Loop state belongs to an active
/// lexical loop and is popped once its final continuation completes.
#[allow(clippy::too_many_arguments)]
fn emit_fp_statements(
    stmts:&[FloatStmt],fb:&mut FunctionBuilder<'_>,params:&[Value],
    params_ty:&[ScalarType],locals:&[Variable],locals_ty:&[ScalarType],
    refs:&HashMap<String,FuncRef>,global_refs:&FpGlobalRefs,
)->Result<bool,CodegenError> {
    #[derive(Clone,Copy)]
    enum Arm<'a> {
        Stmts(&'a [FloatStmt]),
        Assignments(&'a [(usize,FloatExpr)]),
    }
    enum Task<'a> {
        Run(Arm<'a>,Option<usize>),
        IfYes(Arm<'a>,Option<usize>,Block),
        IfNo(Option<Block>),
        WhileEnd(Block,Block),
        ForInit(Option<&'a FloatCondition>,&'a [FloatStmt],&'a [FloatStmt]),
        ForBody(Block,Block,Block,bool,&'a [FloatStmt]),
        ForEnd(Block,Block,bool),
        DoEnd(Block,Block,Block,&'a FloatCondition),
    }
    let mut pending=vec![Task::Run(Arm::Stmts(stmts),None)];
    let mut loops=Vec::<FpLoopTargets>::new();
    let mut live=true;
    while let Some(task)=pending.pop() {
        match task {
            Task::Run(Arm::Assignments(writes),_)=>{
                if live {
                    for (n,expr) in writes {
                        emit_fp_assignment(*n,expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                    }
                }
            }
            Task::Run(Arm::Stmts(stmts),outer)=>{
                if !live {continue;}
                let Some((stmt,tail))=stmts.split_first() else {continue;};
                if !tail.is_empty() {pending.push(Task::Run(Arm::Stmts(tail),outer));}
                match stmt {
                    FloatStmt::AssignInteger {local,source}=>{
                        let (value,ty)=emit_fp_integer_source(source,fb,
                            params,params_ty,locals,locals_ty)?;
                        if locals_ty.get(*local)!=Some(&ty) {
                            return Err(reject("INTEGER SSA assignment native class mismatch"));
                        }
                        fb.def_var(*locals.get(*local)
                            .ok_or_else(||reject("INTEGER SSA destination has no variable"))?,value);
                    }
                    FloatStmt::StoreIndexed {pointer,index,ty,value}=>{
                        let address=emit_fp_index_address(*pointer,index,*ty,fb,
                            params,params_ty,locals,locals_ty,global_refs)?;
                        let (value,actual)=emit_expr(value,fb,params,params_ty,
                            locals,locals_ty,refs,global_refs)?;
                        if actual!=*ty {return Err(reject("indexed FP store RHS class mismatch"));}
                        fb.ins().store(MemFlags::new(),value,address,0);
                    }
                    FloatStmt::AssignDataPointer {local,ty,source}=>{
                        let value=emit_data_pointer_source(*source,fb,
                            params,params_ty,locals,locals_ty,*ty,global_refs)?;
                        let var=*locals.get(*local).ok_or_else(||
                            reject("FP data pointer local has no SSA slot"))?;
                        fb.def_var(var,value);
                    }
                    FloatStmt::StorePointerLocal {local,ty,value}=>{
                        let pointer=emit_data_pointer_source(PointerSource::Local(*local),fb,
                            params,params_ty,locals,locals_ty,*ty,global_refs)?;
                        let (v,actual)=emit_expr(value,fb,params,params_ty,locals,locals_ty,
                            refs,global_refs)?;
                        if actual!=*ty {return Err(reject("FP data pointer store needs conversion"));}
                        fb.ins().store(MemFlags::new(),v,pointer,0);
                    }
                    FloatStmt::AssignPointer {local,pointer_type,source}=>{
                        let value=emit_pointer_source(*source,fb,
                            params,params_ty,locals,locals_ty,*pointer_type)?;
                        let var=*locals.get(*local).ok_or_else(||
                            reject("pointer local has no SSA slot"))?;
                        fb.def_var(var,value);
                    }
                    FloatStmt::StorePointerParameter {parameter,ty,value}=>{
                        if params_ty.get(*parameter)!=Some(&ScalarType::DataPointer(*ty)) {
                            return Err(reject("FP pointer store uses unchecked formal"));
                        }
                        let pointer=*params.get(*parameter).ok_or_else(||
                            reject("FP pointer store has no native formal value"))?;
                        let (v,source)=emit_expr(value,fb,params,params_ty,locals,locals_ty,
                            refs,global_refs)?;
                        if source!=*ty {return Err(reject("FP memory store needs explicit conversion"));}
                        fb.ins().store(MemFlags::new(),v,pointer,0);
                    }
                    FloatStmt::StoreGlobal {symbol,ty,value}=>{
                        let (data,actual)=*global_refs.get(symbol).ok_or_else(||
                            reject("FP global store lacks verified data symbol"))?;
                        if *ty!=actual {return Err(reject("FP global store native type mismatch"));}
                        let (v,source)=emit_expr(value,fb,params,params_ty,locals,locals_ty,
                            refs,global_refs)?;
                        if source!=*ty {return Err(reject("FP global store RHS type differs"));}
                        let address=fb.ins().global_value(types::I64,data);
                        fb.ins().store(MemFlags::new(),v,address,0);
                    }
                    FloatStmt::Assign(n,expr)=>{
                        emit_fp_assignment(*n,expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                    }
                    FloatStmt::Eval(expr)=>{
                        let _=emit_expr(expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                    }
                    FloatStmt::Return(expr)=>{
                        let (v,_)=emit_expr(expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        fb.ins().return_(&[v]);
                        live=false;
                    }
                    FloatStmt::ReturnInteger(expr,to)=>{
                        let (v,_)=emit_expr(expr,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        let converted=match to {
                            ScalarType::Int {signed:true,..}=>
                                fb.ins().fcvt_to_sint(to.machine(),v),
                            ScalarType::Int {signed:false,..}=>
                                fb.ins().fcvt_to_uint(to.machine(),v),
                            _=>return Err(reject("non-integer FP conversion return")),
                        };
                        fb.ins().return_(&[converted]);
                        live=false;
                    }
                    FloatStmt::ReturnIndirectInteger {
                        pointer,pointer_type,parameters,return_type,arguments,
                    }=>{
                        let pointer=emit_pointer_source(*pointer,fb,
                            params,params_ty,locals,locals_ty,*pointer_type)?;
                        let mut signature=cranelift_codegen::ir::Signature::new(
                            fb.func.signature.call_conv);
                        for ty in parameters {
                            if matches!(ty,ScalarType::FunctionPointer(_)|ScalarType::DataPointer(_)) {
                                return Err(reject("nested pointer argument unsupported"));
                            }
                            signature.params.push(AbiParam::new(ty.machine()));
                        }
                        signature.returns.push(AbiParam::new(return_type.machine()));
                        let values=emit_scalar_call_arguments(arguments,parameters,fb,
                            params,params_ty,locals,locals_ty,refs,global_refs)?;
                        let reference=fb.import_signature(signature);
                        let call=fb.ins().call_indirect(reference,pointer,&values);
                        let returned=*fb.inst_results(call).first().ok_or_else(||
                            reject("INTEGER indirect call has no return register"))?;
                        fb.ins().return_(&[returned]);
                        live=false;
                    }
                    FloatStmt::IfReturn(cond,yes,no)=>{
                        let flag=emit_condition(cond,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        let t=fb.create_block();
                        let f=fb.create_block();
                        fb.ins().brif(flag,t,&[],f,&[]);
                        fb.seal_block(t);
                        fb.seal_block(f);
                        fb.switch_to_block(t);
                        let (v,_)=emit_expr(yes,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        fb.ins().return_(&[v]);
                        fb.switch_to_block(f);
                        let (v,_)=emit_expr(no,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        fb.ins().return_(&[v]);
                        live=false;
                    }
                    FloatStmt::IfBlock(..)|FloatStmt::IfAssign(..)=>{
                        let (cond,yes,no)=match stmt {
                            FloatStmt::IfBlock(cond,yes,no)=>
                                (cond,Arm::Stmts(yes),Arm::Stmts(no)),
                            FloatStmt::IfAssign(cond,yes,no)=>
                                (cond,Arm::Assignments(yes),Arm::Assignments(no)),
                            _=>unreachable!(),
                        };
                        let test=emit_condition(cond,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        let t=fb.create_block();
                        let f=fb.create_block();
                        fb.ins().brif(test,t,&[],f,&[]);
                        fb.seal_block(t);
                        fb.seal_block(f);
                        fb.switch_to_block(t);
                        pending.push(Task::IfYes(no,outer,f));
                        pending.push(Task::Run(yes,outer));
                    }
                    FloatStmt::While(cond,body)=>{
                        let head=fb.create_block();
                        let body_block=fb.create_block();
                        let exit=fb.create_block();
                        fb.ins().jump(head,&[]);
                        fb.switch_to_block(head);
                        let test=emit_condition(cond,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                        fb.ins().brif(test,body_block,&[],exit,&[]);
                        fb.seal_block(body_block);
                        fb.switch_to_block(body_block);
                        let inner=loops.len();
                        loops.push(FpLoopTargets {break_to:exit,continue_to:head,
                            saw_break:false,saw_continue:false});
                        pending.push(Task::WhileEnd(head,exit));
                        pending.push(Task::Run(Arm::Stmts(body),Some(inner)));
                    }
                    FloatStmt::For {init,condition,increment,body}=>{
                        pending.push(Task::ForInit(condition.as_ref(),body,increment));
                        pending.push(Task::Run(Arm::Stmts(init),outer));
                    }
                    FloatStmt::DoWhile(body,cond)=>{
                        let body_block=fb.create_block();
                        let test_block=fb.create_block();
                        let exit=fb.create_block();
                        fb.ins().jump(body_block,&[]);
                        fb.switch_to_block(body_block);
                        let inner=loops.len();
                        loops.push(FpLoopTargets {break_to:exit,continue_to:test_block,
                            saw_break:false,saw_continue:false});
                        pending.push(Task::DoEnd(body_block,test_block,exit,cond));
                        pending.push(Task::Run(Arm::Stmts(body),Some(inner)));
                    }
                    FloatStmt::Break=>{
                        let target=outer.and_then(|i|loops.get_mut(i))
                            .ok_or_else(||reject("FP break outside loop"))?;
                        fb.ins().jump(target.break_to,&[]);
                        target.saw_break=true;
                        live=false;
                    }
                    FloatStmt::Continue=>{
                        let target=outer.and_then(|i|loops.get_mut(i))
                            .ok_or_else(||reject("FP continue outside loop"))?;
                        fb.ins().jump(target.continue_to,&[]);
                        target.saw_continue=true;
                        live=false;
                    }
                }
            }
            Task::IfYes(no,outer,else_block)=>{
                let join=if live {
                    let b=fb.create_block();
                    fb.ins().jump(b,&[]);
                    Some(b)
                } else {None};
                fb.switch_to_block(else_block);
                live=true;
                pending.push(Task::IfNo(join));
                pending.push(Task::Run(no,outer));
            }
            Task::IfNo(join)=>{
                let join=if live {
                    let b=join.unwrap_or_else(||fb.create_block());
                    fb.ins().jump(b,&[]);
                    Some(b)
                } else {join};
                live=join.is_some();
                if let Some(b)=join {
                    fb.seal_block(b);
                    fb.switch_to_block(b);
                }
            }
            Task::WhileEnd(head,exit)=>{
                if live {fb.ins().jump(head,&[]);}
                loops.pop().expect("active while loop");
                fb.seal_block(head);
                fb.seal_block(exit);
                fb.switch_to_block(exit);
                live=true;
            }
            Task::ForInit(condition,body,increment)=>{
                if !live {continue;}
                let head=fb.create_block();
                let body_block=fb.create_block();
                let step=fb.create_block();
                let exit=fb.create_block();
                fb.ins().jump(head,&[]);
                fb.switch_to_block(head);
                if let Some(cond)=condition {
                    let test=emit_condition(cond,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                    fb.ins().brif(test,body_block,&[],exit,&[]);
                } else {fb.ins().jump(body_block,&[]);}
                fb.seal_block(body_block);
                fb.switch_to_block(body_block);
                let inner=loops.len();
                loops.push(FpLoopTargets {break_to:exit,continue_to:step,
                    saw_break:false,saw_continue:false});
                pending.push(Task::ForBody(head,step,exit,condition.is_some(),increment));
                pending.push(Task::Run(Arm::Stmts(body),Some(inner)));
            }
            Task::ForBody(head,step,exit,has_test,increment)=>{
                if live {fb.ins().jump(step,&[]);}
                fb.seal_block(step);
                let inner=loops.len()-1;
                if live||loops[inner].saw_continue {
                    fb.switch_to_block(step);
                    live=true;
                    pending.push(Task::ForEnd(head,exit,has_test));
                    pending.push(Task::Run(Arm::Stmts(increment),Some(inner)));
                } else {
                    pending.push(Task::ForEnd(head,exit,has_test));
                }
            }
            Task::ForEnd(head,exit,has_test)=>{
                if live {fb.ins().jump(head,&[]);}
                let state=loops.pop().expect("active for loop");
                fb.seal_block(head);
                fb.seal_block(exit);
                live=has_test||state.saw_break;
                if live {fb.switch_to_block(exit);}
            }
            Task::DoEnd(body_block,test_block,exit,cond)=>{
                let state=loops.pop().expect("active do-while loop");
                if live {fb.ins().jump(test_block,&[]);}
                fb.seal_block(test_block);
                let test_live=live||state.saw_continue;
                if test_live {
                    fb.switch_to_block(test_block);
                    let test=emit_condition(cond,fb,params,params_ty,locals,locals_ty,refs,global_refs)?;
                    fb.ins().brif(test,body_block,&[],exit,&[]);
                }
                fb.seal_block(body_block);
                fb.seal_block(exit);
                live=test_live||state.saw_break;
                if live {fb.switch_to_block(exit);}
            }
        }
    }
    debug_assert!(loops.is_empty());
    Ok(live)
}
/// Keep the original pure-return reference API, sharing the same typed
/// statement emitter and ABI classification as local-bearing FP functions.
pub fn emit_float_routines(functions:&[FloatFunction])
    ->Result<Vec<u8>,CodegenError> {
    let bodies:Vec<_>=functions.iter().map(|f|FloatBodyFunction {
        name:f.name.clone(),parameters:f.parameters.clone(),result:f.result,
        locals:Vec::new(),statements:vec![FloatStmt::Return(f.expression.clone())],
    }).collect();
    emit_float_bodies(&bodies)
}
/// Emit typed SSE values and ordered straight-line FP local updates.
/// Local arithmetic is evaluated once and kept in explicit Cranelift SSA
/// variables, rather than substituting or repeating the source expressions.
pub fn emit_float_bodies(functions:&[FloatBodyFunction])
    ->Result<Vec<u8>,CodegenError> {
    let scalar:Vec<_>=functions.iter().map(|f|ScalarFloatBody {
        name:f.name.clone(),
        parameters:f.parameters.iter().copied().map(ScalarType::Float).collect(),
        result:ScalarType::Float(f.result),
        locals:f.locals.iter().copied().map(ScalarType::Float).collect(),
        statements:f.statements.clone(),
    }).collect();
    emit_scalar_float_bodies(&scalar)
}

/// Prevent compiler builtin and non-C symbol names from entering the
/// ordinary imported-function ABI path without verified special semantics.
fn safe_scalar_external_name(name:&str)->bool {
    let b=name.as_bytes();
    !b.is_empty() && !name.starts_with("__") &&
    (b[0].is_ascii_alphabetic()||b[0]==b'_') &&
    b[1..].iter().all(|c|c.is_ascii_alphanumeric()||*c==b'_')
}
/// References actually needed by one function. Keep these borrowed from the
/// validated body rather than declaring every module symbol in every function.
#[derive(Default)]
struct FpReferences<'a> {
    functions:std::collections::HashSet<&'a str>,
    globals:std::collections::HashSet<crate::SymbolId>,
}
fn record_pointer_globals(pointer:&PointerSource,references:&mut FpReferences) {
    if let PointerSource::AddressedGlobal {symbol,..}=pointer {
        references.globals.insert(*symbol);
    }
}
fn record_place_globals(place:&FloatPlace,references:&mut FpReferences) {
    match place {
        FloatPlace::Local(_)=>{},
        FloatPlace::Global(symbol)=>{references.globals.insert(*symbol);},
        FloatPlace::Pointer(pointer)=>
            record_pointer_globals(pointer,references),
        FloatPlace::Indexed {pointer,..}=>
            record_pointer_globals(pointer,references),
    }
}
/// Prevalidate all source-authorized external prototypes before ELF emission.
fn validate_fp_calls_stmts<'a>(
    stmts:&'a [FloatStmt],
    declarations:&HashMap<String,(Vec<ScalarType>,ScalarType)>,
    imports:&mut HashMap<String,(Vec<ScalarType>,ScalarType)>,
    source_imports:bool,
)->Result<FpReferences<'a>,CodegenError> {
    // Explicit worklist preserves preorder validation, including the source
    // order of external prototype conflicts. No recursive Rust stack use.
    enum Task<'a> {
        Expr(&'a FloatExpr),
        Cond(&'a FloatCondition),
        Stmts(&'a [FloatStmt]),
    }
    let mut references=FpReferences::default();
    let mut pending=vec![Task::Stmts(stmts)];
    fn push_args<'a>(pending:&mut Vec<Task<'a>>,args:&'a [ScalarCallArg]) {
        for arg in args.iter().rev() {
            if let ScalarCallArg::Float(e)=arg {pending.push(Task::Expr(e));}
        }
    }
    while let Some(task)=pending.pop() {
        match task {
            Task::Cond(c)=>{
                pending.push(Task::Expr(&c.right));
                pending.push(Task::Expr(&c.left));
            }
            Task::Expr(expr)=>match expr {
                FloatExpr::Call {callee,parameters,return_type,arguments}=>{
                    let declared=declarations.get(callee)
                        .ok_or_else(||reject("FP direct call has no defined routine"))?;
                    if declared.0!=*parameters ||
                        declared.1!=ScalarType::Float(*return_type) ||
                        arguments.len()!=parameters.len() {
                        return Err(reject("FP direct call signature differs from defined routine"));
                    }
                    references.functions.insert(callee.as_str());
                    push_args(&mut pending,arguments);
                }
                FloatExpr::CallExternal {callee,parameters,return_type,arguments}=>{
                    if !source_imports || !safe_scalar_external_name(callee) ||
                        declarations.contains_key(callee) ||
                        arguments.len()!=parameters.len() ||
                        parameters.iter().any(|ty|matches!(ty,ScalarType::FunctionPointer(_))) {
                        return Err(reject("FP external call lacks an authorized C prototype"));
                    }
                    let sig=(parameters.clone(),ScalarType::Float(*return_type));
                    if let Some(previous)=imports.get(callee) {
                        if previous!=&sig {
                            return Err(reject("conflicting native FP external-call prototypes"));
                        }
                    } else {imports.insert(callee.clone(),sig);}
                    references.functions.insert(callee.as_str());
                    push_args(&mut pending,arguments);
                }
                FloatExpr::CallIndirect {pointer,arguments,..}=>{
                    record_pointer_globals(pointer,&mut references);
                    push_args(&mut pending,arguments);
                }
                FloatExpr::Conditional {condition,yes,no}=>{
                    pending.push(Task::Expr(no));
                    pending.push(Task::Expr(yes));
                    pending.push(Task::Cond(condition));
                }
                FloatExpr::Neg(e)|FloatExpr::Convert(_,e)=>pending.push(Task::Expr(e)),
                FloatExpr::Add(a,b)|FloatExpr::Sub(a,b)|
                FloatExpr::Mul(a,b)|FloatExpr::Div(a,b)=>{
                    pending.push(Task::Expr(b));
                    pending.push(Task::Expr(a));
                }
                FloatExpr::ExternalGlobal {symbol,..}=>{references.globals.insert(*symbol);}
                FloatExpr::LoadIndexed {pointer,..}=>
                    record_pointer_globals(pointer,&mut references),
                FloatExpr::CompoundStore {place,value,..}=>{
                    record_place_globals(place,&mut references);
                    pending.push(Task::Expr(value));
                }
                FloatExpr::UpdateStore {place,..}=>
                    record_place_globals(place,&mut references),
                FloatExpr::Parameter(_)|FloatExpr::IntegerParameterCast {..}|
                FloatExpr::IntegerConstantCast {..}|FloatExpr::IntegerLocalCast {..}|
                FloatExpr::Local(_)|
                FloatExpr::LoadPointerParameter {..}|FloatExpr::LoadPointerLocal {..}|
                FloatExpr::Constant32(_)|FloatExpr::Constant64(_)=>{},
            },
            Task::Stmts(stmts)=>{
                let Some((stmt,tail))=stmts.split_first() else {continue;};
                if !tail.is_empty() {pending.push(Task::Stmts(tail));}
                match stmt {
                    FloatStmt::Assign(_,e)|FloatStmt::Return(e)|
                    FloatStmt::ReturnInteger(e,_)|FloatStmt::Eval(e)=>
                        pending.push(Task::Expr(e)),
                    FloatStmt::StoreGlobal {symbol,value,..}=>{
                        references.globals.insert(*symbol);
                        pending.push(Task::Expr(value));
                    }
                    FloatStmt::StoreIndexed {pointer,value,..}=>{
                        record_pointer_globals(pointer,&mut references);
                        pending.push(Task::Expr(value));
                    }
                    FloatStmt::StorePointerParameter {value,..}|
                    FloatStmt::StorePointerLocal {value,..}=>
                        pending.push(Task::Expr(value)),
                    FloatStmt::ReturnIndirectInteger {arguments,..}=>push_args(&mut pending,arguments),
                    FloatStmt::IfReturn(cond,yes,no)=>{
                        pending.push(Task::Expr(no));
                        pending.push(Task::Expr(yes));
                        pending.push(Task::Cond(cond));
                    }
                    FloatStmt::IfAssign(cond,yes,no)=>{
                        for (_,e) in yes.iter().chain(no).rev() {
                            pending.push(Task::Expr(e));
                        }
                        pending.push(Task::Cond(cond));
                    }
                    FloatStmt::IfBlock(cond,yes,no)=>{
                        pending.push(Task::Stmts(no));
                        pending.push(Task::Stmts(yes));
                        pending.push(Task::Cond(cond));
                    }
                    FloatStmt::While(cond,body)=>{
                        pending.push(Task::Stmts(body));
                        pending.push(Task::Cond(cond));
                    }
                    FloatStmt::DoWhile(body,cond)=>{
                        pending.push(Task::Cond(cond));
                        pending.push(Task::Stmts(body));
                    }
                    FloatStmt::For {init,condition,increment,body}=>{
                        pending.push(Task::Stmts(increment));
                        pending.push(Task::Stmts(body));
                        if let Some(cond)=condition {pending.push(Task::Cond(cond));}
                        pending.push(Task::Stmts(init));
                    }
                    FloatStmt::AssignDataPointer {source,..}=>
                        record_pointer_globals(source,&mut references),
                    FloatStmt::AssignPointer {source,..}=>
                        record_pointer_globals(source,&mut references),
                    FloatStmt::AssignInteger {..}|
                    FloatStmt::Break|FloatStmt::Continue=>{},
                }
            }
        }
    }
    Ok(references)
}
fn emit_scalar_float_bodies(functions:&[ScalarFloatBody])
    ->Result<Vec<u8>,CodegenError> {
    emit_scalar_float_bodies_internal(functions,false)
}
fn emit_scalar_float_bodies_internal(
    functions:&[ScalarFloatBody],source_imports:bool,
)->Result<Vec<u8>,CodegenError> {
    emit_scalar_float_bodies_with_globals(functions,source_imports,&[])
}
fn emit_scalar_float_bodies_with_globals(
    functions:&[ScalarFloatBody],source_imports:bool,
    globals:&[FpScalarGlobal],
)->Result<Vec<u8>,CodegenError> {
    if functions.is_empty(){return Err(reject("empty FP function set"));}
    let mut flags=settings::builder();
    flags.set("opt_level","speed")
        .map_err(|e|CodegenError::Backend(e.to_string()))?;
    flags.set("tls_model","elf_gd")
        .map_err(|e|CodegenError::Backend(e.to_string()))?;
    let isa=cranelift_codegen::isa::lookup_by_name(target::ABI.isa_name())
        .map_err(|e|CodegenError::UnsupportedTarget(e.to_string()))?
        .finish(settings::Flags::new(flags))
        .map_err(|e|CodegenError::UnsupportedTarget(e.to_string()))?;
    let obj=ObjectBuilder::new(isa,"edgcpp_float",
        cranelift_module::default_libcall_names())
        .map_err(|e|CodegenError::Backend(e.to_string()))?;
    let mut module=ObjectModule::new(obj);
    if !source_imports && !globals.is_empty() {
        return Err(reject("standalone FP API cannot import unsourced global data"));
    }
    let mut global_ids=HashMap::new();
    let mut global_names=std::collections::HashSet::new();
    for g in globals {
        if !safe_scalar_external_name(&g.name) ||
            !global_names.insert(g.name.clone()) ||
            global_ids.contains_key(&g.symbol) ||
            !matches!(g.linkage,Linkage::Import|Linkage::Local|Linkage::Export) {
            return Err(reject("invalid or duplicate checked FP data symbol"));
        }
        let id=module.declare_data(&g.name,g.linkage,true,g.tls)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        global_ids.insert(g.symbol,(id,g.ty));
    }
    // Source-owned definitions have real ELF storage: .data for exact
    // IEEE bit images, .bss for tentative/uninitialized objects.
    for g in globals {
        if g.linkage==Linkage::Import {
            if g.initializer.is_some() {
                return Err(reject("imported FP global cannot own initializer"));
            }
            continue;
        }
        let id=global_ids.get(&g.symbol).ok_or_else(||
            reject("FP data definition was not declared"))?.0;
        let mut data=cranelift_module::DataDescription::new();
        let bytes=match g.ty {FloatType::F32=>4usize,FloatType::F64=>8usize};
        data.set_align(bytes as u64);
        if let Some(image)=&g.initializer {
            if image.len()!=bytes {
                return Err(reject("FP global initializer native width mismatch"));
            }
            data.define(image.clone().into_boxed_slice());
        } else {
            data.define_zeroinit(bytes);
        }
        module.define_data(id,&data)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
    }
    let mut declared=HashMap::new();
    for f in functions {
        if declared.insert(f.name.clone(),
            (f.parameters.clone(),f.result)).is_some() {
            return Err(reject("duplicate scalar routine definition"));
        }
    }
    let mut imports=HashMap::new();
    let mut references=Vec::with_capacity(functions.len());
    for f in functions {
        references.push(validate_fp_calls_stmts(&f.statements,&declared,&mut imports,
            source_imports)?);
    }
    // Every import has been checked against actual EDG callsites, target
    // classes and local definitions; no unknown extern is silently emitted.
    let mut function_ids=HashMap::new();
    for (name,(params,ret)) in &imports {
        let mut sig=module.make_signature();
        for ty in params {sig.params.push(AbiParam::new(ty.machine()));}
        sig.returns.push(AbiParam::new(ret.machine()));
        let id=module.declare_function(name,Linkage::Import,&sig)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        function_ids.insert(name.as_str(),id);
    }
    let mut exports=Vec::new();
    for f in functions {
        checked_scalar_passing_plan(&f.parameters,f.result)?;
        if f.name.is_empty()||f.name.contains('\0') {
            return Err(reject("invalid FP function name or variable count"));
        }
        checked_fp_function_resources(
            f.parameters.len(), f.locals.len(), f.statements.len(),
        )?;
        let checked=check_fp_statements(&f.statements,f,
            vec![false;f.locals.len()])?;
        if checked.normal.is_some() {
            return Err(reject("FP function has reachable fallthrough without return"));
        }
        let mut sig=module.make_signature();
        for ty in &f.parameters {sig.params.push(AbiParam::new(ty.machine()));}
        sig.returns.push(AbiParam::new(f.result.machine()));
        let id=module.declare_function(&f.name,Linkage::Export,&sig)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        exports.push(id);
        function_ids.insert(f.name.as_str(),id);
    }
    for ((f,id),used) in functions.iter().zip(exports.iter().copied()).zip(references) {
        let mut ctx=module.make_context();
        for ty in &f.parameters {
            ctx.func.signature.params.push(AbiParam::new(ty.machine()));
        }
        ctx.func.signature.returns.push(AbiParam::new(f.result.machine()));
        // Module declarations are complete, so forward and recursive calls
        // still resolve. Per-function declarations scale with actual uses.
        let mut names:Vec<_>=used.functions.into_iter().collect();
        names.sort_unstable();
        let mut refs=HashMap::with_capacity(names.len());
        for name in names {
            let id=*function_ids.get(name)
                .ok_or_else(||reject("missing validated FP routine declaration"))?;
            refs.insert(name.to_owned(),module.declare_func_in_func(id,&mut ctx.func));
        }
        let mut symbols:Vec<_>=used.globals.into_iter().collect();
        symbols.sort_unstable_by_key(|symbol|symbol.0);
        let mut global_refs=FpGlobalRefs::with_capacity(symbols.len());
        for symbol in symbols {
            let (id,ty)=*global_ids.get(&symbol)
                .ok_or_else(||reject("missing validated FP data declaration"))?;
            global_refs.insert(symbol,(module.declare_data_in_func(id,&mut ctx.func),ty));
        }
        let mut fctx=FunctionBuilderContext::new();
        {
            let mut fb=FunctionBuilder::new(&mut ctx.func,&mut fctx);
            let entry=fb.create_block();
            fb.append_block_params_for_function_params(entry);
            fb.switch_to_block(entry);
            fb.seal_block(entry);
            let params=fb.block_params(entry).to_vec();
            let vars:Vec<_>=f.locals.iter().enumerate().map(|(i,ty)|{
                let var=Variable::from_u32(i as u32);
                fb.declare_var(var,ty.machine());
                if let ScalarType::StackFloat(t)=ty {
                    let (bytes,log2_align)=match t {
                        FloatType::F32=>(4,2),
                        FloatType::F64=>(8,3),
                    };
                    let slot=fb.create_sized_stack_slot(
                        cranelift_codegen::ir::StackSlotData::new(
                            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                            bytes,log2_align));
                    let address=fb.ins().stack_addr(types::I64,slot,0);
                    fb.def_var(var,address);
                }
                var
            }).collect();
            if emit_fp_statements(&f.statements,&mut fb,&params,&f.parameters,
                &vars,&f.locals,&refs,&global_refs)? {
                return Err(reject("FP emission ended with a reachable fallthrough"));
            }
            fb.finalize();
        }
        module.define_function(id,&mut ctx)
            .map_err(|e|CodegenError::Backend(e.to_string()))?;
        module.clear_context(&mut ctx);
    }
    module.finish().emit().map_err(|e|CodegenError::Backend(e.to_string()))
}

/// EDG's native standard-float metadata is authoritative. A same-sized
/// extended or long-double type must never enter this SSE ABI path.
fn type_from_edg(il:&Il,id:crate::TypeId)->Result<FloatType,CodegenError> {
    let canonical=super::canonical_abi_type(il,id)?;
    let info=il.c_float_types.iter().find(|t|t.id==canonical)
        .ok_or_else(||reject("EDG type is not standard C float/double"))?;
    let layout=il.type_object_sizes.iter().find(|t|t.owner==canonical)
        .ok_or_else(||reject("EDG FP type has no native layout"))?;
    checked_float_layout(info.bits,layout.bytes,layout.alignment)
}
fn checked_float_layout(bits:u8,bytes:u64,alignment:u64)->Result<FloatType,CodegenError> {
    match (bits,bytes,alignment) {
        (32,4,4)=>Ok(FloatType::F32),
        (64,8,8)=>Ok(FloatType::F64),
        _=>Err(reject("EDG FP width/alignment does not match x86-64 SysV")),
    }
}
/// Validate that a checked FP global/TLS/static-local object is in scope for
/// the current routine. Ownership comes from checked native metadata only.
fn checked_fp_global_in_routine(
    ctx:&FpSourceCtx<'_>,symbol:crate::SymbolId,ty:FloatType,
)->Result<(),CodegenError> {
    let (_,actual,_,_,_)=ctx.metadata.global(symbol)?;
    if actual!=ty {
        return Err(reject("FP addressed global pointee type mismatch"));
    }
    let storage=super::checked_global_storage(ctx.metadata.il,symbol)?;
    if storage.local_static {
        let mut owners=ctx.metadata.il.static_local_owners.iter()
            .filter(|owner|owner.symbol==symbol);
        let owner=owners.next().ok_or_else(||
            reject("FP function-local static lacks native owner"))?;
        if owners.next().is_some() {
            return Err(reject("FP function-local static has ambiguous native owner"));
        }
        if owner.routine!=ctx.routine {
            return Err(reject("FP function-local static referenced outside owning routine"));
        }
    }
    Ok(())
}
fn constant_address_proof<'a>(
    il:&'a Il,function:&str,statement_path:&str,path:&str,
)->Result<&'a crate::ConstantAddress,CodegenError> {
    let mut matches=il.constant_addresses.iter().filter(|address|
        address.function==function && address.statement_path==statement_path &&
        address.path==path);
    let proof=matches.next().ok_or_else(||
        reject("FP address-of object lacks native constant address proof"))?;
    if matches.next().is_some() {
        return Err(reject("ambiguous native FP constant address proof"));
    }
    Ok(proof)
}
fn pointer_source_from_addressed_object(
    ctx:&FpSourceCtx<'_>,symbol:crate::SymbolId,byte_offset:i64,ty:FloatType,
)->Result<PointerSource,CodegenError> {
    if byte_offset!=0 {
        return Err(reject("FP address-of object has unsupported byte offset"));
    }
    let in_params=ctx.params.contains_key(&symbol);
    let local=ctx.locals.get(&symbol).copied();
    let global=ctx.metadata.global_variables.contains_key(&symbol);
    match (in_params,local,global) {
        (true,..)=>
            Err(reject("address-of FP formal storage is unsupported")),
        (false,Some(index),false)=>{
            if ctx.local_types[index]!=ScalarType::StackFloat(ty) {
                return Err(reject("address-of FP local is not memory-backed"));
            }
            Ok(PointerSource::AddressedLocal(index))
        }
        (false,None,true)=>{
            checked_fp_global_in_routine(ctx,symbol,ty)?;
            Ok(PointerSource::AddressedGlobal {symbol,ty})
        }
        (false,Some(_),true)=>
            Err(reject("ambiguous FP address-of object storage identity")),
        _=>Err(reject("address-of FP object is not a checked local or global")),
    }
}
/// Resolve a direct checked pointer formal. No computed addresses, local
/// pointer variables, casts or other memory provenance are accepted.
/// Source-owned direct C data pointer variable, only a formal or a checked
/// nonescaping automatic pointer SSA value. Never infer provenance from C
/// address constants, pointer arithmetic, casts or global pointer storage.
fn source_fp_data_pointer_value(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,ty:FloatType,
)->Result<PointerSource,CodegenError> {
    let expr=ctx.graph.expression(id).ok_or_else(||
        reject("FP data pointer expression has no source identity"))?;
    // EDG folds source-owned `&global` into a ck_address constant with a
    // separate native record 48 proof keyed by the exact expression path.
    if expr.data.constant_kind.is_some() {
        if !expr.operands.is_empty() {
            return Err(reject("FP address constant cannot carry operands"));
        }
        if ctx.metadata.data_pointer(expr.data.type_id.ok_or_else(||
            reject("FP address constant lacks native pointer type"))?)?!=ty {
            return Err(reject("FP address constant pointer pointee mismatch"));
        }
        let proof=constant_address_proof(ctx.metadata.il,
            &expr.data.function,&expr.data.statement_path,&expr.data.path)?;
        return pointer_source_from_addressed_object(
            ctx,proof.symbol,proof.byte_offset,ty);
    }
    // EDG native &object (op 43) for a checked automatic or
    // global/TLS/static-local F32/F64 object. Never infer a computed address.
    if super::semantic(2,expr.data.kind)==3 &&
        expr.data.operator.is_some_and(|op|super::semantic(3,op)==43) &&
        expr.operands.len()==1 {
        if ctx.metadata.data_pointer(expr.data.type_id.ok_or_else(||
            reject("address-of FP local lacks native pointer type"))?)?!=ty {
            return Err(reject("address-of FP local pointee type mismatch"));
        }
        let operand=ctx.graph.expression(expr.operands[0]).ok_or_else(||
            reject("address-of FP local missing source object"))?;
        if super::semantic(2,operand.data.kind)!=2 ||
            !operand.operands.is_empty() || operand.data.constant_kind.is_some() ||
            ctx.metadata.scalar(operand.data.type_id.ok_or_else(||
                reject("address-of FP local lacks object type"))?)?!=ScalarType::Float(ty) {
            return Err(reject("address-of expression is not a native FP local object"));
        }
        let symbol=operand.data.symbol_id.ok_or_else(||
            reject("address-of FP local has no native symbol"))?;
        return pointer_source_from_addressed_object(ctx,symbol,0,ty);
    }
    if super::semantic(2,expr.data.kind)!=2 ||
        expr.data.constant_kind.is_some() || !expr.operands.is_empty() {
        return Err(reject("FP pointer value must be an unmodified typed variable"));
    }
    let symbol=expr.data.symbol_id.ok_or_else(||
        reject("FP data pointer source has no native symbol"))?;
    if ctx.metadata.data_pointer(expr.data.type_id.ok_or_else(||
        reject("FP pointer expression has no native type"))?)?!=ty {
        return Err(reject("FP pointer expression native pointee mismatch"));
    }
    let source=if let Some(i)=ctx.params.get(&symbol).copied() {
        PointerSource::Parameter(i)
    } else if let Some(i)=ctx.locals.get(&symbol).copied() {
        PointerSource::Local(i)
    } else {
        return Err(reject("FP data pointer source is not a checked formal/local"));
    };
    if data_pointer_source_type(source,ctx.param_types,ctx.local_types)?!=ty {
        return Err(reject("FP data pointer variable native ABI mismatch"));
    }
    Ok(source)
}
/// Resolve a native C pointer subscript without inventing pointer
/// arithmetic or accepting an arbitrary integer expression.  The pointer
/// must be the original checked scalar FP formal/local/addressed scalar;
/// the integer must be a direct I32/I64 formal or bit-exact constant.
fn source_fp_subscript_index(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,
)->Result<FpIndex,CodegenError> {
    let expr=ctx.graph.expression(id).ok_or_else(||
        reject("FP indexed access lacks EDG integer expression"))?;
    let ty=ctx.metadata.scalar(expr.data.type_id.ok_or_else(||
        reject("FP subscript index lacks native type"))?)?;
    match source_fp_integer_value(ctx,id,ty)? {
        FpIntegerSource::Parameter(parameter)=>Ok(FpIndex::Parameter {parameter,ty}),
        FpIntegerSource::Local(local)=>Ok(FpIndex::Local {local,ty}),
        FpIntegerSource::Constant {bits,ty}=>Ok(FpIndex::Constant {bits,ty}),
    }
}
fn source_fp_place(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,ty:FloatType,
)->Result<FloatPlace,CodegenError> {
    let node=ctx.graph.expression(id).ok_or_else(||
        reject("FP compound/update lvalue has no source identity"))?;
    if ctx.metadata.float(node.data.type_id.ok_or_else(||
        reject("FP compound/update lvalue lacks native type"))?)?!=ty {
        return Err(reject("FP compound/update lvalue native type mismatch"));
    }
    if super::semantic(2,node.data.kind)==3 {
        let op=node.data.operator.map(|v|super::semantic(3,v)).unwrap_or(0);
        if op==11 && node.operands.len()==1 {
            return source_fp_place(ctx,node.operands[0],ty);
        }
        if op==44 && node.operands.len()==1 {
            let source=source_fp_data_pointer_value(ctx,node.operands[0],ty)?;
            return Ok(match source {
                PointerSource::AddressedLocal(local)=>FloatPlace::Local(local),
                PointerSource::AddressedGlobal {symbol,..}=>FloatPlace::Global(symbol),
                PointerSource::Parameter(_)|PointerSource::Local(_)=>
                    FloatPlace::Pointer(source),
            });
        }
        if op==45 && node.operands.len()==2 {
            let (pointer,index)=source_fp_subscript(ctx,id,ty)?;
            return Ok(FloatPlace::Indexed {pointer,index});
        }
        return Err(reject("FP compound/update lvalue is not checked storage"));
    }
    if super::semantic(2,node.data.kind)!=2 ||
        !node.operands.is_empty() || node.data.constant_kind.is_some() {
        return Err(reject("FP compound/update lvalue is not direct or indirect storage"));
    }
    let symbol=node.data.symbol_id.ok_or_else(||
        reject("FP compound/update lvalue lacks native symbol"))?;
    if ctx.params.contains_key(&symbol) {
        return Err(reject("FP compound/update formal storage is unsupported"));
    }
    if let Some(local)=ctx.locals.get(&symbol).copied() {
        if ctx.metadata.global_variables.contains_key(&symbol) {
            return Err(reject("ambiguous FP compound/update storage identity"));
        }
        let checked=match ctx.local_types[local] {
            ScalarType::StackFloat(t)|ScalarType::Float(t)=>t,
            _=>return Err(reject("FP compound/update local is not a typed FP value")),
        };
        if checked!=ty {
            return Err(reject("FP compound/update local storage type mismatch"));
        }
        return Ok(FloatPlace::Local(local));
    }
    if ctx.metadata.global_variables.contains_key(&symbol) {
        checked_fp_global_in_routine(ctx,symbol,ty)?;
        return Ok(FloatPlace::Global(symbol));
    }
    Err(reject("FP compound/update lvalue is not checked storage"))
}
fn source_fp_subscript(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,ty:FloatType,
)->Result<(PointerSource,FpIndex),CodegenError> {
    let node=ctx.graph.expression(id)
        .ok_or_else(||reject("FP subscript has no EDG source node"))?;
    if super::semantic(2,node.data.kind)!=3 ||
        node.data.operator.map(|op|super::semantic(3,op))!=Some(45) ||
        node.operands.len()!=2 || node.data.constant_kind.is_some() ||
        ctx.metadata.float(node.data.type_id.ok_or_else(||
            reject("FP indexed lvalue has no native result type"))?)?!=ty {
        return Err(reject("FP indexed lvalue is not a checked C subscript"));
    }
    let left=ctx.graph.expression(node.operands[0]).ok_or_else(||
        reject("FP subscript left operand missing"))?;
    let right=ctx.graph.expression(node.operands[1]).ok_or_else(||
        reject("FP subscript right operand missing"))?;
    let left_ty=ctx.metadata.scalar(left.data.type_id.ok_or_else(||
        reject("FP subscript left operand has no type"))?)?;
    let right_ty=ctx.metadata.scalar(right.data.type_id.ok_or_else(||
        reject("FP subscript right operand has no type"))?)?;
    let (p,i)=match (left_ty,right_ty) {
        (ScalarType::DataPointer(p),ScalarType::Int {bits:32|64,..})
            if p==ty=>(node.operands[0],node.operands[1]),
        (ScalarType::Int {bits:32|64,..},ScalarType::DataPointer(p))
            if p==ty=>(node.operands[1],node.operands[0]),
        _=>return Err(reject("FP subscript does not have one exact pointer and INTEGER")),
    };
    let pointer=source_fp_data_pointer_value(ctx,p,ty)?;
    let index=source_fp_subscript_index(ctx,i)?;
    checked_fp_index(&index,ctx.param_types,ctx.local_types)?;
    Ok((pointer,index))
}
fn source_fp_pointer_formal(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,ty:FloatType,
)->Result<usize,CodegenError> {
    let expr=ctx.graph.expression(id).ok_or_else(||
        reject("FP pointer operand has no owned EDG expression"))?;
    if super::semantic(2,expr.data.kind)!=2 ||
        expr.data.constant_kind.is_some() || !expr.operands.is_empty() {
        return Err(reject("FP memory pointer must be an unchanged formal"));
    }
    let symbol=expr.data.symbol_id.ok_or_else(||
        reject("FP memory pointer formal has no symbol"))?;
    let n=ctx.params.get(&symbol).copied().ok_or_else(||
        reject("FP memory load/store pointer not a source formal"))?;
    if ctx.param_types[n]!=ScalarType::DataPointer(ty) ||
        ctx.metadata.data_pointer(expr.data.type_id.ok_or_else(||
            reject("FP memory pointer operand missing native type"))?)?!=ty {
        return Err(reject("FP memory pointer source pointee mismatch"));
    }
    Ok(n)
}
/// EDG may assign separate native type identities to a function designator
/// Only an unmodified EDG formal or automatic local can provide a callable
/// pointer SSA value; aliases, casts, data-pointer coercions and memory loads
/// require a separate provenance and lifetime model.
fn pointer_source_from_edg(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,
)->Result<(PointerSource,crate::TypeId),CodegenError> {
    let expr=ctx.graph.expression(id)
        .ok_or_else(||reject("callable pointer value missing EDG expression"))?;
    if super::semantic(2,expr.data.kind)!=2 ||
        !expr.operands.is_empty() || expr.data.constant_kind.is_some() {
        return Err(reject("function-pointer value must be direct checked variable"));
    }
    let symbol=expr.data.symbol_id.ok_or_else(||
        reject("function-pointer value has no native EDG symbol"))?;
    let ty=match ctx.metadata.scalar(expr.data.type_id
        .ok_or_else(||reject("function-pointer value lacks native type"))?)? {
        ScalarType::FunctionPointer(ty)=>ty,
        _=>return Err(reject("source expression is not callable-pointer typed")),
    };
    let source=if let Some(i)=ctx.params.get(&symbol).copied() {
        PointerSource::Parameter(i)
    } else if let Some(i)=ctx.locals.get(&symbol).copied() {
        PointerSource::Local(i)
    } else {
        return Err(reject("global, computed or nonlocal function-pointer unsupported"));
    };
    if pointer_source_type(source,ctx.param_types,ctx.local_types)?!=ty {
        return Err(reject("function-pointer value differs from native symbol ABI"));
    }
    Ok((source,ty))
}
/// Source-owned named C FP object import, never an arbitrary memory address.
/// Recognize source-verified C F32/F64 types without treating arbitrary
/// FP-sized native types (long double, SIMD, complex) as IEEE scalar data.
pub(super) fn is_standard_fp_global_type(il:&Il,symbol:crate::SymbolId)->bool {
    il.symbol_types.iter().find(|entry|entry.symbol==symbol)
        .is_some_and(|entry|type_from_edg(il,entry.ty).is_ok())
}

// Reused by the integer CFG emitter for unreferenced, externally visible
// C float/double definitions that still need an ELF data symbol.
type FpGlobalImage=(String,FloatType,Linkage,bool,Option<Vec<u8>>);
fn checked_fp_global_image(
    storage:super::CheckedGlobalStorage,declared:crate::TypeId,
    ty:FloatType,images:Option<Option<&crate::GlobalFloatInitializer>>,
)->Result<FpGlobalImage,CodegenError> {
    if !safe_scalar_external_name(&storage.name) {
        return Err(reject("FP global has unsafe/non-C symbol name"));
    }
    if storage.local_static && storage.linkage!=2 {
        return Err(reject("FP function-local static needs internal linkage"));
    }
    let initializer=if storage.explicit_initializer {
        let image=images.ok_or_else(||
            reject("explicit FP global initializer lacks exact native IEEE image"))?
            .ok_or_else(||reject("ambiguous native FP global initializer image"))?;
        let width=match ty {FloatType::F32=>32,FloatType::F64=>64};
        if image.ty!=declared || u32::from(image.width)!=width {
            return Err(reject("FP global initializer native type/width mismatch"));
        }
        Some(image.bits.to_le_bytes()[..(width/8) as usize].to_vec())
    } else {
        if images.is_some() {
            return Err(reject("native FP global image without explicit definition"));
        }
        None
    };
    let linkage=match storage.linkage {
        1 if storage.explicit_initializer=>Linkage::Export,
        1=>Linkage::Import,2=>Linkage::Local,3=>Linkage::Export,
        _=>return Err(reject("unknown FP global storage linkage")),
    };
    Ok((storage.name,ty,linkage,storage.tls,initializer))
}
pub(super) fn source_fp_global(
    il:&Il,symbol:crate::SymbolId,
)->Result<FpGlobalImage,CodegenError> {
    let storage=super::checked_global_storage(il,symbol)?;
    let declared=il.symbol_types.iter().find(|s|s.symbol==symbol)
        .ok_or_else(||reject("FP global declaration has no native source type"))?.ty;
    check_plain_fp_local(il,declared)?;
    let ty=type_from_edg(il,declared)?;
    let mut images=il.global_float_initializers.iter().filter(|v|v.symbol==symbol);
    let image=images.next().map(|image|if images.next().is_some() {None} else {Some(image)});
    checked_fp_global_image(storage,declared,ty,image)
}
// Native FP metadata is immutable for one compilation. Cache only successful
// type checks; an unsupported or malformed type keeps its original diagnostic.
type NativeTypeCache<T>=std::cell::RefCell<HashMap<crate::TypeId,T>>;
fn cached_native_type<T:Clone>(
    cache:&NativeTypeCache<T>,id:crate::TypeId,
    check:impl FnOnce()->Result<T,CodegenError>,
)->Result<T,CodegenError> {
    if let Some(value)=cache.borrow().get(&id) {return Ok(value.clone());}
    let value=check()?;
    cache.borrow_mut().insert(id,value.clone());
    Ok(value)
}
// For records with exact identity witnesses, a duplicate is different from
// an absent record. Preserve that distinction rather than picking a winner.
fn index_exact<K:std::hash::Hash+Eq,V>(
    map:&mut HashMap<K,Option<V>>,key:K,value:V,
) {
    map.entry(key).and_modify(|entry|*entry=None).or_insert(Some(value));
}
type NativeFpSignature=(Vec<ScalarType>,ScalarType);
struct FpMetadata<'a> {
    il:&'a Il,
    scalar:NativeTypeCache<ScalarType>,
    float:NativeTypeCache<FloatType>,
    data_pointer:NativeTypeCache<FloatType>,
    function_pointer:NativeTypeCache<(crate::TypeId,crate::TypeId)>,
    canonical:NativeTypeCache<crate::TypeId>,
    signatures:NativeTypeCache<NativeFpSignature>,
    // Built only if the source actually uses a callable pointer.
    callable_representatives:std::cell::OnceCell<HashMap<NativeFpSignature,crate::TypeId>>,
    details:HashMap<crate::TypeId,&'a crate::TypeDetail>,
    plain:NativeTypeCache<()>,
    routine_symbols:HashMap<crate::SymbolId,&'a crate::Symbol>,
    global_variables:HashMap<crate::SymbolId,Option<&'a crate::GlobalVariable>>,
    global_initializers:HashMap<crate::SymbolId,Option<&'a crate::GlobalFloatInitializer>>,
    global_images:std::cell::RefCell<HashMap<crate::SymbolId,FpGlobalImage>>,
    float_types:HashMap<crate::TypeId,&'a crate::CFloatType>,
    integer_types:HashMap<crate::TypeId,&'a crate::CIntegerType>,
    layouts:HashMap<crate::TypeId,&'a crate::TypeObjectSize>,
    symbol_types:HashMap<crate::SymbolId,crate::TypeId>,
    types:HashMap<crate::TypeId,&'a crate::TypeDef>,
    prototypes:HashMap<crate::TypeId,&'a crate::FunctionSignature>,
    parameters:HashMap<crate::TypeId,Vec<&'a crate::TypeParameter>>,
    definitions:std::collections::HashSet<&'a str>,
    declarations:std::collections::HashSet<&'a str>,
    literals:HashMap<(&'a str,&'a str,&'a str),Option<&'a crate::FloatConstant>>,
    float_initializers:HashMap<(&'a str,&'a str,crate::SymbolId),Option<&'a crate::FloatInitializer>>,
    integer_initializers:HashMap<(&'a str,&'a str),Option<&'a crate::StatementIntegerInitializer>>,
    transfers:HashMap<(&'a str,&'a str),Option<&'a crate::LoopTransfer>>,
    local_types:HashMap<(crate::SymbolId,crate::SymbolId),crate::TypeId>,
}
impl<'a> FpMetadata<'a> {
    fn new(il:&'a Il)->Self {
        let mut m=Self {
            il,scalar:Default::default(),float:Default::default(),
            data_pointer:Default::default(),function_pointer:Default::default(),
            canonical:Default::default(),signatures:Default::default(),plain:Default::default(),
            callable_representatives:Default::default(),details:HashMap::new(),
            routine_symbols:HashMap::new(),symbol_types:HashMap::new(),types:HashMap::new(),
            global_variables:HashMap::new(),
            global_initializers:HashMap::new(),
            global_images:Default::default(),float_types:HashMap::new(),
            integer_types:HashMap::new(),layouts:HashMap::new(),
            prototypes:HashMap::new(),parameters:HashMap::new(),definitions:Default::default(),
            declarations:Default::default(),literals:HashMap::new(),float_initializers:HashMap::new(),
            integer_initializers:HashMap::new(),transfers:HashMap::new(),local_types:HashMap::new(),
        };
        for symbol in &il.symbols {
            if symbol.kind==1 {m.routine_symbols.entry(symbol.id).or_insert(symbol);}
        }
        for ty in &il.symbol_types {m.symbol_types.entry(ty.symbol).or_insert(ty.ty);}
        for ty in &il.types {m.types.entry(ty.id).or_insert(ty);}
        for detail in &il.type_details {m.details.entry(detail.owner).or_insert(detail);}
        for ty in &il.c_float_types {m.float_types.entry(ty.id).or_insert(ty);}
        for ty in &il.c_integer_types {m.integer_types.entry(ty.id).or_insert(ty);}
        for layout in &il.type_object_sizes {m.layouts.entry(layout.owner).or_insert(layout);}
        for v in &il.global_variables {index_exact(&mut m.global_variables,v.symbol,v);}
        for v in &il.global_float_initializers {index_exact(&mut m.global_initializers,v.symbol,v);}
        for sig in &il.function_signatures {m.prototypes.entry(sig.owner).or_insert(sig);}
        for p in &il.type_parameters {m.parameters.entry(p.owner).or_default().push(p);}
        for p in m.parameters.values_mut() {p.sort_by_key(|p|p.position);}
        for entity in &il.entities {
            if let crate::Entity::Routine {name,has_definition}=entity {
                if *has_definition {m.definitions.insert(name.as_str());}
                else {m.declarations.insert(name.as_str());}
            }
        }
        for c in &il.float_constants {
            index_exact(&mut m.literals,(c.function.as_str(),c.statement_path.as_str(),c.path.as_str()),c);
        }
        for c in &il.float_initializers {
            index_exact(&mut m.float_initializers,(c.function.as_str(),c.statement_path.as_str(),c.symbol),c);
        }
        for c in &il.statement_integer_initializers {
            index_exact(&mut m.integer_initializers,(c.function.as_str(),c.statement_path.as_str()),c);
        }
        for t in &il.loop_transfers {
            index_exact(&mut m.transfers,(t.function.as_str(),t.statement_path.as_str()),t);
        }
        for v in &il.local_variables {m.local_types.entry((v.routine,v.symbol)).or_insert(v.ty);}
        m
    }
    fn global_type(&self,symbol:crate::SymbolId)->Result<FloatType,CodegenError> {
        if let Some(image)=self.global_images.borrow().get(&symbol) {return Ok(image.1);}
        Ok(self.global(symbol)?.1)
    }
    fn global(&self,symbol:crate::SymbolId)->Result<FpGlobalImage,CodegenError> {
        if let Some(image)=self.global_images.borrow().get(&symbol) {return Ok(image.clone());}
        if !self.global_variables.contains_key(&symbol) {
            return Err(reject("FP global is not an EDG-classified file-scope object"));
        }
        let storage=super::checked_global_storage(self.il,symbol)?;
        let declared=*self.symbol_types.get(&symbol)
            .ok_or_else(||reject("FP global declaration has no native source type"))?;
        self.plain(declared)?;
        let ty=self.float(declared)?;
        let image=checked_fp_global_image(storage,declared,ty,
            self.global_initializers.get(&symbol).copied())?;
        self.global_images.borrow_mut().insert(symbol,image.clone());
        Ok(image)
    }
    fn scalar(&self,id:crate::TypeId)->Result<ScalarType,CodegenError> {
        cached_native_type(&self.scalar,id,||{
            if let Ok(t)=self.float(id) {return Ok(ScalarType::Float(t));}
            let canonical=self.canonical(id)?;
            if let Ok((pointer,target))=self.function_pointer(canonical) {
                // Validate the complete scalar signature before normalizing.
                // The signature decoder excludes nested callable classes,
                // so building the representative table cannot re-enter it.
                let signature=self.signature(target)?;
                let representatives=self.callable_representatives.get_or_init(||{
                    let mut representatives=HashMap::<NativeFpSignature,crate::TypeId>::new();
                    for ty in self.types.values() {
                        if super::semantic(4,ty.kind)!=5 || ty.related_role!=Some(1) {continue;}
                        let Ok((candidate,target))=self.function_pointer(ty.id) else {continue;};
                        let Ok(signature)=self.signature(target) else {continue;};
                        representatives.entry(signature).and_modify(|old|{
                            if candidate.0<old.0 {*old=candidate;}
                        }).or_insert(candidate);
                    }
                    representatives
                });
                let representative=representatives.get(&signature).copied().unwrap_or(pointer);
                return Ok(ScalarType::FunctionPointer(representative));
            }
            if let Ok(t)=self.data_pointer(canonical) {return Ok(ScalarType::DataPointer(t));}
            let info=self.integer_types.get(&canonical)
                .ok_or_else(||reject("unsupported mixed scalar parameter ABI type"))?;
            let layout=self.layouts.get(&canonical)
                .ok_or_else(||reject("mixed INTEGER formal lacks native size/alignment"))?;
            if info.is_bool || !matches!(info.bits,32|64) ||
                layout.bytes!=u64::from(info.bits/8) ||
                layout.alignment!=u64::from(info.bits/8) {
                return Err(reject("unsupported mixed integer width or alignment"));
            }
            Ok(ScalarType::Int {bits:info.bits,signed:info.signed})
        })
    }
    fn float(&self,id:crate::TypeId)->Result<FloatType,CodegenError> {
        cached_native_type(&self.float,id,||{
            let canonical=self.canonical(id)?;
            let info=self.float_types.get(&canonical)
                .ok_or_else(||reject("EDG type is not standard C float/double"))?;
            let layout=self.layouts.get(&canonical)
                .ok_or_else(||reject("EDG FP type has no native layout"))?;
            checked_float_layout(info.bits,layout.bytes,layout.alignment)
        })
    }
    fn data_pointer(&self,id:crate::TypeId)->Result<FloatType,CodegenError> {
        cached_native_type(&self.data_pointer,id,||{
            let pointer=self.canonical(id)?;
            let native=self.types.get(&pointer).filter(|t|
                super::semantic(4,t.kind)==5 && t.related_role==Some(1))
                .ok_or_else(||reject("FP memory formal is not a native C pointer"))?;
            let size=self.layouts.get(&pointer)
                .ok_or_else(||reject("FP memory pointer has no native layout"))?;
            if size.bytes!=8 || size.alignment!=8 {
                return Err(reject("FP data pointer does not have the x86-64 SysV layout"));
            }
            let pointee=native.related.ok_or_else(||reject("FP data pointer lacks pointee type"))?;
            self.plain(pointee)?;
            self.float(pointee)
        })
    }
    fn function_pointer(&self,id:crate::TypeId)->Result<(crate::TypeId,crate::TypeId),CodegenError> {
        cached_native_type(&self.function_pointer,id,||{
            let pointer=self.canonical(id)?;
            let ptr=self.types.get(&pointer).filter(|t|
                super::semantic(4,t.kind)==5 && t.related_role==Some(1))
                .ok_or_else(||reject("indirect FP call does not use a function pointer"))?;
            let layout=self.layouts.get(&pointer)
                .ok_or_else(||reject("indirect FP function pointer has no layout"))?;
            if layout.bytes!=8 || layout.alignment!=8 {
                return Err(reject("indirect FP function pointer has non-SysV layout"));
            }
            let target=self.canonical(ptr.related.ok_or_else(||
                reject("FP function pointer has no pointee type"))?)?;
            if !self.types.get(&target).is_some_and(|t|
                super::semantic(4,t.kind)==2 && t.related_role==Some(3)) {
                return Err(reject("FP pointer does not point to a C routine prototype"));
            }
            let proto=self.prototypes.get(&target)
                .ok_or_else(||reject("indirect FP call lacks native prototype"))?;
            if !proto.prototyped || proto.variadic {
                return Err(reject("indirect FP unprototyped/variadic call unsupported"));
            }
            Ok((pointer,target))
        })
    }
    fn canonical(&self,id:crate::TypeId)->Result<crate::TypeId,CodegenError> {
        cached_native_type(&self.canonical,id,||{
            let mut ty=id;
            for _ in 0..=self.types.len() {
                let definition=self.types.get(&ty)
                    .ok_or_else(||reject(format!("missing EDG type {}",ty.0)))?;
                if super::semantic(4,definition.kind)!=3 {return Ok(ty);}
                if definition.related_role!=Some(4) {
                    return Err(reject(format!("malformed EDG typeref {}",ty.0)));
                }
                ty=definition.related.ok_or_else(||reject(format!("unresolved EDG typeref {}",ty.0)))?;
            }
            Err(reject("cyclic EDG typeref"))
        })
    }
    fn signature(&self,id:crate::TypeId)->Result<NativeFpSignature,CodegenError> {
        let ty=self.canonical(id)?;
        let function_ty=if self.types.get(&ty).is_some_and(|t|
            super::semantic(4,t.kind)==2 && t.related_role==Some(3)) {
            ty
        } else {
            self.function_pointer(ty)?.1
        };
        cached_native_type(&self.signatures,function_ty,||{
            let def=self.types.get(&function_ty).filter(|t|
                super::semantic(4,t.kind)==2 && t.related_role==Some(3))
                .ok_or_else(||reject("indirect designator is not a function prototype"))?;
            let prototype=self.prototypes.get(&function_ty)
                .ok_or_else(||reject("indirect designator has no prototype metadata"))?;
            if !prototype.prototyped || prototype.variadic {
                return Err(reject("indirect designator is variadic/unprototyped"));
            }
            let ret_ty=def.related.ok_or_else(||reject("indirect function has no native return type"))?;
            if self.function_pointer(ret_ty).is_ok() {
                return Err(reject("nested pointer result is not a supported callable ABI"));
            }
            let returned=self.scalar(ret_ty)?;
            let declared=self.parameters(function_ty);
            if u32::try_from(declared.len()).is_err() || declared.iter().enumerate()
                .any(|(n,p)|p.position!=n as u32) {
                return Err(reject("indirect function prototype has invalid positions"));
            }
            if declared.iter().any(|p|self.function_pointer(p.ty).is_ok()) {
                return Err(reject("nested function-pointer parameter ABI unsupported"));
            }
            let parameters=declared.iter().map(|p|self.scalar(p.ty)).collect::<Result<Vec<_>,_>>()?;
            Ok((parameters,returned))
        })
    }
    fn plain(&self,id:crate::TypeId)->Result<(),CodegenError> {
        cached_native_type(&self.plain,id,||{
            let mut ty=id;
            for _ in 0..=self.types.len() {
                if let Some(detail)=self.details.get(&ty) {
                    if detail.is_reference || detail.is_rvalue_reference ||
                        detail.qualifiers.unwrap_or(0)!=0 {
                        return Err(reject("qualified/reference FP local needs memory effects"));
                    }
                }
                let t=self.types.get(&ty).ok_or_else(||reject("missing native FP local type"))?;
                if super::semantic(4,t.kind)!=3 {return Ok(());}
                ty=t.related.ok_or_else(||reject("unresolved FP local type alias"))?;
            }
            Err(reject("cyclic FP local type aliases"))
        })
    }
    fn parameters(&self,id:crate::TypeId)->&[&'a crate::TypeParameter] {
        self.parameters.get(&id).map(Vec::as_slice).unwrap_or(&[])
    }
}
/// Source expressions are checked using exact EDG symbol IDs and widths.
struct FpSourceCtx<'a> {
    graph:&'a crate::graph::Graph,
    metadata:&'a FpMetadata<'a>,
    routine:crate::SymbolId,
    params:HashMap<crate::SymbolId,usize>,
    locals:HashMap<crate::SymbolId,usize>,
    param_types:&'a [ScalarType],
    local_types:&'a [ScalarType],
}
/// Decode a source-owned integer constant, never a constant inferred
/// from its printed name or a generic C integer expression. The IL stores
/// unsigned U64 as an i64 bit carrier; do not sign-convert its payload.
fn source_integer_constant(
    ctx:&FpSourceCtx<'_>,node:&crate::graph::ExpressionNode,
    expected:ScalarType,
)->Result<Option<u64>,CodegenError> {
    if node.data.constant_kind.is_none() {return Ok(None);}
    if !node.operands.is_empty() || node.data.symbol_id.is_some() {
        return Err(reject("integer constant has operands or variable identity"));
    }
    let actual=ctx.metadata.scalar(node.data.type_id.ok_or_else(||
        reject("integer literal has no native EDG type"))?)?;
    if actual!=expected {
        return Err(reject("integer literal native type differs from target ABI"));
    }
    let bits=node.data.constant_integer.ok_or_else(||
        reject("integer constant has no exact 64-bit EDG image"))? as u64;
    checked_integer_literal(actual,bits)?;
    Ok(Some(bits))
}
/// Decode only an exact, side-effect-free C INTEGER value that has a
/// native EDG type matching the expected 32/64-bit scalar class.
fn source_fp_integer_value(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,
    expected:ScalarType,
)->Result<FpIntegerSource,CodegenError> {
    if !matches!(expected,ScalarType::Int {bits:32|64,..}) {
        return Err(reject("FP INTEGER source expected an exact 32/64-bit C type"));
    }
    let expr=ctx.graph.expression(id).ok_or_else(||
        reject("FP INTEGER value lacks EDG expression"))?;
    let native=ctx.metadata.scalar(expr.data.type_id.ok_or_else(||
        reject("FP INTEGER value has no native EDG type"))?)?;
    if native!=expected {
        return Err(reject("FP INTEGER source type/sign differs from target"));
    }
    if let Some(bits)=source_integer_constant(ctx,expr,expected)? {
        return Ok(FpIntegerSource::Constant {bits,ty:expected});
    }
    if super::semantic(2,expr.data.kind)!=2 ||
        !expr.operands.is_empty() || expr.data.constant_kind.is_some() {
        return Err(reject("FP INTEGER value must be direct formal/local/literal"));
    }
    let symbol=expr.data.symbol_id.ok_or_else(||
        reject("FP INTEGER variable lacks source symbol"))?;
    if let Some(parameter)=ctx.params.get(&symbol).copied() {
        if ctx.param_types[parameter]!=expected {
            return Err(reject("FP INTEGER formal source class differs"));
        }
        return Ok(FpIntegerSource::Parameter(parameter));
    }
    if let Some(local)=ctx.locals.get(&symbol).copied() {
        if ctx.local_types[local]!=expected {
            return Err(reject("FP INTEGER local source class differs"));
        }
        return Ok(FpIntegerSource::Local(local));
    }
    Err(reject("FP INTEGER value is not a checked automatic/formal"))
}
fn source_fp_integer_arg(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,
    expected:ScalarType,
)->Result<ScalarCallArg,CodegenError> {
    match source_fp_integer_value(ctx,id,expected)? {
        FpIntegerSource::Parameter(n)=>Ok(ScalarCallArg::IntegerParameter(n)),
        FpIntegerSource::Local(n)=>Ok(ScalarCallArg::IntegerLocal(n)),
        FpIntegerSource::Constant {bits,ty}=>Ok(
            ScalarCallArg::IntegerConstant {bits,ty}),
    }
}
type NativeExprId=crate::graph::ExpressionId;
enum NativeFpArg {
    Float(NativeExprId),
    Integer(ScalarCallArg),
}
enum NativeFpCall {
    Named(String,bool),
    Indirect(PointerSource,crate::TypeId),
}
enum NativeFpPlan {
    Leaf(FloatExpr),
    Unary(u32,NativeExprId),
    Binary(u32,NativeExprId,NativeExprId),
    Conditional(NativeExprId,NativeExprId,NativeExprId),
    Call(NativeFpCall,Vec<ScalarType>,Vec<NativeFpArg>),
    Compound {place:FloatPlace,ty:FloatType,op:super::CCompoundOp,rhs:NativeExprId},
    Update {place:FloatPlace,ty:FloatType,delta:i8,postfix:bool},
}
enum NativeFpCondition {
    Truth(NativeExprId,bool),
    Compare(FloatPredicate,NativeExprId,NativeExprId),
}
fn native_fp_plan(
    ctx:&FpSourceCtx<'_>,id:NativeExprId,
)->Result<(FloatType,NativeFpPlan),CodegenError> {
    let node=ctx.graph.expression(id)
        .ok_or_else(||reject("missing EDG FP expression"))?;
    let ty=ctx.metadata.float(node.data.type_id.ok_or_else(||
        reject("EDG FP expression has no type"))?)?;
    let kind=super::semantic(2,node.data.kind);
    if kind==3 {
        let op=node.data.operator.map(|v|super::semantic(3,v)).unwrap_or(0);
        if (31..=40).contains(&op) {
            if node.operands.len()!=2 {
                return Err(reject("FP compound assignment requires two operands"));
            }
            let place=source_fp_place(ctx,node.operands[0],ty)?;
            let op=match op {
                31=>super::CCompoundOp::Add,
                32=>super::CCompoundOp::Sub,
                33=>super::CCompoundOp::Mul,
                34=>super::CCompoundOp::Div,
                _=>return Err(reject("unsupported compound operator for FP storage")),
            };
            return Ok((ty,NativeFpPlan::Compound {
                place,ty,op,rhs:node.operands[1],
            }));
        }
        if matches!(op,29|30|41|42) {
            if node.operands.len()!=1 {
                return Err(reject("FP increment/decrement requires one operand"));
            }
            let place=source_fp_place(ctx,node.operands[0],ty)?;
            return Ok((ty,NativeFpPlan::Update {
                place,ty,
                delta:if matches!(op,29|41){1}else{-1},
                postfix:matches!(op,29|30),
            }));
        }
    }
    if let Some(site)=ctx.graph.call_at(id) {
        if site.first_argument!=1 || node.operands.is_empty() {
            return Err(reject("FP direct call has unsupported implicit/member arguments"));
        }
        let callee=ctx.graph.expression(node.operands[0])
            .ok_or_else(||reject("FP scalar call has no callee expression"))?;
        let (callee_name,external_callee,pointer_source,pointer_type,fn_ty)=
            if super::semantic(2,callee.data.kind)==6 &&
                callee.operands.is_empty() {
                // Existing exact named routine path, including forward defs.
                let symbol=callee.data.symbol_id.ok_or_else(||
                    reject("FP direct callee has no native symbol"))?;
                let named=ctx.metadata.routine_symbols.get(&symbol)
                    .ok_or_else(||reject("FP direct target is not a named routine"))?;
                let name=named.name.clone();
                let in_module=ctx.metadata.definitions.contains(name.as_str());
                if !in_module {
                    // An actual source C routine declaration, not a guessed
                    // linker name, is required before importing its symbol.
                    if !safe_scalar_external_name(&name) ||
                        !ctx.metadata.declarations.contains(name.as_str()) {
                        return Err(reject("FP external call has no verified C declaration"));
                    }
                }
                let callee_ty=ctx.metadata.symbol_types.get(&symbol).copied()
                    .ok_or_else(||reject("FP direct callee has no native type"))?;
                let fn_ty=ctx.metadata.canonical(callee_ty)?;
                (Some(name),!in_module,None,None,fn_ty)
            } else {
                // Exactly a pointer-valued *function formal*, optionally
                // expressed by EDG as a function-designator dereference.
                // Neither pointer locals nor computed addresses are accepted.
                let pointer_expr=if super::semantic(2,callee.data.kind)==3 &&
                    callee.operands.len()==1 &&
                    callee.data.operator.is_some_and(|op|
                        super::semantic(3,op)==44) {
                    ctx.graph.expression(callee.operands[0]).ok_or_else(||
                        reject("FP indirect dereference has no pointer operand"))?
                } else {callee};
                if super::semantic(2,pointer_expr.data.kind)!=2 ||
                    !pointer_expr.operands.is_empty() ||
                    pointer_expr.data.constant_kind.is_some() {
                    return Err(reject("FP indirect target must be a direct function-pointer formal"));
                }
                let (source,pointer_type)=pointer_source_from_edg(
                    ctx,if std::ptr::eq(pointer_expr,callee) {
                        node.operands[0]
                    } else {callee.operands[0]})?;
                let (_,fn_ty)=ctx.metadata.function_pointer(pointer_type)?;
                // The EDG expression must refer to the native pointer type,
                // or be an actual function-designator dereference. Neither
                // a cast to function pointer nor data-pointer coercion is safe.
                if !std::ptr::eq(pointer_expr,callee) {
                    let designator=ctx.metadata.canonical(
                        callee.data.type_id.ok_or_else(||
                            reject("indirect FP designator lacks type"))?)?;
                    // The native designator can have a distinct type ID.
                    // Its full source prototype must still agree with the
                    // exact pointee carried by the verified pointer formal.
                    if ctx.metadata.signature(designator)? !=
                       ctx.metadata.signature(fn_ty)? {
                        return Err(reject("indirect FP designator prototype mismatch"));
                    }
                }
                (None,false,Some(source),Some(pointer_type),fn_ty)
            };
        let func=ctx.metadata.types.get(&fn_ty).filter(|p|
            super::semantic(4,p.kind)==2 && p.related_role==Some(3))
            .ok_or_else(||reject("FP callee requires a native function prototype"))?;
        let proto=ctx.metadata.prototypes.get(&fn_ty)
            .ok_or_else(||reject("FP direct callee missing prototype metadata"))?;
        if !proto.prototyped || proto.variadic {
            return Err(reject("unprototyped/variadic FP direct call unsupported"));
        }
        let returned=ctx.metadata.scalar(func.related
            .ok_or_else(||reject("FP direct callee has no return type"))?)?;
        if returned!=ScalarType::Float(ty) {
            return Err(reject("FP direct-call result type/ABI differs from expression"));
        }
        let declared=ctx.metadata.parameters(fn_ty);
        if declared.iter().enumerate().any(|(i,p)|p.position!=i as u32) ||
            declared.len()!=node.operands.len()-1 {
            return Err(reject("FP direct call argument count/position mismatch"));
        }

        let mut parameters=Vec::with_capacity(declared.len());
        let mut arguments=Vec::with_capacity(declared.len());
        for (param,&operand) in declared.iter().zip(&node.operands[1..]) {
            let target=ctx.metadata.scalar(param.ty)?;
            let value=match target {
                ScalarType::Float(_)=>NativeFpArg::Float(operand),
                ScalarType::Int {..}=>NativeFpArg::Integer(source_fp_integer_arg(ctx,operand,target)?),
                ScalarType::FunctionPointer(_)|ScalarType::DataPointer(_)|
                ScalarType::StackFloat(_)=>return Err(reject(
                    "passing pointer arguments needs a separate typed call contract")),
            };
            parameters.push(target);
            arguments.push(value);
        }
        let callee=if let Some(name)=callee_name {
            NativeFpCall::Named(name,external_callee)
        } else {
            NativeFpCall::Indirect(
                pointer_source.ok_or_else(||reject("FP indirect pointer source was not resolved"))?,
                pointer_type.ok_or_else(||reject("FP indirect pointer type was not resolved"))?,
            )
        };
        return Ok((ty,NativeFpPlan::Call(callee,parameters,arguments)));
    }
    // Leaf cases retain their exact native identity and type checks.
    let leaf=(||->Result<Option<FloatExpr>,CodegenError> {
        if node.data.constant_kind.is_some() {
            if !node.operands.is_empty() || node.data.symbol_id.is_some() {
                return Err(reject("FP constant cannot carry operands or symbol identity"));
            }
            let exact=ctx.metadata.literals.get(&(node.data.function.as_str(),
                node.data.statement_path.as_str(),node.data.path.as_str()))
                .ok_or_else(||reject("EDG floating-point constant has no exact bit image"))?
                .ok_or_else(||reject("ambiguous duplicate EDG floating-point constant"))?;
            if Some(exact.ty)!=node.data.type_id {
                return Err(reject("EDG FP literal native type identity mismatch"));
            }
            return (match (ty,exact.width) {
                (FloatType::F32,32)=>
                    Ok(FloatExpr::Constant32(exact.bits as u32)),
                (FloatType::F64,64)=>
                    Ok(FloatExpr::Constant64(exact.bits)),
                _=>Err(reject("EDG FP literal width/source type mismatch")),
            }).map(Some);
        }
        if kind==2 && node.operands.is_empty() {
            let symbol=node.data.symbol_id
                .ok_or_else(||reject("FP variable missing native identity"))?;
            if let Some(i)=ctx.params.get(&symbol).copied() {
                if ctx.param_types[i]!=ScalarType::Float(ty) {
                    return Err(reject("FP formal rvalue type mismatch"));
                }
                return Ok(Some(FloatExpr::Parameter(i)));
            }
            if let Some(i)=ctx.locals.get(&symbol).copied() {
                if !matches!(ctx.local_types[i],
                    ScalarType::Float(t)|ScalarType::StackFloat(t) if t==ty) {
                    return Err(reject("FP local rvalue type mismatch"));
                }
                return Ok(Some(FloatExpr::Local(i)));
            }
            if ctx.metadata.global_variables.contains_key(&symbol) {
                let actual=ctx.metadata.global_type(symbol)?;
                if actual!=ty || ctx.metadata.scalar(node.data.type_id.ok_or_else(||
                        reject("FP external global expression lacks native type"))?)?!=
                        ScalarType::Float(actual) {
                    return Err(reject("FP external global source expression type mismatch"));
                }
                checked_fp_global_in_routine(ctx,symbol,ty)?;
                return Ok(Some(FloatExpr::ExternalGlobal {symbol,ty}));
            }
            return Err(reject("FP rvalue is not a checked local, formal or global"));
        }
        if kind!=3 {return Err(reject("unsupported FP source expression form"));}
        let op=node.data.operator.map(|v|super::semantic(3,v))
            .ok_or_else(||reject("missing native FP operation"))?;
        // Only an EDG-authoritative conversion from a direct integer formal is
        // accepted. Integer expressions, local memory and implicit bitcasting
        // are *not* silently accepted as scalar floating point values.
        if op==45 && node.operands.len()==2 {
            let (pointer,index)=source_fp_subscript(ctx,id,ty)?;
            return Ok(Some(FloatExpr::LoadIndexed {pointer,index,ty}));
        }
        if op==44 && node.operands.len()==1 {
            let source=source_fp_data_pointer_value(ctx,node.operands[0],ty)?;
            return (match source {
                PointerSource::Parameter(n)=>{
                    // Keep the older stricter formal check as a regression gate.
                    if source_fp_pointer_formal(ctx,node.operands[0],ty)?!=n {
                        return Err(reject("FP pointer formal provenance mismatch"));
                    }
                    Ok(FloatExpr::LoadPointerParameter {parameter:n,ty})
                }
                PointerSource::Local(local)=>
                    Ok(FloatExpr::LoadPointerLocal {local,ty}),
                PointerSource::AddressedLocal(local)=>
                    Ok(FloatExpr::Local(local)),
                PointerSource::AddressedGlobal {symbol,ty}=>
                    Ok(FloatExpr::ExternalGlobal {symbol,ty}),
            }).map(Some);
        }
        if node.operands.len()==1 && matches!(op,11|12|16) {
            let source=ctx.graph.expression(node.operands[0])
                .ok_or_else(||reject("missing integer-to-FP cast operand"))?;
            let source_ty=source.data.type_id.ok_or_else(||
                reject("integer-to-FP cast operand has no native type"))?;
            let from=ctx.metadata.scalar(source_ty)?;
            if let ScalarType::Int {bits:32|64,..}=from {
                return (match source_fp_integer_value(ctx,node.operands[0],from)? {
                    FpIntegerSource::Parameter(parameter)=>
                        Ok(FloatExpr::IntegerParameterCast {parameter,to:ty}),
                    FpIntegerSource::Local(local)=>
                        Ok(FloatExpr::IntegerLocalCast {local,to:ty}),
                    FpIntegerSource::Constant {bits,ty:source}=>
                        Ok(FloatExpr::IntegerConstantCast {bits,source,to:ty}),
                }).map(Some);
            }
        }
        Ok(None)
    })()?;
    if let Some(expr)=leaf {return Ok((ty,NativeFpPlan::Leaf(expr)));}
    let op=node.data.operator.map(|v|super::semantic(3,v))
        .ok_or_else(||reject("missing native FP operation"))?;
    let plan=match (op,node.operands.as_slice()) {
        (25,[cond,yes,no])=>NativeFpPlan::Conditional(*cond,*yes,*no),
        (25,_)=>return Err(reject("C FP conditional expression requires three operands")),
        (4|11|12|16,[child])=>NativeFpPlan::Unary(op,*child),
        (1|2|3|19,[left,right])=>NativeFpPlan::Binary(op,*left,*right),
        (_ ,[_])=>return Err(reject(format!("unsupported unary EDG FP operator {op}"))),
        (_ ,[_,_])=>return Err(reject(format!("unsupported binary EDG FP operator {op}"))),
        _=>return Err(reject("unsupported native EDG FP operation arity")),
    };
    Ok((ty,plan))
}
fn native_fp_condition(
    ctx:&FpSourceCtx<'_>,id:NativeExprId,
)->Result<NativeFpCondition,CodegenError> {
    let node=ctx.graph.expression(id).ok_or_else(||
        reject("missing EDG floating comparison"))?;
    // A direct FP-valued source expression is a legal C scalar condition.
    // We also accept EDG's *explicit* bool cast and logical negation
    // applied to an FP value. Reject integer/aggregate truthiness here:
    // those belong to the integer CFG rather than guessing from FP bits.
    let kind=super::semantic(2,node.data.kind);
    let operator=node.data.operator.map(|v|super::semantic(3,v));
    // EDG may preserve the original floating expression (including pure
    // arithmetic, not just a variable) directly as the condition. The
    // strict expression decoder below rejects calls/side effects we do not
    // model, but all verified F32/F64 values have C scalar truthiness.
    if node.data.type_id.is_some_and(|ty|ctx.metadata.float(ty).is_ok()) {
        return Ok(NativeFpCondition::Truth(id,false));
    }
    let boolean_kind=kind==3 &&
        node.data.type_id.and_then(|ty|
            ctx.metadata.canonical(ty).ok()).is_some_and(|ty|
            ctx.metadata.integer_types.get(&ty).is_some_and(|k|k.is_bool || k.bits==32));
    if boolean_kind && node.data.constant_kind.is_none() &&
        node.operands.len()==1 {
        if operator==Some(17) {
            return Ok(NativeFpCondition::Truth(node.operands[0],false));
        }
        if operator==Some(28) {
            let operand=ctx.graph.expression(node.operands[0]).ok_or_else(||
                reject("logical-not FP condition has no operand"))?;
            let direct=operand.data.type_id
                .is_some_and(|ty|ctx.metadata.float(ty).is_ok());
            if direct && super::semantic(2,operand.data.kind)==2 &&
                operand.operands.is_empty() {
                return Ok(NativeFpCondition::Truth(node.operands[0],true));
            }
            if super::semantic(2,operand.data.kind)==3 &&
                operand.data.operator.is_some_and(|op|
                    super::semantic(3,op)==17) && operand.operands.len()==1 &&
                operand.data.constant_kind.is_none() {
                return Ok(NativeFpCondition::Truth(operand.operands[0],true));
            }
        }
    }
    if kind!=3 || node.operands.len()!=2 ||
        node.data.constant_kind.is_some() {
        return Err(reject("FP condition requires a source-verified comparison or scalar truthiness"));
    }
    let integer=ctx.metadata.canonical(
        node.data.type_id.ok_or_else(||
            reject("FP condition has no native result type"))?)?;
    if !ctx.metadata.integer_types.get(&integer).is_some_and(|ty|ty.is_bool || ty.bits==32) {
        return Err(reject(format!(
            "FP comparison must produce C int or bool: kind={kind}, operator={operator:?}, expr_type={:?}, canonical={integer:?}, operand_types={:?}",
            node.data.type_id,
            node.operands.iter().map(|id|ctx.graph.expression(*id)
                .and_then(|e|e.data.type_id)).collect::<Vec<_>>()
        )));
    }
    let op=match operator {
        Some(5)=>FloatPredicate::Eq,
        Some(6)=>FloatPredicate::Ne,
        Some(7)=>FloatPredicate::Lt,
        Some(8)=>FloatPredicate::Le,
        Some(9)=>FloatPredicate::Gt,
        Some(10)=>FloatPredicate::Ge,
        _=>return Err(reject("unsupported EDG FP comparison predicate")),
    };
    Ok(NativeFpCondition::Compare(op,node.operands[0],node.operands[1]))
}
enum NativeFpValue {
    Expr(FloatExpr,FloatType),
    Cond(FloatCondition),
}
fn decode_native_fp(
    ctx:&FpSourceCtx<'_>,id:NativeExprId,condition:bool,
)->Result<NativeFpValue,CodegenError> {
    enum Task {
        Expr(NativeExprId),
        Cond(NativeExprId),
        Unary(u32,FloatType),
        Binary(u32,FloatType),
        Conditional(FloatType),
        Truth(bool),
        Compare(FloatPredicate),
        Call(NativeFpCall,Vec<ScalarType>,Vec<NativeFpArg>,FloatType),
        Compound(FloatPlace,FloatType,super::CCompoundOp),
    }
    let mut pending=vec![if condition {Task::Cond(id)} else {Task::Expr(id)}];
    let mut values=Vec::<NativeFpValue>::new();
    let mut seen=std::collections::HashSet::new();
    fn pop_expr(values:&mut Vec<NativeFpValue>)->(FloatExpr,FloatType) {
        match values.pop().expect("decoded FP operand") {
            NativeFpValue::Expr(e,t)=>(e,t),
            NativeFpValue::Cond(_)=>unreachable!("expected FP operand"),
        }
    }
    while let Some(task)=pending.pop() {
        let result=match task {
            Task::Expr(id)=>{
                if !seen.insert(id) {return Err(reject("repeated native FP expression identity"));}
                let (ty,plan)=native_fp_plan(ctx,id)?;
                match plan {
                    NativeFpPlan::Leaf(e)=>{
                        if expression_leaf_type(&e,ctx.param_types,ctx.local_types)?!=ty {
                            return Err(reject("EDG FP leaf type differs from native expression"));
                        }
                        NativeFpValue::Expr(e,ty)
                    }
                    NativeFpPlan::Unary(op,child)=>{
                        pending.push(Task::Unary(op,ty));
                        pending.push(Task::Expr(child));
                        continue;
                    }
                    NativeFpPlan::Binary(op,a,b)=>{
                        pending.push(Task::Binary(op,ty));
                        pending.push(Task::Expr(b));
                        pending.push(Task::Expr(a));
                        continue;
                    }
                    NativeFpPlan::Conditional(c,y,n)=>{
                        pending.push(Task::Conditional(ty));
                        pending.push(Task::Expr(n));
                        pending.push(Task::Expr(y));
                        pending.push(Task::Cond(c));
                        continue;
                    }
                    NativeFpPlan::Call(callee,params,args)=>{
                        let operands=args.iter().rev().filter_map(|arg|match arg {
                            NativeFpArg::Float(id)=>Some(*id),NativeFpArg::Integer(_)=>None,
                        }).collect::<Vec<_>>();
                        pending.push(Task::Call(callee,params,args,ty));
                        pending.extend(operands.into_iter().map(Task::Expr));
                        continue;
                    }
                    NativeFpPlan::Compound {place,ty,op,rhs}=>{
                        pending.push(Task::Compound(place,ty,op));
                        pending.push(Task::Expr(rhs));
                        continue;
                    }
                    NativeFpPlan::Update {place,ty,delta,postfix}=>
                        NativeFpValue::Expr(FloatExpr::UpdateStore {
                            place,ty,delta,postfix,
                        },ty),
                }
            }
            Task::Cond(id)=>{
                match native_fp_condition(ctx,id)? {
                    NativeFpCondition::Truth(id,negated)=>{
                        pending.push(Task::Truth(negated));
                        pending.push(Task::Expr(id));
                    }
                    NativeFpCondition::Compare(op,a,b)=>{
                        pending.push(Task::Compare(op));
                        pending.push(Task::Expr(b));
                        pending.push(Task::Expr(a));
                    }
                }
                continue;
            }
            Task::Unary(op,ty)=>{
                let (e,actual)=pop_expr(&mut values);
                let e=if op==4 {
                    if actual!=ty {return Err(reject("EDG FP expression result type differs from operands"));}
                    FloatExpr::Neg(Box::new(e))
                } else {FloatExpr::Convert(ty,Box::new(e))};
                NativeFpValue::Expr(e,ty)
            }
            Task::Binary(op,ty)=>{
                let (b,bt)=pop_expr(&mut values);
                let (a,at)=pop_expr(&mut values);
                if at!=ty || bt!=ty {return Err(reject("EDG FP expression result type differs from operands"));}
                let (a,b)=(Box::new(a),Box::new(b));
                let e=match op {
                    1=>FloatExpr::Add(a,b),2=>FloatExpr::Sub(a,b),
                    3=>FloatExpr::Mul(a,b),19=>FloatExpr::Div(a,b),
                    _=>unreachable!(),
                };
                NativeFpValue::Expr(e,ty)
            }
            Task::Conditional(ty)=>{
                let (no,nt)=pop_expr(&mut values);
                let (yes,yt)=pop_expr(&mut values);
                if yt!=ty || nt!=ty {return Err(reject("C FP conditional value arms lack native conversion"));}
                let NativeFpValue::Cond(condition)=values.pop().expect("decoded condition") else {
                    unreachable!("expected decoded condition");
                };
                NativeFpValue::Expr(FloatExpr::Conditional {
                    condition:Box::new(condition),yes:Box::new(yes),no:Box::new(no),
                },ty)
            }
            Task::Compound(place,ty,op)=>{
                let (value,_)=pop_expr(&mut values);
                NativeFpValue::Expr(FloatExpr::CompoundStore {
                    place,ty,op,value:Box::new(value),
                },ty)
            }
            Task::Truth(negated)=>{
                let (left,ty)=pop_expr(&mut values);
                let right=match ty {
                    FloatType::F32=>FloatExpr::Constant32(0),
                    FloatType::F64=>FloatExpr::Constant64(0),
                };
                NativeFpValue::Cond(FloatCondition {
                    op:if negated {FloatPredicate::Eq} else {FloatPredicate::Ne},left,right,
                })
            }
            Task::Compare(op)=>{
                let (right,rt)=pop_expr(&mut values);
                let (left,lt)=pop_expr(&mut values);
                if lt!=rt {return Err(reject("unconverted mixed FP comparison"));}
                NativeFpValue::Cond(FloatCondition {op,left,right})
            }
            Task::Call(callee,parameters,args,ty)=>{
                checked_scalar_passing_plan(&parameters,ScalarType::Float(ty))?;
                let mut arguments=Vec::with_capacity(args.len());
                for (arg,target) in args.into_iter().zip(&parameters).rev() {
                    let value=match arg {
                        NativeFpArg::Integer(arg)=>arg,
                        NativeFpArg::Float(_)=>{
                            let (e,actual)=pop_expr(&mut values);
                            if ScalarType::Float(actual)!=*target {
                                return Err(reject("FP direct argument has unconverted type"));
                            }
                            ScalarCallArg::Float(e)
                        }
                    };
                    arguments.push(value);
                }
                arguments.reverse();
                let e=match callee {
                    NativeFpCall::Named(callee,true)=>FloatExpr::CallExternal {
                        callee,parameters,return_type:ty,arguments,
                    },
                    NativeFpCall::Named(callee,false)=>FloatExpr::Call {
                        callee,parameters,return_type:ty,arguments,
                    },
                    NativeFpCall::Indirect(pointer,pointer_type)=>FloatExpr::CallIndirect {
                        pointer,pointer_type,parameters,return_type:ty,arguments,
                    },
                };
                NativeFpValue::Expr(e,ty)
            }
        };
        values.push(result);
    }
    debug_assert_eq!(values.len(),1);
    Ok(values.pop().expect("decoded native root"))
}
fn expression_from_edg(
    ctx:&FpSourceCtx<'_>,id:NativeExprId,
)->Result<FloatExpr,CodegenError> {
    match decode_native_fp(ctx,id,false)? {
        NativeFpValue::Expr(e,_)=>Ok(e),
        NativeFpValue::Cond(_)=>unreachable!(),
    }
}
fn comparison_from_edg(
    ctx:&FpSourceCtx<'_>,id:NativeExprId,
)->Result<FloatCondition,CodegenError> {
    match decode_native_fp(ctx,id,true)? {
        NativeFpValue::Cond(c)=>Ok(c),
        NativeFpValue::Expr(..)=>unreachable!(),
    }
}
/// EDG typedef wrappers may conceal qualifiers. No ordinary SSA value may
/// represent an observable volatile or atomic local, or a C++ reference.
fn check_plain_fp_local(il:&Il,mut ty:crate::TypeId)->Result<(),CodegenError> {
    for _ in 0..=il.types.len() {
        if let Some(detail)=il.type_details.iter().find(|d|d.owner==ty) {
            if detail.is_reference || detail.is_rvalue_reference ||
                detail.qualifiers.unwrap_or(0)!=0 {
                return Err(reject("qualified/reference FP local needs memory effects"));
            }
        }
        let t=il.types.iter().find(|t|t.id==ty)
            .ok_or_else(||reject("missing native FP local type"))?;
        if super::semantic(4,t.kind)!=3 {return Ok(());}
        ty=t.related.ok_or_else(||reject("unresolved FP local type alias"))?;
    }
    Err(reject("cyclic FP local type aliases"))
}
/// Lower EDG source into checked typed FP CFG. Loop bodies and for increment
/// use EDG-owned source statement identities, including its synthetic
/// increment statement; no condition is fabricated for for(;;).
/// Memory effects, unverified nonloop gotos and mixed ABI remain rejected.
fn lower_fp_body(
    ctx:&FpSourceCtx<'_>,id:crate::graph::StatementId,
    output:&mut Vec<FloatStmt>,
)->Result<(),CodegenError> {
    use crate::graph::StatementId;
    enum Task {
        Visit(StatementId),
        // A structural arm is a separate sequence; source blocks inside
        // that sequence are flattened directly into its output.
        Arm(Option<StatementId>),
        If(FloatCondition),
        Loop(FloatCondition,bool),
        For(Option<FloatCondition>),
    }
    let mut pending=vec![Task::Visit(id)];
    let mut sequences=vec![Vec::<FloatStmt>::new()];
    let mut seen=std::collections::HashSet::new();
    while let Some(task)=pending.pop() {
        match task {
            Task::Arm(id)=>{
                sequences.push(Vec::new());
                if let Some(id)=id {pending.push(Task::Visit(id));}
            }
            Task::If(cond)=>{
                let no=sequences.pop().expect("decoded else arm");
                let yes=sequences.pop().expect("decoded then arm");
                let output=sequences.last_mut().expect("parent FP sequence");
                if yes.len()==1 && no.len()==1 &&
                    matches!(yes[0],FloatStmt::Return(_)) &&
                    matches!(no[0],FloatStmt::Return(_)) {
                    let (FloatStmt::Return(yes),FloatStmt::Return(no))=
                        (yes.into_iter().next().unwrap(),no.into_iter().next().unwrap())
                        else {unreachable!()};
                    output.push(FloatStmt::IfReturn(cond,yes,no));
                } else if yes.iter().all(|s|matches!(s,FloatStmt::Assign(..))) &&
                          no.iter().all(|s|matches!(s,FloatStmt::Assign(..))) {
                    // Either side may do no work. An absent else and an explicit
                    // empty else both keep the incoming values on that CFG edge.
                    // No general nested CFG, branch termination or memory effect.
                    let assignments=|stmts:Vec<FloatStmt>|->Vec<(usize,FloatExpr)> {
                        stmts.into_iter().map(|s|match s {
                            FloatStmt::Assign(n,e)=>(n,e),
                            _=>unreachable!(),
                        }).collect()
                    };
                    output.push(FloatStmt::IfAssign(
                        cond,assignments(yes),assignments(no)));
                } else {
                    // The general CFG validator checks return/break/continue
                    // reachability independently for each branch.
                    output.push(FloatStmt::IfBlock(cond,yes,no));
                }
            }
            Task::Loop(condition,is_do)=>{
                let body=sequences.pop().expect("decoded loop body");
                let output=sequences.last_mut().expect("parent FP sequence");
                if is_do {output.push(FloatStmt::DoWhile(body,condition));}
                else {output.push(FloatStmt::While(condition,body));}
            }
            Task::For(condition)=>{
                let increment=sequences.pop().expect("decoded for increment");
                let body=sequences.pop().expect("decoded for body");
                let init=sequences.pop().expect("decoded for initializer");
                sequences.last_mut().expect("parent FP sequence").push(
                    FloatStmt::For {init,condition,increment,body});
            }
            Task::Visit(id)=>{
                if !seen.insert(id) {
                    return Err(reject("repeated native FP statement identity"));
                }
                let node=ctx.graph.statement(id).ok_or_else(||reject("missing FP statement"))?;
                let path=&node.data.path;
                if ctx.graph.statement_attributes(&node.data.function,path)
                    .is_some_and(|attributes|attributes.initialization_guard) {
                    return Err(reject("FP guarded dynamic static-local initialization is unsupported"));
                }
                match super::semantic(1,node.data.kind) {
                    3 if node.expression.is_some() && (1..=2).contains(&node.children.len())=>{
                        let cond=comparison_from_edg(ctx,node.expression.unwrap())?;
                        let mut then_stmt=None;
                        let mut else_stmt=None;
                        let then_prefix=format!("{path}.then.");
                        let else_prefix=format!("{path}.else.");
                        for child in &node.children {
                            let arm=ctx.graph.statement(*child)
                                .ok_or_else(||reject("missing FP if arm"))?;
                            if arm.data.path.starts_with(&then_prefix) {
                                if then_stmt.replace(*child).is_some() {
                                    return Err(reject("duplicate FP then branch"));
                                }
                            } else if arm.data.path.starts_with(&else_prefix) {
                                if else_stmt.replace(*child).is_some() {
                                    return Err(reject("duplicate FP else branch"));
                                }
                            } else {
                                return Err(reject("unexpected FP if branch edge"));
                            }
                        }
                        if then_stmt.is_none() {return Err(reject("FP if missing then branch"));}
                        pending.push(Task::If(cond));
                        pending.push(Task::Arm(else_stmt));
                        pending.push(Task::Arm(then_stmt));
                    }
                    2 if node.expression.is_none()=>{
                        pending.extend(node.children.iter().rev().copied().map(Task::Visit));
                    }
                    7|8=>{
                        let condition=comparison_from_edg(ctx,node.expression
                            .ok_or_else(||reject("FP loop missing comparison"))?)?;
                        if node.children.len()!=1 {
                            return Err(reject("FP while/do body must have one source child"));
                        }
                        let child=node.children[0];
                        let body_node=ctx.graph.statement(child)
                            .ok_or_else(||reject("FP loop missing child statement"))?;
                        if !body_node.data.path.starts_with(&format!("{path}.body.")) {
                            return Err(reject("FP loop body source path mismatch"));
                        }
                        pending.push(Task::Loop(condition,super::semantic(1,node.data.kind)==8));
                        pending.push(Task::Arm(Some(child)));
                    }
                    9=>{
                        let condition=node.expression
                            .map(|e|comparison_from_edg(ctx,e)).transpose()?;
                        let mut init=None;
                        let mut body=None;
                        let mut increment=None;
                        let init_prefix=format!("{path}.init.");
                        let body_prefix=format!("{path}.body.");
                        let increment_path=format!("{path}.increment.0");
                        for &child in &node.children {
                            let found=ctx.graph.statement(child)
                                .ok_or_else(||reject("FP for missing child"))?;
                            let source=&found.data.path;
                            if source.starts_with(&init_prefix) {
                                if init.replace(child).is_some() {
                                    return Err(reject("duplicate FP for initializer"));
                                }
                            } else if source.starts_with(&body_prefix) {
                                if body.replace(child).is_some() {
                                    return Err(reject("duplicate FP for body"));
                                }
                            } else if source==&increment_path {
                                if increment.replace(child).is_some() {
                                    return Err(reject("duplicate FP for increment"));
                                }
                            } else {
                                return Err(reject("unexpected FP for source child"));
                            }
                        }
                        let body=body.ok_or_else(||reject("FP for has no body"))?;
                        pending.push(Task::For(condition));
                        pending.push(Task::Arm(increment));
                        pending.push(Task::Arm(Some(body)));
                        pending.push(Task::Arm(init));
                    }
                    _=>lower_fp_leaf(ctx,id,sequences.last_mut().expect("active FP sequence"))?,
                }
            }
        }
    }
    debug_assert_eq!(sequences.len(),1);
    output.extend(sequences.pop().expect("decoded root FP sequence"));
    Ok(())
}
fn lower_fp_leaf(
    ctx:&FpSourceCtx<'_>,id:crate::graph::StatementId,
    output:&mut Vec<FloatStmt>,
)->Result<(),CodegenError> {
    let node=ctx.graph.statement(id).ok_or_else(||reject("missing FP statement"))?;
    let path=&node.data.path;
    let function=&node.data.function;
    let simple_children=node.children.is_empty();
    match super::semantic(1,node.data.kind) {
        22 if simple_children=>{
            if node.expression.is_some() {
                return Err(reject("empty FP statement has an unexpected expression"));
            }
        }
        10|11=>{
            let transfer=ctx.metadata.transfers.get(&(function.as_str(),path.as_str()))
                .copied().flatten();
            // Only native compiler-classified structured transfers. User
            // gotos and ordinary labels are not guessed from name or path.
            if ctx.graph.statement_label(id).is_none() {
                return Err(reject("unsupported FP user goto/label"));
            }
            let transfer=transfer.ok_or_else(||reject("unsupported FP user goto/label"))?;
            match (super::semantic(1,node.data.kind),transfer.kind) {
                (10,1)=>output.push(FloatStmt::Break),
                (10,2)=>output.push(FloatStmt::Continue),
                (11,3|4|6)=>{},
                _=>return Err(reject("inconsistent FP loop transfer metadata")),
            }
        }
        4 if node.expression.is_none() && simple_children=>{
            let mut found=false;
            for decl in ctx.graph.declarations_at(function,path) {
                found=true;
                if decl.is_vla {
                    return Err(reject("FP declaration is not a checked automatic scalar"));
                }
                let native=ctx.metadata.scalar(decl.ty)?;
                if let Some(index)=ctx.locals.get(&decl.symbol).copied() {
                    // StackFloat changes only the internal placement of a
                    // source C float/double, never its native declaration type.
                    let expected=match ctx.local_types[index] {
                        ScalarType::StackFloat(t)=>ScalarType::Float(t),
                        other=>other,
                    };
                    if native!=expected {
                        return Err(reject("FP declaration source ABI type mismatch"));
                    }
                } else {
                    let storage=super::checked_global_storage(ctx.metadata.il,decl.symbol)?;
                    if !storage.local_static {
                        return Err(reject("FP declaration is not a checked automatic scalar"));
                    }
                    let (_,ty,_,_,_)=ctx.metadata.global(decl.symbol)?;
                    if native!=ScalarType::Float(ty) {
                        return Err(reject("FP static declaration source ABI type mismatch"));
                    }
                    if ctx.graph.static_local_owner(decl.symbol)!=Some(ctx.routine) {
                        return Err(reject("FP static declaration owner routine mismatch"));
                    }
                }
            }
            if !found {return Err(reject("FP declaration missing native symbol"));}
        }
        5 if simple_children=>{
            let init=ctx.graph.statement_initialization(function,path)
                .ok_or_else(||reject("FP initializer missing native statement metadata"))?;
            if init.role!=0 || init.braced {
                return Err(reject("unsupported FP initializer kind"));
            }
            let symbol=init.symbol.ok_or_else(||reject("FP initializer has no local"))?;
            let local=ctx.locals.get(&symbol).copied()
                .ok_or_else(||reject("FP initializer target is not an automatic local"))?;
            if let ScalarType::FunctionPointer(pointer_type)=ctx.local_types[local] {
                if init.kind!=3 {
                    return Err(reject("callable pointer initializer requires exact expression"));
                }
                let (source,actual)=pointer_source_from_edg(ctx,node.expression
                    .ok_or_else(||reject("pointer initializer lacks source expression"))?)?;
                if actual!=pointer_type {
                    return Err(reject("pointer initializer native type mismatch"));
                }
                output.push(FloatStmt::AssignPointer {local,pointer_type,source});
                return Ok(());
            }
            if let ScalarType::DataPointer(ty)=ctx.local_types[local] {
                let source=if init.kind==3 {
                    if init.braced {
                        return Err(reject("FP pointer initializer cannot be braced"));
                    }
                    source_fp_data_pointer_value(ctx,node.expression
                        .ok_or_else(||reject("FP pointer initializer has no expression"))?,ty)?
                } else if init.kind==2 {
                    if init.braced || node.expression.is_some() {
                        return Err(reject("FP pointer constant initializer has unexpected expression"));
                    }
                    // EDG folds `double *p = &global` into a ck_address
                    // constant and exports its proof at the reserved
                    // initializer expression path "0".
                    let proof=constant_address_proof(ctx.metadata.il,
                        function,path,"0")?;
                    pointer_source_from_addressed_object(
                        ctx,proof.symbol,proof.byte_offset,ty)?
                } else {
                    return Err(reject("FP data pointer initializer requires source expression"));
                };
                output.push(FloatStmt::AssignDataPointer {local,ty,source});
                return Ok(());
            }
            if let ty @ ScalarType::Int {bits:32|64,..}=ctx.local_types[local] {
                let source=match init.kind {
                    3=>{
                        // Preserve native execution/evaluation ordering. The
                        // only permitted expression is a direct checked copy
                        // or an exact source-owned integer literal.
                        let expr=node.expression.ok_or_else(||
                            reject("INTEGER automatic initializer has no EDG expression"))?;
                        source_fp_integer_value(ctx,expr,ty)?
                    }
                    2=>{
                        if node.expression.is_some() {
                            return Err(reject("INTEGER native constant initializer has expression"));
                        }
                        let image=ctx.metadata.integer_initializers.get(&(function.as_str(),path.as_str()))
                            .ok_or_else(||reject("INTEGER automatic has no exact native constant image"))?
                            .ok_or_else(||reject("duplicate INTEGER source initializer image"))?;
                        let bits=image.value as u64;
                        checked_integer_literal(ty,bits)?;
                        FpIntegerSource::Constant {bits,ty}
                    }
                    _=>return Err(reject("unsupported INTEGER automatic initializer kind")),
                };
                output.push(FloatStmt::AssignInteger {local,source});
                return Ok(());
            }
            let value=match init.kind {
                // EDG dik_expression: an actual expression executes at this site.
                3=>{
                    let source=node.expression
                        .ok_or_else(||reject("FP local initializer has no expression"))?;
                    expression_from_edg(ctx,source)?
                }
                // EDG dik_constant: no expression exists, so use exactly the
                // original constant's IEEE image, not a decimal conversion.
                2=>{
                    if node.expression.is_some() {
                        return Err(reject("FP constant initializer has unexpected expression"));
                    }
                    let exact=ctx.metadata.float_initializers.get(&(function.as_str(),path.as_str(),symbol))
                        .ok_or_else(||reject("FP constant initializer has no exact native image"))?
                        .ok_or_else(||reject("ambiguous FP constant initializer"))?;
                    let source_type=ctx.metadata.local_types.get(&(ctx.routine,symbol))
                        .copied().ok_or_else(||
                            reject("missing FP initializer target type"))?;
                    if exact.ty!=source_type {
                        return Err(reject("FP initializer native target type mismatch"));
                    }
                    match (ctx.local_types[local],exact.width) {
                        (ScalarType::Float(FloatType::F32)|
                         ScalarType::StackFloat(FloatType::F32),32)=>
                            FloatExpr::Constant32(exact.bits as u32),
                        (ScalarType::Float(FloatType::F64)|
                         ScalarType::StackFloat(FloatType::F64),64)=>
                            FloatExpr::Constant64(exact.bits),
                        _=>return Err(reject("FP initializer width/type mismatch")),
                    }
                }
                _=>return Err(reject("unsupported FP initializer kind")),
            };
            output.push(FloatStmt::Assign(local,value));
        }
        6 if simple_children=>{
            let expr=node.expression
                .ok_or_else(||reject("FP expression statement has no expression"))?;
            let operation=ctx.graph.expression(expr)
                .ok_or_else(||reject("missing FP assignment expression"))?;
            if super::semantic(2,operation.data.kind)==3 {
                let op=operation.data.operator.map(|v|super::semantic(3,v))
                    .unwrap_or(0);
                if matches!(op,29|30|41|42) || (31..=40).contains(&op) {
                    let value=expression_from_edg(ctx,expr)?;
                    output.push(FloatStmt::Eval(value));
                    return Ok(());
                }
            }
            if super::semantic(2,operation.data.kind)!=3 ||
                operation.data.operator.map(|v|super::semantic(3,v))!=Some(18) ||
                operation.operands.len()!=2 {
                return Err(reject("FP side-effect expression needs simple local assignment"));
            }
            let left=ctx.graph.expression(operation.operands[0])
                .ok_or_else(||reject("FP assignment has no lvalue"))?;
            // Native C p[i]=rhs uses the same verified provenance and
            // integer-index source contract as the corresponding rvalue.
            if super::semantic(2,left.data.kind)==3 &&
                left.data.operator.is_some_and(|op|super::semantic(3,op)==45) &&
                left.operands.len()==2 {
                let ty=ctx.metadata.float(left.data.type_id.ok_or_else(||
                    reject("FP indexed assignment lacks native lvalue type"))?)?;
                let (pointer,index)=source_fp_subscript(ctx,operation.operands[0],ty)?;
                let value=expression_from_edg(ctx,operation.operands[1])?;
                if expression_type(&value,ctx.param_types,ctx.local_types)?!=ty {
                    return Err(reject("FP indexed store RHS missing native conversion"));
                }
                output.push(FloatStmt::StoreIndexed {pointer,index,ty,value});
                return Ok(());
            }
            // Native C *p = rhs: p must be an unchanged, unqualified
            // source-verified pointer formal to exactly this F32/F64 type.
            if super::semantic(2,left.data.kind)==3 &&
                left.data.operator.is_some_and(|op|super::semantic(3,op)==44) &&
                left.operands.len()==1 {
                let ty=ctx.metadata.float(left.data.type_id.ok_or_else(||
                    reject("FP memory assignment lacks native lvalue type"))?)?;
                let source=source_fp_data_pointer_value(ctx,left.operands[0],ty)?;
                let value=expression_from_edg(ctx,operation.operands[1])?;
                if expression_type(&value,ctx.param_types,ctx.local_types)?!=ty {
                    return Err(reject("FP pointer store missing source conversion"));
                }
                match source {
                    PointerSource::Parameter(parameter)=>{
                        if source_fp_pointer_formal(ctx,left.operands[0],ty)?!=parameter {
                            return Err(reject("FP pointer formal store provenance mismatch"));
                        }
                        output.push(FloatStmt::StorePointerParameter {parameter,ty,value});
                    }
                    PointerSource::Local(local)=>
                        output.push(FloatStmt::StorePointerLocal {local,ty,value}),
                    PointerSource::AddressedLocal(local)=>
                        output.push(FloatStmt::Assign(local,value)),
                    PointerSource::AddressedGlobal {symbol,..}=>
                        output.push(FloatStmt::StoreGlobal {symbol,ty,value}),
                }
                return Ok(());
            }
            if super::semantic(2,left.data.kind)!=2 || !left.operands.is_empty() {
                return Err(reject("FP assignment target is not direct scalar storage"));
            }
            if let Some(symbol)=left.data.symbol_id {
                if ctx.metadata.global_variables.contains_key(&symbol) {
                    let ty=ctx.metadata.global_type(symbol)?;
                    if ctx.metadata.scalar(left.data.type_id.ok_or_else(||
                        reject("FP global store lvalue has no native type"))?)?!=
                        ScalarType::Float(ty) {
                        return Err(reject("FP global store ABI type mismatch"));
                    }
                    checked_fp_global_in_routine(ctx,symbol,ty)?;
                    let value=expression_from_edg(ctx,operation.operands[1])?;
                    if expression_type(&value,ctx.param_types,ctx.local_types)?!=ty {
                        return Err(reject("FP global store RHS needs conversion"));
                    }
                    output.push(FloatStmt::StoreGlobal {symbol,ty,value});
                    return Ok(());
                }
            }
            let local=left.data.symbol_id.and_then(|symbol|ctx.locals.get(&symbol).copied())
                .ok_or_else(||reject("FP assignment target is not a checked local"))?;
            let native=ctx.metadata.scalar(left.data.type_id.ok_or_else(||
                reject("missing native scalar lvalue type"))?)?;
            let checked=match ctx.local_types[local] {
                ScalarType::StackFloat(t)=>ScalarType::Float(t),
                other=>other,
            };
            if native!=checked {
                return Err(reject("FP lvalue type mismatch"));
            }
            if let ScalarType::FunctionPointer(pointer_type)=ctx.local_types[local] {
                let (source,actual)=pointer_source_from_edg(ctx,operation.operands[1])?;
                if actual!=pointer_type {
                    return Err(reject("pointer assignment source ABI differs from target"));
                }
                output.push(FloatStmt::AssignPointer {local,pointer_type,source});
                return Ok(());
            }
            if let ScalarType::DataPointer(ty)=ctx.local_types[local] {
                let source=source_fp_data_pointer_value(ctx,operation.operands[1],ty)?;
                output.push(FloatStmt::AssignDataPointer {local,ty,source});
                return Ok(());
            }
            if let ty @ ScalarType::Int {bits:32|64,..}=ctx.local_types[local] {
                let source=source_fp_integer_value(ctx,operation.operands[1],ty)?;
                output.push(FloatStmt::AssignInteger {local,source});
                return Ok(());
            }
            let value=expression_from_edg(ctx,operation.operands[1])?;
            output.push(FloatStmt::Assign(local,value));
        }
        1 if simple_children=>{
            let source=node.expression.ok_or_else(||reject("FP return has no value"))?;
            let native=ctx.graph.expression(source)
                .ok_or_else(||reject("missing native FP return expression"))?;
            let ty=native.data.type_id.ok_or_else(||
                reject("FP return expression has no native type"))?;
            match ctx.metadata.scalar(ty)? {
                ScalarType::Float(_)=>
                    output.push(FloatStmt::Return(expression_from_edg(ctx,source)?)),
                result @ ScalarType::Int {..}=>{
                    // Exact INTEGER-valued indirect calls preserve RAX/EAX;
                    // they are not FP-to-int numeric conversions.
                    let is_call=ctx.graph.call_at(source).is_some();
                    if is_call {
                        output.push(lower_integer_indirect_return(ctx,source,result)?);
                        return Ok(());
                    }
                    // Only an EDG-authoritative FP-to-INTEGER cast remains
                    // legal in the ordinary expression-return path.
                    if super::semantic(2,native.data.kind)!=3 ||
                        native.operands.len()!=1 ||
                        !matches!(native.data.operator.map(|v|
                            super::semantic(3,v)),Some(11|12|16)) {
                        return Err(reject("integer return requires EDG FP conversion node"));
                    }
                    let operand=native.operands[0];
                    let value=expression_from_edg(ctx,operand)?;
                    output.push(FloatStmt::ReturnInteger(value,result));
                }
                ScalarType::FunctionPointer(_)|ScalarType::DataPointer(_)|
                ScalarType::StackFloat(_)=>return Err(reject(
                    "FP reference module cannot return pointer values")),
            }
        }
        _=>return Err(reject("unsupported FP control flow or statement form")),
    }
    Ok(())
}

/// Source-checked narrow INTEGER-result indirect call slice. We accept an
/// *exact* return expression `return fp(...);` with an EDG-verified function
/// pointer formal. A separate expression tree is needed for integer arithmetic
/// and casts, so these remain unsupported.
fn lower_integer_indirect_return(
    ctx:&FpSourceCtx<'_>,id:crate::graph::ExpressionId,
    result:ScalarType,
)->Result<FloatStmt,CodegenError> {
    if !matches!(result,ScalarType::Int {bits:32|64,..}) {
        return Err(reject("indirect return is not a supported C INTEGER"));
    }
    let node=ctx.graph.expression(id)
        .ok_or_else(||reject("missing INTEGER indirect-call expression"))?;
    if ctx.metadata.scalar(node.data.type_id.ok_or_else(||
        reject("INTEGER indirect-call expression lacks native result type"))?)?!=result {
        return Err(reject("INTEGER indirect-call expression/result type mismatch"));
    }
    let site=ctx.graph.call_at(id).ok_or_else(||
        reject("INTEGER return is not a direct EDG-recorded call"))?;
    if site.first_argument!=1 ||
        node.operands.is_empty() {
        return Err(reject("INTEGER indirect call has ambiguous/member argument layout"));
    }
    let callee=ctx.graph.expression(node.operands[0])
        .ok_or_else(||reject("INTEGER indirect call has no native callee"))?;
    let pointer_expr=if super::semantic(2,callee.data.kind)==3 &&
        callee.operands.len()==1 &&
        callee.data.operator.is_some_and(|op|super::semantic(3,op)==44) {
        ctx.graph.expression(callee.operands[0]).ok_or_else(||
            reject("INTEGER function designator has no pointer"))?
    } else {callee};
    if super::semantic(2,pointer_expr.data.kind)!=2 ||
        !pointer_expr.operands.is_empty() ||
        pointer_expr.data.constant_kind.is_some() {
        return Err(reject("INTEGER indirect call requires an unmodified pointer formal"));
    }
    let (pointer,pointer_type)=pointer_source_from_edg(
        ctx,if std::ptr::eq(pointer_expr,callee) {
            node.operands[0]
        } else {callee.operands[0]})?;
    let (_,fn_ty)=ctx.metadata.function_pointer(pointer_type)?;
    if !std::ptr::eq(pointer_expr,callee) {
        let designator=ctx.metadata.canonical(
            callee.data.type_id.ok_or_else(||
                reject("INTEGER indirect designator lacks native type"))?)?;
        if ctx.metadata.signature(designator)?!=
           ctx.metadata.signature(fn_ty)? {
            return Err(reject("INTEGER indirect designator prototype mismatch"));
        }
    }
    let (parameters,returned)=ctx.metadata.signature(fn_ty)?;
    if returned!=result || parameters.len()!=node.operands.len()-1 {
        return Err(reject("INTEGER indirect return signature/arity mismatch"));
    }
    if parameters.iter().any(|ty|matches!(ty,ScalarType::FunctionPointer(_))) {
        return Err(reject("nested function-pointer INTEGER call unsupported"));
    }
    let mut arguments=Vec::with_capacity(parameters.len());
    for (target,&operand) in parameters.iter().zip(&node.operands[1..]) {
        let value=match target {
            ScalarType::Float(t)=>{
                let expr=expression_from_edg(ctx,operand)?;
                if expression_type(&expr,ctx.param_types,ctx.local_types)?!=*t {
                    return Err(reject("INTEGER indirect FP argument needs source conversion"));
                }
                ScalarCallArg::Float(expr)
            }
            ScalarType::Int {..}=>source_fp_integer_arg(ctx,operand,*target)?,
            ScalarType::FunctionPointer(_)|ScalarType::DataPointer(_)|
                ScalarType::StackFloat(_)=>return Err(reject(
                "pointer-valued INTEGER indirect-call argument unsupported")),
        };
        arguments.push(value);
    }
    Ok(FloatStmt::ReturnIndirectInteger {
        pointer,pointer_type,parameters,
        return_type:result,arguments,
    })
}
/// Only a module consisting entirely of simple floating-point routines is
/// handled here. Ordinary integer C follows the established CFG; mixed FP and
/// integer statements/functions fail closed rather than truncating an ELF.
pub(super) fn maybe_emit_edg_float_object(il:&Il)
    ->Result<Option<Vec<u8>>,CodegenError> {
    let definitions:Vec<_>=il.entities.iter().filter_map(|e|match e {
        crate::Entity::Routine{name,has_definition:true}=>Some(name.as_str()),
        _=>None,
    }).collect();
    if definitions.is_empty() {return Ok(None);}
    let graph=crate::graph::Graph::from_il(il)
        .map_err(|e|reject(format!("invalid EDG graph: {e:?}")))?;
    if !graph.supplemental_execution_admitted() {
        return Err(reject("detached statement-expression execution is unsupported"));
    }
    // Group source-owned metadata once per module, not once per routine.
    let mut parameters_by_routine=HashMap::<_,Vec<_>>::new();
    for p in &il.function_parameters {
        parameters_by_routine.entry(p.routine).or_default().push(p);
    }
    let metadata=FpMetadata::new(il);
    let mut found_float=false;
    for name in &definitions {
        let routine=graph.routine_for_function(name)
            .ok_or_else(||reject("missing EDG routine identity"))?;
        let sym_type=metadata.symbol_types.get(&routine).copied()
            .ok_or_else(||reject("missing native routine type"))?;
        let func_ty=metadata.canonical(sym_type)?;
        let func=metadata.types.get(&func_ty)
            .ok_or_else(||reject("missing native function type"))?;
        if let Some(ret)=func.related {
            if metadata.float(ret).is_ok() {found_float=true;}
        }
        if parameters_by_routine.get(&routine).is_some_and(|params|
            params.iter().any(|p|metadata.float(p.ty).is_ok())) {
            found_float=true;
        }
    }
    if !found_float {return Ok(None);}
    // Every native global/TLS/static-local storage identity must be checked
    // before any FP function body or object is emitted.
    for g in &il.global_variables {
        let _=super::checked_global_storage(il,g.symbol)?;
    }
    let mut locals_by_routine=HashMap::<_,Vec<_>>::new();
    for local in &il.local_variables {
        locals_by_routine.entry(local.routine).or_default().push(local);
    }
    let mut addressed=HashMap::<&str,std::collections::HashSet<crate::SymbolId>>::new();
    for node in &graph.expressions {
        if super::semantic(2,node.data.kind)!=3 ||
            node.data.operator.map(|op|super::semantic(3,op))!=Some(43) ||
            node.operands.len()!=1 {continue;}
        if let Some(operand)=graph.expression(node.operands[0]) {
            if super::semantic(2,operand.data.kind)==2 && operand.operands.is_empty() {
                if let Some(symbol)=operand.data.symbol_id {
                    addressed.entry(node.data.function.as_str()).or_default().insert(symbol);
                }
            }
        }
    }
    let mut functions=Vec::with_capacity(definitions.len());
    for name in definitions {
        let routine=graph.routine_for_function(name)
            .ok_or_else(||reject("missing FP routine"))?;
        let sym_type=metadata.symbol_types.get(&routine).copied()
            .ok_or_else(||reject("missing FP function declaration"))?;
        let func_ty=metadata.canonical(sym_type)?;
        let func=metadata.types.get(&func_ty).filter(|t|super::semantic(4,t.kind)==2)
            .ok_or_else(||reject("FP function type not a routine"))?;
        let sig=metadata.prototypes.get(&func_ty)
            .ok_or_else(||reject("missing FP function prototype"))?;
        if sig.variadic || !sig.prototyped {
            return Err(reject("FP variadic/unprototyped ABI unsupported"));
        }
        let ret=metadata.scalar(func.related.ok_or_else(||
            reject("missing FP return type"))?)?;
        let mut args=parameters_by_routine.remove(&routine).unwrap_or_default();
        args.sort_by_key(|p|p.position);
        if args.iter().enumerate().any(|(i,p)|
            p.position!=Some(i as u32) || p.implicit_this || p.compiler_generated) {
            return Err(reject("invalid FP explicit parameter list"));
        }
        let params=args.iter().map(|p|metadata.scalar(p.ty))
            .collect::<Result<Vec<_>,_>>()?;
        let declared=metadata.parameters(func_ty);
        if declared.len()!=args.len() {
            return Err(reject("FP prototype/definition arity mismatch"));
        }
        let mut by_position=HashMap::with_capacity(declared.len());
        for d in declared {
            by_position.entry(d.position).or_insert(*d);
        }
        for arg in &args {
            let d=arg.position.and_then(|position|by_position.get(&position))
                .ok_or_else(||reject("FP prototype position missing"))?;
            if metadata.scalar(d.ty)?!=metadata.scalar(arg.ty)? {
                return Err(reject("FP prototype type mismatch"));
            }
        }
        let locals=locals_by_routine.remove(&routine).unwrap_or_default();
        if u32::try_from(locals.len()).is_err() {return Err(reject("FP variable IDs not representable"));}
        let mut local_syms=HashMap::with_capacity(locals.len());
        let mut local_types=Vec::with_capacity(locals.len());
        for local in locals {
            if local.static_storage {
                if local.compiler_generated || local.structured_binding ||
                    local.handler_parameter {
                    return Err(reject("unsupported FP local storage class"));
                }
                let storage=super::checked_global_storage(il,local.symbol)?;
                if !storage.local_static {
                    return Err(reject("FP static local lacks function-local storage"));
                }
                let _=metadata.global(local.symbol)?;
                continue;
            }
            if local.compiler_generated ||
                local.structured_binding || local.handler_parameter ||
                local_syms.contains_key(&local.symbol) {
                return Err(reject("unsupported FP local storage class"));
            }
            metadata.plain(local.ty)?;
            let ty=metadata.scalar(local.ty)?;
            if !matches!(ty,ScalarType::Float(_)|ScalarType::FunctionPointer(_)|
                ScalarType::DataPointer(_)|ScalarType::Int {bits:32|64,..}) {
                return Err(reject("unsupported FP automatic local ABI class"));
            }
            // Use the EDG-owned expression tree to identify every native
            // address-of of this exact automatic object in this function.
            // An addressed FP scalar must reside in one real stack object
            // for its entire function lifetime, including all aliases.
            let address_taken=addressed.get(name).is_some_and(|symbols|
                symbols.contains(&local.symbol));
            local_syms.insert(local.symbol,local_types.len());
            local_types.push(match (ty,address_taken) {
                (ScalarType::Float(t),true)=>ScalarType::StackFloat(t),
                (other,_)=>other,
            });
        }
        let roots:Vec<_>=graph.roots(name).map(|(id,_)|id).collect();
        if roots.len()!=1 {return Err(reject("FP function must have one root"));}
        let mut params_syms=HashMap::with_capacity(args.len());
        for (i,p) in args.iter().enumerate() {
            params_syms.entry(p.symbol).or_insert(i);
        }
        let ctx=FpSourceCtx {
            graph:&graph,metadata:&metadata,routine,params:params_syms,locals:local_syms,
            param_types:&params,local_types:&local_types,
        };
        let mut statements=Vec::new();
        lower_fp_body(&ctx,roots[0],&mut statements)?;
        functions.push(ScalarFloatBody {
            name:name.to_string(),parameters:params,result:ret,
            locals:local_types,statements,
        });
    }
    // Retain ALL owned global definitions, even without a source-local read:
    // external GCC objects can refer to these symbols. Only referenced
    // declarations become imports.
    let mut fp_globals=Vec::new();
    let mut seen=std::collections::HashSet::new();
    for g in &il.global_variables {
        if (g.linkage!=1 || g.explicit_initializer) && seen.insert(g.symbol) {
            let symbol=g.symbol;
            let (name,ty,linkage,tls,initializer)=metadata.global(symbol)?;
            fp_globals.push(FpScalarGlobal {symbol,name,ty,linkage,tls,initializer});
        }
    }
    for expr in &il.expressions {
        if super::semantic(2,expr.kind)!=2 {continue;}
        let Some(symbol)=expr.symbol_id else {continue;};
        if metadata.global_variables.contains_key(&symbol) &&
            seen.insert(symbol) {
            let (name,ty,linkage,tls,initializer)=metadata.global(symbol)?;
            fp_globals.push(FpScalarGlobal {symbol,name,ty,linkage,tls,initializer});
        }
    }
    emit_scalar_float_bodies_with_globals(&functions,true,&fp_globals).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn param(n:usize)->FloatExpr {FloatExpr::Parameter(n)}
    fn bin(a:usize,b:usize)->FloatExpr {
        FloatExpr::Add(Box::new(param(a)),Box::new(param(b)))
    }
    #[test]
    fn m14_ieee_global_data_images_are_exact_and_reject_malformed_definitions() {
        let f=ScalarFloatBody {
            name:"m14_exact_global_test".into(),
            parameters:vec![],
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],
            statements:vec![FloatStmt::Return(FloatExpr::Constant64(0))],
        };
        let bits=0x8000_0000_0000_0000_u64;
        let g=FpScalarGlobal {
            symbol:crate::SymbolId(100),name:"m14_exact_global_data".into(),
            ty:FloatType::F64,linkage:Linkage::Export,tls:false,
            initializer:Some(bits.to_le_bytes().to_vec()),
        };
        let elf=emit_scalar_float_bodies_with_globals(&[f.clone()],true,&[g.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        assert!(elf.windows(8).any(|bytes| bytes==bits.to_le_bytes().as_slice()));
        let mut bad=g.clone();
        bad.initializer=Some(vec![0;4]);
        assert!(emit_scalar_float_bodies_with_globals(&[f.clone()],true,&[bad]).is_err());
        let mut bad=g.clone();
        bad.linkage=Linkage::Import;
        assert!(emit_scalar_float_bodies_with_globals(&[f.clone()],true,&[bad]).is_err());
        let mut bad=g.clone();
        bad.symbol=crate::SymbolId(101);
        assert!(emit_scalar_float_bodies_with_globals(&[f.clone()],true,&[g.clone(),bad]).is_err());
        let zero=FpScalarGlobal {
            symbol:crate::SymbolId(102),name:"m14_exact_zero_global".into(),
            ty:FloatType::F32,linkage:Linkage::Local,tls:false,initializer:None,
        };
        assert!(emit_scalar_float_bodies_with_globals(&[f],true,&[g,zero]).is_ok());
    }
    #[test]
    fn m14_source_checked_integer_ssa_local_and_conversion() {
        let i32ty=ScalarType::Int {bits:32,signed:true};
        let fp=ScalarType::Float(FloatType::F64);
        let f=ScalarFloatBody {
            name:"m14_i32_local_numeric".into(),
            parameters:vec![i32ty,fp],result:fp,locals:vec![i32ty],
            statements:vec![
                FloatStmt::AssignInteger {
                    local:0,source:FpIntegerSource::Parameter(0),
                },
                FloatStmt::Return(FloatExpr::Add(
                    Box::new(FloatExpr::Parameter(1)),
                    Box::new(FloatExpr::IntegerLocalCast {
                        local:0,to:FloatType::F64,
                    }),
                )),
            ],
        };
        let elf=emit_scalar_float_bodies(&[f.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        let mut bad=f.clone();
        bad.statements.remove(0);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=f.clone();
        bad.statements[0]=FloatStmt::AssignInteger {
            local:0,source:FpIntegerSource::Local(0),
        };
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=f.clone();
        bad.locals[0]=ScalarType::Int {bits:64,signed:false};
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=f.clone();
        bad.locals[0]=ScalarType::Float(FloatType::F64);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=f.clone();
        bad.statements[0]=FloatStmt::AssignInteger {
            local:0,source:FpIntegerSource::Constant {
                bits:u32::MAX as u64,ty:i32ty,
            },
        };
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut call=f.clone();
        call.name="m14_i32_local_to_import".into();
        call.statements[1]=FloatStmt::Return(FloatExpr::CallExternal {
            callee:"m14_i32_local_native_import".into(),
            parameters:vec![i32ty,fp],return_type:FloatType::F64,
            arguments:vec![
                ScalarCallArg::IntegerLocal(0),
                ScalarCallArg::Float(FloatExpr::Parameter(1)),
            ],
        });
        assert!(emit_scalar_float_bodies_internal(&[call.clone()],true).is_ok());
        assert!(emit_scalar_float_bodies_internal(&[call.clone()],false).is_err());
        call.statements.remove(0);
        assert!(emit_scalar_float_bodies_internal(&[call],true).is_err());
        // The local also drives checked FP subscript address calculation.
        let indexed=ScalarFloatBody {
            name:"m14_integer_local_index".into(),
            parameters:vec![ScalarType::DataPointer(FloatType::F64),i32ty],
            result:fp,locals:vec![i32ty],
            statements:vec![
                FloatStmt::AssignInteger {
                    local:0,source:FpIntegerSource::Parameter(1),
                },
                FloatStmt::Return(FloatExpr::LoadIndexed {
                    pointer:PointerSource::Parameter(0),
                    index:FpIndex::Local {local:0,ty:i32ty},
                    ty:FloatType::F64,
                }),
            ],
        };
        assert!(emit_scalar_float_bodies(&[indexed.clone()]).is_ok());
        let mut bad=indexed;
        bad.statements.remove(0);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
    }
    #[test]
    fn m14_checked_fp_subscript_machine_index_and_rejection() {
        let f64ty=FloatType::F64;
        let source=ScalarType::Int {bits:32,signed:true};
        let ix=FpIndex::Parameter {parameter:1,ty:source};
        let body=ScalarFloatBody {
            name:"m14_indexed_unit".into(),
            parameters:vec![ScalarType::DataPointer(f64ty),source,
                            ScalarType::Float(f64ty)],
            result:ScalarType::Float(f64ty),
            locals:vec![],
            statements:vec![
                FloatStmt::StoreIndexed {
                    pointer:PointerSource::Parameter(0),
                    index:ix.clone(),ty:f64ty,
                    value:FloatExpr::Parameter(2),
                },
                FloatStmt::Return(FloatExpr::LoadIndexed {
                    pointer:PointerSource::Parameter(0),
                    index:ix,ty:f64ty,
                }),
            ],
        };
        let elf=emit_scalar_float_bodies(&[body.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        let mut bad=body.clone();
        bad.parameters[0]=ScalarType::DataPointer(FloatType::F32);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        bad.parameters[1]=ScalarType::Int {bits:64,signed:true};
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        if let FloatStmt::StoreIndexed {pointer,..}=&mut bad.statements[0] {
            *pointer=PointerSource::Local(0);
        }
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        if let FloatStmt::Return(FloatExpr::LoadIndexed {index,..})=
            &mut bad.statements[1] {
            *index=FpIndex::Constant {
                bits:0x1_0000_0000,
                ty:ScalarType::Int {bits:32,signed:false},
            };
        }
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        for (ty,bits) in [
            (ScalarType::Int {bits:32,signed:false},u32::MAX as u64),
            (ScalarType::Int {bits:64,signed:false},u64::MAX),
            (ScalarType::Int {bits:64,signed:true},u64::MAX),
        ] {
            checked_fp_index(&FpIndex::Constant {bits,ty},&body.parameters,&body.locals)
                .unwrap();
        }
        // Reject a C short/char index until promotions are modeled.
        assert!(checked_fp_index(&FpIndex::Constant {
            bits:2,ty:ScalarType::Int {bits:16,signed:true},
        },&body.parameters,&body.locals).is_err());
        // Checked pointer locals must be definitely initialized on all paths.
        let local=ScalarFloatBody {
            name:"m14_indexed_uninitialized_local".into(),
            parameters:vec![source],result:ScalarType::Float(f64ty),
            locals:vec![ScalarType::DataPointer(f64ty)],
            statements:vec![FloatStmt::Return(FloatExpr::LoadIndexed {
                pointer:PointerSource::Local(0),
                index:FpIndex::Parameter {parameter:0,ty:source},ty:f64ty,
            })],
        };
        assert!(emit_scalar_float_bodies(&[local]).is_err());
    }
    #[test]
    fn m14_addressed_fp_local_is_memory_backed_and_source_checked() {
        let ty=FloatType::F64;
        let fp=ScalarType::Float(ty);
        let body=ScalarFloatBody {
            name:"m14_addressed_fp_local_unit".into(),
            parameters:vec![fp],result:fp,
            locals:vec![ScalarType::StackFloat(ty),ScalarType::DataPointer(ty)],
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::AssignDataPointer {
                    local:1,ty,source:PointerSource::AddressedLocal(0),
                },
                FloatStmt::StorePointerLocal {
                    local:1,ty,value:FloatExpr::Constant64(0x8000_0000_0000_0000),
                },
                FloatStmt::Return(FloatExpr::Local(0)),
            ],
        };
        let elf=emit_scalar_float_bodies(&[body.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        let mut bad=body.clone();
        bad.statements.remove(0);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        bad.locals[0]=ScalarType::Float(ty);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        bad.locals[0]=ScalarType::StackFloat(FloatType::F32);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body.clone();
        bad.statements[1]=FloatStmt::AssignDataPointer {
            local:1,ty,source:PointerSource::Local(0),
        };
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=body;
        bad.locals[1]=ScalarType::FunctionPointer(crate::TypeId(127));
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
    }
    #[test]
    fn m14_data_pointer_ssa_local_definite_assignment_and_memory() {
        let ty=FloatType::F64;
        let pointer=ScalarType::DataPointer(ty);
        let fp=ScalarType::Float(ty);
        let baseline=ScalarFloatBody {
            name:"m14_data_ptr_local_test".into(),
            parameters:vec![pointer,fp],result:fp,
            locals:vec![pointer],
            statements:vec![
                FloatStmt::AssignDataPointer {
                    local:0,ty,source:PointerSource::Parameter(0),
                },
                FloatStmt::StorePointerLocal {
                    local:0,ty,value:FloatExpr::Parameter(1),
                },
                FloatStmt::Return(FloatExpr::LoadPointerLocal {local:0,ty}),
            ],
        };
        let elf=emit_scalar_float_bodies(&[baseline.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        let mut bad=baseline.clone();
        bad.statements.remove(0);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=baseline.clone();
        bad.statements[0]=FloatStmt::AssignDataPointer {
            local:0,ty,source:PointerSource::Local(0),
        };
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=baseline.clone();
        bad.parameters[0]=ScalarType::DataPointer(FloatType::F32);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=baseline.clone();
        bad.locals[0]=ScalarType::Float(ty);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=baseline;
        bad.statements[1]=FloatStmt::StorePointerLocal {
            local:0,ty:FloatType::F32,value:FloatExpr::Parameter(1),
        };
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
    }
    #[test]
    fn source_authorized_external_scalar_imports_are_typed_and_restricted() {
        let params=vec![ScalarType::Float(FloatType::F64)];
        let external=FloatExpr::CallExternal {
            callee:"m14_foreign_lib".into(),
            parameters:params.clone(),
            return_type:FloatType::F64,
            arguments:vec![ScalarCallArg::Float(FloatExpr::Parameter(0))],
        };
        let build=|name:&str,expr:FloatExpr|ScalarFloatBody {
            name:name.into(),parameters:params.clone(),
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],statements:vec![FloatStmt::Return(expr)],
        };
        let caller=build("m14_import_caller",external.clone());
        // Public FloatExpr reference API is *never* permission to import.
        assert!(emit_scalar_float_bodies(&[caller.clone()]).is_err());
        let bytes=emit_scalar_float_bodies_internal(&[caller.clone()],true).unwrap();
        assert_eq!(&bytes[..4],b"\x7fELF");
        // Identical multiple call sites share the same exact declaration.
        let same=build("m14_second_caller",external.clone());
        assert!(emit_scalar_float_bodies_internal(&[caller.clone(),same],true).is_ok());
        let mut conflict=external.clone();
        if let FloatExpr::CallExternal {parameters,arguments,..}=&mut conflict {
            *parameters=vec![ScalarType::Float(FloatType::F32)];
            *arguments=vec![ScalarCallArg::Float(FloatExpr::Constant32(0))];
        }
        assert!(emit_scalar_float_bodies_internal(
            &[caller.clone(),build("m14_conflicting_caller",conflict)],true).is_err());
        let defined=build("m14_foreign_lib",FloatExpr::Parameter(0));
        assert!(emit_scalar_float_bodies_internal(
            &[caller.clone(),defined],true).is_err());
        let mut builtin=external.clone();
        if let FloatExpr::CallExternal {callee,..}=&mut builtin {
            *callee="__atomic_fake".into();
        }
        assert!(emit_scalar_float_bodies_internal(
            &[build("m14_builtin_caller",builtin)],true).is_err());
        let mut name=external;
        if let FloatExpr::CallExternal {callee,..}=&mut name {
            *callee="namespace::not_a_C_symbol".into();
        }
        assert!(emit_scalar_float_bodies_internal(
            &[build("m14_non_c_caller",name)],true).is_err());
    }


    #[test]
    fn checked_integer_literals_convert_numerically_and_keep_u64_bits() {
        let cases=[
            (ScalarType::Int {bits:32,signed:true},0x7fff_ffff_u64),
            (ScalarType::Int {bits:32,signed:false},0xffff_ffff_u64),
            (ScalarType::Int {bits:64,signed:true},0x7fff_ffff_ffff_ffff_u64),
            (ScalarType::Int {bits:64,signed:false},u64::MAX),
        ];
        for (index,(source,bits)) in cases.into_iter().enumerate() {
            for to in [FloatType::F32,FloatType::F64] {
                let function=ScalarFloatBody {
                    name:format!("m14_literal_conv_{index}_{to:?}"),
                    parameters:vec![],result:ScalarType::Float(to),
                    locals:vec![],
                    statements:vec![FloatStmt::Return(FloatExpr::IntegerConstantCast {
                        bits,source,to,
                    })],
                };
                let bytes=emit_scalar_float_bodies(&[function.clone()]).unwrap();
                assert_eq!(&bytes[..4],b"\x7fELF");
                let mut bad=function.clone();
                if let FloatStmt::Return(FloatExpr::IntegerConstantCast {source,..})=
                    &mut bad.statements[0] {
                    *source=ScalarType::Float(FloatType::F64);
                }
                assert!(emit_scalar_float_bodies(&[bad]).is_err());
                let mut bad=function;
                if let FloatStmt::Return(FloatExpr::IntegerConstantCast {bits,source,..})=
                    &mut bad.statements[0] {
                    *bits=0x1_0000_0000_u64;
                    *source=ScalarType::Int {bits:32,signed:false};
                }
                assert!(emit_scalar_float_bodies(&[bad]).is_err());
            }
        }
        assert!(checked_integer_literal(
            ScalarType::Int {bits:32,signed:true},0xffff_ffff).is_err());
        assert!(checked_integer_literal(
            ScalarType::Int {bits:8,signed:false},7).is_err());
        let external=ScalarFloatBody {
            name:"m14_integer_literal_external".into(),
            parameters:vec![],result:ScalarType::Float(FloatType::F64),
            locals:vec![],statements:vec![FloatStmt::Return(FloatExpr::CallExternal {
                callee:"m14_import_literal".into(),
                parameters:vec![ScalarType::Int {bits:64,signed:false}],
                return_type:FloatType::F64,
                arguments:vec![ScalarCallArg::IntegerConstant {
                    bits:u64::MAX,ty:ScalarType::Int {bits:64,signed:false},
                }],
            })],
        };
        assert!(emit_scalar_float_bodies_internal(&[external.clone()],true).is_ok());
        assert!(emit_scalar_float_bodies_internal(&[external.clone()],false).is_err());
        let mut bad=external;
        if let FloatStmt::Return(FloatExpr::CallExternal {arguments,..})=
            &mut bad.statements[0] {
            arguments[0]=ScalarCallArg::IntegerConstant {
                bits:u64::MAX,ty:ScalarType::Int {bits:64,signed:true},
            };
        }
        assert!(emit_scalar_float_bodies_internal(&[bad],true).is_err());
    }
    #[test]
    fn indirect_integer_return_keeps_rax_and_rejects_bad_prototypes() {
        let pointer=crate::TypeId(123456);
        let result_types=[
            ScalarType::Int {bits:32,signed:true},
            ScalarType::Int {bits:32,signed:false},
            ScalarType::Int {bits:64,signed:true},
            ScalarType::Int {bits:64,signed:false},
        ];
        for (index,result) in result_types.iter().copied().enumerate() {
            let original=FloatStmt::ReturnIndirectInteger {
                pointer:PointerSource::Parameter(0),
                pointer_type:pointer,
                parameters:vec![ScalarType::Int {bits:32,signed:true},
                                ScalarType::Float(FloatType::F64)],
                return_type:result,
                arguments:vec![ScalarCallArg::IntegerParameter(1),
                               ScalarCallArg::Float(FloatExpr::Parameter(2))],
            };
            let function=ScalarFloatBody {
                name:format!("indirect_integer_result_{index}"),
                parameters:vec![
                    ScalarType::FunctionPointer(pointer),
                    ScalarType::Int {bits:32,signed:true},
                    ScalarType::Float(FloatType::F64),
                ],
                result,locals:vec![],statements:vec![original.clone()],
            };
            let bytes=emit_scalar_float_bodies(&[function.clone()]).unwrap();
            assert_eq!(&bytes[..4],b"\x7fELF");
            let mut bad=function.clone();
            bad.parameters[0]=ScalarType::Int {bits:64,signed:false};
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=function.clone();
            if let FloatStmt::ReturnIndirectInteger {return_type,..}=
                &mut bad.statements[0] {
                *return_type=ScalarType::Float(FloatType::F64);
            }
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=function.clone();
            if let FloatStmt::ReturnIndirectInteger {arguments,..}=
                &mut bad.statements[0] {
                *arguments=vec![ScalarCallArg::IntegerParameter(1),
                    ScalarCallArg::Float(FloatExpr::IntegerParameterCast {
                        parameter:0,to:FloatType::F64})];
            }
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=function.clone();
            if let FloatStmt::ReturnIndirectInteger {pointer,..}=
                &mut bad.statements[0] {
                *pointer=PointerSource::Parameter(1);
            }
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=function.clone();
            bad.locals.push(ScalarType::Float(FloatType::F64));
            if let FloatStmt::ReturnIndirectInteger {arguments,..}=
                &mut bad.statements[0] {
                arguments[1]=ScalarCallArg::Float(FloatExpr::Local(0));
            }
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
        }
    }

    #[test]
    fn typed_fp_memory_formals_have_exact_abi_and_real_load_store() {
        let ptr=ScalarType::DataPointer(FloatType::F64);
        let load=FloatExpr::LoadPointerParameter {
            parameter:0,ty:FloatType::F64,
        };
        let f=ScalarFloatBody {
            name:"m14_pointer_memory".into(),
            parameters:vec![ptr,ScalarType::Float(FloatType::F64)],
            result:ScalarType::Float(FloatType::F64),locals:vec![],
            statements:vec![
                FloatStmt::StorePointerParameter {
                    parameter:0,ty:FloatType::F64,
                    value:FloatExpr::Parameter(1),
                },
                FloatStmt::Return(load.clone()),
            ],
        };
        let bytes=emit_scalar_float_bodies(&[f.clone()]).unwrap();
        assert_eq!(&bytes[..4],b"\x7fELF");
        let mut wrong=f.clone();
        wrong.parameters[0]=ScalarType::FunctionPointer(crate::TypeId(77));
        assert!(emit_scalar_float_bodies(&[wrong]).is_err());
        let mut wrong=f.clone();
        wrong.parameters[0]=ScalarType::Int{bits:64,signed:false};
        assert!(emit_scalar_float_bodies(&[wrong]).is_err());
        let mut wrong=f.clone();
        wrong.statements=vec![FloatStmt::Return(FloatExpr::LoadPointerParameter {
            parameter:1,ty:FloatType::F64,
        })];
        assert!(emit_scalar_float_bodies(&[wrong]).is_err());
        let mut wrong=f.clone();
        if let FloatStmt::StorePointerParameter {ty,..}=&mut wrong.statements[0] {
            *ty=FloatType::F32;
        }
        assert!(emit_scalar_float_bodies(&[wrong]).is_err());
        let mut wrong=f.clone();
        if let FloatStmt::StorePointerParameter {value,..}=&mut wrong.statements[0] {
            *value=FloatExpr::Constant32(1.0f32.to_bits());
        }
        assert!(emit_scalar_float_bodies(&[wrong]).is_err());
    }

    #[test]
    fn native_fp_ternary_value_is_typed_lazy_and_checks_both_arms() {
        let cond=FloatCondition {
            op:FloatPredicate::Ne,left:FloatExpr::Parameter(0),
            right:FloatExpr::Constant64(0.0f64.to_bits()),
        };
        let choose=FloatExpr::Conditional {
            condition:Box::new(cond.clone()),
            yes:Box::new(FloatExpr::Parameter(1)),
            no:Box::new(FloatExpr::Parameter(2)),
        };
        let build=|expr:FloatExpr|ScalarFloatBody {
            name:"m14_typed_conditional".into(),
            parameters:vec![ScalarType::Float(FloatType::F64);3],
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],statements:vec![FloatStmt::Return(expr)],
        };
        let bytes=emit_scalar_float_bodies(&[build(choose.clone())]).unwrap();
        assert_eq!(&bytes[..4],b"\x7fELF");
        let mut mismatched=choose.clone();
        if let FloatExpr::Conditional {no,..}=&mut mismatched {
            *no=Box::new(FloatExpr::Constant32(0.0f32.to_bits()));
        }
        assert!(emit_scalar_float_bodies(&[build(mismatched)]).is_err());
        let mut bad_condition=choose.clone();
        if let FloatExpr::Conditional {condition,..}=&mut bad_condition {
            condition.right=FloatExpr::Constant32(0.0f32.to_bits());
        }
        assert!(emit_scalar_float_bodies(&[build(bad_condition)]).is_err());
        let mut bad_call=choose;
        if let FloatExpr::Conditional {yes,..}=&mut bad_call {
            *yes=Box::new(FloatExpr::Call {callee:"absent".into(),
                parameters:vec![],return_type:FloatType::F64,arguments:vec![]});
        }
        // Even a dynamically untaken arm must have a verified call target.
        assert!(emit_scalar_float_bodies(&[build(bad_call)]).is_err());
    }

    #[test]
    fn typed_callable_pointer_locals_propagate_ssa_and_validate_definite_assignment() {
        let ptr=crate::TypeId(4096);
        let call=FloatExpr::CallIndirect {
            pointer:PointerSource::Local(0),pointer_type:ptr,
            parameters:vec![ScalarType::Float(FloatType::F64)],
            return_type:FloatType::F64,
            arguments:vec![ScalarCallArg::Float(FloatExpr::Parameter(1))],
        };
        let function=ScalarFloatBody {
            name:"m14_pointer_ssa_local".into(),
            parameters:vec![ScalarType::FunctionPointer(ptr),
                            ScalarType::Float(FloatType::F64)],
            result:ScalarType::Float(FloatType::F64),
            locals:vec![ScalarType::FunctionPointer(ptr)],
            statements:vec![
                FloatStmt::AssignPointer {
                    local:0,pointer_type:ptr,source:PointerSource::Parameter(0),
                },
                FloatStmt::Return(call.clone()),
            ],
        };
        let object=emit_scalar_float_bodies(&[function.clone()]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        let mut bad=function.clone();
        bad.statements=vec![FloatStmt::Return(call.clone())];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=function.clone();
        bad.statements=vec![
            FloatStmt::AssignPointer {
                local:0,pointer_type:ptr,source:PointerSource::Local(0),
            },
            FloatStmt::Return(call.clone()),
        ];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=function.clone();
        bad.locals[0]=ScalarType::Float(FloatType::F64);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=function.clone();
        bad.statements=vec![
            FloatStmt::AssignPointer {
                local:0,pointer_type:crate::TypeId(4097),
                source:PointerSource::Parameter(0),
            },
            FloatStmt::Return(call.clone()),
        ];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let cond=FloatCondition {
            op:FloatPredicate::Gt,
            left:FloatExpr::Parameter(1),
            right:FloatExpr::Constant64(0.0f64.to_bits()),
        };
        let mut bad=function.clone();
        bad.statements=vec![
            FloatStmt::IfBlock(cond.clone(),vec![FloatStmt::AssignPointer {
                local:0,pointer_type:ptr,source:PointerSource::Parameter(0),
            }],vec![]),
            FloatStmt::Return(call.clone()),
        ];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut valid=function.clone();
        valid.statements=vec![
            FloatStmt::IfBlock(cond,vec![FloatStmt::AssignPointer {
                local:0,pointer_type:ptr,source:PointerSource::Parameter(0),
            }],vec![FloatStmt::AssignPointer {
                local:0,pointer_type:ptr,source:PointerSource::Parameter(0),
            }]),
            FloatStmt::Return(call),
        ];
        assert!(emit_scalar_float_bodies(&[valid]).is_ok());
    }

    #[test]
    fn function_pointer_formal_indirect_call_checks_abi_classes_and_target_identity() {
        let ptr=crate::TypeId(987);
        let signature=vec![
            ScalarType::FunctionPointer(ptr),
            ScalarType::Int {bits:32,signed:true},
            ScalarType::Float(FloatType::F64),
        ];
        let call=FloatExpr::CallIndirect {
            pointer:PointerSource::Parameter(0),pointer_type:ptr,
            parameters:vec![
                ScalarType::Int {bits:32,signed:true},
                ScalarType::Float(FloatType::F64),
            ],
            return_type:FloatType::F64,
            arguments:vec![
                ScalarCallArg::IntegerParameter(1),
                ScalarCallArg::Float(FloatExpr::Parameter(2)),
            ],
        };
        let good=ScalarFloatBody {
            name:"m14_function_pointer_formal".into(),
            parameters:signature.clone(),result:ScalarType::Float(FloatType::F64),
            locals:vec![],statements:vec![FloatStmt::Return(call.clone())],
        };
        let elf=emit_scalar_float_bodies(&[good.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        // A raw integer, another pointer type, an FP parameter, and
        // swapped argument classes may never stand in for this callee.
        let mut bad=good.clone();
        bad.parameters[0]=ScalarType::Int {bits:64,signed:false};
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=good.clone();
        bad.parameters[0]=ScalarType::FunctionPointer(crate::TypeId(988));
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=good.clone();
        bad.parameters[0]=ScalarType::Float(FloatType::F64);
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=good.clone();
        let mut wrong=call.clone();
        if let FloatExpr::CallIndirect {arguments,..}=&mut wrong {
            *arguments=vec![
                ScalarCallArg::Float(FloatExpr::Parameter(2)),
                ScalarCallArg::IntegerParameter(1),
            ];
        }
        bad.statements=vec![FloatStmt::Return(wrong)];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=good;
        let mut wrong=call;
        if let FloatExpr::CallIndirect {pointer,..}=&mut wrong {
            *pointer=PointerSource::Parameter(2);
        }
        bad.statements=vec![FloatStmt::Return(wrong)];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
    }

    #[test]
    fn mixed_intra_module_direct_calls_check_full_typed_abi() {
        let signature=vec![
            ScalarType::Int {bits:32,signed:true},
            ScalarType::Float(FloatType::F64),
        ];
        let base=ScalarFloatBody {
            name:"m14_call_target".into(),
            parameters:signature.clone(),
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],
            statements:vec![FloatStmt::Return(FloatExpr::Add(
                Box::new(FloatExpr::IntegerParameterCast {
                    parameter:0,to:FloatType::F64,
                }),
                Box::new(FloatExpr::Parameter(1)),
            ))],
        };
        let call=FloatExpr::Call {
            callee:base.name.clone(),
            parameters:signature.clone(),
            return_type:FloatType::F64,
            arguments:vec![
                ScalarCallArg::IntegerParameter(0),
                ScalarCallArg::Float(FloatExpr::Parameter(1)),
            ],
        };
        let caller=ScalarFloatBody {
            name:"m14_call_caller".into(),
            parameters:signature,
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],
            statements:vec![FloatStmt::Return(call.clone())],
        };
        let elf=emit_scalar_float_bodies(&[caller.clone(),base.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        let mut bad=caller.clone();
        let mut unknown=call.clone();
        if let FloatExpr::Call {callee,..}=&mut unknown {
            *callee="missing".into();
        }
        bad.statements=vec![FloatStmt::Return(unknown)];
        assert!(emit_scalar_float_bodies(&[bad,base.clone()]).is_err());
        let mut bad=caller.clone();
        let mut swapped=call.clone();
        if let FloatExpr::Call {parameters,..}=&mut swapped {
            *parameters=vec![ScalarType::Float(FloatType::F64),
                ScalarType::Int {bits:32,signed:true}];
        }
        bad.statements=vec![FloatStmt::Return(swapped)];
        assert!(emit_scalar_float_bodies(&[bad,base.clone()]).is_err());
        let mut bad=caller;
        let mut mistyped=call.clone();
        if let FloatExpr::Call {arguments,..}=&mut mistyped {
            *arguments=vec![ScalarCallArg::IntegerParameter(0),
                ScalarCallArg::IntegerParameter(0)];
        }
        bad.statements=vec![FloatStmt::Return(mistyped)];
        assert!(emit_scalar_float_bodies(&[bad,base.clone()]).is_err());
        let mut bad=base.clone();
        bad.result=ScalarType::Int {bits:32,signed:true};
        bad.statements=vec![FloatStmt::ReturnInteger(
            FloatExpr::Parameter(1),bad.result,
        )];
        let caller=ScalarFloatBody {
            name:"caller_int_result".into(),
            parameters:vec![],
            result:ScalarType::Float(FloatType::F64),
            locals:vec![],
            statements:vec![FloatStmt::Return(call)],
        };
        assert!(emit_scalar_float_bodies(&[caller,bad]).is_err());
    }

    #[test]
    fn scalar_fp_to_integer_returns_type_check_and_emit_rax() {
        let types=[
            ScalarType::Int {bits:32,signed:true},
            ScalarType::Int {bits:32,signed:false},
            ScalarType::Int {bits:64,signed:true},
            ScalarType::Int {bits:64,signed:false},
        ];
        for (index,result) in types.iter().copied().enumerate() {
            let f=ScalarFloatBody {
                name:format!("m14_integer_result_{index}"),
                parameters:vec![ScalarType::Int {bits:32,signed:true},
                                ScalarType::Float(FloatType::F64)],
                result,locals:vec![],
                statements:vec![FloatStmt::ReturnInteger(
                    FloatExpr::Add(
                        Box::new(FloatExpr::IntegerParameterCast {
                            parameter:0,to:FloatType::F64,
                        }),
                        Box::new(FloatExpr::Parameter(1))),
                    result,
                )],
            };
            assert!(emit_scalar_float_bodies(&[f.clone()]).is_ok());
            let mut bad=f.clone();
            bad.statements=vec![FloatStmt::Return(FloatExpr::Parameter(1))];
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=f.clone();
            bad.statements=vec![FloatStmt::ReturnInteger(
                FloatExpr::Parameter(1),ScalarType::Float(FloatType::F64))];
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
            let mut bad=f;
            bad.statements=vec![FloatStmt::ReturnInteger(
                FloatExpr::IntegerParameterCast {
                    parameter:1,to:FloatType::F64,
                },result)];
            assert!(emit_scalar_float_bodies(&[bad]).is_err());
        }
    }

    #[test]
    fn mixed_integer_sse_formals_are_checked_and_explicitly_converted() {
        use ScalarType::*;
        let params=vec![Int {bits:32,signed:true},Float(FloatType::F64),
            Int {bits:64,signed:false},Float(FloatType::F32)];
        let i0=FloatExpr::IntegerParameterCast {
            parameter:0,to:FloatType::F64,
        };
        let i2=FloatExpr::IntegerParameterCast {
            parameter:2,to:FloatType::F64,
        };
        let rhs=FloatExpr::Convert(FloatType::F64,
            Box::new(FloatExpr::Parameter(3)));
        let expr=FloatExpr::Add(Box::new(FloatExpr::Add(
            Box::new(i0.clone()),Box::new(FloatExpr::Parameter(1)))),
            Box::new(FloatExpr::Add(Box::new(i2.clone()),Box::new(rhs))));
        let func=ScalarFloatBody {
            name:"m14_mixed_unit".into(),
            parameters:params.clone(),result:ScalarType::Float(FloatType::F64),
            locals:vec![],statements:vec![FloatStmt::Return(expr)],
        };
        let elf=emit_scalar_float_bodies(&[func.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        // Integers may not masquerade as the float arguments with which
        // they share source order, nor can an FP argument be cast as integer.
        let mut bad=func.clone();
        bad.statements=vec![FloatStmt::Return(FloatExpr::Parameter(0))];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=func.clone();
        bad.statements=vec![FloatStmt::Return(FloatExpr::IntegerParameterCast {
            parameter:1,to:FloatType::F64,
        })];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
        let mut bad=func;
        bad.parameters[0]=Float(FloatType::F64);
        bad.statements=vec![FloatStmt::Return(i0)];
        assert!(emit_scalar_float_bodies(&[bad]).is_err());
    }

    #[test]
    fn fp_if_assignment_merge_is_typed_and_definitely_initialized() {
        let cond=FloatCondition {
            op:FloatPredicate::Lt,
            left:FloatExpr::Parameter(0),
            right:FloatExpr::Parameter(1),
        };
        let valid=FloatBodyFunction {
            name:"m14_merge_unit".into(),
            parameters:vec![FloatType::F64,FloatType::F64],
            result:FloatType::F64,
            locals:vec![FloatType::F64,FloatType::F64],
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::IfAssign(cond.clone(),
                    vec![
                        (1,FloatExpr::Add(
                            Box::new(FloatExpr::Local(0)),
                            Box::new(FloatExpr::Parameter(1)))),
                        (0,FloatExpr::Local(1)),
                    ],
                    vec![
                        (1,FloatExpr::Sub(
                            Box::new(FloatExpr::Local(0)),
                            Box::new(FloatExpr::Parameter(1)))),
                        (0,FloatExpr::Local(1)),
                    ],
                ),
                FloatStmt::Return(FloatExpr::Local(0)),
            ],
        };
        let elf=emit_float_bodies(&[valid.clone()]).unwrap();
        assert_eq!(&elf[..4],b"\x7fELF");
        // An initialized local modified in just one branch remains defined
        // because its prior value is live along the other predecessor.
        let mut one_side=valid.clone();
        one_side.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Parameter(1))],
                vec![(1,FloatExpr::Parameter(0))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[one_side]).is_ok());
        // Empty false (or true) arms carry a previously defined value.
        let mut no_else=valid.clone();
        no_else.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Parameter(1))],vec![]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[no_else]).is_ok());
        let mut empty_then=valid.clone();
        empty_then.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            FloatStmt::IfAssign(cond.clone(),
                vec![],vec![(0,FloatExpr::Parameter(1))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[empty_then]).is_ok());
        // But a value defined on only one predecessor is not initialized
        // after the merge; another local's assignment cannot fix it.
        let mut uninit=valid.clone();
        uninit.statements=vec![
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Parameter(0))],
                vec![(1,FloatExpr::Parameter(1))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[uninit]).is_err());
        let mut uninit_in_arm=valid.clone();
        uninit_in_arm.statements=vec![
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Local(0))],
                vec![(0,FloatExpr::Parameter(1))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[uninit_in_arm]).is_err());
        let mut wrong_type=valid.clone();
        wrong_type.statements=vec![
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Constant32(0))],
                vec![(0,FloatExpr::Parameter(0))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[wrong_type]).is_err());
        let mut missing_else_uninit=valid.clone();
        missing_else_uninit.statements=vec![
            FloatStmt::IfAssign(cond.clone(),
                vec![(0,FloatExpr::Parameter(0))],vec![]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[missing_else_uninit]).is_err());
        let mut no_effect=valid;
        no_effect.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            FloatStmt::IfAssign(cond,vec![],vec![]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[no_effect]).is_err());
    }

    #[test]
    fn fp_while_for_do_while_loop_phi_and_flow_safety() {
        let lt=FloatCondition {
            op:FloatPredicate::Lt,
            left:FloatExpr::Local(0),
            right:FloatExpr::Parameter(1),
        };
        let plus_one=FloatExpr::Add(Box::new(FloatExpr::Local(0)),
            Box::new(FloatExpr::Constant64(1.0f64.to_bits())));
        let mut f=FloatBodyFunction {
            name:"m14_while_phi".into(),
            parameters:vec![FloatType::F64,FloatType::F64],
            locals:vec![FloatType::F64,FloatType::F64],
            result:FloatType::F64,
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::Assign(1,FloatExpr::Constant64(0.0f64.to_bits())),
                FloatStmt::While(lt.clone(),vec![
                    FloatStmt::Assign(1,FloatExpr::Add(
                        Box::new(FloatExpr::Local(1)),
                        Box::new(FloatExpr::Local(0)))),
                    FloatStmt::Assign(0,plus_one.clone()),
                ]),
                FloatStmt::Return(FloatExpr::Local(1)),
            ],
        };
        let object=emit_float_bodies(&[f.clone()]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        f.name="m14_for_phi".into();
        f.statements=vec![
            FloatStmt::Assign(1,FloatExpr::Constant64(0.0f64.to_bits())),
            FloatStmt::For {
                init:vec![FloatStmt::Assign(0,FloatExpr::Parameter(0))],
                condition:Some(lt.clone()),
                increment:vec![FloatStmt::Assign(0,plus_one.clone())],
                body:vec![FloatStmt::IfBlock(FloatCondition {
                    op:FloatPredicate::Lt,
                    left:FloatExpr::Local(0),
                    right:FloatExpr::Constant64(0.0f64.to_bits()),
                },vec![FloatStmt::Continue],vec![
                    FloatStmt::Assign(1,FloatExpr::Add(
                        Box::new(FloatExpr::Local(1)),
                        Box::new(FloatExpr::Local(0)))),
                ])],
            },
            FloatStmt::Return(FloatExpr::Local(1)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_ok());
        f.name="m14_do_phi".into();
        f.statements=vec![
            FloatStmt::DoWhile(vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::Assign(1,FloatExpr::Parameter(1)),
            ],FloatCondition {
                op:FloatPredicate::Lt,
                left:FloatExpr::Local(0),
                right:FloatExpr::Local(1),
            }),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_ok());
        // A while/for may execute zero times: body-only definitions are
        // *not* live after the normal false edge.
        f.statements=vec![
            FloatStmt::While(FloatCondition {
                op:FloatPredicate::Lt,left:FloatExpr::Parameter(0),
                right:FloatExpr::Parameter(1),
            },vec![FloatStmt::Assign(0,FloatExpr::Parameter(0))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_err());
        // A loop header is evaluated before its first body execution.
        f.statements=vec![
            FloatStmt::While(lt.clone(),vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            ]),
            FloatStmt::Return(FloatExpr::Parameter(0)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_err());
        // Continue routes directly to the for increment, bypassing v's
        // assignment on some paths. The increment must fail before codegen.
        f.statements=vec![
            FloatStmt::For {
                init:vec![FloatStmt::Assign(0,FloatExpr::Parameter(0))],
                condition:Some(lt.clone()),
                increment:vec![FloatStmt::Assign(0,FloatExpr::Local(1))],
                body:vec![FloatStmt::IfBlock(lt,
                    vec![FloatStmt::Continue],
                    vec![FloatStmt::Assign(1,plus_one.clone())])],
            },
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_err());
        // Even do-while's first test is unsafe if a branch can skip the
        // assignment, including by continue.
        f.statements=vec![
            FloatStmt::DoWhile(vec![FloatStmt::IfBlock(FloatCondition {
                op:FloatPredicate::Lt,left:FloatExpr::Parameter(0),
                right:FloatExpr::Parameter(1),
            },vec![FloatStmt::Continue],
              vec![FloatStmt::Assign(0,FloatExpr::Parameter(0))])],
            FloatCondition {
                op:FloatPredicate::Lt,left:FloatExpr::Local(0),
                right:FloatExpr::Parameter(1),
            }),
            FloatStmt::Return(FloatExpr::Parameter(0)),
        ];
        assert!(emit_float_bodies(&[f]).is_err());
    }

    #[test]
    fn fp_loop_break_edges_and_nested_returns() {
        let cond=FloatCondition {
            op:FloatPredicate::Gt,
            left:FloatExpr::Local(0),right:FloatExpr::Parameter(0),
        };
        let mut f=FloatBodyFunction {
            name:"m14_loop_break".into(),
            parameters:vec![FloatType::F64],
            result:FloatType::F64,
            locals:vec![FloatType::F64,FloatType::F64],
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::For {init:vec![],condition:None,increment:vec![],
                    body:vec![
                        FloatStmt::IfBlock(cond.clone(),
                            vec![FloatStmt::Break],vec![]),
                        FloatStmt::Assign(0,FloatExpr::Add(
                            Box::new(FloatExpr::Local(0)),
                            Box::new(FloatExpr::Constant64(1.0f64.to_bits())))),
                    ]},
                FloatStmt::Return(FloatExpr::Local(0)),
            ],
        };
        assert!(emit_float_bodies(&[f.clone()]).is_ok());
        // A break from the inner loop targets only its own exit.
        f.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Parameter(0)),
            FloatStmt::While(cond.clone(),vec![
                FloatStmt::For {init:vec![],condition:None,increment:vec![],
                    body:vec![FloatStmt::Break]},
                FloatStmt::Return(FloatExpr::Local(0)),
            ]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[f.clone()]).is_ok());
        // A break route must not promote a one-sided local assignment.
        f.statements=vec![
            FloatStmt::For {init:vec![],condition:None,increment:vec![],
                body:vec![FloatStmt::IfBlock(FloatCondition {
                    op:FloatPredicate::Gt,
                    left:FloatExpr::Parameter(0),
                    right:FloatExpr::Constant64(0.0f64.to_bits()),
                },vec![FloatStmt::Break],vec![
                    FloatStmt::Assign(1,FloatExpr::Parameter(0)),
                    FloatStmt::Break,
                ])]},
            FloatStmt::Return(FloatExpr::Local(1)),
        ];
        assert!(emit_float_bodies(&[f]).is_err());
    }

    #[test]
    fn fp_nested_joins_preserve_live_ins_and_reject_partial_initialization() {
        let outer=FloatCondition {op:FloatPredicate::Gt,
            left:FloatExpr::Parameter(0),right:FloatExpr::Parameter(1)};
        let inner=FloatCondition {op:FloatPredicate::Lt,
            left:FloatExpr::Parameter(0),
            right:FloatExpr::Constant64(0.0f64.to_bits())};
        let mut f=FloatBodyFunction {
            name:"m14_nested_unit".into(),
            parameters:vec![FloatType::F64,FloatType::F64],
            result:FloatType::F64,locals:vec![FloatType::F64],
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(1)),
                FloatStmt::IfBlock(outer.clone(),
                    vec![FloatStmt::IfAssign(inner.clone(),
                        vec![(0,FloatExpr::Parameter(0))],vec![])],
                    vec![(FloatStmt::Assign(0,FloatExpr::Parameter(1)))]),
                FloatStmt::Return(FloatExpr::Local(0)),
            ],
        };
        assert!(emit_float_bodies(&[f.clone()]).is_ok());
        // A nested branch may not initialize a previously undefined value
        // on only one of its predecessors, even if the outer else does.
        f.statements.remove(0);
        assert!(emit_float_bodies(&[f.clone()]).is_err());
        // Inner conditions are checked on the active path, not with an
        // overoptimistic union of values from the outer branches.
        f.statements=vec![
            FloatStmt::IfBlock(outer,
                vec![FloatStmt::IfAssign(FloatCondition {
                    op:FloatPredicate::Gt,left:FloatExpr::Local(0),
                    right:FloatExpr::Parameter(0),
                },vec![(0,FloatExpr::Parameter(0))],vec![])],
                vec![FloatStmt::Assign(0,FloatExpr::Parameter(1))]),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[f]).is_err());
    }

    #[test]
    fn fp_predicates_check_nan_correctly_and_fail_closed() {
        let condition=FloatCondition {
            op:FloatPredicate::Ne,
            left:FloatExpr::Parameter(0),
            right:FloatExpr::Parameter(1),
        };
        let valid=FloatBodyFunction {
            name:"m14_unit_compare".into(),
            parameters:vec![FloatType::F64,FloatType::F64],
            result:FloatType::F64,locals:vec![],
            statements:vec![FloatStmt::IfReturn(condition.clone(),
                FloatExpr::Constant64(11.0f64.to_bits()),
                FloatExpr::Constant64(22.0f64.to_bits()))],
        };
        let object=emit_float_bodies(&[valid.clone()]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        let mut bad=valid.clone();
        bad.parameters[1]=FloatType::F32;
        assert!(emit_float_bodies(&[bad]).is_err());
        let mut bad=valid.clone();
        bad.statements=vec![FloatStmt::IfReturn(condition,
            FloatExpr::Parameter(0),
            FloatExpr::Constant32(0))];
        assert!(emit_float_bodies(&[bad]).is_err());
        let mut bad=valid;
        bad.statements.push(FloatStmt::Return(FloatExpr::Parameter(0)));
        assert!(emit_float_bodies(&[bad]).is_err());
    }

    #[test]
    fn fp_local_definite_assignment_and_type_checks() {
        let valid=FloatBodyFunction {
            name:"m14_let".into(),
            parameters:vec![FloatType::F32,FloatType::F32],
            result:FloatType::F32,
            locals:vec![FloatType::F32],
            statements:vec![
                FloatStmt::Assign(0,FloatExpr::Parameter(0)),
                FloatStmt::Assign(0,FloatExpr::Add(
                    Box::new(FloatExpr::Local(0)),
                    Box::new(FloatExpr::Parameter(1)))),
                FloatStmt::Return(FloatExpr::Local(0)),
            ],
        };
        let object=emit_float_bodies(&[valid.clone()]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        let mut bad=valid.clone();
        bad.statements=vec![FloatStmt::Return(FloatExpr::Local(0))];
        assert!(emit_float_bodies(&[bad]).is_err());
        let mut bad=valid.clone();
        bad.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Local(0)),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[bad]).is_err());
        let mut bad=valid.clone();
        bad.statements=vec![
            FloatStmt::Assign(0,FloatExpr::Constant64(1.5f64.to_bits())),
            FloatStmt::Return(FloatExpr::Local(0)),
        ];
        assert!(emit_float_bodies(&[bad]).is_err());
        let mut bad=valid;
        bad.statements=vec![
            FloatStmt::Return(FloatExpr::Parameter(0)),
            FloatStmt::Return(FloatExpr::Parameter(1)),
        ];
        assert!(emit_float_bodies(&[bad]).is_err());
    }

    #[test]
    fn rejects_mixed_fp_without_explicit_conversion() {
        let f=FloatFunction{name:"bad".into(),parameters:vec![FloatType::F32,FloatType::F64],
            result:FloatType::F64,expression:bin(0,1)};
        assert!(emit_float_routines(&[f]).is_err());
    }
    #[test]
    fn rejects_wrong_return_type_and_invalid_index() {
        let f=FloatFunction{name:"bad".into(),parameters:vec![FloatType::F32],
            result:FloatType::F64,expression:param(0)};
        assert!(emit_float_routines(&[f]).is_err());
        let f=FloatFunction{name:"bad".into(),parameters:vec![FloatType::F32],
            result:FloatType::F32,expression:param(1)};
        assert!(emit_float_routines(&[f]).is_err());
    }
    #[test]
    fn sysv_sse_registers_and_stack_match_gcc() {
        let functions=vec![
            FloatFunction{name:"m14_add_f32".into(),
                parameters:vec![FloatType::F32;2],
                result:FloatType::F32,expression:bin(0,1)},
            FloatFunction{name:"m14_add_f64".into(),
                parameters:vec![FloatType::F64;2],
                result:FloatType::F64,expression:bin(0,1)},
            FloatFunction{name:"m14_mix_promote".into(),
                parameters:vec![FloatType::F32,FloatType::F64],
                result:FloatType::F64,
                expression:FloatExpr::Add(
                    Box::new(FloatExpr::Convert(FloatType::F64,Box::new(param(0)))),
                    Box::new(param(1)))},
            FloatFunction{name:"m14_mix_demote".into(),
                parameters:vec![FloatType::F64,FloatType::F32],
                result:FloatType::F32,
                expression:FloatExpr::Sub(
                    Box::new(FloatExpr::Convert(FloatType::F32,Box::new(param(0)))),
                    Box::new(param(1)))},
            FloatFunction{name:"m14_stack_f64".into(),
                parameters:vec![FloatType::F64;10],
                result:FloatType::F64,expression:bin(8,9)},
            FloatFunction{name:"m14_constant_f64".into(),
                parameters:vec![],result:FloatType::F64,
                expression:FloatExpr::Constant64(1.25f64.to_bits())},
            FloatFunction{name:"m14_neg_f32".into(),
                parameters:vec![FloatType::F32],result:FloatType::F32,
                expression:FloatExpr::Neg(Box::new(param(0)))},
        ];
        let object=emit_float_routines(&functions).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        use std::process::Command;
        let root=std::env::temp_dir().join(format!(
            "edg_m14_float_{}_{}",std::process::id(),
            std::thread::current().name().unwrap_or("test").replace(' ',"_")));
        std::fs::create_dir_all(&root).unwrap();
        let obj=root.join("float.o");
        let src=root.join("driver.c");
        let exe=root.join("driver");
        std::fs::write(&obj,object).unwrap();
        std::fs::write(&src,r#"
#include <stdio.h>
#include <stdlib.h>
float m14_add_f32(float,float);
double m14_add_f64(double,double);
double m14_mix_promote(float,double);
float m14_mix_demote(double,float);
double m14_stack_f64(double,double,double,double,double,double,double,double,double,double);
double m14_constant_f64(void);
float m14_neg_f32(float);
static void check(int ok,const char* name) {
  if(!ok){fprintf(stderr,"failed: %s\n",name);exit(1);}
}
int main(void) {
  check(m14_add_f32(2.5f,3.25f)==5.75f,"f32 add");
  check(m14_add_f64(-2.0,4.25)==2.25,"f64 add");
  check(m14_mix_promote(2.5f,3.25)==5.75,"f32 -> f64");
  check(m14_mix_demote(8.5,1.25f)==7.25f,"f64 -> f32");
  check(m14_stack_f64(1,2,3,4,5,6,7,8,9.25,10.5)==19.75,"SSE overflow stack");
  check(m14_constant_f64()==1.25,"f64 constant");
  check(m14_neg_f32(2.25f)==-2.25f,"f32 neg");
  return 0;
}
"#).unwrap();
        let cc=Command::new("gcc").args(["-std=c11","-O2","-Wall","-Wextra","-Werror"])
            .arg(&obj).arg(&src).arg("-o").arg(&exe).output().unwrap();
        assert!(cc.status.success(),"GCC: {}",String::from_utf8_lossy(&cc.stderr));
        let run=Command::new(&exe).output().unwrap();
        assert!(run.status.success(),"FP ABI execution: {}",String::from_utf8_lossy(&run.stderr));
        let _=std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod audit_resource_budget_tests {
    use super::*;

    // Opt-in source-level test: the native EDG environment is supplied by
    // compiler-ci. The C driver links separately to check the actual result.
    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_deep_fp_call_decode() {
        let dir=std::env::temp_dir().join(format!("edg-deep-fp-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("deep.c");
        let n=96;
        let mut text=String::from("extern double bump(double); double deep(double x) { return ");
        text.push_str(&"bump(".repeat(n));
        text.push('x');
        text.push_str(&")".repeat(n));
        text.push_str("; }");
        std::fs::write(&source,text).unwrap();
        let input=source.to_str().unwrap();
        let compiled=crate::compile(&["--c11",input]).unwrap();
        let object=maybe_emit_edg_float_object(&compiled.il).unwrap().unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        if let Some(path)=std::env::var_os("EDG_DEEP_NATIVE_FP_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_deep_fp_statement_decode() {
        let dir=std::env::temp_dir().join(format!("edg-deep-fp-stmts-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("deep.c");
        let n=96;
        let mut text=String::from("extern double bump(double); double deep_branches(double x) {\n");
        for i in 0..n {
            text.push_str(&format!("if (x > {i}.0) {{\n"));
        }
        text.push_str("return bump(x);\n");
        for _ in 0..n {text.push_str("} else { return x; }\n");}
        text.push_str("}\n");
        std::fs::write(&source,text).unwrap();
        let compiled=crate::compile(&["--c11",source.to_str().unwrap()]).unwrap();
        // Ensure EDG did not flatten the generated nest before the decoder.
        assert!(compiled.il.statements.iter().any(|s|
            s.path.split('.').filter(|part|*part=="then").count()>=n-1));
        let object=maybe_emit_edg_float_object(&compiled.il).unwrap().unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        if let Some(path)=std::env::var_os("EDG_DEEP_NATIVE_FP_STMT_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deep_fp_expression_emission_preserves_calls_and_conditionals() {
        let ty=ScalarType::Float(FloatType::F64);
        let identity=ScalarFloatBody {
            name:"identity".into(),parameters:vec![ty,ty],result:ty,
            locals:vec![],statements:vec![FloatStmt::Return(FloatExpr::Parameter(1))],
        };
        let mut expr=FloatExpr::Parameter(0);
        for i in 0..192 {
            expr=match i%4 {
                0=>FloatExpr::Neg(Box::new(expr)),
                1=>FloatExpr::Add(Box::new(expr),Box::new(FloatExpr::Constant64(0))),
                2=>FloatExpr::Call {
                    callee:"identity".into(),parameters:vec![ty,ty],return_type:FloatType::F64,
                    arguments:vec![ScalarCallArg::Float(FloatExpr::Constant64(0)),
                        ScalarCallArg::Float(expr)],
                },
                _=>FloatExpr::Conditional {
                    condition:Box::new(FloatCondition {
                        op:FloatPredicate::Ne,left:FloatExpr::Parameter(0),
                        right:FloatExpr::Constant64(0),
                    }),yes:Box::new(expr),no:Box::new(FloatExpr::Constant64(0)),
                },
            };
        }
        let object=emit_scalar_float_bodies(&[identity,ScalarFloatBody {
            name:"deep_fp_expr".into(),parameters:vec![ty],result:ty,
            locals:vec![],statements:vec![FloatStmt::Return(expr)],
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
    }

    #[test]
    fn deep_fp_cfg_emission_preserves_structured_edges() {
        let ty=ScalarType::Float(FloatType::F64);
        let cond=||FloatCondition {
            op:FloatPredicate::Ne,left:FloatExpr::Parameter(0),
            right:FloatExpr::Constant64(0),
        };
        let write=||FloatStmt::Assign(0,FloatExpr::Constant64(0));
        let mut body=vec![write()];
        for i in 0..96 {
            body=match i%4 {
                0=>vec![FloatStmt::IfBlock(cond(),body,vec![write()])],
                1=>vec![FloatStmt::DoWhile(body,cond())],
                2=>vec![FloatStmt::While(cond(),body)],
                _=>vec![FloatStmt::For {init:vec![],condition:Some(cond()),
                    increment:vec![],body}],
            };
        }
        body.insert(0,write());
        body.push(FloatStmt::IfAssign(cond(),vec![(0,FloatExpr::Parameter(0))],vec![]));
        body.push(FloatStmt::Return(FloatExpr::Local(0)));
        let object=emit_scalar_float_bodies(&[ScalarFloatBody {
            name:"deep_fp_cfg".into(),parameters:vec![ty],result:ty,
            locals:vec![ty],statements:body,
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
    }

    #[test]
    fn deep_fp_flow_preserves_loop_exits_and_definite_assignment() {
        let ty=ScalarType::Float(FloatType::F64);
        let f=ScalarFloatBody {
            name:"flow".into(),parameters:vec![],result:ty,
            locals:vec![ty],statements:vec![],
        };
        let cond=||FloatCondition {
            op:FloatPredicate::Eq,left:FloatExpr::Constant64(0),
            right:FloatExpr::Constant64(0),
        };
        let write=||FloatStmt::Assign(0,FloatExpr::Constant64(0));
        let read=||FloatStmt::Return(FloatExpr::Local(0));
        let check=|stmts:&[FloatStmt]|check_fp_statements(stmts,&f,vec![false]);
        // Both arms of every nested branch initialize the local.
        let mut body=vec![write()];
        for _ in 0..256 {
            body=vec![FloatStmt::IfBlock(cond(),body,vec![write()])];
        }
        body.push(read());
        assert!(check(&body).unwrap().normal.is_none());
        // Nested do-while executes the innermost write at least once.
        let mut body=vec![write()];
        for _ in 0..256 {body=vec![FloatStmt::DoWhile(body,cond())];}
        body.push(read());
        assert!(check(&body).unwrap().normal.is_none());
        // A while loop can exit before the inner write.
        let mut body=vec![write()];
        for _ in 0..256 {body=vec![FloatStmt::While(cond(),body)];}
        body.push(read());
        assert!(check(&body).is_err());
        let loop_with_break=FloatStmt::For {
            init:vec![],condition:None,increment:vec![],
            body:vec![write(),FloatStmt::Break],
        };
        assert!(check(&[loop_with_break,read()]).unwrap().normal.is_none());
        let bad=FloatStmt::For {
            init:vec![],condition:Some(cond()),increment:vec![FloatStmt::Break],
            body:vec![FloatStmt::Continue],
        };
        assert!(check(&[bad]).is_err());
        assert!(check(&[FloatStmt::Break]).is_err());
        assert!(check(&[write(),read(),write()]).is_err());
    }

    #[test]
    fn deep_fp_expression_checks_preserve_types_and_local_reads() {
        let ty=ScalarType::Float(FloatType::F64);
        let mut expr=FloatExpr::Local(0);
        for i in 0..256 {
            expr=match i%3 {
                0=>FloatExpr::Neg(Box::new(expr)),
                1=>FloatExpr::Add(Box::new(expr),Box::new(FloatExpr::Constant64(0))),
                _=>FloatExpr::Call {
                    callee:"identity".into(),parameters:vec![ty],return_type:FloatType::F64,
                    arguments:vec![ScalarCallArg::Float(expr)],
                },
            };
        }
        assert_eq!(expression_type(&expr,&[],&[ty]).unwrap(),FloatType::F64);
        assert!(expression_type(&expr,&[],&[]).is_err());
        assert!(check_local_reads(&expr,&[true]).is_ok());
        assert!(check_local_reads(&expr,&[false]).is_err());
        let bad=FloatExpr::Add(Box::new(expr),Box::new(FloatExpr::Constant32(0)));
        assert!(expression_type(&bad,&[],&[ty]).is_err());
        let conditional=FloatExpr::Conditional {
            condition:Box::new(FloatCondition {
                op:FloatPredicate::Eq,left:FloatExpr::Constant64(0),
                right:FloatExpr::Constant64(0),
            }),yes:Box::new(FloatExpr::Local(0)),no:Box::new(FloatExpr::Local(1)),
        };
        assert_eq!(expression_type(&conditional,&[],&[ty,ty]).unwrap(),FloatType::F64);
        assert!(check_local_reads(&conditional,&[true,false]).is_err());
        assert!(expression_type(&conditional,&[],&[ty,ScalarType::Float(FloatType::F32)]).is_err());
    }

    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_fp_indexed_symbols_and_addresses() {
        let dir=std::env::temp_dir().join(format!("edg-fp-symbols-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("symbols.c");
        let mut text=String::new();
        for f in 0..8 {
            text.push_str(&format!("double indexed_{f}(double x) {{\n"));
            for i in 0..128 {
                let previous=if i==0 {"x".to_owned()} else {format!("v{}",i-1)};
                text.push_str(&format!("double v{i} = {previous} + 1.0;\n"));
            }
            // The addressed variable must be reloaded after the aliased store.
            text.push_str("double *p = &v63; *p = x + 2.0; return v63 + v127; }\n");
        }
        std::fs::write(&source,text).unwrap();
        let compiled=crate::compile(&["--c11",source.to_str().unwrap()]).unwrap();
        let object=maybe_emit_edg_float_object(&compiled.il).unwrap().unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        if let Some(path)=std::env::var_os("EDG_INDEXED_FP_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_fp_indexed_global_images() {
        let dir=std::env::temp_dir().join(format!("edg-fp-globals-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("globals.c");
        let mut text=String::new();
        for i in 0..256 {
            text.push_str(&format!("double g{i} = {i}.25;\n"));
        }
        text.push_str("double indexed_globals(double x) { g127 = x; return g0 + g127 + g255; }\n");
        std::fs::write(&source,text).unwrap();
        let compiled=crate::compile(&["--c11",source.to_str().unwrap()]).unwrap();
        let metadata=FpMetadata::new(&compiled.il);
        for global in &compiled.il.global_variables {
            let symbol=global.symbol;
            assert_eq!(metadata.global(symbol).unwrap(),source_fp_global(&compiled.il,symbol).unwrap());
        }
        let object=maybe_emit_edg_float_object(&compiled.il).unwrap().unwrap();
        if let Some(path)=std::env::var_os("EDG_INDEXED_FP_GLOBAL_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        // Both paths must reject duplicate exact initializer and storage records.
        let mut malformed=compiled.il.clone();
        let image=malformed.global_float_initializers[0].clone();
        let symbol=image.symbol;
        malformed.global_float_initializers.push(image);
        assert!(FpMetadata::new(&malformed).global(symbol).is_err());
        assert!(source_fp_global(&malformed,symbol).is_err());
        let mut malformed=compiled.il.clone();
        let global=malformed.global_variables[0];
        malformed.global_variables.push(global);
        assert!(FpMetadata::new(&malformed).global(global.symbol).is_err());
        assert!(source_fp_global(&malformed,global.symbol).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires native EDG C frontend environment"]
    fn native_fp_callable_signature_index() {
        let dir=std::env::temp_dir().join(format!("edg-fp-callable-index-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source=dir.join("callbacks.c");
        let mut text=String::from("typedef double (*same_a)(double); typedef double (*same_b)(double);\n");
        for n in 1..=32 {
            let params=std::iter::repeat("double").take(n).collect::<Vec<_>>().join(",");
            let args=std::iter::repeat("x").take(n).collect::<Vec<_>>().join(",");
            text.push_str(&format!("double callback_{n}(double (*p)({params}), double x) {{ return p({args}); }}\n"));
        }
        text.push_str("double callback_copy(same_a p, double x) { same_b q = p; return q(x); }\n");
        std::fs::write(&source,text).unwrap();
        let compiled=crate::compile(&["--c11",source.to_str().unwrap()]).unwrap();
        let metadata=FpMetadata::new(&compiled.il);
        let mut checked=0;
        for ty in &compiled.il.types {
            if super::semantic(4,ty.kind)!=5 || ty.related_role!=Some(1) {continue;}
            let Ok((pointer,target))=metadata.function_pointer(ty.id) else {continue;};
            let Ok(signature)=metadata.signature(target) else {continue;};
            let ScalarType::FunctionPointer(representative)=metadata.scalar(pointer).unwrap() else {
                panic!("checked callable did not classify as function pointer");
            };
            assert_eq!(metadata.signature(representative).unwrap(),signature);
            assert!(representative.0<=pointer.0);
            checked+=1;
        }
        assert!(checked>=32);
        let table=metadata.callable_representatives.get().unwrap();
        assert!(table.len()>=32);
        for ty in &compiled.il.types {
            let Ok((pointer,target))=metadata.function_pointer(ty.id) else {continue;};
            let Ok(signature)=metadata.signature(target) else {continue;};
            assert!(table[&signature].0<=pointer.0);
        }
        let object=maybe_emit_edg_float_object(&compiled.il).unwrap().unwrap();
        if let Some(path)=std::env::var_os("EDG_FP_CALLABLE_INDEX_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fp_native_metadata_cache_and_exact_duplicates() {
        let cache=NativeTypeCache::<usize>::default();
        let id=crate::TypeId(12);
        let calls=std::cell::Cell::new(0);
        for _ in 0..1024 {
            assert_eq!(cached_native_type(&cache,id,||{
                calls.set(calls.get()+1);
                Ok(42)
            }).unwrap(),42);
        }
        assert_eq!(calls.get(),1);
        let bad=crate::TypeId(13);
        assert!(cached_native_type(&cache,bad,||Err(reject("invalid native type"))).is_err());
        assert!(!cache.borrow().contains_key(&bad));
        let mut exact=HashMap::new();
        index_exact(&mut exact,("f","0","0"),1);
        assert_eq!(exact.get(&("f","0","0")),Some(&Some(1)));
        index_exact(&mut exact,("f","0","0"),2);
        index_exact(&mut exact,("f","0","0"),3);
        assert_eq!(exact.get(&("f","0","0")),Some(&None));
        assert!(!exact.contains_key(&("g","0","0")));
    }

    #[test]
    fn fp_reference_sets_only_include_used_symbols() {
        let t=FloatType::F64;
        let ty=ScalarType::Float(t);
        let long_name="external_".to_owned()+&"x".repeat(4096);
        let global=crate::SymbolId(7);
        let other=crate::SymbolId(8);
        let call=||FloatExpr::CallExternal {
            callee:long_name.clone(),parameters:vec![ty],return_type:t,
            arguments:vec![ScalarCallArg::Float(FloatExpr::ExternalGlobal {symbol:global,ty:t})],
        };
        let body=vec![FloatStmt::StoreGlobal {symbol:other,ty:t,value:call()},
            FloatStmt::Return(call())];
        let mut declared=HashMap::new();
        for i in 0..1024 {
            declared.insert(format!("unused_{i}"),(vec![],ty));
        }
        let mut imports=HashMap::new();
        let used=validate_fp_calls_stmts(&body,&declared,&mut imports,true).unwrap();
        assert_eq!(used.functions.len(),1);
        assert!(used.functions.contains(long_name.as_str()));
        assert_eq!(used.globals.len(),2);
        assert!(used.globals.contains(&global)&&used.globals.contains(&other));
        assert_eq!(imports.len(),1);
        assert!(!safe_scalar_external_name("__builtin_test"));
        assert!(!safe_scalar_external_name("a-b"));
        let f=ScalarFloatBody {
            name:"reference_test".into(),parameters:vec![],result:ty,
            locals:vec![],statements:body,
        };
        let globals=[FpScalarGlobal {symbol:global,name:"load_data".into(),ty:t,
            linkage:Linkage::Import,tls:false,initializer:None},
            FpScalarGlobal {symbol:other,name:"store_data".into(),ty:t,
            linkage:Linkage::Export,tls:false,initializer:None}];
        let object=emit_scalar_float_bodies_with_globals(&[f],true,&globals).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        assert!(object.windows(long_name.len()).any(|w|w==long_name.as_bytes()));
    }

    #[test]
    fn deep_fp_call_prevalidation_preserves_prototype_checks() {
        let callee="external_fp".to_owned();
        let call=|ty|FloatExpr::CallExternal {
            callee:callee.clone(),parameters:vec![],return_type:ty,arguments:vec![],
        };
        let mut e=call(FloatType::F64);
        for _ in 0..256 {e=FloatExpr::Neg(Box::new(e));}
        let cond=||FloatCondition {
            op:FloatPredicate::Eq,left:FloatExpr::Constant64(0),
            right:FloatExpr::Constant64(0),
        };
        let mut body=vec![FloatStmt::Return(e)];
        for _ in 0..256 {body=vec![FloatStmt::IfBlock(cond(),body,vec![])];}
        let declared=HashMap::new();
        let mut imports=HashMap::new();
        validate_fp_calls_stmts(&body,&declared,&mut imports,true).unwrap();
        assert_eq!(imports.get(&callee),Some(&(vec![],ScalarType::Float(FloatType::F64))));
        assert!(validate_fp_calls_stmts(&body,&declared,&mut HashMap::new(),false).is_err());
        body.push(FloatStmt::Return(call(FloatType::F32)));
        assert!(validate_fp_calls_stmts(&body,&declared,&mut HashMap::new(),true).is_err());
    }

    #[test]
    fn large_fp_signature_locals_and_flat_body_emit() {
        let ty=ScalarType::Float(FloatType::F64);
        let mut statements=Vec::new();
        for i in 0..4100 {
            statements.push(FloatStmt::Assign(i,FloatExpr::Parameter(299)));
        }
        for _ in 4100..10_001 {
            statements.push(FloatStmt::Assign(4099,FloatExpr::Parameter(299)));
        }
        statements.push(FloatStmt::Return(FloatExpr::Local(4099)));
        let object=emit_scalar_float_bodies(&[ScalarFloatBody {
            name:"large_fp_body".into(),parameters:vec![ty;300],
            result:ty,locals:vec![ty;4100],statements,
        }]).unwrap();
        assert_eq!(&object[..4],b"\x7fELF");
        if let Some(path)=std::env::var_os("EDG_LARGE_FP_TEST_OBJECT") {
            std::fs::write(path,object).unwrap();
        }
    }

    /// Admit valid counts above the former arbitrary limits.
    #[test]
    fn fp_parameter_local_and_statement_limits_are_checked_independently() {
        assert!(checked_fp_function_resources(1024,12_000,20_000).is_ok());
        assert!(checked_fp_function_resources(0,0,1).is_ok());
        assert!(checked_fp_function_resources(0,0,0).is_err());
        if usize::BITS>32 {
            let overflow=(u64::from(u32::MAX)+1) as usize;
            assert!(checked_fp_function_resources(overflow,0,1).is_err());
            assert!(checked_fp_function_resources(0,overflow,1).is_err());
        }
    }
}
