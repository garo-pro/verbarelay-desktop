//! The window Server and computers: everything the server tells with the API token. That is
//! its version and model rules, and every computer that is online with its hardware, models
//! and score. It asks again every few seconds while it is open, and can announce computers
//! that come, go or get their first score.
//!
//! The server offers no more than that to an API token. Removing computers, tokens and the
//! statistics are commands on the server itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use live_region::Priority;
use verbarelay_desktop_core::secrets::SERVER_TOKEN;
use verbarelay_desktop_core::server::{Peer, ServerTranscriber, Status};
use wxdragon::prelude::*;

use crate::dialogs::{Form, tell};
use crate::window::Ui;

const TITLE: &str = "Server and computers";
/// How often the server is asked while the window is open.
const REFRESH: Duration = Duration::from_secs(10);

struct View {
    ui: Rc<Ui>,
    dialog: Dialog,
    server: TextCtrl,
    list: ListBox,
    details: TextCtrl,
    choose: Button,
    announce: CheckBox,
    announcer: StaticText,
    url: String,
    token: String,
    answers: Sender<Result<Status, String>>,
    /// The last good answer.
    status: RefCell<Option<Status>>,
    /// Ids (or names, for servers without ids) behind the rows of `list`.
    keys: RefCell<Vec<String>>,
    asking: Cell<bool>,
    asked: Cell<Option<Instant>>,
}

pub fn open(ui: &Rc<Ui>) {
    let config = ui.engine.config();
    let token = ui.engine.secrets().get(SERVER_TOKEN).unwrap_or_default();
    if config.server_url.is_empty() || token.is_empty() {
        return ui.dialog(|| {
            tell(&ui.frame, "No VerbaRelay server is set up yet. Open the settings with Ctrl+comma, page Server.", TITLE)
        });
    }
    let dialog =
        Dialog::builder(&ui.frame, TITLE).with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder).build();
    let form = Form::new(&dialog);
    let list = form.list("&Computers online, fastest first:").control;
    list.set_min_size(Size::new(dialog.from_dip_int(560), dialog.from_dip_int(160)));
    let details = form.reading("&Details of the computer:", "", 150).control;
    let [refresh, copy, choose] = form.buttons(["&Refresh", "C&opy details", "&Transcribe my recordings here"]);
    let server = form.reading("&Server:", "Asking the server...", 100).control;
    let announce = form.check("&Announce computers that come, go or get a score", true);
    let announcer = form.label("");
    form.finish();

    let (answers, answered) = mpsc::channel();
    let view = Rc::new(View {
        ui: Rc::clone(ui),
        dialog,
        server,
        list,
        details,
        choose,
        announce,
        announcer,
        url: config.server_url.clone(),
        token,
        answers,
        status: RefCell::default(),
        keys: RefCell::default(),
        asking: Cell::new(false),
        asked: Cell::new(None),
    });
    list.append("Asking the server...");
    list.set_selection(0, true);
    view.show_choice();

    let this = Rc::clone(&view);
    list.on_selection_changed(move |_| {
        this.show_details();
        this.show_choice();
    });
    let this = Rc::clone(&view);
    refresh.on_click(move |_| {
        this.ask();
        this.say("Refreshing.");
    });
    let this = Rc::clone(&view);
    copy.on_click(move |_| this.copy());
    let this = Rc::clone(&view);
    choose.on_click(move |_| this.choose());

    let timer = Timer::new(&dialog);
    let pump = Rc::clone(&view);
    timer.on_tick(move |_| pump.tick(&answered));
    timer.start(200, false);
    view.ask();

    ui.dialog(|| crate::dialogs::close_only(dialog, &form.panel, &list));
    timer.stop();
    dialog.destroy();
}

impl View {
    fn ask(&self) {
        if self.asking.replace(true) {
            return;
        }
        self.asked.set(Some(Instant::now()));
        let server = ServerTranscriber { url: self.url.clone(), token: self.token.clone() };
        let answers = self.answers.clone();
        // The window may be closed by the time the answer is there.
        std::thread::spawn(move || drop(answers.send(server.status().map_err(|failure| failure.message))));
    }

    fn tick(&self, answered: &Receiver<Result<Status, String>>) {
        while let Ok(answer) = answered.try_recv() {
            self.asking.set(false);
            self.answer(answer);
        }
        if !self.asking.get() && self.asked.get().is_none_or(|asked| asked.elapsed() >= REFRESH) {
            self.ask();
        }
    }

    fn say(&self, text: &str) {
        live_region::announce_with_priority(self.announcer, text, Priority::Medium);
    }

    fn answer(&self, answer: Result<Status, String>) {
        let status = match answer {
            Ok(status) => status,
            Err(error) => {
                let text = format!("The server could not be asked: {error}");
                if self.server.get_value() != text {
                    self.server.set_value(&text);
                    if self.announce.is_checked() {
                        self.say(&error);
                    }
                }
                return;
            }
        };
        let before = self.status.replace(Some(status.clone()));
        if let Some(before) = &before
            && self.announce.is_checked()
        {
            let changes = status.changes(before);
            if !changes.is_empty() {
                self.say(&changes.join(" "));
            }
        }
        set_if_changed(&self.server, &status.details(&self.url));
        self.fill(&status);
        self.show_details();
        self.show_choice();
    }

    /// Refills the list without moving the selection off the computer it was on, and without
    /// touching rows that stay the same, so a screen reader does not read them again.
    fn fill(&self, status: &Status) {
        let ranked = status.ranked();
        let selected = self.selected_key();
        let (keys, lines): (Vec<String>, Vec<String>) = if ranked.is_empty() {
            (vec![String::new()], vec!["No computer is online right now.".into()])
        } else {
            ranked.iter().map(|peer| (key(peer), self.line(peer))).unzip()
        };
        let count = self.list.get_count() as usize;
        for (index, line) in lines.iter().enumerate() {
            if index < count {
                if self.list.get_string(index as u32).as_deref() != Some(line.as_str()) {
                    self.list.set_string(index as u32, line);
                }
            } else {
                self.list.append(line);
            }
        }
        for index in (lines.len()..count).rev() {
            self.list.delete(index as u32);
        }
        let index = selected.and_then(|selected| keys.iter().position(|key| *key == selected)).unwrap_or(0);
        self.keys.replace(keys);
        if self.list.get_selection() != Some(index as u32) {
            self.list.set_selection(index as u32, true);
        }
    }

    /// The list's line, marked when this is the computer the settings send recordings to.
    fn line(&self, peer: &Peer) -> String {
        let chosen = self.ui.engine.config().peer;
        if !chosen.is_empty() && chosen == peer.id { format!("{} (yours)", peer.line()) } else { peer.line() }
    }

    fn selected_key(&self) -> Option<String> {
        let index = self.list.get_selection()? as usize;
        self.keys.borrow().get(index).filter(|key| !key.is_empty()).cloned()
    }

    fn selected_peer(&self) -> Option<Peer> {
        let selected = self.selected_key()?;
        let status = self.status.borrow();
        status.as_ref()?.peers.iter().find(|peer| key(peer) == selected).cloned()
    }

    fn show_details(&self) {
        let text = match self.selected_peer() {
            Some(peer) => {
                let status = self.status.borrow();
                peer.details(status.as_ref().and_then(|status| status.policy.as_ref()))
            }
            None => String::new(),
        };
        set_if_changed(&self.details, &text);
    }

    /// The button either sends recordings to the selected computer or lets the server
    /// choose again, depending on what the settings say now.
    fn show_choice(&self) {
        let peer = self.selected_peer();
        let chosen = self.ui.engine.config().peer;
        let label = match &peer {
            Some(peer) if !chosen.is_empty() && peer.id == chosen => "Let the server &choose the computer",
            _ => "&Transcribe my recordings here",
        };
        if self.choose.get_label() != label {
            self.choose.set_label(label);
        }
        self.choose.enable(peer.is_some_and(|peer| !peer.id.is_empty()));
    }

    fn choose(&self) {
        let Some(peer) = self.selected_peer() else { return };
        let mut config = self.ui.engine.config();
        let text = if config.peer == peer.id {
            config.peer.clear();
            config.peer_name.clear();
            "The server chooses the computer again.".to_owned()
        } else {
            config.peer = peer.id.clone();
            config.peer_name = peer.name.clone();
            let fallback = if config.peer_fallback { ", or on another one while it is offline" } else { "" };
            format!("Your recordings are transcribed on {}{fallback}.", peer.name)
        };
        if let Err(error) = config.save(&self.ui.dir) {
            return self.ui.dialog(|| tell(&self.dialog, &error, TITLE));
        }
        self.ui.engine.set_config(config);
        if let Some(status) = self.status.borrow().as_ref() {
            self.fill(status);
        }
        self.show_choice();
        self.say(&text);
    }

    fn copy(&self) {
        let server = self.server.get_value();
        let details = self.details.get_value();
        let text = if details.is_empty() { server } else { format!("{details}\n\n{server}") };
        // Other programs expect Windows line ends.
        let copied = Clipboard::get().set_text(&text.replace('\n', "\r\n"));
        self.say(if copied { "Copied." } else { "The clipboard is in use by another program." });
    }
}

fn key(peer: &Peer) -> String {
    if peer.id.is_empty() { peer.name.clone() } else { peer.id.clone() }
}

/// Changing a read-only field to the same text would make a screen reader read it again.
fn set_if_changed(field: &TextCtrl, text: &str) {
    if field.get_value() != text {
        field.set_value(text);
    }
}
