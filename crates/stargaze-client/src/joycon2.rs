//! Optional BLE input. The helper owns `BlueZ` connections, never a local
//! virtual controller. See docs/couch-coop.md for the common report format.

use std::{
    process::Stdio,
    sync::{Arc, mpsc::Sender},
    time::Duration,
};

use stargaze_core::{
    config::ClientConfig,
    input::{GamepadAxis as Axis, GamepadButton as Button, InputEvent},
};
use tokio::{io::AsyncReadExt, process::Command, sync::oneshot, task::JoinHandle};
use tracing::{info, warn};

use crate::gamepad::{PadKey, SharedGamepads};

pub(crate) struct Reader {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Reader {
    pub(crate) fn start(
        cfg: &ClientConfig,
        shared: Arc<SharedGamepads>,
        tx: Sender<InputEvent>,
    ) -> Self {
        let mut command = Command::new("stargaze-joycon2");
        command
            .arg("--stream")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        for (flag, address) in [
            ("--left", &cfg.joycon2_left),
            ("--right", &cfg.joycon2_right),
        ] {
            if !address.is_empty() {
                command.arg(flag).arg(address);
            }
        }
        let mut pair = Pair {
            shared,
            tx,
            split: cfg.split_joycons,
            halves: [None; 2],
        };
        let (stop, mut shutdown) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    warn!("Cannot launch stargaze-joycon2: {error}. See docs/couch-coop.md");
                    return;
                }
            };
            let Some(mut pipe) = child.stdout.take() else {
                return;
            };
            let mut frame = [0; 64];
            loop {
                tokio::select! {
                    _ = &mut shutdown => break,
                    result = pipe.read_exact(&mut frame) => {
                        if let Err(error) = result {
                            warn!("Joy-Con 2 reader stopped: {error}");
                            break;
                        }
                        pair.update(&frame);
                    }
                }
            }
            pair.disconnect(0);
            pair.disconnect(1);
            // Closing stdin lets the helper disconnect both peripherals.
            drop(child.stdin.take());
            if tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        });
        Self { stop, task }
    }

    pub(crate) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

#[derive(Default, Clone, Copy)]
struct Half {
    buttons: u8,
    misc: u8,
    x: i16,
    y: i16,
}

fn stick(value: i16) -> i16 {
    // Nominal midpoint and dead zone until factory calibration is available.
    let delta = value - 2048;
    (delta.abs() - 100).max(0).saturating_mul(24) * delta.signum()
}

type Controls = ([(Button, bool); 8], [(Axis, i16); 3]);

impl Half {
    fn decode(side: usize, report: &[u8]) -> Self {
        let offset = 10 + 3 * side;
        let x = i16::from(report[offset]) | i16::from(report[offset + 1] & 15) << 8;
        let y = i16::from(report[offset + 1] >> 4) | i16::from(report[offset + 2]) << 4;
        Self {
            buttons: report[6 - 2 * side],
            misc: report[5],
            x: stick(x),
            y: -stick(y),
        }
    }

    fn controls(self, right: bool, split: bool) -> Controls {
        use Button::{
            Back, DPadDown, DPadLeft, DPadRight, DPadUp, East, Guide, LeftShoulder, LeftStick,
            North, RightShoulder, RightStick, South, Start, West,
        };
        let face = match (right, split) {
            (false, false) => [DPadDown, DPadUp, DPadRight, DPadLeft],
            (true, false) => [West, North, South, East],
            // Rotate the halves with SL and SR facing up.
            (false, true) => [East, West, North, South],
            (true, true) => [North, East, West, South],
        };
        let (x, y) = match (right, split) {
            (_, false) => (self.x, self.y),
            (false, true) => (self.y, -self.x),
            (true, true) => (-self.y, self.x),
        };
        let (ax, ay, click) = if right && !split {
            (Axis::RightX, Axis::RightY, RightStick)
        } else {
            (Axis::LeftX, Axis::LeftY, LeftStick)
        };
        let trigger = if right {
            Axis::TriggerRight
        } else {
            Axis::TriggerLeft
        };
        let key = |mask: u8| self.buttons & mask != 0;
        let misc = |mask: u8| self.misc & mask != 0;
        let menu = if right {
            (Start, misc(2))
        } else if split {
            (Start, misc(1))
        } else {
            (Back, misc(1))
        };
        let shoulder = if right { RightShoulder } else { LeftShoulder };
        let extra = if split {
            (RightShoulder, key(16))
        } else if right {
            (Guide, misc(16))
        } else {
            (Guide, false)
        };
        (
            [
                (face[0], key(1)),
                (face[1], key(2)),
                (face[2], key(4)),
                (face[3], key(8)),
                (click, misc(if right { 4 } else { 8 })),
                menu,
                if split {
                    (LeftShoulder, key(32))
                } else {
                    (shoulder, key(64))
                },
                extra,
            ],
            [
                (ax, x),
                (ay, y),
                (trigger, if key(128) { i16::MAX } else { 0 }),
            ],
        )
    }
}

struct Pair {
    shared: Arc<SharedGamepads>,
    tx: Sender<InputEvent>,
    split: bool,
    halves: [Option<Half>; 2],
}

impl Pair {
    fn key(&self, side: usize) -> PadKey {
        PadKey::JoyCon2(self.split && side == 1)
    }

    fn update(&mut self, frame: &[u8; 64]) {
        let side = match frame[0] {
            b'L' => 0,
            b'R' => 1,
            b'l' => return self.disconnect(0),
            b'r' => return self.disconnect(1),
            _ => return,
        };
        let key = self.key(side);
        let pad = if let Some(pad) = self.shared.get(&key) {
            pad
        } else {
            let Some(pad) = self.shared.allocate(&key) else {
                return;
            };
            info!(pad, split = self.split, "Joy-Con 2 BLE input active");
            let _ = self.tx.send(InputEvent::GamepadConnected { pad });
            pad
        };
        let next = Half::decode(side, &frame[1..]);
        self.publish(side, pad, next);
        self.halves[side] = Some(next);
    }

    fn publish(&self, side: usize, pad: u8, next: Half) {
        let (buttons, axes) = next.controls(side == 1, self.split);
        let (old_buttons, old_axes) = self.halves[side]
            .unwrap_or_default()
            .controls(side == 1, self.split);
        for ((button, pressed), (_, was)) in buttons.into_iter().zip(old_buttons) {
            if pressed != was {
                let _ = self.tx.send(InputEvent::GamepadButton {
                    pad,
                    button,
                    pressed,
                });
            }
        }
        for ((axis, value), (_, was)) in axes.into_iter().zip(old_axes) {
            if value != was {
                let _ = self.tx.send(InputEvent::GamepadAxis { pad, axis, value });
            }
        }
    }

    fn disconnect(&mut self, side: usize) {
        if self.halves[side].is_none() {
            return;
        }
        let key = self.key(side);
        if let Some(pad) = self.shared.get(&key) {
            if self.split || self.halves[1 - side].is_none() {
                let _ = self.tx.send(InputEvent::GamepadDisconnected { pad });
                self.shared.release(&key);
            } else {
                self.publish(side, pad, Half::default());
            }
        }
        self.halves[side] = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn setup(split: bool) -> (Pair, mpsc::Receiver<InputEvent>) {
        let (tx, rx) = mpsc::channel();
        (
            Pair {
                shared: SharedGamepads::new(),
                tx,
                split,
                halves: [None; 2],
            },
            rx,
        )
    }

    fn report(side: u8) -> [u8; 64] {
        let mut frame = [0; 64];
        frame[0] = side;
        // Two packed 12-bit sticks centered at 0x800.
        frame[11..17].copy_from_slice(&[0, 8, 128, 0, 8, 128]);
        frame
    }

    #[test]
    fn combined_reconnect_neutralizes_only_missing_half() {
        let (mut pair, rx) = setup(false);
        let shared = &pair.shared.clone();
        let other = PadKey::Sdl(7);
        assert_eq!(shared.allocate(&other), Some(0));
        let mut left = report(b'L');
        left[7] = 2;
        let mut right = report(b'R');
        right[5] = 4;
        pair.update(&right);
        pair.update(&left);
        pair.update(&right);
        let up = |pressed| InputEvent::GamepadButton {
            pad: 1,
            button: Button::DPadUp,
            pressed,
        };
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                InputEvent::GamepadConnected { pad: 1 },
                InputEvent::GamepadButton {
                    pad: 1,
                    button: Button::South,
                    pressed: true
                },
                up(true),
            ]
        );
        pair.update(&report(b'l'));
        pair.update(&left);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [up(false), up(true)]);
        pair.disconnect(0);
        pair.disconnect(1);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [up(false), InputEvent::GamepadDisconnected { pad: 1 }]
        );
        assert_eq!(shared.get(&other), Some(0));
    }

    #[test]
    fn split_rotates_sticks_and_releases_independent_slots() {
        let (mut pair, rx) = setup(true);
        let mut left = report(b'L');
        left[7] = 0x28;
        left[11..14].copy_from_slice(&[255, 15, 128]);
        pair.update(&left);
        let mut right = report(b'R');
        right[14..17].copy_from_slice(&[255, 15, 128]);
        pair.update(&right);
        pair.disconnect(0);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.contains(&InputEvent::GamepadButton {
            pad: 0,
            button: Button::LeftShoulder,
            pressed: true
        }));
        assert!(events.contains(&InputEvent::GamepadButton {
            pad: 0,
            button: Button::South,
            pressed: true
        }));
        assert!(events.contains(&InputEvent::GamepadAxis {
            pad: 0,
            axis: Axis::LeftY,
            value: -i16::MAX
        }));
        assert!(events.contains(&InputEvent::GamepadAxis {
            pad: 1,
            axis: Axis::LeftY,
            value: i16::MAX
        }));
        assert_eq!(pair.shared.get(&pair.key(1)), Some(1));
        assert_eq!(pair.shared.get(&pair.key(0)), None);
    }
}
