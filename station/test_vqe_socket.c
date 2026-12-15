/* Linux regression test for the processed channel. No audio hardware. */
#include "vqe_tap.c"
#undef NDEBUG
#include <assert.h>

int main(void) {
    char dir[] = "/tmp/yj-mic-XXXXXX";
    assert(mkdtemp(dir));
    char path[108];
    snprintf(path, sizeof path, "%s/mic", dir);
    sock = open_dgram(path, &dest, &dest_len);
    int rx = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    assert(sock >= 0 && rx >= 0);
    assert(bind(rx, (struct sockaddr *)&dest, dest_len) == 0);
    const float frame[] = {0.5f, -0.5f};
    short out[2];
    for (int i = 0; i < 3; i++) {
        int other = -1;
        if (i) assert(close(sock) == 0);
        if (i == 2) {
            other = open("/dev/null", O_RDONLY);
            assert(other == sock);
        }
        send_pcm_dgram(frame, 2, 1.0f, 0);
        assert(recv(rx, out, sizeof out, 0) == sizeof out);
        assert(out[0] == 16384 && out[1] == -16384);
        if (other >= 0) assert(close(other) == 0);
    }
    close(sock);
    close(rx);
    unlink(path);
    rmdir(dir);
    return 0;
}
