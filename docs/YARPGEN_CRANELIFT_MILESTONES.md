# Milestone plan: EDG Rust frontend -> bingordo/compiler, with Cranelift reference and YARPGen validation

Status: **M0–M5 completed with explicit scope limits; M5 pointer/array and first real-YARPGen execution gates CI-verified (2026-10-29). Next M6 calls, GNU block-valued expressions and remaining source semantics.**

M0: [versioned YARPGen binary](https://github.com/bingundu/yarpgen/releases/tag/yarpgen-binary-20261028-1),
source SHA `251c5a148ade11d039d5bbbb1e5917b89bd5a785`,
Linux archive SHA-256 `fc3c7c80c10c67782c03f9d8b70c426f942332e78701397a14a5edff81cbc2e8`.

M1: deterministic Python harness, negative classification tests, 10-seed
push CI and manual cohorts up to 100 seeds.
[100-seed GCC/Clang baseline run](https://github.com/bingordo/edgcpp-rust/actions/runs/40648943692):
seeds **12345–12444**, GCC -O0, GCC -O2, Clang -O2, all **100 pass**,
no generator failures and no oracle disagreements. This is the
**GCC/Clang oracle baseline only**: the M5 reference backend now passes **3 of 8 deliberately small, pinned**
YARPGen programs, but this 100-seed GCC-only reference result is **not**
100 EDG/Cranelift passes. Broad generated-C compatibility is still unproven.

Status updated: 2026-10-29 (original plan 2026-10-28).
Development and CI: `bingordo/edgcpp-rust`, branch `cranelift-codegen`.
Source mirror: `bingundu/edgcpp-rust`, branch `cranelift-codegen`.
Generator: `bingundu/yarpgen`, branch `ci/binary-builds`.

## Objective and completion definition

Build a **reasonably complete C reference backend for YARPGen's loop generator**
on Linux x86-64, using EDG's frontend and Cranelift for machine code. The output
must link with a GCC-built YARPGen driver, execute, and agree with independent
GCC/Clang reference results. This is NOT a goal to implement all C++.

The target is the generator's standard C output first, using controlled
generation options to isolate front-end/backend features, followed by ordinary
(unconstrained apart from C language and resource limits) generated C.

Suggested release gates (targets, not claims about current coverage):

* **Functional gate:** 1,000 fixed, recorded `--std=c` seeds under the
  constrained profile: >=95% compile+link+execute with matching results,
  no unexplained wrong-code among accepted programs, and every failure
  categorized. Verify on two independent runs.
* **Breadth gate:** 1,000 fixed seeds with default C generation options,
  except explicitly recorded resource limits: >=90% compile+execute+match,
  zero unexplained mismatches. This is a stretch goal if optional pragmas
  exercise unsupported directives.
* **Stress gate:** 10,000 deterministic or persisted random C seeds on a
  scheduled/manual job with failure bucketing and reproduction, not on every
  push. Do not relabel unsupported cases as passes.
* **Safety gate:** Unsupported/ambiguous language forms fail with diagnostics
  without emitting an object that could be silently wrong.
* **Interop gate:** `func.c` compiled by EDG/Cranelift and `driver.c` by GCC
  run in one process. ABI, external data relocations, and linkage are tested.
* **Correctness across Cranelift modes:** test `opt_level=none` and `speed`
  on a smaller fixed corpus, alongside GCC `-O0`/`-O2` and Clang where
  available.

Do not call it "95% C compliant": the gate concerns a *pinned YARPGen
distribution* under stated flags and seeds, not all C programs.

## Verified starting point

The current reference backend already supports a deliberately narrow
**signed-i64** C-linkage function ABI, integer constants, locals,
add/subtract/multiply/negate, comparisons, bitwise AND/OR/XOR, if/else,
for/while/do loops, compiler-generated loop break/continue, SSA joins and
ELF object emission. GCC differential CI, bridge tests and negative ABI
checks currently pass. This is not yet sufficient to link generated YARPGen.

Current blockers: functions returning `void`, all narrower/unsigned C
scalar types, normal C promotions/conversions, C expressions with side
effects, global/external data access, arrays/pointers, parameters of varying
types and calls, wider control-flow constructs, and C translation-unit
linkage. The existing `lower_edg()` helper is a historical pure-expression
API; `emit_edg_object()` uses `codegen/cfg.rs`.

### What YARPGen actually emits

`bingundu/yarpgen` is the modern loop-generating YARPGen branch, not the
separate historic scalar `v1` generator. `--std=c` produces `init.h`,
`func.c`, `driver.c`; `--std=c++` produces corresponding `.cpp` files.
`func.c` defines `void test(...)`, which reads/writes external scalar
variables or arrays and may accept scalar/array parameters. `driver.c`
defines the globals, initializes them, calls `test`, hashes globals,
and prints a decimal result. Therefore **support for calls, void, external
data and typed memory is essential**; supporting more i64 operations alone
cannot run typical YARPGen outputs.

YARPGen's advertised correctness excludes undefined behavior but permits
implementation-defined behavior. Capture target/ABI/optimization flags and
validate the GCC/Clang oracle; do not assume all implementation-defined
behavior is identical across configurations.

### Critical distribution finding — no release yet

As inspected on 2026-10-28, `bingundu/yarpgen` has **zero published
GitHub Releases**. Workflow
`.github/workflows/binary-builds.yml` on `ci/binary-builds` successfully
uploads Linux x86-64 (plus aarch64/macOS/Windows) binary archives as
**Actions artifacts**. The latest successful binary workflow checked was
[run 39382815359](https://github.com/bingundu/yarpgen/actions/runs/39382815359).
Its artifacts expire on **2026-11-19**. On a `v*` tag push, the same
workflow's `release` job publishes permanent versioned GitHub Release
assets. **M0 must create/verify such a release**; do not pin an expiring
Actions artifact as a permanent build dependency. Until then, an Actions
artifact can serve only as a temporary manual bootstrap.

## M2 implementation checkpoint (2026-10-28)

The first M2 implementation landed in
[bingordo/edgcpp-rust](https://github.com/bingordo/edgcpp-rust/tree/cranelift-codegen)
and passed [CI #40654173606](https://github.com/bingordo/edgcpp-rust/actions/runs/40654173606).

* EDG bridge exports ordinary 8/16/32/64-bit integer widths and signedness.
* CFG emitter supports `void` return signatures and `return;`, including
  implicit fallthrough returns from void functions.
* Cranelift signatures use actual parameter and result widths for safe
  direct parameter/constant returns, with proper parameter widening and
  return narrowing. Signed 8-bit, unsigned 32-bit and 16-bit direct returns
  have GCC native execution checks.
* **Completed next checkpoint** in
  [CI #40661637692](https://github.com/bingordo/edgcpp-rust/actions/runs/40661637692):
  signed/unsigned 8–64-bit pure-return expressions carry EDG's native types
  through the CFG lowering. Integer conversions and intermediate truncation
  are explicit; unsigned arithmetic wraps at the source width; signedness
  determines signed vs unsigned relational comparison predicates. Unsigned
  64-bit constants preserve all bits. GCC differential execution passed
  expanded edge-case fixtures, along with 93 bridge tests, six targeted
  codegen tests, native ELF execution and negative ABI checks.
* **Typed local SSA checkpoint:** [CI #40687389836](https://github.com/bingordo/edgcpp-rust/actions/runs/40687389836)
  passed GCC differential tests for narrow signed/unsigned locals, local
  assignments, 8/16/32-bit truncation and wrapping, conditionals, loops
  and return narrowing. Each store normalizes to the local's declared
  C width/sign and stores the canonical value in an I64 SSA variable;
  no special-purpose peephole pass was introduced. Any return site
  now honors the routine's ABI result width.
* **Native boolean checkpoint:** [CI #40687818445](https://github.com/bingordo/edgcpp-rust/actions/runs/40687818445)
  passed after adding EDG's native bool_type metadata, distinct from plain
  unsigned 8-bit integers. C _Bool/C++ bool conversions, parameter/result
  ABIs and local stores canonicalize nonzero to 1; native differential
  fixtures test zero, positive, negative, and branch-dependent assignments.
* **Still unsupported (later milestones):** qualified, volatile or
  address-taken locals, global memory, pointers/aggregates, calls, and
  floating-point types. The CFG emitter now supports sequenced scalar
  side effects and short-circuit logic. The legacy expression-only
  API remains signed-i64.
* **M2 scalar checkpoint:** ordinary integer/`_Bool` parameters, returns,
  typedef-aware width/sign and local SSA are validated, including C11.
  Volatile/addressable/qualified object semantics require M4 memory and
  will not be silently emulated as pure SSA scalars.

## M4 completed: scalar global memory and ELF linkage (2026-10-29)

The reference backend now emits typed global scalar loads and stores, linked
external data relocations, file-scope initialized data and zero-initialized BSS,
including internal and exported storage. The EDG bridge records native
storage/linkage metadata and resolves variables by symbol identity. M3
sequencing, conversions and compound assignments are reused unchanged.

[CI #40794318473](https://github.com/bingordo/edgcpp-rust/actions/runs/40794318473)
passes GCC differential execution with four globals defined in the C driver.
[CI #40794819868](https://github.com/bingordo/edgcpp-rust/actions/runs/40794819868)
passes additional object-owned data/BSS/internal-linkage execution and the
existing bridge, Cranelift, scalar C11 and negative tests.
See [M4 implementation and acceptance](M4_SCALAR_MEMORY.md).

**Scope adjustment:** The original M4 plan also proposed address-taken local
stack storage. Correct observation of address-taking requires the pointer
lvalue/address semantics introduced in M5; those linked changes move together
to M5 instead of introducing untestable stack-slot code. M4 completion is
therefore specifically the independently testable ordinary-scalar
memory/linkage gate, not full pointer/qualified-object support.

## M3 complete: ordinary scalar C expressions (2026-10-28)

**Implementation:**

* EDG's native operator semantics are exported through stable C/Rust semantic
  IDs. Rust does not depend on the private EDG enumeration layout.
* The shared integer IR and Cranelift emitter implement signed/unsigned
  division/remainder, shift operations, signedness-aware comparisons,
  unary logical/bitwise operators, lazy logical AND/OR, ternary `?:`,
  comma evaluation, simple and nested assignments, all ten supported
  arithmetic/bitwise compound assignments, prefix and postfix increments
  and decrements.
* `&&`, `||`, and `?:` lower into real CFG with SSA merges. Skipped
  operands are not evaluated, including mutations of local variables.
  Sequenced comma operations evaluate the left side before the right.
* Ordinary typed local variables and writable function parameters use
  unified Cranelift SSA slots. Values normalize at C stores and respect
  declared widths and signedness. Prefix returns the updated value,
  postfix returns the previous one. Integer promotions and usual
  conversions are applied for compound arithmetic, including mixed
  unsigned/signed 32-bit divisors.
* No one-off peephole or optimization pass was added.

**Verification:**

* [CI #40690504958](https://github.com/bingordo/edgcpp-rust/actions/runs/40690504958):
  signed and unsigned 32/64-bit division/remainder, shifts and negative
  shift/right-boundary GCC comparisons.
* [CI #40699609390](https://github.com/bingordo/edgcpp-rust/actions/runs/40699609390):
  lazy expression/assignment/side-effect GCC comparisons.
* [CI #40700242021](https://github.com/bingordo/edgcpp-rust/actions/runs/40700242021):
  C usual arithmetic conversion regression cases for compound operators.
* [CI #40701242410](https://github.com/bingordo/edgcpp-rust/actions/runs/40701242410):
  EDG C11 frontend and GCC differential compilation/execution, prefix
  increment/decrement and `_Bool`.
* [CI #40701834739](https://github.com/bingordo/edgcpp-rust/actions/runs/40701834739):
  final C11 tests including writable parameters, plus C++-linkage
  differential tests, 93 bridge tests, targeted ELF/codegen tests and
  deliberate rejection of unsupported global/pointer/call/float cases.

**Completion boundary:** M3 covers ordinary defined integer/boolean
expressions with scalar SSA locals and writable integer parameters. C
undefined behavior (zero divisors, invalid shift counts, signed overflow)
does not have an expected comparison result. Address-taken/volatile or
qualified locals, aggregate/pointer lvalues and external memory move to
M4/M5; calls move to M6. Higher-order or target-specific expression cases
surfaced by YARPGen belong to the M7 corpus-debugging loop.

This does **not** mean YARPGen `func.c` currently compiles or passes. M1's
100/100 refers only to GCC/Clang oracle baselines. The next main gate is
M4: correct external/global scalar memory and ELF data relocations.

## Milestones and dependency gates

| Milestone | Implementation scope | Acceptance / gate | Relative effort |
|---|---|---|---|
| **M0 — Versioned generator** | Tag an audited commit containing binary-build workflow in `bingundu/yarpgen`; publish Linux-x86_64 tarball; pin tag, source SHA and archive SHA-256; verify executable `--version` and a sample `--seed=12345 --std=c` case. No YARPGen source compilation in compiler CI. | A durable downloadable release; unpacked `yarpgen` runs; generated `init.h`/`func.c`/`driver.c` verified. | S |
| **M1 — Test harness and baseline** | Add deterministic `tools/yarpgen_smoke.py` (or small Rust equivalent), seed manifests, resource limits, GCC/Clang baseline and GCC-only / Cranelift+GCC linking, structured result manifest, repro bundle and classifier. Initially report unsupported backend cases rather than marking CI failed for lack of coverage. | Run and retain baseline for >=100 generator seeds; 10 fixed fixtures on CI; reproduce a selected failure with one command. No unsupported-as-pass counting. | M |
| **M2 — C scalar types and ABI** | Explicit EDG native metadata: integer rank, width, signedness, qualifiers, typedefs, `_Bool`, `void`; typed Cranelift signatures, C integer promotions/usual conversions, truncation/extension, comparisons and return; preserve correct x86-64 SysV integer parameter classifications. Native C names and a `void test(void)` export. | Direct native tests for 8/16/32/64-bit signed/unsigned, `char`, bool, casts, overflow boundaries where defined; intentionally wrong signatures rejected. | L |
| **M3 — Complete scalar expressions** | Division/remainder, shifts and signedness, logical `&&`/`||` with short-circuit semantics, unary `!`/`~`, `?:`, comma, assignment expressions, prefix/postfix increment, compound assignments, sequencing and side-effect correctness. Avoid eager selects or reordering for effects. | GCC/Clang differential edge tests; no unmodeled side effects; deterministic generated scalar-expression corpus. | L |
| **M4 — Scalar memory, objects and linkage** | Addressable locals as stack slots when needed; global and extern scalar declarations; ELF data/bss, external data relocations; loads/stores with alignment/width/extension; correct linkage/visibility, type/layout validation, linker diagnostics. Distinguish SSA scalars from address-taken storage. | Cranelift-generated `void test()` modifies external globals defined by GCC-built `driver.c`, with matching observable state and checksum. | L |
| **M5 — Arrays, pointers and indexing** | Address-taken local stack slots, pointer types/ABI and decay; address-of/dereference, indexing and pointer arithmetic; multidimensional C arrays and element strides; lvalues, explicit scalar-element initialization and casts, bounded addressing, aliasing, aligned and unaligned accesses. Aggregate brace initializers move to M6 with generic source-value lowering. Don't falsely optimize through potentially aliasing pointers. | Handwritten 1-D/2-D array kernels, parameter arrays and globals, plus a real generated seed with GCC matching output. | XL |
| **M6 — Calls, full CFG and source semantics** | Direct calls and C ABI interop; multiple functions/translation-unit references, void calls, argument conversions; fix loop/branch corner cases, `switch` if emitted, labels and generated goto shapes as required. Enforce C evaluation order, side effects and definite initialization without overly conservative false rejection. | Representative generated `func.c` cases compile and link; >=100 pinned seeds triaged; no invalid Cranelift verifier or relocation errors. | L–XL |
| **M7 — Coverage-driven YARPGen completion** | Iterate on ranked failure buckets (not features in arbitrary order); enable wider generator profiles, optional pragmas/alignments if semantically relevant. Build reducer and regressions for each correctness bug. Run both Cranelift `none` and `speed`. | Meet the functional and breadth gates above over pinned 1,000-seed cohorts, including independent GCC/Clang baseline checks. | XL |
| **M8 — Stabilize and reuse** | Freeze fixed seeds plus minimized regressions; verify reproducibility on clean Linux CI; document unsupported cases and cross-module boundaries; prepare checked frontend semantics for `bingordo/compiler` without coupling its IR to Cranelift. | 10k-seed monitored stress with useful triage; explicit ready/not-ready report and regression corpus; benchmark resource cost. | M–L |

**Ordering and focus:** M0/M1 first, then M2/M3 to establish correct semantics; M4/M5 unlock actual YARPGen's global-array-heavy programs. M6 resolves interop and CFG gaps found on generated cases. M7 is iterative and may pull M3/M6 subfeatures forward based on empirical unsupported-operation counts. Partial C++ support and full C++ name mangling are explicitly **out of scope** for the baseline.

## Harness contract: three compile paths, one oracle

For each generator seed:

1. Generate a fresh isolated directory with the **pinned executable**,
   seed, standard, and recorded options. Verify all three emitted files.
2. Compile both source files with GCC using fixed language/target flags
   at `-O0` and `-O2` (two independently produced executables).
   Optionally build Clang `-O2` to cross-check the oracle.
3. Compile `func.c` through the EDG frontend and Cranelift into a
   **relocatable .o**. Compile `driver.c` with GCC at controlled options.
   Link through GCC. Preserve object relocation diagnostics.
4. Run all binaries under CPU/memory/wall-time limits in separate processes;
   compare exit codes, decimal checksum stdout, and any `ERROR:` markers.
   Require the reference compilers to agree before reporting a wrong-code
   case against EDG/Cranelift; classify reference disagreements separately.
5. Record a JSON case manifest (seed, mutation seed, generator SHA/tag/hash,
   profile, C standard, target triplet, compiler versions and flags,
   source hashes, build/run command lines, outcome classification).
6. Keep full generated source, log and reproduction script only for failures;
   do not upload every passing generated program as an artifact. Reduce
   stable wrong-code failures with C-Reduce or a comparable minimizer.

An initial *illustrative* generator invocation:

~~~sh
mkdir -p case-12345
yarpgen --seed=12345 --std=c --out-dir=case-12345 \
  --inp-as-args=none --emit-pragmas=none --emit-align-attr=none \
  --omp-simd=off --max-array-dims=2
~~~

`--inp-as-args=none` narrows the signature surface but **increases global
memory dependence**. `--max-array-dims=2` limits rank, not total bytes:
enforce memory, per-process time and object-size limits independently.
The generator's `--simple-loops=all` (with
`--vectorizer-target=gcc-clang`) can define another controlled subprofile,
but should not substitute for testing the ordinary loop generator.

### Case classification and reporting

Keep separate, machine-readable counters for:

| Case outcome | What it means |
|---|---|
| `baseline_disagree` | GCC/Clang or controlled GCC builds disagree, so no trusted oracle |
| `generator_failure` | Generator crashed, timed out or omitted required files |
| `frontend_error` | EDG rejects source or exposes malformed/incomplete IL |
| `unsupported_construct` | Explicit backend omission with actionable diagnostic |
| `codegen_failure` | Cranelift verifier, ISA lowering or codegen failure |
| `link_failure` | Symbol, ABI, external data or relocation failure |
| `runtime_failure` | Trap, signal, timeout, crash, missing executable or resource failure |
| `wrong_output` | Fully accepted case with differing result from established oracle |
| `pass` | Successful compile, link, run and exact reference agreement |

Use denominators that distinguish **generated**, **oracle-valid**,
**backend-accepted**, **compiled**, **executed**, and **passing**.
Never improve a reported success percentage by silently discarding
unsupported cases. Archive mismatches until disproven; a test timed out
at one optimization level is not a value comparison.

## CI execution and cost control

* Keep existing EDG source SHA and SHA-256-verified prebuilt EDG library;
  no repeated EDG native build.
* Download one pinned Linux x86-64 YARPGen **Release** tarball and verify
  SHA-256; do not rebuild YARPGen in this repo. Use repository-scoped
  read credentials if the release is private, never print tokens.
* Keep Rust/Cargo incremental cache and Cranelift codegen feature isolation;
  build the codegen binary **once per workflow**, not once per seed.
* Run 10 cheap fixed seeds on relevant codegen pushes after M1 is ready.
  Until first real seeds pass, those CI tests should focus on harness
  classification and on fixed unsupported behavior without falsely
  greenwashing unsupported generated code.
* Increase to ~20 fixed seeds for ordinary branch validation as compiler
  coverage grows. Run 100 seeds nightly and 1,000 weekly only after M5/M6
  make this productive. Make 10,000 a manual or infrequent stress workload.
* Prefer bounded parallel seed workers and CPU-time quotas to unconstrained
  parallel Cranelift/GCC builds. Cancel superseded CI runs and skip
  documentation-only changes as the existing workflow already does.
* Save only actionable failure bundles, aggregate CSV/JSON reports and
  minimized regressions. Cache toolchains/dependencies, not random source.
* The `bingordo` branch runs CI. Mirror verified source/docs into
  `bingundu`; its workflow remains manual-only to avoid double expenditure.

**Coverage metrics:** status totals by feature bucket, wrong-output count,
pass fraction among all oracle-valid seeds, crash/hang count, median/p95
compile+run time, generator seed profile, and a reproducibility score for
failures. Record EDG/Cranelift/GCC/Clang versions for every cohort.

## Engineering principles and critical risks

**Model C semantics before adding instructions.** C integer promotions,
unsigned overflow, signed right shifts, narrowing, operation order, volatile
and aliasing cannot safely be inferred from every EDG expression's result
type alone. The bridge must capture explicit native metadata or reject
what it cannot classify. Do not overfit by editing YARPGen outputs into an
easy subset and still claim default-generator support.

**Preserve evaluation order.** The existing eager `Expr::Select` path is
not safe for effectful expressions. Use true blocks, explicit lvalues,
typed loads/stores and sequencing when representing `?:`, `&&`, `||`,
assignments and calls.

**Make external data real.** YARPGen's `test` often reads/writes globals
and arrays allocated in the GCC driver. The reference backend needs correct
external data symbol declarations, relocations, addressing and ABI, not just
standalone local SSA values.

**Keep the reference understandable and compiler-independent.** Export
checked source semantics (typed expressions, lvalues, source statements,
symbols and lifetimes) over the existing owned EDG `Il`/`graph::Graph`.
Do not build an additional frontend CFG/SSA: each backend lowers source
control directly into its own CFG. Reuse this checked interface for
`bingordo/compiler`; the Cranelift backend remains an optional correctness
reference rather than a competing optimizer.

**Testing priority:** wrong-code, invalid ABI and nondeterministic
miscompiles outrank unsupported-but-diagnosed features. Do focused unit
regressions per change, bounded end-to-end corpus per milestone, and infrequent
full seeded runs.

## M5 completed — pointer/array memory and initial generated-C acceptance (2026-10-29)

**Implementation (verified):** Stable, native-derived EDG operator/type IDs;
SysV x86-64 data-pointer parameters and returns; fixed-dimension arrays,
1-D/2-D indexing and element strides; signed pointer differences, scaled
addition/subtraction, pointer comparison and null-pointer constants; typed
dereference, indirect assignment, compound assignment and prefix/postfix;
address-taken scalar locals and fixed-size stack arrays with real stack slots;
alias-safe memory loads/stores and byte-width operations; ordinary pointer
casts and GCC-owned initialized array data. C11 `void test()` definitions
with no parameters are also supported.

**GCC differential:** `tests/fixtures/m5_pointer_arrays.c` covers a
GCC-owned global array and grid, pointer parameters, local array storage,
indirect mutations, aliasing, pointer differences/comparisons, `void*`
roundtrips and byte loads/stores. The test is a real linked execution, not
only parsing. The expanded fixture, M0–M4 regressions, 93 bridge tests and
negative guards passed in
[CI #40833609330](https://github.com/bingordo/edgcpp-rust/actions/runs/40833609330).

**Real YARPGen acceptance:** The same green run used the pinned YARPGen
binary and GCC/Clang independent reference. Of eight recorded, intentionally
small seeds selected by compile cost from the prior 100-seed oracle cohort,
**12378, 12383 and 12409 passed EDG/Cranelift compile, link and checksum**;
five were explicitly classified `unsupported_construct`; there were
**zero wrong outputs, verifier errors, crashes or link failures**. This
meets M5's acceptance requirement of at least one genuine generated seed.
It is **not** representative breadth/coverage: M6/M7 must test larger,
unselected 100-/1,000-seed cohorts.

**Explicit limits:** GNU `enk_statement` block-valued expressions
(`({...})`, used by YARPGen `min`/`max`), direct calls, field/aggregate
lvalues, variable-length arrays, dynamic initialization, general brace
aggregate array initializers, volatile/atomic/TLS semantics and full C++
ABI remain unsupported. Rejections must occur before an ELF object is
created. Generic statement-expression and aggregate-initializer semantics
belong in the generic M6 source/lvalue framework, not special-case macros.

## Historical next-step record (M6, before the M9–M13 revision)

**M6: calls, full CFG and source semantics**. First add a generic block-valued
expression IR for EDG `enk_statement`, preserving nested scopes, temporaries,
sequencing, resulting value and control-flow exits. Reuse that framework for
aggregate/compound initialization rather than adding one-off `min`/`max`
passes. Then implement direct C calls, function references, ABI argument
conversion, remaining switch/goto cases, and reduction tests. Run 100 pinned
YARPGen cases in a manually triggered CI cohort only after the targeted
regressions are green; keep failures classified by root cause.

Useful references:

* `bingundu/yarpgen/.github/workflows/binary-builds.yml` on `ci/binary-builds`
  — versioned `v*` release job and five archive artifacts.
* `bingundu/yarpgen/src/program.cpp` — emits `init.h`, `func.*`,
  `driver.*`, `void test(...)`, external variables/arrays and checksum.
* `bingundu/yarpgen/src/options.cpp` — documented generator flags.
* `bingordu/edgcpp-rust/examples/codegen.rs` and
  `.github/workflows/build.yml` — current ELF frontend CLI and pinned EDG
  build/test mechanism.

## M7 progress — failure-driven generated-C coverage (2026-10-30)

The M7 harness now records normalized per-seed EDG/Cranelift diagnostics and
aggregates nonpassing outcomes by classification and diagnostic. The separate
`bingordo/compiler-ci` workflow publishes the most frequent failures and
coverage counts in its Actions summary, with a 15-minute change-detection
schedule. A green workflow proves only the configured cohort and acceptance
threshold; it is not evidence that the unsupported-language backlog is done.

**Implementation check:** Current `src/codegen/cfg.rs` already contains
straight-line GNU block-value expression lowering and direct-call lowering.
The earlier M5 section above is historical, not a current inventory; do not
reimplement those capabilities without first identifying a failing case.
Arbitrary non-loop goto/labels and non-straight-line GNU statement expressions
still have explicit guards. Their frequency in unselected YARPGen cohorts
has not yet been established.

**Next codegen gate:** inspect the ranked diagnostic groups from a completed
unselected cohort, select the most frequent *supported-oracle* unsupported
construct, add a reduced C differential fixture, then extend generic EDG
lowering and rerun the same pinned seeds. Record generated/oracle-valid,
accepted, passing, unsupported and severe-failure counts before and after.
Do not increase the automatic cohort size until this produces measurable
acceptance improvement.


## Measured YARPGen coverage checkpoint (2026-11-02)

The optional Cranelift reference backend, on `cranelift-codegen` at
`214bfd4` (PR #39, unconditional C `for (;;)` support), has now been
differential-tested against independent GCC/Clang references with
**100 fixed generated C programs (seeds 12345–12444)** in three profiles:

| Generator profile | Oracle-valid | Passed | Unsupported | Other nonpasses |
| --- | ---: | ---: | ---: | --- |
| Constrained (`--max-array-dims=2` plus the existing feature switches) | 100 | **100** | 0 | 0 |
| Default YARPGen options | 77 | **68** | 0 reported | 23 GCC baseline failures and 9 intentional size-guard rejections (previously classified as `codegen_failure`) |
| Bounded default (only `--max-array-dims=4`) | 100 | **100** | 0 | 0 |

Evidence: [100 constrained](https://github.com/bingordo/compiler-ci/actions/runs/41443794336),
[100 default](https://github.com/bingordo/compiler-ci/actions/runs/41444762800),
[100 bounded default](https://github.com/bingordo/compiler-ci/actions/runs/41445555459).
The tests use a pinned YARPGen release, pinned EDG binary/source, explicit
x86-64 C11 mode, GCC/Clang oracles and native executable comparisons.
The default-profile failure artifact was inspected; it includes 22 GCC
link failures with `R_X86_64_32[S]` relocation overflow for massive BSS,
one GCC runtime/checksum failure, and nine EDG/Cranelift rejections of
individual arrays over the existing 16 MiB safety limit. Some inputs have
over **60 GiB of declared aggregate array storage**. Do not raise that
backend guard or silently relabel the results as compiler wrong-code.
PR #39's new `for (;;)` differential tests also passed independently.

A harness classification fix now recognizes known intentional array/object
size limits as `unsupported_construct` rather than `codegen_failure`.
This changes future triage categories, **not** historical run results or
compiler capabilities.

**Interpretation:** For the measured resource-bounded generated-C subset,
Cranelift is a usable reference oracle and produces native ELF objects with
GCC interoperability. This does not establish whole-C compatibility,
general SysV aggregate/FP ABI support or default unrestricted YARPGen
acceptance. The [1,000-seed bounded-default cohort](https://github.com/bingordo/compiler-ci/actions/runs/41450045519)
has since completed with **1,000 generated, 1,000 GCC/Clang-oracle-valid,
1,000 passed, zero unsupported, and zero wrong-output/compile/link/runtime
failures**. The same sole YARPGen resource constraint
(`--max-array-dims=4`) applies, and the tested codegen SHA is
`4f3e5356`; this is not proof of general C support or of later M9 changes.
Prioritize the remaining C feature/ABI gaps over further expanding the
constrained generator harness.
The EDG-to-`bingordo/compiler` interface remains the long-term goal.

## M8–M13 — C semantics, reference validation and compiler integration

**Numbering note:** the older M0–M8 table above describes the original
YARPGen-focused research track. The subsequent **C-coverage M8–M13**
track is a separate, later refinement; "M8 — stabilize and reuse" in
the historical table is not the same as "M8 — aggregate objects" below.
Do not use that earlier table as the current execution order.

**Primary goal:** make EDG a useful, checked Rust frontend for
[`bingordo/compiler`](https://github.com/bingordo/compiler). Its existing
typed block-argument SSA CFG, optimization pipeline and machine backend are
the intended production consumer. **Cranelift is a stepping-stone reference
backend** for testing EDG semantic extraction and GCC/Clang native
interoperability; do not make `compiler` depend on Cranelift or on
Cranelift's private `Expr`, `Stmt` or target ABI plan.

**Updated execution priority (2026-11-02):** make the EDG -> Cranelift
reference backend practically usable **before** beginning the separate
`bingordo/compiler` adapter. The ten-seed constrained YARPGen CI is already
green but does **not** establish sufficient coverage. First run and rank a
pinned 100-seed and 1,000-seed **bounded-default** cohorts (both now
complete at 100% pass with independent GCC/Clang oracles); then implement
the highest-value missing C semantics and ABI cases with targeted
differential fixtures. The unrestricted generator is separately limited by
multi-GiB arrays and baseline GCC small-code-model failures; unsupported
cases must never count as passes. The checked, Cranelift-independent `Il`/`graph::Graph` interface
remains the future production integration boundary. See
[EDG/compiler integration plan](EDG_COMPILER_INTEGRATION.md)
for the readiness gate and subsequent adapter plan.

**Three layers, no duplicated CFG:**

1. **EDG bridge:** export owned source semantics (typed expressions/lvalues,
   declarations, control statements, source locations, lifetimes and
   target-validated object layouts) with checked accessors and diagnostics.
   Neither `compiler-ir` nor Cranelift types appear in this public contract.
2. **Reference adapter:** map those semantics directly to Cranelift IR,
   keeping Cranelift-only CFG and SysV passing decisions private.
3. **Compiler adapter:** map the same semantics into `compiler`'s existing
   typed SSA CFG, verifiers and native backends. The native backend owns its
   machine ABI. The bridge does not need a separate general CFG or SSA IR.

**Scope and sequencing:** make Cranelift reference codegen usable and
well-measured first, then start the EDG-to-compiler adapter. Preserve
currently supported straight-line GNU
statement expressions but defer complex GNU statement-expression extensions.
Prioritize front-end API reuse, native compiler integration and clearly
specified C semantics over making Cranelift a complete alternative compiler.
Fail closed when a backend or semantic interface lacks a required feature.
Keep M9–M13 milestone IDs for the existing workstreams; the new
compiler-integration track starts in parallel with M9.

### M8 — aggregate objects and initializers (ongoing)

* M8.1: inventory EDG record/union/field and initializer metadata; document
  size, alignment, layout, bitfield and relocation requirements; add negative
  tests proving unknown layouts are rejected before ELF emission.
* M8.2: add fixed-size record/union storage and field lvalues, including
  address-of, loads/stores and nested member/array access; support only
  layouts independently validated against the native EDG/GCC ABI.
* M8.3: support zero-filled and constant brace initializers for fixed arrays
  and records, including padding and relocatable references when representable.
* M8.4: implement local aggregate copy/initialization with correct ordering
  and alias behavior; extend SysV aggregate ABI only in a separately tested
  step. **Gate:** GCC differential fixtures (nested records, arrays, unions,
  alignment, global and local initialization) and explicit rejection tests.
* Keep the status inventory below authoritative: this checklist contains
  ongoing *subtasks*, not a claim that all of M8 is unimplemented.

### M9 — control-flow semantics and first compiler adapter

* In the **shared EDG semantic interface**, expose and validate source label
  identities, `goto` destinations, `switch` selector/case/default metadata,
  fallthrough and scope/lifetime restrictions. Keep source statements and
  symbols addressable; do **not** construct a generic frontend CFG.
* In the **Cranelift reference adapter**, implement a two-pass per-function
  label/block map and emit arbitrary `goto`, forward/backward branches,
  case/default, fallthrough and unreachable-between-label statements into
  **Cranelift's own CFG**. Handle block sealing only after all incoming
  predecessors are known; do not abuse loop break/continue heuristics.
* **After the reference-readiness gate**, start the **compiler adapter**
  with integer functions, locals and returns, then `if`/`while`,
  translating EDG operations directly into `compiler-ir`'s existing CFG
  SSA and verifier. Add goto/switch as shared source semantics mature.
  No production adapter work is in the current reference-stabilization phase.
* **Gate:** one native ELF object produced by EDG -> `compiler` linked and
  executed against a GCC driver, matching a reference Cranelift build where
  supported; compiler IR verification; positive structured/forward/backward
  control cases and explicit unsupported/invalid-jump diagnostics.
  Do not require full M10–M13 language coverage before integration starts.

**M9 implementation checkpoint (2026-11-02, PRs #45–#46):**

- **Implemented in the Cranelift reference:** EDG-owned source label
  identities resolve to predeclared Cranelift basic blocks, including
  forward jumps, backward jumps, jumps out of `if`, `while` and
  `for (;;)` bodies, and source statements skipped by a jump. User label
  blocks are sealed after their incoming branches are built. Functions
  containing source labels use memory-backed locals and parameters so
  lexical SSA assumptions do not cross these control-flow joins.
- **Validated:** unit tests reject duplicate/missing labels; the native
  M6 GCC differential compares conditional forward jumps, backward
  updates, skipped dead statements and named loop exits.
  [PR #45 CI](https://github.com/bingordo/edgcpp-rust/actions/runs/41453226369)
  and [PR #46 CI](https://github.com/bingordo/edgcpp-rust/actions/runs/41453712620)
  passed.
- **Integer `switch` implemented next (PRs #48–#49):** EDG now
  exports owned case/default integer values and switch-break classification.
  The reference lowers flat case groups into Cranelift dispatch blocks with
  source-order fallthrough, default handling, selector evaluated once,
  independent switch-break destinations and nested switches. The M6 GCC
  differential includes positive/negative selector values, no-default
  cases, nested breaks, and default preceding another case.
  [PR #48 CI](https://github.com/bingordo/edgcpp-rust/actions/runs/41455780972)
  and [PR #49 CI](https://github.com/bingordo/edgcpp-rust/actions/runs/41456297111)
  passed.
- **Still incomplete:** source labels inside `if` or loop bodies, jumping
  into structured regions, case labels nested in `if`/loop statements,
  GNU case ranges, and some complex switch flow/semantic edge cases.
  Those remain explicitly rejected rather than inventing edges; do not
  build an additional frontend CFG. **Exhaustive-return switches** with
  `default` and no reachable successor now work as well (PR #50):
  correct termination analysis avoids fabricating a fallthrough edge or
  demanding a trailing return in non-void C functions.
  [PR #50 CI](https://github.com/bingordo/edgcpp-rust/actions/runs/41456760992)
  passed the GCC native differential and Rust tests.

### M10 — function calls and ABI completeness

* **Shared source contract:** function/pointer-to-function types, prototypes,
  promoted argument/result types, evaluation order, symbol/linkage identity,
  variadic/unprototyped distinctions, and aggregate native layouts.
* **Adapters/backend ownership:** extend direct and indirect function calls;
  the native `compiler` target backend implements its own calling convention,
  not Cranelift's x86-specific `PassingPlan`. Cranelift reference handling
  remains independently testable. Unsupported FP, aggregate MEMORY-class,
  indirect-result and variadic cases fail closed until individually validated.
* **Gate:** generated -> GCC and GCC -> generated calls and returns, plus
  generated-to-generated calls, on both available backends; function pointer
  cases, register exhaustion, default promotions and negative ABI tests.
  Enabling full variadics is not a prerequisite for the first compiler driver.

### M11 — VLAs and dynamic automatic storage

* **Shared source contract:** runtime array bound expressions, evaluation
  and `sizeof` rules, runtime storage size/alignment, lexical lifetimes and
  early exits. Preserve source flow; do not duplicate backend CFGs.
* **Backend adapters:** allocate/restore dynamic storage using each backend's
  supported stack and scope mechanisms; reject unsafe cases such as
  unsupported jumps into VLA scope and unimplemented dynamic initializers.
* **Gate:** GCC differential for nested VLAs, side-effectful dimensions,
  indexing, scope exit, and stack stress on each backend that claims support.

**M11 Cranelift reference checkpoint (2026-11-02, PR #53):**
The pinned EDG frontend lowers C11 VLAs into runtime-size temporaries,
pointer indexing, and explicit `__vla_alloc` / `__vla_dealloc` helper calls.
The Rust reference backend now handles this lowered scalar/pointer subset,
including definite pointer initialization through the checked allocator
call and generated local temporaries. An optional standalone runtime is
shipped in `runtime/vla_runtime.c`; applications must link this or a
compatible EDG runtime. The generated ELF object vs GCC driver differential
passed 1D/nested/side-effect cases in
[CI 41579999195](https://github.com/bingordo/edgcpp-rust/actions/runs/41579999195),
then 2D indexing, runtime `sizeof`, early returns, loop exits and repeated
allocation stress in
[CI 41580672223](https://github.com/bingordo/edgcpp-rust/actions/runs/41580672223).
The shared graph also preserves unlowered EDG VLA dimension metadata for
future non-Cranelift adapters, but the pinned EDG binary does not emit it.
**This checkpoint is not a native `compiler` backend, unlowered-VLA
codegen, or full C++ VLA/longjmp/over-alignment implementation.**
See [M11 details](M11_VLA.md) for the runtime contract and limits.

### M12 — volatile and C11 atomics

* **Shared source contract:** qualifiers, exact access width/alignment,
  observable load/store effects, evaluation sequencing and C11 memory
  orderings. Distinguish ordinary, volatile and atomic operations explicitly.
* **Backend adapters:** `compiler-ir`/target lowering and the Cranelift
  reference adapter implement these semantics independently or reject the
  unsupported operation. Do not replace volatile/atomic operations with
  ordinary memory accesses, nor treat single-thread differential execution
  as a proof of concurrency semantics.
* **Gate:** IR/assembly effect assertions and GCC differential for volatile
  accesses; focused atomic order and alignment cases, plus concurrency
  litmus tests when memory-ordering implementation is ready.

**M12 partial implementation checkpoint (2026-11-03, PR #54):**
The EDG → Cranelift reference backend preserves separate qualifier
access modes for naturally aligned scalar RAM globals. Volatile loads
and stores and simple C11 sequentially consistent atomic load/store use
effectful Cranelift 0.121 atomic instructions (the latter is a stronger
ordering than C volatile requires). The GCC native differential covers
byte, short, int, and long accesses, ordered writes, repeated reads, and
C11 scalar atomic loads/stores. Integer atomic add/sub/bitwise
read-modify-write operations use indivisible Cranelift `atomic_rmw`;
four-thread increment stress validates concurrent effects. Unsupported
CAS-loop arithmetic and qualified pointer dereferences are negative cases.

A follow-up adds naturally aligned 1/2/4/8-byte scalar RAM
`volatile`/`_Atomic` pointer loads/stores and pointer subscripting,
with GCC differential and negative tests for unsupported indirect RMW.
The pointer's native pointee qualifiers, not its converted rvalue type,
determine the access mode.

Atomic multiply/divide/modulo and shifts now use sequentially consistent
CAS retry loops for both qualified pointer and global integer lvalues,
with GCC differential and contended retry testing. Source expression
side effects are evaluated once before retry.

The M12 gate is **not complete**: MMIO-grade volatile semantics require
a genuinely volatile backend operation, and explicit C11 memory orders,
source-visible compare-exchange/fences, qualified local/aggregate memory,
wider concurrency litmus tests, and native `bingordo/compiler` lowering
remain outstanding.
See [the M12 contract](M12_QUALIFIED_MEMORY.md).

### M13 — semantic audit and compiler integration validation

* Audit integer promotions, narrowing, signedness/overflow, pointer
  provenance/aliasing, lvalue conversions, sequencing, diagnostics,
  initializers and cross-function ABI contracts at the **shared semantic
  boundary**, without copying transformation rules between adapters.
* Grow the `compiler` adapter from the M9 native-ELF pilot through
  supported memory, globals, pointers, aggregates, control flow and calls,
  verifying typed SSA and target-specific ABI/layout invariants at each step.
  This is an **integration acceptance track**, not a separate Cranelift
  feature-completeness requirement.
* Maintain focused GCC/Clang differential fixtures and property-based
  semantic cases. Compare `compiler` and Cranelift wherever both support
  the same source subset; record unsupported reference cases separately.
  Run 10-seed automatic YARPGen and manual unselected 100/1,000-seed
  cohorts after targeted gates. Report accepted/passed, unsupported and
  severe-failure counts by backend. Defer performance gates until
  correctness and coverage are credible.

### M8 implementation checkpoint (2026-11-01)

**Implemented and GCC-differential-tested (through PR #33):**

* Native EDG object size and alignment, field identities and offsets, and
  recursive bounded layout validation for C structs, nested structs, fixed
  scalar arrays and ordinary unions. Exact layouts come from EDG; no guessed
  field positions or ABI padding.
* Aligned local/global storage, scalar `.` and `->` member access, array
  members, aggregate copies (fieldwise for structs; bounded bytewise for
  unions), and zero-initialization for explicitly represented full-zero
  aggregate objects.
* Bounded local and global constant aggregate object images from EDG's
  `ck_aggregate`/`ck_designator` tree, including partially initialized
  and designated arrays, records and unions. Some native repeated constants
  are supported; unsupported dynamic entries fail closed.
* Link-time relocations for supported static aggregate `ck_address` data
  pointers (`abk_variable`), using actual ELF data references with signed
  addends. GCC differential tests cover a forward target, an array-element
  pointer addend and multiple pointers within one aggregate (PR #26).
* **Native named integer bitfields:** EDG's byte offsets, bit remainders,
  declared signedness and widths drive exact byte-span loads, sign extension
  and masked read-modify-write stores (PR #28). Compound operations,
  prefix/postfix ++/-- and bitfield-sensitive promotions match GCC on the
  targeted test cases (PR #29). Copying a record containing bitfields uses
  bounded bytewise copying rather than overreading declared integer fields.
  Static and automatic constant bitfield initializers pack only their
  designated bits, preserving neighbors and zero-filled omitted fields
  (PR #30).
* **SysV AMD64 small INTEGER-class C structs** (PRs #32–#33): plain,
  naturally aligned named-field records of 1–8 bytes containing integer or
  data-pointer fields use one 64-bit argument or return register. Formal
  parameters are materialized as native-sized addressable objects, while
  returns are packed byte-by-byte without reading beyond small objects.
  Direct calls can pass these struct values to GCC or generated functions
  and directly forward matching aggregate return values. The GCC driver
  checks parameter passing, returns, round trips, callbacks and mixed-width
  fields. This is deliberately **not** full SysV aggregate classification:
  two-eightbyte structs, SSE/SSEUP, MEMORY, packed/unaligned, nested,
  bitfield, union, variadic and general aggregate-temporary cases remain
  unsupported.
* **SysV AMD64 two-INTEGER-eightbyte C struct arguments** (PR #35):
  naturally aligned, plain integer/data-pointer records of 9–16 bytes are
  classified into two GPR arguments for generated definitions and direct
  calls. Source-level struct arguments are packed from a single evaluated
  lvalue address, and parameters are materialized bytewise into exact native
  storage, without overreads. The supported subset requires both GPRs to
  remain available; register exhaustion never silently splits a struct
  across a GPR and the stack. Two-register **producer-side** results
  are implemented separately in PR #42; receiving/directly forwarding
  these results is implemented in PR #43.
  GCC differential tests exercise native two-register calls, mixed fields,
  generated-to-generated calls, generated-to-GCC callbacks, and the six-GPR
  boundary. [Bridge CI #41358472051](https://github.com/bingordo/edgcpp-rust/actions/runs/41358472051)
  passed these alongside existing regressions.
* **SysV AMD64 two-INTEGER-eightbyte struct returns (PR #42):**
  generated functions now return plain native-aligned 9–16-byte INTEGER
  structs through RAX/RDX. Both pieces are produced from exact object
  bytes; the GCC caller differential checks 9-byte odd-size returns,
  16-byte mixed-field returns, and parameter-to-result round trips.
  Direct calls returning such structs can now materialize both result
  registers into exact-sized temporaries and forward them by value
  (PR #43). Arbitrary aggregate prvalue consumers, SSE/MEMORY/indirect
  results remain unsupported.
* Runtime nonconstant braced initialization *as lowered by EDG* for the
  tested scalar leaf expressions, arrays, nested records and unions. The
  GCC differential fixture also verifies a side-effectful call occurs once,
  unspecified fields read as zero, and nested/multidimensional designated
  initialization works; this is not a claim of full C99 initializer coverage.
* Standalone aggregate copies are bounded and reject unsupported aggregate
  value uses. Existing codegen and regression tests stay enabled.

**Validation:** `tests/fixtures/m8_struct_fields.c` and
`m8_struct_driver.c` compile through both EDG/Cranelift and GCC with
matching results. The pinned EDG archive and matching source are also
tested by `bingordo/compiler-ci`'s
`.github/workflows/test-edgcpp-m8.yml`. In particular, run
`41326462848` passed the side-effect, nested, union and designated
initializer differential tests on the `feature/m8-init-semantics-regressions`
commit, subsequently merged as PR #24. Runs `41336539443`,
`41336975276` and `41337534247` passed the native bitfield read/write,
compound and initializer GCC differentials, respectively, on the PR #28–#30
branches. Runs `41347792728` and `41348116296` passed the
one-register aggregate parameter/return and direct-call GCC interoperability
tests, respectively (PRs #32–#33). This supplementary CI workflow is a
verification route, not a separate compiler implementation.

**Remaining before declaring M8 complete:**

1. Complete SysV x86-64 aggregate parameter/return classification:
   **general consumption of two-INTEGER-eightbyte function-result temporaries**
   beyond direct return forwarding (PRs #42/#43 cover producers and direct
   call/return forwarding), SSE/SSEUP cases, MEMORY-class stack arguments
   and hidden-result storage; handle register
   exhaustion/whole-aggregate stack placement, mixed scalar/aggregate calls,
   packed/unaligned layouts and direct-call aggregate temporaries. Two-GPR
   INTEGER arguments with sufficient free registers are implemented in PR #35;
   this is not complete SysV aggregate classification. The supported one-GPR
   subset must remain distinct from these unimplemented cases.
2. General nonconstant aggregate initializer trees and source-order
   evaluation in cases where EDG does not already lower them into supported
   executable statements. Add negative controls and dynamic-call cases.
3. **Bitfield remaining cases:** anonymous/zero-width layout barriers and
   naturally aligned volatile bitfield storage-unit access are implemented
   under issue #465. Overlong or exotic packed bitfields, bitfields crossing
   a supported eight-byte access window, packed/misaligned volatile
   bitfields, atomic/boolean bitfields and nonstandard integer types remain
   guarded and fail closed.
4. Remaining initializer relocation categories (function addresses, TLS,
   aggregate locals, pointer constants other than supported data variables),
   plus flexible members, packed/overaligned layouts, qualifiers,
   compound literals and aggregate-as-expression uses.

**Boundaries:** GNU statement expressions remain deferred as agreed. The
unsupported bitfield cases, non-one-GPR aggregate ABI cases, unsupported
relocation categories and extended lifetime cases must continue to reject
unsupported semantics rather than
silently emitting scalar or incorrectly aligned code.
