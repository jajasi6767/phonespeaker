import Foundation
import Network
import SwiftUI

final class AudioServer: ObservableObject {
    static let listenPort: UInt16 = 8766
    private static let maxMessageSize = 1_048_576
    private static let scratchCapacity = 131_072

    @Published private(set) var isConnected = false
    @Published private(set) var streamRate: Double?
    @Published private(set) var streamChannels: Int?
    @Published private(set) var isPlaying = false

    private let audio: AudioPlayer
    private let queue = DispatchQueue(label: "com.phonespeaker.network", qos: .userInteractive)
    private var listener: NWListener?
    private var connection: NWConnection?

    private let scratchBuffer: UnsafeMutablePointer<UInt8>
    private var scratchCount = 0

    private var rate = 48_000.0
    private var channels = 2
    private var publishedRate: Double?
    private var publishedChannels: Int?

    init(audio: AudioPlayer) {
        self.audio = audio
        self.scratchBuffer = .allocate(capacity: Self.scratchCapacity)
        queue.async { [weak self] in self?.startListener() }
    }

    deinit {
        scratchBuffer.deallocate()
    }

    func refreshPlaybackStatus() {
        let lastPCMAt = audio.lastPCMTimeNanoseconds()
        let now = DispatchTime.now().uptimeNanoseconds
        let recent = lastPCMAt > 0 && now >= lastPCMAt && (now - lastPCMAt) < 500_000_000
        isPlaying = isConnected && recent
    }

    private func startListener() {
        guard listener == nil else { return }
        let parameters = NWParameters.tcp
        parameters.serviceClass = .interactiveVoice
        parameters.allowLocalEndpointReuse = true
        if let tcp = parameters.defaultProtocolStack.transportProtocol as? NWProtocolTCP.Options {
            tcp.noDelay = true
            tcp.enableKeepalive = true
            tcp.keepaliveIdle = 2
            tcp.keepaliveInterval = 1
            tcp.keepaliveCount = 3
        }
        do {
            guard let port = NWEndpoint.Port(rawValue: Self.listenPort) else { return }
            let newListener = try NWListener(using: parameters, on: port)
            listener = newListener
            newListener.newConnectionHandler = { [weak self] incoming in
                self?.accept(incoming)
            }
            newListener.stateUpdateHandler = { [weak self, weak newListener] state in
                guard let self, let newListener, self.listener === newListener else { return }
                if case .failed = state {
                    self.listener = nil
                    newListener.cancel()
                    self.retryListener()
                }
            }
            newListener.start(queue: queue)
        } catch {
            retryListener()
        }
    }

    private func retryListener() {
        queue.asyncAfter(deadline: .now() + 1) { [weak self] in self?.startListener() }
    }

    private func accept(_ incoming: NWConnection) {
        if let old = connection { end(old) }
        connection = incoming
        scratchCount = 0
        rate = 48_000
        channels = 2
        publishedRate = nil
        publishedChannels = nil
        audio.recordPCM(at: 0)
        audio.clear()
        audio.configure(rate: rate, channels: channels)
        audio.connectionStarted()

        incoming.stateUpdateHandler = { [weak self, weak incoming] state in
            guard let self, let incoming, self.connection === incoming else { return }
            switch state {
            case .ready:
                DispatchQueue.main.async { [weak self] in
                    self?.isConnected = true
                    self?.isPlaying = false
                }
            case .failed, .cancelled:
                self.end(incoming)
            default:
                break
            }
        }
        incoming.start(queue: queue)
        receive(incoming)
    }

    private func end(_ ended: NWConnection) {
        guard connection === ended else { return }
        connection = nil
        ended.cancel()
        scratchCount = 0
        audio.recordPCM(at: 0)
        audio.clear()
        DispatchQueue.main.async { [weak self] in
            self?.isConnected = false
            self?.streamRate = nil
            self?.streamChannels = nil
            self?.isPlaying = false
        }
    }

    private func receive(_ current: NWConnection) {
        current.receive(minimumIncompleteLength: 1, maximumLength: 16_384) {
            [weak self, weak current] data, _, isComplete, error in
            guard let self, let current, self.connection === current else { return }
            if let data, !data.isEmpty {
                guard self.processIncoming(data, from: current) else { return }
            }
            if isComplete || error != nil {
                self.end(current)
            } else {
                self.receive(current)
            }
        }
    }

    private func processIncoming(_ data: Data, from current: NWConnection) -> Bool {
        return data.withUnsafeBytes { raw -> Bool in
            guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return true }
            let count = raw.count

            // Zero-copy fast path when no partial frame is buffered in scratchBuffer
            if scratchCount == 0 {
                let consumed = parseBuffer(base, count: count, from: current)
                if consumed < 0 { return false }
                let remaining = count - consumed
                if remaining > 0 {
                    if remaining > Self.scratchCapacity {
                        end(current)
                        return false
                    }
                    scratchBuffer.update(from: base.advanced(by: consumed), count: remaining)
                    scratchCount = remaining
                }
                return true
            }

            // Append into preallocated scratchBuffer only when a TCP segment was split
            if scratchCount + count > Self.scratchCapacity {
                end(current)
                return false
            }
            scratchBuffer.advanced(by: scratchCount).update(from: base, count: count)
            scratchCount += count

            let consumed = parseBuffer(scratchBuffer, count: scratchCount, from: current)
            if consumed < 0 { return false }
            let remaining = scratchCount - consumed
            if remaining > 0 && consumed > 0 {
                memmove(scratchBuffer, scratchBuffer.advanced(by: consumed), remaining)
            }
            scratchCount = remaining
            return true
        }
    }

    private func parseBuffer(_ ptr: UnsafePointer<UInt8>, count: Int, from current: NWConnection) -> Int {
        var offset = 0
        var sawPCM = false

        while count - offset >= 4 {
            let length = Int(ptr[offset]) << 24
                | Int(ptr[offset + 1]) << 16
                | Int(ptr[offset + 2]) << 8
                | Int(ptr[offset + 3])

            guard length > 0, length <= Self.maxMessageSize else {
                end(current)
                return -1
            }
            guard count - offset - 4 >= length else { break }

            let type = ptr[offset + 4]
            let payloadPtr = ptr.advanced(by: offset + 5)
            let payloadLen = length - 1
            offset += 4 + length

            switch type {
            case 1:
                let payloadData = Data(bytes: payloadPtr, count: payloadLen)
                handleFormat(payloadData)
            case 2:
                let frameBytes = channels * 2
                let frames = payloadLen / frameBytes
                if frames > 0 {
                    audio.appendPCMBytes(payloadPtr, frameCount: frames, channels: channels)
                    sawPCM = true
                }
            default:
                break
            }
        }

        if sawPCM {
            audio.recordPCM(at: DispatchTime.now().uptimeNanoseconds)
            if publishedRate == nil { publishFormat() }
        }
        return offset
    }

    private func handleFormat(_ payload: Data) {
        guard let object = try? JSONSerialization.jsonObject(with: payload),
              let json = object as? [String: Any],
              let newRate = number(json["rate"]),
              newRate.isFinite, (8_000...192_000).contains(newRate) else { return }
        let newChannels: Double
        if let value = json["ch"] {
            guard let parsed = number(value) else { return }
            newChannels = parsed
        } else {
            newChannels = 2
        }
        guard newChannels == 1 || newChannels == 2 else { return }
        rate = newRate
        channels = Int(newChannels)
        audio.configure(rate: rate, channels: channels)
        publishFormat()
    }

    private func number(_ value: Any?) -> Double? {
        guard let value = value as? NSNumber,
              CFGetTypeID(value) != CFBooleanGetTypeID() else { return nil }
        return value.doubleValue
    }

    private func publishFormat() {
        guard publishedRate != rate || publishedChannels != channels else { return }
        let currentRate = rate
        let currentChannels = channels
        publishedRate = currentRate
        publishedChannels = currentChannels
        DispatchQueue.main.async { [weak self] in
            self?.streamRate = currentRate
            self?.streamChannels = currentChannels
        }
    }
}
