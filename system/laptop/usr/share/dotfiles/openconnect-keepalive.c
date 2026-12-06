// Managed by dotfiles (system/laptop/usr/share/dotfiles/openconnect-keepalive.c).
// Compiled to /usr/lib/dotfiles/libopenconnect-keepalive.so by run_after_80-system-files
// and preloaded exclusively by /usr/bin/openconnect.
//
// OpenConnect does not enable SO_KEEPALIVE or TCP_USER_TIMEOUT on its outer TLS
// control socket (`ssl_fd`). While UDP ESP (:4500) carries 100% of data traffic,
// zero packets cross TCP :443, causing 300s home/CGNAT conntrack tables to drop
// the idle TCP mapping and Ivanti gateways to tear down the session at ~5 minutes.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>

typedef int (*connect_fn)(int, const struct sockaddr *, socklen_t);
static connect_fn real_connect = NULL;

static void resolve_real_connect(void) {
    if (real_connect == NULL) {
        void *sym = dlsym(RTLD_NEXT, "connect");
        memcpy(&real_connect, &sym, sizeof(real_connect));
    }
}

static void strip_self_from_ld_preload(void) {
    Dl_info info;
    const char *self_path = "/usr/lib/dotfiles/libopenconnect-keepalive.so";
    if (dladdr((const void *)&strip_self_from_ld_preload, &info) != 0 &&
        info.dli_fname != NULL && info.dli_fname[0] != '\0') {
        self_path = info.dli_fname;
    }
    const char *preload = getenv("LD_PRELOAD");
    if (preload == NULL || preload[0] == '\0') {
        return;
    }
    if (strcmp(preload, self_path) == 0) {
        unsetenv("LD_PRELOAD");
        return;
    }
    size_t self_len = strlen(self_path);
    char *copy = strdup(preload);
    if (copy == NULL) {
        return;
    }
    char *out = malloc(strlen(preload) + 1);
    if (out == NULL) {
        free(copy);
        return;
    }
    out[0] = '\0';
    char *saveptr = NULL;
    for (char *tok = strtok_r(copy, ": ", &saveptr); tok != NULL;
         tok = strtok_r(NULL, ": ", &saveptr)) {
        if (strlen(tok) == self_len && strcmp(tok, self_path) == 0) {
            continue;
        }
        if (out[0] != '\0') {
            strcat(out, ":");
        }
        strcat(out, tok);
    }
    if (out[0] == '\0') {
        unsetenv("LD_PRELOAD");
    } else {
        setenv("LD_PRELOAD", out, 1);
    }
    free(out);
    free(copy);
}

__attribute__((constructor)) static void init_openconnect_keepalive(void) {
    resolve_real_connect();
    strip_self_from_ld_preload();
}

__attribute__((visibility("default"))) int connect(
    int sockfd, const struct sockaddr *addr, socklen_t addrlen) {
    int saved_errno = errno;
    resolve_real_connect();
    if (addr != NULL &&
        (addr->sa_family == AF_INET || addr->sa_family == AF_INET6)) {
        int sock_type = 0;
        socklen_t optlen = sizeof(sock_type);
        if (getsockopt(sockfd, SOL_SOCKET, SO_TYPE, &sock_type, &optlen) == 0 &&
            sock_type == SOCK_STREAM) {
            int one = 1;
            int idle = 25;
            int intvl = 10;
            int cnt = 3;
            int user_timeout_ms = 30000;
            (void)setsockopt(sockfd, SOL_SOCKET, SO_KEEPALIVE, &one, sizeof(one));
            (void)setsockopt(sockfd, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle));
            (void)setsockopt(sockfd, IPPROTO_TCP, TCP_KEEPINTVL, &intvl, sizeof(intvl));
            (void)setsockopt(sockfd, IPPROTO_TCP, TCP_KEEPCNT, &cnt, sizeof(cnt));
            (void)setsockopt(sockfd, IPPROTO_TCP, TCP_USER_TIMEOUT, &user_timeout_ms,
                             sizeof(user_timeout_ms));
        }
    }
    errno = saved_errno;
    return real_connect(sockfd, addr, addrlen);
}
