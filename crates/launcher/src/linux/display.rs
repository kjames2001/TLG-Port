//! Display tab: window mode, monitor, window size, fullscreen mode and
//! refresh rate, render resolution, vsync, frame-rate limit, new shaders,
//! GPU, volume. (Scaling and its filter: settings.txt, as on Windows.)
//! Changes are saved as they are made (they apply the next time the game
//! starts), written through the same tlg_config settings API.

use crate::linux::app::App;
use eframe::egui;
use crate::linux::sys;
use tlg_config::settings::{self, DisplayMode, FrameCap, NewShaders, VSync};

/// Render resolutions offered besides the display's (16:9, the same list as
/// the Windows launcher).
const RENDER_SIZES: [(u32, u32); 6] = [(1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3200, 1800), (3840, 2160)];

/// The sizes a windowed game may have (the same list as the Windows
/// launcher, clipped to the monitor's work area).
const WINDOW_SIZES: [(u32, u32); 5] = [(1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)];

fn cap_name(c: FrameCap) -> String {
    match c {
        FrameCap::Game => "30 fps".into(),
        FrameCap::Fps60 => "60 fps".into(),
        FrameCap::Fps(n) => format!("{n} fps"),
        FrameCap::Off => "Uncapped (Not recommended)".into(),
    }
}

fn saved(app: &mut App) {
    app.save_settings();
    app.status = "Saved; applies the next time the game starts.".into();
}

/// A monitor's label, as the launcher lists it: the primary one by that
/// name, the others by xrandr's number; the detected refresh rate is shown
/// too (it is xrandr's, not a promise the game can honour).
fn monitor_label(m: &sys::Monitor) -> String {
    let base = if m.primary { "Primary monitor".to_string() } else { format!("Monitor {}", m.name) };
    format!("{base} ({})", m.hz)
}

/// A GPU's label; integrated graphics is marked (it shares the system RAM).
fn gpu_label(g: &sys::Gpu) -> String {
    if g.discrete {
        g.name.clone()
    } else {
        format!("{} (integrated)", g.name)
    }
}

/// The chosen monitor (settings.monitor: "primary" or xrandr's monitor
/// number, "1" for the first non-primary one).
fn current_monitor(app: &App) -> sys::Monitor {
    let m = app
        .monitors
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(&app.settings.monitor))
        .cloned()
        .or_else(|| app.monitors.iter().find(|m| m.primary).cloned())
        .or_else(|| app.monitors.first().cloned())
        .unwrap_or_else(|| sys::Monitor {
            name: "primary".into(),
            primary: true,
            width: 1920,
            height: 1080,
            hz: 60,
            work: (1920, 1040),
            modes: Vec::new(),
        });
    m
}

/// The tab's content: every setting the Windows launcher edits.
pub fn show(_ctx: &egui::Context, app: &mut App, ui: &mut egui::Ui) {
    let m = current_monitor(app);

    // Display mode.
    ui.horizontal(|ui| {
        ui.label("Display mode:");
        let mut changed = false;
        for (name, mode) in [("Windowed", DisplayMode::Windowed), ("Borderless", DisplayMode::Borderless), ("Fullscreen", DisplayMode::Fullscreen)] {
            changed |= ui.radio_value(&mut app.settings.display_mode, mode, name).changed();
        }
        if changed {
            saved(app);
        }
    });

    // Monitor (xrandr's monitors, as the launcher lists them: "primary",
    // "1", "2", ... - the same strings the runtime resolves on X11).
    ui.horizontal(|ui| {
        ui.label("Monitor:");
        let r = egui::ComboBox::from_id_salt("tlg monitor")
            .selected_text(monitor_label(&m))
            .show_ui(ui, |ui| {
                for mon in &app.monitors {
                    if ui
                        .selectable_label(
                            mon.name == app.settings.monitor,
                            monitor_label(mon),
                        )
                        .clicked()
                    {
                        app.settings.monitor = mon.name.clone();
                        // (A new monitor has the old monitor's mode/rate.)
                        app.settings.resolution = None;
                        app.settings.refresh_rate = 0;
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });

    // Window size (windowed; the automatic size is the Windows launcher's).
    ui.horizontal(|ui| {
        ui.label("Window size:");
        let sizes: Vec<(u32, u32)> = std::iter::once((0, 0)).chain(WINDOW_SIZES.iter().copied().filter(|&(w, h)| w <= m.work.0 && h <= m.work.1)).collect();
        let r = egui::ComboBox::from_id_salt("tlg window")
            .selected_text(if app.settings.window_width == 0 { "Automatic".to_string() } else { format!("{} x {}", app.settings.window_width, app.settings.window_height) })
            .show_ui(ui, |ui| {
                for &(w, h) in &sizes {
                    if ui.selectable_label((w, h) == (app.settings.window_width, app.settings.window_height), if w == 0 { "Automatic".to_string() } else { format!("{w} x {h}") }).clicked() {
                        (app.settings.window_width, app.settings.window_height) = (w, h);
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });

    // Fullscreen mode (xrandr's monitor entries give no mode list here:
    // the display's own current mode is the desktop entry, plus any modes
    // listed).
    ui.horizontal(|ui| {
        ui.label("Fullscreen resolution:");
        let modes: Vec<Option<(u32, u32)>> = std::iter::once(None).chain(m.modes.iter().map(|&(w, h, _)| Some((w, h)))).collect();
        let r = egui::ComboBox::from_id_salt("tlg res")
            .selected_text(app.settings.resolution.map_or_else(|| format!("Desktop ({}x{})", m.width, m.height), |(w, h)| format!("{w} x {h}")))
            .show_ui(ui, |ui| {
                for r in &modes {
                    if ui
                        .selectable_label(
                            app.settings.resolution == r.as_ref().copied(),
                            match r {
                                None => format!("Desktop ({}x{})", m.width, m.height),
                                Some((w, h)) => format!("{w} x {h}"),
                            },
                        )
                        .clicked()
                    {
                        app.settings.resolution = r.as_ref().copied();
                        app.settings.refresh_rate = 0;
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });

    // Refresh rate.
    ui.horizontal(|ui| {
        ui.label("Refresh rate:");
        let rates: Vec<u32> = std::iter::once(0).chain(m.modes.iter().map(|&(_, _, hz)| hz).collect::<Vec<_>>().into_iter()).collect();
        let r = egui::ComboBox::from_id_salt("tlg hz")
            .selected_text(if app.settings.refresh_rate == 0 { "Desktop (current)".to_string() } else { format!("{} Hz", app.settings.refresh_rate) })
            .show_ui(ui, |ui| {
                for &r in &rates {
                    if ui.selectable_label(app.settings.refresh_rate == r, if r == 0 { "Desktop (current)".to_string() } else { format!("{r} Hz") }).clicked() {
                        app.settings.refresh_rate = r;
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });

    // Render resolution (the display's, or one of the fixed sizes).
    ui.horizontal(|ui| {
        ui.label("Render resolution:");
        let area = match app.settings.display_mode {
            DisplayMode::Fullscreen => app.settings.resolution.unwrap_or((m.width, m.height)),
            DisplayMode::Borderless => (m.width, m.height),
            DisplayMode::Windowed => settings::window_size(&app.settings, m.work),
        };
        // (In the picture's shape: PC Settings `aspect_ratio`, automatic the
        // display's.)
        let (dw, dh) = settings::render_size_for(area.0, area.1, settings::aspect_of(&app.settings));
        let mut renders: Vec<Option<(u32, u32)>> = vec![None];
        renders.extend(RENDER_SIZES.iter().map(|&r| Some(r)));
        if let Some(r) = app.settings.render_resolution.filter(|r| !RENDER_SIZES.contains(r)) {
            renders.push(Some(r));
        }
        let r = egui::ComboBox::from_id_salt("tlg render")
            .selected_text(app.settings.render_resolution.map_or_else(|| format!("Display's ({}x{})", dw, dh), |(w, h)| format!("{w} x {h}")))
            .show_ui(ui, |ui| {
                for r in &renders {
                    if ui
                        .selectable_label(
                            app.settings.render_resolution == r.as_ref().copied(),
                            match r {
                                None => format!("Display's ({}x{})", dw, dh),
                                Some((w, h)) => format!("{w} x {h}"),
                            },
                        )
                        .clicked()
                    {
                        app.settings.render_resolution = r.as_ref().copied();
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });

    // Vertical sync.
    ui.horizontal(|ui| {
        ui.label("Vertical sync:");
        let mut changed = false;
        for (name, v) in [("On", VSync::On), ("Off", VSync::Off), ("Fast", VSync::Fast)] {
            changed |= ui.radio_value(&mut app.settings.vsync, v, name).changed();
        }
        if changed {
            saved(app);
        }
    });

    // Frame-rate limit.
    ui.horizontal(|ui| {
        ui.label("Frame-rate limit:");
        let mut changed = false;
        for c in settings::OFFERED_FRAME_CAPS {
            changed |= ui.radio_value(&mut app.settings.frame_cap, *c, cap_name(*c)).changed();
        }
        if changed {
            saved(app);
        }
    });

    // New shaders.
    ui.horizontal(|ui| {
        ui.label("New shaders:");
        let mut changed = false;
        changed |= ui.radio_value(&mut app.settings.new_shaders, NewShaders::Wait, "Wait for them").changed();
        changed |= ui.radio_value(&mut app.settings.new_shaders, NewShaders::Skip, "Draw without them meanwhile").changed();
        if changed {
            saved(app);
        }
    });

    // Graphics card (the Vulkan physical devices).
    ui.horizontal(|ui| {
        ui.label("Graphics card:");
        let r = egui::ComboBox::from_id_salt("tlg gpu")
            .selected_text(if app.settings.gpu.eq_ignore_ascii_case("auto") { "Automatic".to_string() } else { app.settings.gpu.clone() })
            .show_ui(ui, |ui| {
                if ui.selectable_label(app.settings.gpu.eq_ignore_ascii_case("auto"), "Automatic").clicked() {
                    app.settings.gpu = "auto".into();
                }
                for g in &app.gpus {
                    if ui.selectable_label(app.settings.gpu == g.name, gpu_label(g)).clicked() {
                        app.settings.gpu = g.name.clone();
                    }
                }
            });
        if r.response.changed() {
            saved(app);
        }
    });
    if !app.gpu_note.is_empty() {
        ui.label(egui::RichText::new(app.gpu_note.clone()).weak().color(egui::Color32::from_rgb(190, 120, 60)));
    }

    // Master volume.
    ui.horizontal(|ui| {
        ui.label(format!("Volume: {}%", app.settings.volume));
        if ui.add(egui::DragValue::new(&mut app.settings.volume).range(0..=100)).changed() {
            saved(app);
        }
    });
}
