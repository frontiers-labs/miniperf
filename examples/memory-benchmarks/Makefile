CC ?= gcc
BUILD_DIR ?= ../../target/memory-benchmarks/bin

COMMON_FLAGS := -O3 -g -std=c17 -Wall -Wextra -Wpedantic -march=x86-64 -mavx2 -mfma
BENCHMARKS := matmul stream pointer-chase stencil

.PHONY: all clean

all: $(BENCHMARKS:%=$(BUILD_DIR)/%)

$(BUILD_DIR):
	mkdir -p $@

$(BUILD_DIR)/%: %.c bench.h | $(BUILD_DIR)
	$(CC) $(COMMON_FLAGS) $< -o $@

clean:
	rm -rf $(BUILD_DIR)
