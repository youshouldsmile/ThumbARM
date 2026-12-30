#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod i18n;
mod system;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, FontId, Frame, Margin, RichText, Stroke,
    TextureHandle, TextureOptions, Vec2,
};

use i18n::{tr, Lang};
use system::{
    apply_and_enable, clear_thumbnail_cache_and_restart_explorer, detect_ffmpeg,
    disable_and_uninstall, install_ffmpeg_via_winget, load_settings_and_status,
    notify_shell_assoc_changed, open_url, save_config_only, ExtractResult, LoadedProvider,
    ProviderSettings, SystemStatus, CAMERA_EXTENSIONS, DEFAULT_EXTENSIONS, GITHUB_URL,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Extensions,
    Test,
    About,
}

#[derive(Clone)]
struct BenchProgress {
    done: usize,
    total: usize,
    tier1: usize,
    tier2: usize,
    tier3: usize,
    failed: usize,
    total_ms: f64,
    finished: bool,
    last_file: String,
}

enum BgEvent {
    SingleTestOk(ExtractResult),
    SingleTestErr(String),
    BenchUpdate(BenchProgress),
    FfmpegInstallDone(Result<Option<String>, String>),
}

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon_64.png");

struct ThumbArmApp {
    lang: Lang,
    tab: Tab,
    settings: ProviderSettings,
    status: SystemStatus,
    custom_ext_input: String,
    toast: Option<(String, bool)>, // (message, is_error)
    logo_texture: Option<TextureHandle>,
    preview_texture: Option<TextureHandle>,
    last_extract: Option<ExtractResult>,
    bench_state: Option<BenchProgress>,
    installing_ffmpeg: bool,
    bg_rx: Option<Receiver<BgEvent>>,
}

impl ThumbArmApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_modern_theme(&cc.egui_ctx);
        let (settings, status) = load_settings_and_status();
        let logo_texture = eframe::icon_data::from_png_bytes(APP_ICON_PNG)
            .ok()
            .map(|ic| {
                let img = ColorImage::from_rgba_unmultiplied(
                    [ic.width as usize, ic.height as usize],
                    &ic.rgba,
                );
                cc.egui_ctx
                    .load_texture("thumbarm_logo", img, TextureOptions::LINEAR)
            });
        Self {
            lang: Lang::detect_system(),
            tab: Tab::Dashboard,
            settings,
            status,
            custom_ext_input: String::new(),
            toast: None,
            logo_texture,
            preview_texture: None,
            last_extract: None,
            bench_state: None,
            installing_ffmpeg: false,
            bg_rx: None,
        }
    }

    fn reload_status(&mut self) {
        let (_, status) = load_settings_and_status();
        self.status = status;
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), is_error));
    }

    fn start_single_test(&mut self, path: PathBuf, ctx: egui::Context) {
        let _ = save_config_only(&self.settings);
        let (tx, rx) = mpsc::channel();
        self.bg_rx = Some(rx);
        self.tab = Tab::Test;
        thread::spawn(move || {
            let res = match LoadedProvider::load() {
                Ok(prov) => match prov.extract(&path, 384) {
                    Ok(r) => BgEvent::SingleTestOk(r),
                    Err(e) => BgEvent::SingleTestErr(e),
                },
                Err(e) => BgEvent::SingleTestErr(e),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_folder_benchmark(&mut self, folder: PathBuf, ctx: egui::Context) {
        let _ = save_config_only(&self.settings);
        let exts: BTreeSet<String> = if self.settings.extensions.is_empty() {
            DEFAULT_EXTENSIONS.iter().map(|s| (*s).to_string()).collect()
        } else {
            self.settings.extensions.clone()
        };

        let (tx, rx) = mpsc::channel();
        self.bg_rx = Some(rx);
        self.bench_state = Some(BenchProgress {
            done: 0,
            total: 0,
            tier1: 0,
            tier2: 0,
            tier3: 0,
            failed: 0,
            total_ms: 0.0,
            finished: false,
            last_file: String::new(),
        });

        thread::spawn(move || {
            let mut files = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&folder) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file() {
                        if let Some(ext) = p.extension() {
                            let dot_ext = format!(".{}", ext.to_string_lossy().to_lowercase());
                            if exts.contains(&dot_ext) {
                                files.push(p);
                            }
                        }
                    }
                }
            }

            let total = files.len();
            let mut prog = BenchProgress {
                done: 0,
                total,
                tier1: 0,
                tier2: 0,
                tier3: 0,
                failed: 0,
                total_ms: 0.0,
                finished: total == 0,
                last_file: String::new(),
            };
            let _ = tx.send(BgEvent::BenchUpdate(prog.clone()));
            ctx.request_repaint();

            if total == 0 {
                return;
            }

            let prov = match LoadedProvider::load() {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(BgEvent::SingleTestErr(e));
                    ctx.request_repaint();
                    return;
                }
            };

            for (idx, file) in files.iter().enumerate() {
                prog.last_file = file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match prov.extract(file, 256) {
                    Ok(res) => {
                        prog.total_ms += res.elapsed_ms;
                        match res.tier {
                            1 => prog.tier1 += 1,
                            2 => prog.tier2 += 1,
                            3 => prog.tier3 += 1,
                            _ => prog.failed += 1,
                        }
                        if idx == 0 {
                            let _ = tx.send(BgEvent::SingleTestOk(res));
                        }
                    }
                    Err(_) => {
                        prog.failed += 1;
                    }
                }
                prog.done = idx + 1;
                prog.finished = prog.done == total;
                let _ = tx.send(BgEvent::BenchUpdate(prog.clone()));
                ctx.request_repaint();
            }
        });
    }

    fn start_ffmpeg_install(&mut self, ctx: egui::Context) {
        self.installing_ffmpeg = true;
        let (tx, rx) = mpsc::channel();
        self.bg_rx = Some(rx);
        thread::spawn(move || {
            let res = install_ffmpeg_via_winget();
            let _ = tx.send(BgEvent::FfmpegInstallDone(res));
            ctx.request_repaint();
        });
    }

    fn poll_bg_events(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.bg_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.bg_rx = None;
        }

        let s = tr(self.lang);
        for ev in events {
            match ev {
                BgEvent::SingleTestOk(res) => {
                    let img = ColorImage::from_rgba_unmultiplied(
                        [res.width as usize, res.height as usize],
                        &res.rgba,
                    );
                    self.preview_texture = Some(ctx.load_texture(
                        "thumb_preview",
                        img,
                        TextureOptions::LINEAR,
                    ));
                    self.last_extract = Some(res);
                }
                BgEvent::SingleTestErr(err) => {
                    self.set_toast(err, true);
                }
                BgEvent::BenchUpdate(p) => {
                    self.bench_state = Some(p);
                }
                BgEvent::FfmpegInstallDone(res) => {
                    self.installing_ffmpeg = false;
                    match res {
                        Ok(Some(path)) => {
                            self.settings.ffmpeg_path = path;
                            self.set_toast(s.msg_ffmpeg_installed, false);
                        }
                        Ok(None) => {
                            self.set_toast(s.msg_ffmpeg_not_found, true);
                        }
                        Err(e) => {
                            self.set_toast(e, true);
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for ThumbArmApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_bg_events(ctx);

        // Support drag-and-drop video file onto the window
        let dropped: Option<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .first()
                .and_then(|f| f.path.clone())
        });
        if let Some(path) = dropped {
            self.start_single_test(path, ctx.clone());
        }

        let s = tr(self.lang);

        // ---- TOP HEADER BAR ----
        egui::TopBottomPanel::top("header")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(17, 20, 28))
                    .inner_margin(Margin::symmetric(20, 14))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(35, 41, 56))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Brand icon
                    if let Some(logo) = &self.logo_texture {
                        ui.image((logo.id(), Vec2::splat(36.0)));
                    } else {
                        Frame::new()
                            .fill(Color32::from_rgb(37, 99, 235))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(9, 5))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("TA")
                                        .strong()
                                        .size(15.0)
                                        .color(Color32::WHITE),
                                );
                            });
                    }
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("ThumbARM")
                                    .strong()
                                    .size(18.0)
                                    .color(Color32::WHITE),
                            );
                            ui.label(
                                RichText::new("v1.0.0")
                                    .size(12.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            pill(
                                ui,
                                &self.status.arch,
                                Color32::from_rgb(30, 41, 59),
                                Color32::from_rgb(147, 197, 253),
                            );
                            if self.status.is_enabled {
                                pill(
                                    ui,
                                    s.status_active,
                                    Color32::from_rgb(6, 78, 59),
                                    Color32::from_rgb(110, 231, 183),
                                );
                            } else {
                                pill(
                                    ui,
                                    s.status_inactive,
                                    Color32::from_rgb(69, 26, 3),
                                    Color32::from_rgb(252, 211, 77),
                                );
                            }
                        });
                        ui.label(
                            RichText::new(s.subtitle)
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .selectable_label(self.lang == Lang::It, "IT")
                            .clicked()
                        {
                            self.lang = Lang::It;
                        }
                        if ui
                            .selectable_label(self.lang == Lang::En, "EN")
                            .clicked()
                        {
                            self.lang = Lang::En;
                        }
                    });
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    tab_btn(ui, &mut self.tab, Tab::Dashboard, s.tab_dashboard);
                    tab_btn(ui, &mut self.tab, Tab::Extensions, s.tab_extensions);
                    tab_btn(ui, &mut self.tab, Tab::Test, s.tab_test);
                    tab_btn(ui, &mut self.tab, Tab::About, s.tab_about);
                });
            });

        // ---- BOTTOM TOAST BAR ----
        if let Some((msg, is_err)) = self.toast.clone() {
            egui::TopBottomPanel::bottom("toast")
                .frame(
                    Frame::new()
                        .fill(if is_err {
                            Color32::from_rgb(69, 10, 10)
                        } else {
                            Color32::from_rgb(6, 58, 43)
                        })
                        .inner_margin(Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(msg).color(Color32::WHITE).size(12.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("✕").clicked() {
                                self.toast = None;
                            }
                        });
                    });
                });
        }

        // ---- MAIN BODY ----
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(12, 15, 22))
                    .inner_margin(Margin::same(20)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                    Tab::Dashboard => self.ui_dashboard(ui, ctx),
                    Tab::Extensions => self.ui_extensions(ui),
                    Tab::Test => self.ui_test(ui, ctx),
                    Tab::About => self.ui_about(ui),
                });
            });
    }
}

impl ThumbArmApp {
    fn ui_dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let s = tr(self.lang);

        // Hero Action Card
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let desc = if self.status.is_enabled {
                        s.hero_active_desc
                    } else {
                        s.hero_inactive_desc
                    };
                    ui.label(RichText::new(desc).size(13.5).color(Color32::from_rgb(226, 232, 240)));
                    ui.add_space(4.0);
                    let meta = format!(
                        "{} • {} ext",
                        self.status.installed_dll.display(),
                        if self.status.is_enabled {
                            self.status.registered_count
                        } else {
                            self.settings.extensions.len()
                        }
                    );
                    ui.label(
                        RichText::new(meta)
                            .size(11.5)
                            .color(Color32::from_rgb(100, 116, 139)),
                    );
                });
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let primary_text = if self.status.is_enabled {
                    s.btn_apply
                } else {
                    s.btn_enable
                };
                let btn = egui::Button::new(
                    RichText::new(primary_text).strong().size(13.5).color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(37, 99, 235))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(160.0, 34.0));

                if ui.add(btn).clicked() {
                    match apply_and_enable(&self.settings) {
                        Ok(()) => {
                            self.reload_status();
                            self.set_toast(s.msg_enabled, false);
                        }
                        Err(e) => self.set_toast(e, true),
                    }
                }

                if self.status.is_enabled {
                    ui.add_space(8.0);
                    let del = egui::Button::new(
                        RichText::new(s.btn_disable)
                            .size(13.0)
                            .color(Color32::from_rgb(252, 165, 165)),
                    )
                    .fill(Color32::from_rgb(55, 22, 26))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(150.0, 34.0));

                    if ui.add(del).clicked() {
                        match disable_and_uninstall(&self.settings) {
                            Ok(()) => {
                                self.reload_status();
                                self.set_toast(s.msg_disabled, false);
                            }
                            Err(e) => self.set_toast(e, true),
                        }
                    }
                }
            });
        });

        ui.add_space(12.0);

        // 3-Tier Engine Card
        card(ui, |ui| {
            ui.label(RichText::new(s.section_engine).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(8.0);

            ui.checkbox(
                &mut self.settings.enable_tier1,
                RichText::new(s.tier1_title).strong().color(Color32::from_rgb(110, 231, 183)),
            );
            ui.label(RichText::new(s.tier1_desc).size(12.0).color(Color32::from_rgb(148, 163, 184)));
            ui.add_space(8.0);

            ui.checkbox(
                &mut self.settings.enable_tier2,
                RichText::new(s.tier2_title).strong().color(Color32::from_rgb(147, 197, 253)),
            );
            ui.label(RichText::new(s.tier2_desc).size(12.0).color(Color32::from_rgb(148, 163, 184)));
            ui.add_space(8.0);

            ui.checkbox(
                &mut self.settings.enable_tier3,
                RichText::new(s.tier3_title).strong().color(Color32::from_rgb(252, 211, 77)),
            );
            ui.label(RichText::new(s.tier3_desc).size(12.0).color(Color32::from_rgb(148, 163, 184)));

            if self.settings.enable_tier3 {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.seek_label).size(12.5));
                    ui.add(egui::Slider::new(&mut self.settings.seek_seconds, 0..=10).suffix(" s"));
                });
            }
        });

        ui.add_space(12.0);

        // FFmpeg Card
        card(ui, |ui| {
            ui.label(RichText::new(s.section_ffmpeg).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(6.0);
            let ffmpeg_ok = !self.settings.ffmpeg_path.is_empty()
                && std::path::Path::new(&self.settings.ffmpeg_path).is_file();

            if ffmpeg_ok {
                ui.label(
                    RichText::new(format!("{} {}", s.ffmpeg_found, self.settings.ffmpeg_path))
                        .size(12.0)
                        .color(Color32::from_rgb(110, 231, 183)),
                );
            } else {
                ui.label(
                    RichText::new(s.ffmpeg_missing)
                        .size(12.0)
                        .color(Color32::from_rgb(252, 211, 77)),
                );
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(s.btn_browse).clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("FFmpeg", &["exe"])
                        .pick_file()
                    {
                        self.settings.ffmpeg_path = p.to_string_lossy().into_owned();
                    }
                }
                if ui.button(s.btn_autodetect).clicked() {
                    if let Some(p) = detect_ffmpeg() {
                        self.settings.ffmpeg_path = p;
                        self.set_toast(s.msg_ffmpeg_detected, false);
                    } else {
                        self.set_toast(s.msg_ffmpeg_not_found, true);
                    }
                }
                ui.add_enabled_ui(!self.installing_ffmpeg, |ui| {
                    let lbl = if self.installing_ffmpeg {
                        s.installing_ffmpeg
                    } else {
                        s.btn_install_ffmpeg
                    };
                    if ui.button(lbl).clicked() {
                        self.start_ffmpeg_install(ctx.clone());
                    }
                });
            });
        });

        ui.add_space(12.0);

        // Explorer Cache Card
        card(ui, |ui| {
            ui.label(RichText::new(s.section_explorer).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(4.0);
            ui.label(RichText::new(s.clear_cache_hint).size(12.0).color(Color32::from_rgb(148, 163, 184)));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(s.btn_refresh_shell).clicked() {
                    notify_shell_assoc_changed();
                    self.set_toast(s.msg_shell_refreshed, false);
                }
                if ui.button(s.btn_clear_cache).clicked() {
                    match clear_thumbnail_cache_and_restart_explorer() {
                        Ok(_) => self.set_toast(s.msg_cache_cleared, false),
                        Err(e) => self.set_toast(e, true),
                    }
                }
            });
        });
    }

    fn ui_extensions(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        card(ui, |ui| {
            ui.label(RichText::new(s.ext_title).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(4.0);
            ui.label(RichText::new(s.ext_desc).size(12.0).color(Color32::from_rgb(148, 163, 184)));
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                if ui.button(s.preset_all).clicked() {
                    self.settings.extensions = DEFAULT_EXTENSIONS.iter().map(|x| (*x).to_string()).collect();
                }
                if ui.button(s.preset_camera).clicked() {
                    self.settings.extensions = CAMERA_EXTENSIONS.iter().map(|x| (*x).to_string()).collect();
                }
                if ui.button(s.preset_none).clicked() {
                    self.settings.extensions.clear();
                }
            });

            ui.add_space(12.0);
            let mut all_known: BTreeSet<String> = DEFAULT_EXTENSIONS.iter().map(|x| (*x).to_string()).collect();
            for ext in &self.settings.extensions {
                all_known.insert(ext.clone());
            }

            let list: Vec<String> = all_known.into_iter().collect();
            egui::Grid::new("ext_grid")
                .num_columns(4)
                .spacing([28.0, 10.0])
                .show(ui, |ui| {
                    for (idx, ext) in list.iter().enumerate() {
                        let mut checked = self.settings.extensions.contains(ext);
                        if ui.checkbox(&mut checked, RichText::new(ext).monospace().size(13.5)).changed() {
                            if checked {
                                self.settings.extensions.insert(ext.clone());
                            } else {
                                self.settings.extensions.remove(ext);
                            }
                        }
                        if (idx + 1) % 4 == 0 {
                            ui.end_row();
                        }
                    }
                });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.label(s.custom_ext_label);
                ui.add(egui::TextEdit::singleline(&mut self.custom_ext_input).desired_width(90.0));
                if ui.button(s.btn_add).clicked() {
                    let clean = self.custom_ext_input.trim().to_lowercase();
                    if !clean.is_empty() {
                        let ext = if clean.starts_with('.') { clean } else { format!(".{clean}") };
                        if ext.len() > 1 && ext.chars().skip(1).all(|c| c.is_ascii_alphanumeric()) {
                            self.settings.extensions.insert(ext);
                            self.custom_ext_input.clear();
                        }
                    }
                }
            });

            ui.add_space(14.0);
            let btn = egui::Button::new(RichText::new(s.btn_apply).strong().color(Color32::WHITE))
                .fill(Color32::from_rgb(37, 99, 235))
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(160.0, 32.0));
            if ui.add(btn).clicked() {
                match apply_and_enable(&self.settings) {
                    Ok(()) => {
                        self.reload_status();
                        self.set_toast(s.msg_enabled, false);
                    }
                    Err(e) => self.set_toast(e, true),
                }
            }
        });
    }

    fn ui_test(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let s = tr(self.lang);
        card(ui, |ui| {
            ui.label(RichText::new(s.test_title).strong().size(15.0).color(Color32::WHITE));
            ui.add_space(4.0);
            ui.label(RichText::new(s.test_desc).size(12.0).color(Color32::from_rgb(148, 163, 184)));
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(s.btn_pick_video).strong().color(Color32::WHITE))
                            .fill(Color32::from_rgb(37, 99, 235))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(140.0, 32.0)),
                    )
                    .clicked()
                {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter(
                            "Video",
                            &[
                                "mov", "mp4", "m4v", "mkv", "webm", "mts", "m2ts", "mxf", "avi",
                                "ts", "flv", "3gp", "wmv",
                            ],
                        )
                        .pick_file()
                    {
                        self.start_single_test(p, ctx.clone());
                    }
                }

                ui.add_space(8.0);
                if ui
                    .add(
                        egui::Button::new(RichText::new(s.btn_bench_folder).size(13.0))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(150.0, 32.0)),
                    )
                    .clicked()
                {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.start_folder_benchmark(folder, ctx.clone());
                    }
                }
            });

            ui.add_space(6.0);
            ui.label(RichText::new(s.drop_hint).size(11.5).color(Color32::from_rgb(100, 116, 139)));
        });

        // Folder benchmark results
        if let Some(b) = &self.bench_state {
            ui.add_space(12.0);
            card(ui, |ui| {
                let ratio = if b.total > 0 {
                    b.done as f32 / b.total as f32
                } else {
                    1.0
                };
                ui.add(
                    egui::ProgressBar::new(ratio)
                        .text(format!("{} / {} ({})", b.done, b.total, if b.finished { "Done" } else { s.bench_running })),
                );
                ui.add_space(8.0);
                let ok_total = b.tier1 + b.tier2 + b.tier3;
                let avg = if ok_total > 0 {
                    b.total_ms / ok_total as f64
                } else {
                    0.0
                };
                ui.horizontal_wrapped(|ui| {
                    pill(ui, &format!("Avg: {avg:.1} ms/video"), Color32::from_rgb(30, 41, 59), Color32::WHITE);
                    pill(ui, &format!("Total: {:.0} ms", b.total_ms), Color32::from_rgb(30, 41, 59), Color32::from_rgb(203, 213, 225));
                    pill(ui, &format!("Tier 1: {}", b.tier1), Color32::from_rgb(6, 78, 59), Color32::from_rgb(110, 231, 183));
                    pill(ui, &format!("Tier 2: {}", b.tier2), Color32::from_rgb(30, 58, 138), Color32::from_rgb(147, 197, 253));
                    pill(ui, &format!("Tier 3: {}", b.tier3), Color32::from_rgb(120, 53, 15), Color32::from_rgb(252, 211, 77));
                    if b.failed > 0 {
                        pill(ui, &format!("Failed: {}", b.failed), Color32::from_rgb(127, 29, 29), Color32::from_rgb(252, 165, 165));
                    }
                });
            });
        }

        // Single preview result
        if let Some(res) = &self.last_extract {
            ui.add_space(12.0);
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(tex) = &self.preview_texture {
                        let max_side = 240.0;
                        let sz = tex.size_vec2();
                        let scale = (max_side / sz.x.max(sz.y)).min(1.0);
                        ui.image((tex.id(), sz * scale));
                        ui.add_space(14.0);
                    }
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&res.file_name).strong().size(15.0).color(Color32::WHITE));
                        ui.add_space(6.0);
                        let (badge_txt, bg, fg) = match res.tier {
                            1 => (s.tier1_badge, Color32::from_rgb(6, 78, 59), Color32::from_rgb(110, 231, 183)),
                            2 => (s.tier2_badge, Color32::from_rgb(30, 58, 138), Color32::from_rgb(147, 197, 253)),
                            _ => (s.tier3_badge, Color32::from_rgb(120, 53, 15), Color32::from_rgb(252, 211, 77)),
                        };
                        pill(ui, badge_txt, bg, fg);
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("Time: {:.1} ms", res.elapsed_ms))
                                .strong()
                                .size(14.0)
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new(format!("Output: {} × {} px", res.width, res.height))
                                .size(12.5)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });
                });
            });
        }
    }

    fn ui_about(&mut self, ui: &mut egui::Ui) {
        let s = tr(self.lang);
        card(ui, |ui| {
            ui.label(RichText::new(s.about_title).strong().size(16.0).color(Color32::WHITE));
            ui.add_space(6.0);
            ui.label(RichText::new(s.about_body).size(13.0).color(Color32::from_rgb(203, 213, 225)));
            ui.add_space(12.0);
            ui.label(RichText::new(s.about_security_title).strong().size(14.5).color(Color32::from_rgb(110, 231, 183)));
            ui.add_space(4.0);
            ui.label(RichText::new(s.about_security_body).size(12.5).color(Color32::from_rgb(203, 213, 225)));
            ui.add_space(14.0);
            if ui
                .add(
                    egui::Button::new(RichText::new(s.btn_open_github).strong().color(Color32::WHITE))
                        .fill(Color32::from_rgb(37, 99, 235))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(180.0, 32.0)),
                )
                .clicked()
            {
                open_url(GITHUB_URL);
            }
        });
    }
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(Color32::from_rgb(20, 25, 36))
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 46, 64)))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(99))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).strong().size(11.0).color(fg));
        });
}

fn tab_btn(ui: &mut egui::Ui, current: &mut Tab, target: Tab, label: &str) {
    let active = *current == target;
    let btn = egui::Button::new(
        RichText::new(label)
            .strong()
            .size(13.0)
            .color(if active {
                Color32::WHITE
            } else {
                Color32::from_rgb(148, 163, 184)
            }),
    )
    .fill(if active {
        Color32::from_rgb(30, 41, 59)
    } else {
        Color32::TRANSPARENT
    })
    .corner_radius(CornerRadius::same(7))
    .min_size(Vec2::new(0.0, 28.0));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

fn apply_modern_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(12, 15, 22);
    visuals.panel_fill = Color32::from_rgb(12, 15, 22);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 37, 52);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(43, 53, 74);
    visuals.widgets.active.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.text_styles.insert(egui::TextStyle::Body, FontId::proportional(13.5));
    ctx.set_style(style);
}

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("ThumbARM — Windows 11 ARM64 Video Thumbnails")
        .with_inner_size([760.0, 660.0])
        .with_min_inner_size([640.0, 520.0])
        .with_drag_and_drop(true);

    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "ThumbARM",
        options,
        Box::new(|cc| Ok(Box::new(ThumbArmApp::new(cc)))),
    )
}
