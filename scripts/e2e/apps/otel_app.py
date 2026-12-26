# E2E OpenTelemetry chain (TRC-06, scripts/e2e.sh). One file, three roles, mounted from the ConfigMap otel-code into the
# derived image mimic-e2e-otel (the pinned python:3.13-slim plus the OpenTelemetry SDK and its instrumentations).
#
#   ROLE=client   every second, in a span "visit", GET http://$TARGET/orders/1 (urllib).
#   ROLE=shop     HTTP on port 8080 (WSGI). GET /orders/1 calls the unary gRPC method /pkg.Stock/Get on $TARGET.
#   ROLE=stock    gRPC on port 50051.
#
# The instrumentations of OpenTelemetry write and read the trace fields: this file does not know them. Each finished span
# is one JSON line on stdout. No collector is needed: the test joins the spans of the three logs.
import json
import os
import sys
import time
import urllib.request
from concurrent import futures

import grpc
from opentelemetry import trace
from opentelemetry.instrumentation.grpc import GrpcInstrumentorClient, GrpcInstrumentorServer
from opentelemetry.instrumentation.urllib import URLLibInstrumentor
from opentelemetry.instrumentation.wsgi import OpenTelemetryMiddleware
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import ConsoleSpanExporter, SimpleSpanProcessor

ROLE = os.environ["ROLE"]
TARGET = os.environ.get("TARGET", "")
METHOD = "/pkg.Stock/Get"


def line(span):
    return json.dumps({
        "app": ROLE,
        "trace": format(span.context.trace_id, "032x"),
        "span": format(span.context.span_id, "016x"),
        "parent": format(span.parent.span_id, "016x") if span.parent else None,
        "kind": span.kind.name,
        "status": span.status.status_code.name,
        "attributes": {k: v for k, v in span.attributes.items() if isinstance(v, (str, int))},
    }) + "\n"


provider = TracerProvider()
provider.add_span_processor(SimpleSpanProcessor(ConsoleSpanExporter(out=sys.stdout, formatter=line)))
trace.set_tracer_provider(provider)


def client():
    URLLibInstrumentor().instrument()
    tracer = trace.get_tracer("otel_app")
    while True:
        with tracer.start_as_current_span("visit"):
            try:
                urllib.request.urlopen(f"http://{TARGET}/orders/1", timeout=5).read()
            except OSError as error:
                print(f"call failed: {error}", file=sys.stderr, flush=True)
        time.sleep(1)


def shop():
    from socketserver import ThreadingMixIn
    from wsgiref.simple_server import WSGIRequestHandler, WSGIServer, make_server

    class Server(ThreadingMixIn, WSGIServer):
        daemon_threads = True

    class Quiet(WSGIRequestHandler):
        def log_message(self, *args):
            pass

    GrpcInstrumentorClient().instrument()
    stock_get = grpc.insecure_channel(TARGET).unary_unary(METHOD)

    def app(environ, start_response):
        try:
            # Field 1, the string "tea".
            body = json.dumps({"stock": stock_get(b"\x0a\x03tea", timeout=5).hex()}).encode()
            status = "200 OK"
        except grpc.RpcError as error:
            body, status = json.dumps({"error": error.code().name}).encode(), "502 Bad Gateway"
        start_response(status, [("Content-Type", "application/json"), ("Content-Length", str(len(body)))])
        return [body]

    make_server("0.0.0.0", 8080, OpenTelemetryMiddleware(app), Server, Quiet).serve_forever()


def stock():
    GrpcInstrumentorServer().instrument()
    server = grpc.server(futures.ThreadPoolExecutor(max_workers=4))
    # Field 1, the number 7.
    get = grpc.unary_unary_rpc_method_handler(lambda request, context: b"\x08\x07")
    server.add_generic_rpc_handlers((grpc.method_handlers_generic_handler("pkg.Stock", {"Get": get}),))
    server.add_insecure_port("0.0.0.0:50051")
    server.start()
    server.wait_for_termination()


{"client": client, "shop": shop, "stock": stock}[ROLE]()
