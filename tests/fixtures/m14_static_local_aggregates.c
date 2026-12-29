/* M14: function-local static aggregate storage with exact constant images.
 * Covers FP member images, persistent mutation across calls, and the
 * mrustc-style record whose constant image embeds a string literal pointer.
 */
struct M14FpStatic { float f; double d; int n; };
typedef struct { const char *p; unsigned long n; } M14Slice;
typedef struct { unsigned line; unsigned col; M14Slice file; } M14Loc;

long m14_fp_static_local(void) {
    static struct M14FpStatic s = { 1.5f, -2.5, 7 };
    s.n += 1;
    return s.n;
}

const M14Loc *m14_empty_caller_location(void) {
    static M14Loc mrustc_empty_caller_location = {0, 0, {"", 0}};
    return &mrustc_empty_caller_location;
}
