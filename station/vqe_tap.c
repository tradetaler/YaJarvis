/*
 * vqe_tap.so — копия обработанного микрофона Станции для jarvisd.
 *
 * Загружается в голосовой процесс maind через LD_PRELOAD.
 * 1) На станциях с программным VQE (Lite, Mini, Midi и др.) перехватывает
 *    YandexVqeC_GetOutputChannelData и отправляет канал vqe_0 (или JARVIS_MIC_CHANNEL="<kind>:<idx>")
 *    в Unix-сокет JARVIS_MIC_SOCKET датаграммами по 10 мс s16le (16 кГц моно).
 * 2) На станциях с HiFi-DSP (Станция Стрит / dspsound), где libyandex_vqe.so нет,
 *    перехватывает захват ALSA (snd_pcm_open / snd_pcm_hw_params / snd_pcm_readi /
 *    snd_pcm_readn / snd_pcm_close), логирует пики каналов за первую секунду в <сокет>.seen
 *    и пересылает выбранный канал (по умолчанию vqe_0 = 6 для >=7 каналов, иначе автовыбор активного
 *    или JARVIS_MIC_CHANNEL="alsa:<ch>") в тот же сокет 10 мс s16le 16 кГц.
 *
 * Правила: оригинальный результат, буфер и errno не меняются; отправка неблокирующая —
 * если jarvisd не запущен или не успевает, штатная Алиса этого не замечает.
 *
 * Сборка:
 *   zig cc -target arm-linux-gnueabihf.2.30 -mcpu=cortex_a7 -shared -fPIC -O2 -s -o vqe_tap-armhf.so vqe_tap.c -ldl
 *   zig cc -target aarch64-linux-gnu.2.30 -shared -fPIC -O2 -s -o vqe_tap-arm64.so vqe_tap.c -ldl
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

typedef void *(*vqe_output_fn)(void *, unsigned int, unsigned int, const float **, size_t *);
typedef int (*alsa_open_fn)(void **, const char *, int, int);
typedef int (*alsa_hw_params_fn)(void *, void *);
typedef long (*alsa_readi_fn)(void *, void *, unsigned long);
typedef long (*alsa_readn_fn)(void *, void **, unsigned long);
typedef int (*alsa_close_fn)(void *);
typedef int (*alsa_stream_fn)(void *);
typedef int (*alsa_get_uint_fn)(const void *, unsigned int *);
typedef int (*alsa_get_int_fn)(const void *, int *);
typedef int (*alsa_get_rate_fn)(const void *, unsigned int *, int *);

static vqe_output_fn real_output;
static alsa_open_fn real_pcm_open;
static alsa_hw_params_fn real_hw_params;
static alsa_readi_fn real_readi;
static alsa_readn_fn real_readn;
static alsa_close_fn real_pcm_close;
static alsa_stream_fn real_pcm_stream;
static alsa_get_uint_fn real_get_channels;
static alsa_get_int_fn real_get_format;
static alsa_get_rate_fn real_get_rate;
static alsa_get_int_fn real_get_access;

static int sock = -1;
static int raw_sock = -1;
static volatile int setup_state; /* 0 = не инициализировано, 1 = идёт setup, 2 = готово */
static volatile int vqe_seen;
static int active_proc;
static int has_vqe_symbol;
static int force_alsa;
static int want_alsa_ch = -1;

static struct sockaddr_un dest;
static struct sockaddr_un raw_dest;
static socklen_t dest_len;
static socklen_t raw_dest_len;
static float gain = 1.0f;
static unsigned int want_kind = 6, want_index = 0; /* JARVIS_MIC_CHANNEL="6:0" — другой канал на другой прошивке */
static char seen_path[sizeof(((struct sockaddr_un *)0)->sun_path) + 8];
static char diag_path[sizeof(((struct sockaddr_un *)0)->sun_path) + 8];
static unsigned int dgram_notes;
static unsigned char seen[16][8];

#define ALSA_SLOTS 8
#define ALSA_MAX_CH 16
#define PKT_SAMPLES 160
#define BATCH_FRAMES 480
#define MAX_BATCH_PKTS 4

struct alsa_slot {
    int active;
    int configured;
    int promoted;
    void *pcm;
    unsigned int channels;
    int format; /* 2=S16_LE, 10=S32_LE, 14=FLOAT_LE */
    unsigned int rate; /* 16000, 32000, 48000 */
    int access;
    unsigned int pick;
    short pkt[PKT_SAMPLES];
    size_t pkt_len;
    int64_t decim_sum;
    unsigned int decim_cnt;
    size_t grace_frames;
    size_t stats_frames;
    int stats_done;
    uint32_t ch_peak[ALSA_MAX_CH];
};

static struct alsa_slot alsa_slots[ALSA_SLOTS];
static volatile int alsa_lock;

static void lock_alsa(void) {
    while (__atomic_test_and_set(&alsa_lock, __ATOMIC_ACQUIRE)) {}
}

static void unlock_alsa(void) {
    __atomic_clear(&alsa_lock, __ATOMIC_RELEASE);
}

static void append_path_line(const char *path, const char *line, size_t len) {
    if (!path || !path[0] || !line || !len) return;
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    if (fd < 0) return;
    ssize_t written = write(fd, line, len);
    (void)written;
    close(fd);
}

static void append_seen_line(const char *line, size_t len) {
    append_path_line(seen_path, line, len);
}

static void append_diag_line(const char *line, size_t len) {
    append_path_line(diag_path, line, len);
}

/* note_channel — какие каналы VQE вообще приходят: по строке на каждую новую пару в <сокет>.seen.
 * Пишется редко (только новая пара, их единицы) — для самодиагностики jarvisd на незнакомых прошивках. */
static void note_channel(unsigned int kind, unsigned int index, size_t frames) {
    if (!seen_path[0] || kind >= 16 || index >= 8) return;
    if (__atomic_exchange_n(&seen[kind][index], 1, __ATOMIC_ACQ_REL)) return;
    char line[64];
    int n = snprintf(line, sizeof line, "%u %u %u\n", kind, index, (unsigned int)frames);
    if (n > 0) append_seen_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
}

static int open_dgram(const char *path, struct sockaddr_un *out_dest, socklen_t *out_len) {
    if (!path || !*path || strlen(path) >= sizeof out_dest->sun_path) return -1;
    memset(out_dest, 0, sizeof *out_dest);
    out_dest->sun_family = AF_UNIX;
    strcpy(out_dest->sun_path, path);
    *out_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(path) + 1);
    return socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
}

static void *alsa_sym(const char *name, const char *ver) {
    void *p = ver ? dlvsym(RTLD_NEXT, name, ver) : NULL;
    return p ? p : dlsym(RTLD_NEXT, name);
}

static void resolve_alsa_syms(void) {
    if (!real_pcm_open) real_pcm_open = (alsa_open_fn)alsa_sym("snd_pcm_open", "ALSA_0.9");
    if (!real_hw_params) real_hw_params = (alsa_hw_params_fn)alsa_sym("snd_pcm_hw_params", "ALSA_0.9");
    if (!real_readi) real_readi = (alsa_readi_fn)alsa_sym("snd_pcm_readi", "ALSA_0.9");
    if (!real_readn) real_readn = (alsa_readn_fn)alsa_sym("snd_pcm_readn", "ALSA_0.9");
    if (!real_pcm_close) real_pcm_close = (alsa_close_fn)alsa_sym("snd_pcm_close", "ALSA_0.9");
    if (!real_pcm_stream) real_pcm_stream = (alsa_stream_fn)alsa_sym("snd_pcm_stream", "ALSA_0.9");
    if (!real_get_channels) real_get_channels = (alsa_get_uint_fn)alsa_sym("snd_pcm_hw_params_get_channels", "ALSA_0.9.0rc4");
    if (!real_get_format) real_get_format = (alsa_get_int_fn)alsa_sym("snd_pcm_hw_params_get_format", "ALSA_0.9.0rc4");
    if (!real_get_rate) real_get_rate = (alsa_get_rate_fn)alsa_sym("snd_pcm_hw_params_get_rate", "ALSA_0.9.0rc4");
    if (!real_get_access) real_get_access = (alsa_get_int_fn)alsa_sym("snd_pcm_hw_params_get_access", "ALSA_0.9.0rc4");
}

static int is_voice_process(void) {
    int fd = open("/proc/self/cmdline", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 1;
    char buf[1024];
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return 1;
    buf[n] = '\0';
    const char *name = strrchr(buf, '/');
    if (strcmp(name ? name + 1 : buf, "maind") != 0) return 0;
    size_t i = strlen(buf) + 1;
    size_t len = (size_t)n;
    while (i < len) {
        if (strcmp(buf + i, "--platformd") == 0 || strcmp(buf + i, "--cucumber") == 0) return 1;
        i += strlen(buf + i) + 1;
    }
    return 0;
}

static void setup(void) {
    if (!is_voice_process()) {
        active_proc = 0;
        return;
    }
    active_proc = 1;
    const char *path = getenv("JARVIS_MIC_SOCKET");
    if (!path || !*path) path = getenv("ALICE_CAPTURE_SOCKET");
    if (path && *path) {
        size_t plen = strlen(path);
        if (plen < sizeof dest.sun_path) {
            memcpy(seen_path, path, plen);
            memcpy(seen_path + plen, ".seen", 6);
            memcpy(diag_path, path, plen);
            memcpy(diag_path + plen, ".diag", 6);
            unlink(seen_path);
            unlink(diag_path);
            sock = open_dgram(path, &dest, &dest_len);
        }
    }
    has_vqe_symbol = dlsym(RTLD_NEXT, "YandexVqeC_GetOutputChannelData") != NULL ? 1 : 0;
    const char *ch = getenv("JARVIS_MIC_CHANNEL");
    if (ch && *ch) {
        unsigned int k, i;
        int ach;
        if (sscanf(ch, "alsa:%d", &ach) == 1 && ach >= 0 && ach < ALSA_MAX_CH) {
            force_alsa = 1;
            want_alsa_ch = ach;
        } else if (sscanf(ch, "%u:%u", &k, &i) == 2) {
            want_kind = k;
            want_index = i;
        }
    }
    const char *g = getenv("JARVIS_MIC_GAIN");
    if (g && *g) {
        float v = strtof(g, NULL);
        if (v > 0.05f && v < 20.0f) gain = v;
    }
    /* Опциональный сырой микрофон (kind=1, index=0) для будущей локальной контрактивации. */
    raw_sock = open_dgram(getenv("JARVIS_RAW_MIC_SOCKET"), &raw_dest, &raw_dest_len);
}

static void ensure_setup(void) {
    if (__atomic_load_n(&setup_state, __ATOMIC_ACQUIRE) == 2) return;
    for (;;) {
        int expected = 0;
        if (__atomic_compare_exchange_n(&setup_state, &expected, 1, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) {
            setup();
            __atomic_store_n(&setup_state, 2, __ATOMIC_RELEASE);
            return;
        }
        if (expected == 2) return;
    }
}

__attribute__((constructor)) static void vqe_tap_ctor(void) {
    const char *path = getenv("JARVIS_MIC_SOCKET");
    if (!path || !*path) path = getenv("ALICE_CAPTURE_SOCKET");
    if (!path || !*path) return;
    ensure_setup();
    if (!active_proc) return;
    resolve_alsa_syms();
    char line[96];
    int n = snprintf(line, sizeof line, "init vqe_sym=%d force_alsa=%d alsa=%d%d%d\n",
                     has_vqe_symbol, force_alsa,
                     real_pcm_open != NULL, real_hw_params != NULL, real_get_channels != NULL);
    if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
    if (path && *path && sock < 0) {
        static const char message[] = "socket create_failed\n";
        append_diag_line(message, sizeof message - 1);
    }
}

static short clamp_i64_s16(int64_t x) {
    if (x >= 32767) return 32767;
    if (x <= -32768) return -32768;
    return (short)x;
}

static short to_s16(float x, float scale) {
    if (x != x) return 0; /* NaN */
    x *= scale;
    if (x >= 1.0f) return 32767;
    if (x <= -1.0f) return -32768;
    return (short)(x * 32768.0f);
}

static void note_dgram(ssize_t written) {
    int error = written < 0 ? errno : 0;
    unsigned int flag;
    switch (error) {
        case 0: flag = 1u; break;
        case ENOENT: case ECONNREFUSED: flag = 2u; break;
        case EACCES: case EPERM: flag = 4u; break;
        case EAGAIN: case ENOBUFS: flag = 8u; break;
        default: flag = 16u; break;
    }
    if (__atomic_load_n(&dgram_notes, __ATOMIC_RELAXED) & flag) return;
    if (__atomic_fetch_or(&dgram_notes, flag, __ATOMIC_RELAXED) & flag) return;
    char line[64];
    int n = snprintf(line, sizeof line, "socket send errno=%d\n", error);
    if (n > 0) append_diag_line(line, (size_t)n);
}

static void send_pcm_dgram(int fd, const struct sockaddr_un *dst, socklen_t dlen,
                           const float *samples, size_t n, float scale) {
    if (fd < 0) return;
    short pkt[PKT_SAMPLES]; /* 10 мс моно 16 кГц */
    for (size_t off = 0; off < n;) {
        size_t c = n - off < PKT_SAMPLES ? n - off : PKT_SAMPLES;
        for (size_t i = 0; i < c; i++) pkt[i] = to_s16(samples[off + i], scale);
        ssize_t written = sendto(fd, pkt, c * sizeof(short), MSG_DONTWAIT | MSG_NOSIGNAL,
                     (const struct sockaddr *)dst, dlen);
        if (fd == sock) note_dgram(written);
        off += c;
    }
}

static void send_s16_pkt(const short *pkt, size_t samples) {
    if (sock < 0 || !samples) return;
    note_dgram(sendto(sock, pkt, samples * sizeof(short), MSG_DONTWAIT | MSG_NOSIGNAL,
                      (const struct sockaddr *)&dest, dest_len));
}

static struct alsa_slot *find_slot_locked(void *pcm, int create) {
    int free_idx = -1;
    for (int i = 0; i < ALSA_SLOTS; i++) {
        if (alsa_slots[i].active && alsa_slots[i].pcm == pcm) return &alsa_slots[i];
        if (!alsa_slots[i].active && free_idx < 0) free_idx = i;
    }
    if (create && free_idx >= 0) {
        memset(&alsa_slots[free_idx], 0, sizeof alsa_slots[free_idx]);
        alsa_slots[free_idx].active = 1;
        alsa_slots[free_idx].pcm = pcm;
        return &alsa_slots[free_idx];
    }
    return NULL;
}

static int alsa_supported(unsigned int channels, int format, unsigned int rate) {
    return channels >= 1 && channels <= ALSA_MAX_CH
        && (rate == 16000 || rate == 32000 || rate == 48000)
        && (format == 2 || format == 10 || format == 14);
}

static int64_t read_raw_sample(int format, const void *base, size_t idx) {
    if (format == 2) {
        return (int64_t)((const int16_t *)base)[idx];
    }
    if (format == 10) {
        return (int64_t)(((const int32_t *)base)[idx] >> 16);
    }
    if (format == 14) {
        float x = ((const float *)base)[idx];
        if (x != x) return 0;
        if (x >= 1.0f) return 32767;
        if (x <= -1.0f) return -32768;
        return (int64_t)(x * 32768.0f);
    }
    return 0;
}

static int64_t sample_from_frame(const void *interleaved, const void **noninterleaved,
                                 unsigned long frame_idx, unsigned int ch,
                                 unsigned int channels, int format) {
    if (interleaved) {
        return read_raw_sample(format, interleaved, (size_t)frame_idx * channels + ch);
    }
    if (noninterleaved && noninterleaved[ch]) {
        return read_raw_sample(format, noninterleaved[ch], (size_t)frame_idx);
    }
    return 0;
}

static unsigned int pick_active_channel(const uint32_t *peaks, unsigned int channels) {
    static const unsigned int pref[2] = {6, 7};
    for (size_t i = 0; i < 2; i++) {
        if (pref[i] < channels && peaks[pref[i]] > 10) return pref[i];
    }
    for (unsigned int c = 0; c < channels; c++) {
        if (peaks[c] > 10) return c;
    }
    return 0;
}

static void capture_alsa(void *pcm, const void *interleaved, const void **noninterleaved, long got_frames) {
    if (got_frames <= 0 || !pcm || !active_proc) return;
    if (__atomic_load_n(&vqe_seen, __ATOMIC_RELAXED)) return;
    if (!interleaved && !noninterleaved) return;

    static int read_logged;
    if (!__atomic_exchange_n(&read_logged, 1, __ATOMIC_ACQ_REL)) {
        char line[64];
        int n = snprintf(line, sizeof line, "alsa read_first frames=%ld\n", got_frames);
        if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
    }

    unsigned long total = (unsigned long)got_frames;
    unsigned long off = 0;

    while (off < total) {
        unsigned long chunk = total - off;
        if (chunk > BATCH_FRAMES) chunk = BATCH_FRAMES;

        short out_pkts[MAX_BATCH_PKTS][PKT_SAMPLES];
        size_t out_pkt_lens[MAX_BATCH_PKTS];
        size_t out_pkt_cnt = 0;
        char promote_line[96];
        size_t promote_len = 0;
        char stats_line[320];
        size_t stats_len = 0;
        char autopick_line[48];
        size_t autopick_len = 0;

        lock_alsa();
        struct alsa_slot *s = find_slot_locked(pcm, 0);
        if (!s || !s->configured) {
            unlock_alsa();
            return;
        }

        if (!s->promoted) {
            s->grace_frames += (size_t)chunk;
            if (s->grace_frames < (size_t)s->rate * 2) {
                unlock_alsa();
                off += chunk;
                continue;
            }
            s->promoted = 1;
            int pn = snprintf(promote_line, sizeof promote_line,
                              "alsa promoted ch=%u fmt=%d rate=%u pick=%u\n",
                              s->channels, s->format, s->rate, s->pick);
            if (pn > 0) {
                promote_len = (size_t)pn < sizeof promote_line ? (size_t)pn : sizeof promote_line - 1;
            }
        }

        unsigned int channels = s->channels;
        int format = s->format;
        unsigned int decim = s->rate / 16000;
        if (decim == 0) decim = 1;

        for (unsigned long i = 0; i < chunk; i++) {
            unsigned long frame_idx = off + i;
            if (!s->stats_done) {
                for (unsigned int c = 0; c < channels; c++) {
                    int64_t v = sample_from_frame(interleaved, noninterleaved, frame_idx, c, channels, format);
                    uint32_t av = (uint32_t)(v < 0 ? -v : v);
                    if (av > s->ch_peak[c]) s->ch_peak[c] = av;
                }
                s->stats_frames++;
                if (s->stats_frames >= 16000) {
                    s->stats_done = 1;
                    int pos = snprintf(stats_line, sizeof stats_line, "alsa peaks");
                    for (unsigned int c = 0; c < channels && pos > 0 && (size_t)pos < sizeof stats_line; c++) {
                        int added = snprintf(stats_line + pos, sizeof stats_line - (size_t)pos, " ch%u=%u", c, s->ch_peak[c]);
                        if (added > 0) pos += added;
                    }
                    if (pos > 0 && (size_t)pos + 1 < sizeof stats_line) {
                        stats_line[pos++] = '\n';
                        stats_line[pos] = '\0';
                        stats_len = (size_t)pos;
                    }
                    if (want_alsa_ch < 0 && s->pick < channels && s->ch_peak[s->pick] == 0) {
                        unsigned int alt = pick_active_channel(s->ch_peak, channels);
                        if (alt != s->pick) {
                            s->pick = alt;
                            int ap = snprintf(autopick_line, sizeof autopick_line, "alsa autopick=%u\n", alt);
                            if (ap > 0 && (size_t)ap < sizeof autopick_line) autopick_len = (size_t)ap;
                        }
                    }
                }
            }

            int64_t picked = sample_from_frame(interleaved, noninterleaved, frame_idx, s->pick, channels, format);
            s->decim_sum += picked;
            s->decim_cnt++;
            if (s->decim_cnt >= decim) {
                int64_t avg = s->decim_sum / (int64_t)s->decim_cnt;
                if (gain != 1.0f) {
                    avg = (int64_t)((float)avg * gain);
                }
                s->pkt[s->pkt_len++] = clamp_i64_s16(avg);
                s->decim_sum = 0;
                s->decim_cnt = 0;
                if (s->pkt_len == PKT_SAMPLES) {
                    if (out_pkt_cnt < MAX_BATCH_PKTS) {
                        memcpy(out_pkts[out_pkt_cnt], s->pkt, PKT_SAMPLES * sizeof(short));
                        out_pkt_lens[out_pkt_cnt] = PKT_SAMPLES;
                        out_pkt_cnt++;
                    }
                    s->pkt_len = 0;
                }
            }
        }
        unlock_alsa();

        /* Отправка и диагностика — строго без спинлока. */
        if (promote_len) {
            append_seen_line(promote_line, promote_len);
            append_diag_line(promote_line, promote_len);
        }
        if (stats_len) append_seen_line(stats_line, stats_len);
        if (autopick_len) append_seen_line(autopick_line, autopick_len);
        for (size_t p = 0; p < out_pkt_cnt; p++) {
            send_s16_pkt(out_pkts[p], out_pkt_lens[p]);
        }

        off += chunk;
    }
}

static unsigned int sample_peak(const float *data, size_t frames) {
    float max = 0.0f;
    size_t lim = frames < 4096 ? frames : 4096;
    for (size_t i = 0; i < lim; i++) {
        float sample = data[i];
        if (sample < 0.0f) sample = -sample;
        if (sample > max) max = sample;
    }
    if (max >= 1.0f) return 32767;
    return (unsigned int)(max * 32768.0f);
}

/* Речь в очищенном канале. Пик 100 — это ещё не голос, а остаток тишины:
 * из-за порога 40 сырой микрофон так и не включался. */
#define SPEECH_PEAK 1500u

static void free_vqe_err(void *err) {
    typedef void (*err_free_fn)(void *);
    static err_free_fn free_err;
    static int ready;
    if (!err) return;
    if (!ready) {
        free_err = (err_free_fn)dlsym(RTLD_NEXT, "YandexVqeC_Error_Free");
        ready = 1;
    }
    if (free_err) free_err(err);
}

static float kept[4096];

static void keep(const float *data, size_t frames) {
    if (frames > 4096) frames = 4096;
    memcpy(kept, data, frames * sizeof(float));
}

static const float *louder_channel(void *engine, size_t *out_n, unsigned int *out_peak, int *out_kind) {
    size_t best_n = *out_n;
    unsigned int best_peak = *out_peak;
    int best_kind = -1;
    static const unsigned int kinds[] = {1, 0, 2, 3, 4, 5, 7, 8};
    for (size_t i = 0; i < sizeof kinds / sizeof kinds[0]; i++) {
        const float *data = NULL;
        size_t frames = 0;
        void *err = real_output(engine, kinds[i], 0, &data, &frames);
        if (err || !data || frames == 0 || frames > 4096) {
            free_vqe_err(err);
            continue;
        }
        unsigned int peak = sample_peak(data, frames);
        if (peak > best_peak) {
            keep(data, frames);
            best_n = frames;
            best_peak = peak;
            best_kind = (int)kinds[i];
        }
    }
    *out_n = best_n;
    *out_peak = best_peak;
    *out_kind = best_kind;
    return kept;
}

/* vqe_0 на Станции 2 тихий, пока Алиса сама не слушает. Берём канал громче и поднимаем его. */
static void send_audible(void *engine, const float *data, size_t frames) {
    typedef void *(*set_asr_fn)(void *, unsigned char);
    static set_asr_fn set_asr;
    static int asr_ready;
    static int asr_tries;
    static int locked_kind = -1;
    static int noted;
    unsigned int peak = sample_peak(data, frames);
    const float *send = data;
    size_t send_n = frames;
    unsigned int send_peak = peak;
    int kind = -1;
    if (peak < SPEECH_PEAK && engine && real_output) {
        if (!asr_ready) {
            set_asr = (set_asr_fn)dlsym(RTLD_NEXT, "YandexVqeC_SetASRMode");
            asr_ready = 1;
        }
        if (set_asr && asr_tries < 4) {
            free_vqe_err(set_asr(engine, 1));
            asr_tries++;
        }
        if (locked_kind >= 0) {
            const float *alt = NULL;
            size_t alt_n = 0;
            void *err = real_output(engine, (unsigned int)locked_kind, 0, &alt, &alt_n);
            if (!err && alt && alt_n > 0 && alt_n <= 4096) {
                unsigned int alt_peak = sample_peak(alt, alt_n);
                if (alt_peak > send_peak) {
                    keep(alt, alt_n);
                    send = kept;
                    send_n = alt_n;
                    send_peak = alt_peak;
                    kind = locked_kind;
                }
            } else {
                free_vqe_err(err);
            }
        }
        if (send_peak < SPEECH_PEAK) {
            size_t alt_n = send_n;
            unsigned int alt_peak = send_peak;
            int alt_kind = -1;
            keep(send, send_n);
            const float *alt = louder_channel(engine, &alt_n, &alt_peak, &alt_kind);
            if (alt_peak > send_peak) {
                send = alt;
                send_n = alt_n;
                send_peak = alt_peak;
                kind = alt_kind;
                if (kind >= 0 && alt_peak >= SPEECH_PEAK) locked_kind = kind;
            }
        }
        if (!noted && kind >= 0 && send_peak >= SPEECH_PEAK) {
            noted = 1;
            char line[64];
            int n = snprintf(line, sizeof line, "mic channel %d peak %u\n", kind, send_peak);
            if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
        }
    } else if (peak >= SPEECH_PEAK) {
        locked_kind = -1;
    }
    float boost = 1.0f;
    /* Пик ниже 400 — шум. Усиливать его в 30 раз нельзя: слово «Грок» тонет в фоне. */
    if (send_peak >= 400 && send_peak < 5000) {
        boost = 5000.0f / (float)send_peak;
        if (boost > 8.0f) boost = 8.0f;
    }
    send_pcm_dgram(sock, &dest, dest_len, send, send_n, gain * boost);
}

void *YandexVqeC_GetOutputChannelData(void *engine, unsigned int kind, unsigned int index,
                                      const float **data, size_t *frames) {
    int saved = errno;
    if (!real_output) {
        real_output = (vqe_output_fn)dlsym(RTLD_NEXT, "YandexVqeC_GetOutputChannelData");
        if (!real_output) _exit(2); /* без оригинала maind работать не может */
    }
    errno = saved;
    void *err = real_output(engine, kind, index, data, frames);
    saved = errno;

    if (!err && data && *data && frames && *frames > 0 && *frames <= 4096) {
        ensure_setup();
        if (active_proc) {
            __atomic_store_n(&vqe_seen, 1, __ATOMIC_RELAXED);
            note_channel(kind, index, *frames);
            if (kind == want_kind && index == want_index) {
                send_audible(engine, *data, *frames);
            } else if (raw_sock >= 0 && kind == 1 && index == 0) {
                send_pcm_dgram(raw_sock, &raw_dest, raw_dest_len, *data, *frames, 1.0f);
            }
        }
    }
    errno = saved;
    return err;
}

int snd_pcm_open(void **pcmp, const char *name, int stream, int mode) {
    int saved = errno;
    resolve_alsa_syms();
    if (!real_pcm_open) {
        errno = ENOSYS;
        return -ENOSYS;
    }
    errno = saved;
    int ret = real_pcm_open(pcmp, name, stream, mode);
    saved = errno;

    if (ret == 0 && stream == 1 && pcmp && *pcmp) {
        ensure_setup();
        if (active_proc && !__atomic_load_n(&vqe_seen, __ATOMIC_RELAXED)) {
            lock_alsa();
            struct alsa_slot *s = find_slot_locked(*pcmp, 1);
            if (s) {
                s->configured = 0;
                s->promoted = 0;
                s->grace_frames = 0;
            }
            unlock_alsa();

            static int open_logged;
            if (__atomic_fetch_add(&open_logged, 1, __ATOMIC_RELAXED) < 16) {
                char line[128];
                int n = snprintf(line, sizeof line, "alsa open name=%.64s stream=%d\n",
                                 name ? name : "", stream);
                if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
            }
        }
    }
    errno = saved;
    return ret;
}

int snd_pcm_hw_params(void *pcm, void *params) {
    int saved = errno;
    resolve_alsa_syms();
    if (!real_hw_params) {
        errno = ENOSYS;
        return -ENOSYS;
    }
    errno = saved;
    int ret = real_hw_params(pcm, params);
    saved = errno;

    if (ret == 0 && pcm && params) {
        ensure_setup();
        if (active_proc && !__atomic_load_n(&vqe_seen, __ATOMIC_RELAXED)) {
            int tracked = 0;
            lock_alsa();
            tracked = find_slot_locked(pcm, 0) != NULL;
            unlock_alsa();

            if (!tracked && real_pcm_stream && real_pcm_stream(pcm) == 1) {
                tracked = 1;
            }

            if (tracked) {
                unsigned int channels = 0, rate = 0;
                int format = -1, access = -1, dir = 0;
                int rc_ch = real_get_channels ? real_get_channels(params, &channels) : -1;
                int rc_fmt = real_get_format ? real_get_format(params, &format) : -1;
                int rc_rate = real_get_rate ? real_get_rate(params, &rate, &dir) : -1;
                if (rc_ch == 0 && rc_fmt == 0 && rc_rate == 0) {
                    if (alsa_supported(channels, format, rate)) {
                        if (real_get_access) (void)real_get_access(params, &access);
                        unsigned int pick = 0;
                        if (want_alsa_ch >= 0 && (unsigned int)want_alsa_ch < channels) {
                            pick = (unsigned int)want_alsa_ch;
                        } else if (channels == 1) {
                            pick = 0;
                        } else if (channels >= 7) {
                            pick = 6;
                        }
                        int promoted = (!has_vqe_symbol || force_alsa) ? 1 : 0;

                        lock_alsa();
                        struct alsa_slot *s = find_slot_locked(pcm, 1);
                        if (s) {
                            s->channels = channels;
                            s->format = format;
                            s->rate = rate;
                            s->access = access;
                            s->pick = pick;
                            s->promoted = promoted;
                            s->pkt_len = 0;
                            s->decim_sum = 0;
                            s->decim_cnt = 0;
                            s->grace_frames = 0;
                            s->stats_frames = 0;
                            s->stats_done = 0;
                            memset(s->ch_peak, 0, sizeof s->ch_peak);
                            s->configured = 1;
                        }
                        unlock_alsa();

                        char dline[144];
                        int dn = snprintf(dline, sizeof dline,
                                          "alsa hw ch=%u fmt=%d rate=%u acc=%d pick=%u promoted=%d\n",
                                          channels, format, rate, access, pick, promoted);
                        if (dn > 0) append_diag_line(dline, (size_t)dn < sizeof dline ? (size_t)dn : sizeof dline - 1);

                        if (promoted) {
                            char line[128];
                            int n = snprintf(line, sizeof line, "alsa ch=%u fmt=%d rate=%u acc=%d pick=%u\n",
                                             channels, format, rate, access, pick);
                            if (n > 0) append_seen_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
                        }
                    } else {
                        static int unsupported_logged;
                        if (!__atomic_exchange_n(&unsupported_logged, 1, __ATOMIC_ACQ_REL)) {
                            char line[128];
                            int n = snprintf(line, sizeof line, "alsa unsupported ch=%u fmt=%d rate=%u\n",
                                             channels, format, rate);
                            if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
                        }
                    }
                } else {
                    static int hw_err_logged;
                    if (!__atomic_exchange_n(&hw_err_logged, 1, __ATOMIC_ACQ_REL)) {
                        char line[128];
                        int n = snprintf(line, sizeof line, "alsa hw_params_err sym=%d%d%d rc=%d,%d,%d\n",
                                         real_get_channels != NULL, real_get_format != NULL, real_get_rate != NULL,
                                         rc_ch, rc_fmt, rc_rate);
                        if (n > 0) append_diag_line(line, (size_t)n < sizeof line ? (size_t)n : sizeof line - 1);
                    }
                }
            }
        }
    }
    errno = saved;
    return ret;
}

long snd_pcm_readi(void *pcm, void *buffer, unsigned long size) {
    int saved = errno;
    resolve_alsa_syms();
    if (!real_readi) {
        errno = ENOSYS;
        return -ENOSYS;
    }
    errno = saved;
    long ret = real_readi(pcm, buffer, size);
    saved = errno;

    if (ret > 0) {
        capture_alsa(pcm, buffer, NULL, ret);
    }
    errno = saved;
    return ret;
}

long snd_pcm_readn(void *pcm, void **bufs, unsigned long size) {
    int saved = errno;
    resolve_alsa_syms();
    if (!real_readn) {
        errno = ENOSYS;
        return -ENOSYS;
    }
    errno = saved;
    long ret = real_readn(pcm, bufs, size);
    saved = errno;

    if (ret > 0) {
        capture_alsa(pcm, NULL, (const void **)bufs, ret);
    }
    errno = saved;
    return ret;
}

int snd_pcm_close(void *pcm) {
    int saved = errno;
    resolve_alsa_syms();
    if (pcm) {
        lock_alsa();
        for (int i = 0; i < ALSA_SLOTS; i++) {
            if (alsa_slots[i].active && alsa_slots[i].pcm == pcm) {
                memset(&alsa_slots[i], 0, sizeof alsa_slots[i]);
            }
        }
        unlock_alsa();
    }
    if (!real_pcm_close) {
        errno = ENOSYS;
        return -ENOSYS;
    }
    errno = saved;
    return real_pcm_close(pcm);
}
