/* Run over the existing SSH connection. Outputs only mode events to stdout. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t stopped;

static void stop(int unused) {
    (void)unused;
    stopped = 1;
}

static int64_t milliseconds(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return -1;
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

int main(int argc, char **argv) {
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    char *end = NULL;
    long seconds = argc == 3 ? strtol(argv[2], &end, 10) : 0;
    if (argc != 3 || argv[1][0] != '/' || strlen(argv[1]) >= sizeof address.sun_path ||
        seconds < 1 || seconds > 180 || !end || *end) {
        fprintf(stderr, "Usage: vqe-mode-watch /absolute/private/path.sock SECONDS (1..180)\n");
        return 2;
    }
    memcpy(address.sun_path, argv[1], strlen(argv[1]) + 1);
    umask(0077);
    struct sigaction action = { .sa_handler = stop };
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGINT, &action, NULL) != 0 || sigaction(SIGTERM, &action, NULL) != 0 ||
        sigaction(SIGPIPE, &action, NULL) != 0)
        return 1;
    int64_t start = milliseconds();
    if (start < 0)
        return 1;
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return 1;
    socklen_t size = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(argv[1]) + 1);
    if (bind(fd, (const struct sockaddr *)&address, size) != 0) {
        perror("bind");
        close(fd);
        return 1;
    }

    int result = 0;
    struct pollfd input = { .fd = fd, .events = POLLIN };
    while (!stopped) {
        int64_t now = milliseconds();
        if (now < 0) {
            result = 1;
            break;
        }
        int64_t remaining = start + seconds * 1000 - now;
        if (remaining <= 0)
            break;
        int ready = poll(&input, 1, (int)remaining);
        if (ready == 0)
            break;
        if (ready < 0 || !(input.revents & POLLIN)) {
            if (ready < 0 && errno == EINTR)
                continue;
            result = 1;
            break;
        }
        char line[128];
        ssize_t count = recv(fd, line, sizeof line - 1, MSG_DONTWAIT | MSG_TRUNC);
        if (count <= 0 || (size_t)count >= sizeof line)
            continue;
        line[count] = '\0';
        unsigned long long stamp;
        unsigned int argument;
        char mode[16], status[8], extra;
        if (sscanf(line, "v1 %llu %15s %u %7s %c", &stamp, mode, &argument, status, &extra) != 4)
            continue;
        if ((strcmp(mode, "asr") && strcmp(mode, "communication")) ||
            (strcmp(status, "ok") && strcmp(status, "error")))
            continue;
        if (printf("v1 %llu %s %u %s\n", stamp, mode, argument, status) < 0 || fflush(stdout) != 0) {
            result = 1;
            break;
        }
    }

    close(fd);
    unlink(address.sun_path);
    return result;
}
