//! The one-time device code stays in the open dialog and never enters the conversation or a toast.
use super::*;
use crate::runtime::{copilot as sdk, providers::COPILOT};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};

enum Update {
    Device(String, String),
    Finished(Result<String, String>),
}

pub(super) struct DeviceLogin {
    cancel: Arc<AtomicBool>,
    events: mpsc::Receiver<Update>,
    device: Option<(String, String)>,
}

impl DeviceLogin {
    fn start(notify: Notify) -> Self {
        let (send, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            let result = sdk::login(&flag, |url, code| {
                let _ = send.send(Update::Device(url.into(), code.into()));
                notify();
            });
            let _ = send.send(Update::Finished(result));
            notify();
        });
        Self { cancel, events, device: None }
    }

    fn poll(&mut self) -> Option<Result<String, String>> {
        loop {
            match self.events.try_recv() {
                Ok(Update::Device(url, code)) => self.device = Some((url, code)),
                Ok(Update::Finished(result)) => return Some(result),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => return Some(Err("GitHub Copilot sign-in stopped.".into())),
            }
        }
    }
}
impl Drop for DeviceLogin {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl App {
    pub(super) fn poll_copilot(&mut self) {
        if let Some(result) = self.device.as_mut().and_then(DeviceLogin::poll) {
            self.device = None;
            self.settings_cache = None;
            match result {
                Ok(name) => {
                    self.say(format!("Signed in with GitHub Copilot as {name}."), false);
                    self.models.remove(COPILOT);
                    self.check_status();
                }
                Err(e) => self.say(e, true),
            }
        }
    }

    pub(super) fn copilot_row(&mut self, ui: &mut Ui, p: &Palette) {
        group_label(ui, "GitHub Copilot", p);
        let (ready, detail) = {
            let snap = self.settings_snapshot();
            (snap.copilot_ready, snap.copilot_detail.clone())
        };
        group(ui, p, |ui| {
            detail_row(ui, "Copilot subscription", &detail, p, |ui| {
                ui.add_enabled_ui(self.login.is_none() && self.device.is_none(), |ui| {
                    if ready {
                        if button(ui, "Sign out", false, p) {
                            let notify = self.notify.clone();
                            self.login =
                                Some((Job::run(&["logout", "copilot"], None, move || notify()), "Copilot sign-out"));
                        }
                        if button(ui, "Use for new chats", false, p) {
                            match session::set_default_provider(COPILOT, &Default::default()) {
                                Ok(_) => {
                                    self.model_preferences = model_preferences::ModelPreferences::load();
                                    for open in &mut self.open {
                                        open.chat.refresh_default();
                                    }
                                    self.say("New conversations use GitHub Copilot.", false);
                                }
                                Err(e) => self.say(e, true),
                            }
                        }
                    } else if !self.consent && button(ui, "Sign in", false, p) {
                        self.consent = true;
                    }
                });
            });
            if self.consent || self.device.is_some() {
                hairline(ui, p);
                Frame::new().inner_margin(Margin::symmetric(14, 6)).show(ui, |ui| {
                    if let Some(login) = self.device.as_ref() {
                        if let Some((url, code)) = &login.device {
                            ui.horizontal(|ui| {
                                ui.hyperlink_to("Open GitHub", url);
                                ui.label("and enter");
                                ui.monospace(code);
                                if button(ui, "Copy code", false, p) {
                                    ui.ctx().copy_text(code.clone());
                                }
                            });
                        } else {
                            body(ui, "Starting the official Copilot runtime…", p);
                        }
                    } else {
                        body(ui, &sdk::storage_notice(), p);
                    }
                    button_row(ui, |ui| {
                        if self.consent && button(ui, "Keep sign-in in a file", true, p) {
                            self.consent = false;
                            self.device = Some(DeviceLogin::start(self.notify.clone()));
                        }
                        if button(ui, "Cancel", false, p) {
                            self.consent = false;
                            self.device = None;
                        }
                    });
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_codes_stay_in_the_open_dialog_and_closing_it_cancels_login() {
        let (tx, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut flow = DeviceLogin { events, device: None, cancel: cancel.clone() };
        tx.send(Update::Device("https://github.com/login/device".into(), uuid::Uuid::new_v4().to_string())).unwrap();
        assert!(flow.poll().is_none() && flow.device.is_some());
        drop(flow);
        assert!(cancel.load(Ordering::Acquire));
        assert!(tx.send(Update::Finished(Ok("name".into()))).is_err());
    }
}
