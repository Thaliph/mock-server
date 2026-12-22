# The servers of scripts/e2e-vm.sh (VM-13, VM-14): the app of the VM, and the provider in the cluster. Stdlib only.
#   vm_server.py <port>... [--tls <port> <cert> <key>]
# 200 with the body "ok" for any GET. One JSON line per request: method, path, port. Never headers or bodies.
import http.server
import json
import ssl
import sys
import threading


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        body = b"ok\n"
        print(json.dumps({"method": self.command, "path": self.path.split("?")[0],
                          "port": self.server.server_address[1]}), flush=True)
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def server(port, context=None):
    httpd = http.server.ThreadingHTTPServer(("0.0.0.0", port), Handler)
    if context:
        httpd.socket = context.wrap_socket(httpd.socket, server_side=True)
    return httpd


args, tls = sys.argv[1:], None
if "--tls" in args:
    i = args.index("--tls")
    args, tls = args[:i], args[i + 1:]
servers = [server(int(p)) for p in args]
if tls:
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(tls[1], tls[2])
    servers.append(server(int(tls[0]), context))
for httpd in servers[1:]:
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
servers[0].serve_forever()
