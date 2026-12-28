//! The settings dialog. Nothing changes until OK, apart from what the test buttons ask
//! the server or the AI service. Everything on the network runs on threads and comes back
//! through a channel that the dialog's timer empties.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use verbarelay_desktop_core::ai::ollama;
use verbarelay_desktop_core::ai::openrouter::{self, Upstream, ZdrList};
use verbarelay_desktop_core::ai::{LANGUAGES, language_name};
use verbarelay_desktop_core::config::{Config, ProviderKind, WatchFolder};
use verbarelay_desktop_core::engine::MAX_PARALLEL;
use verbarelay_desktop_core::http;
use verbarelay_desktop_core::secrets::{OPENROUTER_KEY, SERVER_TOKEN};
use verbarelay_desktop_core::server::{Peer, ServerTranscriber, is_recording, normalize_url};
use wxdragon::prelude::*;

use crate::dialogs::{Field, Form, ask, fill, tell};
use crate::shell;
use crate::window::Ui;

const PROVIDERS: [(ProviderKind, &str); 3] = [
    (ProviderKind::None, "None"),
    (ProviderKind::Ollama, "Ollama, on your own computer"),
    (ProviderKind::OpenRouter, "OpenRouter, online"),
];

const ABOUT_OPENROUTER: &str = "With OpenRouter, the transcripts you use AI on are sent to OpenRouter and to the company \
that runs the chosen model. With automatic summaries switched on below, that is every new transcript. Recordings are \
never sent there.\n\n\
Zero data retention limits requests to providers that promise not to keep them. If none of them can serve the model, \
you get an error; the app never tries without it. OpenRouter still counts some providers that keep requests for a \
while for safety reasons; you can exclude those in the privacy settings of your OpenRouter account.";

enum Answer {
    Server(Result<(String, Vec<Peer>), String>),
    Ollama(Result<Vec<(String, String)>, String>),
    Models(Result<Vec<openrouter::Model>, String>),
    Zdr(Result<ZdrList, String>),
    Upstreams(String, Result<Vec<Upstream>, String>),
    Key(Result<(), String>),
}

struct Settings<'a> {
    ui: &'a Rc<Ui>,
    page: Rc<Pages>,
}

struct Pages {
    dialog: Dialog,
    notebook: Notebook,
    config: RefCell<Config>,
    answers: Sender<Answer>,

    // Server
    url: TextCtrl,
    token: TextCtrl,
    allow_http: CheckBox,
    status: TextCtrl,
    language: Choice,
    translate: CheckBox,
    peer: Choice,
    peer_fallback: CheckBox,
    parallel: SpinCtrl,
    /// Id and name behind each entry of `peer`.
    peers: RefCell<Vec<(String, String)>>,

    // Folders
    folders: ListBox,
    subfolders: CheckBox,
    settle: SpinCtrl,

    // AI
    ai_panel: Panel,
    provider: Choice,
    ollama_url: Field<TextCtrl>,
    ollama_model: Field<Choice>,
    ollama_context: Field<SpinCtrl>,
    ollama_names: RefCell<Vec<String>>,
    about_openrouter: Field<TextCtrl>,
    key: Field<TextCtrl>,
    filter: Field<TextCtrl>,
    model: Field<Choice>,
    upstream: Field<Choice>,
    zdr: CheckBox,
    models: RefCell<Vec<openrouter::Model>>,
    /// What `model` lists right now, by id.
    listed: RefCell<Vec<String>>,
    zdr_list: RefCell<Option<ZdrList>>,
    upstreams: RefCell<Vec<Upstream>>,
    /// The model `upstreams` belongs to.
    upstreams_of: RefCell<String>,
    upstreams_due: Cell<Option<Instant>>,
    filter_due: Cell<Option<Instant>>,
    ai_status: Field<TextCtrl>,
    ai_test: Button,
    auto_summary: CheckBox,
    output_language: Field<Choice>,

    // General
    close_to_tray: CheckBox,
    at_sign_in: CheckBox,
    notify: CheckBox,
    confirm_delete: CheckBox,
    check_updates: CheckBox,
    development_builds: CheckBox,
    explorer: CheckBox,
    share: CheckBox,
}

fn language_items(first: &str, current: &str) -> (Vec<String>, usize) {
    let mut names = vec![first.to_owned()];
    names.extend(LANGUAGES.iter().map(|language| language.1.to_owned()));
    let name = language_name(current);
    let selected = if current.is_empty() { 0 } else { names.iter().position(|item| item == name).unwrap_or(0) };
    (names, selected)
}

/// The languages entry `index` stands for: code and name, both empty for the first.
fn language_at(index: Option<u32>) -> (&'static str, &'static str) {
    index.and_then(|index| LANGUAGES.get((index as usize).checked_sub(1)?)).copied().unwrap_or_default()
}

/// Shows the settings and applies them on OK.
pub fn open(ui: &Rc<Ui>) {
    let config = ui.engine.config();
    let dialog =
        Dialog::builder(&ui.frame, "Settings").with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder).build();
    let body = crate::dialogs::panel(&dialog);
    let notebook = Notebook::builder(&body).build();
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    sizer.add(&notebook, 1, SizerFlag::Expand | SizerFlag::All, 8);
    body.set_sizer(sizer, true);
    notebook.set_min_size(Size::new(dialog.from_dip_int(620), dialog.from_dip_int(620)));

    let form = Form::new(&notebook);
    let url = form.text("Server &address:", &config.server_url, TextCtrlStyle::default()).control;
    let token =
        form.text("API &token:", &ui.engine.secrets().get(SERVER_TOKEN).unwrap_or_default(), TextCtrlStyle::Password).control;
    let allow_http = form.check("Allow addresses &without encryption (http)", config.allow_http);
    let [test] = form.buttons(["Test &connection"]);
    let status = form.reading("Connection &status:", "Not tested yet.", 60).control;
    let language = form.choice("Language &spoken:").control;
    let (items, selected) = language_items("Detect automatically", &config.language);
    fill(&language, &items, selected);
    let translate = form.check("Translate everything into &English while transcribing", config.translate);
    let peer = form.choice("&Computer that transcribes:").control;
    let peer_fallback = form.check("Use another computer when that one is &offline", config.peer_fallback);
    let parallel = form.number("Recordings at the same ti&me:", config.parallel as i32, (1, MAX_PARALLEL as i32)).control;
    form.finish();
    notebook.add_page(&form.panel, "Server", true, None);

    let form = Form::new(&notebook);
    let folders = form.list("&Watched folders:").control;
    let [add_folder, remove_folder] = form.buttons(["&Add...", "&Remove"]);
    let subfolders = form.check("Include &subfolders of this folder", false);
    let settle = form
        .number("&Seconds without a change before a file counts as complete:", config.settle_seconds as i32, (1, 600))
        .control;
    form.finish();
    notebook.add_page(&form.panel, "Folders", false, None);

    let form = Form::new(&notebook);
    let ai = &config.ai;
    let provider = form.choice("AI &provider:").control;
    let names: Vec<String> = PROVIDERS.iter().map(|provider| provider.1.to_owned()).collect();
    fill(&provider, &names, PROVIDERS.iter().position(|provider| provider.0 == ai.provider).unwrap_or(0));
    let ollama_url = form.text("Ollama &address:", &ai.ollama_url, TextCtrlStyle::default());
    let ollama_model = form.choice("&Model:");
    let ollama_context = form.number("Conte&xt window in tokens:", ai.ollama_context as i32, (2048, 1_048_576));
    let about_openrouter = form.reading("About &OpenRouter:", ABOUT_OPENROUTER, 80);
    let key = form.text("API &key:", &ui.engine.secrets().get(OPENROUTER_KEY).unwrap_or_default(), TextCtrlStyle::Password);
    let zdr = form.check("Only use providers with &zero data retention", ai.openrouter_zdr);
    let filter = form.text("&Find a model:", "", TextCtrlStyle::default());
    let model = form.choice("&Model:");
    let upstream = form.choice("P&rovider for this model:");
    let [ai_test] = form.buttons(["&Test and reload lists"]);
    let ai_status = form.reading("AI s&tatus:", "", 50);
    let auto_summary = form.check("&Summarize every new transcript automatically", ai.auto_summary);
    let output_language = form.choice("Language of summaries and answers:");
    let (items, selected) = language_items("The recording's language", &ai.output_language);
    fill(&output_language.control, &items, selected);
    let ai_panel = form.panel;
    form.finish();
    notebook.add_page(&form.panel, "AI", false, None);

    let form = Form::new(&notebook);
    let close_to_tray = form.check("Closing the window &keeps the app running in the notification area", config.close_to_tray);
    let at_sign_in = form.check("Start when I &sign in to Windows", shell::starts_at_sign_in());
    let notify = form.check("Show Windows &notifications while another window is in front", config.notify);
    let confirm_delete = form.check("&Ask before deleting from the history", config.confirm_delete);
    let check_updates = form.check("Check for &updates automatically", config.check_updates);
    let development_builds = form.check("&Install development builds", config.development_builds);
    let explorer = form.check("&Offer transcribing in Explorer's context menu and under Send to", shell::in_explorer());
    let share =
        form.check("Offer VerbaRelay in the Windows s&hare window (asks for administrator approval)", shell::is_share_target());
    share.show(shell::can_be_share_target());
    form.finish();
    notebook.add_page(&form.panel, "General", false, None);

    let (answers, answered) = mpsc::channel();
    let page = Rc::new(Pages {
        dialog,
        notebook,
        answers,
        url,
        token,
        allow_http,
        status,
        language,
        translate,
        peer,
        peer_fallback,
        parallel,
        peers: RefCell::default(),
        folders,
        subfolders,
        settle,
        ai_panel,
        provider,
        ollama_url,
        ollama_model,
        ollama_context,
        ollama_names: RefCell::default(),
        about_openrouter,
        key,
        filter,
        model,
        upstream,
        zdr,
        models: RefCell::default(),
        listed: RefCell::default(),
        zdr_list: RefCell::default(),
        upstreams: RefCell::default(),
        upstreams_of: RefCell::default(),
        upstreams_due: Cell::new(None),
        filter_due: Cell::new(None),
        ai_status,
        ai_test,
        auto_summary,
        output_language,
        close_to_tray,
        at_sign_in,
        notify,
        confirm_delete,
        check_updates,
        development_builds,
        explorer,
        share,
        config: RefCell::new(config),
    });
    page.fill_peers(&[]);
    page.fill_folders(0);
    page.list_ollama();
    page.list_models();
    page.list_upstreams();
    page.show_ai();
    page.show_peer_fallback();
    bind(&page, &test, &add_folder, &remove_folder);

    let timer = Timer::new(&dialog);
    let pump = Rc::clone(&page);
    timer.on_tick(move |_| pump.tick(&answered));
    timer.start(100, false);
    if !page.config.borrow().server_url.is_empty() {
        page.test_server();
    }
    page.load_ai();

    let settings = Settings { ui, page };
    settings.run(&body);
    timer.stop();
    dialog.destroy();
}

fn bind(page: &Rc<Pages>, test: &Button, add: &Button, remove: &Button) {
    let this = Rc::clone(page);
    test.on_click(move |_| {
        this.status.set_value("Connecting...");
        this.test_server();
        // The answer is read here as soon as it is in.
        this.status.set_focus();
    });
    let this = Rc::clone(page);
    page.peer.on_selection_changed(move |_| {
        if let Some((id, name)) = this.peer.get_selection().and_then(|index| this.peers.borrow().get(index as usize).cloned()) {
            let mut config = this.config.borrow_mut();
            config.peer = id;
            config.peer_name = name;
        }
        this.show_peer_fallback();
    });

    let this = Rc::clone(page);
    add.on_click(move |_| this.add_folder());
    let this = Rc::clone(page);
    remove.on_click(move |_| this.remove_folder());
    let this = Rc::clone(page);
    page.folders.on_selection_changed(move |_| this.show_folder());
    let this = Rc::clone(page);
    page.folders.on_key_down(move |event| {
        let WindowEventData::Keyboard(key) = event else { return };
        let delete = matches!(key.get_key_code(), Some(WXK_DELETE | WXK_NUMPAD_DELETE));
        key.event.skip(!delete);
        if delete {
            this.remove_folder();
        }
    });
    let this = Rc::clone(page);
    page.subfolders.on_toggled(move |_| {
        if let Some(index) = this.folders.get_selection()
            && let Some(folder) = this.config.borrow_mut().folders.get_mut(index as usize)
        {
            folder.subfolders = this.subfolders.is_checked();
        }
    });

    let this = Rc::clone(page);
    page.provider.on_selection_changed(move |_| {
        this.show_ai();
        this.load_ai();
    });
    let this = Rc::clone(page);
    page.ai_test.on_click(move |_| {
        this.models.borrow_mut().clear();
        this.zdr_list.take();
        this.upstreams_of.take();
        this.ai_status.control.set_value("Asking...");
        this.load_ai();
        if this.provider_kind() == ProviderKind::OpenRouter {
            let (url, key) = (this.config.borrow().ai.openrouter_url.clone(), this.key.control.get_value().trim().to_owned());
            this.ask(move || {
                Answer::Key(if key.is_empty() { Err("Enter an API key.".into()) } else { openrouter::check_key(&url, &key) })
            });
        }
        this.ai_status.control.set_focus();
    });
    let this = Rc::clone(page);
    page.ollama_model.control.on_selection_changed(move |_| {
        if let Some(name) =
            this.ollama_model.control.get_selection().and_then(|index| this.ollama_names.borrow().get(index as usize).cloned())
        {
            this.config.borrow_mut().ai.ollama_model = name;
        }
    });
    let this = Rc::clone(page);
    page.filter.control.on_text_updated(move |_| this.filter_due.set(Some(Instant::now() + Duration::from_millis(300))));
    let this = Rc::clone(page);
    page.zdr.on_toggled(move |_| {
        this.config.borrow_mut().ai.openrouter_zdr = this.zdr.is_checked();
        this.list_models();
        this.list_upstreams();
    });
    let this = Rc::clone(page);
    page.model.control.on_selection_changed(move |_| {
        if let Some(id) = this.model.control.get_selection().and_then(|index| this.listed.borrow().get(index as usize).cloned()) {
            this.choose_model(&id);
        }
    });
    let this = Rc::clone(page);
    page.upstream.control.on_selection_changed(move |_| {
        let slug = match this.upstream.control.get_selection() {
            None | Some(0) => String::new(),
            Some(index) => {
                this.offered_upstreams().get(index as usize - 1).map(|upstream| upstream.slug.clone()).unwrap_or_default()
            }
        };
        this.config.borrow_mut().ai.openrouter_upstream = slug;
    });
}

impl Pages {
    /// Runs something slow and hands its answer to the timer.
    fn ask(&self, work: impl FnOnce() -> Answer + Send + 'static) {
        let answers = self.answers.clone();
        // The dialog may be closed by the time the answer is there.
        std::thread::spawn(move || drop(answers.send(work())));
    }

    fn tick(&self, answered: &Receiver<Answer>) {
        while let Ok(answer) = answered.try_recv() {
            self.answer(answer);
        }
        let due = |cell: &Cell<Option<Instant>>| {
            let due = cell.get().is_some_and(|due| due <= Instant::now());
            if due {
                cell.set(None);
            }
            due
        };
        if due(&self.filter_due) {
            self.list_models();
        }
        if due(&self.upstreams_due) {
            self.load_upstreams();
        }
    }

    fn answer(&self, answer: Answer) {
        match answer {
            Answer::Server(Ok((summary, peers))) => {
                self.status.set_value(&summary);
                self.fill_peers(&peers);
            }
            Answer::Server(Err(error)) => self.status.set_value(&error),
            Answer::Ollama(Ok(models)) => {
                let count = models.len();
                let (names, labels): (Vec<_>, Vec<_>) = models.into_iter().unzip();
                self.ollama_names.replace(names);
                self.fill_ollama(labels);
                self.report(
                    ProviderKind::Ollama,
                    &match count {
                        0 => "Ollama is running, but has no models yet. Download one with: ollama pull, followed by its name."
                            .into(),
                        1 => "Ollama is running and has 1 model.".into(),
                        _ => format!("Ollama is running and has {count} models."),
                    },
                );
            }
            Answer::Ollama(Err(error)) => self.report(ProviderKind::Ollama, &error),
            Answer::Models(Ok(models)) => {
                self.report(ProviderKind::OpenRouter, &format!("{} models available.", models.len()));
                self.models.replace(models);
                self.list_models();
            }
            Answer::Models(Err(error)) | Answer::Upstreams(_, Err(error)) => self.report(ProviderKind::OpenRouter, &error),
            Answer::Zdr(Ok(list)) => {
                self.zdr_list.replace(Some(list));
                self.list_models();
                // Their labels say which ones keep no data.
                self.upstreams_of.take();
                self.load_upstreams();
            }
            Answer::Zdr(Err(error)) => {
                self.report(ProviderKind::OpenRouter, &format!("The zero data retention list could not be loaded. {error}"))
            }
            Answer::Upstreams(model, Ok(upstreams)) => {
                if model == self.config.borrow().ai.openrouter_model {
                    self.upstreams.replace(upstreams);
                    self.upstreams_of.replace(model);
                    self.list_upstreams();
                }
            }
            Answer::Key(Ok(())) => self.report(ProviderKind::OpenRouter, "The API key works."),
            Answer::Key(Err(error)) => self.report(ProviderKind::OpenRouter, &error),
        }
    }

    fn report(&self, provider: ProviderKind, text: &str) {
        if self.provider_kind() != provider {
            return;
        }
        let field = self.ai_status.control;
        let before = field.get_value();
        // Several answers belong to one test; the first one replaces the waiting text.
        if before.is_empty() || before == "Asking..." || provider == ProviderKind::Ollama {
            field.set_value(text);
        } else if !before.contains(text) {
            let caret = field.get_insertion_point();
            field.append_text(&format!("\n{text}"));
            field.set_insertion_point(caret);
        }
    }

    // Server

    fn test_server(&self) {
        let token = self.token.get_value().trim().to_owned();
        let url = normalize_url(&self.url.get_value(), self.allow_http.is_checked());
        self.ask(move || {
            Answer::Server(url.and_then(|url| {
                if token.is_empty() {
                    return Err("Enter the API token.".into());
                }
                let status = ServerTranscriber { url, token }.status().map_err(|failure| failure.message)?;
                Ok((status.summary(), status.peers))
            }))
        });
    }

    fn fill_peers(&self, online: &[Peer]) {
        let (id, name) = {
            let config = self.config.borrow();
            (config.peer.clone(), config.peer_name.clone())
        };
        let mut peers = vec![(String::new(), String::new())];
        peers.extend(online.iter().filter(|peer| !peer.id.is_empty()).map(|peer| (peer.id.clone(), peer.name.clone())));
        let mut labels: Vec<String> = peers.iter().map(|peer| peer.1.clone()).collect();
        labels[0] = "Any that is free".into();
        // The chosen one stays on offer while it is offline.
        if !id.is_empty() && !peers.iter().any(|peer| peer.0 == id) {
            labels.push(format!("{name}, not online"));
            peers.push((id.clone(), name));
        }
        let selected = peers.iter().position(|peer| peer.0 == id).unwrap_or(0);
        self.peers.replace(peers);
        fill(&self.peer, &labels, selected);
    }

    fn show_peer_fallback(&self) {
        self.peer_fallback.enable(!self.config.borrow().peer.is_empty());
    }

    // Folders

    fn fill_folders(&self, selected: usize) {
        self.folders.clear();
        let count = {
            let config = self.config.borrow();
            for folder in &config.folders {
                self.folders.append(&folder.path.display().to_string());
            }
            config.folders.len()
        };
        if count > 0 {
            self.folders.set_selection(selected.min(count - 1) as u32, true);
        }
        self.show_folder();
    }

    fn show_folder(&self) {
        let folder = self.folders.get_selection().and_then(|index| self.config.borrow().folders.get(index as usize).cloned());
        self.subfolders.enable(folder.is_some());
        self.subfolders.set_value(folder.is_some_and(|folder| folder.subfolders));
    }

    fn add_folder(&self) {
        // The focus goes back to where it was when the dialog opened, so it moves before.
        self.folders.set_focus();
        let dialog = DirDialog::builder(&self.dialog, "Watch a folder", "").build();
        if dialog.show_modal() != ID_OK {
            return;
        }
        let Some(path) = dialog.get_path().map(PathBuf::from) else { return };
        if let Some(index) = self.config.borrow().folders.iter().position(|folder| folder.path == path) {
            self.folders.set_selection(index as u32, true);
            return;
        }
        let existing =
            std::fs::read_dir(&path).map_or(0, |entries| entries.flatten().filter(|entry| is_recording(&entry.path())).count());
        let include_existing = existing > 0 && {
            let what = if existing == 1 {
                "There is 1 recording in this folder already.".into()
            } else {
                format!("There are {existing} recordings in this folder already.")
            };
            ask(&self.dialog, &format!("{what} Transcribe what is there too, and not only what is new?"), "Watch a folder", true)
        };
        self.config.borrow_mut().folders.push(WatchFolder { path, subfolders: false, include_existing });
        self.fill_folders(usize::MAX);
    }

    fn remove_folder(&self) {
        let Some(index) = self.folders.get_selection() else { return };
        self.config.borrow_mut().folders.remove(index as usize);
        self.folders.set_focus();
        self.fill_folders(index as usize);
    }

    // AI

    fn provider_kind(&self) -> ProviderKind {
        self.provider
            .get_selection()
            .and_then(|index| PROVIDERS.get(index as usize))
            .map_or(ProviderKind::None, |provider| provider.0)
    }

    fn show_ai(&self) {
        let kind = self.provider_kind();
        let ollama = kind == ProviderKind::Ollama;
        self.ollama_url.show(ollama);
        self.ollama_model.show(ollama);
        self.ollama_context.show(ollama);
        let openrouter = kind == ProviderKind::OpenRouter;
        self.about_openrouter.show(openrouter);
        self.key.show(openrouter);
        self.zdr.show(openrouter);
        self.filter.show(openrouter);
        self.model.show(openrouter);
        self.upstream.show(openrouter);
        let any = kind != ProviderKind::None;
        self.ai_test.show(any);
        self.ai_status.show(any);
        self.auto_summary.show(any);
        self.output_language.show(any);
        self.ai_status.control.set_value("");
        self.ai_panel.layout();
    }

    /// Fetches the lists that are not there yet.
    fn load_ai(&self) {
        match self.provider_kind() {
            ProviderKind::None => {}
            ProviderKind::Ollama => {
                let url = self.ollama_url.control.get_value();
                self.ask(move || {
                    Answer::Ollama(
                        ollama::normalize_url(&url)
                            .and_then(|url| ollama::models(&url))
                            .map(|models| models.into_iter().map(|model| (model.name, model.label)).collect()),
                    )
                });
            }
            ProviderKind::OpenRouter => {
                let url = self.config.borrow().ai.openrouter_url.clone();
                if self.models.borrow().is_empty() {
                    let url = url.clone();
                    self.ask(move || Answer::Models(openrouter::models(&url)));
                }
                if self.zdr_list.borrow().is_none() {
                    self.ask(move || Answer::Zdr(openrouter::zdr_list(&url)));
                }
                self.load_upstreams();
            }
        }
    }

    /// Before the list arrives only the chosen model is known.
    fn list_ollama(&self) {
        let chosen = self.config.borrow().ai.ollama_model.clone();
        if !chosen.is_empty() {
            self.ollama_names.replace(vec![chosen.clone()]);
            fill(&self.ollama_model.control, &[chosen], 0);
        }
    }

    fn fill_ollama(&self, mut labels: Vec<String>) {
        let chosen = self.config.borrow().ai.ollama_model.clone();
        let mut names = self.ollama_names.borrow_mut();
        if !chosen.is_empty() && !names.contains(&chosen) {
            labels.push(format!("{chosen}, not installed"));
            names.push(chosen.clone());
        }
        let selected = names.iter().position(|name| *name == chosen).unwrap_or(usize::MAX);
        fill(&self.ollama_model.control, &labels, selected);
    }

    fn choose_model(&self, id: &str) {
        {
            let mut config = self.config.borrow_mut();
            if config.ai.openrouter_model == id {
                return;
            }
            config.ai.openrouter_model = id.into();
            config.ai.openrouter_upstream.clear();
            if let Some(model) = self.models.borrow().iter().find(|model| model.id == id) {
                config.ai.openrouter_context = model.context;
            }
        }
        self.upstreams.borrow_mut().clear();
        self.list_upstreams();
        // Someone moving through the list with the arrow keys passes many models.
        self.upstreams_due.set(Some(Instant::now() + Duration::from_millis(500)));
    }

    fn list_models(&self) {
        let words: Vec<String> = self.filter.control.get_value().to_lowercase().split_whitespace().map(Into::into).collect();
        let (chosen, zdr) = {
            let config = self.config.borrow();
            (config.ai.openrouter_model.clone(), config.ai.openrouter_zdr)
        };
        let list = self.zdr_list.borrow();
        let allowed = |id: &str| !zdr || list.as_ref().is_none_or(|list| list.contains_key(id));
        let models = self.models.borrow();
        let (mut ids, mut labels): (Vec<String>, Vec<String>) = models
            .iter()
            .filter(|model| allowed(&model.id))
            .filter(|model| {
                let text = format!("{} {}", model.label, model.id).to_lowercase();
                words.iter().all(|word| text.contains(word))
            })
            .map(|model| (model.id.clone(), model.label.clone()))
            .unzip();
        // The chosen model stays visible as such, whatever the search.
        if !chosen.is_empty() && !ids.contains(&chosen) {
            let name = models.iter().find(|model| model.id == chosen).map_or(&chosen, |model| &model.label);
            let label = if allowed(&chosen) { name.clone() } else { format!("{name}, no provider with zero data retention") };
            ids.insert(0, chosen.clone());
            labels.insert(0, label);
        }
        let selected = ids.iter().position(|id| *id == chosen).unwrap_or(usize::MAX);
        fill(&self.model.control, &labels, selected);
        self.listed.replace(ids);
    }

    fn load_upstreams(&self) {
        let (url, model) = {
            let config = self.config.borrow();
            (config.ai.openrouter_url.clone(), config.ai.openrouter_model.clone())
        };
        if model.is_empty() || self.provider_kind() != ProviderKind::OpenRouter || *self.upstreams_of.borrow() == model {
            return;
        }
        let zdr = self.zdr_list.borrow().clone().unwrap_or_default();
        self.ask(move || {
            let upstreams = openrouter::upstreams(&url, &model, &zdr);
            Answer::Upstreams(model, upstreams)
        });
    }

    /// The providers that fit the retention switch.
    fn offered_upstreams(&self) -> Vec<Upstream> {
        let zdr = self.config.borrow().ai.openrouter_zdr && self.zdr_list.borrow().is_some();
        self.upstreams.borrow().iter().filter(|upstream| !zdr || upstream.zdr).cloned().collect()
    }

    fn list_upstreams(&self) {
        let chosen = self.config.borrow().ai.openrouter_upstream.clone();
        let offered = self.offered_upstreams();
        let mut labels = vec!["Chosen by OpenRouter".to_owned()];
        labels.extend(offered.iter().map(|upstream| upstream.label.clone()));
        let selected = if chosen.is_empty() {
            0
        } else {
            offered.iter().position(|upstream| upstream.slug == chosen).map_or_else(
                || {
                    // Kept and named, so that nothing changes behind the user's back.
                    labels.push(format!("{chosen}, not on offer with these settings"));
                    labels.len() - 1
                },
                |index| index + 1,
            )
        };
        fill(&self.upstream.control, &labels, selected);
    }

    // OK

    /// Reads all controls. An error comes with the page and the control it is about.
    fn read(&self) -> Result<Config, (usize, &dyn WxWidget, String)> {
        let mut config = self.config.borrow().clone();
        config.allow_http = self.allow_http.is_checked();
        let typed = self.url.get_value();
        config.server_url = if typed.trim().is_empty() && self.token.get_value().trim().is_empty() {
            String::new()
        } else {
            normalize_url(&typed, config.allow_http).map_err(|error| (0, &self.url as &dyn WxWidget, error))?
        };
        if !config.server_url.is_empty() && self.token.get_value().trim().is_empty() {
            return Err((0, &self.token, "Enter the API token for the server.".into()));
        }
        config.language = language_at(self.language.get_selection()).0.into();
        config.translate = self.translate.is_checked();
        config.peer_fallback = self.peer_fallback.is_checked();
        config.parallel = self.parallel.value().max(1) as usize;
        config.settle_seconds = self.settle.value().max(1) as u64;

        config.ai.provider = self.provider_kind();
        config.ai.auto_summary = self.auto_summary.is_checked();
        config.ai.output_language = language_at(self.output_language.control.get_selection()).1.into();
        config.ai.ollama_context = self.ollama_context.control.value().max(2048) as u32;
        match config.ai.provider {
            ProviderKind::None => {}
            ProviderKind::Ollama => {
                config.ai.ollama_url = ollama::normalize_url(&self.ollama_url.control.get_value())
                    .map_err(|error| (2, &self.ollama_url.control as &dyn WxWidget, error))?;
                if config.ai.ollama_model.is_empty() {
                    return Err((2, &self.ollama_model.control, "Choose a model.".into()));
                }
            }
            ProviderKind::OpenRouter => {
                if self.key.control.get_value().trim().is_empty() {
                    return Err((2, &self.key.control, "Enter your OpenRouter API key.".into()));
                }
                if config.ai.openrouter_model.is_empty() {
                    return Err((2, &self.model.control, "Choose a model.".into()));
                }
            }
        }
        config.close_to_tray = self.close_to_tray.is_checked();
        config.notify = self.notify.is_checked();
        config.confirm_delete = self.confirm_delete.is_checked();
        config.check_updates = self.check_updates.is_checked();
        config.development_builds = self.development_builds.is_checked();
        Ok(config)
    }

    fn accept(&self) -> bool {
        let config = match self.read() {
            Ok(config) => config,
            Err((page, control, error)) => {
                self.notebook.set_selection(page);
                control.set_focus();
                tell(&self.dialog, &error, "Settings");
                return false;
            }
        };
        let before = &self.config.borrow().ai.ollama_url;
        let remote = config.ai.provider == ProviderKind::Ollama
            && config.ai.ollama_url != *before
            && !http::is_loopback(&config.ai.ollama_url);
        !remote
            || ask(
                &self.dialog,
                "This Ollama address is on another computer, so transcripts are sent there. Use it?",
                "Settings",
                false,
            )
    }
}

impl Settings<'_> {
    fn run(self, body: &Panel) {
        let page = Rc::clone(&self.page);
        // The tab strip comes first: it says which page this is, and the arrows change it.
        if crate::dialogs::run(self.page.dialog, body, &self.page.notebook, move || page.accept())
            && let Ok(config) = self.page.read()
        {
            self.apply(config);
        }
    }

    fn apply(&self, config: Config) {
        let (ui, page) = (self.ui, &self.page);
        let mut problems = Vec::new();
        for (name, field) in [(SERVER_TOKEN, &page.token), (OPENROUTER_KEY, &page.key.control)] {
            let value = field.get_value().trim().to_owned();
            if ui.engine.secrets().get(name).unwrap_or_default() != value {
                problems.extend(ui.engine.secrets().set(name, &value).err());
            }
        }
        problems.extend(config.save(&ui.dir).err());
        let notify = config.notify;
        if notify != ui.engine.config().notify {
            problems.extend(shell::set_notifications(notify).err());
        }
        ui.engine.set_config(config);

        if page.at_sign_in.is_checked() != shell::starts_at_sign_in() {
            problems.extend(shell::set_start_at_sign_in(page.at_sign_in.is_checked()).err());
        }
        if page.explorer.is_checked() != shell::in_explorer() {
            problems.extend(shell::set_in_explorer(page.explorer.is_checked()).err());
        }
        let share = page.share.is_checked();
        if page.share.is_shown() && share != shell::is_share_target() {
            let notes = ui.notes.clone();
            std::thread::spawn(move || {
                let note = shell::set_share_target(share).map(|()| {
                    if share {
                        "VerbaRelay is in the Windows share window now."
                    } else {
                        "VerbaRelay is no longer in the Windows share window."
                    }
                    .to_owned()
                });
                drop(notes.send(note.map_err(|error| format!("The Windows share window could not be changed. {error}"))));
            });
        }
        if !problems.is_empty() {
            tell(&ui.frame, &problems.join("\n"), "Settings");
        }
    }
}
