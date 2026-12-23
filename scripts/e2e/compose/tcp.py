# tcp.py: protocols that are not a plain HTTP exchange, with the standard library only (DCP-21, #585).
#   tcp.py serve                       port 3306: a server that speaks first, as MySQL does; port 8081: a WebSocket echo;
#                                      port 6380, with /tmp/tls.crt and /tmp/tls.key: an echo with TLS from the first byte
#   tcp.py first|ws|tls <host> [seconds]   a client: a message and its echo, a pause of <seconds>, and again on the same
#                                      connection. Prints "ok", the status of a refused WebSocket, or "fail <reason>".
import base64, hashlib, os, socket, socketserver, ssl, struct, sys, threading, time

HELLO = b"5.7.0-hello\n"


def accept(key):
    return base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())


class First(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(HELLO)
        for line in self.rfile:
            self.wfile.write(line)


class Tls(socketserver.StreamRequestHandler):
    def setup(self):
        context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        context.load_cert_chain("/tmp/tls.crt", "/tmp/tls.key")
        self.request = context.wrap_socket(self.request, server_side=True)
        super().setup()

    def handle(self):
        for line in self.rfile:
            self.wfile.write(line)


class WebSocket(socketserver.StreamRequestHandler):
    def handle(self):
        key = b""
        while (line := self.rfile.readline().strip()):
            name, _, value = line.partition(b":")
            if name.lower() == b"sec-websocket-key":
                key = value.strip()
        self.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                         b"Sec-WebSocket-Accept: " + accept(key) + b"\r\n\r\n")
        while head := self.rfile.read(2):  # short masked text frames only
            mask, data = self.rfile.read(4), self.rfile.read(head[1] & 127)
            self.wfile.write(head[:1] + bytes([len(data)]) + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = daemon_threads = True


def client(kind, host, pause):
    port = {"first": 3306, "ws": 8081, "tls": 6380}[kind]
    with socket.create_connection((host, port), 10) as conn:
        if kind == "tls":
            conn = ssl.create_default_context().wrap_socket(conn, server_hostname=host)
        stream = conn.makefile("rb")
        if kind == "first":
            if stream.readline() != HELLO:
                return "fail no greeting"
        elif kind == "ws":
            key = base64.b64encode(os.urandom(16))
            conn.sendall(b"GET /events HTTP/1.1\r\nHost: " + host.encode() + b":8081\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: " + key + b"\r\n\r\n")
            status = stream.readline().split()[1].decode()
            if status != "101":
                return status
            head = b"".join(iter(stream.readline, b"\r\n"))
            if accept(key) not in head:
                return "fail the key of the handshake"
        for text in (b"one\n", b"two\n"):
            if kind != "ws":
                conn.sendall(text)
                back = stream.readline()
            else:
                mask = os.urandom(4)
                conn.sendall(struct.pack("BB", 0x81, 0x80 | len(text)) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(text)))
                back = stream.read(2 + len(text))[2:]
            if back != text:
                return f"fail the echo {back!r}"
            if text == b"one\n":
                time.sleep(pause)
    return "ok"


if sys.argv[1] == "serve":
    threading.Thread(target=Server(("", 3306), First).serve_forever, daemon=True).start()
    if os.path.exists("/tmp/tls.key"):
        threading.Thread(target=Server(("", 6380), Tls).serve_forever, daemon=True).start()
    Server(("", 8081), WebSocket).serve_forever()
else:
    try:
        print(client(sys.argv[1], sys.argv[2], float(sys.argv[3]) if len(sys.argv) > 3 else 0))
    except (OSError, IndexError) as error:
        print("fail", error or type(error).__name__)
