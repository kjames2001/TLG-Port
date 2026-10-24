//! The Linux launcher (eframe/egui): the app shell (app), the window and
//! the Game files tab (ui), the Display tab (display), the Controls tab
//! (controls) and the system facts (sys).

#[cfg(target_os = "linux")]
pub mod app;
#[cfg(target_os = "linux")]
pub mod controls;
#[cfg(target_os = "linux")]
pub mod display;
#[cfg(target_os = "linux")]
pub mod sys;
#[cfg(target_os = "linux")]
pub mod ui;
