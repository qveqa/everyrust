//! Windows installer and uninstaller for `everyrust`.
//!
//! Installs `everyrust-gui.exe` into `C:\Program Files\EveryRust` (or a chosen
//! folder), optionally creates Start Menu / Desktop shortcuts, configures
//! startup launch, and registers `uninstall.exe` in Windows Apps & Features.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> eframe::Result<()> {
    windows::main_entry()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("everyrust-installer is only supported on Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
mod windows {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use anyhow::{bail, Context, Result};
    use eframe::egui;

    const APP_NAME: &str = "EveryRust";
    const VERSION: &str = env!("CARGO_PKG_VERSION");

    const ACCENT: egui::Color32 = egui::Color32::from_rgb(0, 103, 192);
    const ACCENT_HOVER: egui::Color32 = egui::Color32::from_rgb(16, 126, 224);
    const ACCENT_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0, 78, 148);
    const ACCENT_BORDER: egui::Color32 = egui::Color32::from_rgb(0, 84, 158);
    const BG_BODY: egui::Color32 = egui::Color32::from_rgb(243, 245, 248);
    const BG_FOOTER: egui::Color32 = egui::Color32::from_rgb(234, 238, 242);
    const BORDER: egui::Color32 = egui::Color32::from_rgb(208, 215, 222);
    const BTN_BORDER: egui::Color32 = egui::Color32::from_rgb(190, 198, 208);
    const BTN_HOVER_FILL: egui::Color32 = egui::Color32::from_rgb(236, 244, 253);
    const BTN_ACTIVE_FILL: egui::Color32 = egui::Color32::from_rgb(218, 234, 250);
    const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(20, 24, 31);
    const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(92, 100, 112);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SettingsStorage {
        AppData,
        InstallDir,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Step {
        Location,
        Storage,
        Options,
        Done,
        Uninstall,
        UninstallDone,
    }

    pub fn main_entry() -> eframe::Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let silent = args
            .iter()
            .any(|arg| arg.eq_ignore_ascii_case("/S") || arg.eq_ignore_ascii_case("--silent"));
        let invoked_as_uninstaller = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
            .is_some_and(|stem| stem.contains("uninstall"));
        let uninstall = invoked_as_uninstaller
            || args
                .iter()
                .any(|arg| arg.eq_ignore_ascii_case("--uninstall"));

        if !is_elevated() && relaunch_as_admin(&args) {
            return Ok(());
        }

        if silent {
            let result = if uninstall {
                perform_uninstall(&default_install_dir())
            } else {
                perform_install(&default_install_dir(), true, true, true)
            };
            if let Err(error) = result {
                show_error(&format!("Setup failed:\n\n{error:#}"));
                std::process::exit(1);
            }
            return Ok(());
        }

        let title = if uninstall {
            format!("Uninstall {APP_NAME} {VERSION}")
        } else {
            format!("{APP_NAME} {VERSION} Setup")
        };
        let options = eframe::NativeOptions {
            run_and_return: false,
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([520.0, 404.0])
                .with_resizable(false)
                .with_maximize_button(false)
                .with_icon(app_icon())
                .with_title(&title),
            ..Default::default()
        };
        eframe::run_native(
            &title,
            options,
            Box::new(move |cc| Ok(Box::new(InstallerApp::new(cc, uninstall)))),
        )
    }

    fn default_install_dir() -> PathBuf {
        let base = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        base.join(APP_NAME)
    }

    fn installed_dir_from_registry() -> Option<PathBuf> {
        read_uninstall_install_location().filter(|p| p.exists())
    }

    fn start_menu_shortcut_path() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join(r"Microsoft\Windows\Start Menu\Programs")
            .join(format!("{APP_NAME}.lnk"))
    }

    fn desktop_shortcut_path() -> PathBuf {
        let base = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("PUBLIC"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"));
        base.join("Desktop").join(format!("{APP_NAME}.lnk"))
    }

    #[cfg(has_embedded_payload)]
    fn payload_bytes() -> Result<&'static [u8]> {
        Ok(include_bytes!(env!("EVERYRUST_INSTALLER_PAYLOAD")))
    }

    #[cfg(not(has_embedded_payload))]
    fn payload_bytes() -> Result<&'static [u8]> {
        bail!("installer was built without EVERYRUST_INSTALLER_PAYLOAD")
    }

    fn required_mb() -> u64 {
        #[cfg(has_embedded_payload)]
        {
            (payload_bytes().map_or(0, |b| b.len()) as u64)
                .div_ceil(1024 * 1024)
                .max(1)
        }
        #[cfg(not(has_embedded_payload))]
        {
            10
        }
    }

    struct InstallerApp {
        step: Step,
        install_dir: String,
        storage: SettingsStorage,
        autostart: bool,
        start_menu_shortcut: bool,
        desktop_shortcut: bool,
        launch_after: bool,
        error: Option<String>,
        logo: Option<egui::TextureHandle>,
    }

    impl InstallerApp {
        fn new(cc: &eframe::CreationContext<'_>, uninstall: bool) -> Self {
            load_fonts(&cc.egui_ctx);
            apply_classic_theme(&cc.egui_ctx);
            disable_window_rounding();
            let dir = if uninstall {
                installed_dir_from_registry().unwrap_or_else(default_install_dir)
            } else {
                default_install_dir()
            };
            let logo = load_logo_texture(&cc.egui_ctx);
            Self {
                step: if uninstall { Step::Uninstall } else { Step::Location },
                install_dir: dir.to_string_lossy().into_owned(),
                storage: SettingsStorage::AppData,
                autostart: true,
                start_menu_shortcut: true,
                desktop_shortcut: true,
                launch_after: true,
                error: None,
                logo,
            }
        }

        fn header_info(&self) -> (&'static str, &'static str, f32) {
            match self.step {
                Step::Location => (
                    "Installation Location",
                    "Choose the folder where EveryRust will be installed.",
                    0.25,
                ),
                Step::Storage => (
                    "Data & Settings Storage",
                    "Choose where EveryRust stores settings and the index cache.",
                    0.50,
                ),
                Step::Options => (
                    "Shortcuts & Startup",
                    "Configure Windows shortcuts and launch behavior.",
                    0.75,
                ),
                Step::Done => (
                    "Installation Complete",
                    "EveryRust has been installed on your computer.",
                    1.0,
                ),
                Step::Uninstall => (
                    "Uninstall EveryRust",
                    "Remove EveryRust, shortcuts, and startup entries.",
                    0.50,
                ),
                Step::UninstallDone => (
                    "Uninstall Complete",
                    "EveryRust has been completely removed from your computer.",
                    1.0,
                ),
            }
        }

        fn install_now(&mut self) {
            let dir = PathBuf::from(self.install_dir.trim());
            if dir.as_os_str().is_empty() {
                self.error = Some("Please enter an installation folder.".to_owned());
                return;
            }
            match perform_install(
                &dir,
                self.autostart,
                self.start_menu_shortcut,
                self.desktop_shortcut,
            ) {
                Ok(()) => {
                    self.error = None;
                    self.step = Step::Done;
                }
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                }
            }
        }

        fn uninstall_now(&mut self) {
            let dir = PathBuf::from(self.install_dir.trim());
            match perform_uninstall(&dir) {
                Ok(()) => {
                    self.error = None;
                    self.step = Step::UninstallDone;
                }
                Err(error) => {
                    self.error = Some(format!("{error:#}"));
                }
            }
        }
    }

    impl eframe::App for InstallerApp {
        fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = root_ui.ctx().clone();
            let (title, subtitle, progress) = self.header_info();

            // Classic white header banner with sharp bottom divider and blue progress bar.
            let header_resp = egui::Panel::top("installer_header")
                .frame(
                    egui::Frame::new()
                        .fill(egui::Color32::WHITE)
                        .inner_margin(egui::Margin::symmetric(22, 14)),
                )
                .show(root_ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(
                                egui::RichText::new(title)
                                    .size(16.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                egui::RichText::new(subtitle)
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(tex) = &self.logo {
                                ui.image(egui::load::SizedTexture::new(tex.id(), [36.0, 36.0]));
                            }
                        });
                    });
                })
                .response;

            let header_rect = header_resp.rect;
            let painter = root_ui.painter();
            painter.line_segment(
                [header_rect.left_bottom(), header_rect.right_bottom()],
                egui::Stroke::new(1.0, BORDER),
            );
            let progress_w = header_rect.width() * progress;
            painter.rect_filled(
                egui::Rect::from_min_size(
                    header_rect.left_bottom() - egui::vec2(0.0, 2.0),
                    egui::vec2(progress_w, 2.0),
                ),
                0.0,
                ACCENT,
            );

            // Classic footer bar with sharp buttons and lively hover feedback.
            let footer_resp = egui::Panel::bottom("installer_footer")
                .frame(
                    egui::Frame::new()
                        .fill(BG_FOOTER)
                        .inner_margin(egui::Margin::symmetric(22, 12)),
                )
                .show(root_ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{APP_NAME} {VERSION} · Windows x64"))
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let btn_size = egui::vec2(96.0, 28.0);
                            match self.step {
                                Step::Location => {
                                    if action_button(ui, "Cancel", false, btn_size).clicked() {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                    if action_button(ui, "Next >", true, btn_size).clicked() {
                                        self.error = None;
                                        self.step = Step::Storage;
                                    }
                                }
                                Step::Storage => {
                                    if action_button(ui, "Cancel", false, btn_size).clicked() {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                    if action_button(ui, "Next >", true, btn_size).clicked() {
                                        self.error = None;
                                        self.step = Step::Options;
                                    }
                                    if action_button(ui, "< Back", false, btn_size).clicked() {
                                        self.error = None;
                                        self.step = Step::Location;
                                    }
                                }
                                Step::Options => {
                                    if action_button(ui, "Cancel", false, btn_size).clicked() {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                    if action_button(ui, "Install", true, btn_size).clicked() {
                                        self.install_now();
                                    }
                                    if action_button(ui, "< Back", false, btn_size).clicked() {
                                        self.error = None;
                                        self.step = Step::Storage;
                                    }
                                }
                                Step::Done => {
                                    if action_button(ui, "Finish", true, btn_size).clicked() {
                                        if self.launch_after {
                                            let exe = PathBuf::from(self.install_dir.trim())
                                                .join("everyrust-gui.exe");
                                            let _ = std::process::Command::new(exe).spawn();
                                        }
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                }
                                Step::Uninstall => {
                                    if action_button(ui, "Cancel", false, btn_size).clicked() {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                    if action_button(ui, "Uninstall", true, btn_size).clicked() {
                                        self.uninstall_now();
                                    }
                                }
                                Step::UninstallDone => {
                                    if action_button(ui, "Finish", true, btn_size).clicked() {
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                }
                            }
                        });
                    });
                })
                .response;

            root_ui.painter().line_segment(
                [footer_resp.rect.left_top(), footer_resp.rect.right_top()],
                egui::Stroke::new(1.0, BORDER),
            );

            // Sharp white panels on light gray body.
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(BG_BODY)
                        .inner_margin(egui::Margin::symmetric(22, 18)),
                )
                .show(root_ui, |ui| {
                    match self.step {
                        Step::Location => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("Destination Folder")
                                        .size(12.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let browse_w = 94.0;
                                    let edit_w = (ui.available_width() - browse_w - 8.0).max(120.0);
                                    ui.add_sized(
                                        [edit_w, 28.0],
                                        egui::TextEdit::singleline(&mut self.install_dir)
                                            .align(egui::Align2::LEFT_CENTER)
                                            .margin(egui::Margin::symmetric(8, 5)),
                                    );
                                    if action_button(
                                        ui,
                                        "Browse...",
                                        false,
                                        egui::vec2(browse_w, 28.0),
                                    )
                                    .clicked()
                                    {
                                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                            let chosen = if folder
                                                .file_name()
                                                .is_some_and(|n| n.eq_ignore_ascii_case(APP_NAME))
                                            {
                                                folder
                                            } else {
                                                folder.join(APP_NAME)
                                            };
                                            self.install_dir = chosen.to_string_lossy().into_owned();
                                        }
                                    }
                                });
                            });
                            ui.add_space(10.0);
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Target executable: {}\\everyrust-gui.exe",
                                        self.install_dir.trim()
                                    ))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Space required: at least {} MB",
                                        required_mb()
                                    ))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                            });
                        }
                        Step::Storage => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("Settings & Index Cache Location")
                                        .size(12.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add_space(8.0);
                                ui.radio_value(
                                    &mut self.storage,
                                    SettingsStorage::AppData,
                                    "%LOCALAPPDATA%\\EveryRust (Recommended)",
                                );
                                ui.indent("appdata_hint", |ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "Store the index cache in the current Windows user profile.",
                                        )
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                    );
                                });
                                ui.add_space(6.0);
                                ui.radio_value(
                                    &mut self.storage,
                                    SettingsStorage::InstallDir,
                                    "Installation folder",
                                );
                                ui.indent("portable_hint", |ui| {
                                    ui.label(
                                        egui::RichText::new(
                                            "Keep application data alongside the executable.",
                                        )
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                    );
                                });
                            });
                        }
                        Step::Options => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("Select Install Options")
                                        .size(12.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add_space(8.0);
                                ui.spacing_mut().item_spacing.y = 8.0;
                                ui.checkbox(&mut self.autostart, "Start EveryRust on system startup");
                                ui.checkbox(
                                    &mut self.start_menu_shortcut,
                                    "Create Start Menu shortcut",
                                );
                                ui.checkbox(
                                    &mut self.desktop_shortcut,
                                    "Create Desktop shortcut",
                                );
                            });
                            ui.add_space(10.0);
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Start Menu: {}",
                                        start_menu_shortcut_path().display()
                                    ))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Desktop: {}",
                                        desktop_shortcut_path().display()
                                    ))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                            });
                        }
                        Step::Done => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{APP_NAME} {VERSION} is ready to use"
                                    ))
                                    .size(13.5)
                                    .strong()
                                    .color(ACCENT),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Installed folder: {}",
                                        self.install_dir.trim()
                                    ))
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "You can uninstall anytime via Windows Apps & Features or uninstall.exe.",
                                    )
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                            });
                            ui.add_space(12.0);
                            ui.checkbox(&mut self.launch_after, "Run EveryRust now");
                        }
                        Step::Uninstall => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Remove {APP_NAME} from this computer?"
                                    ))
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Folder: {}",
                                        self.install_dir.trim()
                                    ))
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "This removes the executable, Start Menu and Desktop shortcuts, and startup registration.",
                                    )
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                            });
                        }
                        Step::UninstallDone => {
                            sharp_panel(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{APP_NAME} was successfully uninstalled."
                                    ))
                                    .size(13.0)
                                    .strong()
                                    .color(ACCENT),
                                );
                            });
                        }
                    }

                    if let Some(error) = &self.error {
                        ui.add_space(10.0);
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(254, 242, 242))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(220, 120, 120)))
                            .corner_radius(egui::CornerRadius::ZERO)
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new(error)
                                        .size(11.5)
                                        .color(egui::Color32::from_rgb(175, 30, 30)),
                                );
                            });
                    }
                });
        }
    }

    fn sharp_panel(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
        egui::Frame::new()
            .fill(egui::Color32::WHITE)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .corner_radius(egui::CornerRadius::ZERO)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                add_contents(ui);
            });
    }

    /// Sharp-cornered classic white/blue button with smooth animated hover/press feedback.
    fn action_button(
        ui: &mut egui::Ui,
        label: &str,
        primary: bool,
        size: egui::Vec2,
    ) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let hover_t = ui.ctx().animate_bool(
            response.id.with("hover"),
            response.hovered() && !response.is_pointer_button_down_on(),
        );
        let active = response.is_pointer_button_down_on();
        let (fill, stroke_color, text_color) = if primary {
            let fill = if active {
                ACCENT_ACTIVE
            } else {
                lerp_color(ACCENT, ACCENT_HOVER, hover_t)
            };
            let stroke = if active || hover_t > 0.05 {
                ACCENT_BORDER
            } else {
                ACCENT
            };
            (fill, stroke, egui::Color32::WHITE)
        } else {
            let fill = if active {
                BTN_ACTIVE_FILL
            } else {
                lerp_color(egui::Color32::WHITE, BTN_HOVER_FILL, hover_t)
            };
            let stroke = if active || hover_t > 0.05 {
                lerp_color(BTN_BORDER, ACCENT, hover_t.max(if active { 1.0 } else { 0.0 }))
            } else {
                BTN_BORDER
            };
            let text = if active {
                ACCENT_ACTIVE
            } else {
                lerp_color(TEXT_PRIMARY, ACCENT_BORDER, hover_t)
            };
            (fill, stroke, text)
        };

        if ui.is_rect_visible(rect) {
            let painter = ui.painter();
            painter.rect_filled(rect, 0.0, fill);
            painter.rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0, stroke_color),
                egui::StrokeKind::Inside,
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(12.5),
                text_color,
            );
        }
        response
    }

    fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
        let t = t.clamp(0.0, 1.0);
        let mix = |x: u8, y: u8| -> u8 {
            (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8
        };
        egui::Color32::from_rgba_unmultiplied(
            mix(a.r(), b.r()),
            mix(a.g(), b.g()),
            mix(a.b(), b.b()),
            mix(a.a(), b.a()),
        )
    }

    fn perform_install(
        dir: &Path,
        autostart: bool,
        start_menu_shortcut: bool,
        desktop_shortcut: bool,
    ) -> Result<()> {
        let bytes = payload_bytes()?;
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;

        let exe_path = dir.join("everyrust-gui.exe");
        let tmp_path = dir.join("everyrust-gui.exe.tmp");
        std::fs::write(&tmp_path, bytes)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        if let Err(error) = std::fs::rename(&tmp_path, &exe_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error).with_context(|| {
                format!(
                    "failed to update {} (close {APP_NAME} if running and retry)",
                    exe_path.display()
                )
            });
        }

        let uninstall_exe = dir.join("uninstall.exe");
        if let Ok(current_exe) = std::env::current_exe() {
            if current_exe != uninstall_exe {
                let _ = std::fs::copy(&current_exe, &uninstall_exe);
            }
        }
        let _ = register_uninstall_entry(dir, &exe_path, &uninstall_exe);

        if start_menu_shortcut {
            let lnk = start_menu_shortcut_path();
            if let Some(parent) = lnk.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            create_shortcut(&lnk, &exe_path, dir, "Fast local file search for Windows")
                .with_context(|| format!("failed to create shortcut {}", lnk.display()))?;
        }

        if desktop_shortcut {
            let lnk = desktop_shortcut_path();
            if let Some(parent) = lnk.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            create_shortcut(&lnk, &exe_path, dir, "Fast local file search for Windows")
                .with_context(|| format!("failed to create shortcut {}", lnk.display()))?;
        }

        set_autostart(autostart, &exe_path)?;
        Ok(())
    }

    fn perform_uninstall(dir: &Path) -> Result<()> {
        for lnk in [
            start_menu_shortcut_path(),
            desktop_shortcut_path(),
            PathBuf::from(r"C:\Users\Public\Desktop").join(format!("{APP_NAME}.lnk")),
        ] {
            if lnk.exists() {
                let _ = std::fs::remove_file(&lnk);
            }
        }
        let _ = set_autostart(false, Path::new(""));
        let _ = remove_uninstall_entry();

        let exe_path = dir.join("everyrust-gui.exe");
        if exe_path.exists() {
            std::fs::remove_file(&exe_path).with_context(|| {
                format!("failed to delete {} (close {APP_NAME} first)", exe_path.display())
            })?;
        }

        let uninstall_exe = dir.join("uninstall.exe");
        if let Ok(current) = std::env::current_exe() {
            if current == uninstall_exe {
                schedule_self_delete(&uninstall_exe, dir);
                return Ok(());
            }
        }
        if uninstall_exe.exists() {
            let _ = std::fs::remove_file(&uninstall_exe);
        }
        let _ = std::fs::remove_dir(dir);
        Ok(())
    }

    fn schedule_self_delete(exe: &Path, dir: &Path) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let cmd = format!(
            "ping -n 2 127.0.0.1 >nul & del /f /q \"{}\" & rmdir \"{}\"",
            exe.display(),
            dir.display()
        );
        let _ = std::process::Command::new("cmd.exe")
            .args(["/C", &cmd])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    // ----- Windows Registry helpers (Autostart & Uninstall) -----

    const HKEY_CURRENT_USER: isize = -2147483647;
    const HKEY_LOCAL_MACHINE: isize = -2147483646;
    const KEY_READ: u32 = 0x20019;
    const KEY_WRITE: u32 = 0x20006;
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            phk_result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            dw_type: *mut u32,
            data: *mut u8,
            cb_data: *mut u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, value_name: *const u16) -> i32;
        fn RegDeleteKeyW(hkey: isize, sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn set_autostart(enabled: bool, exe_path: &Path) -> Result<()> {
        let subkey = str_to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Run");
        let name = str_to_wide_null(APP_NAME);
        let mut hkey = 0isize;
        // SAFETY: `subkey` is a valid NUL-terminated UTF-16 string and `hkey` receives the handle.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            bail!("RegCreateKeyExW(Run) failed: {status}");
        }
        if enabled {
            let value = format!("\"{}\" --no-elevate", exe_path.display());
            let wide = str_to_wide_null(&value);
            // SAFETY: `wide` is valid UTF-16 with NUL terminator; byte length is `wide.len() * 2`.
            let rc = unsafe {
                RegSetValueExW(
                    hkey,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr().cast(),
                    (wide.len() * 2) as u32,
                )
            };
            // SAFETY: `hkey` was opened above.
            unsafe { RegCloseKey(hkey) };
            anyhow::ensure!(rc == 0, "RegSetValueExW(Run) failed: {rc}");
        } else {
            // SAFETY: `hkey` is open and `name` is NUL-terminated.
            unsafe {
                RegDeleteValueW(hkey, name.as_ptr());
                RegCloseKey(hkey);
            }
        }
        Ok(())
    }

    const UNINSTALL_SUBKEY: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\EveryRust";

    fn register_uninstall_entry(dir: &Path, exe: &Path, uninstall_exe: &Path) -> Result<()> {
        let subkey = str_to_wide_null(UNINSTALL_SUBKEY);
        let mut hkey = 0isize;
        // SAFETY: `subkey` is NUL-terminated and `hkey` receives the opened/created key handle.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            bail!("RegCreateKeyExW(Uninstall) failed: {status}");
        }
        let set_str = |key: &str, val: &str| {
            let k = str_to_wide_null(key);
            let v = str_to_wide_null(val);
            // SAFETY: `hkey` is open, `k` and `v` are NUL-terminated UTF-16 slices.
            unsafe {
                RegSetValueExW(
                    hkey,
                    k.as_ptr(),
                    0,
                    REG_SZ,
                    v.as_ptr().cast(),
                    (v.len() * 2) as u32,
                );
            }
        };
        let set_dword = |key: &str, val: u32| {
            let k = str_to_wide_null(key);
            // SAFETY: `hkey` is open and `val` is a 4-byte `u32`.
            unsafe {
                RegSetValueExW(
                    hkey,
                    k.as_ptr(),
                    0,
                    REG_DWORD,
                    (&raw const val).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
        };

        set_str("DisplayName", APP_NAME);
        set_str("DisplayVersion", VERSION);
        set_str("Publisher", APP_NAME);
        set_str("InstallLocation", &dir.display().to_string());
        set_str("DisplayIcon", &exe.display().to_string());
        set_str(
            "UninstallString",
            &format!("\"{}\" --uninstall", uninstall_exe.display()),
        );
        set_dword("NoModify", 1);
        set_dword("NoRepair", 1);

        // SAFETY: `hkey` was opened above.
        unsafe { RegCloseKey(hkey) };
        Ok(())
    }

    fn read_uninstall_install_location() -> Option<PathBuf> {
        let subkey = str_to_wide_null(UNINSTALL_SUBKEY);
        let value_name = str_to_wide_null("InstallLocation");
        let mut hkey = 0isize;
        // SAFETY: `subkey` is NUL-terminated.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) }
            != 0
        {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut bytes = (buf.len() * 2) as u32;
        let mut kind = 0u32;
        // SAFETY: `hkey` is open and `buf` has capacity `bytes`.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        // SAFETY: `hkey` was opened above.
        unsafe { RegCloseKey(hkey) };
        if rc != 0 || kind != REG_SZ {
            return None;
        }
        let units = (bytes as usize / 2).min(buf.len());
        let len = buf[..units].iter().position(|&u| u == 0).unwrap_or(units);
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }

    fn remove_uninstall_entry() -> Result<()> {
        let subkey = str_to_wide_null(UNINSTALL_SUBKEY);
        // SAFETY: `subkey` is NUL-terminated.
        unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, subkey.as_ptr()) };
        Ok(())
    }

    // ----- Theme, fonts, window corners, and icon -----

    fn disable_window_rounding() {
        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
        const DWMWCP_DONOTROUND: u32 = 1;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        #[link(name = "user32")]
        extern "system" {
            fn EnumThreadWindows(
                thread_id: u32,
                callback: extern "system" fn(isize, isize) -> i32,
                lparam: isize,
            ) -> i32;
        }
        #[link(name = "dwmapi")]
        extern "system" {
            fn DwmSetWindowAttribute(
                hwnd: isize,
                attribute: u32,
                value: *const c_void,
                size: u32,
            ) -> i32;
        }

        extern "system" fn set_sharp(hwnd: isize, _lparam: isize) -> i32 {
            let preference = DWMWCP_DONOTROUND;
            // SAFETY: `hwnd` is a valid window handle from `EnumThreadWindows`, and `preference`
            // is a 4-byte `u32` matching `DWMWA_WINDOW_CORNER_PREFERENCE`.
            unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&raw const preference).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
            1
        }

        // SAFETY: `GetCurrentThreadId` and `EnumThreadWindows` with a static callback are
        // standard Win32 calls; Windows 10/unsupported windows ignore attribute 33 cleanly.
        unsafe {
            EnumThreadWindows(GetCurrentThreadId(), set_sharp, 0);
        }
    }

    fn app_icon() -> egui::IconData {
        let image = image::load_from_memory_with_format(
            include_bytes!("../../assets/logo.ico"),
            image::ImageFormat::Ico,
        )
        .expect("decode bundled EveryRust icon")
        .into_rgba8();
        egui::IconData {
            width: image.width(),
            height: image.height(),
            rgba: image.into_raw(),
        }
    }

    fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let image = image::load_from_memory_with_format(
            include_bytes!("../../assets/logo.ico"),
            image::ImageFormat::Ico,
        )
        .ok()?
        .into_rgba8();
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [image.width() as usize, image.height() as usize],
            &image.into_raw(),
        );
        Some(ctx.load_texture("installer-logo", color, egui::TextureOptions::LINEAR))
    }

    fn load_fonts(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();
        for candidate in [
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\tahoma.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ] {
            if let Ok(bytes) = std::fs::read(candidate) {
                let font = egui::FontData::from_owned(bytes);
                fonts.font_data.insert("ui".to_owned(), font.into());
                fonts
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default()
                    .insert(0, "ui".to_owned());
                fonts
                    .families
                    .entry(egui::FontFamily::Monospace)
                    .or_default()
                    .push("ui".to_owned());
                break;
            }
        }
        ctx.set_fonts(fonts);
    }

    fn apply_classic_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style_of(egui::Theme::Light)).clone();
        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = BG_BODY;
        visuals.window_fill = BG_BODY;
        visuals.extreme_bg_color = egui::Color32::WHITE;
        visuals.widgets.inactive.bg_fill = egui::Color32::WHITE;
        visuals.widgets.inactive.weak_bg_fill = egui::Color32::WHITE;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BTN_BORDER);
        visuals.widgets.hovered.weak_bg_fill = BTN_HOVER_FILL;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        visuals.widgets.active.weak_bg_fill = BTN_ACTIVE_FILL;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT_ACTIVE);
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
        style.visuals = visuals;
        style.spacing.scroll.fade.strength = 0.0;
        style.spacing.scroll.fade.size = 0.0;
        style.visuals.window_corner_radius = egui::CornerRadius::ZERO;
        style.visuals.menu_corner_radius = egui::CornerRadius::ZERO;
        for widget in [
            &mut style.visuals.widgets.noninteractive,
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::ZERO;
        }
        ctx.set_style_of(egui::Theme::Light, style);
        ctx.set_theme(egui::ThemePreference::Light);
    }

    // ----- Win32 ShellLink, UAC, MessageBox -----

    fn to_wide_null(text: &OsStr) -> Result<Vec<u16>> {
        let mut wide: Vec<u16> = text.encode_wide().collect();
        if wide.contains(&0) {
            bail!("unexpected NUL character in path");
        }
        wide.push(0);
        Ok(wide)
    }

    fn str_to_wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(crate) fn create_shortcut(
        shortcut: &Path,
        target: &Path,
        working_dir: &Path,
        description: &str,
    ) -> Result<()> {
        use windows_sys::core::GUID;
        use windows_sys::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };

        const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x0002_1401_0000_0000_C000_0000_0000_0046);
        const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x0002_14F9_0000_0000_C000_0000_0000_0046);
        const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000_010B_0000_0000_C000_0000_0000_0046);

        #[repr(C)]
        struct IUnknownVtbl {
            query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
        }

        #[repr(C)]
        struct IShellLinkWVtbl {
            base: IUnknownVtbl,
            get_path: *const c_void,
            get_id_list: *const c_void,
            set_id_list: *const c_void,
            get_description: *const c_void,
            set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
            get_working_directory: *const c_void,
            set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
            get_arguments: *const c_void,
            set_arguments: *const c_void,
            get_hotkey: *const c_void,
            set_hotkey: *const c_void,
            get_show_cmd: *const c_void,
            set_show_cmd: *const c_void,
            get_icon_location: *const c_void,
            set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
            set_relative_path: *const c_void,
            resolve: *const c_void,
            set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
        }

        #[repr(C)]
        struct IPersistFileVtbl {
            base: IUnknownVtbl,
            get_class_id: *const c_void,
            is_dirty: *const c_void,
            load: *const c_void,
            save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
        }

        let target_w = to_wide_null(target.as_os_str())?;
        let work_w = to_wide_null(working_dir.as_os_str())?;
        let shortcut_w = to_wide_null(shortcut.as_os_str())?;
        let desc_w = str_to_wide_null(description);

        // SAFETY: COM is initialized on this thread and all interface pointers are checked
        // for non-null/HRESULT success and released before `CoUninitialize`.
        unsafe {
            let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let need_uninit = hr >= 0;

            let mut link_ptr: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_SHELL_LINK,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ISHELL_LINK_W,
                &mut link_ptr,
            );
            if hr < 0 || link_ptr.is_null() {
                if need_uninit {
                    CoUninitialize();
                }
                bail!("CoCreateInstance(IShellLinkW) failed: {hr:#x}");
            }

            let link_vtbl = &**(link_ptr as *const *const IShellLinkWVtbl);
            let result = (|| -> Result<()> {
                let hr = (link_vtbl.set_path)(link_ptr, target_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetPath failed: {hr:#x}");
                let hr = (link_vtbl.set_working_directory)(link_ptr, work_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetWorkingDirectory failed: {hr:#x}");
                let hr = (link_vtbl.set_description)(link_ptr, desc_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetDescription failed: {hr:#x}");
                let hr = (link_vtbl.set_icon_location)(link_ptr, target_w.as_ptr(), 0);
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetIconLocation failed: {hr:#x}");

                let mut file_ptr: *mut c_void = std::ptr::null_mut();
                let hr = (link_vtbl.base.query_interface)(
                    link_ptr,
                    &IID_IPERSIST_FILE,
                    &mut file_ptr,
                );
                anyhow::ensure!(
                    hr >= 0 && !file_ptr.is_null(),
                    "QueryInterface(IPersistFile) failed: {hr:#x}"
                );
                let file_vtbl = &**(file_ptr as *const *const IPersistFileVtbl);
                let save_hr = (file_vtbl.save)(file_ptr, shortcut_w.as_ptr(), 1);
                (file_vtbl.base.release)(file_ptr);
                anyhow::ensure!(save_hr >= 0, "IPersistFile::Save failed: {save_hr:#x}");
                Ok(())
            })();

            (link_vtbl.base.release)(link_ptr);
            if need_uninit {
                CoUninitialize();
            }
            result
        }
    }

    fn is_elevated() -> bool {
        #[link(name = "shell32")]
        extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        // SAFETY: `IsUserAnAdmin` takes no parameters and returns a BOOL.
        unsafe { IsUserAnAdmin() != 0 }
    }

    fn relaunch_as_admin(arguments: &[String]) -> bool {
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        const SW_SHOWNORMAL: i32 = 1;

        let Ok(executable) = std::env::current_exe() else {
            return false;
        };
        let Ok(file) = to_wide_null(executable.as_os_str()) else {
            return false;
        };
        let params_text = arguments
            .iter()
            .map(|arg| quote_windows_argument(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let operation = str_to_wide_null("runas");
        let params = str_to_wide_null(&params_text);
        // SAFETY: `operation`, `file`, and `params` are valid NUL-terminated UTF-16 buffers.
        let result = unsafe {
            ShellExecuteW(
                0,
                operation.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result > 32
    }

    fn quote_windows_argument(argument: &str) -> String {
        if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
            return argument.to_owned();
        }
        let mut quoted = String::with_capacity(argument.len() + 2);
        quoted.push('"');
        let mut backslashes = 0;
        for ch in argument.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    quoted.push('"');
                    backslashes = 0;
                }
                _ => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes));
                    quoted.push(ch);
                    backslashes = 0;
                }
            }
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
        quoted.push('"');
        quoted
    }

    fn show_error(text: &str) {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
        }
        const MB_OK: u32 = 0x0;
        const MB_ICONERROR: u32 = 0x10;
        let text_w = str_to_wide_null(text);
        let title_w = str_to_wide_null(&format!("{APP_NAME} {VERSION} Setup"));
        // SAFETY: `text_w` and `title_w` are valid NUL-terminated UTF-16 strings.
        unsafe {
            MessageBoxW(
                0,
                text_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows::create_shortcut;

    #[test]
    fn creates_valid_shell_link_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("everyrust-gui.exe");
        std::fs::write(&target, b"stub").unwrap();
        let shortcut = dir.path().join("EveryRust.lnk");

        create_shortcut(&shortcut, &target, dir.path(), "Fast local file search").unwrap();

        let bytes = std::fs::read(&shortcut).unwrap();
        assert!(bytes.len() > 76);
        assert_eq!(&bytes[0..4], &[0x4C, 0x00, 0x00, 0x00]);
    }
}
