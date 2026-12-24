// PhoneSpeaker Windows sender: captures what the PC is playing (WASAPI loopback) and sends it
//  - over the USB cable to the iPhone receiver app (Apple usbmux, iPhone TCP port 8766), and
//  - over Wi-Fi to a web page in Safari (WebSocket), as a fallback.
// No third-party code needed.
//
// Usage:  PhoneSpeaker.exe                     capture the default output device
//         PhoneSpeaker.exe --list              list output devices
//         PhoneSpeaker.exe --device "Speakers" capture a device whose name contains "Speakers"
//         PhoneSpeaker.exe --port 8765         choose the port of the Wi-Fi web page

using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Threading;

namespace PhoneSpeaker
{
    // ---------- Core Audio COM interop ----------

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
    class MMDeviceEnumeratorCom { }

    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceEnumerator
    {
        [PreserveSig] int EnumAudioEndpoints(int dataFlow, int stateMask, out IMMDeviceCollection devices);
        [PreserveSig] int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice device);
        [PreserveSig] int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);
        [PreserveSig] int RegisterEndpointNotificationCallback(IntPtr client);
        [PreserveSig] int UnregisterEndpointNotificationCallback(IntPtr client);
    }

    [ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceCollection
    {
        [PreserveSig] int GetCount(out int count);
        [PreserveSig] int Item(int index, out IMMDevice device);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDevice
    {
        [PreserveSig] int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object iface);
        [PreserveSig] int OpenPropertyStore(int stgmAccess, out IPropertyStore props);
        [PreserveSig] int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
        [PreserveSig] int GetState(out int state);
    }

    [StructLayout(LayoutKind.Sequential)]
    struct PROPERTYKEY { public Guid fmtid; public int pid; }

    [StructLayout(LayoutKind.Explicit, Size = 24)]
    struct PROPVARIANT { [FieldOffset(0)] public short vt; [FieldOffset(8)] public IntPtr p; }

    [ComImport, Guid("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore
    {
        [PreserveSig] int GetCount(out int count);
        [PreserveSig] int GetAt(int prop, out PROPERTYKEY key);
        [PreserveSig] int GetValue(ref PROPERTYKEY key, out PROPVARIANT value);
        [PreserveSig] int SetValue(ref PROPERTYKEY key, ref PROPVARIANT value);
        [PreserveSig] int Commit();
    }

    [ComImport, Guid("1CB9AD4C-DBFA-4c32-B178-C2F568A703B2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioClient
    {
        [PreserveSig] int Initialize(int shareMode, int streamFlags, long bufferDuration, long periodicity, IntPtr format, IntPtr sessionGuid);
        [PreserveSig] int GetBufferSize(out uint frames);
        [PreserveSig] int GetStreamLatency(out long latency);
        [PreserveSig] int GetCurrentPadding(out uint padding);
        [PreserveSig] int IsFormatSupported(int shareMode, IntPtr format, out IntPtr closest);
        [PreserveSig] int GetMixFormat(out IntPtr format);
        [PreserveSig] int GetDevicePeriod(out long defaultPeriod, out long minimumPeriod);
        [PreserveSig] int Start();
        [PreserveSig] int Stop();
        [PreserveSig] int Reset();
        [PreserveSig] int SetEventHandle(IntPtr handle);
        [PreserveSig] int GetService(ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object service);
    }

    [ComImport, Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioCaptureClient
    {
        [PreserveSig] int GetBuffer(out IntPtr data, out uint frames, out uint flags, out ulong devicePosition, out ulong qpcPosition);
        [PreserveSig] int ReleaseBuffer(uint frames);
        [PreserveSig] int GetNextPacketSize(out uint frames);
    }

    // ---------- Connected phone ----------

    class Client
    {
        public NetworkStream Stream;
        public string Name;
        public bool Usb;   // true: iPhone app over usbmux (length-prefixed), false: Safari (WebSocket)
        public volatile bool Closed;
        public readonly Queue<byte[]> Queue = new Queue<byte[]>();
        public readonly AutoResetEvent Signal = new AutoResetEvent(false);

        public void Enqueue(byte[] frame)
        {
            lock (Queue)
            {
                if (Queue.Count > 12) Queue.Dequeue(); // phone is too slow: drop oldest to cap latency
                Queue.Enqueue(frame);
            }
            Signal.Set();
        }
    }

    static class Program
    {
        const int eRender = 0, eConsole = 0, DEVICE_STATE_ACTIVE = 1, CLSCTX_ALL = 23;
        const int AUDCLNT_STREAMFLAGS_LOOPBACK = 0x00020000, AUDCLNT_BUFFERFLAGS_SILENT = 0x2;

        static readonly List<Client> clients = new List<Client>();
        static byte[] playerHtml;
        static volatile int currentRate = 48000;
        static string deviceFilter;

        [DllImport("ole32.dll")] static extern int PropVariantClear(ref PROPVARIANT pvar);
        [DllImport("winmm.dll")] static extern uint timeBeginPeriod(uint uPeriod);

        [MTAThread]
        static int Main(string[] args)
        {
            timeBeginPeriod(1);
            int port = 8765;
            for (int i = 0; i < args.Length; i++)
            {
                if (args[i] == "--list") { ListDevices(); return 0; }
                if (args[i] == "--device" && i + 1 < args.Length) deviceFilter = args[++i];
                else if (args[i] == "--port" && i + 1 < args.Length) port = int.Parse(args[++i]);
            }

            using (Stream s = Assembly.GetExecutingAssembly().GetManifestResourceStream("player.html"))
            using (var ms = new MemoryStream()) { s.CopyTo(ms); playerHtml = ms.ToArray(); }

            var listener = new TcpListener(IPAddress.Any, port);
            try { listener.Start(); }
            catch (SocketException e)
            {
                Console.WriteLine("Could not open port " + port + ": " + e.Message);
                Console.WriteLine("Is PhoneSpeaker already running? Try --port 8766.");
                return 1;
            }

            Console.WriteLine("PhoneSpeaker is running. Keep this window open; close it to stop.");
            Console.WriteLine();
            PrintUrls(port);
            Console.WriteLine();

            var capture = new Thread(CaptureLoop) { IsBackground = true };
            capture.Priority = ThreadPriority.AboveNormal;
            capture.Start();

            Console.WriteLine("USB cable: open the PC Speaker app on the iPhone; it connects by itself.");
            var usb = new Thread(UsbLoop) { IsBackground = true };
            usb.Priority = ThreadPriority.AboveNormal;
            usb.Start();

            while (true)
            {
                TcpClient tc = listener.AcceptTcpClient();
                var t = new Thread(HandleConnection) { IsBackground = true };
                t.Start(tc);
            }
        }

        static void PrintUrls(int port)
        {
            Console.WriteLine("On the iPhone, open Safari and go to:");
            bool any = false;
            foreach (NetworkInterface ni in NetworkInterface.GetAllNetworkInterfaces())
            {
                if (ni.OperationalStatus != OperationalStatus.Up || ni.NetworkInterfaceType == NetworkInterfaceType.Loopback) continue;
                foreach (UnicastIPAddressInformation a in ni.GetIPProperties().UnicastAddresses)
                {
                    if (a.Address.AddressFamily != AddressFamily.InterNetwork) continue;
                    string ip = a.Address.ToString();
                    if (ip.StartsWith("169.254.")) continue;
                    string note = ip.StartsWith("172.20.10.") ? "   <- iPhone USB cable (best)" : "   (" + ni.Name + ", same Wi-Fi/router)";
                    Console.WriteLine("   http://" + ip + ":" + port + note);
                    any = true;
                }
            }
            if (!any) Console.WriteLine("   (no network found - connect the iPhone by USB with Personal Hotspot on, or join the same Wi-Fi)");
        }

        // ---------- HTTP + WebSocket ----------

        static void HandleConnection(object state)
        {
            var tc = (TcpClient)state;
            try
            {
                tc.NoDelay = true;
                tc.Client.SendBufferSize = 4096;
                NetworkStream ns = tc.GetStream();
                ns.ReadTimeout = 10000;
                string head = ReadHead(ns);
                if (head == null) return;

                string[] lines = head.Split(new[] { "\r\n" }, StringSplitOptions.None);
                string[] first = lines[0].Split(' ');
                string path = (first.Length > 1 ? first[1] : "/").Split('?')[0];
                var headers = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                for (int i = 1; i < lines.Length; i++)
                {
                    int c = lines[i].IndexOf(':');
                    if (c > 0) headers[lines[i].Substring(0, c).Trim()] = lines[i].Substring(c + 1).Trim();
                }

                string upgrade, key;
                if (headers.TryGetValue("Upgrade", out upgrade) && upgrade.Equals("websocket", StringComparison.OrdinalIgnoreCase)
                    && headers.TryGetValue("Sec-WebSocket-Key", out key))
                {
                    string accept;
                    using (SHA1 sha = SHA1.Create())
                        accept = Convert.ToBase64String(sha.ComputeHash(Encoding.ASCII.GetBytes(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")));
                    WriteAscii(ns, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: " + accept + "\r\n\r\n");
                    ns.ReadTimeout = Timeout.Infinite;
                    RunClient(tc, ns);
                    return;
                }

                if (path == "/" || path == "/index.html")
                {
                    WriteAscii(ns, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: " + playerHtml.Length +
                                   "\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n");
                    ns.Write(playerHtml, 0, playerHtml.Length);
                }
                else
                {
                    byte[] body = Encoding.ASCII.GetBytes("Not found");
                    WriteAscii(ns, "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: " + body.Length + "\r\nConnection: close\r\n\r\n");
                    ns.Write(body, 0, body.Length);
                }
                ns.Flush();
            }
            catch (Exception) { }
            finally { tc.Close(); }
        }

        static string ReadHead(NetworkStream ns)
        {
            var buf = new List<byte>(1024);
            while (buf.Count < 16384)
            {
                int b = ns.ReadByte();
                if (b < 0) return null;
                buf.Add((byte)b);
                int n = buf.Count;
                if (n >= 4 && buf[n - 4] == 13 && buf[n - 3] == 10 && buf[n - 2] == 13 && buf[n - 1] == 10)
                    return Encoding.ASCII.GetString(buf.ToArray(), 0, n - 4);
            }
            return null;
        }

        static void WriteAscii(NetworkStream ns, string s)
        {
            byte[] b = Encoding.ASCII.GetBytes(s);
            ns.Write(b, 0, b.Length);
        }

        static void RunClient(TcpClient tc, NetworkStream ns)
        {
            if (IsThisPc(((IPEndPoint)tc.Client.RemoteEndPoint).Address))
            {
                // Playing on the PC itself would be recorded again and loop (echo).
                Console.WriteLine("Refused the player page opened on this PC (it would cause an echo loop).");
                byte[] msg = Frame(1, Encoding.UTF8.GetBytes("{\"error\":\"This page is open on the PC itself. Open it on the iPhone instead - playing it here causes an echo loop.\"}"));
                ns.Write(msg, 0, msg.Length);
                byte[] close = Frame(8, new byte[0]);
                ns.Write(close, 0, close.Length);
                return;
            }
            ServeClient(new Client { Stream = ns, Name = "Safari " + tc.Client.RemoteEndPoint });
        }

        // Sends audio to one connected phone until it goes away.
        static void ServeClient(Client c)
        {
            if (Thread.CurrentThread.Priority < ThreadPriority.AboveNormal)
                Thread.CurrentThread.Priority = ThreadPriority.AboveNormal;
            NetworkStream ns = c.Stream;
            Console.WriteLine("[+] Connected: " + c.Name);
            byte[] hello = Encoding.ASCII.GetBytes("{\"rate\":" + currentRate + ",\"ch\":2}");
            c.Enqueue(c.Usb ? UsbMessage(1, hello) : Frame(1, hello));
            lock (clients) clients.Add(c);

            var reader = new Thread(() => { if (c.Usb) UsbReadLoop(c); else ReadLoop(c); }) { IsBackground = true };
            reader.Start();
            try
            {
                while (!c.Closed)
                {
                    c.Signal.WaitOne(500);
                    while (true)
                    {
                        byte[] f = null;
                        lock (c.Queue) { if (c.Queue.Count > 0) f = c.Queue.Dequeue(); }
                        if (f == null) break;
                        ns.Write(f, 0, f.Length);
                    }
                }
            }
            catch (Exception) { }
            c.Closed = true;
            lock (clients) clients.Remove(c);
            Console.WriteLine("[-] Disconnected: " + c.Name);
        }

        static void ReadLoop(Client c)
        {
            try
            {
                NetworkStream ns = c.Stream;
                while (!c.Closed)
                {
                    byte[] h = ReadExact(ns, 2);
                    int op = h[0] & 0x0F;
                    bool masked = (h[1] & 0x80) != 0;
                    long len = h[1] & 0x7F;
                    if (len == 126) { byte[] e = ReadExact(ns, 2); len = (e[0] << 8) | e[1]; }
                    else if (len == 127) { byte[] e = ReadExact(ns, 8); len = 0; for (int i = 0; i < 8; i++) len = (len << 8) | e[i]; }
                    if (len > 65536) break;
                    byte[] mask = masked ? ReadExact(ns, 4) : null;
                    byte[] payload = ReadExact(ns, (int)len);
                    if (mask != null) for (int i = 0; i < payload.Length; i++) payload[i] ^= mask[i & 3];

                    if (op == 8) break;                                   // close
                    if (op == 9) c.Enqueue(Frame(10, payload));            // ping -> pong
                    else if (op == 1 && payload.Length > 0 && payload[0] == (byte)'p')
                        c.Enqueue(Frame(1, payload));                      // latency probe echo
                }
            }
            catch (Exception) { }
            c.Closed = true;
            c.Signal.Set();
        }

        static byte[] ReadExact(NetworkStream ns, int n)
        {
            var b = new byte[n];
            int got = 0;
            while (got < n)
            {
                int r = ns.Read(b, got, n - got);
                if (r <= 0) throw new IOException("closed");
                got += r;
            }
            return b;
        }

        static byte[] Frame(int opcode, byte[] payload)
        {
            int n = payload.Length;
            int hdr = n < 126 ? 2 : (n < 65536 ? 4 : 10);
            var f = new byte[hdr + n];
            f[0] = (byte)(0x80 | opcode);
            if (n < 126) f[1] = (byte)n;
            else if (n < 65536) { f[1] = 126; f[2] = (byte)(n >> 8); f[3] = (byte)n; }
            else { f[1] = 127; for (int i = 0; i < 8; i++) f[2 + i] = (byte)((long)n >> (56 - 8 * i)); }
            Buffer.BlockCopy(payload, 0, f, hdr, n);
            return f;
        }

        static bool IsThisPc(IPAddress a)
        {
            if (a.IsIPv4MappedToIPv6) a = a.MapToIPv4();
            if (IPAddress.IsLoopback(a)) return true;
            foreach (NetworkInterface ni in NetworkInterface.GetAllNetworkInterfaces())
                foreach (UnicastIPAddressInformation u in ni.GetIPProperties().UnicastAddresses)
                    if (u.Address.Equals(a)) return true;
            return false;
        }

        static bool HasClients() { lock (clients) return clients.Count > 0; }

        // type 1 = JSON text, type 2 = PCM. Each kind of client gets its own framing.
        static void Broadcast(int type, byte[] payload)
        {
            byte[] ws = null, usb = null;
            lock (clients)
                foreach (Client c in clients)
                {
                    if (c.Usb) { if (usb == null) usb = UsbMessage(type, payload); c.Enqueue(usb); }
                    else { if (ws == null) ws = Frame(type, payload); c.Enqueue(ws); }
                }
        }

        // ---------- USB cable: Apple usbmux -> iPhone receiver app ("PC Speaker") ----------

        const int ReceiverPort = 8766;

        // 4-byte big-endian length N, then N bytes: type byte + payload.
        static byte[] UsbMessage(int type, byte[] payload)
        {
            int n = payload.Length + 1;
            var m = new byte[4 + n];
            m[0] = (byte)(n >> 24); m[1] = (byte)(n >> 16); m[2] = (byte)(n >> 8); m[3] = (byte)n;
            m[4] = (byte)type;
            Buffer.BlockCopy(payload, 0, m, 5, payload.Length);
            return m;
        }

        static void UsbReadLoop(Client c)
        {
            try
            {
                var b = new byte[256];
                while (!c.Closed && c.Stream.Read(b, 0, b.Length) > 0) { }
            }
            catch (Exception) { }
            c.Closed = true;
            c.Signal.Set();
        }

        static void UsbLoop()
        {
            string last = null;
            while (true)
            {
                string status;
                try { status = UsbOnce(); }
                catch (Exception e) { status = "USB problem: " + e.Message; }
                if (status != last) { Console.WriteLine("USB: " + status); last = status; }
                Thread.Sleep(500);
            }
        }

        // Returns why there is no USB connection (or why it ended).
        static string UsbOnce()
        {
            var mux = new TcpClient();
            try
            {
                try { mux.Connect(IPAddress.Loopback, 27015); }
                catch (SocketException)
                {
                    return "Apple's USB service isn't running. Plug in the iPhone and unlock it; keep the Apple Devices app open (or install iTunes from apple.com).";
                }
                mux.NoDelay = true;
                mux.Client.SendBufferSize = 4096;
                NetworkStream ns = mux.GetStream();
                ns.ReadTimeout = 5000;

                MuxSend(ns, 1, MuxPlist("ListDevices", -1));
                var reply = MuxReceive(ns);
                long deviceId = -1;
                object listObj;
                if (reply != null && reply.TryGetValue("DeviceList", out listObj) && listObj is List<object>)
                {
                    foreach (object o in (List<object>)listObj)
                    {
                        var d = o as Dictionary<string, object>;
                        object propsObj;
                        if (d == null || !d.TryGetValue("Properties", out propsObj)) continue;
                        var props = propsObj as Dictionary<string, object>;
                        object type, id;
                        if (props != null && props.TryGetValue("ConnectionType", out type) && "USB".Equals(type)
                            && props.TryGetValue("DeviceID", out id))
                        { deviceId = Convert.ToInt64(id); break; }
                    }
                }
                if (deviceId < 0) return "no iPhone on the USB cable. Plug it in, unlock it, and tap Trust.";

                // Connect on a fresh usbmux connection, as Apple's own tools do.
                mux.Close();
                mux = new TcpClient();
                mux.Connect(IPAddress.Loopback, 27015);
                mux.NoDelay = true;
                mux.Client.SendBufferSize = 4096;
                ns = mux.GetStream();
                ns.ReadTimeout = 5000;
                MuxSend(ns, 2, MuxPlist("Connect", deviceId));
                var result = MuxReceive(ns);
                object num;
                long code = result != null && result.TryGetValue("Number", out num) ? Convert.ToInt64(num) : -1;
                if (code == 3) return "iPhone found. Open the PC Speaker app on it.";
                if (code != 0) return "iPhone found, but the USB connection was refused (code " + code + ").";

                // From here the socket is a plain pipe to the app on the iPhone.
                ns.ReadTimeout = Timeout.Infinite;
                ServeClient(new Client { Stream = ns, Name = "iPhone app over USB cable", Usb = true });
                return "iPhone app disconnected - waiting for it again.";
            }
            finally { mux.Close(); }
        }

        static string MuxPlist(string messageType, long deviceId)
        {
            var sb = new StringBuilder();
            sb.Append("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
            sb.Append("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
            sb.Append("<plist version=\"1.0\"><dict>");
            sb.Append("<key>MessageType</key><string>").Append(messageType).Append("</string>");
            sb.Append("<key>ClientVersionString</key><string>PhoneSpeaker</string>");
            sb.Append("<key>ProgName</key><string>PhoneSpeaker</string>");
            sb.Append("<key>kLibUSBMuxVersion</key><integer>3</integer>");
            if (deviceId >= 0)
            {
                int portBE = ((ReceiverPort & 0xFF) << 8) | ((ReceiverPort >> 8) & 0xFF); // htons(8766)
                sb.Append("<key>DeviceID</key><integer>").Append(deviceId).Append("</integer>");
                sb.Append("<key>PortNumber</key><integer>").Append(portBE).Append("</integer>");
            }
            sb.Append("</dict></plist>\n");
            return sb.ToString();
        }

        // usbmux header: length, version (1 = plist), message (8 = plist), tag; all little-endian.
        static void MuxSend(NetworkStream ns, int tag, string plist)
        {
            byte[] body = Encoding.UTF8.GetBytes(plist);
            var m = new byte[16 + body.Length];
            BitConverter.GetBytes(m.Length).CopyTo(m, 0);
            BitConverter.GetBytes(1).CopyTo(m, 4);
            BitConverter.GetBytes(8).CopyTo(m, 8);
            BitConverter.GetBytes(tag).CopyTo(m, 12);
            body.CopyTo(m, 16);
            ns.Write(m, 0, m.Length);
        }

        static Dictionary<string, object> MuxReceive(NetworkStream ns)
        {
            byte[] h = ReadExact(ns, 16);
            int len = BitConverter.ToInt32(h, 0);
            if (len < 16 || len > 1 << 20) throw new IOException("bad usbmux reply");
            byte[] body = ReadExact(ns, len - 16);
            var settings = new System.Xml.XmlReaderSettings { DtdProcessing = System.Xml.DtdProcessing.Ignore, XmlResolver = null };
            var doc = new System.Xml.XmlDocument { XmlResolver = null };
            using (var r = System.Xml.XmlReader.Create(new StringReader(Encoding.UTF8.GetString(body).TrimEnd('\0')), settings))
                doc.Load(r);
            System.Xml.XmlNode root = doc.DocumentElement;
            foreach (System.Xml.XmlNode n in root.ChildNodes)
                if (n.NodeType == System.Xml.XmlNodeType.Element) return PlistValue(n) as Dictionary<string, object>;
            return null;
        }

        static object PlistValue(System.Xml.XmlNode n)
        {
            switch (n.Name)
            {
                case "dict":
                    var d = new Dictionary<string, object>();
                    string key = null;
                    foreach (System.Xml.XmlNode ch in n.ChildNodes)
                    {
                        if (ch.NodeType != System.Xml.XmlNodeType.Element) continue;
                        if (ch.Name == "key") key = ch.InnerText;
                        else if (key != null) { d[key] = PlistValue(ch); key = null; }
                    }
                    return d;
                case "array":
                    var a = new List<object>();
                    foreach (System.Xml.XmlNode ch in n.ChildNodes)
                        if (ch.NodeType == System.Xml.XmlNodeType.Element) a.Add(PlistValue(ch));
                    return a;
                case "integer": return long.Parse(n.InnerText.Trim());
                case "true": return true;
                case "false": return false;
                case "data": return Convert.FromBase64String(n.InnerText.Trim());
                default: return n.InnerText;
            }
        }

        // ---------- Audio capture ----------

        static void Check(int hr, string what)
        {
            if (hr < 0) throw new COMException(what + " failed (0x" + hr.ToString("X8") + ")", hr);
        }

        static string FriendlyName(IMMDevice d)
        {
            IPropertyStore ps;
            if (d.OpenPropertyStore(0, out ps) < 0) return "?";
            var key = new PROPERTYKEY { fmtid = new Guid("a45c254e-df1c-4efd-8020-67d146a850e0"), pid = 14 };
            PROPVARIANT v;
            if (ps.GetValue(ref key, out v) < 0) return "?";
            string s = v.vt == 31 ? Marshal.PtrToStringUni(v.p) : "?";
            PropVariantClear(ref v);
            return s;
        }

        static string DefaultId(IMMDeviceEnumerator en)
        {
            IMMDevice d; string id;
            if (en.GetDefaultAudioEndpoint(eRender, eConsole, out d) < 0) return null;
            return d.GetId(out id) < 0 ? null : id;
        }

        static void ListDevices()
        {
            var en = (IMMDeviceEnumerator)new MMDeviceEnumeratorCom();
            string def = DefaultId(en);
            IMMDeviceCollection col;
            Check(en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE, out col), "EnumAudioEndpoints");
            int n; col.GetCount(out n);
            Console.WriteLine("Output devices (* = Windows default):");
            for (int i = 0; i < n; i++)
            {
                IMMDevice d; string id;
                col.Item(i, out d); d.GetId(out id);
                Console.WriteLine((id == def ? " * " : "   ") + FriendlyName(d));
            }
        }

        static IMMDevice FindDevice(IMMDeviceEnumerator en)
        {
            IMMDevice d;
            if (deviceFilter == null)
            {
                Check(en.GetDefaultAudioEndpoint(eRender, eConsole, out d), "GetDefaultAudioEndpoint");
                return d;
            }
            IMMDeviceCollection col;
            Check(en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE, out col), "EnumAudioEndpoints");
            int n; col.GetCount(out n);
            for (int i = 0; i < n; i++)
            {
                col.Item(i, out d);
                if (FriendlyName(d).IndexOf(deviceFilter, StringComparison.OrdinalIgnoreCase) >= 0) return d;
            }
            throw new Exception("no output device name contains \"" + deviceFilter + "\" (run with --list)");
        }

        static void CaptureLoop()
        {
            string lastError = null;
            while (true)
            {
                try { CaptureOnce(); lastError = null; }
                catch (Exception e)
                {
                    if (e.Message != lastError) Console.WriteLine("Audio capture problem: " + e.Message + " - retrying...");
                    lastError = e.Message;
                }
                Thread.Sleep(1000);
            }
        }

        static void CaptureOnce()
        {
            var en = (IMMDeviceEnumerator)new MMDeviceEnumeratorCom();
            IMMDevice dev = FindDevice(en);
            string devId; dev.GetId(out devId);

            Guid iidClient = typeof(IAudioClient).GUID;
            object o;
            Check(dev.Activate(ref iidClient, CLSCTX_ALL, IntPtr.Zero, out o), "Activate");
            var ac = (IAudioClient)o;

            IntPtr fmt;
            Check(ac.GetMixFormat(out fmt), "GetMixFormat");
            int tag = Marshal.ReadInt16(fmt, 0) & 0xFFFF;
            int ch = Marshal.ReadInt16(fmt, 2);
            int rate = Marshal.ReadInt32(fmt, 4);
            int block = Marshal.ReadInt16(fmt, 12);
            int bits = Marshal.ReadInt16(fmt, 14);
            bool isFloat = tag == 3;
            if (tag == 0xFFFE)
            {
                var g = new byte[16];
                Marshal.Copy(new IntPtr(fmt.ToInt64() + 24), g, 0, 16);
                isFloat = new Guid(g) == new Guid("00000003-0000-0010-8000-00aa00389b71");
            }
            // 0 requests the minimum shared-mode buffer size required by the audio engine.
            try { Check(ac.Initialize(0, AUDCLNT_STREAMFLAGS_LOOPBACK, 0, 0, fmt, IntPtr.Zero), "Initialize"); }
            finally { Marshal.FreeCoTaskMem(fmt); }

            Guid iidCapture = typeof(IAudioCaptureClient).GUID;
            Check(ac.GetService(ref iidCapture, out o), "GetService");
            var cc = (IAudioCaptureClient)o;

            currentRate = rate;
            Broadcast(1, Encoding.ASCII.GetBytes("{\"rate\":" + rate + ",\"ch\":2}"));
            Console.WriteLine("Sending the sound of: " + FriendlyName(dev) + "  (" + rate + " Hz, " + ch + " ch)");

            int chunkFrames = rate / 100;               // 10 ms per network packet
            var outBuf = new byte[chunkFrames * 4];      // 16-bit stereo
            int outFrames = 0;
            byte[] raw = new byte[0];
            int bps = bits / 8;
            int nextDeviceCheck = Environment.TickCount + 1000;

            Check(ac.Start(), "Start");
            try
            {
                while (true)
                {
                    uint packet;
                    Check(cc.GetNextPacketSize(out packet), "GetNextPacketSize");
                    if (packet == 0)
                    {
                        if (deviceFilter == null && Environment.TickCount - nextDeviceCheck >= 0)
                        {
                            nextDeviceCheck = Environment.TickCount + 1000;
                            if (DefaultId(en) != devId) { Console.WriteLine("Windows default output changed - switching."); return; }
                        }
                        Thread.Sleep(1);
                        continue;
                    }
                    while (packet > 0)
                    {
                        IntPtr data; uint frames, flags; ulong p1, p2;
                        Check(cc.GetBuffer(out data, out frames, out flags, out p1, out p2), "GetBuffer");
                        int bytes = (int)frames * block;
                        bool silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0;
                        if (raw.Length < bytes) raw = new byte[bytes];
                        if (!silent) Marshal.Copy(data, raw, 0, bytes);
                        Check(cc.ReleaseBuffer(frames), "ReleaseBuffer");

                        for (int f = 0; f < frames; f++)
                        {
                            float l = 0, r = 0;
                            if (!silent) Downmix(raw, f * block, ch, bits, bps, isFloat, out l, out r);
                            short sl = ToS16(l), sr = ToS16(r);
                            int k = outFrames * 4;
                            outBuf[k] = (byte)sl; outBuf[k + 1] = (byte)(sl >> 8);
                            outBuf[k + 2] = (byte)sr; outBuf[k + 3] = (byte)(sr >> 8);
                            if (++outFrames == chunkFrames)
                            {
                                if (HasClients()) Broadcast(2, outBuf);
                                outFrames = 0;
                            }
                        }
                        Check(cc.GetNextPacketSize(out packet), "GetNextPacketSize");
                    }
                }
            }
            finally { ac.Stop(); }
        }

        static float Sample(byte[] b, int off, int bits, bool isFloat)
        {
            if (isFloat) return bits == 64 ? (float)BitConverter.ToDouble(b, off) : BitConverter.ToSingle(b, off);
            switch (bits)
            {
                case 16: return BitConverter.ToInt16(b, off) / 32768f;
                case 24: return (((b[off] | (b[off + 1] << 8) | (b[off + 2] << 16)) << 8) >> 8) / 8388608f;
                case 32: return BitConverter.ToInt32(b, off) / 2147483648f;
                case 8: return (b[off] - 128) / 128f;
            }
            return 0;
        }

        // Standard channel order: FL FR FC LFE BL BR SL SR (quad: FL FR BL BR).
        static void Downmix(byte[] b, int off, int ch, int bits, int bps, bool isFloat, out float l, out float r)
        {
            l = Sample(b, off, bits, isFloat);
            if (ch == 1) { r = l; return; }
            r = Sample(b, off + bps, bits, isFloat);
            const float k = 0.7071f;
            if (ch == 4)
            {
                l += k * Sample(b, off + 2 * bps, bits, isFloat);
                r += k * Sample(b, off + 3 * bps, bits, isFloat);
            }
            else if (ch >= 3)
            {
                float c = k * Sample(b, off + 2 * bps, bits, isFloat);
                l += c; r += c;
                if (ch >= 6) { l += k * Sample(b, off + 4 * bps, bits, isFloat); r += k * Sample(b, off + 5 * bps, bits, isFloat); }
                if (ch >= 8) { l += k * Sample(b, off + 6 * bps, bits, isFloat); r += k * Sample(b, off + 7 * bps, bits, isFloat); }
            }
        }

        static short ToS16(float v)
        {
            if (v > 1f) v = 1f; else if (v < -1f) v = -1f;
            return (short)(v * 32767f);
        }
    }
}
