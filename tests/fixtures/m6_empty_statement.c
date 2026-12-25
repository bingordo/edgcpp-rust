/* Native empty statements lower as no-ops without losing surrounding
 * control flow or label targets. */
int m6_empty_while(int x) { while (x-- > 0) ; return x; }

int m6_empty_label(int x) {
    if (x < 0) goto done;
    x = 42;
done: ;
    return x;
}
