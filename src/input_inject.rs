use std::collections::HashSet;

use evdev::uinput::VirtualDeviceBuilder;
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, EventType, InputEvent, Key, RelativeAxisType,
    UinputAbsSetup,
};

pub struct InputInjector {
    keyboard: Option<evdev::uinput::VirtualDevice>,
    mouse: Option<evdev::uinput::VirtualDevice>,
    /// Keys/buttons currently held down, so they can be released if the
    /// connection drops mid-press while the devices stay alive.
    pressed_keys: HashSet<u16>,
    pressed_buttons: HashSet<u16>,
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            keyboard: None,
            mouse: None,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
        }
    }

    pub fn setup(&mut self) -> anyhow::Result<()> {
        // Create virtual keyboard with all standard keys (excluding mouse buttons)
        let mut keys = AttributeSet::<Key>::new();
        for code in 0..0x2ff_u16 {
            let key = Key::new(code);
            if key == Key::BTN_LEFT
                || key == Key::BTN_RIGHT
                || key == Key::BTN_MIDDLE
                || key == Key::BTN_SIDE
                || key == Key::BTN_EXTRA
            {
                continue;
            }
            keys.insert(key);
        }

        let keyboard = VirtualDeviceBuilder::new()?
            .name("BlueCross Virtual Keyboard")
            .with_keys(&keys)?
            .build()?;
        log::info!("Virtual keyboard created");
        self.keyboard = Some(keyboard);

        // Create virtual mouse
        let mut buttons = AttributeSet::<Key>::new();
        buttons.insert(Key::BTN_LEFT);
        buttons.insert(Key::BTN_RIGHT);
        buttons.insert(Key::BTN_MIDDLE);
        buttons.insert(Key::BTN_SIDE);
        buttons.insert(Key::BTN_EXTRA);

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_X);
        rel_axes.insert(RelativeAxisType::REL_Y);
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        let mouse = VirtualDeviceBuilder::new()?
            .name("BlueCross Virtual Mouse")
            .with_keys(&buttons)?
            .with_relative_axes(&rel_axes)?
            .build()?;
        log::info!("Virtual mouse created");
        self.mouse = Some(mouse);

        Ok(())
    }

    pub fn inject_key(&mut self, code: u16, value: i32) {
        track(&mut self.pressed_keys, code, value);
        if let Some(ref mut kb) = self.keyboard {
            let events = [
                InputEvent::new(EventType::KEY, code, value),
                InputEvent::new(EventType::SYNCHRONIZATION, 0, 0),
            ];
            let _ = kb.emit(&events);
        }
    }

    pub fn inject_mouse_move(&mut self, dx: i32, dy: i32) {
        if let Some(ref mut mouse) = self.mouse {
            let mut events = Vec::with_capacity(3);
            if dx != 0 {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_X.0,
                    dx,
                ));
            }
            if dy != 0 {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_Y.0,
                    dy,
                ));
            }
            if !events.is_empty() {
                events.push(InputEvent::new(EventType::SYNCHRONIZATION, 0, 0));
                let _ = mouse.emit(&events);
            }
        }
    }

    pub fn inject_mouse_button(&mut self, button: u16, value: i32) {
        track(&mut self.pressed_buttons, button, value);
        if let Some(ref mut mouse) = self.mouse {
            let events = [
                InputEvent::new(EventType::KEY, button, value),
                InputEvent::new(EventType::SYNCHRONIZATION, 0, 0),
            ];
            let _ = mouse.emit(&events);
        }
    }

    pub fn inject_mouse_scroll(&mut self, dx: i32, dy: i32) {
        if let Some(ref mut mouse) = self.mouse {
            let mut events = Vec::with_capacity(3);
            if dy != 0 {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_WHEEL.0,
                    dy,
                ));
            }
            if dx != 0 {
                events.push(InputEvent::new(
                    EventType::RELATIVE,
                    RelativeAxisType::REL_HWHEEL.0,
                    dx,
                ));
            }
            if !events.is_empty() {
                events.push(InputEvent::new(EventType::SYNCHRONIZATION, 0, 0));
                let _ = mouse.emit(&events);
            }
        }
    }

    /// Release every key and button still held down.
    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.pressed_keys) {
            self.inject_key(code, 0);
        }
        for button in std::mem::take(&mut self.pressed_buttons) {
            self.inject_mouse_button(button, 0);
        }
    }

    pub fn close(&mut self) {
        self.release_all();
        self.keyboard = None;
        self.mouse = None;
    }
}

/// Update a held-down set from an EV_KEY value (0 = release, 1 = press, 2 = repeat).
fn track(pressed: &mut HashSet<u16>, code: u16, value: i32) {
    if value == 0 {
        pressed.remove(&code);
    } else {
        pressed.insert(code);
    }
}

/// Range of the virtual absolute pointer axes; `PointerAbs` messages carry
/// coordinates pre-normalized to this range.
pub const ABS_RANGE: i32 = 65535;

/// Injector for the remote-desktop server: a virtual keyboard plus an
/// absolute-positioning pointer (QEMU-tablet style: ABS_X/ABS_Y + buttons +
/// wheel). Absolute positioning lets the viewer click exactly where it sees
/// the cursor, and libinput maps such tablet-like devices natively on every
/// Wayland compositor.
pub struct RdInjector {
    keyboard: evdev::uinput::VirtualDevice,
    pointer: evdev::uinput::VirtualDevice,
}

impl RdInjector {
    pub fn setup() -> anyhow::Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for code in 0..0x2ff_u16 {
            let key = Key::new(code);
            if key == Key::BTN_LEFT
                || key == Key::BTN_RIGHT
                || key == Key::BTN_MIDDLE
                || key == Key::BTN_SIDE
                || key == Key::BTN_EXTRA
            {
                continue;
            }
            keys.insert(key);
        }
        let keyboard = VirtualDeviceBuilder::new()?
            .name("BlueCross RD Keyboard")
            .with_keys(&keys)?
            .build()?;
        log::info!("Virtual RD keyboard created");

        let mut buttons = AttributeSet::<Key>::new();
        buttons.insert(Key::BTN_LEFT);
        buttons.insert(Key::BTN_RIGHT);
        buttons.insert(Key::BTN_MIDDLE);
        buttons.insert(Key::BTN_SIDE);
        buttons.insert(Key::BTN_EXTRA);

        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        let abs = AbsInfo::new(ABS_RANGE / 2, 0, ABS_RANGE, 0, 0, 0);
        let pointer = VirtualDeviceBuilder::new()?
            .name("BlueCross RD Pointer")
            .with_keys(&buttons)?
            .with_relative_axes(&rel_axes)?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisType::ABS_X, abs))?
            .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisType::ABS_Y, abs))?
            .build()?;
        log::info!("Virtual RD absolute pointer created");

        Ok(Self { keyboard, pointer })
    }

    pub fn inject_key(&mut self, code: u16, value: i32) {
        let events = [
            InputEvent::new(EventType::KEY, code, value),
            InputEvent::new(EventType::SYNCHRONIZATION, 0, 0),
        ];
        let _ = self.keyboard.emit(&events);
    }

    pub fn inject_pointer_abs(&mut self, x: u16, y: u16) {
        let events = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, x as i32),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, y as i32),
            InputEvent::new(EventType::SYNCHRONIZATION, 0, 0),
        ];
        let _ = self.pointer.emit(&events);
    }

    pub fn inject_button(&mut self, button: u16, value: i32) {
        let events = [
            InputEvent::new(EventType::KEY, button, value),
            InputEvent::new(EventType::SYNCHRONIZATION, 0, 0),
        ];
        let _ = self.pointer.emit(&events);
    }

    pub fn inject_scroll(&mut self, dx: i32, dy: i32) {
        let mut events = Vec::with_capacity(3);
        if dy != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE,
                RelativeAxisType::REL_WHEEL.0,
                dy,
            ));
        }
        if dx != 0 {
            events.push(InputEvent::new(
                EventType::RELATIVE,
                RelativeAxisType::REL_HWHEEL.0,
                dx,
            ));
        }
        if !events.is_empty() {
            events.push(InputEvent::new(EventType::SYNCHRONIZATION, 0, 0));
            let _ = self.pointer.emit(&events);
        }
    }
}
