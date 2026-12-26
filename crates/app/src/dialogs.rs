//! Message boxes and the building blocks of dialogs.

use wxdragon::prelude::*;

pub fn tell(parent: &dyn WxWidget, text: &str, title: &str) {
    MessageDialog::builder(parent, text, title)
        .with_style(MessageDialogStyle::OK | MessageDialogStyle::IconWarning)
        .build()
        .show_modal();
}

/// A yes or no question; `no_first` makes No the answer to Enter.
pub fn ask(parent: &dyn WxWidget, text: &str, title: &str, no_first: bool) -> bool {
    let mut style = MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion;
    if no_first {
        style |= MessageDialogStyle::NoDefault;
    }
    MessageDialog::builder(parent, text, title).with_style(style).build().show_modal() == ID_YES
}

/// A panel without the name wxWidgets would give it, "panel", which says nothing.
pub fn panel(parent: &dyn WxWidget) -> Panel {
    let panel = Panel::builder(parent).build();
    panel.set_label("");
    panel
}

/// Lays out labelled controls one below the other. The label is created before its control,
/// because that is where Windows takes a control's accessible name from.
pub struct Form {
    pub panel: Panel,
    sizer: BoxSizer,
}

fn sides() -> SizerFlag {
    SizerFlag::Left | SizerFlag::Right | SizerFlag::Top
}

impl Form {
    pub fn new(parent: &dyn WxWidget) -> Self {
        Self { panel: panel(parent), sizer: BoxSizer::builder(Orientation::Vertical).build() }
    }

    /// Call after the last control.
    pub fn finish(&self) {
        self.panel.set_sizer(self.sizer, true);
    }

    pub fn label(&self, text: &str) -> StaticText {
        let label = StaticText::builder(&self.panel).with_label(text).build();
        self.sizer.add(&label, 0, sides(), 8);
        label
    }

    fn add(&self, control: &impl WxWidget, name: &str, grow: i32) {
        control.set_name(name.trim_end_matches(':').replace('&', "").as_str());
        self.sizer.add(control, grow, sides() | SizerFlag::Expand, 8);
    }

    pub fn text(&self, label: &str, value: &str, style: TextCtrlStyle) -> Field<TextCtrl> {
        let text = self.label(label);
        let control = TextCtrl::builder(&self.panel).with_value(value).with_style(style).build();
        self.add(&control, label, 0);
        Field { label: text, control }
    }

    /// Text to read, reachable with Tab and the arrow keys.
    pub fn reading(&self, label: &str, value: &str, height: i32) -> Field<TextCtrl> {
        let text = self.label(label);
        let control = TextCtrl::builder(&self.panel)
            .with_value(value)
            .with_style(TextCtrlStyle::MultiLine | TextCtrlStyle::ReadOnly)
            .build();
        control.set_min_size(Size::new(-1, self.panel.from_dip_int(height)));
        self.add(&control, label, 1);
        Field { label: text, control }
    }

    pub fn choice(&self, label: &str) -> Field<Choice> {
        let text = self.label(label);
        let control = Choice::builder(&self.panel).build();
        self.add(&control, label, 0);
        Field { label: text, control }
    }

    pub fn number(&self, label: &str, value: i32, range: (i32, i32)) -> Field<SpinCtrl> {
        let text = self.label(label);
        let control = SpinCtrl::builder(&self.panel).with_range(range.0, range.1).with_initial_value(value).build();
        self.add(&control, label, 0);
        Field { label: text, control }
    }

    pub fn list(&self, label: &str) -> Field<ListBox> {
        let text = self.label(label);
        let control = ListBox::builder(&self.panel).build();
        self.add(&control, label, 1);
        Field { label: text, control }
    }

    pub fn check(&self, label: &str, value: bool) -> CheckBox {
        let control = CheckBox::builder(&self.panel).with_label(label).build();
        control.set_value(value);
        self.sizer.add(&control, 0, sides(), 8);
        control
    }

    pub fn buttons<const N: usize>(&self, labels: [&str; N]) -> [Button; N] {
        let row = BoxSizer::builder(Orientation::Horizontal).build();
        let buttons = labels.map(|label| {
            let button = Button::builder(&self.panel).with_label(label).build();
            row.add(&button, 0, SizerFlag::Right, 8);
            button
        });
        self.sizer.add_sizer(&row, 0, sides(), 8);
        buttons
    }
}

/// A control with its label, shown and hidden together.
#[derive(Clone, Copy)]
pub struct Field<T> {
    pub label: StaticText,
    pub control: T,
}

impl<T: WxWidget> Field<T> {
    pub fn show(&self, show: bool) {
        self.label.show(show);
        self.control.show(show);
    }
}

/// Fills a choice and selects an entry. Leaves it alone when nothing changes, so a screen
/// reader does not read it again.
pub fn fill(choice: &Choice, items: &[String], selected: usize) {
    let same = choice.get_count() as usize == items.len()
        && items.iter().enumerate().all(|(index, item)| choice.get_string(index as u32).as_deref() == Some(item));
    if !same {
        // wxWidgets resizes the drop-down list after every change, which blocks the window for
        // seconds with the hundreds of models OpenRouter has. It does not while frozen, nor when
        // thawed, so the last entry comes after that and sets the size once.
        choice.freeze();
        choice.clear();
        let (last, others) = items.split_last().map_or((None, items), |(last, others)| (Some(last), others));
        for item in others {
            choice.append(item);
        }
        choice.thaw();
        if let Some(last) = last {
            choice.append(last);
        }
    }
    if choice.get_selection() != Some(selected as u32) && selected < items.len() {
        choice.set_selection(selected as u32);
    }
}

fn button_row(dialog: Dialog, body: &Panel, buttons: &[&Button]) {
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    row.add_stretch_spacer(1);
    for button in buttons {
        row.add(*button, 0, SizerFlag::Left, 8);
    }
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    sizer.add(body, 1, SizerFlag::Expand, 0);
    sizer.add_sizer(&row, 0, SizerFlag::All | SizerFlag::Expand, 8);
    dialog.set_sizer_and_fit(sizer, true);
    dialog.centre();
}

/// Not `ID_OK`: wxWidgets would close the dialog even when `accept` says no.
const ID_ACCEPT: Id = 10_900;

/// Adds OK and Cancel to a dialog and shows it with the focus on `first`. OK only closes it
/// when `accept` agrees. The caller destroys it.
pub fn run(dialog: Dialog, body: &Panel, first: &dyn WxWidget, accept: impl Fn() -> bool + 'static) -> bool {
    let ok = Button::builder(&dialog).with_id(ID_ACCEPT).with_label("OK").build();
    let cancel = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Cancel").build();
    ok.set_default();
    ok.on_click(move |_| {
        if accept() {
            dialog.end_modal(ID_OK);
        }
    });
    button_row(dialog, body, &[&ok, &cancel]);
    first.set_focus();
    dialog.show_modal() == ID_OK
}

/// The same with only a Close button.
pub fn close_only(dialog: Dialog, body: &Panel, first: &dyn WxWidget) {
    let close = Button::builder(&dialog).with_id(ID_CANCEL).with_label("Close").build();
    close.set_default();
    button_row(dialog, body, &[&close]);
    first.set_focus();
    dialog.show_modal();
}
