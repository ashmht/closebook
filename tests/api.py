"""Exercise the HTTP boundary with two independent bearer principals."""
import json
import os
import socket
import subprocess
import time
import urllib.error
import urllib.request
import uuid

book = f"http-{uuid.uuid4()}"
keys = {
    "example-only-producer": {"id": "ops", "book": book, "roles": ["producer"]},
    "example-only-reader": {"id": "audit", "book": book, "roles": ["reader"]},
}
subprocess.run(["cargo", "run", "--locked", "--", "install"], check=True)
subprocess.run(["cargo", "run", "--locked", "--", "init", book, "2026-06"], check=True)
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
env = dict(os.environ, CLOSEBOOK_KEYS=json.dumps(keys), CLOSEBOOK_LISTEN=f"127.0.0.1:{port}")
def start():
    process = subprocess.Popen(["target/debug/closebook", "serve"], env=env)
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=.2):
                return process
        except OSError:
            if process.poll() is not None:
                raise RuntimeError("server exited")
            time.sleep(.05)
    process.terminate()
    process.wait(timeout=10)
    raise TimeoutError("service did not start")

server = start()
def call(path, token, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data,
        headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            return response.status, json.load(response)
    except urllib.error.HTTPError as err:
        return err.code, json.load(err)

try:
    cmd = {"id": "receipt", "command": {"type": "accrue", "month": "2026-06",
           "item": {"vendor": "supplier", "reference": "ref", "cents": 7500}}}
    assert call("/v1/events", "example-only-reader", cmd)[0] == 403
    assert call("/v1/events", "example-only-producer", cmd) == (200, {"sequence": 1, "replayed": False})
    assert call("/v1/events", "example-only-producer", cmd) == (200, {"sequence": 1, "replayed": True})
    assert call("/v1/events/1", "unknown")[0] == 403
    assert call("/v1/events?after=0&limit=1", "example-only-reader")[1][0]["transfers"][0]["cents"] == 7500
    assert call("/v1/months/2026-06?through=0", "example-only-reader")[1]["booked_expense_cents"] == 0
    assert call("/v1/months/2026-06", "example-only-reader")[1]["booked_expense_cents"] == 7500
    assert call("/v1/months/2026-06?recorded_by=2000-01-01T00:00:00Z", "example-only-reader")[1]["through"] == 0
    # The producer never reads the HTTP response. An independent reader observes commit.
    cmd["id"] = "ambiguous-ack"
    cmd["command"]["item"]["reference"] = "second"
    payload = json.dumps(cmd).encode()
    with socket.create_connection(("127.0.0.1", port), timeout=5) as abandoned:
        head = (f"POST /v1/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer example-only-producer\r\n"
                f"Content-Type: application/json\r\nContent-Length: {len(payload)}\r\n\r\n")
        abandoned.sendall(head.encode() + payload)
        for _ in range(100):
            if call("/v1/events/2", "example-only-reader")[0] == 200:
                break
            time.sleep(.02)
        else:
            raise TimeoutError("commit not observed")
        server.kill()
        server.wait(timeout=10)
    server = start()
    assert call("/v1/events", "example-only-producer", cmd) == (200, {"sequence": 2, "replayed": True})
    assert call("/v1/months/2026-06", "example-only-reader")[1]["booked_expense_cents"] == 15000
    print("HTTP contracts and lost-ack recovery passed")
finally:
    server.terminate()
    server.wait(timeout=10)
