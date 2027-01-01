"""Session-scoped Joy-Con 2 BLE reader for Stargaze. See docs/couch-coop.md."""
# SPDX-License-Identifier: AGPL-3.0-or-later
import argparse
import asyncio
import signal
import sys

from bleak import BleakClient, BleakScanner

COMMON = "ab7de9be-89fe-49ad-828f-118f09df7fd2"
CONTROL = "649d4ac9-8eb7-4e6c-af44-1ea54fe5f005"
PREFIX = {"L": bytes.fromhex("0100037e056720"), "R": bytes.fromhex("0100037e056620")}


def matches(advert, side):
    return advert.manufacturer_data.get(0x0553, b"").startswith(PREFIX[side])


def emit(side, report):
    # Fixed 64-byte records. Lowercase marks a lost link.
    sys.stdout.buffer.write(side.encode("ascii") + report)
    sys.stdout.buffer.flush()


async def follow(side, address, connect_lock):
    while True:
        last_report = None
        lost = asyncio.Event()
        client = None

        def notify(_, data, link=lost):
            nonlocal last_report
            if len(data) == 63 and not link.is_set():
                emit(side, data)
                last_report = asyncio.get_running_loop().time()

        try:
            # One scan/connect at a time. Already streaming sides stay live.
            async with connect_lock:
                device = await BleakScanner.find_device_by_filter(
                    lambda dev, adv: matches(adv, side)
                    and (not address or dev.address.upper() == address.upper()),
                    timeout=4, bluez={"filters": {"Transport": "le"}},
                )
                if device is None:
                    continue
                address = device.address  # Keep the same half across reconnects.
                print(f"Joy-Con 2 {side} connecting to {address}", file=sys.stderr)
                client = BleakClient(device, lambda _, link=lost: link.set(), timeout=12)
                async with asyncio.timeout(16):
                    await client.connect()
                    await client.start_notify(COMMON, notify)
                    await asyncio.sleep(0.2)
                    # Set and enable buttons + sticks on the common report.
                    for op in (2, 4):
                        await client.write_gatt_char(
                            CONTROL, bytes([12, 145, 1, op, 0, 4, 0, 0, 3, 0, 0, 0]),
                            response=False,
                        )
                if last_report is None:
                    await asyncio.sleep(1)
                if last_report is None:
                    raise RuntimeError("no 63-byte common input notifications")
                print(f"Joy-Con 2 {side} streaming", file=sys.stderr)
            # Restart a silent GATT subscription even if BlueZ still
            # considers the physical link connected.
            while not lost.is_set():
                if asyncio.get_running_loop().time() - last_report > 3:
                    raise TimeoutError("input notifications stalled")
                try:
                    await asyncio.wait_for(lost.wait(), timeout=1)
                except TimeoutError:
                    pass
        except Exception as error:
            print(f"Joy-Con 2 {side}: {error!r}, retrying", file=sys.stderr)
        finally:
            lost.set()
            if last_report is not None:
                emit(side.lower(), bytes(63))
            if client is not None:
                try:
                    async with asyncio.timeout(2):
                        await client.disconnect()
                except Exception as error:
                    print(f"Joy-Con 2 {side} disconnect: {error!r}", file=sys.stderr)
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
