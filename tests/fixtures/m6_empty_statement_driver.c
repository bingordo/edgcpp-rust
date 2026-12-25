extern int m6_empty_while(int);
extern int m6_empty_label(int);

int main(void) {
    if (m6_empty_while(5) != -1) return 1;
    if (m6_empty_while(0) != -1) return 2;
    if (m6_empty_while(-3) != -4) return 3;
    if (m6_empty_label(-1) != -1) return 4;
    if (m6_empty_label(7) != 42) return 5;
    return 0;
}
