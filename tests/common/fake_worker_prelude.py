#!/usr/bin/env -S python3 -I
import json, os, signal, socket, struct, sys, time
s = socket.socket(fileno=0)
def recvn(n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c:
            sys.exit(0)
        b += c
    return b
def recv():
    (n,) = struct.unpack(">I", recvn(4))
    return json.loads(recvn(n)[1:])
def send_raw(b):
    s.sendall(b)
def send(msg):
    p = json.dumps(msg).encode()
    s.sendall(struct.pack(">I", len(p) + 1) + b"\x00" + p)
def ready():
    send({"type": "ready", "pid": os.getpid(), "python": "fake"})
def serve_runs():
    while True:
        m = recv()
        send({"type": "done", "id": m["id"], "result": {"svg": None, "error": None}})
assert recv()["type"] == "init"
