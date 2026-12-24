#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include <ft2build.h>
#include FT_FREETYPE_H
#include FT_ADVANCES_H

void br_harden_process(void) {
    umask(0077);
    if (!getenv("BREV_AUDIT_PROC")) {
        prctl(PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    struct rlimit rl = { .rlim_cur = 0, .rlim_max = 0 };
    setrlimit(RLIMIT_CORE, &rl);
}

int br_check_runtime_dir(const char *path) {
    struct stat st;
    if (lstat(path, &st) < 0) return 0;
    return S_ISDIR(st.st_mode) && st.st_uid == geteuid() && (st.st_mode & 0077) == 0;
}

int br_acquire_lock(const char *path) {
    int fd = open(path, O_CREAT | O_RDWR | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return -1;
    if (flock(fd, LOCK_EX | LOCK_NB) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int make_un_addr(const char *path, struct sockaddr_un *addr) {
    size_t n = strlen(path);
    if (n >= sizeof(addr->sun_path)) return -1;
    memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    memcpy(addr->sun_path, path, n + 1);
    return 0;
}

int br_wayland_connect(const char *path) {
    struct sockaddr_un addr;
    if (make_un_addr(path, &addr) < 0) return -1;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

/* Synchronous request/status-byte AF_UNIX SOCK_SEQPACKET control socket (`brev toggle` / `brev exec`). */
int br_ipc_listen(const char *path) {
    struct sockaddr_un addr;
    if (make_un_addr(path, &addr) < 0) return -1;
    unlink(path);
    int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return -1;
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0 || listen(fd, 16) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

int br_ipc_accept_req(int listen_fd, uint8_t *out, size_t cap, ssize_t *len_out) {
    int cfd = accept4(listen_fd, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (cfd < 0) return -1;
    ssize_t r;
    do {
        r = recv(cfd, out, cap, 0);
    } while (r < 0 && errno == EINTR);
    if (r <= 0) {
        close(cfd);
        return -1;
    }
    *len_out = r;
    return cfd;
}

void br_ipc_reply_close(int cfd, uint8_t status) {
    if (cfd < 0) return;
    ssize_t w;
    do {
        w = send(cfd, &status, 1, MSG_NOSIGNAL);
    } while (w < 0 && errno == EINTR);
    close(cfd);
}

/* Returns: -1 = no daemon listening, 0 = daemon replied OK (status 0), >0 = daemon replied error status. */
int br_ipc_request(const char *path, const uint8_t *buf, size_t len) {
    struct sockaddr_un addr;
    if (make_un_addr(path, &addr) < 0) return -1;
    int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        close(fd);
        return -1;
    }
    ssize_t w;
    do {
        w = send(fd, buf, len, MSG_NOSIGNAL);
    } while (w < 0 && errno == EINTR);
    if (w != (ssize_t)len) {
        close(fd);
        return -1;
    }
    uint8_t status = 1;
    struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
    if (poll(&pfd, 1, 2000) > 0) {
        ssize_t r;
        do {
            r = recv(fd, &status, 1, 0);
        } while (r < 0 && errno == EINTR);
        if (r != 1) status = 1;
    }
    close(fd);
    return (int)status;
}

ssize_t br_wl_send(int fd, const void *buf, size_t len, const int *fds, size_t nfds) {
    struct iovec iov = { .iov_base = (void *)buf, .iov_len = len };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;

    char cbuf[CMSG_SPACE(sizeof(int) * 8)];
    if (nfds > 0) {
        if (nfds > 8) return -1;
        memset(cbuf, 0, sizeof(cbuf));
        msg.msg_control = cbuf;
        msg.msg_controllen = CMSG_SPACE(sizeof(int) * nfds);
        struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(sizeof(int) * nfds);
        memcpy(CMSG_DATA(cmsg), fds, sizeof(int) * nfds);
    }
    for (;;) {
        ssize_t r = sendmsg(fd, &msg, MSG_NOSIGNAL);
        if (r >= 0) return r;
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            struct pollfd pfd = { .fd = fd, .events = POLLOUT, .revents = 0 };
            if (poll(&pfd, 1, 1000) > 0) continue;
        }
        return -1;
    }
}

ssize_t br_wl_recv(int fd, void *buf, size_t cap, int *fds_out, size_t max_fds, size_t *nfds_out, int nonblock) {
    *nfds_out = 0;
    struct iovec iov = { .iov_base = buf, .iov_len = cap };
    char cbuf[CMSG_SPACE(sizeof(int) * 16)];
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof(cbuf);

    int flags = MSG_CMSG_CLOEXEC | (nonblock ? MSG_DONTWAIT : 0);
    ssize_t r;
    do {
        r = recvmsg(fd, &msg, flags);
    } while (r < 0 && errno == EINTR);
    if (r < 0) return (errno == EAGAIN || errno == EWOULDBLOCK) ? -2 : -1;

    for (struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg); cmsg != NULL; cmsg = CMSG_NXTHDR(&msg, cmsg)) {
        if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS && cmsg->cmsg_len >= CMSG_LEN(sizeof(int))) {
            size_t count = (cmsg->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            const int *src = (const int *)CMSG_DATA(cmsg);
            for (size_t i = 0; i < count; i++) {
                if (*nfds_out < max_fds) fds_out[(*nfds_out)++] = src[i];
                else close(src[i]);
            }
        }
    }
    return r;
}

int br_memfd_create(const char *name, size_t size) {
    int fd = memfd_create(name, MFD_CLOEXEC);
    if (fd < 0) return -1;
    if (ftruncate(fd, (off_t)size) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

const uint8_t *br_mmap_ro_fd(int fd, size_t len) {
    if (fd < 0 || len == 0) return NULL;
    void *p = mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0);
    return p == MAP_FAILED ? NULL : (const uint8_t *)p;
}

uint8_t *br_mmap_rw_fd(int fd, size_t len) {
    void *p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    return p == MAP_FAILED ? NULL : (uint8_t *)p;
}

void br_munmap(void *ptr, size_t len) {
    if (ptr && len > 0) munmap(ptr, len);
}

void br_close(int fd) {
    if (fd >= 0) close(fd);
}

ssize_t br_write_all(int fd, const uint8_t *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t w = write(fd, buf + off, len - off);
        if (w < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        off += (size_t)w;
    }
    return (ssize_t)off;
}

static uint64_t now_mono_ms64(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)ts.tv_nsec / 1000000ULL;
}

uint32_t br_monotonic_ms(void) {
    return (uint32_t)now_mono_ms64();
}

/* Total monotonic deadline (never extended by a trickling writer). */
ssize_t br_read_pipe_timeout(int fd, uint8_t *buf, size_t cap, int timeout_ms) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl >= 0) fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    uint64_t deadline = now_mono_ms64() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 1);
    size_t total = 0;
    while (total < cap) {
        uint64_t now = now_mono_ms64();
        if (now >= deadline) break;
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, (int)(deadline - now));
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) break;
        ssize_t r = read(fd, buf + total, cap - total);
        if (r > 0) total += (size_t)r;
        else if (r == 0) break;
        else if (errno != EINTR && errno != EAGAIN && errno != EWOULDBLOCK) break;
    }
    return (ssize_t)total;
}

int br_pipe_cloexec(int out_fds[2]) {
    return pipe2(out_fds, O_CLOEXEC);
}

int br_poll_readable(int fd, int timeout_ms) {
    struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
    int r;
    do {
        r = poll(&pfd, 1, timeout_ms);
    } while (r < 0 && errno == EINTR);
    return r;
}

int br_epoll_create(void) {
    return epoll_create1(EPOLL_CLOEXEC);
}

int br_epoll_add(int epfd, int fd, uint64_t tag) {
    struct epoll_event ev = { .events = EPOLLIN, .data = { .u64 = tag } };
    return epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &ev);
}

int br_epoll_del(int epfd, int fd) {
    return epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL);
}

int br_epoll_wait(int epfd, uint64_t *tags_out, int max_ev) {
    struct epoll_event evs[32];
    if (max_ev > 32) max_ev = 32;
    int n;
    do {
        n = epoll_wait(epfd, evs, max_ev, -1);
    } while (n < 0 && errno == EINTR);
    for (int i = 0; i < n; i++) tags_out[i] = evs[i].data.u64;
    return n;
}

int br_inotify_create(void) {
    return inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
}

int br_inotify_watch_cfg(int ifd, const char *path) {
    return inotify_add_watch(
        ifd,
        path,
        IN_CLOSE_WRITE | IN_MOVED_TO | IN_MOVED_FROM | IN_CREATE | IN_DELETE | IN_DELETE_SELF | IN_MOVE_SELF | IN_ATTRIB
    );
}

int br_inotify_watch_dev(int ifd, const char *path) {
    return inotify_add_watch(ifd, path, IN_CREATE | IN_DELETE | IN_ATTRIB);
}

/* Drains inotify events; returns bitmask: bit 0 = relevant .yml/.yaml/rendered event, bit 1 = watch invalidated (IN_IGNORED/SELF). */
int br_inotify_drain_cfg(int ifd) {
    uint8_t buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    int flags = 0;
    ssize_t len;
    while ((len = read(ifd, buf, sizeof(buf))) > 0) {
        ssize_t off = 0;
        while (off + (ssize_t)sizeof(struct inotify_event) <= len) {
            const struct inotify_event *ev = (const struct inotify_event *)(buf + off);
            if (ev->mask & (IN_IGNORED | IN_DELETE_SELF | IN_MOVE_SELF | IN_Q_OVERFLOW)) {
                flags |= 3;
            } else if (ev->len > 0) {
                const char *nm = ev->name;
                size_t nl = strlen(nm);
                if (nm[0] != '.' && (
                    (nl > 4 && strcmp(nm + nl - 4, ".yml") == 0) ||
                    (nl > 5 && strcmp(nm + nl - 5, ".yaml") == 0) ||
                    strcmp(nm, "ptt.db") == 0 ||
                    strcmp(nm, "ptt.db-wal") == 0 ||
                    strstr(nm, "rendered") != NULL ||
                    (ev->mask & IN_ISDIR) != 0
                )) {
                    flags |= 1;
                    if (ev->mask & IN_ISDIR) flags |= 2;
                }
            } else {
                flags |= 1;
            }
            off += (ssize_t)sizeof(struct inotify_event) + (ssize_t)ev->len;
        }
    }
    return flags;
}

void br_inotify_drain(int ifd) {
    uint8_t buf[2048];
    while (read(ifd, buf, sizeof(buf)) > 0) {}
}

int br_timerfd_create(void) {
    return timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
}

int br_timerfd_arm_repeat_ms(int tfd, uint32_t delay_ms, uint32_t interval_ms) {
    struct itimerspec its = {
        .it_interval = { .tv_sec = interval_ms / 1000, .tv_nsec = (long)(interval_ms % 1000) * 1000000L },
        .it_value    = { .tv_sec = delay_ms / 1000,    .tv_nsec = (long)(delay_ms % 1000) * 1000000L },
    };
    return timerfd_settime(tfd, 0, &its, NULL);
}

void br_timerfd_drain(int tfd) {
    uint64_t exp = 0;
    ssize_t r = read(tfd, &exp, sizeof(exp));
    (void)r;
}

int br_signalfd_create(void) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGINT);
    sigaddset(&mask, SIGTERM);
    if (sigprocmask(SIG_BLOCK, &mask, NULL) < 0) return -1;
    return signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
}

int br_signalfd_drain(int sfd) {
    struct signalfd_siginfo fdsi;
    return read(sfd, &fdsi, sizeof(fdsi)) == (ssize_t)sizeof(fdsi);
}

static int has_bit(const unsigned long *bits, unsigned int bit) {
    return (bits[bit / (sizeof(unsigned long) * 8)] >> (bit % (sizeof(unsigned long) * 8))) & 1UL;
}

/* Returns: -1 = irrelevant device, 1 = typing keyboard, 2 = pointer-button device (mouse/trackpad).
 * Note: Grabbed raw keyboards (e.g. under `hrm-evdev` EVIOCGRAB) remain open safely — the kernel delivers
 * events exclusively to the EVIOCGRAB owner while active and falls back automatically if the grabber exits. */
int br_evdev_open_input(const char *path, int *fd_out, uint64_t *rdev_out) {
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) < 0) {
        close(fd);
        return -1;
    }
    char name[128] = {0};
    if (ioctl(fd, EVIOCGNAME(sizeof(name) - 1), name) >= 0) {
        if (strcmp(name, "brev-vkbd") == 0) {
            close(fd);
            return -1;
        }
    }
    unsigned long ev_bits[(EV_MAX + sizeof(unsigned long) * 8) / (sizeof(unsigned long) * 8)] = {0};
    unsigned long key_bits[(KEY_MAX + sizeof(unsigned long) * 8) / (sizeof(unsigned long) * 8)] = {0};
    if (ioctl(fd, EVIOCGBIT(0, sizeof(ev_bits)), ev_bits) < 0 || !has_bit(ev_bits, EV_KEY) ||
        ioctl(fd, EVIOCGBIT(EV_KEY, sizeof(key_bits)), key_bits) < 0) {
        close(fd);
        return -1;
    }
    static const unsigned int req_kbd[] = {
        KEY_Q, KEY_W, KEY_E, KEY_R, KEY_T, KEY_Y,
        KEY_A, KEY_S, KEY_D, KEY_SPACE, KEY_ENTER, KEY_BACKSPACE
    };
    int is_kbd = 1;
    for (size_t i = 0; i < sizeof(req_kbd) / sizeof(req_kbd[0]); i++) {
        if (!has_bit(key_bits, req_kbd[i])) {
            is_kbd = 0;
            break;
        }
    }
    if (is_kbd) {
        *fd_out = fd;
        *rdev_out = (uint64_t)st.st_rdev;
        return 1;
    }
    if (has_bit(key_bits, BTN_LEFT) || has_bit(key_bits, BTN_RIGHT)) {
        *fd_out = fd;
        *rdev_out = (uint64_t)st.st_rdev;
        return 2;
    }
    close(fd);
    return -1;
}

int br_evdev_read_event(int fd, uint16_t *type_out, uint16_t *code_out, int32_t *val_out) {
    struct input_event ev;
    ssize_t r = read(fd, &ev, sizeof(ev));
    if (r == (ssize_t)sizeof(ev)) {
        *type_out = ev.type;
        *code_out = ev.code;
        *val_out = ev.value;
        return 1;
    }
    return (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) ? 0 : -1;
}

size_t br_strftime_now(const char *fmt, char *out, size_t cap) {
    time_t now = time(NULL);
    struct tm lt;
    localtime_r(&now, &lt);
    return strftime(out, cap, fmt, &lt);
}

void br_bzero(void *ptr, size_t len) {
    if (ptr && len > 0) explicit_bzero(ptr, len);
}

/* --- Lazy dlopen FreeType 2 & Fontconfig Bridge (0 bytes loaded at daemon idle) --- */

static struct {
    int ready;
    FT_Library lib;
    FT_Error (*Init_FreeType)(FT_Library *);
    FT_Error (*New_Face)(FT_Library, const char *, FT_Long, FT_Face *);
    FT_Error (*Done_Face)(FT_Face);
    FT_Error (*Request_Size)(FT_Face, FT_Size_Request);
    void     (*Set_Transform)(FT_Face, FT_Matrix *, FT_Vector *);
    FT_UInt  (*Get_Char_Index)(FT_Face, FT_ULong);
    FT_Error (*Load_Glyph)(FT_Face, FT_UInt, FT_Int32);
    FT_Error (*Get_Advance)(FT_Face, FT_UInt, FT_Int32, FT_Fixed *);
} g_ft;

static int ensure_ft(void) {
    if (g_ft.ready) return g_ft.ready > 0;
    void *h = dlopen("libfreetype.so.6", RTLD_LOCAL | RTLD_NOW);
    if (!h) {
        g_ft.ready = -1;
        return 0;
    }
    *(void **)&g_ft.Init_FreeType  = dlsym(h, "FT_Init_FreeType");
    *(void **)&g_ft.New_Face       = dlsym(h, "FT_New_Face");
    *(void **)&g_ft.Done_Face      = dlsym(h, "FT_Done_Face");
    *(void **)&g_ft.Request_Size   = dlsym(h, "FT_Request_Size");
    *(void **)&g_ft.Set_Transform  = dlsym(h, "FT_Set_Transform");
    *(void **)&g_ft.Get_Char_Index = dlsym(h, "FT_Get_Char_Index");
    *(void **)&g_ft.Load_Glyph     = dlsym(h, "FT_Load_Glyph");
    *(void **)&g_ft.Get_Advance    = dlsym(h, "FT_Get_Advance");
    if (!g_ft.Init_FreeType || !g_ft.New_Face || !g_ft.Done_Face || !g_ft.Request_Size ||
        !g_ft.Set_Transform || !g_ft.Get_Char_Index || !g_ft.Load_Glyph ||
        !g_ft.Get_Advance || g_ft.Init_FreeType(&g_ft.lib) != 0) {
        g_ft.ready = -1;
        return 0;
    }
    g_ft.ready = 1;
    return 1;
}

void *br_ft_open_face(const char *path, int32_t *upm_out, int32_t *asc_out) {
    if (!ensure_ft()) return NULL;
    FT_Face face = NULL;
    if (g_ft.New_Face(g_ft.lib, path, 0, &face) != 0 || !face) return NULL;
    *upm_out = face->units_per_EM > 0 ? (int32_t)face->units_per_EM : 1000;
    *asc_out = (int32_t)face->ascender;
    return (void *)face;
}

void br_ft_close_face(void *f) {
    if (f && g_ft.ready > 0) g_ft.Done_Face((FT_Face)f);
}

uint32_t br_ft_glyph_id(void *f, uint32_t cp) {
    return f ? (uint32_t)g_ft.Get_Char_Index((FT_Face)f, (FT_ULong)cp) : 0;
}

uint32_t br_ft_glyph_advance_u(void *f, uint32_t gid) {
    if (!f) return 0;
    FT_Fixed adv = 0;
    if (g_ft.Get_Advance((FT_Face)f, (FT_UInt)gid, FT_LOAD_NO_SCALE, &adv) != 0 || adv < 0) return 0;
    return (uint32_t)adv;
}

size_t br_fc_match_font(const char *pattern_str, char *out, size_t cap) {
    if (!pattern_str || !out || cap == 0) return 0;
    static struct {
        int ready;
        void *(*InitLoadConfigAndFonts)(void);
        void  (*ConfigDestroy)(void *);
        void *(*NameParse)(const unsigned char *);
        int   (*ConfigSubstitute)(void *, void *, int);
        void  (*DefaultSubstitute)(void *);
        void *(*FontMatch)(void *, void *, int *);
        int   (*PatternGetString)(const void *, const char *, int, unsigned char **);
        void  (*PatternDestroy)(void *);
    } fc;
    if (!fc.ready) {
        void *h = dlopen("libfontconfig.so.1", RTLD_LOCAL | RTLD_NOW);
        if (h) {
            *(void **)&fc.InitLoadConfigAndFonts = dlsym(h, "FcInitLoadConfigAndFonts");
            *(void **)&fc.ConfigDestroy          = dlsym(h, "FcConfigDestroy");
            *(void **)&fc.NameParse              = dlsym(h, "FcNameParse");
            *(void **)&fc.ConfigSubstitute       = dlsym(h, "FcConfigSubstitute");
            *(void **)&fc.DefaultSubstitute      = dlsym(h, "FcDefaultSubstitute");
            *(void **)&fc.FontMatch              = dlsym(h, "FcFontMatch");
            *(void **)&fc.PatternGetString       = dlsym(h, "FcPatternGetString");
            *(void **)&fc.PatternDestroy         = dlsym(h, "FcPatternDestroy");
        }
        fc.ready = (fc.InitLoadConfigAndFonts && fc.ConfigDestroy && fc.NameParse &&
                    fc.ConfigSubstitute && fc.DefaultSubstitute && fc.FontMatch &&
                    fc.PatternGetString && fc.PatternDestroy) ? 1 : -1;
    }
    if (fc.ready < 0) return 0;
    void *cfg = fc.InitLoadConfigAndFonts();
    if (!cfg) return 0;
    void *pat = fc.NameParse((const unsigned char *)pattern_str);
    size_t n = 0;
    if (pat) {
        fc.ConfigSubstitute(cfg, pat, 0);
        fc.DefaultSubstitute(pat);
        int res = 0;
        void *matched = fc.FontMatch(cfg, pat, &res);
        if (matched) {
            unsigned char *file = NULL;
            if (fc.PatternGetString(matched, "file", 0, &file) == 0 && file) {
                n = strlen((const char *)file);
                if (n < cap) memcpy(out, file, n + 1);
                else n = 0;
            }
            fc.PatternDestroy(matched);
        }
        fc.PatternDestroy(pat);
    }
    fc.ConfigDestroy(cfg);
    return n;
}

static void set_ft_px(FT_Face face, uint32_t size_26_6) {
    FT_Size_RequestRec req;
    memset(&req, 0, sizeof(req));
    req.type = FT_SIZE_REQUEST_TYPE_NOMINAL;
    req.width = 0;
    req.height = (FT_Long)size_26_6;
    req.horiResolution = 0;
    req.vertResolution = 0;
    g_ft.Request_Size(face, &req);
}

const uint8_t *br_ft_render_direct(
    void *f,
    uint32_t gid,
    uint32_t size_26_6,
    uint8_t sub_bin,
    int32_t *xmin_out,
    int32_t *ymin_out,
    uint32_t *w_out,
    uint32_t *h_out,
    int32_t *pitch_out,
    float *adv_out
) {
    *w_out = 0;
    *h_out = 0;
    if (!f) return NULL;
    FT_Face face = (FT_Face)f;
    set_ft_px(face, size_26_6);
    FT_Vector delta = { .x = (FT_Pos)(sub_bin & 3) * 16, .y = 0 };
    g_ft.Set_Transform(face, NULL, &delta);
    if (g_ft.Load_Glyph(face, (FT_UInt)gid, FT_LOAD_RENDER | FT_LOAD_TARGET_LIGHT) != 0) return NULL;

    FT_GlyphSlot slot = face->glyph;
    *adv_out = (float)slot->linearHoriAdvance / 65536.0f;
    *xmin_out = (int32_t)slot->bitmap_left;
    *ymin_out = -(int32_t)slot->bitmap_top;
    if (slot->bitmap.width == 0 || slot->bitmap.rows == 0 || slot->bitmap.pixel_mode != FT_PIXEL_MODE_GRAY) {
        return NULL;
    }
    *w_out = slot->bitmap.width;
    *h_out = slot->bitmap.rows;
    *pitch_out = slot->bitmap.pitch;
    return slot->bitmap.buffer;
}
