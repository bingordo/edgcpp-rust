#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>

extern _Thread_local int m14_tls_zero;
extern _Thread_local int m14_tls_init;
_Thread_local int m14_gcc_tls = 9;

int m14_tls_read(void);
int m14_tls_write(int);
int m14_tls_step(int);
int m14_gcc_tls_add(int);
int m14_tls_file_static_step(void);
int *m14_tls_addr(void);
int m14_static_local_next(void);
int *m14_static_local_addr(void);
int m14_static_local_addr_inc(void);
int m14_local_tls_next(void);

struct worker {
    int base;
    int failure;
};

static void *worker_main(void *arg) {
    struct worker *w = arg;
    if (m14_tls_zero != 0 || m14_tls_init != 17 || m14_gcc_tls != 9) {
        w->failure = 1;
        return NULL;
    }
    m14_tls_zero = w->base;
    m14_tls_init = w->base + 100;
    m14_gcc_tls = w->base + 200;
    if (m14_tls_read() != w->base + (w->base + 100) + 5 + (w->base + 200)) {
        w->failure = 2;
        return NULL;
    }
    if (m14_local_tls_next() != 12 || m14_local_tls_next() != 14) {
        w->failure = 3;
        return NULL;
    }
    if (m14_tls_step(3) != w->base + 3 ||
        m14_tls_addr() != &m14_tls_init || *m14_tls_addr() != w->base + 100) {
        w->failure = 4;
    }
    return NULL;
}

int main(void) {
    if (m14_tls_zero != 0 || m14_tls_init != 17 || m14_gcc_tls != 9) return 1;
    if (m14_tls_read() != 0 + 17 + 5 + 9) return 2;
    if (m14_tls_write(23) != 23 || m14_tls_init != 23) return 3;
    if (m14_tls_step(4) != 4 || m14_tls_step(-1) != 3) return 4;
    if (m14_gcc_tls_add(6) != 15 || m14_gcc_tls != 15) return 5;
    if (m14_tls_file_static_step() != 8 || m14_tls_file_static_step() != 11) return 6;
    if (m14_static_local_next() != 141) return 7;
    if (m14_static_local_next() != 242) return 8;
    int *p = m14_static_local_addr();
    if (p == NULL || *p != 123 || p != m14_static_local_addr()) return 9;
    if (m14_static_local_addr_inc() != 124 || *p != 124) return 10;
    if (m14_local_tls_next() != 12 || m14_local_tls_next() != 14) return 11;
    int *tp = m14_tls_addr();
    if (tp != &m14_tls_init || *tp != 23) return 12;

    pthread_t a, b;
    struct worker wa = {30, 0};
    struct worker wb = {50, 0};
    if (pthread_create(&a, NULL, worker_main, &wa) != 0) return 13;
    if (pthread_create(&b, NULL, worker_main, &wb) != 0) return 14;
    if (pthread_join(a, NULL) != 0 || pthread_join(b, NULL) != 0) return 15;
    if (wa.failure != 0 || wb.failure != 0) return 16 + wa.failure * 8 + wb.failure;

    if (m14_tls_zero != 3 || m14_tls_init != 23 || m14_gcc_tls != 15) return 40;
    if (m14_local_tls_next() != 16) return 41;
    puts("ok");
    return 0;
}
