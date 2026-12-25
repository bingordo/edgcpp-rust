#include <stdio.h>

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

extern struct M8LiteralPointers m8_literal_pointers;
extern const char *m8_literal_partial[4];
extern union M8LiteralWord m8_literal_word;
extern union M8LiteralWord m8_literal_word_past;
extern int m8_literal_target;
struct M8LiteralMixed {
    const char *text;
    int *data;
};
extern struct M8LiteralMixed m8_literal_mixed;

static int check(const char *what, int ok) {
    if (!ok) {
        fprintf(stderr, "literal pointer mismatch: %s\n", what);
        return 1;
    }
    return 0;
}

int main(void) {
    struct M8LiteralPointers *p = &m8_literal_pointers;
    int bad = 0;
    bad |= check("start bytes",
                 p->items[0][0] == 'p' && p->items[0][1] == 'o' &&
                 p->items[0][13] == 't' && p->items[0][14] == '\0');
    bad |= check("interior",
                 p->items[1] == p->items[0] + 7 &&
                 p->items[1][0] == '-' && p->items[1][6] == 't' &&
                 p->items[1][7] == '\0');
    bad |= check("one past", p->items[2] == p->items[0] + 15);
    bad |= check("terminating NUL",
                 p->items[3] == p->items[0] + 14 && p->items[3][0] == '\0');
    bad |= check("empty start", p->items[4][0] == '\0');
    bad |= check("empty one past", p->items[5] == p->items[4] + 1);
    bad |= check("embedded NUL",
                 p->items[6][0] == 'a' && p->items[6][1] == '\0' &&
                 p->items[6][2] == 'b' && p->items[6][3] == '\0');
    bad |= check("embedded interior",
                 p->items[7] == p->items[6] + 2 &&
                 p->items[7][0] == 'b' && p->items[7][1] == '\0');
    bad |= check("embedded one past", p->items[8] == p->items[6] + 4);
    bad |= check("tag", p->tag == 0x1122334455667788UL);
    bad |= check("tail bytes",
                 p->tail[0] == 1 && p->tail[1] == 2 && p->tail[2] == 3);
    bad |= check("partial nulls",
                 m8_literal_partial[0] == 0 &&
                 m8_literal_partial[1] == 0 &&
                 m8_literal_partial[3] == 0);
    bad |= check("partial interior",
                 m8_literal_partial[2] == p->items[0] + 7);
    bad |= check("word interior",
                 (const char *)m8_literal_word.slot == p->items[0] + 7);
    bad |= check("word one past",
                 (const char *)m8_literal_word_past.slot == p->items[0] + 15);
    bad |= check("mixed literal",
                 m8_literal_mixed.text == p->items[0] + 7);
    bad |= check("mixed variable",
                 m8_literal_mixed.data == &m8_literal_target &&
                 *m8_literal_mixed.data == 77);
    if (bad) return 1;
    puts("m8 literal pointer relocations ok");
    return 0;
}
