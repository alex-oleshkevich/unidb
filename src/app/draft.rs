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
struct Chosen<T> {
    value: T,
    is_for_local: bool,
}

impl<T: Copy> Chosen<T> {
    fn new(value: T, host: &str) -> Self {
        Self {
            value,
            is_for_local: is_local_host(host),
        }
    }

    // What is too weak for a remote server counts there only when it was picked for one
    fn at(self, host: &str, is_weak: impl Fn(T) -> bool) -> Option<Self> {
        let holds = !self.is_for_local || is_local_host(host) || !is_weak(self.value);
        holds.then_some(self)
    }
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
    // Only a click goes below it, whatever is pasted and for whichever host
    saved_tls: TlsMode,
    chosen_tls: Option<Chosen<TlsMode>>,
    chosen_kind: Option<Chosen<ConnectionKind>>,
    chosen_access: Option<Chosen<Access>>,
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
            saved_tls: tls,
            chosen_tls: None,
            chosen_kind: None,
            chosen_access: None,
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
        self.chosen_tls = Some(Chosen::new(tls, host));
    }

    pub fn choose_kind(&mut self, host: &str, kind: ConnectionKind) {
        self.kind = kind;
        self.chosen_kind = Some(Chosen::new(kind, host));
        self.choose_access(host, kind.default_access());
    }

    pub fn choose_access(&mut self, host: &str, access: Access) {
        self.access = access;
        self.chosen_access = Some(Chosen::new(access, host));
    }

    fn chosen_tls(&self, host: &str) -> Option<Chosen<TlsMode>> {
        self.chosen_tls?.at(host, |tls| tls < TlsMode::Verified)
    }

    fn chosen_kind(&self, host: &str) -> Option<Chosen<ConnectionKind>> {
        self.chosen_kind?
            .at(host, |kind| kind.default_access() == Access::Write)
    }

    fn chosen_access(&self, host: &str) -> Option<Chosen<Access>> {
        self.chosen_access?
            .at(host, |access| access == Access::Write)
    }

    pub fn follow(&mut self, host: &str, has_files: bool) {
        let default = TlsMode::default_for(host);
        self.tls = if let Some(chosen) = self.chosen_tls(host) {
            chosen.value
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
        let is_saved = self.is_saved(host);
        let asked = named_tls
            .or(chosen.map(|chosen| chosen.value))
            .or(is_saved.then_some(self.origin.tls))
            .unwrap_or_else(|| TlsMode::default_for(host));
        // A pick for this computer does not count there, but the address may not go below it either
        let picked = self.chosen_tls.map_or(TlsMode::Off, |chosen| chosen.value);
        let least = chosen.map_or(self.saved_tls.max(picked), |chosen| chosen.value);
        self.tls = asked.max(least);
        if let Some(chosen) = chosen {
            self.chosen_tls = Some(Chosen {
                value: self.tls,
                ..chosen
            });
        }

        self.follow_kind(host);
        self.chosen_kind = self.chosen_kind(host);
        self.chosen_access = self.chosen_access(host);
        self.origin = Origin {
            host: host.to_string(),
            tls: self.tls,
            kind: self.kind,
            access: self.access,
            is_saved,
        };
    }

    fn follow_kind(&mut self, host: &str) {
        let origin = &self.origin;
        let is_origin = self.is_origin(host);

        let is_default = origin.kind == ConnectionKind::default_for(&origin.host);
        let is_guarded =
            origin.access == Access::ReadOnly && origin.kind.default_access() == Access::Write;

        self.kind = if let Some(chosen) = self.chosen_kind(host) {
            chosen.value
        } else if !is_origin && (is_default || origin.kind == ConnectionKind::Local) {
            ConnectionKind::default_for(host)
        } else {
            origin.kind
        };
        self.access = if let Some(chosen) = self.chosen_access(host) {
            chosen.value
        } else if is_origin || is_guarded {
            origin.access
        } else {
            self.kind.default_access()
        };
    }
}
