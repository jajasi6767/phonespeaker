"""Send alternating test tones to the PhoneSpeaker iPhone app over USB.

Usage: python3 tools/usb_test_sender.py [seconds] [udid]

macOS only as written: connects through /var/run/usbmuxd to app port 8766.
Defaults to 10 seconds and the first iPhone connected over USB. Supply a UDID
to choose a device. Open the app on the iPhone before running this script.
Uses only the Python standard library.
"""

import socket, struct, plistlib, json, math, time, sys
UDID = sys.argv[2].replace("-", "") if len(sys.argv) > 2 else ""; PORT = 8766
secs = float(sys.argv[1]) if len(sys.argv) > 1 else 10

def mux_request(sock, msg):
    body = plistlib.dumps({**msg, "ClientVersionString": "psr-test", "ProgName": "psr-test"})
    sock.sendall(struct.pack("<IIII", 16 + len(body), 1, 8, 1) + body)
    hdr = b""
    while len(hdr) < 16: hdr += sock.recv(16 - len(hdr))
    n = struct.unpack("<I", hdr[:4])[0] - 16; data = b""
    while len(data) < n: data += sock.recv(n - len(data))
    return plistlib.loads(data)

def mux_socket():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect("/var/run/usbmuxd"); return s

devs = mux_request(mux_socket(), {"MessageType": "ListDevices"})["DeviceList"]
usb = [d for d in devs if (not UDID or d["Properties"].get("SerialNumber", "").replace("-", "") == UDID) and d["Properties"].get("ConnectionType") == "USB"]
if not usb: sys.exit("No iPhone found over USB: " + str([(d["Properties"].get("SerialNumber"), d["Properties"].get("ConnectionType")) for d in devs]))
s = mux_socket()
r = mux_request(s, {"MessageType": "Connect", "DeviceID": usb[0]["DeviceID"], "PortNumber": socket.htons(PORT)})
if r.get("Number") != 0: sys.exit("usbmux connect failed: " + str(r))
print("connected over USB, device id", usb[0]["DeviceID"])

def send(t, p): s.sendall(struct.pack(">I", len(p) + 1) + bytes([t]) + p)
send(1, json.dumps({"rate": 48000, "ch": 2}).encode())
rate, n, ph = 48000, 480, 0; start = time.time(); i = 0
while time.time() - start < secs:
    f = 440 if int(time.time() - start) % 2 == 0 else 660
    fr = bytearray()
    for k in range(n):
        v = int(6000 * math.sin(2 * math.pi * f * (ph + k) / rate)); fr += struct.pack("<hh", v, v)
    ph += n; send(2, bytes(fr)); i += 1
    d = start + i * 0.01 - time.time()
    if d > 0: time.sleep(d)
print("sent", i, "messages"); s.close()
