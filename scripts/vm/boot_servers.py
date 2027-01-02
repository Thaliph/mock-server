# The servers of scripts/vm/boot-guest.sh (#860). Stdlib only.
#   boot_servers.py controller <dir> <port>   a fake of the VM listener of the controller (spec §7.11), HTTPS
#   boot_servers.py app <port> <host>         the application of the VM
# The controller reads <dir>/mode (discovery or mock) and <dir>/token (the only bearer token that it accepts) for each
# request. It writes one JSON line per request: method, path, status. Never the token.
# The application calls http://<host>/ and https://<host>/ with the default trust of Python, which reads SSL_CERT_FILE:
# once at its start, with the path /first-call, then for each request, with the path of the request. The answer is
# "<HTTP result> <HTTPS result>": a status, or the name of the error.
import base64
import http.server
import json
import pathlib
import socket
import ssl
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request

ROLE = sys.argv[1]


def result(url):
    try:
        with urllib.request.urlopen(url, timeout=10) as answer:
            return str(answer.status)
    except urllib.error.HTTPError as error:
        return str(error.code)
    except urllib.error.URLError as error:
        return type(error.reason).__name__
    except OSError as error:
        return type(error).__name__


def call(path):
    return " ".join(result(f"{scheme}://{sys.argv[3]}{path}") for scheme in ("http", "https"))


def intermediate(public_key):
    """The certificate of the sidecar key, signed by <dir>/root.crt, as the controller answers it."""
    with tempfile.TemporaryDirectory() as tmp:
        key, extensions = pathlib.Path(tmp, "key.pem"), pathlib.Path(tmp, "ext")
        key.write_text(ssl.DER_cert_to_PEM_cert(base64.b64decode(public_key)).replace("CERTIFICATE", "PUBLIC KEY"))
        extensions.write_text("basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign\n"
                              "authorityKeyIdentifier=keyid\nsubjectKeyIdentifier=hash\n")
        return subprocess.run(
            ["openssl", "x509", "-new", "-force_pubkey", key, "-subj", "/CN=intermediate", "-days", "1",
             "-CA", DIR / "root.crt", "-CAkey", DIR / "root.key", "-extfile", extensions],
            check=True, capture_output=True, text=True).stdout


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body, headers=()):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def controller(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        mode, token = ((DIR / name).read_text().strip() for name in ("mode", "token"))
        path, headers = self.path.split("?")[0], [("Content-Type", "application/json")]
        status, answer = 404, {}
        if self.headers.get("Authorization") != f"Bearer {token}":
            status = 401
        elif path == "/v1/tls/intermediate":
            certificate = intermediate(json.loads(body)["public_key"])
            status, answer = 200, {"certificate": certificate, "root": (DIR / "root.crt").read_text()}
        elif path.endswith("/report"):
            status, answer = 200, {"applied": True}
        elif path.endswith("/egress"):
            status, answer = 200, {"format": 2, "authorities": {}}
            headers += [("ETag", f'"1-{mode}"'), ("Mimic-Mode", mode)]
            # Without the workload lists, the sidecar records nothing and decrypts nothing (spec §7.11, #887).
            headers += [(name, "") for name in ("Mimic-Mock-Passthrough", "Mimic-Tls-Exclude", "Mimic-Discovery-Redact")]
        print(json.dumps({"method": self.command, "path": path, "status": status}), flush=True)
        self.reply(status, json.dumps(answer).encode(), headers)

    def do_GET(self):
        if ROLE == "controller":
            self.controller()
        else:
            self.reply(200, call(self.path).encode() + b"\n")

    do_POST = do_GET


if ROLE == "controller":
    DIR = pathlib.Path(sys.argv[2])
    server = http.server.ThreadingHTTPServer(("0.0.0.0", int(sys.argv[3])), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(DIR / "controller.crt", DIR / "controller.key")
    server.socket = context.wrap_socket(server.socket, server_side=True)
else:
    print("first call:", call("/first-call"), flush=True)
    http.server.ThreadingHTTPServer.address_family = socket.AF_INET6  # "::" also takes IPv4
    server = http.server.ThreadingHTTPServer(("::", int(sys.argv[2])), Handler)
server.serve_forever()
