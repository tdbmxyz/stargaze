# SPDX-License-Identifier: AGPL-3.0-or-later
"""Run with the same Python environment as scripts/joycon2.py."""
import asyncio
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import joycon2


class WirelessTests(unittest.IsolatedAsyncioTestCase):
    async def test_filter_and_teardown(self):
        adv = SimpleNamespace(manufacturer_data={0x0553: bytes.fromhex("0100037e056720")})
        self.assertFalse(joycon2.matches(adv, "R"))
        self.assertTrue(joycon2.matches(adv, "L"))
        ready = asyncio.Event()
        client = AsyncMock()

        async def scan(predicate, **kwargs):
            self.assertFalse(predicate(SimpleNamespace(address="BB"), adv))
            device = SimpleNamespace(address="AA")
            self.assertTrue(predicate(device, adv))
            return device

        async def subscribe(uuid, notify):
            self.assertEqual(uuid, joycon2.COMMON)
            notify(None, bytes(5))
            notify(None, bytes(63))

        async def write(uuid, data, response):
            if data[3] == 4:
                ready.set()

        client.start_notify.side_effect = subscribe
        client.write_gatt_char.side_effect = write
        with (patch.object(joycon2.BleakScanner, "find_device_by_filter", scan),
              patch.object(joycon2, "BleakClient", return_value=client),
              patch.object(joycon2, "emit") as emit):
            task = asyncio.create_task(joycon2.follow("L", "aa", asyncio.Lock()))
            await asyncio.wait_for(ready.wait(), 2)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            client.disconnect.assert_awaited_once()
            self.assertEqual([call.args[0] for call in emit.call_args_list], ["L", "l"])


if __name__ == "__main__":
    unittest.main()
