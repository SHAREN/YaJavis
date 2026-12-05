/*
 * Optional, separately built observer for the Lite 1 VQE mode setters.
 * Use only after verifying the firmware ABI. This is not part of vqe_tap.so
 * or the packaged install. The receiver gets metadata, never audio.
 *
 * Datagram format: v1 <monotonic nanoseconds> <asr|communication> <arg> <ok|error>
 * JARVIS_VQE_MODE_SOCKET is the path of an already-bound, private AF_UNIX receiver.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static void emit_mode(const char *mode, unsigned int arg, const void *result) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    const char *path = getenv("JARVIS_VQE_MODE_SOCKET");
    if (!path || !*path || strlen(path) >= sizeof addr.sun_path)
        return;

    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return;
    uint64_t timestamp = (uint64_t)now.tv_sec * UINT64_C(1000000000) + (uint64_t)now.tv_nsec;
    char text[96];
    int length = snprintf(text, sizeof text, "v1 %" PRIu64 " %s %u %s",
                          timestamp, mode, arg, result ? "error" : "ok");
    if (length <= 0 || (size_t)length >= sizeof text)
        return;

    memcpy(addr.sun_path, path, strlen(path) + 1);
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd >= 0) {
        socklen_t addr_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(path) + 1);
        (void)sendto(fd, text, (size_t)length, MSG_DONTWAIT | MSG_NOSIGNAL,
                     (const struct sockaddr *)&addr, addr_len);
        close(fd);
    }
}

void *YandexVqeC_SetASRMode(void *engine, bool asr) {
    int saved = errno;
    void *(*original)(void *, bool) = dlsym(RTLD_NEXT, "YandexVqeC_SetASRMode");
    if (!original)
        abort();  /* A mismatched fixture must never silently replace a real setter. */
    errno = saved;
    void *result = original(engine, asr);
    saved = errno;
    emit_mode("asr", asr, result);
    errno = saved;
    return result;
}

void *YandexVqeC_SetCommunicationMode(void *engine, unsigned int mode) {
    int saved = errno;
    void *(*original)(void *, unsigned int) = dlsym(RTLD_NEXT, "YandexVqeC_SetCommunicationMode");
    if (!original)
        abort();
    errno = saved;
    void *result = original(engine, mode);
    saved = errno;
    emit_mode("communication", mode, result);
    errno = saved;
    return result;
}
