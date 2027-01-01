use gpui_kit::base::TextSelection;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::AnyInputState;
use gpui_kit::{App, ClipboardItem, Global, Window};

#[derive(Default)]
struct Requests(u64);

impl Global for Requests {}

// The place of a request to copy among all of them
#[derive(Clone, Copy)]
pub struct Claim(u64);

impl Claim {
    pub fn new(cx: &mut App) -> Self {
        let requests = cx.default_global::<Requests>();
        requests.0 += 1;

        Self(requests.0)
    }

    // Nothing came of this request, so the one before it stands
    pub fn give_back(self, cx: &mut App) {
        let requests = cx.default_global::<Requests>();
        if requests.0 == self.0 {
            requests.0 -= 1;
        }
    }

    // False when the user has copied something else since, which stays
    pub fn fulfil(self, text: String, cx: &mut App) -> bool {
        let is_last = cx.default_global::<Requests>().0 == self.0;
        if is_last {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }

        is_last
    }
}

pub fn copy(text: String, cx: &mut App) {
    Claim::new(cx).fulfil(text, cx);
}

// The text fields of the kit and its text selection write the clipboard on their own. A key that
// writes nothing must not end a copy that still runs
pub fn watch_kit_copy(is_cut: bool, window: &mut Window, cx: &mut App) {
    let has_selection = match window.focused_input(cx) {
        Some(AnyInputState::Input(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Textarea(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Editor(input)) => input.read(cx).is_copyable(),
        Some(AnyInputState::Otp(_)) | None => false,
    };
    if has_selection || (!is_cut && !TextSelection::selected_text(window, cx).is_empty()) {
        Claim::new(cx);
        return;
    }

    // A menu acts before its field is drawn as the focused one again
    let before = cx.read_from_clipboard();
    cx.defer(move |cx| {
        if cx.read_from_clipboard() != before {
            Claim::new(cx);
        }
    });
}
