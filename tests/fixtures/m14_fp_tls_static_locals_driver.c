#include <pthread.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

extern _Thread_local double m14_fp_tls_zero;
extern _Thread_local double m14_fp_tls_init;
_Thread_local double m14_fp_gcc_tls = 0.5;

double m14_fp_tls_read(double);
double m14_fp_tls_write(double);
double m14_fp_tls_zero_write(double);
double m14_fp_gcc_tls_write(double);
double m14_fp_local_static(double);
double m14_fp_local_tls(double);

static int close_enough(double a, double b) {
    return fabs(a - b) <= 1e-9;
}

struct worker {
    double base;
    int failure;
};

static void *worker_main(void *arg) {
    struct worker *w = arg;
    if (!close_enough(m14_fp_tls_zero, 0.0) ||
        !close_enough(m14_fp_tls_init, 2.5) ||
        !close_enough(m14_fp_gcc_tls, 0.5)) {
        w->failure = 1;
        return NULL;
    }
    m14_fp_tls_zero = w->base;
    m14_fp_tls_init = w->base + 10.0;
    m14_fp_gcc_tls = w->base + 20.0;
    if (!close_enough(m14_fp_tls_read(0.0),
                      w->base + (w->base + 10.0) + 1.5 + (w->base + 20.0)) ||
        !close_enough(m14_fp_local_tls(2.0), 3.25)) {
        w->failure = 2;
    }
    return NULL;
}

int main(void) {
    if (!close_enough(m14_fp_tls_zero, 0.0) ||
        !close_enough(m14_fp_tls_init, 2.5) ||
        !close_enough(m14_fp_gcc_tls, 0.5)) return 1;
    if (!close_enough(m14_fp_tls_read(1.0), 5.5)) return 2;
    if (!close_enough(m14_fp_tls_write(4.5), 4.5)) return 3;
    if (!close_enough(m14_fp_tls_zero_write(1.25), 1.25)) return 4;
    if (!close_enough(m14_fp_gcc_tls_write(2.5), 2.5)) return 5;
    if (!close_enough(m14_fp_tls_read(0.0), 9.75)) return 6;
    if (!close_enough(m14_fp_local_static(2.0), 6.25)) return 7;
    if (!close_enough(m14_fp_local_static(1.0), 8.25)) return 8;
    if (!close_enough(m14_fp_local_tls(0.75), 2.0)) return 15;
    if (!close_enough(m14_fp_local_tls(1.0), 3.0)) return 16;

    pthread_t a, b;
    struct worker wa = {30.0, 0};
    struct worker wb = {50.0, 0};
    if (pthread_create(&a, NULL, worker_main, &wa) != 0) return 9;
    if (pthread_create(&b, NULL, worker_main, &wb) != 0) return 10;
    if (pthread_join(a, NULL) != 0 || pthread_join(b, NULL) != 0) return 11;
    if (wa.failure != 0 || wb.failure != 0) return 12;

    if (!close_enough(m14_fp_tls_zero, 1.25) ||
        !close_enough(m14_fp_tls_init, 4.5) ||
        !close_enough(m14_fp_gcc_tls, 2.5)) return 13;
    if (!close_enough(m14_fp_local_static(0.0), 9.25)) return 14;
    if (!close_enough(m14_fp_local_tls(0.0), 3.0)) return 17;
    puts("ok");
    return 0;
}
