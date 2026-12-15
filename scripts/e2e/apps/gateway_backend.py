# E2E backend of the mimic Gateway (#457, GW-63 to GW-65). Stdlib only, mounted from a ConfigMap into the pinned python image.
#
#   APP_NAME  the name the backend answers with (default "app")
#   PORT      listening port (default 8080)
#
# Every GET answers 200 JSON {"name": <APP_NAME>, "fields": <sorted lower-case names of the request fields received>}.
# Values are never answered or logged.
import http.server
import json
import os

NAME = os.environ.get("APP_NAME", "app")
PORT = int(os.environ.get("PORT", "8080"))


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        body = json.dumps({"name": NAME, "fields": sorted({k.lower() for k in self.headers.keys()})}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


http.server.ThreadingHTTPServer(("0.0.0.0", PORT), Handler).serve_forever()
