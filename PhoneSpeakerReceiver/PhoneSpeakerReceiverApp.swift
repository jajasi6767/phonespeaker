import SwiftUI

@main
struct PhoneSpeakerReceiverApp: App {
    @StateObject private var audio: AudioPlayer
    @StateObject private var server: AudioServer

    init() {
        let player = AudioPlayer()
        _audio = StateObject(wrappedValue: player)
        _server = StateObject(wrappedValue: AudioServer(audio: player))
    }

    var body: some Scene {
        WindowGroup {
            ContentView(server: server, audio: audio)
                .preferredColorScheme(.dark)
        }
    }
}
