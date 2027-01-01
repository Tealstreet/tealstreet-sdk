#!/usr/bin/env python3
"""Check that every Hyperliquid stream proxy serves both hosts, perps and spot.

  python3 check-hyperliquid-stream-proxies.py <ip:port>[,<ip:port>...]

Run it on the box that will use them, with the value meant for
TEALSTREET_HYPERLIQUID_STREAM_PROXIES; see DESIGN.md "Hyperliquid stream addresses".
Each host gets its own certificate check, and every stream must be accepted and send data.
It asks for the empty zero address, so it needs no account. Exits 1 if anything failed.
"""
import base64
import json
import os
import socket
import ssl
import struct
import sys
import time

USER = "0x" + "0" * 40
SECONDS = 20
HOSTS = {
    "perps": ("api-ui.hyperliquid.xyz", [
        {"type": "clearinghouseState", "user": USER},
        {"type": "openOrders", "user": USER},
        {"type": "l2Book", "coin": "BTC"},
    ]),
    "spot": ("api.hyperliquid.xyz", [
        {"type": "spotState", "user": USER},
        {"type": "userFills", "user": USER},
        {"type": "l2Book", "coin": "@107"},
    ]),
}


def read_exactly(stream, count):
    data = b""
    while len(data) < count:
        more = stream.read(count - len(data))
        if not more:
            raise ConnectionError("the connection was closed")
        data += more
    return data


def check(proxy, host, subscriptions):
    """Seconds until every stream was accepted and sent data; raises with the reason otherwise."""
    address, port = proxy.rsplit(":", 1)
    started = time.monotonic()
    end = started + SECONDS
    raw = socket.create_connection((address, int(port)), 8)
    with raw, ssl.create_default_context().wrap_socket(raw, server_hostname=host) as s:
        s.settimeout(8)

        def send(payload, opcode):
            mask = os.urandom(4)
            size = len(payload)
            length = bytes([0x80 | size]) if size < 126 else b"\xfe" + struct.pack(">H", size)
            body = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
            s.sendall(bytes([0x80 | opcode]) + length + mask + body)

        s.sendall((
            f"GET /ws HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {base64.b64encode(os.urandom(16)).decode()}\r\n\r\n"
        ).encode())
        stream = s.makefile("rb")
        status = stream.readline().decode("latin-1").strip()
        if " 101" not in status:
            raise ConnectionError(f"no stream: {status or 'no answer'}")
        while stream.readline() not in (b"\r\n", b""):
            pass
        for subscription in subscriptions:
            send(json.dumps({"method": "subscribe", "subscription": subscription}).encode(), 1)
        accepted, missing = set(), {subscription["type"] for subscription in subscriptions}
        wanted = set(missing)
        while missing or accepted != wanted:
            if time.monotonic() > end:
                raise TimeoutError(
                    f"not accepted: {sorted(wanted - accepted)}, no data: {sorted(missing)}")
            first, second = read_exactly(stream, 2)
            size = second & 127
            if size == 126:
                size = struct.unpack(">H", read_exactly(stream, 2))[0]
            elif size == 127:
                size = struct.unpack(">Q", read_exactly(stream, 8))[0]
            payload = read_exactly(stream, size)
            if first & 15 == 8:
                raise ConnectionError("Hyperliquid closed the stream")
            if first & 15 == 9:
                send(payload, 10)
            if first & 15 != 1:
                continue
            message = json.loads(payload)
            channel = message.get("channel")
            if channel == "error":
                raise ConnectionError(f"refused: {message.get('data')}")
            if channel == "subscriptionResponse":
                accepted.add(message["data"]["subscription"]["type"])
            else:
                missing.discard(channel)
    return time.monotonic() - started


def main():
    proxies = [p.strip() for p in ",".join(sys.argv[1:]).split(",") if p.strip()]
    if not proxies or any(p.startswith("-") for p in proxies):
        sys.exit(__doc__)
    failed = 0
    for proxy in proxies:
        for name, (host, subscriptions) in HOSTS.items():
            try:
                print(f"ok    {proxy}  {name:5}  {host}  {check(proxy, host, subscriptions):.1f} s", flush=True)
            except (OSError, ValueError) as error:
                failed += 1
                print(f"FAIL  {proxy}  {name:5}  {host}  {error}", flush=True)
    print(f"{failed} failed" if failed else f"all {len(proxies)} proxies serve both hosts")
    sys.exit(1 if failed else 0)


main()
