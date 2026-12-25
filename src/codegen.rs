//! Small standalone Cranelift ELF emitter, intentionally independent of EDG's
//! native enum discriminants. EDG lowering will feed this backend after decoding
//! the IL; it must never silently guess a native expression operator.
use cranelift_codegen::ir::{types, condcodes::IntCC, AbiParam, InstBuilder};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};

/// A complete statement-expression CFG lowered by the reference backend.
/// The statements and final value are owned by the CFG lowering module;
/// evaluation uses that CFG's real branches and joins rather than an eager
/// select or a flat prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockValue {
    inner: Box<cfg::BlockBody>,
}
impl BlockValue {
    pub(crate) fn new(inner: cfg::BlockBody) -> Self {
        Self { inner: Box::new(inner) }
    }
}

/// An explicitly typed integer-only reference program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub parameters: usize,
    pub result: Expr,
}

/// C scalar memory effects must not be lost when lowering an lvalue.
/// Qualified RAM accesses are emitted using effectful instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAccess { Ordinary, Volatile, Atomic }

/// Supported integer GNU/C11 fetch operations. All are emitted atomically;
/// the source order is retained separately for validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicFetchOp { Exchange, Add, Sub, And, Or, Xor }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Constant(i64),
    Parameter(usize),
    /// Read a checked, function-local signed i64 variable.
    Local(usize),
    /// External or file-scope scalar lvalue. The module owns its storage or
    /// imports it, and each use is a real typed memory operation.
    /// Explicit address/lvalue nodes. Memory is read or written at the point
    /// of evaluation; aliasing pointers must never be cached as SSA values.
    AddressGlobal(crate::SymbolId),
    /// Address of a named routine, resolved through a declared FuncRef.
    AddressFunction(crate::SymbolId),
    AddressLocal(usize),
    LoadAddress(CAbiInt, Box<Expr>),
    StoreAddress(CAbiInt, Box<Expr>, Box<Expr>),
    /// C qualified scalar indirect lvalues: the access class is determined
    /// from the pointer's pointee, never the converted EDG rvalue type.
    LoadQualified(CAbiInt, MemoryAccess, Box<Expr>),
    StoreQualified(CAbiInt, MemoryAccess, Box<Expr>, Box<Expr>),
    /// Source-visible C11/GNU explicit-order integer operations. On this
    /// reference x86-64 backend supported orders strengthen to seq-cst.
    AtomicLoad(CAbiInt, crate::memory_order::MemoryOrder, Box<Expr>),
    AtomicStore(CAbiInt, crate::memory_order::MemoryOrder, Box<Expr>, Box<Expr>),
    /// Fetch variants return the OLD value; exchange has the same convention.
    AtomicFetch(CAbiInt, crate::memory_order::MemoryOrder, AtomicFetchOp,
                Box<Expr>,Box<Expr>),
    AtomicFence(crate::memory_order::MemoryOrder),
    /// Evaluate the lvalue address once, then perform a qualified C
    /// increment/decrement. C11 atomics require an indivisible RMW.
    PostQualified(CAbiInt, MemoryAccess, i64, Box<Expr>),
    CompoundQualified(CAbiInt, CAbiInt, MemoryAccess, CCompoundOp, Box<Expr>, Box<Expr>),
    /// C11 atomic compare_exchange: object and expected designate storage;
    /// desired is evaluated exactly once. Success/failure orders are retained
    /// for validation; this x86-64 reference backend strengthens to seq-cst.
    /// A weak CAS may be implemented by strong CAS (no spurious failures).
    AtomicCompareExchange {
        ty: CAbiInt,
        success: crate::memory_order::MemoryOrder,
        failure: crate::memory_order::MemoryOrder,
        weak: bool,
        object: Box<Expr>,
        expected: Box<Expr>,
        desired: Box<Expr>,
    },
    /// Pack up to eight native bytes into one SysV INTEGER-class GPR.
    PackAggregate(u8, Box<Expr>),
    /// Store a packed one-register C aggregate result into a stack temporary
    /// and yield its address. Used by aggregate initialization and value uses
    /// of calls returning small structs; never discards high source bytes.
    MaterializeAggregate(u8, Box<Expr>),
    /// Typed native C bitfield access. Only exact overlapping bits are
    /// modified, and no adjacent byte outside the field is touched.
    LoadBitField(BitFieldLayout, Box<Expr>),
    StoreBitField(BitFieldLayout, Box<Expr>, Box<Expr>),
    /// Evaluate one bitfield RMW expression, return the converted new value.
    CompoundBitField(BitFieldLayout, CAbiInt, CCompoundOp, Box<Expr>, Box<Expr>),
    /// C postfix ++/--: return the old narrow bitfield value.
    PostBitField(BitFieldLayout, i64, Box<Expr>),
    /// Copy the validated native object representation, including padding.
    /// Do not read inactive union members as typed scalar values.
    CopyBytes(u32, Box<Expr>, Box<Expr>),
    CompoundAddress(CAbiInt, CAbiInt, CCompoundOp, Box<Expr>, Box<Expr>),
    PostAddress(CAbiInt, i64, Box<Expr>),
    PointerOffset(Box<Expr>, Box<Expr>, u64),
    Global(crate::SymbolId),
    /// Direct C function call with EDG-validated SysV scalar/pointer signature.
    Call(crate::SymbolId, CAbi, Vec<Expr>),
    /// An evaluated function pointer with a checked function prototype ABI.
    CallIndirect(Box<Expr>, CAbi, Vec<Expr>),
    /// EDG-lowered __vla_alloc writes a local pointer through its address.
    /// The wrapped checked call executes once; this models its definite write.
    VlaAlloc(usize, Box<Expr>),
    /// Straight-line GNU statement-expression block: execute all prefix
    /// expressions exactly once, then evaluate the final block value.
    BlockValue(Vec<Expr>, Box<Expr>),
    /// Structured GNU statement-expression block with full source CFG.
    CfgBlock(Box<BlockValue>),
    AssignGlobal(crate::SymbolId, CAbiInt, Box<Expr>),
    CompoundGlobal(crate::SymbolId, CAbiInt, CAbiInt, CCompoundOp, Box<Expr>),
    PostGlobal(crate::SymbolId, CAbiInt, i64),
    /// Evaluate an assignment before its continuation (in source order).
    StoreLocal(usize, Box<Expr>, Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    /// C scalar binary op whose signedness determines instruction selection.
    IntegerBinary(CIntBinaryOp, Box<Expr>, Box<Expr>),
    /// Side-effect and control-flow-aware expressions; evaluation must not
    /// be replaced by an eager Cranelift select.
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
    Sequence(Box<Expr>, Box<Expr>),
    /// C local assignment expression: normalize to the declared scalar type
    /// before updating SSA, and return that normalized value.
    AssignLocal(usize, CAbiInt, Box<Expr>),
    CompoundLocal(usize, CAbiInt, CAbiInt, CCompoundOp, Box<Expr>),
    PostLocal(usize, CAbiInt, i64),
    Neg(Box<Expr>),
    BitAnd(Box<Expr>, Box<Expr>),
    BitOr(Box<Expr>, Box<Expr>),
    BitXor(Box<Expr>, Box<Expr>),
    Compare(CompareOp, Box<Expr>, Box<Expr>),
    /// Compare after EDG's usual arithmetic conversions using unsigned ordering.
    UnsignedCompare(CompareOp, Box<Expr>, Box<Expr>),
    /// Normalize the represented C integer value to its declared width/sign.
    Normalize(CAbiInt, Box<Expr>),
    Select(Box<Expr>, Box<Expr>, Box<Expr>),
}

/// Native EDG bitfield position relative to the first addressed byte.
/// Width/byte range are verified against the complete record layout.
/// Ordinary accesses touch exactly the occupied byte span. Volatile
/// accesses use the exact declared integer storage unit so the effectful
/// memory operation has its native width and alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitFieldLayout {
    pub shift: u8,
    pub width: u8,
    pub bytes: u8,
    pub signed: bool,
    pub access: MemoryAccess,
    /// Bytes from the field's first occupied byte back to its storage unit.
    pub unit_back: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp { Equal, NotEqual, Less, LessEqual, Greater, GreaterEqual }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CIntBinaryOp {
    SignedDivide, UnsignedDivide,
    SignedRemainder, UnsignedRemainder,
    ShiftLeft, SignedShiftRight, UnsignedShiftRight,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CCompoundOp { Add, Sub, Mul, Div, Rem, Shl, Shr, And, Or, Xor }
/// Generic Cranelift instruction selection for integer binary operations.
/// EDG typed lowering is responsible for promotions, conversion and C UB.
fn emit_integer_binary(
    op: CIntBinaryOp, fb: &mut FunctionBuilder<'_>,
    lhs: cranelift_codegen::ir::Value, rhs: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    match op {
        CIntBinaryOp::SignedDivide => fb.ins().sdiv(lhs,rhs),
        CIntBinaryOp::UnsignedDivide => fb.ins().udiv(lhs,rhs),
        CIntBinaryOp::SignedRemainder => fb.ins().srem(lhs,rhs),
        CIntBinaryOp::UnsignedRemainder => fb.ins().urem(lhs,rhs),
        CIntBinaryOp::ShiftLeft => fb.ins().ishl(lhs,rhs),
        CIntBinaryOp::SignedShiftRight => fb.ins().sshr(lhs,rhs),
        CIntBinaryOp::UnsignedShiftRight => fb.ins().ushr(lhs,rhs),
    }
}

#[derive(Debug)]
pub enum CodegenError {
    UnsupportedTarget(String),
    InvalidFunction(String),
    Backend(String),
}

/// Source-owned ELF storage identity for an ordinary file-scope or
/// function-local static C object. Thread-local storage is an ELF data
/// attribute on the same object; function-local statics use a deterministic
/// internal symbol identity derived from the native routine and symbol IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CheckedGlobalStorage {
    pub name: String,
    pub tls: bool,
    pub local_static: bool,
    pub linkage: u32,
    pub explicit_initializer: bool,
}

pub(super) fn checked_global_storage(
    il: &Il, symbol: crate::SymbolId,
) -> Result<CheckedGlobalStorage, CodegenError> {
    let invalid = |message: String| CodegenError::InvalidFunction(message);
    let mut metas = il.global_variables.iter().filter(|g| g.symbol == symbol);
    let meta = metas.next().ok_or_else(|| invalid(format!(
        "unresolved/non-storage global symbol {}", symbol.0)))?;
    if metas.next().is_some() {
        return Err(invalid(format!(
            "ambiguous native storage metadata for {}", symbol.0)));
    }
    if !matches!(meta.linkage, 1..=3) {
        return Err(invalid(format!(
            "unknown native storage linkage {} for {}", meta.linkage, symbol.0)));
    }
    let mut owners = il.static_local_owners.iter().filter(|o| o.symbol == symbol);
    let owner = owners.next();
    if owners.next().is_some() {
        return Err(invalid(format!(
            "ambiguous function-local static owner for {}", symbol.0)));
    }
    let local_static = meta.local_to_function || owner.is_some();
    if local_static {
        let owner = owner.ok_or_else(|| invalid(format!(
            "function-local static {} lacks native routine ownership", symbol.0)))?;
        if meta.linkage != 2 {
            return Err(invalid(format!(
                "function-local static {} must have internal linkage", symbol.0)));
        }
        let mut locals = il.local_variables.iter().filter(|v| v.symbol == symbol);
        let local = locals.next().ok_or_else(|| invalid(format!(
            "function-local static {} lacks native local declaration", symbol.0)))?;
        if locals.next().is_some() || local.routine != owner.routine ||
            !local.static_storage || local.structured_binding ||
            local.handler_parameter || local.compiler_generated {
            return Err(invalid(format!(
                "unsupported function-local static storage for {}", symbol.0)));
        }
        if !il.symbols.iter().any(|s| s.id == symbol && s.kind == 2) {
            return Err(invalid(format!(
                "function-local static {} lacks native variable symbol", symbol.0)));
        }
        let mut name = format!("edg_static_local_{}_{}", owner.routine.0, symbol.0);
        while il.symbols.iter().any(|s| s.name == name) {
            name.push('_');
        }
        return Ok(CheckedGlobalStorage {
            name, tls: meta.thread_local, local_static: true,
            linkage: meta.linkage, explicit_initializer: meta.explicit_initializer,
        });
    }
    let name = il.symbols.iter().find(|s| s.id == symbol && s.kind == 2)
        .map(|s| s.name.clone())
        .ok_or_else(|| invalid(format!(
            "global {} lacks native variable symbol", symbol.0)))?;
    Ok(CheckedGlobalStorage {
        name, tls: meta.thread_local, local_static: false,
        linkage: meta.linkage, explicit_initializer: meta.explicit_initializer,
    })
}

fn emit_expr(
    expr: &Expr,
    builder: &mut FunctionBuilder<'_>,
    params: &[cranelift_codegen::ir::Value],
    locals: &mut Vec<Option<cranelift_codegen::ir::Value>>,
) -> Result<cranelift_codegen::ir::Value, CodegenError> {
    Ok(match expr {
        Expr::Constant(value) => builder.ins().iconst(types::I64, *value),
        Expr::Parameter(index) => *params.get(*index).ok_or_else(|| {
            CodegenError::InvalidFunction(format!("parameter {index} out of range"))
        })?,
        Expr::Local(index) => locals.get(*index).and_then(|v| *v).ok_or_else(|| {
            CodegenError::InvalidFunction(format!("read of uninitialized local {index}"))
        })?,
        Expr::StoreLocal(index, value, body) => {
            let value = emit_expr(value, builder, params, locals)?;
            if *index >= locals.len() {
                let length=index.checked_add(1).ok_or_else(||
                    CodegenError::InvalidFunction("local index overflow".into()))?;
                locals.try_reserve(length-locals.len()).map_err(|e|
                    CodegenError::InvalidFunction(format!("local storage allocation: {e}")))?;
                locals.resize(length, None);
            }
            locals[*index] = Some(value);
            emit_expr(body, builder, params, locals)?
        }
        Expr::Add(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().iadd(a, b)
        }
        Expr::Sub(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().isub(a, b)
        }
        Expr::Mul(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().imul(a, b)
        }
        Expr::IntegerBinary(op, a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            emit_integer_binary(*op, builder, a, b)
        }
        Expr::Sequence(a,b) => {
            let _ = emit_expr(a, builder, params, locals)?;
            emit_expr(b, builder, params, locals)?
        }
        Expr::Conditional(..) | Expr::AssignLocal(..) |
        Expr::CompoundLocal(..) | Expr::PostLocal(..) |
        Expr::Global(..) | Expr::Call(..) | Expr::CallIndirect(..) | Expr::VlaAlloc(..) | Expr::AddressFunction(..) | Expr::BlockValue(..) | Expr::CfgBlock(..) | Expr::AddressGlobal(..) | Expr::AddressLocal(..) |
        Expr::LoadAddress(..) | Expr::StoreAddress(..) |
        Expr::LoadQualified(..) | Expr::StoreQualified(..) |
        Expr::AtomicLoad(..) | Expr::AtomicStore(..) |
        Expr::AtomicFetch(..) | Expr::AtomicFence(..) |
        Expr::PostQualified(..) | Expr::CompoundQualified(..) |
        Expr::AtomicCompareExchange {..} |
        Expr::PackAggregate(..) |
        Expr::MaterializeAggregate(..) |
        Expr::LoadBitField(..) | Expr::StoreBitField(..) |
        Expr::CompoundBitField(..) | Expr::PostBitField(..) |
        Expr::CopyBytes(..) |
        Expr::CompoundAddress(..) |
        Expr::PostAddress(..) | Expr::PointerOffset(..) | Expr::AssignGlobal(..) |
        Expr::CompoundGlobal(..) | Expr::PostGlobal(..) =>
            return Err(CodegenError::InvalidFunction(
                "side-effect/conditional expression needs CFG backend".into())),
        Expr::Neg(a) => {
            let a = emit_expr(a, builder, params, locals)?;
            builder.ins().ineg(a)
        }
        Expr::BitAnd(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().band(a, b)
        }
        Expr::BitOr(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().bor(a, b)
        }
        Expr::BitXor(a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            builder.ins().bxor(a, b)
        }
        Expr::Compare(op, a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            let cc = match op {
                CompareOp::Equal => IntCC::Equal,
                CompareOp::NotEqual => IntCC::NotEqual,
                CompareOp::Less => IntCC::SignedLessThan,
                CompareOp::LessEqual => IntCC::SignedLessThanOrEqual,
                CompareOp::Greater => IntCC::SignedGreaterThan,
                CompareOp::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
            };
            let condition = builder.ins().icmp(cc, a, b);
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            builder.ins().select(condition, one, zero)
        }
        Expr::Normalize(ty, a) => {
            let v = emit_expr(a, builder, params, locals)?;
            if ty.bits == 64 { v }
            else {
                let narrow = builder.ins().ireduce(ty.cranelift(), v);
                if ty.signed { builder.ins().sextend(types::I64, narrow) }
                else { builder.ins().uextend(types::I64, narrow) }
            }
        }
        Expr::UnsignedCompare(op, a, b) => {
            let a = emit_expr(a, builder, params, locals)?;
            let b = emit_expr(b, builder, params, locals)?;
            let cc = match op {
                CompareOp::Equal => IntCC::Equal,
                CompareOp::NotEqual => IntCC::NotEqual,
                CompareOp::Less => IntCC::UnsignedLessThan,
                CompareOp::LessEqual => IntCC::UnsignedLessThanOrEqual,
                CompareOp::Greater => IntCC::UnsignedGreaterThan,
                CompareOp::GreaterEqual => IntCC::UnsignedGreaterThanOrEqual,
            };
            let cmp = builder.ins().icmp(cc, a, b);
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            builder.ins().select(cmp, one, zero)
        }
        Expr::Select(condition, yes, no) => {
            if contains_local_write(yes) || contains_local_write(no) {
                return Err(CodegenError::InvalidFunction(
                    "mutable locals in eager select are unsupported".into()));
            }
            let condition = emit_expr(condition, builder, params, locals)?;
            let yes = emit_expr(yes, builder, params, locals)?;
            let no = emit_expr(no, builder, params, locals)?;
            let nonzero = builder.ins().icmp_imm(IntCC::NotEqual, condition, 0);
            builder.ins().select(nonzero, yes, no)
        }
    })
}

/// Emit relocatable ELF64 x86-64 code for a set of simple i64 functions.
/// All functions have the SysV C ABI and return one i64.
pub fn emit_object(functions: &[Function]) -> Result<Vec<u8>, CodegenError> {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").map_err(|e| CodegenError::Backend(e.to_string()))?;
    let isa_builder = cranelift_codegen::isa::lookup_by_name(target::ABI.isa_name())
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?;
    let isa = isa_builder.finish(settings::Flags::new(flags))
        .map_err(|e| CodegenError::UnsupportedTarget(e.to_string()))?;
    let builder = ObjectBuilder::new(isa, "edgcpp", cranelift_module::default_libcall_names())
        .map_err(|e| CodegenError::Backend(e.to_string()))?;
    let mut module = ObjectModule::new(builder);
    for function in functions {
        if function.name.is_empty() || function.name.as_bytes().contains(&0) {
            return Err(CodegenError::InvalidFunction("invalid function name".into()));
        }
        let mut context = module.make_context();
        for _ in 0..function.parameters {
            context.func.signature.params.push(AbiParam::new(types::I64));
        }
        context.func.signature.returns.push(AbiParam::new(types::I64));
        let id = module.declare_function(&function.name, Linkage::Export, &context.func.signature)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        let mut fb_context = FunctionBuilderContext::new();
        {
            let mut fb = FunctionBuilder::new(&mut context.func, &mut fb_context);
            let entry = fb.create_block();
            fb.append_block_params_for_function_params(entry);
            fb.switch_to_block(entry);
            fb.seal_block(entry);
            let params = fb.block_params(entry).to_vec();
            let result = emit_expr(&function.result, &mut fb, &params, &mut Vec::new())?;
            fb.ins().return_(&[result]);
            fb.finalize();
        }
        module.define_function(id, &mut context)
            .map_err(|e| CodegenError::Backend(e.to_string()))?;
        module.clear_context(&mut context);
    }
    let object = module.finish();
    object.emit().map_err(|e| CodegenError::Backend(e.to_string()))
}


use crate::{Il, graph::{Graph, ExpressionId}};

extern "C" {
    fn edgcpp_codegen_kind(category: u32, value: u32) -> u32;
}
fn semantic(category: u32, value: u32) -> u32 {
    unsafe { edgcpp_codegen_kind(category, value) }
}

/// Decode a conservative, side-effect-free EDG expression into the reference IR.
/// Unsupported nodes are errors, never silently replaced with zero.
fn lower_expression(
    graph: &Graph,
    id: ExpressionId,
    parameters: &[crate::SymbolId],
    locals: &[&crate::LocalVariable],
    il: &Il,
) -> Result<Expr, CodegenError> {
    let node = graph.expression(id).ok_or_else(|| CodegenError::InvalidFunction("missing expression".into()))?;
    let data = &node.data;
    match semantic(2, data.kind) {
        1 => data.constant_integer.map(Expr::Constant)
            .ok_or_else(|| CodegenError::InvalidFunction("unsupported constant".into())),
        2 => {
            let symbol = data.symbol_id.ok_or_else(|| CodegenError::InvalidFunction("unresolved variable".into()))?;
            if let Some(index) = parameters.iter().position(|p| *p == symbol) {
                Ok(Expr::Parameter(index))
            } else {
                Ok(Expr::Local(checked_local(il, locals, symbol)?))
            }
        }
        3 => {
            let operator = data.operator.map(|op| semantic(3, op)).unwrap_or(0);
            if matches!(operator, 4 | 11 | 12 | 16 | 17) {
                if node.operands.len() != 1 {
                    return Err(CodegenError::InvalidFunction(format!(
                        "expected unary expression: function={} statement={} path={} operator={:?} operands={}",
                        data.function, data.statement_path, data.path, data.operator, node.operands.len()
                    )));
                }
                let arg = lower_expression(graph, node.operands[0], parameters, locals, il)?;
                return Ok(match operator {
                    4 => Expr::Neg(Box::new(arg)),
                    11 | 12 => arg,
                    16 => {
                        // A bool-to-integral cast of a comparison only widens
                        // the already canonical 0/1 result. Other casts may
                        // change width or signedness and must be rejected.
                        if !matches!(arg, Expr::Compare(..)) {
                            return Err(CodegenError::InvalidFunction(format!(
                                "unsupported integer cast at {}:{}:{}",
                                data.function, data.statement_path, data.path
                            )));
                        }
                        arg
                    }
                    17 => Expr::Compare(
                        CompareOp::NotEqual, Box::new(arg), Box::new(Expr::Constant(0))
                    ),
                    _ => unreachable!(),
                });
            }
            if node.operands.len() != 2 {
                return Err(CodegenError::InvalidFunction(format!(
                    "expected binary expression: function={} statement={} path={} operator={:?} semantic={} operands={}",
                    data.function, data.statement_path, data.path, data.operator, operator, node.operands.len()
                )));
            }
            if !(1..=3).contains(&operator) && !(5..=10).contains(&operator)
                && !(13..=15).contains(&operator)
            {
                return Err(CodegenError::InvalidFunction(format!(
                    "unsupported EDG operator {:?}", data.operator
                )));
            }
            let left = Box::new(lower_expression(graph, node.operands[0], parameters, locals, il)?);
            let right = Box::new(lower_expression(graph, node.operands[1], parameters, locals, il)?);
            Ok(match operator {
                1 => Expr::Add(left, right),
                2 => Expr::Sub(left, right),
                3 => Expr::Mul(left, right),
                5 => Expr::Compare(CompareOp::Equal, left, right),
                6 => Expr::Compare(CompareOp::NotEqual, left, right),
                7 => Expr::Compare(CompareOp::Less, left, right),
                8 => Expr::Compare(CompareOp::LessEqual, left, right),
                9 => Expr::Compare(CompareOp::Greater, left, right),
                10 => Expr::Compare(CompareOp::GreaterEqual, left, right),
                13 => Expr::BitAnd(left, right),
                14 => Expr::BitOr(left, right),
                15 => Expr::BitXor(left, right),
                _ => unreachable!(),
            })
        }
        _ => Err(CodegenError::InvalidFunction(format!("unsupported EDG expression kind {}", data.kind))),
    }
}

/// Permit only real stack-compatible signed i64 locals, not static storage,
/// destructible C++ objects, generated temporaries or ABI-incompatible types.
fn checked_local(
    il: &Il, locals: &[&crate::LocalVariable], symbol: crate::SymbolId,
) -> Result<usize, CodegenError> {
    let index = locals.iter().position(|v| v.symbol == symbol)
        .ok_or_else(|| CodegenError::InvalidFunction(format!(
            "unsupported/nonlocal variable {}", symbol.0)))?;
    let local = locals[index];
    if local.static_storage || local.compiler_generated || local.structured_binding ||
        local.handler_parameter {
        return Err(CodegenError::InvalidFunction(format!(
            "unsupported local storage for symbol {}", symbol.0)));
    }
    let ty = canonical_abi_type(il, local.ty)?;
    if !il.signed_i64_types.contains(&ty) {
        return Err(CodegenError::InvalidFunction(format!(
            "local {} must have signed 64-bit integer type", symbol.0)));
    }
    Ok(index)
}

/// The expression-level if is eager: keep writes out of either arm until
/// proper Cranelift blocks, branches and phi handling are implemented.
fn contains_local_write(expr: &Expr) -> bool {
    match expr {
        Expr::Call(..) | Expr::CallIndirect(..) | Expr::VlaAlloc(..) | Expr::BlockValue(..) | Expr::CfgBlock(..) |
        Expr::StoreAddress(..) | Expr::StoreQualified(..) |
        Expr::AtomicLoad(..) | Expr::AtomicStore(..) |
        Expr::AtomicFetch(..) | Expr::AtomicFence(..) |
        Expr::PostQualified(..) | Expr::CompoundQualified(..) |
        Expr::AtomicCompareExchange {..} |
        Expr::StoreBitField(..) |
        Expr::CompoundBitField(..) | Expr::PostBitField(..) |
        Expr::CopyBytes(..) |
        Expr::CompoundAddress(..) | Expr::PostAddress(..) |
        Expr::StoreLocal(..) | Expr::AssignLocal(..) |
        Expr::CompoundLocal(..) | Expr::PostLocal(..) |
        Expr::AssignGlobal(..) | Expr::CompoundGlobal(..) | Expr::PostGlobal(..) => true,
        Expr::Select(a, b, c) | Expr::Conditional(a,b,c) =>
            contains_local_write(a) || contains_local_write(b) || contains_local_write(c),
        Expr::Sequence(a,b) => contains_local_write(a) || contains_local_write(b),
        Expr::Add(a, b) | Expr::Sub(a, b) | Expr::Mul(a, b) |
        Expr::BitAnd(a, b) | Expr::BitOr(a, b) | Expr::BitXor(a, b) |
        Expr::Compare(_, a, b) | Expr::UnsignedCompare(_, a, b) |
        Expr::IntegerBinary(_, a, b) =>
            contains_local_write(a) || contains_local_write(b),
        Expr::Normalize(_, a) | Expr::LoadAddress(_,a) |
        Expr::LoadQualified(_,_,a) |
        Expr::PackAggregate(_,a) | Expr::MaterializeAggregate(_,a) |
        Expr::LoadBitField(_,a) => contains_local_write(a),
        Expr::PointerOffset(a,b,_) => contains_local_write(a) || contains_local_write(b),
        Expr::Neg(a) => contains_local_write(a),
        Expr::Constant(_) | Expr::Parameter(_) | Expr::Local(_) |
        Expr::Global(_) | Expr::AddressGlobal(_) | Expr::AddressFunction(_) | Expr::AddressLocal(_) => false,
    }
}

/// Convert a straight-line block into a chain of ordered local updates.
/// Each update evaluates its RHS exactly once before executing the rest.
fn lower_block(
    graph: &Graph, children: &[crate::graph::StatementId],
    parameters: &[crate::SymbolId], locals: &[&crate::LocalVariable], il: &Il,
) -> Result<Expr, CodegenError> {
    let mut continuation = None;
    for &id in children.iter().rev() {
        let node = graph.statement(id)
            .ok_or_else(|| CodegenError::InvalidFunction("missing block child".into()))?;
        let kind = semantic(1, node.data.kind);
        match kind {
            4 => {
                // Declarations only reserve lexical names. Initializers have
                // distinct execution statements, and are handled below.
                if node.expression.is_some() || !node.children.is_empty() {
                    return Err(CodegenError::InvalidFunction(
                        "unexpected executable declaration".into()));
                }
                let mut found = false;
                for decl in graph.declarations_at(&node.data.function, &node.data.path) {
                    found = true;
                    if decl.is_vla {
                        return Err(CodegenError::InvalidFunction(
                            "variable-length local unsupported".into()));
                    }
                    checked_local(il, locals, decl.symbol)?;
                }
                if !found {
                    return Err(CodegenError::InvalidFunction(
                        "non-variable declaration unsupported".into()));
                }
            }
            5 | 6 => {
                let body = continuation.take().ok_or_else(|| {
                    CodegenError::InvalidFunction("assignment after final return or missing return".into())
                })?;
                if !node.children.is_empty() {
                    return Err(CodegenError::InvalidFunction(
                        "assignment statement has unexpected children".into()));
                }
                let (symbol, value) = if kind == 5 {
                    let init = graph.statement_initialization(
                        &node.data.function, &node.data.path)
                        .ok_or_else(|| CodegenError::InvalidFunction(
                            "missing EDG initializer metadata".into()))?;
                    if init.role != 0 {
                        return Err(CodegenError::InvalidFunction(
                            "unexpected initializer role".into()));
                    }
                    let symbol = init.symbol.ok_or_else(|| CodegenError::InvalidFunction(
                        "initializer has no local target".into()))?;
                    let root = node.expression.ok_or_else(|| CodegenError::InvalidFunction(
                        "initializer cannot be represented as an integer expression".into()))?;
                    (symbol, lower_expression(graph, root, parameters, locals, il)?)
                } else {
                    let root = node.expression.ok_or_else(|| CodegenError::InvalidFunction(
                        "assignment missing expression".into()))?;
                    let expression = graph.expression(root).ok_or_else(|| {
                        CodegenError::InvalidFunction("missing assignment root".into())
                    })?;
                    if semantic(2, expression.data.kind) != 3 ||
                        expression.data.operator.map(|o| semantic(3, o)) != Some(18) ||
                        expression.operands.len() != 2 {
                        return Err(CodegenError::InvalidFunction(
                            "only simple local assignment statements supported".into()));
                    }
                    let lhs = graph.expression(expression.operands[0]).ok_or_else(|| {
                        CodegenError::InvalidFunction("missing assignment target".into())
                    })?;
                    if semantic(2, lhs.data.kind) != 2 || !lhs.operands.is_empty() {
                        return Err(CodegenError::InvalidFunction(
                            "assignment target must be a scalar local".into()));
                    }
                    let symbol = lhs.data.symbol_id.ok_or_else(|| {
                        CodegenError::InvalidFunction("unresolved assignment target".into())
                    })?;
                    (symbol, lower_expression(
                        graph, expression.operands[1], parameters, locals, il)?)
                };
                let index = checked_local(il, locals, symbol)?;
                continuation = Some(Expr::StoreLocal(index, Box::new(value), Box::new(body)));
            }
            1 | 2 | 3 => {
                if continuation.is_some() {
                    return Err(CodegenError::InvalidFunction(
                        "unreachable or nonterminal control statement unsupported".into()));
                }
                continuation = Some(lower_statement(graph, id, parameters, locals, il)?);
            }
            22 => {
                if node.expression.is_some() || !node.children.is_empty() {
                    return Err(CodegenError::InvalidFunction(
                        "empty statement has an expression or nested statement".into()));
                }
            }
            _ => return Err(CodegenError::InvalidFunction(format!(
                "unsupported EDG block statement kind {}", node.data.kind))),
        }
    }
    continuation.ok_or_else(|| CodegenError::InvalidFunction(
        "block has no unconditional return".into()))
}

/// Lower only structured pure-return control flow or straight-line i64 local
/// writes. Side effects within expressions and loops are not accepted.
fn lower_statement(
    graph: &Graph,
    id: crate::graph::StatementId,
    parameters: &[crate::SymbolId],
    locals: &[&crate::LocalVariable],
    il: &Il,
) -> Result<Expr, CodegenError> {
    let node = graph.statement(id).ok_or_else(|| {
        CodegenError::InvalidFunction("missing statement".into())
    })?;
    match semantic(1, node.data.kind) {
        1 => {
            if !node.children.is_empty() {
                return Err(CodegenError::InvalidFunction("return has nested statements".into()));
            }
            let expr = node.expression.ok_or_else(|| {
                CodegenError::InvalidFunction("return is missing an expression".into())
            })?;
            lower_expression(graph, expr, parameters, locals, il)
        }
        2 => {
            if node.expression.is_some() {
                return Err(CodegenError::InvalidFunction(
                    "block contains an unexpected expression".into()));
            }
            lower_block(graph, &node.children, parameters, locals, il)
        }
        3 => {
            let condition = node.expression.ok_or_else(|| {
                CodegenError::InvalidFunction("if is missing a condition".into())
            })?;
            if node.children.len() != 2 {
                return Err(CodegenError::InvalidFunction(
                    "if must have both returning branches".into()
                ));
            }
            let then_prefix = format!("{}.then.", node.data.path);
            let else_prefix = format!("{}.else.", node.data.path);
            let mut then_stmt = None;
            let mut else_stmt = None;
            for child in &node.children {
                let child_node = graph.statement(*child).ok_or_else(|| {
                    CodegenError::InvalidFunction("missing if child".into())
                })?;
                if child_node.data.path.starts_with(&then_prefix) {
                    if then_stmt.replace(*child).is_some() {
                        return Err(CodegenError::InvalidFunction("duplicate then branch".into()));
                    }
                } else if child_node.data.path.starts_with(&else_prefix) {
                    if else_stmt.replace(*child).is_some() {
                        return Err(CodegenError::InvalidFunction("duplicate else branch".into()));
                    }
                } else {
                    return Err(CodegenError::InvalidFunction("unknown if branch".into()));
                }
            }
            let then_stmt = then_stmt.ok_or_else(|| {
                CodegenError::InvalidFunction("missing then branch".into())
            })?;
            let else_stmt = else_stmt.ok_or_else(|| {
                CodegenError::InvalidFunction("missing else branch".into())
            })?;
            let yes = lower_statement(graph, then_stmt, parameters, locals, il)?;
            let no = lower_statement(graph, else_stmt, parameters, locals, il)?;
            if contains_local_write(&yes) || contains_local_write(&no) {
                return Err(CodegenError::InvalidFunction(
                    "local mutation inside conditional requires control-flow blocks".into()));
            }
            Ok(Expr::Select(
                Box::new(lower_expression(graph, condition, parameters, locals, il)?),
                Box::new(yes), Box::new(no),
            ))
        }
        _ => Err(CodegenError::InvalidFunction(format!(
            "unsupported EDG statement kind {}", node.data.kind
        ))),
    }
}

/// Resolve any typedef/qualifier wrappers before validating a C ABI type.
/// Cycles, missing definitions and unrelated reference/pointer types are errors.
fn canonical_abi_type(il: &Il, mut ty: crate::TypeId) -> Result<crate::TypeId, CodegenError> {
    for _ in 0..=il.types.len() {
        let definition = il.types.iter().find(|t| t.id == ty).ok_or_else(|| {
            CodegenError::InvalidFunction(format!("missing EDG type {}", ty.0))
        })?;
        if semantic(4, definition.kind) != 3 {
            return Ok(ty);
        }
        if definition.related_role != Some(4) {
            return Err(CodegenError::InvalidFunction(format!(
                "malformed EDG typeref {}", ty.0
            )));
        }
        ty = definition.related.ok_or_else(|| {
            CodegenError::InvalidFunction(format!("unresolved EDG typeref {}", ty.0))
        })?;
    }
    Err(CodegenError::InvalidFunction("cyclic EDG typeref".into()))
}

/// Source-owned immutable EDG string-literal objects and bounded pointer
/// relocations into them, indexed by original constant identity.
pub(super) struct CheckedStaticLiterals<'a> {
    pub objects: std::collections::HashMap<u32, &'a crate::GlobalLiteralObject>,
    pub relocations: std::collections::HashMap<
        crate::SymbolId, Vec<&'a crate::GlobalLiteralRelocation>,
    >,
}

/// Validate exact byte images, canonical narrow array types and bounded
/// relocation addends without guessing bytes or pointer identities.
pub(super) fn checked_static_literals<'a>(il: &'a Il)
    -> Result<CheckedStaticLiterals<'a>, CodegenError>
{
    if il.global_literal_objects.is_empty() &&
        il.global_literal_relocations.is_empty() {
        return Ok(CheckedStaticLiterals {
            objects: std::collections::HashMap::new(),
            relocations: std::collections::HashMap::new(),
        });
    }
    let invalid = |message: &str| CodegenError::InvalidFunction(message.to_owned());
    let mut types = std::collections::HashMap::with_capacity(il.types.len());
    for definition in &il.types {
        types.entry(definition.id).or_insert(definition);
    }
    let mut integers = std::collections::HashMap::with_capacity(il.c_integer_types.len());
    for integer in &il.c_integer_types {
        integers.entry(integer.id).or_insert(integer);
    }
    let mut layouts: std::collections::HashMap<
        crate::TypeId, Option<&crate::TypeObjectSize>,
    > = std::collections::HashMap::with_capacity(il.type_object_sizes.len());
    for layout in &il.type_object_sizes {
        layouts.entry(layout.owner)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(layout));
    }
    let mut bounds: std::collections::HashMap<
        crate::TypeId, Option<&crate::ArrayBound>,
    > = std::collections::HashMap::with_capacity(il.array_bounds.len());
    for bound in &il.array_bounds {
        bounds.entry(bound.array)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(bound));
    }
    let canonical = |mut ty: crate::TypeId| -> Result<crate::TypeId, CodegenError> {
        for _ in 0..=il.types.len() {
            let definition = *types.get(&ty).ok_or_else(|| {
                CodegenError::InvalidFunction(format!("missing EDG type {}", ty.0))
            })?;
            if semantic(4, definition.kind) != 3 { return Ok(ty); }
            if definition.related_role != Some(4) {
                return Err(CodegenError::InvalidFunction(format!(
                    "malformed EDG typeref {}", ty.0
                )));
            }
            ty = definition.related.ok_or_else(|| {
                CodegenError::InvalidFunction(format!("unresolved EDG typeref {}", ty.0))
            })?;
        }
        Err(CodegenError::InvalidFunction("cyclic EDG typeref".into()))
    };
    let mut objects = std::collections::HashMap::new();
    for object in &il.global_literal_objects {
        if object.id == 0 || object.bytes.is_empty() ||
            object.bytes.last() != Some(&0) ||
            objects.insert(object.id, object).is_some() {
            return Err(invalid("invalid or duplicate static literal object"));
        }
        let array = canonical(object.ty)?;
        let def = *types.get(&array)
            .ok_or_else(|| invalid("static literal object misses array type"))?;
        if semantic(4, def.kind) != 6 || def.related_role != Some(2) {
            return Err(invalid("static literal object type is not a byte array"));
        }
        let raw_element = def.related
            .ok_or_else(|| invalid("static literal array lacks element relation"))?;
        let element = canonical(raw_element)?;
        let element_def = *types.get(&element)
            .ok_or_else(|| invalid("static literal array element type missing"))?;
        let integer = *integers.get(&element)
            .ok_or_else(|| invalid("static literal array element is not an integer"))?;
        if semantic(4, element_def.kind) != 1 || integer.bits != 8 || integer.is_bool {
            return Err(invalid("static literal object is not a narrow byte array"));
        }
        let byte_len = u64::try_from(object.bytes.len())
            .map_err(|_| invalid("static literal object extent overflow"))?;
        let layout = layouts.get(&array).copied().flatten()
            .ok_or_else(|| invalid("static literal array lacks unique native layout"))?;
        if layout.bytes != byte_len || layout.alignment != 1 {
            return Err(invalid("static literal array layout mismatch"));
        }
        let bound = bounds.get(&array).copied().flatten()
            .ok_or_else(|| invalid("static literal array lacks unique fixed bound"))?;
        if bound.elements != byte_len {
            return Err(invalid("static literal array bound mismatch"));
        }
    }
    let mut relocations: std::collections::HashMap<
        crate::SymbolId, Vec<&'a crate::GlobalLiteralRelocation>,
    > = std::collections::HashMap::new();
    for relocation in &il.global_literal_relocations {
        if relocation.symbol.0 == 0 || relocation.literal_id == 0 {
            return Err(invalid("literal relocation misses owner or source literal"));
        }
        let literal = objects.get(&relocation.literal_id)
            .ok_or_else(|| invalid("literal relocation references missing literal object"))?;
        let literal_len = u64::try_from(literal.bytes.len())
            .map_err(|_| invalid("static literal object extent overflow"))?;
        let addend = u64::try_from(relocation.addend)
            .map_err(|_| invalid("literal relocation addend is negative"))?;
        if addend > literal_len {
            return Err(invalid("literal relocation addend exceeds literal extent"));
        }
        usize::try_from(relocation.offset)
            .map_err(|_| invalid("literal relocation offset out of range"))?;
        if relocation.offset.checked_add(8).is_none() {
            return Err(invalid("literal relocation offset out of range"));
        }
        relocations.entry(relocation.symbol).or_default().push(relocation);
    }
    Ok(CheckedStaticLiterals { objects, relocations })
}

/// Eight-byte data relocations must retain disjoint occupied ranges and
/// respect their owner's exact native object extent. Offsets are sorted
/// once in place before passing them to the ELF backend.
pub(super) fn validate_pointer_relocation_ranges<T>(
    relocations: &mut [T], storage_bytes: usize,
    mut offset: impl FnMut(&T) -> usize,
) -> Result<(), CodegenError> {
    relocations.sort_unstable_by_key(|relocation| offset(relocation));
    let mut previous_end = 0usize;
    for relocation in relocations.iter() {
        let start = offset(relocation);
        let end = start.checked_add(8).ok_or_else(|| {
            CodegenError::InvalidFunction(
                "aggregate relocation offset out of range".to_owned())
        })?;
        if start < previous_end || end > storage_bytes {
            return Err(CodegenError::InvalidFunction(
                "unsupported/overlapping aggregate pointer relocation".to_owned()));
        }
        previous_end = end;
    }
    Ok(())
}

/// The CFG backend uses exact EDG integer metadata to select C ABI widths.
/// Until full C promotions and conversions are lowered, mixed-width/unsigned
/// arithmetic is NOT accepted. Pure return of a literal or parameter is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CAbiInt {
    bits: u8,
    signed: bool,
    is_bool: bool,
}
impl CAbiInt {
    fn cranelift(self) -> cranelift_codegen::ir::Type {
        match self.bits {
            8 => types::I8,
            16 => types::I16,
            32 => types::I32,
            64 => types::I64,
            _ => unreachable!("validated ABI width"),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct CAbi {
    parameters: Vec<CAbiInt>,
    result: Option<CAbiInt>,
    /// Native object byte lengths for INTEGER-class struct arguments.
    /// A 9–16 byte struct occupies two INTEGER registers for eligible
    /// arguments and returns; call-result materialization is still pending.
    aggregate_parameters: Vec<Option<u8>>,
    aggregate_result: Option<u8>,
}
impl CAbi {
    /// The selected target constructs one plan for signatures, calls, and
    /// function entry. The generic C frontend never counts hardware registers.
    fn passing_plan(&self) -> Result<target::PassingPlan,CodegenError> {
        let plan=target::ABI.passing_plan(self)?;
        // When the CFG is in the same 32/64-bit C scalar subset as the FP
        // path, both independently built plans must agree on every register
        // and stack position. Aggregate/narrow/bool ABI handling remains
        // under the existing target-specific classifier.
        let common=|ty:CAbiInt|matches!(ty.bits,32|64) && !ty.is_bool;
        if self.aggregate_result.is_none() &&
            self.aggregate_parameters.iter().all(Option::is_none) &&
            self.parameters.iter().copied().all(common) &&
            self.result.is_some_and(common) {
            use crate::scalar_abi::{ScalarKind as K,Signature,Location as L,
                RegisterClass as C};
            let kind=|t:CAbiInt|->K {
                match (t.bits,t.signed) {
                    (32,true)=>K::Signed32,(32,false)=>K::Unsigned32,
                    (64,true)=>K::Signed64,(64,false)=>K::Unsigned64,
                    _=>unreachable!("only checked ABI subset reaches this mapping"),
                }
            };
            let shared=Signature {
                parameters:self.parameters.iter().copied().map(kind).collect(),
                result:kind(self.result.unwrap()),
                prototyped:true,variadic:false,
            }.plan_sysv_x86_64().map_err(|err|
                CodegenError::InvalidFunction(format!(
                    "scalar source ABI plan rejected integer CFG: {err:?}")))?;
            if shared.parameters.len()!=plan.parameters.len() ||
                plan.result.len()!=1 ||
                !matches!(shared.result,L::Register{class:C::Integer,index:0}) {
                return Err(CodegenError::InvalidFunction(
                    "shared scalar result ABI disagrees with integer target plan".into()));
            }
            for (shared,integer) in shared.parameters.iter().zip(&plan.parameters) {
                let Some(piece)=integer.pieces.first() else {
                    return Err(CodegenError::InvalidFunction(
                        "integer ABI omitted a scalar argument".into()));
                };
                if integer.pieces.len()!=1 || shared.source_index!=integer.source_index ||
                    !matches!(integer.mode,target::PassingMode::Scalar) {
                    return Err(CodegenError::InvalidFunction(
                        "scalar source/physical argument count differs".into()));
                }
                let expected=match shared.location {
                    L::Register {class:C::Integer,index}=>target::PieceLocation::Register {
                        class:target::RegisterClass::Integer,index},
                    L::Stack{slot}=>target::PieceLocation::Stack{slot},
                    _=>return Err(CodegenError::InvalidFunction(
                        "unexpected SSE class in INTEGER-only CFG signature".into())),
                };
                if piece.location!=expected {
                    return Err(CodegenError::InvalidFunction(
                        "mixed scalar ABI and integer CFG placement differ".into()));
                }
            }
        }
        Ok(plan)
    }
}
fn cfg_routine_abi(
    il: &Il, name: &str, routine: crate::SymbolId,
    parameters: &[&crate::FunctionParameter],
) -> Result<CAbi, CodegenError> {
    let error = |msg: &str| CodegenError::InvalidFunction(format!("{name}: {msg}"));
    let ty = il.symbol_types.iter().find(|s| s.symbol == routine)
        .ok_or_else(|| error("missing declared routine type"))?;
    let function_ty = canonical_abi_type(il, ty.ty)?;
    let def = il.types.iter().find(|d| d.id == function_ty)
        .ok_or_else(|| error("missing function type definition"))?;
    if semantic(4, def.kind) != 2 || def.related_role != Some(3) {
        return Err(error("expected EDG routine with return type"));
    }
    let sig = il.function_signatures.iter().find(|s| s.owner == function_ty)
        .ok_or_else(|| error("missing function signature"))?;
    // C11 permits an old-style no-parameter function definition `void test()`.
    // It has the same machine ABI as `void test(void)` when the definition
    // actually has zero parameters. Do not silently accept old-style *typed*
    // parameter definitions or variadics: their calling semantics differ.
    if sig.variadic || (!sig.prototyped && !parameters.is_empty()) {
        return Err(error("unprototyped parameter list or variadic ABI unsupported"));
    }
    let type_of = |id: crate::TypeId| -> Result<CAbiInt, CodegenError> {
        let id = canonical_abi_type(il, id)?;
        if il.types.iter().any(|t| t.id == id && semantic(4,t.kind) == 5) {
            // Linux x86-64 SysV pointers are one machine register.
            return Ok(CAbiInt { bits:64, signed:false, is_bool:false });
        }
        let entry = il.c_integer_types.iter().find(|t| t.id == id)
            .ok_or_else(|| error("parameter/return ABI must be integer or data pointer"))?;
        Ok(CAbiInt { bits: entry.bits, signed: entry.signed, is_bool: entry.is_bool })
    };
    let return_ty = canonical_abi_type(il,
        def.related.ok_or_else(|| error("missing return type"))?)?;
    let aggregate_result=target::ABI.classify_aggregate(il,return_ty)?;
    target::ABI.validate_aggregate_return(aggregate_result)?;
    let result = if il.types.iter().any(|t|
        t.id == return_ty && semantic(4, t.kind) == 4) {
        None
    } else if aggregate_result.is_some() {
        Some(CAbiInt{bits:64,signed:false,is_bool:false})
    } else {
        Some(type_of(return_ty)?)
    };
    let mut declared: Vec<_> = il.type_parameters.iter()
        .filter(|p| p.owner == function_ty).collect();
    declared.sort_by_key(|p| p.position);
    if declared.len() != parameters.len() {
        return Err(error("declared/defined parameter count mismatch"));
    }
    let mut args = Vec::new();
    let mut aggregate_parameters=Vec::new();
    for (i, (decl, param)) in declared.iter().zip(parameters).enumerate() {
        if decl.position != i as u32 || param.position != Some(i as u32) ||
           param.compiler_generated || param.implicit_this {
            return Err(error("unsupported/misordered ABI parameter"));
        }
        let a = canonical_abi_type(il, decl.ty)?;
        let b = canonical_abi_type(il, param.ty)?;
        if a != b { return Err(error("declared/defined parameter types disagree")); }
        let aggregate=target::ABI.classify_aggregate(il,a)?;
        args.push(if aggregate.is_some() {
            CAbiInt{bits:64,signed:false,is_bool:false}
        } else {type_of(a)?});
        aggregate_parameters.push(aggregate);
    }
    let abi=CAbi { parameters: args, result,aggregate_parameters,aggregate_result };
    abi.passing_plan()?;
    Ok(abi)
}

/// All accepted functions must have an exact, nonvariadic signed-i64 signature.
/// This is checked before evaluating the body because an otherwise valid body
/// does not prove the machine-level calling convention is correct.
fn validate_routine_abi(
    il: &Il,
    name: &str,
    routine: crate::SymbolId,
    parameters: &[&crate::FunctionParameter],
) -> Result<(), CodegenError> {
    let error = |message: &str| CodegenError::InvalidFunction(format!("{name}: {message}"));
    let function_type = il.symbol_types.iter()
        .find(|s| s.symbol == routine)
        .map(|s| canonical_abi_type(il, s.ty))
        .ok_or_else(|| error("missing declared routine type"))??;
    let definition = il.types.iter().find(|t| t.id == function_type)
        .ok_or_else(|| error("missing function type definition"))?;
    if semantic(4, definition.kind) != 2 || definition.related_role != Some(3) {
        return Err(error("expected EDG routine type with a return type"));
    }
    let signature = il.function_signatures.iter().find(|s| s.owner == function_type)
        .ok_or_else(|| error("missing function signature"))?;
    if !signature.prototyped || signature.variadic {
        return Err(error("unprototyped and variadic functions are unsupported"));
    }
    let returns = canonical_abi_type(il, definition.related
        .ok_or_else(|| error("missing return type"))?)?;
    if !il.signed_i64_types.contains(&returns) {
        return Err(error("return ABI must be signed 64-bit integer"));
    }
    let mut declared: Vec<_> = il.type_parameters.iter()
        .filter(|p| p.owner == function_type).collect();
    declared.sort_by_key(|p| p.position);
    if declared.len() != parameters.len() {
        return Err(error("declared/defined parameter count mismatch"));
    }
    for (i, (decl, param)) in declared.iter().zip(parameters).enumerate() {
        if decl.position != i as u32 || param.position != Some(i as u32) {
            return Err(error("noncontiguous parameter positions"));
        }
        if param.compiler_generated {
            return Err(error("compiler-generated ABI parameter unsupported"));
        }
        let declared_type = canonical_abi_type(il, decl.ty)?;
        let defined_type = canonical_abi_type(il, param.ty)?;
        if declared_type != defined_type {
            return Err(error("declared/defined parameter types disagree"));
        }
        if !il.signed_i64_types.contains(&declared_type) {
            return Err(error("parameter ABI must be signed 64-bit integer"));
        }
    }
    Ok(())
}

/// Require validated signed-i64 signatures and a single structured root.
   /// Unsupported native constructs are rejected before machine code emission.
pub fn lower_edg(il: &Il) -> Result<Vec<Function>, CodegenError> {
    let graph = Graph::from_il(il)
        .map_err(|e| CodegenError::InvalidFunction(format!("invalid EDG graph: {e:?}")))?;
    if !graph.supplemental_execution_admitted() {
        return Err(CodegenError::InvalidFunction("detached statement-expression execution is unsupported".into()));
    }
    let mut output = Vec::new();
    for entity in &il.entities {
        let crate::Entity::Routine { name, has_definition: true } = entity else { continue };
        let roots: Vec<_> = graph.roots(name).map(|(id, _)| id).collect();
        if roots.len() != 1 {
            return Err(CodegenError::InvalidFunction(format!(
                "{name}: expected one statement root, found {}", roots.len()
            )));
        }
        let routine = graph.routine_for_function(name).ok_or_else(|| CodegenError::InvalidFunction(format!(
            "{name}: missing routine identity"
        )))?;
        let mut parameters: Vec<_> = il.function_parameters.iter()
            .filter(|p| p.routine == routine && !p.implicit_this)
            .collect();
        if il.function_parameters.iter().any(|p| p.routine == routine && p.implicit_this) {
            return Err(CodegenError::InvalidFunction(format!("{name}: member functions unsupported")));
        }
        parameters.sort_by_key(|p| p.position);
        if parameters.iter().enumerate().any(|(i, p)| p.position != Some(i as u32)) {
            return Err(CodegenError::InvalidFunction(format!("{name}: invalid parameter positions")));
        }
        validate_routine_abi(il, name, routine, &parameters)?;
        let ids: Vec<_> = parameters.iter().map(|p| p.symbol).collect();
        let local_variables: Vec<_> = il.local_variables.iter()
            .filter(|v| v.routine == routine).collect();
        let result = lower_statement(&graph, roots[0], &ids, &local_variables, il)?;
        output.push(Function { name: name.clone(), parameters: ids.len(), result });
    }
    Ok(output)
}

/// Translate an owned EDG compilation snapshot directly into a relocatable ELF.
pub fn emit_edg_object(il: &Il) -> Result<Vec<u8>, CodegenError> {
    // Keep ordinary integer C on the existing tested CFG. A translation
    // unit with source-verified FP signatures uses the separate typed
    // XMM path, or fails closed if it contains mixed/unsupported features.
    if let Some(object)=simd::maybe_emit_edg_simd_object(il)? {
        return Ok(object);
    }
    if let Some(object)=fp::maybe_emit_edg_float_object(il)? {
        return Ok(object);
    }
    cfg::emit_edg_cfg_object(il)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn emits_elf_object() {
        let bytes = emit_object(&[Function {
            name: "add_two".into(),
            parameters: 2,
            result: Expr::Add(Box::new(Expr::Parameter(0)), Box::new(Expr::Parameter(1))),
        }]).unwrap();
        assert_eq!(&bytes[..4], b"\x7fELF");
        assert_eq!(bytes[4], 2); // ELFCLASS64
    }
    #[test]
    fn rejects_invalid_parameter() {
        assert!(matches!(emit_object(&[Function {
            name: "bad".into(), parameters: 0, result: Expr::Parameter(0)
        }]), Err(CodegenError::InvalidFunction(_))));
    }

    #[test]
    fn rejects_read_before_local_write() {
        assert!(matches!(emit_object(&[Function {
            name: "bad_uninitialized".into(), parameters: 1,
            result: Expr::Local(0),
        }]), Err(CodegenError::InvalidFunction(_))));
    }

    #[test]
    fn rejects_mutating_eager_select() {
        let mutating_arm = Expr::StoreLocal(
            0, Box::new(Expr::Constant(9)), Box::new(Expr::Local(0)),
        );
        assert!(matches!(emit_object(&[Function {
            name: "bad_select".into(), parameters: 0,
            result: Expr::Select(
                Box::new(Expr::Constant(1)),
                Box::new(mutating_arm),
                Box::new(Expr::Constant(2))),
        }]), Err(CodegenError::InvalidFunction(_))));
    }

    #[test]
    fn enforces_signed_i64_abi_from_owned_type_metadata() {
        use crate::{FunctionParameter, FunctionSignature, SymbolId, SymbolType,
                    TypeDef, TypeId, TypeParameter};
        let routine_kind = (0..128).find(|&kind| semantic(4, kind) == 2)
            .expect("EDG routine kind mapping");
        let integer_kind = (0..128).find(|&kind| semantic(4, kind) == 1)
            .expect("EDG integer kind mapping");
        let routine = SymbolId(10);
        let signed = TypeId(2);
        let unsigned = TypeId(3);
        let routine_ty = TypeId(1);
        let mut il = Il::default();
        il.types.extend([
            TypeDef { id: routine_ty, kind: routine_kind,
                      related_role: Some(3), related: Some(signed) },
            TypeDef { id: signed, kind: integer_kind, related_role: None, related: None },
            TypeDef { id: unsigned, kind: integer_kind, related_role: None, related: None },
        ]);
        il.signed_i64_types.push(signed);
        il.symbol_types.push(SymbolType { symbol: routine, ty: routine_ty });
        il.function_signatures.push(FunctionSignature {
            owner: routine_ty, prototyped: true, variadic: false,
        });
        il.type_parameters.push(TypeParameter { owner: routine_ty, position: 0, ty: signed });
        let mut parameter = FunctionParameter {
            routine, position: Some(0), symbol: SymbolId(11), ty: signed,
            implicit_this: false, compiler_generated: false,
        };
        assert!(validate_routine_abi(&il, "f", routine, &[&parameter]).is_ok());
        il.types[0].related = Some(unsigned);
        assert!(matches!(validate_routine_abi(&il, "f", routine, &[&parameter]),
            Err(CodegenError::InvalidFunction(_))));
        il.types[0].related = Some(signed);
        il.type_parameters[0].ty = unsigned;
        parameter.ty = unsigned;
        assert!(matches!(validate_routine_abi(&il, "f", routine, &[&parameter]),
            Err(CodegenError::InvalidFunction(_))));
        il.type_parameters[0].ty = signed;
        parameter.ty = signed;
        il.function_signatures[0].variadic = true;
        assert!(matches!(validate_routine_abi(&il, "f", routine, &[&parameter]),
            Err(CodegenError::InvalidFunction(_))));
        il.function_signatures[0].variadic = false;
        assert!(matches!(validate_routine_abi(&il, "f", routine, &[]),
            Err(CodegenError::InvalidFunction(_))));
    }

    #[test]
    fn sysv_two_integer_struct_arguments_require_two_available_registers() {
        let ty = CAbiInt { bits:64, signed:false, is_bool:false };
        let signature = |aggregate_parameters: Vec<Option<u8>>| CAbi {
            parameters: vec![ty; aggregate_parameters.len()],
            aggregate_parameters,
            aggregate_result: None,
            result: Some(ty),
        };
        let ok = signature(vec![None,None,None,None,Some(16),None]);
        assert!(ok.passing_plan().is_ok());
        assert_eq!(ok.passing_plan().unwrap().machine_parameters().len(), 7);
        let narrow = signature(vec![None,Some(8),None]);
        assert_eq!(narrow.passing_plan().unwrap().machine_parameters().len(), 3);
        let split = signature(vec![None,None,None,None,None,Some(16)]);
        assert!(split.passing_plan().is_err());
        let stack = signature(vec![None,None,None,None,None,None,Some(12)]);
        assert!(stack.passing_plan().is_err());
    }

    #[test]
    fn rejects_cycle_in_typedef_abi() {
        use crate::{TypeDef, TypeId};
        let alias_kind = (0..128).find(|&kind| semantic(4, kind) == 3)
            .expect("EDG typeref kind mapping");
        let mut il = Il::default();
        il.types.push(TypeDef {
            id: TypeId(5), kind: alias_kind,
            related_role: Some(4), related: Some(TypeId(5)),
        });
        assert!(matches!(canonical_abi_type(&il, TypeId(5)),
            Err(CodegenError::InvalidFunction(_))));
    }

    #[test]
    fn checked_global_storage_accepts_tls_and_owns_static_locals() {
        use crate::{GlobalVariable,LocalVariable,StaticLocalOwner,Symbol,SymbolId};
        let mut il=Il::default();
        il.symbols.extend([
            Symbol{id:SymbolId(2),kind:2,name:"local_value".into()},
            Symbol{id:SymbolId(3),kind:2,name:"exported_tls".into()},
            Symbol{id:SymbolId(99),kind:2,name:"edg_static_local_1_2".into()},
        ]);
        il.global_variables.extend([
            GlobalVariable{symbol:SymbolId(2),linkage:2,
                explicit_initializer:true,thread_local:true,local_to_function:true},
            GlobalVariable{symbol:SymbolId(3),linkage:3,
                explicit_initializer:false,thread_local:true,local_to_function:false},
        ]);
        il.local_variables.push(LocalVariable{
            routine:SymbolId(1),scope:0,symbol:SymbolId(2),ty:crate::TypeId(1),
            storage_class:2,compiler_generated:false,static_storage:true,
            structured_binding:false,handler_parameter:false,cleanup:None,
        });
        il.static_local_owners.push(StaticLocalOwner{
            routine:SymbolId(1),symbol:SymbolId(2),
        });
        let local=checked_global_storage(&il,SymbolId(2)).unwrap();
        assert!(local.local_static && local.tls && local.linkage==2);
        assert_eq!(local.name,"edg_static_local_1_2_");
        let tls=checked_global_storage(&il,SymbolId(3)).unwrap();
        assert!(!tls.local_static && tls.tls && tls.linkage==3);
        assert_eq!(tls.name,"exported_tls");

        let mut missing=il.clone();
        missing.static_local_owners.clear();
        assert!(checked_global_storage(&missing,SymbolId(2)).is_err());
        let mut external=il.clone();
        external.global_variables[0].linkage=3;
        assert!(checked_global_storage(&external,SymbolId(2)).is_err());
        let mut duplicate=il.clone();
        duplicate.global_variables.push(duplicate.global_variables[0].clone());
        assert!(checked_global_storage(&duplicate,SymbolId(2)).is_err());
        let mut two_owners=il.clone();
        two_owners.static_local_owners.push(two_owners.static_local_owners[0].clone());
        assert!(checked_global_storage(&two_owners,SymbolId(2)).is_err());
        let mut automatic=il.clone();
        automatic.local_variables[0].static_storage=false;
        assert!(checked_global_storage(&automatic,SymbolId(2)).is_err());
    }
}

// Structured blocks/loops use their own SSA-generating backend.
pub mod fp;
pub use fp::{FloatType,FloatExpr,FloatFunction,emit_float_routines};

mod target;
use target::TargetAbi;
mod cfg;
mod memory;
mod simd;
pub use memory::external_u32_increment_object;
