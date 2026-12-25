/* Nonconstant aggregate initializer leaves remain fail-closed; the CFG must
 * not treat a dynamic float expression as a constant image byte.
 */
struct FpDyn { float f; int n; };

long m8_fp_bad_dynamic_leaf(int x) {
    struct FpDyn s = { x + 1, x };
    return s.n;
}
