use gpui_kit::base::TextSelection;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{AnyInputState, Copy, Cut};
use gpui_kit::{App, ClipboardItem, Global, InteractiveElement, Window};

#[derive(Default)]
struct Requests {
    made: u64,
    // The newest request whose text reached the clipboard. One that never writes ends no other
    written: u64,
    // A claim for a field that may not be there, and what `written` was before it
    guessed: Option<(u64, u64)>,
}

impl Global for Requests {}

// The place of a request to copy among all of them
#[derive(Clone, Copy)]
pub struct Claim(u64);

impl Claim {
    pub fn new(cx: &mut App) -> Self {
        let requests = cx.default_global::<Requests>();
        requests.made += 1;

        Self(requests.made)
    }

    // False when the user has copied something newer since, which stays
    pub fn fulfil(self, text: String, cx: &mut App) -> bool {
        let is_newest = self.take(cx);
        if is_newest {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }

        is_newest
    }

    fn take(self, cx: &mut App) -> bool {
        let requests = cx.default_global::<Requests>();
        let is_newest = self.0 > requests.written;
        if is_newest {
            requests.written = self.0;
        }

        is_newest
    }
}

pub fn copy(text: String, cx: &mut App) {
    Claim::new(cx).fulfil(text, cx);
}

// The text fields of the kit and its text selection write the clipboard on their own. Every window
// is watched, so that a copy still being prepared does not replace what they wrote
pub fn watch_kit_copies<E: InteractiveElement>(element: E) -> E {
    element
        .capture_action(|_: &Copy, window, cx| about_to_copy(false, window, cx))
        .capture_action(|_: &Cut, window, cx| about_to_copy(true, window, cx))
        .on_action(|_: &Copy, _, cx| was_not_taken(cx))
        .on_action(|_: &Cut, _, cx| was_not_taken(cx))
}

fn about_to_copy(is_cut: bool, window: &mut Window, cx: &mut App) {
    cx.default_global::<Requests>().guessed = None;
    let field = match window.focused_input(cx) {
        Some(AnyInputState::Input(input)) => Some(input.read(cx).is_copyable()),
        Some(AnyInputState::Textarea(input)) => Some(input.read(cx).is_copyable()),
        Some(AnyInputState::Editor(input)) => Some(input.read(cx).is_copyable()),
        Some(AnyInputState::Otp(_)) => Some(false),
        None => None,
    };
    let writes_selection = !is_cut && !TextSelection::selected_text(window, cx).trim().is_empty();

    if field == Some(true) || writes_selection {
        Claim::new(cx).take(cx);
    } else if field.is_none() {
        // A menu of a field acts before the field is drawn as the focused one again, and it offers
        // Copy and Cut only when they write. A key without a field comes on to the window
        let before = cx.default_global::<Requests>().written;
        let claim = Claim::new(cx);
        claim.take(cx);
        cx.default_global::<Requests>().guessed = Some((claim.0, before));
    }
}

// No field took the key, so nothing was written
fn was_not_taken(cx: &mut App) {
    let requests = cx.default_global::<Requests>();
    if let Some((claim, before)) = requests.guessed.take()
        && requests.written == claim
    {
        requests.written = before;
    }
    cx.propagate();
}
