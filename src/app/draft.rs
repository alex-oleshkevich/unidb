use crate::db::{Access, TlsMode, is_local_host};
use crate::project::ConnectionKind;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    host: String,
    tls: TlsMode,
    kind: ConnectionKind,
    access: Access,
    is_saved: bool,
}

#[derive(Clone, Copy, Debug)]
struct ChosenTls {
    mode: TlsMode,
    is_for_local: bool,
}

// What a connection form says about safety. It follows the host until the user picks a value:
// what was fine for this computer must not travel to another server
#[derive(Clone, Debug)]
pub struct Draft {
    pub tls: TlsMode,
    pub kind: ConnectionKind,
    pub access: Access,
    // The saved connection or the last address, for a host that is typed back
    origin: Origin,
    chosen_tls: Option<ChosenTls>,
    is_kind_chosen: bool,
    is_access_chosen: bool,
}

impl Draft {
    pub fn new(host: &str, tls: TlsMode, kind: ConnectionKind, access: Access) -> Self {
        Self {
            tls,
            kind,
            access,
            origin: Origin {
                host: host.to_string(),
                tls,
                kind,
                access,
                is_saved: true,
            },
            chosen_tls: None,
            is_kind_chosen: false,
            is_access_chosen: false,
        }
    }

    pub fn is_saved(&self, host: &str) -> bool {
        self.origin.is_saved && self.is_origin(host)
    }

    fn is_origin(&self, host: &str) -> bool {
        self.origin.host.eq_ignore_ascii_case(host)
    }

    pub fn choose_tls(&mut self, host: &str, tls: TlsMode) {
        self.tls = tls;
        self.chosen_tls = Some(ChosenTls {
            mode: tls,
            is_for_local: is_local_host(host),
        });
    }

    // Off picked for this computer says nothing about another server
    fn chosen_tls(&self, host: &str) -> Option<TlsMode> {
        self.chosen_tls
            .filter(|chosen| {
                chosen.mode != TlsMode::Off || !chosen.is_for_local || is_local_host(host)
            })
            .map(|chosen| chosen.mode)
    }

    pub fn choose_kind(&mut self, kind: ConnectionKind) {
        self.kind = kind;
        self.is_kind_chosen = true;
        self.access = kind.default_access();
        self.is_access_chosen = true;
    }

    pub fn choose_access(&mut self, access: Access) {
        self.access = access;
        self.is_access_chosen = true;
    }

    pub fn follow(&mut self, host: &str, has_files: bool) {
        let default = TlsMode::default_for(host);
        self.tls = if let Some(chosen) = self.chosen_tls(host) {
            chosen
        } else if self.is_origin(host) {
            self.origin.tls
        } else if has_files {
            // Certificate files are there to check something, so they keep the mode they came with
            default.max(self.tls)
        } else if self.origin.tls != TlsMode::default_for(&self.origin.host) {
            default.max(self.origin.tls)
        } else {
            default
        };

        self.follow_kind(host);
    }

    // An address may ask for more than what the user picked or saved, and never for less
    pub fn paste(&mut self, host: &str, named_tls: Option<TlsMode>) {
        let chosen = self.chosen_tls(host);
        let saved = self.is_saved(host).then_some(self.origin.tls);
        let kept = chosen.or(saved);
        let asked = named_tls
            .or(kept)
            .unwrap_or_else(|| TlsMode::default_for(host));
        self.tls = kept.map_or(asked, |kept| asked.max(kept));
        self.chosen_tls = chosen.map(|_| ChosenTls {
            mode: self.tls,
            is_for_local: is_local_host(host),
        });

        self.follow_kind(host);
        self.origin = Origin {
            host: host.to_string(),
            tls: self.tls,
            kind: self.kind,
            access: self.access,
            is_saved: saved.is_some(),
        };
    }

    fn follow_kind(&mut self, host: &str) {
        let origin = &self.origin;
        let is_origin = self.is_origin(host);

        if !self.is_kind_chosen {
            let is_default = origin.kind == ConnectionKind::default_for(&origin.host);
            self.kind = if !is_origin && (is_default || origin.kind == ConnectionKind::Local) {
                ConnectionKind::default_for(host)
            } else {
                origin.kind
            };
        }
        if !self.is_access_chosen {
            let is_guarded =
                origin.access == Access::ReadOnly && origin.kind.default_access() == Access::Write;
            self.access = if is_origin || is_guarded {
                origin.access
            } else {
                self.kind.default_access()
            };
        }
    }
}
