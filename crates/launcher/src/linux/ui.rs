//! The Linux launcher's egui UI: the tab shell, the Game files tab, the
//! status line and the confirm dialogs.

use crate::linux::app::{open_path, App, DialogKind, TITLE};
use eframe::egui;
use egui::CentralPanel;
use rfd::FileDialog;

/// The tab the window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Game,
    Display,
    Controls,
}

/// The window: title bar with the tabs, the tab's content, the status line
/// and the Play / Reset settings / Open logs buttons.
pub fn frame(ctx: &egui::Context, app: &mut App, tab: &mut Tab) {
    // (The game's exits arrive from its wait thread; handle them here, on
    // the window's thread.)
    for code in app.take_exits() {
        app.game_exited(code);
    }
    // (egui redraws only on input: while the game runs, wake up to see its
    // exit, as WM_GAME_EXIT does on Windows.)
    if app.running.is_some() {
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    // (A dialog decides the answer; it keeps showing until a button of its
    // window is pressed, one pending at a time.)
    if app.dialog.is_some() {
        dialog(ctx, app);
    }

    egui::TopBottomPanel::top("tlg tabs").show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("{TITLE} {}", tlg_config::VERSION)).strong());
            ui.separator();
            *tab = if ui.selectable_label(*tab == Tab::Game, "Game files").clicked() {
                Tab::Game
            } else if ui.selectable_label(*tab == Tab::Display, "Display").clicked() {
                Tab::Display
            } else if ui.selectable_label(*tab == Tab::Controls, "Controls").clicked() {
                Tab::Controls
            } else {
                *tab
            };
        });
    });

    egui::TopBottomPanel::bottom("tlg status").show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(app.status.clone()).weak());
        });
        ui.separator();
        ui.horizontal(|ui| {
            // (Disabled while the game runs or the folders fail the check.)
            if ui.add_enabled(app.game_ok && app.running.is_none(), egui::Button::new("Play")).clicked() {
                app.play(false);
            }
            if ui.button("Reset settings").clicked() {
                app.dialog = Some(crate::linux::app::Dialog {
                    text: "Reset the display settings and the key bindings to their defaults?\n\nThe current files are kept as settings.txt.bak and input.txt.bak.".into(),
                    yes_label: "Yes".into(),
                    no_label: "No".into(),
                    kind: DialogKind::Reset,
                });
            }
            if ui.button("Open logs folder").clicked() {
                open_path(&app.paths.logs());
            }
        });
    });

    CentralPanel::default().show(ctx, |ui| match *tab {
        Tab::Game => game_tab(ctx, ui, app),
        Tab::Display => crate::linux::display::show(ctx, app, ui),
        Tab::Controls => crate::linux::controls::show(ctx, app, ui),
    });
}

/// The confirm dialog (the game-exit log offer, the safe-mode offer, the
/// reset): a window whose buttons decide the answer (its close button is a
/// No).
fn dialog(ctx: &egui::Context, app: &mut App) {
    let Some(d) = app.dialog.clone() else {
        return;
    };
    let text = d.text;
    let yes = d.yes_label;
    let no = d.no_label;
    let kind = d.kind;
    let mut open = true;
    egui::Window::new(TITLE)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .min_size([460.0, 0.0])
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(egui::RichText::new(&text).weak());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(&yes).clicked() {
                    match &kind {
                        DialogKind::Open(p) => {
                            open_path(p);
                        }
                        DialogKind::Safe => app.play(true),
                        DialogKind::Reset => app.reset_settings(),
                    }
                    app.dialog = None;
                }
                if ui.button(&no).clicked() {
                    app.dialog = None;
                }
            });
        });
    // (The window closed by its own "X": treat as No.)
    if !open {
        app.dialog = None;
    }
}

/// The Game files tab: the game folder (01.00) and the update folder (01.03),
/// checked when chosen (crate::files); the settings keep them once they
/// pass (they already hold them: picking a folder writes it); the game's
/// language.
pub fn game_tab(_ctx: &egui::Context, ui: &mut egui::Ui, app: &mut App) {
    let path_row = |ui: &mut egui::Ui, label: &str, current: &str, title: &str| -> Option<std::path::PathBuf> {
        let mut chosen = None;
        ui.horizontal(|ui| {
            ui.label(label);
            ui.label(egui::RichText::new(if current.is_empty() { "(not set: the game looks in the default folder)" } else { current }).weak());
            if ui.button("Browse...").clicked() {
                if let Some(p) = FileDialog::new().set_title(title).pick_folder() {
                    chosen = Some(p);
                }
            }
        });
        chosen
    };

    let cur_game = app.settings.game_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let cur_update = app.settings.update_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let picked = (
        path_row(ui, "Game folder (version 01.00):", &cur_game, "Game folder (version 01.00)"),
        path_row(ui, "Update folder (01.03):", &cur_update, "Update folder (01.03)"),
    );
    if picked.0.is_some() || picked.1.is_some() {
        if let Some(p) = picked.0 {
            app.settings.game_dir = Some(p);
        }
        if let Some(p) = picked.1 {
            app.settings.update_dir = Some(p);
        }
        app.save_settings();
        app.refresh_folders();
    }

    if ui.button("Check the folders").clicked() {
        app.refresh_folders();
    }

    // (The check's result; a long list of problems scrolls.)
    let text = app.game_status.clone();
    let shown = if text.is_empty() { "Choose the game folder.".to_string() } else { text };
    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
        ui.label(
            egui::RichText::new(&shown)
                .color(if app.game_ok { egui::Color32::from_rgb(80, 160, 80) } else { egui::Color32::from_rgb(190, 60, 60) }),
        );
    });

    ui.separator();
    ui.horizontal(|ui| {
        ui.label("Language:");
        let mut lang = app.settings.language;
        egui::ComboBox::from_id_salt("tlg language")
            .selected_text(lang.label().to_string())
            .show_ui(ui, |ui| {
                for l in tlg_config::settings::Language::ALL.iter().copied() {
                    if ui.selectable_label(l == lang, l.label().to_string()).clicked() {
                        lang = l;
                    }
                }
            });
        if lang != app.settings.language {
            app.settings.language = lang;
            app.save_settings();
            app.status = "Saved; applies the next time the game starts.".into();
        }
    });
}
