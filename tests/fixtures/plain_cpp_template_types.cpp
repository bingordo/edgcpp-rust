// Regression: template class types (including specializations shaped
// like libstdc++'s __numeric_traits_integer<long>) must never reach the
// class-symbol supplement dereference in the concrete-class proof.
// Instantiations exposed by GNU headers at output time can carry an
// uninitialized supplement pointer (campaign direct_failure SIGSEGVs in
// __gnu_cxx::__numeric_traits_integer<long> and
// std::__make_unsigned_selector_base<...>); the bridge rejects template
// types from type flags and only dereferences supplements allocated by
// EDG's own symbol initializer.
namespace gnu_cxx {
template <typename _Value>
struct __numeric_traits_integer {
  typedef _Value __type;
  static const bool __is_integer = true;
};
template <>
struct __numeric_traits_integer<long> {
  typedef long __type;
  static const bool __is_integer = true;
};
}  // namespace gnu_cxx

namespace std {
template <typename _Tp>
class __make_unsigned_selector_base {
 public:
  typedef _Tp __type;
};
}  // namespace std

void f() {
  gnu_cxx::__numeric_traits_integer<long> x;
  std::__make_unsigned_selector_base<int>::__type y = 0;
  (void)x;
  (void)y;
}
