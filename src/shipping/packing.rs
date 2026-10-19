//! Working out which parcels an order goes in. Pure: it takes the items and
//! the shop's flyers and boxes, and gives back the ways worth pricing.
//!
//! Couriers charge each parcel by the greater of its weight and its
//! volumetric weight (L × W × H in cm ÷ 5000), plus a fee per parcel, so the
//! cheapest packing isn't always one parcel or always the smallest. Rather
//! than guess, [`plans`] builds a few sensible ways (flyers and boxes kept
//! apart, flyers taking what they can, everything in boxes…) and the carrier's
//! prices decide between them. Every plan puts every item in exactly one parcel.

pub mod fit;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Size,
    packagings::{Packaging, PackagingKind},
};
use crate::catalog::products::Packing;

/// Couriers measure a box from the outside: this much is added to each side
/// of its inside size for the cardboard.
pub(crate) const BOX_WALLS_MM: i32 = 10;
/// A flyer hugs what's in it; this much is added to each side for its seams.
const FLYER_SLACK_MM: i32 = 10;
/// How full a flyer is tried, as a thickness, up to its own limit.
const FLYER_THICKNESSES_MM: [i32; 8] = [20, 40, 60, 80, 100, 120, 150, 200];
/// Packed as if it took no room until someone measures it.
const UNMEASURED: Size = Size::new(1, 1, 1);
/// Packing gets slow past this many units (seconds by 40), and checkout
/// packs on every quote. A bigger basket is priced as one box of its combined
/// size, for staff to split before booking.
pub const MAX_PACKED_UNITS: usize = 20;

/// One unit of something to pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub sku_id: Uuid,
    /// Names its parcel when it's sent in its own box, e.g. "Wok (32 cm)".
    pub name: String,
    pub packing: Packing,
    pub size: Option<Size>,
    pub weight_g: i32,
}

impl Item {
    pub(crate) fn size(&self) -> Size {
        self.size.unwrap_or(UNMEASURED)
    }
}

/// What a parcel is.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type, utoipa::ToSchema,
)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ParcelKind {
    /// One of the shop's flyers.
    Satchel,
    /// One of the shop's boxes.
    Box,
    /// Something sent in its own box, with the label on it.
    OwnBox,
}

/// How many of one SKU are in a parcel.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, utoipa::ToSchema)]
pub struct ParcelLine {
    pub sku_id: Uuid,
    pub quantity: i32,
}

/// One parcel to send: what it's packed in, its size and weight as a courier
/// measures them, and what's inside.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, utoipa::ToSchema)]
pub struct Parcel {
    pub kind: ParcelKind,
    /// The flyer or box; `null` for something sent in its own box.
    pub packaging_id: Option<Uuid>,
    /// e.g. "Flyer L (A3)", or the item's name when it's sent in its own box.
    pub name: String,
    /// Outside, longest side first.
    pub size: Size,
    /// Contents and packaging, in grams.
    pub weight_g: i32,
    pub contents: Vec<ParcelLine>,
}

impl Parcel {
    /// What a courier charges it as: its weight or its volumetric weight,
    /// whichever is more.
    pub fn chargeable_weight_g(&self) -> i64 {
        i64::from(self.weight_g).max(self.size.volumetric_weight_g())
    }
}

/// One way to pack an order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub parcels: Vec<Parcel>,
}

impl Plan {
    pub fn chargeable_weight_g(&self) -> i64 {
        self.parcels.iter().map(Parcel::chargeable_weight_g).sum()
    }
}

/// Somewhere items can go: a box, or a flyer filled to one thickness.
struct Container<'a> {
    packaging: &'a Packaging,
    inside: Size,
    /// A flyer is as big as what's in it; a box is as big as the box.
    hugs: bool,
}

impl Container<'_> {
    fn holds_weight(&self, contents_g: i64) -> bool {
        self.packaging
            .max_weight_g
            .is_none_or(|max| contents_g + i64::from(self.packaging.weight_g) <= i64::from(max))
    }

    fn takes(&self, items: &[&Item]) -> Option<fit::Fit> {
        if !self.holds_weight(weight(items)) {
            return None;
        }
        let sizes: Vec<Size> = items.iter().map(|i| i.size()).collect();
        let fit = fit::pack(&sizes, &self.inside);
        fit.all_placed(items.len()).then_some(fit)
    }

    fn parcel(&self, items: &[&Item], extent: Size) -> Parcel {
        let outside = if self.hugs {
            grow(extent, FLYER_SLACK_MM)
        } else {
            grow(self.inside, BOX_WALLS_MM)
        };
        Parcel {
            kind: match self.packaging.kind {
                PackagingKind::Satchel => ParcelKind::Satchel,
                PackagingKind::Box => ParcelKind::Box,
            },
            packaging_id: Some(self.packaging.id),
            name: self.packaging.name.clone(),
            size: longest_first(outside),
            weight_g: clamp_g(weight(items) + i64::from(self.packaging.weight_g)),
            contents: contents(items),
        }
    }
}

fn grow(s: Size, by: i32) -> Size {
    Size::new(s.length_mm + by, s.width_mm + by, s.height_mm + by)
}

pub(crate) fn longest_first(s: Size) -> Size {
    let mut d = [s.length_mm, s.width_mm, s.height_mm];
    d.sort_unstable_by(|a, b| b.cmp(a));
    Size::new(d[0], d[1], d[2])
}

fn weight(items: &[&Item]) -> i64 {
    items.iter().map(|i| i64::from(i.weight_g.max(0))).sum()
}

fn clamp_g(g: i64) -> i32 {
    i32::try_from(g).unwrap_or(i32::MAX)
}

/// Lines in the order the items came, one per SKU.
fn contents(items: &[&Item]) -> Vec<ParcelLine> {
    let mut lines: Vec<ParcelLine> = Vec::new();
    for i in items {
        match lines.iter_mut().find(|l| l.sku_id == i.sku_id) {
            Some(l) => l.quantity += 1,
            None => lines.push(ParcelLine {
                sku_id: i.sku_id,
                quantity: 1,
            }),
        }
    }
    lines
}

fn own_box(item: &Item) -> Parcel {
    Parcel {
        kind: ParcelKind::OwnBox,
        packaging_id: None,
        name: item.name.clone(),
        size: longest_first(item.size()),
        weight_g: item.weight_g.max(0),
        contents: contents(&[item]),
    }
}

/// Every way the active `packagings` of `kind` can be filled, smallest first.
fn containers(packagings: &[Packaging], kind: PackagingKind) -> Vec<Container<'_>> {
    let mut found = Vec::new();
    for p in packagings.iter().filter(|p| p.kind == kind && p.active) {
        match kind {
            PackagingKind::Box => found.push(Container {
                packaging: p,
                inside: p.size,
                hugs: false,
            }),
            PackagingKind::Satchel => {
                let long = p.size.length_mm.max(p.size.width_mm);
                let short = p.size.length_mm.min(p.size.width_mm);
                let max = p.size.height_mm;
                let mut thicknesses: Vec<i32> = FLYER_THICKNESSES_MM.iter().copied().filter(|t| *t < max).collect();
                thicknesses.push(max);
                // Filled thicker, a flyer loses that much off its length and width.
                for t in thicknesses.into_iter().filter(|t| *t < short) {
                    found.push(Container {
                        packaging: p,
                        inside: Size::new(long - t, short - t, t),
                        hugs: true,
                    });
                }
            }
        }
    }
    found.sort_by_key(|c| (c.inside.volume_mm3(), c.packaging.position, c.packaging.id));
    found
}

/// Packs `items` into as few, as small, of `containers` as it can. Anything no
/// container takes on its own is sent in its own box.
fn fill(items: &[&Item], containers: &[Container]) -> Vec<Parcel> {
    let mut parcels = Vec::new();
    let mut left: Vec<&Item> = Vec::with_capacity(items.len());
    for &item in items {
        if containers.iter().any(|c| c.takes(&[item]).is_some()) {
            left.push(item);
        } else {
            parcels.push(own_box(item));
        }
    }
    while !left.is_empty() {
        // The smallest container that holds everything left.
        if let Some(p) = smallest_holding(&left, containers) {
            parcels.push(p);
            break;
        }
        // Too much for any one: fill the roomiest that takes the biggest item
        // as full as it goes, then go again with the rest.
        let biggest = (0..left.len())
            .max_by_key(|&i| (left[i].size().volume_mm3(), std::cmp::Reverse(i)))
            .expect("left isn't empty");
        let roomiest = containers
            .iter()
            .rev()
            .find(|c| c.takes(&[left[biggest]]).is_some())
            .expect("only items some container takes are left");
        let sizes: Vec<Size> = left.iter().map(|i| i.size()).collect();
        let packed = fit::pack(&sizes, &roomiest.inside);
        let mut by_volume = packed.placed.clone();
        by_volume.sort_by_key(|&i| (std::cmp::Reverse(left[i].size().volume_mm3()), i));
        let mut group: Vec<usize> = Vec::new();
        let mut carried = 0;
        for i in by_volume {
            let w = i64::from(left[i].weight_g.max(0));
            if roomiest.holds_weight(carried + w) {
                carried += w;
                group.push(i);
            }
        }
        if group.is_empty() {
            group.push(biggest);
        }
        group.sort_unstable();
        let chosen: Vec<&Item> = group.iter().map(|&i| left[i]).collect();
        let parcel = smallest_holding(&chosen, containers).unwrap_or_else(|| {
            // The packer placed these together already, so the roomiest holds them.
            let extent = packed
                .placed
                .iter()
                .zip(&packed.positions)
                .filter(|(i, _)| group.contains(i))
                .fold(Size::new(0, 0, 0), |e, (_, (at, s))| {
                    Size::new(
                        e.length_mm.max(at.length_mm + s.length_mm),
                        e.width_mm.max(at.width_mm + s.width_mm),
                        e.height_mm.max(at.height_mm + s.height_mm),
                    )
                });
            roomiest.parcel(&chosen, extent)
        });
        parcels.push(parcel);
        left = left
            .iter()
            .enumerate()
            .filter(|(i, _)| !group.contains(i))
            .map(|(_, item)| *item)
            .collect();
    }
    parcels
}

fn smallest_holding(items: &[&Item], containers: &[Container]) -> Option<Parcel> {
    containers
        .iter()
        .find_map(|c| c.takes(items).map(|fit| c.parcel(items, fit.extent)))
}

/// The ways worth pricing for `items` (one per unit), using the active
/// `packagings`. Empty only when there's nothing to pack.
///
/// - **As they are:** flyer items in flyers, boxed items in their own boxes,
///   fragile items in the shop's boxes.
/// - **Flyers take what they can:** boxed items that fit a flyer go in one.
/// - **Boxed items share:** flyer items in flyers, everything else in the
///   shop's boxes.
/// - **All in boxes.**
///
/// Without boxes, fragile items are sent at their own size: wrap them well.
pub fn plans(items: &[Item], packagings: &[Packaging]) -> Vec<Plan> {
    if items.is_empty() {
        return Vec::new();
    }
    if items.len() > MAX_PACKED_UNITS {
        return vec![all_together(items)];
    }
    let flyers = containers(packagings, PackagingKind::Satchel);
    let boxes = containers(packagings, PackagingKind::Box);
    let only = |kinds: &[Packing]| -> Vec<&Item> { items.iter().filter(|i| kinds.contains(&i.packing)).collect() };
    let soft = only(&[Packing::Satchel]);
    let boxed = only(&[Packing::PreBoxed]);
    let fragile = only(&[Packing::RequiresBox]);
    let everything: Vec<&Item> = items.iter().collect();
    let own = |xs: &[&Item]| -> Vec<Parcel> { xs.iter().map(|i| own_box(i)).collect() };

    let mut candidates = vec![
        [fill(&soft, &flyers), own(&boxed), fill(&fragile, &boxes)].concat(),
        [
            fill(&only(&[Packing::Satchel, Packing::PreBoxed]), &flyers),
            fill(&fragile, &boxes),
        ]
        .concat(),
    ];
    if !boxes.is_empty() {
        candidates.push(
            [
                fill(&soft, &flyers),
                fill(&only(&[Packing::PreBoxed, Packing::RequiresBox]), &boxes),
            ]
            .concat(),
        );
        candidates.push(fill(&everything, &boxes));
    }
    let mut found: Vec<Plan> = Vec::new();
    for mut parcels in candidates {
        parcels.sort();
        let plan = Plan { parcels };
        if !found.contains(&plan) {
            found.push(plan);
        }
    }
    found
}

/// Everything in one box about the size of it all: a cube of the items'
/// volume, at least as big as the biggest item.
fn all_together(items: &[Item]) -> Plan {
    let all: Vec<&Item> = items.iter().collect();
    let volume: i64 = items.iter().map(|i| i.size().volume_mm3()).sum();
    // Rounded up, so the cube holds the volume.
    let side = (volume as f64).cbrt().ceil() as i32;
    let biggest = items.iter().fold([0; 3], |most, i| {
        let s = longest_first(i.size());
        [s.length_mm, s.width_mm, s.height_mm]
            .iter()
            .zip(most)
            .map(|(a, b)| (*a).max(b))
            .collect::<Vec<_>>()
            .try_into()
            .expect("three sides")
    });
    let inside = Size::new(side.max(biggest[0]), side.max(biggest[1]), side.max(biggest[2]));
    Plan {
        parcels: vec![Parcel {
            kind: ParcelKind::Box,
            packaging_id: None,
            name: "Everything together".into(),
            size: longest_first(grow(inside, BOX_WALLS_MM)),
            weight_g: clamp_g(weight(&all)),
            contents: contents(&all),
        }],
    }
}

/// The plan most likely cheapest when there are no prices to compare: the
/// least chargeable weight, then the fewest parcels.
pub fn best_guess(plans: &[Plan]) -> Option<&Plan> {
    plans.iter().min_by_key(|p| (p.chargeable_weight_g(), p.parcels.len()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn packaging(n: u128, kind: PackagingKind, name: &str, size: Size, max_weight_g: Option<i32>) -> Packaging {
        Packaging {
            id: Uuid::from_u128(n),
            kind,
            name: name.into(),
            size,
            max_weight_g,
            weight_g: 20,
            active: true,
            position: 0,
        }
    }

    fn flyers() -> Vec<Packaging> {
        vec![
            packaging(1, PackagingKind::Satchel, "Flyer L", Size::new(395, 295, 100), None),
            packaging(2, PackagingKind::Satchel, "Flyer XL", Size::new(498, 390, 150), None),
        ]
    }

    fn with_box() -> Vec<Packaging> {
        let mut p = flyers();
        p.push(packaging(
            3,
            PackagingKind::Box,
            "Box M",
            Size::new(300, 250, 200),
            Some(10_000),
        ));
        p
    }

    /// The shop's stock, sized from photos: replace with measurements.
    fn stock(name: &str) -> Item {
        let (n, packing, size, weight_g) = match name {
            "bottle" => (1, Packing::Satchel, Size::new(80, 80, 220), 350),
            "mug" => (2, Packing::RequiresBox, Size::new(110, 80, 80), 150),
            "canister" => (3, Packing::RequiresBox, Size::new(100, 100, 140), 250),
            "dining box" => (4, Packing::PreBoxed, Size::new(250, 190, 80), 700),
            "lunch box" => (5, Packing::PreBoxed, Size::new(180, 160, 240), 1000),
            "milk pan" => (6, Packing::PreBoxed, Size::new(380, 210, 110), 900),
            "egg pan" => (7, Packing::PreBoxed, Size::new(400, 220, 50), 800),
            "knife" => (8, Packing::Satchel, Size::new(300, 100, 30), 200),
            "wok" => (9, Packing::PreBoxed, Size::new(400, 400, 140), 2000),
            other => panic!("no {other}"),
        };
        Item {
            sku_id: Uuid::from_u128(n),
            name: name.into(),
            packing,
            size: Some(size),
            weight_g,
        }
    }

    fn basket(names: &[&str]) -> Vec<Item> {
        names.iter().map(|n| stock(n)).collect()
    }

    fn kinds(plan: &Plan) -> Vec<(ParcelKind, &str)> {
        plan.parcels.iter().map(|p| (p.kind, p.name.as_str())).collect()
    }

    #[test]
    fn a_boxed_bottle_goes_in_an_l_flyer() {
        let plans = plans(&basket(&["bottle"]), &flyers());
        assert_eq!(plans.len(), 1);
        let p = &plans[0].parcels[0];
        assert_eq!((p.kind, p.name.as_str()), (ParcelKind::Satchel, "Flyer L"));
        // The flyer hugs the bottle's box: measured from what's in it, not its flat size.
        assert_eq!(p.size, Size::new(230, 90, 90));
        assert_eq!(p.weight_g, 370, "bottle and flyer");
    }

    #[test]
    fn a_bottle_and_a_knife_share_a_flyer() {
        let plans = plans(&basket(&["bottle", "knife"]), &flyers());
        assert_eq!(kinds(&plans[0]), [(ParcelKind::Satchel, "Flyer L")]);
        assert_eq!(plans[0].parcels[0].contents.len(), 2);
    }

    #[test]
    fn mugs_go_at_their_own_size_until_there_is_a_box() {
        let mugs = basket(&["mug", "mug", "mug"]);
        let without = plans(&mugs, &flyers());
        assert_eq!(without.len(), 1);
        assert!(without[0].parcels.iter().all(|p| p.kind == ParcelKind::OwnBox));
        assert_eq!(without[0].parcels.len(), 3);

        let with = plans(&mugs, &with_box());
        let one_box = &with[0];
        assert_eq!(kinds(one_box), [(ParcelKind::Box, "Box M")]);
        assert_eq!(one_box.parcels[0].contents[0].quantity, 3);
        // Measured outside the cardboard.
        assert_eq!(one_box.parcels[0].size, Size::new(310, 260, 210));
    }

    #[test]
    fn a_wok_too_big_for_any_box_goes_in_its_own() {
        for plan in plans(&basket(&["wok", "mug", "mug"]), &with_box()) {
            let wok = plan
                .parcels
                .iter()
                .find(|p| p.contents[0].sku_id == stock("wok").sku_id)
                .unwrap();
            assert_eq!(wok.kind, ParcelKind::OwnBox);
            assert_eq!(wok.contents.len(), 1, "nothing rides with it");
        }
    }

    #[test]
    fn a_lunch_box_and_milk_pan_are_priced_apart_and_together() {
        let mut packagings = with_box();
        packagings.push(packaging(
            4,
            PackagingKind::Box,
            "Box L",
            Size::new(400, 300, 300),
            None,
        ));
        let plans = plans(&basket(&["lunch box", "milk pan"]), &packagings);
        let apart = plans
            .iter()
            .find(|p| p.parcels.len() == 2)
            .expect("each in its own box");
        assert!(apart.parcels.iter().all(|p| p.kind == ParcelKind::OwnBox));
        let together = plans.iter().find(|p| p.parcels.len() == 1).expect("both in one box");
        assert_eq!(kinds(together), [(ParcelKind::Box, "Box L")]);
        // A big box costs more in volumetric weight than two snug ones.
        assert!(together.chargeable_weight_g() > apart.chargeable_weight_g());
        assert_eq!(best_guess(&plans), Some(apart));
    }

    #[test]
    fn heavy_baskets_spill_into_another_flyer() {
        let light = vec![packaging(
            1,
            PackagingKind::Satchel,
            "Flyer L",
            Size::new(395, 295, 100),
            Some(1000),
        )];
        let plans = plans(&basket(&["bottle", "bottle", "bottle"]), &light);
        let parcels = &plans[0].parcels;
        assert_eq!(parcels.len(), 2);
        assert!(parcels.iter().all(|p| p.weight_g <= 1000));
        let units: i32 = parcels.iter().flat_map(|p| &p.contents).map(|l| l.quantity).sum();
        assert_eq!(units, 3);
    }

    #[test]
    fn unmeasured_things_still_ship_by_weight() {
        let mut shirt = stock("bottle");
        shirt.size = None;
        let plans = plans(&[shirt], &flyers());
        assert_eq!(plans[0].parcels[0].kind, ParcelKind::Satchel);
        assert_eq!(plans[0].parcels[0].chargeable_weight_g(), 370);
    }

    #[test]
    fn archived_packagings_are_left_alone() {
        let mut p = with_box();
        p[2].active = false;
        assert_eq!(plans(&basket(&["mug"]), &p)[0].parcels[0].kind, ParcelKind::OwnBox);
        assert!(plans(&[], &p).is_empty());
    }

    fn packing() -> impl Strategy<Value = Packing> {
        prop_oneof![
            Just(Packing::Satchel),
            Just(Packing::PreBoxed),
            Just(Packing::RequiresBox)
        ]
    }

    fn item() -> impl Strategy<Value = Item> {
        (0..6u128, packing(), 10..450i32, 10..450i32, 5..250i32, 0..3000i32).prop_map(|(n, packing, l, w, h, g)| Item {
            sku_id: Uuid::from_u128(n * 1_000_000 + (l * 1000 + w) as u128),
            name: format!("item {n}"),
            packing,
            size: Some(Size::new(l, w, h)),
            weight_g: g,
        })
    }

    fn shop() -> impl Strategy<Value = Vec<Packaging>> {
        prop::collection::vec(
            (
                any::<bool>(),
                100..600i32,
                100..600i32,
                30..400i32,
                prop::option::of(500..8000i32),
            ),
            0..4,
        )
        .prop_map(|ps| {
            ps.into_iter()
                .enumerate()
                .map(|(n, (flyer, l, w, h, max))| {
                    let (kind, h) = if flyer {
                        (PackagingKind::Satchel, h.min(l.min(w) - 1))
                    } else {
                        (PackagingKind::Box, h)
                    };
                    packaging(n as u128 + 1, kind, &format!("p{n}"), Size::new(l, w, h), max)
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn every_item_ships_once_and_nothing_is_overloaded(items in prop::collection::vec(item(), 1..7), shop in shop()) {
            let plans = plans(&items, &shop);
            prop_assert!(!plans.is_empty());
            let mut want: HashMap<Uuid, i32> = HashMap::new();
            for i in &items {
                *want.entry(i.sku_id).or_default() += 1;
            }
            for plan in &plans {
                let mut got: HashMap<Uuid, i32> = HashMap::new();
                for p in &plan.parcels {
                    for l in &p.contents {
                        *got.entry(l.sku_id).or_default() += l.quantity;
                    }
                    if let Some(id) = p.packaging_id {
                        let pk = shop.iter().find(|s| s.id == id).unwrap();
                        prop_assert!(pk.max_weight_g.is_none_or(|m| p.weight_g <= m));
                        if pk.kind == PackagingKind::Box {
                            prop_assert_eq!(p.size, longest_first(grow(pk.size, BOX_WALLS_MM)));
                        }
                    }
                    // Fragile things never go in a flyer.
                    if p.kind == ParcelKind::Satchel {
                        for l in &p.contents {
                            let item = items.iter().find(|i| i.sku_id == l.sku_id).unwrap();
                            prop_assert_ne!(item.packing, Packing::RequiresBox);
                        }
                    }
                }
                prop_assert_eq!(&got, &want);
            }
        }

        #[test]
        fn same_basket_same_plans(items in prop::collection::vec(item(), 1..6), shop in shop()) {
            prop_assert_eq!(plans(&items, &shop), plans(&items, &shop));
        }
    }
}
