use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, Global, IntoElement, PromptButton,
    PromptLevel, Render, Styled as _, WeakEntity, Window, WindowId, div,
};
use rever_ui::Palette;

use super::shell::Shell;
use super::{APP_ID, Opened, preferences, settings_window, theme};
use crate::local::{AlreadyOpen, Claim};
use crate::settings::Settings;
use crate::visible::visible;

struct Open {
    root: Option<PathBuf>,
    window: AnyWindowHandle,
    shell: WeakEntity<Shell>,
    settings: Entity<Settings>,
    claim: Arc<Claim>,
}

#[derive(Default)]
pub struct Windows(Vec<Open>);

impl Global for Windows {}

pub fn open(opened: Opened, claim: Claim, cx: &mut App) {
    if activate(&opened.root(), cx) {
        return;
    }

    if let Some(project) = &opened.project {
        preferences::start(project.local.clone(), &project.state, cx);
    }
    let options = rever_ui::window_options(APP_ID, &visible(&opened.name), cx);
    gpui_kit::open_window(options, cx, move |window, cx| {
        theme::follow(window, cx);
        let root = opened.root();
        let shell = cx.new(|cx| Shell::new(opened, window, cx));
        let settings = shell.read(cx).settings.clone();
        cx.global_mut::<Windows>().0.push(Open {
            root,
            window: window.window_handle(),
            shell: shell.downgrade(),
            settings,
            claim: Arc::new(claim),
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

// Nobody else opens the project while this is held
pub fn claim(window_id: WindowId, cx: &App) -> Option<Arc<Claim>> {
    let mut windows = cx.global::<Windows>().0.iter();
    let open = windows.find(|open| open.window.window_id() == window_id)?;

    Some(open.claim.clone())
}

pub fn is_last(cx: &App) -> bool {
    cx.global::<Windows>().0.len() <= 1
}

pub fn forget(cx: &mut App, window_id: WindowId) {
    let windows = &mut cx.global_mut::<Windows>().0;
    let place = windows
        .iter()
        .position(|open| open.window.window_id() == window_id);
    let Some(closed) = place.map(|place| windows.remove(place)) else {
        return;
    };
    settings_window::leave(&closed.settings, cx);
    if cx.global::<Windows>().0.is_empty() {
        settings_window::close(cx);
    }
}

pub fn open_project(root: PathBuf, cx: &mut App, failed: impl FnOnce(String, &mut App) + 'static) {
    let resolved = cx
        .background_executor()
        .spawn(async move { root.canonicalize().unwrap_or(root) });
    cx.spawn(async move |cx| {
        let root = resolved.await;
        cx.update(|cx| open_resolved(root, cx, failed));
    })
    .detach();
}

fn open_resolved(root: PathBuf, cx: &mut App, failed: impl FnOnce(String, &mut App) + 'static) {
    let place = Some(root.clone());
    if activate(&place, cx) {
        return;
    }

    let work = cx.background_executor().spawn(async move {
        let mut opened = Opened::project(root)?;
        let claim = opened
            .claim()
            .with_context(|| format!("cannot open {}", opened.name))?;
        Ok((opened, claim))
    });
    cx.spawn(async move |cx| {
        let opened: Result<(Opened, Claim)> = work.await;
        cx.update(|cx| match opened {
            Ok((opened, claim)) => open(opened, claim, cx),
            Err(error) if error.is::<AlreadyOpen>() && activate(&place, cx) => {}
            Err(error) => failed(format!("{error:#}"), cx),
        })
    })
    .detach();
}

struct Notice;

impl Render for Notice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(cx.global::<Palette>().editor)
    }
}

// Started from the desktop, the program has no other place to say it
pub fn say_open(name: &str, cx: &mut App) {
    let name = &visible(name);
    let options = rever_ui::window_options(APP_ID, name, cx);
    let message = format!("{name} is open in another window");
    gpui_kit::open_window(options, cx, move |window, cx| {
        theme::follow(window, cx);
        let answer = window.prompt(
            PromptLevel::Info,
            &message,
            None,
            &[PromptButton::ok("Close")],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                answer.await.ok();
                cx.update(|window, _| window.remove_window()).ok();
            })
            .detach();
        cx.new(|_| Notice)
    })
    .detach();
}

// Asks every window in turn; the last one to close ends the program
pub fn quit(cx: &mut App) {
    // Before a window is gone: each but the last would leave the settings open, and ask nothing
    if settings_window::hold(None, cx) {
        return;
    }

    let windows: Vec<(AnyWindowHandle, WeakEntity<Shell>)> = cx
        .global::<Windows>()
        .0
        .iter()
        .map(|open| (open.window, open.shell.clone()))
        .collect();
    for (open_window, shell) in windows {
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
