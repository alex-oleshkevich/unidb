use std::path::PathBuf;

use anyhow::Result;
use gpui_kit::{AnyWindowHandle, App, AppContext as _, Global, WeakEntity};

use super::shell::Shell;
use super::{APP_ID, Opened, theme};

struct Open {
    root: Option<PathBuf>,
    window: AnyWindowHandle,
    shell: WeakEntity<Shell>,
}

#[derive(Default)]
pub struct Windows(Vec<Open>);

impl Global for Windows {}

pub fn open(opened: Opened, cx: &mut App) {
    if activate(&opened.root(), cx) {
        return;
    }

    let options = rever_ui::window_options(APP_ID, &opened.name, cx);
    gpui_kit::open_window(options, cx, move |window, cx| {
        theme::follow(window, cx);
        let root = opened.root();
        let shell = cx.new(|cx| Shell::new(opened, window, cx));
        cx.global_mut::<Windows>().0.push(Open {
            root,
            window: window.window_handle(),
            shell: shell.downgrade(),
        });
        shell
    })
    .detach();
}

// One window for a project: two would overwrite each other's scratchpad
fn activate(root: &Option<PathBuf>, cx: &mut App) -> bool {
    if root.is_none() {
        return false;
    }

    let known = cx
        .global::<Windows>()
        .0
        .iter()
        .find(|open| open.root == *root && open.shell.upgrade().is_some())
        .map(|open| open.window);
    known.is_some_and(|window| {
        window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    })
}

pub fn open_project(root: PathBuf, cx: &mut App, failed: impl FnOnce(String, &mut App) + 'static) {
    let work = cx
        .background_executor()
        .spawn(async move { Opened::project(root) });
    cx.spawn(async move |cx| {
        let opened: Result<Opened> = work.await;
        cx.update(|cx| match opened {
            Ok(opened) => open(opened, cx),
            Err(error) => failed(format!("{error:#}"), cx),
        })
    })
    .detach();
}

// Asks every window in turn; the last one to close ends the program
pub fn quit(cx: &mut App) {
    let windows: Vec<AnyWindowHandle> = cx
        .global::<Windows>()
        .0
        .iter()
        .map(|open| open.window)
        .collect();
    for (index, open_window) in windows.into_iter().enumerate() {
        let shell = cx.global::<Windows>().0[index].shell.clone();
        open_window
            .update(cx, |_, window, cx| {
                shell
                    .update(cx, |shell, cx| {
                        if shell.may_close(window, cx) {
                            window.remove_window();
                        }
                    })
                    .ok();
            })
            .ok();
    }
}
