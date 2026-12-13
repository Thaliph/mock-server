# E2E gRPC pair (GRP-28, scripts/e2e.sh). One file, two roles, mounted from the ConfigMap grpc-code into
# the derived image mimic-e2e-grpc (the pinned python:3.13-slim plus grpcio): no protobuf compiler, the
# messages are written and read by hand, which is all a gRPC client and server need to do.
#
#   ROLE=server   B: unary pkg.Users/Get on PORT (default 50051). When REFLECT=1 (GRP-63), enables
#                 grpcio-reflection (v1alpha) with descriptors built at run time.
#   ROLE=client   A: every second, a unary pkg.Users/Get to TARGET with {1: "ann", 2: $REQUEST_JWT} and
#                 Watch; or when REQUEST_PASSWORD is set (GRP-63), Get with {1: "ann", 2: $REQUEST_PASSWORD}.
#
# Each call writes one JSON access line to stdout (app, role, method, status), never a message or metadata. A client
# line also says whether the answer is the recorded message in full, with the placeholder `mimic-token` in the place of
# the token (`mocked`, GRP-35): the server of the e2e sends a real token, which only a mock replaces. A Watch line of the client also holds the
# numbers of the messages in the order they came (`order`) and the time from the first to the last (`span_ms`).
import json
import os
import sys
import time
from concurrent import futures

import grpc

ROLE = os.environ["ROLE"]
NAME = os.environ.get("APP_NAME", ROLE)
PORT = int(os.environ.get("PORT", "50051"))
METHOD = "/pkg.Users/Get"
WATCH = "/pkg.Users/Watch"
STEP_SECONDS = 0.2
PLACEHOLDER = "mimic-token"


def varint(n):
    out = bytearray()
    while True:
        byte = n & 0x7F
        n >>= 7
        out.append(byte | (0x80 if n else 0))
        if not n:
            return bytes(out)


def string(number, text):
    data = text.encode()
    return varint(number << 3 | 2) + varint(len(data)) + data


def message(number, inner):
    return varint(number << 3 | 2) + varint(len(inner)) + inner


# What a mock replays of the answers of the server (GRP-35): every field of the recorded message, byte for byte, the real
# token replaced by its placeholder. A server answer holds the real token, so it never equals these.
REPLAYED_GET = string(1, "ann") + string(2, PLACEHOLDER) + message(3, varint(1 << 3 | 0) + varint(7))
REPLAYED_WATCH = [varint(1 << 3 | 0) + varint(n) + (string(2, PLACEHOLDER) if n == 3 else b"") for n in range(1, 6)]


def log(status, mocked=None, method=METHOD, **extra):
    line = {"app": NAME, "role": ROLE, "method": method, "status": status}
    if mocked is not None:
        line["mocked"] = mocked
    line.update(extra)
    print(json.dumps(line), flush=True)


def register_users_descriptor():
    from google.protobuf import descriptor_pb2, descriptor_pool

    fdp = descriptor_pb2.FileDescriptorProto()
    fdp.name = "users.proto"
    fdp.package = "pkg"

    req = fdp.message_type.add()
    req.name = "GetRequest"
    for num, name in [(1, "name"), (2, "password")]:
        f = req.field.add()
        f.name = name
        f.number = num
        f.label = descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL
        f.type = descriptor_pb2.FieldDescriptorProto.TYPE_STRING

    addr = fdp.message_type.add()
    addr.name = "Address"
    a1 = addr.field.add()
    a1.name = "zip"
    a1.number = 1
    a1.label = descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL
    a1.type = descriptor_pb2.FieldDescriptorProto.TYPE_INT64

    resp = fdp.message_type.add()
    resp.name = "GetReply"
    for num, name, ftype, tname in [
        (1, "name", descriptor_pb2.FieldDescriptorProto.TYPE_STRING, None),
        (2, "token", descriptor_pb2.FieldDescriptorProto.TYPE_STRING, None),
        (3, "address", descriptor_pb2.FieldDescriptorProto.TYPE_MESSAGE, ".pkg.Address"),
    ]:
        f = resp.field.add()
        f.name = name
        f.number = num
        f.label = descriptor_pb2.FieldDescriptorProto.LABEL_OPTIONAL
        f.type = ftype
        if tname:
            f.type_name = tname

    svc = fdp.service.add()
    svc.name = "Users"
    m = svc.method.add()
    m.name = "Get"
    m.input_type = ".pkg.GetRequest"
    m.output_type = ".pkg.GetReply"

    descriptor_pool.Default().AddSerializedFile(fdp.SerializeToString())


def serve():
    token = os.environ.get("RESPONSE_TOKEN", "ok")
    answer = string(1, "ann") + string(2, token) + message(3, varint(1 << 3 | 0) + varint(7))

    def get(request, context):
        context.set_trailing_metadata((("x-trace-bin", b"e2e-trace-canary"), ("x-request-id", "r-1")))
        log("OK")
        return answer

    def watch(request, context):
        context.set_trailing_metadata((("x-trace-bin", b"e2e-trace-canary"), ("x-request-id", "r-1")))
        for n in range(1, 6):
            if n > 1:
                time.sleep(STEP_SECONDS)
            yield varint(1 << 3 | 0) + varint(n) + (string(2, token) if n == 3 else b"")
        log("OK", method=WATCH)

    handler = grpc.method_handlers_generic_handler(
        "pkg.Users",
        {
            "Get": grpc.unary_unary_rpc_method_handler(get, request_deserializer=None, response_serializer=None),
            "Watch": grpc.unary_stream_rpc_method_handler(watch, request_deserializer=None, response_serializer=None),
        },
    )
    server = grpc.server(futures.ThreadPoolExecutor(max_workers=4))
    server.add_generic_rpc_handlers((handler,))
    if os.environ.get("REFLECT") == "1":
        from grpc_reflection.v1alpha import reflection

        register_users_descriptor()
        reflection.enable_server_reflection(("pkg.Users", reflection.SERVICE_NAME), server)
    server.add_insecure_port(f"0.0.0.0:{PORT}")
    server.start()
    server.wait_for_termination()


def call():
    channel = grpc.insecure_channel(os.environ["TARGET"])
    stub = channel.unary_unary(METHOD, request_serializer=None, response_deserializer=None)
    password = os.environ.get("REQUEST_PASSWORD")
    if password is not None:
        request = string(1, "ann") + string(2, password)
        while True:
            try:
                stub(request, timeout=5)
                log("OK")
            except grpc.RpcError as error:
                log(error.code().name)
            time.sleep(1)

    request = string(1, "ann") + string(2, os.environ["REQUEST_JWT"])
    metadata = (("authorization", "Bearer " + os.environ["REQUEST_BEARER"]), ("x-note-bin", b"e2e-note-canary"))
    watch = channel.unary_stream(WATCH, request_serializer=None, response_deserializer=None)
    while True:
        try:
            reply = stub(request, metadata=metadata, timeout=5)
            log("OK", reply == REPLAYED_GET)
        except grpc.RpcError as error:
            log(error.code().name)
        try:
            first = time.monotonic()
            replies = list(watch(string(1, "ann"), timeout=10))
            span = round((time.monotonic() - first) * 1000)
            # Each message starts with field 1 (the tag 0x08), a number below 128.
            order = [r[1] for r in replies]
            log("OK", replies == REPLAYED_WATCH, method=WATCH, order=order, span_ms=span)
        except grpc.RpcError as error:
            log(error.code().name, method=WATCH)
        time.sleep(1)


{"server": serve, "client": call}[ROLE]()
