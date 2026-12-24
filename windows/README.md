# PhoneSpeaker Windows sender

Captures what your PC is playing and sends it to the iPhone receiver app over the USB cable.
No Wi-Fi, hotspot, or SIM needed.

```text
PC audio (WASAPI loopback) -> PhoneSpeaker.exe -> Apple usbmux (127.0.0.1:27015) -> iPhone app (TCP :8766)
```

It also serves a small web player over Wi-Fi as a fallback (see [Wi-Fi fallback](#wi-fi-fallback)).

## 1. Install iTunes

Install **iTunes from [apple.com](https://www.apple.com/itunes/)**. It includes Apple Mobile Device Service,
which carries the connection over USB.

The **Apple Devices** app from the Microsoft Store also includes this service and works too.
It starts the service automatically when you log in.

## 2. Build

Double-click `build.cmd`, or run it from a terminal in this folder:

```bat
build.cmd
```

It uses the C# compiler that comes with Windows (.NET Framework 4.x), so there is nothing to download.
The result is `PhoneSpeaker.exe`. The web player page is built into the exe.

## 3. Run

1. Install the iPhone receiver app. See the [main README](../README.md).
2. Plug the iPhone into the PC, unlock it, and tap **Trust** if asked.
3. Open the **PC Speaker** app on the iPhone.
4. Run `PhoneSpeaker.exe` and keep its window open. Close the window to stop.

The window shows `[+] Connected: iPhone app over USB cable` when audio is flowing.
The sender retries every 0.5 seconds, so the order of steps 2–4 does not matter.
If the USB connection is not ready, the window says what is missing.

## Avoid the echo

PhoneSpeaker sends whatever the Windows **default output device** plays.
If that device also has speakers, you hear the sound twice.
Set the default output to a device that makes no sound, for example a virtual output device.
PhoneSpeaker follows changes to the default output automatically.

To capture one specific device instead of the default one:

```bat
PhoneSpeaker.exe --list
PhoneSpeaker.exe --device "part of the device name"
```

## Wi-Fi fallback

If the cable is not an option, connect the iPhone to the same network as the PC,
open Safari, and go to the address shown in the PhoneSpeaker window,
such as `http://<PC IP address>:8765`. Tap **Start**.
Allow PhoneSpeaker through Windows Firewall when Windows asks.
Use `--port` to choose a different port.

Wi-Fi has more delay than USB, and Safari stops playing when the screen locks.
Do not open the player page on the PC itself: the PC would record its own playback and loop.
PhoneSpeaker refuses connections from the PC to prevent this.

## Messages

| Message | What to do |
| --- | --- |
| `Apple's USB service isn't running` | Install iTunes, or open the Apple Devices app. Plug in and unlock the iPhone. |
| `no iPhone on the USB cable` | Plug in the iPhone, unlock it, and tap **Trust**. |
| `iPhone found. Open the PC Speaker app on it.` | Open the receiver app on the iPhone. |
| `Could not open port 8765` | PhoneSpeaker is probably already running. Close the other window, or use `--port`. |

## How it works

- **Capture:** WASAPI loopback in shared mode on the output device. Audio is downmixed to 16-bit stereo
  at the device's sample rate, usually 48000 Hz, and sent in 10 ms messages.
- **USB:** usbmux `ListDevices` picks the first USB-connected iPhone. A second usbmux connection sends
  `Connect` with `PortNumber` set to 8766 in network byte order. After that, the socket is a plain pipe to the app.
- **Protocol:** the receiver's [protocol](../README.md#protocol-write-your-own-sender): a 4-byte big-endian length,
  then a type byte (`1` = JSON format, `2` = PCM) and the payload.
