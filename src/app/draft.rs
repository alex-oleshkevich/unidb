use crate::db::{Access, TlsMode, is_local_host};
use crate::project::ConnectionKind;

// The server as the form names it. Through SSH "localhost" is another computer, but its bytes
// still leave only the far end
#[derive(Clone, Debug, Default)]
pub struct Place {
    host: String,
    ssh: Option<String>,
}

impl From<&str> for Place {
    fn from(host: &str) -> Self {
        Self::new(host, None)
    }
}

impl Place {
    pub fn new(host: &str, ssh: Option<&str>) -> Self {
        Self {
            host: host.to_string(),
            ssh: ssh.map(str::to_string),
        }
    }

    fn is(&self, other: &Self) -> bool {
        let is_same_way = match (&self.ssh, &other.ssh) {
            (Some(ssh), Some(other)) => ssh.eq_ignore_ascii_case(other),
            (None, None) => true,
            _ => false,
        };

        is_same_way && self.host.eq_ignore_ascii_case(&other.host)
    }

    fn is_on_this_computer(&self) -> bool {
        self.ssh.is_none() && is_local_host(&self.host)
    }

    fn default_tls(&self) -> TlsMode {
        TlsMode::default_for(&self.host)
    }

    fn default_kind(&self) -> ConnectionKind {
        match self.ssh {
            Some(_) => ConnectionKind::Production,
            None => ConnectionKind::default_for(&self.host),
        }
    }
}

#[derive(Clone, Debug)]
struct Origin {
    place: Place,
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
    fn new(value: T, is_for_local: bool) -> Self {
        Self {
            value,
            is_for_local,
        }
    }

    // What is too weak for a remote server counts there only when it was picked for one
    fn at(self, is_local: bool, is_weak: impl Fn(T) -> bool) -> Option<Self> {
        let holds = !self.is_for_local || is_local || !is_weak(self.value);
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
    pub fn new(
        place: impl Into<Place>,
        tls: TlsMode,
        kind: ConnectionKind,
        access: Access,
    ) -> Self {
        Self {
            tls,
            kind,
            access,
            origin: Origin {
                place: place.into(),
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

    pub fn is_saved(&self, place: impl Into<Place>) -> bool {
        self.origin.is_saved && self.origin.place.is(&place.into())
    }

    pub fn choose_tls(&mut self, place: impl Into<Place>, tls: TlsMode) {
        self.tls = tls;
        self.chosen_tls = Some(Chosen::new(tls, is_local_host(&place.into().host)));
    }

    pub fn choose_kind(&mut self, place: impl Into<Place>, kind: ConnectionKind) {
        let place = place.into();
        self.kind = kind;
        self.chosen_kind = Some(Chosen::new(kind, place.is_on_this_computer()));
        self.choose_access(place, kind.default_access());
    }

    pub fn choose_access(&mut self, place: impl Into<Place>, access: Access) {
        self.access = access;
        self.chosen_access = Some(Chosen::new(access, place.into().is_on_this_computer()));
    }

    fn chosen_tls(&self, place: &Place) -> Option<Chosen<TlsMode>> {
        self.chosen_tls?
            .at(is_local_host(&place.host), |tls| tls < TlsMode::Verified)
    }

    fn chosen_kind(&self, place: &Place) -> Option<Chosen<ConnectionKind>> {
        self.chosen_kind?.at(place.is_on_this_computer(), |kind| {
            kind.default_access() == Access::Write
        })
    }

    fn chosen_access(&self, place: &Place) -> Option<Chosen<Access>> {
        self.chosen_access?
            .at(place.is_on_this_computer(), |access| {
                access == Access::Write
            })
    }

    pub fn follow(&mut self, place: impl Into<Place>, has_files: bool) {
        let place = &place.into();
        let default = place.default_tls();
        self.tls = if let Some(chosen) = self.chosen_tls(place) {
            chosen.value
        } else if self.origin.place.is(place) {
            self.origin.tls
        } else if has_files {
            // Certificate files are there to check something, so they keep the mode they came with
            default.max(self.tls)
        } else if self.origin.tls != self.origin.place.default_tls() {
            default.max(self.origin.tls)
        } else {
            default
        };

        self.follow_kind(place);
    }

    // An address may ask for more than what the user picked or saved, and never for less
    pub fn paste(&mut self, place: impl Into<Place>, named_tls: Option<TlsMode>) {
        let place = &place.into();
        let chosen = self.chosen_tls(place);
        let is_saved = self.is_saved(place.clone());
        let asked = named_tls
            .or(chosen.map(|chosen| chosen.value))
            .or(is_saved.then_some(self.origin.tls))
            .unwrap_or_else(|| place.default_tls());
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

        self.follow_kind(place);
        self.chosen_kind = self.chosen_kind(place);
        self.chosen_access = self.chosen_access(place);
        self.origin = Origin {
            place: place.clone(),
            tls: self.tls,
            kind: self.kind,
            access: self.access,
            is_saved,
        };
    }

    fn follow_kind(&mut self, place: &Place) {
        let origin = &self.origin;
        let is_origin = origin.place.is(place);

        let is_default = origin.kind == origin.place.default_kind();
        let is_guarded =
            origin.access == Access::ReadOnly && origin.kind.default_access() == Access::Write;

        self.kind = if let Some(chosen) = self.chosen_kind(place) {
            chosen.value
        } else if !is_origin && (is_default || origin.kind == ConnectionKind::Local) {
            place.default_kind()
        } else {
            origin.kind
        };
        self.access = if let Some(chosen) = self.chosen_access(place) {
            chosen.value
        } else if is_origin || is_guarded {
            origin.access
        } else {
            self.kind.default_access()
        };
    }
}
