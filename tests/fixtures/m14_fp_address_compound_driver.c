#include <math.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>

extern double m14_fp_ac_global;
extern float m14_fp_ac_float;
extern _Thread_local double m14_fp_ac_tls;
_Thread_local double m14_fp_ac_extern_tls = 0.5;

double m14_fp_ac_addr_read(void);
double m14_fp_ac_addr_write(double);
double m14_fp_ac_addr_compound(double);
double m14_fp_ac_addr_indexed(double);
double m14_fp_ac_direct_expr(double);
double m14_fp_ac_file_static_addr(double);
double m14_fp_ac_global_compound(double);
double m14_fp_ac_global_update(void);
float m14_fp_ac_float_update(double);
double m14_fp_ac_tls_addr(double);
double m14_fp_ac_tls_compound(double);
double m14_fp_ac_extern_tls_addr(double);
double m14_fp_ac_file_tls_compound(double);
double m14_fp_ac_static_local(double);
double m14_fp_ac_static_local_tls(double);

static int close_enough(double a, double b) {
    return fabs(a - b) <= 1e-9;
}

struct worker {
    int failure;
};

static void *worker_main(void *arg) {
    struct worker *w = arg;
    if (!close_enough(m14_fp_ac_tls, 8.25) ||
        !close_enough(m14_fp_ac_extern_tls, 0.5)) {
        w->failure = 1;
        return NULL;
    }
    if (!close_enough(m14_fp_ac_tls_addr(0.75), 9.0)) w->failure = 2;
    if (!close_enough(m14_fp_ac_tls_compound(3.0), 26.0)) w->failure = 3;
    if (!close_enough(m14_fp_ac_static_local_tls(2.0), 4.0)) w->failure = 4;
    if (!close_enough(m14_fp_ac_file_tls_compound(2.0), 2.5)) w->failure = 5;
    if (!close_enough(m14_fp_ac_extern_tls_addr(-0.25), 0.25)) w->failure = 6;
    return NULL;
}

int main(void) {
    if (!close_enough(m14_fp_ac_global, 1.5)) return 1;
    if (!close_enough(m14_fp_ac_float, 2.0)) return 2;
    if (!close_enough(m14_fp_ac_tls, 8.25)) return 3;
    if (!close_enough(m14_fp_ac_extern_tls, 0.5)) return 4;

    if (!close_enough(m14_fp_ac_addr_read(), 1.5)) return 5;
    if (!close_enough(m14_fp_ac_addr_write(3.0), 3.0) ||
        !close_enough(m14_fp_ac_global, 3.0)) return 6;
    if (!close_enough(m14_fp_ac_addr_compound(1.0), 4.0)) return 7;
    if (!close_enough(m14_fp_ac_addr_indexed(0.5), 3.5)) return 8;
    if (!close_enough(m14_fp_ac_direct_expr(1.0), 12.75)) return 9;
    if (!close_enough(m14_fp_ac_file_static_addr(2.5), 10.0)) return 10;
    if (!close_enough(m14_fp_ac_global_compound(1.0), 2.125)) return 11;
    if (!close_enough(m14_fp_ac_global_update(), 11.375) ||
        !close_enough(m14_fp_ac_global, 4.125)) return 12;
    if (!close_enough(m14_fp_ac_float_update(1.0), 2.5) ||
        !close_enough(m14_fp_ac_float, 2.5)) return 13;
    if (!close_enough(m14_fp_ac_static_local(2.0), 6.0)) return 14;
    if (!close_enough(m14_fp_ac_static_local(1.0), 8.0)) return 15;

    if (!close_enough(m14_fp_ac_tls_addr(1.75), 10.0) ||
        !close_enough(m14_fp_ac_tls, 10.0)) return 16;
    if (!close_enough(m14_fp_ac_tls_compound(2.0), 19.0) ||
        !close_enough(m14_fp_ac_tls, 19.0)) return 17;
    if (!close_enough(m14_fp_ac_extern_tls_addr(1.5), 2.0) ||
        !close_enough(m14_fp_ac_extern_tls, 2.0)) return 18;
    if (!close_enough(m14_fp_ac_file_tls_compound(2.0), 2.5) ||
        !close_enough(m14_fp_ac_file_tls_compound(4.0), 10.0)) return 19;
    if (!close_enough(m14_fp_ac_static_local_tls(1.0), 5.0)) return 20;
    if (!close_enough(m14_fp_ac_static_local_tls(0.5), 5.5)) return 21;

    pthread_t a, b;
    struct worker wa = {0};
    struct worker wb = {0};
    if (pthread_create(&a, NULL, worker_main, &wa) != 0) return 22;
    if (pthread_create(&b, NULL, worker_main, &wb) != 0) return 23;
    if (pthread_join(a, NULL) != 0 || pthread_join(b, NULL) != 0) return 24;
    if (wa.failure != 0 || wb.failure != 0) return 25;

    if (!close_enough(m14_fp_ac_tls, 19.0) ||
        !close_enough(m14_fp_ac_extern_tls, 2.0)) return 26;
    if (!close_enough(m14_fp_ac_file_tls_compound(1.0), 10.0)) return 27;
    if (!close_enough(m14_fp_ac_static_local_tls(1.0), 5.5)) return 28;
    if (!close_enough(m14_fp_ac_static_local(0.0), 9.0)) return 29;
    puts("ok");
    return 0;
}
