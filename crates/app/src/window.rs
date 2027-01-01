//! The main window, the notification-area icon and the pump that carries the engine's
//! events to the window's thread.
//!
//! Everything here is a stock Windows control, so screen readers know it. Two rules keep it
//! that way: no `RefCell` borrow is held while a menu or dialog is open, because timer ticks
//! run inside them, and a refresh never moves the focus or the selection.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use live_region::Priority;
use verbarelay_desktop_core::ai::{self, Input, Shape, TASKS, Task};
use verbarelay_desktop_core::config::Config;
use verbarelay_desktop_core::engine::{Engine, Event};
use verbarelay_desktop_core::export::{self, Entry, Format, date};
use verbarelay_desktop_core::secrets::CredentialManager;
use verbarelay_desktop_core::server::{EXTENSIONS, Transcript};
use verbarelay_desktop_core::store::{AiResult, Recording, State};
use verbarelay_desktop_core::text::{paragraphs, spoken_duration, with_times};
use wxdragon::prelude::*;

use crate::dialogs::{Form, ask, tell};
use crate::update::Outcome;
use crate::{Request, settings, shell, update};

const APP: &str = "VerbaRelay Desktop";
/// More rows than this make the list slow, and searching finds the rest.
const MAX_ROWS: usize = 2000;
const TICK_MS: i32 = 100;

// Ids from 5000 to 5999 belong to wxWidgets.
const ID_OPEN: Id = 10_001;
const ID_EXPORT: Id = 10_002;
const ID_SETTINGS: Id = 10_003;
const ID_QUIT: Id = 10_004;
const ID_COMPUTERS: Id = 10_005;
const ID_COPY: Id = 10_010;
const ID_PLAY: Id = 10_011;
const ID_FOLDER: Id = 10_012;
const ID_RENAME: Id = 10_013;
const ID_RETRY: Id = 10_014;
const ID_STOP: Id = 10_015;
const ID_DELETE: Id = 10_016;
const ID_DELETE_RESULT: Id = 10_020;
const ID_STOP_AI: Id = 10_021;
const ID_SEARCH: Id = 10_030;
const ID_LIST: Id = 10_031;
const ID_TEXT: Id = 10_032;
const ID_KEYS: Id = 10_040;
const ID_ABOUT: Id = 10_041;
const ID_UPDATE: Id = 10_042;
const ID_SHOW: Id = 10_050;
const ID_STATUS: Id = 10_051;
/// AI menu items: this plus the index into `TASKS`.
const ID_TASK: Id = 10_100;

/// What the text field shows for the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Transcript,
    Times,
    Result(i64),
}

/// The kind of view the user last chose, kept while moving through the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    Transcript,
    Times,
    Task(String),
}

/// Things asked for in a place where no dialog may open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Menu(Id),
    ShowResult(i64),
    Tell(String, &'static str),
    Update(update::Offer),
}

pub struct Ui {
    app: App,
    pub frame: Frame,
    search: TextCtrl,
    list: ListCtrl,
    show: Choice,
    text: TextCtrl,
    announcer: StaticText,
    taskbar: &'static TaskBarIcon,
    timer: OnceCell<&'static Timer<TaskBarIcon>>,
    pub engine: Engine,
    pub dir: PathBuf,
    events: Receiver<Event>,
    /// Messages for the user from background threads of the window.
    pub notes: Sender<Result<String, String>>,
    noted: Receiver<Result<String, String>>,
    rows: RefCell<Vec<Recording>>,
    partial: RefCell<HashMap<i64, String>>,
    /// What the server is doing with a recording that has no text yet.
    steps: RefCell<HashMap<i64, String>>,
    views: RefCell<Vec<View>>,
    wanted: RefCell<Wanted>,
    /// The text on display belongs to this.
    displayed: RefCell<(Vec<i64>, Option<View>)>,
    later: RefCell<VecDeque<Action>>,
    ai_status: RefCell<Option<String>>,
    /// Folders added right now; announced once they are all in.
    arrived: Cell<usize>,
    rows_stale: Cell<bool>,
    view_stale: Cell<bool>,
    selection_changed: Cell<bool>,
    search_due: Cell<Option<Instant>>,
    text_due: Cell<Option<Instant>>,
    /// Greater than zero while a dialog is open.
    modal: Cell<u32>,
    /// Set while the list is changed by the app itself.
    quiet: Cell<bool>,
    icon_busy: Cell<Option<bool>>,
    updates: update::Updates,
}

/// The Credential Manager entries of a test copy are apart from the real ones.
fn secrets_prefix(dir: &Path) -> String {
    match std::env::var_os("VERBARELAY_DESKTOP_DATA") {
        Some(_) => format!("{APP} test {}", crate::door_name(dir)),
        None => APP.into(),
    }
}

/// Builds everything and shows the window, unless the program was started for the background.
pub fn open(app: App, dir: PathBuf, request: Request, door: Option<doorbell::Door>) {
    app.set_app_name(APP);
    let (config, warning) = Config::load(&dir);
    let first_start = config.server_url.is_empty();
    let (sender, events) = mpsc::channel();
    let secrets = Arc::new(CredentialManager { prefix: secrets_prefix(&dir) });
    let development_builds = config.development_builds;
    let engine = match Engine::start(&dir, config, secrets, move |event| drop(sender.send(event))) {
        Ok(engine) => engine,
        Err(error) => {
            shell::fatal(&format!("VerbaRelay Desktop could not open its data in {}: {error}", dir.display()));
            std::process::exit(1);
        }
    };

    let frame = Frame::builder().with_title(APP).with_size(Size::new(1000, 700)).build();
    frame.set_menu_bar(menu_bar());
    frame.create_status_bar(1, 0, ID_ANY as Id, "status");
    if let Some(icon) = dot([60, 150, 230]) {
        frame.set_icon(&icon);
    }
    let panel = crate::dialogs::panel(&frame);
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    let sides = SizerFlag::Left | SizerFlag::Right | SizerFlag::Top;
    let label = |text: &str| {
        let label = StaticText::builder(&panel).with_label(text).build();
        sizer.add(&label, 0, sides, 6);
    };

    // Each label comes right before its control, which is where Windows takes the name from.
    label("Searc&h:");
    let search = TextCtrl::builder(&panel).with_style(TextCtrlStyle::ProcessEnter).build();
    search.set_name("Search");
    sizer.add(&search, 0, sides | SizerFlag::Expand, 6);
    label("&Recordings:");
    let list = ListCtrl::builder(&panel).with_style(ListCtrlStyle::Report).build();
    list.set_name("Recordings");
    for (index, (title, width)) in
        [("Name", 260), ("State", 130), ("Added", 130), ("Length", 130), ("Text", 400)].into_iter().enumerate()
    {
        list.insert_column(index as i64, title, ListColumnFormat::Left, panel.from_dip_int(width));
    }
    sizer.add(&list, 2, sides | SizerFlag::Expand, 6);
    label("Sho&w:");
    let show = Choice::builder(&panel).build();
    show.set_name("Show");
    sizer.add(&show, 0, sides | SizerFlag::Expand, 6);
    label("Te&xt:");
    let text = TextCtrl::builder(&panel).with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly).build();
    text.set_name("Text");
    sizer.add(&text, 3, sides | SizerFlag::Bottom | SizerFlag::Expand, 6);
    // Last, so that it does not become the name of another control.
    let announcer = StaticText::builder(&panel).with_label("").build();
    sizer.add(&announcer, 0, SizerFlag::empty(), 0);
    panel.set_sizer(sizer, true);

    let taskbar: &'static TaskBarIcon = Box::leak(Box::new(TaskBarIcon::builder().build()));
    let timer: &'static Timer<TaskBarIcon> = Box::leak(Box::new(Timer::new(taskbar)));
    let (notes, noted) = mpsc::channel();
    let ui = Rc::new(Ui {
        app,
        frame,
        search,
        list,
        show,
        text,
        announcer,
        taskbar,
        timer: OnceCell::new(),
        engine,
        dir,
        events,
        notes,
        noted,
        rows: RefCell::default(),
        partial: RefCell::default(),
        steps: RefCell::default(),
        views: RefCell::default(),
        wanted: RefCell::new(Wanted::Transcript),
        displayed: RefCell::default(),
        later: RefCell::default(),
        ai_status: RefCell::default(),
        arrived: Cell::new(0),
        rows_stale: Cell::new(false),
        view_stale: Cell::new(false),
        selection_changed: Cell::new(false),
        search_due: Cell::new(None),
        text_due: Cell::new(None),
        modal: Cell::new(0),
        quiet: Cell::new(false),
        icon_busy: Cell::new(None),
        updates: update::Updates::new(development_builds),
    });
    let _ = ui.timer.set(timer);
    bind(&ui);
    ui.reload_rows();
    if ui.list.get_item_count() > 0 {
        ui.select_only(0);
    }
    ui.refresh_view();
    ui.refresh_status();

    let (starts, started) = mpsc::channel::<Vec<String>>();
    if let Some(door) = door {
        door.listen(move |args| drop(starts.send(args)));
    }
    let pump = Rc::clone(&ui);
    timer.on_tick(move |_| {
        pump.tick();
        while let Ok(args) = started.try_recv() {
            pump.requested(Request::parse(args));
        }
    });
    timer.start(TICK_MS, false);
    shutdown::watch();

    if let Some(warning) = warning {
        ui.later(Action::Tell(warning, "Settings"));
    }
    let hidden = request.background;
    if !hidden {
        ui.bring_up();
        ui.list.set_focus();
        if first_start && request.files.is_empty() && !request.settings {
            ui.later(Action::Menu(ID_SETTINGS));
        }
    }
    if !request.files.is_empty() || request.settings {
        ui.requested(request);
    }
    if ship_shape::relaunched_after_update() {
        ship_shape::ui::bring_to_front_after_update(&ui.frame);
        ui.say(&format!("{APP} was updated to version {}.", update::build().name()), Priority::Medium);
    }
}

fn menu_bar() -> MenuBar {
    let file = Menu::builder()
        .append_item(ID_OPEN, "&Transcribe files...\tCtrl+O", "Choose recordings to transcribe")
        .append_item(ID_EXPORT, "&Export...\tCtrl+E", "Save the selected transcripts as a file")
        .append_separator()
        .append_item(ID_SETTINGS, "&Settings...\tCtrl+,", "Server, watched folders, AI and Windows")
        .append_item(
            ID_COMPUTERS,
            "Server and &computers...\tCtrl+I",
            "The server's version and models, and the computers online with their scores",
        )
        .append_separator()
        .append_item(ID_QUIT, "E&xit\tCtrl+Q", "Stop transcribing and watching folders")
        .build();
    let view = Menu::builder()
        .append_item(ID_SEARCH, "&Search\tCtrl+F", "Go to the search field")
        .append_item(ID_LIST, "&Recordings\tCtrl+1", "Go to the list")
        .append_item(ID_TEXT, "&Text\tCtrl+2", "Go to the text")
        .build();
    let help = Menu::builder()
        .append_item(ID_KEYS, "&Keyboard shortcuts\tF1", "List the keys")
        .append_item(ID_UPDATE, "Check for &updates...", "Look for a newer version and install it")
        .append_item(ID_ABOUT, "&About", "Version and folders")
        .build();
    MenuBar::builder()
        .append(file, "&File")
        .append(recording_menu(), "&Recording")
        .append(ai_menu(), "&AI")
        .append(view, "&View")
        .append(help, "&Help")
        .build()
}

fn recording_menu() -> Menu {
    Menu::builder()
        .append_item(ID_COPY, "&Copy text\tCtrl+Shift+X", "Copy the text on display")
        .append_item(ID_PLAY, "&Open recording\tCtrl+Enter", "Open it in the program for this kind of file")
        .append_item(ID_FOLDER, "Show in &Explorer", "Open the folder with the recording selected")
        .append_item(ID_RENAME, "Re&name...\tF2", "Change the name in this list, not the file's")
        .append_separator()
        .append_item(ID_RETRY, "Transcribe a&gain\tCtrl+R", "Put the selected recordings back in the queue")
        .append_item(ID_STOP, "&Stop transcribing\tCtrl+.", "Take the selected recordings out of the queue")
        .append_separator()
        // Del as an accelerator would take the key away from the search field.
        .append_item(ID_DELETE, "&Delete from history...", "Remove the transcripts; recordings stay where they are")
        .build()
}

fn ai_menu() -> Menu {
    let mut menu = Menu::builder();
    for (index, task) in TASKS.iter().enumerate() {
        menu = menu.append_item(ID_TASK + index as Id, &task_label(task, false), task.help);
    }
    menu.append_separator()
        .append_item(ID_DELETE_RESULT, "&Delete this AI text...", "Remove the summary, answer or version on display")
        .append_item(ID_STOP_AI, "S&top AI", "Stop the running AI task and drop the waiting ones")
        .build()
}

fn task_label(task: &Task, many: bool) -> String {
    format!("{}\t{}", if many { task.menu_many } else { task.menu }, task.shortcut)
}

fn bind(ui: &Rc<Ui>) {
    let on = |ui: &Rc<Ui>| Rc::clone(ui);

    let this = on(ui);
    ui.frame.on_menu_selected(move |event| {
        // Dialogs open from the timer: a menu command may arrive inside a popup menu.
        this.later(Action::Menu(event.get_id()));
    });
    let this = on(ui);
    ui.frame.on_menu_opened(move |_| this.refresh_menus());
    let this = on(ui);
    ui.frame.on_close(move |event| {
        let WindowEventData::General(event) = event else { return };
        if shutdown::is_near() {
            // A veto would keep Windows from shutting down. Not skipping keeps the window in
            // case the shutdown is called off.
            event.skip(false);
            return;
        }
        event.skip(false);
        event.veto();
        if this.modal.get() > 0 {
            return;
        }
        if this.engine.config().close_to_tray {
            this.frame.show(false);
        } else {
            this.later(Action::Menu(ID_QUIT));
        }
    });

    let this = on(ui);
    ui.frame.on_char_hook(move |event| {
        let WindowEventData::Keyboard(key) = &event else { return };
        if this.modal.get() == 0
            && this.key(key.get_key_code().unwrap_or(0), key.control_down(), key.shift_down(), key.alt_down())
        {
            key.event.skip(false);
        } else {
            key.event.skip(true);
        }
    });

    let this = on(ui);
    ui.search.on_text_updated(move |_| this.search_due.set(Some(Instant::now() + Duration::from_millis(300))));
    let this = on(ui);
    ui.show.on_selection_changed(move |_| {
        this.choose_view();
        this.refresh_text();
    });
    for bind in [ListCtrl::on_item_selected, ListCtrl::on_item_deselected] {
        let this = on(ui);
        bind(&ui.list, move |_: wxdragon::widgets::list_ctrl::ListCtrlEventData| {
            if !this.quiet.get() {
                this.selection_changed.set(true);
            }
        });
    }
    let this = on(ui);
    ui.list.on_item_activated(move |_| this.text.set_focus());
    let this = on(ui);
    ListEvents(&ui.list).on_set_focus(move |_| {
        // Without a focused row a screen reader has nothing to read here.
        let focused = this.list.get_next_item(-1, ListNextItemFlag::All, ListItemState::Focused);
        if focused < 0 && this.list.get_item_count() > 0 {
            this.select_only(0);
        }
    });
    let this = on(ui);
    ListEvents(&ui.list).on_context_menu(move |event| {
        event.skip(false);
        let mut menu = recording_menu();
        menu.append_submenu(ai_menu(), "&AI", "");
        this.enable(&|id, enabled| {
            menu.enable_item(id, enabled);
        });
        // The Menu key has no place of its own; the mouse is somewhere else.
        let place = event.get_context_position().unwrap_or_else(|| this.list.client_to_screen(Point::new(20, 40)));
        this.list.popup_menu(&mut menu, Some(this.list.screen_to_client(place)));
        menu.destroy_menu();
    });

    // wxWidgets turns the keyboard's use of the icon into clicks of either button.
    let this = on(ui);
    ui.taskbar.on_left_up(move |_| this.tray_menu());
    let this = on(ui);
    ui.taskbar.on_right_up(move |_| this.tray_menu());
    let this = on(ui);
    ui.taskbar.on_menu(move |event| {
        let id = event.get_id();
        this.later(Action::Menu(id));
    });
}

/// `ListCtrl` itself does not offer menu and focus events.
struct ListEvents<'a>(&'a ListCtrl);

impl WxEvtHandler for ListEvents<'_> {
    unsafe fn get_event_handler_ptr(&self) -> *mut wxdragon::ffi::wxd_EvtHandler_t {
        // SAFETY: the same promise as the list's own implementation.
        unsafe { self.0.get_event_handler_ptr() }
    }
}

impl MenuEvents for ListEvents<'_> {}
impl WindowEvents for ListEvents<'_> {}

impl Ui {
    pub fn later(&self, action: Action) {
        self.later.borrow_mut().push_back(action);
    }

    /// Runs a dialog. While one is open, no other may open and the window does not react to
    /// its keys.
    pub fn dialog<T>(&self, dialog: impl FnOnce() -> T) -> T {
        self.modal.set(self.modal.get() + 1);
        let result = dialog();
        self.modal.set(self.modal.get() - 1);
        result
    }

    fn tell(&self, text: &str, title: &str) {
        self.dialog(|| tell(&self.frame, text, title));
    }

    pub fn say(&self, text: &str, priority: Priority) {
        self.frame.set_status_text(text, 0);
        live_region::announce_with_priority(self.announcer, text, priority);
    }

    pub fn bring_up(&self) {
        self.frame.iconize(false);
        self.frame.show(true);
        self.frame.raise();
    }

    fn is_in_front(&self) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        let mut process = 0;
        // SAFETY: plain queries; the window may be gone, and then the process stays 0.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&raw mut process)) };
        process == std::process::id()
    }

    /// What a start of the program asked for.
    fn requested(self: &Rc<Self>, request: Request) {
        if !request.files.is_empty() {
            self.add(&request.files);
        }
        if request.background {
            return;
        }
        self.bring_up();
        if request.settings {
            self.later(Action::Menu(ID_SETTINGS));
        }
    }

    // Keys

    /// Handles a key before the controls see it. Runs inside a keyboard hook, so it only
    /// moves the focus or leaves a note for the timer.
    fn key(&self, code: i32, ctrl: bool, shift: bool, alt: bool) -> bool {
        let plain = !ctrl && !shift && !alt;
        let enter = code == WXK_RETURN || code == WXK_NUMPAD_ENTER;
        if code == WXK_F6 && !ctrl && !alt {
            if self.list.has_focus() { self.text.set_focus() } else { self.list.set_focus() }
        } else if self.list.has_focus() && plain && enter {
            self.text.set_focus();
        } else if self.list.has_focus() && plain && (code == WXK_DELETE || code == WXK_NUMPAD_DELETE) {
            self.later(Action::Menu(ID_DELETE));
        } else if self.list.has_focus() && ctrl && !shift && !alt && code == i32::from(b'C') {
            self.later(Action::Menu(ID_COPY));
        } else if self.list.has_focus() && ctrl && !shift && !alt && code == i32::from(b'A') {
            self.select_all();
        } else if self.search.has_focus() && plain && (enter || code == WXK_DOWN) {
            self.search_due.set(Some(Instant::now()));
            self.list.set_focus();
        } else if self.search.has_focus() && plain && code == WXK_ESCAPE {
            self.search.set_value("");
            self.list.set_focus();
        } else if self.text.has_focus() && plain && code == WXK_ESCAPE {
            self.list.set_focus();
        } else {
            return false;
        }
        true
    }

    // The list

    fn selected(&self) -> Vec<Recording> {
        let rows = self.rows.borrow();
        let mut selected = Vec::new();
        let mut index = -1;
        loop {
            index = i64::from(self.list.get_next_item(index, ListNextItemFlag::All, ListItemState::Selected));
            let Some(row) = usize::try_from(index).ok().and_then(|index| rows.get(index)) else { break };
            selected.push(row.clone());
        }
        selected
    }

    fn quietly(&self, change: impl FnOnce()) {
        let before = self.quiet.replace(true);
        change();
        self.quiet.set(before);
    }

    fn select_only(&self, index: i64) {
        self.quietly(|| {
            let mut other = -1;
            loop {
                other = i64::from(self.list.get_next_item(other, ListNextItemFlag::All, ListItemState::Selected));
                if other < 0 {
                    break;
                }
                self.list.set_item_state(other, ListItemState::None, ListItemState::Selected);
            }
            let both = ListItemState::Selected | ListItemState::Focused;
            self.list.set_item_state(index, both, both);
            self.list.ensure_visible(index);
        });
        self.selection_changed.set(true);
    }

    fn select_all(&self) {
        self.quietly(|| {
            for index in 0..self.list.get_item_count() {
                self.list.set_item_state(i64::from(index), ListItemState::Selected, ListItemState::Selected);
            }
        });
        self.selection_changed.set(true);
    }

    /// Brings the list in line with the history. Rows that stay keep their focus and
    /// selection, and cells that did not change are left alone.
    fn reload_rows(&self) {
        self.rows_stale.set(false);
        let query = self.search.get_value();
        let new = match self.engine.store(|store| store.search(&query, MAX_ROWS)) {
            Ok(rows) => rows,
            Err(error) => return self.say(&error, Priority::High),
        };
        let old = self.rows.replace(new.clone());
        if old == new {
            return;
        }
        self.quietly(|| {
            let staying: HashSet<i64> = new.iter().map(|row| row.id).collect();
            let mut shown = Vec::with_capacity(old.len());
            // From the end, so the indexes of the rest stay right.
            for (index, row) in old.iter().enumerate().rev() {
                if staying.contains(&row.id) {
                    shown.push(row);
                } else {
                    self.list.delete_item(index as i64);
                }
            }
            shown.reverse();
            // Both are newest first, so what is left is in the same order.
            let mut shown = shown.into_iter().peekable();
            for (index, row) in new.iter().enumerate() {
                let cells = cells(row);
                let before = shown.next_if(|old| old.id == row.id).map(self::cells);
                if before.is_none() {
                    self.list.insert_item(index as i64, &cells[0], None);
                }
                for (column, cell) in cells.iter().enumerate() {
                    if before.as_ref().map_or(column > 0, |before| before[column] != *cell) {
                        self.list.set_item_text_by_column(index as i64, column as i32, cell);
                    }
                }
            }
        });
        self.selection_changed.set(true);
    }

    fn search_now(&self) {
        self.search_due.set(None);
        self.reload_rows();
        let query = self.search.get_value();
        if !query.trim().is_empty() {
            let found = self.rows.borrow().len();
            let text = match found {
                0 => "Nothing found.".into(),
                1 => "1 recording found.".into(),
                MAX_ROWS => format!("The newest {MAX_ROWS} of the recordings found are listed."),
                _ => format!("{found} recordings found."),
            };
            self.say(&text, Priority::Medium);
        }
        if self.list.get_selected_item_count() == 0 && self.list.get_item_count() > 0 {
            self.select_only(0);
        }
    }

    // The text

    fn choose_view(&self) {
        let view = self.show.get_selection().and_then(|index| self.views.borrow().get(index as usize).copied());
        let wanted = match view {
            Some(View::Transcript) | None => Wanted::Transcript,
            Some(View::Times) => Wanted::Times,
            Some(View::Result(id)) => {
                let result = self.engine.store(|store| store.result(id)).ok().flatten();
                result.map_or(Wanted::Transcript, |result| Wanted::Task(result.task))
            }
        };
        self.wanted.replace(wanted);
    }

    fn current_view(&self) -> Option<View> {
        self.show.get_selection().and_then(|index| self.views.borrow().get(index as usize).copied())
    }

    /// AI texts about exactly these recordings, newest first.
    fn results(&self, selected: &[Recording]) -> Vec<AiResult> {
        let Some(first) = selected.first() else { return Vec::new() };
        let ids: HashSet<i64> = selected.iter().map(|row| row.id).collect();
        let mut results = self.engine.store(|store| store.results_for(first.id)).unwrap_or_default();
        results.retain(|result| result.sources.iter().copied().collect::<HashSet<_>>() == ids);
        results
    }

    /// Updates what the choice offers for the selection, then the text.
    fn refresh_view(&self) {
        self.view_stale.set(false);
        self.selection_changed.set(false);
        let selected = self.selected();
        let same_rows = self.displayed.borrow().0.iter().copied().eq(selected.iter().map(|row| row.id));
        let before = self.current_view();
        let done = !selected.is_empty() && selected.iter().all(|row| row.state == State::Done);
        let mut views = vec![(View::Transcript, if selected.len() > 1 { "Transcripts".into() } else { "Transcript".to_owned() })];
        if done {
            views.push((View::Times, "Transcript with times".into()));
        }
        let results = self.results(&selected);
        views.extend(
            results.iter().map(|result| (View::Result(result.id), format!("{}, {}", result.title, date(result.created)))),
        );

        // Staying on the same recordings keeps the view; moving on keeps the kind of view.
        let kept = before.filter(|_| same_rows).and_then(|before| views.iter().position(|view| view.0 == before));
        let chosen = kept.unwrap_or_else(|| match &*self.wanted.borrow() {
            Wanted::Transcript => 0,
            Wanted::Times => views.iter().position(|view| view.0 == View::Times).unwrap_or(0),
            Wanted::Task(task) => {
                let result = results.iter().find(|result| result.task == *task).map(|result| View::Result(result.id));
                views.iter().position(|view| Some(view.0) == result).unwrap_or(0)
            }
        });
        let (views, labels): (Vec<View>, Vec<String>) = views.into_iter().unzip();
        self.views.replace(views);
        crate::dialogs::fill(&self.show, &labels, chosen);
        self.show.enable(labels.len() > 1);
        self.refresh_text();
        self.refresh_menus();
    }

    fn refresh_text(&self) {
        self.text_due.set(None);
        let selected = self.selected();
        let view = self.current_view();
        let text = self.compose(&selected, view);
        let what = (selected.iter().map(|row| row.id).collect::<Vec<_>>(), view);
        let same = *self.displayed.borrow() == what;
        // Windows gives back its own line ends.
        if same && self.text.get_value().replace("\r\n", "\n") == text {
            return;
        }
        let caret = if same { self.text.get_insertion_point() } else { 0 };
        self.text.change_value(&text);
        self.text.set_insertion_point(caret);
        self.displayed.replace(what);
    }

    fn compose(&self, selected: &[Recording], view: Option<View>) -> String {
        if let Some(View::Result(id)) = view
            && let Ok(Some(result)) = self.engine.store(|store| store.result(id))
        {
            return if result.origin.is_empty() { result.text } else { format!("{}\n\n{}", result.text, result.origin) };
        }
        match selected {
            [] if !self.rows.borrow().is_empty() => "No recording is selected.".into(),
            [] if !self.search.get_value().trim().is_empty() => "Nothing was found.".into(),
            [] => "No recordings yet. Press Ctrl+O to choose recordings, or let the app watch a folder: Ctrl+comma opens the settings.".into(),
            [one] => self.body(one, view),
            many => {
                let parts: Vec<String> = many.iter().map(|row| format!("{}, {}\n\n{}", row.name, date(row.added), self.body(row, view))).collect();
                parts.join("\n\n\n")
            }
        }
    }

    fn body(&self, row: &Recording, view: Option<View>) -> String {
        match row.state {
            State::Done => {
                let transcript = match self.engine.store(|store| store.transcript(row.id)) {
                    Ok(transcript) => transcript.unwrap_or_default(),
                    Err(error) => return error,
                };
                let text = if view == Some(View::Times) { with_times(&transcript.segments) } else { plain(&transcript) };
                let mut notices = String::new();
                for notice in &transcript.notices {
                    notices += &format!("\n\nNote from the server: {notice}");
                }
                if text.is_empty() { format!("No speech was recognized.{notices}") } else { text + &notices }
            }
            State::Queued if row.error.is_empty() => self
                .engine
                .blocked()
                .map_or_else(|| "Waiting to be transcribed.".into(), |reason| format!("Waiting to be transcribed. {reason}")),
            State::Queued => format!("Waiting for another try. {}", row.error),
            State::Working => match self.partial.borrow().get(&row.id) {
                Some(text) => format!("{text}\n\nStill transcribing."),
                None => match self.steps.borrow().get(&row.id) {
                    Some(step) => format!("Being transcribed. {step}"),
                    None => "Being transcribed.".into(),
                },
            },
            State::Failed => format!("Not transcribed. {} Press Ctrl+R to try again.", row.error),
            State::Cancelled => "Stopped. Press Ctrl+R to transcribe it after all.".into(),
        }
    }

    // Menus, status and icon

    fn enable(&self, set: &dyn Fn(Id, bool)) {
        let selected = self.selected();
        let any = !selected.is_empty();
        let one = selected.len() == 1;
        let done = selected.iter().any(|row| row.state == State::Done);
        let waiting = selected.iter().any(|row| matches!(row.state, State::Queued | State::Working));
        set(ID_COPY, done);
        set(ID_PLAY, one);
        set(ID_FOLDER, one);
        set(ID_RENAME, one);
        set(ID_RETRY, selected.iter().any(|row| row.state != State::Working));
        set(ID_STOP, waiting);
        set(ID_DELETE, any);
        set(ID_EXPORT, done);
        for index in 0..TASKS.len() {
            set(ID_TASK + index as Id, done);
        }
        set(ID_DELETE_RESULT, matches!(self.current_view(), Some(View::Result(_))));
        set(ID_STOP_AI, self.ai_status.borrow().is_some());
    }

    fn refresh_menus(&self) {
        let Some(bar) = self.frame.get_menu_bar() else { return };
        self.enable(&|id, enabled| {
            bar.enable_item(id, enabled);
        });
        let many = self.list.get_selected_item_count() > 1;
        for (index, task) in TASKS.iter().enumerate() {
            let label = task_label(task, many);
            if let Some(item) = bar.find_item(ID_TASK + index as Id)
                && item.get_label() != label
            {
                item.set_label(&label);
            }
        }
    }

    /// One line about everything that goes on.
    fn summary(&self) -> String {
        let (waiting, working) = self.engine.store(|store| store.pending()).unwrap_or_default();
        let mut parts = Vec::new();
        if working > 0 {
            parts.push(format!("{working} being transcribed"));
        }
        if waiting > 0 {
            parts.push(format!("{waiting} waiting"));
        }
        if let Some(reason) = self.engine.blocked() {
            parts.push(reason);
        }
        if let Some(ai) = &*self.ai_status.borrow() {
            parts.push(ai.clone());
        }
        if !parts.is_empty() {
            return parts.join(", ");
        }
        match self.engine.config().folders.len() {
            0 => "Nothing to do".into(),
            1 => "Watching 1 folder".into(),
            count => format!("Watching {count} folders"),
        }
    }

    fn refresh_status(&self) {
        let summary = self.summary();
        self.frame.set_status_text(&summary, 0);
        let (waiting, working) = self.engine.store(|store| store.pending()).unwrap_or_default();
        let busy = waiting + working > 0;
        if self.icon_busy.replace(Some(busy)) != Some(busy)
            && let Some(icon) = dot(if busy { [235, 160, 20] } else { [60, 150, 230] })
        {
            self.taskbar.set_icon(&icon, APP);
        }
    }

    fn tray_menu(&self) {
        // A tab or an ampersand means something else in a menu.
        let status = self.summary().replace('\t', " ").replace('&', "&&");
        let mut menu = Menu::builder()
            .append_item(ID_STATUS, &status, "")
            .append_separator()
            .append_item(ID_SHOW, "Show &window", "")
            .append_item(ID_OPEN, "&Transcribe files...", "")
            .append_item(ID_SETTINGS, "&Settings...", "")
            .append_item(ID_COMPUTERS, "Server and &computers...", "")
            .append_item(ID_UPDATE, &self.updates.menu_label(), "")
            .append_separator()
            .append_item(ID_QUIT, "E&xit", "")
            .build();
        menu.enable_item(ID_STATUS, false);
        self.taskbar.popup_menu(&mut menu);
        menu.destroy_menu();
    }

    // The pump

    fn tick(self: &Rc<Self>) {
        let mut status = false;
        while let Ok(event) = self.events.try_recv() {
            status = true;
            self.event(event);
        }
        while let Ok(note) = self.noted.try_recv() {
            match note {
                Ok(text) => self.say(&text, Priority::Medium),
                Err(text) => self.later(Action::Tell(text, "Settings")),
            }
        }
        if self.rows_stale.get() {
            self.reload_rows();
        }
        if status {
            self.refresh_status();
        }
        let arrived = self.arrived.take();
        if arrived > 0 {
            let text = if arrived == 1 { "1 recording added.".into() } else { format!("{arrived} recordings added.") };
            self.say(&text, Priority::Medium);
        }
        let due = |cell: &Cell<Option<Instant>>| cell.get().is_some_and(|due| due <= Instant::now());
        if due(&self.search_due) {
            self.search_now();
        }
        if self.selection_changed.get() || self.view_stale.get() {
            self.refresh_view();
        } else if due(&self.text_due) {
            self.refresh_text();
        }
        if self.tick_updates() {
            // Quitting for the update.
            return;
        }
        // wxWidgets disables the window under any dialog, the updater's too.
        if self.modal.get() == 0 && self.frame.is_enabled() {
            // One at a time: each may open a dialog, whose own ticks run in here.
            let action = self.later.borrow_mut().pop_front();
            if let Some(action) = action {
                self.act(action);
            }
        }
    }

    fn name(&self, id: i64) -> String {
        self.engine.store(|store| store.recording(id)).ok().flatten().map(|row| row.name).unwrap_or_default()
    }

    fn event(&self, event: Event) {
        match event {
            Event::Added { watched, .. } => {
                self.rows_stale.set(true);
                if watched {
                    self.arrived.set(self.arrived.get() + 1);
                }
            }
            Event::Changed { id } => {
                self.partial.borrow_mut().remove(&id);
                self.steps.borrow_mut().remove(&id);
                self.rows_stale.set(true);
                self.view_stale.set(true);
            }
            Event::Progress { id, text } => {
                self.steps.borrow_mut().insert(id, text);
                self.text_moved(id);
            }
            Event::Partial { id, text } => {
                self.partial.borrow_mut().insert(id, text);
                self.text_moved(id);
            }
            Event::Finished { id } => {
                self.partial.borrow_mut().remove(&id);
                self.steps.borrow_mut().remove(&id);
                self.rows_stale.set(true);
                self.view_stale.set(true);
                let name = self.name(id);
                self.say(&format!("{name} is transcribed."), Priority::Medium);
                self.notify(&name, "Transcribed");
            }
            Event::Failed { id, message, retry } => {
                self.rows_stale.set(true);
                self.view_stale.set(true);
                let name = self.name(id);
                if !retry {
                    self.notify(&name, &format!("Not transcribed. {message}"));
                }
                let end = if retry { " It will be tried again." } else { "" };
                self.say(&format!("{name}: {message}{end}"), Priority::High);
            }
            Event::AiProgress(step) => {
                self.ai_status.replace(step);
                self.refresh_menus();
            }
            Event::AiFinished { result, sources, automatic } => {
                self.view_stale.set(true);
                // The list searches in AI texts too.
                self.rows_stale.set(true);
                if automatic {
                    let name = sources.first().map(|id| self.name(*id)).unwrap_or_default();
                    self.say(&format!("Summary of {name} is ready."), Priority::Low);
                } else {
                    self.later(Action::ShowResult(result));
                }
            }
            Event::AiFailed { message, automatic } => {
                if automatic {
                    self.say(&message, Priority::High);
                } else {
                    self.later(Action::Tell(message, "AI"));
                }
            }
            Event::Problem(text) => self.say(&text, Priority::High),
        }
    }

    /// Plans an update of the text on display, not a change of the list: percentages there
    /// would only make a screen reader talk.
    fn text_moved(&self, id: i64) {
        if self.displayed.borrow().0.contains(&id) && self.text_due.get().is_none() {
            // Someone who reads along is disturbed less by fewer changes.
            let pause = if self.text.has_focus() { 4000 } else { 1000 };
            self.text_due.set(Some(Instant::now() + Duration::from_millis(pause)));
        }
    }

    fn notify(&self, title: &str, text: &str) {
        if self.engine.config().notify && !self.is_in_front() {
            // Without permission from Windows there is nothing to show, and nothing to say.
            let _ = shell::notify(title, text);
        }
    }

    // Updates

    /// Looks for a newer version. `asked` is false for the check the app makes by itself,
    /// which says nothing unless there is one.
    fn check_for_updates(&self, asked: bool) {
        if self.updates.is_installing() {
            return;
        }
        if asked {
            self.say("Looking for updates...", Priority::Medium);
        }
        self.updates.check(asked);
    }

    /// True once the program is quitting for an update.
    fn tick_updates(self: &Rc<Self>) -> bool {
        if self.updates.wants_quit() {
            // Nothing runs that was not agreed to: the engine has been held since before.
            self.quit_now();
            return true;
        }
        if self.updates.has_ended() {
            self.engine.hold(false);
        }
        if self.updates.is_due() {
            if self.engine.config().check_updates {
                self.check_for_updates(false);
            } else {
                self.updates.skip();
            }
        }
        if let Some((asked, outcome)) = self.updates.answer() {
            match outcome {
                Outcome::Available(offer) if asked => self.later(Action::Update(offer)),
                Outcome::Available(offer) => {
                    if self.updates.found(&offer) {
                        self.say(
                            &format!("Version {offer} of {APP} is available. Help, Check for updates installs it."),
                            Priority::Low,
                        );
                    }
                }
                Outcome::Current(text) => {
                    self.updates.forget();
                    if asked {
                        self.later(Action::Tell(text, "Check for updates"));
                    }
                }
                Outcome::Failed(error) => {
                    if asked {
                        self.later(Action::Tell(error, "Check for updates"));
                    }
                }
            }
        }
        // Offered by itself only when the user is here and nothing is being done.
        if self.modal.get() == 0
            && self.frame.is_enabled()
            && self.frame.is_shown()
            && self.later.borrow().is_empty()
            && let Some(offer) = self.updates.to_offer()
            && self.engine.config().check_updates
            && self.is_in_front()
            && !self.engine.is_busy()
        {
            self.updates.offered(&offer);
            self.later(Action::Update(offer));
        }
        false
    }

    /// Hands over to the updater's own dialogs. The engine starts nothing new until they are
    /// closed, so installing interrupts only what the user has agreed to here.
    fn update(&self, offer: &update::Offer) {
        if self.updates.is_installing() {
            return;
        }
        self.bring_up();
        self.engine.hold(true);
        if self.engine.is_busy() {
            let text = format!(
                "Version {offer} is available. Something is being transcribed or worked on by the AI, and installing \
                 restarts the app: transcriptions start over, and AI tasks you asked for are dropped. Continue anyway?"
            );
            if !self.dialog(|| ask(&self.frame, &text, "Update", true)) {
                self.engine.hold(false);
                return;
            }
        }
        self.updates.install(&self.frame, offer);
    }

    // Commands

    fn act(self: &Rc<Self>, action: Action) {
        match action {
            Action::Tell(text, title) => {
                if self.frame.is_shown() {
                    self.tell(&text, title);
                } else {
                    self.notify(title, &text);
                    self.say(&text, Priority::High);
                }
            }
            Action::ShowResult(id) => self.show_result(id),
            Action::Menu(id) => self.command(id),
            Action::Update(offer) => self.update(&offer),
        }
    }

    fn command(self: &Rc<Self>, id: Id) {
        // From the notification area the window may still be hidden, and a dialog needs it.
        if matches!(id, ID_OPEN | ID_SETTINGS | ID_COMPUTERS | ID_SHOW | ID_UPDATE)
            && !(self.frame.is_shown() && self.is_in_front())
        {
            self.bring_up();
        }
        match id {
            ID_OPEN => self.open_files(),
            ID_EXPORT => self.export(),
            ID_SETTINGS => {
                self.dialog(|| settings::open(self));
                self.updates.follow(self.engine.config().development_builds);
                self.refresh_status();
                self.view_stale.set(true);
            }
            ID_COMPUTERS => {
                crate::computers::open(self);
                self.refresh_status();
            }
            ID_QUIT => self.quit(),
            ID_COPY => self.copy(),
            ID_PLAY => self.play(),
            ID_FOLDER => {
                if let Some(row) = self.selected().first()
                    && let Err(error) = shell::show_in_folder(&row.path)
                {
                    self.tell(&error, "Show in Explorer");
                }
            }
            ID_RENAME => self.rename(),
            ID_RETRY => self.retry(),
            ID_STOP => self.stop(),
            ID_DELETE => self.delete(),
            ID_DELETE_RESULT => self.delete_result(),
            ID_STOP_AI => {
                if self.engine.cancel_ai() {
                    self.say("AI stopped.", Priority::Medium);
                }
            }
            ID_SEARCH => {
                self.search.set_focus();
                self.search.select_all();
            }
            ID_LIST => self.list.set_focus(),
            ID_TEXT => self.text.set_focus(),
            ID_KEYS => self.read("Keyboard shortcuts", "&Keys:", KEYS),
            ID_ABOUT => self.about(),
            ID_UPDATE => self.check_for_updates(true),
            _ => {
                if let Some(task) = usize::try_from(id - ID_TASK).ok().and_then(|index| TASKS.get(index)) {
                    self.run_task(task);
                }
            }
        }
    }

    fn open_files(&self) {
        let patterns: Vec<String> = EXTENSIONS.iter().map(|extension| format!("*.{extension}")).collect();
        let wildcard = format!("Recordings|{}|All files|*.*", patterns.join(";"));
        let dialog = FileDialog::builder(&self.frame)
            .with_message("Transcribe files")
            .with_wildcard(&wildcard)
            .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist | FileDialogStyle::Multiple)
            .build();
        if self.dialog(|| dialog.show_modal()) == ID_OK {
            self.add(&dialog.get_paths().into_iter().map(PathBuf::from).collect::<Vec<_>>());
        }
    }

    fn add(&self, paths: &[PathBuf]) {
        let (files, other): (Vec<PathBuf>, Vec<PathBuf>) = paths.iter().cloned().partition(|path| path.is_file());
        if let Some(path) = other.first() {
            self.later(Action::Tell(format!("{} is not a file that can be transcribed.", path.display()), "Transcribe files"));
        }
        if files.is_empty() {
            return;
        }
        match self.engine.add_files(&files) {
            Ok(ids) if ids.is_empty() => self.say("Already waiting to be transcribed.", Priority::Medium),
            Ok(ids) => {
                if !self.search.get_value().is_empty() {
                    self.search.change_value("");
                }
                self.reload_rows();
                let first = ids.iter().filter_map(|id| self.rows.borrow().iter().position(|row| row.id == *id)).min();
                if let Some(index) = first {
                    self.select_only(index as i64);
                }
                let text = if ids.len() == 1 { "1 recording added.".into() } else { format!("{} recordings added.", ids.len()) };
                self.say(&text, Priority::Medium);
                if let Some(reason) = self.engine.blocked() {
                    self.later(Action::Tell(reason, "Transcribe files"));
                }
            }
            Err(error) => self.later(Action::Tell(error, "Transcribe files")),
        }
    }

    fn done_ids(&self) -> Vec<i64> {
        self.selected().iter().filter(|row| row.state == State::Done).map(|row| row.id).collect()
    }

    fn run_task(&self, task: &'static Task) {
        let ids = self.done_ids();
        if ids.is_empty() {
            return self.say("Select a transcribed recording first.", Priority::Medium);
        }
        if !self.engine.config().ai.is_ready() {
            return self.tell("No AI is set up yet. Open the settings with Ctrl+comma and choose one on the page AI.", "AI");
        }
        let input = match task.input {
            Input::None => String::new(),
            Input::Question => {
                let about = if ids.len() == 1 {
                    "&Question about this recording:".into()
                } else {
                    format!("&Question about these {} recordings:", ids.len())
                };
                match self.enter("Ask a question", &about, "") {
                    Some(question) => question,
                    None => return,
                }
            }
            Input::Language => match self.pick_language() {
                Some(language) => language,
                None => return,
            },
        };
        match self.engine.run_task(task, ids, input) {
            Ok(()) => self.say("The AI is working on it.", Priority::Medium),
            Err(error) => self.tell(&error, "AI"),
        }
    }

    fn pick_language(&self) -> Option<String> {
        let names: Vec<&str> = ai::LANGUAGES.iter().map(|language| language.1).collect();
        let dialog = SingleChoiceDialog::builder(&self.frame, "Translate into:", "Translate", &names).build();
        let english = names.iter().position(|name| *name == "English").unwrap_or(0);
        dialog.set_selection(english as i32);
        let accepted = self.dialog(|| dialog.show_modal()) == ID_OK;
        accepted.then(|| dialog.get_string_selection()).flatten()
    }

    fn show_result(&self, id: i64) {
        let Ok(Some(result)) = self.engine.store(|store| store.result(id)) else { return };
        self.reload_rows();
        self.refresh_view();
        let position = self.views.borrow().iter().position(|view| *view == View::Result(id));
        if let Some(position) = position {
            self.show.set_selection(position as u32);
            self.choose_view();
            self.refresh_text();
            self.refresh_menus();
        }
        let digest = ai::task(&result.task).is_some_and(|task| task.shape == Shape::Digest);
        // The window was left for something else, or other recordings are selected by now.
        let text = match position {
            Some(_) if digest => format!("{}: {}", result.title, result.text),
            Some(_) => format!("{} is ready.", result.title),
            None => format!("{} is ready, with the recordings it is about.", result.title),
        };
        live_region::announce_with_priority(self.announcer, &text, Priority::Medium);
        self.frame.set_status_text(&format!("{} is ready.", result.title), 0);
    }

    fn copy(&self) {
        let Some(view) = self.current_view() else { return };
        let selected: Vec<Recording> = self.selected().into_iter().filter(|row| row.state == State::Done).collect();
        let text = match view {
            View::Result(id) => {
                self.engine.store(|store| store.result(id)).ok().flatten().map(|result| result.text).unwrap_or_default()
            }
            _ => self.compose(&selected, Some(view)),
        };
        // Other programs expect Windows line ends.
        let copied = Clipboard::get().set_text(&text.replace('\n', "\r\n"));
        self.say(if copied { "Copied." } else { "The clipboard is in use by another program." }, Priority::High);
    }

    fn play(&self) {
        let Some(row) = self.selected().into_iter().next() else { return };
        // The extension decides what Windows runs, so only recordings are opened.
        if !verbarelay_desktop_core::server::is_recording(&row.path) {
            return self.tell("Only recordings can be opened from here.", "Open recording");
        }
        if let Err(error) = shell::open(&row.path) {
            self.tell(&error, "Open recording");
        }
    }

    fn rename(&self) {
        let Some(row) = self.selected().into_iter().next() else { return };
        let Some(name) = self.enter("Rename", "&Name:", &row.name) else { return };
        if let Err(error) = self.engine.store(|store| store.rename(row.id, &name)) {
            self.tell(&error, "Rename");
        }
        self.rows_stale.set(true);
    }

    fn retry(&self) {
        let rows: Vec<Recording> = self.selected().into_iter().filter(|row| row.state != State::Working).collect();
        let done = rows.iter().filter(|row| row.state == State::Done).count();
        if done > 0 {
            let what = if done == 1 {
                "One recording has a transcript already, which will be replaced.".into()
            } else {
                format!("{done} recordings have transcripts already, which will be replaced.")
            };
            if !self.dialog(|| ask(&self.frame, &format!("{what} Transcribe again?"), "Transcribe again", true)) {
                return;
            }
        }
        let mut count = 0;
        for row in rows {
            match self.engine.retry(row.id) {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(error) => return self.tell(&error, "Transcribe again"),
            }
        }
        if count > 0 {
            self.say(if count == 1 { "Back in the queue." } else { "All back in the queue." }, Priority::Medium);
        }
    }

    fn stop(&self) {
        for row in self.selected().iter().filter(|row| matches!(row.state, State::Queued | State::Working)) {
            if let Err(error) = self.engine.cancel(row.id) {
                return self.tell(&error, "Stop transcribing");
            }
        }
        self.say("Stopped.", Priority::Medium);
    }

    /// Asks whether to delete, unless that is switched off in the settings.
    fn confirm_delete(&self, text: &str, title: &str) -> bool {
        !self.engine.config().confirm_delete || self.dialog(|| ask(&self.frame, text, title, true))
    }

    fn delete(&self) {
        let rows = self.selected();
        let what = match rows.as_slice() {
            [] => return,
            [one] => format!("Delete {} from the history, with its transcript and AI texts?", one.name),
            many => format!("Delete {} recordings from the history, with their transcripts and AI texts?", many.len()),
        };
        if !self.confirm_delete(&format!("{what} The recording files stay."), "Delete from history") {
            return;
        }
        let next = self.list.get_next_item(-1, ListNextItemFlag::All, ListItemState::Selected);
        for row in &rows {
            if let Err(error) = self.engine.delete(row.id) {
                self.tell(&error, "Delete from history");
                break;
            }
        }
        self.reload_rows();
        let last = self.list.get_item_count() - 1;
        if last >= 0 {
            self.select_only(i64::from(next.clamp(0, last)));
        }
        self.say("Deleted.", Priority::Medium);
    }

    fn delete_result(&self) {
        let Some(View::Result(id)) = self.current_view() else { return };
        if !self.confirm_delete("Delete this AI text? The transcript stays.", "Delete AI text") {
            return;
        }
        if let Err(error) = self.engine.store(|store| store.delete_result(id)) {
            return self.tell(&error, "Delete AI text");
        }
        self.refresh_view();
        self.say("Deleted.", Priority::Medium);
    }

    fn export(&self) {
        let ids = self.done_ids();
        let entries: Result<Vec<Entry>, String> = ids
            .iter()
            .map(|&id| {
                self.engine.store(|store| {
                    Ok(Entry {
                        recording: store.recording(id)?.ok_or(MISSING)?,
                        transcript: store.transcript(id)?.unwrap_or_default(),
                        results: store.results_for(id)?,
                    })
                })
            })
            .collect();
        let entries = match entries {
            Ok(entries) if entries.is_empty() => return self.say("Select a transcribed recording first.", Priority::Medium),
            Ok(entries) => entries,
            Err(error) => return self.tell(&error, "Export"),
        };
        // Subtitles belong to one recording.
        let formats: Vec<Format> = Format::ALL.into_iter().filter(|format| entries.len() == 1 || !format.is_subtitle()).collect();
        let wildcard: Vec<String> = formats.iter().map(|format| format!("{}|*.{}", format.label(), format.extension())).collect();
        let name = match entries.as_slice() {
            [one] => Path::new(&one.recording.name).file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            _ => "Transcripts".into(),
        };
        let dialog = FileDialog::builder(&self.frame)
            .with_message("Export")
            .with_wildcard(&wildcard.join("|"))
            .with_default_file(&name.replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_"))
            .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
            .build();
        if self.dialog(|| dialog.show_modal()) != ID_OK {
            return;
        }
        let Some(path) = dialog.get_path().map(PathBuf::from) else { return };
        let picked = usize::try_from(dialog.get_filter_index()).ok().and_then(|index| formats.get(index).copied());
        let typed = path.extension().and_then(|extension| Format::from_extension(&extension.to_string_lossy()));
        let format = typed.filter(|format| formats.contains(format)).or(picked).unwrap_or(Format::Text);
        match std::fs::write(&path, export::export(&entries, format)) {
            Ok(()) => {
                self.say(&format!("Saved as {}.", path.file_name().unwrap_or_default().to_string_lossy()), Priority::Medium)
            }
            Err(error) => self.tell(&format!("The file could not be saved: {error}"), "Export"),
        }
    }

    /// Asks for one line of text. Empty counts as cancelled.
    fn enter(&self, title: &str, label: &str, value: &str) -> Option<String> {
        let dialog = Dialog::builder(&self.frame, title).build();
        let form = Form::new(&dialog);
        let field = form.text(label, value, TextCtrlStyle::ProcessEnter).control;
        field.set_min_size(Size::new(dialog.from_dip_int(420), -1));
        form.finish();
        field.select_all();
        let accepted = self.dialog(|| {
            crate::dialogs::run(dialog, &form.panel, &field, move || {
                let empty = field.get_value().trim().is_empty();
                if empty {
                    field.set_focus();
                }
                !empty
            })
        });
        let text = field.get_value().trim().to_owned();
        dialog.destroy();
        accepted.then_some(text)
    }

    /// Shows text to read in a dialog of its own.
    fn read(&self, title: &str, label: &str, text: &str) {
        let dialog = Dialog::builder(&self.frame, title).build();
        let form = Form::new(&dialog);
        let field = form.reading(label, text, 300).control;
        field.set_min_size(Size::new(dialog.from_dip_int(520), dialog.from_dip_int(300)));
        form.finish();
        self.dialog(|| crate::dialogs::close_only(dialog, &form.panel, &field));
        dialog.destroy();
    }

    fn about(&self) {
        let text = format!(
            "{APP} {}\n{}\nThird-party licences: THIRD-PARTY-NOTICES.txt beside the program\nSettings and history: {}\nTokens and keys: Windows Credential Manager, entries beginning with {}",
            env!("CARGO_PKG_VERSION"),
            update::about(update::build()),
            self.dir.display(),
            secrets_prefix(&self.dir)
        );
        self.read("About", "&About:", &text);
    }

    fn quit(&self) {
        let (_, working) = self.engine.store(|store| store.pending()).unwrap_or_default();
        if working > 0 {
            self.bring_up();
            let text = "A recording is being transcribed. It will be taken up again at the next start. Exit now?";
            if !self.dialog(|| ask(&self.frame, text, "Exit", false)) {
                return;
            }
        }
        self.quit_now();
    }

    fn quit_now(&self) {
        if let Some(timer) = self.timer.get() {
            timer.stop();
        }
        self.engine.shut_down();
        self.taskbar.remove_icon();
        self.frame.destroy();
        self.app.exit_main_loop();
    }
}

const MISSING: verbarelay_desktop_core::store::Error = verbarelay_desktop_core::store::Error::QueryReturnedNoRows;

const KEYS: &str = "\
Ctrl+O: transcribe files
Ctrl+E: export the selected transcripts
Ctrl+comma: settings
Ctrl+I: server and computers, with their scores
Ctrl+Q: exit

In the list
Enter: read the text
Shift+arrows, Ctrl+Space, Ctrl+A: select several recordings
Ctrl+C: copy the text
Delete: delete from the history
Menu key: everything that can be done with the selection

With recordings selected
Ctrl+M: summarize, several recordings together
Ctrl+K: ask a question
Ctrl+Shift+C: clean up
Ctrl+Shift+T: translate
Ctrl+Shift+X: copy the text
Ctrl+Enter: open the recording
F2: rename
Ctrl+R: transcribe again
Ctrl+period: stop transcribing

Moving around
Ctrl+F: search
F6: between the list and the text
Ctrl+1: list
Ctrl+2: text
Escape: from the text or the search back to the list
Alt+W: choose between the transcript and its AI texts";

/// Transcripts are lists of short pieces; paragraphs read better.
fn plain(transcript: &Transcript) -> String {
    paragraphs(&transcript.text).join("\n\n")
}

fn cells(row: &Recording) -> [String; 5] {
    let state = match row.state {
        State::Queued if row.error.is_empty() => "Waiting",
        State::Queued => "Will retry",
        State::Working => "Transcribing",
        State::Done => "Transcribed",
        State::Failed => "Failed",
        State::Cancelled => "Stopped",
    };
    let length = if row.duration_ms == 0 { String::new() } else { spoken_duration(row.duration_ms) };
    let text = if row.state == State::Done { &row.preview } else { &row.error };
    [row.name.clone(), state.into(), date(row.added), length, text.clone()]
}

/// A filled circle. The colour is only a hint; the menu's first line says the same in words.
fn dot(colour: [u8; 3]) -> Option<Bitmap> {
    const SIZE: u32 = 32;
    let centre = (SIZE as f32 - 1.0) / 2.0;
    let mut data = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let distance = (x as f32 - centre).hypot(y as f32 - centre);
            data.extend(colour);
            data.push(((centre - distance).clamp(0.0, 1.0) * 255.0) as u8);
        }
    }
    Bitmap::from_rgba(&data, SIZE, SIZE)
}

/// Tells a Windows shutdown from the user closing the window, which wxWidgets does not.
mod shutdown {
    use std::cell::Cell;

    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CWPSTRUCT, CallNextHookEx, SetWindowsHookExW, WH_CALLWNDPROC, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    thread_local!(static NEAR: Cell<bool> = const { Cell::new(false) });

    pub fn is_near() -> bool {
        NEAR.get()
    }

    unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            // SAFETY: Windows passes a valid structure for this kind of hook.
            let message = unsafe { &*(lparam.0 as *const CWPSTRUCT) };
            match message.message {
                WM_QUERYENDSESSION => NEAR.set(true),
                WM_ENDSESSION if message.wParam.0 == 0 => NEAR.set(false),
                _ => {}
            }
        }
        // SAFETY: passes on exactly what came in.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    pub fn watch() {
        // SAFETY: a hook for this thread only, with a function that lives as long as the
        // program. Without it only the shutdown question is worse.
        let _ = unsafe { SetWindowsHookExW(WH_CALLWNDPROC, Some(hook), None, GetCurrentThreadId()) };
    }
}
