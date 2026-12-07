use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::{ComponentHandle, Weak};

use crate::{AppWindow, TuningAction};

/// System tray (`ksni` StatusNotifierItem) providing adaptive quick profile, battery, and display controls.
pub struct TufTray {
    pub ui: Weak<AppWindow>,
    pub available: Arc<AtomicBool>,
    pub charge_available: Arc<AtomicBool>,
    pub profile_available: Arc<AtomicBool>,
    pub icon: Option<ksni::Icon>,
}

impl ksni::Tray for TufTray {
    fn id(&self) -> String {
        "io.github.nishantharkut.TufHelper".into()
    }

    fn icon_name(&self) -> String {
        if self.icon.is_some() {
            String::new()
        } else {
            "tuf-helper".into()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon.iter().cloned().collect()
    }

    fn title(&self) -> String {
        "TUF-Helper".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.ui.upgrade_in_event_loop(|app| {
            if app.window().is_visible() {
                let _ = app.hide();
            } else if app.show().is_ok() {
                app.invoke_refresh_requested();
            }
        });
    }

    fn watcher_online(&self) {
        self.available.store(true, Ordering::Relaxed);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        self.available.store(false, Ordering::Relaxed);
        let _ = crate::show_window(&self.ui);
        true
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{StandardItem, SubMenu};
        let mut items: Vec<ksni::MenuItem<Self>> = vec![StandardItem {
            label: "Open TUF-Helper".into(),
            activate: Box::new(|tray: &mut Self| {
                let _ = crate::show_window(&tray.ui);
            }),
            ..Default::default()
        }
        .into()];

        items.push(
            SubMenu {
                label: "Display brightness".into(),
                submenu: [25, 50, 75, 100]
                    .into_iter()
                    .map(|pct| {
                        StandardItem {
                            label: format!("{pct}%"),
                            activate: Box::new(move |tray: &mut Self| {
                                let _ = tray.ui.upgrade_in_event_loop(move |app| {
                                    if app.get_display_is_external() && app.get_display_ddc_available() {
                                        app.invoke_tuning_requested(TuningAction::DisplayBrightness, pct);
                                    } else {
                                        app.invoke_tuning_requested(
                                            TuningAction::BuiltinBrightness,
                                            pct.max(5),
                                        );
                                    }
                                });
                            }),
                            ..Default::default()
                        }
                        .into()
                    })
                    .collect(),
                ..Default::default()
            }
            .into(),
        );

        if self.profile_available.load(Ordering::Relaxed) {
            items.push(
                SubMenu {
                    label: "Operating mode".into(),
                    submenu: [("Quiet", 2), ("Balanced", 0), ("Performance", 1)]
                        .into_iter()
                        .map(|(label, value)| {
                            StandardItem {
                                label: label.into(),
                                activate: Box::new(move |tray: &mut Self| {
                                    let _ = tray.ui.upgrade_in_event_loop(move |app| {
                                        app.invoke_tuning_requested(TuningAction::Profile, value);
                                    });
                                }),
                                ..Default::default()
                            }
                            .into()
                        })
                        .collect(),
                    ..Default::default()
                }
                .into(),
            );
        }

        if self.charge_available.load(Ordering::Relaxed) {
            items.push(
                SubMenu {
                    label: "Battery charge limit".into(),
                    submenu: [60, 80, 100]
                        .into_iter()
                        .map(|limit| {
                            StandardItem {
                                label: format!("{limit}%"),
                                activate: Box::new(move |tray: &mut Self| {
                                    let _ = tray.ui.upgrade_in_event_loop(move |app| {
                                        app.invoke_charge_limit_changed(limit);
                                    });
                                }),
                                ..Default::default()
                            }
                            .into()
                        })
                        .collect(),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(
            StandardItem {
                label: "Quit TUF-Helper".into(),
                activate: Box::new(|_| {
                    let _ = slint::quit_event_loop();
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

pub fn load_tray_icon() -> Option<ksni::Icon> {
    let icon = slint::Image::load_from_svg_data(include_bytes!("../../../assets/tuf-helper.svg"))
        .ok()?;
    let buffer = icon.to_rgba8()?;
    let mut data = Vec::with_capacity(buffer.as_bytes().len());
    for chunk in buffer.as_bytes().chunks_exact(4) {
        data.extend_from_slice(&[chunk[3], chunk[0], chunk[1], chunk[2]]);
    }
    Some(ksni::Icon {
        width: buffer.width() as i32,
        height: buffer.height() as i32,
        data,
    })
}
