#include "RingBuffer.h"

#include <math.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

#define PSR_CACHELINE 64
#define PSR_FADE_FRAMES 64
#define PSR_MIN_CAPACITY 8192

struct PsrRingBuffer {
    /* Producer-owned cache line */
    _Alignas(PSR_CACHELINE) _Atomic(uint64_t) write_pos;
    _Atomic(uint64_t) discard_until_pos;
    _Atomic(uint64_t) last_pcm_ns;
    _Atomic(uint64_t) dropped_frames_prod;

    /* Consumer-owned cache line */
    _Alignas(PSR_CACHELINE) _Atomic(uint64_t) read_pos;
    _Atomic(uint64_t) underruns;
    _Atomic(uint64_t) dropped_frames_cons;
    _Atomic(int32_t) drift_ppm_scaled; /* ppm * 100 */

    /* Consumer-private DSP state (never touched by producer) */
    _Alignas(PSR_CACHELINE) double frac_pos;
    double ema_fill;
    double pi_integral;
    double rate;
    float last_l;
    float last_r;
    float fade_from_l;
    float fade_from_r;
    uint32_t fade_in_remaining;
    int32_t last_target_ms;
    bool priming;

    /* Control parameters (written by UI/network, read by producer/consumer) */
    _Alignas(PSR_CACHELINE) _Atomic(uint32_t) volume_bits;
    _Atomic(int32_t) target_ms;
    _Atomic(uint64_t) io_ns;

    /* Planar non-interleaved ring storage (immutable between configure calls) */
    _Alignas(PSR_CACHELINE) float *left;
    float *right;
    uint64_t capacity; /* always power of 2 */
    uint64_t mask;
};

static inline uint32_t float_to_bits(float v) {
    uint32_t bits;
    memcpy(&bits, &v, sizeof(bits));
    return bits;
}

static inline float bits_to_float(uint32_t bits) {
    float v;
    memcpy(&v, &bits, sizeof(v));
    return v;
}

static uint64_t next_pow2(uint64_t v) {
    if (v < PSR_MIN_CAPACITY) {
        return PSR_MIN_CAPACITY;
    }
    v--;
    v |= v >> 1;
    v |= v >> 2;
    v |= v >> 4;
    v |= v >> 8;
    v |= v >> 16;
    v |= v >> 32;
    return v + 1;
}

static void reset_consumer_dsp(PsrRingBuffer *ring) {
    ring->frac_pos = 0.0;
    ring->ema_fill = 0.0;
    ring->pi_integral = 0.0;
    ring->last_l = 0.0f;
    ring->last_r = 0.0f;
    ring->fade_from_l = 0.0f;
    ring->fade_from_r = 0.0f;
    ring->fade_in_remaining = 0;
    ring->last_target_ms = atomic_load_explicit(&ring->target_ms, memory_order_relaxed);
    ring->priming = true;
    atomic_store_explicit(&ring->drift_ppm_scaled, 0, memory_order_relaxed);
}

static bool allocate_storage(PsrRingBuffer *ring, double sample_rate) {
    if (!(sample_rate >= 8000.0 && sample_rate <= 192000.0)) {
        sample_rate = 48000.0;
    }
    uint64_t cap = next_pow2((uint64_t)(sample_rate * 2.0));
    float *new_l = (float *)calloc((size_t)cap, sizeof(float));
    float *new_r = (float *)calloc((size_t)cap, sizeof(float));
    if (!new_l || !new_r) {
        free(new_l);
        free(new_r);
        return false;
    }
    free(ring->left);
    free(ring->right);
    ring->left = new_l;
    ring->right = new_r;
    ring->capacity = cap;
    ring->mask = cap - 1;
    ring->rate = sample_rate;
    return true;
}

PsrRingBuffer * _Nullable psr_ring_create(double sample_rate) {
    PsrRingBuffer *ring = NULL;
    if (posix_memalign((void **)&ring, PSR_CACHELINE, sizeof(PsrRingBuffer)) != 0 || !ring) {
        return NULL;
    }
    memset(ring, 0, sizeof(PsrRingBuffer));

    atomic_init(&ring->write_pos, 0);
    atomic_init(&ring->discard_until_pos, 0);
    atomic_init(&ring->last_pcm_ns, 0);
    atomic_init(&ring->dropped_frames_prod, 0);

    atomic_init(&ring->read_pos, 0);
    atomic_init(&ring->underruns, 0);
    atomic_init(&ring->dropped_frames_cons, 0);
    atomic_init(&ring->drift_ppm_scaled, 0);

    atomic_init(&ring->volume_bits, float_to_bits(1.0f));
    atomic_init(&ring->target_ms, 20);
    atomic_init(&ring->io_ns, 5333333ULL);

    if (!allocate_storage(ring, sample_rate)) {
        free(ring);
        return NULL;
    }
    reset_consumer_dsp(ring);
    return ring;
}

void psr_ring_destroy(PsrRingBuffer * _Nullable ring) {
    if (!ring) {
        return;
    }
    free(ring->left);
    free(ring->right);
    free(ring);
}

void psr_ring_configure(PsrRingBuffer *ring, double sample_rate) {
    if (!ring) {
        return;
    }
    /* Caller stops AURemoteIO before calling psr_ring_configure */
    if (!allocate_storage(ring, sample_rate)) {
        return;
    }
    atomic_store_explicit(&ring->write_pos, 0, memory_order_relaxed);
    atomic_store_explicit(&ring->discard_until_pos, 0, memory_order_relaxed);
    atomic_store_explicit(&ring->read_pos, 0, memory_order_relaxed);
    atomic_store_explicit(&ring->dropped_frames_prod, 0, memory_order_relaxed);
    atomic_store_explicit(&ring->dropped_frames_cons, 0, memory_order_relaxed);
    atomic_store_explicit(&ring->underruns, 0, memory_order_relaxed);
    reset_consumer_dsp(ring);
}

void psr_ring_clear(PsrRingBuffer *ring) {
    if (!ring) {
        return;
    }
    /* Wait-free SPSC clear: producer advances discard_until_pos to write_pos */
    uint64_t wp = atomic_load_explicit(&ring->write_pos, memory_order_relaxed);
    atomic_store_explicit(&ring->discard_until_pos, wp, memory_order_release);
}

void psr_ring_set_controls(PsrRingBuffer *ring, float volume, int32_t target_ms) {
    if (!ring) {
        return;
    }
    if (volume < 0.0f) volume = 0.0f;
    if (volume > 1.0f) volume = 1.0f;
    if (target_ms < 5) target_ms = 5;
    if (target_ms > 200) target_ms = 200;

    atomic_store_explicit(&ring->volume_bits, float_to_bits(volume), memory_order_relaxed);
    atomic_store_explicit(&ring->target_ms, target_ms, memory_order_relaxed);
}

void psr_ring_set_io_duration(PsrRingBuffer *ring, double io_seconds) {
    if (!ring || !(io_seconds >= 0.0) || !isfinite(io_seconds)) {
        return;
    }
    uint64_t ns = (uint64_t)(io_seconds * 1e9);
    atomic_store_explicit(&ring->io_ns, ns, memory_order_relaxed);
}

void psr_ring_set_last_pcm_ns(PsrRingBuffer *ring, uint64_t now_ns) {
    if (!ring) {
        return;
    }
    atomic_store_explicit(&ring->last_pcm_ns, now_ns, memory_order_relaxed);
}

uint64_t psr_ring_get_last_pcm_ns(const PsrRingBuffer *ring) {
    if (!ring) {
        return 0;
    }
    return atomic_load_explicit(&((PsrRingBuffer *)ring)->last_pcm_ns, memory_order_relaxed);
}

static inline void convert_s16_to_planar(
    float * restrict dst_l,
    float * restrict dst_r,
    const uint8_t * restrict src,
    size_t count,
    int32_t channels)
{
    const float scale = 3.0517578125e-5f; /* 1.0f / 32768.0f */
    if (channels == 2) {
        const uint8_t *p = src;
        for (size_t i = 0; i < count; i++) {
            int16_t s_l, s_r;
            memcpy(&s_l, p, 2);
            memcpy(&s_r, p + 2, 2);
            dst_l[i] = (float)s_l * scale;
            dst_r[i] = (float)s_r * scale;
            p += 4;
        }
    } else {
        const uint8_t *p = src;
        for (size_t i = 0; i < count; i++) {
            int16_t s_m;
            memcpy(&s_m, p, 2);
            float v = (float)s_m * scale;
            dst_l[i] = v;
            dst_r[i] = v;
            p += 2;
        }
    }
}

void psr_ring_write_s16(PsrRingBuffer *ring, const uint8_t *data, size_t frame_count, int32_t channels) {
    if (!ring || !data || frame_count == 0 || (channels != 1 && channels != 2)) {
        return;
    }

    uint64_t wp = atomic_load_explicit(&ring->write_pos, memory_order_relaxed);
    uint64_t rp = atomic_load_explicit(&ring->read_pos, memory_order_acquire);
    uint64_t discard_until = atomic_load_explicit(&ring->discard_until_pos, memory_order_acquire);
    if (discard_until > rp) {
        rp = (discard_until < wp) ? discard_until : wp;
    }
    uint64_t cap = ring->capacity;
    uint64_t mask = ring->mask;

    uint64_t avail = (wp >= rp) ? (wp - rp) : 0;
    if (avail > cap) {
        avail = cap;
    }
    uint64_t free_space = cap - avail;

    /* Leave 4 guard frames for Catmull-Rom cubic lookahead */
    if (free_space <= 4) {
        atomic_fetch_add_explicit(&ring->dropped_frames_prod, frame_count, memory_order_relaxed);
        return;
    }
    uint64_t max_writable = free_space - 4;
    size_t to_write = frame_count;
    size_t skip_head = 0;
    if ((uint64_t)to_write > max_writable) {
        skip_head = to_write - (size_t)max_writable;
        to_write = (size_t)max_writable;
        atomic_fetch_add_explicit(&ring->dropped_frames_prod, skip_head, memory_order_relaxed);
    }

    float * restrict dst_l = ring->left;
    float * restrict dst_r = ring->right;
    const size_t frame_bytes = (size_t)channels * 2;
    const uint8_t *src = data + skip_head * frame_bytes;

    uint64_t idx = wp & mask;
    size_t remaining = to_write;
    while (remaining > 0) {
        size_t segment = (size_t)(cap - idx);
        if (segment > remaining) {
            segment = remaining;
        }
        convert_s16_to_planar(dst_l + idx, dst_r + idx, src, segment, channels);
        src += segment * frame_bytes;
        remaining -= segment;
        idx = 0;
    }

    atomic_store_explicit(&ring->write_pos, wp + (uint64_t)to_write, memory_order_release);
}

static inline float catmull_rom(float y0, float y1, float y2, float y3, float t) {
    float t2 = t * t;
    float t3 = t2 * t;
    return 0.5f * ((2.0f * y1) +
                   (-y0 + y2) * t +
                   (2.0f * y0 - 5.0f * y1 + 4.0f * y2 - y3) * t2 +
                   (-y0 + 3.0f * y1 - 3.0f * y2 + y3) * t3);
}

void psr_ring_render_planar(PsrRingBuffer *ring, uint32_t frame_count, float * restrict left_out, float * restrict right_out) {
    if (!ring || frame_count == 0 || !left_out || !right_out) {
        return;
    }

    uint64_t rp = atomic_load_explicit(&ring->read_pos, memory_order_relaxed);
    uint64_t wp = atomic_load_explicit(&ring->write_pos, memory_order_acquire);
    uint64_t discard_until = atomic_load_explicit(&ring->discard_until_pos, memory_order_acquire);

    if (discard_until > rp) {
        uint64_t new_rp = (discard_until <= wp) ? discard_until : wp;
        rp = new_rp;
        atomic_store_explicit(&ring->read_pos, rp, memory_order_release);
        reset_consumer_dsp(ring);
    }

    uint64_t avail = (wp >= rp) ? (wp - rp) : 0;
    const double rate = ring->rate;
    const uint64_t cap = ring->capacity;
    const uint64_t mask = ring->mask;
    const int32_t target_ms_val = atomic_load_explicit(&ring->target_ms, memory_order_relaxed);
    const double target_frames = (rate * (double)target_ms_val) / 1000.0;
    const uint64_t io_frames = atomic_load_explicit(&ring->io_ns, memory_order_relaxed);
    const double io_ms = (double)io_frames / 1e6;
    const float vol = bits_to_float(atomic_load_explicit(&ring->volume_bits, memory_order_relaxed));

    /* The 5 ms minimum target is honored directly. Only a hardware I/O slice
       longer than the requested target raises the effective floor, because a
       callback can only be filled if one full slice is buffered. */
    const double io_frames_at_rate = rate * ((double)io_frames / 1e9);
    const double effective_target_frames = fmax(target_frames, io_frames_at_rate * 1.5);
    const uint64_t priming_frames = (uint64_t)ceil(effective_target_frames);

    if (ring->priming) {
        if (avail >= priming_frames) {
            ring->priming = false;
            ring->last_target_ms = target_ms_val;
            ring->frac_pos = 0.0;
            ring->ema_fill = (double)avail;
            ring->pi_integral = 0.0;
            ring->fade_in_remaining = PSR_FADE_FRAMES;
            ring->fade_from_l = ring->last_l;
            ring->fade_from_r = ring->last_r;
        } else {
            memset(left_out, 0, (size_t)frame_count * sizeof(float));
            memset(right_out, 0, (size_t)frame_count * sizeof(float));
            return;
        }
    }

    const uint64_t target_u = (uint64_t)llround(effective_target_frames);

    if (target_ms_val != ring->last_target_ms) {
        const bool lowered = target_ms_val < ring->last_target_ms;
        ring->last_target_ms = target_ms_val;
        if (lowered && avail > target_u) {
            uint64_t drop = avail - target_u;
            ring->fade_from_l = ring->last_l;
            ring->fade_from_r = ring->last_r;
            rp += drop;
            avail -= drop;
            ring->frac_pos = 0.0;
            ring->ema_fill = (double)avail;
            ring->pi_integral = 0.0;
            ring->fade_in_remaining = PSR_FADE_FRAMES;
            atomic_fetch_add_explicit(&ring->dropped_frames_cons, drop, memory_order_relaxed);
        }
    }

    /* Strict bounded burst cap: target + max(5 ms, 2 * hardware slice). */
    const double effective_target_ms = (effective_target_frames * 1000.0) / rate;
    const double cap_ms = effective_target_ms + fmax(5.0, 2.0 * io_ms);
    const uint64_t cap_frames = (uint64_t)ceil((rate * cap_ms) / 1000.0);
    if (avail > cap_frames && avail > target_u) {
        uint64_t drop = avail - target_u;
        ring->fade_from_l = ring->last_l;
        ring->fade_from_r = ring->last_r;
        rp += drop;
        avail -= drop;
        ring->frac_pos = 0.0;
        ring->ema_fill = (double)avail;
        ring->pi_integral = 0.0;
        ring->fade_in_remaining = PSR_FADE_FRAMES;
        atomic_fetch_add_explicit(&ring->dropped_frames_cons, drop, memory_order_relaxed);
    }

    /* Clock drift PI controller with +/- 0.5 ms deadband */
    const double dt = (double)frame_count / rate;
    const double alpha = 1.0 - exp(-dt / 0.5); /* tau = 0.5 s */
    ring->ema_fill += alpha * (((double)avail - ring->frac_pos) - ring->ema_fill);

    const double deadband_frames = (rate * 0.5) / 1000.0;
    const double err = ring->ema_fill - effective_target_frames;
    double ratio = 1.0;

    if (fabs(err) > deadband_frames) {
        const double active_err = (err > 0.0) ? (err - deadband_frames) : (err + deadband_frames);
        const double kp = 0.8 / rate;
        const double ki = 0.10 / rate;
        ring->pi_integral += active_err * dt;
        if (ring->pi_integral > 2000.0) ring->pi_integral = 2000.0;
        if (ring->pi_integral < -2000.0) ring->pi_integral = -2000.0;
        ratio = 1.0 + kp * active_err + ki * ring->pi_integral;
        if (ratio > 1.002) ratio = 1.002;
        if (ratio < 0.998) ratio = 0.998;
    } else {
        ring->pi_integral *= 0.98;
        if (fabs(ring->pi_integral) < 1e-9) {
            ring->pi_integral = 0.0;
        }
    }

    atomic_store_explicit(&ring->drift_ppm_scaled, (int32_t)llround((ratio - 1.0) * 1e8), memory_order_relaxed);

    const float * restrict src_l = ring->left;
    const float * restrict src_r = ring->right;
    uint32_t rendered = 0;

    if (ratio == 1.0 && ring->frac_pos == 0.0) {
        /* Bit-exact zero-resampling fast path with contiguous wrap segments */
        uint32_t to_copy = (avail < (uint64_t)frame_count) ? (uint32_t)avail : frame_count;
        uint64_t idx = rp & mask;
        uint32_t done = 0;
        while (done < to_copy) {
            uint32_t segment = (uint32_t)(cap - idx);
            if (segment > to_copy - done) {
                segment = to_copy - done;
            }
            if (vol == 1.0f) {
                memcpy(left_out + done, src_l + idx, (size_t)segment * sizeof(float));
                memcpy(right_out + done, src_r + idx, (size_t)segment * sizeof(float));
            } else {
                const float * restrict sl = src_l + idx;
                const float * restrict sr = src_r + idx;
                float * restrict ol = left_out + done;
                float * restrict orr = right_out + done;
                for (uint32_t i = 0; i < segment; i++) {
                    ol[i] = sl[i] * vol;
                    orr[i] = sr[i] * vol;
                }
            }
            done += segment;
            idx = 0;
        }
        if (to_copy > 0) {
            ring->last_l = left_out[to_copy - 1];
            ring->last_r = right_out[to_copy - 1];
        }
        rp += to_copy;
        rendered = to_copy;
    } else {
        /* 4-point Catmull-Rom cubic interpolation for smooth clock drift tracking */
        double fpos = ring->frac_pos;
        uint64_t consumed = 0;
        for (uint32_t i = 0; i < frame_count; i++) {
            uint64_t idx_base = (uint64_t)fpos;
            if (idx_base + 3 >= avail) {
                break;
            }
            float t = (float)(fpos - (double)idx_base);
            uint64_t p1 = rp + idx_base;
            uint64_t p0 = (p1 > 0) ? (p1 - 1) : p1;
            uint64_t p2 = p1 + 1;
            uint64_t p3 = p1 + 2;

            float out_l = catmull_rom(src_l[p0 & mask], src_l[p1 & mask], src_l[p2 & mask], src_l[p3 & mask], t) * vol;
            float out_r = catmull_rom(src_r[p0 & mask], src_r[p1 & mask], src_r[p2 & mask], src_r[p3 & mask], t) * vol;

            left_out[i] = out_l;
            right_out[i] = out_r;
            ring->last_l = out_l;
            ring->last_r = out_r;

            fpos += ratio;
            rendered++;
        }
        consumed = (uint64_t)fpos;
        if (consumed > avail) {
            consumed = avail;
        }
        rp += consumed;
        ring->frac_pos = fpos - (double)consumed;
    }

    /* Smooth crossfade from the previous sample after priming or a buffer trim */
    if (ring->fade_in_remaining > 0 && rendered > 0) {
        uint32_t n = (rendered < ring->fade_in_remaining) ? rendered : ring->fade_in_remaining;
        uint32_t start_step = PSR_FADE_FRAMES - ring->fade_in_remaining;
        const float fl = ring->fade_from_l;
        const float fr = ring->fade_from_r;
        for (uint32_t i = 0; i < n; i++) {
            float g = (float)(start_step + i + 1) / (float)PSR_FADE_FRAMES;
            float inv = 1.0f - g;
            left_out[i] = fl * inv + left_out[i] * g;
            right_out[i] = fr * inv + right_out[i] * g;
        }
        ring->fade_in_remaining -= n;
        if (rendered <= n) {
            ring->last_l = left_out[rendered - 1];
            ring->last_r = right_out[rendered - 1];
        }
        if (ring->fade_in_remaining > 0) {
            ring->fade_from_l = ring->last_l;
            ring->fade_from_r = ring->last_r;
        } else {
            ring->fade_from_l = 0.0f;
            ring->fade_from_r = 0.0f;
        }
    }

    /* Underrun handling: smooth fade-out to zero, then re-enter priming */
    if (rendered < frame_count) {
        uint32_t rem = frame_count - rendered;
        uint32_t fade = (rem < PSR_FADE_FRAMES) ? rem : PSR_FADE_FRAMES;
        for (uint32_t i = 0; i < fade; i++) {
            float g = 1.0f - ((float)(i + 1) / (float)fade);
            left_out[rendered + i] = ring->last_l * g;
            right_out[rendered + i] = ring->last_r * g;
        }
        if (rem > fade) {
            memset(left_out + rendered + fade, 0, (size_t)(rem - fade) * sizeof(float));
            memset(right_out + rendered + fade, 0, (size_t)(rem - fade) * sizeof(float));
        }
        ring->last_l = 0.0f;
        ring->last_r = 0.0f;
        ring->priming = true;
        ring->frac_pos = 0.0;
        atomic_fetch_add_explicit(&ring->underruns, 1, memory_order_relaxed);
    }

    atomic_store_explicit(&ring->read_pos, rp, memory_order_release);
}
void psr_ring_get_stats(const PsrRingBuffer *ring, PsrAudioStats *out_stats) {
    if (!ring || !out_stats) {
        return;
    }
    PsrRingBuffer *r = (PsrRingBuffer *)ring;
    uint64_t wp = atomic_load_explicit(&r->write_pos, memory_order_acquire);
    uint64_t rp = atomic_load_explicit(&r->read_pos, memory_order_acquire);
    uint64_t avail = (wp >= rp) ? (wp - rp) : 0;
    double rate = (r->rate > 0.0) ? r->rate : 48000.0;

    uint64_t dropped = atomic_load_explicit(&r->dropped_frames_prod, memory_order_relaxed)
                     + atomic_load_explicit(&r->dropped_frames_cons, memory_order_relaxed);
    uint64_t underruns = atomic_load_explicit(&r->underruns, memory_order_relaxed);
    uint64_t io_ns = atomic_load_explicit(&r->io_ns, memory_order_relaxed);
    int32_t drift_scaled = atomic_load_explicit(&r->drift_ppm_scaled, memory_order_relaxed);

    out_stats->buffered_ms = ((double)avail * 1000.0) / rate;
    out_stats->io_ms = (double)io_ns / 1e6;
    out_stats->drift_ppm = (double)drift_scaled / 100.0;
    out_stats->dropped_ms = ((double)dropped * 1000.0) / rate;
    out_stats->underruns = underruns;
}

#ifdef __APPLE__
OSStatus psr_aurio_render_callback(
    void *inRefCon,
    AudioUnitRenderActionFlags *ioActionFlags,
    const AudioTimeStamp *inTimeStamp,
    UInt32 inBusNumber,
    UInt32 inNumberFrames,
    AudioBufferList * _Nullable ioData)
{
    (void)ioActionFlags;
    (void)inTimeStamp;
    (void)inBusNumber;

    if (!ioData || ioData->mNumberBuffers < 2) {
        return noErr;
    }

    float *left_out = (float *)ioData->mBuffers[0].mData;
    float *right_out = (float *)ioData->mBuffers[1].mData;
    if (!left_out || !right_out) {
        return noErr;
    }

    PsrRingBuffer *ring = (PsrRingBuffer *)inRefCon;
    if (!ring) {
        memset(left_out, 0, (size_t)inNumberFrames * sizeof(float));
        memset(right_out, 0, (size_t)inNumberFrames * sizeof(float));
        return noErr;
    }

    psr_ring_render_planar(ring, inNumberFrames, left_out, right_out);
    return noErr;
}
#endif
