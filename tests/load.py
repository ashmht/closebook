"""Loopback HTTP contention experiment against a disposable PostgreSQL database."""
import concurrent.futures
import http.client
import json
import math
import os
import secrets
import socket
import statistics
import subprocess
import threading
import time
import uuid

BINARY = "target/debug/closebook"
WRITERS = 16
RECEIPTS = 768

def scenario(book_count):
    books = [f"load-{uuid.uuid4()}" for _ in range(book_count)]
    tokens = [secrets.token_hex(16) for _ in books]
    principals = {}
    for book, token in zip(books, tokens):
        subprocess.run([BINARY, "init", book, "2026-06"], check=True)
        principals[token] = {"id": "fixture", "book": book, "roles": ["producer", "reader"]}
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = dict(os.environ, CLOSEBOOK_KEYS=json.dumps(principals), CLOSEBOOK_LISTEN=f"127.0.0.1:{port}")
    server = subprocess.Popen([BINARY, "serve"], env=env)
    clients = threading.local()

    def request(token, method, path, body=None):
        if not hasattr(clients, "connection"):
            clients.connection = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        clients.connection.request(method, path, body,
            {"Authorization": "Bearer " + token, "Content-Type": "application/json"})
        response = clients.connection.getresponse()
        result = json.loads(response.read())
        if response.status != 200:
            raise RuntimeError((response.status, result))
        return result

    def post(i):
        cmd = {"id": f"receipt-{i}", "command": {"type": "accrue", "month": "2026-06",
               "item": {"vendor": "carrier", "reference": str(i), "cents": 100}}}
        body = json.dumps(cmd)
        before = time.perf_counter()
        ack = request(tokens[i % book_count], "POST", "/v1/events", body)
        return (time.perf_counter() - before) * 1000, ack["replayed"]

    try:
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=.2):
                    break
            except OSError:
                time.sleep(.05)
        # Redeliver every fourth receipt, sometimes concurrently with its original.
        deliveries = [i for i in range(RECEIPTS) for _ in range(1 + (i % 4 == 0))]
        with concurrent.futures.ThreadPoolExecutor(max_workers=WRITERS) as pool:
            start = time.perf_counter()
            observations = list(pool.map(post, deliveries))
            elapsed = time.perf_counter() - start
        for token in tokens:
            report = request(token, "GET", "/v1/months/2026-06")
            expected = RECEIPTS // book_count
            assert (report["through"], report["booked_expense_cents"], len(report["evidence"])) == (expected, 100*expected, expected)
        times = sorted(latency for latency, _ in observations)
        retries = sum(replayed for _, replayed in observations)
        assert retries == len(deliveries) - RECEIPTS
        return {"books": book_count, "concurrent_clients": WRITERS, "unique_receipts": RECEIPTS,
                "duplicate_responses": retries, "requests_per_second": round(len(deliveries) / elapsed, 1),
                "p50_ms": round(statistics.median(times), 2),
                "p95_ms": round(times[math.ceil(.95 * len(times)) - 1], 2)}
    finally:
        server.terminate()
        server.wait(timeout=10)

if __name__ == "__main__":
    subprocess.run([BINARY, "install"], check=True)
    for count in [1, 8]:
        print(json.dumps(scenario(count)), flush=True)
