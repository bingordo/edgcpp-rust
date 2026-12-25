/* Native static pointer relocations to exact bounded string-literal
 * extents: start, interior, terminating NUL, one-past-the-end, empty
 * strings and embedded NUL bytes, with exact adjacent padding.
 */
struct M8LiteralPointers {
    const char *items[9];
    unsigned long tag;
    unsigned char tail[3];
};
typedef unsigned long m8_word;
union M8LiteralWord {
    m8_word slot;
    unsigned char bytes[sizeof(m8_word)];
};
_Static_assert(sizeof(struct M8LiteralPointers) == 88,
               "literal pointer struct padding");
_Static_assert(sizeof(union M8LiteralWord) == 8,
               "literal pointer word width");

struct M8LiteralPointers m8_literal_pointers = {
    .items = {
        "pointer-offset",
        "pointer-offset" + 7,
        "pointer-offset" + 15,
        "pointer-offset" + 14,
        "",
        "" + 1,
        "a\0b",
        "a\0b" + 2,
        "a\0b" + 4
    },
    .tag = 0x1122334455667788UL,
    .tail = { 1, 2, 3 }
};
const char *m8_literal_partial[4] = {
    [2] = "pointer-offset" + 7
};
union M8LiteralWord m8_literal_word = {
    (m8_word)("pointer-offset" + 7)
};
union M8LiteralWord m8_literal_word_past = {
    (m8_word)("pointer-offset" + 15)
};
int m8_literal_target = 77;
struct M8LiteralMixed {
    const char *text;
    int *data;
};
struct M8LiteralMixed m8_literal_mixed = {
    "pointer-offset" + 7,
    &m8_literal_target
};
