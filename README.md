# PhoneSpeaker

<img src="docs/icon.png" alt="PhoneSpeaker icon" width="128">

Turn an old iPhone into a wired speaker for your PC. Free, open source, no subscription.

## Why

An old iPhone without a SIM cannot use Personal Hotspot, so USB tethering is out.
Wi-Fi adds delay. Paid apps exist, but this should be a simple job for a spare phone.

PhoneSpeaker uses Apple's own usbmux over a normal USB cable. Low delay, no network, no SIM.

## How it works

```text
PC audio -> sender -> usbmux (USB cable) -> iPhone app (TCP :8766) -> AVAudioEngine -> speaker
```

The sender captures PC audio and streams it as PCM. The iPhone buffers a little audio
and plays it through its speaker. usbmux carries the connection over USB without tethering.

## Features

- USB audio. No Wi-Fi, hotspot, or SIM needed.
- 20 ms jitter buffer by default on iPhone, adjustable from 5 to 200 ms. Total delay also depends on the sender and audio hardware.
- Keeps playing with the screen locked and the silent switch on.
- Auto-reconnect support. The receiver stays ready for the sender to reconnect.
- Live stats for buffered audio, underruns, and dropped audio.

## Status

- iPhone receiver: ✅ tested on iPhone 14 Pro (iOS 27) over USB. Also tested in the simulator.
- Rust low-latency sender: [`rust-sender/`](rust-sender/). Captures PipeWire output in-process (native `pw_stream`; `parec` fallback with `--backend parec`) and sends it over TCP/Wi-Fi or directly through usbmuxd over USB (`--usb`).
- Windows sender: [`windows/`](windows/). Captures PC audio with WASAPI loopback and sends it through Apple's usbmux service. Tested on Windows 11 over USB.
- macOS test tone sender: [`tools/usb_test_sender.py`](tools/usb_test_sender.py). Sends tones so you can check the USB connection.

The protocol below has everything you need to write your own sender.

## Install with Xcode

You need a Mac with Xcode and an iPhone running iOS 16 or later.

1. Copy the local signing template:

   ```sh
   cp Config/Local.xcconfig.example Config/Local.xcconfig
   ```

2. Edit `Config/Local.xcconfig`. Set `DEVELOPMENT_TEAM` to your Apple Developer team ID and `PRODUCT_BUNDLE_IDENTIFIER` to a unique bundle ID, such as `com.yourname.phonespeaker`. The local file is ignored by Git and overrides the shared defaults.
3. Open `PhoneSpeakerReceiver.xcodeproj` in Xcode. Add your Apple ID in Xcode's settings if needed. Select the **PhoneSpeakerReceiver** scheme.
4. Plug in your iPhone and trust the Mac if prompted. Turn on **Developer Mode** in Settings → Privacy & Security, and restart the phone if asked.
5. Select your iPhone as the run destination and press **Run**.
6. If prompted, trust the developer in Settings → General → VPN & Device Management. Open **PC Speaker** on the phone.

With a free Apple ID, the app expires after 7 days and needs to be installed again.
With a paid Apple Developer account, signing lasts up to 1 year.

## Install with Sideloadly / unsigned IPA

On a Mac with Xcode installed, run:

```sh
./build-ipa.sh
```

This creates `PhoneSpeakerReceiver.ipa` in the repo folder. Open it in Sideloadly,
choose your connected iPhone and Apple ID, then sign and install it.
The IPA is unsigned, so it needs signing before it can run on a device.
Enable Developer Mode and trust the developer if prompted, as described above.
Free Apple ID installs need refreshing every 7 days.

## Try it from a Mac

Plug in your iPhone, trust the Mac if prompted, and open the app. Then run:

```sh
python3 tools/usb_test_sender.py 10
```

You should hear a tone for 10 seconds, alternating between 440 and 660 Hz.
The script uses Python 3's standard library. It is macOS only as written.
If several iPhones are connected, pass a UDID as the second argument:

```sh
python3 tools/usb_test_sender.py 10 YOUR_IPHONE_UDID
```

This is a test tone sender. For real PC audio, use the [Windows sender](windows/).

## Protocol: write your own sender

Connect to **TCP port 8766 on the iPhone** through usbmux:

- **macOS:** use the Unix socket at `/var/run/usbmuxd`.
- **Windows:** use Apple Mobile Device Service at `127.0.0.1:27015`. It comes with iTunes from [apple.com](https://www.apple.com/itunes/).

Use usbmux to list USB devices and connect to port 8766 on the chosen device.
The macOS test sender shows the usbmux plist handshake, including the port in network byte order.
Once connected, send these messages on the resulting byte stream:

```text
4-byte big-endian UInt32 length N
N bytes: 1 type byte + payload
```

`N` includes the type byte, but not the four length bytes.
`N == 0` or `N > 1048576` closes the connection.
TCP may split a message across reads or combine several messages in one read.

| Type | Payload |
| --- | --- |
| `1` | UTF-8 JSON, for example `{"rate":48000,"ch":2}`. `rate` must be 8000–192000 Hz, inclusive. `ch` must be `1` or `2`; it defaults to `2` when omitted. |
| `2` | PCM: 16-bit signed little-endian samples, interleaved by channel. 2–5 ms of audio per message is recommended for lowest latency; 10 ms also works. |

Each connection starts at **48000 Hz, 2 channels**. Send a type 1 message before
audio if you use a different format. Invalid format messages are ignored.
A format change clears the audio buffer. Incomplete PCM sample frames at the end
of a type 2 payload are discarded. At 48000 Hz stereo, 10 ms is 480 frames,
or 1920 payload bytes (`N = 1921` including the type byte).

Other message types are ignored. **The newest connection wins:** a new sender
replaces the previous connection. A sender should reconnect after a USB disconnect.

## Tips

- Rust sender: `--backend auto` prefers native PipeWire capture and falls back to `parec`; `--backend pipewire` forces native capture; `--backend parec` uses the legacy capture path. Native capture avoids the helper process and pipe, and trims congestion in 64-frame crossfaded chunks instead of letting stale audio accumulate.
- Set the PC's output to a silent device that your sender can capture through WASAPI loopback. This avoids hearing an echo from both the PC and iPhone speakers.
- Lower the buffer for games. Raise it if you hear crackles or see underruns.
- The buffer setting is a jitter buffer, not a measurement of total audio delay.

## Project layout

```text
PhoneSpeakerReceiver/             iPhone app, Info.plist, and assets
PhoneSpeakerReceiver.xcodeproj/   Xcode project
Config/
  Base.xcconfig                  Shared defaults
  Local.xcconfig.example         Signing template
  Local.xcconfig                 Your signing values (ignored by Git)
docs/icon.png                    README icon
windows/                         Windows sender (PhoneSpeaker.exe source, build.cmd)
rust-sender/                     Rust Linux sender (native PipeWire + parec fallback, USB usbmuxd or TCP/Wi-Fi)
tools/
  usb_test_sender.py             macOS USB test tone sender
  make_icon.swift                1024px icon generator
build-ipa.sh                     Unsigned IPA build script
LICENSE                          MIT license
```

## Regenerating the icon

On macOS, generate the 1024 × 1024 icon with:

```sh
swift tools/make_icon.swift out.png
```

The output has an alpha channel. Flatten it to RGB before using it as the app icon.
For example, with Pillow installed:

```python
from PIL import Image

p = "out.png"
Image.open(p).convert("RGB").save(p)
```

Copy the RGB image to `PhoneSpeakerReceiver/Assets.xcassets/AppIcon.appiconset/AppIcon.png`.
Update the README preview with:

```sh
sips -z 256 256 PhoneSpeakerReceiver/Assets.xcassets/AppIcon.appiconset/AppIcon.png --out docs/icon.png
```

## License

[MIT](LICENSE). Copyright (c) 2026 İlham Babayev.
