#ifndef PSR_RING_BUFFER_H
#define PSR_RING_BUFFER_H

#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>

#ifndef __clang__
#define _Nullable
#endif

#ifdef __APPLE__
#include <AudioToolbox/AudioToolbox.h>
#endif

#ifdef __cplusplus
extern "C" {
#endif

#ifdef __clang__
#pragma clang assume_nonnull begin
#endif

typedef struct PsrRingBuffer PsrRingBuffer;

typedef struct PsrAudioStats {
    double buffered_ms;
    double target_ms;
    double io_ms;
    double drift_ppm;
    double dropped_ms;
    uint64_t underruns;
} PsrAudioStats;

PsrRingBuffer * _Nullable psr_ring_create(double sample_rate);
void psr_ring_destroy(PsrRingBuffer * _Nullable ring);

void psr_ring_configure(PsrRingBuffer *ring, double sample_rate);
void psr_ring_clear(PsrRingBuffer *ring);

void psr_ring_set_controls(PsrRingBuffer *ring, float volume, int32_t target_ms);
void psr_ring_set_io_duration(PsrRingBuffer *ring, double io_seconds);

void psr_ring_set_last_pcm_ns(PsrRingBuffer *ring, uint64_t now_ns);
uint64_t psr_ring_get_last_pcm_ns(const PsrRingBuffer *ring);

void psr_ring_write_s16(PsrRingBuffer *ring, const uint8_t *data, size_t frame_count, int32_t channels);
void psr_ring_render_planar(PsrRingBuffer *ring, uint32_t frame_count, float *left_out, float *right_out);
void psr_ring_get_stats(const PsrRingBuffer *ring, PsrAudioStats *out_stats);

#ifdef __APPLE__
OSStatus psr_aurio_render_callback(
    void *inRefCon,
    AudioUnitRenderActionFlags *ioActionFlags,
    const AudioTimeStamp *inTimeStamp,
    UInt32 inBusNumber,
    UInt32 inNumberFrames,
    AudioBufferList * _Nullable ioData);
#endif

#ifdef __clang__
#pragma clang assume_nonnull end
#endif

#ifdef __cplusplus
}
#endif

#endif /* PSR_RING_BUFFER_H */
