//! Controls tab: every keyboard/mouse binding (two inputs per control),
//! conflicts, reset; mouse look settings. A binding is changed by clicking
//! a slot and then pressing a key or mouse button (or turning the wheel)
//! anywhere in the window.

use crate::linux::app::{App, Capturing};
use eframe::egui;
use egui::{Event, Key};
use tlg_config::bindings::{self, Bindings, CONTROLS, Input};

/// The Windows VK code of an egui Key (the small table the task asks for;
/// a key with no VK equivalent cannot be captured here).
fn vk_of(key: Key) -> Option<u8> {
    let named = |k: Key| Some(k);
    let k = named(key)?;
    Some(match k {
        Key::A => b'A',
        Key::B => b'B',
        Key::C => b'C',
        Key::D => b'D',
        Key::E => b'E',
        Key::F => b'F',
        Key::G => b'G',
        Key::H => b'H',
        Key::I => b'I',
        Key::J => b'J',
        Key::K => b'K',
        Key::L => b'L',
        Key::M => b'M',
        Key::N => b'N',
        Key::O => b'O',
        Key::P => b'P',
        Key::Q => b'Q',
        Key::R => b'R',
        Key::S => b'S',
        Key::T => b'T',
        Key::U => b'U',
        Key::V => b'V',
        Key::W => b'W',
        Key::X => b'X',
        Key::Y => b'Y',
        Key::Z => b'Z',
        Key::Num0 => b'0',
        Key::Num1 => b'1',
        Key::Num2 => b'2',
        Key::Num3 => b'3',
        Key::Num4 => b'4',
        Key::Num5 => b'5',
        Key::Num6 => b'6',
        Key::Num7 => b'7',
        Key::Num8 => b'8',
        Key::Num9 => b'9',
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        Key::F13 => 0x7C,
        Key::F14 => 0x7D,
        Key::F15 => 0x7E,
        Key::F16 => 0x7F,
        Key::F17 => 0x80,
        Key::F18 => 0x81,
        Key::F19 => 0x82,
        Key::F20 => 0x83,
        Key::F21 => 0x84,
        Key::F22 => 0x85,
        Key::F23 => 0x86,
        Key::F24 => 0x87,
        Key::Enter => 0x0D,
        Key::Tab => 0x09,
        Key::Backspace => 0x08,
        Key::Escape => 0x1B,
        Key::Space => 0x20,
        Key::Insert => 0x2D,
        Key::Delete => 0x2E,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::ArrowUp => 0x26,
        Key::ArrowDown => 0x28,
        Key::ArrowLeft => 0x25,
        Key::ArrowRight => 0x27,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
        Key::OpenBracket => 0xDB,
        Key::CloseBracket => 0xDD,
        Key::Semicolon => 0xBA,
        Key::Quote => 0xDE,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Slash => 0xBF,
        Key::Backslash => 0xDC,
        Key::Backtick => 0xC0,
        _ => return None,
    })
}

fn slot_text(b: &Bindings, row: usize, slot: usize) -> String {
    let Some(info) = CONTROLS.get(row) else {
        return String::new();
    };
    b.inputs(info.control).get(slot).map(|&i| bindings::input_label(i)).unwrap_or_default()
}

fn parse_sens(s: &str) -> Option<f32> {
    s.trim().replace(',', ".").parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0 && *v <= 100.0)
}

/// The tab's content: the bindings list, the rebind buttons and the mouse
/// settings. While `app.capturing` is set, the next key, mouse button or
/// wheel turn (this frame) becomes the slot's input.
pub fn show(ctx: &egui::Context, app: &mut App, ui: &mut egui::Ui) {
    // (The input of this frame is consumed by the widgets below: the
    // capture sees it first, before anything else can take it.)
    handle_capture(ctx, app);

    ui.horizontal(|ui| {
        ui.label("Click a slot, then press a key, click a mouse button or turn the wheel.");
    });

    egui::ScrollArea::vertical().max_height(430.0).show(ui, |ui| {
        let mut group = String::new();
        for (row, info) in CONTROLS.iter().enumerate() {
            if info.group != group {
                group = info.group.into();
                ui.add_space(6.0);
                ui.label(egui::RichText::new(&group).strong());
            }
            let (p, s) = (slot_text(&app.bindings, row, 0), slot_text(&app.bindings, row, 1));
            ui.horizontal(|ui| {
                ui.label(info.label);
                let pt = if p.is_empty() { "(empty)".to_string() } else { p };
                let st = if s.is_empty() { "(empty)".to_string() } else { s };
                if ui.button(pt).clicked() {
                    app.capturing = Some(Capturing { row, slot: 0, mouse: true });
                    app.status = format!("{} (primary): press a key, click a mouse button or turn the wheel.", info.label);
                }
                if ui.button(st).clicked() {
                    app.capturing = Some(Capturing { row, slot: 1, mouse: true });
                    app.status = format!("{} (secondary): press a key, click a mouse button or turn the wheel.", info.label);
                }
                if ui.button("Clear").clicked() {
                    app.bindings.set_slot(info.control, 1, None);
                    app.bindings.set_slot(info.control, 0, None);
                    app.save_bindings();
                }
            });
        }
    });

    // (The capture's answer arrived this frame: it was taken before the
    // widgets below could use it.)

    ui.horizontal(|ui| {
        if ui.button("Reset to defaults").clicked() {
            let b = Bindings::default();
            app.bindings = b;
            app.save_bindings();
        }
    });

    ui.separator();
    ui.label(egui::RichText::new("Mouse").strong());
    if ui.checkbox(&mut app.bindings.mouse_look, "Mouse look").changed() {
        app.save_bindings();
    }
    ui.horizontal(|ui| {
        ui.label("Sensitivity X:");
        let mut sx = format!("{}", app.bindings.sensitivity_x);
        if ui.add(egui::TextEdit::singleline(&mut sx)).lost_focus() {
            match parse_sens(&sx) {
                Some(v) => {
                    app.bindings.sensitivity_x = v;
                    app.save_bindings();
                }
                None => app.status = "Sensitivity: a number above 0 and up to 100 (1.0 is the default).".into(),
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Sensitivity Y:");
        let mut sy = format!("{}", app.bindings.sensitivity_y);
        if ui.add(egui::TextEdit::singleline(&mut sy)).lost_focus() {
            match parse_sens(&sy) {
                Some(v) => {
                    app.bindings.sensitivity_y = v;
                    app.save_bindings();
                }
                None => app.status = "Sensitivity: a number above 0 and up to 100 (1.0 is the default).".into(),
            }
        }
    });
    if ui.checkbox(&mut app.bindings.invert_x, "Invert X").changed() {
        app.save_bindings();
    }
    if ui.checkbox(&mut app.bindings.invert_y, "Invert Y").changed() {
        app.save_bindings();
    }
    if ui.checkbox(&mut app.bindings.menu_mouse, "Mouse in menus").changed() {
        app.save_bindings();
    }
    ui.horizontal(|ui| {
        ui.label("Release the mouse:");
        let rk = bindings::key_name(app.bindings.release_key);
        ui.label(egui::RichText::new(&rk));
        if ui.button("Change...").clicked() {
            app.capturing = Some(Capturing { row: usize::MAX, slot: 0, mouse: false });
            app.status = "Release key: press a key.".into();
        }
    });
}

/// Takes this frame's key, mouse button or wheel turn as the pending
/// capture's answer (a key anywhere in the window; mouse buttons and the
/// wheel only for slots, as the Windows capture window allows them).
fn handle_capture(ctx: &egui::Context, app: &mut App) {
    let Some(c) = app.capturing.take() else {
        return;
    };
    let events = ctx.input(|i| i.raw.events.clone());
    let mut got = None;
    for e in &events {
        match e {
            Event::Key { pressed, key, .. } if *pressed => {
                if let Some(vk) = vk_of(*key) {
                    got = Some(Some(Input::Key(vk)));
                }
            }
            Event::PointerButton { button, pressed, .. } if c.mouse && *pressed => {
                // (The egui button number is the host mouse button number:
                // the enum's discriminants are exactly 0-4, in that order.)
                got = Some(Some(Input::Mouse(*button as u8)));
            }
            Event::MouseWheel { delta, .. } if c.mouse => {
                // (winit's wheel delta is up-positive: up = WheelUp.)
                let d = delta.y;
                if d > 0.0 {
                    got = Some(Some(Input::WheelUp));
                } else if d < 0.0 {
                    got = Some(Some(Input::WheelDown));
                }
            }
            _ => {}
        }
        if got.is_some() {
            break;
        }
    }
    let Some(got) = got else {
        // (No usable input this frame: keep waiting.)
        app.capturing = Some(c);
        return;
    };
    let Some(input) = got else {
        return;
    };
    match c.row {
        usize::MAX => {
            // (The release key: a key only - the capture took no mouse or
            // wheel, so `input` is a key.)
            if let Input::Key(k) = input {
                app.bindings.release_key = k;
                app.save_bindings();
                app.status = format!("Release key: {} (saved; applies the next time the game starts).", bindings::input_label(input));
            } else {
                app.status = "Release key: a key (not a mouse button) is needed.".into();
            }
        }
        row => {
            let Some(info) = CONTROLS.get(row) else {
                return;
            };
            let others: Vec<_> = app.bindings.bound_to(input).into_iter().filter(|x| *x != info.control).collect();
            if !others.is_empty() {
                let names: Vec<&str> = others.iter().filter_map(|c| bindings::control_info(*c)).map(|ci| ci.label).collect();
                app.status = format!(
                    "{} is already used for: {}. (It now drives all of them; Clear frees it.)",
                    bindings::input_label(input),
                    names.join(", ")
                );
            }
            app.bindings.set_slot(info.control, c.slot, Some(input));
            app.save_bindings();
            app.status = format!(
                "{}: {} (saved; applies the next time the game starts).",
                info.label,
                bindings::input_label(input)
            );
        }
    }
}
