# Couch co-op on Athena and Zeus

For two players, leave the 2026 Steam Controller puck on **Native USB** and
select **Combined** under **Settings → Controllers**. Zeus should receive the
puck as genuine Valve hardware and the two Joy-Con 2 halves as one Xbox-style
pad. Start Steam and the game on Zeus. If Steam on Athena creates a second
virtual pad or translates buttons to desktop input, exit local Steam before
streaming. Set player order in the game or Steam on Zeus.

**Wireless Joy-Con 2 support is experimental.** On Athena (Linux 6.18.71,
BlueZ 5.87, MediaTek MT7922) both halves sent simultaneous stick reports
and the launcher opened one combined pad. Gameplay on Zeus, the charging
grip and simultaneous Steam receivers still need hardware verification.

## Setup

1. Keep the existing [USB/IP setup](steam-controller-usbip.md) for the Valve
   receivers on both machines. Zeus needs its usual uinput access for the
   emulated pads. Install the updated server for concurrent VHCI reservations.
2. On Athena add the following to the NixOS configuration and rebuild.

   ```nix
   imports = [ inputs.stargaze.nixosModules.joycon2-client ];
   services.stargaze.joycon2.enable = true;
   ```

   The module enables Bluetooth, installs `stargaze-joycon2` and grants the
   active local seat USB and hidraw access to the three Nintendo IDs below.
   Replug wired devices after activation. The client runs as your usual user.
   No client uinput permission, replacement bluetoothd or adapter export is
   needed. With Bluetooth already set up, you can instead install just
   `inputs.stargaze.packages.x86_64-linux.stargaze-joycon2` on PATH. The
   helper is optional and separate from the AppImage.

3. Choose one connection for the pair.

   - **Wireless** — enable **Joy-Con 2 Bluetooth LE**, select **Test inputs**
     and hold each half's SYNC button until its LEDs cycle. Keep both
     advertising during discovery. Try left first, then right. Discovery
     uses advertisements and direct GATT notifications without bonding.
     Once each half sends input, the helper requests one steady LED on
     that half. This indicates a connection regardless of player order on
     Zeus. The test shows the last mapped event. Move each stick separately and
     check that both use the same pad number. B on an SDL pad, Escape or a
     click exits the test and releases the BLE links. Start the session and
     advertise again if needed. The BLE reader runs only in the test and
     during streaming, so navigate the launcher with a local SDL pad.
   - **Charging grip** — leave BLE off. Connect both halves in the Joy-Con 2
     charging grip with a USB data cable. Check for `057e:2067` (left) and
     `057e:2066` (right) in `lsusb`. A charge-only cable cannot carry input.
     SDL handles the USB protocol and pairing. If the test still shows
     the old layout, reconnect the grip after starting the session.
     The module also grants access to the USB Pro Controller `057e:2069`.
     It is outside the BLE reader's allowlist.

4. **Separate** rotates each half for sideways play with SL and SR facing
   up. In BLE mode each stick drives its pad's left stick. SL/SR map to
   the shoulders and minus or plus acts as Start. In combined mode face
   buttons follow physical Xbox positions, minus/plus are Back/Start and
   ZL/ZR are digital triggers. The layout setting also controls SDL's
   global Joy-Con combination hint, which can affect older Joy-Cons.
   SDL environment overrides can take precedence.

### Direct connections and device selection

These are top-level options in `~/.config/stargaze/client.toml`, before
any table headers. BLE scanning defaults to off. The remaining defaults
combine the first matching left and right halves.

```toml
usb_forward = true
gamepad_passthrough = true
joycon2_ble = true
split_joycons = false
# Optional filters from stargaze-joycon2 --scan
# joycon2_left = "AA:BB:CC:DD:EE:01"
# joycon2_right = "AA:BB:CC:DD:EE:02"
```

Run `stargaze-joycon2 --scan` while the controllers advertise, outside
the input test or a stream. Pin addresses when more than one pair is
nearby. The reader retains the first address per side until it stops.
It serializes connection attempts, retries lost links, and neutralizes
only the lost half of a combined pad. If both go away, the slot is freed.
In split mode a missing half releases only its own slot. Re-advertise
with SYNC if waking a controller does not reconnect it.

The controller screen lists eligible external Valve USB devices, even
when SDL cannot open them. **Local / SDL** excludes that receiver from
USB/IP and allows local SDL emulation when available. It does not mute
the pad. The launcher stores exclusions in `usb_local` by VID, PID and
serial, falling back to USB port for devices without a serial. The Deck
handoff remains separate and disables local evdev and SDL pad forwarding.
The test shows local SDL inputs and battery categories when available.
The actual evdev grab result is known only at session start, in the logs.

## What travels over the network

- Each Valve receiver has its own USB/IP tunnel and reserved VHCI port.
  Native USB preserves the device interfaces used by Steam Input, including
  motion and feedback where supported. The original `28de:1142` and
  2026 `28de:1304` receivers can both be selected in one scan.
- Evdev clones, SDL emulation and the BLE reader share four slots. Native
  USB devices enumerate separately. Slot numbers do not control Steam or
  game player order. SDL event paths identify individual evdev nodes. On
  backends without an event path, matching falls back to VID/PID, so mixed
  capture methods for identical models can still be ambiguous.
- The BLE reader pipes reports directly to the client without creating
  local pads. The current SDL and BLE paths carry buttons, sticks and
  triggers. No gyro, rumble, optical mouse, C/capture, battery telemetry or
  grip paddles are forwarded by these paths. BLE uses nominal stick
  centers with a dead zone. It does not read factory calibration.
  Use the keyboard quit shortcut or another controller to exit a BLE session.

## Linux support and troubleshooting

The [upstream kernel configuration](https://github.com/torvalds/linux/blob/master/drivers/hid/Kconfig)
and [device table](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-nintendo.c)
include wired Switch 2 support. This setup does not require that newer
driver on Athena's 6.18 kernel. [SDL 3.4.20](https://github.com/libsdl-org/SDL/blob/release-3.4.20/src/joystick/hidapi/SDL_hidapi_switch2.c)
has a libusb configuration path, and [SDL HIDAPI](https://github.com/libsdl-org/SDL/blob/release-3.4.20/src/joystick/hidapi/SDL_hidapijoystick.c)
can form a synthetic `057e:2068` pair. Cloning the two individual evdev
nodes would risk extra pads. Forwarding each USB device would instead
require compatible pairing software on Zeus and would not solve Bluetooth.
[SDL main](https://github.com/libsdl-org/SDL/blob/main/src/joystick/hidapi/SDL_hidapi_switch2.c)
still rejects Bluetooth initialization at the time of this investigation.
I could not confirm native Joy-Con 2 BLE support in Steam Input.

The helper uses Bleak and stock BlueZ for scanning. For a matching Nintendo
advertisement it opens a Linux L2CAP socket on the fixed ATT channel using
Python 3.14 or newer. This avoids secondary service discovery, which timed
out on Athena or returned no common input characteristic. Only the two
Joy-Con addresses are connected. The [fixed attribute layout](https://github.com/novakpetya/bluez-switch2/blob/main/switch2.c)
identifies the notification and command handles. See the [common report and
advertisement specification](https://github.com/novakpetya/linux-switch2/blob/main/PROTOCOL.md)
and the short notification/feature-enable approach demonstrated by
[jc2mouse](https://github.com/coffincolors/jc2mouse). A notification is
63 bytes without the USB report ID. The helper adds a one-byte side tag
(`L` or `R`, lowercase on disconnect). The client forwards only changes.

If scanning succeeds but no reports arrive,
check Bluetooth power and disconnect competing clients. Watch the terminal
for each side's `streaming` message. The short setup may fail on
some firmware. Use the grip if retries fail. An alternative for a dedicated
Linux setup is [bluez-switch2](https://github.com/novakpetya/bluez-switch2)
with [linux-switch2](https://github.com/novakpetya/linux-switch2). It needs
a custom BlueZ build and kernel modules and offers additional motion and
rumble support locally. Disable Stargaze BLE when using another driver.

### Hardware acceptance check

On Zeus check `lsusb` for both Valve IDs, then unplug one receiver and
check the other still controls its player. In Steam's input test check
for one additional Xbox pad in combined mode, two in separate mode.
Hold a stick, disconnect that half, verify it recenters and the other
player keeps working, then reconnect. End the session and check both
receivers return to Athena and the virtual pads disappear from Zeus.
