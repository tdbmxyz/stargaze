//! Launcher controller preferences and local input monitor.

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use sdl2::{
    controller::{Axis, Button, GameController},
    rect::Rect,
};
use stargaze_core::{config::ClientConfig, input::InputEvent};

use super::widgets::{FocusList, NavEvent, Ui, palette};
use crate::{gamepad::SharedGamepads, joycon2::Reader, usb};

pub(super) struct ControllerPage {
    pub focus: FocusList,
    pub close: bool,
    pub testing: bool,
    receivers: Vec<(String, String)>,
    scanned: Option<Instant>,
}

impl Default for ControllerPage {
    fn default() -> Self {
        Self {
            focus: FocusList::new(4),
            close: false,
            testing: false,
            receivers: Vec::new(),
            scanned: None,
        }
    }
}

impl ControllerPage {
    pub fn refresh(&mut self) {
        if self.testing
            || self
                .scanned
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let mut receivers = usb::preferences();
        receivers.truncate(5);
        if receivers != self.receivers {
            self.receivers = receivers;
            self.focus.resize(4 + self.receivers.len());
            // A hotplug must not silently move focus to a different device.
            self.focus.focus = self.focus.focus.min(2);
        }
        self.scanned = Some(Instant::now());
    }

    pub fn update(&mut self, event: &NavEvent, rects: &[Rect], cfg: &mut ClientConfig) -> bool {
        if self.testing {
            if matches!(event, NavEvent::Back | NavEvent::PointerClick(..)) {
                self.testing = false;
            }
            return false;
        }
        match event {
            NavEvent::Up => self.focus.up(),
            NavEvent::Down => self.focus.down(),
            NavEvent::Back => self.close = true,
            NavEvent::PointerMove(x, y) => {
                self.focus.focus_at(rects, *x, *y);
            }
            NavEvent::PointerClick(x, y) => {
                if self.focus.focus_at(rects, *x, *y).is_some() {
                    return self.update(&NavEvent::Activate, rects, cfg);
                }
            }
            NavEvent::Activate | NavEvent::Left | NavEvent::Right => {
                match self.focus.focus {
                    0 => cfg.joycon2_ble = !cfg.joycon2_ble,
                    1 => cfg.split_joycons = !cfg.split_joycons,
                    2 if !matches!(event, NavEvent::Activate) => return false,
                    2 => {
                        self.testing = true;
                        return false;
                    }
                    row => {
                        let Some((id, _)) = self.receivers.get(row - 3) else {
                            self.close = matches!(event, NavEvent::Activate);
                            return false;
                        };
                        if !cfg.usb_forward {
                            return false;
                        }
                        if cfg.usb_local.contains(id) {
                            cfg.usb_local.retain(|entry| entry != id);
                        } else {
                            cfg.usb_local.push(id.clone());
                        }
                    }
                }
                return true;
            }
            _ => {}
        }
        false
    }

    pub fn draw(
        &self,
        cfg: &ClientConfig,
        rects: &[Rect],
        pads: &[GameController],
        test: &InputTest,
        ui: &mut Ui,
    ) {
        if self.testing {
            test.draw(cfg, pads, ui);
            return;
        }
        let f = self.focus.focus;
        ui.text(
            "Controllers   /   Session preferences",
            80,
            110,
            18,
            palette::TEXT_DIM,
        );
        ui.toggle(
            rects[0],
            "Joy-Con 2 Bluetooth LE   ·   requires stargaze-joycon2",
            cfg.joycon2_ble,
            f == 0,
        );
        ui.choice(
            rects[1],
            "Joy-Con layout",
            if cfg.split_joycons {
                "Separate  ·  sideways"
            } else {
                "Combined"
            },
            f == 1,
        );
        ui.button(rects[2], "Test inputs", f == 2);
        for (i, (id, name)) in self.receivers.iter().enumerate() {
            let native = cfg.usb_forward && !cfg.usb_local.contains(id);
            ui.choice(
                rects[3 + i],
                name,
                if native { "Native USB" } else { "Local / SDL" },
                f == 3 + i,
            );
        }
        ui.button(
            rects[3 + self.receivers.len()],
            "Back",
            f == self.focus.count - 1,
        );
        ui.hint_bar(if cfg.usb_forward {
            "A/Enter change   B/Esc back   ·   USB preferences apply on connect"
        } else {
            "USB forwarding disabled in Settings   ·   B/Esc back"
        });
    }
}

#[derive(Default)]
pub(super) struct InputTest {
    reader: Option<(Reader, mpsc::Receiver<InputEvent>)>,
    status: String,
}

impl InputTest {
    pub fn tick(&mut self, testing: bool, cfg: &ClientConfig, rt: &tokio::runtime::Handle) {
        if !testing || !cfg.joycon2_ble {
            if let Some((reader, _)) = self.reader.take() {
                rt.block_on(reader.stop());
            }
            return;
        }
        let (_, rx) = self.reader.get_or_insert_with(|| {
            self.status = "Hold SYNC on each half to advertise".into();
            let (tx, rx) = mpsc::channel();
            (Reader::start(cfg, SharedGamepads::new(), tx), rx)
        });
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    self.status = match event {
                        InputEvent::GamepadConnected { pad } => {
                            format!("Pad {} connected", pad + 1)
                        }
                        InputEvent::GamepadDisconnected { pad } => {
                            format!("Pad {} disconnected", pad + 1)
                        }
                        InputEvent::GamepadButton {
                            pad,
                            button,
                            pressed,
                        } => format!(
                            "Pad {}   ·   {button:?}   {}",
                            pad + 1,
                            if pressed { "pressed" } else { "released" }
                        ),
                        InputEvent::GamepadAxis { pad, axis, value } => {
                            format!("Pad {}   ·   {axis:?}   {value}", pad + 1)
                        }
                        _ => continue,
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.status = "Reader stopped. Check stargaze-joycon2 and Bluetooth.".into();
                    break;
                }
            }
        }
    }

    fn draw(&self, cfg: &ClientConfig, pads: &[GameController], ui: &mut Ui) {
        ui.text(
            "Input test   /   Local controllers",
            80,
            110,
            18,
            palette::TEXT_DIM,
        );
        if cfg.joycon2_ble {
            ui.text(
                "Joy-Con 2   ·   Bluetooth LE   ·   Xbox emulation",
                80,
                155,
                22,
                palette::TEXT,
            );
            ui.text(&self.status, 80, 189, 18, palette::ACCENT);
        }
        if pads.is_empty() && !cfg.joycon2_ble {
            ui.text("No SDL gamepads detected", 80, 250, 22, palette::TEXT_DIM);
        }
        let mut y = 242;
        for pad in pads.iter().take(6) {
            let name: String = pad.name().chars().take(55).collect();
            ui.text(&name, 80, y, 22, palette::TEXT);
            ui.text_right(&details(pad), 1200, y, 18, palette::TEXT_DIM);
            ui.text(&inputs(pad), 80, y + 31, 18, palette::ACCENT);
            y += 80;
        }
        ui.hint_bar("Move sticks and press buttons   ·   B/Esc or click to return");
    }
}

fn details(pad: &GameController) -> String {
    use sdl2::sys::{self, SDL_JoystickPowerLevel as Power};
    let Ok(id) = i32::try_from(pad.instance_id()) else {
        return String::new();
    };
    // SAFETY: the open controller keeps its joystick alive for these
    // calls on the SDL main thread. The pointer is borrowed.
    let (guid, power) = unsafe {
        let ptr = sys::SDL_JoystickFromInstanceID(id);
        if ptr.is_null() {
            return String::new();
        }
        (
            sys::SDL_JoystickGetGUID(ptr).data,
            sys::SDL_JoystickCurrentPowerLevel(ptr),
        )
    };
    let transport = match u16::from_le_bytes([guid[0], guid[1]]) {
        3 => "USB",
        5 => "Bluetooth",
        _ => "SDL",
    };
    let battery = match power {
        Power::SDL_JOYSTICK_POWER_EMPTY => "  ·  empty",
        Power::SDL_JOYSTICK_POWER_LOW => "  ·  low",
        Power::SDL_JOYSTICK_POWER_MEDIUM => "  ·  medium",
        Power::SDL_JOYSTICK_POWER_FULL => "  ·  full",
        _ => "",
    };
    format!("{transport}{battery}")
}

fn inputs(pad: &GameController) -> String {
    use Axis::{LeftX, LeftY, RightX, RightY, TriggerLeft, TriggerRight};
    use Button::{
        A, B, Back, DPadDown, DPadLeft, DPadRight, DPadUp, Guide, LeftShoulder, LeftStick,
        RightShoulder, RightStick, Start, X, Y,
    };
    let down = [
        A,
        B,
        X,
        Y,
        Start,
        Back,
        Guide,
        LeftShoulder,
        RightShoulder,
        LeftStick,
        RightStick,
        DPadUp,
        DPadDown,
        DPadLeft,
        DPadRight,
    ]
    .into_iter()
    .filter(|&b| pad.button(b))
    .map(|b| format!("{b:?}"))
    .collect::<Vec<_>>()
    .join(" ");
    format!(
        "L ({}, {})    R ({}, {})    LT {}    RT {}    {down}",
        pad.axis(LeftX),
        pad.axis(LeftY),
        pad.axis(RightX),
        pad.axis(RightY),
        pad.axis(TriggerLeft),
        pad.axis(TriggerRight)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_one_receiver_without_disabling_native_usb_for_others() {
        let mut cfg = ClientConfig::default();
        let mut page = ControllerPage {
            focus: FocusList { count: 6, focus: 4 },
            receivers: vec![
                ("dongle".into(), "Original".into()),
                ("puck".into(), "Triton".into()),
            ],
            ..ControllerPage::default()
        };
        assert!(page.update(&NavEvent::Left, &[], &mut cfg));
        assert!(cfg.usb_forward);
        assert_eq!(cfg.usb_local, ["puck"]);
        assert!(page.update(&NavEvent::Activate, &[], &mut cfg));
        assert_eq!(cfg.usb_local, Vec::<String>::new());
    }
}
