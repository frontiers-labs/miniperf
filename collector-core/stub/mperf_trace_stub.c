/* Static no-op stub for libmperf-trace. Linked directly into applications:
 * if MPERF_SESSION_DIR is set it dlopens the collector core and forwards,
 * otherwise every call costs one predictable branch. */
#include "../include/mperf_trace.h"

#include <dlfcn.h>
#include <stdlib.h>

typedef struct {
    mperf_trace_handle_t *(*reg)(const mperf_trace_payload_t *);
    uint64_t (*begin)(mperf_trace_handle_t *, uint64_t);
    void (*end)(mperf_trace_handle_t *, uint64_t);
    void (*instant)(mperf_trace_handle_t *, int64_t);
    void (*counter)(mperf_trace_handle_t *, int64_t);
    void (*shutdown)(void);
} mperf_vtable_t;

static mperf_vtable_t mperf_vtable;
static int mperf_state; /* 0 = unresolved, 1 = active, -1 = disabled */

static int mperf_resolve(void) {
    if (mperf_state)
        return mperf_state;
    if (!getenv("MPERF_SESSION_DIR")) {
        mperf_state = -1;
        return mperf_state;
    }
    const char *library = getenv("MPERF_COLLECTOR_LIBRARY");
    void *core = dlopen(library ? library : "libmperf_collector.so",
                        RTLD_NOW | RTLD_GLOBAL);
    if (!core) {
        mperf_state = -1;
        return mperf_state;
    }
    mperf_vtable.reg = (mperf_trace_handle_t * (*)(const mperf_trace_payload_t *))
        dlsym(core, "mperf_trace_register");
    mperf_vtable.begin = (uint64_t (*)(mperf_trace_handle_t *, uint64_t))dlsym(
        core, "mperf_trace_begin");
    mperf_vtable.end = (void (*)(mperf_trace_handle_t *, uint64_t))dlsym(
        core, "mperf_trace_end");
    mperf_vtable.instant = (void (*)(mperf_trace_handle_t *, int64_t))dlsym(
        core, "mperf_trace_instant");
    mperf_vtable.counter = (void (*)(mperf_trace_handle_t *, int64_t))dlsym(
        core, "mperf_trace_counter");
    mperf_vtable.shutdown = (void (*)(void))dlsym(core, "mperf_trace_shutdown");
    mperf_state = mperf_vtable.reg ? 1 : -1;
    return mperf_state;
}

mperf_trace_handle_t *mperf_trace_register(const mperf_trace_payload_t *payload) {
    if (mperf_resolve() != 1)
        return 0;
    return mperf_vtable.reg(payload);
}

uint64_t mperf_trace_begin(mperf_trace_handle_t *handle, uint64_t parent) {
    if (!handle || mperf_state != 1)
        return 0;
    return mperf_vtable.begin(handle, parent);
}

void mperf_trace_end(mperf_trace_handle_t *handle, uint64_t instance) {
    if (handle && mperf_state == 1)
        mperf_vtable.end(handle, instance);
}

void mperf_trace_instant(mperf_trace_handle_t *handle, int64_t value) {
    if (handle && mperf_state == 1)
        mperf_vtable.instant(handle, value);
}

void mperf_trace_counter(mperf_trace_handle_t *handle, int64_t value) {
    if (handle && mperf_state == 1)
        mperf_vtable.counter(handle, value);
}

void mperf_trace_shutdown(void) {
    if (mperf_state == 1)
        mperf_vtable.shutdown();
}
