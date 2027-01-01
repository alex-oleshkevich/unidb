use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::actions::Cancel;
use gpui_kit::component::Icon;
use gpui_kit::component::command::{CommandItem, CommandState};
use gpui_kit::component::h_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use rever_ui::{Palette, palette};

use super::dialogs::dialog_frame;
use crate::db::RemoteFolder;
use crate::visible::visible;

const WIDTH: f32 = 544.;
const UP: &str = "..";

pub enum FilesEvent {
    Folder(String),
    File(String),
    Closed,
}

// The files of a server, a folder at a time
pub struct RemoteFiles {
    host: SharedString,
    folder: Option<RemoteFolder>,
    error: Option<SharedString>,
    command: Entity<CommandState>,
}

impl EventEmitter<FilesEvent> for RemoteFiles {}

impl RemoteFiles {
    pub fn new(host: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let command = cx.new(|cx| CommandState::new(window, cx));
        command.read(cx).focus_handle(cx).focus(window, cx);

        Self {
            host: host.into(),
            folder: None,
            error: None,
            command,
        }
    }

    pub fn show(
        &mut self,
        listed: Result<RemoteFolder, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A click on a folder has taken the keyboard from the search
        let search = self.command.read(cx).focus_handle(cx);
        search.focus(window, cx);
        match listed {
            Ok(folder) => {
                self.folder = Some(folder);
                self.error = None;
                self.command
                    .update(cx, |command, cx| command.set_query("", window, cx));
            }
            Err(error) => self.error = Some(error.into()),
        }
        cx.notify();
    }

    // The folder above comes first
    fn pick(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(folder) = &self.folder else {
            return;
        };

        let base = folder.path.trim_end_matches('/');
        let has_parent = !base.is_empty();
        if has_parent && row == 0 {
            let above = base.rsplit_once('/').map_or("", |(above, _)| above);
            cx.emit(FilesEvent::Folder(format!("{above}/")));
        } else if let Some(file) = folder.files.get(row - usize::from(has_parent)) {
            let path = format!("{base}/{}", file.name);
            cx.emit(if file.is_folder {
                FilesEvent::Folder(path)
            } else {
                FilesEvent::File(path)
            });
        }
    }
}

impl Render for RemoteFiles {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = *cx.global::<Palette>();
        let folder = self.folder.as_ref();
        let above = folder
            .filter(|folder| !folder.path.trim_end_matches('/').is_empty())
            .map(|_| item(UP, true));
        let files = folder.into_iter().flat_map(|folder| &folder.files);
        let items = above
            .into_iter()
            .chain(files.map(|file| item(&file.name, file.is_folder)));
        let picked = cx.weak_entity();
        let list = palette(&self.command, window)
            .placeholder("Find a file")
            .aria_label("Find a file")
            .items(items)
            .on_confirm(move |place, _, cx| {
                picked.update(cx, |this, cx| this.pick(place.row, cx)).ok();
            });

        let (said, color) = match (&self.error, folder) {
            (Some(error), _) => (error.clone(), colors.error),
            (None, None) => ("Connecting…".into(), colors.muted),
            (None, Some(folder)) => {
                let cut = if folder.is_cut {
                    ", only a part is shown"
                } else {
                    ""
                };
                (
                    visible(&format!("{}:{}{cut}", self.host, folder.path)).into(),
                    colors.muted,
                )
            }
        };

        dialog_frame(WIDTH, cx)
            .overflow_hidden()
            // The kit clears the search on the first Escape and closes on the second
            .capture_action(cx.listener(|_, _: &Cancel, _, cx| {
                cx.stop_propagation();
                cx.emit(FilesEvent::Closed);
            }))
            .child(
                div()
                    .id("remote-folder")
                    .role(Role::Status)
                    .aria_label(said.clone())
                    .test_support()
                    .px(px(12.))
                    .py(px(7.))
                    .border_b_1()
                    .border_color(colors.line)
                    .text_color(color)
                    .child(said),
            )
            .child(list)
    }
}

fn item(name: &str, is_folder: bool) -> CommandItem {
    let name = SharedString::from(visible(name));

    CommandItem::new()
        .label(name.clone())
        .child(move |_, cx| row(&name, is_folder, cx))
}

fn row(name: &SharedString, is_folder: bool, cx: &App) -> impl IntoElement + use<> {
    let palette = *cx.global::<Palette>();
    let icon = if is_folder {
        Lucide::Folder
    } else {
        Lucide::File
    };

    h_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .text_base()
        .child(Icon::new(icon).size(px(14.)).text_color(palette.muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(!is_folder, |name| name.text_color(palette.text))
                .child(name.clone()),
        )
}
