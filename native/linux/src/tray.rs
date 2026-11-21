use crate::autostart::Autostart;
use ksni::{
    Handle, MenuItem, OfflineReason, Tray, TrayMethods,
    menu::{CheckmarkItem, StandardItem},
};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use zbus::{Connection, MatchRule, MessageStream, message::Type};

const DBUS: &str = "org.freedesktop.DBus";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

pub(crate) async fn register(quit: mpsc::Sender<()>) -> Option<Handle<BackendTray>> {
    match register_inner(quit).await {
        Ok(handle) => Some(handle),
        Err(error) => {
            eprintln!("computer-use: could not register tray icon: {error}");
            None
        }
    }
}

async fn register_inner(
    quit: mpsc::Sender<()>,
) -> Result<Handle<BackendTray>, Box<dyn std::error::Error + Send + Sync>> {
    let observer = Connection::session().await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS)?
        .interface(DBUS)?
        .member("NameOwnerChanged")?
        .arg(0, WATCHER)?
        .build();
    let mut changes = MessageStream::for_match_rule(rule, &observer, None).await?;

    loop {
        let autostart = Autostart::from_env();
        let checked = autostart.checked();
        let tray = BackendTray {
            autostart,
            checked,
            quit: quit.clone(),
        };
        // ksni registers before subscribing. Keep observing through a daemon round trip
        // ordered after spawn, even if spawn failed. A same-owner reacquisition also counts.
        let attempt = async {
            let registration = tray.assume_sni_available(true).spawn().await;
            let barrier = observer
                .call_method(
                    Some(DBUS),
                    "/org/freedesktop/DBus",
                    Some(DBUS),
                    "GetId",
                    &(),
                )
                .await;
            (registration, barrier)
        };
        tokio::pin!(attempt);
        let mut changed = false;
        let mut observation_error = None;
        let mut outcome = None;
        let (registration, barrier) = loop {
            tokio::select! {
                biased;
                Some(event) = changes.next() => match event {
                    Ok(_) => changed = true,
                    Err(error) => observation_error = Some(error),
                },
                result = &mut attempt, if outcome.is_none() => outcome = Some(result),
                // Poll changes again after the barrier reply before accepting the attempt.
                _ = std::future::ready(()), if outcome.is_some() => break outcome.unwrap(),
            }
        };
        if let Some(error) = observation_error.or_else(|| barrier.err()) {
            if let Ok(handle) = registration {
                handle.shutdown().await;
            }
            return Err(error.into());
        }
        if !changed {
            return Ok(registration?);
        }
        if let Ok(handle) = registration {
            handle.shutdown().await;
        }
    }
}

pub(crate) struct BackendTray {
    autostart: Autostart,
    checked: Option<bool>,
    quit: mpsc::Sender<()>,
}

impl Tray for BackendTray {
    fn id(&self) -> String {
        "computer-use".into()
    }

    fn title(&self) -> String {
        "Computer Use Backend".into()
    }

    fn icon_name(&self) -> String {
        "computer-use".into()
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        if let OfflineReason::Error(error) = reason {
            eprintln!("computer-use: tray watcher unavailable: {error}");
        }
        true
    }

    fn menu_about_to_show(&mut self) {
        self.checked = self.autostart.checked();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let checked = self.checked;
        vec![
            CheckmarkItem {
                label: if checked.is_some() {
                    "Launch at Login"
                } else {
                    "Launch at Login (Unavailable)"
                }
                .into(),
                enabled: checked.is_some(),
                checked: checked.unwrap_or(false),
                activate: Box::new(move |tray: &mut Self| {
                    if let Some(checked) = checked
                        && let Err(error) = tray.autostart.set_enabled(!checked)
                    {
                        eprintln!("computer-use: could not change XDG autostart: {error}");
                    }
                    tray.checked = tray.autostart.checked();
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.quit.try_send(());
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_menu_requests_the_backend_shutdown() {
        let (quit, mut requested) = mpsc::channel(1);
        let mut tray = BackendTray {
            autostart: Autostart::from_env(),
            checked: None,
            quit,
        };
        let menu = tray.menu();
        let MenuItem::Standard(item) = &menu[1] else {
            panic!("missing Quit menu item");
        };
        assert_eq!(item.label, "Quit");
        assert_eq!(requested.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        (item.activate)(&mut tray);
        (item.activate)(&mut tray);
        assert_eq!(requested.try_recv(), Ok(()));
        assert_eq!(requested.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }
}
