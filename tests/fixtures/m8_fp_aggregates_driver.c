#include <stdio.h>

unsigned long fp_local_constants(void);
unsigned long fp_copy_values(long n);
unsigned long fp_global_state(void);
unsigned long fp_source_order(long n);

int main(void) {
    printf("%lu\n", fp_local_constants());
    printf("%lu\n", fp_copy_values(1));
    printf("%lu\n", fp_copy_values(0));
    printf("%lu\n", fp_global_state());
    printf("%lu\n", fp_source_order(1));
    printf("%lu\n", fp_source_order(0));
    return 0;
}
