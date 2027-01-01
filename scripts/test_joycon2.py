# SPDX-License-Identifier: AGPL-3.0-or-later
"""Run with the same Python environment as scripts/joycon2.py."""
import asyncio
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

import joycon2


class WirelessTests(unittest.IsolatedAsyncioTestCase):
    async def test_filter_and_teardown(self):
        adv = SimpleNamespace(manufacturer_data={0x0553: bytes.fromhex("0100037e056720")})
        self.assertFalse(joycon2.matches(adv, "R"))
        self.assertTrue(joycon2.matches(adv, "L"))
        ready = asyncio.Event()
        sock = Mock()

        async def scan(predicate, **kwargs):
            self.assertFalse(predicate(SimpleNamespace(address="BB"), adv))
            device = SimpleNamespace(address="AA")
            self.assertTrue(predicate(device, adv))
            return device

        async def stream(connection, address):
            self.assertIs(connection, sock)
            self.assertEqual(address, "AA")
            yield bytes(63)
            ready.set()
            await asyncio.Event().wait()

        with (patch.object(joycon2.BleakScanner, "find_device_by_filter", scan),
              patch.object(joycon2.socket, "socket", return_value=sock),
              patch.object(joycon2, "reports", stream),
              patch.object(joycon2, "emit") as emit):
            task = asyncio.create_task(joycon2.follow("L", "aa", asyncio.Lock()))
            await asyncio.wait_for(ready.wait(), 2)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            sock.close.assert_called_once()
            self.assertEqual([call.args[0] for call in emit.call_args_list], ["L", "l"])

    async def test_att_subscription(self):
        loop = asyncio.get_running_loop()
        sock = Mock()
        report = bytes(range(63))
        packets = [
            bytes.fromhex("030002"), b"\x13",
            bytes.fromhex("1b0e00") + report,  # Separate native side report.
            bytes.fromhex("1b0a00") + report, bytes.fromhex("1b0a00") + report, b"",
        ]
        with (patch.object(loop, "sock_connect") as connect,
              patch.object(loop, "sock_sendall") as send,
              patch.object(loop, "sock_recv", side_effect=packets)):
            stream = joycon2.reports(sock, "AA")
            self.assertEqual(await anext(stream), report)
            self.assertEqual(await anext(stream), report)
            connect.assert_awaited_once_with(sock, ("AA", 0, 4, 1))
            self.assertEqual([call.args[1].hex() for call in send.await_args_list], [
                "02f700", "120b000100",
                "5214000c9101020004000003000000",
                "5214000c9101040004000003000000",
                "52140009910107000800000100000000000000",
            ])
            with self.assertRaises(ConnectionError):
                await anext(stream)

    async def test_att_errors_stop_setup(self):
        loop = asyncio.get_running_loop()
        for packet in (b"", bytes.fromhex("031700"), bytes.fromhex("0102000006")):
            with (patch.object(loop, "sock_connect"),
                  patch.object(loop, "sock_sendall") as send,
                  patch.object(loop, "sock_recv", return_value=packet)):
                with self.assertRaises(ConnectionError):
                    await anext(joycon2.reports(Mock(), "AA"))
                self.assertEqual(send.await_count, 1)


if __name__ == "__main__":
    unittest.main()
