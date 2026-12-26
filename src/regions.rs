//! The states the shop knows for each country, with their ISO 3166-2 codes
//! (`MY-13` is Sarawak) and the other names people type for them.
//!
//! Tax rules, delivery zones and checkout all compare states as plain text,
//! so they only agree if everyone spells a state the same way.
//! [`canonical_state`] turns any known name or alias into one form, the
//! storefront's display name uppercased (`PENANG`), and refuses names it
//! doesn't know. A country with no table here (Singapore, say) has no
//! states to check: whatever it's given is kept as typed. Couriers need the
//! ISO code, which [`State::code`] gives.
//!
//! ```
//! use gnerkulfloot::regions;
//!
//! assert_eq!(regions::canonical_state("MY", "pulau pinang").unwrap(), "PENANG");
//! assert_eq!(regions::canonical_state("MY", "").unwrap(), "", "the whole country");
//! assert_eq!(regions::canonical_state("SG", "Anywhere").unwrap(), "ANYWHERE");
//! assert!(regions::canonical_state("MY", "Selangr").is_err());
//! ```

/// A state, province or federal territory of a [`Country`].
#[derive(Debug, PartialEq, Eq)]
pub struct State {
    /// ISO 3166-2 code, e.g. `MY-07`. Couriers want this.
    pub code: &'static str,
    /// The name as the storefront shows it, e.g. `Penang`. Its uppercased
    /// form is what tax rules, zones and orders store.
    pub name: &'static str,
    /// Other names people type for it, uppercased, e.g. `PULAU PINANG`.
    pub aliases: &'static [&'static str],
}

impl State {
    /// The form every stored state takes: the display name uppercased.
    #[must_use]
    pub fn canonical(&self) -> String {
        self.name.to_uppercase()
    }

    fn is_called(&self, wanted: &str) -> bool {
        self.name.eq_ignore_ascii_case(wanted) || self.code == wanted || self.aliases.contains(&wanted)
    }
}

/// A country whose states the shop knows.
#[derive(Debug, PartialEq, Eq)]
pub struct Country {
    /// ISO 3166-1 alpha-2, e.g. `MY`.
    pub code: &'static str,
    /// The English name, for messages to people.
    pub name: &'static str,
    /// Every state, sorted by ISO code.
    pub states: &'static [State],
}

impl Country {
    /// The state called `name`, by its display name, an alias or its ISO
    /// code, ignoring case and extra spaces.
    #[must_use]
    pub fn state(&self, name: &str) -> Option<&'static State> {
        let wanted = tidy(name);
        self.states.iter().find(|s| s.is_called(&wanted))
    }
}

/// Every country with a state table, sorted by code. `GET /v1/regions`
/// lists them in this order.
pub static COUNTRIES: &[Country] = &[Country {
    code: "MY",
    name: "Malaysia",
    states: MALAYSIA,
}];

// Federal territories are often written with their title in front.
const MALAYSIA: &[State] = &[
    State {
        code: "MY-01",
        name: "Johor",
        aliases: &["JOHORE"],
    },
    State {
        code: "MY-02",
        name: "Kedah",
        aliases: &[],
    },
    State {
        code: "MY-03",
        name: "Kelantan",
        aliases: &[],
    },
    State {
        code: "MY-04",
        name: "Melaka",
        aliases: &["MALACCA"],
    },
    State {
        code: "MY-05",
        name: "Negeri Sembilan",
        aliases: &["NEGRI SEMBILAN"],
    },
    State {
        code: "MY-06",
        name: "Pahang",
        aliases: &[],
    },
    State {
        code: "MY-07",
        name: "Penang",
        aliases: &["PULAU PINANG"],
    },
    State {
        code: "MY-08",
        name: "Perak",
        aliases: &[],
    },
    State {
        code: "MY-09",
        name: "Perlis",
        aliases: &[],
    },
    State {
        code: "MY-10",
        name: "Selangor",
        aliases: &[],
    },
    State {
        code: "MY-11",
        name: "Terengganu",
        aliases: &["TRENGGANU"],
    },
    State {
        code: "MY-12",
        name: "Sabah",
        aliases: &[],
    },
    State {
        code: "MY-13",
        name: "Sarawak",
        aliases: &[],
    },
    State {
        code: "MY-14",
        name: "Kuala Lumpur",
        aliases: &[
            "WILAYAH PERSEKUTUAN KUALA LUMPUR",
            "W.P. KUALA LUMPUR",
            "WP KUALA LUMPUR",
        ],
    },
    State {
        code: "MY-15",
        name: "Labuan",
        aliases: &["WILAYAH PERSEKUTUAN LABUAN", "W.P. LABUAN", "WP LABUAN"],
    },
    State {
        code: "MY-16",
        name: "Putrajaya",
        aliases: &["WILAYAH PERSEKUTUAN PUTRAJAYA", "W.P. PUTRAJAYA", "WP PUTRAJAYA"],
    },
];

/// Uppercased, with runs of spaces made one, so "  pulau   pinang" matches.
fn tidy(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_uppercase()
}

/// The state table for `country` (an ISO code, any case), if the shop has
/// one.
#[must_use]
pub fn country(country: &str) -> Option<&'static Country> {
    let code = country.trim();
    COUNTRIES.iter().find(|c| c.code.eq_ignore_ascii_case(code))
}

/// A state that isn't one of its country's. Its message is written for
/// shoppers and shop owners, and becomes a 422 with code `unknown_state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownState {
    /// The country it was given for.
    pub country: &'static Country,
    /// The state as it was given, trimmed.
    pub state: String,
}

impl std::fmt::Display for UnknownState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "\"{}\" isn't a state in {}. Choose one from the list.",
            shorten(&self.state),
            self.country.name
        )
    }
}

impl std::error::Error for UnknownState {}

impl From<UnknownState> for crate::error::AppError {
    fn from(err: UnknownState) -> Self {
        // No `state` member: the client knows what it sent, and it may be long.
        let extra = serde_json::json!({"code": "unknown_state", "country": err.country.code});
        crate::error::AppError::Rejected {
            status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            detail: err.to_string(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }
}

/// Echoing a whole paragraph back helps nobody.
fn shorten(s: &str) -> String {
    const MAX: usize = 40;
    if s.chars().count() <= MAX {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(MAX).collect();
        format!("{}…", cut.trim_end())
    }
}

/// The one form a state is compared and stored in: for a country with a
/// table, its display name uppercased (`pulau pinang` → `PENANG`); for any
/// other country, the state trimmed and uppercased. An empty state means
/// the whole country and is always allowed.
///
/// # Errors
/// [`UnknownState`] when the country has a table and the state isn't in it.
pub fn canonical_state(country_code: &str, state: &str) -> Result<String, UnknownState> {
    let given = state.trim();
    if given.is_empty() {
        return Ok(String::new());
    }
    let Some(table) = country(country_code) else {
        return Ok(given.to_uppercase());
    };
    table.state(given).map(State::canonical).ok_or_else(|| UnknownState {
        country: table,
        state: given.to_owned(),
    })
}

/// ISO 3166-2 code for a Malaysian state or federal territory, by any name
/// [`canonical_state`] accepts. Couriers price by it.
#[must_use]
pub fn malaysia(state: &str) -> Option<&'static str> {
    country("MY")?.state(state).map(|s| s.code)
}

/// Whether `code` is one of the codes [`malaysia`] returns, e.g. for a
/// ship-from address typed as a code.
#[must_use]
pub fn is_malaysian(code: &str) -> bool {
    country("MY").is_some_and(|my| my.states.iter().any(|s| s.code == code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_the_storefront_offers_has_a_code() {
        // flootshop's checkout list (src/components/shop/CheckoutPage.tsx).
        let storefront = [
            "Johor",
            "Kedah",
            "Kelantan",
            "Kuala Lumpur",
            "Labuan",
            "Melaka",
            "Negeri Sembilan",
            "Pahang",
            "Penang",
            "Perak",
            "Perlis",
            "Putrajaya",
            "Sabah",
            "Sarawak",
            "Selangor",
            "Terengganu",
        ];
        let mut codes: Vec<_> = storefront
            .iter()
            .map(|s| malaysia(s).unwrap_or_else(|| panic!("{s}")))
            .collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 16, "one code each");
        assert!(codes.iter().all(|c| is_malaysian(c)));
        // The table's display names are the storefront's, so what checkout
        // sends today is already canonical.
        let mut names: Vec<_> = MALAYSIA.iter().map(|s| s.name).collect();
        names.sort_unstable();
        assert_eq!(names, storefront);
    }

    #[test]
    fn alternative_names_and_unknowns() {
        assert_eq!(malaysia(" pulau pinang "), Some("MY-07"));
        assert_eq!(malaysia("Wilayah Persekutuan Kuala Lumpur"), Some("MY-14"));
        assert_eq!(malaysia("Malacca"), Some("MY-04"));
        assert_eq!(malaysia("Singapore"), None);
        assert!(!is_malaysian("MY-17") && !is_malaysian("MY-013") && !is_malaysian("SG-01"));
    }

    #[test]
    fn tables_are_sorted_with_unique_names() {
        assert!(COUNTRIES.windows(2).all(|w| w[0].code < w[1].code));
        for c in COUNTRIES {
            assert!(c.states.windows(2).all(|w| w[0].code < w[1].code), "{}", c.code);
            let mut all: Vec<String> = c
                .states
                .iter()
                .flat_map(|s| std::iter::once(s.canonical()).chain(s.aliases.iter().map(|a| (*a).to_owned())))
                .collect();
            assert!(all.iter().all(|n| *n == tidy(n)), "aliases are stored tidy");
            let n = all.len();
            all.sort_unstable();
            all.dedup();
            assert_eq!(all.len(), n, "no name means two states in {}", c.code);
        }
    }

    #[test]
    fn canonical_forms() {
        assert_eq!(canonical_state("my", "W.P. Kuala Lumpur").unwrap(), "KUALA LUMPUR");
        assert_eq!(
            canonical_state("MY", "  negeri   sembilan ").unwrap(),
            "NEGERI SEMBILAN"
        );
        assert_eq!(canonical_state("MY", "my-12").unwrap(), "SABAH");
        assert_eq!(canonical_state("MY", "  ").unwrap(), "");
        assert_eq!(canonical_state("SG", " central ").unwrap(), "CENTRAL");
        let err = canonical_state("MY", " Sabahh ").unwrap_err();
        assert_eq!(
            err.to_string(),
            "\"Sabahh\" isn't a state in Malaysia. Choose one from the list."
        );
        let long = canonical_state("MY", &"x".repeat(500)).unwrap_err().to_string();
        assert!(long.len() < 120, "{long}");
    }
}
