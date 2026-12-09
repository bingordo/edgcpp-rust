# EDG Rust frontend bridge

Rust bindings and owned typed IL records for the EDG C/C++ frontend. The bridge consumes standard post-lowering EDG IL through `back_end()`.

The native [compiler](https://github.com/bingordo/compiler) integration lives in its separate `tools/edg-driver` adapter, which lowers checked EDG semantics into TypeId SSA. The optional Cranelift backend in this repository is an independent executable reference, not a dependency of the native compiler. Both code-generation paths support subsets of C/C++; unsupported constructs must be diagnosed.

## Source layout

- `cpp/bridge.cpp`: native IL traversal and event extraction.
- `src/lib.rs`: owned Rust IL records and native invocation.
- `src/graph.rs`: IL graph navigation.
- `build.rs` and `tools/build_bridge.py`: EDG build configuration and bridge linking.
- `schema/wire_schema.json`: wire protocol source of truth.

## Build and reference backend

Use a configured, compatible EDG build and its environment. The optional reference backend can be built and invoked as follows:

```sh
cargo build --features codegen --example codegen
# From the configured EDG build directory after sourcing environment.sh:
path/to/examples/codegen output.o --c++20 input.cpp
```

See the [standard backend interface](docs/EDG_STANDARD_BACKEND_INTERFACE.md) and [compiler integration contract](docs/EDG_COMPILER_INTEGRATION.md) for requirements and supported semantics.

## Wire schema changes

Regenerate and validate both the Rust and C++ views when changing the protocol:

```sh
python3 tools/gen_wire_schema.py
python3 tools/gen_wire_schema.py --check
python3 tools/check_wire_schema.py
```

## Validation

Use [compiler-ci EDG validation](https://github.com/bingordo/compiler-ci/actions/workflows/validate-edgcpp-rust.yml) and the [YARPGen differential workflows](https://github.com/bingordo/compiler-ci/actions/workflows/edg-yarpgen.yml). CI uses pinned, verified EDG releases rather than rebuilding EDG for routine bridge tests. Consult the actual tested source revision and results.

- [EDG compiler integration](docs/EDG_COMPILER_INTEGRATION.md)
- [Reference backend coverage and roadmap](docs/YARPGEN_CRANELIFT_MILESTONES.md)
- [Contributor guidance](AGENTS.md)
