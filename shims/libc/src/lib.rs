//! Root-process libc interposition. Lifetimes are complete observed operations;
//! the optional stack policy samples attribution only. Collector-owned and
//! fork-child calls pass through without entering inherited collector locks.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

const KIND_INSTANT: u8 = 2;
const FLAG_STACK: u32 = 1;

#[repr(C)]
struct Payload {
    name: *const c_char,
    function: *const c_char,
    file: *const c_char,
    line: u32,
    column: u32,
    flags: u32,
}

type RegisterFn = unsafe extern "C" fn(*const Payload) -> *mut c_void;
type EmitFn = unsafe extern "C" fn(*mut c_void, u8, i64, u64, u64, c_int) -> u64;

static CORE_STATE: AtomicI32 = AtomicI32::new(0); // 0 unresolved, 1 active, -1 disabled
static CORE_REGISTER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static CORE_EMIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    static ALLOC_TICK: Cell<u64> = const { Cell::new(0) };
}

static ALLOCATION_EMIT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static STACK_EVERY: AtomicU64 = AtomicU64::new(0);
static FORK_CHILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn fork_child() {
    FORK_CHILD.store(true, Ordering::Relaxed);
}

type AllocationFn = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64) -> u64;
fn allocation_emit(
    kind: u64,
    operation_id: u64,
    old: u64,
    address: u64,
    size: u64,
    retires: bool,
) -> u64 {
    if inside() || FORK_CHILD.load(Ordering::Relaxed) || !core_resolve() {
        return 0;
    }
    let emit = ALLOCATION_EMIT.load(Ordering::Acquire);
    if emit.is_null() {
        return 0;
    }
    guarded(|| {
        let every = STACK_EVERY.load(Ordering::Relaxed);
        let stack = (kind == 1 || kind == 4)
            && address != 0
            && every != 0
            && ALLOC_TICK
                .try_with(|tick| {
                    let next = tick.get() + 1;
                    tick.set(next);
                    next % every == 0
                })
                .unwrap_or(false);
        let emit: AllocationFn = unsafe { std::mem::transmute(emit) };
        unsafe {
            emit(
                kind,
                operation_id,
                old,
                address,
                size,
                u64::from(retires),
                u64::from(stack),
            )
        }
    })
}

#[cfg(target_os = "linux")]
unsafe fn mmap_fallback(
    address: *mut c_void,
    length: usize,
    protection: c_int,
    flags: c_int,
    fd: c_int,
    offset: libc::off_t,
) -> *mut c_void {
    unsafe {
        libc::syscall(
            libc::SYS_mmap,
            address,
            length,
            protection,
            flags,
            fd,
            offset,
        ) as *mut c_void
    }
}

#[cfg(not(target_os = "linux"))]
unsafe fn mmap_fallback(
    _address: *mut c_void,
    _length: usize,
    _protection: c_int,
    _flags: c_int,
    _fd: c_int,
    _offset: libc::off_t,
) -> *mut c_void {
    libc::MAP_FAILED
}

#[cfg(target_os = "linux")]
unsafe fn munmap_fallback(address: *mut c_void, length: usize) -> c_int {
    unsafe { libc::syscall(libc::SYS_munmap, address, length) as c_int }
}

#[cfg(not(target_os = "linux"))]
unsafe fn munmap_fallback(_address: *mut c_void, _length: usize) -> c_int {
    -1
}

#[cfg(target_os = "macos")]
fn pthread_id_value(thread: libc::pthread_t) -> u64 {
    thread as u64
}

#[cfg(not(target_os = "macos"))]
fn pthread_id_value(thread: libc::pthread_t) -> u64 {
    thread
}

/// Bump arena serving allocations made while `dlsym` itself is resolving the
/// real allocator (glibc's dlsym may calloc). Never freed.
const ARENA_BYTES: usize = 64 * 1024;
const ARENA_MIN_ALIGN: usize = 16;

#[repr(align(16))]
struct ArenaStorage(UnsafeCell<[u8; ARENA_BYTES]>);

// SAFETY: Concurrent callers obtain disjoint sub-ranges via atomic CAS on
// `ARENA_OFFSET`, and allocated bytes are never reclaimed.
unsafe impl Sync for ArenaStorage {}

static ARENA: ArenaStorage = ArenaStorage(UnsafeCell::new([0; ARENA_BYTES]));
static ARENA_OFFSET: AtomicUsize = AtomicUsize::new(0);

/// Computes `(start_offset, next_offset)` within `capacity` for a bump
/// allocation starting at `cur` inside an arena at `base`.
fn plan_arena_alloc(
    base: usize,
    cur: usize,
    capacity: usize,
    alignment: usize,
    size: usize,
) -> Option<(usize, usize)> {
    if !alignment.is_power_of_two() || cur > capacity {
        return None;
    }
    let align = alignment.max(ARENA_MIN_ALIGN);
    let alloc_size = size.max(1);
    let cur_addr = base.checked_add(cur)?;
    let rem = cur_addr & (align - 1);
    let pad = if rem == 0 { 0 } else { align - rem };
    let start = cur.checked_add(pad)?;
    let end = start.checked_add(alloc_size)?;
    if end > capacity {
        return None;
    }
    let next = end
        .checked_add(ARENA_MIN_ALIGN - 1)
        .map(|v| (v & !(ARENA_MIN_ALIGN - 1)).min(capacity))
        .unwrap_or(capacity);
    Some((start, next))
}

fn arena_alloc_aligned(alignment: usize, size: usize) -> *mut c_void {
    let base = ARENA.0.get() as usize;
    loop {
        let cur = ARENA_OFFSET.load(Ordering::Relaxed);
        let Some((start, next)) = plan_arena_alloc(base, cur, ARENA_BYTES, alignment, size) else {
            return std::ptr::null_mut();
        };
        if ARENA_OFFSET
            .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: `start..start+size.max(1)` is uniquely claimed within `ARENA`.
            return unsafe { ARENA.0.get().cast::<u8>().add(start).cast::<c_void>() };
        }
    }
}

fn arena_alloc(size: usize) -> *mut c_void {
    arena_alloc_aligned(ARENA_MIN_ALIGN, size)
}

fn is_arena_addr(base: usize, capacity: usize, addr: usize) -> bool {
    addr >= base && addr - base < capacity
}

fn is_arena(ptr: *mut c_void) -> bool {
    is_arena_addr(ARENA.0.get() as usize, ARENA_BYTES, ptr as usize)
}

fn arena_available(base: usize, capacity: usize, addr: usize) -> usize {
    if is_arena_addr(base, capacity, addr) {
        capacity - (addr - base)
    } else {
        0
    }
}

fn arena_realloc_copy_len(
    base: usize,
    capacity: usize,
    old_addr: usize,
    new_addr: usize,
    new_size: usize,
) -> usize {
    let available = arena_available(base, capacity, old_addr);
    let non_overlapping = if is_arena_addr(base, capacity, new_addr) && new_addr >= old_addr {
        available.min(new_addr - old_addr)
    } else {
        available
    };
    new_size.min(non_overlapping)
}

fn inside() -> bool {
    INSIDE.try_with(|flag| flag.get()).unwrap_or(true)
}

fn guarded<T>(body: impl FnOnce() -> T) -> T {
    let previous = INSIDE.try_with(|flag| flag.replace(true)).unwrap_or(true);
    let result = body();
    let _ = INSIDE.try_with(|flag| flag.set(previous));
    result
}

fn resolve_next(name: &CStr, slot: &AtomicPtr<c_void>) -> *mut c_void {
    let cached = slot.load(Ordering::Acquire);
    if !cached.is_null() {
        return cached;
    }
    let symbol = guarded(|| unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) });
    if !symbol.is_null() {
        slot.store(symbol, Ordering::Release);
    }
    symbol
}

fn env_lookup(name: &CStr) -> Option<&'static CStr> {
    let value = unsafe { libc::getenv(name.as_ptr()) };
    if value.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(value) })
    }
}

const STATE_UNRESOLVED: i32 = 0;
const STATE_ACTIVE: i32 = 1;
const STATE_DISABLED: i32 = -1;
const STATE_RESOLVING: i32 = 2;

fn resolve_core_once() -> i32 {
    if env_lookup(c"MPERF_SESSION_DIR").is_none() {
        return STATE_DISABLED;
    }
    let library = env_lookup(c"MPERF_COLLECTOR_LIBRARY").unwrap_or(c"libmperf_collector.so");
    let core = unsafe { libc::dlopen(library.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if core.is_null() {
        return STATE_DISABLED;
    }
    let register = unsafe { libc::dlsym(core, c"mperf_trace_register".as_ptr()) };
    let emit = unsafe { libc::dlsym(core, c"mperf_trace_emit".as_ptr()) };
    if register.is_null() || emit.is_null() {
        return STATE_DISABLED;
    }
    CORE_REGISTER.store(register, Ordering::Release);
    CORE_EMIT.store(emit, Ordering::Release);
    if env_lookup(c"MPERF_ALLOCATION_CHANNEL").is_some() {
        let root = env_lookup(c"MPERF_PROFILE_ROOT_PID")
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok());
        if root.is_none_or(|root| root == unsafe { libc::getpid() } as u32) {
            let allocation = unsafe { libc::dlsym(core, c"mperf_trace_allocation".as_ptr()) };
            ALLOCATION_EMIT.store(allocation, Ordering::Release);
            let every = env_lookup(c"MPERF_ALLOCATION_STACK_EVERY")
                .and_then(|s| s.to_str().ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(16);
            STACK_EVERY.store(every, Ordering::Relaxed);
        }
    }
    unsafe {
        libc::pthread_atfork(None, None, Some(fork_child));
    }
    STATE_ACTIVE
}

fn core_resolve() -> bool {
    match CORE_STATE.load(Ordering::Acquire) {
        STATE_ACTIVE => true,
        STATE_DISABLED | STATE_RESOLVING => false,
        _ => {
            if CORE_STATE
                .compare_exchange(
                    STATE_UNRESOLVED,
                    STATE_RESOLVING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                let state = guarded(resolve_core_once);
                CORE_STATE.store(state, Ordering::Release);
                state == STATE_ACTIVE
            } else {
                // Another thread is resolving or just finished; never spin across
                // `dlopen` (which holds the loader lock and can deadlock with a
                // concurrent `malloc` or `fork`).
                CORE_STATE.load(Ordering::Acquire) == STATE_ACTIVE
            }
        }
    }
}

fn register_payload(name: &CStr, flags: u32) -> *mut c_void {
    let register: RegisterFn =
        unsafe { std::mem::transmute(CORE_REGISTER.load(Ordering::Acquire)) };
    let payload = Payload {
        name: name.as_ptr(),
        function: c"".as_ptr(),
        file: c"libc".as_ptr(),
        line: 0,
        column: 0,
        flags,
    };
    unsafe { register(&payload) }
}

fn raw_emit(handle: *mut c_void, kind: u8, value: i64, flow: u64) {
    if handle.is_null() {
        return;
    }
    let emit: EmitFn = unsafe { std::mem::transmute(CORE_EMIT.load(Ordering::Acquire)) };
    unsafe { emit(handle, kind, value, 0, flow, 0) };
}

fn shim_emit(slot: &AtomicPtr<c_void>, name: &CStr, flags: u32, value: i64, flow: u64) {
    if inside() || FORK_CHILD.load(Ordering::Relaxed) || !core_resolve() {
        return;
    }
    guarded(|| {
        let mut handle = slot.load(Ordering::Acquire);
        if handle.is_null() {
            handle = register_payload(name, flags);
            if !handle.is_null() {
                slot.store(handle, Ordering::Release);
            }
        }
        raw_emit(handle, KIND_INSTANT, value, flow);
    });
}

macro_rules! payload_slot {
    () => {{
        static SLOT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
        &SLOT
    }};
}

#[unsafe(no_mangle)]
/// # Safety
/// The caller must satisfy the platform `malloc` contract.
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"malloc", &NEXT);
    if next.is_null() {
        return arena_alloc(size);
    }
    let next: unsafe extern "C" fn(usize) -> *mut c_void = unsafe { std::mem::transmute(next) };
    let pointer = guarded(|| unsafe { next(size) });
    if !pointer.is_null() && !inside() {
        allocation_emit(1, 0, 0, pointer as u64, size as u64, false);
    }
    pointer
}

#[unsafe(no_mangle)]
/// # Safety
/// The caller must satisfy the platform `calloc` contract.
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return std::ptr::null_mut();
    };
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"calloc", &NEXT);
    if next.is_null() {
        return arena_alloc(total);
    }
    let next: unsafe extern "C" fn(usize, usize) -> *mut c_void =
        unsafe { std::mem::transmute(next) };
    let pointer = guarded(|| unsafe { next(count, size) });
    if !pointer.is_null() && !inside() {
        allocation_emit(1, 0, 0, pointer as u64, total as u64, false);
    }
    pointer
}

#[unsafe(no_mangle)]
/// # Safety
/// `pointer` must be null or allocated by a compatible allocator.
pub unsafe extern "C" fn free(pointer: *mut c_void) {
    if pointer.is_null() || is_arena(pointer) {
        return;
    }
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"free", &NEXT);
    if next.is_null() {
        return;
    }
    allocation_emit(2, 0, pointer as u64, 0, 0, false);
    let next: unsafe extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(next) };
    guarded(|| unsafe { next(pointer) });
}

#[unsafe(no_mangle)]
/// # Safety
/// `pointer` must be null or allocated by a compatible allocator.
pub unsafe extern "C" fn realloc(pointer: *mut c_void, size: usize) -> *mut c_void {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"realloc", &NEXT);
    if next.is_null() {
        let replacement = arena_alloc(size);
        if !replacement.is_null() && is_arena(pointer) {
            let copy_len = arena_realloc_copy_len(
                ARENA.0.get() as usize,
                ARENA_BYTES,
                pointer as usize,
                replacement as usize,
                size,
            );
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pointer as *const u8,
                    replacement as *mut u8,
                    copy_len,
                );
            }
        }
        return replacement;
    }
    if is_arena(pointer) {
        let replacement = unsafe { malloc(size) };
        if !replacement.is_null() {
            let available = arena_available(ARENA.0.get() as usize, ARENA_BYTES, pointer as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pointer as *const u8,
                    replacement as *mut u8,
                    size.min(available),
                )
            };
        }
        return replacement;
    }
    let next: unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void =
        unsafe { std::mem::transmute(next) };
    let operation = allocation_emit(3, 0, pointer as u64, 0, size as u64, false);
    let replacement = guarded(|| unsafe { next(pointer, size) });
    // glibc documents that realloc(p, 0) frees p and returns NULL.
    let retires =
        !pointer.is_null() && (!replacement.is_null() || (cfg!(target_env = "gnu") && size == 0));
    if operation != 0 {
        allocation_emit(
            4,
            operation,
            pointer as u64,
            replacement as u64,
            size as u64,
            retires,
        );
    }

    replacement
}

#[unsafe(no_mangle)]
/// # Safety
/// The caller must satisfy the platform `aligned_alloc` contract.
pub unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"aligned_alloc", &NEXT);
    if next.is_null() {
        return arena_alloc_aligned(alignment, size);
    }
    let next: unsafe extern "C" fn(usize, usize) -> *mut c_void =
        unsafe { std::mem::transmute(next) };
    let pointer = guarded(|| unsafe { next(alignment, size) });
    if !pointer.is_null() && !inside() {
        allocation_emit(1, 0, 0, pointer as u64, size as u64, false);
    }
    pointer
}

#[unsafe(no_mangle)]
/// # Safety
/// `pointer` must be valid for writing and the allocation arguments must satisfy `posix_memalign`.
pub unsafe extern "C" fn posix_memalign(
    pointer: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"posix_memalign", &NEXT);
    if next.is_null() {
        return libc::ENOMEM;
    }
    let next: unsafe extern "C" fn(*mut *mut c_void, usize, usize) -> c_int =
        unsafe { std::mem::transmute(next) };
    let result = guarded(|| unsafe { next(pointer, alignment, size) });
    if result == 0 && !inside() {
        allocation_emit(1, 0, 0, unsafe { *pointer } as u64, size as u64, false);
    }
    result
}

#[unsafe(no_mangle)]
/// # Safety
/// The caller must satisfy the platform `mmap` contract.
pub unsafe extern "C" fn mmap(
    address: *mut c_void,
    length: usize,
    protection: c_int,
    flags: c_int,
    fd: c_int,
    offset: libc::off_t,
) -> *mut c_void {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"mmap", &NEXT);
    if next.is_null() {
        return unsafe { mmap_fallback(address, length, protection, flags, fd, offset) };
    }
    let next: unsafe extern "C" fn(
        *mut c_void,
        usize,
        c_int,
        c_int,
        c_int,
        libc::off_t,
    ) -> *mut c_void = unsafe { std::mem::transmute(next) };
    let result = unsafe { next(address, length, protection, flags, fd, offset) };
    if result != libc::MAP_FAILED && flags & libc::MAP_ANONYMOUS != 0 && !inside() {
        shim_emit(
            payload_slot!(),
            c"mmap",
            FLAG_STACK,
            length as i64,
            result as u64,
        );
    }
    result
}

#[unsafe(no_mangle)]
/// # Safety
/// `address` and `length` must describe a mapping valid for `munmap`.
pub unsafe extern "C" fn munmap(address: *mut c_void, length: usize) -> c_int {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"munmap", &NEXT);
    if next.is_null() {
        return unsafe { munmap_fallback(address, length) };
    }
    let next: unsafe extern "C" fn(*mut c_void, usize) -> c_int =
        unsafe { std::mem::transmute(next) };
    let result = unsafe { next(address, length) };
    if result == 0 && !inside() {
        shim_emit(payload_slot!(), c"munmap", 0, length as i64, address as u64);
    }
    result
}

#[unsafe(no_mangle)]
/// # Safety
/// The caller must satisfy the platform `sbrk` contract.
pub unsafe extern "C" fn sbrk(increment: libc::intptr_t) -> *mut c_void {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"sbrk", &NEXT);
    if next.is_null() {
        return usize::MAX as *mut c_void;
    }
    let next: unsafe extern "C" fn(libc::intptr_t) -> *mut c_void =
        unsafe { std::mem::transmute(next) };
    let result = unsafe { next(increment) };
    if result as usize != usize::MAX && increment != 0 && !inside() {
        shim_emit(payload_slot!(), c"sbrk", 0, increment as i64, 0);
    }
    result
}

#[unsafe(no_mangle)]
/// # Safety
/// All pointers and the start routine must remain valid as required by `pthread_create`.
pub unsafe extern "C" fn pthread_create(
    thread: *mut libc::pthread_t,
    attributes: *const libc::pthread_attr_t,
    start: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    argument: *mut c_void,
) -> c_int {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"pthread_create", &NEXT);
    if next.is_null() {
        return libc::EAGAIN;
    }
    let next: unsafe extern "C" fn(
        *mut libc::pthread_t,
        *const libc::pthread_attr_t,
        unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        *mut c_void,
    ) -> c_int = unsafe { std::mem::transmute(next) };
    let result = if inside() {
        let wrapper = Box::into_raw(Box::new(InternalStart {
            routine: start,
            argument,
        }));
        let result = unsafe { next(thread, attributes, internal_thread_start, wrapper.cast()) };
        if result != 0 {
            unsafe {
                drop(Box::from_raw(wrapper));
            }
        }
        result
    } else {
        unsafe { next(thread, attributes, start, argument) }
    };
    if result == 0 && !inside() {
        shim_emit(
            payload_slot!(),
            c"pthread_create",
            FLAG_STACK,
            0,
            pthread_id_value(unsafe { *thread }),
        );
    }
    result
}

#[unsafe(no_mangle)]
/// # Safety
/// `value` must be null or valid for writing as required by `pthread_join`.
pub unsafe extern "C" fn pthread_join(thread: libc::pthread_t, value: *mut *mut c_void) -> c_int {
    static NEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let next = resolve_next(c"pthread_join", &NEXT);
    if next.is_null() {
        return libc::EINVAL;
    }
    let next: unsafe extern "C" fn(libc::pthread_t, *mut *mut c_void) -> c_int =
        unsafe { std::mem::transmute(next) };
    let result = unsafe { next(thread, value) };
    if result == 0 && !inside() {
        shim_emit(
            payload_slot!(),
            c"pthread_join",
            0,
            0,
            pthread_id_value(thread),
        );
    }
    result
}

struct InternalStart {
    routine: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    argument: *mut c_void,
}
unsafe extern "C" fn internal_thread_start(argument: *mut c_void) -> *mut c_void {
    let _ = INSIDE.try_with(|flag| flag.set(true));
    let start = unsafe { Box::from_raw(argument.cast::<InternalStart>()) };
    let routine = start.routine;
    let argument = start.argument;
    drop(start);
    unsafe { routine(argument) }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_arena_alloc_bounds_and_alignment() {
        let base: usize = kani::any();
        let cur: usize = kani::any();
        let alignment: usize = kani::any();
        let size: usize = kani::any();

        // Real static storage lies within address space without wrapping.
        kani::assume(base.checked_add(ARENA_BYTES).is_some());

        match plan_arena_alloc(base, cur, ARENA_BYTES, alignment, size) {
            None => {
                // Any invalid alignment or out-of-bounds offset must fail safely.
                if alignment.is_power_of_two() && cur <= ARENA_BYTES && size == 0 && cur == 0 {
                    // For cur=0 and size=0 (alloc_size=1), only alignment > ARENA_BYTES
                    // or unaligned base + pad >= ARENA_BYTES can fail.
                    let align = alignment.max(ARENA_MIN_ALIGN);
                    let rem = base & (align - 1);
                    let pad = if rem == 0 { 0 } else { align - rem };
                    assert!(pad >= ARENA_BYTES);
                }
            }
            Some((start, next)) => {
                assert!(alignment.is_power_of_two());
                let align = alignment.max(ARENA_MIN_ALIGN);
                let alloc_size = size.max(1);
                assert!(start >= cur);
                assert!(start + alloc_size <= next);
                assert!(next <= ARENA_BYTES);
                assert!((base + start) % align == 0);
                assert!(is_arena_addr(base, ARENA_BYTES, base + start));
                assert!(arena_available(base, ARENA_BYTES, base + start) >= alloc_size);
            }
        }
    }

    #[kani::proof]
    fn verify_two_arena_allocations_are_disjoint() {
        let base: usize = kani::any();
        kani::assume(base.checked_add(ARENA_BYTES).is_some());
        let align1: usize = kani::any();
        let size1: usize = kani::any();
        let align2: usize = kani::any();
        let size2: usize = kani::any();

        if let Some((start1, next1)) = plan_arena_alloc(base, 0, ARENA_BYTES, align1, size1) {
            let end1 = start1 + size1.max(1);
            assert!(end1 <= next1);
            if let Some((start2, next2)) = plan_arena_alloc(base, next1, ARENA_BYTES, align2, size2)
            {
                let end2 = start2 + size2.max(1);
                assert!(end1 <= start2);
                assert!(end2 <= next2);
                assert!(next2 <= ARENA_BYTES);
            }
        }
    }

    #[kani::proof]
    fn verify_is_arena_and_realloc_copy_bounds() {
        let base: usize = kani::any();
        kani::assume(base.checked_add(ARENA_BYTES).is_some());
        let addr: usize = kani::any();
        let replacement: usize = kani::any();
        let new_size: usize = kani::any();

        let in_arena = is_arena_addr(base, ARENA_BYTES, addr);
        assert_eq!(in_arena, addr >= base && addr < base + ARENA_BYTES);

        let avail = arena_available(base, ARENA_BYTES, addr);
        let copy_len = arena_realloc_copy_len(base, ARENA_BYTES, addr, replacement, new_size);
        if in_arena {
            assert!(addr - base + copy_len <= ARENA_BYTES);
            assert!(copy_len <= new_size);
            assert!(copy_len <= avail);
            if is_arena_addr(base, ARENA_BYTES, replacement) && replacement >= addr {
                assert!(addr + copy_len <= replacement);
            }
        } else {
            assert_eq!(avail, 0);
            assert_eq!(copy_len, 0);
        }
    }
}
