#include <stdio.h>
extern long m8a_constant_initializers(void);
extern long m8a_copy_initializers(long);
extern long m8a_assignment_values(long);
extern long m8a_return_values(long);
extern long m8a_aggregate_arguments(long);
extern long m8a_source_order(long);
extern long m8a_union_overlap(long);
extern long m8a_padding_copy(long);
extern long m8a_pointer_initializers(long);

int main(void) {
    static const long inputs[] = { 0, 1, -3, 29 };
    for (unsigned i = 0; i < sizeof(inputs) / sizeof(inputs[0]); i++) {
        long n = inputs[i];
        printf("%ld %ld %ld %ld %ld %ld\n", n,
               m8a_constant_initializers(),
               m8a_copy_initializers(n),
               m8a_assignment_values(n),
               m8a_return_values(n),
               m8a_aggregate_arguments(n));
        printf("%ld %ld %ld %ld %ld %ld\n", n,
               m8a_source_order(n),
               m8a_union_overlap(n),
               m8a_padding_copy(n),
               m8a_pointer_initializers(n), n);
    }
    return 0;
}
