#include <stdarg.h>

long double consume_varargs(int count, ...) {
    va_list ap;
    va_list copy;
    va_start(ap, count);
    va_copy(copy, ap);
    long double value = va_arg(ap, long double);
    va_end(copy);
    va_end(ap);
    return value;
}
