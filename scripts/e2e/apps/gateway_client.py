"""GW-28 (#456, #574): the data path skeleton of the mimic Gateway, from a client pod.

Standard library only. Prints one JSON line with sorted keys; wrong arguments exit 2. Nothing reads more than
64 KiB per connection.

  burst <host> <port> <n>             n connections at once, one request each -> {"<status> <x-mimic-error or ->": count}
  half <host> <port>                  half a head, then wait -> {"closed": seconds} or {"open": 30.0}
  hold <ip> <port> <n> <seconds>      n held 63 KiB heads, then one more connection, then keep the n open
  pipeline <ip> <port> <n> <seconds>  n pipelined unread HTTP/1 connections until stalled, then one more connection, then keep open
  req <host> <port> <authority> <path> <n> [field:value ...]
                                      n GETs in a row (GW-63 to GW-65, gateway_backend.py) ->
                                      {"counts": {"<status> <x-mimic-error or -> <backend name or ->": count}, "fields": [names the backend got]}
  tls_req <host> <port> <sni> <authority> <path> <ca_file>
                                      one verified HTTPS GET (GW-116..GW-118) ->
                                      {"error": ..., "name": ..., "sha256": ..., "status": ...}
  tls_hold_ch <ip> <port> <n> <seconds>
                                      n held ~64 KiB ClientHellos minus 1 KiB (GW-120a)
  tls_hold_head <ip> <port> <sni> <ca_file> <n> <seconds>
                                      n TLS handshakes + 63 KiB unfinished heads (GW-120b)
  tls_pipeline <ip> <port> <sni> <ca_file> <n> <seconds>
                                      n TLS handshakes + stalled pipelined HTTP/1 (GW-120c)
"""

import concurrent.futures
import hashlib
import http.client
import json
import select
import socket
import ssl
import struct
import sys
import threading
import time
import urllib.request

READ_CAP = 64 * 1024
HEAD_BYTES = 64512  # 63 KiB


def usage():
    print(__doc__, file=sys.stderr)
    sys.exit(2)


def bounded(text, low, high):
    try:
        value = int(text)
    except ValueError:
        usage()
    if not low <= value <= high:
        usage()
    return value


def read_answer(sock, deadline):
    """The bytes until EOF, at most READ_CAP, until the deadline."""
    data = b""
    while len(data) < READ_CAP:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        sock.settimeout(left)
        chunk = sock.recv(READ_CAP - len(data))
        if not chunk:
            break
        data += chunk
    return data


def key_of(answer):
    head = answer.split(b"\r\n\r\n", 1)[0].decode("latin-1").split("\r\n")
    parts = head[0].split(" ")
    if len(parts) < 2 or not parts[0].startswith("HTTP/"):
        return "error -"
    error = "-"
    for line in head[1:]:
        name, _, value = line.partition(":")
        if name.strip().lower() == "x-mimic-error":
            error = value.strip()
    return f"{parts[1]} {error}"


def burst(host, port, n):
    barrier = threading.Barrier(n + 1, timeout=20)
    results = []
    lock = threading.Lock()
    request = f"GET / HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n".encode()

    def one():
        key = "error -"
        sock = None
        try:
            sock = socket.create_connection((host, port), timeout=20)
        except OSError:
            pass
        try:
            barrier.wait()
        except threading.BrokenBarrierError:
            pass
        if sock is not None:
            try:
                sock.sendall(request)
                key = key_of(read_answer(sock, time.monotonic() + 20))
            except OSError:
                key = "error -"
            finally:
                sock.close()
        with lock:
            results.append(key)

    threads = [threading.Thread(target=one) for _ in range(n)]
    for t in threads:
        t.start()
    try:
        barrier.wait()
    except threading.BrokenBarrierError:
        pass
    for t in threads:
        t.join()
    counts = {}
    for key in results:
        counts[key] = counts.get(key, 0) + 1
    return counts


def half(host, port):
    sock = socket.create_connection((host, port), timeout=10)
    sock.sendall(b"GET / HTTP/1.1\r\nhost: x\r\n")
    start = time.monotonic()
    read = 0
    try:
        while read < READ_CAP:
            left = start + 30 - time.monotonic()
            if left <= 0:
                return {"open": 30.0}
            sock.settimeout(left)
            chunk = sock.recv(READ_CAP - read)
            if not chunk:
                break
            read += len(chunk)
    except socket.timeout:
        return {"open": 30.0}
    except OSError:
        pass
    finally:
        sock.close()
    return {"closed": round(time.monotonic() - start, 1)}


def held_head():
    start = b"GET / HTTP/1.1\r\nhost: x\r\nx-pad: "
    return start + b"a" * (HEAD_BYTES - len(start))


def open_held(ip, port, head):
    sock = socket.create_connection((ip, port), timeout=5)
    sock.sendall(head)
    sock.setblocking(False)
    return sock


def closed(sock):
    """True once the peer closed, reset or answered: a held head gets no answer while it is open.
    poll, not select: the descriptors go above FD_SETSIZE (1024)."""
    if sock.fileno() < 0:
        return True
    poller = select.poll()
    poller.register(sock, select.POLLIN)
    return bool(poller.poll(0))


def readyz(ip):
    try:
        with urllib.request.urlopen(f"http://{ip}:15100/readyz", timeout=2) as answer:
            answer.read(READ_CAP)
            return answer.status == 200
    except OSError:
        return False


def hold(ip, port, n, seconds):
    head = held_head()
    start = time.monotonic()
    socks = []
    for _ in range(n):
        socks.append(open_held(ip, port, head))
        if time.monotonic() - start > 8:
            print("open_s over 8 s", file=sys.stderr)
            sys.exit(1)
    open_s = time.monotonic() - start

    extra = socket.create_connection((ip, port), timeout=5)
    cap_bytes, cap_closed_s = 0, -1.0
    extra_start = time.monotonic()
    try:
        extra.sendall(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        while cap_bytes < READ_CAP:
            left = extra_start + 2 - time.monotonic()
            if left <= 0:
                break
            extra.settimeout(left)
            chunk = extra.recv(READ_CAP - cap_bytes)
            if not chunk:
                cap_closed_s = time.monotonic() - extra_start
                break
            cap_bytes += len(chunk)
    except socket.timeout:
        pass
    except OSError:
        cap_closed_s = time.monotonic() - extra_start
    finally:
        extra.close()

    reopened, readyz_bad = 0, 0
    held_start = time.monotonic()
    while time.monotonic() - held_start < seconds:
        for i, sock in enumerate(socks):
            if closed(sock):
                sock.close()
                try:
                    socks[i] = open_held(ip, port, head)
                    reopened += 1
                except OSError:
                    pass
        if not readyz(ip):
            readyz_bad += 1
        time.sleep(0.5)
    held_s = time.monotonic() - held_start
    for sock in socks:
        sock.close()
    return {
        "cap_bytes": cap_bytes,
        "cap_closed_s": round(cap_closed_s, 2),
        "held_s": round(held_s, 1),
        "open_s": round(open_s, 2),
        "opened": n,
        "readyz_bad": readyz_bad,
        "reopened": reopened,
    }


def open_pipelined(ip, port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    sock.settimeout(5)
    sock.connect((ip, port))
    sock.setblocking(False)
    return sock


def pipeline(ip, port, n, seconds):
    chunk = b"GET / HTTP/1.1\r\nhost: x\r\n\r\n" * 512
    start = time.monotonic()
    socks = []
    for _ in range(n):
        socks.append(open_pipelined(ip, port))
        if time.monotonic() - start > 8:
            print("open_s over 8 s", file=sys.stderr)
            sys.exit(1)
    offsets = [0] * n
    pump_deadline = start + 12
    while time.monotonic() < pump_deadline:
        wrote_any = False
        for i, sock in enumerate(socks):
            for _ in range(4):
                try:
                    sent = sock.send(chunk[offsets[i]:])
                    if sent > 0:
                        offsets[i] = (offsets[i] + sent) % len(chunk)
                        wrote_any = True
                    else:
                        break
                except BlockingIOError:
                    break
        if not wrote_any:
            time.sleep(0.05)
            # Confirm one extra round stays blocked so kernel queues settled.
            still_blocked = True
            for i, sock in enumerate(socks):
                try:
                    sent = sock.send(chunk[offsets[i]:])
                    if sent > 0:
                        offsets[i] = (offsets[i] + sent) % len(chunk)
                        still_blocked = False
                        break
                except BlockingIOError:
                    pass
            if still_blocked:
                break
    open_s = time.monotonic() - start

    extra = socket.create_connection((ip, port), timeout=5)
    cap_bytes, cap_closed_s = 0, -1.0
    extra_start = time.monotonic()
    try:
        extra.sendall(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        while cap_bytes < READ_CAP:
            left = extra_start + 2 - time.monotonic()
            if left <= 0:
                break
            extra.settimeout(left)
            chunk_in = extra.recv(READ_CAP - cap_bytes)
            if not chunk_in:
                cap_closed_s = time.monotonic() - extra_start
                break
            cap_bytes += len(chunk_in)
    except socket.timeout:
        pass
    except OSError:
        cap_closed_s = time.monotonic() - extra_start
    finally:
        extra.close()

    readyz_bad = 0
    held_start = time.monotonic()
    while time.monotonic() - held_start < seconds:
        if not readyz(ip):
            readyz_bad += 1
        time.sleep(0.5)
    held_s = time.monotonic() - held_start
    for sock in socks:
        sock.close()
    return {
        "cap_bytes": cap_bytes,
        "cap_closed_s": round(cap_closed_s, 2),
        "held_s": round(held_s, 1),
        "open_s": round(open_s, 2),
        "opened": n,
        "readyz_bad": readyz_bad,
    }


def req(host, port, authority, path, n, fields):
    counts, seen = {}, set()
    for _ in range(n):
        conn = http.client.HTTPConnection(host, port, timeout=5)
        try:
            conn.putrequest("GET", path, skip_host=True)
            conn.putheader("Host", authority)
            for field in fields:
                name, _, value = field.partition(":")
                conn.putheader(name, value.strip())
            conn.endheaders()
            resp = conn.getresponse()
            body = resp.read(READ_CAP)
            name = "-"
            if resp.status == 200:
                doc = json.loads(body)
                name = doc["name"]
                seen.update(doc["fields"])
            key = f"{resp.status} {resp.getheader('x-mimic-error') or '-'} {name}"
        except (OSError, ValueError, KeyError, http.client.HTTPException):
            key = "error - -"
        finally:
            conn.close()
        counts[key] = counts.get(key, 0) + 1
    return {"counts": counts, "fields": sorted(seen)}


def tls_context(ca_file):
    return ssl.create_default_context(cafile=ca_file)


def tls_req(host, port, sni, authority, path, ca_file):
    ctx = tls_context(ca_file)
    raw = None
    sock = None
    try:
        raw = socket.create_connection((host, port), timeout=10)
        sock = ctx.wrap_socket(raw, server_hostname=sni)
        raw = None
        der = sock.getpeercert(binary_form=True) or b""
        digest = hashlib.sha256(der).hexdigest()
        request = f"GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n".encode()
        sock.sendall(request)
        data = read_answer(sock, time.monotonic() + 10)
        head, _, body = data.partition(b"\r\n\r\n")
        lines = head.decode("latin-1").split("\r\n")
        parts = lines[0].split(" ")
        status = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
        error = "-"
        for line in lines[1:]:
            name, _, value = line.partition(":")
            if name.strip().lower() == "x-mimic-error":
                error = value.strip()
        backend = "-"
        if status == 200 and body:
            try:
                backend = json.loads(body).get("name", "-")
            except (ValueError, AttributeError):
                pass
        return {"error": error, "name": backend, "sha256": digest, "status": status}
    except (OSError, ssl.SSLError) as err:
        return {"error": f"{type(err).__name__}: {err}", "name": "-", "sha256": "", "status": 0}
    finally:
        if sock is not None:
            sock.close()
        if raw is not None:
            raw.close()


def fragmented_client_hello(total_body=65535, withhold=1024):
    """TLS record framing of a ClientHello handshake header of total_body bytes minus the last withhold bytes."""
    prefix = b"\x03\x03" + (b"\x00" * 32) + b"\x00" + b"\x00\x02\x13\x01" + b"\x01\x00"
    send_body = total_body - withhold
    payload = b"\x01" + total_body.to_bytes(3, "big") + prefix + (b"\x00" * (send_body - len(prefix)))
    records = []
    pos = 0
    while pos < len(payload):
        part = payload[pos : pos + 16384]
        records.append(b"\x16\x03\x01" + struct.pack("!H", len(part)) + part)
        pos += len(part)
    return b"".join(records)


def probe_capped(ip, port):
    extra = socket.create_connection((ip, port), timeout=5)
    cap_bytes, cap_closed_s = 0, -1.0
    extra_start = time.monotonic()
    try:
        extra.sendall(b"\x16\x03\x01\x00\x05\x01\x00\x00\x01\x00")
        while cap_bytes < READ_CAP:
            left = extra_start + 2 - time.monotonic()
            if left <= 0:
                break
            extra.settimeout(left)
            chunk = extra.recv(READ_CAP - cap_bytes)
            if not chunk:
                cap_closed_s = time.monotonic() - extra_start
                break
            cap_bytes += len(chunk)
    except socket.timeout:
        pass
    except OSError:
        cap_closed_s = time.monotonic() - extra_start
    finally:
        extra.close()
    return cap_bytes, cap_closed_s


def tls_hold_ch(ip, port, n, seconds):
    payload = fragmented_client_hello()
    start = time.monotonic()
    socks = []
    for _ in range(n):
        socks.append(open_held(ip, port, payload))
    open_s = time.monotonic() - start

    cap_bytes, cap_closed_s = probe_capped(ip, port)

    reopened, readyz_bad = 0, 0
    held_start = time.monotonic()
    while time.monotonic() - held_start < seconds:
        for i, sock in enumerate(socks):
            if closed(sock):
                sock.close()
                try:
                    socks[i] = open_held(ip, port, payload)
                    reopened += 1
                except OSError:
                    pass
        if not readyz(ip):
            readyz_bad += 1
        time.sleep(0.5)
    held_s = time.monotonic() - held_start
    for sock in socks:
        sock.close()
    return {
        "cap_bytes": cap_bytes,
        "cap_closed_s": round(cap_closed_s, 2),
        "held_s": round(held_s, 1),
        "open_s": round(open_s, 2),
        "opened": n,
        "readyz_bad": readyz_bad,
        "reopened": reopened,
    }


def open_one_tls(ip, port, sni, ctx, rcvbuf=0, after_connect=None):
    raw = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    if rcvbuf:
        raw.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
    raw.settimeout(15)
    raw.connect((ip, port))
    sock = ctx.wrap_socket(raw, server_hostname=sni)
    if after_connect is not None:
        sock.sendall(after_connect)
    sock.setblocking(False)
    return sock


def open_tls_many(ip, port, sni, ctx, n, rcvbuf=0, after_connect=None):
    def one(_):
        return open_one_tls(ip, port, sni, ctx, rcvbuf=rcvbuf, after_connect=after_connect)

    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        return list(pool.map(one, range(n)))


def tls_closed(sock):
    """True once the TLS peer closed, reset, or sent plaintext (e.g. 408).
    Post-handshake TLS 1.3 NewSessionTicket records are consumed by OpenSSL and raise SSLWantReadError."""
    if sock.fileno() < 0:
        return True
    try:
        sock.recv(1)
        return True
    except ssl.SSLWantReadError:
        return False
    except (OSError, ssl.SSLError):
        return True


def tls_hold_head(ip, port, sni, ca_file, n, seconds):
    ctx = tls_context(ca_file)
    head = held_head()
    start = time.monotonic()
    socks = open_tls_many(ip, port, sni, ctx, n, after_connect=head)
    reopened = 0
    for i, sock in enumerate(socks):
        if tls_closed(sock):
            sock.close()
            try:
                socks[i] = open_one_tls(ip, port, sni, ctx, after_connect=head)
                reopened += 1
            except OSError:
                pass
    open_s = time.monotonic() - start

    cap_bytes, cap_closed_s = probe_capped(ip, port)

    readyz_bad = 0
    held_start = time.monotonic()
    while time.monotonic() - held_start < seconds:
        for i, sock in enumerate(socks):
            if tls_closed(sock):
                sock.close()
                try:
                    socks[i] = open_one_tls(ip, port, sni, ctx, after_connect=head)
                    reopened += 1
                except OSError:
                    pass
        if not readyz(ip):
            readyz_bad += 1
        time.sleep(0.5)
    held_s = time.monotonic() - held_start
    for sock in socks:
        sock.close()
    return {
        "cap_bytes": cap_bytes,
        "cap_closed_s": round(cap_closed_s, 2),
        "held_s": round(held_s, 1),
        "open_s": round(open_s, 2),
        "opened": len(socks),
        "readyz_bad": readyz_bad,
        "reopened": reopened,
    }


def tls_pipeline(ip, port, sni, ca_file, n, seconds):
    ctx = tls_context(ca_file)
    chunk = f"GET / HTTP/1.1\r\nhost: {sni}\r\n\r\n".encode() * 512
    start = time.monotonic()
    socks = open_tls_many(ip, port, sni, ctx, n, rcvbuf=4096)
    offsets = [0] * n
    pump_deadline = time.monotonic() + 12
    while time.monotonic() < pump_deadline:
        wrote_any = False
        for i, sock in enumerate(socks):
            for _ in range(4):
                try:
                    sent = sock.send(chunk[offsets[i] :])
                    if sent > 0:
                        offsets[i] = (offsets[i] + sent) % len(chunk)
                        wrote_any = True
                    else:
                        break
                except (BlockingIOError, ssl.SSLWantWriteError, ssl.SSLWantReadError):
                    break
                except OSError:
                    break
        if not wrote_any:
            time.sleep(0.05)
            break
    open_s = time.monotonic() - start

    cap_bytes, cap_closed_s = probe_capped(ip, port)

    readyz_bad = 0
    held_start = time.monotonic()
    while time.monotonic() - held_start < seconds:
        if not readyz(ip):
            readyz_bad += 1
        time.sleep(0.5)
    held_s = time.monotonic() - held_start
    for sock in socks:
        sock.close()
    return {
        "cap_bytes": cap_bytes,
        "cap_closed_s": round(cap_closed_s, 2),
        "held_s": round(held_s, 1),
        "open_s": round(open_s, 2),
        "opened": len(socks),
        "readyz_bad": readyz_bad,
    }


def main(args):
    if len(args) == 4 and args[0] == "burst":
        result = burst(args[1], bounded(args[2], 1, 65535), bounded(args[3], 1, 1100))
    elif len(args) == 3 and args[0] == "half":
        result = half(args[1], bounded(args[2], 1, 65535))
    elif len(args) == 5 and args[0] == "hold":
        result = hold(args[1], bounded(args[2], 1, 65535), bounded(args[3], 1, 1100), bounded(args[4], 1, 60))
    elif len(args) == 5 and args[0] == "pipeline":
        result = pipeline(args[1], bounded(args[2], 1, 65535), bounded(args[3], 1, 1100), bounded(args[4], 1, 60))
    elif len(args) >= 6 and args[0] == "req":
        result = req(args[1], bounded(args[2], 1, 65535), args[3], args[4], bounded(args[5], 1, 200), args[6:])
    elif len(args) == 7 and args[0] == "tls_req":
        result = tls_req(args[1], bounded(args[2], 1, 65535), args[3], args[4], args[5], args[6])
    elif len(args) == 5 and args[0] == "tls_hold_ch":
        result = tls_hold_ch(args[1], bounded(args[2], 1, 65535), bounded(args[3], 1, 1100), bounded(args[4], 1, 60))
    elif len(args) == 7 and args[0] == "tls_hold_head":
        result = tls_hold_head(args[1], bounded(args[2], 1, 65535), args[3], args[4], bounded(args[5], 1, 1100), bounded(args[6], 1, 60))
    elif len(args) == 7 and args[0] == "tls_pipeline":
        result = tls_pipeline(args[1], bounded(args[2], 1, 65535), args[3], args[4], bounded(args[5], 1, 1100), bounded(args[6], 1, 60))
    else:
        usage()
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main(sys.argv[1:])
