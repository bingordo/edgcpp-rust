/* Negative fixture: an unrelated/opaque pointer pointee type does not
 * preserve the literal's canonical character element type. */
struct M8BadLiteralOpaque {
    void *pointer;
};
struct M8BadLiteralOpaque m8_bad_literal_opaque = {
    "abc"
};
