// Regression: nested types inside class templates (shaped like
// libstdc++'s __invoke_memfun_deref / __make_unsigned_selector_base,
// whose class symbols reached the output snapshot with uninitialized
// supplement pointers in the EH campaign) must fail closed in the
// concrete-class proof instead of dereferencing the supplement.
template <typename _Fn>
struct __invoke_memfun_deref {
  typedef _Fn __type;
};

template <typename _Tp, typename _Fn>
struct __invoke_memfun {
  typedef __invoke_memfun_deref<_Fn> __deref_type;
};

void f() {
  __invoke_memfun<int, int> x;
  __invoke_memfun_deref<int> y;
  (void)x;
  (void)y;
}
