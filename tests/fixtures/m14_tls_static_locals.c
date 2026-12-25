/* Source-owned ELF TLS and function-local static integer storage. */
_Thread_local int m14_tls_zero;
_Thread_local int m14_tls_init = 17;
static _Thread_local int m14_tls_file_static = 5;
extern _Thread_local int m14_gcc_tls;

int m14_tls_read(void) {
    return m14_tls_zero + m14_tls_init + m14_tls_file_static + m14_gcc_tls;
}
int m14_tls_write(int value) {
    m14_tls_init = value;
    return m14_tls_init;
}
int m14_tls_step(int value) {
    m14_tls_zero += value;
    return m14_tls_zero;
}
int m14_gcc_tls_add(int value) {
    m14_gcc_tls += value;
    return m14_gcc_tls;
}
int m14_tls_file_static_step(void) {
    m14_tls_file_static += 3;
    return m14_tls_file_static;
}
int *m14_tls_addr(void) {
    return &m14_tls_init;
}
int m14_static_local_next(void) {
    static int zero;
    static int init = 40;
    zero += 1;
    init += 1;
    return zero * 100 + init;
}
int *m14_static_local_addr(void) {
    static int persistent = 123;
    return &persistent;
}
int m14_static_local_addr_inc(void) {
    return ++*m14_static_local_addr();
}
int m14_local_tls_next(void) {
    static _Thread_local int local_tls = 10;
    local_tls += 2;
    return local_tls;
}
