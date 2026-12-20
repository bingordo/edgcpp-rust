// Regression: a nontrivial user-provided move assignment operator must
// not crash the bridge's POD query. After IL lowering such a routine has
// no parent-class assoc_type, and EDG's
// routine_is_copy_or_move_assign_operator() dereferences it through
// skip_typerefs(NULL). The bridge must fail closed (no plain-object
// proof) instead of invoking is_pod_class()/is_trivial_class().
// Shape reduced from edg/ccs/gnats21235.sft.cpp (EH campaign
// direct_failure, SIGSEGV pre-fix).
struct A {
  constexpr A() {}
  A& operator=(A&&) { return *this; }
};

template <class T>
struct B : A {
  constexpr B() = default;
  B& operator=(B&&) noexcept(false) = default;
};

void f() {
  B<int> a, b;
  b = static_cast<B<int>&&>(a);
}
