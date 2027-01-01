"""Session-scoped Joy-Con 2 BLE reader for Stargaze. See docs/couch-coop.md."""
# SPDX-License-Identifier: AGPL-3.0-or-later
import argparse
import asyncio
import signal
import socket
import sys

from bleak import BleakScanner

PREFIX = {"L": bytes.fromhex("0100037e056720"), "R": bytes.fromhex("0100037e056620")}


def matches(advert, side):
    return advert.manufacturer_data.get(0x0553, b"").startswith(PREFIX[side])


def emit(side, report):
    # Fixed 64-byte records. Lowercase marks a lost link.
    sys.stdout.buffer.write(side.encode("ascii") + report)
    sys.stdout.buffer.flush()


# Linux ATT fixed channel, public LE addresses. Only connect after matching
# Nintendo's per-side manufacturer data. BlueZ secondary service discovery
# stalls on these controllers even when primary discovery succeeds.
ATT_CID = 4
LE_PUBLIC = 1
COMMON_NOTIFICATION = bytes.fromhex("1b0a00")


def control(command, subcommand, payload):
    """ATT write command to the Joy-Con 2 control characteristic."""
    return bytes([0x52, 0x14, 0, command, 0x91, 1, subcommand, 0, len(payload), 0, 0]) + payload


async def reports(sock, address):
    loop = asyncio.get_running_loop()
    sock.setblocking(False)
    sock.bind((socket.BDADDR_ANY, 0, ATT_CID, LE_PUBLIC))
    await loop.sock_connect(sock, (address, 0, ATT_CID, LE_PUBLIC))

    async def receive():
        data = await loop.sock_recv(sock, 517)
        if not data:
            raise ConnectionError("ATT disconnected")
        if data[0] == 1:
            raise ConnectionError(f"ATT error: {data.hex()}")
        return data

    # Exchange MTU (247), enable notifications on CCC 0x000b, then
    # configure the common button/stick report via control handle 0x0014.
    await loop.sock_sendall(sock, bytes.fromhex("02f700"))
    mtu = await receive()
    if len(mtu) != 3 or mtu[0] != 3 or int.from_bytes(mtu[1:], "little") < 66:
        raise ConnectionError(f"unexpected ATT MTU reply: {mtu.hex()}")
    await loop.sock_sendall(sock, bytes.fromhex("120b000100"))
    if await receive() != b"\x13":
        raise ConnectionError("expected ATT write response")
    for op in (2, 4):
        await loop.sock_sendall(sock, control(0x0C, op, bytes([3, 0, 0, 0])))
    # Replace the SYNC chase with one steady light on each connected half.
    # This indicates a live link, independent of player order on the host.
    first = True
    while True:
        packet = await receive()
        if len(packet) == 66 and packet.startswith(COMMON_NOTIFICATION):
            if first:
                await loop.sock_sendall(sock, control(0x09, 0x07, bytes([1]) + bytes(7)))
                first = False
            yield packet[3:]


async def follow(side, address, connect_lock):
    while True:
        streaming = False
        sock = None
        try:
            async with connect_lock:
                device = await BleakScanner.find_device_by_filter(
                    lambda dev, adv: matches(adv, side)
                    and (not address or dev.address.upper() == address.upper()),
                    timeout=4, bluez={"filters": {"Transport": "le"}},
                )
                if device is None:
                    continue
                address = device.address
                print(f"Joy-Con 2 {side} connecting to {address}", file=sys.stderr)
                sock = socket.socket(
                    socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, socket.BTPROTO_L2CAP
                )
                stream = reports(sock, address)
                first = await asyncio.wait_for(anext(stream), 12)
            print(f"Joy-Con 2 {side} streaming", file=sys.stderr)
            emit(side, first)
            streaming = True
            while True:
                emit(side, await asyncio.wait_for(anext(stream), 3))
        except Exception as error:
            print(f"Joy-Con 2 {side}: {error!r}, retrying", file=sys.stderr)
        finally:
            if sock is not None:
                sock.close()
            if streaming:
                emit(side.lower(), bytes(63))
        await asyncio.sleep(1)


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--left")
    parser.add_argument("--right")
    parser.add_argument("--scan", action="store_true", help="list advertising halves and exit")
    parser.add_argument("--stream", action="store_true", help="binary output for Stargaze")
    args = parser.parse_args()
    if args.scan:
        for device, adv in (await BleakScanner.discover(timeout=8, return_adv=True)).values():
            for side in PREFIX:
                if matches(adv, side):
                    print(f"Joy-Con 2 {side} {device.address}")
        return
    if not args.stream:
        parser.error("use --scan for discovery")
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    loop.add_signal_handler(signal.SIGTERM, stop.set)
    # The parent closes this pipe on shutdown (including unexpected exit).
    def parent_closed():
        loop.remove_reader(sys.stdin)
        stop.set()

    loop.add_reader(sys.stdin, parent_closed)
    lock = asyncio.Lock()
    tasks = [asyncio.create_task(follow(side, addr, lock))
             for side, addr in (("L", args.left), ("R", args.right))]
    await stop.wait()
    for task in tasks:
        task.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)


if __name__ == "__main__":
    asyncio.run(main())
