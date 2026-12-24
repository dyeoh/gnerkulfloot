//! Malaysian states as ISO 3166-2 codes (`MY-13` is Sarawak), which couriers
//! need. Checkout sends state names, uppercased by `Destination::normalized`.

/// ISO 3166-2 code for a Malaysian state or federal territory, by name as a
/// shopper picks it (any case). Common alternative names are accepted.
#[must_use]
pub fn malaysia(state: &str) -> Option<&'static str> {
    let name = state.trim().to_uppercase();
    let name = name
        .strip_prefix("WILAYAH PERSEKUTUAN ")
        .or_else(|| name.strip_prefix("W.P. "))
        .unwrap_or(&name);
    Some(match name {
        "JOHOR" => "MY-01",
        "KEDAH" => "MY-02",
        "KELANTAN" => "MY-03",
        "MELAKA" | "MALACCA" => "MY-04",
        "NEGERI SEMBILAN" => "MY-05",
        "PAHANG" => "MY-06",
        "PENANG" | "PULAU PINANG" => "MY-07",
        "PERAK" => "MY-08",
        "PERLIS" => "MY-09",
        "SELANGOR" => "MY-10",
        "TERENGGANU" => "MY-11",
        "SABAH" => "MY-12",
        "SARAWAK" => "MY-13",
        "KUALA LUMPUR" => "MY-14",
        "LABUAN" => "MY-15",
        "PUTRAJAYA" => "MY-16",
        _ => return None,
    })
}

/// Whether `code` is one of the codes [`malaysia`] returns.
#[must_use]
pub fn is_malaysian(code: &str) -> bool {
    code.strip_prefix("MY-")
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=16).contains(&n) && code.len() == 5)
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
    }

    #[test]
    fn alternative_names_and_unknowns() {
        assert_eq!(malaysia(" pulau pinang "), Some("MY-07"));
        assert_eq!(malaysia("Wilayah Persekutuan Kuala Lumpur"), Some("MY-14"));
        assert_eq!(malaysia("Malacca"), Some("MY-04"));
        assert_eq!(malaysia("Singapore"), None);
        assert!(!is_malaysian("MY-17") && !is_malaysian("MY-013") && !is_malaysian("SG-01"));
    }
}
