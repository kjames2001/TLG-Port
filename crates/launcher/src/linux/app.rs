//! Linux launcher shell: eframe/egui app around the same tlg_config files
//! the Windows launcher edits (settings.txt, input.txt), the same game
//! folder checks (crate::files) and the same Play/exit handling.

pub const TITLE: &str = "The Last Guardian PC port";

use crate::files;
use crate::linux::sys;
use eframe::egui;
use std::path::{Path, PathBuf};
use tlg_config::bindings::Bindings;
use tlg_config::paths::Paths;
use tlg_config::settings::Settings;

/// Exit codes the game process reported (the wait thread pushes, the frame
/// loop takes them on its next frame).
static EXIT_QUEUE: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

/// A pending text dialog (its Yes/No labels and what the Yes button does).
#[derive(Clone)]
pub struct Dialog {
    pub text: String,
    pub yes_label: String,
    pub no_label: String,
    pub kind: DialogKind,
}

#[derive(Clone)]
pub enum DialogKind {
    /// Yes: open this path with the desktop's default handler.
    Open(PathBuf),
    /// Yes: start the game in safe mode.
    Safe,
    /// Yes: reset the display and control settings.
    Reset,
}

/// A capture in progress: which control's slot (or the release key, row
/// `usize::MAX`) takes the next input, and whether mouse buttons and the
/// wheel count (keyboards only otherwise).
pub struct Capturing {
    pub row: usize,
    pub slot: usize,
    pub mouse: bool,
}

/// The Linux launcher window.
pub struct App {
    pub paths: Paths,
    pub settings: Settings,
    pub bindings: Bindings,
    /// The game process while it runs (its pid).
    pub running: Option<u32>,
    pub status: String,
    /// Whether the game folders in the settings passed the check.
    pub game_ok: bool,
    pub game_status: String,
    pub dialog: Option<Dialog>,
    /// The tab's in-progress rebind (a slot or the release key awaiting the
    /// next key / mouse button / wheel turn), if one is active.
    pub capturing: Option<Capturing>,
    pub monitors: Vec<sys::Monitor>,
    pub gpus: Vec<sys::Gpu>,
    /// The GPU note ("No usable graphics card..." / the Vulkan error).
    pub gpu_note: String,
}

impl App {
    pub fn new() -> Self {
        // (A new version's empty profile takes over an earlier one's.)
        let (paths, carried) = carry_over(Paths::current());
        let (settings, _) = Settings::load(&paths.settings_file());
        let (bindings, _) = Bindings::load(&paths.input_file());
        let mut app = App {
            paths,
            settings,
            bindings,
            running: None,
            status: carried.unwrap_or_default(),
            game_ok: false,
            game_status: String::new(),
            dialog: None,
            capturing: None,
            monitors: sys::monitors(),
            gpus: Vec::new(),
            gpu_note: String::new(),
        };
        app.refresh_folders();
        let g = match sys::gpus() {
            Ok(g) => {
                // (Only a problem is shown: no card the game can use.)
                if g.iter().all(|x| x.problem.is_some()) {
                    let notes: Vec<String> = g.iter().filter_map(|x| x.problem.as_ref().map(|e| format!("{}: {e}", x.name))).collect();
                    app.gpu_note = format!("No usable graphics card. {}", notes.join("; "));
                }
                g
            }
            Err(e) => {
                app.gpu_note = e;
                Vec::new()
            }
        };
        app.gpus = g;
        startup_status(&mut app);
        app
    }

    /// Checks the folders in the settings (they are kept as-is when they
    /// pass: the settings already hold them).
    pub fn refresh_folders(&mut self) {
        let (Some(g), u) = (self.settings.game_dir.clone(), self.settings.update_dir.clone()) else {
            self.game_ok = false;
            self.game_status = "Choose the game folder.".into();
            return;
        };
        let r = files::check_pair(&g, u.as_deref());
        self.game_ok = r.is_ok();
        self.game_status = match &r {
            Ok(s) => s.clone(),
            Err(e) => e.clone(),
        };
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.paths.settings_file()) {
            self.status = format!("Could not save {}: {e}", self.paths.settings_file().display());
        }
    }

    pub fn save_bindings(&mut self) {
        if let Err(e) = self.bindings.save(&self.paths.input_file()) {
            self.status = format!("Could not save {}: {e}", self.paths.input_file().display());
        }
    }

    /// Starts the game (the Play button stays disabled while it runs).
    pub fn play(&mut self, safe: bool) {
        if self.running.is_some() {
            return;
        }
        let exe = self.paths.exe_dir.join("tlg");
        if !exe.is_file() {
            self.status = format!("tlg was not found next to the launcher ({}).", exe.display());
            return;
        }
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--launcher").current_dir(&self.paths.exe_dir);
        if safe {
            cmd.arg("--safe-mode");
        }
        match cmd.spawn() {
            Ok(mut child) => {
                self.running = Some(child.id());
                self.status = if safe { "The game is running (safe mode)".to_string() } else { "The game is running".to_string() };
                std::thread::spawn(move || {
                    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
                    EXIT_QUEUE.lock().unwrap().push(code);
                });
            }
            Err(e) => self.status = format!("Could not start {}: {e}", exe.display()),
        }
    }

    /// The game's exits reported since the last frame.
    pub fn take_exits(&self) -> Vec<i32> {
        EXIT_QUEUE.lock().unwrap().drain(..).collect()
    }

    /// A game exit: a non-zero code shows a dialog that offers opening the
    /// newest log (the same message the Windows launcher shows).
    pub fn game_exited(&mut self, code: i32) {
        self.running = None;
        if code == 0 {
            self.status = String::new();
            return;
        }
        let log = newest_log(&self.paths);
        let mut details = String::new();
        if let Some(d) = &log {
            if let Ok(t) = std::fs::read_to_string(d.join("crash.txt")) {
                details = t.lines().take(12).collect::<Vec<_>>().join("\n");
            } else if let Ok(t) = std::fs::read_to_string(d.join("tlg.log")) {
                let errs: Vec<&str> = t.lines().filter(|l| l.contains("] E: ")).collect();
                details = errs[errs.len().saturating_sub(6)..].join("\n");
            }
        }
        self.status = format!("The game stopped with an error (exit code {code:#x}).");
        let text = format!(
            "The game stopped with an error (exit code {code:#x}).\n\n{}\n\nThe log is in:\n{}\n\nOpen the log folder?",
            if details.is_empty() { "No details were recorded.".to_string() } else { details },
            log.as_ref().map(|d| d.display().to_string()).unwrap_or_else(|| self.paths.logs().display().to_string())
        );
        self.dialog = Some(Dialog { text, yes_label: "Open the log folder".into(), no_label: "Don't open it".into(), kind: DialogKind::Open(log.unwrap_or_else(|| self.paths.logs())) });
    }

    /// The reset button's action: keep the game folders, default the rest
    /// (the current files are kept as *.bak, as on Windows).
    pub fn reset_settings(&mut self) {
        let keep = (self.settings.game_dir.clone(), self.settings.update_dir.clone());
        for f in [self.paths.settings_file(), self.paths.input_file()] {
            if f.exists() {
                let mut b = f.clone().into_os_string();
                b.push(".bak");
                let _ = std::fs::rename(&f, PathBuf::from(b));
            }
        }
        self.settings = Settings { game_dir: keep.0, update_dir: keep.1, ..Settings::default() };
        self.bindings = Bindings::default();
        self.save_settings();
        self.save_bindings();
        self.refresh_folders();
        self.status = "Settings reset.".into();
    }
}

/// The newest run folder in the logs (a game session's log and crash report).
fn newest_log(paths: &Paths) -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(paths.logs()).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    v.sort();
    v.pop()
}

/// The opening status line: a game still running, or a previous session
/// that did not end normally (its log and a safe-mode offer).
fn startup_status(app: &mut App) {
    let marker = app.paths.running_marker();
    let Ok(t) = std::fs::read_to_string(&marker) else {
        return;
    };
    let pid = t.lines().find_map(|l| l.strip_prefix("pid ")).and_then(|p| p.trim().parse::<u32>().ok()).map(u64::from);
    match pid {
        Some(p) if sys::process_alive(p) => {
            app.status = "The game is running.".into();
        }
        _ => {
            app.status = "The previous session did not end normally; Open logs shows its log.".into();
            app.dialog = Some(Dialog {
                text: "The previous session did not end normally.\n\nStart the game in safe mode? (its default display and control settings)".into(),
                yes_label: "Start in safe mode".into(),
                no_label: "No".into(),
                kind: DialogKind::Safe,
            });
        }
    }
}

/// (A new version's empty profile takes over an earlier one's.)
fn carry_over(paths: Paths) -> (Paths, Option<String>) {
    use tlg_config::carry;
    if !carry::is_empty(&paths) {
        return (paths, None);
    }
    let Some(e) = carry::find_earlier(&paths) else {
        return (paths, None);
    };
    match carry::carry_over(&paths, &e) {
        Ok((p, what)) => {
            let s = (!what.is_empty()).then(|| format!("Carried over from {}: {}.", e.dir.display(), what.join(", ")));
            (p, s)
        }
        Err(err) => (Paths::current(), Some(format!("Could not carry over {}: {err}", e.dir.display()))),
    }
}

/// Opens a file or folder with the desktop's default handler (xdg-open).
pub fn open_path(p: &Path) {
    let _ = std::fs::create_dir_all(p);
    let s = p.display().to_string();
    let r = |b: &str| std::process::Command::new(b).arg(&s).spawn();
    let _ = r("xdg-open").or_else(|_| r("gnome-open")).or_else(|_| r("open"));
}

/// The eframe window around `App`.
struct EApp {
    app: App,
    tab: crate::linux::ui::Tab,
}

impl eframe::App for EApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::linux::ui::frame(ctx, &mut self.app, &mut self.tab);
    }
}

/// Runs the Linux launcher window (eframe, X11 or Wayland by the driver's
/// default).
pub fn app_run() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("{TITLE} {}", tlg_config::VERSION))
            .with_inner_size(egui::vec2(820.0, 680.0)),
        ..Default::default()
    };
    eframe::run_native(
        "tlg-launcher",
        options,
        Box::new(|_cc| Ok(Box::new(EApp { app: App::new(), tab: crate::linux::ui::Tab::Game }))),
    )
}
