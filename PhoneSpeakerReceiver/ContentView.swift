import SwiftUI

private final class PlaybackMeter: ObservableObject {
    @Published var statistics = AudioStatistics(
        bufferedMilliseconds: 0,
        targetMilliseconds: 8,
        ioMilliseconds: 5.33,
        driftPPM: 0,
        droppedMilliseconds: 0,
        underruns: 0
    )
    private var timer: Timer?

    deinit { timer?.invalidate() }

    func start(audio: AudioPlayer, server: AudioServer) {
        guard timer == nil else { return }
        server.refreshPlaybackStatus()
        let timer = Timer(timeInterval: 0.25, repeats: true) { [weak self, weak audio, weak server] _ in
            guard let self, let audio, let server else { return }
            server.refreshPlaybackStatus()
            self.statistics = audio.statistics()
        }
        self.timer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }
}

struct ContentView: View {
    @ObservedObject var server: AudioServer
    @ObservedObject var audio: AudioPlayer
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage("volume") private var volume = 1.0
    @AppStorage("bufferMilliseconds") private var bufferMilliseconds = 20.0
    @StateObject private var meter = PlaybackMeter()

    private var status: String {
        guard server.isConnected else { return "Waiting for PC…" }
        return server.isPlaying ? "Playing" : "Connected"
    }

    private var format: String {
        guard let rate = server.streamRate, let channels = server.streamChannels else { return "—" }
        let rateText = String(format: "%.0f", rate)
        return "\(rateText) Hz · \(channels) ch"
    }

    private var telemetryText: String {
        let buf = Int(meter.statistics.bufferedMilliseconds.rounded())
        let target = String(format: "%.1f", meter.statistics.targetMilliseconds)
        let io = String(format: "%.2f", meter.statistics.ioMilliseconds)
        let drift = Int(meter.statistics.driftPPM.rounded())
        let dropped = Int(meter.statistics.droppedMilliseconds.rounded())
        return "Buffered: \(buf) ms · Target: \(target) ms · IO: \(io) ms · Drift: \(drift) ppm · Underruns: \(meter.statistics.underruns) · Dropped: \(dropped) ms"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 32) {
            Spacer()
            VStack(alignment: .leading, spacing: 12) {
                Image(systemName: "hifispeaker.fill")
                    .font(.system(size: 36))
                    .foregroundColor(.accentColor)
                    .accessibilityHidden(true)
                Text(status)
                    .font(.largeTitle.bold())
                    .accessibilityAddTraits(.updatesFrequently)
                Text(verbatim: "USB port \(AudioServer.listenPort)")
                    .foregroundColor(.secondary)
                Text(format)
                    .foregroundColor(.secondary)
            }
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("Volume")
                    Spacer()
                    Text("\(Int((volume * 100).rounded()))%")
                        .foregroundColor(.secondary)
                }
                Slider(value: $volume, in: 0...1)
                    .accessibilityLabel("Volume")
            }
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("Delay buffer")
                    Spacer()
                    Text("\(Int(bufferMilliseconds)) ms")
                        .foregroundColor(.secondary)
                }
                Slider(value: $bufferMilliseconds, in: 5...200, step: 5)
                    .accessibilityLabel("Delay buffer")
                    .accessibilityValue("\(Int(bufferMilliseconds)) milliseconds")
                if bufferMilliseconds <= 5 {
                    Text("At 5 ms, audio can drop out if the sender sends chunks of 8 ms or more. Lower --chunk-ms on the sender or raise this buffer.")
                        .font(.footnote)
                        .foregroundColor(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Text(telemetryText)
                .font(.footnote)
                .foregroundColor(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if let issue = audio.issue {
                Text("Audio: \(issue)")
                    .font(.footnote)
                    .foregroundColor(.orange)
            }
            Spacer()
        }
        .padding(28)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color.black)
        .onAppear {
            applyControls()
            meter.start(audio: audio, server: server)
            UIApplication.shared.isIdleTimerDisabled = scenePhase == .active
        }
        .onDisappear {
            meter.stop()
            UIApplication.shared.isIdleTimerDisabled = false
        }
        .onChange(of: scenePhase) { phase in
            UIApplication.shared.isIdleTimerDisabled = phase == .active
        }
        .onChange(of: volume) { _ in applyControls() }
        .onChange(of: bufferMilliseconds) { _ in applyControls() }
    }

    private func applyControls() {
        audio.setControls(volume: volume, bufferMilliseconds: bufferMilliseconds)
    }
}
