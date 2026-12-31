use gpui_kit::{App, ClipboardItem, Global};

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

    // The last request had nothing to copy
    pub fn give_back(cx: &mut App) {
        cx.default_global::<Requests>().0 -= 1;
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
