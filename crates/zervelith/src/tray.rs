use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use ksni::blocking::TrayMethods;
use slint::{ComponentHandle, Weak};
use zbus::blocking::{connection::Builder, proxy::Builder as ProxyBuilder, Proxy};
use zbus::proxy::CacheProperties;

use crate::{AppWindow, TuningAction};

/// System tray (`ksni` StatusNotifierItem) providing adaptive quick profile, battery, and display controls.
#[derive(Clone)]
pub struct ZervelithTray {
    pub ui: Weak<AppWindow>,
    pub watcher_online: Arc<AtomicBool>,
    pub registered: Arc<AtomicBool>,
    pub charge_available: Arc<AtomicBool>,
    pub profile_available: Arc<AtomicBool>,
    pub icon: Option<ksni::Icon>,
}

impl ksni::Tray for ZervelithTray {
    fn id(&self) -> String {
        "io.github.nishantharkut.Zervelith".into()
    }

    fn icon_name(&self) -> String {
        if self.icon.is_some() {
            String::new()
        } else {
            "zervelith".into()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon.iter().cloned().collect()
    }

    fn title(&self) -> String {
        "Zervelith".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = crate::show_window(&self.ui);
    }

    fn watcher_online(&self) {
        // ksni announces the watcher before sending the registration request.
        self.watcher_online.store(true, Ordering::Release);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        self.watcher_online.store(false, Ordering::Release);
        self.registered.store(false, Ordering::Release);
        self.show_fallback();
        true
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{StandardItem, SubMenu};
        let mut items: Vec<ksni::MenuItem<Self>> = vec![StandardItem {
            label: "Open Zervelith".into(),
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
                                    if app.get_display_is_external()
                                        && app.get_display_ddc_available()
                                    {
                                        app.invoke_tuning_requested(
                                            TuningAction::DisplayBrightness,
                                            pct,
                                        );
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
                label: "Quit Zervelith".into(),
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

impl ZervelithTray {
    fn show_fallback(&self) {
        let _ = self.ui.upgrade_in_event_loop(|app| show_fallback(&app));
    }

    fn capabilities(&self) -> (bool, bool) {
        (
            self.charge_available.load(Ordering::Relaxed),
            self.profile_available.load(Ordering::Relaxed),
        )
    }
}

pub(crate) fn show_fallback(app: &AppWindow) {
    app.set_desktop_notice("Desktop tray unavailable. Zervelith is open in its window.".into());
    if !app.window().is_visible() {
        if let Err(error) = app.show() {
            eprintln!("Could not show Zervelith: {error}");
        }
    }
}

/// Keep blocking registration and menu updates off the Slint event loop.
/// Dropping the sender stops this service.
pub fn spawn(tray: ZervelithTray) -> std::io::Result<mpsc::Sender<()>> {
    let (stop, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("zervelith-tray".into())
        .spawn(move || run(tray, receiver))?;
    Ok(stop)
}

fn run(tray: ZervelithTray, stop: mpsc::Receiver<()>) {
    loop {
        tray.watcher_online.store(true, Ordering::Release);
        let handle = match tray.clone().assume_sni_available(true).spawn() {
            Ok(handle) => handle,
            Err(error) => {
                tray.registered.store(false, Ordering::Release);
                tray.show_fallback();
                eprintln!("Zervelith tray unavailable: {error}");
                if stop.recv_timeout(Duration::from_secs(5)) != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    return;
                }
                continue;
            }
        };
        let mut exported = None;
        while !handle.is_closed() {
            let watcher_online = tray.watcher_online.load(Ordering::Acquire);
            let capabilities = tray.capabilities();
            if watcher_online
                && (exported != Some(capabilities) || !tray.registered.load(Ordering::Acquire))
            {
                // ksni completes an update after its in-flight registration
                // finishes and reports any registration failure as offline.
                if handle.update(|_| ()).is_none() {
                    break;
                }
                if !tray.registered.load(Ordering::Acquire)
                    && status_notifier_host_available().unwrap_or(false)
                    && tray.watcher_online.load(Ordering::Acquire)
                {
                    tray.registered.store(true, Ordering::Release);
                    let registered = tray.registered.clone();
                    let _ = tray.ui.upgrade_in_event_loop(move |app| {
                        if registered.load(Ordering::Acquire) {
                            app.set_desktop_notice("".into());
                        }
                    });
                }
                exported = Some(capabilities);
            }
            if stop.recv_timeout(Duration::from_millis(500)) != Err(mpsc::RecvTimeoutError::Timeout)
            {
                handle.shutdown().wait();
                return;
            }
        }
        tray.registered.store(false, Ordering::Release);
        tray.show_fallback();
        if stop.recv_timeout(Duration::from_secs(1)) != Err(mpsc::RecvTimeoutError::Timeout) {
            return;
        }
    }
}

fn status_notifier_host_available() -> zbus::Result<bool> {
    let bus = Builder::session()?
        .method_timeout(Duration::from_millis(500))
        .build()?;
    let watcher: Proxy<'_> = ProxyBuilder::new(&bus)
        .destination("org.kde.StatusNotifierWatcher")?
        .path("/StatusNotifierWatcher")?
        .interface("org.kde.StatusNotifierWatcher")?
        .cache_properties(CacheProperties::No)
        .build()?;
    watcher.get_property("IsStatusNotifierHostRegistered")
}

pub fn load_tray_icon() -> Option<ksni::Icon> {
    let icon =
        slint::Image::load_from_svg_data(include_bytes!("../../../assets/zervelith.svg")).ok()?;
    let buffer = icon.to_rgba8()?;
    let mut data = Vec::with_capacity(buffer.as_bytes().len());
    for &[r, g, b, a] in buffer.as_bytes().as_chunks::<4>().0 {
        data.extend_from_slice(&[a, r, g, b]);
    }
    Some(ksni::Icon {
        width: buffer.width() as i32,
        height: buffer.height() as i32,
        data,
    })
}
