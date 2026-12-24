import AVFoundation
import AudioToolbox
import Foundation
import SwiftUI

struct AudioStatistics {
    let bufferedMilliseconds: Double
    let targetMilliseconds: Double
    let ioMilliseconds: Double
    let driftPPM: Double
    let droppedMilliseconds: Double
    let underruns: UInt64
}

final class AudioPlayer: ObservableObject {
    @Published private(set) var issue: String?

    private let controlQueue = DispatchQueue(label: "com.phonespeaker.audio-control", qos: .userInteractive)
    private let ring: OpaquePointer
    private var audioUnit: AudioUnit?
    private var streamRate = 48_000.0
    private var streamChannels = 2
    private var isRunning = false
    private var sessionNeedsConfiguration = true
    private var retryScheduled = false
    private var observers: [NSObjectProtocol] = []

    init() {
        guard let created = psr_ring_create(48_000.0) else {
            fatalError("Failed to allocate PsrRingBuffer")
        }
        self.ring = created

        let defaults = UserDefaults.standard
        let volume = defaults.object(forKey: "volume") as? Double ?? 1.0
        let delay = defaults.object(forKey: "bufferMilliseconds") as? Double ?? 20.0
        setControls(volume: volume, bufferMilliseconds: delay)

        controlQueue.sync { ensureRunning() }

        let center = NotificationCenter.default
        observers.append(center.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: nil
        ) { [weak self] notification in
            guard let value = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
                  let type = AVAudioSession.InterruptionType(rawValue: value) else { return }
            if type == .began {
                self?.controlQueue.async { [weak self] in
                    self?.stopUnit()
                }
            } else if type == .ended {
                self?.scheduleEnsureRunning()
            }
        })
        observers.append(center.addObserver(
            forName: UIApplication.didBecomeActiveNotification, object: nil, queue: nil
        ) { [weak self] _ in
            self?.scheduleEnsureRunning()
        })
        observers.append(center.addObserver(
            forName: AVAudioSession.routeChangeNotification, object: nil, queue: nil
        ) { [weak self] _ in
            self?.scheduleEnsureRunning()
        })
        observers.append(center.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: nil
        ) { [weak self] _ in
            self?.controlQueue.async { [weak self] in
                guard let self else { return }
                self.disposeUnit()
                self.sessionNeedsConfiguration = true
                psr_ring_clear(self.ring)
                self.ensureRunning()
            }
        })
    }

    deinit {
        for observer in observers {
            NotificationCenter.default.removeObserver(observer)
        }
        controlQueue.sync {
            disposeUnit()
        }
        psr_ring_destroy(ring)
    }

    func configure(rate: Double, channels: Int) {
        controlQueue.sync {
            guard rate != streamRate || channels != streamChannels else { return }
            streamRate = rate
            streamChannels = channels
            disposeUnit()
            sessionNeedsConfiguration = true
            psr_ring_configure(ring, rate)
            ensureRunning()
        }
    }

    func connectionStarted() {
        scheduleEnsureRunning()
    }

    func appendPCMBytes(_ bytes: UnsafePointer<UInt8>, frameCount: Int, channels: Int) {
        guard frameCount > 0 else { return }
        psr_ring_write_s16(ring, bytes, frameCount, Int32(channels))
    }

    func recordPCM(at uptimeNanoseconds: UInt64) {
        psr_ring_set_last_pcm_ns(ring, uptimeNanoseconds)
    }

    func lastPCMTimeNanoseconds() -> UInt64 {
        psr_ring_get_last_pcm_ns(ring)
    }

    func clear() {
        psr_ring_clear(ring)
    }

    func setControls(volume: Double, bufferMilliseconds: Double) {
        let clampedVol = Float(min(1.0, max(0.0, volume)))
        let clampedDelay = Int32(min(200.0, max(5.0, bufferMilliseconds)).rounded())
        psr_ring_set_controls(ring, clampedVol, clampedDelay)
    }

    func statistics() -> AudioStatistics {
        var raw = PsrAudioStats()
        psr_ring_get_stats(ring, &raw)
        return AudioStatistics(
            bufferedMilliseconds: raw.buffered_ms,
            targetMilliseconds: raw.target_ms,
            ioMilliseconds: raw.io_ms,
            driftPPM: raw.drift_ppm,
            droppedMilliseconds: raw.dropped_ms,
            underruns: raw.underruns
        )
    }

    private func scheduleEnsureRunning() {
        controlQueue.async { [weak self] in self?.ensureRunning() }
    }

    private func ensureRunning() {
        dispatchPrecondition(condition: .onQueue(controlQueue))
        let session = AVAudioSession.sharedInstance()
        do {
            if sessionNeedsConfiguration {
                try session.setCategory(.playback, mode: .measurement, options: [])
                try session.setPreferredSampleRate(streamRate)
                try session.setPreferredIOBufferDuration(min(0.005, 32.0 / streamRate))
                sessionNeedsConfiguration = false
            }
            if !isRunning {
                try session.setActive(true)
                if audioUnit == nil {
                    try createAndInitializeUnit()
                }
                psr_ring_set_io_duration(ring, session.ioBufferDuration)
                let status = AudioOutputUnitStart(audioUnit!)
                if status != noErr {
                    throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                        NSLocalizedDescriptionKey: "AudioOutputUnitStart failed (\(status))."
                    ])
                }
                isRunning = true
            }
            psr_ring_set_io_duration(ring, session.ioBufferDuration)
            DispatchQueue.main.async { [weak self] in self?.issue = nil }
        } catch {
            let message = error.localizedDescription
            DispatchQueue.main.async { [weak self] in self?.issue = message }
            if !retryScheduled {
                retryScheduled = true
                controlQueue.asyncAfter(deadline: .now() + 1.0) { [weak self] in
                    guard let self else { return }
                    self.retryScheduled = false
                    self.ensureRunning()
                }
            }
        }
    }

    private func createAndInitializeUnit() throws {
        var desc = AudioComponentDescription(
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_RemoteIO,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0
        )
        guard let component = AudioComponentFindNext(nil, &desc) else {
            throw NSError(domain: "com.phonespeaker.audio", code: 2, userInfo: [
                NSLocalizedDescriptionKey: "RemoteIO audio component not found."
            ])
        }

        var unit: AudioUnit?
        var status = AudioComponentInstanceNew(component, &unit)
        guard status == noErr, let createdUnit = unit else {
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "AudioComponentInstanceNew failed (\(status))."
            ])
        }

        var enableOutput: UInt32 = 1
        status = AudioUnitSetProperty(
            createdUnit,
            kAudioOutputUnitProperty_EnableIO,
            kAudioUnitScope_Output,
            0,
            &enableOutput,
            UInt32(MemoryLayout<UInt32>.size)
        )
        if status != noErr {
            AudioComponentInstanceDispose(createdUnit)
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "EnableIO failed (\(status))."
            ])
        }

        var asbd = AudioStreamBasicDescription(
            mSampleRate: streamRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
            mBytesPerPacket: 4,
            mFramesPerPacket: 1,
            mBytesPerFrame: 4,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0
        )
        status = AudioUnitSetProperty(
            createdUnit,
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input,
            0,
            &asbd,
            UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        )
        if status != noErr {
            AudioComponentInstanceDispose(createdUnit)
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "StreamFormat failed (\(status))."
            ])
        }

        var maxFrames: UInt32 = 4096
        status = AudioUnitSetProperty(
            createdUnit,
            kAudioUnitProperty_MaximumFramesPerSlice,
            kAudioUnitScope_Global,
            0,
            &maxFrames,
            UInt32(MemoryLayout<UInt32>.size)
        )
        if status != noErr {
            AudioComponentInstanceDispose(createdUnit)
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "MaximumFramesPerSlice failed (\(status))."
            ])
        }

        var callbackStruct = AURenderCallbackStruct(
            inputProc: psr_aurio_render_callback,
            inputProcRefCon: UnsafeMutableRawPointer(ring)
        )
        status = AudioUnitSetProperty(
            createdUnit,
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            0,
            &callbackStruct,
            UInt32(MemoryLayout<AURenderCallbackStruct>.size)
        )
        if status != noErr {
            AudioComponentInstanceDispose(createdUnit)
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "SetRenderCallback failed (\(status))."
            ])
        }

        status = AudioUnitInitialize(createdUnit)
        if status != noErr {
            AudioComponentInstanceDispose(createdUnit)
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(status), userInfo: [
                NSLocalizedDescriptionKey: "AudioUnitInitialize failed (\(status))."
            ])
        }

        audioUnit = createdUnit
    }

    private func stopUnit() {
        guard isRunning, let unit = audioUnit else { return }
        AudioOutputUnitStop(unit)
        isRunning = false
    }

    private func disposeUnit() {
        guard let unit = audioUnit else { return }
        if isRunning {
            AudioOutputUnitStop(unit)
            isRunning = false
        }
        AudioUnitUninitialize(unit)
        AudioComponentInstanceDispose(unit)
        audioUnit = nil
    }
}
