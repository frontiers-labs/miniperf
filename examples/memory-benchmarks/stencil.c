#include "bench.h"

int main(int argc, char **argv) {
    const size_t side = bench_size_arg(argc, argv, 1, 4096, "grid side");
    const size_t steps = bench_size_arg(argc, argv, 2, 1500, "step count");
    if (side < 3 || side > SIZE_MAX / side ||
        side * side > SIZE_MAX / sizeof(double)) {
        fputs("grid size is invalid\n", stderr);
        return EXIT_FAILURE;
    }

    const size_t elements = side * side;
    const size_t bytes = elements * sizeof(double);
    double *restrict source = bench_alloc(bytes);
    double *restrict target = bench_alloc(bytes);
    for (size_t i = 0; i < elements; ++i) {
        source[i] = (double)((i * 13u) & 255u) / 255.0;
        target[i] = 0.0;
    }

    const double start = bench_seconds();
    for (size_t step = 0; step < steps; ++step) {
        for (size_t row = 1; row + 1 < side; ++row) {
            for (size_t col = 1; col + 1 < side; ++col) {
                const size_t at = row * side + col;
                target[at] = 0.2 * (source[at] + source[at - 1] +
                                    source[at + 1] + source[at - side] +
                                    source[at + side]);
            }
        }
        double *tmp = source;
        source = target;
        target = tmp;
    }
    const double elapsed = bench_seconds() - start;

    double checksum = 0.0;
    for (size_t i = 0; i < elements; ++i) {
        checksum += source[i];
    }
    const double updates = (double)(side - 2) * (double)(side - 2) *
                           (double)steps;
    const double traffic = updates * 6.0 * sizeof(double);
    printf("stencil side=%zu steps=%zu seconds=%.6f modeled_GB/s=%.3f "
           "checksum=%.9e\n",
           side, steps, elapsed, traffic / elapsed / 1.0e9, checksum);

    free(target);
    free(source);
    return checksum == 0.0 ? EXIT_FAILURE : EXIT_SUCCESS;
}
