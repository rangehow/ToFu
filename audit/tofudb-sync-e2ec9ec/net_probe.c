#include <sys/socket.h>
#include <sys/un.h>
#include <errno.h>
#include <stdio.h>
#include <unistd.h>
int main(void) {
    int v4=socket(AF_INET,SOCK_STREAM,0); int e4=errno;
    int v6=socket(AF_INET6,SOCK_STREAM,0); int e6=errno;
    int pair[2]; int ok=socketpair(AF_UNIX,SOCK_STREAM,0,pair);
    int unixsock=socket(AF_UNIX,SOCK_STREAM,0);
    struct sockaddr_un a={.sun_family=AF_UNIX};
    /* Abstract, task-PID-scoped name: never create a host filesystem entry. */
    snprintf(a.sun_path + 1, sizeof(a.sun_path) - 1, "tofu-audit-%ld", (long)getpid());
    int conn=connect(unixsock,(struct sockaddr*)&a,sizeof(a)); int ec=errno;
    int bd=bind(unixsock,(struct sockaddr*)&a,sizeof(a)); int eb=errno;
    printf("inet4=%d errno=%d inet6=%d errno=%d socketpair=%d unix_connect=%d errno=%d unix_bind=%d errno=%d\n",v4,e4,v6,e6,ok,conn,ec,bd,eb);
    if (ok==0) { close(pair[0]); close(pair[1]); }
    if (unixsock>=0) close(unixsock);
    return !(v4<0 && e4==EPERM && v6<0 && e6==EPERM && ok==0 && conn<0 && ec==EPERM && bd<0 && eb==EPERM);
}
