struct Leaf { int v; };
struct Tree { char prefix[4]; struct Leaf leaf; };
static inline __attribute__((always_inline)) int transform(int x) {
    return (x ^ 3571) * 31;
}
static inline __attribute__((always_inline)) int folded(int x) {
    return transform(x) + 1;
}
__attribute__((noinline, used)) int uncalled(struct Tree *p) {
    return folded(p->leaf.v);
}
int main(void) {
    for (volatile unsigned i = 0; i < 40000000; ++i) {}
}
