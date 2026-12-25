#include <stdio.h>
extern long m8r_constant_repetition(long);

int main(void) {
    printf("%ld %ld %ld\n", m8r_constant_repetition(0),
           m8r_constant_repetition(5), m8r_constant_repetition(-3));
    return 0;
}
