#include <stdio.h>
int m14_static_array_sum(void);
int m14_static_array_mutate(void);
int main(void) {
    printf("%d\n", m14_static_array_sum());
    printf("%d\n", m14_static_array_mutate());
    printf("%d\n", m14_static_array_mutate());
    return 0;
}
