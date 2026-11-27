/* Synthetic audit launcher: deny filesystem access outside explicitly named
 * roots and deny outbound/listening sockets. Linux Landlock does not restrict
 * stat/chmod/ioctl/kill; it is not a PID namespace or a complete sandbox. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/landlock.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#define FS_ALL ((1ULL << 15) - 1)
#define FS_READ (LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR | LANDLOCK_ACCESS_FS_EXECUTE)
static void die(const char *s) { perror(s); exit(125); }
static void allow_path(int rules, const char *path, unsigned long long mask) {
    int fd = open(path, O_PATH | O_CLOEXEC);
    if (fd < 0) die(path);
    struct landlock_path_beneath_attr a = {.allowed_access = mask, .parent_fd = fd};
    if (syscall(SYS_landlock_add_rule, rules, LANDLOCK_RULE_PATH_BENEATH, &a, 0) < 0) die("landlock_add_rule");
    close(fd);
}
static void no_network(void) {
    /* Connect/bind denied for every family; socket(AF_INET/AF_INET6) denied.
       socketpair(AF_UNIX), anonymous pipes, and subprocesses remain usable. */
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_connect, 6, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_bind, 5, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_socket, 0, 5),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0])),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET, 2, 0),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, AF_INET6, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = {.len = sizeof(filter) / sizeof(filter[0]), .filter = filter};
    if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog) < 0) die("seccomp");
}
int main(int argc, char **argv) {
    if (argc < 3) { fprintf(stderr, "usage: %s scratch command [args...]\n", argv[0]); return 125; }
    int abi = syscall(SYS_landlock_create_ruleset, NULL, 0, LANDLOCK_CREATE_RULESET_VERSION);
    if (abi < 3) { fprintf(stderr, "Landlock ABI>=3 unavailable: %d\n", abi); return 125; }
    struct landlock_ruleset_attr a = {.handled_access_fs = FS_ALL};
    int rules = syscall(SYS_landlock_create_ruleset, &a, sizeof(a), 0);
    if (rules < 0) die("landlock_create_ruleset");
    const char *toolchain = getenv("AUDIT_RUST_TOOLCHAIN");
    const char *registry = getenv("AUDIT_CARGO_REGISTRY");
    if (!toolchain || !registry || toolchain[0] != '/' || registry[0] != '/') {
        fprintf(stderr, "set absolute AUDIT_RUST_TOOLCHAIN and AUDIT_CARGO_REGISTRY\n");
        return 125;
    }
    allow_path(rules, argv[1], FS_ALL);
    allow_path(rules, "/usr", FS_READ);
    allow_path(rules, toolchain, FS_READ);
    const char *parts[] = {"src", "cache", "index"};
    for (size_t i = 0; i < sizeof(parts) / sizeof(parts[0]); ++i) {
        char path[4096];
        int n = snprintf(path, sizeof(path), "%s/%s", registry, parts[i]);
        if (n < 0 || (size_t)n >= sizeof(path)) { fprintf(stderr, "registry path too long\n"); return 125; }
        allow_path(rules, path, FS_READ);
    }
    allow_path(rules, "/dev/null", LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE);
    allow_path(rules, "/dev/urandom", LANDLOCK_ACCESS_FS_READ_FILE);
    allow_path(rules, "/dev/random", LANDLOCK_ACCESS_FS_READ_FILE);
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0) die("no_new_privs");
    if (syscall(SYS_landlock_restrict_self, rules, 0) < 0) die("landlock_restrict_self");
    close(rules);
    no_network();
    execvp(argv[2], &argv[2]);
    die("execvp");
}
