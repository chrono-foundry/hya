/* Minimal pthread surface for the v3 C fixtures on Windows.
 * SRWLOCK/CONDITION_VARIABLE have the same non-recursive semantics the
 * fixtures rely on; threads use _beginthreadex. Test-only code. */
#pragma once
#include <windows.h>
#include <process.h>
#include <time.h>

typedef SRWLOCK pthread_mutex_t;
typedef CONDITION_VARIABLE pthread_cond_t;
typedef HANDLE pthread_t;
typedef void pthread_mutexattr_t;
typedef void pthread_condattr_t;

#define ETIMEDOUT 110

static __inline int pthread_mutex_init(pthread_mutex_t *m, const pthread_mutexattr_t *a) {
    (void)a;
    InitializeSRWLock(m);
    return 0;
}
static __inline int pthread_mutex_destroy(pthread_mutex_t *m) { (void)m; return 0; }
static __inline int pthread_mutex_lock(pthread_mutex_t *m) {
    AcquireSRWLockExclusive(m);
    return 0;
}
static __inline int pthread_mutex_unlock(pthread_mutex_t *m) {
    ReleaseSRWLockExclusive(m);
    return 0;
}

static __inline int pthread_cond_init(pthread_cond_t *c, const pthread_condattr_t *a) {
    (void)a;
    InitializeConditionVariable(c);
    return 0;
}
static __inline int pthread_cond_destroy(pthread_cond_t *c) { (void)c; return 0; }
static __inline int pthread_cond_signal(pthread_cond_t *c) {
    WakeConditionVariable(c);
    return 0;
}
static __inline int pthread_cond_broadcast(pthread_cond_t *c) {
    WakeAllConditionVariable(c);
    return 0;
}
static __inline int pthread_cond_wait(pthread_cond_t *c, pthread_mutex_t *m) {
    return SleepConditionVariableSRW(c, m, INFINITE, 0) ? 0 : (int)GetLastError();
}
static __inline int pthread_cond_timedwait(pthread_cond_t *c, pthread_mutex_t *m,
                                           const struct timespec *abstime) {
    /* abstime is wall-clock (CLOCK_REALTIME-style); convert to a delta. */
    FILETIME ft;
    GetSystemTimeAsFileTime(&ft);
    long long now_100ns = ((long long)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    const long long EPOCH_100NS = 116444736000000000LL;
    long long now_ms = (now_100ns - EPOCH_100NS) / 10000;
    long long deadline_ms =
        (long long)abstime->tv_sec * 1000 + abstime->tv_nsec / 1000000;
    DWORD ms = deadline_ms <= now_ms ? 0 : (DWORD)(deadline_ms - now_ms);
    if (SleepConditionVariableSRW(c, m, ms, 0)) return 0;
    return GetLastError() == ERROR_TIMEOUT ? ETIMEDOUT : (int)GetLastError();
}

struct hya_thread_start {
    void *(*fn)(void *);
    void *arg;
};
static unsigned __stdcall hya_thread_trampoline(void *p) {
    struct hya_thread_start *s = (struct hya_thread_start *)p;
    void *(*fn)(void *) = s->fn;
    void *arg = s->arg;
    free(s);
    fn(arg);
    return 0;
}
static __inline int pthread_create(pthread_t *t, const void *attr, void *(*fn)(void *),
                                   void *arg) {
    (void)attr;
    struct hya_thread_start *s =
        (struct hya_thread_start *)malloc(sizeof(struct hya_thread_start));
    if (!s) return 12; /* ENOMEM */
    s->fn = fn;
    s->arg = arg;
    uintptr_t h = _beginthreadex(NULL, 0, hya_thread_trampoline, s, 0, NULL);
    if (!h) {
        free(s);
        return 11; /* EAGAIN */
    }
    *t = (HANDLE)h;
    return 0;
}
static __inline int pthread_join(pthread_t t, void **ret) {
    (void)ret;
    WaitForSingleObject(t, INFINITE);
    CloseHandle(t);
    return 0;
}
static __inline int pthread_detach(pthread_t t) {
    CloseHandle(t);
    return 0;
}
