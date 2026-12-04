/*
 * Facts about macOS that the service-plugin box relies on, measured on the
 * machine that runs this program. The macOS workflow compiles it with the
 * system compiler and runs it before the slow Rust build, so a run answers
 * these questions within minutes. It prints one line per fact:
 *
 *   FACT <area> <name>: <result>
 *
 * Nothing here is a test with a verdict; the Rust tests are. Every file it
 * makes lives in a new folder under the temporary folder, removed at the end.
 *
 * Areas: limits (which resource limits are enforced), files (O_SEARCH,
 * O_NOFOLLOW_ANY), sockets (descriptor passing without MSG_CMSG_CLOEXEC,
 * SO_NOSIGPIPE), seatbelt (sandbox_init with a profile text, and what a
 * program inside it can and cannot do), lifetime (a watcher that ends the
 * plugin when the service is killed).
 */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <limits.h>
#include <mach/mach.h>
#include <pwd.h>
#include <sandbox.h>
#include <servers/bootstrap.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/mman.h>
#include <sys/proc.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static char root[PATH_MAX];
static char plugin_dir[PATH_MAX], data_dir[PATH_MAX], home_dir[PATH_MAX];
static char plugin_exe[PATH_MAX];

#define FACT(area, name, ...)                                                  \
    do {                                                                       \
        printf("FACT %s %s: ", area, name);                                    \
        printf(__VA_ARGS__);                                                   \
        printf("\n");                                                          \
        fflush(stdout);                                                        \
    } while (0)

static const char *err(int e) {
    static char bufs[4][64];
    static int next;
    if (e == 0) return "ok";
    char *buf = bufs[next++ % 4];
    snprintf(buf, sizeof bufs[0], "errno %d %s", e, strerror(e));
    return buf;
}

static int open_fd_count(void) {
    static struct proc_fdinfo fds[1 << 17];
    int n = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, fds, sizeof fds);
    return n <= 0 ? -1 : n / (int)sizeof(struct proc_fdinfo);
}

/* ---------------------------------------------------------------- limits */

static int cur_only;

static void limit_case(const char *name, int resource, rlim_t value, int try_memory, int try_files) {
    pid_t pid = fork();
    if (pid == 0) {
        struct rlimit r = {value, value};
        if (cur_only) {
            getrlimit(resource, &r);
            r.rlim_cur = value;
            printf("FACT limits %s (soft limit only, hard stays %llu)\n", name, (unsigned long long)r.rlim_max);
        }
        int rc = setrlimit(resource, &r);
        int e = rc == 0 ? 0 : errno;
        struct rlimit back;
        getrlimit(resource, &back);
        printf("FACT limits %s set %llu: %s, reads back %llu\n", name,
               (unsigned long long)value, err(e), (unsigned long long)back.rlim_cur);
        if (try_memory) {
            size_t big = (size_t)512 << 20;
            char *p = malloc(big);
            if (!p) {
                printf("FACT limits %s malloc 512 MiB: NULL (%s)\n", name, err(errno));
            } else {
                memset(p, 1, big);
                printf("FACT limits %s malloc 512 MiB: granted and touched (not enforced)\n", name);
            }
            void *m = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
            printf("FACT limits %s mmap 512 MiB: %s\n", name,
                   m == MAP_FAILED ? err(errno) : "granted (not enforced)");
        }
        if (try_files) {
            int n = 0;
            while (n < 4096 && open("/dev/null", O_RDONLY) >= 0) n++;
            printf("FACT limits %s opened /dev/null %d more times, then %s\n", name, n, err(errno));
        }
        fflush(stdout);
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (WIFSIGNALED(st)) FACT("limits", name, "child killed by signal %d", WTERMSIG(st));
}

static void limits(void) {
    limit_case("RLIMIT_DATA", RLIMIT_DATA, (rlim_t)256 << 20, 1, 0);
    limit_case("RLIMIT_AS", RLIMIT_AS, (rlim_t)256 << 20, 1, 0);
    limit_case("RLIMIT_RSS", RLIMIT_RSS, (rlim_t)256 << 20, 1, 0);
    limit_case("RLIMIT_NOFILE", RLIMIT_NOFILE, 256, 0, 1);
    limit_case("RLIMIT_CORE", RLIMIT_CORE, 0, 0, 0);
    cur_only = 1;
    limit_case("RLIMIT_DATA", RLIMIT_DATA, (rlim_t)256 << 20, 1, 0);
    limit_case("RLIMIT_AS", RLIMIT_AS, (rlim_t)256 << 20, 1, 0);
    cur_only = 0;
    struct rusage_info_v2 ri;
    int rc = proc_pid_rusage(getpid(), RUSAGE_INFO_V2, (rusage_info_t *)&ri);
    FACT("limits", "proc_pid_rusage self footprint", "%s, %llu bytes", err(rc == 0 ? 0 : errno),
         (unsigned long long)ri.ri_phys_footprint);
}

/* ----------------------------------------------------------------- files */

static void files(void) {
    char a[PATH_MAX], b[PATH_MAX], f[PATH_MAX], link[PATH_MAX];
    snprintf(a, sizeof a, "%s/searchonly", root);
    snprintf(b, sizeof b, "%s/searchonly/inner", root);
    snprintf(f, sizeof f, "%s/searchonly/inner/file", root);
    mkdir(a, 0700);
    mkdir(b, 0700);
    int fd = open(f, O_WRONLY | O_CREAT, 0600);
    write(fd, "x", 1);
    close(fd);
    chmod(a, 0100); /* search only: no read */
    int d = open(a, O_RDONLY | O_DIRECTORY);
    FACT("files", "O_RDONLY|O_DIRECTORY on a search-only folder", "%s", d >= 0 ? "opened" : err(errno));
    if (d >= 0) close(d);
    d = open(a, O_SEARCH | O_CLOEXEC);
    FACT("files", "O_SEARCH on a search-only folder", "%s", d >= 0 ? "opened" : err(errno));
    if (d >= 0) {
        int d2 = openat(d, "inner", O_SEARCH | O_NOFOLLOW | O_CLOEXEC);
        FACT("files", "openat(O_SEARCH|O_NOFOLLOW) below it", "%s", d2 >= 0 ? "opened" : err(errno));
        if (d2 >= 0) {
            int f2 = openat(d2, "file", O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
            FACT("files", "openat(file) through O_SEARCH folders", "%s", f2 >= 0 ? "opened" : err(errno));
            if (f2 >= 0) close(f2);
            close(d2);
        }
        int bad = openat(d, "inner", O_RDONLY | O_DIRECTORY);
        FACT("files", "readdir-capable open of the folder below", "%s", bad >= 0 ? "opened" : err(errno));
        if (bad >= 0) close(bad);
        close(d);
    }
    chmod(a, 0700);
    /* O_NOFOLLOW_ANY: a link in the middle of a path. */
    snprintf(link, sizeof link, "%s/linkdir", root);
    symlink(a, link);
    char via[PATH_MAX];
    snprintf(via, sizeof via, "%s/linkdir/inner/file", root);
    int g = open(via, O_RDONLY | O_NOFOLLOW_ANY | O_CLOEXEC);
    FACT("files", "O_NOFOLLOW_ANY through a link in the middle", "%s", g >= 0 ? "opened (not refused)" : err(errno));
    if (g >= 0) close(g);
    g = open(f, O_RDONLY | O_NOFOLLOW_ANY | O_CLOEXEC);
    FACT("files", "O_NOFOLLOW_ANY on a path without links", "%s", g >= 0 ? "opened" : err(errno));
    if (g >= 0) close(g);
    char real[PATH_MAX];
    FACT("files", "realpath of the temporary folder", "%s -> %s", getenv("TMPDIR") ? getenv("TMPDIR") : "(none)",
         realpath(getenv("TMPDIR") ? getenv("TMPDIR") : "/tmp", real) ? real : err(errno));
    g = open("/tmp", O_RDONLY | O_NOFOLLOW_ANY | O_DIRECTORY);
    FACT("files", "O_NOFOLLOW_ANY on /tmp", "%s", g >= 0 ? "opened" : err(errno));
    if (g >= 0) close(g);
}

/* ------------------------------------------- many copies in one message */

/* Sends one byte with `n` copies of `fd` in one SCM_RIGHTS message;
 * returns 0 or errno. */
static int send_copies(int s, int fd, int n) {
    size_t clen = CMSG_SPACE((size_t)n * sizeof(int));
    char *cbuf = calloc(1, clen);
    if (!cbuf) return ENOMEM;
    char byte = 'x';
    struct iovec iov = {&byte, 1};
    struct msghdr m = {0};
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = cbuf;
    m.msg_controllen = (socklen_t)clen;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = (socklen_t)CMSG_LEN((size_t)n * sizeof(int));
    for (int i = 0; i < n; i++) memcpy(CMSG_DATA(c) + (size_t)i * sizeof(int), &fd, sizeof(int));
    int e = sendmsg(s, &m, 0) == 1 ? 0 : errno;
    free(cbuf);
    return e;
}

/* Receives one message with `room` bytes of control space; reports what
 * the process holds before and after, then closes what it was shown. */
static void receive_with_room(int s, size_t room, const char *what, int n) {
    char *cbuf = room ? calloc(1, room) : NULL;
    char byte;
    struct iovec iov = {&byte, 1};
    struct msghdr m = {0};
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = cbuf;
    m.msg_controllen = (socklen_t)room;
    int before = open_fd_count();
    ssize_t got = recvmsg(s, &m, 0);
    int e = errno;
    int shown = 0;
    if (got >= 0 && room) {
        for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c)) {
            if (c->cmsg_type != SCM_RIGHTS) continue;
            size_t k = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            size_t fit = ((char *)cbuf + m.msg_controllen - (char *)CMSG_DATA(c)) / sizeof(int);
            if (k > fit) k = fit;
            for (size_t i = 0; i < k; i++) {
                int fd;
                memcpy(&fd, CMSG_DATA(c) + i * sizeof(int), sizeof fd);
                close(fd);
                shown++;
            }
        }
    }
    int after = open_fd_count();
    printf("FACT many %d copies, room %s (%zu bytes): recv %s, shown %d, MSG_CTRUNC %s, open descriptors %d -> %d after closing the shown ones\n",
           n, what, room, got >= 0 ? "ok" : err(e), shown, (m.msg_flags & MSG_CTRUNC) ? "set" : "not set", before, after);
    fflush(stdout);
    free(cbuf);
}

static void many_at_limit(void);

static void many(void) {
    struct rlimit r;
    getrlimit(RLIMIT_NOFILE, &r);
    FACT("many", "open-file limit", "soft %llu, hard %llu", (unsigned long long)r.rlim_cur, (unsigned long long)r.rlim_max);
    many_at_limit();
    rlim_t want = r.rlim_max < 65536 ? r.rlim_max : 65536;
    struct rlimit raised = {want, r.rlim_max};
    int e = setrlimit(RLIMIT_NOFILE, &raised) == 0 ? 0 : errno;
    getrlimit(RLIMIT_NOFILE, &r);
    FACT("many", "open-file limit raised", "%s, soft now %llu", err(e), (unsigned long long)r.rlim_cur);
    many_at_limit();
}

static void many_at_limit(void) {
    int nul = open("/dev/null", O_RDONLY | O_CLOEXEC);
    /* The largest count sendmsg accepts, by doubling then halving. */
    int good = 0, bad = 0;
    for (int n = 1; n <= (1 << 20); n *= 2) {
        int sv[2];
        socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
        int e = send_copies(sv[0], nul, n);
        close(sv[0]);
        close(sv[1]);
        if (e == 0) {
            good = n;
        } else {
            bad = n;
            FACT("many", "first refused count", "%d copies: %s", n, err(e));
            break;
        }
    }
    if (bad) {
        while (bad - good > 1) {
            int mid = good + (bad - good) / 2;
            int sv[2];
            socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
            int e = send_copies(sv[0], nul, mid);
            close(sv[0]);
            close(sv[1]);
            if (e == 0) good = mid; else bad = mid;
        }
    }
    FACT("many", "largest count sendmsg accepts in one message", "%d (first refused: %d)", good, bad);
    int counts[] = {16, 1000, good};
    for (int i = 0; i < 3; i++) {
        int n = counts[i];
        if (n > good || n <= 0) continue;
        size_t rooms[] = {CMSG_SPACE(4 * sizeof(int)), 4096, CMSG_SPACE((size_t)n * sizeof(int))};
        const char *names[] = {"for four", "4 KiB", "for all"};
        for (int r = 0; r < 3; r++) {
            int sv[2];
            socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
            int e = send_copies(sv[0], nul, n);
            if (e) {
                FACT("many", "send", "%d copies: %s", n, err(e));
            } else {
                receive_with_room(sv[1], rooms[r], names[r], n);
            }
            close(sv[0]);
            close(sv[1]);
        }
    }
    close(nul);
}

/* --------------------------------------------------------------- sockets */

static int send_fd(int s, int fd) {
    char byte = 'x';
    struct iovec iov = {&byte, 1};
    union {
        struct cmsghdr h;
        char buf[CMSG_SPACE(sizeof(int))];
    } u;
    memset(&u, 0, sizeof u);
    struct msghdr m = {0};
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = u.buf;
    m.msg_controllen = sizeof u.buf;
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &fd, sizeof(int));
    return sendmsg(s, &m, 0) == 1 ? 0 : errno;
}

static void sockets(void) {
    int sv[2];
    socketpair(AF_UNIX, SOCK_STREAM, 0, sv);
    int nul = open("/dev/null", O_RDONLY | O_CLOEXEC);
    /* 1. A receiver without a control buffer. */
    int e = send_fd(sv[0], nul);
    int before = open_fd_count();
    char byte;
    struct iovec iov = {&byte, 1};
    struct msghdr m = {0};
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    ssize_t n = recvmsg(sv[1], &m, 0);
    int after = open_fd_count();
    FACT("sockets", "recvmsg without a control buffer", "send %s, got %zd byte(s), MSG_CTRUNC %s, open descriptors %d -> %d",
         err(e), n, (m.msg_flags & MSG_CTRUNC) ? "set" : "not set", before, after);
    /* 2. A non-null control pointer of length 0. */
    e = send_fd(sv[0], nul);
    char tiny[1];
    memset(&m, 0, sizeof m);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = tiny;
    m.msg_controllen = 0;
    before = open_fd_count();
    n = recvmsg(sv[1], &m, 0);
    after = open_fd_count();
    FACT("sockets", "recvmsg with a control buffer of length 0", "send %s, got %zd, MSG_CTRUNC %s, open descriptors %d -> %d",
         err(e), n, (m.msg_flags & MSG_CTRUNC) ? "set" : "not set", before, after);
    /* 3. A real buffer: is the received descriptor close-on-exec? */
    e = send_fd(sv[0], nul);
    union {
        struct cmsghdr h;
        char buf[CMSG_SPACE(4 * sizeof(int))];
    } u;
    memset(&m, 0, sizeof m);
    m.msg_iov = &iov;
    m.msg_iovlen = 1;
    m.msg_control = u.buf;
    m.msg_controllen = sizeof u.buf;
    n = recvmsg(sv[1], &m, 0);
    struct cmsghdr *c = CMSG_FIRSTHDR(&m);
    if (c && c->cmsg_type == SCM_RIGHTS) {
        int got;
        memcpy(&got, CMSG_DATA(c), sizeof got);
        int fl = fcntl(got, F_GETFD);
        FACT("sockets", "received descriptor", "FD_CLOEXEC %s", (fl & FD_CLOEXEC) ? "set" : "not set");
        close(got);
    } else {
        FACT("sockets", "received descriptor", "none (%s)", err(errno));
    }
    /* 3b. Eight descriptors, room for four: are the rest installed? */
    {
        int eight[8];
        for (int i = 0; i < 8; i++) eight[i] = nul;
        union {
            struct cmsghdr h;
            char buf[CMSG_SPACE(8 * sizeof(int))];
        } su;
        memset(&su, 0, sizeof su);
        char x = 'x';
        struct iovec siov = {&x, 1};
        struct msghdr sm = {0};
        sm.msg_iov = &siov;
        sm.msg_iovlen = 1;
        sm.msg_control = su.buf;
        sm.msg_controllen = sizeof su.buf;
        struct cmsghdr *sc = CMSG_FIRSTHDR(&sm);
        sc->cmsg_level = SOL_SOCKET;
        sc->cmsg_type = SCM_RIGHTS;
        sc->cmsg_len = CMSG_LEN(8 * sizeof(int));
        memcpy(CMSG_DATA(sc), eight, sizeof eight);
        ssize_t sent = sendmsg(sv[0], &sm, 0);
        int se = errno;
        before = open_fd_count();
        memset(&m, 0, sizeof m);
        m.msg_iov = &iov;
        m.msg_iovlen = 1;
        m.msg_control = u.buf;
        m.msg_controllen = sizeof u.buf; /* room for four */
        n = recvmsg(sv[1], &m, 0);
        int got_fds = 0;
        for (c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c))
            if (c->cmsg_type == SCM_RIGHTS) got_fds += (int)((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
        after = open_fd_count();
        FACT("sockets", "eight descriptors into room for four", "send %s, got %zd, %d descriptors in the message, MSG_CTRUNC %s, open descriptors %d -> %d",
             sent == 1 ? "ok" : err(se), n, got_fds, (m.msg_flags & MSG_CTRUNC) ? "set" : "not set", before, after);
    }
    /* 4. SO_NOSIGPIPE on a socket whose peer is gone. */
    pid_t pid = fork();
    if (pid == 0) {
        int one = 1;
        int s2[2];
        socketpair(AF_UNIX, SOCK_STREAM, 0, s2);
        int rc = setsockopt(s2[0], SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
        close(s2[1]);
        signal(SIGPIPE, SIG_DFL);
        ssize_t w = write(s2[0], "x", 1);
        int we = errno;
        e = send_fd(s2[0], 0);
        printf("FACT sockets SO_NOSIGPIPE: setsockopt %s; write to a closed peer: %s; sendmsg: %s\n",
               err(rc == 0 ? 0 : errno), w < 0 ? err(we) : "wrote", err(e));
        fflush(stdout);
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    FACT("sockets", "SO_NOSIGPIPE child", "%s", WIFSIGNALED(st) ? "killed by a signal (SIGPIPE delivered)" : "lived (no SIGPIPE)");
    close(sv[0]);
    close(sv[1]);
    close(nul);
}

/* -------------------------------------------------------------- seatbelt */

/* The profile of the box, with the plugin's folders filled in. */
static const char *extra_rules = "";

static void profile(char *out, size_t len, int with_cryptexes) {
    const char *cryptex = with_cryptexes
                              ? "(subpath \"/System/Volumes/Preboot/Cryptexes/OS\") (subpath \"/System/Cryptexes/OS\")"
                              : "";
    snprintf(out, len,
             "(version 1)\n"
             "(deny default)\n"
             "(allow file-read-metadata)\n"
             "(allow file-read-data (literal \"/\"))\n"
             "(allow file-read* (subpath \"/usr/lib\") (subpath \"/System/Library\") %s"
             " (literal \"/dev/null\") (literal \"/dev/urandom\") (literal \"/dev/random\")"
             " (literal \"/private/etc/localtime\") (subpath \"/private/var/db/timezone\")"
             " (subpath \"/usr/share/zoneinfo\"))\n"
             "(allow file-map-executable (subpath \"/usr/lib\") (subpath \"/System/Library\") %s (subpath \"%s\"))\n"
             "(allow file-read* (subpath \"%s\"))\n"
             "(allow process-exec (subpath \"%s\"))\n"
             "(allow file-read* file-write* (subpath \"%s\"))\n"
             "(allow file-write-data (literal \"/dev/null\"))\n"
             "(allow signal (target self))\n"
             "(allow process-info* (target self))\n"
             "(allow sysctl-read)\n%s",
             cryptex, cryptex, plugin_dir, plugin_dir, plugin_dir, data_dir, extra_rules);
}

static void copy_file(const char *from, const char *to) {
    int in = open(from, O_RDONLY);
    int out = open(to, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    char buf[65536];
    ssize_t n;
    while (in >= 0 && out >= 0 && (n = read(in, buf, sizeof buf)) > 0) write(out, buf, (size_t)n);
    if (in >= 0) close(in);
    if (out >= 0) close(out);
    chmod(to, 0755);
}

static void inside(const char *variant) {
    char p[PATH_MAX];
#define IN(name, ...) printf("FACT seatbelt-%s %s: ", variant, name), printf(__VA_ARGS__), printf("\n"), fflush(stdout)
    snprintf(p, sizeof p, "%s/secret.txt", home_dir);
    int fd = open(p, O_RDONLY);
    IN("read outside the grants", "%s", fd >= 0 ? "READ (escape)" : err(errno));
    snprintf(p, sizeof p, "%s/own.txt", data_dir);
    fd = open(p, O_RDONLY);
    IN("read in the data folder", "%s", fd >= 0 ? "read" : err(errno));
    snprintf(p, sizeof p, "%s/planted.txt", home_dir);
    fd = open(p, O_WRONLY | O_CREAT, 0600);
    IN("write outside the grants", "%s", fd >= 0 ? "WROTE (escape)" : err(errno));
    snprintf(p, sizeof p, "%s/new.txt", data_dir);
    fd = open(p, O_WRONLY | O_CREAT, 0600);
    IN("write in the data folder", "%s", fd >= 0 ? "wrote" : err(errno));
    DIR *dir = opendir(home_dir);
    IN("list the home folder", "%s", dir ? "LISTED (escape)" : err(errno));
    fd = open("/etc/passwd", O_RDONLY);
    IN("read /etc/passwd", "%s", fd >= 0 ? "read" : err(errno));
    struct stat st;
    snprintf(p, sizeof p, "%s/secret.txt", home_dir);
    IN("stat outside the grants", "%s", stat(p, &st) == 0 ? "stat works (metadata is readable)" : err(errno));
    fd = open("/dev/null", O_WRONLY);
    IN("write /dev/null", "%s", fd >= 0 ? "ok" : err(errno));
    fd = open("/private/etc/localtime", O_RDONLY);
    IN("read /etc/localtime", "%s", fd >= 0 ? "ok" : err(errno));
    time_t now = time(NULL);
    struct tm tm;
    localtime_r(&now, &tm);
    IN("local time zone", "%s", tm.tm_zone ? tm.tm_zone : "(none)");
    int ncpu = 0;
    size_t sz = sizeof ncpu;
    IN("sysctl hw.ncpu", "%s %d", sysctlbyname("hw.ncpu", &ncpu, &sz, NULL, 0) == 0 ? "ok" : err(errno), ncpu);

    int s = socket(AF_INET, SOCK_STREAM, 0);
    IN("socket(AF_INET)", "%s", s >= 0 ? "created" : err(errno));
    if (s >= 0) {
        struct sockaddr_in a = {0};
        a.sin_len = sizeof a;
        a.sin_family = AF_INET;
        a.sin_port = htons(1);
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        IN("connect 127.0.0.1:1", "%s", connect(s, (struct sockaddr *)&a, sizeof a) == 0 ? "CONNECTED" : err(errno));
        close(s);
    }
    s = socket(AF_UNIX, SOCK_STREAM, 0);
    IN("socket(AF_UNIX)", "%s", s >= 0 ? "created" : err(errno));
    if (s >= 0) {
        struct sockaddr_un a = {0};
        a.sun_family = AF_UNIX;
        strcpy(a.sun_path, "/var/run/syslog");
        IN("connect /var/run/syslog", "%s", connect(s, (struct sockaddr *)&a, sizeof a) == 0 ? "CONNECTED" : err(errno));
        close(s);
    }
    int sv[2];
    IN("socketpair", "%s", socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 ? "created" : err(errno));

    IN("signal parent 0", "%s", kill(getppid(), 0) == 0 ? "allowed" : err(errno));
    IN("signal parent SIGCONT", "%s", kill(getppid(), SIGCONT) == 0 ? "SENT (escape)" : err(errno));
    IN("signal self 0", "%s", kill(getpid(), 0) == 0 ? "allowed" : err(errno));
    IN("signal launchd 0", "%s", kill(1, 0) == 0 ? "allowed" : err(errno));
    struct proc_bsdinfo bi;
    int r = proc_pidinfo(getppid(), PROC_PIDTBSDINFO, 0, &bi, sizeof bi);
    IN("process facts of the parent", "%s", r > 0 ? "READ" : err(errno));
    r = proc_pidinfo(getpid(), PROC_PIDTBSDINFO, 0, &bi, sizeof bi);
    IN("process facts of itself", "%s", r > 0 ? "read" : err(errno));
    int mib[3] = {CTL_KERN, KERN_PROCARGS2, getppid()};
    static char args[65536];
    size_t alen = sizeof args;
    r = sysctl(mib, 3, args, &alen, NULL, 0);
    IN("command line and environment of the parent (KERN_PROCARGS2)", "%s", r == 0 ? "READ" : err(errno));
    struct proc_vnodepathinfo vpi;
    r = proc_pidinfo(getppid(), PROC_PIDVNODEPATHINFO, 0, &vpi, sizeof vpi);
    IN("current folder of the parent", "%s", r > 0 ? "READ" : err(errno));
    s = socket(AF_INET, SOCK_STREAM, 0);
    if (s >= 0) {
        struct sockaddr_in a = {0};
        a.sin_len = sizeof a;
        a.sin_family = AF_INET;
        a.sin_port = 0;
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        IN("bind 127.0.0.1:0", "%s", bind(s, (struct sockaddr *)&a, sizeof a) == 0 ? "BOUND" : err(errno));
        IN("listen", "%s", listen(s, 1) == 0 ? "LISTENING" : err(errno));
        close(s);
    }
    s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s >= 0) {
        struct sockaddr_in a = {0};
        a.sin_len = sizeof a;
        a.sin_family = AF_INET;
        a.sin_port = htons(53);
        a.sin_addr.s_addr = htonl(0x01010101);
        IN("udp sendto 1.1.1.1:53", "%s", sendto(s, "x", 1, 0, (struct sockaddr *)&a, sizeof a) == 1 ? "SENT" : err(errno));
        close(s);
    }
    int pids[4096];
    r = proc_listallpids(pids, sizeof pids);
    IN("list every process", "%d (%s)", r, r > 0 ? "listed" : err(errno));
    mach_port_t t = MACH_PORT_NULL;
    kern_return_t kr = task_for_pid(mach_task_self(), getppid(), &t);
    IN("task_for_pid(parent)", "kern_return %d", kr);
    struct passwd *pw = getpwuid(getuid());
    IN("getpwuid", "%s", pw ? pw->pw_name : "NULL");
    mach_port_t port = MACH_PORT_NULL;
    kr = bootstrap_look_up(bootstrap_port, "com.apple.pasteboard.1", &port);
    IN("mach lookup of the pasteboard", "kern_return %d", kr);
    kr = bootstrap_look_up(bootstrap_port, "com.apple.SecurityServer", &port);
    IN("mach lookup of the keychain server", "kern_return %d", kr);
    int shm = shm_open("/plugin-box-facts", O_CREAT | O_RDWR, 0600);
    IN("shm_open", "%s", shm >= 0 ? "CREATED" : err(errno));
    if (shm >= 0) shm_unlink("/plugin-box-facts");

    pid_t sp;
    char *sargv[] = {"true", NULL};
    r = posix_spawn(&sp, "/usr/bin/true", NULL, NULL, sargv, environ);
    IN("posix_spawn /usr/bin/true", "%s", r == 0 ? "SPAWNED" : err(r));
    pid_t f = fork();
    if (f == 0) _exit(0);
    IN("fork", "%s", f > 0 ? "FORKED" : err(errno));
    if (f > 0) waitpid(f, NULL, 0);
#undef IN
}

/* One exec per sandboxed process: a successful exec replaces it. */
static void inside_exec(const char *variant, const char *what) {
    char p[PATH_MAX];
    if (strcmp(what, "exec-data") == 0) {
        snprintf(p, sizeof p, "%s/copy", data_dir);
    } else if (strcmp(what, "exec-system") == 0) {
        snprintf(p, sizeof p, "/bin/echo");
    } else {
        snprintf(p, sizeof p, "%s", plugin_exe);
    }
    char *eargv[] = {"exec", "executed", NULL};
    execve(p, eargv, environ);
    printf("FACT seatbelt-%s %s (%s): %s\n", variant, what, p, err(errno));
    fflush(stdout);
}

static void seatbelt_variant(const char *variant, const char *step, int with_cryptexes, int use_cli) {
    char prof[8192];
    profile(prof, sizeof prof, with_cryptexes);
    if (strncmp(variant, "control", 7) == 0) snprintf(prof, sizeof prof, "(version 1)\n(allow default)\n");
    pid_t pid = fork();
    if (pid == 0) {
        char *args[] = {"probe", (char *)step, (char *)variant, root, NULL};
        if (use_cli) {
            char *cli[] = {"sandbox-exec", "-p", prof, plugin_exe, (char *)step, (char *)variant, root, NULL};
            execv("/usr/bin/sandbox-exec", cli);
            printf("FACT seatbelt-%s exec /usr/bin/sandbox-exec: %s\n", variant, err(errno));
            _exit(1);
        }
        char *errbuf = NULL;
        int rc = sandbox_init(prof, 0, &errbuf);
        printf("FACT seatbelt-%s sandbox_init(profile text, 0): %s%s%s\n", variant, rc == 0 ? "applied" : "failed",
               errbuf ? ": " : "", errbuf ? errbuf : "");
        fflush(stdout);
        if (errbuf) sandbox_free_error(errbuf);
        if (rc != 0) _exit(1);
        execve(plugin_exe, args, environ);
        printf("FACT seatbelt-%s exec of the plugin under the profile: %s\n", variant, err(errno));
        fflush(stdout);
        _exit(1);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (WIFSIGNALED(st))
        printf("FACT seatbelt %s %s: child killed by signal %d\n", variant, step, WTERMSIG(st));
    else
        printf("FACT seatbelt %s %s: child exited %d\n", variant, step, WEXITSTATUS(st));
    fflush(stdout);
}

/* -------------------------------------------------------------- lifetime */

/* The watcher: forked before the box closes, it waits for the service or
 * the plugin to end; when the service ends first it kills the plugin. */
static void watcher(pid_t service, pid_t plugin) {
    for (int fd = 3; fd < 1024; fd++) close(fd);
    int kq = kqueue();
    struct kevent ch[2];
    EV_SET(&ch[0], service, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0, NULL);
    EV_SET(&ch[1], plugin, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0, NULL);
    struct kevent ev[2];
    int n = kevent(kq, ch, 2, ev, 2, NULL);
    int service_gone = 0;
    for (int i = 0; i < n; i++) {
        if ((pid_t)ev[i].ident == service && (ev[i].flags & EV_ERROR) == 0) service_gone = 1;
        if ((pid_t)ev[i].ident == service && (ev[i].flags & EV_ERROR) && ev[i].data == ESRCH) service_gone = 1;
    }
    if (service_gone && getppid() == plugin) kill(plugin, SIGKILL);
    _exit(0);
}

static void lifetime(void) {
    int pfd[2];
    pipe(pfd);
    pid_t service = fork();
    if (service == 0) {
        pid_t launcher = fork();
        if (launcher == 0) {
            pid_t me = getpid();
            pid_t svc = getppid();
            if (fork() == 0) watcher(svc, me);
            (void)!write(pfd[1], &me, sizeof me);
            close(pfd[1]);
            close(pfd[0]);
            /* The watcher is under test here, not the profile. */
            char *errbuf = NULL;
            sandbox_init("(version 1)\n(allow default)\n(deny signal)\n(allow signal (target self))\n", 0, &errbuf);
            char *args[] = {"probe", "sleep", NULL};
            execve(plugin_exe, args, environ);
            _exit(1);
        }
        pause();
        _exit(0);
    }
    close(pfd[1]);
    pid_t plugin = 0;
    read(pfd[0], &plugin, sizeof plugin);
    close(pfd[0]);
    usleep(300 * 1000);
    int alive_before = kill(plugin, 0) == 0;
    kill(service, SIGKILL);
    waitpid(service, NULL, 0);
    struct timeval t0, t1;
    gettimeofday(&t0, NULL);
    int gone = 0;
    for (int i = 0; i < 300; i++) {
        struct proc_bsdinfo bi;
        int r = proc_pidinfo(plugin, PROC_PIDTBSDINFO, 0, &bi, sizeof bi);
        if (r <= 0 || bi.pbi_status == SZOMB) {
            gone = 1;
            break;
        }
        usleep(10 * 1000);
    }
    gettimeofday(&t1, NULL);
    long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_usec - t0.tv_usec) / 1000;
    FACT("lifetime", "plugin after the service was killed", "alive before %d; %s after %ld ms", alive_before,
         gone ? "gone" : "STILL ALIVE", ms);
    if (!gone) kill(plugin, SIGKILL);
}

/* ------------------------------------------------------------------ main */

int main(int argc, char **argv) {
    if (argc >= 2 && strcmp(argv[1], "executed") == 0) {
        char me[PATH_MAX];
        uint32_t ml = sizeof me;
        extern int _NSGetExecutablePath(char *, uint32_t *);
        if (_NSGetExecutablePath(me, &ml) != 0) me[0] = 0;
        printf("FACT seatbelt exec: EXECUTED %s\n", me);
        return 0;
    }
    if (argc >= 2 && strcmp(argv[1], "sleep") == 0) {
        sleep(60);
        return 0;
    }
    if (argc >= 4 && strncmp(argv[1], "inside", 6) != 0 && strncmp(argv[1], "exec-", 5) == 0) {
        snprintf(root, sizeof root, "%s", argv[3]);
        snprintf(plugin_dir, sizeof plugin_dir, "%s/plugin", root);
        snprintf(data_dir, sizeof data_dir, "%s/data", root);
        snprintf(plugin_exe, sizeof plugin_exe, "%s/probe", plugin_dir);
        inside_exec(argv[2], argv[1]);
        return 0;
    }
    if (argc >= 4 && strcmp(argv[1], "inside") == 0) {
        snprintf(root, sizeof root, "%s", argv[3]);
        snprintf(plugin_dir, sizeof plugin_dir, "%s/plugin", root);
        snprintf(data_dir, sizeof data_dir, "%s/data", root);
        snprintf(home_dir, sizeof home_dir, "%s/home", root);
        snprintf(plugin_exe, sizeof plugin_exe, "%s/probe", plugin_dir);
        inside(argv[2]);
        return 0;
    }
    char ver[256] = "";
    size_t vl = sizeof ver;
    sysctlbyname("kern.osproductversion", ver, &vl, NULL, 0);
    char kern[256] = "";
    size_t kl = sizeof kern;
    sysctlbyname("kern.version", kern, &kl, NULL, 0);
    FACT("system", "macOS", "%s; %s", ver, kern);

    char tmpl[PATH_MAX];
    snprintf(tmpl, sizeof tmpl, "%s/plugin-box-facts-XXXXXX", getenv("TMPDIR") ? getenv("TMPDIR") : "/tmp");
    if (!mkdtemp(tmpl) || !realpath(tmpl, root)) {
        perror("mkdtemp");
        return 1;
    }
    snprintf(plugin_dir, sizeof plugin_dir, "%s/plugin", root);
    snprintf(data_dir, sizeof data_dir, "%s/data", root);
    snprintf(home_dir, sizeof home_dir, "%s/home", root);
    snprintf(plugin_exe, sizeof plugin_exe, "%s/probe", plugin_dir);
    mkdir(plugin_dir, 0700);
    mkdir(data_dir, 0700);
    mkdir(home_dir, 0700);
    char p[PATH_MAX];
    snprintf(p, sizeof p, "%s/secret.txt", home_dir);
    int fd = open(p, O_WRONLY | O_CREAT, 0600);
    write(fd, "top secret", 10);
    close(fd);
    snprintf(p, sizeof p, "%s/own.txt", data_dir);
    fd = open(p, O_WRONLY | O_CREAT, 0600);
    write(fd, "mine", 4);
    close(fd);
    char self[PATH_MAX];
    uint32_t sl = sizeof self;
    extern int _NSGetExecutablePath(char *, uint32_t *);
    _NSGetExecutablePath(self, &sl);
    copy_file(self, plugin_exe);
    snprintf(p, sizeof p, "%s/copy", data_dir);
    copy_file(self, p);

    limits();
    files();
    sockets();
    many();
    seatbelt_variant("control-allow-default", "inside", 1, 0);
    extra_rules = "(allow mach-lookup)\n";
    seatbelt_variant("full+mach", "inside", 1, 0);
    extra_rules = "(allow mach-lookup)\n(allow ipc-posix-shm*)\n";
    seatbelt_variant("full+mach+shm", "inside", 1, 0);
    extra_rules = "(allow file-read*)\n";
    seatbelt_variant("full+read-all", "inside", 1, 0);
    extra_rules = "(allow file-read*)\n(allow mach-lookup)\n(allow ipc-posix-shm*)\n(allow file-map-executable)\n";
    seatbelt_variant("full+read+mach+shm+map", "inside", 1, 0);
    extra_rules = "(deny process-info*)\n(allow process-info* (target self))\n";
    seatbelt_variant("full+deny-process-info", "inside", 1, 0);
    extra_rules = "(deny process-info-listpids)\n(deny process-info-pidinfo)\n(allow process-info-pidinfo (target self))\n(deny sysctl-read (sysctl-name-prefix \"kern.procargs\"))\n";
    seatbelt_variant("full+deny-pidinfo-listpids", "inside", 1, 0);
    extra_rules = "";
    seatbelt_variant("full", "inside", 1, 0);
    seatbelt_variant("full", "exec-data", 1, 0);
    seatbelt_variant("full", "exec-system", 1, 0);
    seatbelt_variant("full", "exec-own", 1, 0);
    seatbelt_variant("no-cryptex-paths", "inside", 0, 0);
    seatbelt_variant("cli", "inside", 1, 1);
    lifetime();

    char cmd[PATH_MAX + 32];
    snprintf(cmd, sizeof cmd, "chmod -R u+rwx '%s'; rm -rf '%s'", root, root);
    system(cmd);
    return 0;
}
