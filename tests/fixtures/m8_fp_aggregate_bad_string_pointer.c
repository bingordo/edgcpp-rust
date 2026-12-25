/* A local aggregate initializer containing a string-literal pointer has no
 * exact local relocation metadata and must fail before ELF emission.
 */
struct FpStr { char *p; float f; };

long m8_fp_bad_string_pointer(void) {
    struct FpStr s = { "literal", 1.5f };
    return s.p != 0 ? 1 : 0;
}
