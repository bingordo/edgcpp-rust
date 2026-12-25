/* Negative fixture: a byte offset beyond the complete literal extent must
 * not be accepted as a relocation addend. */
struct M8BadLiteralBounds {
    const char *pointer;
};
struct M8BadLiteralBounds m8_bad_literal_bounds = {
    "abc" + 5
};
