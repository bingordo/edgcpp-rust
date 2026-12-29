/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * A narrow, synchronous C ABI over EDG's native C++ IL.
 *
 * This file must be compiled with the exact configuration of libedgcpfe.a.
 * Its back_end() replaces the C-generating back end when the archive is linked.
 */
#include "fe_common.h"
#include "const_ints.h"
#include "lower_name.h"
// Match EDG's C-generating back_end() when its IL is serialized first.
#if IL_SHOULD_BE_WRITTEN_TO_FILE
#include "il_file.h"
#include "il_read.h"
#include "il_write.h"
#endif
#include <cstdint>
#include <cstddef>
#include <cstring>
#include <limits>
#include <algorithm>
#include <string>
#include <cxxabi.h>
#include <cstdlib>
#include <cstdio>
#include <unordered_map>
#include <unordered_set>
#include <vector>
#include <utility>
#include <initializer_list>
#include "qualified_scope_prefix.h"
#include "scope_tree.h"
#include "expression_tree.h"
#include "ordinal_path.h"

extern "C" {
struct edgcpp_field { const char *data; size_t length; uint64_t value; uint32_t tag; };
static_assert(sizeof(edgcpp_field) == 32, "Unexpected native wire-field layout");
static_assert(alignof(edgcpp_field) == 8, "Unexpected native wire-field alignment");
typedef void (*edgcpp_il_callback)(void *, uint32_t, const edgcpp_field *, size_t, uint32_t);
typedef void (*edgcpp_dependency_callback)(void *, const char *, size_t, uint32_t);
}

namespace {
thread_local edgcpp_il_callback current_callback = nullptr;
thread_local void *current_user_data = nullptr;
thread_local edgcpp_dependency_callback current_dependency_callback = nullptr;
thread_local void *current_dependency_data = nullptr;
thread_local std::unordered_map<const void *, uint32_t> type_ids;
thread_local std::unordered_map<const void *, uint32_t> symbol_ids;
// Original EDG constant pointer identity, used only as an in-memory lookup
// key. Stable per-snapshot IDs, never native pointer values, cross the wire.
thread_local std::unordered_map<const void *, uint32_t> static_literal_ids;
// Shared original constant identity across static and expression references.
thread_local std::unordered_map<const void *, uint32_t> literal_identity_ids;
thread_local unsigned weak_image_diagnostic_count = 0;
thread_local std::unordered_set<const void *> visited_scopes;
thread_local std::unordered_set<const void *> emitted_symbol_types;
thread_local std::unordered_map<const void *, uint32_t> current_lifetime_ids;
// Function regions may be recycled. IDs are opaque within a routine only.
thread_local std::unordered_map<const void *, uint32_t> current_dynamic_init_ids;
// Native try and handler pointers share a separate routine-local namespace.
thread_local std::unordered_map<const void *, uint32_t> current_eh_owner_ids;
thread_local uint32_t current_dynamic_init_routine=0;
thread_local std::unordered_map<const void *, std::string> scope_statement_paths;
thread_local std::unordered_set<const void *> emitted_routines;
thread_local std::unordered_set<const void *> emitted_member_edges;
thread_local std::unordered_set<const void *> emitted_global_storage_records;
thread_local std::unordered_set<const void *> emitted_local_static_inits;
struct PendingStaticLocal {
  const void *variable;
  const void *routine;
};
thread_local std::vector<PendingStaticLocal> pending_static_locals;
struct PendingNamedStatic {
  const void *variable;
  std::string qualified_name;
};
thread_local std::vector<PendingNamedStatic> pending_named_statics;
// Referenced compiler-generated file-scope temporaries of complex/vector
// type (e.g. lowered complex constants). They have no source name, so the
// ordinary source-named global loop would otherwise omit their storage and
// constant image. Only types with an explicit lowered representation are
// tracked; unrelated C++ temporaries remain untouched.
thread_local std::unordered_set<const void *> referenced_complex_temporaries;
thread_local std::unordered_set<const void *> emitted_complex_temporaries;
thread_local std::unordered_map<const void *, std::string> routine_names;
thread_local std::unordered_set<std::string> used_routine_names;
struct PendingMember {
  const void *routine;
  uint32_t symbol;
  std::string name;
};
thread_local std::vector<PendingMember> unresolved_members;
thread_local std::unordered_map<std::string, uint32_t> named_class_types;

}

namespace edg {
// Wire tags and selected record IDs share schema/wire_schema.json with Rust.
// Deliberately invalid RECORD_INCOMPLETE_SNAPSHOT (kind 0) is reserved.
#include "wire_schema_generated.inc"
static edgcpp_field make_field(const char *data, std::size_t length,
                              uint64_t value, uint32_t tag)
{
  // Aggregate initialization leaves tail padding uninitialized; the Rust
  // callback receives fields by value, so zero the whole wire struct.
  edgcpp_field field;
  std::memset(&field, 0, sizeof(field));
  field.data = data;
  field.length = length;
  field.value = value;
  field.tag = tag;
  return field;
}
static edgcpp_field txt(const std::string &s) { return make_field(s.data(), s.size(), 0, WIRE_TEXT); }
static edgcpp_field num(uint64_t n) { return make_field(nullptr, 0, n, WIRE_UNSIGNED); }
static edgcpp_field signed_num(int64_t n) { return make_field(nullptr, 0, static_cast<uint64_t>(n), WIRE_SIGNED); }
static edgcpp_field absent() { return make_field(nullptr, 0, 0, WIRE_ABSENT); }
static void emit_record(uint32_t kind, std::initializer_list<edgcpp_field> fields, uint32_t aux = 0)
{
  // The embeddable C ABI may be called directly by clients other than the
  // Rust wrapper. Never dereference an absent snapshot callback.
  if (current_callback == nullptr) return;
  if (!wire_record_field_tags_valid(kind, fields)) {
    // Report a malformed snapshot instead of sending a mis-tagged record
    // that might be misinterpreted by a different native/managed version.
    current_callback(current_user_data, RECORD_INCOMPLETE_SNAPSHOT, nullptr, 0, 0);
    return;
  }
  current_callback(current_user_data, kind, fields.begin(), fields.size(), aux);
}
static void report_incomplete_snapshot()
{
  if (current_callback != nullptr)
    emit_record(RECORD_INCOMPLETE_SNAPSHOT, {});
}

// Images are encoded as two hex characters per byte. Check actual host
// container representability before conversion/allocation, not an arbitrary
// object-size cap. The native callback owns each text buffer until return.
static bool native_image_size_fits(uint64_t bytes)
{
  return bytes!=0 &&
         bytes<=std::vector<uint8_t>().max_size() &&
         bytes<=std::string().max_size()/2;
}
// Count a native list independently of emitted records, without an arbitrary
// length cutoff. Detect cycles before scanning; counts are wire u32 values.
template<class Ptr,class Next>
static bool native_list_count(Ptr first,Next next,std::size_t &count)
{
  auto slow=first,fast=first;
  while (fast!=nullptr && next(fast)!=nullptr) {
    slow=next(slow);
    fast=next(next(fast));
    if (slow==fast) {report_incomplete_snapshot();return false;}
  }
  count=0;
  for (auto item=first;item!=nullptr;item=next(item)) {
    if (count==std::numeric_limits<uint32_t>::max()) {
      report_incomplete_snapshot();return false;
    }
    ++count;
  }
  return true;
}
template<class Ptr,class Count>
static bool native_next_count(Ptr first,Count &count)
{
  std::size_t n=0;
  if (!native_list_count(first,[](Ptr item){return item->next;},n))
    return false;
  count=static_cast<Count>(n);
  return true;
}
// EDG sequence numbers are compilation-global and may incorporate includes
// and #line remapping. Resolve while the source-file lookup table is live.
// Omit synthetic/unknown locations rather than inventing a source line.
struct ResolvedSource {
  uint32_t seq;
  uint32_t column;
  std::string file;
  uint32_t line;
};
static bool resolve_source(const a_source_position &position,
                           ResolvedSource &resolved)
{
  if (position.seq == 0) return false;
  a_const_char *file = nullptr;
  a_const_char *full = nullptr;
  a_line_number line = 0;
  a_boolean at_end = FALSE;
  a_source_file_ptr source = conv_seq_to_file_and_line(
      position.seq, &file, &full, &line, &at_end);
  if (source == nullptr || line == 0 || at_end) return false;
  const char *name = file != nullptr ? file : full;
  if (name == nullptr) return false;
  resolved = {position.seq, position.column, name, line};
  return true;
}
static void emit_statement_source(const std::string &function,
                                  const std::string &path,
                                  const a_source_position &pos)
{
  ResolvedSource location{};
  if (resolve_source(pos, location)) {
    emit_record(RECORD_STATEMENT_SOURCE, {txt(function), txt(path), num(location.seq),
                     num(location.column), txt(location.file), num(location.line)});
  }
}
static void emit_expression_source(const std::string &function,
                                   const std::string &statement,
                                   uint32_t role,
                                   const std::string &path,
                                   const a_source_position &pos)
{
  ResolvedSource location{};
  if (resolve_source(pos, location)) {
    emit_record(RECORD_EXPRESSION_SOURCE, {txt(function), txt(statement), num(role), txt(path),
                     num(location.seq), num(location.column),
                     txt(location.file), num(location.line)});
  }
}

static const char *source_name(const a_source_correspondence &sc)
{
#if NEED_NAME_MANGLING
  if (sc.name_has_been_mangled &&
      sc.unmangled_name_or_mangled_encoding != nullptr) {
    return sc.unmangled_name_or_mangled_encoding;
  }
#endif
  return sc.name;
}

static std::string namespace_prefix(a_scope_ptr parent)
{
  // File-scope IL lists can include entities declared in nested namespaces.
  // Use each declaration's parent scope, not the containing list, to qualify it.
  std::string result;
  const bool complete = edg_bridge::qualified_scope_prefix(
      parent, [](a_scope_ptr scope) { return scope->parent; },
      [](a_scope_ptr scope) -> const char * {
        if (scope->kind != sck_namespace) return nullptr;
        a_namespace_ptr ns = scope->variant.assoc_namespace;
        return ns == nullptr ? nullptr : source_name(ns->source_corresp);
      }, result);
  if (!complete) report_incomplete_snapshot();
  return result;
}

// Conservative fallback when the system C++ demangler refuses a very deep
// Itanium ABI object name. Decode only _ZN<length><identifier>...E with no
// substitutions, templates, qualifiers or type suffixes. A partial parse
// must never become a plausible but incorrect C++ source name.
static std::string plain_nested_object_name(const char *raw)
{
  if (raw == nullptr || std::strncmp(raw, "_ZN", 3) != 0) return {};
  const char *end = raw + std::strlen(raw);
  const char *cursor = raw + 3;
  std::string name;
  while (cursor < end && *cursor != 'E') {
    if (*cursor < '0' || *cursor > '9') return {};
    std::size_t width = 0;
    do {
      const unsigned digit = static_cast<unsigned>(*cursor - '0');
      if (width > (std::numeric_limits<std::size_t>::max() - digit) / 10)
        return {};
      width = width * 10 + digit;
      ++cursor;
    } while (cursor < end && *cursor >= '0' && *cursor <= '9');
    if (width == 0 || width > static_cast<std::size_t>(end - cursor))
      return {};
    if (!name.empty()) name += "::";
    name.append(cursor, width);
    cursor += width;
  }
  if (name.empty() || cursor >= end || *cursor != 'E' || cursor + 1 != end)
    return {};
  return name;
}

static std::string declaration_name(const a_source_correspondence &sc,
                                    bool is_routine, bool keep_parameters = false)
{
#if NEED_NAME_MANGLING
  if (sc.name_has_been_mangled && sc.name != nullptr) {
    int status = 0;
    char *decoded = abi::__cxa_demangle(sc.name, nullptr, nullptr, &status);
    if (status == 0 && decoded != nullptr) {
      std::string qualified(decoded);
      std::free(decoded);
      if (is_routine && !keep_parameters) {
        const auto param = qualified.find('(');
        if (param != std::string::npos) qualified.resize(param);
      }
      return qualified;
    }
    std::free(decoded);
    if (!is_routine) {
      auto plain = plain_nested_object_name(sc.name);
      if (!plain.empty()) return plain;
    }
  }
#endif
  return namespace_prefix(sc.parent_scope) +
         (source_name(sc) != nullptr ? source_name(sc) : "");
}

// Native addresses are used only as lookup keys while EDG owns the IL.
static uint32_t emit_symbol(const void *ptr, unsigned kind,
                            const std::string &name)
{
  if (ptr == nullptr || current_callback == nullptr) return 0;
  auto found = symbol_ids.find(ptr);
  if (found != symbol_ids.end()) return found->second;
  uint32_t id = static_cast<uint32_t>(symbol_ids.size() + 1);
  symbol_ids.emplace(ptr, id);
  emit_record(RECORD_SYMBOL, {num(id), num(kind), txt(name)});
  if (kind >= 1 && kind <= 3) {
    // EDG routines, variables and fields all place source_corresp first.
    const auto *correspondence =
        reinterpret_cast<const a_source_correspondence *>(ptr);
    // C++5: emit EDG's *actual* stored routine OR global-data spelling separately from
    // any demangled display/source key. A C++ overload or global data may have the same
    // display base as other routines; only the source correspondence
    // carries the name EDG has already mangled. Do not re-mangle it here.
    // For a C++ external data declaration (e.g. std::cout), EDG may
    // retain only its unmangled source spelling until name lowering.
    // Ask EDG's own target name mangler for the exact linker spelling;
    // never invent an Itanium encoding in our bridge or Rust frontend.
    // This API is read-only and does not change source_corresp.name.
    bool emitted_native_link = false;
#if TEMPLATE_LOOKUP_NEEDED || MODULE_ID_NEEDED
    // The target C++ data-name mangler requires C++ symbol provenance.
    // An ordinary C external variable must keep its literal C linker name.
    if (!C_mode() && kind == 2) {
      const auto *variable = reinterpret_cast<const a_variable *>(ptr);
      if (variable->storage_class == sc_extern &&
          !variable->has_explicit_initializer &&
          !variable->is_thread_local &&
          !variable->source_corresp.is_class_member &&
          !variable->is_template_variable &&
          !variable->is_prototype_instantiation &&
          variable->source_corresp.name != nullptr &&
          variable_name_mangling_needed(const_cast<a_variable_ptr>(variable))) {
        const char *native = get_mangled_variable_name(
            const_cast<a_variable_ptr>(variable));
        if (native != nullptr && native[0] == '_' && native[1] == 'Z') {
          emit_record(61, {num(id), txt(std::string(native)), num(1)});
          emitted_native_link = true;
        }
      }
    }
#endif
    if (!emitted_native_link &&
        (kind == 1 || kind == 2) && correspondence->name != nullptr &&
        correspondence->name[0] != '\0') {
      unsigned already_mangled = 0;
#if NEED_NAME_MANGLING
      already_mangled = correspondence->name_has_been_mangled ? 1 : 0;
#endif
      emit_record(61, {num(id), txt(std::string(correspondence->name)),
                       num(already_mangled)});
    }
    ResolvedSource position{};
    if (resolve_source(correspondence->decl_position, position)) {
      emit_record(36, {num(id), num(position.seq), num(position.column),
                       txt(position.file), num(position.line)});
    }
  }
  return id;
}

// Source-authoritative C++1 class-object gate for trivial record storage and
// ordinary nonvirtual methods. Only an EDG-certified trivial object can be
// passed as an implicit this pointer; no constructor/destructor ABI is inferred.
// EDG's complete member scope includes methods which may be inlined away
// before the native frontend sees an expression. Never infer triviality
// merely from the absence of output routine bodies or record-field shapes.
// EDG's is_pod_class() recurses through class symbol supplements; that
// semantic routine is not safe for every notional/template-prototype type
// exposed by full GNU C++ library headers during the *output* snapshot.
// Native C++0/1/2 do not admit template class object layouts yet. Reject
// these before invoking any EDG lifetime or POD introspection, rather than
// treating an unsupported template as ordinary/POD or dereferencing a
// missing supplement in the compiler's foreign-language bridge.
// EDG frees function-scope memory regions before the back_end snapshot, but
// a retained file-scope type can still reference a tag symbol allocated in
// such a region (e.g. a local class named as a template argument). Dereferencing
// symbol_for(type) is then a use-after-free (ASan: heap-use-after-free in this
// gate, regressions/gh-191). Test liveness by pointer range against the live
// blocks in mem_region_table instead of dereferencing the symbol; a symbol in
// no live block fails closed (no POD/trivial certificate).
static thread_local std::vector<std::pair<const char *, const char *>>
    live_region_ranges;
static thread_local a_memory_region_number live_region_cached_regions = 0;
struct LiveClassRoutineFlags {
  bool plain_allowed = true;
  bool has_nontrivial_destructor = false;
};
// Class member routines may be hoisted to the file-scope routine list during
// EDG lowering, leaving the class scope's routine list empty. Accumulate the
// needed live routine facts as routines are emitted and resolve ownership.
static thread_local std::unordered_map<const void *, LiveClassRoutineFlags>
    live_class_routines;
static thread_local std::unordered_map<uint32_t, a_type_ptr>
    live_type_by_id;
struct PendingClassProof {
  uint32_t id;
  a_type_ptr type;
};
static thread_local std::vector<PendingClassProof> pending_class_proofs;

// Rebuild the live-block index at snapshot boundaries. EDG memory regions can
// be freed or recycled between snapshot-collector invocations.
static void invalidate_live_region_cache() {
  live_region_ranges.clear();
  live_region_cached_regions = 0;
}

static bool symbol_in_live_region(const void *ptr) {
  if (ptr == nullptr) return false;
  if (live_region_ranges.empty() ||
      live_region_cached_regions != size_of_mem_region_table) {
    live_region_ranges.clear();
    for (a_memory_region_number i = 0; i < size_of_mem_region_table; ++i) {
      for (a_mem_block_header_ptr hdr = mem_region_table[i]; hdr != nullptr;
           hdr = hdr->next) {
        live_region_ranges.emplace_back(hdr->start_of_block,
                                        hdr->after_end_of_block);
      }
    }
    std::sort(live_region_ranges.begin(), live_region_ranges.end());
    live_region_cached_regions = size_of_mem_region_table;
  }
  const char *p = reinterpret_cast<const char *>(ptr);
  auto it = std::upper_bound(
      live_region_ranges.begin(), live_region_ranges.end(), p,
      [](const char *value,
         const std::pair<const char *, const char *> &range) {
        return value < range.first;
      });
  return it != live_region_ranges.begin() &&
         p < std::prev(it)->second;
}

static bool live_class_type(a_type_ptr type) {
  return type != nullptr && symbol_in_live_region(type) && !C_mode() &&
         (type->kind == tk_class || type->kind == tk_struct);
}

// EDG frees its FRONT_END region before back_end(), so a source class's tag
// symbol (`source_corresp.assoc_info`) and class-symbol supplement are
// front-end-only storage. The retained type, class-type supplement, member
// scope and field list stay in the live file-scope IL region. When the tag
// symbol is gone, certify only from those live structures instead of reading
// freed memory; system/template prototypes still fail closed below.
static bool supported_concrete_class_proof_root(a_type_ptr type) {
  // C records do not have EDG C++ class symbols/supplements, even when
  // they use tk_struct; never inspect them through the C++ witness API.
  if (C_mode()) return false;
  if (type == nullptr || !symbol_in_live_region(type) ||
      (type->kind != tk_class && type->kind != tk_struct) ||
      type->incomplete ||
      type->variant.class_struct_union.is_nonreal_class ||
      // Reject template class types from the type flags alone, before
      // touching the class symbol supplement: instantiations and
      // prototype symbols exposed by GNU library headers at output
      // time can carry an uninitialized supplement pointer, and the
      // supplement->class_template test below would dereference it.
      // Such types were already rejected by that test when the
      // supplement was readable.
      type->variant.class_struct_union.is_template_class) return false;
  const auto *extra = type->variant.class_struct_union.extra_info;
  if (extra != nullptr) {
    if (!symbol_in_live_region(extra)) return false;
    if (extra->assoc_template != nullptr || extra->template_arg_list != nullptr)
      return false;
    if (extra->assoc_scope != nullptr &&
        !symbol_in_live_region(extra->assoc_scope)) return false;
  }
  a_symbol_ptr sym = symbol_for(type);
  if (sym != nullptr && symbol_in_live_region(sym)) {
    if (sym->kind != sk_class_or_struct_tag) return false;
    // A class tag symbol whose variant.type does not point back at this
    // exact type has no initialized class supplement (predeclared and
    // elaborated tag symbols exposed by system headers during the output
    // snapshot). Dereferencing class_symbol_supp(sym) on such a symbol
    // reads a garbage supplement pointer and crashes the bridge. Fail
    // closed before touching the supplement. Pointer comparison only:
    // never dereference the back-pointer value, which may be garbage.
    if (sym->variant.class_struct_union.type != type) return false;
    const auto *supplement = class_symbol_supp(sym);
    // EDG's alloc_symbol() allocates the class symbol supplement with the
    // very next pool allocation (set_symbol_kind()), so a supplement made
    // by that path sits immediately after the symbol struct. Symbols
    // reached at output time through template instantiation/prototype
    // copying can instead carry an uninitialized extra_info field --
    // pooled garbage that segfaults on dereference (observed
    // nondeterministically under ASLR). Only dereference the supplement
    // when it is at the allocation site EDG's own initializer uses;
    // anything else fails closed. The static_assert pins the struct size
    // this adjacency relies on in the pinned EDG build: if a future EDG
    // build changes it, compilation fails here instead of silently
    // rejecting every class proof.
    static_assert(sizeof(a_symbol) == 0x80,
                  "class symbol supplement adjacency assumes sizeof(a_symbol) == 0x80");
    if (supplement != reinterpret_cast<const a_class_symbol_supplement *>(
                          reinterpret_cast<const char *>(sym) + sizeof(a_symbol)))
      return false;
    return supplement != nullptr && symbol_in_live_region(supplement) &&
           supplement->class_template == nullptr;
  }
  // Frontend-only tag symbol: require a live source-named class type with a
  // live structural supplement and member scope (tagless storage takes the
  // separate certificate path below).
  return extra != nullptr && extra->assoc_scope != nullptr &&
         source_name(type->source_corresp) != nullptr;
}

// Walk live fields/scope routines without touching frontend-only symbol state.
static bool live_special_member_is_user_provided(a_routine_ptr rp) {
  bool result = !rp->compiler_generated;
  if (result && rp->is_defaulted) result = rp->defined_outside_of_parent;
  return result;
}

static void record_live_class_routine(a_routine_ptr rp, a_type_ptr owner) {
  if (rp == nullptr || owner == nullptr || !symbol_in_live_region(rp) ||
      !symbol_in_live_region(owner)) return;
  auto &flags = live_class_routines[owner];
  if (rp->is_virtual || rp->pure_virtual) flags.plain_allowed = false;
  switch (rp->special_kind) {
    case sfk_constructor:
      if (live_special_member_is_user_provided(rp) || rp->is_deleted ||
          (!rp->is_trivial_default_constructor &&
           !rp->is_trivial_copy_function)) {
        flags.plain_allowed = false;
      }
      break;
    case sfk_destructor:
      if (!rp->is_trivial_destructor && !rp->is_deleted)
        flags.has_nontrivial_destructor = true;
      if (live_special_member_is_user_provided(rp) || rp->is_deleted ||
          !rp->is_trivial_destructor) {
        flags.plain_allowed = false;
      }
      break;
    case sfk_operator:
      if (live_special_member_is_user_provided(rp) || rp->is_deleted ||
          !rp->is_trivial_copy_function) {
        flags.plain_allowed = false;
      }
      break;
    case sfk_none:
      break;
    default:
      flags.plain_allowed = false;
      break;
  }
}

static bool live_plain_field_type(a_type_ptr type,
                                  std::unordered_set<const void *> &active);

static bool live_plain_cpp_record(a_type_ptr type,
                                  std::unordered_set<const void *> &active) {
  if (!live_class_type(type) ||
      !supported_concrete_class_proof_root(type)) return false;
  if (!active.insert(type).second) return false;
  const auto *extra = type->variant.class_struct_union.extra_info;
  const auto routine_flags = live_class_routines.find(type);
  if (extra == nullptr || !symbol_in_live_region(extra) ||
      extra->assoc_scope == nullptr || !symbol_in_live_region(extra->assoc_scope) ||
      extra->base_classes != nullptr || extra->direct_base_classes != nullptr ||
      extra->has_field_initializer || extra->is_lambda_closure_class ||
      type->variant.class_struct_union.any_virtual_functions ||
      type->variant.class_struct_union.any_virtual_base_classes ||
      type->variant.class_struct_union.any_virtual_functions_including_in_base_classes ||
      extra->assoc_template != nullptr || extra->template_arg_list != nullptr ||
      extra->assoc_scope->variables != nullptr ||
      (routine_flags != live_class_routines.end() &&
       !routine_flags->second.plain_allowed)) {
    active.erase(type);
    return false;
  }
  std::unordered_set<const void *> fields;
  for (a_field_ptr field = type->variant.class_struct_union.field_list;
       field != nullptr; field = field->next) {
    if (!symbol_in_live_region(field) || !fields.insert(field).second ||
        !live_plain_field_type(field->type, active)) {
      active.erase(type);
      return false;
    }
  }
  active.erase(type);
  return true;
}

static bool live_plain_field_type(a_type_ptr type,
                                  std::unordered_set<const void *> &active) {
  if (type == nullptr || !symbol_in_live_region(type)) return false;
  if (type->kind == tk_typeref)
    return live_plain_field_type(type->variant.typeref.type, active);
  if (type->kind == tk_array)
    return live_plain_field_type(type->variant.array.element_type, active);
  if (type->kind == tk_class || type->kind == tk_struct)
    return live_plain_cpp_record(type, active);
  switch (type->kind) {
    case tk_integer:
    case tk_float:
    case tk_pointer:
      return true;
    default:
      return false;
  }
}

// C++5: EDG's source-lowered C back end can describe a complete anonymous
// record that has no class tag or class supplement. Such a record is NOT
// admissible through is_pod_class(), which requires a concrete tag/member
// scope and may dereference absent supplements. Export a different, strictly
// structural storage certificate instead. It is never a ctor/dtor or by-value
// ABI certificate, and the Rust lowering MUST verify every actual operation,
// automatic source owner, and nested target field layout separately.
static bool tagless_cpp_storage_only(a_type_ptr type) {
  // C records have no C++ object-lifetime or template-class semantics.
  // In particular, EDG's class supplements are not safe to inspect as
  // C++ class witnesses for a plain C struct.
  if (C_mode()) return false;
  if (type == nullptr ||
      (type->kind != tk_struct && type->kind != tk_class) ||
      type->incomplete || type->size == 0 || type->alignment == 0 ||
      type->variant.class_struct_union.is_nonreal_class ||
      type->variant.class_struct_union.is_template_class ||
      type->variant.class_struct_union.any_virtual_functions ||
      type->variant.class_struct_union.any_virtual_base_classes ||
      type->variant.class_struct_union.any_virtual_functions_including_in_base_classes ||
      type->variant.class_struct_union.contains_flexible_array_member ||
      type->variant.class_struct_union.field_list == nullptr ||
      symbol_for(type) != nullptr) return false;
  // A supplement can exist for ordinary class-layout bookkeeping even when
  // there is no source tag. Certify only *structural* field membership:
  // no method or static-member scope, direct/indirect bases, initializer,
  // lambda, template, or generated subobject-class mechanics.
  const auto *extra=type->variant.class_struct_union.extra_info;
  if (extra != nullptr) {
    if (!symbol_in_live_region(extra)) return false;
    if (extra->assoc_scope == nullptr ||
        !symbol_in_live_region(extra->assoc_scope) ||
        extra->assoc_scope->routines != nullptr ||
        extra->assoc_scope->variables != nullptr ||
        extra->base_classes != nullptr ||
        extra->direct_base_classes != nullptr ||
        extra->has_field_initializer ||
        extra->is_lambda_closure_class ||
        extra->assoc_template != nullptr ||
        extra->template_arg_list != nullptr) return false;
#if DO_IL_LOWERING
    if (extra->compiler_generated) return false;
    // The original EDG class may have been pre-lowered into a distinct
    // subobject type (il_def.h::subobject_partner). This is a source
    // representation relationship, NOT a semantic triviality claim.
    // Admit only the exact known original struct+distinct partner storage
    // descriptor; direct value/constructor/destructor/ABI use is verified
    // separately and still rejected unless independently supported.
    if (extra->has_subobject_type &&
        (type->kind!=tk_struct ||
         extra->subobject_partner==nullptr ||
         extra->subobject_partner==type)) return false;
#endif
#if MAINTAIN_CLASS_MEMBER_LIST
    if (!edg_bridge::acyclic_next_list(extra->member_declarations)) return false;
    for (an_il_entity_list_entry_ptr m=extra->member_declarations;
         m!=nullptr; m=m->next) {
      if (m->entity.kind != iek_field) return false;
    }
#endif
  }
  return true;
}

// EDG's is_pod_class()/is_trivial_class() reach
// routine_is_copy_or_move_assign_operator(), which dereferences
// parent_class_of(rp) -- the routine's parent-scope assoc_type -- via
// skip_typerefs(). After IL lowering, a nontrivial user-provided
// assignment operator can have is_class_member cleared and a NULL
// assoc_type, so the predicate segfaults instead of returning FALSE
// (EDG front-end calls happen before lowering, on live parent scopes;
// the stock C back end never queries POD traits at output time).
// Only invoke the predicates when every assignment operator EDG would
// inspect -- on this type and on every immediate class type reachable
// through initializable fields and direct bases, which is_pod_class()
// recurses into -- is either skipped by EDG (trivial or deleted copy
// functions) or has a live parent class type.
static bool pod_assignment_operators_safe(a_type_ptr type) {
  a_symbol_ptr sym = symbol_for(type);
  if (sym == nullptr || sym->kind != sk_class_or_struct_tag ||
      sym->variant.class_struct_union.type != type) return false;
  const auto *cssp = class_symbol_supp(sym);
  // Same supplement-adjacency proof as supported_concrete_class_proof_root:
  // never dereference a supplement the EDG initializer did not allocate
  // immediately after this symbol.
  if (cssp != reinterpret_cast<const a_class_symbol_supplement *>(
                  reinterpret_cast<const char *>(sym) + sizeof(a_symbol)))
    return false;
  a_symbol_ptr aop = cssp->assignment_operator;
  const bool is_list =
      aop != nullptr && symbol_is(aop, sk_overloaded_function);
  if (is_list) aop = aop->variant.overloaded_function.symbols;
  for (; aop != nullptr; aop = is_list ? aop->next : nullptr) {
    a_symbol_ptr fund = fundamental_symbol_of(aop);
    if (fund == nullptr) return false;
    if (symbol_is(fund, sk_function_template)) continue;
    if (symbol_is(aop, sk_projection) &&
        aop->variant.projection.fund_sym_is_nonreal_member) continue;
    if (!symbol_is(fund, sk_member_function)) return false;
    a_routine_ptr rp = fund->variant.routine.ptr;
    if (rp == nullptr || rp->type == nullptr) return false;
    if (rp->is_trivial_copy_function) continue;
    if (rp->is_deleted && !ms_version_is(<1927)) continue;
    if (rp->source_corresp.parent_scope == nullptr ||
        rp->source_corresp.parent_scope->variant.assoc_type == nullptr)
      return false;
  }
  return true;
}

static bool pod_predicates_safe(a_type_ptr root) {
  std::unordered_set<a_type_ptr> visited;
  std::vector<a_type_ptr> work;
  work.push_back(root);
  while (!work.empty()) {
    a_type_ptr tp = work.back();
    work.pop_back();
    if (tp == nullptr) continue;
    tp = skip_typerefs(skip_array_types(tp));
    if (tp == nullptr || !is_immediate_class_type(tp)) continue;
    if (!visited.insert(tp).second) continue;
    if (!supported_concrete_class_proof_root(tp)) return false;
    if (!pod_assignment_operators_safe(tp)) return false;
    // Mirror is_pod_class()'s field and direct-base recursion exactly.
    a_field_ptr fp = tp->variant.class_struct_union.field_list;
    fp = next_proper_initializable_field(fp);
    for (; fp != nullptr; fp = next_proper_initializable_field(fp->next)) {
      work.push_back(fp->type);
    }
    const auto *extra = tp->variant.class_struct_union.extra_info;
    if (extra != nullptr) {
      for (a_base_class_ptr bcp = extra->base_classes; bcp != nullptr;
           bcp = bcp->next) {
        if (bcp->direct) work.push_back(bcp->type);
      }
    }
  }
  return true;
}

static bool plain_cpp_record(a_type_ptr type) {
  // This calls EDG C++ semantic predicates (POD/trivial/destructor).
  // An ordinary C struct may have a tag but no valid C++ class supplement;
  // treating it as a C++ class crashes during a source-owned C snapshot.
  if (C_mode()) return false;
  if (!supported_concrete_class_proof_root(type)) return false;
  const auto *extra = type->variant.class_struct_union.extra_info;
  if (extra == nullptr || !symbol_in_live_region(extra) ||
      extra->assoc_scope == nullptr ||
      !symbol_in_live_region(extra->assoc_scope) ||
      extra->base_classes != nullptr ||
      extra->direct_base_classes != nullptr ||
      extra->has_field_initializer || extra->is_lambda_closure_class ||
      type->variant.class_struct_union.any_virtual_functions ||
      type->variant.class_struct_union.any_virtual_base_classes ||
      extra->assoc_scope->variables != nullptr) return false;
  a_symbol_ptr sym = symbol_for(type);
  const bool semantic_symbol_live =
      sym != nullptr && symbol_in_live_region(sym) &&
      sym->kind == sk_class_or_struct_tag &&
      sym->variant.class_struct_union.type == type;
  // The runtime routine list and source declaration list can both be
  // pruned by EDG. Use its authoritative *semantic* C++ class property:
  // a POD/trivial class cannot have a user-provided nontrivial constructor,
  // destructor or initializer. This survives constructor inlining.
  // A source member-list entry, when retained, can additionally reject
  // any explicit routine without relying on mutable field pointer identity.
  // When EDG freed the frontend-only tag symbol, prove the same narrow shape
  // from the live type supplement, member scope and fields instead.
  if (semantic_symbol_live) {
    if (!pod_predicates_safe(type) || !is_pod_class(type) ||
        !is_trivial_class(type) || type_has_nontrivial_destructor(type)) {
      return false;
    }
  } else {
    std::unordered_set<const void *> active;
    if (!live_plain_cpp_record(type, active)) return false;
  }
#if MAINTAIN_CLASS_MEMBER_LIST
  if (!edg_bridge::acyclic_next_list(extra->member_declarations)) return false;
  for (an_il_entity_list_entry_ptr entry = extra->member_declarations;
       entry != nullptr; entry = entry->next) {
    if (entry->entity.kind != iek_field &&
        entry->entity.kind != iek_routine) return false;
  }
#endif
  const auto routine_flags = live_class_routines.find(type);
  if (routine_flags != live_class_routines.end() &&
      !routine_flags->second.plain_allowed) return false;
  return true;
}

// C++2 P2.1a: separate *nontrivial* class-scope evidence. Do not
// relabel a user-defined constructor/destructor as POD or share P1's
// plain_cpp_record gate. This only certifies a narrow candidate for a
// later path-sensitive native lifetime verifier, NOT executable admission.
static bool bounded_cpp_scalar_lifetime(a_type_ptr type) {
  // Never infer C++ construction/destruction certificates in C mode.
  if (C_mode()) return false;
  // Candidate only: the downstream TypeId verifier still proves each
  // ctor/D1 body and global-startup/teardown operation. Restrict layout
  // to exactly one native word (I32 or I64), no aggregate/padding inference.
  if (!supported_concrete_class_proof_root(type) ||
      (type->size != 4 && type->size != 8) ||
      type->alignment != type->size) return false;
  const auto *extra = type->variant.class_struct_union.extra_info;
  if (extra == nullptr || !symbol_in_live_region(extra) ||
      extra->assoc_scope == nullptr ||
      !symbol_in_live_region(extra->assoc_scope) ||
      extra->base_classes != nullptr ||
      extra->direct_base_classes != nullptr ||
      extra->has_field_initializer || extra->is_lambda_closure_class ||
      type->variant.class_struct_union.any_virtual_functions ||
      type->variant.class_struct_union.any_virtual_base_classes ||
      extra->assoc_scope->variables != nullptr) return false;
  a_symbol_ptr sym = symbol_for(type);
  const bool semantic_symbol_live =
      sym != nullptr && symbol_in_live_region(sym) &&
      sym->kind == sk_class_or_struct_tag &&
      sym->variant.class_struct_union.type == type;
  const auto routine_flags = live_class_routines.find(type);
  const bool has_nontrivial_destructor = semantic_symbol_live ?
      type_has_nontrivial_destructor(type) != FALSE :
      (routine_flags != live_class_routines.end() &&
       routine_flags->second.has_nontrivial_destructor);
  if (!has_nontrivial_destructor) return false;
  // One ordinary native 32/64-bit integer at byte offset zero; no
  // bitfields, subobjects or hidden object layout can be inferred from it.
  a_field_ptr field = type->variant.class_struct_union.field_list;
  if (field == nullptr || !symbol_in_live_region(field) ||
      field->next != nullptr ||
      field->type == nullptr || !symbol_in_live_region(field->type) ||
      field->type->kind != tk_integer ||
      field->type->size != type->size ||
      field->type->alignment != type->alignment ||
      field->offset != 0 || field->offset_bit_remainder != 0 ||
      field->is_bit_field) return false;
#if MAINTAIN_CLASS_MEMBER_LIST
  if (!edg_bridge::acyclic_next_list(extra->member_declarations)) return false;
  for (an_il_entity_list_entry_ptr entry = extra->member_declarations;
       entry != nullptr; entry = entry->next) {
    if (entry->entity.kind != iek_field &&
        entry->entity.kind != iek_routine) return false;
  }
#endif
  // EDG may prune the class routine list before this type is serialized:
  // an empty list is NOT evidence that the user constructor/destructor
  // or any other special members are absent. The native TypeId caller
  // must independently verify exact routine ownership, special_kind,
  // ABI and executable call/cleanup paths from retained IL metadata.
  // Thus this event is only a structural *candidate*, never authority
  // to emit a nontrivial object by itself.
  return true;
}

// Assign dense IDs during compilation; never export EDG type addresses.
static a_type_ptr native_related_type(a_type_ptr type,unsigned &relation)
{
  a_type_ptr related = nullptr;
  relation = 0;
  if (type->kind == tk_pointer) {
    related = type->variant.pointer.type;
    relation = 1;
  } else if (type->kind == tk_array) {
    related = type->variant.array.element_type;
    relation = 2;
  } else if (type->kind == tk_routine) {
    related = type->variant.routine.return_type;
    relation = 3;
  } else if (type->kind == tk_typeref) {
    related = type->variant.typeref.type;
    relation = 4; // Underlying typedef / qualified type.
#if GNU_EXTENSIONS_ALLOWED && GNU_VECTOR_TYPES_ALLOWED
  } else if (type->kind == tk_vector) {
    related = type->variant.vector.element_type;
    relation = 5; // GNU vector element type.
#endif
  }
  return related;
}

static bool emit_type_prefix(a_type_ptr type,uint32_t id)
{
  // Event 63 is an immutable EDG class-scope proof. A bare C record has
  // no C++ class ABI; event 64 separately identifies the language.
  // In C++ mode a missing or false proof must fail closed even if a
  // constructor was optimized into ordinary scalar stores.
  if (type->kind == tk_class || type->kind == tk_struct) {
    // 0: nontrivial/unsupported class; 1: EDG-certified POD/trivial class;
    // 2: tagless, no-supplement structural *storage only* (NOT a POD claim).
    // C has native aggregate layouts, not C++ POD/constructor semantics.
    // Skip the C++ predicates at the call site as well as inside their
    // implementations; still emit explicit zero certificates so the wire
    // snapshot preserves complete and countable record metadata.
    pending_class_proofs.push_back({id, type});
  }
  // Native EDG object layout, never reconstructed from field order.
  // An alignment of zero is not a usable layout.
  if (!type->incomplete && type->size > 0 && type->alignment > 0) {
    emit_record(49, {num(id), num(type->size), num(type->alignment)});
  }
  if (type->kind == tk_class || type->kind == tk_struct || type->kind == tk_union) {
    // Native count proof is independent of event 10 and events 19/24/69.
    // A lost last field or base must not appear as a shorter valid layout.
    // Diagnostic-only provenance for C++5 nested aggregate rejection.
    // Source authority is the EDG type; this is not an admission rule.
    // Limit both scope and emitted fields, independently of user names.
    if (std::getenv("EDGCPP_DIAG_SOURCE_LOCALS") != nullptr &&
        !C_mode() && type->size >= 128 && type->size <= 256 &&
        (type->kind == tk_class || type->kind == tk_struct)) {
      a_symbol_ptr tag=symbol_for(type);
      const auto *extra=type->variant.class_struct_union.extra_info;
      unsigned nfields=0;
      for (a_field_ptr fld=type->variant.class_struct_union.field_list;
           fld!=nullptr && nfields<16; fld=fld->next,++nfields) {
        std::fprintf(stderr,
          "EDG_CXX5_NESTED_STORAGE type_id=%u bytes=%lu align=%lu "
          "tag_present=%u tag_kind=%u template_class=%u originally_unnamed=%u "
          "extra=%u supp_scope=%u supp_routines=%u supp_variables=%u "
          "supp_bases=%u supp_template=%u supp_field_init=%u "
          "nonreal=%u virtual=%u flexible=%u lambda=%u generated=%u "
          "subobject_type=%u subobject_partner_present=%u subobject_partner_self=%u nonfield_member=%u "
          "plain=%u structural_only=%u field_pos=%u field_kind=%u "
          "field_bytes=%lu field_align=%lu offset=%lu bitfield=%u\n",
          id,static_cast<unsigned long>(type->size),
          static_cast<unsigned long>(type->alignment),
          tag!=nullptr ? 1u : 0u,
          tag!=nullptr ? static_cast<unsigned>(tag->kind) : 0u,
          type->variant.class_struct_union.is_template_class ? 1u : 0u,
          type->variant.class_struct_union.originally_unnamed ? 1u : 0u,
          extra!=nullptr ? 1u : 0u,
          extra!=nullptr && extra->assoc_scope!=nullptr ? 1u : 0u,
          extra!=nullptr && extra->assoc_scope!=nullptr &&
              extra->assoc_scope->routines!=nullptr ? 1u : 0u,
          extra!=nullptr && extra->assoc_scope!=nullptr &&
              extra->assoc_scope->variables!=nullptr ? 1u : 0u,
          extra!=nullptr && (extra->base_classes!=nullptr ||
              extra->direct_base_classes!=nullptr) ? 1u : 0u,
          extra!=nullptr && (extra->assoc_template!=nullptr ||
              extra->template_arg_list!=nullptr) ? 1u : 0u,
          extra!=nullptr && extra->has_field_initializer ? 1u : 0u,
          type->variant.class_struct_union.is_nonreal_class ? 1u : 0u,
          (type->variant.class_struct_union.any_virtual_functions ||
           type->variant.class_struct_union.any_virtual_base_classes ||
           type->variant.class_struct_union.any_virtual_functions_including_in_base_classes) ? 1u : 0u,
          type->variant.class_struct_union.contains_flexible_array_member ? 1u : 0u,
          extra!=nullptr && extra->is_lambda_closure_class ? 1u : 0u,
#if DO_IL_LOWERING
          extra!=nullptr && extra->compiler_generated ? 1u : 0u,
          extra!=nullptr && extra->has_subobject_type ? 1u : 0u,
          extra!=nullptr && extra->subobject_partner!=nullptr ? 1u : 0u,
          extra!=nullptr && extra->subobject_partner==type ? 1u : 0u,
#else
          0u,0u,0u,0u,
#endif
          // Member declarations may be retained even when the executable
          // member-function list is empty; do not infer absent methods.
#if MAINTAIN_CLASS_MEMBER_LIST
          extra!=nullptr && extra->member_declarations!=nullptr &&
            extra->member_declarations->entity.kind!=iek_field ? 1u : 0u,
#else
          0u,
#endif
          plain_cpp_record(type) ? 1u : 0u,
          tagless_cpp_storage_only(type) ? 1u : 0u,
          nfields,
          fld->type!=nullptr ? static_cast<unsigned>(fld->type->kind) : 0u,
          fld->type!=nullptr ? static_cast<unsigned long>(fld->type->size) : 0ul,
          fld->type!=nullptr ? static_cast<unsigned long>(fld->type->alignment) : 0ul,
          static_cast<unsigned long>(fld->offset),
          fld->is_bit_field ? 1u : 0u);
      }
    }
    std::size_t field_count = 0;
    if (!native_next_count(type->variant.class_struct_union.field_list,field_count)) return false;
    std::size_t direct_base_count = 0;
    if (!C_mode() && (type->kind == tk_class || type->kind == tk_struct) &&
        type->variant.class_struct_union.extra_info != nullptr) {
      if (!native_list_count(type->variant.class_struct_union.extra_info->direct_base_classes,
          [](a_base_class_ptr base){return base->next_direct;},direct_base_count)) return false;
    }
    emit_record(RECORD_NATIVE_RECORD_SHAPE,
                {num(id), num(field_count), num(direct_base_count)});
  }
  return true;
}

static void emit_type_field(uint32_t id,a_field_ptr field,unsigned index,uint32_t field_type)
{
      const char *field_name = source_name(field->source_corresp);
      std::string field_text = field_name == nullptr ? "" : field_name;
      // Preserve the field's native identity. Matching by name or
      // declaration position alone is ambiguous for anonymous members.
      const uint32_t field_symbol = emit_symbol(field, 3, field_text);
      emit_record(10, {num(id), num(index), num(field_type), txt(field_text),
                       num(field->offset), num(field->offset_bit_remainder),
                       num(field->is_bit_field ? field->bit_size : 0),
                       num(field_symbol)});
}

static void emit_type_base(a_type_ptr type,uint32_t id,a_base_class_ptr base,
                           unsigned position,uint32_t base_id)
{
      if (base_id != 0) {
        emit_record(19, {num(id), num(position), num(base_id),
                         num(base->is_virtual ? 1 : 0)});
        // EDG's target object layout owns this byte offset. Do NOT
        // interpret an unset offset as the valid offset zero, and never
        // use a static byte adjustment for a virtual base.
        bool offset_proven = !base->is_virtual && !type->incomplete;
#if IA64_ABI
        offset_proven = offset_proven && base->offset_is_set;
#else
        // The classic ABI lacks EDG's explicit offset_is_set proof.
        offset_proven = false;
#endif
        emit_record(69, {num(id), num(position),
                         offset_proven ? num(base->offset) : absent()});
        // For virtual bases there may be several derivation paths.
        // Choose the direct derivation when reporting the access written
        // on this base specifier, not an indirect access path.
        a_base_class_derivation_ptr direct_path = base->derivation;
        while (direct_path != nullptr && !direct_path->direct) {
          direct_path = direct_path->next;
        }
        emit_record(24, {num(id), num(position),
                         direct_path != nullptr ?
                             num(static_cast<unsigned>(direct_path->access)) : absent(),
                         num(base->is_pack_expansion ? 1 : 0)});

      }
}

static bool emit_type_routine_prefix(a_type_ptr type,uint32_t id)
{
  // Event 71 independently certifies the actual EDG parameter-list length.
  // Do not derive this from the event 8 records: a missing final event 8
  // would otherwise silently shorten a routine's native call signature.
  if (type->kind == tk_routine) {
    const auto *info = type->variant.routine.extra_info;
    uint32_t native_parameter_count = 0;
    if (info != nullptr) {
      if (!native_next_count(info->param_type_list,native_parameter_count)) return false;
    }
    emit_record(RECORD_ROUTINE_SUPPLEMENT,
                {num(id), num(info != nullptr ? 1 : 0),
                 num(native_parameter_count)});
  }
  // Preserve the calling interface shape, including variadic functions.
  if (type->kind == tk_routine && type->variant.routine.extra_info != nullptr) {
    const auto *info = type->variant.routine.extra_info;
    emit_record(12, {num(id), num(info->prototyped ? 1 : 0),
                     num(info->has_ellipsis ? 1 : 0)});
  }
  return true;
}

static void emit_type_suffix(a_type_ptr type,uint32_t id,unsigned relation,uint32_t child)
{
  if (child==0) relation=0;
  emit_record(7, {num(id), num(static_cast<unsigned>(type->kind)),
                  num(relation), num(child)});
  // This reference backend only promises the signed i64 SysV C ABI.
  // Do not guess from EDG enum numbers, typenames or argument expressions.
  // Typerefs are resolved by Rust through the type graph.
  if (type->kind == tk_integer && !type->incomplete && type->size == 8 &&
      !type->variant.integer.enum_type) {
    const auto integer_kind = type->variant.integer.int_kind;
    bool signed_64 = integer_kind == ik_long;
#if LONG_LONG_ALLOWED
    signed_64 = signed_64 || integer_kind == ik_long_long;
#endif
    if (signed_64) emit_record(43, {num(id)});
  }
  // Capture scalar C/C++ ABI width/sign from EDG, rather than assuming
  // host integer layout or manually copying EDG private discriminants.
  // Complete enums expose EDG's final underlying integer kind and size;
  // bit-precise and unsupported extended integer sizes remain excluded.
  if (type->kind == tk_integer && !type->incomplete &&
      (type->size == 1 || type->size == 2 ||
       type->size == 4 || type->size == 8) &&
      type->variant.integer.int_kind != ik_bit_precise &&
      type->variant.integer.int_kind != ik_unsigned_bit_precise) {
    const auto kind = type->variant.integer.int_kind;
    if (kind < ik_last) {
      emit_record(46, {num(id), num(type->size * 8),
                       num(type->variant.integer.bool_type ? 0 :
                           int_kind_is_signed[kind] ? 1 : 0),
                       num(type->variant.integer.bool_type ? 1 : 0)});
    }
  }
  // M14: export *only* the two standard binary FP source types. Width is
  // confirmed by EDG's native target layout and the exact float_kind,
  // never inferred from the spelling of an unrelated extended FP type.
  if (type->kind == tk_float && !type->incomplete &&
      ((type->variant.float_kind == fk_float && type->size == 4) ||
       (type->variant.float_kind == fk_double && type->size == 8))) {
    emit_record(57, {num(id), num(type->size * 8)});
  }
  // Preserve the native extended floating kind independently from object
  // size so SysV x86-64 long double is never confused with __float128.
  if (type->kind == tk_float && !type->incomplete) {
    unsigned extended_kind = 0;
    if (type->variant.float_kind == fk_long_double) extended_kind = 1;
    else if (type->variant.float_kind == fk_float80) extended_kind = 2;
    else if (type->variant.float_kind == fk_float128 ||
             type->variant.float_kind == fk_std_float128) extended_kind = 3;
    if (extended_kind != 0)
      emit_record(RECORD_NATIVE_EXTENDED_FLOAT_TYPE,
                  {num(id), num(extended_kind)});
  }
  // Certify whether native records 43/46/57 must be present. These EDG
  // predicates are independently evaluated from source type properties;
  // never infer presence from the records that reached the Rust callback.
  bool native_signed_i64 = false;
  if (type->kind == tk_integer && !type->incomplete && type->size == 8 &&
      !type->variant.integer.enum_type) {
    const auto kind = type->variant.integer.int_kind;
    native_signed_i64 = kind == ik_long;
#if LONG_LONG_ALLOWED
    native_signed_i64 = native_signed_i64 || kind == ik_long_long;
#endif
  }
  bool native_integer_abi = false;
  if (type->kind == tk_integer && !type->incomplete &&
      (type->size == 1 || type->size == 2 ||
       type->size == 4 || type->size == 8) &&
      type->variant.integer.int_kind != ik_bit_precise &&
      type->variant.integer.int_kind != ik_unsigned_bit_precise) {
    native_integer_abi = type->variant.integer.int_kind < ik_last;
  }
  const bool native_float_abi =
      type->kind == tk_float && !type->incomplete &&
      ((type->variant.float_kind == fk_float && type->size == 4) ||
       (type->variant.float_kind == fk_double && type->size == 8));
  emit_record(RECORD_NATIVE_SCALAR_METADATA_PROOF,
              {num(id), num((native_integer_abi ? 1 : 0) |
                            (native_float_abi ? 2 : 0) |
                            (native_signed_i64 ? 4 : 0))});
  // Type qualifiers and reference distinctions are native EDG properties,
  // rather than inferred from the printed type name.
  if (type->kind == tk_pointer || type->kind == tk_typeref) {
    unsigned flags = 0;
    if (type->kind == tk_pointer) {
      if (type->variant.pointer.is_reference) flags |= 1;
      if (type->variant.pointer.is_rvalue_reference) flags |= 2;
    }
    emit_record(11, {num(id), num(flags),
                     type->kind == tk_typeref ?
                       num(static_cast<unsigned>(type->variant.typeref.qualifiers)) :
                       absent()});
  }
  if (type->kind == tk_array &&
      !type->variant.array.is_variable_size_array &&
      !type->variant.array.is_template_dependent_size_array &&
      !type->incomplete) {
    emit_record(9, {num(id), num(type->variant.array.variant.number_of_elements)});
  }
  // Independently certify whether event 49 and event 9 MUST be present.
  // Absence otherwise looks like an incomplete type or variable array.
  // Use the EDG source state, never the number of wire records emitted.
  const bool native_has_layout =
      !type->incomplete && type->size > 0 && type->alignment > 0;
  const bool native_has_fixed_array_bound =
      type->kind == tk_array && !type->incomplete &&
      !type->variant.array.is_variable_size_array &&
      !type->variant.array.is_template_dependent_size_array;
  emit_record(RECORD_NATIVE_TYPE_LAYOUT_PROOF,
              {num(id), num(native_has_layout ? 1 : 0),
               num(native_has_fixed_array_bound ? 1 : 0)});
}

// Assign dense IDs on first discovery, before any outgoing edge. An
// existing ID can name a recursive or forward type; finish its records
// exactly once. The explicit continuation preserves the previous DFS
// order of type IDs, field symbols and record emission.
static uint32_t emit_type(a_type_ptr root,unsigned /*depth*/)
{
  if (root==nullptr || current_callback==nullptr) return 0;
  const auto existing=type_ids.find(root);
  if (existing!=type_ids.end()) return existing->second;
  enum class phase {related,prefix,field,field_done,base,base_done,
                    routine_prefix,parameter,parameter_done,finish};
  struct frame {
    a_type_ptr type;
    uint32_t id;
    phase step;
    a_type_ptr related;
    unsigned relation;
    a_field_ptr field;
    a_base_class_ptr base;
    a_param_type_ptr parameter;
    unsigned index;
  };
  std::vector<frame> stack;
  auto discover = [&](a_type_ptr next) {
    if (next==nullptr || type_ids.find(next)!=type_ids.end()) return true;
    if (!symbol_in_live_region(next)) return true;
    if (type_ids.size()>=std::numeric_limits<uint32_t>::max()) {
      report_incomplete_snapshot();return false;
    }
    const auto id=static_cast<uint32_t>(type_ids.size()+1);
    type_ids.emplace(next,id);
    live_type_by_id.emplace(id, next);
    unsigned relation=0;
    auto related=native_related_type(next,relation);
    stack.push_back({next,id,phase::related,related,relation,
                     nullptr,nullptr,nullptr,0});
    return true;
  };
  auto known = [](a_type_ptr target)->uint32_t {
    const auto it=type_ids.find(target);
    return it==type_ids.end()?0:it->second;
  };
  if (!discover(root)) return 0;
  const auto root_id=known(root);
  while (!stack.empty()) {
    auto &work=stack.back();
    const auto type=work.type;
    const auto id=work.id;
    switch (work.step) {
    case phase::related:
      work.step=phase::prefix;
      if (!discover(work.related)) return 0;
      break;
    case phase::prefix:
      if (!emit_type_prefix(type,id)) return 0;
      if (type->kind==tk_class || type->kind==tk_struct || type->kind==tk_union)
        work.field=type->variant.class_struct_union.field_list;
      work.step=phase::field;
      break;
    case phase::field:
      if (work.field==nullptr) {
        work.index=0;
        if (!C_mode() && (type->kind==tk_class || type->kind==tk_struct) &&
            type->variant.class_struct_union.extra_info!=nullptr)
          work.base=type->variant.class_struct_union.extra_info->direct_base_classes;
        work.step=phase::base;
      } else {
        work.step=phase::field_done;
        if (!discover(work.field->type)) return 0;
      }
      break;
    case phase::field_done:
      emit_type_field(id,work.field,work.index,known(work.field->type));
      work.field=work.field->next;
      ++work.index;
      work.step=phase::field;
      break;
    case phase::base:
      if (work.base==nullptr) {
        work.step=phase::routine_prefix;
      } else {
        work.step=phase::base_done;
        if (!discover(work.base->type)) return 0;
      }
      break;
    case phase::base_done:
      emit_type_base(type,id,work.base,work.index,known(work.base->type));
      work.base=work.base->next_direct;
      ++work.index;
      work.step=phase::base;
      break;
    case phase::routine_prefix:
      if (!emit_type_routine_prefix(type,id)) return 0;
      work.index=0;
      if (type->kind==tk_routine && type->variant.routine.extra_info!=nullptr)
        work.parameter=type->variant.routine.extra_info->param_type_list;
      work.step=phase::parameter;
      break;
    case phase::parameter:
      if (work.parameter==nullptr) {
        work.step=phase::finish;
      } else {
        work.step=phase::parameter_done;
        if (!discover(work.parameter->type)) return 0;
      }
      break;
    case phase::parameter_done:
      emit_record(8,{num(id),num(work.index),num(known(work.parameter->type))});
      work.parameter=work.parameter->next;
      ++work.index;
      work.step=phase::parameter;
      break;
    case phase::finish:
      emit_type_suffix(type,id,work.relation,known(work.related));
      stack.pop_back();
      break;
    }
  }
  return root_id;
}

// Keep function-body and dynamic-initializer traversal in sync. EDG operation
// operands are linked lists; wrapper expressions own a single child.
// Other variants remain deliberately opaque until their native layout is verified.
struct expression_children {
  an_expr_node_ptr first;
  bool linked_list;
};

// Dynamic initialization has its own native union. Only the expression
// and argument-list arms can be represented by the shared expression
// tree; constant aggregate and destruction ownership are separate facts.
static expression_children dynamic_init_expression_children(a_dynamic_init_ptr init)
{
  if (init == nullptr) return {nullptr, false};
  switch (init->kind) {
    case dik_expression:
    case dik_class_result_via_ctor:
      return {init->variant.expression, false};
    case dik_constructor:
      return {init->variant.constructor.args, true};
    case dik_bitwise_copy:
      return {init->variant.bitwise_copy.source, false};
    default:
      return {nullptr, false};
  }
}

// Export native constant structure, not an executable byte image. A repeat
// retains one child and its native count, even for runtime-sized arrays.
// Dynamic and unsupported leaves are explicit and carry no invented value.
// Only file-region entries are indexed here. Routine-local IL can be
// recycled and must never share these maps. Opaque IDs preserve identity,
// not a proof that a lifetime is executable or globally ordered.
thread_local std::unordered_map<const void *,uint32_t> file_init_ids;
thread_local std::unordered_map<const void *,uint32_t> file_lifetime_ids;
static uint32_t file_identity(std::unordered_map<const void *,uint32_t> &ids,const void *ptr) {
  if (ptr==nullptr) return 0;
  auto found=ids.find(ptr);
  if (found!=ids.end()) return found->second;
  if (ids.size()>=std::numeric_limits<uint32_t>::max()) {
    report_incomplete_snapshot();return 0;
  }
  return ids.emplace(ptr,static_cast<uint32_t>(ids.size()+1)).first->second;
}
static void emit_file_init_identity(a_dynamic_init_ptr d,unsigned context,
    uint32_t owner,const std::string &scope,uint32_t position,const std::string &path)
{
  if (d==nullptr) {report_incomplete_snapshot();return;}
  uint32_t variable=0,destructor=0;
  if (d->variable!=nullptr) {
    auto v=d->variable;
    const char *raw=source_name(v->source_corresp);
    variable=emit_symbol(v,2,raw?declaration_name(v->source_corresp,false):"<EDG-global-init-variable>");
  }
  if (d->destructor!=nullptr) {
    auto r=d->destructor;
    const char *raw=source_name(r->source_corresp);
    destructor=emit_symbol(r,1,raw?declaration_name(r->source_corresp,true,true):"<EDG-global-init-destructor>");
  }
  auto lifetime=file_identity(file_lifetime_ids,d->lifetime);
  auto expression=file_identity(file_lifetime_ids,d->init_expr_lifetime);
  emit_record(RECORD_NATIVE_FILE_INIT_IDENTITY,
      {num(context),owner?num(owner):absent(),scope.empty()?absent():txt(scope),
       num(position),path.empty()?absent():txt(path),
       num(file_identity(file_init_ids,d)),num(static_cast<unsigned>(d->kind)),
       variable?num(variable):absent(),destructor?num(destructor):absent(),
       lifetime?num(lifetime):absent(),expression?num(expression):absent()});
}

static uint32_t native_dynamic_init_id(a_dynamic_init_ptr d);
static void emit_dynamic_init_identity(a_dynamic_init_ptr d,uint32_t context,
    uint32_t position,const std::string &path,uint32_t destruction_region=0);
struct constant_tree_owner {
  uint32_t symbol, position, context;
  std::string statement, expression;
  std::string function;
};
static void emit_initializer_exec_roots(a_dynamic_init_ptr init,
    const constant_tree_owner &owner,const std::string &nested);
// Constant aggregates own a linked list; repeats and dynamic wrappers own
// a single child. Use the same occurrence walker as expressions, without
// interpreting a repeat count as an expanded number of child nodes.
struct constant_children {
  a_constant_ptr first;
  bool linked_list;
};
static constant_children constant_children_of(a_constant_ptr c)
{
  if (c->kind==ck_aggregate) return {c->variant.aggregate.first_constant,true};
  if (c->kind==ck_init_repeat) return {c->variant.init_repeat.constant,false};
  if (c->kind==ck_dynamic_init) {
    const auto d=c->variant.dynamic_init.ptr;
    if (d!=nullptr && (d->kind==dik_constant ||
        d->kind==dik_nonconstant_aggregate || d->kind==dik_lambda))
      return {d->variant.constant.ptr,false};
  }
  return {nullptr,false};
}

// Preserve native integer signedness and all representable 64-bit payload bits.
static edgcpp_field native_integer_payload(a_constant_ptr c)
{
  if (c == nullptr || c->kind != ck_integer) return absent();
  a_boolean overflow = FALSE;
  if (int_constant_is_signed(c)) {
    const auto value = value_of_integer_constant(c, &overflow);
    if (!overflow && sizeof(value) <= sizeof(int64_t))
      return signed_num(static_cast<int64_t>(value));
  } else {
    const auto value = unsigned_value_of_integer_constant(c, &overflow);
    if (!overflow && sizeof(value) <= sizeof(uint64_t))
      return num(static_cast<uint64_t>(value));
  }
  return absent();
}

static edgcpp_field expression_integer_payload(an_expr_node_ptr node)
{
  return node->kind == enk_constant
      ? native_integer_payload(node->variant.constant.ptr) : absent();
}

static bool initializer_address_leaf(a_constant_ptr c,uint32_t &symbol,
    int64_t &offset,bool &routine);
static a_type_ptr object_initializer_type(a_type_ptr type);
static bool standard_float_image(a_constant_ptr c, a_type_ptr ty,
                                 uint32_t &width, uint64_t &bits);
static bool emit_initializer_constant_node(a_constant_ptr c,
    const constant_tree_owner &owner,const std::string &path,const std::string &parent)
{
  if (c->kind==ck_address && owner.context==1 &&
      !owner.function.empty() && !owner.statement.empty()) {
    uint32_t symbol=0;
    int64_t offset=0;
    bool routine=false;
    if (initializer_address_leaf(c,symbol,offset,routine)) {
      const std::string key="aggregate:"+path;
      if (routine)
        emit_record(55,{txt(owner.function),txt(owner.statement),txt(key),num(symbol)});
      else
        emit_record(48,{txt(owner.function),txt(owner.statement),txt(key),
                        num(symbol),signed_num(offset)});
    }
  }
  uint32_t family=0, flags=0;
  edgcpp_field payload=absent();
  std::size_t child_count=0;
  if (c->kind == ck_aggregate) {
    family=1;
    flags=(c->explicit_braces_on_aggregate ? 1u : 0u) |
          (c->variant.aggregate.has_dynamic_init_component ? 2u : 0u);
    if (!native_next_count(c->variant.aggregate.first_constant,child_count)) return false;
    a_constant_ptr last=nullptr;
    for (auto child=c->variant.aggregate.first_constant;child!=nullptr;
         child=child->next) last=child;
    if (last!=c->variant.aggregate.last_constant) return false;
  } else if (c->kind == ck_init_repeat) {
    family=2;
    payload=num(c->variant.init_repeat.count);
    flags=c->variant.init_repeat.multidimensional_aggr_tail_not_repeated ? 1u : 0u;
    if (c->variant.init_repeat.constant==nullptr) return false;
    child_count=1;
  } else if (c->kind == ck_designator) {
    family=3;
    flags=(c->variant.designator.is_generic ? 1u : 0u) |
          (c->variant.designator.is_field_designator ? 2u : 0u);
    if (!c->variant.designator.is_generic) {
      if (c->variant.designator.is_field_designator) {
        auto field=c->variant.designator.variant.field;
        if (field != nullptr) {
          const char *raw=source_name(field->source_corresp);
          payload=num(emit_symbol(field,3,raw==nullptr ? "" : raw));
        } else return false;
      } else payload=num(c->variant.designator.variant.array_element);
    }
  } else if (c->kind == ck_integer) {
    family=4;
    payload = native_integer_payload(c);
  } else if (c->kind == ck_float) {
    // Exact standard binary32/binary64 leaf image. Only leaves for which
    // the bridge owns the host IEEE bytes are emitted; extended kinds stay
    // flagged so the backend rejects them before any ELF emission.
    family=6;
    uint32_t width=0;
    uint64_t bits=0;
    if (standard_float_image(c,object_initializer_type(c->type),width,bits))
      payload=num(bits);
    else
      flags=1;
  } else if (c->kind == ck_dynamic_init) {
    family=5;
    const auto d=c->variant.dynamic_init.ptr;
    if (d != nullptr) {
      payload=num(static_cast<unsigned>(d->kind));
      emit_initializer_exec_roots(d,owner,path);
      // Preserve nested constant roots without treating a dynamic leaf as
      // a byte image. Count the executable roots independently.
      const auto expressions=dynamic_init_expression_children(d);
      std::unordered_set<an_expr_node_ptr> seen;
      for (auto e=expressions.first;e!=nullptr;e=expressions.linked_list ? e->next : nullptr) {
        if (flags==std::numeric_limits<uint32_t>::max() || !seen.insert(e).second) {
          return false;
        }
        ++flags;
      }
      if ((d->kind==dik_constant || d->kind==dik_nonconstant_aggregate ||
           d->kind==dik_lambda) && d->variant.constant.ptr!=nullptr)
        child_count=1;
      if (owner.context==2 || owner.context==5)
        emit_file_init_identity(d,owner.context==2?3:4,owner.symbol,"",0,
            owner.expression.empty()?path:owner.expression+":"+path);
      else
        emit_dynamic_init_identity(d,7,0,
            std::to_string(owner.context)+":"+std::to_string(owner.position)+":"+
            owner.statement+":"+owner.expression+":"+path);
    } else return false;
  }
  const uint32_t type=emit_type(c->type,0);
  emit_record(RECORD_NATIVE_CTOR_CONSTANT_NODE,
      {num(owner.symbol),num(owner.position),txt(path),
       parent.empty() ? absent() : txt(parent),
       num(static_cast<unsigned>(c->kind)),type ? num(type) : absent(),
       num(family),num(child_count),payload,num(flags),num(owner.context),
       owner.statement.empty() ? absent() : txt(owner.statement),
       owner.expression.empty() ? absent() : txt(owner.expression)});
  return true;
}

// One independent root-presence witness for every original owner.
static void emit_initializer_constant_root(a_dynamic_init_ptr init,
    const constant_tree_owner &owner)
{
  emit_initializer_exec_roots(init,owner,"");
  a_constant_ptr root=nullptr;
  if (init != nullptr &&
      (init->kind==dik_constant || init->kind==dik_nonconstant_aggregate ||
       init->kind==dik_lambda)) root=init->variant.constant.ptr;
  emit_record(RECORD_NATIVE_CTOR_CONSTANT_ROOT,
      {num(owner.symbol),num(owner.position),num(root!=nullptr),num(owner.context),
       owner.statement.empty() ? absent() : txt(owner.statement),
       owner.expression.empty() ? absent() : txt(owner.expression)});
  if (root!=nullptr) {
    if (!edg_bridge::walk_expression_tree(root,"0","",
        constant_children_of,[](a_constant_ptr n) {return n->next;},
        [&](a_constant_ptr n,const std::string &p,const std::string &parent) {
          return emit_initializer_constant_node(n,owner,p,parent);
        })) report_incomplete_snapshot();
  }
}

static expression_children children_of(an_expr_node_ptr node)
{
  if (node == nullptr) return {nullptr, false};
  if (node->kind == enk_operation)
    return {node->variant.operation.operands, true};
  if (node->kind == enk_temp_init || node->kind == enk_lambda)
    return dynamic_init_expression_children(node->variant.init.dynamic_init);
  if (node->kind == enk_initializer)
    return dynamic_init_expression_children(node->variant.initializer.dyn_init);
  // EDG il_def.h: these variants directly own linked expression lists.
  // Function calls and constructor invocations are enk_operation nodes,
  // already handled by the branch above.
  if (node->kind == enk_braced_init_list)
    return {node->variant.braced_init_list, true};
  if (node->kind == enk_typeid)
    return {node->variant.typeid_info.type_with_opt_expr, true};
  if (node->kind == enk_c11_generic)
    return {node->variant.c11_generic.operands, true};
  // Match traverse_expr in upstream il_walk.c: builtin operations own
  // their own operand chain, not variant.operation.operands. Preserve
  // these edges in every snapshot context, even when the consumer does
  // not yet implement the builtin's execution semantics.
  if (node->kind == enk_builtin_operation)
    return {node->variant.builtin_operation.operands, true};
#if BUILTIN_FUNCTIONS_ENABLED
  if (node->kind == enk_builtin_choose_expr)
    return {node->variant.builtin_choose_expr.operands, true};
#endif
  if (node->kind == enk_fold)
    return {node->variant.fold.operands, true};
  if (node->kind == enk_object_lifetime)
    return {node->variant.object_lifetime.expr, false};
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
  // EDG's retained internal-try owns exactly two *linked* branches:
  // original normal expression followed by exceptional cleanup. Omitting
  // this native edge would silently discard unwind effects in the snapshot.
  if (node->kind == enk_lowered_eh_construct &&
      node->variant.lowered_eh.kind == leck_internal_try)
    return {node->variant.lowered_eh.variant.try_and_catch_expr, true};
#endif
  // EDG il_walk.c traverses a throw supplement's lowered expr (or, before
  // lowering, its dynamic initialization) as the thrown operand subtree.
  // The leck_thrown_object_address destination nodes live inside it, so
  // omitting this edge would drop the whole operand from the snapshot.
  if (node->kind == enk_throw && node->variant.throw_info != nullptr) {
    const auto tsp = node->variant.throw_info;
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
    if (tsp->expr != nullptr) return {tsp->expr, false};
#endif
    return dynamic_init_expression_children(tsp->dynamic_init);
  }

  if ((node->kind == enk_sizeof || node->kind == enk_alignof ||
       node->kind == enk_datasizeof) && !node->variant.sizeof_info.is_type)
    return {node->variant.sizeof_info.variant.expr, false};
  return {nullptr, false};
}

static uint32_t emit_variable_type(a_variable_ptr var);
static uint32_t emit_routine_type(a_routine_ptr routine);

// Independent supplemental graph. Each list has a count witness and
// each item has a dense ordinal path. No invented routine or source statement.
struct supplemental_block_owner {
  constant_tree_owner owner;
  std::string nested, expression_path;
  bool from_exec;
};
struct supplemental_block_walk {
  const supplemental_block_owner &key;
  std::unordered_set<const void *> active;
  bool failed=false;

  // Store paths as parent/ordinal pairs. The full strings are materialized
  // only while emitting a record, not retained in every pending task.
  static constexpr size_t no_path=edg_bridge::ordinal_path_arena::none;
  edg_bridge::ordinal_path_arena paths;
  enum class task_kind {expr_list,stmt_list,expr_item,stmt_item,
                        leave_expr,leave_stmt,declarations,initializer};
  struct task {
    task_kind kind;
    a_statement_ptr st;
    an_expr_node_ptr e;
    a_dynamic_init_ptr init;
    size_t path_id;
    size_t index;
    bool linked;
    std::string edge;
  };
  std::vector<task> pending;
  explicit supplemental_block_walk(const supplemental_block_owner &owner):key(owner) {}
  void fail() {
    if (!failed) report_incomplete_snapshot();
    failed=true;
  }
  bool enter(const void *ptr) {
    if (ptr==nullptr ||
        !active.insert(ptr).second) {fail();return false;}
    return true;
  }
  size_t child(size_t parent_id,size_t ordinal) {
    if (failed) return no_path;
    const auto id=paths.child(parent_id,ordinal);
    if (id==no_path) fail();
    return id;
  }
  std::string path_text(size_t id) const {return paths.text(id);}
  void push(task next) {
    if (failed) return;
    pending.push_back(std::move(next));
  }
  void queue_expr(an_expr_node_ptr first,bool linked,size_t id,const std::string &edge) {
    push({task_kind::expr_list,nullptr,first,nullptr,id,0,linked,edge});
  }
  void queue_stmt(a_statement_ptr first,bool single,size_t id,const std::string &edge) {
    push({task_kind::stmt_list,first,nullptr,nullptr,id,0,!single,edge});
  }
  void node(const std::string &path,const std::string &parent,
      const std::string &edge,unsigned category,unsigned kind,
      unsigned count,uint32_t type=0,uint32_t symbol=0,
      edgcpp_field op=absent(),edgcpp_field payload=absent(),unsigned flags=0) {
    const auto &o=key.owner;
    emit_record(RECORD_NATIVE_SUPPLEMENTAL_BLOCK_NODE,
      {num(o.symbol),num(o.position),num(o.context),
       o.statement.empty()?absent():txt(o.statement),
       o.expression.empty()?absent():txt(o.expression),
       key.nested.empty()?absent():txt(key.nested),
       num(key.from_exec),txt(key.expression_path),txt(path),
       parent.empty()?absent():txt(parent),txt(edge),
       num(category),num(kind),num(count),type?num(type):absent(),
       symbol?num(symbol):absent(),op,payload,num(flags)});
  }
  template<class Ptr,class Next>
  bool count_list(Ptr first,bool linked,Next next,unsigned &count) {
    std::unordered_set<Ptr> seen;
    for (auto item=first;item!=nullptr;item=linked?next(item):nullptr) {
      if (count==std::numeric_limits<unsigned>::max() || !seen.insert(item).second) {
        fail();return false;
      }
      ++count;
    }
    return true;
  }
  void emit_expr_item(an_expr_node_ptr e,size_t id) {
    if (!enter(e)) return;
    const auto path=path_text(id);
    const auto parent=path_text(paths.parent(id));
    uint32_t symbol=0;
    if (e->kind==enk_variable && e->variant.variable.ptr!=nullptr) {
      auto v=e->variant.variable.ptr;
      const char *raw=source_name(v->source_corresp);
      symbol=emit_symbol(v,2,raw==nullptr?"<initialized>":declaration_name(v->source_corresp,false));
      emit_variable_type(v);
    } else if (e->kind==enk_routine && e->variant.routine.ptr!=nullptr) {
      auto r=e->variant.routine.ptr;
      symbol=emit_symbol(r,1,declaration_name(r->source_corresp,true,true));
      emit_routine_type(r);
    } else if (e->kind==enk_field && e->variant.field.ptr!=nullptr) {
      auto f=e->variant.field.ptr;
      const char *raw=source_name(f->source_corresp);
      symbol=emit_symbol(f,3,raw==nullptr?"":raw);
    }
    const auto payload = expression_integer_payload(e);
    const bool block=e->kind==enk_statement;
    node(path,parent,"item",2,static_cast<unsigned>(e->kind),block?2:1,
         emit_type(e->type,0),symbol,
         e->kind==enk_operation?num(static_cast<unsigned>(e->variant.operation.kind)):absent(),
         payload,block?1:0);
    const auto operands=children_of(e);
    push({task_kind::leave_expr,nullptr,e,nullptr,no_path,0,false,""});
    if (block) queue_stmt(e->variant.statement,true,child(id,1),"embedded");
    queue_expr(operands.first,operands.linked_list,child(id,0),"operands");
  }
  void emit_stmt_item(a_statement_ptr st,size_t id) {
    if (!enter(st)) return;
    const auto path=path_text(id);
    const auto parent=path_text(paths.parent(id));
    struct branch {a_statement_ptr root;bool single;std::string edge;};
    struct extra_expr {an_expr_node_ptr root;std::string edge;};
    std::vector<branch> branches;
    std::vector<extra_expr> extras;
    a_dynamic_init_ptr init=nullptr;
    if (st->kind==stmk_init) init=st->variant.dynamic_init;
    else if (st->kind==stmk_return) init=st->variant.return_dynamic_init;
    else if (st->kind==stmk_stmt_expr_result) init=st->variant.stmt_expr_result.dynamic_init;
    if (st->kind==stmk_block)
      branches.push_back({st->variant.block.statements,false,"block"});
    else if (st->kind==stmk_if || st->kind==stmk_if_consteval || st->kind==stmk_if_not_consteval) {
      branches.push_back({st->variant.if_stmt.then_statement,true,"then"});
      branches.push_back({st->variant.if_stmt.else_statement,true,"else"});
    } else if (st->kind==stmk_constexpr_if) {
      auto info=st->variant.constexpr_if;
      branches.push_back({info?info->then_statement:nullptr,true,"then"});
      branches.push_back({info?info->else_statement:nullptr,true,"else"});
    } else if (st->kind==stmk_while || st->kind==stmk_end_test_while)
      branches.push_back({st->variant.loop_statement,true,"body"});
    else if (st->kind==stmk_for) {
      auto info=st->variant.for_loop.extra_info;
      branches.push_back({info?info->initialization:nullptr,true,"init"});
      branches.push_back({st->variant.for_loop.statement,true,"body"});
      extras.push_back({info?info->increment:nullptr,"increment"});
    } else if (st->kind==stmk_range_based_for) {
      auto info=st->variant.range_based_for_loop.extra_info;
      branches.push_back({info?info->initialization:nullptr,true,"init"});
      branches.push_back({st->variant.range_based_for_loop.statement,true,"body"});
      extras.push_back({info?info->ne_call_expr:nullptr,"range-test"});
      extras.push_back({info?info->incr_call_expr:nullptr,"range-increment"});
    } else if (st->kind==stmk_switch)
      branches.push_back({st->variant.switch_stmt.body_statement,true,"body"});
    else if (st->kind==stmk_try_block) {
      auto info=st->variant.try_block;
      branches.push_back({info?info->statement:nullptr,true,"try"});
      std::unordered_set<a_handler_ptr> seen;
      for (auto h=info?info->handlers:nullptr;h!=nullptr;h=h->next) {
        if (seen.size()==std::numeric_limits<uint32_t>::max() || !seen.insert(h).second) {
          fail();return;
        }
        branches.push_back({h->statement,true,"catch"+std::to_string(seen.size()-1)});
      }
    }
    if (st->kind==stmk_set_vla_size && st->variant.vla_dimension!=nullptr)
      extras.push_back({st->variant.vla_dimension->dimension_expr,"vla-bound"});
    uint32_t label=0;
    if ((st->kind==stmk_goto || st->kind==stmk_label) && st->variant.label.ptr!=nullptr) {
      auto lab=st->variant.label.ptr;
      const char *raw=source_name(lab->source_corresp);
      label=emit_symbol(lab,4,raw==nullptr?"":raw);
    }
    node(path,parent,"item",1,static_cast<unsigned>(st->kind),
         2+branches.size()+extras.size()+(init!=nullptr?1:0),0,label,
         absent(),absent(),st->compiler_generated?1:0);
    // Reverse scheduling preserves primary, declarations, branches,
    // extra expressions and initializer emission in the native order.
    push({task_kind::leave_stmt,st,nullptr,nullptr,no_path,0,false,""});
    if (init!=nullptr)
      push({task_kind::initializer,nullptr,nullptr,init,
            child(id,2+branches.size()+extras.size()),0,false,""});
    for (size_t i=extras.size();i>0;--i) {
      const auto &extra=extras[i-1];
      queue_expr(extra.root,false,child(id,2+branches.size()+i-1),extra.edge);
    }
    for (size_t i=branches.size();i>0;--i) {
      const auto &entry=branches[i-1];
      queue_stmt(entry.root,entry.single,child(id,2+i-1),entry.edge);
    }
    push({task_kind::declarations,st,nullptr,nullptr,child(id,1),0,false,""});
    queue_expr(st->expr,false,child(id,0),"primary");
  }
  void emit_declarations(a_statement_ptr st,size_t id) {
    std::vector<a_variable_ptr> declarations;
    if (st->kind==stmk_decl) {
      std::unordered_set<an_il_entity_list_entry_ptr> seen;
      for (auto d=st->variant.decl.entities;d!=nullptr;d=d->next) {
        if (seen.size()==std::numeric_limits<uint32_t>::max() || !seen.insert(d).second) {
          fail();return;
        }
        if (d->entity.kind==iek_variable && d->entity.ptr!=nullptr)
          declarations.push_back(reinterpret_cast<a_variable_ptr>(d->entity.ptr));
      }
    }
    const auto path=path_text(id);
    node(path,path_text(paths.parent(id)),"declarations",0,0,declarations.size());
    for (size_t i=0;i<declarations.size();++i) {
      const auto item_id=child(id,i);
      if (failed) return;
      auto v=declarations[i];
      const char *raw=source_name(v->source_corresp);
      auto sym=emit_symbol(v,2,raw==nullptr?"<declared>":declaration_name(v->source_corresp,false));
      node(path_text(item_id),path,"item",3,0,0,emit_variable_type(v),sym);
    }
  }
  void emit_initializer(a_dynamic_init_ptr init,size_t id) {
    uint32_t sym=0,ty=0;
    if (init->variable!=nullptr) {
      auto v=init->variable;
      const char *raw=source_name(v->source_corresp);
      sym=emit_symbol(v,2,raw==nullptr?"<initialized>":declaration_name(v->source_corresp,false));
      ty=emit_variable_type(v);
    }
    // Constants/lifetime/constructor flags are still opaque in this
    // structural block graph; never authorize execution from it.
    node(path_text(id),path_text(paths.parent(id)),"initializer",4,
         static_cast<unsigned>(init->kind),1,ty,sym);
    const auto roots=dynamic_init_expression_children(init);
    queue_expr(roots.first,roots.linked_list,child(id,0),"roots");
  }
  void run(a_statement_ptr root) {
    queue_stmt(root,true,child(no_path,0),"embedded");
    while (!pending.empty() && !failed) {
      task work=std::move(pending.back());
      pending.pop_back();
      switch (work.kind) {
      case task_kind::leave_expr: active.erase(work.e);break;
      case task_kind::leave_stmt: active.erase(work.st);break;
      case task_kind::declarations: emit_declarations(work.st,work.path_id);break;
      case task_kind::initializer: emit_initializer(work.init,work.path_id);break;
      case task_kind::expr_list:
      case task_kind::stmt_list: {
        const bool is_expr=work.kind==task_kind::expr_list;
        unsigned count=0;
        if (is_expr) {
          if (!count_list(work.e,work.linked,[](an_expr_node_ptr n){return n->next;},count)) break;
        } else {
          if (!count_list(work.st,work.linked,[](a_statement_ptr n){return n->next;},count)) break;
        }
        node(path_text(work.path_id),path_text(paths.parent(work.path_id)),
             work.edge,0,0,count);
        if (count!=0) {
          work.kind=is_expr?task_kind::expr_item:task_kind::stmt_item;
          push(std::move(work));
        }
        break;
      }
      case task_kind::expr_item: {
        const auto id=child(work.path_id,work.index);
        if (failed) break;
        auto e=work.e;
        if (work.linked && e->next!=nullptr) {
          work.e=e->next;
          ++work.index;
          push(std::move(work));
        }
        if (!failed) emit_expr_item(e,id);
        break;
      }
      case task_kind::stmt_item: {
        const auto id=child(work.path_id,work.index);
        if (failed) break;
        auto st=work.st;
        if (work.linked && st->next!=nullptr) {
          work.st=st->next;
          ++work.index;
          push(std::move(work));
        }
        if (!failed) emit_stmt_item(st,id);
        break;
      }
      }
    }
  }
};
static void emit_supplemental_block(a_statement_ptr root,const supplemental_block_owner &owner) {
  supplemental_block_walk walk(owner);
  walk.run(root);
}

// The native executable roots are independent of the legacy source_expr
// fallback. Keep argument lists as ordered roots, never concatenate them
// into a fake comma expression or manufacture a statement/function ID.
// All expression owners use the same native symbol identity and type edges.
// Keep the executable initializer's historical unnamed-variable spelling.
struct expression_reference {
  std::string name;
  uint32_t symbol = 0;
};

static expression_reference emit_expression_reference(an_expr_node_ptr node,
                                                     bool initializer_exec = false)
{
  expression_reference ref;
  if (node->kind == enk_variable && node->variant.variable.ptr != nullptr) {
    auto var = node->variant.variable.ptr;
    ref.name = initializer_exec && source_name(var->source_corresp) == nullptr
        ? "<initialized>" : declaration_name(var->source_corresp, false);
    ref.symbol = emit_symbol(var, 2, ref.name);
    emit_variable_type(var);
  } else if (node->kind == enk_routine && node->variant.routine.ptr != nullptr) {
    auto routine = node->variant.routine.ptr;
    ref.name = declaration_name(routine->source_corresp, true, true);
    ref.symbol = emit_symbol(routine, 1, ref.name);
    emit_routine_type(routine);
  } else if (node->kind == enk_field && node->variant.field.ptr != nullptr) {
    auto field = node->variant.field.ptr;
    const char *name = source_name(field->source_corresp);
    if (name != nullptr) ref.name = name;
    ref.symbol = emit_symbol(field, 3, ref.name);
  }
  return ref;
}

static bool emit_initializer_exec_node(an_expr_node_ptr e,
    const constant_tree_owner &owner,const std::string &nested,
    const std::string &path,const std::string &parent)
{
  const uint32_t symbol = emit_expression_reference(e, true).symbol;
  const auto integer = expression_integer_payload(e);
  const auto children=children_of(e);
  std::size_t operand_count=0;
  if (!native_list_count(children.first,[&](an_expr_node_ptr x){
        return children.linked_list?x->next:nullptr;},operand_count)) return false;
  const auto ty=emit_type(e->type,0);
  emit_record(RECORD_NATIVE_INITIALIZER_EXEC_NODE,
      {num(owner.symbol),num(owner.position),num(owner.context),
       owner.statement.empty() ? absent() : txt(owner.statement),
       owner.expression.empty() ? absent() : txt(owner.expression),
       nested.empty() ? absent() : txt(nested),txt(path),
       parent.empty() ? absent() : txt(parent),num(static_cast<unsigned>(e->kind)),
       e->kind==enk_operation ? num(static_cast<unsigned>(e->variant.operation.kind)) : absent(),
       ty ? num(ty) : absent(),symbol ? num(symbol) : absent(),
       num(operand_count),integer,num(e->kind==enk_statement ? 1u : 0u)});
  if (e->kind==enk_statement)
    emit_supplemental_block(e->variant.statement,{owner,nested,path,true});
  return true;
}

static void emit_initializer_exec_roots(a_dynamic_init_ptr init,
    const constant_tree_owner &owner,const std::string &nested)
{
  const auto roots=dynamic_init_expression_children(init);
  std::vector<an_expr_node_ptr> ordered;
  std::unordered_set<an_expr_node_ptr> seen;
  for (auto e=roots.first;e!=nullptr;e=roots.linked_list ? e->next : nullptr) {
    if (ordered.size()==std::numeric_limits<uint32_t>::max() || !seen.insert(e).second) {
      report_incomplete_snapshot();break;
    }
    ordered.push_back(e);
  }
  uint32_t ctor=0;
  if (init!=nullptr && init->kind==dik_constructor &&
      init->variant.constructor.ptr!=nullptr) {
    auto r=init->variant.constructor.ptr;
    ctor=emit_symbol(r,1,declaration_name(r->source_corresp,true,true));
    emit_routine_type(r);
  }
  emit_record(RECORD_NATIVE_INITIALIZER_EXEC_ROOTS,
      {num(owner.symbol),num(owner.position),num(owner.context),
       owner.statement.empty() ? absent() : txt(owner.statement),
       owner.expression.empty() ? absent() : txt(owner.expression),
       nested.empty() ? absent() : txt(nested),num(ordered.size()),
       ctor ? num(ctor) : absent()});
  for (size_t i=0;i<ordered.size();++i) {
    if (!edg_bridge::walk_expression_tree(
            ordered[i],std::to_string(i),"",
            children_of,[](an_expr_node_ptr n) { return n->next; },
            [&](an_expr_node_ptr n,const std::string &p,const std::string &parent) {
              return emit_initializer_exec_node(n,owner,nested,p,parent);
            })) {
      report_incomplete_snapshot();
      return;
    }
  }
}

// EDG's call operators encode the callee as operand zero. Member calls
// additionally encode the object as operand one. Keep the classification
// symbolic here: numeric enum values depend on EDG's build configuration.
static unsigned call_argument_offset(an_expr_node_ptr node)
{
  if (node == nullptr || node->kind != enk_operation) return 0;
  switch (node->variant.operation.kind) {
    case eok_call: return 1;
    case eok_dot_member_call:
    case eok_points_to_member_call:
    case eok_dot_pm_call:
    case eok_points_to_pm_call: return 2;
    default: return 0;
  }
}

// M8: turn native constant aggregate trees into a fully sized, x86-64
// object image. Walk typed subobjects, not source-text initializer spelling.
// Incomplete, dynamic, bitfield or unrecognized entries are rejected rather
// than silently treating an unknown initializer as zero.
static a_type_ptr object_initializer_type(a_type_ptr type) {
  auto next=[](a_type_ptr t)->a_type_ptr {
    return t!=nullptr && t->kind==tk_typeref?t->variant.typeref.type:nullptr;
  };
  auto slow=type,fast=type;
  while (fast!=nullptr && next(fast)!=nullptr) {
    slow=next(slow);
    fast=next(next(fast));
    if (slow!=nullptr && slow==fast) return nullptr;
  }
  while (type!=nullptr && type->kind==tk_typeref) type=next(type);
  return type;
}

// Recognize the lowered C99 complex struct representation and GNU vector
// types. The bridge only uses this to retain storage/initializer metadata for
// compiler-generated temporaries; Rust independently validates the complete
// layout and ABI before emitting code.
static bool is_complex_or_vector_type(a_type_ptr type) {
  type = object_initializer_type(type);
  if (type == nullptr || type->incomplete) return false;
#if GNU_EXTENSIONS_ALLOWED && GNU_VECTOR_TYPES_ALLOWED
  if (type->kind == tk_vector) return true;
#endif
#if C99_IL_EXTENSIONS_SUPPORTED
  if (type->kind == tk_struct) {
    a_field_ptr field = type->variant.class_struct_union.field_list;
    if (field == nullptr || field->next != nullptr ||
        field->is_bit_field || field->offset != 0 ||
        field->offset_bit_remainder != 0) return false;
    a_type_ptr array = object_initializer_type(field->type);
    if (array == nullptr || array->kind != tk_array ||
        array->incomplete || array->variant.array.is_variable_size_array ||
        array->variant.array.is_template_dependent_size_array ||
        array->variant.array.variant.number_of_elements != 2) return false;
    a_type_ptr element = object_initializer_type(array->variant.array.element_type);
    return element != nullptr && element->kind == tk_float && !element->incomplete;
  }
#endif
  return false;
}
// Resolve each original EDG C typedef-qualified array element before
// calculating its stride. Never trust zero raw tk_typeref size or infer a
// default ABI element extent: source array bytes must match the full bound.
static a_type_ptr checked_native_array_element(a_type_ptr array) {
  if (array == nullptr || array->kind != tk_array || array->incomplete ||
      array->variant.array.is_variable_size_array ||
      array->variant.array.is_template_dependent_size_array) return nullptr;
  a_type_ptr element =
      object_initializer_type(array->variant.array.element_type);
  const uint64_t count=array->variant.array.variant.number_of_elements;
  if (element == nullptr || element->kind == tk_typeref ||
      element->incomplete || element->size == 0 || array->size == 0 ||
      count == 0 || count > array->size / element->size ||
      count * element->size != array->size)
    return nullptr;
  return element;
}
// Store linker references separately from integer object bytes.
struct NativeAggregateReloc {
  size_t byte_offset;
  a_variable_ptr target;
  a_constant_ptr literal;
  a_routine_ptr routine;
  int64_t addend;
};

// Assign one wire identity per original constant, never per byte image.
static uint32_t literal_identity(a_constant_ptr literal) {
  const auto found=literal_identity_ids.find(literal);
  if (found!=literal_identity_ids.end()) return found->second;
  if (literal==nullptr || literal_identity_ids.size()>=std::numeric_limits<uint32_t>::max()) {
    report_incomplete_snapshot();
    return 0;
  }
  const uint32_t id=static_cast<uint32_t>(literal_identity_ids.size()+1);
  literal_identity_ids.emplace(literal,id);
  return id;
}

// Maintain source emission order while indexing occupied relocation bytes.
// A relocation covers exactly eight bytes on this target. Check the
// entire range, including unaligned/partially overlapping slots.
struct NativeAggregateRelocations {
  std::vector<NativeAggregateReloc> entries;
  std::unordered_set<size_t> starts;
  bool append(NativeAggregateReloc reloc) {
    const auto offset=reloc.byte_offset;
    for (size_t delta=0;delta<8;++delta) {
      if (offset>=delta && starts.count(offset-delta)) return false;
      if (delta!=0 && offset<=std::numeric_limits<size_t>::max()-delta &&
          starts.count(offset+delta)) return false;
    }
    starts.insert(offset);
    entries.push_back(reloc);
    return true;
  }
  size_t size() const {return entries.size();}
  auto begin() const -> decltype(entries.begin()) {return entries.begin();}
  auto end() const -> decltype(entries.end()) {return entries.end();}
};

// Exact target-machine byte image of EDG's own addressable string constant.
// This is shared by the static aggregate image verifier and literal emitter.
// Padding comes only from EDG's complete array extent, never source tokens.
static bool native_string_image(a_constant_ptr literal, uint64_t extent,
                                std::string &encoded)
{
  if (literal == nullptr || literal->kind != ck_string ||
      literal->variant.string.value == nullptr ||
      !native_image_size_fits(extent)) return false;
  const size_t bytes = static_cast<size_t>(extent);
  const auto n = literal->variant.string.length;
  if (n > bytes) return false;
  // Check the final byte before encoding; zero padding supplies a sentinel.
  const auto *data = reinterpret_cast<const unsigned char *>(
      literal->variant.string.value);
  if (n == bytes && data[bytes-1] != 0) return false;
  static constexpr char digits[] = "0123456789abcdef";
  encoded.clear();
  encoded.reserve(bytes*2);
  for (size_t i=0;i<bytes;++i) {
    const unsigned char value = i<n ? data[i] : 0;
    encoded.push_back(digits[value>>4]);
    encoded.push_back(digits[value&15]);
  }
  return true;
}

// Validate EDG's complete fixed-width byte-array representation of a
// string constant without materializing its hex image. The array extent
// and canonical element type come only from the original native type.
static bool native_static_literal_type(a_constant_ptr literal,
                                       a_type_ptr &array,
                                       a_type_ptr &element) {
  array=nullptr;
  element=nullptr;
  if (literal == nullptr || literal->kind != ck_string ||
      literal->variant.string.value == nullptr) return false;
  array=object_initializer_type(literal->type);
  if (array == nullptr || array->kind != tk_array || array->incomplete ||
      array->variant.array.is_variable_size_array ||
      array->variant.array.is_template_dependent_size_array ||
      !native_image_size_fits(array->size))
    return false;
  element=object_initializer_type(array->variant.array.element_type);
  if (element == nullptr || element->kind != tk_integer ||
      element->size != 1 ||
      array->variant.array.variant.number_of_elements != array->size)
    return false;
  const size_t bytes=static_cast<size_t>(array->size);
  const auto n=literal->variant.string.length;
  if (n > bytes) return false;
  const auto *data = reinterpret_cast<const unsigned char *>(
      literal->variant.string.value);
  if (n == bytes && data[bytes-1] != 0) return false;
  return true;
}

static bool native_static_literal_image(a_constant_ptr literal,
                                        std::string &encoded) {
  a_type_ptr array=nullptr;
  a_type_ptr element=nullptr;
  if (!native_static_literal_type(literal,array,element)) return false;
  return native_string_image(literal,array->size,encoded);
}

static bool native_expression_string_image(an_expr_node_ptr node,
                                            a_constant_ptr &literal,
                                            std::string &encoded)
{
  literal=nullptr;
  if (node==nullptr || node->kind!=enk_constant ||
      node->variant.constant.ptr==nullptr) return false;
  a_constant_ptr value=node->variant.constant.ptr;
  a_type_ptr expression_type=object_initializer_type(node->type);
  a_type_ptr array=nullptr;
  if (value->kind==ck_string) {
    if (expression_type==nullptr || expression_type->incomplete) return false;
    if (expression_type->kind==tk_array) array=expression_type;
    else if (expression_type->kind==tk_pointer) {
      a_type_ptr pointee=object_initializer_type(expression_type->variant.pointer.type);
      if (pointee==nullptr || pointee->size!=1) return false;
    } else return false;
  } else if (value->kind==ck_address) {
    const auto &address=value->variant.address;
    if (expression_type==nullptr || expression_type->kind!=tk_pointer ||
        address.kind!=abk_constant || address.offset!=0 ||
        address.one_past_the_end || address.is_object_reflection ||
        address.subobject_path!=nullptr || address.variant.constant==nullptr ||
        address.variant.constant->kind!=ck_string) return false;
    literal=address.variant.constant;
    array=object_initializer_type(literal->type);
    a_type_ptr pointee=object_initializer_type(expression_type->variant.pointer.type);
    if (array==nullptr || array->kind!=tk_array || array->incomplete ||
        pointee==nullptr || (pointee->size!=1 &&
        !(C_mode() && pointee->kind==tk_void))) return false;
  } else return false;
  if (literal==nullptr) literal=value;
  if (array!=nullptr) {
    a_type_ptr element=object_initializer_type(array->variant.array.element_type);
    if (element==nullptr || element->size!=1) return false;
  }
  return native_string_image(literal,array!=nullptr ? array->size :
                             literal->variant.string.length,encoded);
}
static void emit_expression_string_image(
    an_expr_node_ptr node, uint32_t context, const std::string &function,
    const std::string &statement, uint32_t owner, uint32_t position,
    const std::string &path)
{
  a_constant_ptr literal=nullptr;
  std::string encoded;
  if (!native_expression_string_image(node,literal,encoded)) return;
  const uint32_t type_id=emit_type(node->type,0);
  if (type_id==0) return;
  uint32_t identity=0;
  if (C_mode()) identity=literal_identity(literal);
  emit_record(121,{num(context),context<2 ? txt(function) : absent(),
      context<2 ? txt(statement) : absent(),context>=2 ? num(owner) : absent(),
      num(position),txt(path),num(type_id),txt(encoded),
      num(static_cast<unsigned>(node->kind)),identity ? num(identity) : absent()});
  if (context==0) {
    emit_record(62,{txt(function),txt(statement),txt(path),num(type_id),txt(encoded)});
    if (identity!=0) emit_record(RECORD_LITERAL_IDENTITY,
        {num(0),txt(function),txt(statement),txt(path),num(0),num(identity)});
  }
}
static bool constant_initializer_image(
    a_constant_ptr value, a_type_ptr original_type, size_t offset,
    std::vector<uint8_t> &bytes, unsigned depth,
    NativeAggregateRelocations *relocations);
// The existing object image is zero-filled. Apply only the bits of an EDG
// constant bitfield; adjacent members and padding are never overwritten.
// This uses native *byte* offset and offset_bit_remainder on little-endian
// x86-64, without assuming the declared int is an addressable storage unit.
static bool pack_constant_bitfield(
    a_constant_ptr value, a_field_ptr field, size_t object_base,
    std::vector<uint8_t> &bytes) {
  if (value == nullptr || value->kind != ck_integer || field == nullptr ||
      !field->is_bit_field || field->bit_size == 0 ||
      field->bit_size > 64 || field->offset_bit_remainder >= 8 ||
      object_base > bytes.size()) return false;
  a_type_ptr type = object_initializer_type(field->type);
  if (type == nullptr || type->kind != tk_integer ||
      type->size == 0 ||
      field->bit_size > type->size * 8) return false;
  const size_t byte_offset=object_base + field->offset;
  // A 64-bit value can occupy nine bytes when its first bit is unaligned.
  const size_t count=(field->offset_bit_remainder + field->bit_size + 7)/8;
  if (byte_offset<object_base || byte_offset>bytes.size() ||
      count>bytes.size()-byte_offset) return false;
  a_boolean overflow=FALSE;
  uint64_t bits=0;
  if (int_constant_is_signed(value)) {
    const a_host_large_integer signed_value =
        value_of_integer_constant(value,&overflow);
    if (overflow || sizeof(signed_value)>sizeof(int64_t)) return false;
    bits=static_cast<uint64_t>(static_cast<int64_t>(signed_value));
  } else {
    const a_host_large_unsigned unsigned_value =
        unsigned_value_of_integer_constant(value,&overflow);
    if (overflow || unsigned_value>std::numeric_limits<uint64_t>::max())
      return false;
    bits=static_cast<uint64_t>(unsigned_value);
  }
  for (unsigned i=0;i<field->bit_size;++i) {
    const size_t bit=static_cast<size_t>(field->offset_bit_remainder)+i;
    const size_t byte_index=byte_offset+bit/8;
    const uint8_t bit_mask=static_cast<uint8_t>(1u<<(bit%8));
    if ((bits>>i)&1u) bytes[byte_index]|=bit_mask;
    else bytes[byte_index]&=static_cast<uint8_t>(~bit_mask);
  }
  return true;
}
// Checked subobject-relative offsets. Nested designated initializers can
// walk multiple EDG field/array levels before reaching the leaf-size check;
// validate each step so malformed native offsets cannot wrap or underflow.
static constexpr bool aggregate_subobject_fits(
    size_t total, size_t base, size_t relative)
{
  return base <= total && relative <= total - base;
}
static_assert(aggregate_subobject_fits(16,
                                       15, 1));
static_assert(!aggregate_subobject_fits(16,
                                        15, 2));
static_assert(!aggregate_subobject_fits(16,
                                        std::numeric_limits<size_t>::max(), 1));

struct image_value {
  a_constant_ptr value;
  a_type_ptr type;
  size_t offset;
};

// Consume the designator sequence within a prevalidated native sibling
// list, returning one actual subobject or writing an admitted bitfield.
static bool resolve_designated_value(
    a_constant_ptr &current, a_type_ptr original_type, size_t offset,
    std::vector<uint8_t> &bytes,image_value &result) {
  result={nullptr,nullptr,0};
  if (current == nullptr || offset > bytes.size()) return false;
  while (current != nullptr && current->kind == ck_designator) {
    a_type_ptr type = object_initializer_type(original_type);
    if (type == nullptr || current->variant.designator.is_generic)
      return false;
    a_type_ptr element = nullptr;
    size_t child_offset = offset;
    if (current->variant.designator.is_field_designator) {
      if (type->kind != tk_struct && type->kind != tk_union) return false;
      a_field_ptr selected = current->variant.designator.variant.field;
      std::size_t field_count=0;
      if (!native_next_count(type->variant.class_struct_union.field_list,field_count))
        return false;
      bool found = false;
      for (a_field_ptr f = type->variant.class_struct_union.field_list;
           f != nullptr; f = f->next) {
        if (f == selected) { found = true; break; }
      }
      if (!found) return false;
      if (selected->is_bit_field) {
        // Unnamed bit-fields, including zero-width layout barriers, are not
        // initializable C members. Never pack an explicit value into padding.
        if (source_name(selected->source_corresp)==nullptr) return false;
        current=current->next;
        if (!pack_constant_bitfield(current,selected,offset,bytes))
          return false;
        current=current->next;
        return true;
      }
      if (selected->offset_bit_remainder != 0 ||
          !aggregate_subobject_fits(bytes.size(), offset, selected->offset))
        return false;
      element = selected->type;
      child_offset = offset + static_cast<size_t>(selected->offset);
    } else {
      if (type->kind != tk_array || type->incomplete ||
          type->variant.array.is_variable_size_array ||
          type->variant.array.is_template_dependent_size_array) return false;
      const uint64_t index = current->variant.designator.variant.array_element;
      if (index >= type->variant.array.variant.number_of_elements) return false;
      element = checked_native_array_element(type);
      if (element == nullptr ||
          index > (bytes.size() - offset) / element->size) return false;
      child_offset += static_cast<size_t>(index * element->size);
    }
    original_type = element;
    offset = child_offset;
    current = current->next;
  }
  if (current == nullptr || offset > bytes.size()) return false;
  result={current,original_type,offset};
  current=current->next;
  return true;
}
static bool standard_float_image(a_constant_ptr c, a_type_ptr ty,
                                 uint32_t &width, uint64_t &bits);
static bool x87_long_double_image(a_constant_ptr c, a_type_ptr ty,
                                  uint64_t &low, uint64_t &high);
// Shared checked displacement extraction; callers retain their own address
// eligibility rules and do not emit symbols during aggregate probing.
static bool native_address_offset(a_constant_ptr value,int64_t &offset)
{
  if (value==nullptr || value->kind!=ck_address) return false;
  const auto delta=value->variant.address.offset;
  if (delta < static_cast<decltype(delta)>(std::numeric_limits<int64_t>::min()) ||
      delta > static_cast<decltype(delta)>(std::numeric_limits<int64_t>::max()))
    return false;
  offset=static_cast<int64_t>(delta);
  return true;
}
static bool write_initializer_leaf(a_constant_ptr value,a_type_ptr type,
    size_t offset,std::vector<uint8_t> &bytes,
    NativeAggregateRelocations *relocations) {
  // A GNU C explicit cast from a source pointer into a native 64-bit
  // integer is still a symbolic address relocation, never host pointer bits.
  // EDG must independently retain the original pointer type and prove the
  // cast as explicit. A raw integer width match alone cannot authorize it.
  const a_type_ptr native_type=value->type==nullptr ? nullptr :
      object_initializer_type(value->type);
  const a_type_ptr orig_type=value->orig_type==nullptr ? nullptr :
      object_initializer_type(value->orig_type);
  const bool explicit_pointer_to_word=
      value->kind==ck_address &&
      type->kind==tk_integer && type->size==8 &&
      native_type==type && orig_type!=nullptr &&
      orig_type->kind==tk_pointer && orig_type->size==8 &&
      value->implicit_cast && value->explicit_cast_applied;
  // Keep real symbolic addresses, not linker bits. A source-proven
  // explicit pointer-to-64-bit-word cast may refer to an immutable EDG
  // literal, a routine, or an exact named file-scope C data object.
  // Local/TLS/nonreal/temporary/alias addresses never gain this admission.
  if (value->kind == ck_address &&
      (type->kind == tk_pointer || explicit_pointer_to_word)) {
    const auto &address = value->variant.address;
    if (type->size != 8 || relocations == nullptr ||
        (explicit_pointer_to_word &&
         address.kind!=abk_constant && address.kind!=abk_routine &&
         address.kind!=abk_variable) ||
        address.is_object_reflection ||
        ((explicit_pointer_to_word || address.kind!=abk_variable) &&
         address.kind!=abk_constant &&
         (address.subobject_path != nullptr || address.one_past_the_end)))
      return false;
    a_variable_ptr variable=nullptr;
    a_constant_ptr literal=nullptr;
    a_routine_ptr routine=nullptr;
    if (address.kind==abk_variable) {
      variable=address.variant.variable;
      if (variable==nullptr) return false;
      if (explicit_pointer_to_word) {
        // Unlike an ordinary pointer-typed initializer, a pointer
        // converted into integer storage must still prove the original
        // file-scope object and exact pointee. A matching width alone,
        // an anonymous/temporary base, or a local/TLS address is not proof.
        const a_type_ptr pointee=object_initializer_type(
            orig_type->variant.pointer.type);
        const a_type_ptr declared=object_initializer_type(variable->type);
        if (!C_mode() || address.offset!=0 ||
            pointee==nullptr || declared==nullptr || pointee!=declared ||
            variable->source_corresp.is_local_to_function ||
            source_name(variable->source_corresp)==nullptr ||
            variable->is_thread_local || variable->is_nonreal ||
            variable->compiler_generated || variable->is_weakref ||
            variable->is_gnu_alias)
          return false;
      }
    } else if (address.kind==abk_constant) {
      literal=address.variant.constant;
      a_type_ptr array=nullptr;
      a_type_ptr element=nullptr;
      if (!native_static_literal_type(literal,array,element)) return false;
      const a_type_ptr pointer_type=type->kind==tk_pointer ? type :
          (explicit_pointer_to_word ? orig_type : nullptr);
      if (pointer_type==nullptr || pointer_type->kind!=tk_pointer ||
          pointer_type->size!=8) return false;
      const a_type_ptr pointee=object_initializer_type(
          pointer_type->variant.pointer.type);
      if (pointee==nullptr || pointee!=element) return false;
      // EDG folds byte-array pointer arithmetic into one exact numeric
      // offset entry whose element count matches the byte offset. Reject
      // arbitrary field/base class paths, extra entries, or mismatched
      // offset metadata while admitting that proven literal subobject.
      const a_subobject_path_ptr path=address.subobject_path;
      if (path != nullptr &&
          (path->next != nullptr || !path->is_offset ||
           path->is_base_class ||
           path->variant.ptr_offset != address.offset))
        return false;
      if (path == nullptr && address.offset != 0) return false;
      if (address.offset<0) return false;
      const uint64_t literal_offset=static_cast<uint64_t>(address.offset);
      if (literal_offset>array->size ||
          (address.one_past_the_end && literal_offset != array->size))
        return false;
    } else if (address.kind==abk_routine && address.offset==0) {
      routine=address.variant.routine;
      // Retain exactly the EDG function identity and its routine type.
      // Do not guess symbol spellings from C text or a void-pointer cast.
      if (routine==nullptr || routine->type==nullptr ||
          object_initializer_type(routine->type)==nullptr ||
          object_initializer_type(routine->type)->kind!=tk_routine ||
          routine->compiler_generated)
        return false;
    } else {
      return false;
    }
    int64_t delta=0;
    if (!native_address_offset(value,delta)) return false;
    return relocations->append({offset,variable,literal,routine,delta});
  }
  // EDG represents a C null pointer constant in static aggregate data as
  // ck_integer with the final pointer type. Write only a *proven zero* for
  // x86-64; an arbitrary integer-to-pointer value is not a linker address.
  // This is separate from symbolic abk_constant and abk_variable addresses.
  if (value->kind==ck_integer && type->kind==tk_pointer &&
      type->size==8) {
    const auto payload = native_integer_payload(value);
    if (payload.tag == WIRE_ABSENT || payload.value != 0) return false;
    if (relocations!=nullptr) {
      for (const auto &prior:*relocations) {
        if (prior.byte_offset>bytes.size() ||
            8>bytes.size()-prior.byte_offset ||
            (offset<prior.byte_offset+8 && prior.byte_offset<offset+8))
          return false;
      }
    }
    std::memset(bytes.data()+offset,0,8);
    return true;
  }
  if (value->kind == ck_integer &&
      type->kind == tk_integer && type->size <= 8) {
    const auto payload = native_integer_payload(value);
    if (payload.tag == WIRE_ABSENT) return false;
    const uint64_t bits = payload.value;
    for (size_t i = 0; i < type->size; ++i)
      bytes[offset + i] = static_cast<uint8_t>(bits >> (8 * i));
    return true;
  }
  // Reuse the scalar IEEE encoder for aggregate float/double leaves.
  if (value->kind == ck_float && type->kind == tk_float) {
    uint32_t width = 0;
    uint64_t bits = 0;
    if (standard_float_image(value, type, width, bits)) {
      for (unsigned i = 0; i < width / 8; ++i)
        bytes[offset + i] = static_cast<uint8_t>(bits >> (8 * i));
      return true;
    }
    // SysV x86-64 long double leaves use the exact x87 image: ten
    // little-endian value bytes followed by six zero padding bytes to
    // the 16-byte object slot. Any other extended format fails closed
    // here rather than silently zeroing or truncating the leaf.
    uint64_t ld_low = 0, ld_high = 0;
    if (!x87_long_double_image(value, type, ld_low, ld_high) ||
        type->size != 16 || offset > bytes.size() ||
        type->size > bytes.size() - offset)
      return false;
    for (unsigned i = 0; i < 16; ++i) {
      const uint64_t word = i < 8 ? ld_low : ld_high;
      bytes[offset + i] =
          static_cast<uint8_t>((word >> (8 * (i % 8))) & 0xff);
    }
    return true;
  }
  if (value->kind == ck_string && type->kind == tk_array &&
      type->variant.array.element_type != nullptr &&
      type->variant.array.element_type->size == 1) {
    const size_t n = value->variant.string.length;
    if (n > type->size || value->variant.string.value == nullptr) return false;
    std::memcpy(bytes.data() + offset, value->variant.string.value, n);
    return true;
  }
  return false;
}
// Native aggregate traversal is an ordered explicit DFS. Only active
// ancestor constants are forbidden from reappearing; a repeat may reuse
// the same constant at many disjoint target offsets.
static bool constant_initializer_image(
    a_constant_ptr value,a_type_ptr original_type,size_t offset,
    std::vector<uint8_t> &bytes,unsigned /*depth*/,
    NativeAggregateRelocations *relocations) {
  enum class phase {enter,array_items,record_items,repeat,leave};
  struct frame {
    image_value item;
    phase step;
    a_constant_ptr current;
    a_type_ptr element;
    a_field_ptr field;
    uint64_t index,count,repeat_end;
  };
  std::vector<frame> stack;
  std::unordered_set<a_constant_ptr> active;
  auto push=[&](image_value item) {
    if (item.value!=nullptr)
      stack.push_back({item,phase::enter,nullptr,nullptr,nullptr,0,0,0});
  };
  push({value,original_type,offset});
  if (stack.empty()) return false;
  while (!stack.empty()) {
    auto &work=stack.back();
    const auto c=work.item.value;
    auto type=work.item.type;
    const auto base=work.item.offset;
    switch (work.step) {
    case phase::enter: {
      type=object_initializer_type(type);
      if (type==nullptr || type->incomplete || type->size==0 ||
          base>bytes.size() || type->size>bytes.size()-base ||
          !active.insert(c).second) return false;
      work.item.type=type;
      if (c->kind!=ck_aggregate) {
        if (!write_initializer_leaf(c,type,base,bytes,relocations)) return false;
        active.erase(c);
        stack.pop_back();
        break;
      }
      work.current=c->variant.aggregate.first_constant;
      std::size_t native_count=0;
      if (!native_next_count(work.current,native_count)) return false;
      if (type->kind==tk_array) {
        work.element=checked_native_array_element(type);
        if (work.element==nullptr) return false;
        work.count=type->variant.array.variant.number_of_elements;
        work.step=phase::array_items;
#if GNU_EXTENSIONS_ALLOWED && GNU_VECTOR_TYPES_ALLOWED
      } else if (type->kind==tk_vector) {
        work.element=object_initializer_type(type->variant.vector.element_type);
        if (work.element==nullptr || work.element->incomplete ||
            work.element->size==0 || type->size==0 ||
            type->size % work.element->size != 0) return false;
        work.count=type->size / work.element->size;
        if (work.count==0) return false;
        work.step=phase::array_items;
#endif
      } else if (type->kind==tk_struct || type->kind==tk_union) {
        work.field=type->variant.class_struct_union.field_list;
        if (!native_next_count(work.field,native_count)) return false;
        work.step=phase::record_items;
      } else return false;
      break;
    }
    case phase::array_items: {
      auto current=work.current;
      if (current==nullptr) {work.step=phase::leave;break;}
      if (current->kind==ck_init_repeat) {
        const auto &repeat=current->variant.init_repeat;
        if (work.index>work.count || repeat.count==0 ||
            repeat.count>work.count-work.index ||
            repeat.multidimensional_aggr_tail_not_repeated ||
            repeat.constant==nullptr) return false;
        work.repeat_end=work.index+repeat.count;
        work.step=phase::repeat;
        break;
      }
      image_value child{nullptr,nullptr,0};
      if (current->kind==ck_designator) {
        if (current->variant.designator.is_generic ||
            current->variant.designator.is_field_designator) return false;
        work.index=current->variant.designator.variant.array_element;
        if (work.index>=work.count ||
            !resolve_designated_value(work.current,type,base,bytes,child))
          return false;
      } else {
        if (work.index>=work.count ||
            work.index>(bytes.size()-base)/work.element->size ||
            !resolve_designated_value(work.current,work.element,
                base+static_cast<size_t>(work.index*work.element->size),
                bytes,child)) return false;
      }
      ++work.index;
      push(child);
      break;
    }
    case phase::repeat: {
      if (work.index==work.repeat_end) {
        work.current=work.current->next;
        work.step=phase::array_items;
        break;
      }
      if (work.index>=work.count ||
          work.index>(bytes.size()-base)/work.element->size) return false;
      image_value child{work.current->variant.init_repeat.constant,work.element,
                         base+static_cast<size_t>(work.index*work.element->size)};
      ++work.index;
      push(child);
      break;
    }
    case phase::record_items: {
      auto current=work.current;
      if (current==nullptr) {work.step=phase::leave;break;}
      // C positional and normalized designated initializer entries skip
      // unnamed bit-fields (both padding fields and zero-width barriers).
      // They are layout-only members and must never consume an initializer.
      while (work.field!=nullptr && work.field->is_bit_field &&
             (work.field->bit_size==0 ||
              source_name(work.field->source_corresp)==nullptr)) {
        work.field=work.field->next;
      }
      if (work.field==nullptr) {
        if (current->kind!=ck_designator) return false;
      }
      image_value child{nullptr,nullptr,0};
      if (current->kind==ck_designator) {
        if (current->variant.designator.is_generic ||
            !current->variant.designator.is_field_designator) return false;
        work.field=current->variant.designator.variant.field;
        bool valid=false;
        for (auto field=type->variant.class_struct_union.field_list;
             field!=nullptr;field=field->next)
          if (field==work.field) {valid=true;break;}
        if (!valid || !resolve_designated_value(work.current,type,base,bytes,child))
          return false;
      } else {
        // Anonymous and zero-width bit-fields own layout bits but no
        // positional initializer slot: C11 brace initializers skip
        // them, and a zero-width field has no bits to pack. Advance
        // past them without consuming the current constant, exactly
        // as the named-field walk below advances after each member.
        while (work.field!=nullptr && work.field->is_bit_field) {
          const char *field_name=source_name(work.field->source_corresp);
          if (work.field->bit_size!=0 && field_name!=nullptr &&
              field_name[0]!='\0')
            break;
          work.field=work.field->next;
        }
        if (work.field==nullptr) return false;
        if (work.field->is_bit_field) {
          if (!pack_constant_bitfield(current,work.field,base,bytes)) return false;
          work.current=current->next;
        } else {
          if (work.field->offset_bit_remainder!=0 ||
              !aggregate_subobject_fits(bytes.size(),base,work.field->offset) ||
              !resolve_designated_value(work.current,work.field->type,
                base+static_cast<size_t>(work.field->offset),bytes,child))
            return false;
        }
      }
      // An explicit designator may name a union member; otherwise
      // only one active member is admitted.
      if (type->kind==tk_union && work.current!=nullptr &&
          work.current->kind!=ck_designator) return false;
      work.field=work.field!=nullptr?work.field->next:nullptr;
      push(child);
      break;
    }
    case phase::leave:
      active.erase(c);
      stack.pop_back();
      break;
    }
  }
  return true;
}
static bool aggregate_initializer_image(
    a_constant_ptr root, a_type_ptr type, std::string &encoded,
    NativeAggregateRelocations *relocations = nullptr) {
  type = object_initializer_type(type);
  if (root == nullptr || type == nullptr || type->incomplete ||
      !(type->kind == tk_array || type->kind == tk_struct ||
        type->kind == tk_union
#if GNU_EXTENSIONS_ALLOWED && GNU_VECTOR_TYPES_ALLOWED
        || type->kind == tk_vector
#endif
       ) || !native_image_size_fits(type->size)) return false;
  std::vector<uint8_t> bytes(static_cast<size_t>(type->size), 0);
  if (!constant_initializer_image(root, type, 0, bytes, 0,
                                  relocations)) return false;
  static constexpr char digits[] = "0123456789abcdef";
  encoded.clear();
  encoded.reserve(bytes.size() * 2);
  for (uint8_t b : bytes) {
    encoded.push_back(digits[b >> 4]);
    encoded.push_back(digits[b & 15]);
  }
  return true;
}

// Source-independent diagnostic of a *failed*, explicitly initialized
// weak C static image. The original native constant tree is still live
// here; never guess image bytes, linker addresses or a source name. The
// environment opt-in is for private bootstrap CI only, with bounded output.
static void diagnose_weak_static_image(a_variable_ptr v) {
  if (v == nullptr || !C_mode() || !v->is_weak ||
      v->init_kind != initk_static || !v->has_explicit_initializer ||
      v->initializer.constant == nullptr || weak_image_diagnostic_count >= 16)
    return;
  const char *enabled=std::getenv("EDGCPP_BOOTSTRAP_WEAK_IMAGE_DIAG");
  if (enabled == nullptr || std::strcmp(enabled, "1") != 0) return;
  const a_type_ptr ty=object_initializer_type(v->type);
  const a_constant_ptr root=v->initializer.constant;
  const a_constant_ptr first=root->kind==ck_aggregate ?
      root->variant.aggregate.first_constant : nullptr;
  const a_constant_ptr second=first!=nullptr ? first->next : nullptr;
  const a_constant_ptr nested=first!=nullptr && first->kind==ck_aggregate ?
      first->variant.aggregate.first_constant : nullptr;
  // The leading EDG field designator may select a nested array or
  // record: distinguish a rejected selection from a rejected child image.
  // All observed values remain source-independent numeric shape metadata.
  const bool designated=first!=nullptr && first->kind==ck_designator;
  const bool field_designator=designated &&
      first->variant.designator.is_field_designator;
  const a_field_ptr selected=field_designator ?
      first->variant.designator.variant.field : nullptr;
  const a_type_ptr field_type=selected!=nullptr ?
      object_initializer_type(selected->type) : nullptr;
  const a_constant_ptr inner=second!=nullptr && second->kind==ck_aggregate ?
      second->variant.aggregate.first_constant : nullptr;
  const a_constant_ptr next_inner=inner!=nullptr ? inner->next : nullptr;
  const auto type_class=[](a_type_ptr t)->unsigned {
    if(t==nullptr) return 0;
    if(t->kind==tk_integer) return 1;
    if(t->kind==tk_pointer) return 5;
    if(t->kind==tk_array) return 6;
    if(t->kind==tk_struct) return 7;
    if(t->kind==tk_union) return 9;
    return 99;
  };
  // Classify the actual first address leaf of the original designated
  // array without exposing its pointer or native symbol identity. The
  // source-preserving symbolic relocation checker is unchanged.
  const bool first_address_leaf=inner!=nullptr && inner->kind==ck_address;
  const a_type_ptr array_element=field_type!=nullptr && field_type->kind==tk_array ?
      checked_native_array_element(field_type) : nullptr;
  const a_type_ptr leaf_type=inner!=nullptr && inner->type!=nullptr ?
      object_initializer_type(inner->type) : nullptr;
  const a_type_ptr leaf_original_type=inner!=nullptr && inner->orig_type!=nullptr ?
      object_initializer_type(inner->orig_type) : nullptr;
  const auto address_base_class=[](a_constant_ptr value)->unsigned {
    if(value==nullptr || value->kind!=ck_address) return 0;
    const auto &address=value->variant.address;
    if(address.kind==abk_variable) return 1;
    if(address.kind==abk_routine) return 2;
    if(address.kind==abk_constant) return 3;
    if(address.kind==abk_temporary) return 4;
    return 99;
  };
  const bool target_present=first_address_leaf &&
      ((inner->variant.address.kind==abk_variable &&
        inner->variant.address.variant.variable!=nullptr) ||
       (inner->variant.address.kind==abk_routine &&
        inner->variant.address.variant.routine!=nullptr) ||
       ((inner->variant.address.kind==abk_constant ||
         inner->variant.address.kind==abk_temporary) &&
        inner->variant.address.variant.constant!=nullptr));
  // This diagnosis recomputes one source-owned leaf and its complete
  // designated array into temporary in-memory buffers. Only booleans,
  // structural kinds and counts leave the native bridge; no bytes or
  // target identity escape, and normal emission stays unchanged.
  const a_routine_ptr source_routine=
      first_address_leaf && inner->variant.address.kind==abk_routine ?
      inner->variant.address.variant.routine : nullptr;
  const a_type_ptr source_routine_type=source_routine!=nullptr ?
      object_initializer_type(source_routine->type) : nullptr;
  bool isolated_leaf_ok=false;
  bool isolated_array_ok=false;
  size_t isolated_leaf_relocs=0;
  size_t isolated_array_relocs=0;
  unsigned array_items=0;
  unsigned array_kind_mask=0;
  if (inner!=nullptr && array_element!=nullptr &&
      native_image_size_fits(array_element->size)) {
    std::vector<uint8_t> isolated(static_cast<size_t>(array_element->size),0);
    NativeAggregateRelocations relocations;
    isolated_leaf_ok=constant_initializer_image(
        inner,array_element,0,isolated,0,&relocations);
    isolated_leaf_relocs=relocations.size();
  }
  if (field_type!=nullptr && field_type->kind==tk_array &&
      second!=nullptr && second->kind==ck_aggregate) {
    std::string encoded;
    NativeAggregateRelocations relocations;
    isolated_array_ok=aggregate_initializer_image(
        second,field_type,encoded,&relocations);
    isolated_array_relocs=relocations.size();
    a_constant_ptr node=second->variant.aggregate.first_constant;
    for(;node!=nullptr && array_items<32;node=node->next) {
      const unsigned kind=static_cast<unsigned>(node->kind);
      if(kind<32) array_kind_mask|=1u<<kind;
      ++array_items;
    }
  }
  ++weak_image_diagnostic_count;
  std::fprintf(stderr,
      "EDG_WEAK_STATIC_IMAGE_DIAG type_class=%u bytes=%llu align=%llu root_kind=%u first_kind=%u second_kind=%u nested_kind=%u root_dynamic=%u first_designator=%u first_repeat=%u first_address=%u first_nested=%u field_designator=%u generic_designator=%u chosen_type_class=%u chosen_bytes=%llu chosen_align=%llu chosen_bitfield=%u selected_first_kind=%u selected_second_kind=%u selected_dynamic=%u selected_value_class=%u array_elem_class=%u array_elem_bytes=%llu array_count=%llu leaf_type_class=%u leaf_original_class=%u leaf_implicit_cast=%u leaf_explicit_cast=%u address_base_class=%u address_zero_offset=%u address_one_past=%u address_subobject=%u address_reflection=%u address_target_present=%u word_type_identity=%u routine_type_class=%u routine_generated=%u isolated_leaf_ok=%u isolated_leaf_relocs=%u isolated_array_ok=%u isolated_array_relocs=%u array_items=%u array_kind_mask=%u\n",
      type_class(ty),
      static_cast<unsigned long long>(ty!=nullptr ? ty->size : 0),
      static_cast<unsigned long long>(ty!=nullptr ? ty->alignment : 0),
      static_cast<unsigned>(root->kind),
      first!=nullptr ? static_cast<unsigned>(first->kind) : 0u,
      second!=nullptr ? static_cast<unsigned>(second->kind) : 0u,
      nested!=nullptr ? static_cast<unsigned>(nested->kind) : 0u,
      root->kind==ck_aggregate && root->variant.aggregate.has_dynamic_init_component ? 1u : 0u,
      designated ? 1u : 0u,
      first!=nullptr && first->kind==ck_init_repeat ? 1u : 0u,
      first!=nullptr && first->kind==ck_address ? 1u : 0u,
      first!=nullptr && first->kind==ck_aggregate ? 1u : 0u,
      field_designator ? 1u : 0u,
      designated && first->variant.designator.is_generic ? 1u : 0u,
      type_class(field_type),
      static_cast<unsigned long long>(field_type!=nullptr?field_type->size:0),
      static_cast<unsigned long long>(field_type!=nullptr?field_type->alignment:0),
      selected!=nullptr && selected->is_bit_field ? 1u : 0u,
      inner!=nullptr ? static_cast<unsigned>(inner->kind) : 0u,
      next_inner!=nullptr ? static_cast<unsigned>(next_inner->kind) : 0u,
      second!=nullptr && second->kind==ck_aggregate &&
          second->variant.aggregate.has_dynamic_init_component ? 1u : 0u,
      type_class(second!=nullptr && second->type!=nullptr ?
          object_initializer_type(second->type):nullptr),
      type_class(array_element),
      static_cast<unsigned long long>(array_element!=nullptr?array_element->size:0),
      static_cast<unsigned long long>(field_type!=nullptr && field_type->kind==tk_array ?
          field_type->variant.array.variant.number_of_elements:0),
      type_class(leaf_type),
      type_class(leaf_original_type),
      inner!=nullptr && inner->implicit_cast ? 1u : 0u,
      inner!=nullptr && inner->explicit_cast_applied ? 1u : 0u,
      address_base_class(inner),
      first_address_leaf && inner->variant.address.offset==0 ? 1u : 0u,
      first_address_leaf && inner->variant.address.one_past_the_end ? 1u : 0u,
      first_address_leaf && inner->variant.address.subobject_path!=nullptr ? 1u : 0u,
      first_address_leaf && inner->variant.address.is_object_reflection ? 1u : 0u,
      target_present ? 1u : 0u,
      array_element!=nullptr && leaf_type==array_element ? 1u : 0u,
      type_class(source_routine_type),
      source_routine!=nullptr && source_routine->compiler_generated ? 1u : 0u,
      isolated_leaf_ok ? 1u : 0u,
      static_cast<unsigned>(isolated_leaf_relocs),
      isolated_array_ok ? 1u : 0u,
      static_cast<unsigned>(isolated_array_relocs),
      array_items,
      array_kind_mask);
}
// Variable references need their declared type even if the symbol is
// reached before the file-scope declaration list.
static uint32_t emit_variable_type(a_variable_ptr var);
static uint32_t emit_routine_type(a_routine_ptr routine);
static void emit_statements(a_statement_ptr head, const std::string &function,
                            const std::string &parent, const std::string &edge,
                            bool single = false);

// A bounded structural snapshot of function statement trees. The path is
// sequence-indexed, so parents can be recovered without exporting IL pointers.
// Each expression receives a local path and parent path. Operation operands
// are traversed in EDG list order. Non-operation kinds remain opaque.
// Copy the exact EDG-host IEEE image, not the approximate value returned by
// floating conversion routines. EDG's float_pt.c stores standard binary32
// and binary64 values in the first bytes of an_internal_float_value.
static bool standard_float_image(a_constant_ptr c, a_type_ptr ty,
                                 uint32_t &width, uint64_t &bits)
{
  if (c == nullptr || ty == nullptr || c->kind != ck_float ||
      ty->kind != tk_float || !TARG_HAS_IEEE_FLOATING_POINT ||
      !std::numeric_limits<float>::is_iec559 ||
      !std::numeric_limits<double>::is_iec559) return false;
  if (ty->variant.float_kind == fk_float && ty->size == 4 &&
      sizeof(float) == 4) {
    uint32_t raw = 0;
    std::memcpy(&raw, &c->variant.float_value, sizeof(raw));
    width = 32;
    bits = raw;
    return true;
  }
  if (ty->variant.float_kind == fk_double && ty->size == 8 &&
      sizeof(double) == 8) {
    uint64_t raw = 0;
    std::memcpy(&raw, &c->variant.float_value, sizeof(raw));
    width = 64;
    bits = raw;
    return true;
  }
  return false;
}
// Exact x87 80-bit image of an EDG long-double constant. EDG stores the
// target-format value in an_internal_float_value bytes; for little-endian
// 80-bit target long double the first ten bytes are the exact little-endian
// x87 value and the remaining bytes are padding. Never round-trip through a
// host floating value. Other targets emit nothing and consumers fail closed.
static bool x87_long_double_image(a_constant_ptr c, a_type_ptr ty,
                                  uint64_t &low, uint64_t &high)
{
  if (!TARG_HAS_IEEE_FLOATING_POINT || !host_little_endian ||
      targ_ldbl_mant_dig != 64 || targ_sizeof_long_double != 16 ||
      c == nullptr || ty == nullptr || c->kind != ck_float ||
      ty->kind != tk_float || ty->variant.float_kind != fk_long_double ||
      ty->size != 16 || ty->alignment != 16) return false;
  low = 0;
  for (unsigned i = 0; i < 8; ++i)
    low |= static_cast<uint64_t>(c->variant.float_value.bytes[i]) << (8 * i);
  high = static_cast<uint64_t>(c->variant.float_value.bytes[8]) |
         (static_cast<uint64_t>(c->variant.float_value.bytes[9]) << 8);
  return true;
}
static uint32_t native_eh_owner_id(const void *owner)
{
  if (owner==nullptr || current_dynamic_init_routine==0) return 0;
  auto it=current_eh_owner_ids.find(owner);
  if (it==current_eh_owner_ids.end()) {
    if (current_eh_owner_ids.size()>=std::numeric_limits<uint32_t>::max()) {
      report_incomplete_snapshot();return 0;
    }
    it=current_eh_owner_ids.emplace(owner,
        static_cast<uint32_t>(current_eh_owner_ids.size()+1)).first;
  }
  return it->second;
}

// Preserve the original EDG *nonportable* EH action kind and expression
// identity. A native kind is an IL fact, not an Itanium execution ABI.
// The full portable-C backend has no such discriminant and emits no event.
static void emit_retained_eh_construct(
    an_expr_node_ptr node, const std::string &function,
    const std::string &statement, uint32_t role, const std::string &path)
{
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
  if (node != nullptr && node->kind == enk_lowered_eh_construct) {
    emit_record(RECORD_NATIVE_RETAINED_EH_CONSTRUCT,
        {txt(function),txt(statement),num(role),txt(path),
         num(static_cast<unsigned>(node->kind)),
         num(static_cast<unsigned>(node->variant.lowered_eh.kind))});
    const auto &eh=node->variant.lowered_eh;
    // Retain actual pointer targets, including references emitted before
    // their declaration. Never infer the catch from lexical nesting.
    bool has_target=true;
    uint32_t target=0;
    a_routine_ptr target_routine=nullptr;
    switch (eh.kind) {
      case leck_caught_object_address:
        target=native_eh_owner_id(eh.variant.caught_object_handler);break;
      case leck_catch_epilogue:
        target=native_eh_owner_id(eh.variant.epilogue_handler);break;
      case leck_try_epilogue:
        target=native_eh_owner_id(eh.variant.epilogue_try_block);break;
      case leck_function_prologue:
        if (eh.variant.prologue_info!=nullptr)
          target_routine=eh.variant.prologue_info->routine;
        break;
      case leck_function_epilogue:
        target_routine=eh.variant.epilogue_routine;break;
      default: has_target=false;break;
    }
    if (target_routine!=nullptr) {
      target=emit_symbol(target_routine,1,
          declaration_name(target_routine->source_corresp,true,true));
      emit_routine_type(target_routine);
    }
    if (has_target) {
      if (target==0 || current_dynamic_init_routine==0) {
        report_incomplete_snapshot();return;
      }
      emit_record(RECORD_NATIVE_EH_ACTION_TARGET,
          {txt(function),txt(statement),num(role),txt(path),
           num(current_dynamic_init_routine),num(target)});
    }
    // Preserve the active union arm; a null pointer is not an unresolved ID.
    if (eh.kind==leck_cleanup_state || eh.kind==leck_unreachable_cleanup_state
#if !GENERATE_EH_TABLES
        || eh.kind==leck_initialization_completed
#endif
        ) {
      if (current_dynamic_init_routine==0) {
        report_incomplete_snapshot(); return;
      }
#if GENERATE_EH_TABLES
      emit_record(RECORD_NATIVE_EH_CLEANUP_STATE,
          {txt(function),txt(statement),num(role),txt(path),
           num(current_dynamic_init_routine),num(1),
           num(static_cast<uint64_t>(eh.variant.cleanup_region_number)),
           absent(),absent()});
#else
      auto d=eh.kind==leck_initialization_completed ?
          eh.variant.dynamic_init : eh.variant.cleanup_ptr;
      const uint32_t id=native_dynamic_init_id(d);
      if (d!=nullptr && id==0) {report_incomplete_snapshot();return;}
      // Local-static guard entry: EDG sets
      // is_guard_var_for_local_static_var_init and variable to the
      // guard variable (lower_init.c add_local_static_guard_var_cleanup).
      // Export that variable and its stored spelling (the same string
      // emit_symbol exports on record 61); absent for ordinary entries.
      edgcpp_field guard_symbol=absent();
      edgcpp_field guard_link=absent();
      std::string guard_link_text;
      if (d!=nullptr && d->is_guard_var_for_local_static_var_init) {
        if (d->variable==nullptr) {report_incomplete_snapshot();return;}
        const uint32_t guard_id=emit_symbol(d->variable,2,
            declaration_name(d->variable->source_corresp,false));
        if (guard_id==0) {report_incomplete_snapshot();return;}
        guard_symbol=num(guard_id);
        if (d->variable->source_corresp.name!=nullptr &&
            d->variable->source_corresp.name[0]!='\0') {
          guard_link_text=d->variable->source_corresp.name;
          guard_link=txt(guard_link_text);
        }
      }
      emit_record(RECORD_NATIVE_EH_CLEANUP_STATE,
          {txt(function),txt(statement),num(role),txt(path),
           num(current_dynamic_init_routine),num(0),id ? num(id) : absent(),
           guard_symbol,guard_link});
#endif
    }
  }
#else
  (void)node; (void)function; (void)statement; (void)role; (void)path;
#endif
}

// Export the operands of one original enk_throw occurrence (record 123),
// keyed like record 118. A null supplement is a rethrow: every operand is
// absent, never inferred. The typeinfo symbol is EDG's own typeinfo
// variable for the (typeref-skipped) thrown type when lowering created
// one; this backend walk never creates IL, so it stays absent otherwise.
static void emit_native_eh_throw(
    an_expr_node_ptr node, const std::string &function,
    const std::string &statement, uint32_t role, const std::string &path)
{
  if (node == nullptr || node->kind != enk_throw) return;
  const auto tsp = node->variant.throw_info;
  bool has_thrown = false;
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
  has_thrown = tsp != nullptr && tsp->expr != nullptr;
#endif
  if (!has_thrown && tsp != nullptr)
    has_thrown = dynamic_init_expression_children(tsp->dynamic_init).first != nullptr;
  uint32_t type_id = 0, typeinfo = 0, destructor = 0;
  if (tsp != nullptr && tsp->type != nullptr) {
    type_id = emit_type(tsp->type, 0);
    if (type_id == 0) { report_incomplete_snapshot(); return; }
#if DO_IL_LOWERING
    a_type_ptr t = object_initializer_type(tsp->type);
    if (t != nullptr && t->typeinfo_var != nullptr) {
      a_variable_ptr v = t->typeinfo_var;
      const char *raw = source_name(v->source_corresp);
      typeinfo = emit_symbol(v, 2, raw != nullptr ?
          declaration_name(v->source_corresp, false) : "<throw-typeinfo>");
      if (typeinfo == 0 || emit_variable_type(v) == 0) {
        report_incomplete_snapshot(); return;
      }
    }
#endif
  }
  if (tsp != nullptr && tsp->destructor != nullptr) {
    a_routine_ptr r = tsp->destructor;
    const char *raw = source_name(r->source_corresp);
    destructor = emit_symbol(r, 1, raw != nullptr ?
        declaration_name(r->source_corresp, true, true) : "<throw-destructor>");
    if (destructor == 0) { report_incomplete_snapshot(); return; }
    emit_routine_type(r);
  }
  emit_record(RECORD_NATIVE_EH_THROW,
      {txt(function),txt(statement),num(role),txt(path),
       has_thrown ? txt(path + ".0") : absent(),
       type_id ? num(type_id) : absent(),
       typeinfo ? num(typeinfo) : absent(),
       destructor ? num(destructor) : absent()});
}

// Export native variant-specific information after its original node.
// The context identifies the owning tree, without overloading ordinary
// operation discriminants or substituting a type operand for its result type.
// Preserve EDG's symbolic address without converting it to host pointer bits.
struct NativeSymbolAddress {
  uint32_t symbol = 0;
  int64_t offset = 0;
  bool routine = false;
};
static NativeSymbolAddress native_symbol_address(a_constant_ptr constant,
                                                  bool plain_object_only)
{
  if (constant == nullptr || constant->kind != ck_address) return {};
  const auto &address = constant->variant.address;
  if (address.is_object_reflection) return {};
  if (address.kind == abk_routine && address.variant.routine != nullptr &&
      address.offset == 0) {
    auto target = address.variant.routine;
    return {emit_symbol(target,1,
        declaration_name(target->source_corresp,true,true)),0,true};
  }
  if (address.kind != abk_variable || address.variant.variable == nullptr ||
      (plain_object_only && (address.one_past_the_end ||
                            address.subobject_path != nullptr))) return {};
  int64_t delta=0;
  if (!native_address_offset(constant,delta)) return {};
  auto target = address.variant.variable;
  const auto id = emit_symbol(target,2,
      declaration_name(target->source_corresp,false));
  emit_variable_type(target);
  return {id,delta,false};
}

static bool initializer_address_leaf(a_constant_ptr c,uint32_t &symbol,
    int64_t &offset,bool &routine)
{
  if (c==nullptr || c->kind!=ck_address) return false;
  const auto address=native_symbol_address(c,false);
  if (address.symbol==0) return false;
  symbol=address.symbol;
  offset=address.offset;
  routine=address.routine;
  return true;
}

static void emit_expression_variant(an_expr_node_ptr node, uint32_t context,
    const std::string &function, const std::string &statement,
    uint32_t owner, uint32_t position, const std::string &path)
{
  // Preserve supplemental statement-expression subtrees in their own
  // structural graph, separate from ordinary executable statements.
  if (context != 0 && node->kind == enk_statement) {
    emit_supplemental_block(node->variant.statement,
        {{context==1 ? current_dynamic_init_routine : owner,position,context+3,
          statement,path},"",path,false});
  }
  emit_expression_string_image(node,context,function,statement,owner,position,path);
  if (node->kind == enk_constant) {
    auto constant = node->variant.constant.ptr;
    const auto address = native_symbol_address(constant,false);
    if (address.symbol != 0) {
      const auto type = emit_type(node->type,0);
      const auto &native = constant->variant.address;
      const uint32_t flags = (address.routine ? 1u : 0u) |
          (native.one_past_the_end ? 2u : 0u) |
          (native.subobject_path != nullptr ? 4u : 0u);
      if (type != 0)
        emit_record(122,{num(context),context<2 ? txt(function) : absent(),
            context<2 ? txt(statement) : absent(),context>=2 ? num(owner) : absent(),
            num(position),txt(path),num(type),num(address.symbol),
            num(static_cast<unsigned>(node->kind)),signed_num(address.offset),num(flags)});
    }
  }
  uint32_t variant = 0;
  edgcpp_field payload = absent();
  switch (node->kind) {
    case enk_constant: {
      // Record 107 uses an unsigned wire carrier; preserve exact integer
      // and IEEE payload bits without numeric conversion.
      auto constant = node->variant.constant.ptr;
      uint32_t width = 0;
      uint64_t bits = 0;
      if (standard_float_image(constant, node->type, width, bits)) {
        variant = width == 32 ? 9 : 10;
        payload = num(bits);
      } else {
        payload = expression_integer_payload(node);
        variant = payload.tag == WIRE_SIGNED ? 8 : 7;
        if (payload.tag == WIRE_SIGNED) payload.tag = WIRE_UNSIGNED;
      }
      break;
    }
    case enk_builtin_operation:
      variant = 1;
      payload = num(static_cast<unsigned>(node->variant.builtin_operation.kind));
      break;
#if BUILTIN_FUNCTIONS_ENABLED
    case enk_builtin_choose_expr: {
      // il_def.h: exactly three original operands. c_gen_be.c selects
      // operand two or three, so a truncated chain is not a valid snapshot
      // even when children_of and its count agree on that truncation.
      const auto first = node->variant.builtin_choose_expr.operands;
      const auto second = first == nullptr ? nullptr : first->next;
      const auto third = second == nullptr ? nullptr : second->next;
      if (third == nullptr || third->next != nullptr) {
        report_incomplete_snapshot();
        return;
      }
      variant = 2;
      payload = num(node->variant.builtin_choose_expr.choose_first ? 1 : 0);
      break;
    }
#endif
    case enk_c11_generic: {
      // il_def.h: result points into the original operand list, not to a
      // copy and not to its controlling expression or a type operand.
      const auto result = node->variant.c11_generic.result;
      if (result == nullptr || result->kind == enk_type_operand) {
        report_incomplete_snapshot();
        return;
      }
      std::size_t generic_count=0;
      if (!native_next_count(node->variant.c11_generic.operands,generic_count)) return;
      unsigned ordinal = 0;
      unsigned selected = 0;
      for (auto child = node->variant.c11_generic.operands;
           child != nullptr; child = child->next, ++ordinal) {
        if (child == result) {
          if (ordinal == 0 || selected != 0) {
            report_incomplete_snapshot();
            return;
          }
          selected = ordinal;
        }
      }
      if (selected == 0) { report_incomplete_snapshot(); return; }
      variant = 6;
      payload = num(selected);
      break;
    }
    case enk_type_operand: {
      variant = 3;
      const uint32_t type = emit_type(node->variant.type_operand.type, 0);
      if (type != 0) payload = num(type);
      break;
    }
    case enk_sizeof:
    case enk_datasizeof:
    case enk_alignof: {
      variant = 4;
      if (node->variant.sizeof_info.is_type) {
        const uint32_t type = emit_type(node->variant.sizeof_info.variant.type, 0);
        if (type == 0) { report_incomplete_snapshot(); return; }
        payload = num(type);
      }
      break;
    }
    case enk_temp_init:
    case enk_lambda:
    case enk_initializer: {
      variant = 5;
      const a_dynamic_init_ptr init = node->kind == enk_initializer ?
          node->variant.initializer.dyn_init : node->variant.init.dynamic_init;
      if (init == nullptr) { report_incomplete_snapshot(); return; }
      // Encode the original initialization kind and presence facts only.
      // A missing flag is not a lifetime or storage-duration certificate.
      uint32_t flags = (init->static_temp ? 1u : 0u) |
          (init->is_compound_literal ? 2u : 0u) |
          (init->is_partially_initialized ? 4u : 0u) |
          (init->destructor != nullptr ? 8u : 0u) |
          (init->lifetime != nullptr ? 16u : 0u) |
          (init->init_expr_lifetime != nullptr ? 32u : 0u) |
          (init->variable != nullptr ? 64u : 0u);
      payload = num(static_cast<unsigned>(init->kind) | (flags << 8));
      if (context<2)
        emit_dynamic_init_identity(init,context+3,position,statement+":"+path);
      else if (context==3)
        emit_dynamic_init_identity(init,6,position,path);
      else if (context==2)
        emit_file_init_identity(init,2,owner,"",0,path);
      emit_initializer_constant_root(init,
          {context<2 ? current_dynamic_init_routine : owner,
           position,context+3,statement,path});
      break;
    }
    default: return;
  }
  emit_record(RECORD_NATIVE_EXPRESSION_VARIANT,
      {num(context), context < 2 ? txt(function) : absent(),
       context < 2 ? txt(statement) : absent(),
       context >= 2 ? num(owner) : absent(), num(position), txt(path),
       num(static_cast<unsigned>(node->kind)), num(variant), payload});
}

static bool emit_expr_node(an_expr_node_ptr node, const std::string &function,
                      const std::string &stmt_path, const std::string &path,
                      const std::string &parent)
{
  emit_expression_source(function, stmt_path, 0, path, node->position);
  const unsigned op = node->kind == enk_operation ?
      static_cast<unsigned>(node->variant.operation.kind) : 0;
  const unsigned ty = node->type == nullptr ? 0 :
      static_cast<unsigned>(node->type->kind);
  const auto reference = emit_expression_reference(node);
  const auto &referenced = reference.name;
  const uint32_t symbol = reference.symbol;
  // Report target type layout only when EDG has a complete nonzero-sized type.
  const bool layout_known = node->type != nullptr &&
                             !node->type->incomplete && node->type->size != 0;
  const bool has_constant = node->kind == enk_constant &&
      node->variant.constant.ptr != nullptr;
  auto integer = expression_integer_payload(node);
  // The ordinary expression schema historically uses an i64 bit carrier.
  // Preserve its tag and all 64 bits without narrowing unsigned constants.
  if (integer.tag == WIRE_UNSIGNED) integer.tag = WIRE_SIGNED;
  a_type_ptr related_type = nullptr;
  unsigned relationship = 0; // 1=pointee, 2=element, 3=return
  if (node->type != nullptr) {
    if (node->type->kind == tk_pointer) {
      related_type = node->type->variant.pointer.type;
      relationship = 1;
    } else if (node->type->kind == tk_array) {
      related_type = node->type->variant.array.element_type;
      relationship = 2;
    } else if (node->type->kind == tk_routine) {
      related_type = node->type->variant.routine.return_type;
      relationship = 3;
    }
  }
  const uint32_t type_id = emit_type(node->type, 0);
  // M14: path-keyed constant-expression IEEE image (wire event 58).
  uint32_t fp_width = 0;
  uint64_t fp_bits = 0;
  if (has_constant && type_id != 0 &&
      standard_float_image(node->variant.constant.ptr, node->type,
                           fp_width, fp_bits)) {
    emit_record(58, {txt(function), txt(stmt_path), txt(path),
                     num(type_id), num(fp_width), num(fp_bits)});
  }
  uint64_t ld_low = 0, ld_high = 0;
  if (has_constant && type_id != 0 &&
      x87_long_double_image(node->variant.constant.ptr, node->type,
                            ld_low, ld_high)) {
    emit_record(RECORD_LONG_DOUBLE_CONSTANT,
                {txt(function), txt(stmt_path), txt(path),
                 num(type_id), num(ld_low), num(ld_high)});
  }
  if (has_constant) {
    const auto address = native_symbol_address(node->variant.constant.ptr,false);
    if (address.symbol != 0) {
      if (address.routine)
        emit_record(55,{txt(function),txt(stmt_path),txt(path),num(address.symbol)});
      else
        emit_record(48,{txt(function),txt(stmt_path),txt(path),
                        num(address.symbol),signed_num(address.offset)});
    }
  }
  emit_record(6, {txt(function), txt(stmt_path), txt(path),
                  parent.empty() ? absent() : txt(parent),
                  node->kind == enk_operation ? num(op) : absent(),
                  node->type != nullptr ? num(ty) : absent(),
                  referenced.empty() ? absent() : txt(referenced),
                  layout_known ? num(node->type->size) : absent(),
                  layout_known ? num(node->type->alignment) : absent(),
                  has_constant ? num(node->variant.constant.ptr->kind) : absent(),
                  integer,
                  relationship ? num(relationship) : absent(),
                  related_type ? num(related_type->kind) : absent(),
                  type_id ? num(type_id) : absent(),
                  symbol ? num(symbol) : absent()},
              static_cast<uint32_t>(node->kind));
  emit_expression_variant(node,0,function,stmt_path,0,0,path);
  emit_retained_eh_construct(node,function,stmt_path,0,path);
  emit_native_eh_throw(node,function,stmt_path,0,path);
  // EDG may wrap an illegal implicit C pointer conversion in eok_cast,
  // leaving only the converted result type visible to the call operand
  // validator (e.g. int** -> const int**). Preserve the original C pointer
  // TypeId, but ONLY for genuinely compiler-generated casts. User-written
  // explicit casts must retain their separate C semantics.
  if (node->kind == enk_operation &&
      node->variant.operation.kind == eok_cast &&
      node->compiler_generated && node->type != nullptr) {
    an_expr_node_ptr source = node->variant.operation.operands;
    if (source != nullptr && source->type != nullptr &&
        object_initializer_type(node->type) != nullptr &&
        object_initializer_type(source->type) != nullptr) {
      const auto target_type = object_initializer_type(node->type);
      const auto source_type = object_initializer_type(source->type);
      const uint32_t original = emit_type(source->type, 0);
      if (original != 0 && target_type->kind == tk_pointer &&
          source_type->kind == tk_pointer) {
        emit_record(RECORD_IMPLICIT_POINTER_CAST,
                    {txt(function), txt(stmt_path), txt(path), num(original)});
      }
      // GNU C permits some implicit conversions between like-sized vector
      // types. Retain the compiler-generated cast wrapper so explicit source
      // representation casts remain a distinct lowering path.
      if (original != 0 && target_type->kind == tk_vector &&
          source_type->kind == tk_vector) {
        emit_record(RECORD_NATIVE_IMPLICIT_VECTOR_CAST,
                    {txt(function), txt(stmt_path), txt(path), num(original)});
      }
    }
  }
  const unsigned call_offset = call_argument_offset(node);
  if (call_offset != 0) {
    // Event 18: call site (function, statement, expression path,
    // first argument operand index). The callee is always operand zero.
    emit_record(18, {txt(function), txt(stmt_path), txt(path), num(call_offset)});
    // Record 78 exports EDG's *original* member-call dispatch bit,
    // not a reconstructed Itanium virtual slot. After lowering, eok_call
    // may itself be the output of virtual dispatch, so kind=0 is
    // "ordinary or already lowered" rather than proof of nonvirtual.
    // 0=ordinary or lowered eok_call; 1=direct member-call node;
    // 2=pointer-to-member call (its runtime target may be virtual).
    uint32_t dispatch_kind = 0;
    uint32_t virtual_dispatch = 0;
    const an_expr_operator_kind original_op=node->variant.operation.kind;
    switch (original_op) {
      case eok_dot_member_call:
      case eok_points_to_member_call:
        dispatch_kind = 1;
        virtual_dispatch = node->variant.operation.is_virtual_call ? 1 : 0;
        break;
      case eok_dot_pm_call:
      case eok_points_to_pm_call:
        dispatch_kind = 2;
        break;
      default: break;
    }
    emit_record(RECORD_NATIVE_CALL_DISPATCH, {
        txt(function),txt(stmt_path),txt(path),
        num(static_cast<unsigned>(original_op)),
        num(dispatch_kind),num(virtual_dispatch)});
    // Event 77 is an *additional native-IL source ownership witness* for
    // the callee expression at this exact callsite. Classification:
    // 1 = direct EDG routine, 2 = exact ck_address/abk_routine constant,
    // 3 = otherwise indirect. Importantly 3 is NOT proof of virtual
    // dispatch or any vtable slot; standard C function pointers also
    // use this form. Keep exact type and source symbol where present.
    // A missing operand is an incomplete native snapshot, not a call.
    an_expr_node_ptr callee = node->variant.operation.operands;
    if (callee == nullptr) {
      report_incomplete_snapshot();
    } else {
      uint32_t form = 3, callee_symbol = 0;
      if (callee->kind == enk_routine &&
          callee->variant.routine.ptr != nullptr) {
        a_routine_ptr routine = callee->variant.routine.ptr;
        callee_symbol = emit_symbol(routine, 1,
            declaration_name(routine->source_corresp, true, true));
        form = 1;
      } else if (callee->kind == enk_constant &&
                 callee->variant.constant.ptr != nullptr &&
                 callee->variant.constant.ptr->kind == ck_address) {
        const auto &address = callee->variant.constant.ptr->variant.address;
        if (address.kind == abk_routine &&
            address.variant.routine != nullptr &&
            address.offset == 0 && !address.is_object_reflection) {
          a_routine_ptr routine = address.variant.routine;
          callee_symbol = emit_symbol(routine, 1,
              declaration_name(routine->source_corresp, true, true));
          form = 2;
        }
      }
      const uint32_t callee_type = emit_type(callee->type, 0);
      emit_record(RECORD_CALL_TARGET_PROVENANCE, {
          txt(function), txt(stmt_path), txt(path), num(form),
          callee_type ? num(callee_type) : absent(),
          callee_symbol ? num(callee_symbol) : absent()});
    }
  }
  // GNU ({...}) owns a real EDG statement subtree. Give each expression
  // occurrence a unique child edge under its enclosing statement so the
  // existing graph can validate and lower declarations in execution order.
  // Never turn a statement expression into a fake constant/value.
  if (node->kind == enk_statement) {
    std::string edge = "gnu" + path;
    for (char &c : edge) if (c == '.') c = '_';
    emit_statements(node->variant.statement, function, stmt_path, edge, true);
  }
  const auto children = children_of(node);
  // Count independently of emitted operands so a missing tail fails closed.
  uint32_t native_child_count = 0;
  std::size_t counted_children=0;
  if (!native_list_count(children.first,[&](an_expr_node_ptr n){
        return children.linked_list?n->next:nullptr;},counted_children)) return false;
  native_child_count=static_cast<uint32_t>(counted_children);
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
  if (node->kind == enk_lowered_eh_construct &&
      node->variant.lowered_eh.kind == leck_internal_try &&
      native_child_count != 2) {
    report_incomplete_snapshot();
    return false;
  }
#endif
  emit_record(RECORD_NATIVE_EXPRESSION_CHILD_COUNT,
              {txt(function), txt(stmt_path), txt(path), num(native_child_count)});
  return true;
}

// The two wire contexts share occurrence traversal, but retain independent
// node schemas and native operand-count witnesses.
static void emit_expr(an_expr_node_ptr root, const std::string &function,
                      const std::string &stmt_path, const std::string &path,
                      const std::string &parent)
{
  if (root == nullptr || current_callback == nullptr) return;
  if (!edg_bridge::walk_expression_tree(root,path,parent,
      children_of, [](an_expr_node_ptr n) { return n->next; },
      [&](an_expr_node_ptr n, const std::string &p, const std::string &owner) {
        return emit_expr_node(n,function,stmt_path,p,owner);
      })) report_incomplete_snapshot();
}

// EDG stores several control expressions outside a_statement::expr.
// Preserve their own operand trees with keys (function, statement, role, path).
// Roles: 1=for increment, 2=range test, 3=range increment.
static bool emit_control_expr_node(an_expr_node_ptr node, const std::string &function,
                              const std::string &statement, unsigned role,
                              const std::string &path, const std::string &parent)
{
  const uint32_t symbol = emit_expression_reference(node).symbol;
  const uint32_t type_id = emit_type(node->type, 0);
  emit_expression_source(function, statement, role, path, node->position);
  emit_record(27, {txt(function), txt(statement), num(role), txt(path),
                   parent.empty() ? absent() : txt(parent),
                   num(static_cast<unsigned>(node->kind)),
                   node->kind == enk_operation ?
                       num(static_cast<unsigned>(node->variant.operation.kind)) : absent(),
                   type_id ? num(type_id) : absent(),
                   symbol ? num(symbol) : absent()});
  emit_expression_variant(node,1,function,statement,0,role,path);
  emit_retained_eh_construct(node,function,statement,role,path);
  emit_native_eh_throw(node,function,statement,role,path);
  const auto children = children_of(node);
  uint32_t native_child_count = 0;
  std::size_t counted_children=0;
  if (!native_list_count(children.first,[&](an_expr_node_ptr n){
        return children.linked_list?n->next:nullptr;},counted_children)) return false;
  native_child_count=static_cast<uint32_t>(counted_children);
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
  if (node->kind == enk_lowered_eh_construct &&
      node->variant.lowered_eh.kind == leck_internal_try &&
      native_child_count != 2) {
    report_incomplete_snapshot();
    return false;
  }
#endif
  emit_record(RECORD_NATIVE_CONTROL_CHILD_COUNT,
              {txt(function),txt(statement),num(role),txt(path),num(native_child_count)});
  return true;
}

static void emit_control_expr(an_expr_node_ptr root, const std::string &function,
                              const std::string &statement, unsigned role,
                              const std::string &path, const std::string &parent)
{
  if (root == nullptr || current_callback == nullptr) return;
  if (!edg_bridge::walk_expression_tree(root,path,parent,
      children_of, [](an_expr_node_ptr n) { return n->next; },
      [&](an_expr_node_ptr n, const std::string &p, const std::string &owner) {
        return emit_control_expr_node(n,function,statement,role,p,owner);
      })) report_incomplete_snapshot();
}

// A dependent statement is a *single* IL node, whereas block.statements is
// a linked sequence. Never follow dependent->next into the enclosing list.
// Emit each symbol's declared type once, even if it is visible from
// multiple EDG scope lists or was referenced earlier by an expression.
// A compiler-inserted runtime helper may be referenced without appearing in
// the source namespace's routine list. Export its real EDG prototype on the
// first reference, and deduplicate with later scope traversal.
static uint32_t emit_routine_type(a_routine_ptr routine)
{
  if (routine == nullptr) return 0;
  const uint32_t type_id = emit_type(routine->type, 0);
  if (type_id != 0 && emitted_symbol_types.insert(routine).second) {
    const auto found = symbol_ids.find(routine);
    if (found != symbol_ids.end()) {
      emit_record(25, {num(found->second), num(type_id)});
    }
  }
  return type_id;
}

static uint32_t emit_variable_type(a_variable_ptr var)
{
  if (var == nullptr) return 0;
  const uint32_t type_id = emit_type(var->type, 0);
  if (type_id != 0 && emitted_symbol_types.insert(var).second) {
    // The caller has already registered this variable symbol.
    const auto found = symbol_ids.find(var);
    if (found != symbol_ids.end()) {
      emit_record(25, {num(found->second), num(type_id)});
    }
  }
  if (type_id != 0 && var->storage_class == sc_static &&
      source_name(var->source_corresp) == nullptr &&
      !var->source_corresp.is_local_to_function &&
      var->source_corresp.enclosing_routine == nullptr &&
      is_complex_or_vector_type(var->type)) {
    referenced_complex_temporaries.insert(var);
  }
  return type_id;
}

// The IL owns a function-scope tree independently of the statement tree.
// Walk only a routine's own scope region and retain parent relationships.
// The lifetime of all pointers is limited to the synchronous EDG callback.
// Runtime object lifetimes are not equivalent to lexical scopes.
// ID assignment and traversal are limited to one function's live IL region.
// Emit after lifetime discovery (destruction edges are emitted separately
// below, where the owning region is already indexed). Presence and lookup
// are separate: a non-null but not-yet-indexed lifetime is never null.
// Intern the original dynamic-init pointer once per routine, regardless of owner order.
static uint32_t native_dynamic_init_id(a_dynamic_init_ptr d)
{
  if (d==nullptr || current_dynamic_init_routine==0) return 0;
  auto found=current_dynamic_init_ids.find(d);
  if (found==current_dynamic_init_ids.end()) {
    if (current_dynamic_init_ids.size()>=std::numeric_limits<uint32_t>::max()) {
      report_incomplete_snapshot();return 0;
    }
    found=current_dynamic_init_ids.emplace(d,
        static_cast<uint32_t>(current_dynamic_init_ids.size()+1)).first;
  }
  return found->second;
}
static void emit_dynamic_init_identity(a_dynamic_init_ptr d, uint32_t context,
    uint32_t position, const std::string &path, uint32_t destruction_region)
{
  const uint32_t id=native_dynamic_init_id(d);
  if (id==0) return;
  const auto lifetime=current_lifetime_ids.find(d->lifetime);
  const auto expression=current_lifetime_ids.find(d->init_expr_lifetime);
  const unsigned flags=(d->lifetime!=nullptr ? 1u : 0u) |
      (d->init_expr_lifetime!=nullptr ? 2u : 0u) |
      (d->destructor!=nullptr ? 4u : 0u);
  emit_record(RECORD_NATIVE_DYNAMIC_INIT_IDENTITY,
      {num(current_dynamic_init_routine),num(context),num(position),
       path.empty() ? absent() : txt(path),
       context==2 ? num(destruction_region) : absent(),
       num(id),num(static_cast<unsigned>(d->kind)),num(flags),
       lifetime==current_lifetime_ids.end() ? absent() : num(lifetime->second),
       expression==current_lifetime_ids.end() ? absent() : num(expression->second),
       num(d->variable!=nullptr ? 1u : 0u)});
}

static bool emit_lifetime_node(an_object_lifetime_ptr lifetime,
                               uint32_t routine, uint32_t parent,
                               uint32_t id, bool native_child_edge)
{
  emit_record(38, {num(routine), num(id),
                   parent == std::numeric_limits<uint32_t>::max() ?
                       absent() : num(parent),
                   num(static_cast<unsigned>(lifetime->kind))});

  // Count independently of event-41 emission. Otherwise a lost final
  // destruction entry leaves a deceptively dense observed prefix.
  uint32_t native_destruction_count = 0;
  std::unordered_set<a_dynamic_init_ptr> count_seen;
  for (a_dynamic_init_ptr entry = lifetime->destructions;
       entry != nullptr ;
       entry = entry->next_in_destruction_list, ++native_destruction_count) {
    if (native_destruction_count==std::numeric_limits<uint32_t>::max() || !count_seen.insert(entry).second) {
      report_incomplete_snapshot();
      return false;
    }
  }
  emit_record(RECORD_NATIVE_LIFETIME_DESTRUCTION_COUNT,
              {num(routine),num(id),num(native_destruction_count)});
  // EDG orders this list in destruction order; preserve that order.
  unsigned position = 0;
  std::unordered_set<a_dynamic_init_ptr> seen;
  for (a_dynamic_init_ptr d = lifetime->destructions;
       d != nullptr && seen.insert(d).second;
       d = d->next_in_destruction_list) {
    uint32_t variable = 0, destructor = 0;
    if (d->variable != nullptr) {
      a_variable_ptr v = d->variable;
      const char *raw = source_name(v->source_corresp);
      variable = emit_symbol(v, 2, raw == nullptr ? "<destructible>" :
                             declaration_name(v->source_corresp, false));
      emit_variable_type(v);
    }
    if (d->destructor != nullptr) {
      a_routine_ptr r = d->destructor;
      destructor = emit_symbol(r, 1,
          declaration_name(r->source_corresp, true, true));
    }
    emit_dynamic_init_identity(d,2,position,"",id);
    emit_record(41, {num(routine), num(id), num(position++),
                     variable ? num(variable) : absent(),
                     destructor ? num(destructor) : absent()});
  }
  // Prove the EDG child list independently of event-38 subtree emission:
  // dropping an entire final subtree otherwise preserves dense lifetime IDs.
  uint32_t native_child_count = 0;
  std::unordered_set<an_object_lifetime_ptr> count_seen_children;
  for (an_object_lifetime_ptr child = lifetime->child_lifetime;
       child != nullptr;
       child = child->next, ++native_child_count) {
    if (native_child_count==std::numeric_limits<uint32_t>::max() ||
        child == lifetime || !count_seen_children.insert(child).second ||
        child->parent_lifetime != lifetime) {
      report_incomplete_snapshot();
      return false;
    }
  }
  // Scope fallback can preserve a parent_lifetime pointer without
  // discovering this node through that parent's child_lifetime list.
  // Report the *traversal edge* separately from the exported parent.
  emit_record(RECORD_NATIVE_LIFETIME_CHILD_COUNT,
              {num(routine), num(id), num(native_child_count),
               num(native_child_edge ? 1u : 0u)});
  return true;
}

static void emit_lifetime_tree(an_object_lifetime_ptr lifetime,
                               uint32_t routine, uint32_t parent)
{
  if (lifetime == nullptr || current_callback == nullptr) return;
  // The routine root, static root and lexical fallback may legitimately
  // discover the same lifetime. A repeated *child edge* is not a new root.
  if (!edg_bridge::walk_scope_forest_root(
          lifetime, parent, current_lifetime_ids,
          [](an_object_lifetime_ptr node) { return node->child_lifetime; },
          [](an_object_lifetime_ptr node) { return node->next; },
          [&](an_object_lifetime_ptr node, uint32_t id, uint32_t owner,
              bool child_edge) {
            return emit_lifetime_node(node, routine, owner, id, child_edge);
          })) {
    report_incomplete_snapshot();
  }
}

static void prepare_lifetimes(a_scope_ptr body, uint32_t routine)
{
  current_lifetime_ids.clear();
  if (body == nullptr || body->kind != sck_function) return;
  emit_lifetime_tree(body->lifetime, routine,
                     std::numeric_limits<uint32_t>::max());
  emit_lifetime_tree(body->variant.routine.lifetime_of_local_static_vars,
                     routine, std::numeric_limits<uint32_t>::max());
  // A scope's lifetime can be distinct from its parent's lifetime
  // (e.g., after labels, temporaries and special static regions).
  std::vector<a_scope_ptr> pending{body};
  std::unordered_set<a_scope_ptr> visited;
  while (!pending.empty()) {
    a_scope_ptr scope = pending.back();
    pending.pop_back();
    if (scope == nullptr || !visited.insert(scope).second) continue;
    if (scope->lifetime != nullptr &&
        current_lifetime_ids.find(scope->lifetime) == current_lifetime_ids.end()) {
      unsigned parent = std::numeric_limits<uint32_t>::max();
      auto prior = current_lifetime_ids.find(scope->lifetime->parent_lifetime);
      if (prior != current_lifetime_ids.end()) parent = prior->second;
      emit_lifetime_tree(scope->lifetime, routine, parent);
    }
    std::size_t child_count=0;
    if (!native_next_count(scope->scopes,child_count)) return;
    for (a_scope_ptr child = scope->scopes;
         child != nullptr; child = child->next) {
      pending.push_back(child);
    }
  }
}

static void emit_global_storage_records(a_variable_ptr v, uint32_t symbol_id,
                                        const std::string &name,
                                        bool force_local);
static void emit_static_aggregate_image(a_constant_ptr root, a_type_ptr type,
                                        uint32_t symbol_id,
                                        a_variable_ptr v);

static bool emit_local_scope(a_scope_ptr scope, uint32_t routine,
                             a_routine_ptr source_owner,
                             const std::string &function, uint32_t id,
                             uint32_t parent,
                             std::unordered_set<a_variable_ptr> &seen_locals)
{
  const auto known_path = scope_statement_paths.find(scope);
  emit_record(30, {num(routine), num(id),
                   parent == std::numeric_limits<uint32_t>::max() ?
                       absent() : num(parent),
                   num(static_cast<unsigned>(scope->kind)),
                   known_path == scope_statement_paths.end() ?
                       absent() : txt(known_path->second)});
  const auto region = current_lifetime_ids.find(scope->lifetime);
  if (scope->lifetime != nullptr && region == current_lifetime_ids.end()) {
    report_incomplete_snapshot();
  }
  // The scope owns a nullable lifetime link even if no event 39 follows.
  // An absent witness is not interchangeable with an omitted event 39.
  emit_record(RECORD_NATIVE_SCOPE_LIFETIME_ADMISSION,
              {num(routine),num(id),
               region == current_lifetime_ids.end() ?
                   absent() : num(region->second)});
  if (region != current_lifetime_ids.end()) {
    emit_record(39, {num(routine), num(id), num(region->second)});
  }

  // Independently walk EDG's two native local-variable lists before
  // exporting any event-31 declarations. The two lists may alias and
  // variables may already belong to an earlier scope: count each
  // declaration only where event 31 will first emit it.
  uint32_t native_local_count = 0;
  std::unordered_set<a_variable_ptr> native_scope_locals;
  for (unsigned group = 0; group < 2; ++group) {
    a_variable_ptr first = group == 0 ?
        scope->nonstatic_variables : scope->variables;
    std::unordered_set<a_variable_ptr> native_list_seen;
    a_variable_ptr var = first;
    for (; var != nullptr; var = var->next) {
      if (!native_list_seen.insert(var).second) {
        report_incomplete_snapshot();
        return false;
      }
      if (!var->is_parameter && !var->is_this_parameter &&
          seen_locals.find(var) == seen_locals.end() &&
          native_scope_locals.insert(var).second) {
        if (native_local_count==std::numeric_limits<uint32_t>::max()) {
          report_incomplete_snapshot();return false;
        }
        ++native_local_count;
      }
    }
    if (var != nullptr) {
      report_incomplete_snapshot();
      return false;
    }
  }
  emit_record(RECORD_NATIVE_SCOPE_LOCAL_COUNT,
              {num(routine),num(id),num(native_local_count)});
  for (unsigned group = 0; group < 2; ++group) {
    a_variable_ptr first = group == 0 ?
        scope->nonstatic_variables : scope->variables;
    for (a_variable_ptr var = first; var != nullptr;
         var = var->next) {
      if (var->is_parameter || var->is_this_parameter ||
          !seen_locals.insert(var).second) continue;
      const char *raw_name = source_name(var->source_corresp);
      const std::string name = function + "::" +
          (raw_name == nullptr ? "<local>" : raw_name);
      const uint32_t symbol = emit_symbol(var, 2, name);
      const uint32_t ty = emit_variable_type(var);
      if (symbol == 0 || ty == 0) continue;
      // Diagnostic ONLY, enabled by the exclusive compiler-ci oracle.
      // EDG's a_source_correspondence explicitly owns local-to-function
      // and enclosing_routine metadata; never infer routine ownership
      // from a symbol spelling, memory address, or a generic scope list.
      // The ordinary wire and C++ admission checks are unchanged.
      if (std::getenv("EDGCPP_DIAG_SOURCE_LOCALS") != nullptr &&
          !C_mode() && raw_name == nullptr && var->type != nullptr &&
          (var->type->kind == tk_class || var->type->kind == tk_struct) &&
          var->type->size >= 128) {
        ResolvedSource source_position{};
        const bool has_position =
            resolve_source(var->source_corresp.decl_position, source_position);
        ResolvedSource type_source_position{};
        const bool has_type_position = resolve_source(
            var->type->source_corresp.decl_position, type_source_position);
        const char *source_type_name =
            source_name(var->type->source_corresp);
        // Distinguish the precise EDG *structural* reason this type
        // cannot enter the existing concrete-class semantic API. The
        // template/nonreal cases must never invoke is_pod_class().
        a_symbol_ptr class_tag = symbol_for(var->type);
        const bool class_tag_valid = class_tag != nullptr &&
            class_tag->kind == sk_class_or_struct_tag;
        const auto *class_supplement = class_tag_valid ?
            class_symbol_supp(class_tag) : nullptr;
        std::fprintf(stderr,
            "EDG_NATIVE_SCOPE_OWNER function=%s local_symbol=%u class_bytes=%lu "
            "scope_kind=%u source_local=%u owner_present=%u owner_matches=%u "
            "parent_present=%u parent_matches=%u position_present=%u "
            "type_position_present=%u source_list=%u init_kind=%u "
            "explicit_init=%u type_name=%s nonreal_class=%u "
            "concrete_root=%u generated=%u storage_class=%u "
            "class_tag_present=%u class_tag_kind=%u class_supplement=%u "
            "class_template=%u class_incomplete=%u extra_info_present=%u "
            "supp_scope=%u supp_routines=%u supp_variables=%u supp_bases=%u "
            "supp_field_init=%u supp_assoc_template=%u supp_generated=%u "
            "tagless_storage_only=%u local_used=%u "
            "address_taken=%u variable_nonreal=%u prototype_instance=%u "
            "diagnostic_only=true\n",
            function.c_str(), symbol,
            static_cast<unsigned long>(var->type->size),
            static_cast<unsigned>(scope->kind),
            var->source_corresp.is_local_to_function ? 1u : 0u,
            var->source_corresp.enclosing_routine != nullptr ? 1u : 0u,
            var->source_corresp.enclosing_routine == source_owner ? 1u : 0u,
            var->source_corresp.parent_scope != nullptr ? 1u : 0u,
            var->source_corresp.parent_scope == scope ? 1u : 0u,
            has_position ? 1u : 0u,
            has_type_position ? 1u : 0u,
            group, // 0: nonstatic_variables, 1: variables.
            static_cast<unsigned>(var->init_kind),
            var->has_explicit_initializer ? 1u : 0u,
            source_type_name != nullptr ? source_type_name : "<none>",
            var->type->variant.class_struct_union.is_nonreal_class ? 1u : 0u,
            supported_concrete_class_proof_root(var->type) ? 1u : 0u,
            var->compiler_generated ? 1u : 0u,
            static_cast<unsigned>(var->storage_class),
            class_tag != nullptr ? 1u : 0u,
            class_tag != nullptr ? static_cast<unsigned>(class_tag->kind) : 0u,
            class_supplement != nullptr ? 1u : 0u,
            class_supplement != nullptr &&
                class_supplement->class_template != nullptr ? 1u : 0u,
            var->type->incomplete ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_scope != nullptr ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_scope != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_scope->routines != nullptr ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_scope != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_scope->variables != nullptr ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                (var->type->variant.class_struct_union.extra_info->base_classes != nullptr ||
                 var->type->variant.class_struct_union.extra_info->direct_base_classes != nullptr) ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->has_field_initializer ? 1u : 0u,
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->assoc_template != nullptr ? 1u : 0u,
#if DO_IL_LOWERING
            var->type->variant.class_struct_union.extra_info != nullptr &&
                var->type->variant.class_struct_union.extra_info->compiler_generated ? 1u : 0u,
#else
            0u,
#endif
            tagless_cpp_storage_only(var->type) ? 1u : 0u,
            var->used ? 1u : 0u,
            var->address_taken ? 1u : 0u,
            var->is_nonreal ? 1u : 0u,
            var->is_prototype_instantiation ? 1u : 0u);
      }
      const uint32_t flags =
          (var->compiler_generated ? 1u : 0u) |
          // scope->variables can also contain lowered automatic temporaries.
          // Classify storage from the declaration, not list membership.
          ((var->storage_class == sc_static || var->is_thread_local) ? 2u : 0u) |
          (var->is_struct_binding ? 4u : 0u) |
          (var->is_handler_param ? 8u : 0u);
      uint32_t cleanup = 0;
#if GNU_EXTENSIONS_ALLOWED
      if (var->cleanup_routine != nullptr) {
        auto r = var->cleanup_routine;
        const char *raw = source_name(r->source_corresp);
        cleanup = emit_symbol(r, 1, raw ? declaration_name(r->source_corresp, true, true) : "<EDG-cleanup-routine>");
      }
#endif
      emit_record(31, {num(routine), num(id), num(symbol), num(ty),
                       num(static_cast<unsigned>(var->storage_class)),
                       num(flags), cleanup ? num(cleanup) : absent()});
      if (var->storage_class == sc_static || var->is_thread_local) {
        // Function-local static/TLS objects are real ELF data storage owned
        // by this routine, never automatic stack locals. Export their exact
        // storage metadata, initializer image and materialization provenance.
        emit_global_storage_records(var, symbol, name, true);
        if (source_owner != nullptr) {
          pending_static_locals.push_back({var, source_owner});
        }
      }
    }
  }
  // EDG keeps a function-local static's initializer in a scope-owned
  // local_static_variable_init entry (the variable itself only carries
  // initk_function_local). Export each entry's effective initialization
  // kind and exact initk_static constant image so the storage proof is
  // complete for routine-owned static data; initk_dynamic entries stay
  // opaque and fail closed in consumers through the event 14 kind.
  for (a_local_static_variable_init_ptr init =
           scope->local_static_variable_inits;
       init != nullptr; init = init->next) {
    a_variable_ptr var = init->variable;
    if (var == nullptr || var->init_kind != initk_function_local ||
        !emitted_local_static_inits.insert(init).second) {
      report_incomplete_snapshot();
      continue;
    }
    const char *raw_name = source_name(var->source_corresp);
    const std::string name = function + "::" +
        (raw_name == nullptr ? "<local>" : raw_name);
    const uint32_t symbol = emit_symbol(var, 2, name);
    if (symbol == 0) {
      report_incomplete_snapshot();
      continue;
    }
    emit_global_storage_records(var, symbol, name, true);
    if (init->init_kind != initk_static && init->init_kind != initk_dynamic) {
      report_incomplete_snapshot();
      continue;
    }
    emit_record(14, {num(symbol), num(init->init_kind), num(1), num(0)});
    if (init->init_kind == initk_static) {
      emit_static_aggregate_image(init->initializer.constant, var->type,
                                  symbol, var);
    }
  }
  // Count the native scope child list independently of event-30 traversal:
  // otherwise the last scope and its lifetime record can disappear together.
  uint32_t native_child_count = 0;
  std::unordered_set<a_scope_ptr> count_seen_children;
  for (a_scope_ptr child = scope->scopes;
       child != nullptr;
       child = child->next, ++native_child_count) {
    if (native_child_count==std::numeric_limits<uint32_t>::max() ||
        child == scope || !count_seen_children.insert(child).second) {
      report_incomplete_snapshot();
      return false;
    }
  }
  emit_record(RECORD_NATIVE_SCOPE_CHILD_COUNT,
              {num(routine),num(id),num(native_child_count)});
  return true;
}

static void emit_function_locals(a_scope_ptr body, uint32_t routine,
                                 a_routine_ptr source_owner,
                                 const std::string &function)
{
  if (body == nullptr || body->kind != sck_function) return;
  unsigned position = 0;
  // The ABI signature proof alone cannot certify omitted tail entries
  // of the function-scope EDG parameter chain. Source-count the *actual*
  // non-this declarations before emitting any parameter event-29 records.
  uint32_t native_parameter_count = 0;
  std::unordered_set<a_variable_ptr> native_parameters;
  a_variable_ptr scan = body->variant.routine.parameters;
  for (; scan != nullptr; scan = scan->next) {
    if (!native_parameters.insert(scan).second) {
      report_incomplete_snapshot();
      return;
    }
    if (!scan->is_this_parameter) {
      if (native_parameter_count==std::numeric_limits<uint32_t>::max()) {
        report_incomplete_snapshot();return;
      }
      ++native_parameter_count;
    }
  }
  if (scan != nullptr) {
    report_incomplete_snapshot();
    return;
  }
  emit_record(RECORD_NATIVE_FUNCTION_PARAMETER_COUNT,
              {num(routine),num(native_parameter_count),
               num(body->variant.routine.this_param_variable != nullptr ? 1u : 0u)});
  std::unordered_set<a_variable_ptr> seen_parameters;
  for (a_variable_ptr var = body->variant.routine.parameters;
       var != nullptr; var = var->next) {
    if (var->is_this_parameter || !seen_parameters.insert(var).second) continue;
    const char *raw_name = source_name(var->source_corresp);
    const std::string name = function + "::" +
        (raw_name == nullptr ? "<parameter>" : raw_name);
    const uint32_t symbol = emit_symbol(var, 2, name);
    const uint32_t ty = emit_variable_type(var);
    if (symbol == 0 || ty == 0) continue;
    emit_record(29, {num(routine), num(position++), num(symbol), num(ty),
                     num(var->compiler_generated ? 2u : 0u)});
  }
  // The implicit C++ object parameter is separate from the explicit list.
  a_variable_ptr this_var = body->variant.routine.this_param_variable;
  if (this_var != nullptr && seen_parameters.insert(this_var).second) {
    const uint32_t symbol = emit_symbol(this_var, 2, function + "::<this>");
    const uint32_t ty = emit_variable_type(this_var);
    if (symbol != 0 && ty != 0) {
      emit_record(29, {num(routine), absent(), num(symbol), num(ty),
                       num(1u | (this_var->compiler_generated ? 2u : 0u))});
    }
  }
  std::unordered_set<a_variable_ptr> seen_locals;
  if (!edg_bridge::walk_scope_tree(
          body,
          [](a_scope_ptr scope) { return scope->scopes; },
          [](a_scope_ptr scope) { return scope->next; },
          [&](a_scope_ptr scope, uint32_t id, uint32_t parent) {
            return emit_local_scope(scope, routine, source_owner, function,
                                    id, parent, seen_locals);
          })) {
    report_incomplete_snapshot();
  }
}

static void emit_statements(a_statement_ptr head, const std::string &function,
                            const std::string &root_parent, const std::string &edge,
                            bool single)
{
  if (current_callback == nullptr) return;
  // Expression-owned statements can re-enter this traversal. Track active
  // ancestors across those calls rather than imposing a recursion limit.
  static thread_local std::unordered_set<a_statement_ptr> ancestors;
  edg_bridge::active_ancestor_frame<a_statement_ptr> active(ancestors);

  enum class TaskKind { List, Statement, Leave, Increment };
  struct Task {
    TaskKind kind;
    a_statement_ptr stmt;
    std::string parent;
    std::string edge;
    unsigned index;
    bool single;
  };
  std::vector<Task> pending;
  auto queue_list = [&](a_statement_ptr first, const std::string &owner,
                        const std::string &role, bool one) {
    pending.push_back({TaskKind::List, first, owner, role, 0, one});
  };
  queue_list(head, root_parent, edge, single);
  while (!pending.empty()) {
    Task task = std::move(pending.back());
    pending.pop_back();
    a_statement_ptr stmt = task.stmt;
    if (task.kind == TaskKind::Leave) {
      active.leave(stmt);
      continue;
    }
    if (task.kind == TaskKind::List) {
      uint32_t sibling_count = 0;
      if (task.single) sibling_count=stmt!=nullptr?1:0;
      else if (!native_next_count(stmt,sibling_count)) return;
      emit_record(RECORD_NATIVE_STATEMENT_SIBLING_COUNT,
                  {txt(function), task.parent.empty() ? absent() : txt(task.parent),
                   txt(task.edge), num(sibling_count)});
      if (stmt != nullptr) {
        task.kind = TaskKind::Statement;
        pending.push_back(std::move(task));
      }
      continue;
    }
    if (task.kind == TaskKind::Increment) {
      a_for_loop_ptr info = stmt->variant.for_loop.extra_info;
      const std::string &path = task.parent;
      emit_control_expr(info->increment, function, path, 1, "0", "");
      // Preserve the original role-1 snapshot and synthetic executable
      // increment, in the same event order after the initializer subtree.
      if (info->increment != nullptr) {
        const std::string increment_path = path + ".increment.0";
        emit_record(5, {txt(function), txt(increment_path), txt(path)},
                    static_cast<uint32_t>(stmk_expr));
        emit_record(26, {txt(function), txt(increment_path), num(0)});
        emit_record(RECORD_NATIVE_CONTROL_ROOT_ADMISSION,
                    {txt(function), txt(increment_path), num(0)});
        emit_expr(info->increment, function, increment_path, "0", "");
      }
      continue;
    }
    if (!active.enter(stmt)) {
      report_incomplete_snapshot();
      return;
    }
    const std::string &parent = task.parent;
    std::string path = parent.empty() ? std::to_string(task.index) :
                         parent + "." + task.edge + "." + std::to_string(task.index);
    // Resume the sibling only after every child and deferred increment.
    if (!task.single && stmt->next != nullptr) {
      pending.push_back({TaskKind::Statement, stmt->next, parent,
                         task.edge, task.index + 1, false});
    }
    pending.push_back({TaskKind::Leave, stmt, "", "", 0, false});
    emit_record(5, {txt(function), txt(path), parent.empty() ? absent() : txt(parent)},
                static_cast<uint32_t>(stmt->kind));
    emit_statement_source(function, path, stmt->position);
    uint32_t flags = (stmt->compiler_generated ? 1u : 0u) |
                     (stmt->is_initialization_guard ? 2u : 0u) |
                     (stmt->is_fallthrough_statement ? 4u : 0u) |
                     (stmt->is_likely ? 8u : 0u) |
                     (stmt->is_unlikely ? 16u : 0u);
#if DO_IL_LOWERING
    flags |= (stmt->lowering_generated ? 32u : 0u) |
             (stmt->is_lowering_boilerplate ? 64u : 0u);
#endif
    emit_record(26, {txt(function), txt(path), num(flags)});
    // Preserve where declarations occur, not only which scope owns them.
    // An stmk_decl can declare multiple entities, some of which are types
    // or static assertions. Only variable entries have a variable identity.
    if (stmt->kind == stmk_decl) {
      unsigned position = 0;
      std::size_t traversed=0;
      if (!native_next_count(stmt->variant.decl.entities,traversed)) return;
      for (an_il_entity_list_entry_ptr entity = stmt->variant.decl.entities;
           entity != nullptr; entity = entity->next) {
        if (entity->entity.kind != iek_variable || entity->entity.ptr == nullptr)
          continue;
        a_variable_ptr variable =
            reinterpret_cast<a_variable_ptr>(entity->entity.ptr);
        const char *raw = source_name(variable->source_corresp);
        const uint32_t symbol = emit_symbol(
            variable, 2, raw == nullptr ? "<declared>" :
            declaration_name(variable->source_corresp, false));
        const uint32_t ty = emit_variable_type(variable);
        if (symbol != 0 && ty != 0) {
          emit_record(33, {txt(function), txt(path), num(position++),
                           num(symbol), num(ty), num(0)});
        }
      }
    } else if (stmt->kind == stmk_set_vla_size &&
               stmt->variant.vla_dimension != nullptr) {
      // EDG stores a runtime VLA bound in the function scope, not in the
      // array's type. The set-size statement is its execution/evaluation
      // point, including side effects and re-entry through a loop.
      a_vla_dimension_ptr dim = stmt->variant.vla_dimension;
      uint32_t array_type = emit_type(dim->type, 0);
      const bool has_expr = dim->dimension_expr != nullptr;
      if (array_type != 0) {
        emit_record(56, {txt(function), txt(path), num(array_type),
                         num(has_expr ? 1 : 0),
                         num(dim->original_dimension != nullptr ? 1 : 0)});
      }
      if (has_expr && stmt->expr == nullptr) {
        emit_expr(dim->dimension_expr, function, path, "0", "");
      }
    } else if (stmt->kind == stmk_vla_decl &&
               !stmt->variant.vla.is_typedef_decl &&
               stmt->variant.vla.variant.variable != nullptr) {
      a_variable_ptr variable = stmt->variant.vla.variant.variable;
      const char *raw = source_name(variable->source_corresp);
      const uint32_t symbol = emit_symbol(
          variable, 2, raw == nullptr ? "<vla>" :
          declaration_name(variable->source_corresp, false));
      const uint32_t ty = emit_variable_type(variable);
      if (symbol != 0 && ty != 0) {
        // Variably modified pointer declarations are not VLA allocations.
        emit_record(33, {txt(function), txt(path), num(0),
                         num(symbol), num(ty), num(variable->is_vla ? 1 : 0)});
      }
    }
    // Initialization is an execution point, which can differ from the
    // declaration. Preserve the variable link and any representable
    // expression without conflating this with stmk_decl.
    a_dynamic_init_ptr init = nullptr;
    unsigned init_role = 0;
    if (stmt->kind == stmk_init) {
      init = stmt->variant.dynamic_init;
    } else if (stmt->kind == stmk_return) {
      init = stmt->variant.return_dynamic_init;
      init_role = 1;
    } else if (stmt->kind == stmk_stmt_expr_result) {
      init = stmt->variant.stmt_expr_result.dynamic_init;
      init_role = 2;
    }
    if (init != nullptr) {
      uint32_t variable_symbol = 0;
      if (init->variable != nullptr) {
        a_variable_ptr variable = init->variable;
        const char *raw = source_name(variable->source_corresp);
        variable_symbol = emit_symbol(
            variable, 2, raw == nullptr ? "<initialized>" :
            declaration_name(variable->source_corresp, false));
        emit_variable_type(variable);
      }
      const unsigned init_flags =
          (init->follows_an_exec_statement ? 1u : 0u) |
          (init->is_braced_initializer ? 2u : 0u);
      emit_dynamic_init_identity(init,1,0,path);
      emit_initializer_constant_root(init,{current_dynamic_init_routine,0,1,path,"",function});
      emit_record(34, {txt(function), txt(path),
                       variable_symbol ? num(variable_symbol) : absent(),
                       num(static_cast<unsigned>(init->kind)),
                       num(init_flags), num(init_role)});
      const auto region = current_lifetime_ids.find(init->lifetime);
      uint32_t destructor = 0;
      if (init->destructor != nullptr) {
        a_routine_ptr r = init->destructor;
        destructor = emit_symbol(r, 1,
            declaration_name(r->source_corresp, true, true));
      }
      if (region != current_lifetime_ids.end() || destructor != 0) {
        emit_record(40, {txt(function), txt(path),
                         region == current_lifetime_ids.end() ?
                             absent() : num(region->second),
                         destructor ? num(destructor) : absent()});
      }

      if (stmt->kind == stmk_init) {
        // M14: constant-initialized FP locals have no expression tree.
        // Preserve their exact IEEE image at the native execution site,
        // keyed by the initialized symbol and its authoritative EDG type.
        if (variable_symbol != 0 && init->variable != nullptr &&
            init->kind == dik_constant &&
            init->variant.constant.ptr != nullptr) {
          uint32_t width = 0;
          uint64_t bits = 0;
          a_type_ptr ty = init->variable->type;
          const uint32_t type_id = emit_type(ty, 0);
          if (type_id != 0 &&
              standard_float_image(init->variant.constant.ptr, ty,
                                   width, bits)) {
            emit_record(59, {txt(function), txt(path),
                             num(variable_symbol), num(type_id),
                             num(width), num(bits)});
          }
          uint64_t ld_low = 0, ld_high = 0;
          if (type_id != 0 &&
              x87_long_double_image(init->variant.constant.ptr, ty,
                                    ld_low, ld_high)) {
            emit_record(RECORD_LONG_DOUBLE_INITIALIZER,
                        {txt(function), txt(path),
                         num(variable_symbol), num(type_id),
                         num(ld_low), num(ld_high)});
          }
        }
        // Constant scalar initializers do not own an expression tree.
        // Export their exact i64 value at this execution site; never guess
        // zero when a constant cannot be represented.
        if (init->kind == dik_zero) {
          emit_record(45, {txt(function), txt(path), signed_num(0)});
        } else if (init->kind == dik_constant &&
                   init->variant.constant.ptr != nullptr &&
                   init->variant.constant.ptr->kind == ck_integer) {
          a_constant_ptr constant = init->variant.constant.ptr;
          a_boolean overflow = FALSE;
          bool fits = false;
          int64_t value = 0;
          if (int_constant_is_signed(constant)) {
            a_host_large_integer signed_value =
                value_of_integer_constant(constant, &overflow);
            if (!overflow && sizeof(signed_value) <= sizeof(int64_t)) {
              value = static_cast<int64_t>(signed_value);
              fits = true;
            }
          } else {
            a_host_large_unsigned unsigned_value =
                unsigned_value_of_integer_constant(constant, &overflow);
            // The wire field is an i64 *bit carrier*. C unsigned 64-bit
            // constants above INT64_MAX are valid and must retain all bits.
            if (!overflow && unsigned_value <=
                static_cast<a_host_large_unsigned>(
                    std::numeric_limits<uint64_t>::max())) {
              const uint64_t bits = static_cast<uint64_t>(unsigned_value);
              std::memcpy(&value, &bits, sizeof(bits));
              fits = true;
            }
          }
          if (fits) emit_record(45, {txt(function), txt(path), signed_num(value)});
        }
        // A C function-pointer initializer may be folded into a native
        // ck_address/abk_routine constant. Preserve the routine identity,
        // never cast that pointer to an integer literal or infer it by name.
        if (variable_symbol != 0 && init->variable != nullptr &&
            init->kind == dik_constant && init->variant.constant.ptr != nullptr &&
            init->variant.constant.ptr->kind == ck_address) {
          const auto address = native_symbol_address(init->variant.constant.ptr,true);
          if (address.symbol != 0 && address.routine)
            emit_record(54,{txt(function),txt(path),num(address.symbol)});
        }
        // EDG folds 'float *p = &global' into a dik_constant stmk_init,
        // not an expression snapshot. Reuse the existing source-owned
        // ck_address/abk_variable wire record 48 at the reserved initializer
        // expression path "0"; record 34 already owns the initialized local
        // SymbolId at this statement. No guessed data name or C pointer bits.
        // The consumer must still check the target symbol's complete native
        // source data proof, source pointee type and byte offset.
        if (stmt->kind == stmk_init && variable_symbol != 0 &&
            init->variable != nullptr && init->variable->type != nullptr &&
            init->variable->type->kind == tk_pointer &&
            init->variable->type->size == 8 &&
            init->kind == dik_constant &&
            init->variant.constant.ptr != nullptr &&
            init->variant.constant.ptr->kind == ck_address) {
          const auto address = native_symbol_address(init->variant.constant.ptr,true);
          if (address.symbol != 0 && !address.routine)
            emit_record(48,{txt(function),txt(path),txt("0"),
                            num(address.symbol),signed_num(address.offset)});
        }
        // Preserve exact constant aggregate values with their native type,
        // even for partially initialized or designated subobjects.
        if (variable_symbol != 0 && init->variable != nullptr &&
            init->kind == dik_constant && init->variant.constant.ptr != nullptr) {
          std::string hex;
          a_type_ptr ty = init->variable->type;
          if (aggregate_initializer_image(init->variant.constant.ptr, ty, hex)) {
            emit_record(50, {txt(function), txt(path), num(variable_symbol),
                             num(emit_type(ty, 0)), txt(hex)});
          }
        }
      }
      if ((init->kind == dik_expression ||
           init->kind == dik_class_result_via_ctor) &&
          init->variant.expression != nullptr) {
        // Role 4 identifies the initializer tree of this statement.
        emit_control_expr(init->variant.expression, function, path, 4,
                          "0", "");
        // The existing control snapshot does not include constant payloads.
        // Also retain a primary expression for plain initializer statements,
        // enabling checked i64 local initialization in the reference backend.
        if ((stmt->kind == stmk_init ||
             stmt->kind == stmk_stmt_expr_result) && stmt->expr == nullptr)
          emit_expr(init->variant.expression, function, path, "0", "");
      }
    }
    if ((stmt->kind == stmk_goto || stmt->kind == stmk_label) &&
        stmt->variant.label.ptr != nullptr) {
      a_label_ptr label = stmt->variant.label.ptr;
      const char *label_name = source_name(label->source_corresp);
      const uint32_t label_id = emit_symbol(label, 4,
                                             label_name == nullptr ? "" : label_name);
      emit_record(28, {txt(function), txt(path), num(label_id),
                       num(stmt->kind == stmk_label ? 1 : 0)});
      // EDG represents source break/continue as gotos to compiler labels.
      // Native label flags distinguish those from user gotos and switch breaks.
      unsigned loop_kind = 0;
      if (label->continue_label)
        loop_kind = stmt->kind == stmk_goto ? 2 : 4;
      else if (label->switch_break_label)
        loop_kind = stmt->kind == stmk_goto ? 5 : 6;
      else if (label->break_label)
        loop_kind = stmt->kind == stmk_goto ? 1 : 3;
      if (loop_kind != 0)
        emit_record(44, {txt(function), txt(path), num(loop_kind)});
    }
    if (stmt->kind == stmk_switch_case) {
      // Both endpoints use the same lossless 64-bit carrier.
      auto integer_bits = [](a_constant_ptr constant, int64_t &bits) {
        if (constant == nullptr || constant->kind != ck_integer) return false;
        a_boolean overflow = FALSE;
        if (int_constant_is_signed(constant)) {
          a_host_large_integer value = value_of_integer_constant(constant, &overflow);
          if (overflow || sizeof(value) > sizeof(int64_t)) return false;
          bits = static_cast<int64_t>(value);
        } else {
          a_host_large_unsigned value = unsigned_value_of_integer_constant(constant, &overflow);
          if (overflow || value > static_cast<a_host_large_unsigned>(
              std::numeric_limits<uint64_t>::max())) return false;
          uint64_t raw = static_cast<uint64_t>(value);
          std::memcpy(&bits, &raw, sizeof(bits));
        }
        return true;
      };
      a_switch_case_entry_ptr entry = stmt->variant.switch_case.extra_info;
      uint32_t status = 2;
      int64_t bits = 0, high = 0;
      if (entry != nullptr) {
        if (entry->case_value == nullptr) status = 0;
        else if (integer_bits(entry->case_value, bits)) status = 1;
#if GNU_EXTENSIONS_ALLOWED
        if (entry->range_end != nullptr)
          status = status == 1 && integer_bits(entry->range_end, high) ? 3 : 2;
#endif
      }
      emit_record(53, {txt(function), txt(path), num(status),
                       status == 1 || status == 3 ? signed_num(bits) : absent(),
                       status == 3 ? signed_num(high) : absent()});
    }
    // Independently certify which optional supplemental control roots
    // were owned by this native statement, including all-zero masks.
    uint32_t control_root_mask = 0;
    if (stmt->kind == stmk_for) {
      const auto *info = stmt->variant.for_loop.extra_info;
      if (info != nullptr && info->increment != nullptr) control_root_mask |= 1u;
    } else if (stmt->kind == stmk_range_based_for) {
      const auto *info = stmt->variant.range_based_for_loop.extra_info;
      if (info != nullptr && info->ne_call_expr != nullptr) control_root_mask |= 2u;
      if (info != nullptr && info->incr_call_expr != nullptr) control_root_mask |= 4u;
    }
    if (init != nullptr &&
        (init->kind == dik_expression || init->kind == dik_class_result_via_ctor) &&
        init->variant.expression != nullptr) control_root_mask |= 8u;
    emit_record(RECORD_NATIVE_CONTROL_ROOT_ADMISSION,
                {txt(function),txt(path),num(control_root_mask)});
    if (stmt->expr != nullptr) {
      emit_expr(stmt->expr, function, path, "0", "");
    }
    // LIFO scheduling reverses enqueue order, preserving the original
    // native preorder and the witnesses for empty branch/list roots.
    if (stmt->kind == stmk_block) {
      if (stmt->variant.block.extra_info != nullptr &&
          stmt->variant.block.extra_info->assoc_scope != nullptr) {
        scope_statement_paths.emplace(
            stmt->variant.block.extra_info->assoc_scope, path);
      }
      queue_list(stmt->variant.block.statements, path, "block", false);
    } else if (stmt->kind == stmk_if ||
               stmt->kind == stmk_if_consteval ||
               stmt->kind == stmk_if_not_consteval) {
      queue_list(stmt->variant.if_stmt.else_statement, path, "else", true);
      queue_list(stmt->variant.if_stmt.then_statement, path, "then", true);
    } else if (stmt->kind == stmk_constexpr_if) {
      a_constexpr_if_ptr info = stmt->variant.constexpr_if;
      queue_list(info != nullptr ? info->else_statement : nullptr, path, "else", true);
      queue_list(info != nullptr ? info->then_statement : nullptr, path, "then", true);
    } else if (stmt->kind == stmk_while ||
               stmt->kind == stmk_end_test_while) {
      queue_list(stmt->variant.loop_statement, path, "body", true);
    } else if (stmt->kind == stmk_for) {
      a_for_loop_ptr info = stmt->variant.for_loop.extra_info;
      queue_list(stmt->variant.for_loop.statement, path, "body", true);
      if (info != nullptr) {
        if (info->for_init_scope != nullptr) {
          scope_statement_paths.emplace(info->for_init_scope, path);
        }
        pending.push_back({TaskKind::Increment, stmt, path, "", 0, false});
        queue_list(info->initialization, path, "init", true);
      }
    } else if (stmt->kind == stmk_range_based_for) {
      a_range_based_for_loop_ptr info = stmt->variant.range_based_for_loop.extra_info;
      if (info != nullptr) {
        if (info->range_based_for_scope != nullptr) {
          scope_statement_paths.emplace(info->range_based_for_scope, path);
        }
        if (info->iterator_scope != nullptr) {
          scope_statement_paths.emplace(info->iterator_scope, path);
        }
        emit_control_expr(info->ne_call_expr, function, path, 2, "0", "");
        emit_control_expr(info->incr_call_expr, function, path, 3, "0", "");
      }
      queue_list(stmt->variant.range_based_for_loop.statement, path, "body", true);
      queue_list(info != nullptr ? info->initialization : nullptr, path, "init", true);
    } else if (stmt->kind == stmk_switch) {
      queue_list(stmt->variant.switch_stmt.body_statement, path, "body", true);
    } else if (stmt->kind == stmk_try_block) {
      a_try_supplement_ptr info = stmt->variant.try_block;
      // Count independently before publishing the ordered handler lists.
      uint32_t native_handler_count = 0;
      if (info!=nullptr && !native_next_count(info->handlers,native_handler_count)) return;
      emit_record(RECORD_NATIVE_TRY_HANDLER_COUNT,
                  {txt(function), txt(path), num(native_handler_count)});
      std::vector<a_statement_ptr> handlers;
      if (info != nullptr) {
        const uint32_t try_id=native_eh_owner_id(info);
        if (try_id==0) {report_incomplete_snapshot();return;}
        emit_record(RECORD_NATIVE_EH_OWNER,
            {txt(function),txt(path),num(current_dynamic_init_routine),
             absent(),num(try_id),absent()});
        for (a_handler_ptr handler = info->handlers;
             handler != nullptr; handler = handler->next) {
          // Preserve the source-owned declaration and matching type-info
          // identities in handler order, not inferred from the catch body.
          uint32_t parameter=0, parameter_type=0, typeinfo=0;
          if (handler->parameter != nullptr) {
            auto v=handler->parameter;
            const char *raw=source_name(v->source_corresp);
            parameter=emit_symbol(v,2,raw==nullptr ? "<catch-parameter>" :
                                  declaration_name(v->source_corresp,false));
            parameter_type=emit_variable_type(v);
            if (parameter==0 || parameter_type==0) {
              report_incomplete_snapshot(); return;
            }
          }
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
          if (handler->typeinfo_var != nullptr) {
            auto v=handler->typeinfo_var;
            const char *raw=source_name(v->source_corresp);
            typeinfo=emit_symbol(v,2,raw==nullptr ? "<catch-typeinfo>" :
                                 declaration_name(v->source_corresp,false));
            if (typeinfo==0 || emit_variable_type(v)==0) {
              report_incomplete_snapshot(); return;
            }
          }
#endif
          emit_record(RECORD_NATIVE_CATCH_HANDLER,
              {txt(function),txt(path),num(handlers.size()),
               parameter ? num(parameter) : absent(),
               parameter_type ? num(parameter_type) : absent(),
               typeinfo ? num(typeinfo) : absent(),
               num(handler->dynamic_init!=nullptr ? 1u : 0u),
               num(info->is_function_try_block ? 1u : 0u)});
          const uint32_t handler_id=native_eh_owner_id(handler);
          const uint32_t init_id=native_dynamic_init_id(handler->dynamic_init);
          if (handler_id==0 || (handler->dynamic_init!=nullptr && init_id==0)) {
            report_incomplete_snapshot();return;
          }
          emit_record(RECORD_NATIVE_EH_OWNER,
              {txt(function),txt(path),num(current_dynamic_init_routine),
               num(handlers.size()),num(handler_id),init_id ? num(init_id) : absent()});
          handlers.push_back(handler->statement);
        }
      }
      for (size_t i = handlers.size(); i != 0; --i) {
        queue_list(handlers[i - 1], path, "catch" + std::to_string(i - 1), true);
      }
      queue_list(info != nullptr ? info->statement : nullptr, path, "try", true);
    }
  }
}

// Independently owned expression nodes for dynamic variable initializers.

static bool emit_initializer_expr_node(an_expr_node_ptr expr, uint32_t owner,
                                  const std::string &path,
                                  const std::string &parent,
                                  bool constructor, uint32_t position)
{
  const uint32_t symbol = emit_expression_reference(expr).symbol;
  uint32_t type_id = emit_type(expr->type, 0);
  if (constructor) {
    emit_record(23, {num(owner), num(position), txt(path),
                     parent.empty() ? absent() : txt(parent),
                     num(static_cast<uint32_t>(expr->kind)),
                     expr->kind == enk_operation ?
                         num(static_cast<uint32_t>(expr->variant.operation.kind)) : absent(),
                     type_id ? num(type_id) : absent(),
                     symbol ? num(symbol) : absent()});
  } else {
    emit_record(17, {num(owner), txt(path), parent.empty() ? absent() : txt(parent),
                     num(static_cast<uint32_t>(expr->kind)),
                     expr->kind == enk_operation ?
                         num(static_cast<uint32_t>(expr->variant.operation.kind)) : absent(),
                     type_id ? num(type_id) : absent(),
                     symbol ? num(symbol) : absent()});
  }
  emit_expression_variant(expr,constructor ? 3 : 2,"","",owner,
                          constructor ? position : 0,path);
  const auto children = children_of(expr);
  uint32_t native_child_count = 0;
  std::size_t counted_children=0;
  if (!native_list_count(children.first,[&](an_expr_node_ptr n){
        return children.linked_list?n->next:nullptr;},counted_children)) return false;
  native_child_count=static_cast<uint32_t>(counted_children);
  if (constructor) {
    emit_record(RECORD_NATIVE_CONSTRUCTOR_CHILD_COUNT,
                {num(owner),num(position),txt(path),num(native_child_count)});
  } else {
    emit_record(RECORD_NATIVE_INITIALIZER_CHILD_COUNT,
                {num(owner),txt(path),num(native_child_count)});
  }
  return true;
}

static void emit_initializer_expr(an_expr_node_ptr expr, uint32_t owner,
                                  const std::string &path,
                                  const std::string &parent,
                                  bool constructor = false, uint32_t position = 0)
{
  if (expr == nullptr) return;
  if (!edg_bridge::walk_expression_tree(expr,path,parent,
      children_of,[](an_expr_node_ptr n) { return n->next; },
      [&](an_expr_node_ptr n,const std::string &p,const std::string &owner_path) {
        return emit_initializer_expr_node(n,owner,p,owner_path,constructor,position);
      })) report_incomplete_snapshot();
}

/// Emit the exact native constant aggregate initializer image and every
/// symbolic pointer relocation for one storage owner, exactly once. Shared
/// by file-scope objects and function-local static/TLS objects so both
/// storage classes carry the same complete image proof (events 51/52/102/
/// 103/105 and the C literal identity join of event 120).
static void emit_static_aggregate_image(a_constant_ptr root, a_type_ptr type,
                                        uint32_t symbol_id,
                                        a_variable_ptr v)
{
  if (root == nullptr || type == nullptr) return;
  std::string hex;
  NativeAggregateRelocations relocations;
  if (aggregate_initializer_image(root, type, hex, &relocations)) {
    emit_record(51, {num(symbol_id), num(emit_type(type, 0)), txt(hex)});
    for (const auto &reloc : relocations) {
      if (reloc.byte_offset > std::numeric_limits<uint32_t>::max()) {
        report_incomplete_snapshot();
        break;
      }
      if (reloc.literal != nullptr) {
        auto found=static_literal_ids.find(reloc.literal);
        uint32_t id=0;
        if (found==static_literal_ids.end()) {
          if (static_literal_ids.size()>=std::numeric_limits<uint32_t>::max()) {
            report_incomplete_snapshot();
            break;
          }
          std::string image;
          if (!native_static_literal_image(reloc.literal,image)) {
            report_incomplete_snapshot();
            break;
          }
          const uint32_t ty=emit_type(reloc.literal->type,0);
          if (ty==0) {
            report_incomplete_snapshot();
            break;
          }
          id=static_cast<uint32_t>(static_literal_ids.size()+1);
          static_literal_ids.emplace(reloc.literal,id);
          emit_record(RECORD_STATIC_LITERAL_OBJECT,
                      {num(id),num(ty),txt(image)});
          if (C_mode()) {
            const auto identity=literal_identity(reloc.literal);
            if (identity==0) break;
            emit_record(RECORD_LITERAL_IDENTITY,
                {num(1),absent(),absent(),absent(),num(id),num(identity)});
          }
        } else {
          id=found->second;
        }
        emit_record(RECORD_STATIC_LITERAL_RELOCATION,
                    {num(symbol_id),num(reloc.byte_offset),num(id),
                     signed_num(reloc.addend)});
        continue;
      }
      if (reloc.routine!=nullptr) {
        // Source routine metadata remains the sole source of the
        // actual linker identity; event 105 is not an inferred name.
        const auto rid=emit_symbol(reloc.routine,1,
            declaration_name(reloc.routine->source_corresp,true,true));
        emit_routine_type(reloc.routine);
        if (rid==0) {
          report_incomplete_snapshot();
          break;
        }
        emit_record(RECORD_STATIC_ROUTINE_RELOCATION,
                    {num(symbol_id),num(reloc.byte_offset),
                     num(rid),signed_num(reloc.addend)});
        continue;
      }
      if (reloc.target==nullptr) {
        report_incomplete_snapshot();
        break;
      }
      const auto target=emit_symbol(
          reloc.target,2,
          declaration_name(reloc.target->source_corresp,false));
      emit_variable_type(reloc.target);
      emit_record(52,{num(symbol_id),num(reloc.byte_offset),
                      num(target),signed_num(reloc.addend)});
    }
  } else {
    diagnose_weak_static_image(v);
  }
}

/// Emit native storage metadata, materialization provenance and constant
/// scalar initializer images exactly once for a file-scope object or a
/// function-local static/TLS object. Function-local statics are owned by
/// their enclosing routine through event 32; their ELF storage is internal.
static void emit_global_storage_records(a_variable_ptr v, uint32_t symbol_id,
                                        const std::string &name,
                                        bool force_local)
{
  if (v == nullptr || symbol_id == 0 ||
      !emitted_global_storage_records.insert(v).second) return;
  const unsigned linkage = v->storage_class == sc_extern ? 1u :
                           v->storage_class == sc_static ? 2u : 3u;
  const bool is_local = force_local || v->source_corresp.is_local_to_function ||
                        name.find(")::") != std::string::npos;
  emit_record(47, {num(symbol_id), num(linkage),
                   num(v->has_explicit_initializer ? 1u : 0u),
                   num(v->is_thread_local ? 1u : 0u),
                   num(is_local ? 1u : 0u)});
  unsigned attribute_flags = 0;
#if GNU_EXTENSIONS_ALLOWED
  attribute_flags |= (v->is_weak ? 128u : 0u) |
                     (v->is_weakref ? 256u : 0u) |
                     (v->is_gnu_alias ? 512u : 0u);
#endif
#if GNU_EXTENSIONS_ALLOWED || MICROSOFT_EXTENSIONS_ALLOWED
  attribute_flags |= (v->section != nullptr ? 1024u : 0u);
#endif
  const unsigned materialization_flags =
      (v->is_nonreal ? 1u : 0u) |
      (v->is_prototype_instantiation ? 2u : 0u) |
      (v->is_template_variable ? 4u : 0u) |
      (v->compiler_generated ? 8u : 0u) |
      (v->used ? 16u : 0u) |
      (v->address_taken ? 32u : 0u) |
      (v->source_corresp.is_class_member ? 64u : 0u) |
      attribute_flags;
  std::string native_section_text;
  edgcpp_field native_section = absent();
#if GNU_EXTENSIONS_ALLOWED || MICROSOFT_EXTENSIONS_ALLOWED
  if (v->section != nullptr) {
    native_section_text = v->section;
    native_section = txt(native_section_text);
  }
#endif
  edgcpp_field native_visibility = absent();
#if GNU_EXTENSIONS_ALLOWED && GNU_VISIBILITY_ATTRIBUTE_ALLOWED
  native_visibility = num(static_cast<unsigned>(v->ELF_visibility));
#endif
  emit_record(RECORD_NATIVE_GLOBAL_MATERIALIZATION,
              {num(symbol_id), num(materialization_flags),
               native_section, native_visibility});
  // Only scalar static integer constants representable in i64 are exported
  // as values. Aggregate and dynamic initializers stay opaque.
  if (v->init_kind == initk_static && v->initializer.constant != nullptr &&
      v->initializer.constant->kind == ck_integer) {
    a_constant_ptr c = v->initializer.constant;
    a_boolean overflow = FALSE;
    bool have_value = false;
    int64_t value = 0;
    if (int_constant_is_signed(c)) {
      a_host_large_integer n = value_of_integer_constant(c, &overflow);
      if (!overflow && sizeof(n) <= sizeof(int64_t)) {
        value = static_cast<int64_t>(n);
        have_value = true;
      }
    } else {
      a_host_large_unsigned n = unsigned_value_of_integer_constant(c, &overflow);
      if (!overflow && n <= static_cast<a_host_large_unsigned>(
          std::numeric_limits<int64_t>::max())) {
        value = static_cast<int64_t>(n);
        have_value = true;
      }
    }
    if (have_value) emit_record(15, {num(symbol_id), signed_num(value)});
  }
  // M14: native IEEE scalar initializer image, not source spelling or an
  // inferred zero. This never authorizes dynamic initialization.
  if (v->init_kind == initk_static &&
      v->has_explicit_initializer && v->initializer.constant != nullptr) {
    uint32_t width = 0;
    uint64_t bits = 0;
    const uint32_t type_id = emit_type(v->type, 0);
    if (type_id != 0 &&
        standard_float_image(v->initializer.constant, v->type, width, bits)) {
      emit_record(60, {num(symbol_id), num(type_id), num(width), num(bits)});
    }
    uint64_t ld_low = 0, ld_high = 0;
    if (type_id != 0 &&
        x87_long_double_image(v->initializer.constant, v->type,
                              ld_low, ld_high)) {
      emit_record(RECORD_LONG_DOUBLE_GLOBAL_INITIALIZER,
                  {num(symbol_id), num(type_id), num(ld_low), num(ld_high)});
    }
  }
  if (v->init_kind == initk_function_local) {
    // EDG stores a function-local static's initializer in a scope-owned
    // local_static_variable_init entry, not on the variable; the
    // emit_local_scope init-entry walk exports the effective event 14
    // classification and constant image from that entry.
    return;
  }
  // Every other admitted storage owner carries its exact native
  // initializer classification and constant aggregate image, whether the
  // object is file-scope or a function-local static/TLS object owned
  // through event 32. EDG only ever writes v->uninitialized=TRUE
  // (decl_inits.c) and never initializes it to FALSE, so reading it is
  // uninitialized-memory UB; derive the same fail-closed meaning from
  // reliably-set fields. Aggregate and dynamic initializers beyond this
  // exact initk_static constant image stay opaque.
  const unsigned uninitialized =
      (!v->has_explicit_initializer && v->init_kind == initk_none &&
       v->storage_class != sc_extern) ? 1u : 0u;
  emit_record(14, {num(symbol_id), num(v->init_kind),
                   num(v->has_explicit_initializer ? 1 : 0),
                   num(uninitialized)});
  if (v->init_kind == initk_static) {
    emit_static_aggregate_image(v->initializer.constant, v->type, symbol_id, v);
  }
}

static void collect_scope_contents(a_scope_ptr scope,const std::string &prefix)
{
  // In the standard EDG configuration this scope-owned list, not the
  // optional separate-routine scheduler, holds the actual initialization
  // entries. Each file or namespace list is explicitly ordered by EDG.
  // Keep scopes distinct; this is *not* a cross-namespace startup order.
  if (scope->kind == sck_file || scope->kind == sck_namespace) {
    const std::string scope_key =
        std::to_string(visited_scopes.size()) + ":" + prefix;
    std::size_t position = 0,init_count=0;
    if (!native_next_count(scope->dynamic_inits,init_count)) return;
    for (a_dynamic_init_ptr init = scope->dynamic_inits;
         init != nullptr;
         init = init->next, ++position) {
      uint32_t variable_id = 0;
      uint32_t destructor_id = 0;
      if (init->variable != nullptr) {
        a_variable_ptr v = init->variable;
        const char *raw = source_name(v->source_corresp);
        variable_id = emit_symbol(v, 2, raw != nullptr ?
            declaration_name(v->source_corresp, false) :
            "<EDG-global-init-variable>");
      }
      if (init->destructor != nullptr) {
        a_routine_ptr r = init->destructor;
        const char *raw = source_name(r->source_corresp);
        destructor_id = emit_symbol(r, 1, raw != nullptr ?
            declaration_name(r->source_corresp, true, true) :
            "<EDG-global-init-destructor>");
      }
      emit_file_init_identity(init,1,0,scope_key,static_cast<uint32_t>(position),"");
      emit_record(68, {txt(scope_key),num(static_cast<unsigned>(position)),
                       variable_id ? num(variable_id) : absent(),
                       destructor_id ? num(destructor_id) : absent(),
                       num(static_cast<unsigned>(init->kind))});
    }

    // Native EDG file/namespace asm is a source-level linker directive
    // candidate (e.g. GCC15 <iostream>'s .globl library-init anchor).
    // This callback is diagnostic only: do not interpret or execute it.
    std::unordered_set<an_asm_entry_ptr> seen_asm;
    std::size_t asm_position = 0;
    for (an_asm_entry_ptr entry = scope->asm_entries;
         entry != nullptr;
         entry = entry->next, ++asm_position) {
      if (asm_position==std::numeric_limits<uint32_t>::max() ||
          !seen_asm.insert(entry).second ||
          entry->asm_string == nullptr ||
          entry->asm_string->kind != ck_string ||
          entry->asm_string->variant.string.value == nullptr) {
        report_incomplete_snapshot();
        break;
      }
      const a_constant_ptr constant = entry->asm_string;
      const auto native_length = constant->variant.string.length;
      // The source owns this buffer; only check string representability.
      if (native_length > std::string().max_size()) {
        report_incomplete_snapshot();
        break;
      }
      std::size_t length = static_cast<std::size_t>(native_length);
      const char *data = constant->variant.string.value;
      if (length && data[length - 1] == '\0') --length;
      const std::string assembly(data, length);
      unsigned flags = 0;
#if GNU_EXTENSIONS_ALLOWED
      flags = (entry->gnu_asm_form ? 1u : 0u) |
              (entry->is_volatile ? 2u : 0u) |
              (entry->has_volatile_keyword ? 4u : 0u) |
              (entry->has_inline_keyword ? 8u : 0u) |
              (entry->is_asm_goto ? 16u : 0u);
#endif
      emit_record(RECORD_NATIVE_SCOPE_ASM,
                  {txt(scope_key), num(asm_position), txt(assembly),
                   num(flags)});
    }
  }

  // Overloaded functions cannot be keyed solely by qualified base name:
  // preserve demangled parameter signatures only when the base is ambiguous.
  std::unordered_map<std::string, unsigned> routine_counts;
  for (a_routine_ptr r = scope->routines; r != nullptr; r = r->next) {
    if (source_name(r->source_corresp) != nullptr) {
      ++routine_counts[declaration_name(r->source_corresp, true)];
    }
  }
  for (a_routine_ptr r = scope->routines; r != nullptr; r = r->next) {
    if (source_name(r->source_corresp) != nullptr) {
      std::string name;
      auto previously_named = routine_names.find(r);
      if (previously_named != routine_names.end()) {
        name = previously_named->second;
      } else {
        std::string base = declaration_name(r->source_corresp, true);
        std::string preferred = routine_counts[base] > 1 ?
            declaration_name(r->source_corresp, true, true) : base;
        name = preferred;
        // Several distinct EDG entries can share a demangled signature,
        // notably ABI-specific destructor variants. Statement identities
        // must remain distinct even when the source spelling is identical.
        unsigned suffix = 2;
        while (!used_routine_names.insert(name).second) {
          name = preferred + " [EDG " + std::to_string(suffix++) + "]";
        }
        routine_names.emplace(r, name);
      }
      const uint32_t routine_type_id = emit_type(r->type, 0);
      uint32_t routine_symbol = emit_symbol(r, 1, name);
      // EDG's lowered IL may put out-of-line member definitions in a
      // file/namespace routine list. Their declaration scope, rather than
      // this traversal scope, identifies the owning class. A nonstatic
      // method's this_class is an additional fallback after lowering.
      a_type_ptr owning_class = nullptr;
      a_scope_ptr declared_in = r->source_corresp.parent_scope;
      if (!C_mode() && r->source_corresp.is_class_member && declared_in != nullptr &&
          (declared_in->kind == sck_class_struct_union ||
           declared_in->kind == sck_class_reactivation)) {
        owning_class = declared_in->variant.assoc_type;
      }
      if (!C_mode() && owning_class == nullptr &&
          scope->kind == sck_class_struct_union) {
        owning_class = scope->variant.assoc_type;
      }
      if (!C_mode() && owning_class == nullptr && r->type != nullptr &&
          r->type->kind == tk_routine &&
          r->type->variant.routine.extra_info != nullptr) {
        owning_class = r->type->variant.routine.extra_info->this_class;
      }
      if (owning_class != nullptr &&
          emitted_member_edges.insert(r).second) {
        const uint32_t owner_type = emit_type(owning_class, 0);
        if (owner_type != 0) {
          record_live_class_routine(r, owning_class);
          emit_record(21, {num(owner_type), num(routine_symbol)});
        }
      }
      // Out-of-line definitions may be visible through multiple IL scope
      // lists. Export their body and entity only once per routine pointer.
      if (!C_mode() && owning_class == nullptr) {
        // Static member functions have no this_class. Resolve these from
        // the class declaration names after collecting all nested scopes.
        unresolved_members.push_back({r, routine_symbol, name});
      }
      if (!emitted_routines.insert(r).second) continue;
      // Do not reconstruct the body owner from an arbitrary first-encounter
      // symbol display name: overload and destructor names can differ.
      emit_record(42, {num(routine_symbol), txt(name)});
      if (routine_type_id != 0) {
        emit_routine_type(r);
      }
      // Routine classification and dispatch properties are EDG-native.
      // Bit 9 reflects the implicit this parameter, not a source keyword.
      const bool has_this = r->type != nullptr &&
          r->type->kind == tk_routine &&
          r->type->variant.routine.extra_info != nullptr &&
          r->type->variant.routine.extra_info->has_this_param;
      // Effective noexcept (bit 8192): EDG's exception specification
      // on the routine type supplement (il_def.h) forms a noexcept
      // spec that is determined and cannot be false. throw_any covers
      // noexcept(false), error, and template-dependent arguments
      // (declarator.c scan_noexcept_arg); arg_cached/copy_from_prototype
      // mean the argument has not been determined yet.
      const bool is_noexcept = !C_mode() && r->type != nullptr &&
          r->type->kind == tk_routine &&
          r->type->variant.routine.extra_info != nullptr &&
          r->type->variant.routine.extra_info->exception_specification != nullptr &&
          r->type->variant.routine.extra_info->exception_specification->is_noexcept &&
          !r->type->variant.routine.extra_info->exception_specification->throw_any &&
          !r->type->variant.routine.extra_info->exception_specification->indeterminate &&
          !r->type->variant.routine.extra_info->exception_specification->arg_cached &&
          !r->type->variant.routine.extra_info->exception_specification->copy_from_prototype;
      uint32_t attributes =
          (r->is_virtual ? 1u : 0u) |
          (r->pure_virtual ? 2u : 0u) |
          (r->override ? 4u : 0u) |
          (r->final ? 8u : 0u) |
          (r->overrides_base_member ? 16u : 0u) |
          (r->is_inline ? 32u : 0u) |
          (r->is_constexpr ? 64u : 0u) |
          (r->defined ? 128u : 0u) |
          (r->is_explicit_constructor ? 256u : 0u) |
          (has_this ? 512u : 0u) |
          (r->compiler_generated ? 1024u : 0u);
      attributes |= (is_noexcept ? 8192u : 0u);
      // GNU weak/section function attributes mirror the per-global
      // record 100 encoding bits (weak, explicit section) on the routine's
      // own flag word: bits 2048 and 4096 here, plus the complete section
      // name as record 22's fourth field. An absent section is distinct
      // from an empty name; Rust rejects a bit/text mismatch.
#if GNU_EXTENSIONS_ALLOWED
      attributes |= (r->is_weak ? 2048u : 0u);
#endif
      std::string native_section_text;
      edgcpp_field native_section = absent();
#if GNU_EXTENSIONS_ALLOWED || REDEFINE_EXTNAME_PRAGMA_ENABLED
      // A routine's section name does NOT live on a_routine itself (unlike
      // a_variable::section): it is in the lazily allocated GNU supplement,
      // a_gnu_routine_supplement::section, reached via gnu_extra_info.
      // gnu_routine_supp_or_null is EDG's non-allocating accessor macro.
      const auto *gnu_supp = gnu_routine_supp_or_null(r);
      if (gnu_supp != nullptr && gnu_supp->section != nullptr) {
        attributes |= 4096u;
        // txt() borrows string storage: keep it alive through emit_record.
        native_section_text = gnu_supp->section;
        native_section = txt(native_section_text);
      }
#endif
      emit_record(22, {num(routine_symbol),
                       num(static_cast<unsigned>(r->special_kind)),
                       num(attributes), native_section});
      // Record 79: EDG-authored *logical* virtual member numbering and
      // class virtual-info location. IA64_ABI in EDG means an Itanium-style
      // class ABI, but an EDG virtual function number is NOT by itself a
      // machine vtable slot, vtable address point or this-adjustment.
      // This source witness remains diagnostic-only: never authorize an
      // indirect call or a live class-object dereference from it.
      if (!C_mode() && r->is_virtual) {
        if (owning_class == nullptr ||
            (owning_class->kind != tk_class &&
             owning_class->kind != tk_struct)) {
          report_incomplete_snapshot();
        } else {
          const uint32_t owner_id = emit_type(owning_class, 0);
          const bool numbered = !r->is_consteval &&
              !r->is_constexpr_intrinsic &&
              r->number.virtual_function != VIRTUAL_FUNCTION_NUMBER_NONE;
          const auto *class_info =
              owning_class->variant.class_struct_union.extra_info;
          const bool has_virtual_info =
              !owning_class->incomplete &&
              owning_class->variant.class_struct_union.any_virtual_functions &&
              class_info != nullptr;
          uint32_t shared_base = 0;
          if (has_virtual_info &&
              class_info->virtual_function_info_base_class != nullptr) {
            a_type_ptr base =
                class_info->virtual_function_info_base_class->type;
            if (base == nullptr) {
              report_incomplete_snapshot();
            } else {
              shared_base = emit_type(base, 0);
            }
          }
          if (owner_id == 0) {
            report_incomplete_snapshot();
          } else {
            emit_record(RECORD_NATIVE_VIRTUAL_MEMBER_INFO, {
                num(routine_symbol), num(owner_id),
                numbered ? num(static_cast<uint64_t>(
                    r->number.virtual_function)) : absent(),
                has_virtual_info ? num(static_cast<uint64_t>(
                    class_info->virtual_function_info_offset)) : absent(),
                shared_base ? num(shared_base) : absent()});
          }
        }
      }
      // EDG's active (non-patch) mode exposes the generated startup body
      // as a compiler-created routine, not as an __link data object. EDG's
      // C-generating backend identifies these functions through the raw
      // IL_LOWERING_INIT_ROUTINE_PREFIX ("__sti__") name convention. Require
      // the *native compiler-generated flag* and a definition; never use
      // demangled user names or treat this as a complete .init_array plan.
#if DO_IL_LOWERING && !SEPARATE_ROUTINES_FOR_FILE_SCOPE_DYNAMIC_INITS
      if (!C_mode() && r->compiler_generated &&
          r->function_def_number != NULL_function_def_number &&
          r->source_corresp.name != nullptr &&
          std::string(r->source_corresp.name).rfind("__sti__", 0) == 0) {
        uint32_t priority = 0;
#if GNU_INIT_PRIORITY_ATTRIBUTE_ALLOWED
        priority = static_cast<uint32_t>(r->init_priority);
#endif
        emit_record(73, {num(routine_symbol), num(priority)});
      }
#endif
      emit_record(1, {txt(name)}, r->function_def_number != NULL_function_def_number);
      if (r->function_def_number != NULL_function_def_number) {
        a_scope_ptr body = scope_for_routine_or_null(r);
        if (body != nullptr) {
          current_dynamic_init_ids.clear();
          current_eh_owner_ids.clear();
          current_dynamic_init_routine=routine_symbol;
          // Discover regions before constructor initializers reference them.
          prepare_lifetimes(body, routine_symbol);
          // Constructor/member initialization is C++ only. C function scopes
          // still get the mandatory zero-count witness, but their C++-only
          // constructor list is never traversed.
          a_constructor_init_ptr constructors = C_mode() ? nullptr :
              body->variant.routine.constructor_inits;
          // Count EDG-owned initializer entries independently from the
          // record-20 emission loop. Even zero entries have a witness.
          uint32_t native_initializer_count = 0;
          if (!native_next_count(constructors,native_initializer_count)) return;
          emit_record(RECORD_NATIVE_CONSTRUCTOR_INITIALIZER_COUNT,
                      {num(routine_symbol), num(native_initializer_count)});
          // The function scope owns constructor/destructor subobject
          // initialization entries, ordered by actual execution order.
          unsigned init_position = 0;
          for (a_constructor_init_ptr init = constructors;
               init != nullptr;
               init = init->next, ++init_position) {
            uint32_t target_type = 0;
            uint32_t target_symbol = 0;
            if ((init->kind == cik_virtual_base_class ||
                 init->kind == cik_direct_base_class) &&
                init->variant.base_class != nullptr) {
              target_type = emit_type(init->variant.base_class->type, 0);
            } else if (init->kind == cik_field && init->variant.field != nullptr) {
              a_field_ptr field = init->variant.field;
              const char *field_name = source_name(field->source_corresp);
              target_symbol = emit_symbol(field, 3,
                                          field_name == nullptr ? "" : field_name);
            }
            unsigned flags = (init->compiler_generated ? 1u : 0u) |
                             (init->is_braced ? 2u : 0u) |
                             (init->use_field_initializer ? 4u : 0u) |
                             (init->is_pack_expansion ? 8u : 0u);
            emit_record(20, {num(emit_symbol(r, 1, name)), num(init_position),
                             num(static_cast<unsigned>(init->kind)),
                             target_type ? num(target_type) : absent(),
                             target_symbol ? num(target_symbol) : absent(),
                             num(flags)});
            // Capture initializer expression trees separately from function
            // body statements. Only dynamic-init variants documented to own
            // an expression are safe to dereference here.
            an_expr_node_ptr init_expr = nullptr;
            if (init->initializer != nullptr &&
                (init->initializer->kind == dik_expression ||
                 init->initializer->kind == dik_class_result_via_ctor)) {
              init_expr = init->initializer->variant.expression;
            }
            // Independently count executable roots in the dynamic-init union.
            // The legacy expression view may select a source-only fallback;
            // it must never be mistaken for complete executable ownership.
            const auto owned = dynamic_init_expression_children(init->initializer);
            uint32_t executable_count = 0;
            std::unordered_set<an_expr_node_ptr> seen_roots;
            for (auto root = owned.first; root != nullptr;
                 root = owned.linked_list ? root->next : nullptr) {
              if (executable_count==std::numeric_limits<uint32_t>::max() ||
                  !seen_roots.insert(root).second) {
                report_incomplete_snapshot();
                break;
              }
              ++executable_count;
            }
            const unsigned selected = init_expr != nullptr ? 1u :
                (init->source_expr != nullptr ? 2u : 0u);
            const bool shared_root = init->source_expr != nullptr &&
                seen_roots.find(init->source_expr) != seen_roots.end();
            emit_record(RECORD_NATIVE_CONSTRUCTOR_INIT_PROVENANCE,
                        {num(routine_symbol), num(init_position),
                         init->initializer != nullptr ?
                           num(static_cast<unsigned>(init->initializer->kind)) : absent(),
                         num(executable_count), num(init->source_expr != nullptr),
                         num(shared_root), num(selected)});
            emit_dynamic_init_identity(init->initializer,0,init_position,"");
            emit_initializer_constant_root(init->initializer,
                {routine_symbol,init_position,0,"",""});
            if (init_expr == nullptr) init_expr = init->source_expr;
            emit_record(RECORD_NATIVE_CONSTRUCTOR_ROOT_ADMISSION,
                        {num(routine_symbol),num(init_position),
                         num(init_expr != nullptr ? 1 : 0)});
            if (init_expr != nullptr) {
              emit_initializer_expr(init_expr, routine_symbol, "0", "", true, init_position);
            }

          }
          // Function memory regions may be recycled by EDG. Do not carry
          // raw scope-pointer-to-statement links across function bodies.
          scope_statement_paths.clear();
          if (body->assoc_block != nullptr) {
            scope_statement_paths.emplace(body, "0");
          }
          // Independent roots from the EDG function scope, not from the
          // already exported event-38 list. Always emit even if both are null.
          const auto body_region = current_lifetime_ids.find(body->lifetime);
          const auto static_region = current_lifetime_ids.find(
              body->variant.routine.lifetime_of_local_static_vars);
          if ((body->lifetime != nullptr &&
               body_region == current_lifetime_ids.end()) ||
              (body->variant.routine.lifetime_of_local_static_vars != nullptr &&
               static_region == current_lifetime_ids.end())) {
            report_incomplete_snapshot();
          }
          emit_record(RECORD_NATIVE_LIFETIME_ROOT_ADMISSION,
                      {num(routine_symbol),
                       body_region == current_lifetime_ids.end() ?
                           absent() : num(body_region->second),
                       static_region == current_lifetime_ids.end() ?
                           absent() : num(static_region->second)});
          emit_statements(body->assoc_block, name, "", "");
          emit_function_locals(body, routine_symbol, r, name);
          current_lifetime_ids.clear();
          current_dynamic_init_ids.clear();
          current_eh_owner_ids.clear();
          current_dynamic_init_routine=0;
        }
      }
    }
  }
  for (a_variable_ptr v = scope->variables; v != nullptr; v = v->next) {
    if (source_name(v->source_corresp) != nullptr) {
      std::string name = declaration_name(v->source_corresp, false);
      uint32_t symbol_id = emit_symbol(v, 2, name);
      emit_variable_type(v);
      // 47: file/global storage metadata; keep native classification out
      // of the Rust codegen. A declaration with an explicit initializer is
      // a definition even when its storage class says extern.
      const bool is_local = v->source_corresp.is_local_to_function ||
                            name.find(")::") != std::string::npos;
      (void)is_local;
      emit_global_storage_records(v, symbol_id, name, false);
      // EDG's separate-init configuration preserves a direct native pointer
      // from each file/namespace variable to the routine lowering assigned.
      // The normal configuration has no such IL field and MUST NOT invent it
      // from generated startup-call order or a drained dynamic_inits list.
#if SEPARATE_ROUTINES_FOR_FILE_SCOPE_DYNAMIC_INITS
      if (!v->is_thread_local && !is_local &&
          (scope->kind == sck_file || scope->kind == sck_namespace) &&
          v->init_routine.dynamic_init_routine != nullptr) {
        a_routine_ptr init = v->init_routine.dynamic_init_routine;
        const char *raw = source_name(init->source_corresp);
        const uint32_t init_id = emit_symbol(init, 1, raw != nullptr ?
            declaration_name(init->source_corresp, true, true) :
            "<EDG-separate-dynamic-init-routine>");
        if (init_id == 0 || symbol_id == 0) {
          report_incomplete_snapshot();
        } else {
          emit_record(RECORD_FILE_SCOPE_DYNAMIC_INIT_OWNER,
                      {num(symbol_id),num(init_id)});
        }
      }
#endif
      // Source-owned materialization classification (event 100) is emitted
      // together with this variable's storage identity above.
      if ((v->storage_class == sc_static || v->is_thread_local) &&
          v->source_corresp.is_local_to_function) {
        if (v->source_corresp.enclosing_routine != nullptr &&
            source_name(v->source_corresp) != nullptr) {
          pending_static_locals.push_back(
              {v, v->source_corresp.enclosing_routine});
        } else if (name.find(")::") != std::string::npos) {
          pending_named_statics.push_back({v, name});
        }
      } else if ((v->storage_class == sc_static || v->is_thread_local) &&
                 name.find(")::") != std::string::npos) {
        // Some EDG lowering modes clear is_local_to_function and the
        // cross-region enclosing_routine pointer on hoisted statics.
        pending_named_statics.push_back({v, name});
      }
      // The exact native initializer classification (event 14) and constant
      // aggregate image with its symbolic relocations (events 51/52/102/
      // 103/105/120) are emitted once by emit_global_storage_records above,
      // for file-scope objects and function-local static/TLS objects alike.
      // In the optional legacy patch-startup mode EDG records its root
      // as a *routine address* in its compiler-generated "__link" static
      // aggregate. Preserve the exact native function pointer, rather than
      // inferring __sti__ spellings. This records a startup root only; the
      // runtime destruction-registration path is still unproven.
#if DO_IL_LOWERING && USE_PATCH_INIT_STARTUP
      if (!C_mode() && v->lowering_generated &&
          v->storage_class == sc_static &&
          source_name(v->source_corresp) != nullptr &&
          std::strcmp(source_name(v->source_corresp), "__link") == 0) {
        a_constant_ptr aggregate = v->init_kind == initk_static ?
                                   v->initializer.constant : nullptr;
        if (aggregate == nullptr || aggregate->kind != ck_aggregate ||
            aggregate->variant.aggregate.has_dynamic_init_component) {
          report_incomplete_snapshot();
        } else {
          a_constant_ptr first = aggregate->variant.aggregate.first_constant;
          a_constant_ptr middle = first != nullptr ? first->next : nullptr;
          a_constant_ptr last = middle != nullptr ? middle->next : nullptr;
          if (first == nullptr || middle == nullptr || last == nullptr ||
              last->next != nullptr || middle->kind != ck_address ||
              middle->variant.address.kind != abk_routine ||
              middle->variant.address.variant.routine == nullptr ||
              middle->variant.address.offset != 0 ||
              middle->variant.address.one_past_the_end ||
              middle->variant.address.is_object_reflection) {
            report_incomplete_snapshot();
          } else {
            a_routine_ptr root = middle->variant.address.variant.routine;
            const char *raw = source_name(root->source_corresp);
            const uint32_t startup = emit_symbol(root, 1, raw != nullptr ?
                declaration_name(root->source_corresp, true, true) :
                "<EDG-lowered-startup-routine>");
            if (startup != 0) {
              emit_record(72, {num(symbol_id), num(startup)});
            } else {
              report_incomplete_snapshot();
            }
          }
        }
      }
#endif
      // The initk_static constant aggregate image and its symbolic
      // relocations were already emitted once by
      // emit_global_storage_records above (shared with function-local
      // static/TLS storage); dynamic initializers stay opaque here.
      if (v->init_kind == initk_dynamic && v->initializer.dynamic != nullptr) {
        a_dynamic_init_ptr dyn = v->initializer.dynamic;
        an_expr_node_ptr expr = nullptr;
        if (dyn->kind == dik_expression || dyn->kind == dik_class_result_via_ctor) {
          expr = dyn->variant.expression;
        }
        emit_file_init_identity(dyn,0,symbol_id,"",0,"");
        emit_initializer_constant_root(dyn,{symbol_id,0,2,"",""});
        emit_record(16, {num(symbol_id), num(static_cast<unsigned>(dyn->kind)),
                         expr != nullptr ? num(static_cast<unsigned>(expr->kind)) : absent(),
                         expr != nullptr && expr->kind == enk_operation ?
                             num(static_cast<unsigned>(expr->variant.operation.kind)) : absent()});
        if (expr != nullptr) emit_initializer_expr(expr, symbol_id, "0", "");
      }
      emit_record(2, {txt(name)}, 0);
    }
  }
}

static a_scope_ptr collect_named_type(a_type_ptr t,a_scope_ptr scope)
{
    if (source_name(t->source_corresp) != nullptr) {
      std::string name = declaration_name(t->source_corresp, false);
      const uint32_t named_type_id = emit_type(t, 0);
      if (!C_mode() && (t->kind == tk_class || t->kind == tk_struct ||
           t->kind == tk_union) && named_type_id != 0) {
        named_class_types.emplace(name, named_type_id);
      }
      emit_record(3, {txt(name)}, 0);
      // C tags have no C++ class member scope; field_list is already
      // exported above by emit_type. Do not traverse a class supplement
      // or nested member scope in C mode.
      if (!C_mode() && (t->kind == tk_class || t->kind == tk_struct ||
           t->kind == tk_union) &&
          t->variant.class_struct_union.extra_info != nullptr) {
        a_scope_ptr members = t->variant.class_struct_union.extra_info->assoc_scope;
        if (members != nullptr && members != scope) {
          return members;
        }
      }
    }
  return nullptr;
}

// Emit storage and constant-image metadata for referenced compiler-generated
// file-scope complex/vector temporaries. These have no source name, so the
// ordinary source-named global loop cannot expose them. Rust synthesizes a
// local ELF spelling from the stable symbol ID and validates the complete
// type/layout before using the image.
static void emit_referenced_complex_temporaries()
{
  for (const void *raw : referenced_complex_temporaries) {
    a_variable_ptr v = const_cast<a_variable_ptr>(
        static_cast<const a_variable *>(raw));
    if (v == nullptr || !emitted_complex_temporaries.insert(v).second) continue;
    if (v->source_corresp.is_local_to_function ||
        v->source_corresp.enclosing_routine != nullptr) continue;
    if (v->storage_class != sc_static) {
      report_incomplete_snapshot();
      continue;
    }
    const uint32_t symbol_id = emit_symbol(v, 2, "<initialized>");
    const uint32_t ty = emit_variable_type(v);
    if (symbol_id == 0 || ty == 0) {
      report_incomplete_snapshot();
      continue;
    }
    emit_record(47, {num(symbol_id), num(2),
                     num(v->has_explicit_initializer ? 1u : 0u),
                     num(0), num(0)});
    emit_record(RECORD_NATIVE_GLOBAL_MATERIALIZATION,
                {num(symbol_id), num(8u | 16u), absent(), absent()});
    if (v->init_kind == initk_static && v->initializer.constant != nullptr) {
      std::string hex;
      if (aggregate_initializer_image(v->initializer.constant, v->type, hex)) {
        emit_record(51, {num(symbol_id), num(ty), txt(hex)});
      } else {
        report_incomplete_snapshot();
      }
    } else {
      report_incomplete_snapshot();
    }
  }
}

// Class scopes may be reached from several declarations, so retain the
// original global visited set. Resume each type/namespace list only after
// its child scope is complete; preserve symbol IDs and scope-key order.
static void collect_scope(a_scope_ptr root,const std::string &root_prefix)
{
  if (root==nullptr || current_callback==nullptr) return;
  struct frame {
    a_scope_ptr scope;
    a_type_ptr next_type;
    a_namespace_ptr next_namespace;
    size_t prefix_size;
  };
  std::vector<frame> stack;
  std::string prefix=root_prefix;
  // The contents pass walks routine lists twice. Certify each native
  // declaration list once before either pass so a cycle cannot hang
  // symbol collection or manufacture repeated declarations.
  auto acyclic_list=[](auto first) {
    if (edg_bridge::acyclic_next_list(first)) return true;
    report_incomplete_snapshot();
    return false;
  };
  auto enter=[&](a_scope_ptr scope) {
    if (scope==nullptr || visited_scopes.find(scope)!=visited_scopes.end())
      return true;
    if (!acyclic_list(scope->routines) || !acyclic_list(scope->variables) ||
        !acyclic_list(scope->types) || !acyclic_list(scope->namespaces))
      return false;
    visited_scopes.insert(scope);
    collect_scope_contents(scope,prefix);
    stack.push_back({scope,scope->types,scope->namespaces,prefix.size()});
    return true;
  };
  if (!enter(root)) return;
  while (!stack.empty()) {
    auto &work=stack.back();
    prefix.resize(work.prefix_size);
    if (work.next_type!=nullptr) {
      auto t=work.next_type;
      work.next_type=t->next;
      auto members=collect_named_type(t,work.scope);
      if (!enter(members)) return;
    } else if (work.next_namespace!=nullptr) {
      auto ns=work.next_namespace;
      work.next_namespace=ns->next;
      if (ns->is_namespace_alias) continue;
      const char *name=ns->source_corresp.name;
      prefix+=(name!=nullptr?name:"<anonymous>");
      emit_record(4,{txt(prefix)});
      prefix+="::";
      if (!enter(ns->variant.assoc_scope)) return;
    } else {
      stack.pop_back();
    }
  }
  emit_referenced_complex_temporaries();
}

// Report the source inclusion tree only for callers requesting dependencies.
// The native tree distinguishes actual files from #line display aliases.
static void report_dependencies(a_source_file_ptr file, bool system_parent) {
  for (; file != nullptr; file = file->next) {
    const bool system = system_parent || file->from_system_include_dir;
    if (file->full_name != nullptr) {
      current_dependency_callback(current_dependency_data, file->full_name,
                                  std::strlen(file->full_name), system ? 1u : 0u);
    }
    report_dependencies(file->first_child_file, system);
  }
}

void back_end(void)
{
  if (current_callback == nullptr) return;
  invalidate_live_region_cache();
  live_class_routines.clear();
  live_type_by_id.clear();
  pending_class_proofs.clear();
#if IL_SHOULD_BE_WRITTEN_TO_FILE
  // Keep the same in-memory/serialized-IL contract as EDG c_gen_be.c.
  primary_source_file_name = nullptr;
  if (!skip_il_read) {
    il_read(f_il_output);
  }
  if (il_header.primary_source_file == nullptr) {
    report_incomplete_snapshot();
    return;
  }
  primary_source_file_name = il_header.primary_source_file->file_name;
#endif
  if (il_header.primary_scope == nullptr) {
    report_incomplete_snapshot();
    return;
  }
  // EDG's normal C-backend entry point runs after front-end wrap-up. Read
  // the native, lowered IL directly; do not interpose on EDG's lowering.
  // In particular, indirect calls provide no original virtual routine
  // identity or machine vtable slot guarantee without a stable IL witness.
  // EDG's actual chosen language dialect, not a filename, flag heuristic
  // or the presence of an already-mangled C++ symbol.
  emit_record(64, {num(C_mode() ? 0 : 1)});
  if (current_dependency_callback != nullptr) {
    report_dependencies(il_header.primary_source_file, false);
  }
  // Snapshot data while EDG owns the IL. Names are copied by Rust callback.
  collect_scope(il_header.primary_scope, "");

  // EDG explicitly owns this ordered runtime initialization schedule when
  // the separate-file-scope-init configuration is enabled. Preserve the
  // actual routine pointers and order, never reconstruct names/calls from
  // source spelling. These records are diagnostic only: they are not a
  // complete C++ startup/shutdown or ELF admission certificate.
#if SEPARATE_ROUTINES_FOR_FILE_SCOPE_DYNAMIC_INITS
  a_routine_list_entry_ptr init_entry =
      il_header.file_scope_dynamic_init_routines;
  std::size_t init_position = 0,init_count=0;
  if (!native_next_count(init_entry,init_count)) return;
  for (; init_entry != nullptr;
       init_entry = init_entry->next, ++init_position) {
    a_routine_ptr routine = init_entry->routine;
    if (routine == nullptr) {
      report_incomplete_snapshot();
      break;
    }
    const char *raw = source_name(routine->source_corresp);
    const std::string name = raw != nullptr ?
        declaration_name(routine->source_corresp, true, true) :
        "<EDG-file-scope-initializer>";
    const uint32_t routine_symbol = emit_symbol(routine, 1, name);
    emit_record(67, {num(static_cast<unsigned>(init_position)),
                     num(routine_symbol)});
  }
  emit_record(66, {num(1), num(init_entry == nullptr ? 1 : 0)});
#else
  emit_record(66, {num(0), num(0)});
#endif

  // After every routine has been registered, recover static locals that
  // EDG moved into the file-scope memory region. Their source correspondence
  // still points to the enclosing routine, but deliberately not to a
  // function/block scope across memory regions. Do not invent a scope ID.
  std::unordered_set<const void *> seen_static;
  for (const PendingStaticLocal &entry : pending_static_locals) {
    if (!seen_static.insert(entry.variable).second ||
        emitted_routines.find(entry.routine) == emitted_routines.end()) {
      continue;
    }
    const auto routine = symbol_ids.find(entry.routine);
    const auto variable = symbol_ids.find(entry.variable);
    if (routine != symbol_ids.end() && variable != symbol_ids.end()) {
      emit_record(32, {num(routine->second), num(variable->second)});
    }
  }
  // Hoisted static locals can lose even their enclosing_routine pointer.
  // A demangled full function signature followed by "::local" is specific
  // enough to restore ownership, but only for a unique routine match.
  for (const PendingNamedStatic &entry : pending_named_statics) {
    if (seen_static.find(entry.variable) != seen_static.end()) continue;
    const void *owner = nullptr;
    bool ambiguous = false;
    for (const auto &candidate : routine_names) {
      if (emitted_routines.find(candidate.first) == emitted_routines.end())
        continue;
      a_routine_ptr routine = static_cast<a_routine_ptr>(
          const_cast<void *>(candidate.first));
      const std::string signature =
          declaration_name(routine->source_corresp, true, true) + "::";
      if (entry.qualified_name.compare(0, signature.size(), signature) == 0) {
        if (owner != nullptr && owner != candidate.first) {
          ambiguous = true;
          break;
        }
        owner = candidate.first;
      }
    }
    if (owner == nullptr || ambiguous) continue;
    const auto routine = symbol_ids.find(owner);
    const auto variable = symbol_ids.find(entry.variable);
    if (routine != symbol_ids.end() && variable != symbol_ids.end()) {
      seen_static.insert(entry.variable);
      emit_record(32, {num(routine->second), num(variable->second)});
    }
  }
  for (const PendingMember &candidate : unresolved_members) {
    if (emitted_member_edges.find(candidate.routine) != emitted_member_edges.end()) {
      continue;
    }
    // Require an exact class-name prefix plus "::", not an arbitrary
    // namespace prefix. The longest match handles nested classes.
    uint32_t owner = 0;
    size_t best_length = 0;
    for (const auto &named_type : named_class_types) {
      const std::string prefix = named_type.first + "::";
      if (prefix.size() > best_length &&
          candidate.name.compare(0, prefix.size(), prefix) == 0) {
        best_length = prefix.size();
        owner = named_type.second;
      }
    }
    if (owner != 0) {
      emitted_member_edges.insert(candidate.routine);
      const auto owner_type = live_type_by_id.find(owner);
      if (owner_type != live_type_by_id.end()) {
        a_routine_ptr routine = static_cast<a_routine_ptr>(
            const_cast<void *>(candidate.routine));
        record_live_class_routine(routine, owner_type->second);
      }
      emit_record(21, {num(owner), num(candidate.symbol)});
    }
  }
  // Class tag symbols and their supplements live in EDG's freed FRONT_END
  // region, while type/supplement/scope/field storage and hoisted member
  // routines remain live. Emit the class proofs after the routine summary
  // has been resolved so the live fallback sees every class member.
  for (const PendingClassProof &proof : pending_class_proofs) {
    const bool cxx_mode = !C_mode();
    const unsigned record_proof = !cxx_mode ? 0u :
        (plain_cpp_record(proof.type) ? 1u :
         (tagless_cpp_storage_only(proof.type) ? 2u : 0u));
    emit_record(63, {num(proof.id), num(record_proof)});
    emit_record(65, {num(proof.id), num(cxx_mode &&
        bounded_cpp_scalar_lifetime(proof.type) ? 1 : 0)});
  }
  pending_class_proofs.clear();
}
} // namespace edg

// EDG's cfe.c declares a custom (non-C/non-C++-generating) back_end()
// in the GLOBAL namespace. In the ordinary C-generating configuration,
// cfe.c calls edg::back_end() instead. Support the documented retained-EH
// source configuration by forwarding to the same source-owned snapshot
// collector, without changing production C-backend ABI or its symbol.
#if !BACK_END_IS_C_GEN_BE && !BACK_END_IS_CP_GEN_BE
void back_end(void) { edg::back_end(); }
#endif

extern "C" int edgcpp_compile(int argc, char **argv,
                               edgcpp_il_callback callback, void *user_data)
{
  if (callback == nullptr || argc <= 0 || argv == nullptr)
    return -1; // Missing required C ABI arguments, never crash.
  if (current_callback != nullptr) {
    return -1; // Recursive invocation not supported.
  }
  type_ids.clear();
  symbol_ids.clear();
  static_literal_ids.clear();
  literal_identity_ids.clear();
  edg::file_init_ids.clear();
  edg::file_lifetime_ids.clear();
  current_dynamic_init_ids.clear();
  current_eh_owner_ids.clear();
  current_dynamic_init_routine=0;
  weak_image_diagnostic_count = 0;
  visited_scopes.clear();
  emitted_symbol_types.clear();
  current_lifetime_ids.clear();
  scope_statement_paths.clear();
  emitted_routines.clear();
  emitted_member_edges.clear();
  emitted_global_storage_records.clear();
  emitted_local_static_inits.clear();
  routine_names.clear();
  used_routine_names.clear();
  unresolved_members.clear();
  named_class_types.clear();
  pending_static_locals.clear();
  pending_named_statics.clear();
  referenced_complex_temporaries.clear();
  emitted_complex_temporaries.clear();
  current_callback = callback;
  current_user_data = user_data;
  // EDG is built with -fno-exceptions; its callable path returns a status.
  // Do not introduce an exception handler compiled with incompatible flags.
  int status = edg::edg_main(argc, argv);
  current_callback = nullptr;
  current_user_data = nullptr;
  type_ids.clear();
  symbol_ids.clear();
  static_literal_ids.clear();
  literal_identity_ids.clear();
  edg::file_init_ids.clear();
  edg::file_lifetime_ids.clear();
  current_dynamic_init_ids.clear();
  current_eh_owner_ids.clear();
  current_dynamic_init_routine=0;
  weak_image_diagnostic_count = 0;
  visited_scopes.clear();
  emitted_symbol_types.clear();
  current_lifetime_ids.clear();
  scope_statement_paths.clear();
  emitted_routines.clear();
  emitted_member_edges.clear();
  emitted_global_storage_records.clear();
  emitted_local_static_inits.clear();
  routine_names.clear();
  used_routine_names.clear();
  unresolved_members.clear();
  named_class_types.clear();
  pending_static_locals.clear();
  pending_named_statics.clear();
  referenced_complex_temporaries.clear();
  emitted_complex_temporaries.clear();
  return status;
}

// A separate optional channel keeps the established IL wire protocol unchanged.
extern "C" int edgcpp_compile_with_dependencies(
    int argc, char **argv, edgcpp_il_callback callback, void *user_data,
    edgcpp_dependency_callback deps, void *deps_data) {
  if (deps == nullptr || current_callback != nullptr ||
      current_dependency_callback != nullptr) return -1;
  current_dependency_callback = deps;
  current_dependency_data = deps_data;
  int result = edgcpp_compile(argc, argv, callback, user_data);
  current_dependency_callback = nullptr;
  current_dependency_data = nullptr;
  return result;
}

/* Stable semantic discriminants for the optional Rust reference backend.
 * Never duplicate EDG's private numeric enum layout in Rust. */
extern "C" unsigned edgcpp_codegen_kind(unsigned category, unsigned value)
{
  using namespace edg;
  if (category == 1) {
    if (value == static_cast<unsigned>(stmk_return)) return 1;
    if (value == static_cast<unsigned>(stmk_block)) return 2;
    if (value == static_cast<unsigned>(stmk_if)) return 3;
    if (value == static_cast<unsigned>(stmk_decl)) return 4;
    if (value == static_cast<unsigned>(stmk_init)) return 5;
    if (value == static_cast<unsigned>(stmk_expr)) return 6;
    if (value == static_cast<unsigned>(stmk_while)) return 7;
    if (value == static_cast<unsigned>(stmk_end_test_while)) return 8;
    if (value == static_cast<unsigned>(stmk_for)) return 9;
    if (value == static_cast<unsigned>(stmk_goto)) return 10;
    if (value == static_cast<unsigned>(stmk_label)) return 11;
    if (value == static_cast<unsigned>(stmk_stmt_expr_result)) return 12;
    if (value == static_cast<unsigned>(stmk_switch)) return 13;
    if (value == static_cast<unsigned>(stmk_switch_case)) return 14;
    if (value == static_cast<unsigned>(stmk_set_vla_size)) return 15;
    if (value == static_cast<unsigned>(stmk_vla_decl)) return 16;
    if (value == static_cast<unsigned>(stmk_constexpr_if)) return 17;
    if (value == static_cast<unsigned>(stmk_range_based_for)) return 18;
    if (value == static_cast<unsigned>(stmk_try_block)) return 19;
    if (value == static_cast<unsigned>(stmk_if_consteval)) return 20;
    if (value == static_cast<unsigned>(stmk_if_not_consteval)) return 21;
    // stmk_empty owns no expression, body or variant fields. Keep it
    // distinct from stmk_expr and every unmapped kind (which returns 0).
    if (value == static_cast<unsigned>(stmk_empty)) return 22;
  } else if (category == 2) {
    if (value == static_cast<unsigned>(enk_constant)) return 1;
    if (value == static_cast<unsigned>(enk_variable)) return 2;
    if (value == static_cast<unsigned>(enk_operation)) return 3;
    // GNU statement expressions own embedded blocks, not just operands.
    if (value == static_cast<unsigned>(enk_statement)) return 4;
    if (value == static_cast<unsigned>(enk_field)) return 5;
    // Named C routine designators are values (function addresses), not data.
    if (value == static_cast<unsigned>(enk_routine)) return 6;
    // Retained layout/type/selection/temporary forms. The size family is
    // kept distinct here (variant family 4 still certifies shared metadata
    // shape) so consumers never substitute sizeof for datasizeof/alignof.
    if (value == static_cast<unsigned>(enk_sizeof)) return 7;
    if (value == static_cast<unsigned>(enk_datasizeof)) return 8;
    if (value == static_cast<unsigned>(enk_alignof)) return 9;
    if (value == static_cast<unsigned>(enk_type_operand)) return 10;
    if (value == static_cast<unsigned>(enk_builtin_operation)) return 11;
    if (value == static_cast<unsigned>(enk_c11_generic)) return 12;
#if BUILTIN_FUNCTIONS_ENABLED
    if (value == static_cast<unsigned>(enk_builtin_choose_expr)) return 13;
#endif
    if (value == static_cast<unsigned>(enk_temp_init)) return 14;
    if (value == static_cast<unsigned>(enk_initializer)) return 15;
    if (value == static_cast<unsigned>(enk_lambda)) return 16;
  } else if (category == 3) {
    if (value == static_cast<unsigned>(eok_add)) return 1;
    if (value == static_cast<unsigned>(eok_subtract)) return 2;
    if (value == static_cast<unsigned>(eok_multiply)) return 3;
    if (value == static_cast<unsigned>(eok_negate)) return 4;
    if (value == static_cast<unsigned>(eok_eq)) return 5;
    if (value == static_cast<unsigned>(eok_ne)) return 6;
    if (value == static_cast<unsigned>(eok_lt)) return 7;
    if (value == static_cast<unsigned>(eok_le)) return 8;
    if (value == static_cast<unsigned>(eok_gt)) return 9;
    if (value == static_cast<unsigned>(eok_ge)) return 10;
    if (value == static_cast<unsigned>(eok_parens)) return 11;
    if (value == static_cast<unsigned>(eok_unary_plus)) return 12;
    if (value == static_cast<unsigned>(eok_and)) return 13;
    if (value == static_cast<unsigned>(eok_or)) return 14;
    if (value == static_cast<unsigned>(eok_xor)) return 15;
    if (value == static_cast<unsigned>(eok_cast)) return 16;
    if (value == static_cast<unsigned>(eok_bool_cast)) return 17;
    if (value == static_cast<unsigned>(eok_assign)) return 18;
    if (value == static_cast<unsigned>(eok_divide)) return 19;
    if (value == static_cast<unsigned>(eok_remainder)) return 20;
    if (value == static_cast<unsigned>(eok_shiftl)) return 21;
    if (value == static_cast<unsigned>(eok_shiftr)) return 22;
    if (value == static_cast<unsigned>(eok_land)) return 23;
    if (value == static_cast<unsigned>(eok_lor)) return 24;
    if (value == static_cast<unsigned>(eok_question)) return 25;
    if (value == static_cast<unsigned>(eok_comma)) return 26;
    if (value == static_cast<unsigned>(eok_complement)) return 27;
    if (value == static_cast<unsigned>(eok_not)) return 28;
    if (value == static_cast<unsigned>(eok_post_incr)) return 29;
    if (value == static_cast<unsigned>(eok_post_decr)) return 30;
    if (value == static_cast<unsigned>(eok_add_assign)) return 31;
    if (value == static_cast<unsigned>(eok_subtract_assign)) return 32;
    if (value == static_cast<unsigned>(eok_multiply_assign)) return 33;
    if (value == static_cast<unsigned>(eok_divide_assign)) return 34;
    if (value == static_cast<unsigned>(eok_remainder_assign)) return 35;
    if (value == static_cast<unsigned>(eok_shiftl_assign)) return 36;
    if (value == static_cast<unsigned>(eok_shiftr_assign)) return 37;
    if (value == static_cast<unsigned>(eok_and_assign)) return 38;
    if (value == static_cast<unsigned>(eok_or_assign)) return 39;
    if (value == static_cast<unsigned>(eok_xor_assign)) return 40;
    if (value == static_cast<unsigned>(eok_pre_incr)) return 41;
    if (value == static_cast<unsigned>(eok_pre_decr)) return 42;
    // Memory/lvalue operators share stable semantic IDs; do not bake EDG
    // private enum discriminants into Rust.
    if (value == static_cast<unsigned>(eok_reference_to)) return 56;
    // Stable native classification for EDG's implicit lvalue adjustment.
    // It can adjust cv *or* substantially alter class object types.
    // Downstream acceptance MUST separately prove exact scalar identity,
    // qualifier/access and absence of class/base adjustment. This record
    // does not license dropping a general lvalue cast.
    if (value == static_cast<unsigned>(eok_lvalue_adjust)) return 57;
    // C varargs operators retain their original EDG operands and result
    // type; va_arg's result type is the expression node type, not an operand.
    if (value == static_cast<unsigned>(eok_va_start)) return 58;
    if (value == static_cast<unsigned>(eok_va_arg)) return 59;
    if (value == static_cast<unsigned>(eok_va_end)) return 60;
    if (value == static_cast<unsigned>(eok_va_copy)) return 61;
    if (value == static_cast<unsigned>(eok_va_start_single_operand)) return 62;
    if (value == static_cast<unsigned>(eok_address_of)) return 43;
    if (value == static_cast<unsigned>(eok_indirect)) return 44;
    if (value == static_cast<unsigned>(eok_subscript)) return 45;
    if (value == static_cast<unsigned>(eok_array_to_pointer)) return 46;
    if (value == static_cast<unsigned>(eok_padd)) return 47;
    if (value == static_cast<unsigned>(eok_psubtract)) return 48;
    if (value == static_cast<unsigned>(eok_pdiff)) return 49;
    if (value == static_cast<unsigned>(eok_padd_assign)) return 50;
    if (value == static_cast<unsigned>(eok_psubtract_assign)) return 51;
    // The right operand of either field operation is an enk_field
    // carrying an identity exported in the record-field table.
    if (value == static_cast<unsigned>(eok_dot_field)) return 52;
    if (value == static_cast<unsigned>(eok_points_to_field)) return 53;
    // Record 18's first_argument must agree with the actual native call
    // operator, not just with how many operands were copied into the graph.
    if (value == static_cast<unsigned>(eok_call)) return 54;
    if (value == static_cast<unsigned>(eok_dot_member_call) ||
        value == static_cast<unsigned>(eok_points_to_member_call) ||
        value == static_cast<unsigned>(eok_dot_pm_call) ||
        value == static_cast<unsigned>(eok_points_to_pm_call)) return 55;
    // GNU vector and C99 complex operators. Keep distinct semantic IDs so
    // the Rust backend never guesses from EDG's private enum layout.
    if (value == static_cast<unsigned>(eok_vector_fill)) return 63;
    if (value == static_cast<unsigned>(eok_vector_subscript)) return 64;
    if (value == static_cast<unsigned>(eok_vector_eq)) return 65;
    if (value == static_cast<unsigned>(eok_vector_ne)) return 66;
    if (value == static_cast<unsigned>(eok_vector_gt)) return 67;
    if (value == static_cast<unsigned>(eok_vector_lt)) return 68;
    if (value == static_cast<unsigned>(eok_vector_ge)) return 69;
    if (value == static_cast<unsigned>(eok_vector_le)) return 70;
    if (value == static_cast<unsigned>(eok_vector_not)) return 71;
    if (value == static_cast<unsigned>(eok_vector_land)) return 72;
    if (value == static_cast<unsigned>(eok_vector_lor)) return 73;
    if (value == static_cast<unsigned>(eok_vector_question)) return 74;
#if C99_IL_EXTENSIONS_SUPPORTED
    if (value == static_cast<unsigned>(eok_real_part)) return 75;
    if (value == static_cast<unsigned>(eok_imag_part)) return 76;
    if (value == static_cast<unsigned>(eok_xconj)) return 77;
    if (value == static_cast<unsigned>(eok_jmultiply)) return 78;
    if (value == static_cast<unsigned>(eok_jdivide)) return 79;
    if (value == static_cast<unsigned>(eok_fjadd)) return 80;
    if (value == static_cast<unsigned>(eok_jfadd)) return 81;
    if (value == static_cast<unsigned>(eok_fjsubtract)) return 82;
    if (value == static_cast<unsigned>(eok_jfsubtract)) return 83;
#endif
  } else if (category == 4) {
    if (value == static_cast<unsigned>(tk_void)) return 4;
    if (value == static_cast<unsigned>(tk_integer)) return 1;
    if (value == static_cast<unsigned>(tk_routine)) return 2;
    if (value == static_cast<unsigned>(tk_typeref)) return 3;
    if (value == static_cast<unsigned>(tk_pointer)) return 5;
    if (value == static_cast<unsigned>(tk_array)) return 6;
    // Keep records distinct from unions and C++ classes; neither may be
    // accepted by the conservative C-struct storage path by accident.
    if (value == static_cast<unsigned>(tk_struct)) return 7;
    if (value == static_cast<unsigned>(tk_class)) return 8;
    if (value == static_cast<unsigned>(tk_union)) return 9;
#if GNU_EXTENSIONS_ALLOWED && GNU_VECTOR_TYPES_ALLOWED
    if (value == static_cast<unsigned>(tk_vector)) return 10;
    if (value == static_cast<unsigned>(tk_scalable_vector)) return 13;
#endif
#if C99_IL_EXTENSIONS_SUPPORTED
    if (value == static_cast<unsigned>(tk_complex)) return 11;
    if (value == static_cast<unsigned>(tk_imaginary)) return 12;
#endif
  } else if (category == 5) {
    // Dynamic-initializer kinds, normalized for the reference backend.
    // Only native dik_zero promises full-object zero initialization.
    if (value == static_cast<unsigned>(dik_zero)) return 1;
    if (value == static_cast<unsigned>(dik_constant)) return 2;
    if (value == static_cast<unsigned>(dik_expression)) return 3;
    if (value == static_cast<unsigned>(dik_class_result_via_ctor)) return 4;
    if (value == static_cast<unsigned>(dik_constructor)) return 5;
    if (value == static_cast<unsigned>(dik_nonconstant_aggregate)) return 6;
    if (value == static_cast<unsigned>(dik_bitwise_copy)) return 7;
    if (value == static_cast<unsigned>(dik_lambda)) return 8;
  } else if (category == 6) {
    // Native variable init-kind witness (record 14) proves record 16 exists.
    if (value == static_cast<unsigned>(initk_dynamic)) return 1;
  } else if (category == 7) {
    // EDG nonportable exception action semantic IDs; unlike native enum
    // discriminants, these remain stable across conditional EH table modes.
    // They are source-IL facts, NOT an executable Itanium EH ABI.
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
    if (value == static_cast<unsigned>(leck_caught_object_address)) return 1;
    if (value == static_cast<unsigned>(leck_thrown_object_address)) return 2;
    if (value == static_cast<unsigned>(leck_cleanup_state)) return 3;
    if (value == static_cast<unsigned>(leck_unreachable_cleanup_state)) return 4;
    if (value == static_cast<unsigned>(leck_function_prologue)) return 5;
    if (value == static_cast<unsigned>(leck_function_epilogue)) return 6;
    if (value == static_cast<unsigned>(leck_catch_epilogue)) return 7;
    if (value == static_cast<unsigned>(leck_try_epilogue)) return 8;
    if (value == static_cast<unsigned>(leck_exception_caught)) return 9;
    if (value == static_cast<unsigned>(leck_exception_started)) return 10;
#if !GENERATE_EH_TABLES
    if (value == static_cast<unsigned>(leck_initialization_completed)) return 11;
#endif
    if (value == static_cast<unsigned>(leck_internal_try)) return 12;
#endif
  } else if (category == 8) {
    // Distinguish an original retained-EH node from ordinary operations.
#if DO_IL_LOWERING && !DO_FULL_PORTABLE_EH_LOWERING
    if (value == static_cast<unsigned>(enk_lowered_eh_construct)) return 1;
#endif
  } else if (category == 9) {
    // Independent expected metadata family, keyed by the original native
    // expression kind, not the presence of event 107.
    if (value == static_cast<unsigned>(enk_builtin_operation)) return 1;
#if BUILTIN_FUNCTIONS_ENABLED
    if (value == static_cast<unsigned>(enk_builtin_choose_expr)) return 2;
#endif
    if (value == static_cast<unsigned>(enk_type_operand)) return 3;
    if (value == static_cast<unsigned>(enk_sizeof) ||
        value == static_cast<unsigned>(enk_datasizeof) ||
        value == static_cast<unsigned>(enk_alignof)) return 4;
    if (value == static_cast<unsigned>(enk_temp_init) ||
        value == static_cast<unsigned>(enk_lambda) ||
        value == static_cast<unsigned>(enk_initializer)) return 5;
    if (value == static_cast<unsigned>(enk_c11_generic)) return 6;
    if (value == static_cast<unsigned>(enk_constant)) return 7;
  } else if (category == 10) {
    // Distinguish an original throw node so its supplement operands
    // (record 123) can be required exactly once per occurrence.
    if (value == static_cast<unsigned>(enk_throw)) return 1;
  } else if (category == 11) {
    // Stable native extended float-kind marker for record 124.
    if (value == static_cast<unsigned>(fk_long_double)) return 1;
    if (value == static_cast<unsigned>(fk_float80)) return 2;
    if (value == static_cast<unsigned>(fk_float128) ||
        value == static_cast<unsigned>(fk_std_float128)) return 3;
  } else if (category == 12) {
    // Only builtin operations with an executable source-owned lowering are
    // normalized: addressof, offsetof, and the retained GNU/Clang vector
    // shuffle and convert operations. Everything else fails closed.
    if (value == static_cast<unsigned>(bok_builtin_addressof)) return 1;
    if (value == static_cast<unsigned>(bok_offsetof)) return 2;
    if (value == static_cast<unsigned>(bok_builtin_shuffle)) return 3;
    if (value == static_cast<unsigned>(bok_builtin_shufflevector)) return 4;
    if (value == static_cast<unsigned>(bok_builtin_convertvector)) return 5;
  }
  return 0;
}
