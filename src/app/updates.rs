use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::{App, Global, SharedString, Task};
use semver::Version;
use serde::Deserialize;
use ureq::tls::{RootCerts, TlsConfig};

use super::preferences::Preferences;
use crate::db::install_crypto;
use crate::settings::{Layer, Setting, Settings};

pub const LATEST: &str = "https://api.github.com/repos/alex-oleshkevich/unidb/releases/latest";
const PATIENCE: Duration = Duration::from_secs(15);
const ANSWER_BYTES: u64 = 1024 * 1024;
const TAG_CHARS: usize = 40;

pub struct Updates {
    url: String,
    is_on: bool,
    newer: Option<Version>,
    check: Option<Task<()>>,
}

impl Global for Updates {}

impl Updates {
    pub fn newer(&self) -> Option<SharedString> {
        self.newer.as_ref().map(|it| it.to_string().into())
    }

    // The address is our own, only the version comes from the answer
    pub fn page(&self) -> Option<String> {
        let version = self.newer.as_ref()?;

        Some(format!(
            "https://github.com/alex-oleshkevich/unidb/releases/tag/v{version}"
        ))
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

// Asks once at the start, and once more when the setting is turned on
pub fn start(url: &str, cx: &mut App) {
    cx.set_global(Updates {
        url: url.to_string(),
        is_on: false,
        newer: None,
        check: None,
    });
    follow_setting(cx);
    cx.observe_global::<Preferences>(follow_setting).detach();
}

fn follow_setting(cx: &mut App) {
    let settings = Settings {
        user: cx.global::<Preferences>().user.clone(),
        project: Layer::default(),
    };
    let is_on = settings.is_on(Setting::CheckUpdates);
    if cx.global::<Updates>().is_on == is_on {
        return;
    }

    let check = is_on.then(|| {
        let url = cx.global::<Updates>().url.clone();
        let latest = cx.background_executor().spawn(async move { latest(&url) });
        cx.spawn(async move |cx| {
            // Without an answer there is nothing to tell: the next start asks again
            let Ok(latest) = latest.await else {
                return;
            };
            cx.update(|cx| {
                let is_newer =
                    Version::parse(env!("CARGO_PKG_VERSION")).is_ok_and(|current| latest > current);
                if is_newer {
                    cx.global_mut::<Updates>().newer = Some(latest);
                }
            });
        })
    });
    let updates = cx.global_mut::<Updates>();
    updates.is_on = is_on;
    updates.newer = None;
    updates.check = check;
}

fn latest(url: &str) -> Result<Version> {
    install_crypto();
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(url.starts_with("https://"))
        .timeout_global(Some(PATIENCE))
        .user_agent("unidb")
        .build()
        .new_agent();
    let mut answer = agent.get(url).call()?;
    let body = answer
        .body_mut()
        .with_config()
        .limit(ANSWER_BYTES)
        .read_to_vec()?;
    let release: Release = serde_json::from_slice(&body)?;
    let tag = release.tag_name;
    anyhow::ensure!(tag.len() <= TAG_CHARS, "the tag is too long");

    Version::parse(tag.trim_start_matches('v')).context("the tag is not a version")
}
