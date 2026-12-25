#include <stdio.h>

extern const char *m15_literal_array[4];

int main(void) {
    const char *start = m15_literal_array[0];
    if (start[0] != 'p' || start[14] != '\0') return 1;
    if (m15_literal_array[1] != start + 7 ||
        m15_literal_array[1][0] != '-') return 2;
    if (m15_literal_array[2] != start + 15) return 3;
    if (m15_literal_array[3][0] != '\0') return 4;
    puts("m15 literal pointer relocations ok");
    return 0;
}
