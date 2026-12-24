// Override MDBX's thread identity without changing the vendored implementation.
// Native mutex storage is retained; contended acquisition yields to the selected clock.
// Match the vendored translation unit's feature selection before system headers.
#if defined(__linux__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#ifndef _FILE_OFFSET_BITS
#define _FILE_OFFSET_BITS 64
#endif
#if defined(__APPLE__) && !defined(_DARWIN_C_SOURCE)
#define _DARWIN_C_SOURCE
#endif
#include <stdint.h>
#include <stdbool.h>

extern uintptr_t reth_mdbx_thread_id(uintptr_t native);
extern bool reth_mdbx_wait_for_mutex(void);

#if defined(_WIN32) || defined(_WIN64)
#include <windows.h>
static DWORD reth_mdbx_current_thread_id(void) {
    return (DWORD)reth_mdbx_thread_id((uintptr_t)GetCurrentThreadId());
}
#define GetCurrentThreadId reth_mdbx_current_thread_id

static void reth_mdbx_srwlock_exclusive(PSRWLOCK lock) {
    while (!TryAcquireSRWLockExclusive(lock)) {
        if (!reth_mdbx_wait_for_mutex()) {
            AcquireSRWLockExclusive(lock);
            return;
        }
    }
}
#define AcquireSRWLockExclusive reth_mdbx_srwlock_exclusive
#else
#include <pthread.h>
#include <errno.h>
static pthread_t reth_mdbx_pthread_self(void) {
    return (pthread_t)reth_mdbx_thread_id((uintptr_t)pthread_self());
}
#define pthread_self reth_mdbx_pthread_self

static int reth_mdbx_mutex_lock(pthread_mutex_t *mutex) {
    int result;
    while ((result = pthread_mutex_trylock(mutex)) == EBUSY) {
        if (!reth_mdbx_wait_for_mutex())
            return pthread_mutex_lock(mutex);
    }
    return result;
}
#define pthread_mutex_lock reth_mdbx_mutex_lock
#endif

#include "libmdbx/mdbx.c"
