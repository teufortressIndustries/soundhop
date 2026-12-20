//! Unified SoundHop Control Center (`eframe`/`egui`) with sidebar navigation,
//! live non-blocking backend sync, embedded brand icon, and onboarding overlay.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, CornerRadius, Margin, RichText, Stroke};
use soundhop_core::controller::Controller;

use crate::backend::{GuiBackend, GuiCommand};
use crate::theme::{apply_theme, Palette, ThemeMode};
use crate::views::{apps, home, onboarding, phone, settings};
use crate::widgets::{
    callout_card, compact_button, danger_button, nav_tab_button, pill_badge, primary_button,
};
use soundhop_core::pairing::PendingPairRequest;

const EMBEDDED_LOGO_PNG: &[u8] = include_bytes!("../../../assets/soundhop.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiTab {
    Home,
    Apps,
    Phone,
    Settings,
}

impl GuiTab {
    pub fn from_arg(raw: &str) -> Self {
        match raw.trim().to_lowercase().as_str() {
            "apps" | "routing" => Self::Apps,
            "phone" | "android" => Self::Phone,
            "settings" | "preferences" => Self::Settings,
            _ => Self::Home,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Home => "Play & Share",
            Self::Apps => "Apps",
            Self::Phone => "Phone Audio",
            Self::Settings => "Preferences",
        }
    }
}

pub fn open_control_center(controller: Arc<Controller>, initial_tab: GuiTab) -> Result<(), String> {
    open_control_center_with_toast(controller, initial_tab, None)
}

pub fn open_control_center_with_toast(
    controller: Arc<Controller>,
    initial_tab: GuiTab,
    initial_toast: Option<String>,
) -> Result<(), String> {
    let _gui_lock = match soundhop_core::util::replace_stale_instance("gui", None) {
        Some(l) => l,
        None => {
            return Ok(());
        }
    };

    soundhop_core::util::install_signal_handlers();

    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id("io.github.soundhop")
        .with_inner_size([840.0, 620.0])
        .with_min_inner_size([680.0, 500.0])
        .with_title("SoundHop");

    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    #[cfg(target_os = "windows")]
    let options = {
        let mut wgpu_setup = eframe::egui_wgpu::WgpuSetupCreateNew::default();
        // Use DirectX 12 / Vulkan on Windows (with automatic Microsoft WARP software
        // fallback on VMs and RDP sessions) instead of probing legacy GDI OpenGL 1.1.
        wgpu_setup.instance_descriptor.backends = eframe::wgpu::Backends::from_env()
            .unwrap_or(eframe::wgpu::Backends::DX12 | eframe::wgpu::Backends::VULKAN);
        wgpu_setup.power_preference = eframe::wgpu::PowerPreference::from_env()
            .unwrap_or(eframe::wgpu::PowerPreference::LowPower);
        eframe::NativeOptions {
            viewport,
            renderer: eframe::Renderer::Wgpu,
            wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
                wgpu_setup: eframe::egui_wgpu::WgpuSetup::CreateNew(wgpu_setup),
                ..Default::default()
            },
            ..Default::default()
        }
    };

    #[cfg(not(target_os = "windows"))]
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "SoundHop",
        options,
        Box::new(move |cc| {
            let backend =
                GuiBackend::start_with_toast(controller, Some(cc.egui_ctx.clone()), initial_toast);
            Ok(Box::new(ControlCenterApp::new(backend, initial_tab)))
        }),
    )
    .map_err(|e| format!("Failed to open SoundHop Control Center: {e}"))
}

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(EMBEDDED_LOGO_PNG).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width: w,
        height: h,
    })
}

pub struct ControlCenterApp {
    backend: GuiBackend,
    active_tab: GuiTab,
    tab_transition_start: Option<Instant>,
    home_state: home::HomeViewState,
    apps_state: apps::AppsViewState,
    phone_state: phone::PhoneViewState,
    settings_state: settings::SettingsViewState,
    onboarding_state: onboarding::OnboardingState,
    was_showing_onboarding: bool,
    logo_texture: Option<egui::TextureHandle>,
    system_dark_hint: Option<bool>,
    last_theme_state: Option<(ThemeMode, bool)>,
    cached_palette: Palette,
}

impl ControlCenterApp {
    fn new(backend: GuiBackend, initial_tab: GuiTab) -> Self {
        Self {
            backend,
            active_tab: initial_tab,
            tab_transition_start: None,
            home_state: home::HomeViewState::default(),
            apps_state: apps::AppsViewState::default(),
            phone_state: phone::PhoneViewState::default(),
            settings_state: settings::SettingsViewState::default(),
            onboarding_state: onboarding::OnboardingState::default(),
            was_showing_onboarding: false,
            logo_texture: None,
            system_dark_hint: None,
            last_theme_state: None,
            cached_palette: Palette::dark(),
        }
    }

    fn ensure_logo_texture(&mut self, ctx: &egui::Context) {
        if self.logo_texture.is_some() {
            return;
        }
        if let Ok(img) = image::load_from_memory(EMBEDDED_LOGO_PNG) {
            let rgba = img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color_image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            self.logo_texture = Some(ctx.load_texture(
                "soundhop_brand_logo",
                color_image,
                egui::TextureOptions::LINEAR,
            ));
        }
    }
}

impl eframe::App for ControlCenterApp {
    #[cfg(not(target_os = "windows"))]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.backend.shutdown();
    }

    #[cfg(target_os = "windows")]
    fn on_exit(&mut self) {
        self.backend.shutdown();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if soundhop_core::util::signal_stop_requested() || self.backend.quit_requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.ensure_logo_texture(ctx);
        if self.system_dark_hint.is_none() {
            self.system_dark_hint = Some(ctx.style().visuals.dark_mode);
        }
        let system_dark = ctx
            .system_theme()
            .map(|t| matches!(t, egui::Theme::Dark))
            .unwrap_or_else(|| self.system_dark_hint.unwrap_or(true));

        let snap = self.backend.read();
        let mode = ThemeMode::from_str_loose(&snap.config.ui.theme);
        if self.last_theme_state != Some((mode, system_dark)) {
            self.cached_palette = apply_theme(ctx, mode, system_dark);
            self.last_theme_state = Some((mode, system_dark));
        }
        let pal = self.cached_palette;

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if !minimized && (snap.audio_active || snap.busy_message.is_some()) {
            ctx.request_repaint_after(Duration::from_millis(66));
        }

        if snap.show_onboarding {
            if !self.was_showing_onboarding {
                self.onboarding_state.reset();
                self.was_showing_onboarding = true;
            }
            onboarding::render(ctx, &pal, &snap, &mut self.onboarding_state, &self.backend);
            return;
        }
        self.was_showing_onboarding = false;

        // Left Navigation Rail
        egui::SidePanel::left("soundhop_nav_rail")
            .exact_width(198.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(pal.sidebar)
                    .stroke(Stroke::new(1.0_f32, pal.border_subtle))
                    .inner_margin(Margin::same(14)),
            )
            .show(ctx, |ui| {
                // Brand Header
                ui.horizontal(|ui| {
                    if let Some(ref tex) = self.logo_texture {
                        ui.add(
                            egui::Image::new(tex)
                                .fit_to_exact_size(egui::vec2(34.0, 34.0))
                                .corner_radius(CornerRadius::same(8)),
                        );
                    }
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("SoundHop")
                                .color(pal.text)
                                .size(16.5)
                                .strong(),
                        );
                        ui.label(
                            RichText::new(&snap.config.device.name)
                                .color(pal.text_muted)
                                .size(11.5),
                        );
                    });
                });

                ui.add_space(18.0);

                let mut selected_tab_rect = None;
                for tab in [GuiTab::Home, GuiTab::Apps, GuiTab::Phone, GuiTab::Settings] {
                    let selected = self.active_tab == tab;
                    let resp = nav_tab_button(ui, &pal, tab.label(), selected);
                    if selected {
                        selected_tab_rect = Some(resp.rect);
                    }
                    if resp.clicked() {
                        if self.active_tab != tab {
                            self.active_tab = tab;
                            self.tab_transition_start = Some(Instant::now());
                        }
                        match tab {
                            GuiTab::Phone => self.backend.send(GuiCommand::RefreshAndroid),
                            GuiTab::Settings => self.backend.send(GuiCommand::RefreshSystem),
                            GuiTab::Home => self.backend.send(GuiCommand::RefreshPeers),
                            GuiTab::Apps => self.backend.send(GuiCommand::RefreshFast),
                        }
                    }
                    ui.add_space(4.0);
                }

                if let Some(tab_rect) = selected_tab_rect {
                    let indicator_y = ctx.animate_value_with_time(
                        egui::Id::new("nav_rail_indicator_y"),
                        tab_rect.center().y,
                        0.13,
                    );
                    let pill = egui::Rect::from_center_size(
                        egui::pos2(tab_rect.left() + 4.5, indicator_y),
                        egui::vec2(3.0, 20.0),
                    );
                    ui.painter().rect_filled(pill, 1.5, pal.accent);
                }

                // Bottom Rail Status + Quick Theme Switch
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        let next_theme = if pal.dark { "light" } else { "dark" };
                        let theme_label = if pal.dark { "Light Mode" } else { "Dark Mode" };
                        if compact_button(ui, &pal, theme_label).clicked() {
                            self.backend.send(GuiCommand::SaveConfigPatch {
                                patch: serde_json::json!({ "ui": { "theme": next_theme } }),
                                toast: None,
                            });
                        }
                        if compact_button(ui, &pal, "Quit")
                            .on_hover_text(
                                "Quit SoundHop completely (stops background service and tray)",
                            )
                            .clicked()
                        {
                            self.backend.send(GuiCommand::QuitAll);
                        }
                    });

                    ui.add_space(6.0);

                    if snap.web_broadcast_active {
                        pill_badge(
                            ui,
                            &format!("Web Broadcast Live ({})", snap.web_clients.len()),
                            pal.accent,
                            pal.accent_soft,
                        );
                        ui.add_space(4.0);
                    }
                    if snap.android_session_active {
                        pill_badge(ui, "Phone Audio Live", pal.success, pal.success_soft);
                        ui.add_space(4.0);
                    } else if snap.android_paused_for_bluetooth {
                        pill_badge(
                            ui,
                            "Phone Audio Paused (BT)",
                            pal.warning,
                            pal.warning_soft,
                        );
                        ui.add_space(4.0);
                    }
                    if snap.connected {
                        pill_badge(
                            ui,
                            if snap.multiroom {
                                "Multi-Room Active"
                            } else {
                                "Speaker Connected"
                            },
                            pal.success,
                            pal.success_soft,
                        );
                    } else if snap.sharing_enabled {
                        pill_badge(ui, "Sharing Speakers", pal.accent, pal.accent_soft);
                    } else if !snap.web_broadcast_active {
                        pill_badge(ui, "Ready", pal.text_muted, pal.card);
                    }
                });
            });

        // Main Workspace
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(pal.canvas)
                    .inner_margin(Margin::same(22)),
            )
            .show(ctx, |ui| {
                // Toast or busy indicator at top of workspace if present
                let busy_alpha = ctx.animate_bool_with_time_and_easing(
                    egui::Id::new("busy_banner_visible"),
                    snap.busy_message.is_some(),
                    0.12,
                    egui::emath::easing::cubic_out,
                );
                if let Some(ref busy) = snap.busy_message {
                    render_banner(ui, &pal, busy, false, true, busy_alpha, &self.backend);
                    ui.add_space(10.0);
                } else if let Some(toast) = self.backend.latest_toast() {
                    let elapsed = toast.created_at.elapsed().as_secs_f32();
                    let fade_in = (elapsed / 0.14).clamp(0.0, 1.0);
                    let fade_out = ((4.0 - elapsed) / 0.30).clamp(0.0, 1.0);
                    let alpha = fade_in.min(fade_out);
                    if elapsed < 0.16 || elapsed > 3.65 {
                        ctx.request_repaint();
                    }
                    render_banner(
                        ui,
                        &pal,
                        &toast.message,
                        toast.is_error,
                        false,
                        alpha,
                        &self.backend,
                    );
                    ui.add_space(10.0);
                }

                let (tab_alpha, tab_offset_y) = if let Some(started) = self.tab_transition_start {
                    let elapsed = started.elapsed().as_secs_f32();
                    let dur = 0.14_f32;
                    if elapsed < dur {
                        ctx.request_repaint();
                        let eased = egui::emath::easing::cubic_out((elapsed / dur).clamp(0.0, 1.0));
                        (0.25 + 0.75 * eased, (1.0 - eased) * 6.0)
                    } else {
                        self.tab_transition_start = None;
                        (1.0, 0.0)
                    }
                } else {
                    (1.0, 0.0)
                };

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if tab_offset_y > 0.05 {
                            ui.add_space(tab_offset_y);
                        }
                        ui.set_opacity(tab_alpha);
                        match self.active_tab {
                            GuiTab::Home => {
                                home::render(ui, &pal, &snap, &mut self.home_state, &self.backend)
                            }
                            GuiTab::Apps => {
                                apps::render(ui, &pal, &snap, &mut self.apps_state, &self.backend)
                            }
                            GuiTab::Phone => {
                                phone::render(ui, &pal, &snap, &mut self.phone_state, &self.backend)
                            }
                            GuiTab::Settings => settings::render(
                                ui,
                                &pal,
                                &snap,
                                &mut self.settings_state,
                                &self.backend,
                            ),
                        }
                    });
            });

        if let Some(req) = snap.pending_pair_requests.first() {
            render_pair_request_modal(
                ctx,
                &pal,
                req,
                snap.pending_pair_requests.len(),
                &self.backend,
            );
        }
    }
}

fn render_pair_request_modal(
    ctx: &egui::Context,
    pal: &Palette,
    req: &PendingPairRequest,
    total_pending: usize,
    backend: &GuiBackend,
) {
    let screen_rect = ctx.screen_rect();
    egui::Area::new(egui::Id::new("pair_request_modal_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen_rect.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen_rect.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(145));
        });

    let window_title = if req.outgoing {
        "Verify Pairing Code"
    } else {
        "Incoming Pair Request"
    };
    let headline = if req.outgoing {
        format!(
            "Pairing with {} — Verification Code: {}",
            req.display_name, req.sas_code
        )
    } else {
        format!(
            "{} wants to pair — Verification Code: {}",
            req.display_name, req.sas_code
        )
    };
    let verify_hint = if req.outgoing {
        format!(
            "Check that {} displays this exact same 6-digit code. Both devices must confirm matching codes to prevent Man-in-the-Middle attacks.",
            req.display_name
        )
    } else {
        format!(
            "Check that {} displays this exact same 6-digit code before approving. If the codes do not match, deny immediately.",
            req.display_name
        )
    };
    let approve_label = if req.outgoing {
        "Codes Match — Confirm"
    } else {
        "Codes Match — Approve"
    };
    let deny_label = if req.outgoing {
        "Cancel (Codes Don't Match)"
    } else {
        "Deny"
    };

    egui::Window::new(window_title)
        .id(egui::Id::new("incoming_pair_request_modal"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .collapsible(false)
        .resizable(false)
        .default_width(450.0)
        .max_width(450.0)
        .frame(
            egui::Frame::new()
                .fill(pal.card)
                .stroke(Stroke::new(1.5_f32, pal.accent))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(18)),
        )
        .show(ctx, |ui| {
            ui.label(RichText::new(headline).color(pal.text).size(14.5).strong());
            ui.add_space(6.0);
            ui.label(
                RichText::new(verify_hint)
                    .color(pal.text_secondary)
                    .size(12.0),
            );
            ui.add_space(10.0);
            callout_card(ui, pal.accent_soft, pal.accent, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Verification Code (must match on both screens)")
                            .color(pal.text_secondary)
                            .size(11.5),
                    );
                    ui.label(
                        RichText::new(&req.sas_code)
                            .color(pal.accent)
                            .size(22.0)
                            .strong()
                            .monospace(),
                    );
                });
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "Peer: {} • Fingerprint: {}",
                    req.remote_addr, req.fingerprint
                ))
                .color(pal.text_muted)
                .size(11.5)
                .monospace(),
            );
            if total_pending > 1 {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "+ {} more pending pair request{}",
                        total_pending - 1,
                        if total_pending - 1 == 1 { "" } else { "s" }
                    ))
                    .color(pal.text_secondary)
                    .size(11.5),
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button(ui, pal, approve_label).clicked() {
                        backend.send(GuiCommand::ApprovePairRequest {
                            request_id: req.request_id.clone(),
                        });
                    }
                    ui.add_space(6.0);
                    if danger_button(ui, pal, deny_label).clicked() {
                        backend.send(GuiCommand::DenyPairRequest {
                            request_id: req.request_id.clone(),
                        });
                    }
                });
            });
        });
}

fn render_banner(
    ui: &mut egui::Ui,
    pal: &Palette,
    message: &str,
    is_error: bool,
    is_busy: bool,
    alpha: f32,
    backend: &GuiBackend,
) {
    let (bg, border, fg) = if is_error {
        (pal.danger_soft, pal.danger, pal.danger)
    } else if is_busy {
        (pal.accent_soft, pal.accent, pal.accent)
    } else {
        (pal.success_soft, pal.success, pal.success)
    };
    ui.scope(|ui| {
        ui.set_opacity(alpha.clamp(0.0, 1.0));
        callout_card(ui, bg, border, |ui| {
            ui.horizontal(|ui| {
                if is_busy {
                    ui.spinner();
                }
                ui.label(RichText::new(message).color(fg).size(12.5).strong());
                if !is_busy {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if compact_button(ui, pal, "Dismiss").clicked() {
                            backend.dismiss_toast();
                        }
                    });
                }
            });
        });
    });
}
